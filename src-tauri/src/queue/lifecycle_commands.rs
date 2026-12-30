// SPDX-License-Identifier: MPL-2.0
//! Runs one Project lifecycle command in a Task Checkout.
//!
//! The executor calls this after a Worker run succeeded and before it commits
//! the Worker's changes, from inside the run's own future, so that future is
//! the command's owner: Stop and shutdown cancel it and wait for it. The
//! process is launched by the bounded supervisor in `acp::v1::process`, which
//! owns its tree, enforces the timeout, keeps an unconfirmed tree and records
//! the durable hold on the checkout. If SlashIt itself dies, the command's
//! process group is ended by `process_tree::end_with_this_process`. Only [`Verdict::Passed`] lets the run go
//! on; every other answer blocks the commit.
//!
//! The command inherits SlashIt's environment (less the AppImage library
//! entries) and runs as the host account. It is not sandboxed, and it usually
//! runs code the Worker just edited.

use std::path::Path;
use std::time::Duration;

use uuid::Uuid;

use crate::acp::v1::process::{
    is_admission_refusal, run_bounded_exclusive_for_task, BoundedError, BoundedStop, Capture,
};
use crate::domain::project::{LifecycleCommand, LifecyclePoint};
use crate::process_tree::ProcessAuthority;

/// The most stdout one command may produce. A command that passes it is ended
/// and counts as failed. The supervisor bounds stderr itself, keeping its head.
const MAX_STDOUT_BYTES: u64 = 8 * 1024 * 1024;

/// How much of each stream's end is quoted in the run's log and error.
const TAIL_CHARS: usize = 2_000;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The command exited 0 and its output was retained.
    Passed,
    /// Stop or shutdown ended the command, and its tree is confirmed ended.
    Cancelled,
    /// Anything else. `termination_confirmed` is false when a process of the
    /// command may still be running, so the run must go to recovery.
    Blocked { termination_confirmed: bool },
}

#[derive(Debug)]
pub(crate) struct Report {
    pub verdict: Verdict,
    /// One paragraph naming the command, its outcome and the retained output
    /// file.
    pub summary: String,
    /// The end of each stream, one per line, each line led by a newline.
    pub output: String,
}

pub(crate) struct Invocation<'a> {
    pub point: LifecyclePoint,
    pub command: &'a LifecycleCommand,
    pub task_id: Uuid,
    pub run: u32,
    pub checkout: &'a str,
    /// Where this Task's output files go, from `AppPaths::lifecycle_logs_dir`.
    pub log_dir: &'a Path,
}

