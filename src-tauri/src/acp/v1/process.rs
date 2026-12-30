// SPDX-License-Identifier: MPL-2.0
//! Owned child process: spawn, supervise, write, read, and reap.
//!
//! Ownership is split so that no lock is held while a task waits for I/O.
//!
//! - The supervisor task owns the `Child`. It is the only code that waits on
//!   or kills it. Other tasks reach it through a control channel.
//! - The writer task owns stdin. It drains a bounded queue.
//! - The reader task (in `connection`) owns stdout.
//! - The stderr task owns stderr and keeps a bounded, redacted tail.
//!
//! A blocked read therefore cannot stop a write, a kill, or a shutdown.

use super::connection::AcpError;
use super::frame::excerpt;
use crate::agents::provider_lease::ProviderLease;
pub(super) use crate::process_tree::{
    Control, Exit, ExitReport, ProcessAuthority, RetainedResources, TreeEnd,
};
use crate::process_tree::{leader_exited, reap, reaped, start as start_tree, Group, Kernel, Leader, StartError, CONFIRM_WAIT};
use std::collections::VecDeque;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;
use uuid::Uuid;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch, Notify};

#[cfg(all(test, windows))]
static REAPER_FAULT_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// How many stderr lines are kept for error reports.
const STDERR_TAIL_LINES: usize = 20;

/// How to start the agent. The working directory must be absolute.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: std::path::PathBuf,
    /// Added to the environment. With `clear_env` it is the whole environment.
    pub env: Vec<(String, String)>,
    /// Start from an empty environment, so only `env` reaches the agent. A
    /// provider run sets this, so a credential in SlashIt's own environment
    /// does not reach the child unless it is listed.
    pub clear_env: bool,
    /// Upper bound for one request, such as `initialize` or `session/new`.
    pub request_timeout: Duration,
    /// How long a permission request may wait for an owner decision before
    /// it is answered `cancelled`.
    pub permission_timeout: Duration,
}

pub(super) struct Owned {
    pub stdin: ChildStdin,
    pub stdout: BufReader<ChildStdout>,
    pub stderr: ChildStderr,
    pub authority: ProcessAuthority,
    /// Leader waits this child has started. Test evidence of the waiter bound.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub leader_waits: Arc<AtomicUsize>,
}

