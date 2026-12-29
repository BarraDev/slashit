// SPDX-License-Identifier: MPL-2.0
//! Ownership and termination of a spawned child together with the processes it
//! starts.
//!
//! [`start`] spawns a child as the leader of a tree and returns the [`Kernel`]
//! that acts on that tree. One [`Group`] per child is the single authority: it
//! signals the tree only while the leader is unreaped and confirms emptiness
//! only after the reap, and it is the only owner that supervision uses.
//!
//! - Unix: the leader leads its own process group, and descendants that stay in
//!   it share its id. The group is signalled with `killpg` only before the reap,
//!   because the leader's zombie is what pins that id. Afterwards the numeric id
//!   may be reissued, so the group is observed, never signalled.
//! - Windows: the leader is created suspended, put in a Job Object, and only
//!   then resumed. Membership outlives the leader, the job's handle identity
//!   does not depend on a reusable number, and emptiness is read from the job's
//!   `ActiveProcesses`. Closing the job's last handle ends the members still
//!   running.

use std::io;
use std::process::{Child as StdChild, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};

/// Bound for [`Group::confirm`] after the reap. Not synchronization: it only
/// stops a wait on a tree that will not end.
pub(crate) const CONFIRM_WAIT: Duration = Duration::from_secs(10);

/// Whether the termination of a tree is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TreeEnd {
    /// The tree is observed empty after the leader was reaped: on Unix, no
    /// process remains in the leader's process group; on Windows, the Job
    /// Object reports no active process. Descendants that left the group or
    /// job (for example by `setsid`, or breakaway) are not observed. An earlier
    /// failed signal does not prevent this result, but it is kept in the reason
    /// whenever the tree stays unconfirmed.
    Confirmed,
    /// Members may remain, or emptiness could not be verified.
    Unconfirmed(String),
}

/// What one leader wait observed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    /// The leader has exited and is still unreaped.
    Exited,
    /// The wait was interrupted by a signal. Nothing is known, so it is retried.
    /// Only Unix waits can be interrupted.
    #[cfg_attr(not(unix), allow(dead_code))]
    Interrupted,
    /// The wait's bounded slice ended with the leader still running, or, on
    /// Windows, the leader could not be opened or waited on for this slice. Nothing
    /// is known either way; the caller repeats the wait until it is stopped.
    #[cfg_attr(not(windows), allow(dead_code))]
    TimedOut,
    /// The leader's state cannot be observed; the caller uses the kernel's
    /// identity contract to decide whether the tree can still be signalled.
    Failed(String),
}

/// The platform calls behind one child's tree. Production uses the kernel that
/// [`start`] returns. Tests inject faults through this seam, so the error paths
/// run without touching any real process.
pub(crate) trait Kernel: Send + Sync + 'static {
    /// Creates the waiter for the leader's exit. The waiter must not hold the
    /// tree's own resources (such as a Job Object): a blocked wait then cannot
    /// keep the tree alive or stop its kill-on-close.
    fn leader_waiter(self: Arc<Self>, pid: u32) -> Box<dyn LeaderWait>;
    /// Ends the tree's remaining members while the leader is unreaped, or after
    /// reap when `signals_after_reap` says this kernel has a stable identity. A
    /// tree that is already gone counts as ended.
    fn kill_group(&self, pid: u32) -> Result<(), String>;
    /// Whether the tree still has members, observed only. Called after the
    /// leader is reaped, so it must never be used to signal.
    fn group_present(&self, pid: u32) -> Result<bool, String>;
    /// Whether [`Kernel::kill_group`] may still be called after the leader is
    /// reaped. Only a tree named by a handle that cannot be reissued qualifies;
    /// a numeric group id can be reissued once its leader is reaped.
    fn signals_after_reap(&self) -> bool {
        false
    }
}

/// One wait for the leader's exit, run on a blocking thread. Each call waits at
/// most one bounded slice, so the thread can be stopped between slices.
pub(crate) trait LeaderWait: Send {
    fn wait_slice(&mut self) -> WaitOutcome;
}

