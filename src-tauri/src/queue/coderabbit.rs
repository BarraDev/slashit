//! The CodeRabbit CLI's part of an AI Review: how it is invoked, how its
//! `--agent` output is read, and what counts as a review that did not complete.
//!
//! `--agent` prints one JSON object per line. The events read here are
//! `finding` and `unverified_finding`, `complete`, `error` and
//! `action_required`; every other type (`review_context`, `status`,
//! `heartbeat`, ...) is ignored. A run counts as completed only when the CLI
//! exits successfully after a `complete` event whose finding counts match what
//! was read. Anything else is a [`CodeRabbitReview::failure`], never an empty
//! clean result. Findings read before a failure are kept.
//!
//! Written against CodeRabbit CLI 0.9.7.

use super::retained_trees::{self, RetainedTrees};
use crate::acp::v1::process::{self, RunRegistry, RETAINED};
use serde::Deserialize;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The CLI documents reviews of up to 15 minutes; past this it is stopped.
pub(crate) const REVIEW_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// How much of the CLI's own error text a failure reason quotes.
const MAX_QUOTED_CHARS: usize = 200;

/// What one CodeRabbit run produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CodeRabbitReview {
    pub findings: Vec<Finding>,
    /// Why the review did not complete. `None` for a completed review, and for
    /// one that was cancelled or never asked for.
    pub failure: Option<String>,
}

impl CodeRabbitReview {
    pub(crate) fn failed(reason: impl Into<String>) -> Self {
        Self {
            findings: Vec::new(),
            failure: Some(reason.into()),
        }
    }