/// Starts the child and hands its pipes to separate owners.
///
/// The child is supervised from the moment it exists. `register` receives its
/// [`ProcessAuthority`] before any other step that can fail, so every later
/// failure (lease, pipes, or the start itself) leaves an owner that can end the
/// tree. See [`spawn_with`].
///
/// With a `lease`, the provider's lease is marked before the spawn, inherited
/// by the child, and its process group recorded once the child exists. A
/// provider that cannot be recorded is ended before anything can use it. The
/// child leads its own process group, so ending the run ends the tools it
/// started too. See `agents::provider_lease`.
///
/// `held` is dropped only after the child has been reaped and its tree is
/// confirmed ended, on every path that starts one. A caller puts there what the
/// child reads, such as its configuration directory.
pub(super) fn spawn(
    spec: &SpawnSpec,
    lease: Option<ProviderLease>,
    held: Box<dyn Send>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<Owned, AcpError> {
    spawn_with(spec, lease, held, start_tree, register)
}

/// Starts the child with `launch`, which returns it with the kernel that owns
/// its tree. Production passes `process_tree::start`; tests pass one that
/// substitutes a scripted kernel.
///
/// Every failure after `launch` returns a child is ended through the
/// supervisor that `register` was given, never by a separate loop. Nothing
/// between `launch` returning and `register` can fail or wait.
pub(super) fn spawn_with(
    spec: &SpawnSpec,
    lease: Option<ProviderLease>,
    held: Box<dyn Send>,
    launch: impl FnOnce(&mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<Owned, AcpError> {
    if !spec.cwd.is_absolute() {
        return Err(AcpError::InvalidWorkingDirectory(
            "the agent working directory must be absolute".to_string(),
        ));
    }
    let mut command = Command::new(&spec.program);
    command.args(&spec.args).current_dir(&spec.cwd);
    if spec.clear_env {
        command.env_clear();
    }
    command
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let launched = launch_supervised(&mut command, lease.as_ref(), held, launch, register).map_err(|failure| {
        match failure {
            LaunchFailure::LeaseNotMarked(error) => {
                AcpError::NotSpawned(excerpt(&format!("lease mark: {error}")))
            }
            LaunchFailure::NotCreated(error) => AcpError::NotSpawned(excerpt(&error.to_string())),
            LaunchFailure::Created { message, .. } => AcpError::Spawn(excerpt(&message)),
        }
    })?;
    Ok(Owned {
        stdin: launched.stdin,
        stdout: BufReader::new(launched.stdout),
        stderr: launched.stderr,
        authority: launched.authority,
        #[cfg(test)]
        leader_waits: launched.leader_waits,
    })
}

/// What a failed launch leaves behind.
pub(crate) enum LaunchFailure {
    /// No child exists, and the lease could not be marked before the spawn.
    LeaseNotMarked(std::io::Error),
    /// No child exists, because the spawn itself failed.
    NotCreated(std::io::Error),
    /// A child exists and is supervised. Its tree is already being ended, and
    /// `authority` confirms that end. The registration holds the same owner.
    Created { message: String, authority: ProcessAuthority },
}

/// A launched child with its supervisor running. The caller owns the pipes.
pub(crate) struct Launched {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
    pub authority: ProcessAuthority,
    /// Leader waits this child has started. Test evidence of the waiter bound.
    #[cfg(test)]
    pub leader_waits: Arc<AtomicUsize>,
}

/// The one launch path for every provider process: lease marking and
/// inheritance, creation, registration, supervision, lease recording and pipe
/// capture. `command` is the caller's, with its arguments, environment and
/// stdio already set. `register` receives the authority before any step that
/// can fail, so every later failure leaves an owner that can end the tree.
///
/// `held` is dropped only once the child is reaped and its tree confirmed
/// ended, on every path that launches one.
pub(crate) fn launch_supervised(
    command: &mut Command,
    lease: Option<&ProviderLease>,
    held: Box<dyn Send>,
    launch: impl FnOnce(&mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<Launched, LaunchFailure> {
    // The supervisor is a task on the current runtime. Checked before anything
    // is marked or created, so no child can exist without its supervisor.
    if tokio::runtime::Handle::try_current().is_err() {
        return Err(LaunchFailure::NotCreated(std::io::Error::other(
            "the process supervisor needs a Tokio runtime",
        )));
    }
    // The leader is spawned as a std child (`process_tree::start`), so tokio's
    // `kill_on_drop` never applies here. Ending the tree is the supervisor's job:
    // dropped owners request a kill and never leave it to the drop of a child.
    if let Some(lease) = lease {
        lease.inherit_into(command);
        // Before the spawn: a crash between the spawn and the group record
        // must leave evidence that a provider may be running.
        lease
            .mark_spawning()
            .map_err(LaunchFailure::LeaseNotMarked)?;
        #[cfg(all(test, unix))]
        crate::agents::provider_lease::crash_seam::parent_point("after_intent", None);
    }
    let (mut child, kernel, created_failure) = match launch(command) {
        Ok((child, kernel)) => (child, kernel, None),
        Err(StartError::NotCreated(error)) => {
            // No child exists, so the mark no longer describes a provider.
            if let Some(lease) = lease {
                let _ = lease.clear_spawn_mark();
            }
            return Err(LaunchFailure::NotCreated(error));
        }
        // A suspended process exists, so the spawn mark stays: the record
        // still says a provider may have run.
        Err(StartError::Created { error, child, kernel }) => (
            child,
            kernel,
            Some(format!(
                "the agent process was created but its start failed, so it was ended: {error}"
            )),
        ),
    };
    let pid = child.id();
    let (control, control_rx) = mpsc::unbounded_channel();
    let (exit_tx, exit_rx) = watch::channel(None);
    let authority = ProcessAuthority::new(control, exit_rx);
    let _ = authority.retain_until_confirmed(held);
    let held = authority.retained_resources();
    let leader_waits = Arc::new(AtomicUsize::new(0));
    let stdio = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    // Supervision is established before registration. From here the child is
    // supervised, and `held` moves into the supervisor. Nothing between the
    // child's creation and the registration call can panic: the runtime was
    // checked above. The callback is not assumed panic-free by its type. It
    // must publish the authority even when it unwinds (the owner's registration
    // drops the authority into its state), so a child is never supervised
    // without an owner that holds its authority.
    tokio::spawn(supervise(
        child,
        pid,
        control_rx,
        exit_tx,
        leader_waits.clone(),
        kernel,
        held,
    ));
    register(authority.clone());

    if let Some(message) = created_failure {
        authority.request_kill();
        return Err(LaunchFailure::Created { message, authority });
    }
    #[cfg(all(test, unix))]
    crate::agents::provider_lease::crash_seam::parent_point("after_spawn", pid);
    if let Some(lease) = lease {
        // The child wrote its own group record before it executed. This reads it
        // back and compares it with the pid `spawn` returned, never with a pid
        // taken from the record.
        let recorded = match pid {
            Some(pid) => lease.verify_child(pid),
            None => Err("the provider exited before its process could be recorded".into()),
        };
        if let Err(message) = recorded {
            // The record does not name this launch's group, so once that group
            // ends it must not prove absence. If the mark cannot be written, the
            // record still names that group. The launch says so in its error,
            // and the Task then needs a person; see the residual in the report.
            let marked = lease.mark_unverified().err();
            // Ended by the supervisor. The lease stays held by the child until
            // it is reaped, because the child inherited it.
            authority.request_kill();
            // The notice comes first: the error text is cut to a short excerpt, so a
            // suffix would be lost on that path.
            let unmarked = marked
                .map(|error| format!("the Task needs inspection, its lease could not be marked unverified ({error}); "))
                .unwrap_or_default();
            return Err(LaunchFailure::Created {
                message: format!(
                    "{unmarked}the provider's lease could not be recorded, so it was ended: {message}"
                ),
                authority,
            });
        }
    }

    let (Some(stdin), Some(stdout), Some(stderr)) = stdio else {
        authority.request_kill();
        return Err(LaunchFailure::Created {
            message: "the provider's pipes were not captured".into(),
            authority,
        });
    };

    Ok(Launched {
        stdin,
        stdout,
        stderr,
        authority,
        #[cfg(test)]
        leader_waits,
    })
}

#[cfg(test)]
mod spawn_boundary_tests {
    use super::*;

    /// The supervisor is a task on the current runtime, so no child may be
    /// created without one. Outside a runtime the launch must refuse before the
    /// child is created: the launch closure is never reached.
    // The launch closure's return type is fixed by `launch_supervised`, whose
    // `StartError` is large; the lint is about that signature, not this test.
    #[allow(clippy::result_large_err)]
    #[test]
    fn no_child_is_created_outside_a_runtime() {
        let mut command = Command::new("true");
        let result = launch_supervised(
            &mut command,
            None,
            Box::new(()),
            |_| panic!("a child must not be created without a runtime"),
            |_| panic!("nothing is registered without a child"),
        );
        assert!(matches!(result, Err(LaunchFailure::NotCreated(_))));
    }

    struct Released(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Released {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Registration runs after supervision begins. If it panics, the owner
    /// handles are dropped, which closes the control channel. The supervisor
    /// treats that as its kill request, ends the child, and releases the held
    /// resource only after its own confirmation. No other handle is needed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_registration_that_panics_leaves_the_supervisor_to_end_and_release_the_child() {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held: Box<dyn Send> = Box::new(Released(released.clone()));
        let mut command = Command::new("sleep");
        command.arg("30");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            launch_supervised(
                &mut command,
                None,
                held,
                start_tree,
                |_| panic!("the registration panicked"),
            )
        }));
        assert!(outcome.is_err(), "the registration panic reaches the caller");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !released.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the supervisor never ended and released the child"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Why [`run_bounded`] did not collect a finished run.
#[derive(Debug)]
pub(crate) enum BoundedError {
    /// The program could not be created, so no process exists. Also used when a
    /// run is refused before its process is created, because an earlier tree on
    /// the same resource is still retained unconfirmed.
    NotStarted(std::io::Error),
    /// A process was created, and its tree was confirmed ended before the run
    /// began. The process may have executed, so this never means "not started".
    Ended(String),
    /// Stdout passed the limit. Its tree was ended. A writer outside the tree
    /// that keeps a stream open is [`Self::OutputDrainTimedOut`] instead.
    OutputTooLarge(u64),
    /// A stream could not be read. Its tree was ended.
    Read(String),
    /// The process tree was confirmed ended, but the leader's exit status was
    /// unavailable, so its operation result cannot be treated as success.
    ExitStatusUnavailable { reason: String, stdout: Vec<u8>, stderr: Vec<u8> },
    /// The deadline passed while streams were open. The bounded output read so
    /// far is retained for callers that can use partial diagnostics. The tree is
    /// ended and the streams then drained; `output_open` means a writer outside
    /// the tree kept one open past that drain, so the resource stays held.
    TimedOutWithOutput { stdout: Vec<u8>, stderr: Vec<u8>, output_open: bool },
    /// The owned process tree ended, but an escaped descendant kept a captured
    /// output pipe open past the bounded drain period.
    OutputDrainTimedOut { stdout: Vec<u8>, stderr: Vec<u8> },
    /// The caller's cancellation arrived first. Its tree was ended.
    Cancelled,
    /// Its tree could not be confirmed ended. The supervisor keeps its owner.
    Unconfirmed(String),
    /// Its tree could not be confirmed ended; callers may still use the
    /// bounded output produced before termination was attempted.
    UnconfirmedWithOutput { reason: String, stdout: Vec<u8>, stderr: Vec<u8> },
    /// A durable resource hold remains because its state transition could not
    /// be confirmed. The hold id is the Human recovery handle.
    RecoveryRequired { hold_id: Uuid, reason: String },
}

/// The inner error of a [`BoundedError::NotStarted`] whose admission was
/// refused: an earlier process on the resource may still be writing it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct AdmissionRefused(String);

fn admission_refused(kind: std::io::ErrorKind, message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(kind, AdmissionRefused(message.into()))
}

/// Whether a `NotStarted` error means the resource is not known to be free,
/// rather than only that the program could not be created.
pub(crate) fn is_admission_refusal(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<AdmissionRefused>())
}

/// Why a bounded process is being asked to stop by its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedStop {
    Cancelled,
    TimedOut,
}

/// Shared operations may overlap; exclusive operations protect checkout writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResourceAccess {
    Shared,
    Exclusive,
}

impl ResourceAccess {
    fn conflicts(self, other: Self) -> bool {
        self == Self::Exclusive || other == Self::Exclusive
    }
}

impl From<ResourceAccess> for crate::resource_recovery::ResourceHoldAccess {
    fn from(access: ResourceAccess) -> Self {
        match access {
            ResourceAccess::Shared => Self::Shared,
            ResourceAccess::Exclusive => Self::Exclusive,
        }
    }
}

const OUTPUT_DRAIN_BOUND: Duration = Duration::from_secs(2);

/// What a run has written so far, kept by the caller so it can be read after
/// any outcome, including those whose error carries no output.
#[derive(Clone, Default)]
pub(crate) struct Capture {
    stdout: Arc<StdMutex<Vec<u8>>>,
    stderr: Arc<StdMutex<Vec<u8>>>,
}

impl Capture {
    /// Stdout and stderr, each bounded by the run's output limit.
    pub(crate) fn snapshot(&self) -> (Vec<u8>, Vec<u8>) {
        (snapshot(&self.stdout), snapshot(&self.stderr))
    }
}

/// A finished run: its exit status and both of its output streams.
#[derive(Debug)]
pub(crate) struct BoundedRun {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs `command` to completion within `timeout`, collecting at most `max_output`
/// bytes of stdout and keeping the head of stderr. The arguments, environment and working directory are the
/// caller's; stdio is set here, because the shared launch captures all three.
///
/// The run is launched by [`launch_supervised`], so its tree has an owner from
/// creation. That owner ends the group while the leader is unreaped, reports a
/// run as finished only after its tree is confirmed empty, and keeps the owner
/// of an unconfirmed tree. `cancelled` resolves when the caller stops the run;
/// the tree is then ended and confirmed before this returns. Dropping this
/// future ends the tree as well, because the owner's handle goes with it.
#[cfg(test)]
pub(crate) async fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<BoundedRun, BoundedError> {
    run_bounded_with(command, timeout, max_output, cancelled, None, &RETAINED, start_tree).await
}

/// Runs a bounded process that may share `resource` with other read-only users.
pub(crate) async fn run_bounded_shared_on(
    resource: &str,
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<BoundedRun, BoundedError> {
    run_bounded_on_access(resource, command, timeout, max_output, cancelled, ResourceAccess::Shared).await
}

pub(crate) async fn run_bounded_shared_on_for_task(
    task_id: Uuid,
    resource: &str,
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
) -> Result<BoundedRun, BoundedError> {
    run_bounded_core(
        command,
        timeout,
        max_output,
        Capture::default(),
        async move { cancelled.await; BoundedStop::Cancelled },
        Some(resource),
        ResourceAccess::Shared,
        Some(task_id),
        &RETAINED,
        start_tree,
        |_| {},
    )
    .await
}

async fn run_bounded_on_access(
    resource: &str,
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
    access: ResourceAccess,
) -> Result<BoundedRun, BoundedError> {
    run_bounded_on_access_registered(command, resource, timeout, max_output, cancelled, access, |_| {}).await
}

/// This boundary passes distinct launch, admission, and owner-registration inputs.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_bounded_on_registered_stoppable_shared_for_task_with_registry(
    registry: &RunRegistry,
    command: &mut Command,
    resource: &str,
    task_id: Uuid,
    timeout: Duration,
    max_output: u64,
    stop: impl std::future::Future<Output = BoundedStop>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<BoundedRun, BoundedError> {
    run_bounded_core(
        command,
        timeout,
        max_output,
        Capture::default(),
        stop,
        Some(resource),
        ResourceAccess::Shared,
        Some(task_id),
        registry,
        start_tree,
        register,
    ).await
}

async fn run_bounded_on_access_registered(
    command: &mut Command,
    resource: &str,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
    access: ResourceAccess,
    register: impl FnOnce(ProcessAuthority),
) -> Result<BoundedRun, BoundedError> {
    run_bounded_on_access_registered_stoppable(
        command,
        resource,
        timeout,
        max_output,
        async move { cancelled.await; BoundedStop::Cancelled },
        access,
        None,
        register,
    ).await
}

/// Runs a bounded process that may write `resource`, a Task's checkout.
/// `capture` receives its output as it is read.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_bounded_exclusive_for_task(
    resource: &str,
    task_id: Uuid,
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    capture: Capture,
    stop: impl std::future::Future<Output = BoundedStop>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<BoundedRun, BoundedError> {
    run_bounded_core(
        command,
        timeout,
        max_output,
        capture,
        stop,
        Some(resource),
        ResourceAccess::Exclusive,
        Some(task_id),
        &RETAINED,
        start_tree,
        register,
    )
    .await
}

/// This boundary passes distinct launch, admission, and owner-registration inputs.
#[allow(clippy::too_many_arguments)]
async fn run_bounded_on_access_registered_stoppable(
    command: &mut Command,
    resource: &str,
    timeout: Duration,
    max_output: u64,
    stop: impl std::future::Future<Output = BoundedStop>,
    access: ResourceAccess,
    task_id: Option<Uuid>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<BoundedRun, BoundedError> {
    run_bounded_core(
        command,
        timeout,
        max_output,
        Capture::default(),
        stop,
        Some(resource),
        access,
        task_id,
        &RETAINED,
        start_tree,
        register,
    )
    .await
}

/// [`run_bounded`] with the registry and the launch injected. Production passes
/// [`RETAINED`] and `start_tree`; tests pass their own registry and a launch
/// whose kernel injects faults.
#[cfg(test)]
pub(crate) async fn run_bounded_with(
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    cancelled: impl std::future::Future<Output = ()>,
    resource: Option<&str>,
    registry: &RunRegistry,
    launch: impl FnOnce(&mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError>,
) -> Result<BoundedRun, BoundedError> {
    run_bounded_core(command, timeout, max_output, Capture::default(), async move { cancelled.await; BoundedStop::Cancelled }, resource, ResourceAccess::Exclusive, None, registry, launch, |_| {}).await
}

// This boundary carries the process launch, resource registry, and owner registration.
#[allow(clippy::too_many_arguments)]
async fn run_bounded_core(
    command: &mut Command,
    timeout: Duration,
    max_output: u64,
    capture: Capture,
    stop: impl std::future::Future<Output = BoundedStop>,
    resource: Option<&str>,
    access: ResourceAccess,
    task_id: Option<Uuid>,
    registry: &RunRegistry,
    launch: impl FnOnce(&mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError>,
    register: impl FnOnce(ProcessAuthority),
) -> Result<BoundedRun, BoundedError> {
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::pin!(stop);
    // Refused before any process exists, so "not started" is accurate. The
    // reservation holds the resource until the tree is registered below, so the
    // check and the registration cannot be interleaved by another launch.
    let admission = if let Some(resource) = resource {
        let outcome = tokio::select! {
            biased;
            stop = &mut stop => return Err(match stop {
                BoundedStop::Cancelled => BoundedError::Cancelled,
                BoundedStop::TimedOut => BoundedError::NotStarted(admission_refused(
                    std::io::ErrorKind::TimedOut,
                    "the operation timed out waiting for earlier process ownership to clear",
                )),
            }),
            _ = tokio::time::sleep_until(deadline) => return Err(BoundedError::NotStarted(
                admission_refused(
                    std::io::ErrorKind::TimedOut,
                    format!("timed out waiting for earlier process ownership on {resource} to clear"),
                ),
            )),
            outcome = registry.admit_recovering_task_access(resource, access, task_id, CONFIRM_WAIT) => outcome,
        };
        match outcome {
            Ok(admission) => admission,
            Err(()) => return Err(BoundedError::NotStarted(admission_refused(
                std::io::ErrorKind::Other,
                format!("an earlier process on {resource} is not confirmed ended; this run is refused until it is"),
            ))),
        }
    } else {
        registry.admit(None).unwrap_or_else(|()| unreachable!("resource-free admission cannot be refused"))
    };
    let (ticket, _hold_execution) = match (resource, task_id, registry.recovery()) {
        (Some(resource), task_id, Some(recovery)) => {
            let (ticket, execution) = recovery
                .mark_operation_started(task_id, resource, access.into())
                .map_err(|error| BoundedError::NotStarted(std::io::Error::other(format!("could not persist the resource recovery intent: {error:#}"))))?;
            (Some(ticket), Some(execution))
        }
        _ => (None, None),
    };
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Registered at creation, so a run that is still in flight is reachable by
    // recovery and by shutdown, not only after its future is dropped.
    let mut registration = None;
    let launched = launch_supervised(command, None, Box::new(()), launch, |authority| {
        registration = Some(registry.register_access_with_hold(
            admission.resource.clone(),
            task_id,
            authority.clone(),
            access,
            ticket.clone(),
        ));
        register(authority);
    });
    let launched = match launched {
        Ok(launched) => launched,
        Err(LaunchFailure::NotCreated(error) | LaunchFailure::LeaseNotMarked(error)) => {
            if let Some(ticket) = ticket.as_ref() {
                if let Err(persist) = ticket.no_process_created() {
                    return Err(BoundedError::RecoveryRequired { hold_id: ticket.hold_id, reason: persist.to_string() });
                }
            }
            return Err(BoundedError::NotStarted(error));
        }
        Err(LaunchFailure::Created { message, authority }) => {
            let owner = RunOwner {
                authority: Some(authority),
                _registration: registration,
                deadline_end_failed: AtomicBool::new(false),
            };
            let outcome = match owner.end(CONFIRM_WAIT).await {
                Ok(()) => BoundedError::Ended(message),
                Err(reason) => BoundedError::Unconfirmed(reason),
            };
            if let Some(ticket) = ticket.as_ref() {
                let settled = ticket.output_read_failed().and_then(|()| {
                    if matches!(outcome, BoundedError::Ended(_)) { ticket.termination_confirmed() } else { Ok(()) }
                });
                if let Err(error) = settled {
                    return Err(BoundedError::RecoveryRequired { hold_id: ticket.hold_id, reason: error.to_string() });
                }
            }
            registry.prune();
            return Err(outcome);
        }
    };
    let Launched { stdin, stdout, stderr, authority, .. } = launched;
    // From here the owner is held by this future. Every exit of this function,
    // including the drop of the future by a cancelled or panicking caller, goes
    // through `RunOwner::drop`, which requests the end of an unconfirmed tree.
    let owner = RunOwner {
        authority: Some(authority),
        _registration: registration,
        deadline_end_failed: AtomicBool::new(false),
    };
    // Closing stdin tells the run nothing more is coming.
    drop(stdin);

    let output_completed = Arc::new(AtomicBool::new(false));
    let output_recorded = Arc::new(AtomicBool::new(false));
    let finished = collect_run(
        stdout,
        stderr,
        &owner,
        max_output,
        capture,
        deadline,
        stop,
        admission,
        ticket.clone(),
        output_completed.clone(),
        output_recorded.clone(),
    )
    .await;
    let outcome = match finished {
        Ok(run) => Ok(run),
        Err(error) => {
            let ended = if owner.deadline_end_failed.load(Ordering::SeqCst) {
                error
            } else {
                end_run(&owner, error).await
            };
            if let Some(ticket) = ticket.as_ref() {
                let output_write_unconfirmed = output_completed.load(Ordering::SeqCst)
                    && !output_recorded.load(Ordering::SeqCst);
                if !output_write_unconfirmed {
                    let output_state = if output_completed.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        match &ended {
                            BoundedError::OutputDrainTimedOut { .. } => Ok(()),
                            BoundedError::TimedOutWithOutput { .. } => ticket.output_drain_timed_out(),
                            _ => ticket.output_abandoned(),
                        }
                    };
                    if let Err(error) = output_state {
                        return Err(BoundedError::RecoveryRequired { hold_id: ticket.hold_id, reason: error.to_string() });
                    }
                    if is_confirmed(owner.authority()) {
                        if let Err(error) = ticket.termination_confirmed() {
                            return Err(BoundedError::RecoveryRequired { hold_id: ticket.hold_id, reason: error.to_string() });
                        }
                    }
                }
            }
            Err(ended)
        }
    };
    registry.prune();
    outcome
}

/// The authority of one bounded run. A run that ends with its tree confirmed
/// has no further effect. Any other exit, including the drop of the run's future
/// by a cancelled or panicking caller, requests the end of the tree. The tree is
/// already in the registry from its creation, so it stays reachable until a
/// confirmed end is observed.
struct RunOwner {
    authority: Option<ProcessAuthority>,
    _registration: Option<ResourceRegistration>,
    deadline_end_failed: AtomicBool,
}

impl RunOwner {
    fn authority(&self) -> &ProcessAuthority {
        self.authority
            .as_ref()
            .expect("a run owner holds its authority until it is dropped")
    }

    async fn end(&self, bound: Duration) -> Result<(), String> {
        if let Some(registration) = self._registration.as_ref() {
            registration.mark_end_requested();
        }
        self.authority().end(bound).await
    }
}

/// Authorities of every run tree that is not yet confirmed ended, from its
/// creation. A supervisor answers kill requests only while a sender for its
/// control channel exists, so a registry is what keeps a tree reachable after its
/// caller is gone, and what lets shutdown reach a run that is still in flight. A
/// tree leaves it once a confirmed end is observed; see [`RunRegistry::recover`].
#[derive(Clone)]
pub(crate) struct RunRegistry(Arc<StdMutex<RegistryState>>, Arc<Notify>);

/// The retained trees, and the resources a launch holds while it creates its tree.
struct RegistryState {
    retained: Vec<RetainedRun>,
    /// A path or Task Checkout held until registration, so aliases cannot admit
    /// conflicting launches for one Task.
    reserved: Vec<(Uuid, String, Option<Uuid>, ResourceAccess)>,
    recovery: Option<Arc<crate::resource_recovery::ResourceRecovery>>,
}

/// A retained tree and the resource its run acts on, if it has one.
struct RetainedRun {
    id: Uuid,
    resource: Option<String>,
    task_id: Option<Uuid>,
    access: ResourceAccess,
    authority: ProcessAuthority,
    active: Arc<AtomicBool>,
    hold: Option<crate::resource_recovery::ResourceHoldTicket>,
}

/// Marks one caller's ownership of a registered process as active. Dropping
/// the caller makes an unconfirmed tree eligible for later bounded recovery.
pub(crate) struct ResourceRegistration {
    registry: RunRegistry,
    active: Arc<AtomicBool>,
    authority: ProcessAuthority,
    end_requested: Arc<AtomicBool>,
    hold: Option<crate::resource_recovery::ResourceHoldTicket>,
    _hold_execution: Option<crate::resource_recovery::ResourceHoldExecution>,
}

impl ResourceRegistration {
    pub(crate) fn output_finished(&self, read_failed: bool) -> Result<(), String> {
        if let Some(hold) = &self.hold {
            let output = if read_failed { hold.output_read_failed() } else { hold.output_complete() };
            output.map_err(|error| format!("Could not record process output outcome: {error}"))?;
            hold.termination_confirmed().map_err(|error| format!("Could not record confirmed process termination: {error}"))?;
        }
        Ok(())
    }

    fn mark_end_requested(&self) {
        self.end_requested.store(true, Ordering::SeqCst);
    }

    pub(crate) fn request_end_once(&self) {
        if !is_confirmed(&self.authority)
            && self.end_requested.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
        {
            self.authority.request_kill();
        }
    }
}

impl Drop for ResourceRegistration {
    fn drop(&mut self) {
        if let Some(hold) = &self.hold {
            let _ = hold.output_abandoned();
        }
        self.request_end_once();
        self.active.store(false, Ordering::SeqCst);
        self.registry.prune();
        self.registry.1.notify_waiters();
    }
}

/// A resource reserved for one launch. The reservation ends when the guard drops.
pub(crate) struct Admission {
    registry: RunRegistry,
    reservation_id: Uuid,
    resource: Option<String>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        if self.resource.take().is_some() {
            let mut state = lock(&self.registry.0);
            if let Some(index) = state.reserved.iter().position(|(id, _, _, _)| *id == self.reservation_id) {
                state.reserved.remove(index);
            }
            drop(state);
            self.registry.1.notify_waiters();
        }
    }
}

type CapturedStreams = Result<(Vec<u8>, Vec<u8>), BoundedError>;

/// Owns bounded stream collection and its in-process admission guard.
struct OutputDrainOwner {
    streams: Option<std::pin::Pin<Box<dyn std::future::Future<Output = CapturedStreams> + Send>>>,
    admission: Option<Admission>,
    ticket: Option<crate::resource_recovery::ResourceHoldTicket>,
}

impl OutputDrainOwner {
    fn new(
        streams: std::pin::Pin<Box<dyn std::future::Future<Output = CapturedStreams> + Send>>,
        admission: Admission,
        ticket: Option<crate::resource_recovery::ResourceHoldTicket>,
    ) -> Self {
        Self { streams: Some(streams), admission: Some(admission), ticket }
    }

    fn stream(&mut self) -> std::pin::Pin<&mut (dyn std::future::Future<Output = CapturedStreams> + Send)> {
        self.streams.as_mut().expect("output streams are owned until completion").as_mut()
    }

    fn streams_completed(&mut self) {
        self.streams.take();
    }

    fn streams_abandoned(&mut self) {
        self.streams.take();
        if let Some(ticket) = self.ticket.as_ref() {
            let _ = ticket.output_abandoned();
        }
    }

    fn drain_timed_out(&mut self) -> Result<(), BoundedError> {
        self.streams.take();
        if let Some(ticket) = self.ticket.as_ref() {
            ticket.output_drain_timed_out().map_err(|error| BoundedError::RecoveryRequired {
                hold_id: ticket.hold_id,
                reason: error.to_string(),
            })?;
        }
        Ok(())
    }

    fn complete(&mut self) {
        self.streams.take();
        self.admission.take();
    }
}

impl Drop for OutputDrainOwner {
    fn drop(&mut self) {
        if self.streams.is_some() {
            if let Some(ticket) = self.ticket.as_ref() {
                let _ = ticket.output_abandoned();
            }
        }
    }
}

/// The registry of this process. Every bounded run tree is kept here until confirmed.
pub(crate) static RETAINED: LazyLock<RunRegistry> = LazyLock::new(RunRegistry::new);

impl RunRegistry {
    pub(crate) fn new() -> Self {
        Self(
            Arc::new(StdMutex::new(RegistryState { retained: Vec::new(), reserved: Vec::new(), recovery: None })),
            Arc::new(Notify::new()),
        )
    }

    pub(crate) fn configure_recovery(
        &self,
        recovery: Arc<crate::resource_recovery::ResourceRecovery>,
    ) -> Result<(), ()> {
        let mut state = lock(&self.0);
        if state.recovery.is_some() || !state.retained.is_empty() || !state.reserved.is_empty() {
            return Err(());
        }
        state.recovery = Some(recovery);
        Ok(())
    }

    pub(crate) fn configure_resource_recovery(
        recovery: Arc<crate::resource_recovery::ResourceRecovery>,
    ) -> Result<(), ()> {
        RETAINED.configure_recovery(recovery)
    }

    fn recovery(&self) -> Option<Arc<crate::resource_recovery::ResourceRecovery>> {
        lock(&self.0).recovery.clone()
    }

    fn resource_key(&self, resource: &str) -> Result<String, ()> {
        if self.recovery().is_some() {
            crate::resource_recovery::stable_resource_path(std::path::Path::new(resource))
                .map_err(|_| ())
        } else {
            Ok(resource.to_owned())
        }
    }

    fn register(
        &self,
        resource: Option<String>,
        authority: ProcessAuthority,
    ) -> ResourceRegistration {
        self.register_access(resource, authority, ResourceAccess::Exclusive)
    }

    fn register_access(
        &self,
        resource: Option<String>,
        authority: ProcessAuthority,
        access: ResourceAccess,
    ) -> ResourceRegistration {
        self.register_access_with_hold(resource, None, authority, access, None)
    }

    fn register_access_with_hold(
        &self,
        resource: Option<String>,
        task_id: Option<Uuid>,
        authority: ProcessAuthority,
        access: ResourceAccess,
        hold: Option<crate::resource_recovery::ResourceHoldTicket>,
    ) -> ResourceRegistration {
        self.prune();
        let resource = resource.map(|resource| self.resource_key(&resource).unwrap_or(resource));
        let active = Arc::new(AtomicBool::new(true));
        let end_requested = Arc::new(AtomicBool::new(false));
        let mut state = lock(&self.0);
        state.retained.push(RetainedRun { id: Uuid::new_v4(), resource, task_id, access, authority, active: active.clone(), hold: hold.clone() });
        let authority = state.retained.last().expect("just inserted").authority.clone();
        ResourceRegistration { registry: self.clone(), active, authority, end_requested, hold: hold.clone(), _hold_execution: None }
    }

    /// Checks `resource` and reserves it under one lock take. Refused while an
    /// unconfirmed tree on it is retained, or another launch on it is in progress.
    /// `None` never reserves.
    fn admit(&self, resource: Option<&str>) -> Result<Admission, ()> {
        self.admit_access(resource, ResourceAccess::Exclusive)
    }

    fn admit_access(&self, resource: Option<&str>, access: ResourceAccess) -> Result<Admission, ()> {
        let Some(resource) = resource else {
            return Ok(Admission { registry: self.clone(), reservation_id: Uuid::new_v4(), resource: None });
        };
        let resource = self.resource_key(resource)?;
        if self.recovery().is_some_and(|recovery| recovery.blocks_resource(&resource, access.into()).unwrap_or(true)) {
            return Err(());
        }
        let mut state = lock(&self.0);
        let retained = state
            .retained
            .iter()
            .any(|held| {
                held.resource.as_deref() == Some(resource.as_str())
                    && access.conflicts(held.access)
                    && !is_confirmed(&held.authority)
            });
        if retained || state.reserved.iter().any(|(_, key, _, reserved)| key == &resource && access.conflicts(*reserved)) {
            return Err(());
        }
        let reservation_id = Uuid::new_v4();
        state.reserved.push((reservation_id, resource.clone(), None, access));
        Ok(Admission { registry: self.clone(), reservation_id, resource: Some(resource) })
    }

    /// Reserves a resource before checking or recovering any older tree on it.
    /// The reservation remains held across recovery and the caller's launch, so
    /// another process cannot enter between confirmation and admission.
    fn reserve_for_recovery(
        &self,
        resource: &str,
        task_id: Option<Uuid>,
        access: ResourceAccess,
    ) -> Result<(Admission, bool), ()> {
        let resource = self.resource_key(resource)?;
        self.prune();
        let recovery = self.recovery();
        let durable_block = recovery.as_ref().is_some_and(|recovery| {
            recovery
                .blocks_resource_for_task(&resource, access.into(), task_id)
                .unwrap_or(true)
        });
        let mut state = lock(&self.0);
        if state
            .reserved
            .iter()
            .any(|(_, key, reserved_task, reserved)| {
                (key == &resource || task_id.is_some_and(|task_id| *reserved_task == Some(task_id)))
                    && access.conflicts(*reserved)
            })
        {
            return Err(());
        }
        let matching = state.retained.iter().filter(|held| {
            (held.resource.as_deref() == Some(resource.as_str())
                || task_id.is_some_and(|task_id| held.task_id == Some(task_id)))
                && access.conflicts(held.access)
                && !is_confirmed(&held.authority)
        });
        let mut needs_recovery = false;
        for held in matching {
            if held.active.load(Ordering::SeqCst) {
                return Err(());
            }
            needs_recovery = true;
        }
        if durable_block {
            let recoverable_holds: Vec<_> = state
                .retained
                .iter()
                .filter(|held| {
                    (held.resource.as_deref() == Some(resource.as_str())
                        || task_id.is_some_and(|task_id| held.task_id == Some(task_id)))
                        && access.conflicts(held.access)
                        && !held.active.load(Ordering::SeqCst)
                        && !is_confirmed(&held.authority)
                })
                .filter_map(|held| held.hold.as_ref().map(|ticket| ticket.hold_id))
                .collect();
            if !recovery.as_ref().is_some_and(|recovery| {
                recovery
                    .blocks_resource_except_for_task(&resource, access.into(), task_id, &recoverable_holds)
                    .is_ok_and(|blocked| !blocked)
            }) {
                return Err(());
            }
        }
        let reservation_id = Uuid::new_v4();
        state.reserved.push((reservation_id, resource.clone(), task_id, access));
        Ok((
            Admission {
                registry: self.clone(),
                reservation_id,
                resource: Some(resource),
            },
            needs_recovery,
        ))
    }

    /// Reserves a resource and confirms any older retained process before
    /// returning admission. Uncertain ownership still refuses the operation.
    #[cfg(test)]
    async fn admit_recovering(
        &self,
        resource: &str,
        bound: Duration,
    ) -> Result<Admission, ()> {
        self.admit_recovering_access(resource, ResourceAccess::Exclusive, bound).await
    }

    #[cfg(test)]
    async fn admit_recovering_access(
        &self,
        resource: &str,
        access: ResourceAccess,
        bound: Duration,
    ) -> Result<Admission, ()> {
        self.admit_recovering_task_access(resource, access, None, bound).await
    }

    async fn admit_recovering_task_access(
        &self,
        resource: &str,
        access: ResourceAccess,
        task_id: Option<Uuid>,
        bound: Duration,
    ) -> Result<Admission, ()> {
        let resource = self.resource_key(resource)?;
        loop {
            let changed = self.1.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.reserve_for_recovery(&resource, task_id, access) {
                Ok((admission, needs_recovery)) => {
                    if needs_recovery {
                        let retained = self.recover_conflicting(&resource, task_id, access, bound).await;
                        let durable = self.recovery().is_some_and(|recovery| {
                            recovery
                                .blocks_resource_for_task(&resource, access.into(), task_id)
                                .unwrap_or(true)
                        });
                        if retained != 0 || durable {
                            drop(admission);
                            return Err(());
                        }
                    }
                    return Ok(admission);
                }
                Err(()) => {
                    let durable_block = self.recovery().is_some_and(|recovery| {
                        recovery
                            .blocks_resource_for_task(&resource, access.into(), task_id)
                            .unwrap_or(true)
                    });
                    if durable_block {
                        let state = lock(&self.0);
                        let owner_can_change = state.retained.iter().any(|held| {
                            (held.resource.as_deref() == Some(resource.as_str())
                                || task_id.is_some_and(|task_id| held.task_id == Some(task_id)))
                                && access.conflicts(held.access)
                                && (held.active.load(Ordering::SeqCst) || !is_confirmed(&held.authority))
                        });
                        if !owner_can_change {
                            return Err(());
                        }
                    }
                    changed.await;
                }
            }
        }
    }

    /// Whether an unconfirmed tree of a run on `resource` is still retained.
    /// Matches the resource exactly, never by executable name.
    #[cfg(test)]
    fn unresolved_for(&self, resource: &str) -> bool {
        lock(&self.0)
            .retained
            .iter()
            .any(|held| held.resource.as_deref() == Some(resource) && !is_confirmed(&held.authority))
    }

    /// Drops the confirmed trees. Called when a run finishes, so an ordinary run
    /// leaves nothing behind.
    fn prune(&self) {
        let confirmed: Vec<_> = lock(&self.0)
            .retained
            .iter()
            .filter(|held| is_confirmed(&held.authority))
            .map(|held| (held.id, held.hold.clone()))
            .collect();
        let removable: Vec<_> = confirmed
            .into_iter()
            .filter_map(|(id, hold)| match hold {
                Some(hold) if hold.termination_confirmed().is_err() => None,
                _ => Some(id),
            })
            .collect();
        if !removable.is_empty() {
            lock(&self.0)
                .retained
                .retain(|held| !removable.contains(&held.id) || !is_confirmed(&held.authority));
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        lock(&self.0).retained.len()
    }

    /// Requests the end of every retained tree that is not yet confirmed, waiting
    /// at most `bound` for each. Returns how many remain unconfirmed; they stay
    /// retained. This is the explicit recovery path for callers that need the
    /// tree's resources released, and for shutdown.
    pub(crate) async fn recover(&self, bound: Duration) -> usize {
        self.recover_on(None, bound).await
    }

    /// [`RunRegistry::recover`] for the trees on `resource`, or on every resource
    /// when `None`. Only a tree whose supervisor confirmed its end leaves the
    /// registry, and never by key.
    pub(crate) async fn recover_on(&self, resource: Option<&str>, bound: Duration) -> usize {
        self.recover_matching(resource, None, None, bound).await
    }

    async fn recover_conflicting(
        &self,
        resource: &str,
        task_id: Option<Uuid>,
        access: ResourceAccess,
        bound: Duration,
    ) -> usize {
        self.recover_matching(Some(resource), task_id, Some(access), bound).await
    }

    async fn recover_matching(
        &self,
        resource: Option<&str>,
        task_id: Option<Uuid>,
        access: Option<ResourceAccess>,
        bound: Duration,
    ) -> usize {
        self.prune();
        let pending: Vec<ProcessAuthority> = {
            let state = lock(&self.0);
            state
                .retained
                .iter()
                .filter(|held| {
                    resource.is_none_or(|resource| held.resource.as_deref() == Some(resource))
                        || task_id.is_some_and(|task_id| held.task_id == Some(task_id))
                })
                .filter(|held| access.is_none_or(|access| access.conflicts(held.access)))
                .filter(|held| !held.active.load(Ordering::SeqCst))
                .map(|held| held.authority.clone())
                .collect()
        };
        // Concurrent, so one tree that cannot be confirmed does not delay the others.
        let _outcomes = futures::future::join_all(pending.iter().map(|authority| authority.end(bound))).await;
        self.prune();
        let state = lock(&self.0);
        state
            .retained
            .iter()
            .filter(|held| {
                resource.is_none_or(|resource| held.resource.as_deref() == Some(resource))
                    || task_id.is_some_and(|task_id| held.task_id == Some(task_id))
            })
            .filter(|held| access.is_none_or(|access| access.conflicts(held.access)))
            .count()
    }
}

/// Registers a process tree that was launched by a provider runner rather than
/// by [`run_bounded_on`]. Provider launches and bounded helpers share this
/// registry, so an unconfirmed process blocks another operation on the same
/// checkout until its authority confirms termination.
pub(crate) fn register_retained_on(
    resource: &str,
    authority: ProcessAuthority,
) -> ResourceRegistration {
    RETAINED.register(Some(resource.to_owned()), authority)
}

pub(crate) fn register_retained_shared_on(
    resource: &str,
    authority: ProcessAuthority,
) -> ResourceRegistration {
    RETAINED.register_access(Some(resource.to_owned()), authority, ResourceAccess::Shared)
}

pub(crate) fn register_retained_task_on(
    task_id: Uuid,
    resource: &str,
    authority: ProcessAuthority,
    access: ResourceAccess,
) -> ResourceRegistration {
    RETAINED.register_access_with_hold(
        Some(resource.to_owned()),
        Some(task_id),
        authority,
        access,
        None,
    )
}

pub(crate) fn register_retained_task_with_hold_on(
    task_id: Uuid,
    resource: &str,
    authority: ProcessAuthority,
    access: ResourceAccess,
    hold: crate::resource_recovery::ResourceHoldTicket,
    execution: crate::resource_recovery::ResourceHoldExecution,
) -> ResourceRegistration {
    let mut registration = RETAINED.register_access_with_hold(
        Some(resource.to_owned()), Some(task_id), authority, access, Some(hold),
    );
    registration._hold_execution = Some(execution);
    registration
}

/// Whether the authority's supervisor has confirmed its tree ended.
fn is_confirmed(authority: &ProcessAuthority) -> bool {
    matches!(
        &*authority.exit_receiver().borrow(),
        Some(Ok(Exit { group: TreeEnd::Confirmed, .. }))
    )
}

/// [`RunRegistry::recover`] on the process registry.
pub(crate) async fn recover_retained(bound: Duration) -> usize {
    RETAINED.recover(bound).await
}

/// Reserves `resource` in the process registry for a caller that acts on it
/// without launching a tree, such as a removal. Refused while an unconfirmed
/// tree on it is retained or a launch on it is in progress. The reservation
/// ends when the returned guard drops, so nothing can be admitted in between.
pub(crate) async fn reserve_resource(resource: &str) -> Result<Admission, ()> {
    reserve_resource_access(resource, ResourceAccess::Exclusive).await
}

pub(crate) async fn reserve_shared_resource(resource: &str) -> Result<Admission, ()> {
    reserve_resource_access(resource, ResourceAccess::Shared).await
}

pub(crate) struct TaskResourceAdmission {
    pub(crate) admission: Admission,
    pub(crate) hold: Option<crate::resource_recovery::ResourceHoldTicket>,
    pub(crate) execution: Option<crate::resource_recovery::ResourceHoldExecution>,
}

pub(crate) async fn reserve_task_resource(
    task_id: Uuid,
    resource: &str,
    access: ResourceAccess,
) -> Result<Admission, ()> {
    reserve_resource_access_for_task(&RETAINED, resource, access, Some(task_id)).await
}

pub(crate) async fn reserve_task_resource_with_hold(
    task_id: Uuid,
    resource: &str,
    access: ResourceAccess,
    recovery: Arc<crate::resource_recovery::ResourceRecovery>,
) -> Result<TaskResourceAdmission, String> {
    reserve_task_resource_with_hold_on(&RETAINED, task_id, resource, access, recovery).await
}

async fn reserve_task_resource_with_hold_on(
    registry: &RunRegistry,
    task_id: Uuid,
    resource: &str,
    access: ResourceAccess,
    recovery: Arc<crate::resource_recovery::ResourceRecovery>,
) -> Result<TaskResourceAdmission, String> {
    let admission = reserve_resource_access_for_task(registry, resource, access, Some(task_id))
        .await.map_err(|()| "an earlier process on this Task Checkout is not confirmed ended".to_string())?;
    let (hold, execution) = recovery.mark_operation_started(Some(task_id), resource, access.into())
        .map_err(|error| format!("Could not persist Task resource recovery intent: {error}"))?;
    Ok(TaskResourceAdmission { admission, hold: Some(hold), execution: Some(execution) })
}

async fn reserve_resource_access(resource: &str, access: ResourceAccess) -> Result<Admission, ()> {
    reserve_resource_access_for_task(&RETAINED, resource, access, None).await
}

pub(crate) async fn reserve_resource_with_registry(
    registry: &RunRegistry,
    resource: &str,
) -> Result<Admission, ()> {
    reserve_resource_access_for_task(registry, resource, ResourceAccess::Exclusive, None).await
}

async fn reserve_resource_access_for_task(
    registry: &RunRegistry,
    resource: &str,
    access: ResourceAccess,
    task_id: Option<Uuid>,
) -> Result<Admission, ()> {
    let (admission, needs_recovery) = registry.reserve_for_recovery(resource, task_id, access)?;
    if needs_recovery {
        let retained = registry.recover_conflicting(resource, task_id, access, CONFIRM_WAIT).await;
        let durable = registry.recovery().is_some_and(|recovery| {
            recovery.blocks_resource_for_task(resource, access.into(), task_id).unwrap_or(true)
        });
        if retained != 0 || durable {
            drop(admission);
            return Err(());
        }
    }
    Ok(admission)
}

/// Retains `authority` under `resource`, as a launch does, for tests of the gate.
#[cfg(all(test, unix))]
pub(crate) fn retain_for_test(resource: &str, authority: ProcessAuthority) {
    drop(RETAINED.register(Some(resource.to_owned()), authority));
}

/// Admission, targeted recovery and release in a [`RunRegistry`]. The owners are
/// fakes, and these are not unix-only, so they run on every platform.
#[cfg(test)]
mod registry_tests {
    use super::*;
    use crate::process_tree::fake_authority;
    use crate::resource_recovery::{ResourceHoldAccess, ResourceHoldState, ResourceRecovery};
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::SeqCst;

    #[tokio::test]
    async fn task_helper_admission_persists_before_launch_and_blocks_after_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "checkout", "other"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(crate::config::paths::AppPaths::with_roots(
            dir.path().join("config"), dir.path().join("data"), dir.path().join("cache"), dir.path().join("runtime"),
        ));
        let recovery = Arc::new(ResourceRecovery::open(storage.clone()).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let task_id = Uuid::new_v4();
        let admission = reserve_task_resource_with_hold_on(
            &registry, task_id, checkout.to_str().unwrap(), ResourceAccess::Exclusive, recovery.clone(),
        ).await.unwrap();
        let records = storage.resource_recovery_records().unwrap();
        assert_eq!(records.len(), 1, "durable intent exists before the caller can launch");
        assert_eq!(records[0].task_id, Some(task_id));
        assert_eq!(records[0].resource_path, std::fs::canonicalize(&checkout).unwrap().to_string_lossy());
        assert!(recovery.blocks_resource(checkout.to_str().unwrap(), ResourceHoldAccess::Exclusive).unwrap());

        let reloaded = Arc::new(ResourceRecovery::open(storage.clone()).unwrap());
        let restarted = RunRegistry::new();
        restarted.configure_recovery(reloaded).unwrap();
        assert!(reserve_resource_with_registry(&restarted, checkout.to_str().unwrap()).await.is_err());
        assert!(reserve_resource_with_registry(&restarted, dir.path().join("other").to_str().unwrap()).await.is_ok());

        let hold = admission.hold.as_ref().unwrap();
        hold.output_complete().unwrap();
        hold.termination_confirmed().unwrap();
        drop(admission.execution);
        drop(admission.admission);
        let after_resolution = Arc::new(ResourceRecovery::open(storage).unwrap());
        assert!(!after_resolution.blocks_resource(checkout.to_str().unwrap(), ResourceHoldAccess::Exclusive).unwrap());
        let resolved_registry = RunRegistry::new();
        resolved_registry.configure_recovery(after_resolution).unwrap();
        assert!(reserve_resource_with_registry(&resolved_registry, checkout.to_str().unwrap()).await.is_ok());
    }

    #[tokio::test]
    async fn durable_hold_allows_owner_recovery_then_requires_explicit_resolution() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "checkout"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage =
            crate::config::Storage::with_paths(crate::config::paths::AppPaths::with_roots(
                dir.path().join("config"),
                dir.path().join("data"),
                dir.path().join("cache"),
                dir.path().join("runtime"),
            ));
        let recovery = Arc::new(ResourceRecovery::open(storage.clone()).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let (ticket, execution) = recovery
            .begin(None, &checkout, ResourceHoldAccess::Exclusive)
            .unwrap();
        ticket.output_abandoned().unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            count.store(attempt, SeqCst);
            attempt >= 3
        });
        let recovery_authority = authority.clone();
        let registration = registry.register_access_with_hold(
            Some(checkout.to_string_lossy().into_owned()),
            None,
            authority,
            ResourceAccess::Exclusive,
            Some(ticket.clone()),
        );

        assert!(
            registry
                .admit_access(Some(checkout.to_str().unwrap()), ResourceAccess::Exclusive)
                .is_err()
        );
        assert_eq!(attempts.load(SeqCst), 0, "an active owner is not signalled");
        drop(registration);
        drop(execution);
        assert!(
            registry
                .admit_recovering_access(
                    checkout.to_str().unwrap(),
                    ResourceAccess::Exclusive,
                    Duration::from_millis(10),
                )
                .await
                .is_err(),
            "first abandoned-owner recovery remains uncertain"
        );
        assert!(
            recovery
                .blocks_resource(checkout.to_str().unwrap(), ResourceHoldAccess::Exclusive)
                .unwrap()
        );
        recovery_authority
            .end(Duration::from_millis(10))
            .await
            .expect("the abandoned owner can confirm between admission attempts");
        let filename = format!("resource-hold-{}.json", ticket.hold_id);
        let fault = slashit_durable_fs::fault::fail_at_file(
            slashit_durable_fs::Stage::SyncDirectory,
            std::io::ErrorKind::Other,
            &filename,
        );
        assert!(registry
            .admit_recovering_access(
                checkout.to_str().unwrap(),
                ResourceAccess::Exclusive,
                Duration::from_millis(10),
            )
            .await
            .is_err(), "failed durable cleanup keeps admission blocked");
        assert_eq!(
            registry.len(),
            1,
            "the authority remains available for another cleanup attempt"
        );
        drop(fault);

        assert!(registry
            .admit_recovering_access(
                checkout.to_str().unwrap(),
                ResourceAccess::Exclusive,
                Duration::from_millis(10),
            )
            .await
            .is_err(), "confirmed process cleanup cannot resolve abandoned output");
        assert_eq!(attempts.load(SeqCst), 3);
        let record = recovery.unresolved();
        assert_eq!(record.len(), 1);
        assert_eq!(record[0].output, crate::resource_recovery::ResourceOutputState::Abandoned);
        assert!(record[0].termination_confirmed);
        assert!(recovery
            .blocks_resource(checkout.to_str().unwrap(), ResourceHoldAccess::Exclusive)
            .unwrap());
        let restarted = ResourceRecovery::open(storage.clone()).unwrap();
        assert_eq!(restarted.unresolved()[0].id, ticket.hold_id);
        let records = storage.resource_recovery_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, ticket.hold_id);
        assert_eq!(records[0].state, ResourceHoldState::Unresolved);
    }

    #[tokio::test]
    async fn unresolved_task_hold_blocks_its_relocated_checkout_after_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "old-checkout", "new-checkout"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(
            crate::config::paths::AppPaths::with_roots(
                dir.path().join("config"),
                dir.path().join("data"),
                dir.path().join("cache"),
                dir.path().join("runtime"),
            ),
        );
        let task_id = Uuid::new_v4();
        let recovery = Arc::new(crate::resource_recovery::ResourceRecovery::open(storage.clone()).unwrap());
        let (ticket, execution) = recovery
            .begin(
                Some(task_id),
                &dir.path().join("old-checkout"),
                ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_abandoned().unwrap();
        drop(execution);

        let recovery = Arc::new(crate::resource_recovery::ResourceRecovery::open(storage).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let relocated = dir.path().join("new-checkout");
        assert!(recovery
            .blocks_resource_for_task(
                relocated.to_str().unwrap(),
                ResourceHoldAccess::Exclusive,
                Some(task_id),
            )
            .unwrap());
        assert!(registry
            .admit_recovering_task_access(
                relocated.to_str().unwrap(),
                ResourceAccess::Exclusive,
                Some(task_id),
                Duration::from_millis(10),
            )
            .await
            .is_err(), "an unresolved durable hold refuses admission promptly");

        let independent = registry
            .admit_recovering_task_access(
                relocated.to_str().unwrap(),
                ResourceAccess::Exclusive,
                Some(Uuid::new_v4()),
                Duration::from_millis(10),
            )
            .await
            .expect("a hold on one Task Checkout does not block an independent Task");
        drop(independent);
    }

    #[tokio::test]
    async fn persisted_hold_blocks_admission_after_checkout_directory_is_removed() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "checkout"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(
            crate::config::paths::AppPaths::with_roots(
                dir.path().join("config"),
                dir.path().join("data"),
                dir.path().join("cache"),
                dir.path().join("runtime"),
            ),
        );
        let recovery =
            Arc::new(crate::resource_recovery::ResourceRecovery::open(storage.clone()).unwrap());
        let checkout = dir.path().join("checkout");
        let (ticket, execution) = recovery
            .begin(
                None,
                &checkout,
                crate::resource_recovery::ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_abandoned().unwrap();
        drop(execution);
        std::fs::remove_dir_all(&checkout).unwrap();

        let restarted =
            Arc::new(crate::resource_recovery::ResourceRecovery::open(storage).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(restarted).unwrap();
        assert!(registry
            .admit_access(Some(checkout.to_str().unwrap()), ResourceAccess::Exclusive)
            .is_err());
    }

    #[tokio::test]
    async fn active_owner_still_blocks_admission_after_checkout_directory_is_removed() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "checkout"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(
            crate::config::paths::AppPaths::with_roots(
                dir.path().join("config"),
                dir.path().join("data"),
                dir.path().join("cache"),
                dir.path().join("runtime"),
            ),
        );
        let recovery =
            Arc::new(crate::resource_recovery::ResourceRecovery::open(storage).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery).unwrap();
        let checkout = dir.path().join("checkout");
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed_attempts = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            observed_attempts.store(attempt, SeqCst);
            false
        });
        let registration =
            registry.register(Some(checkout.to_string_lossy().into_owned()), authority);
        std::fs::remove_dir_all(&checkout).unwrap();

        assert!(registry
            .reserve_for_recovery(
                checkout.to_str().unwrap(),
                Some(Uuid::new_v4()),
                ResourceAccess::Exclusive,
            )
            .is_err());
        assert_eq!(attempts.load(SeqCst), 0, "the active owner is not signaled");
        drop(registration);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_durable_resource_intent_prevents_child_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        for name in ["config", "data", "cache", "runtime", "checkout"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(crate::config::paths::AppPaths::with_roots(
            dir.path().join("config"), dir.path().join("data"), dir.path().join("cache"), dir.path().join("runtime"),
        ));
        let recovery = Arc::new(crate::resource_recovery::ResourceRecovery::open(storage).unwrap());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery).unwrap();
        std::fs::remove_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config"), b"not a directory").unwrap();

        let launch_marker = dir.path().join("child-launched");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "touch \"$LAUNCH_MARKER\""])
            .env("LAUNCH_MARKER", &launch_marker);
        let result = run_bounded_with(
            &mut command,
            Duration::from_secs(2),
            1024,
            std::future::pending(),
            Some(dir.path().join("checkout").to_str().unwrap()),
            &registry,
            start_tree,
        ).await;

        assert!(matches!(result, Err(BoundedError::NotStarted(_))));
        assert!(!launch_marker.exists(), "the child cannot launch until the intent is durable");
    }

    #[tokio::test]
    async fn a_retained_tree_on_a_resource_refuses_admission_and_leaves_others_alone() {
        let registry = RunRegistry::new();
        registry.register(Some("A".to_owned()), fake_authority(|_| false).0);
        // Negative control: `admit` refuses every resource while any tree is retained, not only the tree's own resource.
        assert!(registry.admit(Some("A")).is_err(), "the resource of the retained tree is refused");
        assert!(registry.admit(Some("B")).is_ok(), "another resource is admitted");
        assert!(registry.admit(None).is_ok(), "a run with no resource is never refused");
    }

    #[tokio::test]
    async fn a_refused_resource_is_rechecked_and_admitted_after_confirmation() {
        let registry = RunRegistry::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            count.store(attempt, SeqCst);
            attempt >= 3
        });
        let active = RunOwner {
            authority: Some(authority.clone()),
            deadline_end_failed: AtomicBool::new(false),
            _registration: Some(registry.register(Some("checkout".to_owned()), authority)),
        };
        let bound = Duration::from_millis(10);

        let mut waiting = Box::pin(registry.admit_recovering("checkout", bound));
        tokio::select! {
            _ = &mut waiting => panic!("an active resource remains reserved until its owner drops"),
            _ = tokio::task::yield_now() => {}
        }
        drop(active);
        assert!(waiting.await.is_err(), "the first bounded recheck remains uncertain");
        assert!(attempts.load(SeqCst) >= 2, "owner drop and recovery both request termination");
        assert!(registry.unresolved_for("checkout"), "uncertain ownership remains retained");

        let admission = registry
            .admit_recovering("checkout", bound)
            .await
            .expect("the second recovery confirms the old tree before admitting the new run");
        assert_eq!(attempts.load(SeqCst), 3);
        assert!(!registry.unresolved_for("checkout"));
        assert!(registry.admit(Some("checkout")).is_err(), "the admitted launch holds its reservation");
        drop(admission);
        assert!(registry.admit(Some("checkout")).is_ok(), "the resource is available after the launch guard drops");
    }

    #[tokio::test]
    async fn dropping_a_provider_registration_signals_once_and_keeps_recovery_authority() {
        let registry = RunRegistry::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            count.store(attempt, SeqCst);
            attempt >= 3
        });
        let registration = registry.register(Some("provider-checkout".to_owned()), authority);
        assert!(registry.unresolved_for("provider-checkout"));
        drop(registration);
        tokio::time::timeout(Duration::from_millis(100), async {
            while attempts.load(SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dropping a provider registration sends its termination request");
        assert_eq!(attempts.load(SeqCst), 1, "provider drop signals once");
        assert!(registry.unresolved_for("provider-checkout"), "unconfirmed authority remains retained");

        assert!(registry
            .admit_recovering("provider-checkout", Duration::from_millis(10))
            .await
            .is_err());
        assert_eq!(attempts.load(SeqCst), 2, "first bounded recheck remains uncertain");
        assert!(registry.unresolved_for("provider-checkout"));
        assert!(registry
            .admit_recovering("provider-checkout", Duration::from_millis(10))
            .await
            .is_ok());
        assert_eq!(attempts.load(SeqCst), 3, "later recheck confirms and releases the resource");
        assert!(!registry.unresolved_for("provider-checkout"));
    }

    #[test]
    fn two_admissions_on_one_resource_admit_exactly_one() {
        let registry = RunRegistry::new();
        // Negative control: `admit` stops recording its reservation, so a second admission passes while the first is held.
        let first = registry.admit(Some("K")).unwrap();
        assert!(registry.admit(Some("K")).is_err(), "a second admission waits for the first");
        drop(first);
        assert!(registry.admit(Some("K")).is_ok(), "the reservation ends with its guard");
    }

    #[tokio::test]
    async fn shared_review_admissions_coexist_and_block_a_writer() {
        let registry = RunRegistry::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            count.store(attempt, SeqCst);
            false
        });
        let active_review = registry.register_access(
            Some("checkout".to_owned()),
            authority,
            ResourceAccess::Shared,
        );

        let review_a = registry.admit_access(Some("checkout"), ResourceAccess::Shared).unwrap();
        let review_b = registry.admit_access(Some("checkout"), ResourceAccess::Shared).unwrap();
        assert!(registry.admit_access(Some("checkout"), ResourceAccess::Exclusive).is_err());
        assert_eq!(attempts.load(SeqCst), 0, "compatible active reviewers are never signalled");

        drop(review_a);
        assert!(registry.admit_access(Some("checkout"), ResourceAccess::Shared).is_ok());
        drop(review_b);
        drop(active_review);
    }

    #[test]
    fn task_reservations_serialize_conflicting_access_across_checkout_paths() {
        let registry = RunRegistry::new();
        let task_id = Uuid::new_v4();
        let (first, needs_recovery) = registry
            .reserve_for_recovery("old-checkout", Some(task_id), ResourceAccess::Exclusive)
            .unwrap();
        assert!(!needs_recovery);
        assert!(registry
            .reserve_for_recovery("relocated-checkout", Some(task_id), ResourceAccess::Shared)
            .is_err());

        let (independent, _) = registry
            .reserve_for_recovery("independent-checkout", Some(Uuid::new_v4()), ResourceAccess::Exclusive)
            .unwrap();
        drop(independent);
        drop(first);

        assert!(registry
            .reserve_for_recovery("relocated-checkout", Some(task_id), ResourceAccess::Exclusive)
            .is_ok());
    }

    #[tokio::test]
    async fn a_writer_waits_for_active_shared_review_without_signalling_it() {
        let registry = RunRegistry::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let (authority, _) = fake_authority(move |attempt| {
            count.store(attempt, SeqCst);
            attempt >= 3
        });
        let active_review = registry.register_access(
            Some("checkout".to_owned()),
            authority,
            ResourceAccess::Shared,
        );
        let mut writer = Box::pin(registry.admit_recovering_access(
            "checkout",
            ResourceAccess::Exclusive,
            Duration::from_millis(10),
        ));
        tokio::select! {
            _ = &mut writer => panic!("a writer must wait while a reviewer is active"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(attempts.load(SeqCst), 0, "the active reviewer is not treated as abandoned");

        drop(active_review);
        assert!(writer.await.is_err(), "the first cleanup attempt remains uncertain");
        assert!(registry.unresolved_for("checkout"), "uncertain abandoned review remains recoverable");
        let writer = registry
            .admit_recovering_access("checkout", ResourceAccess::Exclusive, Duration::from_millis(10))
            .await
            .expect("confirmed cleanup admits the conflicting writer");
        assert_eq!(attempts.load(SeqCst), 3);
        assert!(!registry.unresolved_for("checkout"));
        drop(writer);
    }

    #[tokio::test]
    async fn recover_on_a_resource_never_removes_another_resource_tree() {
        let registry = RunRegistry::new();
        let (retained_a, kills_a) = fake_authority(|_| false);
        let active_a = registry.register(Some("A".to_owned()), retained_a);
        let active_b = registry.register(Some("B".to_owned()), fake_authority(|attempt| attempt >= 2).0);
        drop(active_b);
        // Negative control: `recover_on` ignores its resource filter and asks every retained tree to end.
        assert_eq!(registry.recover_on(Some("B"), Duration::from_secs(5)).await, 0, "the confirmed B tree ends");
        assert!(registry.unresolved_for("A"), "the A tree is still retained");
        assert_eq!(registry.len(), 1, "only the confirmed B tree left the registry");
        assert_eq!(kills_a.load(SeqCst), 0, "the A owner was never asked to end");
        drop(active_a);
    }

    #[tokio::test]
    async fn a_cancelled_recovery_keeps_the_tree_retained() {
        let registry = RunRegistry::new();
        registry.register(Some("K".to_owned()), fake_authority(|attempt| attempt >= 3).0);
        // Negative control: `recover_on` removes the matching trees from the registry before it awaits their ends.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            registry.recover_on(Some("K"), Duration::from_secs(60)),
        )
        .await;
        assert!(cancelled.is_err(), "the recovery was still waiting when it was cancelled");
        assert!(registry.unresolved_for("K"), "a cancelled recovery keeps its tree retained");
        assert_eq!(registry.len(), 1, "the tree was not removed by the cancelled call");
    }

    #[tokio::test]
    async fn a_confirmed_tree_is_released_once_and_never_by_key() {
        let registry = RunRegistry::new();
        let (first, first_kills) = fake_authority(|attempt| attempt >= 2);
        registry.register(Some("K".to_owned()), first);
        // Two recoveries of one key run at once. Each takes its snapshot while the tree is still unconfirmed.
        let (one, two) = tokio::join!(
            registry.recover_on(Some("K"), Duration::from_secs(5)),
            registry.recover_on(Some("K"), Duration::from_secs(5)),
        );
        assert_eq!((one, two), (0, 0), "both recoveries see the tree confirmed");
        registry.register(Some("K".to_owned()), fake_authority(|_| false).0);
        // Negative control: `recover_on` drops its snapshot's trees by resource key (the final `retain` matches the resource) instead of by confirmed end.
        assert_eq!(
            registry.recover_on(Some("K"), Duration::from_millis(50)).await,
            1,
            "the unconfirmed tree stays unconfirmed"
        );
        assert!(registry.unresolved_for("K"), "an unconfirmed tree under the same key stays retained");
        assert_eq!(registry.len(), 1, "only the unconfirmed tree remains");
        assert!(first_kills.load(SeqCst) <= 3, "the confirmed tree was asked to end at most three times");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn two_concurrent_runs_on_one_resource_are_serialized() {
        let registry = RunRegistry::new();
        let launches = AtomicUsize::new(0);
        let mut command_a = Command::new("/bin/sh");
        command_a.args(["-c", "sleep 1"]);
        let mut command_b = Command::new("/bin/sh");
        command_b.args(["-c", "sleep 1"]);
        // The second operation waits for the first owner's release instead of overlapping it.
        let (first, second) = tokio::join!(
            run_bounded_with(&mut command_a, Duration::from_secs(5), 1024, std::future::pending(), Some("K"), &registry, |command| {
                launches.fetch_add(1, SeqCst);
                start_tree(command)
            }),
            run_bounded_with(&mut command_b, Duration::from_secs(5), 1024, std::future::pending(), Some("K"), &registry, |command| {
                launches.fetch_add(1, SeqCst);
                start_tree(command)
            }),
        );
        assert!(first.is_ok(), "the first run completes: {first:?}");
        assert!(second.is_ok(), "the second run starts after the first releases: {second:?}");
        assert_eq!(launches.load(SeqCst), 2, "both runs launch serially");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn waiting_for_resource_ownership_observes_timeout_and_cancellation() {
        let registry = Arc::new(RunRegistry::new());
        let launches = Arc::new(AtomicUsize::new(0));
        let mut first_command = Command::new("/bin/sh");
        first_command.args(["-c", "sleep 2"]);
        let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
        let first_registry = registry.clone();
        let first_launches = launches.clone();
        let first = tokio::spawn(async move {
            run_bounded_with(
                &mut first_command,
                Duration::from_secs(5),
                1024,
                std::future::pending(),
                Some("K"),
                &first_registry,
                move |command| {
                    first_launches.fetch_add(1, SeqCst);
                    let _ = registered_tx.send(());
                    start_tree(command)
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), registered_rx)
            .await
            .expect("first process launch is bounded")
            .expect("first process registered");

        let mut timed_command = Command::new("/bin/sh");
        timed_command.args(["-c", "exit 0"]);
        let timed = run_bounded_with(
            &mut timed_command,
            Duration::from_millis(50),
            1024,
            std::future::pending(),
            Some("K"),
            &registry,
            |_| panic!("a timed-out admission must not launch"),
        )
        .await;
        assert!(matches!(timed, Err(BoundedError::NotStarted(error)) if error.kind() == std::io::ErrorKind::TimedOut));

        let mut cancelled_command = Command::new("/bin/sh");
        cancelled_command.args(["-c", "exit 0"]);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let cancelled = tokio::spawn(async move {
            run_bounded_with(
                &mut cancelled_command,
                Duration::from_secs(5),
                1024,
                async move {
                    let _ = cancel_rx.await;
                },
                Some("K"),
                &registry,
                |_| panic!("a cancelled admission must not launch"),
            )
            .await
        });
        cancel_tx.send(()).expect("cancel the waiting admission");
        assert!(matches!(cancelled.await.unwrap(), Err(BoundedError::Cancelled)));
        assert_eq!(launches.load(SeqCst), 1, "waiting operations never launch");
        assert!(first.await.unwrap().is_ok(), "the first resource owner completes");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_wins_when_resource_release_is_ready_at_the_same_time() {
        let registry = RunRegistry::new();
        let active = registry.admit(Some("K")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let request = run_bounded_with(
            &mut command,
            Duration::from_secs(5),
            1024,
            async move { let _ = cancel_rx.await; },
            Some("K"),
            &registry,
            |_| panic!("a cancelled request must not launch"),
        );
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = &mut request => panic!("admission must wait while the resource is reserved"),
            _ = tokio::task::yield_now() => {}
        }

        drop(active);
        cancel_tx.send(()).expect("cancel the pending request");
        assert!(matches!(request.await, Err(BoundedError::Cancelled)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deadline_wins_when_resource_release_arrives_after_it_expires() {
        let registry = RunRegistry::new();
        let active = registry.admit(Some("K")).unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let timeout = Duration::from_millis(20);
        let requested_at = tokio::time::Instant::now();
        let request = run_bounded_with(
            &mut command,
            timeout,
            1024,
            std::future::pending(),
            Some("K"),
            &registry,
            |_| panic!("an expired request must not launch"),
        );
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = &mut request => panic!("admission must wait while the resource is reserved"),
            _ = tokio::task::yield_now() => {}
        }

        tokio::time::sleep_until(requested_at + timeout + Duration::from_millis(5)).await;
        drop(active);
        assert!(matches!(request.await, Err(BoundedError::NotStarted(error)) if error.kind() == std::io::ErrorKind::TimedOut));
    }
}

/// The bounded collection in [`run_bounded`]: both streams to their end, then the
/// supervisor's report. The two streams are read together, so a full stderr
/// cannot stall a run that is still writing stdout. Nothing here ends the tree.
#[allow(clippy::too_many_arguments)] // Stream ownership and stop/admission state are independent inputs.
async fn collect_run(
    stdout: ChildStdout,
    stderr: ChildStderr,
    owner: &RunOwner,
    max_output: u64,
    capture: Capture,
    deadline: tokio::time::Instant,
    stop: impl std::future::Future<Output = BoundedStop>,
    admission: Admission,
    ticket: Option<crate::resource_recovery::ResourceHoldTicket>,
    output_completed: Arc<AtomicBool>,
    output_recorded: Arc<AtomicBool>,
) -> Result<BoundedRun, BoundedError> {
    let authority = owner.authority();
    let Capture { stdout: captured_stdout, stderr: captured_stderr } = capture;
    let stdout_capture = captured_stdout.clone();
    let stderr_capture = captured_stderr.clone();
    let collect_stdout = captured_stdout.clone();
    let collect_stderr = captured_stderr.clone();
    // Both streams are polled together to their ends. An over-cap stdout is
    // signalled at once: waiting for the streams to close first would delay the
    // overflow until the deadline when a descendant keeps one open. The rest is
    // read and discarded, so that end of file still shows no writer is left.
    let overflow = Arc::new(Notify::new());
    let overflow_signal = overflow.clone();
    let streams = Box::pin(async move {
        let stdout = read_bounded_recording(stdout, max_output, stdout_capture, &overflow_signal);
        let stderr = read_head_recording(stderr, max_output, stderr_capture);
        tokio::pin!(stdout, stderr);
        let (mut out, mut err) = (None, None);
        while out.is_none() || err.is_none() {
            tokio::select! {
                result = &mut stdout, if out.is_none() => out = Some(result?),
                head = &mut stderr, if err.is_none() => err = Some(head?),
            }
        }
        let out = out.flatten().ok_or(BoundedError::OutputTooLarge(max_output))?;
        Ok::<_, BoundedError>((out, err.unwrap_or_default()))
    });
    let mut output = OutputDrainOwner::new(streams, admission, ticket.clone());
    let was_output_completed = output_completed.clone();
    let collect = async move {
        tokio::pin!(stop);
        let mut exit = authority.exit_receiver();
        let report = finished_report(&mut exit);
        tokio::pin!(report);
        #[derive(PartialEq, Eq)]
        enum EndCause {
            Stop(BoundedStop),
            Overflow,
        }
        enum Selection {
            Streams(CapturedStreams),
            Report(Result<ExitReport, watch::error::RecvError>),
            Ended(EndCause),
        }
        let selected = tokio::select! {
            streams = output.stream() => Selection::Streams(streams),
            report = &mut report => Selection::Report(report),
            reason = &mut stop => Selection::Ended(EndCause::Stop(reason)),
            // The deadline and an overflow end the run the way a stop does: end
            // the tree, then drain, so only a writer outside the tree leaves a hold.
            _ = tokio::time::sleep_until(deadline) => Selection::Ended(EndCause::Stop(BoundedStop::TimedOut)),
            _ = overflow.notified() => Selection::Ended(EndCause::Overflow),
        };
        let (stdout, stderr, report) = match selected {
            Selection::Streams(streams) => {
                let (stdout, stderr) = match streams {
                    Ok(streams) => {
                        output.streams_completed();
                        was_output_completed.store(true, Ordering::SeqCst);
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_complete().map_err(|error| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: error.to_string(),
                            })?;
                            output_recorded.store(true, Ordering::SeqCst);
                        }
                        streams
                    }
                    Err(error) => {
                        output.streams_abandoned();
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_read_failed().map_err(|failure| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: failure.to_string(),
                            })?;
                        }
                        return Err(error);
                    }
                };
                // The process can outlive both streams, so a stop and the
                // deadline still apply. The caller ends the tree on any error.
                let report = tokio::select! {
                    report = &mut report => report.map_err(|_| {
                        BoundedError::Unconfirmed("the process supervisor stopped without reporting".into())
                    })?,
                    reason = &mut stop => return Err(match reason {
                        BoundedStop::Cancelled => BoundedError::Cancelled,
                        BoundedStop::TimedOut => BoundedError::TimedOutWithOutput { stdout, stderr, output_open: false },
                    }),
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(BoundedError::TimedOutWithOutput { stdout, stderr, output_open: false });
                    }
                };
                if matches!(report, Some(Ok(Exit { group: TreeEnd::Confirmed, .. }))) {
                    if let Some(ticket) = ticket.as_ref() {
                        ticket.termination_confirmed().map_err(|error| BoundedError::RecoveryRequired {
                            hold_id: ticket.hold_id,
                            reason: error.to_string(),
                        })?;
                    }
                }
                (stdout, stderr, report)
            }
            Selection::Report(report) => {
                let report = match report {
                    Ok(report) => report,
                    Err(_) => return Err(BoundedError::Unconfirmed("the process supervisor stopped without reporting".into())),
                };
                if !matches!(report, Some(Ok(Exit { group: TreeEnd::Confirmed, .. }))) {
                    let reason = match &report {
                        Some(Ok(Exit { group: TreeEnd::Unconfirmed(reason), .. })) | Some(Err(reason)) => reason.clone(),
                        _ => "the process supervisor reported no confirmed exit".into(),
                    };
                    return Err(BoundedError::UnconfirmedWithOutput {
                        reason,
                        stdout: snapshot(&collect_stdout),
                        stderr: snapshot(&collect_stderr),
                    });
                }
                if let Some(ticket) = ticket.as_ref() {
                    ticket.termination_confirmed().map_err(|error| BoundedError::RecoveryRequired {
                        hold_id: ticket.hold_id,
                        reason: error.to_string(),
                    })?;
                }
                let (stdout, stderr) = match tokio::time::timeout(OUTPUT_DRAIN_BOUND, output.stream()).await {
                    Ok(Ok(streams)) => {
                        output.streams_completed();
                        was_output_completed.store(true, Ordering::SeqCst);
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_complete().map_err(|error| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: error.to_string(),
                            })?;
                            output_recorded.store(true, Ordering::SeqCst);
                        }
                        output.complete();
                        streams
                    }
                    Ok(Err(error)) => {
                        output.streams_abandoned();
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_read_failed().map_err(|failure| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: failure.to_string(),
                            })?;
                        }
                        return Err(error);
                    }
                    Err(_) => {
                        output.drain_timed_out()?;
                        return Err(BoundedError::OutputDrainTimedOut {
                            stdout: snapshot(&collect_stdout),
                            stderr: snapshot(&collect_stderr),
                        });
                    }
                };
                (stdout, stderr, report)
            }
            Selection::Ended(cause) => {
                if let Err(end_failure) = owner.end(CONFIRM_WAIT).await {
                    // The deadline and an overflow have had their one bounded
                    // attempt to end the tree; a stop gets a second one from
                    // the caller.
                    if cause != EndCause::Stop(BoundedStop::Cancelled) {
                        owner.deadline_end_failed.store(true, Ordering::SeqCst);
                    }
                    return Err(BoundedError::UnconfirmedWithOutput {
                        reason: end_failure,
                        stdout: snapshot(&collect_stdout),
                        stderr: snapshot(&collect_stderr),
                    });
                }
                if let Some(ticket) = ticket.as_ref() {
                    ticket.termination_confirmed().map_err(|error| BoundedError::RecoveryRequired {
                        hold_id: ticket.hold_id,
                        reason: error.to_string(),
                    })?;
                }
                let mut output_open = false;
                match tokio::time::timeout(OUTPUT_DRAIN_BOUND, output.stream()).await {
                    Ok(Ok(_)) => {
                        output.streams_completed();
                        was_output_completed.store(true, Ordering::SeqCst);
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_complete().map_err(|error| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: error.to_string(),
                            })?;
                            output_recorded.store(true, Ordering::SeqCst);
                        }
                        output.complete();
                    }
                    Ok(Err(_)) => {
                        output.streams_abandoned();
                        if let Some(ticket) = ticket.as_ref() {
                            ticket.output_read_failed().map_err(|error| BoundedError::RecoveryRequired {
                                hold_id: ticket.hold_id,
                                reason: error.to_string(),
                            })?;
                        }
                        output.complete();
                    }
                    Err(_) => {
                        output.drain_timed_out()?;
                        output_open = true;
                    }
                }
                return Err(match cause {
                    EndCause::Stop(BoundedStop::Cancelled) => BoundedError::Cancelled,
                    EndCause::Stop(BoundedStop::TimedOut) => BoundedError::TimedOutWithOutput {
                        stdout: snapshot(&collect_stdout),
                        stderr: snapshot(&collect_stderr),
                        output_open,
                    },
                    EndCause::Overflow if output_open => BoundedError::OutputDrainTimedOut {
                        stdout: snapshot(&collect_stdout),
                        stderr: snapshot(&collect_stderr),
                    },
                    EndCause::Overflow => BoundedError::OutputTooLarge(max_output),
                });
            }
        };
        match report {
            Some(Ok(Exit { status: Some(status), group: TreeEnd::Confirmed })) => {
                Ok(BoundedRun { status, stdout, stderr })
            }
            Some(Ok(Exit { status: None, group: TreeEnd::Confirmed })) => {
                Err(BoundedError::ExitStatusUnavailable {
                    reason: "the process tree was confirmed ended, but the leader exit status is unavailable".into(),
                    stdout,
                    stderr,
                })
            }
            Some(Ok(Exit { group: TreeEnd::Unconfirmed(reason), .. })) | Some(Err(reason)) => {
                Err(BoundedError::UnconfirmedWithOutput { reason, stdout, stderr })
            }
            None => Err(BoundedError::UnconfirmedWithOutput {
                reason: "the process supervisor reported no exit".into(), stdout, stderr,
            }),
        }
    };
    tokio::pin!(collect);
    collect.await
}

