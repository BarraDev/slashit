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
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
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
    /// job (for example by `setsid`, or breakaway) are not observed.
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
    /// The wait's bounded slice ended with the leader still running. Nothing is
    /// known; the caller repeats the wait until it is stopped.
    #[cfg_attr(not(windows), allow(dead_code))]
    TimedOut,
    /// The leader's state cannot be observed. Its tree must not be signalled.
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
    /// Ends the tree's remaining members. Called only while the leader is
    /// unreaped. A tree that is already gone counts as ended.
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
/// On Windows the child starts suspended and is in its Job Object before it
/// runs, so it cannot start a process outside the job. When assignment or
/// resume fails, the leader is ended here and the error is returned, so the
/// caller never runs a process it cannot end.
// The Err variant owns a live child by design, so the owner is never lost on a failed start.
#[allow(clippy::result_large_err)]
pub(crate) fn start(command: &mut Command) -> Result<(Child, Arc<dyn Kernel>), StartError> {
    #[cfg(unix)]
    {
        command.process_group(0);
        let child = command.spawn().map_err(StartError::NotCreated)?;
        Ok((child, Arc::new(SystemKernel)))
    }
    #[cfg(windows)]
    windows::start(command)
}

/// Why [`start`] did not return a running, owned child.
///
/// `NotCreated` proves that no process exists. `Created` means a process exists
/// that is not yet owned by a running supervisor (on Windows, a suspended leader
/// whose assignment or resume failed). It carries that child and its kernel, so
/// the caller can end the tree and confirm it. A `Created` failure never claims
/// that nothing is running.
pub(crate) enum StartError {
    NotCreated(io::Error),
    /// Only the Windows start constructs this; other platforms never fail after creating a child.
    #[cfg_attr(not(windows), allow(dead_code))]
    Created {
        error: io::Error,
        child: Child,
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
#[cfg(not(unix))]
pub(crate) struct SystemKernel;

#[cfg(not(unix))]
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
#[cfg(not(unix))]
struct ExitedLeader;

#[cfg(not(unix))]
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
        self.trusted = false;
        self.failure.get_or_insert(reason);
    }

    /// Marks the leader reaped. From here on the tree is observed only, unless
    /// its kernel allows signals after the reap.
    pub(crate) fn reaped(&mut self) {
        self.reaped = true;
    }

    /// Confirms the tree empty after the leader has been reaped. Never signals.
    pub(crate) async fn confirm(&mut self, bound: Duration) -> TreeEnd {
        // The first reason: a failed signal is recorded before any later
        // ownership loss, and a distrusted tree is never signalled again.
        if let Some(reason) = self.signal_failure.as_ref().or(self.failure.as_ref()) {
            return TreeEnd::Unconfirmed(reason.clone());
        }
        let Some(pid) = self.pid else {
            return TreeEnd::Unconfirmed("the child's process id is unknown".into());
        };
        let end = confirm_group_empty(self.kernel.as_ref(), pid, bound).await;
        self.observed_empty = end == TreeEnd::Confirmed;
        end
    }

