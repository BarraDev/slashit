//! Reads the CodeRabbit CLI's `--agent` output for a review of a Task's
//! committed changes, and decides whether that output is a completed review.
//!
//! `--agent` prints one JSON object per line. The events read here are
//! `finding` and `unverified_finding`, `complete`, `error` and
//! `action_required`; every other type is ignored. A review counts as
//! completed only when the CLI exits successfully after a `complete` event
//! whose finding counts match the findings read. Anything else is a failure,
//! never an empty clean result.
//!
//! The event shapes follow CodeRabbit CLI 0.9.7. A live review has not been
//! run against this integration.

use serde::Deserialize;
use std::time::Duration;

/// The CLI documents reviews of up to 15 minutes; past this it is stopped.
pub(crate) const REVIEW_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How much of the CLI's own text a failure reason quotes.
const MAX_QUOTED_CHARS: usize = 200;

/// What one CodeRabbit run produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CodeRabbitReview {
    pub findings: Vec<Finding>,
    /// Why the review did not complete. `None` for a completed review.
    pub failure: Option<String>,
}

impl CodeRabbitReview {
    /// The findings as the fix agent reads them: one `- ISSUE:` line each,
    /// with the comment indented below, so no comment line can pass for
    /// another issue. Empty when there are none.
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
                "- ISSUE: [CodeRabbit {}] {}:{}-{} - {}\n",
                one_line(severity),
                one_line(&finding.file_name),
                finding.start_line,
                finding.end_line,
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

/// What one CodeRabbit run means for its Task. Only `Findings` is acted on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CodeRabbitOutcome {
    /// CodeRabbit is disabled for the Task, so no review ran.
    NotRequested,
    /// The review completed and found nothing.
    Clean,
    /// The review completed with findings, as the fix agent reads them.
    Findings(String),
    /// The review did not complete, so its result is not counted. `partial`
    /// holds the findings read before the failure, which are unconfirmed.
    Failed {
        reason: String,
        partial: Option<String>,
    },
    /// The Task was stopped while the review ran.
    Cancelled,
}

impl CodeRabbitOutcome {
    /// A failed review with no findings read.
    pub(crate) fn failed(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
            partial: None,
        }
    }

    /// The findings the fix agent may act on. A failed review never has any.
    pub(crate) fn actionable_findings(&self) -> Option<&str> {
        match self {
            Self::Findings(text) => Some(text),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Finding {
    pub file_name: String,
    pub start_line: i64,
    pub end_line: i64,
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

/// Interprets one run's output. `success` and `code` describe the exit.
pub(crate) fn parse_agent_output(
    stdout: &str,
    stderr: &str,
    success: bool,
    code: Option<i32>,
) -> CodeRabbitReview {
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
                // Takes precedence over an error beside it: it says what a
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
        Some(exit())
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

/// Why a `complete` event does not stand for a whole review, or `None`.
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

#[cfg(test)]
mod tests {
    use super::*;

    const DONE: &str = r#"{"type":"complete","status":"review_completed","findings":0}"#;

    fn finding(title: &str) -> String {
        format!(
            r#"{{"type":"finding","fileName":"src/a.rs","startLine":3,"endLine":5,"title":"{title}","comment":"first line\nsecond line"}}"#
        )
    }

    #[test]
    fn a_completed_review_returns_its_findings_as_issues() {
        let stdout = format!(
            "{}\n{{\"type\":\"complete\",\"status\":\"review_completed\",\"findings\":1}}\n",
            finding("Unchecked index")
        );
        let review = parse_agent_output(&stdout, "", true, Some(0));
        assert_eq!(review.failure, None);
        assert_eq!(review.findings.len(), 1);
        assert_eq!(
            review.findings_text(),
            "- ISSUE: [CodeRabbit finding] src/a.rs:3-5 - Unchecked index\n  first line\n  second line\n"
        );
    }

    #[test]
    fn a_completed_clean_review_has_no_findings_text() {
        let review = parse_agent_output(&format!("{DONE}\n"), "", true, Some(0));
        assert_eq!(review, CodeRabbitReview::default());
    }

    #[test]
    fn unknown_event_types_are_ignored() {
        let stdout = format!("{{\"type\":\"heartbeat\"}}\n{DONE}\n");
        assert_eq!(parse_agent_output(&stdout, "", true, Some(0)).failure, None);
    }

    #[test]
    fn a_review_without_a_completion_event_is_a_failure() {
        let review = parse_agent_output(&finding("x"), "", true, Some(0));
        assert!(review
            .failure
            .unwrap()
            .contains("without a completion event"));
        assert_eq!(
            review.findings.len(),
            1,
            "findings read before the failure are kept"
        );
    }

    #[test]
    fn a_count_that_does_not_match_the_findings_is_a_failure() {
        let stdout = format!(
            "{}\n{{\"type\":\"complete\",\"status\":\"review_completed\",\"findings\":2}}\n",
            finding("x")
        );
        let reason = parse_agent_output(&stdout, "", true, Some(0))
            .failure
            .unwrap();
        assert!(
            reason.contains("counted 2 findings and 1 were read"),
            "{reason}"
        );
    }

    #[test]
    fn a_nonzero_exit_is_reported_with_its_stderr() {
        let review = parse_agent_output(&format!("{DONE}\n"), "bad option\n", false, Some(3));
        assert_eq!(
            review.failure.as_deref(),
            Some("the CodeRabbit CLI exited with code 3: bad option")
        );
    }

    #[test]
    fn a_reported_error_is_a_failure_even_with_a_zero_exit() {
        let stdout = "{\"type\":\"error\",\"errorType\":\"auth\",\"message\":\"log in\"}\n";
        let reason = parse_agent_output(stdout, "", true, Some(0))
            .failure
            .unwrap();
        assert_eq!(reason, "CodeRabbit reported an error (auth): log in");
    }

    #[test]
    fn a_request_to_spend_credits_is_reported_and_never_accepted() {
        let stdout = "{\"type\":\"action_required\",\"action\":\"rerun_with_use_credits\"}\n";
        let reason = parse_agent_output(stdout, "", true, Some(0))
            .failure
            .unwrap();
        assert!(reason.contains("does not authorize paid usage"), "{reason}");
    }

    #[test]
    fn unreviewed_files_are_a_failure() {
        let stdout = "{\"type\":\"complete\",\"status\":\"review_completed\",\"findings\":0,\"unreviewedFileCount\":2}\n";
        let reason = parse_agent_output(stdout, "", true, Some(0))
            .failure
            .unwrap();
        assert_eq!(reason, "CodeRabbit left 2 file(s) unreviewed");
    }
}