fn snapshot(output: &Arc<StdMutex<Vec<u8>>>) -> Vec<u8> {
    output.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Reads `reader` to its end. `None` means it held more than `limit` bytes:
/// `overflow` is notified as soon as that is known, and the rest is discarded,
/// so an endless stream does not grow the buffer.
async fn read_bounded_recording(
    mut reader: impl AsyncRead + Unpin,
    limit: u64,
    output: Arc<StdMutex<Vec<u8>>>,
    overflow: &Notify,
) -> Result<Option<Vec<u8>>, BoundedError> {
    let mut bytes = Vec::new();
    let mut overflowed = false;
    let mut chunk = [0u8; 8192];
    loop {
        let count = reader.read(&mut chunk).await.map_err(|error| BoundedError::Read(error.to_string()))?;
        if count == 0 { break; }
        if overflowed { continue; }
        bytes.extend_from_slice(&chunk[..count]);
        {
            let mut captured = output.lock().unwrap_or_else(PoisonError::into_inner);
            let remaining = limit.saturating_sub(captured.len() as u64) as usize;
            captured.extend_from_slice(&chunk[..count.min(remaining)]);
        }
        if bytes.len() as u64 > limit {
            overflowed = true;
            overflow.notify_one();
        }
    }
    Ok((!overflowed).then_some(bytes))
}

#[cfg(test)]
mod output_collection_tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    struct FailedReader;

    impl AsyncRead for FailedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("injected output read failure")))
        }
    }

    #[tokio::test]
    async fn output_read_failure_is_reported_without_becoming_eof() {
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let result = read_bounded_recording(FailedReader, 1024, captured, &Notify::new()).await;
        assert!(
            matches!(result, Err(BoundedError::Read(message)) if message.contains("injected output read failure"))
        );
    }
}