/// Spawns `command` as the leader of a tree and returns the child with the
/// kernel that acts on its tree.
///
/// Spawns `command` as the leader of a tree and returns the leader with the
/// kernel that acts on its tree.
///
/// The operating system creation is done by the standard library, not by the
/// tokio wrapper. Its `Err` proves that no process was executed, because the
/// standard library reaps a child whose exec failed. Its `Ok` gives the leader
/// before any later step can fail, so a failure after creation is ended through
/// the leader instead of losing it.
///
/// On Windows the child starts suspended and is in its Job Object before it
/// runs, so it cannot start a process outside the job. When assignment or
/// resume fails, the leader is ended here and the error is returned, so the
/// caller never runs a process it cannot end.
// The Err variant owns a live child by design, so the owner is never lost on a failed start.
#[allow(clippy::result_large_err)]
pub(crate) fn start(command: &mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError> {
    #[cfg(unix)]
    {
        command.process_group(0);
        let child = command.as_std_mut().spawn().map_err(StartError::NotCreated)?;
        let mut leader = Leader::new(child);
        let kernel: Arc<dyn Kernel> = Arc::new(SystemKernel);
        match leader.attach_pipes() {
            Ok(()) => Ok((leader, kernel)),
            Err(error) => Err(StartError::Created {
                error,
                child: leader,
                kernel,
            }),
        }
    }
    #[cfg(windows)]
    windows::start(command)
}

/// Ends `command`'s process group if this process dies while it runs, however it
/// dies. Without this a group led by the child outlives an abrupt death of
/// SlashIt. Windows needs nothing: closing the Job Object already does it.
///
/// A small watcher is forked into the child's own group before the program
/// executes. It blocks on a pipe belonging to this command and kills its group
/// when the returned [`Lifeline`] is dropped, or when this process dies. Being a
/// member, it pins the group id, and the supervisor's own end of the group ends
/// it too. A descendant that leaves the group is not reached.
///
/// Keep the [`Lifeline`] until the run is over. Dropping it is what ends the
/// watcher of a spawn that failed after the fork (a failed exec), which no
/// supervisor owns.
///
/// The command must be spawned as a group leader, as [`start`] does.
#[cfg(unix)]
pub(crate) fn end_with_this_process(command: &mut Command) -> io::Result<Lifeline> {
    let (reader, writer) = io::pipe()?;
    fork_watcher_on_spawn(command, reader, true);
    Ok(Lifeline(writer))
}

/// Installs the hook of [`end_with_this_process`]. `close_range` false forces
/// the fallback that closes the listed descriptors one by one.
#[cfg(unix)]
fn fork_watcher_on_spawn(
    command: &mut Command,
    reader: io::PipeReader,
    close_range: bool,
) {
    use std::os::fd::AsRawFd as _;
    // Read before any fork. Used only where the open descriptors cannot be
    // listed. Safety: `sysconf` only reads a limit.
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, libc::c_int::MAX.into())
        as libc::c_int;
    // Safety: between fork and exec this calls `fork`, `waitpid` and `_exit`,
    // and the watcher calls only async-signal-safe functions. Nothing
    // allocates or takes a lock.
    unsafe {
        command.pre_exec(move || {
            // The closure owns the read end, so it is open for every spawn.
            let lifeline = reader.as_raw_fd();
            // Forked twice, so the program never sees a child it did not start.
            let middle = libc::fork();
            if middle < 0 {
                return Err(io::Error::last_os_error());
            }
            if middle == 0 {
                match libc::fork() {
                    0 => watch_lifeline(lifeline, open_max, close_range),
                    watcher => libc::_exit(i32::from(watcher < 0)),
                }
            }
            let mut status = 0;
            while libc::waitpid(middle, &mut status, 0) < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            if status != 0 {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            Ok(())
        });
    }
}

/// The write end of one command's watcher pipe, from [`end_with_this_process`].
#[cfg(unix)]
#[must_use = "dropping the lifeline ends the command's process group"]
pub(crate) struct Lifeline(io::PipeWriter);

#[cfg(unix)]
impl Drop for Lifeline {
    fn drop(&mut self) {
        // A byte, not only the close: a process another thread forked and has
        // not yet executed still holds a copy of this end, which delays EOF.
        // The write fails only when no read end is left, so no watcher is.
        let _ = io::Write::write_all(&mut self.0, &[0]);
    }
}

/// The watcher of [`end_with_this_process`], in the forked process. It keeps
/// only the pipe, so it holds no output stream, lock, spawn status or other
/// inherited descriptor open, the pipe's own write end included.
///
/// # Safety
/// Only for a freshly forked process that never returns to Rust code.
#[cfg(unix)]
unsafe fn watch_lifeline(lifeline: libc::c_int, open_max: libc::c_int, close_range: bool) -> ! {
    if libc::dup2(lifeline, 0) < 0 {
        libc::kill(0, libc::SIGKILL);
    }
    #[cfg(target_os = "linux")]
    let closed = close_range && libc::syscall(libc::SYS_close_range, 1u32, u32::MAX, 0u32) == 0;
    #[cfg(not(target_os = "linux"))]
    let closed = {
        let _ = close_range;
        false
    };
    if !closed && !close_listed() {
        for fd in 1..open_max {
            libc::close(fd);
        }
    }
    libc::chdir(c"/".as_ptr());
    let mut byte = 0u8;
    // A return means the lifeline was dropped, its writer is gone, or the pipe
    // cannot be watched, and every way the group must not be left running.
    while libc::read(0, std::ptr::from_mut(&mut byte).cast(), 1) < 0
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
    libc::kill(0, libc::SIGKILL);
    libc::_exit(0)
}

/// Closes every open descriptor above 0, whatever its number, by listing
/// `/proc/self/fd` without allocating. `false` when it cannot be listed.
///
/// # Safety
/// Only for a single-threaded forked process that owns all its descriptors.
#[cfg(target_os = "linux")]
unsafe fn close_listed() -> bool {
    // Frees a low number, so the listing opens even under a lowered limit.
    libc::close(1);
    let dir = libc::open(c"/proc/self/fd".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
    if dir < 0 {
        return false;
    }
    let mut entries = [0u8; 1024];
    let mut closed_any = false;
    let listed = loop {
        let read = libc::syscall(libc::SYS_getdents64, dir, entries.as_mut_ptr(), entries.len());
        if read < 0 {
            break false;
        }
        if read == 0 {
            // Another pass until one finds nothing left to close.
            if !closed_any {
                break true;
            }
            closed_any = false;
            if libc::lseek(dir, 0, libc::SEEK_SET) < 0 {
                break false;
            }
            continue;
        }
        let mut at = 0;
        while at < read as usize {
            // `linux_dirent64`: the record length at 16, the name from 19.
            let length = usize::from(u16::from_ne_bytes([entries[at + 16], entries[at + 17]]));
            let mut fd: libc::c_int = 0;
            let mut numeric = false;
            for &digit in entries[at + 19..at + length].iter().take_while(|&&c| c != 0) {
                numeric = digit.is_ascii_digit();
                if !numeric {
                    break;
                }
                fd = fd * 10 + libc::c_int::from(digit - b'0');
            }
            if numeric && fd != 0 && fd != dir && libc::close(fd) == 0 {
                closed_any = true;
            }
            at += length;
        }
    };
    libc::close(dir);
    listed
}

/// Closes every open descriptor above 0, whatever its number, as the kernel
/// lists them. `false` when they cannot be listed.
///
/// # Safety
/// Only for a single-threaded forked process that owns all its descriptors.
#[cfg(target_os = "macos")]
unsafe fn close_listed() -> bool {
    let mut listed: [libc::proc_fdinfo; 128] = std::mem::zeroed();
    loop {
        let bytes = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            listed.as_mut_ptr().cast(),
            std::mem::size_of_val(&listed) as libc::c_int,
        );
        if bytes <= 0 {
            return false;
        }
        let mut closed_any = false;
        for open in listed.iter().take(bytes as usize / std::mem::size_of::<libc::proc_fdinfo>()) {
            if open.proc_fd != 0 && libc::close(open.proc_fd) == 0 {
                closed_any = true;
            }
        }
        if !closed_any {
            return true;
        }
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
unsafe fn close_listed() -> bool {
    false
}

/// The leader of one tree, owned from the moment the operating system created
/// it. Dropping an unreaped leader ends it.
///
/// `start_kill` acts only while the leader is unreaped, because its id can be
/// reused after the reap. The supervisor takes the child with [`Leader::take_child`]
/// to reap it.
pub(crate) struct Leader {
    pid: u32,
    child: Option<StdChild>,
    pub(crate) stdin: Option<ChildStdin>,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
}

impl Leader {
    pub(crate) fn new(child: StdChild) -> Self {
        Self {
            pid: child.id(),
            child: Some(child),
            stdin: None,
            stdout: None,
            stderr: None,
        }
    }

    /// The leader's process id, known from creation on.
    pub(crate) fn id(&self) -> Option<u32> {
        Some(self.pid)
    }

    /// Converts the leader's pipes for the runtime. A failure leaves the leader
    /// owned; the caller ends the tree through it.
    pub(crate) fn attach_pipes(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(gate) = ATTACH_FAULT.with(|fault| fault.borrow_mut().take()) {
            // The provider must have started before the failure is injected.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !gate.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(gate.exists(), "the provider never reached its start marker");
            return Err(io::Error::other("injected pipe attachment failure after creation"));
        }
        let Some(child) = self.child.as_mut() else {
            return Err(io::Error::other("the leader was already taken for its reap"));
        };
        if let Some(stdin) = child.stdin.take() {
            self.stdin = Some(ChildStdin::from_std(stdin)?);
        }
        if let Some(stdout) = child.stdout.take() {
            self.stdout = Some(ChildStdout::from_std(stdout)?);
        }
        if let Some(stderr) = child.stderr.take() {
            self.stderr = Some(ChildStderr::from_std(stderr)?);
        }
        Ok(())
    }

    /// Ends the leader while it is unreaped. Once taken for its reap it is a
    /// no-op: the supervisor then observes the tree instead of signalling it.
    pub(crate) fn start_kill(&mut self) -> io::Result<()> {
        match self.child.as_mut() {
            Some(child) => child.kill(),
            None => Ok(()),
        }
    }

    /// Moves the child out so the supervisor can reap it. After this, the leader
    /// cannot signal it.
    pub(crate) fn take_child(&mut self) -> Option<StdChild> {
        self.child.take()
    }

    /// Observes the leader without reaping it, as the wait fixtures need.
    #[cfg(all(test, unix))]
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Err(io::Error::other("the leader was already taken for its reap")),
        }
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        // Dropping an owner ends its leader, as kill-on-drop did for the tokio
        // child. shortcut: an unreaped leader dropped here stays a zombie until
        // this process exits, because a blocking reap is unsafe in drop; a reap
        // on the supervisor path has no such limit. A failed kill cannot be
        // reported from drop, so its result is discarded here only.
        let _ = self.start_kill();
    }
}

/// Starts the reap of a leader on a blocking thread. Call it only after the
/// leader has exited, which the supervisor observes first, so the wait returns
/// at once.
pub(crate) fn reap(mut child: StdChild) -> tokio::task::JoinHandle<io::Result<ExitStatus>> {
    tokio::task::spawn_blocking(move || child.wait())
}

/// The status of a reap started by [`reap`]. It borrows the handle, so a poll
/// that is cancelled leaves the reap in place for the next poll.
pub(crate) async fn reaped(handle: &mut tokio::task::JoinHandle<io::Result<ExitStatus>>) -> io::Result<ExitStatus> {
    handle.await.map_err(io::Error::other).and_then(|status| status)
}

#[cfg(test)]
thread_local! {
    /// Test seam: the next pipe attachment waits until the path exists, then
    /// fails. The wait proves the provider started before the failure.
    pub(crate) static ATTACH_FAULT: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Why [`start`] did not return a running, owned child.
///
/// `NotCreated` proves that no process was executed. `Created` means a process
/// exists that is not yet owned by a running supervisor (a leader whose pipes
/// could not be attached, or on Windows a suspended leader whose assignment or
/// resume failed). It carries that leader and its kernel, so the caller can end
/// the tree and confirm it. A `Created` failure never claims that nothing is
/// running.
pub(crate) enum StartError {
    NotCreated(io::Error),
    Created {
        error: io::Error,
        child: Leader,
        kernel: Arc<dyn Kernel>,
    },
}

impl std::fmt::Debug for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCreated(error) => f.debug_tuple("NotCreated").field(error).finish(),
            Self::Created { error, .. } => f.debug_struct("Created").field("error", error).finish_non_exhaustive(),
        }
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCreated(error) => write!(f, "{error}"),
            Self::Created { error, .. } => write!(f, "{error}"),
        }
    }
}

impl From<StartError> for io::Error {
    fn from(error: StartError) -> Self {
        match error {
            StartError::NotCreated(error) => error,
            StartError::Created { error, .. } => error,
        }
    }
}

/// The process calls of a Unix leader's group.
#[cfg(unix)]
pub(crate) struct SystemKernel;

#[cfg(unix)]
impl Kernel for SystemKernel {
    fn leader_waiter(self: Arc<Self>, pid: u32) -> Box<dyn LeaderWait> {
        Box::new(UnixLeader(pid))
    }

    fn kill_group(&self, pid: u32) -> Result<(), String> {
        // Safety: callers signal only a group whose leader is still unreaped
        // (see `Group`), so the group id still belongs to this process.
        if unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(format!("killpg: {error}"))
        }
    }

    fn group_present(&self, pid: u32) -> Result<bool, String> {
        // Safety: signal 0 delivers nothing; it only tests for members.
        if unsafe { libc::killpg(pid as libc::pid_t, 0) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(format!("probing the process group: {error}"))
        }
    }
}

/// The Unix leader wait. It holds only the pid, so it owns no tree resource.
/// The `waitid` call has no timeout; see `leader_exited` for what that means.
#[cfg(unix)]
struct UnixLeader(u32);

