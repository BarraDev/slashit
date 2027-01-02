// SPDX-License-Identifier: MPL-2.0
//! The OpenCode Worker: one `opencode acp` process per run, driven over ACP v1.
//!
//! [`super::coding_run::CodingRunner`] exposes this run through the same
//! operations as the Claude run, so `TaskExecutor` never names OpenCode. Here
//! stay the ACP lifecycle, the mapping of ACP updates to
//! [`CodingRunEvent`]s, and the permission policy.
//!
//! Lifecycle: spawn (holding the provider lease), initialize, create a
//! session, send the Task prompt, forward updates, then end the process. A
//! turn that does not end with `end_turn` is a failure, and so is a turn that
//! times out.
//!
//! Permission policy: [`OPENCODE_POLICY_CONTENT`] is the native OpenCode V2
//! permission set every Worker runs under. It allows reads, globs, searches,
//! edits and the shell, so a Worker can build and test its checkout, and it
//! denies every other action and `external_directory`. Limits of that policy:
//!
//! - The shell is not confined by `external_directory`. It runs as the host
//!   account, so it can read, write or delete outside the Task Checkout and reach
//!   the network. This is an accepted product choice for trusted local Workers,
//!   and it is not an OS sandbox.
//! - OpenCode still offers the model `skill`, but every call is refused with
//!   `permission.rejected`.
//! - The built-in `opencode_worktree_remove` is gated by `edit`, which is allowed,
//!   so the deny rule does not stop it. OpenCode refuses any directory it did not
//!   register as a worktree of the project, which excludes the Task Checkouts
//!   SlashIt creates with `git worktree add`. A worktree OpenCode did register
//!   may still be removed, including with `force`; that case was not tested. This
//!   is a limit of the tool's behavior, not a guarantee against filesystem
//!   deletion. A shell-enabled Worker already has the host account's filesystem
//!   authority.
//!
//! OpenCode is started under
//! [`policy_env`], which also points its global configuration at an empty
//! directory that this run owns, and turns off the repository's own
//! configuration. The user's global configuration would otherwise override the
//! policy: its agent permissions win over the inline policy, and its plugins
//! load inside the Worker.
//!
//! The Coding policy was probed against OpenCode 2.2.5 with a local scripted
//! model and no paid provider: the tools offered to the model, shell execution,
//! refusal of writes outside the checkout, and the `skill` and worktree-removal
//! behavior above. Known gaps: a symbolic link inside the checkout is followed by
//! `read`, because the path check does not see its target, and that is not
//! closed here. Global commands and the `question` and `websearch` tools were
//! not exercised individually.
//!
//! SlashIt has no interactive approval path yet, so nothing is approved. A
//! request that arrives anyway is refused, and a request with no reject option
//! is cancelled. The connection itself cancels a request that gets no answer in
//! time, and nothing is ever approved by a timeout, a dropped answer or a closed
//! connection. Each refusal is recorded on the run
//! ([`OpenCodeRunner::refused_permissions`]). A turn that still ends with
//! `end_turn` is `Ok`, so the executor decides from the checkout whether the
//! Task was finished.

use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use tokio::sync::{broadcast, Mutex, OnceCell, RwLock};
use tokio::task::JoinHandle;

use super::coding_run::CodingRunEvent;
use super::provider_lease::ProviderLease;
use super::runner::{provider_env, LaunchError};
use crate::acp::v1::connection::{AcpError, AgentEvent, Connection, EventStream, SessionRef};
use crate::acp::v1::process::SpawnSpec;
use crate::process_tree::ProcessAuthority;
use crate::acp::v1::types::{
    config_option_value, PermissionDecision, PermissionKind, PermissionOption, SessionUpdate,
    StopReason,
};

/// The program a run starts. A test passes its fake agent instead.
pub const OPENCODE_PROGRAM: &str = "opencode";

/// Bounds each `initialize` and `session/new`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounds one prompt turn. A turn that runs longer is cancelled.
const TURN_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a finished run waits for OpenCode to exit on its own after its
/// input closes, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// How long a cancelled run waits for its process before it is killed.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Permission requests are answered at once, so this is only the connection's
/// upper bound on an answer that never comes.
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Bounds the `--version` probe that runs before each Worker starts.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most stdout the version probe may write. A version report is one line; a
/// larger stream is treated as no report, which leaves the launch to decide.
const VERSION_PROBE_MAX_OUTPUT: u64 = 64 * 1024;

/// The OpenCode permission policy every Worker runs under, in OpenCode's V2
/// `permissions` form. Every action not named is denied, and the last matching
/// rule wins. Allowed: read, glob, grep, edit (which also covers `write`) and
/// shell. `external_directory` is denied for the file tools, not for the shell.
/// An inline policy outranks the project's `opencode.json`, and [`policy_env`]
/// turns that file off as well.
pub const OPENCODE_POLICY_CONTENT: &str = r#"{"permissions":[{"action":"*","resource":"*","effect":"deny"},{"action":"read","resource":"*","effect":"allow"},{"action":"glob","resource":"*","effect":"allow"},{"action":"grep","resource":"*","effect":"allow"},{"action":"edit","resource":"*","effect":"allow"},{"action":"shell","resource":"*","effect":"allow"},{"action":"external_directory","resource":"*","effect":"deny"}]}"#;

/// The variables that pin the OpenCode policy for one process. The Task
/// Checkout is written by a model, so a repository's `opencode.json` must not
/// decide the policy. With project configuration off, that file is not read,
/// and neither are the MCP servers it declares, nor the project's plugins and
/// commands. Probes showed the MCP server and the project plugin starting
/// without any prompt, and a project command's shell substitution running when
/// the prompt named it. `config_dir` replaces the user's global configuration
/// directory, so the user's global permissions, agent overrides and plugins are
/// not read either. It must be owned by this run and hold no configuration but
/// the run's own Workspace instruction file.
pub fn policy_env(config_dir: &str, instructions: Option<&str>) -> Vec<(String, String)> {
    vec![
        ("OPENCODE_DISABLE_PROJECT_CONFIG".to_string(), "1".to_string()),
        ("OPENCODE_CONFIG_DIR".to_string(), config_dir.to_string()),
        ("OPENCODE_CONFIG_CONTENT".to_string(), policy_config_content(instructions)),
    ]
}

/// The inline configuration: the permission policy, plus the instruction file
/// when the run has one. The permissions are the constant's own text, so adding
/// instructions never rebuilds or edits the policy.
fn policy_config_content(instructions: Option<&str>) -> String {
    let Some(path) = instructions else {
        return OPENCODE_POLICY_CONTENT.to_string();
    };
    // The constant is a JSON object, so its first byte is the opening brace.
    let rest = OPENCODE_POLICY_CONTENT.strip_prefix('{').unwrap_or(OPENCODE_POLICY_CONTENT);
    let path = serde_json::Value::String(path.to_string());
    format!(r#"{{"instructions":[{path}],{rest}"#)
}

/// The name of the instruction file in a run's configuration directory.
const INSTRUCTIONS_FILE: &str = "slashit-workspace-instructions.md";

/// Writes the copied Workspace instructions into the run's own configuration
/// directory, where only this run reads them. OpenCode's `instructions` key
/// takes a path, not text. Returns the file's path.
pub fn write_instructions(config_dir: &std::path::Path, text: &str) -> Result<String, String> {
    let path = config_dir.join(INSTRUCTIONS_FILE);
    std::fs::write(&path, text)
        .map_err(|e| format!("The Workspace instructions could not be written for this run: {e}"))?;
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| "The Workspace instructions path is not UTF-8".to_string())
}