pub(crate) async fn run(
    invocation: Invocation<'_>,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
    register: impl FnOnce(ProcessAuthority),
) -> Report {
    let Invocation { point, command, task_id, run, checkout, log_dir } = invocation;
    let mut process = crate::host_process::tokio_command(&command.program);
    process.args(&command.args).current_dir(checkout);
    let stop = async move {
        // A closed channel means nothing tracks the run any more: stop too.
        let _ = cancelled.wait_for(|stop| *stop).await;
        BoundedStop::Cancelled
    };
    #[cfg(unix)]
    let guarded = crate::process_tree::end_with_this_process(&mut process);
    #[cfg(not(unix))]
    let guarded = Ok::<(), std::io::Error>(());
    let capture = Capture::default();
    // Never started unguarded: it could then outlive SlashIt.
    let finished = match guarded {
        // The lifeline is held until the command is over, and then ends
        // whatever its group still holds, even after a failed exec.
        Ok(_lifeline) => {
            run_bounded_exclusive_for_task(
                checkout,
                task_id,
                &mut process,
                Duration::from_secs(command.timeout_secs.into()),
                MAX_STDOUT_BYTES,
                capture.clone(),
                stop,
                register,
            )
            .await
        }
        Err(error) => Err(BoundedError::NotStarted(error)),
    };

    let blocked = |termination_confirmed| Verdict::Blocked { termination_confirmed };
    let (mut verdict, outcome) = match finished {
        Ok(done) if done.status.success() => (Verdict::Passed, "passed".to_string()),
        Ok(done) => (blocked(true), format!("failed ({})", done.status)),
        Err(BoundedError::Cancelled) => (Verdict::Cancelled, "was cancelled".to_string()),
        Err(BoundedError::NotStarted(error)) => (
            blocked(!is_admission_refusal(&error)),
            format!("could not be started: {error}"),
        ),
        Err(BoundedError::TimedOutWithOutput { output_open: false, .. }) => {
            (blocked(true), format!("timed out after {}s and was ended", command.timeout_secs))
        }
        Err(BoundedError::TimedOutWithOutput { output_open: true, .. }) => (
            blocked(false),
            format!("timed out after {}s, and a process it started outlived it", command.timeout_secs),
        ),
        Err(BoundedError::OutputTooLarge(limit)) => {
            (blocked(true), format!("was ended for writing more than {limit} bytes of output"))
        }
        Err(BoundedError::Ended(reason))
        | Err(BoundedError::Read(reason))
        | Err(BoundedError::ExitStatusUnavailable { reason, .. }) => {
            (blocked(true), format!("has an unknown outcome: {reason}"))
        }
        // A descendant outside the tree still holds a pipe, so it is alive.
        Err(BoundedError::OutputDrainTimedOut { .. }) => (
            blocked(false),
            "has an unknown outcome: a process it started outlived it".to_string(),
        ),
        Err(BoundedError::Unconfirmed(reason))
        | Err(BoundedError::UnconfirmedWithOutput { reason, .. }) => {
            (blocked(false), format!("could not be confirmed ended: {reason}"))
        }
        Err(BoundedError::RecoveryRequired { hold_id, reason }) => (
            blocked(false),
            format!("needs resource recovery (hold {hold_id}): {reason}"),
        ),
    };
    let (stdout, stderr) = capture.snapshot();

    let mut summary = format!(
        "The {} command `{}` {outcome}.",
        point.label(),
        redacted_argv(command)
    );
    let path = log_dir.join(format!("run-{run}-{}.log", point.label()));
    match retain(&path, &summary, &stdout, &stderr) {
        Ok(()) => summary.push_str(&format!(" Output: {}", path.display())),
        Err(error) => {
            summary.push_str(&format!(" Its output could not be retained: {error}."));
            if verdict == Verdict::Passed {
                verdict = blocked(true);
            }
        }
    }
    let mut output = String::new();
    for (name, bytes) in [("stdout", &stdout), ("stderr", &stderr)] {
        let text = tail(bytes);
        if !text.is_empty() {
            output.push_str(&format!("\n{name}: {text}"));
        }
    }
    Report { verdict, summary, output }
}

