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

use crate::acp::v1::process::{run_bounded_exclusive_for_task, BoundedError, BoundedStop};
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
    /// One paragraph naming the command, its outcome, the retained output
    /// file and the end of each stream.
    pub summary: String,
}

pub(crate) struct Invocation<'a> {
    pub point: LifecyclePoint,
    pub command: &'a LifecycleCommand,
    pub task_id: Uuid,
    pub run: u32,
    pub checkout: &'a str,
    pub data_dir: &'a Path,
}

pub(crate) async fn run(
    invocation: Invocation<'_>,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
    register: impl FnOnce(ProcessAuthority),
) -> Report {
    let Invocation { point, command, task_id, run, checkout, data_dir } = invocation;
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
                stop,
                register,
            )
            .await
        }
        Err(error) => Err(BoundedError::NotStarted(error)),
    };

    let none = (Vec::new(), Vec::new());
    let blocked = |termination_confirmed| Verdict::Blocked { termination_confirmed };
    let (mut verdict, outcome, (stdout, stderr)) = match finished {
        Ok(done) if done.status.success() => {
            (Verdict::Passed, "passed".to_string(), (done.stdout, done.stderr))
        }
        Ok(done) => (blocked(true), format!("failed ({})", done.status), (done.stdout, done.stderr)),
        Err(BoundedError::Cancelled) => (Verdict::Cancelled, "was cancelled".to_string(), none),
        Err(BoundedError::NotStarted(error)) => (blocked(true), format!("could not be started: {error}"), none),
        Err(BoundedError::TimedOutWithOutput { stdout, stderr }) => (
            blocked(true),
            format!("timed out after {}s and was ended", command.timeout_secs),
            (stdout, stderr),
        ),
        Err(BoundedError::OutputTooLarge(limit)) => {
            (blocked(true), format!("was ended for writing more than {limit} bytes of output"), none)
        }
        Err(BoundedError::Ended(reason)) | Err(BoundedError::Read(reason)) => {
            (blocked(true), format!("has an unknown outcome: {reason}"), none)
        }
        Err(BoundedError::ExitStatusUnavailable { reason, stdout, stderr }) => {
            (blocked(true), format!("has an unknown outcome: {reason}"), (stdout, stderr))
        }
        // A descendant outside the tree still holds a pipe, so it is alive.
        Err(BoundedError::OutputDrainTimedOut { stdout, stderr }) => (
            blocked(false),
            "has an unknown outcome: a process it started outlived it".to_string(),
            (stdout, stderr),
        ),
        Err(BoundedError::Unconfirmed(reason)) => (blocked(false), format!("could not be confirmed ended: {reason}"), none),
        Err(BoundedError::UnconfirmedWithOutput { reason, stdout, stderr }) => {
            (blocked(false), format!("could not be confirmed ended: {reason}"), (stdout, stderr))
        }
        Err(BoundedError::RecoveryRequired { hold_id, reason }) => (
            blocked(false),
            format!("needs resource recovery (hold {hold_id}): {reason}"),
            none,
        ),
    };

    let argv: Vec<&str> = std::iter::once(command.program.as_str())
        .chain(command.args.iter().map(String::as_str))
        .collect();
    let mut summary = format!("The {} command {argv:?} {outcome}.", point.label());
    let path = data_dir
        .join("lifecycle-logs")
        .join(task_id.to_string())
        .join(format!("run-{run}-{}.log", point.label()));
    match retain(&path, &summary, &stdout, &stderr) {
        Ok(()) => summary.push_str(&format!(" Output: {}", path.display())),
        Err(error) => {
            summary.push_str(&format!(" Its output could not be retained: {error}."));
            if verdict == Verdict::Passed {
                verdict = blocked(true);
            }
        }
    }
    for (name, bytes) in [("stdout", &stdout), ("stderr", &stderr)] {
        let text = tail(bytes);
        if !text.is_empty() {
            summary.push_str(&format!("\n{name}: {text}"));
        }
    }
    Report { verdict, summary }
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

fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end();
    let skip = text.chars().count().saturating_sub(TAIL_CHARS);
    slashit_activity::redact(&text.chars().skip(skip).collect::<String>())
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
                    data_dir: self.dir.path(),
                },
                cancelled,
                |_| {},
            )
            .await
        }

        fn retained(&self) -> String {
            let path = self.dir.path().join("lifecycle-logs").join(self.task_id.to_string());
            std::fs::read_to_string(path.join("run-1-pre-commit.log")).unwrap()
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
        let report = fx.run("(sleep 3; touch survived) & echo started; wait", 1, cancelled).await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true }, "{}", report.summary);
        assert!(report.summary.contains("timed out"), "{}", report.summary);
        assert!(fx.retained().contains("started"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!fx.dir.path().join("survived").exists(), "a descendant outlived the timeout");
    }

    #[tokio::test]
    async fn cancellation_ends_the_command_and_never_reads_as_success() {
        let fx = Fx::new();
        let (stop, cancelled) = running();
        let started = fx.dir.path().join("started");
        let (report, ()) = tokio::join!(
            fx.run("touch started; sleep 30; touch survived", 60, cancelled),
            async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                stop.send(true).unwrap();
            }
        );
        assert_eq!(report.verdict, Verdict::Cancelled, "{}", report.summary);
        assert!(!fx.dir.path().join("survived").exists());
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
                data_dir: fx.dir.path(),
            },
            cancelled,
            |_| {},
        )
        .await;
        assert_eq!(report.verdict, Verdict::Blocked { termination_confirmed: true });
        assert!(report.summary.contains("could not be started"), "{}", report.summary);
    }
}