async fn read_head_recording(
    mut reader: impl AsyncRead + Unpin,
    limit: u64,
    output: Arc<StdMutex<Vec<u8>>>,
) -> Result<Vec<u8>, BoundedError> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let count = reader.read(&mut chunk).await.map_err(|error| BoundedError::Read(error.to_string()))?;
        if count == 0 { break; }
        let remaining = limit.saturating_sub(head.len() as u64) as usize;
        let retained = count.min(remaining);
        head.extend_from_slice(&chunk[..retained]);
        output.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(&chunk[..retained]);
    }
    Ok(head)
}

/// Waits for the supervisor's report and returns it owned. The watch guard is
/// dropped here, so it is never held across a later await in the caller.
async fn finished_report(exit: &mut watch::Receiver<ExitReport>) -> Result<ExitReport, watch::error::RecvError> {
    exit.wait_for(|report| report.is_some()).await.map(|report| report.clone())
}

/// Ends a run that failed before it finished, and reports the failure. When the
/// end cannot be confirmed, that is the failure instead.
async fn end_run(owner: &RunOwner, failure: BoundedError) -> BoundedError {
    match owner.end(CONFIRM_WAIT).await {
        Ok(()) => failure,
        Err(reason) => match failure {
            BoundedError::TimedOutWithOutput { stdout, stderr, .. }
            | BoundedError::OutputDrainTimedOut { stdout, stderr }
            | BoundedError::UnconfirmedWithOutput { stdout, stderr, .. } => {
                BoundedError::UnconfirmedWithOutput { reason, stdout, stderr }
            }
            _ => BoundedError::Unconfirmed(reason),
        },
    }
}