    /// The findings as the fix agent reads them, one `- ISSUE:` line each (the
    /// shape the review's issue count reads) with the comment indented below,
    /// so no line of a comment can pass for another issue. Empty when there
    /// are none.
    pub(crate) fn findings_text(&self) -> String {
        let mut text = String::new();
        for finding in &self.findings {
            let severity = if finding.unverified {
                "unverified"
            } else {
                finding.severity.as_deref().unwrap_or("finding")
            };
            let title = finding
                .title
                .as_deref()
                .or_else(|| finding.comment.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or("Review finding");
            text.push_str(&format!(
                "- ISSUE: [CodeRabbit {}] {} - {}\n",
                one_line(severity),
                one_line(&location(&finding.file_name, finding.start_line, finding.end_line)),
                one_line(title),
            ));
            for line in finding.comment.lines() {
                text.push_str("  ");
                text.push_str(line);
                text.push('\n');
            }
        }
        text
    }
}

/// The file and, only when the CLI gave them, its line range. A start without
/// an end is shown as that one line; an end alone is not a position, so the
/// file alone is shown.
fn location(file: &str, start: Option<i64>, end: Option<i64>) -> String {
    match (start, end) {
        (Some(start), Some(end)) => format!("{file}:{start}-{end}"),
        (Some(start), None) => format!("{file}:{start}"),
        (None, _) => file.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Finding {
    pub file_name: String,
    /// Absent for a file-level finding. Never filled in with a guessed line.
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub end_line: Option<i64>,
    pub comment: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    /// Set from the event type.
    #[serde(skip)]
    pub unverified: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Complete {
    status: String,
    findings: usize,
    #[serde(default)]
    unverified_findings: usize,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    unreviewed_file_count: usize,
    #[serde(default)]
    unreviewed_files: Vec<String>,
}

/// The arguments for a review of everything in `working_dir` since
/// `base_commit`: the same boundary as the Task's diff, committed or not.
///
/// `--fresh` makes each review cover that whole range instead of resuming from
/// the CLI's previous local checkpoint. `--use-credits` is deliberately absent:
/// SlashIt does not request paid usage credits. Whether the CLI incurs billing
/// otherwise depends on the provider account and plan, which this code cannot
/// see or control, so omitting the flag does not guarantee zero cost.
fn review_args<'a>(working_dir: &'a str, base_commit: &'a str) -> [&'a str; 8] {
    [
        "review",
        "--agent",
        "--fresh",
        "--include-untracked",
        "--base-commit",
        base_commit,
        "--dir",
        working_dir,
    ]
}

/// How a run ends before its leader exits on its own.
enum Stop {
    Cancelled,
    TimedOut,
}

const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// Run the CodeRabbit CLI found on `PATH` and read its result.
///
/// One shared ProcessAuthority owns the tree from creation until confirmed
/// termination. The resource registry and the Task registry retain that same
/// authority, so an unconfirmed run blocks replacement and can be rechecked.
pub(crate) async fn run_review(
    working_dir: &str,
    base_commit: &str,
    cancelled: &mut tokio::sync::watch::Receiver<bool>,
    timeout: Duration,
    trees: &RetainedTrees,
    task_id: Uuid,
) -> CodeRabbitReview {
    run_review_with_registry(working_dir, base_commit, cancelled, timeout, trees, task_id, &RETAINED).await
}

async fn run_review_with_registry(
    working_dir: &str,
    base_commit: &str,
    cancelled: &mut tokio::sync::watch::Receiver<bool>,
    timeout: Duration,
    trees: &RetainedTrees,
    task_id: Uuid,
    registry: &RunRegistry,
) -> CodeRabbitReview {
    if *cancelled.borrow() {
        return CodeRabbitReview::default();
    }
    // Many tests drive a review with the default settings, which enable
    // CodeRabbit. None may reach a developer's installed CLI.
    #[cfg(test)]
    if !path_resolves_to_a_fixture() {
        return CodeRabbitReview::failed("unit tests run only a fixture CodeRabbit CLI");
    }
    let stop = async {
        let cancel = async {
            // A dropped sender cannot cancel the run, so only the timeout can
            // end it from then on. Returning at once would read as a cancel.
            if cancelled.changed().await.is_ok() {
                Stop::Cancelled
            } else {
                std::future::pending().await
            }
        };
        tokio::select! {
            reason = cancel => reason,
            _ = tokio::time::sleep(timeout) => Stop::TimedOut,
        }
    };
    supervise(review_command(working_dir, base_commit), stop, timeout, working_dir, trees, task_id, registry).await
}

fn review_command(working_dir: &str, base_commit: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("coderabbit");
    command
        .args(review_args(working_dir, base_commit))
        .current_dir(working_dir)
        // A prompt for input must fail, not wait.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Covers the paths where this future is simply dropped (an aborted
        // task, a runtime shutdown) for the leader itself.
        .kill_on_drop(true);
    command
}

/// Spawns `command` with its tree owned and reads its result. `stop` ends the
/// run early; `timeout` is only named in the failure it reports.
///
/// The tree is registered for `task_id` as soon as it is spawned, and this run
/// holds its lock until it returns. A dropped future therefore leaves the tree
/// registered and live, and a later check ends and confirms it. See
/// [`retained_trees`].
async fn supervise(
    mut command: tokio::process::Command,
    stop: impl Future<Output = Stop>,
    timeout: Duration,
    resource: &str,
    trees: &RetainedTrees,
    task_id: Uuid,
    registry: &RunRegistry,
) -> CodeRabbitReview {
    let registration = Arc::new(std::sync::Mutex::new(None));
    let register_slot = registration.clone();
    let trees = trees.clone();
    let stop = async move {
        match stop.await {
            Stop::Cancelled => crate::acp::v1::process::BoundedStop::Cancelled,
            Stop::TimedOut => crate::acp::v1::process::BoundedStop::TimedOut,
        }
    };
    let result = process::run_bounded_on_registered_stoppable_shared_for_task_with_registry(
        registry,
        &mut command,
        resource,
        task_id,
        timeout,
        MAX_OUTPUT_BYTES,
        stop,
        move |authority| {
            let live = retained_trees::register_live(&trees, task_id, authority);
            *register_slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(live);
        },
    )
    .await;
    // Dropping the registration settles the Task owner. A confirmed authority
    // leaves the map; an unconfirmed one remains for Stop and poll rechecks.
    drop(registration);
    use crate::acp::v1::process::BoundedError;
    match result {
        Ok(run) => parse_output(
            &String::from_utf8_lossy(&run.stdout),
            &String::from_utf8_lossy(&run.stderr),
            run.status.success(),
            run.status.code(),
        ),
        Err(BoundedError::NotStarted(error)) => CodeRabbitReview::failed(format!(
            "the CodeRabbit CLI could not be started with its processes owned: {error}"
        )),
        Err(BoundedError::Ended(reason)) => CodeRabbitReview::failed(format!(
            "the CodeRabbit CLI started but could not complete setup: {reason}"
        )),
        Err(BoundedError::OutputTooLarge(limit)) => CodeRabbitReview::failed(format!(
            "the CodeRabbit CLI output exceeded the {limit}-byte limit"
        )),
        Err(BoundedError::Read(reason)) => CodeRabbitReview::failed(format!(
            "the CodeRabbit CLI output could not be read: {reason}"
        )),
        Err(BoundedError::ExitStatusUnavailable { reason, stdout, stderr }) => {
            let mut partial = parse_output(
                &String::from_utf8_lossy(&stdout),
                &String::from_utf8_lossy(&stderr),
                false,
                None,
            );
            partial.failure = Some(format!(
                "the CodeRabbit CLI process tree ended, but its exit status is unavailable: {reason}"
            ));
            partial
        }
        Err(BoundedError::TimedOutWithOutput { stdout, stderr, .. }) => {
            let reason = format!("the CodeRabbit CLI did not finish within {} seconds", timeout.as_secs());
            let mut partial = parse_output(
                &String::from_utf8_lossy(&stdout),
                &String::from_utf8_lossy(&stderr),
                false,
                None,
            );
            partial.failure = Some(match partial.failure {
                Some(previous) => format!("{reason}; {previous}"),
                None => reason,
            });
            partial
        }
        Err(BoundedError::OutputDrainTimedOut { stdout, stderr }) => {
            let mut partial = parse_output(
                &String::from_utf8_lossy(&stdout),
                &String::from_utf8_lossy(&stderr),
                false,
                None,
            );
            partial.failure = Some(match partial.failure {
                Some(previous) => format!(
                    "the CodeRabbit CLI kept its output open after its process tree ended; {previous}"
                ),
                None => "the CodeRabbit CLI kept its output open after its process tree ended".into(),
            });
            partial
        }
        Err(BoundedError::Cancelled) => CodeRabbitReview::default(),
        Err(BoundedError::Unconfirmed(reason)) => CodeRabbitReview::failed(format!(
            "the CodeRabbit CLI's processes could not be confirmed stopped, so the review is not complete: {reason}"
        )),
        Err(BoundedError::UnconfirmedWithOutput { reason, stdout, stderr }) => {
            let mut partial = parse_output(
                &String::from_utf8_lossy(&stdout),
                &String::from_utf8_lossy(&stderr),
                false,
                None,
            );
            partial.failure = Some(format!(
                "the CodeRabbit CLI's processes could not be confirmed stopped, so the review is not complete: {reason}"
            ));
            partial
        }
        Err(BoundedError::RecoveryRequired { hold_id, reason }) => {
            CodeRabbitReview::failed(format!("the CodeRabbit CLI left resource recovery hold {hold_id}: {reason}"))
        }
    }
}

/// Whether the first `coderabbit` on `PATH` is under the temporary directory.
#[cfg(test)]
fn path_resolves_to_a_fixture() -> bool {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("coderabbit"))
                .find(|program| program.is_file())
        })
        .is_some_and(|program| program.starts_with(std::env::temp_dir()))
}