fn retain(path: &Path, outcome: &str, stdout: &[u8], stderr: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("the log path has no directory")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut contents = format!("{outcome}\n\n--- stdout ---\n").into_bytes();
    contents.extend_from_slice(stdout);
    contents.extend_from_slice(b"\n--- stderr ---\n");
    contents.extend_from_slice(stderr);
    slashit_durable_fs::write_atomic(path, &contents, slashit_durable_fs::Permissions::OwnerOnly)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// The command line with known secret forms masked.
fn redacted_argv(command: &LifecycleCommand) -> String {
    slashit_activity::redact_args(std::iter::once(&command.program).chain(&command.args).map(String::as_str))
}

fn tail(bytes: &[u8]) -> String {
    // Redacted whole: a cut could remove the prefix a secret is known by.
    let text = slashit_activity::redact(&String::from_utf8_lossy(bytes));
    let skip = text.chars().count().saturating_sub(TAIL_CHARS);
    text.chars().skip(skip).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Fx {
        dir: tempfile::TempDir,
        task_id: Uuid,
    }

    impl Fx {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap(), task_id: Uuid::new_v4() }
        }

        async fn run(&self, script: &str, timeout_secs: u32, cancelled: tokio::sync::watch::Receiver<bool>) -> Report {
            let command = LifecycleCommand {
                program: "sh".into(),
                args: vec!["-c".into(), script.into()],
                timeout_secs,
            };
            run(
                Invocation {
                    point: LifecyclePoint::PreCommit,
                    command: &command,
                    task_id: self.task_id,
                    run: 1,
                    checkout: self.dir.path().to_str().unwrap(),
                    log_dir: &self.dir.path().join("logs"),
                },
                cancelled,
                |_| {},
            )
            .await
        }

        fn retained(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("logs").join("run-1-pre-commit.log")).unwrap()
        }
    }

    fn running() -> (tokio::sync::watch::Sender<bool>, tokio::sync::watch::Receiver<bool>) {
        tokio::sync::watch::channel(false)
    }

    #[tokio::test]
    async fn a_passing_command_runs_in_the_checkout_and_keeps_both_streams() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let report = fx.run("touch here; echo out-line; echo err-line >&2", 30, cancelled).await;
        assert_eq!(report.verdict, Verdict::Passed, "{}", report.summary);
        assert!(fx.dir.path().join("here").exists(), "ran in the checkout");
        let retained = fx.retained();
        assert!(retained.contains("out-line") && retained.contains("err-line"), "{retained}");
    }

    #[tokio::test]
    async fn a_nonzero_exit_blocks_and_keeps_its_output() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let report = fx.run("echo broken >&2; exit 3", 30, cancelled).await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true });
        assert!(report.summary.contains("exit status: 3"), "{}", report.summary);
        assert!(fx.retained().contains("broken"));
    }

    #[tokio::test]
    async fn a_timeout_blocks_and_ends_the_whole_tree() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let child = fx.dir.path().join("child");
        let (report, pid) = tokio::join!(
            fx.run("echo started; sleep 30 & echo $! > child; wait", 5, cancelled),
            async {
                let pid = written_pid(&child).await;
                assert!(alive(pid), "control: the background child runs until the timeout");
                pid
            }
        );
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true }, "{}", report.summary);
        assert!(report.summary.contains("timed out"), "{}", report.summary);
        assert!(fx.retained().contains("started"));
        assert!(ends(pid).await, "the background child outlived the timeout");
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn a_timeout_with_an_escaped_writer_needs_recovery() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let report = fx.run("setsid sh -c 'echo $$ > escaped; exec sleep 30' & sleep 30", 1, cancelled).await;
        let pid = std::fs::read_to_string(fx.dir.path().join("escaped")).unwrap();
        // Safety: ends only the process this test's own script started.
        unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: false }, "{}", report.summary);
    }

    /// The hold this leaves is asserted with the supervisor, in
    /// `acp::v1::process`.
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn an_over_limit_command_with_an_escaped_writer_needs_recovery() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let script = "setsid sh -c 'echo $$ > escaped; exec sleep 30' & \
            while [ ! -s escaped ]; do sleep 0.01; done; head -c 9000000 /dev/zero";
        let report = fx.run(script, 30, cancelled).await;
        let pid = std::fs::read_to_string(fx.dir.path().join("escaped")).unwrap();
        // Safety: ends only the process this test's own script started.
        unsafe { libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL) };
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: false }, "{}", report.summary);
    }

    #[tokio::test]
    async fn an_over_limit_command_keeps_what_was_read() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let report = fx.run("echo first; head -c 9000000 /dev/zero", 30, cancelled).await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true }, "{}", report.summary);
        assert!(report.summary.contains("more than"), "{}", report.summary);
        assert!(fx.retained().contains("first"));
    }

    #[tokio::test]
    async fn secrets_are_masked_in_the_command_line_and_in_a_cut_tail() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        // The token straddles the start of the quoted tail.
        let script = "printf 'ghp_abcdefghijklmnopqrstuvwxyz0123 '; printf '%01980d' 0; exit 1 # --token hunter2secret";
        let report = fx.run(script, 30, cancelled).await;
        assert!(!report.summary.contains("hunter2secret"), "{}", report.summary);
        assert!(!report.output.contains("uvwxyz0123 0"), "{}", report.output);
    }

    #[test]
    fn a_secret_argument_with_embedded_quotes_is_masked_whole() {
        let command = LifecycleCommand {
            program: "deploy".into(),
            args: vec!["--password".into(), "first\" second".into(), "--password=third' fourth".into()],
            timeout_secs: 30,
        };
        assert_eq!(redacted_argv(&command), "deploy --password *** --password=***");
    }

    fn alive(pid: libc::pid_t) -> bool {
        // Safety: signal 0 delivers nothing; it only asks whether it exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn ends(pid: libc::pid_t) -> bool {
        for _ in 0..500 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// The pid a script wrote to `path`, once the whole line is there.
    async fn written_pid(path: &Path) -> libc::pid_t {
        for _ in 0..1000 {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            if let Some(Ok(pid)) = text.strip_suffix('\n').map(str::parse) {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the command never wrote {}", path.display());
    }

    #[tokio::test]
    async fn cancellation_ends_the_command_and_never_reads_as_success() {
        let fx = Fx::new();
        let (stop, cancelled) = running();
        let child = fx.dir.path().join("child");
        let (report, pid) = tokio::join!(
            fx.run("echo before-stop; sleep 30 & echo $! > child; wait", 60, cancelled),
            async {
                let pid = written_pid(&child).await;
                assert!(alive(pid), "control: the background child runs until the stop");
                stop.send(true).unwrap();
                pid
            }
        );
        assert_eq!(report.verdict, Verdict::Cancelled, "{}", report.summary);
        assert!(ends(pid).await, "the background child outlived the stop");
        assert!(fx.retained().contains("before-stop"));
    }

    /// The program exiting does not finish its tree: what it left in the
    /// background is ended before the command counts as passed.
    #[tokio::test]
    async fn a_background_child_left_by_a_passing_command_is_ended() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let report = fx.run("sleep 30 >/dev/null 2>&1 & echo $! > child", 60, cancelled).await;
        assert_eq!(report.verdict, Verdict::Passed, "{}", report.summary);
        let pid = written_pid(&fx.dir.path().join("child")).await;
        assert!(ends(pid).await, "the background child outlived the command");
    }

    #[tokio::test]
    async fn cancellation_is_observed_after_the_command_closes_its_output() {
        let fx = Fx::new();
        let (stop, cancelled) = running();
        let started = fx.dir.path().join("started");
        let (report, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                fx.run("exec >/dev/null 2>&1; touch started; sleep 30; touch survived", 60, cancelled),
                async {
                    while !started.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    // Lets the collector read both ends of file first.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    stop.send(true).unwrap();
                }
            )
        })
        .await
        .expect("a stop ends a command that holds neither pipe");
        assert_eq!(report.verdict, Verdict::Cancelled, "{}", report.summary);
        assert!(!fx.dir.path().join("survived").exists());
    }

    #[tokio::test]
    async fn a_refused_admission_is_not_a_confirmed_end() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let checkout = fx.dir.path().to_str().unwrap();
        let _other = crate::acp::v1::process::reserve_resource(checkout).await.unwrap();
        let report = fx.run("touch here", 1, cancelled).await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: false }, "{}", report.summary);
        assert!(!fx.dir.path().join("here").exists());
    }

    #[tokio::test]
    async fn a_program_that_does_not_exist_blocks() {
        let fx = Fx::new();
        let (_stop, cancelled) = running();
        let command = LifecycleCommand { program: "./no-such-check".into(), args: Vec::new(), timeout_secs: 5 };
        let report = run(
            Invocation {
                point: LifecyclePoint::PostRun,
                command: &command,
                task_id: fx.task_id,
                run: 1,
                checkout: fx.dir.path().to_str().unwrap(),
                log_dir: fx.dir.path(),
            },
            cancelled,
            |_| {},
        )
        .await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true });
        assert!(report.summary.contains("could not be started"), "{}", report.summary);
    }
}