/// Owns the child. Ends its process group on request or when every handle is
/// gone, and reports the status once it has been reaped. `held` is dropped only
/// once the tree is confirmed ended.
async fn supervise(
    mut child: Leader,
    pid: Option<u32>,
    mut control: mpsc::UnboundedReceiver<Control>,
    exit: watch::Sender<ExitReport>,
    leader_waits: Arc<AtomicUsize>,
    kernel: Arc<dyn Kernel>,
    held: RetainedResources,
) {
    // One leader wait for the child's whole life. Each request below only
    // loops back to the select; it never starts another wait, so a burst of
    // requests cannot pile up blocked threads. The reap is gated on the
    // leader, so the group is ended before the reap lets its id go.
    let mut group = Group::new(kernel.clone(), pid);
    let mut leader = Box::pin(leader_exited(kernel, pid, leader_waits));
    let mut leader_done = false;
    let mut control_open = true;
    // Started once the leader's exit is observed. It lives in this task, so a
    // cancelled poll of the select below does not lose the reap.
    let mut reaper: Option<tokio::task::JoinHandle<std::io::Result<ExitStatus>>> = None;
    loop {
        tokio::select! {
            outcome = &mut leader, if !leader_done => {
                leader_done = true;
                match outcome {
                    Ok(()) => group.signal(),
                    Err(reason) => {
                        group.leader_wait_failed(reason);
                        // A stable Windows Job handle remains a valid group
                        // identity even when waiting for the leader failed.
                        // Unix numeric process groups are distrusted above, so
                        // this cannot signal a potentially recycled PID.
                        group.signal_after_wait_failure();
                    }
                }
                // The reap follows the signal, so the group is ended before the
                // leader's id can be released.
                reaper = child.take_child().map(reap);
                // The reap runs concurrently and may release the id at any moment.
                // A control kill selected before the reap is observed must not signal
                // the number, so the group counts as reaped from here.
                group.reaped();
            }
            status = reaped_leader(&mut reaper, pid), if leader_done => {
                let status = match status {
                    Ok(status) => status,
                    Err(error) => {
                        // A Job handle remains a stable identity even when the
                        // leader's wait status is unavailable. Retry through
                        // that handle and report the missing status separately
                        // from whether Job emptiness could be confirmed. Unix
                        // numeric groups remain distrusted and are never
                        // signalled after the reap may have released their id.
                        group.leader_wait_failed(format!("the leader could not be waited on: {error}"));
                        group.signal_after_wait_failure();
                        let end = group.confirm(CONFIRM_WAIT).await;
                        let confirmed = end == TreeEnd::Confirmed;
                        exit.send_replace(Some(Ok(Exit { status: None, group: end })));
                        if confirmed {
                            ProcessAuthority::release_retained(&held);
                        } else {
                            retain_unconfirmed(control, &mut group, &exit, None, held).await;
                        }
                        return;
                    }
                };
                // A stable Job may still need a signal after a failed leader
                // wait; an untrusted Unix numeric group is never signalled here.
                group.signal_after_wait_failure();
                let end = group.confirm(CONFIRM_WAIT).await;
                let confirmed = end == TreeEnd::Confirmed;
                exit.send_replace(Some(Ok(Exit { status: Some(status), group: end })));
                if confirmed {
                    ProcessAuthority::release_retained(&held);
                } else {
                    retain_unconfirmed(control, &mut group, &exit, Some(status), held).await;
                }
                return;
            }
            command = control.recv(), if control_open => match command {
                Some(Control::Kill) => {
                    group.signal();
                    group.note_leader_kill(child.start_kill());
                }
                None => {
                    control_open = false;
                    group.signal();
                    group.note_leader_kill(child.start_kill());
                }
            },
        }
    }
}

/// Polls the reap started once the leader exited. Without a reap yet, it waits
/// forever, and the select arm guard keeps it from being chosen.
async fn reaped_leader(
    reaper: &mut Option<tokio::task::JoinHandle<std::io::Result<ExitStatus>>>,
    pid: Option<u32>,
) -> std::io::Result<ExitStatus> {
    let result = match reaper.as_mut() {
        Some(handle) => reaped(handle).await,
        None => std::future::pending().await,
    };
    #[cfg(all(test, windows))]
    if result.is_ok()
        && pid.is_some_and(|pid| {
            REAPER_FAULT_PID
                .compare_exchange(
                    pid,
                    0,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        })
    {
        return Err(std::io::Error::other("injected reaper status loss"));
    }
    let _ = pid;
    result
}

/// Keeps an unconfirmed tree's owner reachable, with no timer. The owner waits
/// for a kill request, which is the only way a holder recovers it: each request
/// ends the tree again where its kernel allows that, then observes it. A
/// confirmed end is reported and releases `held`. Until then `held` stays with
/// the owner, and the report stays unconfirmed, so a caller that already failed
/// is not told otherwise.
///
/// When every authority handle has gone, no holder can end or observe the tree
/// again. The owner then parks without polling and keeps `held`: releasing it
/// would remove what the process may still read. The executor keeps a handle
/// until it confirms the end, so this is reached only by a caller that dropped
/// its handle, and it ends with the runtime.
///
/// Unix: a numeric group is never signalled after its leader is reaped, so a
/// later request can only observe it. A stable Windows Job can be signalled
/// again by its handle. Either way, `held` remains until the matching tree is
/// confirmed empty; an unknown leader status does not prevent that confirmation.
async fn retain_unconfirmed(
    mut control: mpsc::UnboundedReceiver<Control>,
    group: &mut Group,
    exit: &watch::Sender<ExitReport>,
    status: Option<ExitStatus>,
    held: RetainedResources,
) {
    while let Some(Control::Kill) = control.recv().await {
        group.signal();
        if group.confirm(CONFIRM_WAIT).await == TreeEnd::Confirmed {
            exit.send_replace(Some(Ok(Exit { status, group: TreeEnd::Confirmed })));
            ProcessAuthority::release_retained(&held);
            return;
        }
    }
    // Unconfirmed, with no handle left: `held` stays alive, parked.
    let _held = held;
    std::future::pending::<()>().await;
}

/// Writes queued frames to stdin. `None` closes stdin, which is the spec's
/// signal to end the session, and the agent sees end of input.
pub(super) fn spawn_writer(mut stdin: ChildStdin, mut queue: mpsc::Receiver<Option<Vec<u8>>>) {
    tokio::spawn(async move {
        while let Some(Some(frame)) = queue.recv().await {
            if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // Dropping stdin closes the pipe.
    });
}

pub(super) type StderrTail = Arc<StdMutex<VecDeque<String>>>;

/// Keeps the last few stderr lines, redacted and bounded.
pub(super) fn spawn_stderr_capture(stderr: ChildStderr) -> StderrTail {
    let tail: StderrTail = Arc::new(StdMutex::new(VecDeque::new()));
    let sink = tail.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line_bounded(&mut reader, &mut line, 1024).await {
                Ok(LineRead::Line { .. }) => {
                    let text = excerpt(&String::from_utf8_lossy(&line));
                    let mut lines = lock(&sink);
                    if lines.len() == STDERR_TAIL_LINES {
                        lines.pop_front();
                    }
                    lines.push_back(text);
                }
                Ok(LineRead::Eof) | Err(_) => return,
            }
        }
    });
    tail
}

/// The most recent stderr lines, joined for an error message.
pub(super) fn stderr_excerpt(tail: &StderrTail) -> String {
    lock(tail).iter().cloned().collect::<Vec<_>>().join(" | ")
}

pub(super) enum LineRead {
    Eof,
    /// The line without its newline. `truncated` means it was longer than
    /// the limit; the rest was discarded up to the newline.
    Line {
        truncated: bool,
    },
}

/// Reads one newline-terminated line into `line`, keeping at most `limit`
/// bytes. Memory use is bounded no matter what the peer sends.
pub(super) async fn read_line_bounded<R>(
    reader: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    let mut truncated = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() && !truncated {
                return Ok(LineRead::Eof);
            }
            return Ok(LineRead::Line { truncated });
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let content_len = newline.unwrap_or(available.len());
        let room = limit.saturating_sub(line.len());
        if content_len > room {
            truncated = true;
        }
        line.extend_from_slice(&available[..content_len.min(room)]);
        let consumed = newline.map_or(available.len(), |index| index + 1);
        reader.consume(consumed);
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(LineRead::Line { truncated });
        }
    }
}