/// The environment one OpenCode process is started with: the provider
/// allowlist from `parent`, plus [`policy_env`]. The parent's own `OPENCODE_*`
/// variables are never passed, so a user's setting cannot replace the policy.
pub fn opencode_spawn_env(
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    config_dir: &str,
    instructions: Option<&str>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = provider_env(parent)
        .into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    env.extend(policy_env(config_dir, instructions));
    env
}

/// [`opencode_spawn_env`] of a coding run in `cwd`, with plain Cargo routed
/// through mbx when the project turned that on (see `build_integrations`). The
/// route then also keeps a start-up file for the run's shell in `config_dir`.
fn run_env(cwd: &std::path::Path, config_dir: &str, instructions: Option<&str>) -> Result<Vec<(String, String)>, String> {
    let env = opencode_spawn_env(std::env::vars_os(), config_dir, instructions);
    let Some(route) = crate::build_integrations::cargo_route(cwd) else {
        return Ok(env);
    };
    let mut env = env.into_iter().map(|(name, value)| (name.into(), value.into())).collect();
    route.apply(&mut env);
    #[cfg(unix)]
    route
        .reassert_in_shell(&mut env, std::path::Path::new(config_dir))
        .map_err(|e| format!("The run's Cargo route could not be prepared: {e}"))?;
    Ok(env.into_iter().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))).collect())
}

/// The major version in a `--version` report such as `opencode v2.2.6`.
fn major_version(report: &str) -> Option<u64> {
    report.split_whitespace().find_map(|word| {
        let (major, _) = word.strip_prefix('v').unwrap_or(word).split_once('.')?;
        major.parse().ok()
    })
}

/// Refuses an installed OpenCode that predates the V2 permission format the
/// Worker's policy is written in. Only a report that names a major version
/// below 2 is refused. A probe that fails, times out or prints no version
/// leaves the launch to report its own error, so an unrelated failure is never
/// reported as a version problem. The probe runs the same program with the
/// same environment as the launch. A probe that cannot start, or whose tree
/// cannot be confirmed ended, refuses this launch. The probe is keyed by its
/// checkout, so a retained probe tree also refuses the next attempt.
async fn check_opencode_version(
    program: &str,
    cwd: &std::path::Path,
    env: &[(String, String)],
    task_id: Option<Uuid>,
) -> Result<(), String> {
    let mut command = crate::host_process::tokio_command(program);
    command
        .arg("--version")
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // The probe's whole process group is ended on every path, not only its leader.
    // Keyed by the checkout: a probe tree that is still retained refuses the
    // next probe, so an unresolved probe cannot be bypassed by a retry.
    let key = cwd.to_string_lossy().into_owned();
    use crate::acp::v1::process::BoundedError;
    let result = match task_id {
        Some(task_id) => crate::acp::v1::process::run_bounded_shared_on_for_task(
            task_id,
            &key,
            &mut command,
            VERSION_PROBE_TIMEOUT,
            VERSION_PROBE_MAX_OUTPUT,
            std::future::pending(),
        ).await,
        None => crate::acp::v1::process::run_bounded_shared_on(
            &key,
            &mut command,
            VERSION_PROBE_TIMEOUT,
            VERSION_PROBE_MAX_OUTPUT,
            std::future::pending(),
        ).await,
    };
    let stdout = match result {
        Ok(run) if run.status.success() => run.stdout,
        // The probe's tree stays retained for recovery. Its start is refused,
        // because a process that may still run must not share the start.
        Err(BoundedError::Unconfirmed(reason)) => {
            return Err(format!("The OpenCode version probe could not be confirmed ended: {reason}"));
        }
        Err(BoundedError::UnconfirmedWithOutput { reason, .. }) => {
            return Err(format!("The OpenCode version probe could not be confirmed ended: {reason}"));
        }
        Err(BoundedError::ExitStatusUnavailable { reason, .. }) => {
            return Err(format!("The OpenCode version probe ended, but its exit status is unavailable: {reason}"));
        }
        Err(BoundedError::RecoveryRequired { hold_id, reason }) => {
            return Err(format!("The OpenCode version probe needs resource recovery for hold {hold_id}: {reason}"));
        }
        // A probe that did not start, including a refusal by an earlier tree on
        // this checkout, fails the start rather than passing as success.
        Err(BoundedError::NotStarted(reason)) => {
            return Err(format!("The OpenCode version probe did not start: {reason}"));
        }
        Ok(_)
        | Err(
            BoundedError::Ended(_)
            | BoundedError::OutputTooLarge(_)
            | BoundedError::Read(_)
            | BoundedError::TimedOutWithOutput { .. }
            | BoundedError::OutputDrainTimedOut { .. }
            | BoundedError::Cancelled,
        ) => return Ok(()),
    };
    match major_version(&String::from_utf8_lossy(&stdout)) {
        Some(major) if major < 2 => Err(format!(
            "The OpenCode executable {program} is OpenCode version {major}. SlashIt's OpenCode Coding Worker requires OpenCode V2, which uses the V2 permission format. Install OpenCode V2 and make sure it is the executable SlashIt starts, then try again."
        )),
        _ => Ok(()),
    }
}

/// Runs the provider version probe before a Task attempt reserves its durable
/// execution intent. The probe owns its ordinary bounded admission; the main
/// run then reserves and retains a separate admission through process start.
pub(crate) async fn check_task_version(
    program: &str,
    cwd: &std::path::Path,
    instructions: Option<&str>,
    task_id: Uuid,
) -> Result<(), String> {
    let config_dir = tempfile::Builder::new()
        .prefix("slashit-opencode-config-")
        .tempdir()
        .map_err(|e| format!("The OpenCode configuration directory could not be created: {e}"))?;
    let instructions_path = match instructions {
        Some(text) => Some(write_instructions(config_dir.path(), text)?),
        None => None,
    };
    let config_path = config_dir
        .path()
        .to_str()
        .ok_or_else(|| "The OpenCode configuration directory path is not UTF-8".to_string())?;
    let env = run_env(cwd, config_path, instructions_path.as_deref())?;
    check_opencode_version(program, cwd, &env, Some(task_id)).await
}