    /// Ends the tree, reaps the leader, then confirms it empty.
    #[cfg(test)]
    pub(crate) async fn terminate(&mut self, child: &mut Child) -> TreeEnd {
        self.signal();
        if let Err(error) = child.kill().await {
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

/// Requests a supervisor understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Kill,
}

/// A reaped child and what became of its tree.
#[derive(Debug, Clone)]
pub(crate) struct Exit {
    pub status: ExitStatus,
    pub group: TreeEnd,
}

/// What a supervisor reports: `None` until its child is reaped, then the exit,
/// or the reason the child's exit could not be observed.
pub(crate) type ExitReport = Option<Result<Exit, String>>;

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
}

impl ProcessAuthority {
    pub(crate) fn new(control: mpsc::UnboundedSender<Control>, exit: watch::Receiver<ExitReport>) -> Self {
        Self { control, exit }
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
/// Resolves to `Err` when the leader's state cannot be observed. The tree must
/// then not be signalled.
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

/// Why [`run_bounded`] did not collect a finished run.
#[derive(Debug)]
pub(crate) enum BoundedError {
    /// The program could not be created, so no process exists.
    NotStarted(String),
    /// Its stdout passed the limit.
    OutputTooLarge(u64),
    /// Its stdout could not be read.
    Read(String),
    /// The deadline passed before the program finished. Its tree was ended.
    TimedOut,
    /// Its exit, or the emptiness of its process group, could not be confirmed.
    Unconfirmed(String),
}

/// Reads `reader` to its end, refusing more than `limit` bytes. The read stops
/// at `limit + 1`, so an endless stream is refused without growing the buffer.
pub(crate) async fn read_bounded(reader: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, BoundedError> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| BoundedError::Read(error.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(BoundedError::OutputTooLarge(limit));
    }
    Ok(bytes)
}

/// Runs `command` to completion within `timeout`, collecting at most `max_output`
/// bytes of stdout. The caller sets stdin and stderr. The tree is ended on every
/// path, so no background member outlives the run.
///
/// The tree is signalled only while the leader is unreaped: the leader is what
/// keeps the group id from being reissued. The reap comes after that signal, and
/// success needs the group observed empty afterwards. A tree that cannot be
/// confirmed ended is an error even when the program's output was complete.
pub(crate) async fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
) -> Result<(ExitStatus, Vec<u8>), BoundedError> {
    command.stdout(std::process::Stdio::piped()).kill_on_drop(true);
    let (mut child, kernel) = match start(command) {
        Ok(started) => started,
        Err(StartError::NotCreated(error)) => return Err(BoundedError::NotStarted(error.to_string())),
        Err(StartError::Created { error, mut child, kernel }) => {
            let mut group = Group::new(kernel, child.id());
            return Err(match end_tree(&mut child, &mut group).await {
                Ok(_) => BoundedError::NotStarted(error.to_string()),
                Err(reason) => BoundedError::Unconfirmed(reason),
            });
        }
    };
    let pid = child.id();
    let mut group = Group::new(kernel.clone(), pid);
    let outcome = match child.stdout.take() {
        None => Err(BoundedError::Read("the output is not piped".into())),
        Some(stdout) => {
            let deadline = tokio::time::Instant::now() + timeout;
            collect_until(stdout, kernel, pid, max_output, deadline).await
        }
    };
    // Every outcome ends the tree here, while the leader is still unreaped.
    match end_tree(&mut child, &mut group).await {
        Err(reason) => Err(BoundedError::Unconfirmed(reason)),
        Ok(status) => outcome.map(|bytes| (status, bytes)),
    }
}

/// The bounded part of [`run_bounded`]: stdout to its end, then the leader's
/// exit. Neither reaps the leader.
async fn collect_until(
    stdout: tokio::process::ChildStdout,
    kernel: Arc<dyn Kernel>,
    pid: Option<u32>,
    max_output: u64,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, BoundedError> {
    let bytes = match tokio::time::timeout_at(deadline, read_bounded(stdout, max_output)).await {
        Ok(read) => read?,
        Err(_) => return Err(BoundedError::TimedOut),
    };
    let exited = leader_exited(kernel, pid, Arc::new(AtomicUsize::new(0)));
    match tokio::time::timeout_at(deadline, exited).await {
        Ok(Ok(())) => Ok(bytes),
        Ok(Err(reason)) => Err(BoundedError::Unconfirmed(reason)),
        Err(_) => Err(BoundedError::TimedOut),
    }
}

/// Ends the tree of an unreaped leader, reaps it, and confirms the tree empty.
/// Returns the leader's status only when the tree is confirmed ended.
async fn end_tree(child: &mut Child, group: &mut Group) -> Result<ExitStatus, String> {
    group.signal();
    let status = match tokio::time::timeout(CONFIRM_WAIT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => return Err(format!("the leader could not be reaped: {error}")),
        Err(_) => return Err("the leader was not reaped after its tree was ended".into()),
    };
    group.reaped();
    match group.confirm(CONFIRM_WAIT).await {
        TreeEnd::Confirmed => Ok(status),
        TreeEnd::Unconfirmed(reason) => Err(reason),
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
mod windows {
    use super::{Kernel, LeaderWait, StartError, WaitOutcome};
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::sync::Arc;
    use tokio::process::{Child, Command};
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
        GetCurrentProcess, OpenThread, ResumeThread, WaitForSingleObject,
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

    /// Stands in for a leader whose handle is not held. It reports failure, so the
    /// tree is never read as observed exited through the leader alone.
    struct LeaderUnavailable;

    impl LeaderWait for LeaderUnavailable {
        fn wait_slice(&mut self) -> WaitOutcome {
            WaitOutcome::Failed("the leader's process handle is not held".into())
        }
    }

    /// The leader process handle alone. It never refers to the job, so a wait
    /// that is still running cannot keep the job's kill-on-close from firing.
    struct JobLeader(Arc<Handle>);

    impl LeaderWait for JobLeader {
        fn wait_slice(&mut self) -> WaitOutcome {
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

    /// The Windows tree kernel: the job, and a duplicate of the leader's process
    /// handle so the leader can be waited on while the child is still owned.
    pub(super) struct JobKernel {
        job: Job,
        /// `None` when the leader's handle could not be duplicated or the child
        /// had already exited; then the leader cannot be waited on.
        leader: Option<Arc<Handle>>,
    }

    impl Kernel for JobKernel {
        fn leader_waiter(self: Arc<Self>, _pid: u32) -> Box<dyn LeaderWait> {
            match &self.leader {
                Some(leader) => Box::new(JobLeader(leader.clone())),
                None => Box::new(LeaderUnavailable),
            }
        }

        fn kill_group(&self, _pid: u32) -> Result<(), String> {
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
    /// Nothing is waited for here: a failure after the suspended spawn returns
    /// `StartError::Created` with the child and its job kernel, and the caller
    /// ends the tree through `Group`. A failed assignment leaves the leader
    /// outside the job, and a never-resumed leader has no descendants, so ending
    /// and reaping it is complete for that case; the job's observation after the
    /// reap then reads empty.
    #[allow(clippy::result_large_err)]
    pub(super) fn start(command: &mut Command) -> Result<(Child, Arc<dyn Kernel>), StartError> {
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let job = Job::new().map_err(StartError::NotCreated)?;
        let child = command.spawn().map_err(StartError::NotCreated)?;
        let Some(leader) = child.raw_handle() else {
            // The child exists but its handle is gone: it is already exiting
            // and can be ended only through its job.
            let kernel: Arc<dyn Kernel> = Arc::new(JobKernel { job, leader: None });
            return Err(StartError::Created {
                error: io::Error::other("the child exited before it was owned"),
                child,
                kernel,
            });
        };
        // The leader's copy is taken before the assignment, so the leader can
        // be waited on even when the assignment or the resume fails.
        let leader_copy = duplicate(leader).ok().map(Arc::new);
        let outcome = job
            .assign(leader as HANDLE)
            .and_then(|()| {
                let pid = child
                    .id()
                    .ok_or_else(|| io::Error::other("the child exited before it was owned"))?;
                resume_threads(pid)
            });
        let kernel: Arc<dyn Kernel> = Arc::new(JobKernel {
            job,
            leader: leader_copy,
        });
        match outcome {
            Ok(()) => Ok((child, kernel)),
            Err(error) => Err(StartError::Created {
                error,
                child,
                kernel,
            }),
        }
    }

    /// A second handle to the process behind `handle`, with the single right
    /// needed to wait on it.
    fn duplicate(handle: RawHandle) -> io::Result<Handle> {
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
mod windows_tests {
    use super::{leader_exited, start, Group};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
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
    fn fixture_command(mode: &str, record: &Path) -> std::process::Command {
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
        child.wait().await.expect("the leader's exit status");
        group.reaped();
        true
    }

    /// Whether the process `pid` is still running. A process that has exited
    /// but is not yet reclaimed by its last handle counts as stopped. A probe
    /// that fails for any other reason fails the test rather than reading as
    /// "stopped".
    fn is_running(pid: u32) -> bool {
        const ERROR_INVALID_PARAMETER: i32 = 87;
        // Safety: a handle this function opens and closes on every path. Its
        // only use is to wait on the process with a zero timeout.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                let error = std::io::Error::last_os_error();
                assert_eq!(
                    error.raw_os_error(),
                    Some(ERROR_INVALID_PARAMETER),
                    "opening pid {pid} for a probe: {error}"
                );
                return false;
            }
            let state = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            assert!(
                state == WAIT_TIMEOUT || state == WAIT_OBJECT_0,
                "probing pid {pid} failed with {state}"
            );
            state == WAIT_TIMEOUT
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
        let _ = child.kill().await;
    }
}

#[cfg(test)]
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
                report.send_replace(Some(Ok(Exit { status, group: TreeEnd::Confirmed })));
            }
        }
    });
    (ProcessAuthority::new(control, exit), kills)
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