#[cfg(unix)]
impl LeaderWait for UnixLeader {
    fn wait_slice(&mut self) -> WaitOutcome {
        let pid = self.0;
        // Safety: `siginfo_t` is plain data and `waitid` fills it in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if status == 0 {
            return WaitOutcome::Exited;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINTR) {
            WaitOutcome::Interrupted
        } else {
            WaitOutcome::Failed(format!("waitid: {error}"))
        }
    }
}

/// Stand-in on platforms without a tree kernel. It can never confirm emptiness.
#[cfg(not(any(unix, windows)))]
pub(crate) struct SystemKernel;

#[cfg(not(any(unix, windows)))]
impl Kernel for SystemKernel {
    fn leader_waiter(self: Arc<Self>, _pid: u32) -> Box<dyn LeaderWait> {
        Box::new(ExitedLeader)
    }

    fn kill_group(&self, _pid: u32) -> Result<(), String> {
        Ok(())
    }

    fn group_present(&self, _pid: u32) -> Result<bool, String> {
        Err("no process group is observable on this platform".into())
    }
}

/// The waiter of the stand-in kernel, which never reports a live leader.
#[cfg(not(any(unix, windows)))]
struct ExitedLeader;

#[cfg(not(any(unix, windows)))]
impl LeaderWait for ExitedLeader {
    fn wait_slice(&mut self) -> WaitOutcome {
        WaitOutcome::Exited
    }
}

/// One child's tree as supervision knows it: the single authority over it.
///
/// A tree is signalled only while its leader is unreaped, unless its kernel
/// names it by a handle ([`Kernel::signals_after_reap`]), and only while no
/// earlier wait failed to observe the leader. Otherwise it is observed only, and
/// the result of [`Group::confirm`] is the only termination evidence. Dropping
/// an unreaped group ends the tree, so cancellation cannot leave it running.
pub(crate) struct Group {
    kernel: Arc<dyn Kernel>,
    pid: Option<u32>,
    trusted: bool,
    reaped: bool,
    /// The reason the tree's ownership was lost. Permanent.
    failure: Option<String>,
    /// The reason the latest signal failed. Cleared by a later successful signal,
    /// so a retried end can recover.
    signal_failure: Option<String>,
    /// Whether [`Group::confirm`] has observed the tree empty. Nothing is ended
    /// after that, not even on drop.
    observed_empty: bool,
    /// The latest failed signal to the leader itself. It names the reason of an
    /// unconfirmed end and never changes whether the tree is confirmed.
    leader_kill_failure: Option<String>,
    /// A failed leader wait that can be recovered through a stable kernel
    /// handle, such as a Windows Job Object. It is included only if the later
    /// Job observation remains unconfirmed.
    leader_wait_failure: Option<String>,
}

impl Group {
    pub(crate) fn new(kernel: Arc<dyn Kernel>, pid: Option<u32>) -> Self {
        let mut group = Self {
            kernel,
            pid,
            trusted: true,
            reaped: false,
            failure: None,
            signal_failure: None,
            observed_empty: false,
            leader_kill_failure: None,
            leader_wait_failure: None,
        };
        if pid.is_none() {
            group.distrust("the child's process id is unknown".into());
        }
        group
    }

    /// Ends the tree's remaining processes, if its ownership still holds.
    /// After the reap, only a kernel that names the tree by a handle may signal.
    pub(crate) fn signal(&mut self) {
        let Some(pid) = self.pid else { return };
        if !self.trusted || (self.reaped && !self.kernel.signals_after_reap()) {
            return;
        }
        self.signal_failure = self.kernel.kill_group(pid).err();
    }

    /// Records that the tree's ownership can no longer be verified, so it is
    /// never signalled again.
    pub(crate) fn distrust(&mut self, reason: String) {
        use std::io::Write as _;
        let announce = self.trusted.then(|| distrust_line(self.pid, &reason));
        // State first: a failed diagnostic write must never leave the tree trusted.
        self.trusted = false;
        self.failure.get_or_insert(reason);
        if let Some(line) = announce {
            // Printed now: the exit report is withheld until the leader exits.
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }

    /// Handles a failed leader wait according to the identity the kernel owns.
    /// A numeric Unix group cannot safely be signalled after an unverified wait;
    /// a Windows Job Object remains a stable handle and can still be terminated
    /// and observed without relying on the leader's numeric identity.
    pub(crate) fn leader_wait_failed(&mut self, reason: String) {
        if self.kernel.signals_after_reap() {
            self.leader_wait_failure = Some(reason);
        } else {
            self.distrust(reason);
        }
    }

    /// Retries through a stable handle after the leader's wait or reap failed.
    /// Numeric process groups are never signalled after their leader is reaped.
    pub(crate) fn signal_after_wait_failure(&mut self) {
        if self.leader_wait_failure.is_some() && self.kernel.signals_after_reap() {
            self.signal();
        }
    }

    /// Marks the leader reaped. From here on the tree is observed only, unless
    /// its kernel allows signals after the reap.
    pub(crate) fn reaped(&mut self) {
        self.reaped = true;
    }

    /// Records the result of a signal to the leader itself. A leader that has
    /// already ended (`ESRCH`) is not a failure. Any other failure is kept as the
    /// reason of an unconfirmed end; it does not change whether the tree is
    /// confirmed, which still rests on the group observation.
    pub(crate) fn note_leader_kill(&mut self, result: std::io::Result<()>) {
        if let Err(error) = result {
            if !leader_already_ended(&error) {
                self.leader_kill_failure = Some(format!("the leader could not be signalled: {error}"));
            }
        }
    }

    /// Confirms the tree empty after the leader has been reaped. Never signals.
    /// A failed leader signal only names the reason of an unconfirmed end.
    pub(crate) async fn confirm(&mut self, bound: Duration) -> TreeEnd {
        match self.confirm_tree(bound).await {
            TreeEnd::Unconfirmed(reason) => match self.leader_kill_failure.as_ref() {
                Some(leader) => TreeEnd::Unconfirmed(format!("{leader}; {reason}")),
                None => TreeEnd::Unconfirmed(reason),
            },
            end => end,
        }
    }

    /// The observation behind [`Group::confirm`].
    ///
    /// A failed earlier signal does not prevent confirmation: the group is then
    /// observed like any other, and an observed absence confirms it. Lost
    /// ownership does prevent it, because a later observation could then concern
    /// a group that is not the one this owner started.
    async fn confirm_tree(&mut self, bound: Duration) -> TreeEnd {
        // The first reason: a failed signal is recorded before any later
        // ownership loss, and a distrusted tree is never observed as ours.
        if let Some(reason) = self.failure.as_ref() {
            return TreeEnd::Unconfirmed(self.signal_failure.clone().unwrap_or_else(|| reason.clone()));
        }
        let Some(pid) = self.pid else {
            return TreeEnd::Unconfirmed("the child's process id is unknown".into());
        };
        let end = confirm_group_empty(self.kernel.as_ref(), pid, bound).await;
        self.observed_empty = end == TreeEnd::Confirmed;
        let end = match (end, self.signal_failure.as_ref()) {
            // The failed signal stays in the reason, so the diagnostic is kept.
            (TreeEnd::Unconfirmed(observation), Some(failed)) => {
                TreeEnd::Unconfirmed(format!("{failed}; {observation}"))
            }
            (end, _) => end,
        };
        match (end, self.leader_wait_failure.as_ref()) {
            (TreeEnd::Unconfirmed(observation), Some(failed)) => {
                TreeEnd::Unconfirmed(format!("{failed}; {observation}"))
            }
            (end, _) => end,
        }
    }

    /// Ends the tree, reaps the leader, then confirms it empty.
    #[cfg(test)]
    pub(crate) async fn terminate(&mut self, child: &mut Leader) -> TreeEnd {
        self.signal();
        self.note_leader_kill(child.start_kill());
        let Some(std_child) = child.take_child() else {
            return TreeEnd::Unconfirmed("the leader was already taken for its reap".into());
        };
        if let Err(error) = reaped(&mut reap(std_child)).await {
            return TreeEnd::Unconfirmed(format!("the leader could not be reaped: {error}"));
        }
        self.reaped();
        self.confirm(CONFIRM_WAIT).await
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Cancellation while the leader is unreaped ends the tree. After the
        // reap, only a tree that was not observed empty is ended, and only where
        // its kernel allows it (for a Job Object, that ends its members).
        if !self.observed_empty {
            self.signal();
        }
    }
}

/// Whether a failed signal to the leader only means the leader had already
/// ended. Unix reports that as `ESRCH`. Elsewhere it is never assumed: the
/// failure is kept as the reason of an unconfirmed end, and confirmation still
/// rests on the group observation.
fn leader_already_ended(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// The diagnostic line for a tree that is no longer trusted. It names the tree and
/// the reason, and nothing from the child's output.
fn distrust_line(pid: Option<u32>, reason: &str) -> String {
    let tree = match pid {
        Some(pid) => format!("the tree of pid {pid}"),
        None => "a child without a process id".to_string(),
    };
    format!("[process-tree] {tree} is not trusted and will not be signalled: {reason}")
}

#[cfg(test)]
mod distrust_line_tests {
    use super::distrust_line;

    #[test]
    fn a_distrust_line_names_the_tree_and_the_reason() {
        assert_eq!(
            distrust_line(Some(4242), "waitid: Invalid argument (EINVAL)"),
            "[process-tree] the tree of pid 4242 is not trusted and will not be signalled: waitid: Invalid argument (EINVAL)"
        );
        assert!(distrust_line(None, "the child's process id is unknown").contains("without a process id"));
    }
}

/// Requests a supervisor understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Kill,
}

/// A reaped child and what became of its tree.
#[derive(Debug, Clone)]
pub(crate) struct Exit {
    /// None when the tree was recovered through a stable kernel handle but the
    /// leader's exit status could not be observed.
    pub status: Option<ExitStatus>,
    pub group: TreeEnd,
}

/// What a supervisor reports: `None` until the child is reaped or a stable
/// handle confirms the tree empty, then its tree outcome and optional leader
/// status. A missing status is never replaced with a fabricated exit code.
pub(crate) type ExitReport = Option<Result<Exit, String>>;

pub(crate) type RetainedResources = Arc<std::sync::Mutex<Option<Vec<Box<dyn Send>>>>>;

/// The handle to a live process tree's owner, which is provider-neutral.
///
/// The supervisor keeps the child and its `held` resources from the moment the
/// child exists until its tree is confirmed ended. A holder of this handle can
/// end the tree at any later time, including after the start that created it
/// failed. Cloning it does not clone the owner.
#[derive(Clone)]
pub(crate) struct ProcessAuthority {
    control: mpsc::UnboundedSender<Control>,
    exit: watch::Receiver<ExitReport>,
    retained: RetainedResources,
}

impl ProcessAuthority {
    pub(crate) fn new(control: mpsc::UnboundedSender<Control>, exit: watch::Receiver<ExitReport>) -> Self {
        Self {
            control,
            exit,
            retained: Arc::new(std::sync::Mutex::new(Some(Vec::new()))),
        }
    }