/// What a run needs to start. The prompt is written to the agent's session
/// and never passed as an argument.
pub struct OpenCodeRunConfig {
    pub prompt: String,
    /// Absolute. The session's working directory and the agent's cwd.
    pub working_dir: std::path::PathBuf,
    /// The program to start: [`OPENCODE_PROGRAM`] in production.
    pub program: String,
    /// The program's arguments: `["acp"]` in production.
    pub args: Vec<String>,
    /// The model the run must use, as `provider/model`. Required: a run
    /// without one would use OpenCode's own default, which SlashIt does not
    /// choose and may bill, so this runner refuses it.
    pub model: Option<String>,
    /// Extra directories the session is given, sent only when the agent
    /// advertises `additionalDirectories`. A grant is not a sandbox, and shell
    /// commands reach any path regardless. Production passes none: a Workspace
    /// root reaches the run as copied instructions instead (see `instructions`).
    pub additional_dirs: Vec<std::path::PathBuf>,
    /// Shared Workspace instruction text, copied by SlashIt and never a path.
    /// It is written to the run's own configuration directory and named in
    /// OpenCode's `instructions` key. It grants no access; the policy is
    /// unchanged. `None` for a Task without a custom Workspace root.
    pub instructions: Option<String>,
}

/// A running OpenCode session. Dropping it ends the process and its group.
pub struct OpenCodeRunner {
    connection: Connection,
    /// Keeps the checkout resource active until this runner is dropped.
    _resource_registration: crate::acp::v1::process::ResourceRegistration,
    session: SessionRef,
    events: broadcast::Sender<CodingRunEvent>,
    /// The receiver created with the channel, handed to the first
    /// [`subscribe`](Self::subscribe), so the first events are not missed.
    first_subscriber: std::sync::Mutex<Option<broadcast::Receiver<CodingRunEvent>>>,
    output: Arc<RwLock<String>>,
    /// The prompt turn. Taken once, by the first `wait`.
    turn: Mutex<Option<JoinHandle<Result<(), String>>>>,
    /// The event reader, joined by `wait` so every event of the run is sent
    /// before `wait` returns.
    reader: Mutex<Option<JoinHandle<()>>>,
    /// The run's outcome, set by the first `wait`. Later waits read it.
    outcome: OnceCell<Result<(), String>>,
    termination_confirmed: std::sync::atomic::AtomicBool,
    /// One entry per permission request this run refused, in arrival order.
    refusals: Refusals,
    /// The configuration directory OpenCode was started with, for the tests
    /// that check when it is removed. The process supervisor owns the
    /// directory and removes it only after the process has been reaped.
    #[cfg(test)]
    config_path: std::path::PathBuf,
}

struct PendingOpenCodeAdmission(
    Option<crate::acp::v1::process::TaskResourceAdmission>,
);

impl Drop for PendingOpenCodeAdmission {
    fn drop(&mut self) {
        if let Some(admission) = self.0.take() {
            if let Some(hold) = admission.hold.as_ref() {
                let _ = hold.no_process_created();
            }
        }
    }
}

/// The refused permission requests of one run, shared with its event reader.
type Refusals = Arc<std::sync::Mutex<Vec<String>>>;

/// Selects `model` for the session and checks that OpenCode now reports it as
/// the current model. OpenCode refuses a model it does not know, with an
/// error. A reply that reports another model, or no model, is refused too, so
/// a run never proceeds on a model SlashIt did not choose.
async fn select_model(
    connection: &Connection,
    session: &SessionRef,
    model: &str,
) -> Result<(), String> {
    let result = connection
        .set_session_config_option(session, "model", model)
        .await
        .map_err(|e| format!("OpenCode did not accept the model {model}: {e}"))?;
    match config_option_value(&result, "model") {
        Some(current) if current == model => Ok(()),
        Some(current) => Err(format!(
            "OpenCode reports the model {current}, not the selected model {model}"
        )),
        None => Err(format!(
            "OpenCode did not report a current model after {model} was selected"
        )),
    }
}

/// The steps after the process exists: the protocol, the session and the
/// model. Any error here is answered by `end_failed_start`.
async fn establish(
    connection: &Connection,
    config: &OpenCodeRunConfig,
    model: &str,
) -> Result<(SessionRef, EventStream), String> {
    connection.initialize().await.map_err(|e| e.to_string())?;
    let session = connection
        .new_session_with_dirs(&config.working_dir, &config.additional_dirs)
        .await
        .map_err(|e| e.to_string())?;
    // The model is selected before the prompt is sent, and the run stops
    // here unless OpenCode reports that model as the current one.
    select_model(connection, &session, model).await?;
    let stream = connection
        .take_events()
        .ok_or_else(|| "the OpenCode event stream was already taken".to_string())?;
    Ok((session, stream))
}

/// Ends the process a failed start spawned. `shutdown` is `Ok` only when the
/// child is reaped and its process group is confirmed ended, so the launch is
/// released only on that evidence. A leader that exited with its group unknown
/// stays held. Output closing is not treated as exit.
async fn end_failed_start(connection: &Connection, message: String) -> LaunchError {
    match connection.shutdown(EXIT_GRACE).await {
        Ok(_) => LaunchError::ended_after_spawn(message),
        Err(e) => LaunchError::after_spawn(format!(
            "{message}. The OpenCode process could not be confirmed ended: {e}"
        )),
    }
}

fn settle_failed_launch(
    hold: &crate::resource_recovery::ResourceHoldTicket,
    error: LaunchError,
) -> LaunchError {
    let settlement = match error.termination() {
        crate::agents::runner::LaunchTermination::NoProcess => hold.no_process_created(),
        crate::agents::runner::LaunchTermination::Ended => {
            hold.output_read_failed().and_then(|()| hold.termination_confirmed())
        }
        crate::agents::runner::LaunchTermination::Unresolved => hold.output_abandoned(),
    };
    match settlement {
        Ok(()) => error,
        Err(settlement_error) => {
            let message = format!("{error}; durable recovery settlement failed: {settlement_error}");
            match error.termination() {
            crate::agents::runner::LaunchTermination::NoProcess => LaunchError::before_spawn(message),
            crate::agents::runner::LaunchTermination::Ended => LaunchError::ended_after_spawn(message),
            crate::agents::runner::LaunchTermination::Unresolved => LaunchError::after_spawn(message),
            }
        }
    }
}

#[cfg(test)]
mod spawn_error_tests {
    use super::*;
    use crate::agents::runner::LaunchTermination;

    #[test]
    fn only_a_spawn_that_created_no_child_releases_the_launch() {
        let none = spawn_error(AcpError::NotSpawned("no such file".into()));
        assert_eq!(none.termination(), LaunchTermination::NoProcess);
        assert!(!none.owner_remains());
        // A spawn failure after the child existed keeps the owner held.
        assert!(spawn_error(AcpError::Spawn("pipes were not captured".into())).owner_remains());
    }
}

/// Maps a spawn failure. `NotSpawned` and `InvalidWorkingDirectory` are refused
/// before any child is created. Other spawn failures came after a child was
/// created, so the end is unconfirmed and the registered owner keeps it.
fn spawn_error(error: AcpError) -> LaunchError {
    match error {
        AcpError::NotSpawned(message) | AcpError::InvalidWorkingDirectory(message) => {
            LaunchError::before_spawn(message)
        }
        other => LaunchError::after_spawn(other.to_string()),
    }
}

