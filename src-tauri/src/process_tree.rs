// SPDX-License-Identifier: MPL-2.0
//! Termination of a child process together with the descendants it started.
//!
//! A child spawned with `process_group(0)` leads its own process group, and
//! every descendant that does not leave that group shares its id. On Unix the
//! group is signalled. [`TreeOwner`] wraps that for a spawned child.
//!
//! Windows has no process group in this sense, and `taskkill /T` finds
//! descendants through their parent pid, so it cannot reach a descendant once
//! the leader has exited. [`TreeOwner`] therefore puts the child in a Job
//! Object: membership outlives the parent, terminating the job ends every
//! member, and closing its last handle ends them too.
//!
//! The leader's pid doubles as the group id only while the leader is unreaped.
//! Once it is reaped the number can be reissued, so callers signal a group only
//! before the reap, or after an `waitid(WNOWAIT)` that keeps the zombie in place
//! (see [`wait_for_exit_without_reaping`]).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::{Child, Command};

/// How long [`TreeOwner::stop`] waits for the leader to exit, and then for the
/// tree to empty, before it reports the termination as unconfirmed.
const TERMINATION_BOUND: Duration = Duration::from_secs(5);

/// The result of [`TreeOwner::stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    /// The leader is reaped and no member of its tree remains.
    Confirmed,
    /// Termination was not confirmed within [`TERMINATION_BOUND`]. The leader
    /// may still be unreaped, or a member may still run. The caller must keep
    /// the admission protection that guards the tree, and must not start a
    /// replacement run for it, until a later check confirms the tree is gone.
    Uncertain,
}

/// The process tree of one spawned child: the child and whatever it starts.
///
/// Dropping it ends the tree on any path the owner does not finish normally,
/// including a dropped future. Declare it after the [`Child`] it owns, so it
/// drops first, while the leader is still unreaped.
pub(crate) struct TreeOwner {
    #[cfg(unix)]
    leader: Option<u32>,
    #[cfg(windows)]
    job: windows::Job,
    /// The leader's process handle as an integer, so the owner stays `Send`.
    /// Valid while the child is unreaped, which is all this is used for.
    #[cfg(windows)]
    leader_handle: Option<usize>,
    unreaped: AtomicBool,
    /// Test seam: how many of the next stop or recheck outcomes are reported
    /// as [`StopOutcome::Uncertain`] whatever the real termination was. The
    /// processes are still ended for real.
    #[cfg(test)]
    forced_uncertain: std::sync::atomic::AtomicUsize,
}