    pub(crate) fn retain_until_confirmed(&self, resource: Box<dyn Send>) -> bool {
        let mut retained = self.retained.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(resources) = retained.as_mut() else {
            return false;
        };
        resources.push(resource);
        true
    }

    pub(crate) fn retained_resources(&self) -> RetainedResources {
        self.retained.clone()
    }

    pub(crate) fn release_retained(resources: &std::sync::Mutex<Option<Vec<Box<dyn Send>>>>) {
        resources.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    }

    /// The supervisor's reports, from the current one on.
    pub(crate) fn exit_receiver(&self) -> watch::Receiver<ExitReport> {
        self.exit.clone()
    }

    /// Asks the supervisor to end the tree, without waiting for it.
    pub(crate) fn request_kill(&self) {
        // A supervisor that already finished has nothing left to end.
        let _ = self.control.send(Control::Kill);
    }

    /// Asks the supervisor to end the tree and waits until it confirms the end,
    /// for at most `bound`. `Ok` is positive evidence only: a confirmed report,
    /// either already present or produced by this request. Any other outcome is
    /// an unconfirmed end, and the owner keeps its resources.
    pub(crate) async fn end(&self, bound: Duration) -> Result<(), String> {
        let mut exit = self.exit_receiver();
        self.request_kill();
        let wait = async {
            exit.wait_for(|report| matches!(report, Some(Ok(Exit { group: TreeEnd::Confirmed, .. }))))
                .await
                .map(|_| ())
        };
        match tokio::time::timeout(bound, wait).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("the process supervisor stopped without confirming its tree ended".into()),
            Err(_) => Err(format!(
                "the process tree was not confirmed ended within {} seconds",
                bound.as_secs()
            )),
        }
    }
}

/// Polls the tree `pid` until it is observed empty, or `bound` elapses. Only
/// valid after the leader is reaped: no signal is sent, because the numeric id
/// may already be reissued to an unrelated group. `Confirmed` needs an observed
/// absence; any other outcome is `Unconfirmed` with its reason.
pub(crate) async fn confirm_group_empty(kernel: &dyn Kernel, pid: u32, bound: Duration) -> TreeEnd {
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        match kernel.group_present(pid) {
            Ok(false) => return TreeEnd::Confirmed,
            Ok(true) if tokio::time::Instant::now() >= deadline => {
                return TreeEnd::Unconfirmed(
                    "the process group still has members after its leader was reaped; \
                     its id is not signalled again"
                        .into(),
                );
            }
            Ok(true) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(reason) => return TreeEnd::Unconfirmed(reason),
        }
    }
}