impl OpenCodeRunner {
    /// Starts the process, initializes the protocol, creates a session and
    /// sends the prompt. `lease`, when present, is held by the process for
    /// its whole life. An error here means no session started, and the
    /// process was ended. The configuration directory is handed to the
    /// process supervisor, which removes it once the process has been reaped,
    /// so no path, including a kill or a failed start, removes it earlier.
    ///
    /// The shared ProcessAuthority is registered by checkout before any
    /// protocol step can fail, so an uncertain start remains recoverable and
    /// blocks another launch on that checkout.
    /// Task-level registration for its shared process
    /// authority. The checkout resource is also retained for callers outside
    /// the Task executor.
    pub async fn start_registered(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        register: impl FnOnce(ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        Self::start_registered_with_task(config, lease, None, register).await
    }

    pub async fn start_registered_for_task(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: Uuid,
        register: impl FnOnce(ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        Self::start_registered_with_task(config, lease, Some(task_id), register).await
    }

    pub async fn start_registered_for_task_with_admission(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: Uuid,
        admission: crate::acp::v1::process::TaskResourceAdmission,
        register: impl FnOnce(ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        Self::start_registered_with_task_and_admission(
            config,
            lease,
            Some(task_id),
            Some(admission),
            true,
            register,
        )
        .await
    }

    async fn start_registered_with_task(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: Option<Uuid>,
        register: impl FnOnce(ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        Self::start_registered_with_task_and_admission(config, lease, task_id, None, false, register).await
    }

    async fn start_registered_with_task_and_admission(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: Option<Uuid>,
        pre_admission: Option<crate::acp::v1::process::TaskResourceAdmission>,
        version_prechecked: bool,
        register: impl FnOnce(ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        let mut pre_admission = PendingOpenCodeAdmission(pre_admission);
        // Checked before anything starts, so a run without a model never
        // spawns OpenCode.
        let model = config.model.clone().ok_or_else(|| {
            LaunchError::before_spawn("This OpenCode run names no model, so it was not started. SlashIt does not run OpenCode's default model.")
        })?;
        // Empty and private to this run, so the user's global OpenCode
        // configuration is not read (see `policy_env`).
        let config_dir = tempfile::Builder::new()
            .prefix("slashit-opencode-config-")
            .tempdir()
            .map_err(|e| LaunchError::before_spawn(format!("The OpenCode configuration directory could not be created: {e}")))?;
        let config_path = config_dir
            .path()
            .to_str()
            .ok_or_else(|| LaunchError::before_spawn("The OpenCode configuration directory path is not UTF-8"))?
            .to_string();
        let instructions = match &config.instructions {
            Some(text) => Some(write_instructions(config_dir.path(), text).map_err(LaunchError::before_spawn)?),
            None => None,
        };
        let spec = SpawnSpec {
            program: config.program.clone(),
            args: config.args.clone(),
            cwd: config.working_dir.clone(),
            env: run_env(&config.working_dir, &config_path, instructions.as_deref()).map_err(LaunchError::before_spawn)?,
            clear_env: true,
            request_timeout: REQUEST_TIMEOUT,
            permission_timeout: PERMISSION_TIMEOUT,
        };
        if !version_prechecked {
            check_opencode_version(&spec.program, &spec.cwd, &spec.env, task_id)
                .await
                .map_err(LaunchError::before_spawn)?;
        }
        let resource = spec.cwd.to_string_lossy().into_owned();
        let task_admission = match (task_id, pre_admission.0.take()) {
            (Some(_), Some(admission)) => admission,
            (None, Some(_)) => return Err(LaunchError::before_spawn(
                "a pre-admitted Task resource requires a Task identity",
            )),
            (Some(task_id), None) => crate::acp::v1::process::reserve_task_resource(
                task_id,
                &resource,
                crate::acp::v1::process::ResourceAccess::Exclusive,
            ).await.map(|admission| crate::acp::v1::process::TaskResourceAdmission {
                admission,
                hold: None,
                execution: None,
            }).map_err(|()| LaunchError::before_spawn(
                "an earlier process on this Task Checkout is not confirmed ended; the run was not started",
            ))?,
            (None, None) => crate::acp::v1::process::reserve_resource(&resource).await
                .map(|admission| crate::acp::v1::process::TaskResourceAdmission {
                    admission,
                    hold: None,
                    execution: None,
                })
                .map_err(|()| LaunchError::before_spawn(
                    "an earlier process on this Task Checkout is not confirmed ended; the run was not started",
                ))?,
        };
        let admission = task_admission.admission;
        let task_hold = task_admission.hold;
        let settlement_ticket = task_hold.clone();
        let task_execution = task_admission.execution;
        let mut resource_registration = None;
        let connection = match Connection::spawn_registered(
            &spec,
            lease,
            Box::new(config_dir),
            |authority| {
                resource_registration = Some(
                    if let Some(task_id) = task_id {
                        match (task_hold, task_execution) {
                            (Some(hold), Some(execution)) => crate::acp::v1::process::register_retained_task_with_hold_on(
                                task_id,
                                &resource,
                                authority.clone(),
                                crate::acp::v1::process::ResourceAccess::Exclusive,
                                hold,
                                execution,
                            ),
                            _ => crate::acp::v1::process::register_retained_task_on(
                                task_id,
                                &resource,
                                authority.clone(),
                                crate::acp::v1::process::ResourceAccess::Exclusive,
                            ),
                        }
                    } else {
                        crate::acp::v1::process::register_retained_on(&resource, authority.clone())
                    },
                );
                register(authority);
            },
        ) {
            Ok(connection) => connection,
            Err(error) => {
                let error = spawn_error(error);
                return Err(match settlement_ticket.as_ref() {
                    Some(hold) => settle_failed_launch(hold, error),
                    None => error,
                });
            }
        };
        drop(admission);
        let (session, stream) = match establish(&connection, &config, &model).await {
            Ok(established) => established,
            Err(message) => {
                let error = end_failed_start(&connection, message).await;
                return Err(match settlement_ticket.as_ref() {
                    Some(hold) => settle_failed_launch(hold, error),
                    None => error,
                });
            }
        };

        let (events, first) = broadcast::channel(512);
        let output = Arc::new(RwLock::new(String::new()));
        let refusals: Refusals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reader = tokio::spawn(forward_events(
            stream,
            connection.clone(),
            events.clone(),
            output.clone(),
            refusals.clone(),
        ));
        let _ = events.send(CodingRunEvent::SystemInit {
            session_id: session.id().to_string(),
            model: Some(model),
            message: None,
        });

        let turn = tokio::spawn(run_turn(connection.clone(), session.clone(), config.prompt));

        Ok(Self {
            connection,
            _resource_registration: resource_registration
                .expect("a successful OpenCode start registered its process authority"),
            session,
            events,
            first_subscriber: std::sync::Mutex::new(Some(first)),
            output,
            turn: Mutex::new(Some(turn)),
            reader: Mutex::new(Some(reader)),
            outcome: OnceCell::new(),
            termination_confirmed: std::sync::atomic::AtomicBool::new(false),
            refusals,
            #[cfg(test)]
            config_path: std::path::PathBuf::from(config_path),
        })
    }

    /// The permission requests this run refused, one entry each, in arrival
    /// order. A refusal does not end the run: OpenCode may still finish the
    /// Task another way, so the caller decides what the refusals mean.
    pub fn refused_permissions(&self) -> Vec<String> {
        self.refusals.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Subscribe to the run's events. See [`CodingRunEvent`].
    pub fn subscribe(&self) -> broadcast::Receiver<CodingRunEvent> {
        let mut first = self.first_subscriber.lock().unwrap_or_else(|p| p.into_inner());
        first.take().unwrap_or_else(|| self.events.subscribe())
    }

    /// Waits for the turn to end, then ends the process and joins the event
    /// reader. `Ok(true)` is a turn that ended with `end_turn`. Any other end
    /// is an `Err` that says why, and so is a run that was cancelled.
    pub async fn wait(&self) -> Result<bool, String> {
        let outcome = self
            .outcome
            .get_or_init(|| async {
                let turn = self.turn.lock().await.take();
                let result = match turn {
                    Some(handle) => handle
                        .await
                        .unwrap_or_else(|e| Err(format!("the OpenCode turn task failed: {e}"))),
                    None => Err("the OpenCode turn was already taken".to_string()),
                };
                // The turn is over, so OpenCode has nothing more to say. Its
                // input closes, and it is given a grace period to exit.
                // A process that is not confirmed ended fails the run, even when
                // its turn finished: its tools may still be running.
                let ended = self.connection.shutdown(EXIT_GRACE).await;
                self.termination_confirmed
                    .store(ended.is_ok(), std::sync::atomic::Ordering::SeqCst);
                let result = match (result, ended) {
                    (result, Ok(_)) => result,
                    (Ok(()), Err(e)) => {
                        Err(format!("the OpenCode process could not be confirmed ended: {e}"))
                    }
                    (Err(turn), Err(e)) => Err(format!(
                        "{turn}; the OpenCode process could not be confirmed ended: {e}"
                    )),
                };
                if let Some(reader) = self.reader.lock().await.take() {
                    let _ = reader.await;
                }
                // The terminal event follows the reader, so its text holds every
                // update of the turn, and no update follows it.
                match &result {
                    Ok(()) => {
                        let text = self.output.read().await.clone();
                        let _ = self.events.send(CodingRunEvent::Result {
                            session_id: self.session.id().to_string(),
                            text,
                            is_error: false,
                        });
                    }
                    Err(message) => {
                        let _ = self.events.send(CodingRunEvent::Error { message: message.clone() });
                    }
                }
                result
            })
            .await;
        outcome.clone().map(|()| true)
    }

    /// The text OpenCode has produced so far.
    pub async fn get_output(&self) -> String {
        self.output.read().await.clone()
    }

    /// The final text of the run. OpenCode's final answer is the text it
    /// streamed, so this is the output.
    pub async fn final_result_text(&self) -> Result<String, String> {
        Ok(self.get_output().await)
    }

    /// Cancels the turn and ends the process. A run that was cancelled ends
    /// with an `Err` from `wait`, and its process group is ended if it does
    /// not exit within the grace period.
    pub async fn kill(&self) -> Result<(), String> {
        let _ = self.connection.cancel(&self.session).await;
        self.connection
            .shutdown(KILL_GRACE)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn termination_confirmed(&self) -> bool {
        self.termination_confirmed
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for OpenCodeRunner {
    /// A run dropped while live ends its process group. The event reader holds
    /// a clone of the connection, so the connection's own drop would never run
    /// first. A run whose `wait` has finished has nothing left to kill.
    fn drop(&mut self) {
        if self.outcome.get().is_none() {
            self._resource_registration.request_end_once();
        }
    }
}

/// Runs the single prompt turn and reports how it ended. The terminal event is
/// sent by `wait`, once the event reader has delivered the turn's updates.
async fn run_turn(connection: Connection, session: SessionRef, prompt: String) -> Result<(), String> {
    match connection.prompt(&session, &prompt, TURN_TIMEOUT).await {
        Ok(turn) if turn.stop_reason == StopReason::EndTurn => Ok(()),
        Ok(turn) => Err(format!(
            "OpenCode ended the turn without finishing it (stop reason: {})",
            stop_reason_name(turn.stop_reason)
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Maps ACP events to [`CodingRunEvent`]s and answers permission requests.
/// Ends when the connection closes.
async fn forward_events(
    mut stream: EventStream,
    connection: Connection,
    events: broadcast::Sender<CodingRunEvent>,
    output: Arc<RwLock<String>>,
    refusals: Refusals,
) {
    while let Some(event) = stream.recv().await {
        match event {
            AgentEvent::Update { update, .. } => match update {
                SessionUpdate::AgentMessageChunk { text: Some(text) } => {
                    output.write().await.push_str(&text);
                    let _ = events.send(CodingRunEvent::TextDelta { text });
                }
                SessionUpdate::ToolCall {
                    tool_call_id,
                    title,
                    kind,
                    raw_input,
                    ..
                } => {
                    let tool = title.or(kind).unwrap_or(tool_call_id);
                    let _ = events.send(CodingRunEvent::ToolUse {
                        tool,
                        input: raw_input,
                    });
                }
                _ => {}
            },
            AgentEvent::PermissionRequested {
                id,
                tool_call_id,
                options,
                ..
            } => {
                refusals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(format!("tool call {tool_call_id}"));
                let _ = events.send(CodingRunEvent::Error {
                    message: format!(
                        "OpenCode asked permission for {tool_call_id}, and SlashIt refused it. \
                         Permission requests are not approved unattended."
                    ),
                });
                let decision = reject_decision(&options);
                let _ = connection.answer_permission(id, decision);
            }
            AgentEvent::Closed { .. } => break,
            _ => {}
        }
    }
}

/// The refusal for a permission request: the first reject option the agent
/// offered, or a cancellation when it offered none.
fn reject_decision(options: &[PermissionOption]) -> PermissionDecision {
    options
        .iter()
        .find(|option| option.kind == PermissionKind::RejectOnce)
        .or_else(|| options.iter().find(|option| !option.kind.is_allow()))
        .map(|option| PermissionDecision::Reject {
            option_id: option.option_id.clone(),
        })
        .unwrap_or(PermissionDecision::Cancel)
}

fn stop_reason_name(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxTurnRequests => "max_turn_requests",
        StopReason::Refusal => "refusal",
        StopReason::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(id: &str, kind: PermissionKind) -> PermissionOption {
        PermissionOption {
            option_id: id.to_string(),
            name: id.to_string(),
            kind,
        }
    }

    #[test]
    fn the_spawn_env_pins_the_policy_and_drops_the_users_opencode_variables() {
        use std::ffi::OsString;
        let parent = [
            ("HOME", "/home/worker"),
            ("PATH", "/usr/bin"),
            ("OPENCODE_CONFIG_CONTENT", r#"{"permission":{"*":"allow"}}"#),
            ("OPENCODE_CONFIG_DIR", "/home/worker/.config/opencode"),
            ("OPENCODE_DISABLE_PROJECT_CONFIG", "0"),
            ("OPENCODE_CONFIG", "/tmp/elsewhere.json"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let env: std::collections::HashMap<String, String> =
            opencode_spawn_env(parent, "/run/slashit-config", None).into_iter().collect();

        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/worker"));
        assert_eq!(env.get("OPENCODE_DISABLE_PROJECT_CONFIG").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("OPENCODE_CONFIG_DIR").map(String::as_str),
            Some("/run/slashit-config"),
            "the user's global configuration directory is replaced by the run's own"
        );
        assert!(!env.contains_key("OPENCODE_CONFIG"), "the user's config file is not passed");
        assert_eq!(env["OPENCODE_CONFIG_CONTENT"], OPENCODE_POLICY_CONTENT);
    }

    /// A run with Workspace instructions names its file in OpenCode's
    /// `instructions` key, and the permission rules stay exactly the constant's.
    #[test]
    fn the_instructions_are_named_by_path_and_the_policy_is_unchanged() {
        let path = "/run/slashit-config/slashit-workspace-instructions.md";
        let content = policy_config_content(Some(path));
        let value: serde_json::Value = serde_json::from_str(&content).expect("valid JSON");

        assert_eq!(value["instructions"], serde_json::json!([path]));
        let base: serde_json::Value =
            serde_json::from_str(OPENCODE_POLICY_CONTENT).expect("policy is JSON");
        assert_eq!(value["permissions"], base["permissions"]);
        assert_eq!(policy_config_content(None), OPENCODE_POLICY_CONTENT);
    }

    /// The copied text is written into the run's own directory, unchanged.
    #[test]
    fn write_instructions_puts_the_exact_text_in_the_runs_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = "### CLAUDE.md\n\nShared rule: \u{00e9}.";
        let path = write_instructions(dir.path(), text).expect("written");

        assert_eq!(std::path::Path::new(&path).parent(), Some(dir.path()));
        assert_eq!(std::fs::read_to_string(&path).expect("read back"), text);
    }

    /// The policy, as OpenCode reads it: deny everything, then allow exactly the
    /// listed actions (last match wins), and deny the external directory boundary.
    #[test]
    fn the_policy_denies_by_default_and_allows_only_checkout_reads_edits_and_shell() {
        let rules = |policy: &str| -> Vec<(String, String)> {
            let value: serde_json::Value = serde_json::from_str(policy).expect("the policy is JSON");
            value["permissions"]
                .as_array()
                .expect("a permissions array")
                .iter()
                .map(|rule| {
                    assert_eq!(rule["resource"], "*", "every rule matches all resources");
                    (rule["action"].as_str().unwrap().to_string(), rule["effect"].as_str().unwrap().to_string())
                })
                .collect()
        };
        let pair = |action: &str, effect: &str| (action.to_string(), effect.to_string());
        assert_eq!(
            rules(OPENCODE_POLICY_CONTENT),
            vec![
                pair("*", "deny"),
                pair("read", "allow"),
                pair("glob", "allow"),
                pair("grep", "allow"),
                pair("edit", "allow"),
                pair("shell", "allow"),
                pair("external_directory", "deny"),
            ]
        );
    }

    #[test]
    fn a_permission_request_is_refused_and_never_allowed() {
        let offered = [
            option("allow", PermissionKind::AllowOnce),
            option("always", PermissionKind::AllowAlways),
            option("no", PermissionKind::RejectOnce),
        ];
        assert_eq!(
            reject_decision(&offered),
            PermissionDecision::Reject {
                option_id: "no".into()
            }
        );
    }

    #[test]
    fn a_request_with_only_allow_options_is_cancelled() {
        let offered = [option("allow", PermissionKind::AllowOnce)];
        assert_eq!(reject_decision(&offered), PermissionDecision::Cancel);
    }

    #[test]
    fn a_request_without_options_is_cancelled() {
        assert_eq!(reject_decision(&[]), PermissionDecision::Cancel);
    }

    /// A run against the fake ACP agent, in the given scenario. No model runs.
    fn fixture(scenario: &str) -> OpenCodeRunConfig {
        let exe = std::env::current_exe().expect("test executable path");
        let debug_dir = exe
            .parent()
            .and_then(std::path::Path::parent)
            .expect("target/debug directory");
        OpenCodeRunConfig {
            prompt: "make the change".into(),
            // Each run has its own checkout. The version probe is keyed by it, and
            // runs in parallel on one shared directory would refuse each other.
            // shortcut: this empty directory is left behind for the test process, upgrade by returning it to the test so it is removed on drop.
            working_dir: tempfile::tempdir().expect("checkout directory").keep(),
            additional_dirs: Vec::new(),
            instructions: None,
            program: debug_dir
                .join("acp_fixture_agent")
                .to_string_lossy()
                .into_owned(),
            args: vec![scenario.to_string()],
            model: Some(FIXTURE_MODEL.into()),
        }
    }

    /// The local model the fixture runs select. A `provider/model` id that a
    /// test host can name, and that no paid provider serves.
    const FIXTURE_MODEL: &str = "ollama/llama3.2:3b";

    /// Everything the run sent before it finished. `wait` joins the reader, so
    /// nothing more arrives after it returns.
    fn sent(events: &mut broadcast::Receiver<CodingRunEvent>) -> Vec<CodingRunEvent> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }

    #[tokio::test]
    async fn a_run_streams_its_text_and_tool_activity_and_ends_with_end_turn() {
        let run = OpenCodeRunner::start_registered(fixture("ok"), None, |_| {}).await.expect("start");
        let mut events = run.subscribe();
        assert_eq!(run.wait().await, Ok(true));
        let seen = sent(&mut events);
        assert!(seen.iter().any(|e| matches!(e, CodingRunEvent::SystemInit { .. })));
        assert!(seen
            .iter()
            .any(|e| matches!(e, CodingRunEvent::TextDelta { text } if text == "hello")));
        assert!(seen.iter().any(|e| matches!(
            e,
            CodingRunEvent::ToolUse { tool, .. } if tool == "read file"
        )));
        assert!(seen
            .iter()
            .any(|e| matches!(e, CodingRunEvent::Result { is_error: false, .. })));
        // Thoughts are not the answer, so they are not in the output.
        assert_eq!(run.get_output().await, "hello");
        assert_eq!(run.final_result_text().await.as_deref(), Ok("hello"));
        assert!(run.refused_permissions().is_empty());
    }

    /// The agent process receives the instruction file named by its config,
    /// with the copied text, while the run is live. No directory is granted,
    /// and the external-directory deny is in the policy it is started with.
    #[tokio::test]
    async fn a_workspace_run_receives_its_instructions_as_a_file_and_no_extra_directory() {
        let mut config = fixture("config-echo");
        config.instructions = Some("### CLAUDE.md\n\nShared rule.".to_string());
        assert!(config.additional_dirs.is_empty());
        let run = OpenCodeRunner::start_registered(config, None, |_| {}).await.expect("start");
        assert_eq!(run.wait().await, Ok(true));
        let output = run.get_output().await;

        assert!(output.contains("slashit-workspace-instructions.md"), "{output}");
        assert!(output.contains("instructions-text=### CLAUDE.md\n\nShared rule."), "{output}");
        assert!(output.contains(r#""action":"external_directory","resource":"*","effect":"deny""#), "{output}");
        assert!(!output.contains("instructions-missing"), "{output}");
    }

    /// A run without Workspace instructions is configured exactly as before:
    /// the policy only, and no instruction file.
    #[tokio::test]
    async fn a_run_without_workspace_instructions_is_configured_as_before() {
        let run = OpenCodeRunner::start_registered(fixture("config-echo"), None, |_| {}).await.expect("start");
        assert_eq!(run.wait().await, Ok(true));
        let output = run.get_output().await;

        assert!(output.contains("instructions-none"), "{output}");
        assert!(!output.contains("slashit-workspace-instructions.md"), "{output}");
        assert!(output.contains(OPENCODE_POLICY_CONTENT), "the policy is the same as before: {output}");
    }

    #[tokio::test]
    async fn the_selected_model_is_set_before_the_prompt_and_reported_at_start() {
        let run = OpenCodeRunner::start_registered(fixture("model-echo"), None, |_| {})
            .await
            .expect("start");
        let mut events = run.subscribe();
        assert_eq!(run.wait().await, Ok(true));
        let seen = sent(&mut events);
        assert!(seen.iter().any(|e| matches!(
            e,
            CodingRunEvent::SystemInit { model: Some(m), .. } if m == FIXTURE_MODEL
        )));
        // The fixture records the selection and echoes it from the prompt turn,
        // so the prompt was answered after the selection.
        assert_eq!(run.get_output().await, format!("model={FIXTURE_MODEL}"));
    }

    #[tokio::test]
    async fn a_model_the_agent_refuses_fails_the_start_and_no_prompt_is_sent() {
        let error = match OpenCodeRunner::start_registered(fixture("model-refuse"), None, |_| {}).await {
            Err(error) => error,
            Ok(_) => panic!("a refused model must not start a run"),
        };
        assert!(error.to_string().contains("did not accept the model"), "{error}");
    }

    #[tokio::test]
    async fn a_model_the_agent_does_not_report_as_current_fails_the_start() {
        let error = match OpenCodeRunner::start_registered(fixture("model-mismatch"), None, |_| {}).await {
            Err(error) => error,
            Ok(_) => panic!("a model the agent did not report must not start a run"),
        };
        assert!(error.to_string().contains("reports the model"), "{error}");
    }

    #[tokio::test]
    async fn a_run_without_a_model_is_refused_before_any_process_starts() {
        let mut config = fixture("ok");
        config.model = None;
        // A program that does not exist: a spawn attempt would fail with a
        // different message, so this message proves nothing was spawned.
        config.program = "/nonexistent/slashit-opencode-probe".into();
        let error = match OpenCodeRunner::start_registered(config, None, |_| {}).await {
            Err(error) => error,
            Ok(_) => panic!("a run with no model must not start"),
        };
        assert!(error.to_string().contains("names no model"), "{error}");
    }

    #[tokio::test]
    async fn a_permission_request_is_refused_and_the_run_does_not_approve_it() {
        let run = OpenCodeRunner::start_registered(fixture("permission"), None, |_| {})
            .await
            .expect("start");
        let mut events = run.subscribe();
        assert_eq!(run.wait().await, Ok(true));
        let seen = sent(&mut events);
        // The fake agent echoes the outcome it received.
        let output = run.get_output().await;
        assert!(output.contains("perm-outcome=selected:reject-once"), "{output}");
        assert!(!output.contains("allow-once"), "{output}");
        assert!(seen.iter().any(|e| matches!(
            e,
            CodingRunEvent::Error { message } if message.contains("refused")
        )));
        assert_eq!(run.refused_permissions(), vec!["tool call tc-1".to_string()]);
    }

    #[tokio::test]
    async fn a_refusal_is_recorded_even_when_the_turn_ends_normally() {
        // The turn ends with end_turn after the refusal, so `wait` is Ok. The
        // refusal is still on the run, for the executor to judge.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = fixture("permission-then-edit");
        config.working_dir = dir.path().to_path_buf();
        let run = OpenCodeRunner::start_registered(config, None, |_| {}).await.expect("start");
        assert_eq!(run.wait().await, Ok(true));
        assert_eq!(run.refused_permissions(), vec!["tool call tc-1".to_string()]);
        assert!(dir.path().join("permitted-change.txt").exists());
    }

    #[tokio::test]
    async fn a_frame_that_arrives_after_the_input_closes_does_not_hang_wait() {
        // The turn ends normally, `wait` closes the agent's input, and the
        // agent sends one more frame before it exits. `wait` must still return.
        let run = OpenCodeRunner::start_registered(fixture("notify-after-eof"), None, |_| {})
            .await
            .expect("start");
        let outcome = tokio::time::timeout(Duration::from_secs(30), run.wait())
            .await
            .expect("wait must return once the agent has exited");
        assert_eq!(outcome, Ok(true));
    }

    #[tokio::test]
    async fn a_bad_protocol_version_is_a_startup_failure() {
        let error = OpenCodeRunner::start_registered(fixture("bad-version"), None, |_| {})
            .await
            .err()
            .expect("start must fail");
        assert!(error.to_string().contains("protocol version"), "{error}");
    }

    /// A start that fails after its child exists registers the child's owner
    /// before it fails, and the end it reports is confirmed.
    #[tokio::test]
    async fn a_failed_start_after_the_spawn_hands_its_owner_to_the_registration() {
        let registered = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = registered.clone();
        let error = OpenCodeRunner::start_registered(fixture("bad-version"), None, move |authority| {
            sink.lock().unwrap().push(authority);
        })
        .await
        .err()
        .expect("start must fail");
        assert!(!error.owner_remains(), "the failed start confirmed its process ended: {error}");
        let owners = registered.lock().unwrap();
        assert_eq!(owners.len(), 1, "registered exactly once, with the child");
        let report = owners[0].exit_receiver().borrow().clone();
        assert!(
            matches!(
                report,
                Some(Ok(crate::process_tree::Exit { group: crate::process_tree::TreeEnd::Confirmed, .. }))
            ),
            "{report:?}"
        );
    }

    #[test]
    fn the_version_report_names_its_major_version() {
        assert_eq!(major_version("opencode v2.2.6\n"), Some(2));
        assert_eq!(major_version("1.18.33"), Some(1));
        assert_eq!(major_version("opencode"), None);
        assert_eq!(major_version(""), None);
    }

    /// A stand-in `opencode` whose `--version` prints `report`. Every other
    /// command runs the fixture agent.
    #[cfg(unix)]
    fn versioned_program(report: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("opencode");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '{report}'; exit 0; fi\nexec '{}' \"$@\"\n",
            fixture("ok").program
        );
        // Written through the shared helper: a script written in-process races
        // with other tests' forks and fails with ETXTBSY.
        crate::test_helpers::write_executable(&path, &script);
        (dir, path.to_string_lossy().into_owned())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_v1_opencode_is_refused_before_any_session_starts() {
        let (_dir, program) = versioned_program("opencode v1.18.33");
        let mut config = fixture("ok");
        config.program = program;
        let error = match OpenCodeRunner::start_registered(config, None, |_| {}).await {
            Err(error) => error,
            Ok(_) => panic!("a V1 OpenCode must not start"),
        };
        assert!(error.to_string().contains("version 1"), "{error}");
        assert!(error.to_string().contains("requires OpenCode V2"), "{error}");
    }

    /// A probe whose checkout still holds an unconfirmed tree must refuse the
    /// launch. The stand-in reports V2, so only the refusal can make this an
    /// error: a probe that ran would read the report as a pass.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_version_probe_is_not_read_as_success() {
        let (_dir, program) = versioned_program("opencode v2.2.6");
        let cwd = tempfile::tempdir().expect("checkout directory");
        let key = cwd.path().to_string_lossy().into_owned();
        crate::acp::v1::process::retain_for_test(&key, crate::process_tree::fake_authority(|_| false).0);
        // Negative control: the `BoundedError::NotStarted` arm returns `Ok(())`.
        let result = check_opencode_version(&program, cwd.path(), &[], None).await;
        assert!(result.is_err(), "a refused probe must refuse the start: {result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_v2_or_unreadable_version_starts_the_run() {
        for report in ["opencode v2.2.6", "garbage with no version"] {
            let (_dir, program) = versioned_program(report);
            let mut config = fixture("ok");
            config.program = program;
            let run = OpenCodeRunner::start_registered(config, None, |_| {}).await.expect(report);
            assert_eq!(run.wait().await, Ok(true), "{report}");
        }
    }

    #[tokio::test]
    async fn a_missing_executable_is_not_reported_as_a_version_problem() {
        let mut config = fixture("ok");
        config.program = "/nonexistent/slashit-opencode-probe".into();
        let error = match OpenCodeRunner::start_registered(config, None, |_| {}).await {
            Err(error) => error,
            Ok(_) => panic!("a missing executable must not start"),
        };
        assert!(!error.to_string().contains("OpenCode V2"), "{error}");
    }

    #[tokio::test]
    async fn a_process_that_exits_before_initialize_is_a_startup_failure() {
        let mut config = fixture("ok");
        config.program = "/bin/sh".into();
        config.args = vec!["-c".into(), "exit 0".into()];
        assert!(OpenCodeRunner::start_registered(config, None, |_| {}).await.is_err());
    }

    #[tokio::test]
    async fn a_process_that_exits_during_the_turn_fails_the_run() {
        let run = OpenCodeRunner::start_registered(fixture("exit-on-prompt"), None, |_| {})
            .await
            .expect("start");
        assert!(run.wait().await.is_err());
    }

    #[tokio::test]
    async fn kill_ends_a_run_that_is_waiting_on_the_agent() {
        let run = OpenCodeRunner::start_registered(fixture("permission"), None, |_| {})
            .await
            .expect("start");
        // Whether the cancel lands before or after the turn ends, the run
        // must finish, and its process must be reaped.
        tokio::time::timeout(Duration::from_secs(30), async {
            let _ = run.kill().await;
            let _ = run.wait().await;
        })
        .await
        .expect("kill and wait must complete");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_a_live_run_ends_its_agent() {
        // `ignore-eof` keeps running after its input closes, so only a kill
        // can end it. Dropping the run must send that kill.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lease");
        let lease = crate::agents::provider_lease::acquire(&path)
            .expect("acquire")
            .expect("unix lease");
        let run = OpenCodeRunner::start_registered(fixture("ignore-eof"), Some(lease), |_| {})
            .await
            .expect("start");
        drop(run);
        let released = tokio::time::timeout(Duration::from_secs(10), async {
            while crate::agents::provider_lease::prove_absent(&path).is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(released.is_ok(), "the dropped run's agent is still alive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_lease_is_released_once_the_run_has_ended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lease");
        let lease = crate::agents::provider_lease::acquire(&path)
            .expect("acquire")
            .expect("unix lease");
        let run = OpenCodeRunner::start_registered(fixture("ok"), Some(lease), |_| {})
            .await
            .expect("start");
        assert_eq!(run.wait().await, Ok(true));
        crate::agents::provider_lease::prove_absent(&path)
            .expect("the provider has ended and nothing holds the lease");
    }

    /// Polls until `done` holds. The wait is bounded so that a missing event
    /// fails the test; it never decides an outcome by itself.
    #[cfg(unix)]
    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    #[cfg(unix)]
    fn lease_at(path: &std::path::Path) -> crate::agents::provider_lease::ProviderLease {
        crate::agents::provider_lease::acquire(path)
            .expect("acquire")
            .expect("unix lease")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_live_run_keeps_its_configuration_until_its_agent_has_ended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let run = OpenCodeRunner::start_registered(fixture("ignore-eof"), Some(lease_at(&lease_path)), |_| {})
            .await
            .expect("start");
        let config = run.config_path.clone();
        drop(run);
        // This test runs on a single-threaded runtime and has not yielded since
        // the kill was requested, so the agent is still running and its
        // configuration is in place.
        assert!(crate::agents::provider_lease::prove_absent(&lease_path).is_err());
        assert!(config.is_dir(), "the configuration was removed while the agent ran");
        eventually("the dropped run's agent did not end", || {
            crate::agents::provider_lease::prove_absent(&lease_path).is_ok()
        })
        .await;
        eventually("the configuration was not removed after its agent ended", || {
            !config.exists()
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_finished_run_removes_its_configuration_once_its_agent_has_ended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let run = OpenCodeRunner::start_registered(fixture("ok"), Some(lease_at(&lease_path)), |_| {})
            .await
            .expect("start");
        let config = run.config_path.clone();
        assert_eq!(run.wait().await, Ok(true));
        crate::agents::provider_lease::prove_absent(&lease_path)
            .expect("the agent has ended once its run has");
        eventually("the finished run's configuration was not removed", || !config.exists()).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_run_removes_its_configuration_once_its_agent_has_been_reaped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let run = OpenCodeRunner::start_registered(fixture("permission"), Some(lease_at(&lease_path)), |_| {})
            .await
            .expect("start");
        let config = run.config_path.clone();
        // `kill` returns once the agent has been reaped.
        let _ = run.kill().await;
        crate::agents::provider_lease::prove_absent(&lease_path)
            .expect("kill returned while the agent was still running");
        eventually("the cancelled run's configuration was not removed", || !config.exists()).await;
        let _ = run.wait().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_start_ends_its_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lease_path = dir.path().join("lease");
        let error = OpenCodeRunner::start_registered(fixture("bad-version"), Some(lease_at(&lease_path)), |_| {})
            .await
            .err()
            .expect("start must fail");
        assert!(error.to_string().contains("protocol version"), "{error}");
        eventually("the failed start's agent was not ended", || {
            crate::agents::provider_lease::prove_absent(&lease_path).is_ok()
        })
        .await;
    }
}