fn parse_output(stdout: &str, stderr: &str, success: bool, code: Option<i32>) -> CodeRabbitReview {
    let mut findings = Vec::new();
    let mut complete: Option<Complete> = None;
    let mut reported: Option<String> = None;
    let mut unreadable: Option<String> = None;

    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            unreadable.get_or_insert_with(|| format!("not a JSON event: {}", quote(line)));
            continue;
        };
        let text = |key: &str| event.get(key).and_then(|v| v.as_str());
        match text("type") {
            Some(kind @ ("finding" | "unverified_finding")) => match Finding::deserialize(&event) {
                Ok(mut finding) => {
                    finding.unverified = kind == "unverified_finding";
                    findings.push(finding);
                }
                Err(e) => {
                    unreadable.get_or_insert_with(|| format!("a malformed finding: {e}"));
                }
            },
            Some("complete") => match Complete::deserialize(&event) {
                Ok(event) => complete = Some(event),
                Err(e) => {
                    unreadable.get_or_insert_with(|| format!("a malformed completion: {e}"));
                }
            },
            Some("error") => {
                let kind = text("errorType").unwrap_or("unknown");
                let message = quote(text("message").unwrap_or("no message"));
                reported.get_or_insert_with(|| {
                    format!("CodeRabbit reported an error ({kind}): {message}")
                });
            }
            Some("action_required") => {
                // Takes precedence over the error beside it: it says what a
                // person would have to decide.
                reported = Some(if text("action") == Some("rerun_with_use_credits") {
                    "CodeRabbit's included review limit is reached and it asked to spend usage \
                     credits. SlashIt does not authorize paid usage"
                        .to_string()
                } else {
                    format!(
                        "CodeRabbit needs a person to act: {}",
                        quote(
                            text("message")
                                .or_else(|| text("action"))
                                .unwrap_or("no detail")
                        )
                    )
                });
            }
            Some(_) => {}
            None => {
                unreadable.get_or_insert_with(|| format!("an event with no type: {}", quote(line)));
            }
        }
    }

    let exit = || {
        let status = match code {
            Some(code) => format!("exited with code {code}"),
            None => "was terminated".to_string(),
        };
        match stderr.trim() {
            "" => format!("the CodeRabbit CLI {status}"),
            text => format!("the CodeRabbit CLI {status}: {}", quote(text)),
        }
    };

    let failure = if let Some(reported) = reported {
        Some(reported)
    } else if !success {
        // A completion that says why the review is incomplete is the better
        // reason; the exit diagnostic is kept beside it, and stands alone when
        // there is none.
        let reason = complete
            .as_ref()
            .and_then(|done| incomplete_reason(done, &findings));
        Some(match reason {
            Some(reason) => format!("{reason}; {}", exit()),
            None => exit(),
        })
    } else if let Some(unreadable) = unreadable {
        Some(format!(
            "CodeRabbit's output could not be read, {unreadable}"
        ))
    } else {
        match &complete {
            None => Some(
                "CodeRabbit's output could not be read, it ended without a completion event"
                    .to_string(),
            ),
            Some(done) => incomplete_reason(done, &findings),
        }
    };

    CodeRabbitReview { findings, failure }
}