pub(super) fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    /// `spawn_with` for a test that does not need the registered owner.
    fn spawn_unregistered(
        spec: &SpawnSpec,
        lease: Option<ProviderLease>,
        held: Box<dyn Send>,
        launch: impl FnOnce(&mut Command) -> Result<(Leader, Arc<dyn Kernel>), StartError>,
    ) -> Result<Owned, AcpError> {
        spawn_with(spec, lease, held, launch, |_| {})
    }
    use crate::process_tree::{confirm_group_empty, LeaderWait, WaitOutcome};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering::SeqCst;

    const LONG: Duration = Duration::from_secs(30);

    /// One scripted leader wait.
    enum Step {
        Exited,
        Interrupted,
        Failed(&'static str),
        Panic,
    }

    /// Replays a script of leader waits and counts the group signals. It never
    /// sends a real signal, so no process group is touched by these tests.
    struct Scripted {
        waits: StdMutex<VecDeque<Step>>,
        kill_error: Option<&'static str>,
        /// Whether `kill_error` applies only to the first kill, so a retry can
        /// succeed.
        kill_error_once: bool,
        /// Whether the kernel names the tree by a handle, so it may be signalled
        /// after the reap. Windows' job kernel is the production case.
        after_reap: bool,
        /// Answers to `group_present`, in order. Once empty, the group reads
        /// as observed empty.
        probes: StdMutex<VecDeque<Result<bool, &'static str>>>,
        wait_calls: AtomicUsize,
        kill_calls: AtomicUsize,
        probe_calls: AtomicUsize,
    }

    impl Scripted {
        fn new(steps: Vec<Step>, kill_error: Option<&'static str>) -> Arc<Self> {
            Self::with_probes(steps, kill_error, Vec::new())
        }

        fn with_probes(
            steps: Vec<Step>,
            kill_error: Option<&'static str>,
            probes: Vec<Result<bool, &'static str>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                waits: StdMutex::new(steps.into()),
                kill_error,
                kill_error_once: false,
                after_reap: false,
                probes: StdMutex::new(probes.into()),
                wait_calls: AtomicUsize::new(0),
                kill_calls: AtomicUsize::new(0),
                probe_calls: AtomicUsize::new(0),
            })
        }

        /// A kernel whose first kill fails and whose later kills succeed, and
        /// which may be signalled after the reap, as a Job Object can be.
        fn recovering_after_reap(steps: Vec<Step>, first_kill_error: &'static str) -> Arc<Self> {
            Arc::new(Self {
                waits: StdMutex::new(steps.into()),
                kill_error: Some(first_kill_error),
                kill_error_once: true,
                after_reap: true,
                probes: StdMutex::new(VecDeque::new()),
                wait_calls: AtomicUsize::new(0),
                kill_calls: AtomicUsize::new(0),
                probe_calls: AtomicUsize::new(0),
            })
        }
    }

    /// The scripted leader wait. It holds the script, as a real waiter holds
    /// only the leader handle.
    struct ScriptedLeader(Arc<Scripted>);

    impl LeaderWait for ScriptedLeader {
        fn wait_slice(&mut self) -> WaitOutcome {
            self.0.next_wait()
        }
    }

    impl Kernel for Scripted {
        fn leader_waiter(self: Arc<Self>, _pid: u32) -> Box<dyn LeaderWait> {
            Box::new(ScriptedLeader(self))
        }

        fn kill_group(&self, _pid: u32) -> Result<(), String> {
            let call = self.kill_calls.fetch_add(1, SeqCst);
            match self.kill_error {
                Some(reason) if !self.kill_error_once || call == 0 => Err(reason.to_string()),
                _ => Ok(()),
            }
        }

        fn group_present(&self, _pid: u32) -> Result<bool, String> {
            self.probe_calls.fetch_add(1, SeqCst);
            lock(&self.probes)
                .pop_front()
                .unwrap_or(Ok(false))
                .map_err(str::to_string)
        }

        fn signals_after_reap(&self) -> bool {
            self.after_reap
        }
    }

    impl Scripted {
        fn next_wait(&self) -> WaitOutcome {
            self.wait_calls.fetch_add(1, SeqCst);
            let step = lock(&self.waits)
                .pop_front()
                .unwrap_or(Step::Failed("the script ran out"));
            match step {
                Step::Exited => WaitOutcome::Exited,
                Step::Interrupted => WaitOutcome::Interrupted,
                Step::Failed(reason) => WaitOutcome::Failed(reason.to_string()),
                Step::Panic => panic!("injected waitid fault"),
            }
        }
    }

    fn spec(program: &str, args: &[&str]) -> SpawnSpec {
        SpawnSpec {
            program: program.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            clear_env: false,
            request_timeout: LONG,
            permission_timeout: LONG,
        }
    }

    /// Spawns a child under `kernel` and returns its reaped report.
    async fn reaped(scripted: Arc<Scripted>, spec: &SpawnSpec) -> Exit {
        let kernel: Arc<dyn Kernel> = scripted;
        let owned = spawn_unregistered(spec, None, Box::new(()), |command| {
            let (child, _) = start_tree(command)?;
            Ok((child, kernel))
        })
        .expect("spawn");
        let mut exit = owned.authority.exit_receiver();
        let report = tokio::time::timeout(LONG, exit.wait_for(Option::is_some))
            .await
            .expect("the supervisor reports in time")
            .expect("the supervisor is running")
            .clone();
        report.expect("a report").expect("the child was reaped")
    }

    #[tokio::test]
    async fn an_interrupted_wait_is_retried_before_the_group_is_ended() {
        let kernel = Scripted::new(vec![Step::Interrupted, Step::Interrupted, Step::Exited], None);
        let exit = reaped(kernel.clone(), &spec("sh", &["-c", "exit 3"])).await;
        assert_eq!(kernel.wait_calls.load(SeqCst), 3);
        assert_eq!(kernel.kill_calls.load(SeqCst), 1);
        assert_eq!(exit.group, TreeEnd::Confirmed);
        assert_eq!(exit.status.expect("the leader was reaped").code(), Some(3));
    }

    #[tokio::test]
    async fn a_failed_leader_wait_never_signals_the_group() {
        for failure in ["waitid: No child processes (ECHILD)", "waitid: Invalid argument (EINVAL)"] {
            let kernel = Scripted::new(vec![Step::Failed(failure)], None);
            let exit = reaped(kernel.clone(), &spec("sh", &["-c", "exit 0"])).await;
            assert_eq!(kernel.kill_calls.load(SeqCst), 0, "{failure}");
            assert_eq!(exit.group, TreeEnd::Unconfirmed(failure.to_string()));
            assert!(exit.status.expect("the leader was reaped").success(), "the leader is still reaped: {failure}");
        }
    }

    /// Sends one message when the owner drops the resource it holds.
    struct Released(mpsc::UnboundedSender<()>);

    impl Drop for Released {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[tokio::test]
    async fn a_failed_observation_reports_at_exit_and_keeps_the_owner_until_confirmed() {
        // The distrust happens while the leader is alive. The report is still
        // withheld until the leader exits, and `held` stays with the owner.
        let kernel = Scripted::new(vec![Step::Failed("waitid: Invalid argument (EINVAL)")], None);
        let (released_tx, mut released) = mpsc::unbounded_channel::<()>();
        let launch: Arc<dyn Kernel> = kernel.clone();
        let owned = spawn_unregistered(
            &spec("sh", &["-c", "sleep 2; exit 0"]),
            None,
            Box::new(Released(released_tx)),
            |command| {
                let (child, _) = start_tree(command)?;
                Ok((child, launch))
            },
        )
        .expect("spawn");
        let mut exit = owned.authority.exit_receiver();
        assert!(exit.borrow().is_none(), "no report while the leader is alive");

        next_report(&mut exit, unconfirmed).await;
        assert_eq!(kernel.kill_calls.load(SeqCst), 0, "a distrusted tree is never signalled");
        assert!(matches!(released.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

        // A kill request cannot confirm a distrusted tree, so `held` is still kept.
        owned.authority.request_kill();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(kernel.kill_calls.load(SeqCst), 0);
        assert!(unconfirmed(&exit.borrow()));
        assert!(matches!(released.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn a_panicking_leader_wait_never_signals_the_group() {
        let kernel = Scripted::new(vec![Step::Panic], None);
        let exit = reaped(kernel.clone(), &spec("sh", &["-c", "exit 0"])).await;
        assert_eq!(kernel.kill_calls.load(SeqCst), 0);
        assert!(
            matches!(&exit.group, TreeEnd::Unconfirmed(reason) if reason.contains("did not finish")),
            "{:?}",
            exit.group
        );
        assert!(exit.status.expect("the leader was reaped").success());
    }

    #[tokio::test]
    async fn a_failed_group_signal_is_confirmed_only_by_an_observed_absence() {
        // The default probe reports the group absent after the reap.
        let kernel = Scripted::new(vec![Step::Exited], Some("killpg: Operation not permitted (EPERM)"));
        let exit = reaped(kernel.clone(), &spec("sh", &["-c", "exit 0"])).await;
        assert_eq!(kernel.kill_calls.load(SeqCst), 1, "no signal after the reap");
        assert_eq!(exit.group, TreeEnd::Confirmed);
    }

    #[tokio::test]
    async fn a_failed_group_signal_with_a_present_group_stays_unconfirmed() {
        let kernel = Scripted::with_probes(Vec::new(), Some("killpg: EPERM"), vec![Ok(true); 64]);
        let mut group = Group::new(kernel.clone(), Some(4242));
        group.signal();
        group.reaped();
        let end = group.confirm(Duration::from_millis(120)).await;
        assert!(
            matches!(&end, TreeEnd::Unconfirmed(r) if r.starts_with("killpg: EPERM; ") && r.contains("not signalled again")),
            "{end:?}"
        );
        assert_eq!(kernel.kill_calls.load(SeqCst), 1, "the failed signal is not retried after the reap");
    }

    /// A failed signal to the leader names an unconfirmed end. A leader that has
    /// already ended (`ESRCH`) is not a failure and leaves the reason unchanged.
    #[tokio::test]
    async fn a_failed_leader_signal_names_an_unconfirmed_end_and_an_ended_leader_is_no_failure() {
        let mut ended = Group::new(Scripted::with_probes(Vec::new(), None, vec![Ok(true); 64]), Some(4242));
        ended.note_leader_kill(Err(std::io::Error::from_raw_os_error(libc::ESRCH)));
        ended.reaped();
        let end = ended.confirm(Duration::from_millis(120)).await;
        assert!(
            matches!(&end, TreeEnd::Unconfirmed(r) if !r.contains("the leader could not be signalled")),
            "{end:?}"
        );

        let mut refused = Group::new(Scripted::with_probes(Vec::new(), None, vec![Ok(true); 64]), Some(4242));
        refused.note_leader_kill(Err(std::io::Error::from_raw_os_error(libc::EPERM)));
        refused.reaped();
        let end = refused.confirm(Duration::from_millis(120)).await;
        assert!(
            matches!(&end, TreeEnd::Unconfirmed(r) if r.starts_with("the leader could not be signalled: ")),
            "{end:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_group_probe_after_a_failed_signal_stays_unconfirmed() {
        let kernel = Scripted::with_probes(Vec::new(), Some("killpg: EPERM"), vec![Err("probing the process group: EPERM")]);
        let mut group = Group::new(kernel.clone(), Some(4242));
        group.signal();
        group.reaped();
        assert_eq!(
            group.confirm(Duration::from_secs(5)).await,
            TreeEnd::Unconfirmed("killpg: EPERM; probing the process group: EPERM".to_string())
        );
    }

    #[tokio::test]
    async fn a_distrusted_group_is_not_confirmed_even_when_absent() {
        let kernel = Scripted::new(Vec::new(), Some("killpg: EPERM"));
        let mut group = Group::new(kernel, Some(4242));
        group.signal();
        group.distrust("waitid: EINVAL".to_string());
        group.reaped();
        assert_eq!(
            group.confirm(Duration::from_millis(50)).await,
            TreeEnd::Unconfirmed("killpg: EPERM".to_string())
        );
    }

    #[tokio::test]
    async fn a_distrusted_group_is_never_signalled_again() {
        let kernel = Scripted::new(Vec::new(), None);
        let mut group = Group::new(kernel.clone(), Some(4242));
        // Before the leader is known to have failed, the group is ours.
        group.signal();
        group.distrust("waitid: No child processes (ECHILD)".to_string());
        group.signal();
        group.signal();
        assert_eq!(kernel.kill_calls.load(SeqCst), 1);
        assert_eq!(
            group.confirm(Duration::from_millis(50)).await,
            TreeEnd::Unconfirmed("waitid: No child processes (ECHILD)".to_string())
        );
    }

    #[tokio::test]
    async fn a_group_without_a_known_leader_is_never_signalled() {
        let kernel = Scripted::new(Vec::new(), None);
        let mut group = Group::new(kernel.clone(), None);
        group.signal();
        assert_eq!(kernel.kill_calls.load(SeqCst), 0);
        assert!(matches!(
            group.confirm(Duration::from_millis(50)).await,
            TreeEnd::Unconfirmed(_)
        ));
    }

    #[tokio::test]
    async fn a_group_observed_present_after_reap_stays_unconfirmed_and_unsignalled() {
        // The leader was reaped; the group keeps reporting members past the bound.
        let kernel = Scripted::with_probes(Vec::new(), None, vec![Ok(true); 64]);
        let end = confirm_group_empty(kernel.as_ref(), 4242, Duration::from_millis(120)).await;
        assert!(matches!(end, TreeEnd::Unconfirmed(ref r) if r.contains("not signalled again")), "{end:?}");
        assert_eq!(kernel.kill_calls.load(SeqCst), 0, "observation must never signal");
    }

    #[tokio::test]
    async fn a_group_that_empties_after_reap_is_confirmed() {
        let kernel = Scripted::with_probes(Vec::new(), None, vec![Ok(true), Ok(false)]);
        let end = confirm_group_empty(kernel.as_ref(), 4242, Duration::from_secs(5)).await;
        assert_eq!(end, TreeEnd::Confirmed);
        assert_eq!(kernel.probe_calls.load(SeqCst), 2);
        assert_eq!(kernel.kill_calls.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failed_group_probe_after_reap_is_unconfirmed() {
        let kernel = Scripted::with_probes(Vec::new(), None, vec![Err("probing the process group: EPERM")]);
        let end = confirm_group_empty(kernel.as_ref(), 4242, Duration::from_secs(5)).await;
        assert_eq!(end, TreeEnd::Unconfirmed("probing the process group: EPERM".into()));
        assert_eq!(kernel.kill_calls.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn the_first_unconfirmed_reason_is_kept() {
        let kernel = Scripted::new(Vec::new(), Some("killpg: EPERM"));
        let mut group = Group::new(kernel, Some(4242));
        group.signal();
        group.distrust("waitid: EINVAL".to_string());
        assert_eq!(
            group.confirm(Duration::from_millis(50)).await,
            TreeEnd::Unconfirmed("killpg: EPERM".to_string())
        );
    }

    /// Starts a child under `kernel` and returns its owner's handles, so a test
    /// can send requests and watch the report.
    fn owned_child(kernel: Arc<Scripted>) -> Owned {
        let kernel: Arc<dyn Kernel> = kernel;
        spawn_unregistered(&spec("sh", &["-c", "exit 0"]), None, Box::new(()), |command| {
            let (child, _) = start_tree(command)?;
            Ok((child, kernel))
        })
        .expect("spawn")
    }

    async fn next_report(exit: &mut watch::Receiver<ExitReport>, wanted: fn(&ExitReport) -> bool) {
        tokio::time::timeout(LONG, exit.wait_for(|report| wanted(report)))
            .await
            .expect("the owner reports in time")
            .expect("the owner is running");
    }

    fn unconfirmed(report: &ExitReport) -> bool {
        matches!(report, Some(Ok(Exit { group: TreeEnd::Unconfirmed(_), .. })))
    }

    fn confirmed(report: &ExitReport) -> bool {
        matches!(report, Some(Ok(Exit { group: TreeEnd::Confirmed, .. })))
    }

    #[tokio::test]
    async fn a_failed_first_signal_is_confirmed_by_observation_without_a_second_signal() {
        // The first signal fails before the reap. The reaped group is then observed
        // empty, so the report is confirmed and no further signal is sent.
        let kernel = Scripted::recovering_after_reap(vec![Step::Exited], "killpg: EPERM");
        let owned = owned_child(kernel.clone());
        let mut exit = owned.authority.exit_receiver();
        next_report(&mut exit, confirmed).await;

        assert_eq!(kernel.kill_calls.load(SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unconfirmed_numeric_group_is_never_signalled_after_its_reap() {
        // Negative control: the group cannot be observed after the reap, so it is
        // never signalled again, and the report stays unconfirmed.
        let kernel = Scripted::with_probes(
            vec![Step::Exited],
            Some("killpg: EPERM"),
            vec![Err::<bool, &'static str>("probing the process group: EPERM"); 4],
        );
        let Owned { authority, .. } = owned_child(kernel.clone());
        let mut exit = authority.exit_receiver();
        next_report(&mut exit, unconfirmed).await;

        authority.request_kill();
        drop(authority);
        // With no handle left, the owner keeps the unconfirmed group and its
        // resources; it does not signal the numeric group again or report a
        // confirmed end. Give it a moment to act on the closed channel.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!confirmed(&exit.borrow()));

        assert_eq!(kernel.kill_calls.load(SeqCst), 1);
        assert!(unconfirmed(&exit.borrow()));
    }

    /// Reports each release of the resource it holds. The report is `true`
    /// when the child named by `pid` had already been reaped at that moment.
    struct Release {
        pid: Arc<AtomicU32>,
        released: mpsc::UnboundedSender<bool>,
    }

    impl Drop for Release {
        fn drop(&mut self) {
            let pid = self.pid.load(SeqCst) as libc::pid_t;
            // Safety: signal 0 only tests whether the process exists.
            let reaped = pid != 0
                && unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            let _ = self.released.send(reaped);
        }
    }

    /// A start that created a real child and then failed, as a Windows resume
    /// failure does. The child is real, so the tests observe its reap.
    fn created_failure(
        command: &mut Command,
        pid: &AtomicU32,
    ) -> Result<(Leader, Arc<dyn Kernel>), StartError> {
        let (child, kernel) = start_tree(command)?;
        pid.store(child.id().unwrap_or(0), SeqCst);
        Err(StartError::Created {
            error: std::io::Error::other("the resume failed"),
            child,
            kernel,
        })
    }

    #[tokio::test]
    async fn a_created_child_is_reaped_before_its_held_resource_is_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease = crate::agents::provider_lease::acquire(&dir.path().join("lease"))
            .expect("acquire")
            .expect("unix lease");
        let pid = Arc::new(AtomicU32::new(0));
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release { pid: pid.clone(), released };

        let result = spawn_unregistered(&spec("sh", &["-c", "sleep 30"]), Some(lease), Box::new(held), |command| {
            created_failure(command, &pid)
        });

        assert!(matches!(result, Err(AcpError::Spawn(_))));
        let reaped = tokio::time::timeout(LONG, releases.recv())
            .await
            .expect("the held resource was never released")
            .expect("the held resource was dropped without a report");
        assert!(reaped, "the held resource was released while the child was still running");
        // The drop happens once: the channel closes after that one report.
        assert!(releases.recv().await.is_none(), "the held resource was released twice");
    }

    /// A verification failure whose unverified mark cannot be written. The launch
    /// is ended, and its error leads with the inspection notice, so the notice
    /// survives the error excerpt. The record still names the spawned group. That
    /// group is the one ended, so absence is true only once it is empty.
    #[tokio::test]
    async fn a_failed_mark_after_a_failed_verification_is_reported_first_and_absence_waits_for_the_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let ready = dir.path().join("ready");
        std::fs::write(&ready, b"").expect("ready file");
        let lease = crate::agents::provider_lease::acquire(&lease_path)
            .expect("acquire")
            .expect("unix lease");
        crate::agents::provider_lease::test_record_failure::arm(&ready);
        crate::agents::provider_lease::test_record_failure::fail_next_marks(3);

        let result = spawn_unregistered(&spec("sh", &["-c", "sleep 30"]), Some(lease), Box::new(()), start_tree);
        let message = match result {
            Err(AcpError::Spawn(message)) => message,
            Err(other) => panic!("expected the launch to be ended, got {other}"),
            Ok(_) => panic!("a launch whose record cannot be verified must not start"),
        };
        assert!(
            message.starts_with("the Task needs inspection, its lease could not be marked unverified"),
            "the notice leads the message: {message}"
        );

        let group = crate::agents::provider_lease::recorded_group(&lease_path)
            .expect("the record still names the spawned group");
        let deadline = tokio::time::Instant::now() + LONG;
        loop {
            // Safety: signal 0 only tests whether the group has members.
            let probed = unsafe { libc::killpg(group as libc::pid_t, 0) };
            if probed == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the spawned group was never ended");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The record names the group that ended, so absence now holds. A copy of
        // the lease descriptor may still hold the lock briefly, which only refuses.
        let verdict = loop {
            match crate::agents::provider_lease::prove_absent(&lease_path) {
                Err(reason) if reason.contains("still holds") && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => break other,
            }
        };
        assert!(verdict.is_ok(), "the ended, recorded group proves absence: {verdict:?}");
    }

    #[tokio::test]
    async fn a_created_start_proves_absence_only_after_its_recorded_group_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let lease = crate::agents::provider_lease::acquire(&lease_path)
            .expect("acquire")
            .expect("unix lease");
        let pid = Arc::new(AtomicU32::new(0));
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release { pid: pid.clone(), released };
        let result = spawn_unregistered(&spec("sh", &["-c", "sleep 30"]), Some(lease), Box::new(held), |command| {
            created_failure(command, &pid)
        });
        assert!(matches!(result, Err(AcpError::Spawn(_))));
        // Wait for the reap, so the lock held by the child's inherited copy is free.
        tokio::time::timeout(LONG, releases.recv())
            .await
            .expect("the held resource was never released")
            .expect("the held resource was dropped without a report");

        // The child recorded its own group before it executed. That record is the
        // evidence, and it proves absence only because the reap has emptied the
        // group. The group is checked first, so the record check cannot pass on
        // a group that still runs.
        let group = crate::agents::provider_lease::recorded_group(&lease_path)
            .expect("the child recorded its group before it executed");
        // Safety: signal 0 only tests whether the group has members.
        let probed = unsafe { libc::killpg(group as libc::pid_t, 0) };
        assert!(
            probed == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
            "the recorded group still has members after the reap"
        );
        // Read from the record, not by taking the lock: a concurrent test's fork
        // can briefly hold a copy of the descriptor, which would make a locked
        // check flaky.
        assert!(
            !crate::agents::provider_lease::record_forbids_start(&lease_path),
            "an empty recorded group must prove absence"
        );
    }

    #[tokio::test]
    async fn a_start_that_created_nothing_clears_the_mark_and_releases_held_at_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let lease = crate::agents::provider_lease::acquire(&lease_path)
            .expect("acquire")
            .expect("unix lease");
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release {
            pid: Arc::new(AtomicU32::new(0)),
            released,
        };

        let result = spawn_unregistered(&spec("sh", &["-c", "exit 0"]), Some(lease), Box::new(held), |_| {
            Err(StartError::NotCreated(std::io::Error::other("no such file")))
        });

        assert!(matches!(result, Err(AcpError::NotSpawned(_))));
        assert!(releases.try_recv().is_ok(), "the held resource was kept after a failed start");
        // The record is empty again: nothing was spawned, so nothing forbids a start.
        assert!(
            !crate::agents::provider_lease::record_forbids_start(&lease_path),
            "the spawn mark was kept although no process was created"
        );
    }

    /// A failure after the operating system created the provider keeps the spawn
    /// mark and ends the provider. The failure is injected only after the provider
    /// has written its pid, so the provider really ran before it was ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failure_after_creation_keeps_the_mark_and_ends_the_provider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let marker = dir.path().join("pid");
        let lease = crate::agents::provider_lease::acquire(&lease_path)
            .expect("acquire")
            .expect("unix lease");
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release {
            pid: Arc::new(AtomicU32::new(0)),
            released,
        };
        let script = format!("echo $$ > '{}'; exec sleep 30", marker.display());
        crate::process_tree::ATTACH_FAULT.with(|fault| *fault.borrow_mut() = Some(marker.clone()));

        let result = spawn_unregistered(&spec("sh", &["-c", &script]), Some(lease), Box::new(held), start_tree);

        assert!(
            crate::agents::provider_lease::record_forbids_start(&lease_path),
            "the spawn mark was cleared although a provider was created"
        );
        assert!(matches!(result, Err(AcpError::Spawn(_))), "a created provider is a failed start");
        tokio::time::timeout(LONG, releases.recv())
            .await
            .expect("the owner never ended the provider")
            .expect("the held resource was dropped without a release");
        let pid: libc::pid_t = std::fs::read_to_string(&marker)
            .expect("the provider started and wrote its pid")
            .trim()
            .parse()
            .expect("a numeric pid");
        // Safety: signal 0 only asks whether the pid exists; it sends nothing.
        let probe = unsafe { libc::kill(pid, 0) };
        assert_eq!(
            (probe, std::io::Error::last_os_error().raw_os_error()),
            (-1, Some(libc::ESRCH)),
            "the provider was reaped, so the pid no longer exists"
        );
    }

    /// A program that cannot execute is the ordinary start failure: nothing ran,
    /// so the mark is cleared and held resources are released at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_cannot_execute_clears_the_mark_and_releases_held_at_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let lease = crate::agents::provider_lease::acquire(&lease_path)
            .expect("acquire")
            .expect("unix lease");
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release {
            pid: Arc::new(AtomicU32::new(0)),
            released,
        };

        let result = spawn_unregistered(
            &spec("/nonexistent/slashit-no-such-program", &[]),
            Some(lease),
            Box::new(held),
            start_tree,
        );

        assert!(matches!(result, Err(AcpError::NotSpawned(_))));
        assert!(releases.try_recv().is_ok(), "the held resource was kept after a failed start");
        assert!(
            !crate::agents::provider_lease::record_forbids_start(&lease_path),
            "the spawn mark was kept although no program ran"
        );
    }

    /// Starts `sleep 30` with piped stdio and reaps it outside the owner, so
    /// every wait the owner makes on it fails.
    fn externally_reaped_child() -> Leader {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let (mut child, _) = start_tree(&mut command).expect("start");
        let pid = child.id().expect("pid") as libc::pid_t;
        // Safety: `pid` is this test's own child; the test reaps it here.
        let mut status = 0;
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        }
        assert!(child.try_wait().is_err(), "the fixture must make the owner's wait fail");
        child
    }

    #[tokio::test]
    async fn a_wait_error_after_a_failed_start_does_not_release_held() {
        let child = externally_reaped_child();
        let kernel: Arc<dyn Kernel> = Scripted::new(vec![Step::Exited], None);
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release {
            pid: Arc::new(AtomicU32::new(0)),
            released,
        };

        let result = spawn_unregistered(&spec("sh", &["-c", "exit 0"]), None, Box::new(held), |_| {
            Err(StartError::Created {
                error: std::io::Error::other("start failed"),
                child,
                kernel,
            })
        });
        assert!(matches!(result, Err(AcpError::Spawn(_))));

        // A failed wait establishes no reap, so `held` must still be retained.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), releases.recv()).await.is_err(),
            "held was released after a wait error that established no reap"
        );
    }

    #[tokio::test]
    async fn a_wait_error_in_supervision_reports_and_keeps_held() {
        let child = externally_reaped_child();
        let kernel: Arc<dyn Kernel> = Scripted::new(vec![Step::Exited], None);
        let (released, mut releases) = mpsc::unbounded_channel();
        let held = Release {
            pid: Arc::new(AtomicU32::new(0)),
            released,
        };

        let owned = spawn_unregistered(&spec("sh", &["-c", "exit 0"]), None, Box::new(held), |_| {
            Ok((child, kernel))
        })
        .expect("spawn");
        let mut exit = owned.authority.exit_receiver();
        next_report(&mut exit, unconfirmed).await;

        assert!(
            tokio::time::timeout(Duration::from_secs(1), releases.recv()).await.is_err(),
            "held was released by supervision after a wait error"
        );
    }
}

#[cfg(all(test, unix))]
mod run_bounded_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    struct KillPidFile(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl Drop for KillPidFile {
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(&self.0).and_then(|text| {
                text.trim().parse::<libc::pid_t>().map_err(std::io::Error::other)
            }) {
                // Safety: the pid is recorded by the child this test launched.
                unsafe { libc::kill(pid, libc::SIGKILL); }
            }
        }
    }

    fn recovery_fixture(root: &std::path::Path) -> (Arc<crate::resource_recovery::ResourceRecovery>, crate::config::Storage) {
        for name in ["config", "data", "cache", "runtime", "checkout"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let storage = crate::config::Storage::with_paths(crate::config::paths::AppPaths::with_roots(
            root.join("config"), root.join("data"), root.join("cache"), root.join("runtime"),
        ));
        (Arc::new(crate::resource_recovery::ResourceRecovery::open(storage.clone()).unwrap()), storage)
    }

    #[tokio::test]
    async fn normal_managed_completion_durably_resolves_its_intent() {
        let dir = tempfile::TempDir::new().unwrap();
        let (recovery, storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let mut command = Command::new("sh");
        command.args(["-c", "printf done"]);
        let run = run_bounded_with(
            &mut command,
            Duration::from_secs(3),
            1024,
            std::future::pending(),
            Some(checkout.to_str().unwrap()),
            &registry,
            start_tree,
        ).await.unwrap();
        assert_eq!(run.stdout, b"done");
        assert!(recovery.unresolved().is_empty());
        let records = storage.resource_recovery_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, crate::resource_recovery::ResourceHoldState::Resolved);
        assert!(records[0].termination_confirmed);
    }

    #[tokio::test]
    async fn a_managed_operation_timeout_drains_after_termination_without_creating_a_stale_hold() {
        let dir = tempfile::TempDir::new().unwrap();
        let (recovery, _storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let mut command = Command::new("sh");
        command.args(["-c", "printf ready; exec 1>&- 2>&-; exec sleep 30"]);

        let result = run_bounded_with(
            &mut command,
            Duration::from_millis(150),
            1024,
            std::future::pending(),
            Some(checkout.to_str().unwrap()),
            &registry,
            start_tree,
        )
        .await;

        assert!(matches!(result, Err(BoundedError::TimedOutWithOutput { ref stdout, .. }) if stdout == b"ready"), "unexpected result: {result:?}");
        assert!(recovery.unresolved().is_empty(), "pipe EOF preceded the operation deadline, but confirmed termination resolves the completed output intent");
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn confirmed_managed_group_with_a_writer_past_drain_bound_keeps_a_restart_safe_hold() {
        let dir = tempfile::TempDir::new().unwrap();
        let (recovery, _storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let pid_file = dir.path().join("escaped.pid");
        let _kill_escaped_writer = KillPidFile(pid_file.clone());
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 30' & while [ ! -s {} ]; do sleep 0.01; done; exit 0",
            pid_file.display(),
            pid_file.display(),
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let result = run_bounded_with(
            &mut command,
            Duration::from_secs(6),
            1024,
            std::future::pending(),
            Some(checkout.to_str().unwrap()),
            &registry,
            start_tree,
        ).await;
        assert!(matches!(result, Err(BoundedError::OutputDrainTimedOut { .. })), "unexpected result: {result:?}");
        let hold = recovery.unresolved().pop().expect("the material unresolved resource remains protected");
        assert!(hold.termination_confirmed, "this reports managed group confirmation only");
        assert_eq!(hold.reason, crate::resource_recovery::ResourceHoldReason::OutputDrainTimedOut);
        assert_eq!(hold.output, crate::resource_recovery::ResourceOutputState::TimedOut);
        assert!(registry.admit_access(Some(checkout.to_str().unwrap()), ResourceAccess::Exclusive).is_err());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let pid: i32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                break text.trim().parse().expect("escaped test writer pid");
            }
            assert!(tokio::time::Instant::now() < deadline, "escaped writer did not publish its test pid");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(pid > 0, "escaped writer has a valid process id");
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn escaped_writer_closing_both_pipes_does_not_resolve_its_durable_hold() {
        let dir = tempfile::TempDir::new().unwrap();
        let (recovery, storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let pid_file = dir.path().join("escaped-closed-pipes.pid");
        let close_pipes = dir.path().join("close-pipes");
        let pipes_closed = dir.path().join("pipes-closed");
        let stop_writer = dir.path().join("stop-writer");
        let _kill_escaped_writer = KillPidFile(pid_file.clone());
        let script = format!(
            r#"setsid sh -c '
echo $$ > {};
while [ ! -e {} ]; do sleep 0.01; done;
exec 1>&- 2>&-;
echo closed > {};
while [ ! -e {} ]; do sleep 0.01; done;
exec sleep 30
' &
while [ ! -s {} ]; do sleep 0.01; done;
exec sleep 30"#,
            pid_file.display(),
            close_pipes.display(),
            pipes_closed.display(),
            stop_writer.display(),
            pid_file.display(),
        );
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let run_registry = registry.clone();
        let run_checkout = checkout.clone();
        let run = tokio::spawn(async move {
            let mut command = Command::new("sh");
            command.args(["-c", &script]);
            run_bounded_with(
                &mut command,
                Duration::from_secs(6),
                1024,
                async move { let _ = cancel_rx.await; },
                Some(run_checkout.to_str().unwrap()),
                &run_registry,
                move |command| {
                    let result = start_tree(command);
                    let _ = started_tx.send(());
                    result
                },
            ).await
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("the managed process was launched")
            .expect("the launch acknowledgement was sent");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pid_file.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the escaped writer started before cancellation");
        cancel_tx.send(()).unwrap();
        let result = run.await.unwrap();
        assert!(
            matches!(result, Err(BoundedError::Cancelled)),
            "unexpected result: {result:?}"
        );
        let hold = recovery
            .unresolved()
            .pop()
            .expect("the escaped writer keeps the resource protected");
        assert_eq!(hold.reason, crate::resource_recovery::ResourceHoldReason::OutputDrainTimedOut);

        std::fs::write(&close_pipes, b"close").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pipes_closed.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the escaped writer acknowledged closing stdout and stderr");

        let restarted = crate::resource_recovery::ResourceRecovery::open(storage).unwrap();
        let recovered = restarted
            .unresolved()
            .into_iter()
            .find(|record| record.id == hold.id)
            .expect("closing the pipes does not resolve the hold across restart");
        assert_eq!(recovered.state, crate::resource_recovery::ResourceHoldState::Unresolved);
        assert!(restarted
            .blocks_resource(
                checkout.to_str().unwrap(),
                crate::resource_recovery::ResourceHoldAccess::Exclusive
            )
            .unwrap());
        std::fs::write(&stop_writer, b"stop").unwrap();
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn operation_deadline_with_an_escaped_writer_keeps_a_restart_safe_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (recovery, _storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let pid_file = dir.path().join("escaped-at-deadline.pid");
        let _kill_escaped_writer = KillPidFile(pid_file.clone());
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 30' & while [ ! -s {} ]; do sleep 0.01; done; exec sleep 30",
            pid_file.display(),
            pid_file.display(),
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);

        let result = run_bounded_with(
            &mut command,
            Duration::from_millis(400),
            1024,
            std::future::pending(),
            Some(checkout.to_str().unwrap()),
            &registry,
            start_tree,
        )
        .await;
        assert!(
            matches!(result, Err(BoundedError::TimedOutWithOutput { .. })),
            "unexpected result: {result:?}"
        );
        let hold = recovery
            .unresolved()
            .pop()
            .expect("an escaped writer keeps the resource held after the managed deadline");
        assert!(hold.termination_confirmed, "only the managed group is confirmed");
        assert_eq!(hold.reason, crate::resource_recovery::ResourceHoldReason::OutputDrainTimedOut);
        assert_eq!(hold.output, crate::resource_recovery::ResourceOutputState::TimedOut);
        assert!(registry
            .admit_access(Some(checkout.to_str().unwrap()), ResourceAccess::Exclusive)
            .is_err());

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("escaped writer started before the deadline")
            .trim()
            .parse()
            .expect("escaped writer pid");
        assert!(pid > 0);
    }

    /// Runs `script` with a 1024-byte stdout limit on a checkout with durable
    /// holds, and returns its error and the hold left unresolved.
    #[cfg(target_os = "linux")]
    async fn overflowing_run(
        dir: &std::path::Path,
        script: &str,
    ) -> (BoundedError, Option<crate::resource_recovery::ResourceHoldRecord>) {
        let (recovery, _storage) = recovery_fixture(dir);
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let started = tokio::time::Instant::now();
        let error = run_bounded_with(
            &mut command,
            Duration::from_secs(20),
            1024,
            std::future::pending(),
            Some(dir.join("checkout").to_str().unwrap()),
            &registry,
            start_tree,
        )
        .await
        .expect_err("stdout exceeds its cap");
        assert!(started.elapsed() < Duration::from_secs(15), "overflow waited for the deadline");
        (error, recovery.unresolved().pop())
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn overflow_with_an_escaped_writer_keeps_its_hold() {
        // The writer keeps both pipes, only stderr, or keeps writing to stdout.
        for writer in ["exec sleep 30", "exec sleep 30 >/dev/null", "exec cat /dev/zero"] {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("escaped.pid");
            let _kill_escaped_writer = KillPidFile(pid_file.clone());
            let pid = pid_file.display();
            let script = format!(
                "setsid sh -c 'echo $$ > {pid}; {writer}' & while [ ! -s {pid} ]; do sleep 0.01; done; head -c 4096 /dev/zero; exec sleep 30"
            );
            let (error, hold) = overflowing_run(dir.path(), &script).await;
            assert!(matches!(error, BoundedError::OutputDrainTimedOut { .. }), "{writer}: {error:?}");
            let hold = hold.expect("the escaped writer keeps the resource held");
            assert!(hold.termination_confirmed, "only the managed group is confirmed");
            assert_eq!(hold.reason, crate::resource_recovery::ResourceHoldReason::OutputDrainTimedOut);
            assert_eq!(hold.output, crate::resource_recovery::ResourceOutputState::TimedOut);
        }
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn an_ordinary_overflow_resolves_its_hold() {
        for script in ["head -c 4096 /dev/zero", "sleep 30 & cat /dev/zero"] {
            let dir = tempfile::tempdir().unwrap();
            let (error, hold) = overflowing_run(dir.path(), script).await;
            assert!(matches!(error, BoundedError::OutputTooLarge(1024)), "{script}: {error:?}");
            assert!(hold.is_none(), "{script}: {hold:?}");
        }
    }

    #[tokio::test]
    async fn cancellation_ends_managed_work_and_does_not_leave_an_escaped_execution_hold() {
        let dir = tempfile::TempDir::new().unwrap();
        let (recovery, _storage) = recovery_fixture(dir.path());
        let registry = RunRegistry::new();
        registry.configure_recovery(recovery.clone()).unwrap();
        let checkout = dir.path().join("checkout");
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let registry_for_run = registry.clone();
        let checkout_for_run = checkout.clone();
        let run = tokio::spawn(async move {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 30"]);
            run_bounded_with(
                &mut command,
                Duration::from_secs(10),
                1024,
                async move { let _ = cancel_rx.await; },
                Some(checkout_for_run.to_str().unwrap()),
                &registry_for_run,
                move |command| {
                    let result = start_tree(command);
                    let _ = ready_tx.send(());
                    result
                },
            ).await
        });
        tokio::time::timeout(Duration::from_secs(2), ready_rx).await.unwrap().unwrap();
        cancel_tx.send(()).unwrap();
        assert!(matches!(run.await.unwrap(), Err(BoundedError::Cancelled)));
        assert!(recovery.unresolved().is_empty());
        assert!(registry.admit_access(Some(checkout.to_str().unwrap()), ResourceAccess::Exclusive).is_ok());
    }

    #[tokio::test]
    async fn confirmed_tree_with_unknown_status_is_a_bounded_operation_error() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn the empty-output fixture");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let _ = child.wait().await.expect("the fixture exits");
        let (control, _requests) = mpsc::unbounded_channel();
        let (_report, exit) = watch::channel(Some(Ok(Exit {
            status: None,
            group: TreeEnd::Confirmed,
        })));
        let authority = ProcessAuthority::new(control, exit);
        let owner = RunOwner {
            authority: Some(authority),
            _registration: None,
            deadline_end_failed: AtomicBool::new(false),
        };
        let registry = RunRegistry::new();
        let admission = registry.admit(None).unwrap();

        let result = collect_run(
            stdout,
            stderr,
            &owner,
            1024,
            Capture::default(),
            tokio::time::Instant::now() + Duration::from_secs(5),
            std::future::pending(),
            admission,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        assert!(
            matches!(result, Err(BoundedError::ExitStatusUnavailable { .. })),
            "unknown status remains an operation error even when the tree ended: {result:?}"
        );
    }

    /// Whether `pid` is alive and not a zombie, read from `/proc`. Linux only:
    /// other Unix platforms have no `/proc`.
    #[cfg(target_os = "linux")]
    fn process_is_running(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    }

    #[tokio::test]
    async fn a_program_that_cannot_be_created_is_reported_not_started() {
        let mut command = Command::new("/nonexistent/slashit-program");
        let error = run_bounded(&mut command, Duration::from_secs(5), 1024, std::future::pending())
            .await
            .expect_err("no program exists to run");
        assert!(matches!(error, BoundedError::NotStarted(_)), "{error:?}");
    }

    /// The process was created, then its pipes failed. It may have run, so the
    /// outcome is `Ended`, never `NotStarted`, and its tree is confirmed ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_created_run_whose_pipes_fail_is_ended_and_never_not_started() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let marker = dir.path().join("started");
        crate::process_tree::ATTACH_FAULT.with(|fault| *fault.borrow_mut() = Some(marker.clone()));
        let mut command = Command::new("sh");
        command.args(["-c", &format!("echo started > '{}'; exec sleep 30", marker.display())]);
        let registry = RunRegistry::new();

        let error = run_bounded_with(
            &mut command,
            Duration::from_secs(5),
            1024,
            std::future::pending(),
            None,
            &registry,
            start_tree,
        )
        .await
        .expect_err("the pipes failed after the process was created");

        assert!(matches!(error, BoundedError::Ended(_)), "{error:?}");
        assert!(marker.exists(), "the process was created before the failure");
        assert!(lock(&registry.0).retained.is_empty(), "a confirmed end is not retained");
    }

    /// Unix model: the first group signal fails before the reap, and the group
    /// outlives the run's bound. The unconfirmed owner is retained, and only an
    /// explicit recovery confirms the end, by observing the group empty. No
    /// signal is sent after the reap.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retained_unix_tree_is_confirmed_by_recovery_once_its_group_empties() {
        use crate::process_tree::unix_signal_fault_tests::FirstSignalFails;
        use std::sync::atomic::AtomicUsize;
        let kernel = Arc::new(FirstSignalFails { signals: AtomicUsize::new(0) });
        let launch_kernel = kernel.clone();
        let registry = RunRegistry::new();
        let mut command = Command::new("sh");
        // The background sleep outlives the run's bound and then ends by itself.
        command.args(["-c", "sleep 12 & exit 0"]);

        let error = run_bounded_with(
            &mut command,
            Duration::from_millis(300),
            1024,
            std::future::pending(),
            None,
            &registry,
            move |command| {
                crate::process_tree::start(command).map(|(child, _)| {
                    let kernel: Arc<dyn crate::process_tree::Kernel> = launch_kernel;
                    (child, kernel)
                })
            },
        )
        .await
        .expect_err("the group outlives the run's bound");

        assert!(matches!(error, BoundedError::Unconfirmed(_) | BoundedError::UnconfirmedWithOutput { .. }), "{error:?}");
        assert_eq!(lock(&registry.0).retained.len(), 1, "the unconfirmed owner is retained");
        assert_eq!(registry.recover(CONFIRM_WAIT).await, 0, "recovery confirms the emptied group");
        assert!(lock(&registry.0).retained.is_empty(), "a confirmed owner leaves the registry once");
        assert_eq!(kernel.signals.load(std::sync::atomic::Ordering::SeqCst), 1, "no signal after the reap");
    }

    /// A run on a resource is refused while an earlier tree stays unconfirmed,
    /// even after the bounded admission recovery. The fixture's dedicated group
    /// is then explicitly cleaned up before the resource is admitted again.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_run_on_a_resource_is_refused_while_an_earlier_tree_on_it_is_unconfirmed() {
        use crate::process_tree::unix_signal_fault_tests::FirstSignalFails;
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir().expect("scratch directory");
        let leader_file = dir.path().join("leader.pid");
        let descendant_file = dir.path().join("descendant.pid");
        let registry = RunRegistry::new();
        let kernel = Arc::new(FirstSignalFails { signals: AtomicUsize::new(0) });
        let launch_kernel = kernel.clone();
        let mut first = Command::new("sh");
        first.args(["-c", &format!(
            "echo $$ > '{}'; sleep 600 & echo $! > '{}'; exit 0",
            leader_file.display(), descendant_file.display()
        )]);

        let error = run_bounded_with(
            &mut first,
            Duration::from_millis(300),
            1024,
            std::future::pending(),
            Some("checkout-a"),
            &registry,
            move |command| {
                crate::process_tree::start(command).map(|(child, _)| {
                    let kernel: Arc<dyn crate::process_tree::Kernel> = launch_kernel;
                    (child, kernel)
                })
            },
        )
        .await
        .expect_err("the group outlives the run's bound");
        assert!(matches!(error, BoundedError::Unconfirmed(_) | BoundedError::UnconfirmedWithOutput { .. }), "{error:?}");

        let marker = dir.path().join("second-ran");
        let mut second = Command::new("sh");
        second.args(["-c", &format!("touch '{}'", marker.display())]);
        let refused = run_bounded_with(
            &mut second,
            Duration::from_secs(5),
            1024,
            std::future::pending(),
            Some("checkout-a"),
            &registry,
            start_tree,
        )
        .await
        .expect_err("the earlier tree on this resource is unconfirmed");
        assert!(matches!(refused, BoundedError::NotStarted(_)), "{refused:?}");
        assert!(!marker.exists(), "a refused run creates no process");

        let mut other = Command::new("sh");
        other.args(["-c", "exit 0"]);
        run_bounded_with(
            &mut other,
            Duration::from_secs(5),
            1024,
            std::future::pending(),
            Some("checkout-b"),
            &registry,
            start_tree,
        )
        .await
        .expect("another resource is not affected");

        let pgid: libc::pid_t = std::fs::read_to_string(&leader_file)
            .expect("fixture leader PID")
            .trim()
            .parse()
            .expect("valid fixture leader PID");
        let descendant: u32 = std::fs::read_to_string(&descendant_file)
            .expect("fixture descendant PID")
            .trim()
            .parse()
            .expect("valid fixture descendant PID");
        assert!(process_is_running(descendant), "the fixture descendant survived bounded recovery");
        assert_ne!(pgid, unsafe { libc::getpgrp() }, "fixture group is not this test process group");
        // Safety: `pgid` is the dedicated group created for this fixture, and
        // its live descendant prevents that group ID from being reused.
        assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0, "terminate only the fixture-owned group");
        assert_eq!(registry.recover(CONFIRM_WAIT).await, 0, "the cleaned fixture group is confirmed empty");
        assert!(!process_is_running(descendant), "the fixture descendant is gone");

        let mut again = Command::new("sh");
        again.args(["-c", "exit 0"]);
        run_bounded_with(
            &mut again,
            Duration::from_secs(5),
            1024,
            std::future::pending(),
            Some("checkout-a"),
            &registry,
            start_tree,
        )
        .await
        .expect("the resource is free once its earlier tree is confirmed");
    }

    /// Dropping the run's future is cancellation. Its background descendant, in
    /// the same group, must end as well, not only the leader.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_the_run_ends_its_background_descendant() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let pid_file = dir.path().join("child.pid");
        let script = format!("/bin/sleep 30 & echo $! > '{}'; /bin/sleep 30", pid_file.display());
        let task = tokio::spawn(async move {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(script);
            run_bounded(&mut command, Duration::from_secs(60), 1024, std::future::pending()).await
        });

        let mut child = None;
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    child = Some(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let child = child.expect("the run recorded its background child");
        assert!(process_is_running(child), "the background child is running before cancellation");

        task.abort();
        let _ = task.await;
        for _ in 0..500 {
            if !process_is_running(child) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("background child {child} outlived the cancelled run");
    }

    /// A kernel whose first `failing` group signals fail, and which signals after
    /// the reap, as a Job Object does. Its leader waiter reports the leader
    /// exited at once; the reap is real, and the program is `exit 0`.
    struct FlakyKill {
        failing: std::sync::atomic::AtomicUsize,
    }

    struct ExitsAtOnce;

    impl crate::process_tree::LeaderWait for ExitsAtOnce {
        fn wait_slice(&mut self) -> crate::process_tree::WaitOutcome {
            crate::process_tree::WaitOutcome::Exited
        }
    }

    impl Kernel for FlakyKill {
        fn leader_waiter(self: Arc<Self>, _pid: u32) -> Box<dyn crate::process_tree::LeaderWait> {
            Box::new(ExitsAtOnce)
        }

        fn kill_group(&self, _pid: u32) -> Result<(), String> {
            let failed = self
                .failing
                .fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if failed { Err("injected kill failure".into()) } else { Ok(()) }
        }

        fn group_present(&self, _pid: u32) -> Result<bool, String> {
            Ok(false)
        }

        fn signals_after_reap(&self) -> bool {
            true
        }
    }

    /// A failed signal before the reap does not keep a run unconfirmed when its
    /// group is observed empty afterwards. The run succeeds, and nothing is
    /// retained. The second injected failure is never consumed, because no
    /// further signal is sent after the reap.
    // The launch closure's return type is fixed by `launch_supervised`, whose
    // `StartError` is large; the lint is about that signature, not this test.
    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn a_failed_pre_reap_signal_does_not_block_a_confirmed_run() {
        let kernel = Arc::new(FlakyKill {
            failing: std::sync::atomic::AtomicUsize::new(2),
        });
        let launch_kernel: Arc<dyn Kernel> = kernel.clone();
        let registry = RunRegistry::new();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("exit 0");
        let run = run_bounded_with(
            &mut command,
            Duration::from_secs(60),
            1024,
            std::future::pending(),
            None,
            &registry,
            move |command| {
                let (leader, _) = start_tree(command)?;
                Ok((leader, launch_kernel))
            },
        )
        .await
        .expect("the group is observed empty after the reap");
        assert!(run.status.success());
        assert_eq!(kernel.failing.load(std::sync::atomic::Ordering::SeqCst), 1, "one failure was consumed");
        assert!(lock(&registry.0).retained.is_empty(), "a confirmed tree is not retained");
    }

    /// A run that confirms its tree is never retained, so the registry holds
    /// nothing for ordinary runs.
    #[tokio::test]
    async fn a_confirmed_run_is_not_retained() {
        let registry = RunRegistry::new();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("exit 0");
        let run = run_bounded_with(&mut command, Duration::from_secs(20), 1024, std::future::pending(), None, &registry, start_tree)
            .await
            .expect("the run finishes with its tree confirmed");
        assert!(run.status.success());
        assert!(lock(&registry.0).retained.is_empty(), "an ordinary run is not retained");
    }

    /// A live caller keeps its registered tree active, so recovery must not
    /// signal it. Once the caller is cancelled and its registration drops, the
    /// retained authority becomes eligible for recovery.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_in_flight_run_is_reachable_by_recovery_before_its_future_ends() {
        let registry = Arc::new(RunRegistry::new());
        let task_registry = registry.clone();
        let task = tokio::spawn(async move {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg("sleep 600");
            run_bounded_with(&mut command, Duration::from_secs(600), 1024, std::future::pending(), None, &task_registry, start_tree).await
        });

        // The owner is registered inside the launch, before the run future waits.
        for _ in 0..500 {
            if !lock(&registry.0).retained.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lock(&registry.0).retained.len(), 1, "the in-flight run is registered");
        assert_eq!(registry.recover(CONFIRM_WAIT).await, 1, "active ownership is not signalled by recovery");
        assert!(!task.is_finished(), "recovery leaves the caller's active process alone");

        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
        assert_eq!(registry.recover(CONFIRM_WAIT).await, 0, "dropped ownership is ended by recovery");
        assert!(lock(&registry.0).retained.is_empty(), "a confirmed in-flight run leaves the registry");
    }

    /// Stdout over its cap is reported at once, even while a background
    /// descendant holds stderr open. Waiting for stderr to close would report it
    /// only at the 20-second deadline.
    #[tokio::test]
    async fn stdout_overflow_is_reported_before_stderr_closes() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("head -c 4096 /dev/zero; /bin/sleep 30");
        let started = tokio::time::Instant::now();
        let error = run_bounded(&mut command, Duration::from_secs(20), 1024, std::future::pending())
            .await
            .expect_err("stdout exceeds its cap");
        assert!(matches!(error, BoundedError::OutputTooLarge(1024)), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(10), "overflow waited for the deadline");
    }
}

#[cfg(all(test, windows))]
mod windows_wait_failure_tests {
    use super::*;
    use crate::process_tree::windows_tests::{fixture_command, ProcessProbe};
    use std::sync::atomic::Ordering::SeqCst;

    struct WaitFaultPid(u32);

    impl Drop for WaitFaultPid {
        fn drop(&mut self) {
            let _ = crate::process_tree::windows::WAIT_FAULT_PID.compare_exchange(
                self.0,
                0,
                SeqCst,
                SeqCst,
            );
        }
    }

    struct ReaperFaultPid(u32);

    impl Drop for ReaperFaultPid {
        fn drop(&mut self) {
            let _ = super::REAPER_FAULT_PID.compare_exchange(self.0, 0, SeqCst, SeqCst);
        }
    }

    struct Held(Arc<AtomicBool>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    #[tokio::test]
    async fn a_job_handle_recovers_a_failed_leader_wait_and_releases_held_after_descendants_end() {
        let record = tempfile::tempdir().expect("fixture directory");
        let mut command = Command::from(fixture_command("sleep_with_descendant", record.path()));
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let released = Arc::new(AtomicBool::new(false));
        let held: Box<dyn Send> = Box::new(Held(released.clone()));
        let (registered, authority_rx) = tokio::sync::oneshot::channel();
        let launched = launch_supervised(&mut command, None, held, start_tree, move |authority| {
            registered
                .send(authority)
                .unwrap_or_else(|_| panic!("register the child authority"));
        })
        .unwrap_or_else(|_| panic!("launch the supervised fixture"));
        let authority = authority_rx.await.expect("the authority was registered");

        let (leader, descendant) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let leader = std::fs::read_to_string(record.path().join("leader"))
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                let descendant = std::fs::read_to_string(record.path().join("descendant"))
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if let (Some(leader), Some(descendant)) = (leader, descendant) {
                    break (leader, descendant);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fixture recorded its leader and descendant");
        let descendant = ProcessProbe::new(descendant);
        assert!(descendant.is_running(), "the descendant is alive before the injected wait failure");

        let mut exit = authority.exit_receiver();
        crate::process_tree::windows::WAIT_FAULT_PID
            .compare_exchange(0, leader, SeqCst, SeqCst)
            .expect("no other test has an armed leader-wait fault");
        let _wait_fault = WaitFaultPid(leader);
        let report = tokio::time::timeout(
            Duration::from_secs(10),
            exit.wait_for(|report| report.is_some()),
        )
        .await
        .expect("the Job handle recovered from the leader wait failure")
        .expect("the supervisor remained available")
        .clone();
        assert!(
            matches!(report, Some(Ok(Exit { group: TreeEnd::Confirmed, .. }))),
            "the Job was terminated and observed empty: {report:?}"
        );
        assert!(descendant.wait_until_stopped(Duration::from_secs(5)), "Job termination ended the surviving descendant");
        assert!(released.load(SeqCst), "held resources release only after Job emptiness is confirmed");
        drop(launched);
    }

    #[tokio::test]
    async fn a_job_handle_recovers_a_reaper_error_without_fabricating_status() {
        let record = tempfile::tempdir().expect("fixture directory");
        let mut command = Command::from(fixture_command("hold_then_exit", record.path()));
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let released = Arc::new(AtomicBool::new(false));
        let held: Box<dyn Send> = Box::new(Held(released.clone()));
        let (registered, authority_rx) = tokio::sync::oneshot::channel();
        let launched = launch_supervised(&mut command, None, held, start_tree, move |authority| {
            registered
                .send(authority)
                .unwrap_or_else(|_| panic!("register the child authority"));
        })
        .unwrap_or_else(|_| panic!("launch the supervised fixture"));
        let authority = authority_rx.await.expect("the authority was registered");
        let (leader, descendant) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let leader = std::fs::read_to_string(record.path().join("leader"))
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                let descendant = std::fs::read_to_string(record.path().join("descendant"))
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok());
                if let (Some(leader), Some(descendant)) = (leader, descendant) {
                    break (leader, descendant);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fixture recorded its leader and descendant");
        let descendant = ProcessProbe::new(descendant);
        assert!(descendant.is_running(), "the descendant is alive before the leader exits");

        crate::process_tree::windows::TERMINATE_FAULT_PID
            .compare_exchange(0, leader, SeqCst, SeqCst)
            .expect("no other test has an armed Job-termination fault");
        crate::process_tree::windows::TERMINATE_FAULTS_REMAINING.store(2, SeqCst);
        let _terminate_fault = crate::process_tree::windows::TerminateFaultPid(leader);
        super::REAPER_FAULT_PID
            .compare_exchange(0, leader, SeqCst, SeqCst)
            .expect("no other test has an armed reaper fault");
        let _reaper_fault = ReaperFaultPid(leader);
        std::fs::write(record.path().join("exit"), "go").expect("release the fixture leader");

        let mut exit = authority.exit_receiver();
        let report = tokio::time::timeout(
            CONFIRM_WAIT + Duration::from_secs(5),
            exit.wait_for(|report| report.is_some()),
        )
        .await
        .expect("the Job reaper recovery completed")
        .expect("the supervisor remained available")
        .clone();
        assert!(
            matches!(report, Some(Ok(Exit { status: None, group: TreeEnd::Unconfirmed(_) }))),
            "the first Job retry is inconclusive while the leader status remains unknown: {report:?}"
        );
        assert!(descendant.is_running(), "the injected Job failures leave the descendant alive");
        assert!(!released.load(SeqCst), "held resources remain while Job emptiness is uncertain");

        authority
            .end(Duration::from_secs(10))
            .await
            .expect("later Job termination confirms the tree");
        let confirmed = tokio::time::timeout(
            Duration::from_secs(1),
            exit.wait_for(|report| matches!(report, Some(Ok(Exit { status: None, group: TreeEnd::Confirmed })))),
        )
        .await
        .expect("the confirmed report remains observable")
        .expect("the supervisor remains available")
        .clone();
        assert!(matches!(confirmed, Some(Ok(Exit { status: None, group: TreeEnd::Confirmed }))));
        assert!(descendant.wait_until_stopped(Duration::from_secs(5)), "the retry ended the surviving descendant");
        assert!(released.load(SeqCst), "held resources release after Job emptiness is confirmed");
        drop(launched);
    }
}

/// F5 measurement, not a correctness test. Times the launch seam on the runtime
/// thread, normal and with a delayed spawn, and reports the longest gap a 1 ms
/// ticker task sees while the launches run on the same thread.
#[cfg(all(test, unix))]
mod f5_launch_measurement {
    use super::*;
    use crate::agents::provider_lease::acquire;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    #[tokio::test]
    #[ignore = "F5 measurement; run by name, never in CI"]
    async fn f5_launch_overhead_measurement() {
        const RUNS: u32 = 20;
        let dir = tempfile::tempdir().expect("tempdir");
        for (label, delay) in [("normal", Duration::ZERO), ("delayed_spawn_50ms", Duration::from_millis(50))] {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            let ticker = tokio::spawn(async move {
                let mut last = Instant::now();
                let mut worst = Duration::ZERO;
                while !flag.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    worst = worst.max(last.elapsed());
                    last = Instant::now();
                }
                worst
            });
            let mut launches = Vec::new();
            for run in 0..RUNS {
                let path = dir.path().join(format!("{label}-{run}.lock"));
                let mut lease = acquire(&path).expect("acquire").expect("unix lease");
                // The launch's spawn mark needs an attempt bound to the lease.
                lease.bind_attempt(crate::agents::provider_lease::Attempt { id: run as u64 + 1, nonce: 0xF5 });
                let mut command = Command::new("true");
                // The supervised launch needs its pipes, as `run_bounded` sets them.
                command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
                let started = Instant::now();
                let launched = launch_supervised(
                    &mut command,
                    Some(&lease),
                    Box::new(()),
                    move |command| {
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        start_tree(command)
                    },
                    |_| {},
                );
                launches.push(started.elapsed());
                let launched = match launched {
                    Ok(launched) => launched,
                    Err(LaunchFailure::NotCreated(error)) => panic!("the launch was not created: {error}"),
                    Err(LaunchFailure::LeaseNotMarked(error)) => panic!("the lease was not marked: {error}"),
                    Err(LaunchFailure::Created { message, .. }) => panic!("the launch was created and ended: {message}"),
                };
                drop(launched);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            stop.store(true, Ordering::SeqCst);
            let worst_gap = ticker.await.expect("ticker");
            launches.sort();
            eprintln!(
                "F5 {label}: runs={RUNS} median_launch={:?} max_launch={:?} worst_ticker_gap={worst_gap:?}",
                launches[launches.len() / 2],
                launches[launches.len() - 1]
            );
        }
    }

    /// The runtime a case drives its launches and its ticker on.
    #[derive(Clone, Copy)]
    enum F5Runtime {
        Current,
        Multi(usize),
    }

    /// One F5 case. Each round starts `tasks` launches together, with one
    /// ticker running over the round. `tasks: 0` measures the ticker's idle floor.
    #[derive(Clone, Copy)]
    struct F5Case {
        name: &'static str,
        runtime: F5Runtime,
        leased: bool,
        tasks: usize,
        delay: Duration,
    }

    /// Rounds per case, so each percentile has 200 gap samples.
    const F5_RUNS: usize = 200;

    /// One launch, timed on the thread that polls it. The timing includes the
    /// lease acquire and spawn mark when leased, the injected delay, and the
    /// spawn itself, which includes the child's pre-exec work.
    async fn f5_launch(path: std::path::PathBuf, leased: bool, delay: Duration, attempt: u64) -> Duration {
        let mut command = Command::new("true");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let lease = if leased {
            let mut lease = acquire(&path).expect("acquire").expect("unix lease");
            lease.bind_attempt(crate::agents::provider_lease::Attempt {
                id: attempt,
                nonce: 0xF5,
            });
            Some(lease)
        } else {
            None
        };
        let launched = launch_supervised(
            &mut command,
            lease.as_ref(),
            Box::new(()),
            move |command| {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                start_tree(command)
            },
            |_| {},
        );
        let elapsed = started.elapsed();
        match launched {
            Ok(launched) => drop(launched),
            Err(LaunchFailure::NotCreated(error)) => panic!("the launch was not created: {error}"),
            Err(LaunchFailure::LeaseNotMarked(error)) => panic!("the lease was not marked: {error}"),
            Err(LaunchFailure::Created { message, .. }) => panic!("the launch was created and ended: {message}"),
        }
        elapsed
    }

    /// Returns every launch latency and one worst ticker gap per round.
    async fn f5_rounds(case: F5Case, dir: std::path::PathBuf) -> (Vec<Duration>, Vec<Duration>) {
        let mut launches = Vec::new();
        let mut gaps = Vec::new();
        for run in 0..F5_RUNS {
            let flag = Arc::new(AtomicBool::new(false));
            let stop = flag.clone();
            let ticker = tokio::spawn(async move {
                let mut last = Instant::now();
                let mut worst = Duration::ZERO;
                while !stop.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    worst = worst.max(last.elapsed());
                    last = Instant::now();
                }
                worst
            });
            let mut round = Vec::with_capacity(case.tasks);
            for index in 0..case.tasks {
                let path = dir.join(format!("run{run}-{index}.lock"));
                let attempt = (run * case.tasks + index) as u64 + 1;
                round.push(tokio::spawn(f5_launch(path, case.leased, case.delay, attempt)));
            }
            for handle in round {
                launches.push(handle.await.expect("launch task"));
            }
            flag.store(true, Ordering::SeqCst);
            gaps.push(ticker.await.expect("ticker"));
            // Keeps rounds apart, so one round's supervisor work is not the next round's.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        (launches, gaps)
    }

    fn f5_ms(value: Duration) -> String {
        format!("{:.3}ms", value.as_secs_f64() * 1e3)
    }

    /// Nearest-rank percentiles. Sorts the samples in place.
    fn f5_summary(samples: &mut [Duration]) -> String {
        if samples.is_empty() {
            return "no samples".to_string();
        }
        samples.sort();
        let len = samples.len();
        let at = |percent: usize| samples[(len * percent).div_ceil(100).max(1) - 1];
        format!(
            "p50={} p95={} p99={} max={}",
            f5_ms(at(50)),
            f5_ms(at(95)),
            f5_ms(at(99)),
            f5_ms(at(100))
        )
    }

    /// The filesystem type of `path`, as `stat -f -c %T` reports it.
    fn f5_fs_type(path: &std::path::Path) -> String {
        std::process::Command::new("stat")
            .args(["-f", "-c", "%T"])
            .arg(path)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// Runs one case and prints one `F5-MEASURE` line. The lease directory comes
    /// from `tempfile`, so it follows TMPDIR; the line records both.
    fn f5_measure_case(case: F5Case) {
        let runtime = match case.runtime {
            F5Runtime::Current => tokio::runtime::Builder::new_current_thread().enable_all().build(),
            F5Runtime::Multi(workers) => tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build(),
        }
        .expect("runtime");
        let runtime_label = match case.runtime {
            F5Runtime::Current => "current_thread".to_string(),
            F5Runtime::Multi(workers) => format!("multi_thread_{workers}"),
        };
        let tmpdir = std::env::var("TMPDIR").unwrap_or_else(|_| "unset".to_string());
        let dir = tempfile::tempdir().expect("tempdir");
        let fs_type = f5_fs_type(dir.path());
        let (mut launches, mut gaps) = runtime.block_on(f5_rounds(case, dir.path().to_path_buf()));
        eprintln!(
            "F5-MEASURE case={} runtime={} leased={} tasks={} delay_ms={} runs={} launch_samples={} gap_samples={} TMPDIR={} lease_dir={} fs_type={} launch[{}] worst_gap[{}]",
            case.name,
            runtime_label,
            case.leased,
            case.tasks,
            case.delay.as_millis(),
            F5_RUNS,
            launches.len(),
            gaps.len(),
            tmpdir,
            dir.path().display(),
            fs_type,
            f5_summary(&mut launches),
            f5_summary(&mut gaps)
        );
    }

    const F5_NONE: Duration = Duration::ZERO;
    const F5_DELAY: Duration = Duration::from_millis(50);

    /// Baseline: the same launch seam with no lease, so no acquire, mark or pre-exec sync.
    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_no_lease_current_thread() {
        f5_measure_case(F5Case {
            name: "f5_no_lease_current_thread",
            runtime: F5Runtime::Current,
            leased: false,
            tasks: 1,
            delay: F5_NONE,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_no_lease_multi_thread_4() {
        f5_measure_case(F5Case {
            name: "f5_no_lease_multi_thread_4",
            runtime: F5Runtime::Multi(4),
            leased: false,
            tasks: 1,
            delay: F5_NONE,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_lease_current_thread() {
        f5_measure_case(F5Case {
            name: "f5_lease_current_thread",
            runtime: F5Runtime::Current,
            leased: true,
            tasks: 1,
            delay: F5_NONE,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_lease_multi_thread_2() {
        f5_measure_case(F5Case {
            name: "f5_lease_multi_thread_2",
            runtime: F5Runtime::Multi(2),
            leased: true,
            tasks: 1,
            delay: F5_NONE,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_lease_multi_thread_4() {
        f5_measure_case(F5Case {
            name: "f5_lease_multi_thread_4",
            runtime: F5Runtime::Multi(4),
            leased: true,
            tasks: 1,
            delay: F5_NONE,
        });
    }

    /// Concurrent launches, four at once on one thread.
    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_lease_current_thread_n4() {
        f5_measure_case(F5Case {
            name: "f5_lease_current_thread_n4",
            runtime: F5Runtime::Current,
            leased: true,
            tasks: 4,
            delay: F5_NONE,
        });
    }

    /// Concurrent launches, four at once on four worker threads.
    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_lease_multi_thread_4_n4() {
        f5_measure_case(F5Case {
            name: "f5_lease_multi_thread_4_n4",
            runtime: F5Runtime::Multi(4),
            leased: true,
            tasks: 4,
            delay: F5_NONE,
        });
    }

    /// The same seam with the injected 50 ms spawn delay, which the launch closure sleeps on the polling thread.
    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_no_lease_current_thread() {
        f5_measure_case(F5Case {
            name: "f5_delayed_no_lease_current_thread",
            runtime: F5Runtime::Current,
            leased: false,
            tasks: 1,
            delay: F5_DELAY,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_lease_current_thread() {
        f5_measure_case(F5Case {
            name: "f5_delayed_lease_current_thread",
            runtime: F5Runtime::Current,
            leased: true,
            tasks: 1,
            delay: F5_DELAY,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_lease_multi_thread_2() {
        f5_measure_case(F5Case {
            name: "f5_delayed_lease_multi_thread_2",
            runtime: F5Runtime::Multi(2),
            leased: true,
            tasks: 1,
            delay: F5_DELAY,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_lease_multi_thread_4() {
        f5_measure_case(F5Case {
            name: "f5_delayed_lease_multi_thread_4",
            runtime: F5Runtime::Multi(4),
            leased: true,
            tasks: 1,
            delay: F5_DELAY,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_lease_current_thread_n4() {
        f5_measure_case(F5Case {
            name: "f5_delayed_lease_current_thread_n4",
            runtime: F5Runtime::Current,
            leased: true,
            tasks: 4,
            delay: F5_DELAY,
        });
    }

    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_delayed_lease_multi_thread_4_n4() {
        f5_measure_case(F5Case {
            name: "f5_delayed_lease_multi_thread_4_n4",
            runtime: F5Runtime::Multi(4),
            leased: true,
            tasks: 4,
            delay: F5_DELAY,
        });
    }

    /// Ticker floor: no launches, so the worst gap is the 1 ms sleep loop's own
    /// wake-up jitter. Read every other gap against this line.
    #[test]
    #[ignore = "F5 measurement; run by name with --exact, never in CI"]
    fn f5_ticker_floor_current_thread() {
        f5_measure_case(F5Case {
            name: "f5_ticker_floor_current_thread",
            runtime: F5Runtime::Current,
            leased: false,
            tasks: 0,
            delay: F5_NONE,
        });
    }
}