impl TreeOwner {
    /// Spawns `command` as the leader of a tree this owner ends.
    ///
    /// On Windows the child starts suspended and is put in its job before it
    /// runs, so it cannot start a process outside the job. A failure to create
    /// the job or to take ownership returns an error and leaves nothing running,
    /// so the caller never runs a process it cannot end.
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
            command.creation_flags(CREATE_SUSPENDED | windows::CREATE_NO_WINDOW);
        }
        #[cfg(windows)]
        let job = windows::Job::new()?;

        let child = command.spawn()?;
        let owner = Self {
            #[cfg(unix)]
            leader: child.id(),
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            leader_handle: child.raw_handle().map(|handle| handle as usize),
            unreaped: AtomicBool::new(true),
            #[cfg(test)]
            forced_uncertain: std::sync::atomic::AtomicUsize::new(0),
        };
        #[cfg(windows)]
        // The child is still suspended if this fails, and when the assignment
        // is what failed it is outside the job, which cannot reach it. So it
        // is ended directly as well.
        if let Err(e) = owner.take_ownership(&child) {
            owner.signal();
            if let Some(handle) = owner.leader_handle {
                windows::terminate_process(handle);
            }
            return Err(e);
        }
        Ok((child, owner))
    }

    /// Puts the suspended leader in the job, then resumes it.
    #[cfg(windows)]
    fn take_ownership(&self, child: &Child) -> io::Result<()> {
        let handle = self
            .leader_handle
            .ok_or_else(|| io::Error::other("the child exited before it was owned"))?;
        self.job
            .assign(handle as windows_sys::Win32::Foundation::HANDLE)?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the child exited before it was owned"))?;
        windows::resume_threads(pid)
    }

    /// Ends every process in the tree. A no-op once the leader is reaped.
    pub(crate) fn signal(&self) {
        if !self.unreaped.load(Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.leader {
            kill_process_group(pid);
        }
        #[cfg(windows)]
        self.job.terminate();
    }

    /// Ends the tree, then reaps the leader, and reports whether the end is
    /// confirmed. Every wait is bounded by [`TERMINATION_BOUND`]. The leader is
    /// reaped only after it has exited, so the pid is not reissued while the tree
    /// may still hold members.
    pub(crate) async fn stop(&self, child: &mut Child) -> StopOutcome {
        self.signal();
        let outcome = self.stop_tree(child).await;
        self.forced_outcome(outcome)
    }

    /// Checks again whether the tree is gone, after an earlier stop was
    /// unconfirmed. While the leader is unreaped the tree is signalled and
    /// waited for again, as in [`Self::stop`]. Once the leader is reaped the
    /// group is only observed, never signalled: after the reap the pid is no
    /// longer proof that the group is still this tree's.
    pub(crate) async fn recheck(&self, child: &mut Child) -> StopOutcome {
        #[cfg(unix)]
        if self.unreaped.load(Ordering::SeqCst) {
            return match self.leader {
                Some(pid) => self.recheck_unreaped_leader(child, pid).await,
                None => self.stop(child).await,
            };
        }
        #[cfg(windows)]
        if self.unreaped.load(Ordering::SeqCst) {
            return match self.leader_handle {
                Some(handle) => self.recheck_unreaped_leader_windows(child, handle).await,
                None => self.stop(child).await,
            };
        }
        let outcome = if self.tree_empty_within(TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        };
        self.forced_outcome(outcome)
    }

    /// Whether the group is observed empty after the leader was reaped on a
    /// normal exit. The group was signalled before that reap, but a member may
    /// still run; only an observed-empty group confirms a normal completion.
    pub(crate) async fn confirm_after_reap(&self) -> StopOutcome {
        let outcome = if self.tree_empty_within(TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        };
        self.forced_outcome(outcome)
    }

    /// Signals the group again while the leader is unreaped, then waits for
    /// the leader to exit by polling, so no blocking thread is parked for it.
    /// A recheck runs on every poll pass until it confirms, so a parked wait
    /// per pass would pile threads up for a leader that never exits.
    #[cfg(unix)]
    async fn recheck_unreaped_leader(&self, child: &mut Child, pid: u32) -> StopOutcome {
        self.signal();
        let deadline = std::time::Instant::now() + TERMINATION_BOUND;
        while !leader_exited_without_reaping(pid) {
            if std::time::Instant::now() >= deadline {
                return self.forced_outcome(StopOutcome::Uncertain);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = child.wait().await;
        self.reaped();
        let outcome = if group_gone_within(pid, TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        };
        self.forced_outcome(outcome)
    }

    /// Windows counterpart of the unix recheck of an unreaped leader: the job is
    /// terminated again, and the leader's handle is polled without a blocking wait.
    #[cfg(windows)]
    async fn recheck_unreaped_leader_windows(&self, child: &mut Child, handle: usize) -> StopOutcome {
        self.signal();
        let deadline = std::time::Instant::now() + TERMINATION_BOUND;
        while !windows::leader_exited(handle) {
            if std::time::Instant::now() >= deadline {
                return self.forced_outcome(StopOutcome::Uncertain);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = child.wait().await;
        self.reaped();
        let outcome = if self.tree_empty_within(TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        };
        self.forced_outcome(outcome)
    }

    #[cfg(unix)]
    async fn tree_empty_within(&self, bound: Duration) -> bool {
        match self.leader {
            Some(pid) => group_gone_within(pid, bound).await,
            None => true,
        }
    }

    #[cfg(windows)]
    async fn tree_empty_within(&self, bound: Duration) -> bool {
        self.job.empty_within(bound).await
    }

    #[cfg(test)]
    fn forced_outcome(&self, outcome: StopOutcome) -> StopOutcome {
        use std::sync::atomic::Ordering::SeqCst;
        let forced = self
            .forced_uncertain
            .fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if forced {
            StopOutcome::Uncertain
        } else {
            outcome
        }
    }

    #[cfg(not(test))]
    fn forced_outcome(&self, outcome: StopOutcome) -> StopOutcome {
        outcome
    }

    /// Makes the next `count` stop or recheck outcomes report
    /// [`StopOutcome::Uncertain`]. The tree is still ended for real.
    #[cfg(test)]
    pub(crate) fn force_uncertain_outcomes(&self, count: usize) {
        self.forced_uncertain
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(unix)]
    async fn stop_tree(&self, child: &mut Child) -> StopOutcome {
        let Some(pid) = self.leader else {
            let _ = child.kill().await;
            self.reaped();
            return StopOutcome::Confirmed;
        };
        // A timed-out wait keeps its blocking thread until the leader exits, but
        // the leader stays unreaped, so the pid still names the group meanwhile.
        let exited = tokio::time::timeout(TERMINATION_BOUND, wait_for_exit_without_reaping(pid))
            .await
            .is_ok();
        if !exited {
            return StopOutcome::Uncertain;
        }
        let _ = child.wait().await;
        self.reaped();
        // The reaped pid stays reserved while the group still has members, so
        // a group id that is no longer held means the tree is gone.
        if group_gone_within(pid, TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        }
    }

    #[cfg(windows)]
    async fn stop_tree(&self, child: &mut Child) -> StopOutcome {
        if let Some(handle) = self.leader_handle {
            let exited = matches!(
                tokio::time::timeout(TERMINATION_BOUND, windows::wait_for_exit(handle)).await,
                Ok(true)
            );
            if !exited {
                return StopOutcome::Uncertain;
            }
        }
        let _ = child.wait().await;
        self.reaped();
        if self.job.empty_within(TERMINATION_BOUND).await {
            StopOutcome::Confirmed
        } else {
            StopOutcome::Uncertain
        }
    }

    /// Waits, without a bound, for the leader to exit without reaping it, so the
    /// tree can still be signalled afterwards. Returns at once if the leader was
    /// never adopted. Callers bound it themselves; [`TreeOwner::stop`] never
    /// relies on it.
    pub(crate) async fn wait_for_leader_exit(&self) {
        #[cfg(unix)]
        if let Some(pid) = self.leader {
            wait_for_exit_without_reaping(pid).await;
        }
        #[cfg(windows)]
        if let Some(handle) = self.leader_handle {
            while !windows::wait_for_exit(handle).await {
                // No duplicate handle yet; retry rather than reap under a wait.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// Recorded right after the leader's reap, after which its pid may be reissued.
    pub(crate) fn reaped(&self) {
        self.unreaped.store(false, Ordering::SeqCst);
    }
}

impl Drop for TreeOwner {
    fn drop(&mut self) {
        // On Windows, dropping the job closes its last handle, which ends any
        // member still running.
        self.signal();
    }
}

/// A tree whose termination was not confirmed, kept together with its child so
/// that it stays owned: its owner still ends it on drop, and [`Self::recheck`]
/// checks it later. Holding the child keeps the leader unreaped, so its pid
/// still names the group.
pub(crate) struct UnconfirmedTree {
    pub(crate) owner: TreeOwner,
    pub(crate) child: Child,
}

impl UnconfirmedTree {
    /// Checks again whether the tree is gone; see [`TreeOwner::recheck`].
    pub(crate) async fn recheck(&mut self) -> StopOutcome {
        self.owner.recheck(&mut self.child).await
    }
}

/// Signal the whole group `pid` leads.
///
/// Best-effort by design: the only failure is a group that has already gone,
/// which is the outcome being asked for.
#[cfg(unix)]
pub(crate) fn kill_process_group(pid: u32) {
    // Safety: the caller passes the pid of a child it spawned as the leader of
    // its own group (`process_group(0)`), while that child is still unreaped, so
    // the group id equals the pid and still belongs to this process.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Kill the process `pid` and every descendant it started, by walking the tree
/// from `pid`. This only reaches descendants while `pid` still exists, so a
/// [`TreeOwner`] is the way to own a tree whose leader may exit first. Used for
/// processes that are not spawned through an owner. Best-effort, like
/// [`kill_process_group`]: a tree that has already gone is the outcome asked
/// for. The call blocks for the duration of `taskkill`.
#[cfg(windows)]
pub(crate) fn kill_process_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(windows::CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Block until the leader has exited, without reaping it.
///
/// An ordinary wait reaps as part of reporting the exit, and once that
/// happens the pid -- which doubles as the process group id -- can be reissued
/// to an unrelated process. `WNOWAIT` leaves the zombie in place instead, so
/// whatever runs immediately after this call still owns that number. The real
/// reap still has to happen; this only buys the caller a safe window to act
/// before it does.
///
/// A blocking syscall, so this runs on a blocking-pool thread rather than tying
/// up the async runtime for however long the child runs. Best-effort: the only
/// failure this can see is the child having already gone (`ECHILD`), and the
/// reap that follows reports that outcome on its own.
#[cfg(unix)]
pub(crate) async fn wait_for_exit_without_reaping(pid: u32) {
    let _ = tokio::task::spawn_blocking(move || {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            // Safety: `info` is a correctly sized out-parameter the kernel only
            // ever writes into.
            let ret =
                unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if ret == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    })
    .await;
}

/// Whether the leader `pid` has exited, without blocking and without reaping it.
/// Like [`wait_for_exit_without_reaping`], the zombie stays, so the pid still
/// names the group. A failure other than "not yet exited" counts as not exited,
/// and the caller then keeps the tree owned.
#[cfg(unix)]
fn leader_exited_without_reaping(pid: u32) -> bool {
    // Safety: `info` is a correctly sized out-parameter the kernel writes into.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let ret = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // With WNOHANG and no state change the kernel leaves si_pid zero.
    ret == 0 && unsafe { info.si_pid() } != 0
}

/// Whether the group `pid` leads has no member left, checked for up to `bound`.
///
/// Only meaningful after the leader is reaped: a zombie leader still counts as a
/// member. The group id is held while any member remains, so the check cannot
/// be fooled by the pid being reissued. A process that stays unreaped in some
/// environments keeps the group, and this reports `false` rather than guessing.
#[cfg(unix)]
async fn group_gone_within(pid: u32, bound: Duration) -> bool {
    let deadline = std::time::Instant::now() + bound;
    loop {
        // Safety: signal 0 delivers nothing; it only tests whether the group exists.
        let gone = unsafe { libc::killpg(pid as libc::pid_t, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenThread, ResumeThread, TerminateProcess, WaitForSingleObject,
        INFINITE, PROCESS_SYNCHRONIZE, THREAD_SUSPEND_RESUME,
    };

    /// Whether the leader's process handle is signalled, without waiting. The
    /// handle belongs to the unreaped child, which keeps it open until its reap.
    pub(super) fn leader_exited(handle: usize) -> bool {
        // Safety: the handle is the unreaped leader's, valid for this call.
        unsafe { WaitForSingleObject(handle as HANDLE, 0) == WAIT_OBJECT_0 }
    }

    /// `taskkill` and spawned children must not open a console window.
    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// An unnamed Job Object. Its members are ended when it is terminated, and
    /// when its last handle closes: this value's `Drop`.
    pub(super) struct Job(HANDLE);

    // Safety: a job handle names a kernel object, and the calls made on it are
    // thread-safe.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A job that ends its members when its last handle closes.
        pub(super) fn new() -> io::Result<Self> {
            // Safety: null security attributes and name create an unnamed job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Owned from here, so an error below closes it.
            let job = Job(handle);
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
        pub(super) fn assign(&self, process: HANDLE) -> io::Result<()> {
            // Safety: both handles are valid for the duration of the call.
            if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Ends every process in the job. Best-effort: an empty job is the
        /// outcome asked for, and closing the handle still ends members.
        pub(super) fn terminate(&self) {
            // Safety: `self.0` is a job handle this value owns.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }

        /// The number of live processes in the job, or `None` if it cannot be read.
        fn active_processes(&self) -> Option<u32> {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            // Safety: `info` is the structure the information class names, and
            // its size is passed with it.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            (ok != 0).then_some(info.ActiveProcesses)
        }

        /// Whether no process remains in the job, checked for up to `bound`. This
        /// confirms the whole tree, not only the leader.
        pub(super) async fn empty_within(&self, bound: Duration) -> bool {
            let deadline = Instant::now() + bound;
            loop {
                if self.active_processes() == Some(0) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // Safety: `self.0` is closed once, here. With KILL_ON_JOB_CLOSE this
            // ends any member still running.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Resumes every thread of the suspended process `pid`. A process created
    /// suspended has only its main thread, so this resumes that one thread.
    pub(super) fn resume_threads(pid: u32) -> io::Result<()> {
        // Safety: a snapshot of all threads; closed below on every path.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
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

    /// Ends the process behind `handle` directly. Used when it is not in the
    /// job, where ending the job cannot reach it.
    pub(super) fn terminate_process(handle: usize) {
        // Safety: the caller still holds the child this handle belongs to.
        unsafe {
            TerminateProcess(handle as HANDLE, 1);
        }
    }

    /// A second handle to the process behind `handle`, which the caller can
    /// wait on independently of the child. `None` if it cannot be made.
    fn duplicate(handle: usize) -> Option<usize> {
        let mut copy: HANDLE = std::ptr::null_mut();
        // Safety: the current-process pseudo handle is always valid, and on
        // success `copy` receives a handle this function's caller owns.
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
        (ok != 0).then_some(copy as usize)
    }

    /// Waits until the process behind `handle` has exited, without reaping it.
    /// Returns `false` when no duplicate can be made. There is no fallback to the
    /// raw handle: reaping the child closes it, so a wait still in flight could
    /// name a closed or reissued handle value. The wait closes its duplicate.
    pub(super) async fn wait_for_exit(handle: usize) -> bool {
        let Some(copy) = duplicate(handle) else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            // Safety: `copy` is a handle this closure owns. It is waited on and
            // then closed once.
            unsafe {
                WaitForSingleObject(copy as HANDLE, INFINITE);
                CloseHandle(copy as HANDLE);
            }
        })
        .await
        .is_ok()
    }
}

/// Runtime checks of [`TreeOwner`] on Windows. They run in the Windows test job
/// (`.github/workflows/ci.yml`, `updater-transport`), which builds this crate's
/// library test executable and runs the `process_tree` tests from it.
///
/// The fixture is that same executable, started with only `fixture_entry`
/// selected and a mode in the environment. No shell or `PATH` program is
/// involved, so every process tree here is deterministic.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::TreeOwner;
    use std::path::{Path, PathBuf};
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
    /// How long a fixture may take to start and record its pids. Separate from
    /// any interval a test measures, which starts only once the pids exist.
    const FIXTURE_START: Duration = Duration::from_secs(30);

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

        /// The pid the fixture recorded as `name`, once it has started. Fails
        /// the test if that takes longer than [`FIXTURE_START`].
        async fn recorded(&self, name: &str) -> u32 {
            let deadline = std::time::Instant::now() + FIXTURE_START;
            while std::time::Instant::now() < deadline {
                let text = std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the fixture did not record its {name} pid within {FIXTURE_START:?}");
        }
    }

    /// Runs the fixture the way `queue::coderabbit::run_review` does: its
    /// output is drained while the leader's exit is awaited, and the tree is
    /// ended once the leader has exited. `stop` ends the run early through
    /// the same path a timeout or cancellation takes.
    /// Whether the run completed before `stop` ended it.
    async fn run_until(
        mut command: tokio::process::Command,
        stop: impl std::future::Future<Output = ()>,
    ) -> bool {
        let (mut child, owner) = TreeOwner::spawn(&mut command).expect("spawn an owned tree");
        let mut out = child.stdout.take().expect("stdout");
        let mut err = child.stderr.take().expect("stderr");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let completed = {
            let drain =
                async { tokio::join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr)) };
            let end_group = async {
                owner.wait_for_leader_exit().await;
                owner.signal();
            };
            tokio::select! {
                biased;
                _ = stop => false,
                _ = async { tokio::join!(drain, end_group) } => true,
            }
        };

        if !completed {
            owner.stop(&mut child).await;
            return false;
        }
        child.wait().await.expect("the leader's exit status");
        owner.reaped();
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
        let (ready, started) = tokio::sync::oneshot::channel::<()>();
        // The timeout interval starts only once both pids are recorded, so a
        // slow fixture start cannot end the run before the tree exists. The
        // start itself is bounded by `FIXTURE_START` in `Fixture::recorded`.
        let (completed, (leader, descendant)) = tokio::join!(
            run_until(fixture.command("sleep_with_descendant"), async {
                let _ = started.await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }),
            async {
                let ids = (
                    fixture.recorded("leader").await,
                    fixture.recorded("descendant").await,
                );
                // A run that already ended is reported by `!completed` below.
                let _ = ready.send(());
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
    async fn dropping_the_owner_ends_the_whole_tree() {
        let fixture = Fixture::new();
        let unrelated = Unrelated::start(&fixture);
        let mut command = fixture.command("sleep_with_descendant");
        let (mut child, owner) = TreeOwner::spawn(&mut command).expect("spawn an owned tree");
        let (leader, descendant) = (
            fixture.recorded("leader").await,
            fixture.recorded("descendant").await,
        );

        drop(owner);
        assert!(wait_until_stopped(&[leader, descendant]).await);
        assert!(
            is_running(unrelated.pid()),
            "an unrelated process was ended"
        );
        // The leader was never reaped by the owner; reap it now.
        let _ = child.kill().await;
    }
}

/// Runtime checks of [`TreeOwner::stop`] on Unix. Each leader is a shell that
/// starts a background descendant in its own group and keeps its output pipes.
#[cfg(all(test, unix))]
mod unix_tests {
    use super::{StopOutcome, TreeOwner};
    use std::time::Duration;

    /// Whether the process group `pid` leads has no member left.
    fn group_gone(pid: u32) -> bool {
        // Safety: signal 0 delivers nothing; it only probes the group.
        let probe = unsafe { libc::killpg(pid as libc::pid_t, 0) };
        probe == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    fn tree_command(script: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }

    #[tokio::test]
    async fn stop_ends_a_descendant_holding_the_pipes_and_confirms_it() {
        let (mut child, owner) =
            TreeOwner::spawn(&mut tree_command("sleep 600 & sleep 600")).expect("spawn");
        let pid = child.id().expect("the leader's pid");
        let _pipes = (child.stdout.take(), child.stderr.take());

        let outcome = tokio::time::timeout(Duration::from_secs(20), owner.stop(&mut child))
            .await
            .expect("stop returned within the test bound");

        assert_eq!(outcome, StopOutcome::Confirmed);
        assert!(group_gone(pid), "a member of the tree survived a confirmed stop");
    }

    #[tokio::test]
    async fn a_stop_while_the_leader_wait_is_pending_does_not_reap_early() {
        let (mut child, owner) =
            TreeOwner::spawn(&mut tree_command("sleep 600 & sleep 600")).expect("spawn");
        let pid = child.id().expect("the leader's pid");
        let _pipes = (child.stdout.take(), child.stderr.take());

        let (_, outcome) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(owner.wait_for_leader_exit(), owner.stop(&mut child))
        })
        .await
        .expect("the wait and the stop both finished within the test bound");

        assert_eq!(outcome, StopOutcome::Confirmed);
        assert!(group_gone(pid));
    }

    /// The non-blocking probe reports a running leader as not exited, and an
    /// exited leader as exited while it is still unreaped, so the pid still
    /// names the group and the child can still be reaped afterwards.
    #[tokio::test]
    async fn the_leader_exit_probe_does_not_reap_and_reports_only_exit() {
        let mut running = tree_command("exec sleep 300");
        let (mut child, owner) = TreeOwner::spawn(&mut running).expect("test setup: spawn");
        let pid = child.id().expect("test setup: pid");
        assert!(!super::leader_exited_without_reaping(pid));
        assert_eq!(owner.stop(&mut child).await, StopOutcome::Confirmed);

        let mut exits = tree_command("exit 0");
        let (mut child, owner) = TreeOwner::spawn(&mut exits).expect("test setup: spawn");
        let pid = child.id().expect("test setup: pid");
        super::wait_for_exit_without_reaping(pid).await;
        assert!(super::leader_exited_without_reaping(pid));
        assert!(child.wait().await.expect("the leader's exit status").success());
        owner.reaped();
    }

    #[tokio::test]
    async fn a_stop_after_the_leader_exited_still_ends_its_descendant() {
        let (mut child, owner) =
            TreeOwner::spawn(&mut tree_command("sleep 600 & exit 0")).expect("spawn");
        let pid = child.id().expect("the leader's pid");
        let _pipes = (child.stdout.take(), child.stderr.take());
        owner.wait_for_leader_exit().await;

        let outcome = tokio::time::timeout(Duration::from_secs(20), owner.stop(&mut child))
            .await
            .expect("stop returned within the test bound");

        assert_eq!(outcome, StopOutcome::Confirmed);
        assert!(group_gone(pid), "a descendant of an exited leader survived");
    }
}