/// Completes once the leader has exited, without reaping it. The caller then
/// ends the tree before the reap lets the id go.
///
/// The blocking wait is started by the returned future, once per child. It
/// holds only the leader's waiter, never the tree's resources, so it cannot keep
/// a Job Object alive. Interrupted and timed-out slices are repeated inside that
/// one blocking task.
///
/// Dropping the future stops the wait after its current slice. Unix waits have no
/// slice bound, so a Unix wait ends only when the leader exits.
///
/// Resolves to `Err` when the leader's state cannot be observed. The caller
/// applies the kernel's identity contract before deciding whether to signal.
pub(crate) fn leader_exited(
    kernel: Arc<dyn Kernel>,
    pid: Option<u32>,
    leader_waits: Arc<AtomicUsize>,
) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
    let waiter = match pid {
        Some(pid) => Ok(kernel.leader_waiter(pid)),
        None => Err("the child's process id is unknown".to_string()),
    };
    async move {
        let mut waiter = waiter?;
        leader_waits.fetch_add(1, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let _stop_on_drop = StopOnDrop(stop.clone());
        let waited = tokio::task::spawn_blocking(move || loop {
            if stop.load(Ordering::SeqCst) {
                return Err("the leader wait was stopped before the leader exited".to_string());
            }
            match waiter.wait_slice() {
                WaitOutcome::Exited => return Ok(()),
                WaitOutcome::Interrupted | WaitOutcome::TimedOut => continue,
                WaitOutcome::Failed(reason) => return Err(reason),
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(error) => Err(format!("the leader wait did not finish: {error}")),
        }
    }
}

/// Sets the flag its wait loop reads, when the owning future is dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[cfg(windows)]
pub(crate) mod windows {
    use super::{Kernel, Leader, LeaderWait, StartError, WaitOutcome};
    use std::io;
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use std::process::Child as StdChild;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::process::Command;
    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenThread, ResumeThread, WaitForSingleObject,
        CREATE_SUSPENDED, PROCESS_SYNCHRONIZE, THREAD_SUSPEND_RESUME,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };

    /// `taskkill` and spawned children must not open a console window.
    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// One leader wait slice. A blocked wait is stopped between slices, so a
    /// leader that never exits cannot hold its thread past the owner's drop.
    const LEADER_WAIT_SLICE_MS: u32 = 100;

    #[cfg(test)]
    thread_local! {
        /// Test seam: the next leader duplication fails.
        pub(super) static DUPLICATE_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Test seam: the end of a suspended leader whose duplication failed is
        /// reported as failed.
        pub(super) static END_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(test)]
    pub(crate) static WAIT_FAULT_PID: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(0);
    #[cfg(test)]
    pub(crate) static TERMINATE_FAULT_PID: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(0);
    #[cfg(test)]
    pub(crate) static TERMINATE_FAULTS_REMAINING: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    #[cfg(test)]
    pub(crate) struct TerminateFaultPid(pub(crate) u32);

    #[cfg(test)]
    impl Drop for TerminateFaultPid {
        fn drop(&mut self) {
            let _ = TERMINATE_FAULT_PID.compare_exchange(
                self.0,
                0,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            );
            TERMINATE_FAULTS_REMAINING.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Observes a leader whose duplicate could not be taken, by its process id.
    /// The child stays owned and unreaped, so the id still names it: Windows does
    /// not reissue a process id while a handle to its process object is open.
    /// Each slice opens a waitable handle and closes it again.
    ///
    /// A failed open or wait is not reported. A reported failure would make the
    /// supervisor reap a live suspended leader, and that reap never returns, which
    /// would leave later kill requests with no child to end. The failure is retried
    /// in the next slice instead, so the leader stays owned and killable.
    struct LeaderByPid(u32);

    impl LeaderWait for LeaderByPid {
        fn wait_slice(&mut self) -> WaitOutcome {
            // Safety: OpenProcess takes no pointers; the handle is closed by `Handle`.
            let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, self.0) };
            if process.is_null() {
                std::thread::sleep(Duration::from_millis(u64::from(LEADER_WAIT_SLICE_MS)));
                return WaitOutcome::TimedOut;
            }
            let handle = Handle(process);
            // Safety: `handle` is open and valid until it is dropped below.
            match unsafe { WaitForSingleObject(handle.0, LEADER_WAIT_SLICE_MS) } {
                WAIT_OBJECT_0 => WaitOutcome::Exited,
                WAIT_TIMEOUT => WaitOutcome::TimedOut,
                _ => {
                    std::thread::sleep(Duration::from_millis(u64::from(LEADER_WAIT_SLICE_MS)));
                    WaitOutcome::TimedOut
                }
            }
        }
    }

    /// A leader that was ended and reaped before any resume. Its exit is already
    /// observed, so the first slice reports it.
    struct LeaderExited;

    impl LeaderWait for LeaderExited {
        fn wait_slice(&mut self) -> WaitOutcome {
            WaitOutcome::Exited
        }
    }

    /// The leader process handle alone. It never refers to the job, so a wait
    /// that is still running cannot keep the job's kill-on-close from firing.
    struct JobLeader(Arc<Handle>, u32);

    impl LeaderWait for JobLeader {
        fn wait_slice(&mut self) -> WaitOutcome {
            #[cfg(test)]
            if WAIT_FAULT_PID
                .compare_exchange(self.1, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst)
                .is_ok()
            {
                return WaitOutcome::Failed("injected Windows leader wait failure".into());
            }
            // Safety: the handle is owned by this waiter and by the kernel's Arc,
            // so it stays open for the call.
            match unsafe { WaitForSingleObject(self.0 .0, LEADER_WAIT_SLICE_MS) } {
                WAIT_OBJECT_0 => WaitOutcome::Exited,
                WAIT_TIMEOUT => WaitOutcome::TimedOut,
                _ => WaitOutcome::Failed(format!(
                    "waiting for the leader: {}",
                    io::Error::last_os_error()
                )),
            }
        }
    }

    /// An owned kernel handle, closed exactly once.
    pub(super) struct Handle(HANDLE);

    // Safety: a kernel handle names an object that the calls made on it are
    // thread-safe for. The handle is closed only by `Drop`.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // Safety: `self.0` is closed once, here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// The tree's Job Object. Its members are ended when it is terminated, and
    /// when its last handle closes, with `KILL_ON_JOB_CLOSE`.
    struct Job(Handle);

    impl Job {
        fn new() -> io::Result<Self> {
            // Safety: null security attributes and name create an unnamed job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Owned from here, so an error below closes it.
            let job = Job(Handle(handle));
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // Safety: `limits` is the structure the information class names, and
            // its size is passed with it.
            let set = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Puts `process` in the job. Its children are then in the job too,
        /// including after `process` itself has exited.
        fn assign(&self, process: HANDLE) -> io::Result<()> {
            // Safety: both handles are valid for the duration of the call.
            if unsafe { AssignProcessToJobObject(self.0 .0, process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Processes currently in the job. Zero is positive evidence the job is
        /// empty: `ActiveProcesses` counts members that have not yet exited.
        fn active_processes(&self) -> io::Result<u32> {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            let mut returned = 0u32;
            // Safety: `info` is the structure the information class names, and
            // its size is passed with it.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0 .0,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    &mut returned,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info.ActiveProcesses)
        }

        /// Ends every process in the job.
        fn terminate(&self) -> io::Result<()> {
            // Safety: `self.0 .0` is a job handle this value owns.
            if unsafe { TerminateJobObject(self.0 .0, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    /// How the leader of a job can be observed.
    pub(super) enum LeaderState {
        /// A duplicate of the leader's process handle, waitable while owned.
        Duplicate(Arc<Handle>),
        /// Ended and reaped before any resume: its exit is already observed.
        ExitedBeforeResume,
        /// Neither a duplicate nor an observed exit exists.
        Unavailable,
    }

    /// The Windows tree kernel: the job, and how its leader is observed.
    pub(super) struct JobKernel {
        job: Job,
        leader: LeaderState,
    }

    impl Kernel for JobKernel {
        fn leader_waiter(self: Arc<Self>, pid: u32) -> Box<dyn LeaderWait> {
            match &self.leader {
                LeaderState::Duplicate(leader) => Box::new(JobLeader(leader.clone(), pid)),
                LeaderState::ExitedBeforeResume => Box::new(LeaderExited),
                LeaderState::Unavailable => Box::new(LeaderByPid(pid)),
            }
        }

        fn kill_group(&self, _pid: u32) -> Result<(), String> {
            #[cfg(test)]
            if TERMINATE_FAULT_PID.load(std::sync::atomic::Ordering::SeqCst) == _pid
                && TERMINATE_FAULTS_REMAINING
                    .fetch_update(
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                        |remaining| remaining.checked_sub(1),
                    )
                    .is_ok()
            {
                return Err("injected Job termination failure".into());
            }
            self.job
                .terminate()
                .map_err(|error| format!("terminating the job: {error}"))
        }

        fn group_present(&self, _pid: u32) -> Result<bool, String> {
            self.job
                .active_processes()
                .map(|count| count > 0)
                .map_err(|error| format!("querying the job: {error}"))
        }


        /// The job is named by its handle, which the OS does not reissue while
        /// it is open, so a termination that failed can be retried after the
        /// leader is reaped.
        fn signals_after_reap(&self) -> bool {
            true
        }
    }

    /// Starts `command` suspended, assigns it to a new job, and resumes it.
    ///
    /// The leader's duplicate is taken before the assignment and the resume. If
    /// it cannot be taken, the suspended leader is ended here, through its own
    /// handle, and never resumed (see `end_before_resume`).
    ///
    /// Nothing else is waited for here: a failure after the suspended spawn
    /// returns `StartError::Created` with the child and its job kernel, and the
    /// caller ends the tree through `Group`. A failed assignment leaves the
    /// leader outside the job, and a never-resumed leader has no descendants, so
    /// ending and reaping it is complete for that case; the job's observation
    /// after the reap then reads empty.
    #[allow(clippy::result_large_err)]
    pub(super) fn start(command: &mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError> {
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let job = Job::new().map_err(StartError::NotCreated)?;
        // The standard library creates the suspended process. Its Err proves
        // that no process was created; its Ok gives the handle and pid before
        // any later step can fail.
        let child = command.as_std_mut().spawn().map_err(StartError::NotCreated)?;
        let leader = child.as_raw_handle();
        let pid = child.id();
        let leader_copy = match duplicate(leader) {
            Ok(copy) => copy,
            Err(error) => return Err(end_before_resume(child, job, error)),
        };
        let mut leader_owner = Leader::new(child);
        // The pipes are attached after the resume, so a failure there leaves the
        // process in its job, where the job kernel can end it.
        let outcome = job
            .assign(leader as HANDLE)
            .and_then(|()| resume_threads(pid))
            .and_then(|()| leader_owner.attach_pipes());
        let kernel: Arc<dyn Kernel> = Arc::new(JobKernel {
            job,
            leader: LeaderState::Duplicate(Arc::new(leader_copy)),
        });
        match outcome {
            Ok(()) => Ok((leader_owner, kernel)),
            Err(error) => Err(StartError::Created {
                error,
                child: leader_owner,
                kernel,
            }),
        }
    }

    /// Ends a suspended leader whose duplicate could not be taken. It was never
    /// assigned or resumed, so it has no descendants. The end goes through the
    /// child's own handle, and the exit is observed before the leader is
    /// returned.
    ///
    /// If this end fails, the leader is returned unended and unobserved through
    /// its id (`LeaderState::Unavailable`). The owner keeps the child, so the
    /// supervisor's kill requests retry the end, and the tree is confirmed only
    /// once the leader's exit is observed and it is reaped. Native validation has
    /// not exercised this branch.
    fn end_before_resume(mut child: StdChild, job: Job, error: io::Error) -> StartError {
        #[cfg(test)]
        let ended = if END_FAULT.with(|fault| fault.replace(false)) {
            false
        } else {
            child.kill().and_then(|()| child.wait()).is_ok()
        };
        #[cfg(not(test))]
        let ended = child.kill().and_then(|()| child.wait()).is_ok();
        let kernel: Arc<dyn Kernel> = Arc::new(JobKernel {
            job,
            leader: if ended {
                LeaderState::ExitedBeforeResume
            } else {
                LeaderState::Unavailable
            },
        });
        StartError::Created {
            error: io::Error::new(
                error.kind(),
                format!(
                    "the leader's process handle could not be duplicated, so the suspended process was ended before it ran: {error}"
                ),
            ),
            child: Leader::new(child),
            kernel,
        }
    }

    /// A second handle to the process behind `handle`, with the single right
    /// needed to wait on it.
    fn duplicate(handle: RawHandle) -> io::Result<Handle> {
        #[cfg(test)]
        if DUPLICATE_FAULT.with(|fault| fault.replace(false)) {
            return Err(io::Error::other("injected duplication failure"));
        }
        let mut copy: HANDLE = std::ptr::null_mut();
        // Safety: the current-process pseudo handle is always valid, and on
        // success `copy` receives a handle the returned value owns.
        let ok = unsafe {
            let process = GetCurrentProcess();
            DuplicateHandle(
                process,
                handle as HANDLE,
                process,
                &mut copy,
                PROCESS_SYNCHRONIZE,
                0,
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Handle(copy))
    }

    /// Resumes every thread of the suspended process `pid`. A process created
    /// suspended has only its main thread, so this resumes that one thread.
    fn resume_threads(pid: u32) -> io::Result<()> {
        // Safety: a snapshot of all threads; closed below on every path.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let result = resume_listed(snapshot, pid);
        // Safety: `snapshot` is a handle this function opened and closes once.
        unsafe {
            CloseHandle(snapshot);
        }
        result
    }

    fn resume_listed(snapshot: HANDLE, pid: u32) -> io::Result<()> {
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = 0usize;
        // Safety: `entry` is sized as the API requires, and `snapshot` is open.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                resume_thread(entry.th32ThreadID)?;
                resumed += 1;
            }
            // Safety: as above.
            more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        if resumed == 0 {
            return Err(io::Error::other(
                "the suspended process has no thread to resume",
            ));
        }
        Ok(())
    }

    fn resume_thread(thread_id: u32) -> io::Result<()> {
        // Safety: opened with the single right needed; closed below.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Safety: `thread` is open and valid until it is closed below.
        let previous = unsafe { ResumeThread(thread) };
        unsafe {
            CloseHandle(thread);
        }
        if previous == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Runtime checks of the Windows tree on Windows. They run in the Windows test
/// job (`.github/workflows/ci.yml`, `updater-transport`), which builds this
/// crate's library test executable and runs the `process_tree` tests from it.
///
/// The fixture is that same executable, started with only `fixture_entry`
/// selected and a mode in the environment. No shell or `PATH` program is
/// involved, so every process tree here is deterministic.
#[cfg(all(test, windows))]
pub(crate) mod windows_tests {
    use super::{leader_exited, reap, reaped, start, Group, StartError, TreeEnd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    /// Which behaviour the fixture process takes.
    const MODE: &str = "SLASHIT_TREE_FIXTURE_MODE";
    /// The directory the fixture records pids in.
    const RECORD: &str = "SLASHIT_TREE_FIXTURE_RECORD";
    const ENTRY: &str = "process_tree::windows_tests::fixture_entry";

    /// The fixture. Does nothing unless a test started this executable with
    /// [`MODE`] set, so the ordinary test run passes it at once.
    #[test]
    fn fixture_entry() {
        let Ok(mode) = std::env::var(MODE) else {
            return;
        };
        let record = PathBuf::from(std::env::var_os(RECORD).expect("a record directory"));
        match mode.as_str() {
            // Starts a descendant that inherits this process's stdout and
            // stderr, then leaves at once with the descendant still running.
            "exit_leaving_descendant" => {
                record_pid(&record, "leader", std::process::id());
                start_descendant(&record);
            }
            "sleep_with_descendant" => {
                record_pid(&record, "leader", std::process::id());
                start_descendant(&record);
                sleep_forever();
            }
            "hold_then_exit" => {
                record_pid(&record, "leader", std::process::id());
                start_descendant(&record);
                while !record.join("exit").exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "sleep_forever" => sleep_forever(),
            other => panic!("unknown fixture mode {other}"),
        }
    }

    fn sleep_forever() -> ! {
        loop {
            std::thread::sleep(Duration::from_secs(600));
        }
    }

    /// Starts a descendant that inherits this process's handles, and records
    /// its pid. Written beside the target and renamed, so a reader never sees
    /// a partial number.
    ///
    /// The descendant is left running on purpose: whether the tree ends it is
    /// what the test checks. Its handle is forgotten, not waited on, because
    /// waiting would never return.
    fn start_descendant(record: &Path) {
        let child = fixture_command("sleep_forever", record)
            .spawn()
            .expect("start the descendant");
        record_pid(record, "descendant", child.id());
        std::mem::forget(child);
    }

    fn record_pid(record: &Path, name: &str, pid: u32) {
        let temp = record.join(format!("{name}.tmp"));
        std::fs::write(&temp, pid.to_string()).expect("write a pid");
        std::fs::rename(temp, record.join(name)).expect("publish a pid");
    }

    /// The fixture as a standard command. Its stdio is inherited, so whatever
    /// starts it decides where its output goes.
    pub(crate) fn fixture_command(mode: &str, record: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().expect("test exe"));
        command
            .args(["--exact", ENTRY, "--nocapture", "--test-threads=1"])
            .env(MODE, mode)
            .env(RECORD, record);
        command
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture {
                dir: tempfile::tempdir().expect("tempdir"),
            }
        }

        /// The fixture as an owned run's command: piped output, no stdin.
        fn command(&self, mode: &str) -> tokio::process::Command {
            let mut command = tokio::process::Command::from(fixture_command(mode, self.dir.path()));
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            command
        }

        /// The pid the fixture recorded as `name`, once it has started.
        async fn recorded(&self, name: &str) -> u32 {
            for _ in 0..400 {
                let text = std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the fixture never recorded {name}");
        }
    }

    /// A failed duplication of the leader's handle leaves the suspended leader
    /// owned and already observed exited, so the leader wait resolves at once
    /// instead of distrusting the tree. The end is then confirmed after the
    /// reap, by the job, which never had a member.
    #[tokio::test]
    async fn a_failed_duplication_ends_the_suspended_leader_before_it_runs() {
        let fixture = Fixture::new();
        let mut command = fixture.command("sleep_with_descendant");
        super::windows::DUPLICATE_FAULT.with(|fault| fault.set(true));
        let Err(StartError::Created { error, child, kernel }) = start(&mut command) else {
            panic!("a failed duplication must keep the created leader owned");
        };
        assert!(error.to_string().contains("could not be duplicated"), "{error}");

        let observed = tokio::time::timeout(
            Duration::from_secs(5),
            leader_exited(kernel.clone(), child.id(), Arc::new(AtomicUsize::new(0))),
        )
        .await
        .expect("the ended leader's exit is observed without waiting");
        assert_eq!(observed, Ok(()), "an unobservable leader would distrust the tree");

        let mut child = child;
        let mut group = Group::new(kernel, child.id());
        assert_eq!(group.terminate(&mut child).await, TreeEnd::Confirmed);
    }

    /// When the duplication and the end of a suspended leader both fail, the
    /// leader stays owned and unreaped. Its id is observed without a reap: a live
    /// suspended leader is never reported exited, a later kill still ends it, and
    /// only that observed exit leads to confirmation.
    #[tokio::test]
    async fn a_suspended_leader_whose_end_also_fails_stays_owned_and_killable() {
        let fixture = Fixture::new();
        let mut command = fixture.command("sleep_with_descendant");
        super::windows::DUPLICATE_FAULT.with(|fault| fault.set(true));
        super::windows::END_FAULT.with(|fault| fault.set(true));
        let Err(StartError::Created { error, child, kernel }) = start(&mut command) else {
            panic!("a failed duplication must keep the created leader owned");
        };
        assert!(error.to_string().contains("could not be duplicated"), "{error}");
        let mut child = child;
        let pid = child.id();

        let mut observed = Box::pin(leader_exited(kernel.clone(), pid, Arc::new(AtomicUsize::new(0))));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), observed.as_mut()).await.is_err(),
            "a live suspended leader must not be reported exited"
        );

        child.start_kill().expect("the retried end of the suspended leader");
        let exit = tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .expect("the killed leader's exit is observed");
        assert_eq!(exit, Ok(()));

        let mut group = Group::new(kernel, pid);
        assert_eq!(group.terminate(&mut child).await, TreeEnd::Confirmed);
    }

    /// Runs the fixture the way `queue::coderabbit::run_review` does: its
    /// output is drained while the leader's exit is awaited, and the tree is
    /// ended once the leader has exited. `stop` ends the run early through the
    /// path a timeout or cancellation takes. Returns whether the run completed.
    async fn run_until(
        mut command: tokio::process::Command,
        stop: impl std::future::Future<Output = ()>,
    ) -> bool {
        let (mut child, kernel) = start(&mut command).expect("spawn an owned tree");
        let pid = child.id();
        let mut group = Group::new(kernel.clone(), pid);
        let mut out = child.stdout.take().expect("stdout");
        let mut err = child.stderr.take().expect("stderr");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let completed = {
            let group = &mut group;
            let drain =
                async { tokio::join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr)) };
            let end_group = async {
                let _ = leader_exited(kernel, pid, Arc::new(AtomicUsize::new(0))).await;
                group.signal();
            };
            tokio::select! {
                biased;
                _ = stop => false,
                _ = async { tokio::join!(drain, end_group) } => true,
            }
        };

        if !completed {
            let _ = group.terminate(&mut child).await;
            return false;
        }
        reaped(&mut reap(child.take_child().expect("the leader is unreaped")))
            .await
            .expect("the leader's exit status");
        group.reaped();
        true
    }

    /// Keeps the tested process identity stable so a reused pid cannot satisfy
    /// a post-termination assertion.
    pub(crate) struct ProcessProbe(HANDLE);

    impl ProcessProbe {
        pub(crate) fn new(pid: u32) -> Self {
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!handle.is_null(), "opening pid {pid} for a probe: {}", std::io::Error::last_os_error());
            Self(handle)
        }

        /// A terminated process remains signalled through its stable handle.
        pub(crate) fn is_running(&self) -> bool {
            let state = unsafe { WaitForSingleObject(self.0, 0) };
            assert!(
                state == WAIT_TIMEOUT || state == WAIT_OBJECT_0,
                "probing a process handle failed with {state}"
            );
            state == WAIT_TIMEOUT
        }

        pub(crate) fn wait_until_stopped(&self, bound: Duration) -> bool {
            let milliseconds = bound.as_millis().min(u32::MAX as u128) as u32;
            let state = unsafe { WaitForSingleObject(self.0, milliseconds) };
            assert!(
                state == WAIT_TIMEOUT || state == WAIT_OBJECT_0,
                "waiting for a process handle failed with {state}"
            );
            state == WAIT_OBJECT_0
        }
    }

    impl Drop for ProcessProbe {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Whether the process `pid` is still running. A process that has exited
    /// but is not yet reclaimed by its last handle counts as stopped.
    pub(crate) fn is_running(pid: u32) -> bool {
        const ERROR_INVALID_PARAMETER: i32 = 87;
        match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) } {
            handle if !handle.is_null() => {
                let probe = ProcessProbe(handle);
                probe.is_running()
            }
            _ => {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(ERROR_INVALID_PARAMETER),
                    "opening pid {pid} for a probe"
                );
                false
            }
        }
    }

    async fn wait_until_stopped(pids: &[u32]) -> bool {
        for _ in 0..400 {
            if pids.iter().all(|pid| !is_running(*pid)) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// A process the run never started. It must survive every cleanup below.
    struct Unrelated(std::process::Child);

    impl Unrelated {
        fn start(fixture: &Fixture) -> Self {
            let mut command = fixture_command("sleep_forever", fixture.dir.path());
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            Unrelated(command.spawn().expect("start an unrelated process"))
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Unrelated {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test]
    async fn a_leader_that_exits_first_completes_and_ends_its_descendant() {
        let fixture = Fixture::new();
        let unrelated = Unrelated::start(&fixture);
        let completed = tokio::time::timeout(
            Duration::from_secs(60),
            run_until(
                fixture.command("exit_leaving_descendant"),
                std::future::pending(),
            ),
        )
        .await
        .expect("a descendant kept the inherited pipes open");

        assert!(completed);
        let (leader, descendant) = (
            fixture.recorded("leader").await,
            fixture.recorded("descendant").await,
        );
        assert!(wait_until_stopped(&[leader, descendant]).await);
        assert!(
            is_running(unrelated.pid()),
            "an unrelated process was ended"
        );
    }

    #[tokio::test]
    async fn a_timed_out_run_ends_the_whole_tree() {
        let fixture = Fixture::new();
        let unrelated = Unrelated::start(&fixture);
        let completed = run_until(
            fixture.command("sleep_with_descendant"),
            tokio::time::sleep(Duration::from_secs(2)),
        )
        .await;

        assert!(!completed);
        let (leader, descendant) = (
            fixture.recorded("leader").await,
            fixture.recorded("descendant").await,
        );
        assert!(wait_until_stopped(&[leader, descendant]).await);
        assert!(
            is_running(unrelated.pid()),
            "an unrelated process was ended"
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_ends_the_whole_tree() {
        let fixture = Fixture::new();
        let unrelated = Unrelated::start(&fixture);
        let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
        let (completed, (leader, descendant)) = tokio::join!(
            run_until(fixture.command("sleep_with_descendant"), async {
                let _ = cancelled.await;
            }),
            async {
                let ids = (
                    fixture.recorded("leader").await,
                    fixture.recorded("descendant").await,
                );
                cancel.send(()).expect("the run is still waiting");
                ids
            }
        );

        assert!(!completed);
        assert!(wait_until_stopped(&[leader, descendant]).await);
        assert!(
            is_running(unrelated.pid()),
            "an unrelated process was ended"
        );
    }

    #[tokio::test]
    async fn dropping_the_group_ends_the_whole_tree() {
        let fixture = Fixture::new();
        let unrelated = Unrelated::start(&fixture);
        let mut command = fixture.command("sleep_with_descendant");
        let (mut child, kernel) = start(&mut command).expect("spawn an owned tree");
        let group = Group::new(kernel, child.id());
        let (leader, descendant) = (
            fixture.recorded("leader").await,
            fixture.recorded("descendant").await,
        );

        drop(group);
        assert!(wait_until_stopped(&[leader, descendant]).await);
        assert!(
            is_running(unrelated.pid()),
            "an unrelated process was ended"
        );
        // The leader was never reaped by the group; reap it now.
        child.start_kill();
        if let Some(std_child) = child.take_child() {
            let _ = reaped(&mut reap(std_child)).await;
        }
    }
}

#[cfg(all(test, unix))]
mod lifeline_tests {
    use super::*;
    use std::io::Read as _;
    use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    fn group_exists(pgid: libc::pid_t) -> bool {
        // Safety: signal 0 only asks whether the group has a member.
        unsafe { libc::killpg(pgid, 0) == 0 }
    }

    #[test]
    fn a_failed_exec_after_the_hook_leaves_no_watcher() {
        let mut command = Command::new("/nonexistent/slashit-lifecycle-program");
        let lifeline = end_with_this_process(&mut command).unwrap();
        // Control: hooks run in order, so this one reports only after the
        // watcher was forked successfully.
        let (mut reported, report) = io::pipe().unwrap();
        // Safety: `getpgrp` and `write` are async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                let group = libc::getpgrp().to_ne_bytes();
                match libc::write(report.as_raw_fd(), group.as_ptr().cast(), group.len()) {
                    n if n == group.len() as isize => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            });
        }
        // Stands for a copy held by a concurrently forked process.
        let _copy = lifeline.0.try_clone().unwrap();

        match start(&mut command) {
            Err(StartError::NotCreated(error)) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
            _ => panic!("the exec must fail"),
        }
        drop(command);
        let mut group = [0; std::mem::size_of::<libc::pid_t>()];
        reported.read_exact(&mut group).unwrap();
        let group = libc::pid_t::from_ne_bytes(group);
        assert!(group_exists(group), "the hook's watcher is what keeps the group");

        drop(lifeline);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while group_exists(group) {
            assert!(std::time::Instant::now() < deadline, "the watcher outlived the failed spawn");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Puts a duplicate of `fd` at or above `from`, closed by an exec.
    fn duplicate_at(fd: &impl AsRawFd, from: libc::c_int) -> OwnedFd {
        // Safety: duplicates an open descriptor and takes the result.
        unsafe {
            let high = libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, from);
            assert!(high >= from, "{}", io::Error::last_os_error());
            OwnedFd::from_raw_fd(high)
        }
    }

    /// A child of this test's own, ended and reaped however the test ends.
    struct Reaped(std::process::Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                // Safety: ends only the group this test's own unreaped child leads.
                unsafe { libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL) };
            }
            let _ = self.0.wait();
        }
    }

    /// Whether every write end of `reader`'s pipe closes within the bound.
    fn reaches_eof(reader: &mut io::PipeReader) -> bool {
        let mut poll = libc::pollfd { fd: reader.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // Safety: one valid `pollfd`.
        if unsafe { libc::poll(&mut poll, 1, 10_000) } != 1 {
            return false;
        }
        matches!(reader.read(&mut [0]), Ok(0))
    }

    /// The watcher closes an unrelated inherited descriptor above the limit
    /// in force when it starts, and still ends its group on the writer's EOF
    /// alone, as when SlashIt dies. With and without `close_range`.
    #[test]
    fn the_watcher_closes_high_descriptors_and_ends_its_group_on_eof() {
        for close_range in [true, false] {
            // Above the lowered limit below, and within the 256 macOS starts with.
            const HIGH: libc::c_int = 200;
            let (reader, writer) = io::pipe().unwrap();
            let writer_high = duplicate_at(&writer, HIGH);
            drop(writer);
            let (mut unrelated, held) = io::pipe().unwrap();
            let held_high = duplicate_at(&held, HIGH);
            drop(held);

            let mut command = Command::new("sleep");
            command.arg("30");
            // Safety: `getrlimit` and `setrlimit` are async-signal-safe and
            // change only the forked child.
            unsafe {
                command.pre_exec(|| {
                    let mut limit: libc::rlimit = std::mem::zeroed();
                    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    limit.rlim_cur = 64;
                    match libc::setrlimit(libc::RLIMIT_NOFILE, &limit) {
                        0 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    }
                });
            }
            fork_watcher_on_spawn(&mut command, reader, close_range);
            let mut child = Reaped(command.as_std_mut().process_group(0).spawn().unwrap());
            drop(held_high);
            assert!(reaches_eof(&mut unrelated), "the watcher kept it (close_range: {close_range})");
            assert!(child.0.try_wait().unwrap().is_none(), "the program runs under the watcher");

            drop(writer_high);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                assert!(std::time::Instant::now() < deadline, "the watcher never saw EOF");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::{start, Group, TreeEnd};
    use std::time::Duration;

    #[tokio::test]
    async fn terminate_confirms_an_empty_group_including_a_descendant() {
        let mut command = tokio::process::Command::new("sh");
        // The shell leaves a background descendant in the group and waits on
        // a child, so the leader is not the only member.
        command.args(["-c", "sleep 600 & sleep 600"]);
        command.stdin(std::process::Stdio::null());
        command.stdout(std::process::Stdio::null());
        command.stderr(std::process::Stdio::null());
        let (mut child, kernel) = start(&mut command).expect("spawn an owned tree");
        let mut group = Group::new(kernel, child.id());
        tokio::time::sleep(Duration::from_millis(200)).await;

        let end = group.terminate(&mut child).await;

        assert_eq!(end, TreeEnd::Confirmed);
    }
}

/// Real subprocesses with an injected first group signal failure. The signal is
/// never delivered, so the group ends or survives on its own, and the test shows
/// what the reap-then-observe path concludes from that.
#[cfg(all(test, unix))]
pub(crate) mod unix_signal_fault_tests {
    use super::{leader_exited, reap, reaped, start, Group, Kernel, LeaderWait, SystemKernel, TreeEnd};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    use std::time::Duration;

    /// The real Unix kernel, except that its first group signal fails.
    pub(crate) struct FirstSignalFails {
        pub(crate) signals: AtomicUsize,
    }

    impl Kernel for FirstSignalFails {
        fn leader_waiter(self: Arc<Self>, pid: u32) -> Box<dyn LeaderWait> {
            Arc::new(SystemKernel).leader_waiter(pid)
        }

        fn kill_group(&self, pid: u32) -> Result<(), String> {
            if self.signals.fetch_add(1, SeqCst) == 0 {
                return Err("injected signal failure (EPERM)".into());
            }
            SystemKernel.kill_group(pid)
        }

        fn group_present(&self, pid: u32) -> Result<bool, String> {
            SystemKernel.group_present(pid)
        }
    }

    /// Starts `sh -c` with `script` as a real owned tree, waits for its leader
    /// to exit, makes the injected signal, then reaps the leader. Returns the
    /// group (after the reap), the kernel's signal counter, and the leader's id.
    async fn exit_and_reap(script: &str) -> (Group, Arc<FirstSignalFails>, u32) {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", script]);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let (mut child, _) = start(&mut command).expect("spawn an owned tree");
        let pid = child.id().expect("the leader id is known");
        let kernel = Arc::new(FirstSignalFails { signals: AtomicUsize::new(0) });
        let as_kernel: Arc<dyn Kernel> = kernel.clone();
        leader_exited(as_kernel.clone(), Some(pid), Arc::new(AtomicUsize::new(0)))
            .await
            .expect("the leader exits");
        let mut group = Group::new(as_kernel, Some(pid));
        group.signal();
        let status = reaped(&mut reap(child.take_child().expect("the leader is not yet reaped")))
            .await
            .expect("the leader is reaped");
        assert!(status.success());
        group.reaped();
        (group, kernel, pid)
    }

    #[tokio::test]
    async fn a_failed_signal_is_confirmed_once_the_real_group_empties_by_itself() {
        // The leader exits at once; its background sleep stays in the group for
        // about one second and then ends without any signal from us.
        let (mut group, kernel, _) = exit_and_reap("sleep 1 & exit 0").await;

        let end = group.confirm(Duration::from_secs(20)).await;

        assert_eq!(end, TreeEnd::Confirmed);
        assert_eq!(kernel.signals.load(SeqCst), 1, "no signal was sent after the reap");
    }

    #[tokio::test]
    async fn a_failed_signal_with_a_surviving_real_group_stays_unconfirmed() {
        let (mut group, kernel, pid) = exit_and_reap("sleep 600 & exit 0").await;

        let end = group.confirm(Duration::from_millis(300)).await;

        assert!(
            matches!(&end, TreeEnd::Unconfirmed(r) if r.starts_with("injected signal failure") && r.contains("not signalled again")),
            "{end:?}"
        );
        assert_eq!(kernel.signals.load(SeqCst), 1, "the surviving group was not signalled after the reap");
        // Test cleanup. The leader is reaped, so this runs in the same test, before
        // any other process can take the numeric id.
        // Safety: the group was created by this test and its id is still ours.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
}

/// A leader wait that never ends on its own. Dropping the future that started it
/// must stop the blocking wait, so a leader that never exits cannot pin a thread.
#[cfg(test)]
mod leader_wait_tests {
    use super::{leader_exited, Kernel, LeaderWait, WaitOutcome};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    struct NeverExits {
        slices: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for NeverExits {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl LeaderWait for NeverExits {
        fn wait_slice(&mut self) -> WaitOutcome {
            self.slices.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1));
            WaitOutcome::TimedOut
        }
    }

    struct Stubborn {
        slices: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl Kernel for Stubborn {
        fn leader_waiter(self: Arc<Self>, _pid: u32) -> Box<dyn LeaderWait> {
            Box::new(NeverExits {
                slices: self.slices.clone(),
                dropped: self.dropped.clone(),
            })
        }

        fn kill_group(&self, _pid: u32) -> Result<(), String> {
            Ok(())
        }

        fn group_present(&self, _pid: u32) -> Result<bool, String> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn dropping_the_leader_wait_stops_its_blocking_slices() {
        let slices = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let kernel: Arc<dyn Kernel> = Arc::new(Stubborn {
            slices: slices.clone(),
            dropped: dropped.clone(),
        });
        let task = tokio::spawn(leader_exited(
            kernel,
            Some(7),
            Arc::new(AtomicUsize::new(0)),
        ));

        // Let the wait run for a few slices, then drop it.
        while slices.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        task.abort();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the blocking wait kept running after its future was dropped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn an_unknown_pid_fails_without_waiting() {
        let kernel: Arc<dyn Kernel> = Arc::new(Stubborn {
            slices: Arc::new(AtomicUsize::new(0)),
            dropped: Arc::new(AtomicBool::new(false)),
        });
        let result = leader_exited(kernel, None, Arc::new(AtomicUsize::new(0))).await;
        assert!(result.is_err());
    }
}

/// A stand-in owner for tests of the callers of [`ProcessAuthority`]: each kill
/// request is counted, and the tree is reported confirmed on the attempts
/// `confirm_on` selects. The owner lives while the handle's control channel does.
#[cfg(test)]
pub(crate) fn fake_authority(
    confirm_on: impl Fn(usize) -> bool + Send + 'static,
) -> (ProcessAuthority, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (control, mut requests) = mpsc::unbounded_channel();
    let (report, exit) = watch::channel(None);
    let kills = Arc::new(AtomicUsize::new(0));
    let counted = kills.clone();
    tokio::spawn(async move {
        while let Some(Control::Kill) = requests.recv().await {
            let attempt = counted.fetch_add(1, Ordering::SeqCst) + 1;
            if confirm_on(attempt) {
                let status = {
                    #[cfg(unix)]
                    {
                        std::os::unix::process::ExitStatusExt::from_raw(0)
                    }
                    #[cfg(windows)]
                    {
                        std::os::windows::process::ExitStatusExt::from_raw(0)
                    }
                };
                report.send_replace(Some(Ok(Exit { status: Some(status), group: TreeEnd::Confirmed })));
            }
        }
    });
    (ProcessAuthority::new(control, exit), kills)
}

/// A stand-in authority for tests of retained tree settlement where the
/// supervisor has already stopped without confirming the tree ended.
/// `ProcessAuthority::end()` returns `Err` immediately (the report channel
/// is already closed), so tests that register one do not block for
/// `CONFIRM_WAIT`.
#[cfg(test)]
pub(crate) fn fake_authority_unconfirmed() -> ProcessAuthority {
    let (control, _requests) = mpsc::unbounded_channel::<Control>();
    // Drop the report sender immediately: the watch channel is closed, so
    // `end()`'s `wait_for` returns `Err(RecvError)` without any delay.
    let (_report, exit) = watch::channel::<ExitReport>(None);
    ProcessAuthority::new(control, exit)
}

#[cfg(test)]
mod authority_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    const LONG: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn end_is_positive_evidence_once_the_tree_is_confirmed() {
        let (authority, kills) = fake_authority(|_| true);
        authority.end(LONG).await.expect("a confirmed end");
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        // A report that is already confirmed answers without another kill.
        authority.end(LONG).await.expect("the earlier confirmation still holds");
    }

    #[tokio::test]
    async fn an_unconfirmed_end_is_bounded_and_a_later_end_can_still_confirm() {
        // The first kill cannot confirm the tree; the second can.
        let (authority, kills) = fake_authority(|attempt| attempt >= 2);
        let first = authority.end(Duration::from_millis(50)).await;
        assert!(first.is_err(), "an end that never confirms must not report success");
        assert!(first.unwrap_err().contains("not confirmed ended within"));
        assert_eq!(kills.load(Ordering::SeqCst), 1);

        authority.end(LONG).await.expect("the recovery confirms the tree");
        assert_eq!(kills.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_owner_that_stopped_without_a_report_is_not_a_confirmed_end() {
        let (control, _requests) = mpsc::unbounded_channel::<Control>();
        let (report, exit) = watch::channel::<ExitReport>(None);
        drop(report);
        let authority = ProcessAuthority::new(control, exit);
        let error = authority.end(LONG).await.expect_err("no owner can confirm");
        assert!(error.contains("stopped without confirming"), "{error}");
    }
}