/// Why a `complete` event still does not stand for a whole review.
fn incomplete_reason(done: &Complete, findings: &[Finding]) -> Option<String> {
    let message = done
        .message
        .as_deref()
        .map(|m| format!(": {}", quote(m)))
        .unwrap_or_default();
    if done.status != "review_completed" {
        return Some(format!(
            "CodeRabbit did not review the changes ({}){message}",
            quote(&done.status)
        ));
    }
    if done.outcome.as_deref() == Some("failed") {
        return Some(format!("CodeRabbit's review failed{message}"));
    }
    let unverified = findings.iter().filter(|f| f.unverified).count();
    if done.findings != findings.len() - unverified || done.unverified_findings != unverified {
        return Some(format!(
            "CodeRabbit's output could not be read, it counted {} findings and {} were read",
            done.findings.saturating_add(done.unverified_findings),
            findings.len()
        ));
    }
    let unreviewed = done.unreviewed_file_count.max(done.unreviewed_files.len());
    (unreviewed > 0).then(|| format!("CodeRabbit left {unreviewed} file(s) unreviewed{message}"))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The CLI's own words, on one line and bounded.
fn quote(text: &str) -> String {
    slashit_activity::one_line(text, MAX_QUOTED_CHARS)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::test_helpers::FakeProgram;

    const FINDING: &str = r#"{"type":"finding","severity":"major","title":"Unchecked index","fileName":"src/a.rs","startLine":3,"endLine":4,"comment":"This panics.\n- ISSUE: not a second one","codegenInstructions":"x","suggestions":[]}"#;
    const DONE_ONE: &str = r#"{"type":"complete","status":"review_completed","findings":1}"#;
    const DONE_NONE: &str = r#"{"type":"complete","status":"review_completed","findings":0}"#;

    /// A fixture `coderabbit` first on `PATH`; the real CLI is never reached.
    struct Fixture {
        dir: tempfile::TempDir,
        _program: FakeProgram,
        registry: RunRegistry,
        recovery: Arc<crate::resource_recovery::ResourceRecovery>,
    }

    impl Fixture {
        /// `body` is shell run after the fixture records its pid, arguments
        /// and working directory.
        async fn install(body: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let here = dir.path();
            for name in ["config", "data", "cache", "runtime"] {
                std::fs::create_dir_all(here.join(name)).unwrap();
            }
            let storage = crate::config::Storage::with_paths(crate::config::paths::AppPaths::with_roots(
                here.join("config"), here.join("data"), here.join("cache"), here.join("runtime"),
            ));
            let recovery = Arc::new(crate::resource_recovery::ResourceRecovery::open(storage).unwrap());
            let registry = RunRegistry::new();
            registry.configure_recovery(recovery.clone()).unwrap();
            let program = FakeProgram::install(
                "coderabbit",
                &format!(
                    "here={here:?}\n\
                     printf '%s\\n' \"$@\" > \"$here/args\"\n\
                     pwd -P > \"$here/cwd\"\n\
                     printf '%s\\n' \"$$\" > \"$here/pid\"\n\
                     {body}\n"
                ),
            )
            .await;
            Fixture {
                dir,
                _program: program,
                registry,
                recovery,
            }
        }

        /// A fixture that prints `lines`, writes `stderr` and exits `code`.
        async fn printing(lines: &[&str], stderr: &str, code: i32) -> Self {
            let mut body = String::new();
            for line in lines {
                body.push_str(&format!("cat <<'EVENT'\n{line}\nEVENT\n"));
            }
            body.push_str(&format!(
                "cat >&2 <<'ERRORS'\n{stderr}\nERRORS\nexit {code}"
            ));
            Self::install(&body).await
        }

        async fn run(&self) -> CodeRabbitReview {
            let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
            self.run_with(&mut cancelled, Duration::from_secs(30)).await
        }

        async fn run_with(
            &self,
            cancelled: &mut tokio::sync::watch::Receiver<bool>,
            timeout: Duration,
        ) -> CodeRabbitReview {
            self.run_retaining(cancelled, timeout).await.0
        }

        /// Runs the review and also returns the registry it registered into.
        async fn run_retaining(
            &self,
            cancelled: &mut tokio::sync::watch::Receiver<bool>,
            timeout: Duration,
        ) -> (CodeRabbitReview, RetainedTrees) {
            let trees = RetainedTrees::default();
            let review = run_review_with_registry(
                self.dir.path().to_str().unwrap(),
                "abc123",
                cancelled,
                timeout,
                &trees,
                Uuid::nil(),
                &self.registry,
            )
            .await;
            (review, trees)
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }

        /// Waits until the fixture has written `name` (a marker it writes only
        /// after an earlier step is done), and returns once it exists.
        async fn wait_for_marker(&self, name: &str) {
            for _ in 0..400 {
                if self.dir.path().join(name).exists() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the fixture never wrote {name}");
        }

        /// The pid the fixture recorded in `name` once it started.
        async fn recorded(&self, name: &str) -> u32 {
            for _ in 0..400 {
                if let Ok(pid) = self.read(name).trim().parse() {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("the fixture never recorded {name}");
        }

        async fn pid(&self) -> u32 {
            self.recorded("pid").await
        }
    }

    /// Gone, or a zombie awaiting the runtime's reaper. A probe that fails for
    /// any reason other than the process being gone fails the test.
    fn is_running(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.contains(") Z "),
            Err(e) => {
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::NotFound,
                    "probing pid {pid}: {e}"
                );
                false
            }
        }
    }

    fn failure(review: &CodeRabbitReview) -> &str {
        review.failure.as_deref().expect("a failed review")
    }

    #[tokio::test]
    async fn the_cli_is_invoked_for_the_task_range_in_the_checkout_without_paid_usage() {
        let fixture = Fixture::printing(&[DONE_NONE], "", 0).await;
        let review = fixture.run().await;

        assert_eq!(review, CodeRabbitReview::default());
        let dir = fixture.dir.path().to_str().unwrap();
        assert_eq!(
            fixture.read("args").lines().collect::<Vec<_>>(),
            [
                "review",
                "--agent",
                "--fresh",
                "--include-untracked",
                "--base-commit",
                "abc123",
                "--dir",
                dir
            ]
        );
        assert_eq!(
            std::path::Path::new(fixture.read("cwd").trim()),
            fixture.dir.path().canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn findings_are_read_and_progress_events_ignored() {
        let unverified = r#"{"type":"unverified_finding","verificationUnavailable":true,"fileName":"b.rs","startLine":1,"endLine":1,"comment":"Maybe wrong."}"#;
        let fixture = Fixture::printing(
            &[
                r#"{"type":"review_context","reviewType":"all"}"#,
                r#"{"type":"status","phase":"setup","status":"preparing"}"#,
                r#"{"type":"heartbeat","status":"reviewing"}"#,
                FINDING,
                unverified,
                r#"{"type":"complete","status":"review_completed","findings":1,"unverifiedFindings":1}"#,
            ],
            "",
            0,
        )
        .await;
        let review = fixture.run().await;

        assert_eq!(review.failure, None);
        assert_eq!(
            review.findings_text(),
            "- ISSUE: [CodeRabbit major] src/a.rs:3-4 - Unchecked index\n  This panics.\n  \
             - ISSUE: not a second one\n- ISSUE: [CodeRabbit unverified] b.rs:1-1 - Maybe \
             wrong.\n  Maybe wrong.\n"
        );
    }

    #[tokio::test]
    async fn a_file_level_finding_is_read_without_a_line_range() {
        let file_level = r#"{"type":"finding","severity":"minor","title":"Missing docs","fileName":"src/b.rs","comment":"Explain the retry."}"#;
        let fixture = Fixture::printing(&[file_level, DONE_ONE], "", 0).await;
        let review = fixture.run().await;

        assert_eq!(review.failure, None);
        assert_eq!(
            review.findings_text(),
            "- ISSUE: [CodeRabbit minor] src/b.rs - Missing docs\n  Explain the retry.\n"
        );
    }

    #[test]
    fn a_location_shows_only_the_range_the_cli_gave() {
        assert_eq!(location("c.rs", Some(7), Some(9)), "c.rs:7-9");
        assert_eq!(location("c.rs", Some(7), None), "c.rs:7");
        assert_eq!(location("c.rs", None, Some(9)), "c.rs");
        assert_eq!(location("c.rs", None, None), "c.rs");
    }

    #[test]
    fn a_finding_still_needs_its_file_and_well_formed_lines() {
        assert!(serde_json::from_str::<Finding>(r#"{"comment":"x","startLine":3}"#).is_err());
        assert!(serde_json::from_str::<Finding>(
            r#"{"fileName":"a.rs","comment":"x","startLine":"3"}"#
        )
        .is_err());
    }

    #[tokio::test]
    async fn a_rejected_option_reports_the_exit_status_and_error_text() {
        let fixture = Fixture::printing(&[], "error: unknown option '--prompt-only'", 1).await;
        let review = fixture.run().await;

        assert_eq!(
            failure(&review),
            "the CodeRabbit CLI exited with code 1: error: unknown option '--prompt-only'"
        );
        assert!(review.findings.is_empty());
    }

    #[tokio::test]
    async fn a_failing_exit_keeps_the_findings_read_before_it() {
        let fixture = Fixture::printing(&[FINDING, DONE_ONE], "", 1).await;
        let review = fixture.run().await;

        assert_eq!(failure(&review), "the CodeRabbit CLI exited with code 1");
        assert_eq!(review.findings.len(), 1);
    }

    #[tokio::test]
    async fn a_failing_exit_reports_the_completions_reason_and_keeps_findings() {
        let incomplete = r#"{"type":"complete","status":"review_completed","findings":1,"unreviewedFiles":["b.rs","c.rs"],"message":"Review incomplete"}"#;
        let fixture = Fixture::printing(&[FINDING, incomplete], "", 1).await;
        let review = fixture.run().await;

        assert_eq!(
            failure(&review),
            "CodeRabbit left 2 file(s) unreviewed: Review incomplete; the CodeRabbit CLI \
             exited with code 1"
        );
        assert_eq!(review.findings.len(), 1);
    }

    #[tokio::test]
    async fn a_rate_limit_reports_the_clis_message() {
        let fixture = Fixture::printing(
            &[r#"{"type":"error","errorType":"rate_limit","message":"Rate limit exceeded, try again in 12 minutes","recoverable":true}"#],
            "",
            1,
        )
        .await;

        assert_eq!(
            failure(&fixture.run().await),
            "CodeRabbit reported an error (rate_limit): Rate limit exceeded, try again in 12 \
             minutes"
        );
    }

    #[tokio::test]
    async fn a_request_to_spend_credits_is_reported_and_never_accepted() {
        let fixture = Fixture::printing(
            &[
                r#"{"type":"action_required","action":"rerun_with_use_credits","command":"coderabbit review --use-credits"}"#,
                r#"{"type":"error","errorType":"rate_limit","message":"Rate limit exceeded"}"#,
            ],
            "",
            1,
        )
        .await;
        let review = fixture.run().await;

        // The later error does not replace what a person has to decide.
        assert!(failure(&review).contains("does not authorize paid usage"));
        assert!(!fixture.read("args").contains("--use-credits"));
    }

    #[tokio::test]
    async fn output_that_is_not_a_completed_review_is_a_failure() {
        let cases: &[(&[&str], &str)] = &[
            (&[], "without a completion event"),
            (&["Review complete, no issues!"], "not a JSON event"),
            (&["{\"findings\":[]}", DONE_NONE], "no type"),
            (
                &[r#"{"type":"finding","fileName":"a.rs"}"#, DONE_NONE],
                "malformed finding",
            ),
            (&[r#"{"type":"complete"}"#], "malformed completion"),
            (&[DONE_ONE], "counted 1 findings and 0 were read"),
            (
                &[
                    r#"{"type":"complete","status":"review_skipped","findings":0,"message":"No files"}"#,
                ],
                "did not review the changes (review_skipped): No files",
            ),
            (
                &[
                    r#"{"type":"complete","status":"review_completed","findings":0,"outcome":"failed"}"#,
                ],
                "review failed",
            ),
            (
                &[
                    r#"{"type":"complete","status":"review_completed","findings":0,"unreviewedFiles":["a"]}"#,
                ],
                "1 file(s) unreviewed",
            ),
        ];
        for (lines, expected) in cases {
            let fixture = Fixture::printing(lines, "", 0).await;
            let review = fixture.run().await;
            assert!(
                failure(&review).contains(expected),
                "{lines:?} -> {review:?}"
            );
        }
    }

    #[tokio::test]
    async fn output_larger_than_a_pipe_buffer_does_not_stall_the_run() {
        let fixture = Fixture::install(&format!(
            "i=0; while [ $i -lt 3000 ]; do \
             echo '{{\"type\":\"heartbeat\",\"status\":\"reviewing\"}}'; \
             echo 'noise noise noise noise noise noise noise noise' >&2; i=$((i+1)); done\n\
             echo '{DONE_NONE}'"
        ))
        .await;

        assert_eq!(fixture.run().await, CodeRabbitReview::default());
    }

    /// Runs the fixture's command until `stop` ends it, the way the timer does.
    async fn run_stopped_by(
        fixture: &Fixture,
        stop: impl Future<Output = Stop>,
    ) -> CodeRabbitReview {
        supervise(
            review_command(fixture.dir.path().to_str().unwrap(), "abc123"),
            stop,
            Duration::from_secs(2),
            fixture.dir.path().to_str().unwrap(),
            &RetainedTrees::default(),
            Uuid::nil(),
            &fixture.registry,
        )
        .await
    }

    /// The timer path: a run that never exits is ended and reported. Its
    /// findings are asserted in the deterministic test below, not here, because
    /// a 2-second deadline races the shell's first write on a loaded runner.
    #[tokio::test]
    async fn a_run_past_its_timeout_is_killed_and_reported() {
        let fixture = Fixture::install(&format!("printf '%s\\n' '{FINDING}'\nexec sleep 300")).await;
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let review = fixture
            .run_with(&mut cancelled, Duration::from_secs(2))
            .await;

        assert!(failure(&review).contains("did not finish within 2 seconds"));
        assert!(!is_running(fixture.pid().await));
    }

    /// Dropping a review leaves the shared authority registered. Recovery ends
    /// the same process tree and removes the Task registration only after the
    /// supervisor confirms it.
    #[tokio::test]
    async fn a_dropped_review_leaves_its_tree_registered_until_a_check_ends_it() {
        let fixture = Fixture::install("echo ready > \"$here/emitted\"\nexec sleep 300").await;

        let trees = RetainedTrees::default();
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let working_dir = fixture.dir.path().to_str().unwrap().to_string();
        let run = tokio::spawn({
            let trees = trees.clone();
            async move {
                let mut cancelled = cancelled;
                run_review(
                    &working_dir,
                    "abc123",
                    &mut cancelled,
                    Duration::from_secs(600),
                    &trees,
                    Uuid::nil(),
                )
                .await
            }
        });
        let pid = fixture.pid().await;
        fixture.wait_for_marker("emitted").await;

        run.abort();
        assert!(run.await.is_err_and(|e| e.is_cancelled()));

        let mut attempts = retained_trees::attempts(&trees, Uuid::nil());
        assert_eq!(attempts.len(), 1, "the dropped run's tree stays registered");
        let attempt = attempts.remove(0);
        assert!(!attempt.is_live(), "dropping settles the live registration");

        let tree = attempt
            .tree
            .clone()
            .try_lock_owned()
            .expect("nothing holds the attempt once the run is dropped");
        tree.end(crate::process_tree::CONFIRM_WAIT)
            .await
            .expect("the shared supervisor confirms termination");
        drop(tree);
        assert!(!is_running(pid), "the recovery check ended the tree");
        retained_trees::remove(&trees, Uuid::nil(), &attempt);
        assert!(retained_trees::attempts(&trees, Uuid::nil()).is_empty());
    }

    /// A confirmed stop retains nothing.
    #[tokio::test]
    async fn a_confirmed_stop_retains_nothing() {
        let fixture = Fixture::install("exec sleep 300").await;
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let (review, trees) = fixture
            .run_retaining(&mut cancelled, Duration::from_secs(2))
            .await;

        assert!(failure(&review).contains("did not finish within 2 seconds"));
        assert!(retained_trees::attempts(&trees, Uuid::nil()).is_empty());
    }

    /// A stop that arrives after the CLI wrote its finding keeps that finding.
    /// The stop waits for the fixture's `emitted` marker, written after the
    /// `echo`, so no sleep orders the two events.
    #[tokio::test]
    async fn output_written_before_a_timeout_is_kept() {
        // printf, not echo: the fixture runs under /bin/sh, which is dash on CI,
        // and dash's echo expands the `\n` escape inside FINDING into a real
        // newline, which splits the JSON line and loses the finding.
        let fixture = Fixture::install(&format!(
            "printf '%s\\n' '{FINDING}'\necho done > \"$here/emitted\"\nexec sleep 300"
        ))
        .await;
        let review = tokio::time::timeout(
            Duration::from_secs(60),
            run_stopped_by(&fixture, async {
                fixture.wait_for_marker("emitted").await;
                Stop::TimedOut
            }),
        )
        .await
        .expect("the run did not end after its stop");

        assert!(failure(&review).contains("did not finish within 2 seconds"));
        assert_eq!(review.findings.len(), 1);
        assert!(!is_running(fixture.pid().await));
    }

    #[tokio::test]
    async fn a_cancelled_run_is_killed_and_reaped_with_no_result() {
        let fixture = Fixture::install("exec sleep 300").await;
        let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let (review, pid) = tokio::join!(
            fixture.run_with(&mut cancelled, Duration::from_secs(60)),
            async {
                let pid = fixture.pid().await;
                cancel.send(true).unwrap();
                pid
            }
        );

        assert_eq!(review, CodeRabbitReview::default());
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    /// Shell that leaves a `sleep` running in the background, records its pid
    /// as `descendant`, then becomes the leader's own foreground `sleep`.
    const WITH_DESCENDANT: &str = "sleep 300 &\necho $! > \"$here/descendant\"\nsleep 300";

    /// A process the run never started. It must survive every cleanup below.
    struct Unrelated(std::process::Child);

    impl Unrelated {
        fn start() -> Self {
            Unrelated(
                std::process::Command::new("sleep")
                    .arg("300")
                    .spawn()
                    .expect("sleep"),
            )
        }
    }

    impl Drop for Unrelated {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test]
    async fn a_timed_out_run_ends_the_descendants_it_started() {
        let fixture = Fixture::install(WITH_DESCENDANT).await;
        let unrelated = Unrelated::start();
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let review = fixture
            .run_with(&mut cancelled, Duration::from_secs(2))
            .await;

        assert!(failure(&review).contains("did not finish within 2 seconds"));
        assert!(!is_running(fixture.pid().await));
        assert!(!is_running(fixture.recorded("descendant").await));
        assert!(
            is_running(unrelated.0.id()),
            "an unrelated process was ended"
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_ends_the_descendants_it_started() {
        let fixture = Fixture::install(WITH_DESCENDANT).await;
        let unrelated = Unrelated::start();
        let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let (review, (leader, descendant)) = tokio::join!(
            fixture.run_with(&mut cancelled, Duration::from_secs(60)),
            async {
                let leader = fixture.pid().await;
                let descendant = fixture.recorded("descendant").await;
                cancel.send(true).unwrap();
                (leader, descendant)
            }
        );

        assert_eq!(review, CodeRabbitReview::default());
        assert!(!is_running(leader));
        assert!(!is_running(descendant));
        assert!(
            is_running(unrelated.0.id()),
            "an unrelated process was ended"
        );
    }

    #[tokio::test]
    async fn dropping_the_run_ends_the_descendants_it_started() {
        let fixture = Fixture::install(WITH_DESCENDANT).await;
        let unrelated = Unrelated::start();
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let (leader, descendant) = {
            let run = fixture.run_with(&mut cancelled, Duration::from_secs(60));
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => panic!("the fixture never exits"),
                ids = async {
                    (fixture.pid().await, fixture.recorded("descendant").await)
                } => ids,
            }
        };

        for _ in 0..400 {
            if !is_running(leader) && !is_running(descendant) {
                assert!(
                    is_running(unrelated.0.id()),
                    "an unrelated process was ended"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the dropped run left its group running");
    }

    #[tokio::test]
    async fn a_descendant_outliving_a_completed_review_is_ended() {
        let fixture = Fixture::install(&format!(
            "sleep 300 &\necho $! > \"$here/descendant\"\ncat <<'EVENT'\n{DONE_NONE}\nEVENT\nexit 0"
        ))
        .await;
        let review = tokio::time::timeout(Duration::from_secs(20), fixture.run())
            .await
            .expect("a descendant held the review open");

        assert_eq!(review, CodeRabbitReview::default());
        assert!(!is_running(fixture.recorded("descendant").await));
    }

    /// Shell that starts a `sleep` in its own session, which leaves the run's
    /// process group, so only the run's own cleanup can reach it. It keeps the
    /// output pipe open and is recorded as `descendant`.
    const WITH_ESCAPED_DESCENDANT: &str =
        "setsid sh -c 'printf \"%s\\n\" \"$$\" > \"$1\"; exec sleep 300' _ \"$here/descendant\" &\nexec sleep 300";

    /// Ends a process a test left running, when the test ends.
    struct Kill(u32);

    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &self.0.to_string()])
                .status();
        }
    }

    #[tokio::test]
    async fn a_stopped_run_whose_escaped_descendant_holds_the_output_returns_in_bounded_time() {
        let fixture = Fixture::install(WITH_ESCAPED_DESCENDANT).await;
        let review = tokio::time::timeout(
            Duration::from_secs(60),
            run_stopped_by(&fixture, async {
                fixture.recorded("descendant").await;
                Stop::TimedOut
            }),
        )
        .await;
        let _escaped = Kill(fixture.recorded("descendant").await);

        let review = review.expect("the stopped run did not return within its bound");
        assert!(failure(&review).contains("did not finish within 2 seconds"));
        assert!(!is_running(fixture.pid().await));
    }

    /// The CLI completes its review and exits, but an escaped descendant keeps
    /// the output pipe open. The run must not wait for the timeout to end.
    #[tokio::test]
    async fn a_completed_review_whose_escaped_descendant_holds_the_output_fails_within_a_bound() {
        let fixture = Fixture::install(&format!(
            "setsid sh -c 'printf \"%s\\n\" \"$$\" > \"$1\"; exec sleep 300' _ \"$here/descendant\" &\n\
             cat <<'EVENT'\n{DONE_NONE}\nEVENT\nexit 0"
        ))
        .await;
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let review = tokio::time::timeout(
            Duration::from_secs(60),
            fixture.run_with(&mut cancelled, Duration::from_secs(600)),
        )
        .await;
        let _escaped = Kill(fixture.recorded("descendant").await);

        let review = review.expect("an escaped descendant held the run open past its bound");
        assert!(failure(&review).contains("kept its output open"));
        assert!(review.findings.is_empty());

        let resource = fixture.dir.path().to_str().unwrap();
        let mut refused_command = tokio::process::Command::new("sh");
        refused_command.args(["-c", "exit 0"]);
        let refused = crate::acp::v1::process::run_bounded_with(
            &mut refused_command,
            Duration::from_millis(100),
            1024,
            std::future::pending(),
            Some(resource),
            &fixture.registry,
            crate::process_tree::start,
        )
        .await;
        assert!(matches!(refused, Err(crate::acp::v1::process::BoundedError::NotStarted(error)) if error.kind() == std::io::ErrorKind::Other));

        std::process::Command::new("kill")
            .args(["-KILL", &_escaped.0.to_string()])
            .status()
            .expect("end the escaped fixture and close its pipe");
        let hold = fixture.recovery.unresolved().pop().expect("the durable resource hold remains after the escaped process exits");
        assert!(hold.termination_confirmed, "only the managed process group was confirmed");
        fixture.recovery.accept_residual_risk(
            hold.id,
            &hold.resource_path,
            Uuid::new_v4(),
        ).expect("explicit exact-hold resolution");
        let mut admitted_command = tokio::process::Command::new("sh");
        admitted_command.args(["-c", "exit 0"]);
        assert!(
            crate::acp::v1::process::run_bounded_with(
                &mut admitted_command,
                Duration::from_secs(5),
                1024,
                std::future::pending(),
                Some(resource),
                &fixture.registry,
                crate::process_tree::start,
            )
            .await
            .is_ok(),
            "EOF from the escaped writer releases this resource"
        );
    }

    /// A stop that arrives once the leader has exited, while an escaped
    /// descendant still holds the output pipe, ends the run. The exit is
    /// observed through `/proc` before the stop fires.
    #[tokio::test]
    async fn a_stop_after_the_leader_exits_with_its_output_held_ends_the_run() {
        let fixture =
            Fixture::install("setsid sleep 300 &\necho $! > \"$here/descendant\"\nexit 0").await;
        let review = tokio::time::timeout(
            Duration::from_secs(60),
            run_stopped_by(&fixture, async {
                let leader = fixture.recorded("pid").await;
                while is_running(leader) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Stop::TimedOut
            }),
        )
        .await;
        let _escaped = Kill(fixture.recorded("descendant").await);

        let review = review.expect("the stopped run did not return within its bound");
        assert!(review.failure.is_some());
    }

    /// Dropping the cancel sender cannot cancel the run: the review is read as
    /// it would be without it.
    #[tokio::test]
    async fn a_dropped_cancel_sender_does_not_end_the_review() {
        let fixture = Fixture::printing(&[FINDING, DONE_ONE], "", 0).await;
        let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
        drop(cancel);
        let review = fixture
            .run_with(&mut cancelled, Duration::from_secs(30))
            .await;

        assert_eq!(review.failure, None);
        assert_eq!(review.findings.len(), 1);
    }

    #[tokio::test]
    async fn a_run_already_cancelled_starts_nothing() {
        let fixture = Fixture::printing(&[DONE_NONE], "", 0).await;
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(true);
        let review = fixture
            .run_with(&mut cancelled, Duration::from_secs(5))
            .await;

        assert_eq!(review, CodeRabbitReview::default());
        assert_eq!(fixture.read("pid"), "");
    }

    #[tokio::test]
    async fn dropping_the_run_kills_the_cli() {
        let fixture = Fixture::install("exec sleep 300").await;
        let (_cancel, mut cancelled) = tokio::sync::watch::channel(false);
        let pid = {
            let run = fixture.run_with(&mut cancelled, Duration::from_secs(60));
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => panic!("the fixture never exits"),
                pid = fixture.pid() => pid,
            }
        };

        for _ in 0..400 {
            if !is_running(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the dropped run left the CLI running");
    }
}
