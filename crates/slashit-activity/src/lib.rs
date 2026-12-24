// SPDX-License-Identifier: MPL-2.0
//! What happened to a task, in the order it happened.
//!
//! A task's timeline is assembled from two kinds of source, and never from
//! anything else:
//!
//! - facts the task record already keeps durably for its own reasons -- when
//!   it was created, and every Human Review decision with its time and
//!   feedback. These are read, never copied, so the timeline cannot disagree
//!   with the record that decides what the task does next.
//! - milestones nothing else keeps: runs starting and ending, AI reviews and
//!   their fixes, pull request delivery, a person moving the task. The
//!   backend appends an [`Entry`] for each in the same durable write as the
//!   transition it describes, so a milestone is on the timeline exactly when
//!   the transition is on disk.
//!
//! The timeline is history first, but a few readers derive an operational
//! answer from it because nothing else records it: the next run and review
//! number ([`next_run`], [`next_review`]), whether a person completed the task
//! locally ([`completed_locally`]), once-only milestones ([`record`]), and the
//! backend's recovery and new-attempt checks that look for a recorded run or
//! authorization. Those answers are only right while the milestones they read
//! are still present, so a milestone is never evicted to make room; only
//! disposable tool rows are. The task's status, phase and review record still
//! decide what a task may do next.
//!
//! Raw agent output is never an entry. The one kind of agent activity kept is
//! a tool call, reduced by the backend to the tool's name and a short detail
//! (a command's first line, a path relative to the task's checkout), with
//! repeats compacted and each run's share capped. Every detail and reason is
//! [`sanitize`]d on the way in.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

mod sanitize;
pub use sanitize::{redact, sanitize, MASK};

/// The most entries one task keeps before its tool rows are dropped, oldest
/// first. Milestones are never dropped, so a task with more than this many of
/// them keeps them all: the count grows with runs, reviews and moves, about
/// five milestones and 3 KB per run, not with tool use.
pub const MAX_ENTRIES: usize = 200;

/// The most distinct tool-call entries one run keeps. Further calls are
/// counted in a single [`Kind::ToolsOmitted`] entry for the run.
pub const MAX_TOOL_ENTRIES_PER_RUN: usize = 20;

/// The longest reason (a failure, an AI review that could not run) an entry
/// keeps, in characters. The full text stays where it always was, on the
/// task's error or review record.
pub const MAX_REASON_CHARS: usize = 300;

/// The longest detail a tool call keeps, in characters.
pub const MAX_DETAIL_CHARS: usize = 120;

/// The longest semantic result a run keeps, in characters, after redaction.
/// A provider answer longer than this is cut and recorded as
/// [`RunResult::Truncated`].
pub const MAX_RESULT_CHARS: usize = 4_000;

/// A task's column, as the timeline names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Backlog,
    Queue,
    InProgress,
    AiReview,
    HumanReview,
    Done,
    PrCreated,
    Error,
}

impl Column {
    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::Queue => "Queue",
            Self::InProgress => "In Progress",
            Self::AiReview => "AI Review",
            Self::HumanReview => "Human Review",
            Self::Done => "Done",
            Self::PrCreated => "PR Created",
            Self::Error => "Failed",
        }
    }
}

/// One recorded milestone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Position in the task's history, starting at 1 and never reused, so two
    /// entries recorded at the same instant still have a fixed order.
    pub seq: u32,
    pub at: DateTime<Utc>,
    pub kind: Kind,
}

/// The semantic answer a coding run's provider gave as its final result, as
/// the run's timeline keeps it. Only the provider's own final result text
/// qualifies; streamed messages, tool calls and transcripts never do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunResult {
    /// The provider's final result, redacted, within [`MAX_RESULT_CHARS`].
    /// Whitespace runs, line breaks included, are kept as single spaces.
    Available { text: String },
    /// The provider's final result exceeded [`MAX_RESULT_CHARS`]. `text` is
    /// its redacted start; `original_chars` is the full length it had.
    Truncated { text: String, original_chars: u32 },
    /// The run had no authoritative result: the provider finished without
    /// one, or the run's outcome was recovered without it. This is not a
    /// failure of the run's work.
    Unavailable { reason: String },
}

impl RunResult {
    /// The result of a run from its provider's final answer. `Err` is why
    /// there was none. The text is redacted and bounded here, so nothing
    /// longer than [`MAX_RESULT_CHARS`] is ever stored.
    pub fn from_provider(answer: Result<String, String>) -> Self {
        match answer {
            Ok(text) => {
                let original = text.chars().count();
                Self::stored(&text, (original > MAX_RESULT_CHARS).then_some(original))
            }
            Err(reason) => Self::Unavailable {
                reason: one_line(&reason, MAX_REASON_CHARS),
            },
        }
    }

    /// Redacted text within the storage limit. `truncated_from` is the length
    /// the authoritative text had when it was longer than the limit.
    fn stored(text: &str, truncated_from: Option<usize>) -> Self {
        let redacted = redact(text);
        let redacted_chars = redacted.chars().count();
        match truncated_from {
            None if redacted_chars <= MAX_RESULT_CHARS => Self::Available { text: redacted },
            _ => Self::Truncated {
                text: redacted
                    .chars()
                    .take(MAX_RESULT_CHARS)
                    .collect::<String>()
                    .trim_end()
                    .to_string(),
                original_chars: u32::try_from(truncated_from.unwrap_or(redacted_chars))
                    .unwrap_or(u32::MAX),
            },
        }
    }

    /// This result, redacted and bounded as [`Self::from_provider`] bounds
    /// one. Applied to every result on its way into the timeline.
    fn sanitized(&self) -> Self {
        match self {
            Self::Available { text } => Self::stored(text, None),
            Self::Truncated {
                text,
                original_chars,
            } => Self::stored(
                text,
                Some(usize::try_from(*original_chars).unwrap_or(usize::MAX)),
            ),
            Self::Unavailable { reason } => Self::Unavailable {
                reason: one_line(reason, MAX_REASON_CHARS),
            },
        }
    }
}

/// What happened. `run` numbers a task's coding runs and `review` its AI
/// reviews, each starting at 1, so a retry or a second review cycle reads as
/// a new one rather than a repeat of the last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Kind {
    /// A person moved the task: Start, Retry, Add to Queue, a drag, Move to,
    /// or a close. Also written when a task reaches Done by any route.
    Moved {
        from: Column,
        to: Column,
    },
    /// A coding run began. `addressing_feedback` is whether it started with
    /// Human Review change requests to answer.
    RunStarted {
        run: u32,
        #[serde(default)]
        addressing_feedback: bool,
    },
    /// The agent called a tool, `count` times in a row with the same detail.
    ToolUsed {
        run: u32,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default = "one")]
        count: u32,
    },
    /// Tool calls in `run` past [`MAX_TOOL_ENTRIES_PER_RUN`].
    ToolsOmitted {
        run: u32,
        count: u32,
    },
    /// The run finished and its work was committed.
    RunCompleted {
        run: u32,
    },
    /// What the provider said as its final result for run `run`. Recorded in
    /// the same lifecycle write as that run's [`Kind::RunCompleted`], and
    /// only for a run that completed; a run recorded before this kind existed
    /// has none.
    RunResult {
        run: u32,
        result: RunResult,
    },
    /// A coding Worker outcome could not be safely attributed or transitioned.
    RecoveryRequired {
        run: Option<u32>,
        reason: String,
    },
    /// A person authorized a new coding attempt on the checkout of the
    /// recovered run `run`. The attempt's own start is a separate `RunStarted`
    /// entry, so the decision and the launch can each be seen on their own.
    NewAttemptAuthorized {
        run: u32,
    },
    /// The run failed, or with `run: None`, the task failed before a run
    /// could start.
    RunFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u32>,
        reason: String,
    },
    /// A person stopped the task while it was in `from`.
    Stopped {
        from: Column,
    },
    /// SlashIt started with the task left in `from` by an earlier session --
    /// running, or waiting to run or be reviewed -- and put it back in the
    /// queue. Says nothing about whether a run had begun.
    Interrupted {
        from: Column,
    },
    AiReviewStarted {
        review: u32,
    },
    AiReviewApproved {
        review: u32,
    },
    /// The reviewer asked for changes; `issues` is how many it listed.
    AiReviewChangesRequested {
        review: u32,
        issues: u32,
    },
    /// The review could not produce a verdict: the reviewer failed, or the
    /// changes it was to review could not be read.
    AiReviewFailed {
        review: u32,
        reason: String,
    },
    /// No AI review ran for these changes.
    AiReviewSkipped {
        review: u32,
        reason: String,
    },
    /// The CodeRabbit part of an AI review did not complete: it could not
    /// run, failed, or its output could not be read. It says nothing about the
    /// reviewer's verdict.
    CoderabbitReviewFailed {
        review: u32,
        reason: String,
    },
    AiFixStarted {
        review: u32,
    },
    AiFixApplied {
        review: u32,
    },
    /// The fix agent finished without changing any file.
    AiFixUnchanged {
        review: u32,
    },
    AiFixFailed {
        review: u32,
        reason: String,
    },
    /// A run carried the task into Human Review; `arrival` is the Human
    /// Review record's arrival count after it did.
    ReadyForReview {
        arrival: u32,
    },
    /// Opening the pull request for approved changes failed.
    DeliveryFailed {
        reason: String,
    },
    /// A pull request was recorded on the task: one SlashIt opened, or an
    /// open one it found for the task's branch.
    PrLinked {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<u32>,
    },
    PrMerged {
        number: u32,
    },
    PrClosed {
        number: u32,
    },
    /// A person confirmed that no pull request exists for `branch` and
    /// discarded the record of a request to open one (made for `commit` at
    /// `started_at`) whose outcome SlashIt never learned. It is the person's
    /// decision, taken after checking GitHub themselves; GitHub did not prove
    /// it, and nothing was sent to GitHub by it.
    PrCreateUnconfirmedDiscarded {
        branch: String,
        commit: String,
        started_at: DateTime<Utc>,
    },
    /// A person completed approved changes locally: the task is Done, its
    /// Task Checkout is gone, and its branch was neither merged nor pushed.
    ///
    /// Empty braces rather than a unit variant: serde ignores extra keys on a
    /// unit variant of an internally tagged enum even under
    /// `deny_unknown_fields`, and an entry carrying one must not load.
    CompletedLocally {},
    /// A person integrated approved changes into a local branch. The Task's
    /// branch was kept, and nothing was pushed. `commit` is the commit the
    /// target branch was advanced to, `strategy` how (`fast_forward`,
    /// `merge_commit`, or `already_contained` when the target already held
    /// the work and nothing moved).
    IntegratedLocally {
        target: String,
        strategy: String,
        commit: String,
    },
    /// A person reconciled a pull request GitHub reports merged whose merged
    /// head is not the approved commit (a Rule D hold, or a historical merge
    /// recorded before Rule D). SlashIt verified, at the time, that the merge
    /// commit holds the approved commit's content on every one of the `paths`
    /// paths it changed and that the Task kept no other work. The approval
    /// and publication records were not changed by it.
    MergedDeliveryReconciled {
        number: u32,
        merged_head: String,
        merge_commit: String,
        approved_commit: String,
        paths: u32,
    },
    /// A person closed the Task because its pull request was closed without
    /// being merged. Nothing was delivered: this is a recorded decision, not
    /// a completion. `branch_tip` is the commit the Task branch kept, so the
    /// work can still be recovered from it; `superseded_by` names the pull
    /// request that replaced it, when the person gave one.
    ClosedWithoutDelivery {
        number: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_tip: Option<String>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        superseded_by: Option<String>,
    },
    /// A person acknowledged a merged pull request whose approved work
    /// evolved before it merged. Unlike [`Kind::MergedDeliveryReconciled`],
    /// the approved content is not wholly in the merge: `differing_paths`
    /// paths differ between the approved commit and the merged head, and the
    /// person saw and acknowledged them. Approval and publication history are
    /// kept.
    MergedDeliveryAcknowledged {
        number: u32,
        merged_head: String,
        merge_commit: String,
        approved_commit: String,
        /// `None` when the Task had no publication record (a historical
        /// delivery), so no local publication evidence existed.
        #[serde(default)]
        published_commit: Option<String>,
        differing_paths: u32,
        /// The functional assessment the person was shown: its content hash
        /// and author, or `none`. Information only, never an authorization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assessment: Option<String>,
        /// The warning shown with it, if there was one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reservation: Option<String>,
    },
    /// A person cancelled the Task. Nothing was delivered. `branch_tip` is
    /// the commit the Task branch kept, when it has one.
    Cancelled {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_tip: Option<String>,
    },
    /// A person closed the Task because other work replaced it. Nothing
    /// here was delivered; `superseded_by` names the replacement when given.
    Superseded {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_tip: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        superseded_by: Option<String>,
    },
}

fn one() -> u32 {
    1
}

impl Kind {
    /// What makes this milestone the same one if it is recorded again, for
    /// kinds that can only happen once: a run ends once, a pull request is
    /// linked once. `None` for kinds that truthfully repeat, such as a person
    /// retrying or a delivery failing again.
    fn identity(&self) -> Option<Identity<'_>> {
        Some(match self {
            Self::RunStarted { run, .. } => Identity::RunStarted(*run),
            Self::RunResult { run, .. } => Identity::RunResult(*run),
            Self::RunCompleted { run } | Self::RunFailed { run: Some(run), .. } => {
                Identity::RunEnded(*run)
            }
            Self::RecoveryRequired { run: Some(run), .. } => Identity::RecoveryRequired(*run),
            Self::AiReviewStarted { review } => Identity::ReviewStarted(*review),
            Self::AiReviewApproved { review }
            | Self::AiReviewChangesRequested { review, .. }
            | Self::AiReviewFailed { review, .. }
            | Self::AiReviewSkipped { review, .. } => Identity::ReviewVerdict(*review),
            Self::CoderabbitReviewFailed { review, .. } => Identity::CoderabbitFailed(*review),
            Self::AiFixStarted { review } => Identity::FixStarted(*review),
            Self::AiFixApplied { review }
            | Self::AiFixUnchanged { review }
            | Self::AiFixFailed { review, .. } => Identity::FixEnded(*review),
            Self::ReadyForReview { arrival } => Identity::Arrival(*arrival),
            Self::PrLinked { url, .. } => Identity::PrLinked(url),
            Self::PrMerged { number } => Identity::PrMerged(*number),
            Self::PrClosed { number } => Identity::PrClosed(*number),
            Self::CompletedLocally {} => Identity::CompletedLocally,
            Self::IntegratedLocally { commit, .. } => Identity::IntegratedLocally(commit),
            Self::MergedDeliveryReconciled { number, .. } => Identity::MergedDeliveryReconciled(*number),
            Self::ClosedWithoutDelivery { number, .. } => Identity::ClosedWithoutDelivery(*number),
            Self::MergedDeliveryAcknowledged { number, .. } => {
                Identity::MergedDeliveryAcknowledged(*number)
            }
            Self::Cancelled { .. } | Self::Superseded { .. } => Identity::Disposition,
            Self::Moved { .. }
            | Self::ToolUsed { .. }
            | Self::ToolsOmitted { .. }
            | Self::RunFailed { run: None, .. }
            | Self::RecoveryRequired { run: None, .. }
            | Self::NewAttemptAuthorized { .. }
            | Self::Stopped { .. }
            | Self::Interrupted { .. }
            | Self::DeliveryFailed { .. }
            | Self::PrCreateUnconfirmedDiscarded { .. } => return None,
        })
    }

    fn is_tool(&self) -> bool {
        matches!(self, Self::ToolUsed { .. } | Self::ToolsOmitted { .. })
    }
}

#[derive(PartialEq, Eq)]
enum Identity<'a> {
    RunStarted(u32),
    RunEnded(u32),
    RunResult(u32),
    RecoveryRequired(u32),
    ReviewStarted(u32),
    ReviewVerdict(u32),
    CoderabbitFailed(u32),
    FixStarted(u32),
    FixEnded(u32),
    Arrival(u32),
    PrLinked(&'a str),
    PrMerged(u32),
    PrClosed(u32),
    CompletedLocally,
    IntegratedLocally(&'a str),
    MergedDeliveryReconciled(u32),
    ClosedWithoutDelivery(u32),
    MergedDeliveryAcknowledged(u32),
    Disposition,
}

/// Append `kind` at `at`, unless it is a once-only milestone already
/// recorded. Returns whether anything was added.
///
/// Reasons, tool details and pull request URLs are [`sanitize`]d here, and
/// reasons cut to one bounded line, so no caller can store a credential or a
/// transcript by passing one in.
pub fn record(entries: &mut Vec<Entry>, at: DateTime<Utc>, mut kind: Kind) -> bool {
    sanitize_text(&mut kind);
    if let Some(identity) = kind.identity() {
        if entries
            .iter()
            .any(|e| e.kind.identity().as_ref() == Some(&identity))
        {
            return false;
        }
    }
    push(entries, at, kind);
    true
}

/// Record one tool call in `run`: a repeat of the run's last call (same tool,
/// same detail) adds to its count, and calls past the run's cap are counted
/// rather than listed. The detail is [`sanitize`]d first.
pub fn record_tool(
    entries: &mut Vec<Entry>,
    at: DateTime<Utc>,
    run: u32,
    tool: &str,
    detail: Option<&str>,
) {
    let detail = detail
        .map(|d| sanitize(d, MAX_DETAIL_CHARS))
        .filter(|d| !d.is_empty());
    let detail = detail.as_deref();
    let last_tool = entries.iter_mut().rev().find(|e| match &e.kind {
        Kind::ToolUsed { run: r, .. } => *r == run,
        _ => false,
    });
    if let Some(Entry {
        kind:
            Kind::ToolUsed {
                tool: t,
                detail: d,
                count,
                ..
            },
        ..
    }) = last_tool
    {
        if t == tool && d.as_deref() == detail {
            *count = count.saturating_add(1);
            return;
        }
    }
    let listed = entries
        .iter()
        .filter(|e| matches!(&e.kind, Kind::ToolUsed { run: r, .. } if *r == run))
        .count();
    if listed >= MAX_TOOL_ENTRIES_PER_RUN {
        let omitted = entries.iter_mut().find_map(|e| match &mut e.kind {
            Kind::ToolsOmitted { run: r, count } if *r == run => Some(count),
            _ => None,
        });
        match omitted {
            Some(count) => *count = count.saturating_add(1),
            None => push(entries, at, Kind::ToolsOmitted { run, count: 1 }),
        }
        return;
    }
    push(
        entries,
        at,
        Kind::ToolUsed {
            run,
            tool: tool.to_string(),
            detail: detail.map(str::to_string),
            count: 1,
        },
    );
}

/// Append entries recorded elsewhere -- a run's tool calls, buffered until
/// the run ends -- keeping their times and giving them the next positions.
/// Their text is [`sanitize`]d again, and once-only milestones among them are
/// skipped if already recorded.
pub fn append(entries: &mut Vec<Entry>, recorded: Vec<Entry>) {
    for mut entry in recorded {
        if entry.kind.is_tool() {
            sanitize_text(&mut entry.kind);
            push(entries, entry.at, entry.kind);
        } else {
            record(entries, entry.at, entry.kind);
        }
    }
}

fn push(entries: &mut Vec<Entry>, at: DateTime<Utc>, kind: Kind) {
    let seq = entries
        .iter()
        .map(|e| e.seq)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    entries.push(Entry { seq, at, kind });
    while entries.len() > MAX_ENTRIES {
        let Some(oldest) = entries.iter().position(|e| e.kind.is_tool()) else {
            break;
        };
        entries.remove(oldest);
    }
}

/// Every piece of free text `kind` carries, [`sanitize`]d.
fn sanitize_text(kind: &mut Kind) {
    match kind {
        Kind::RunFailed { reason, .. }
        | Kind::AiReviewFailed { reason, .. }
        | Kind::AiReviewSkipped { reason, .. }
        | Kind::CoderabbitReviewFailed { reason, .. }
        | Kind::AiFixFailed { reason, .. }
        | Kind::DeliveryFailed { reason }
        | Kind::RecoveryRequired { reason, .. } => *reason = sanitize(reason, MAX_REASON_CHARS),
        Kind::ToolUsed {
            detail: Some(detail),
            ..
        } => *detail = sanitize(detail, MAX_DETAIL_CHARS),
        Kind::PrLinked { url, .. } => *url = redact(url),
        Kind::ClosedWithoutDelivery {
            reason,
            superseded_by,
            ..
        }
        | Kind::Superseded {
            reason,
            superseded_by,
            ..
        } => {
            *reason = sanitize(reason, MAX_REASON_CHARS);
            if let Some(url) = superseded_by {
                *url = sanitize(url, MAX_DETAIL_CHARS);
            }
        }
        Kind::Cancelled { reason, .. } => *reason = sanitize(reason, MAX_REASON_CHARS),
        Kind::RunResult { result, .. } => *result = result.sanitized(),
        _ => {}
    }
}

/// `text` as one line of at most `max` characters: whitespace runs, line
/// breaks included, become one space, and a cut is marked with an ellipsis.
pub fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max {
        return joined;
    }
    let mut cut: String = joined.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Whether a person completed the task locally: approved changes finished
/// without a pull request, and never merged by SlashIt.
pub fn completed_locally(entries: &[Entry]) -> bool {
    entries.iter().any(|e| e.kind == Kind::CompletedLocally {})
}

/// Whether a person closed the task without delivery: its pull request was
/// closed unmerged and nothing it holds was integrated by it.
pub fn closed_without_delivery(entries: &[Entry]) -> bool {
    entries
        .iter()
        .any(|e| matches!(e.kind, Kind::ClosedWithoutDelivery { .. }))
}

/// Whether a person closed the task without it delivering anything: a
/// closed-unmerged pull request, a cancellation or a supersession. Such a
/// task never satisfies a dependency that needs its work.
pub fn closed_without_success(entries: &[Entry]) -> bool {
    entries.iter().any(|e| {
        matches!(
            e.kind,
            Kind::ClosedWithoutDelivery { .. } | Kind::Cancelled { .. } | Kind::Superseded { .. }
        )
    })
}

/// The number the next coding run gets: one past any run recorded. Milestones
/// are never evicted, so the highest number is always still present.
pub fn next_run(entries: &[Entry]) -> u32 {
    entries
        .iter()
        .filter_map(|e| match e.kind {
            Kind::RunStarted { run, .. }
            | Kind::RunCompleted { run }
            | Kind::RunResult { run, .. }
            | Kind::RunFailed { run: Some(run), .. }
            | Kind::ToolUsed { run, .. }
            | Kind::ToolsOmitted { run, .. } => Some(run),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// The number the next AI review gets: one past any review recorded, begun,
/// skipped or decided, so a review that was skipped without starting still
/// has its number.
pub fn next_review(entries: &[Entry]) -> u32 {
    entries
        .iter()
        .filter_map(|e| match e.kind {
            Kind::AiReviewStarted { review }
            | Kind::AiReviewApproved { review }
            | Kind::AiReviewChangesRequested { review, .. }
            | Kind::AiReviewFailed { review, .. }
            | Kind::AiReviewSkipped { review, .. }
            | Kind::CoderabbitReviewFailed { review, .. }
            | Kind::AiFixStarted { review }
            | Kind::AiFixApplied { review }
            | Kind::AiFixUnchanged { review }
            | Kind::AiFixFailed { review, .. } => Some(review),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Why the latest run ended in Human Review with no AI verdict, when its
/// record says so. Only the current run counts: an earlier run's outcome
/// describes other changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoVerdict<'a> {
    /// No review ran; the reason is the one recorded at the skip.
    Skipped(&'a str),
    /// A review was attempted and produced no verdict.
    Failed(&'a str),
}

/// The no-verdict outcome of the current Human Review arrival, read from its
/// own entries, or `None` when the arrival recorded no skip or failure, or
/// reached a verdict.
///
/// A run records its skip or failure before the `ReadyForReview` that carries
/// it into Human Review, so an outcome belongs to the first arrival marker
/// after it. Reading stops at the marker before that one: an arrival reached
/// without a run (a reopen, or a manual move) does not inherit an earlier
/// run's failure, which stays in the history only.
pub fn no_verdict(entries: &[Entry]) -> Option<NoVerdict<'_>> {
    let mut arrivals_seen = 0;
    for entry in entries.iter().rev() {
        match &entry.kind {
            Kind::AiReviewSkipped { reason, .. } => return Some(NoVerdict::Skipped(reason)),
            Kind::AiReviewFailed { reason, .. } => return Some(NoVerdict::Failed(reason)),
            Kind::AiReviewApproved { .. }
            | Kind::AiReviewChangesRequested { .. }
            | Kind::RunStarted { .. } => return None,
            Kind::ReadyForReview { .. } => {
                arrivals_seen += 1;
                if arrivals_seen == 2 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// Read a task's entries leniently: an entry this version does not
/// understand -- one a newer SlashIt wrote, or one with a field this version
/// does not declare -- is skipped instead of failing the whole task, and a
/// missing list is empty. For readers that only display a task, such as the
/// frontend's copy, which is never written back: a skipped entry would be
/// gone after the next save, so the backend's Task board does not use this
/// and refuses such an entry instead. For
/// `#[serde(default, deserialize_with = "slashit_activity::lenient")]`.
pub fn lenient<'de, D>(deserializer: D) -> Result<Vec<Entry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Maybe {
        Known(Entry),
        Unknown(serde::de::IgnoredAny),
    }
    let items: Vec<Maybe> = Vec::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .filter_map(|m| match m {
            Maybe::Known(entry) => Some(entry),
            Maybe::Unknown(_) => None,
        })
        .collect())
}

/// A Human Review decision, as the task's review record keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision<'a> {
    pub sequence: u32,
    pub at: DateTime<Utc>,
    pub approved: bool,
    pub feedback: Option<&'a str>,
}

/// One line of the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row<'a> {
    Created,
    Decision {
        approved: bool,
        feedback: Option<&'a str>,
    },
    Recorded(&'a Kind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item<'a> {
    pub at: DateTime<Utc>,
    pub row: Row<'a>,
    /// Where the row came from and its position there. Orders rows recorded
    /// at the same instant; see [`timeline`].
    order: (u8, u32),
}

/// How a row reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Good,
    Bad,
    /// Waiting on the user.
    Attention,
    /// A tool call: detail, not a milestone.
    Quiet,
}

/// A task's timeline, oldest first.
///
/// Ordered by time, then, for rows at the same instant, creation first, then
/// recorded entries by `seq`, then decisions by `sequence`. Every key is
/// stored, so the order is the same on every read and after every restart.
pub fn timeline<'a>(
    created_at: DateTime<Utc>,
    decisions: impl IntoIterator<Item = Decision<'a>>,
    entries: &'a [Entry],
) -> Vec<Item<'a>> {
    let mut items = vec![Item {
        at: created_at,
        row: Row::Created,
        order: (0, 0),
    }];
    items.extend(entries.iter().map(|e| Item {
        at: e.at,
        row: Row::Recorded(&e.kind),
        order: (1, e.seq),
    }));
    items.extend(decisions.into_iter().map(|d| Item {
        at: d.at,
        row: Row::Decision {
            approved: d.approved,
            feedback: d.feedback,
        },
        order: (2, d.sequence),
    }));
    items.sort_by_key(|item| (item.at, item.order));
    items
}

impl Item<'_> {
    /// The line a person reads.
    pub fn title(&self) -> String {
        match &self.row {
            Row::Created => "Task created".to_string(),
            Row::Decision { approved: true, .. } => "You approved the changes".to_string(),
            Row::Decision {
                approved: false, ..
            } => "You requested changes".to_string(),
            Row::Recorded(kind) => kind_title(kind),
        }
    }

    /// A second line, when there is more to say.
    pub fn detail(&self) -> Option<String> {
        match &self.row {
            Row::Created => None,
            Row::Decision { feedback, .. } => feedback.map(str::to_string),
            Row::Recorded(kind) => kind_detail(kind),
        }
    }

    pub fn tone(&self) -> Tone {
        match &self.row {
            Row::Created => Tone::Neutral,
            Row::Decision { approved: true, .. } => Tone::Good,
            Row::Decision {
                approved: false, ..
            } => Tone::Neutral,
            Row::Recorded(kind) => match kind {
                Kind::ToolUsed { .. } | Kind::ToolsOmitted { .. } => Tone::Quiet,
                Kind::RunFailed { .. }
                | Kind::AiReviewFailed { .. }
                | Kind::CoderabbitReviewFailed { .. }
                | Kind::AiFixFailed { .. }
                | Kind::DeliveryFailed { .. }
                | Kind::RecoveryRequired { .. }
                | Kind::PrClosed { .. } => Tone::Bad,
                Kind::ClosedWithoutDelivery { .. }
                | Kind::Cancelled { .. }
                | Kind::Superseded { .. } => Tone::Neutral,
                Kind::RunCompleted { .. }
                | Kind::AiReviewApproved { .. }
                | Kind::AiFixApplied { .. }
                | Kind::PrLinked { .. }
                | Kind::PrMerged { .. }
                | Kind::CompletedLocally {}
                | Kind::IntegratedLocally { .. }
                | Kind::MergedDeliveryReconciled { .. }
                | Kind::MergedDeliveryAcknowledged { .. } => Tone::Good,
                Kind::ReadyForReview { .. } => Tone::Attention,
                Kind::Moved {
                    to: Column::Done, ..
                } => Tone::Good,
                _ => Tone::Neutral,
            },
        }
    }

    /// Whether this row is a tool call rather than a milestone.
    pub fn is_tool(&self) -> bool {
        matches!(self.row, Row::Recorded(kind) if kind.is_tool())
    }

    /// The run and the semantic result it recorded, when this row is one.
    pub fn run_result(&self) -> Option<(u32, &RunResult)> {
        match self.row {
            Row::Recorded(Kind::RunResult { run, result }) => Some((*run, result)),
            _ => None,
        }
    }

    /// A key that names this row and no other in the task's timeline, and
    /// stays the same as more rows are added.
    pub fn key(&self) -> String {
        match self.order {
            (0, _) => "created".to_string(),
            (1, seq) => format!("entry-{seq}"),
            (_, sequence) => format!("decision-{sequence}"),
        }
    }

    /// What kind of row this is, as the stored entry names it: `created`,
    /// `approved`, `changes_requested`, or an entry's `type`.
    pub fn kind_name(&self) -> &'static str {
        match &self.row {
            Row::Created => "created",
            Row::Decision { approved: true, .. } => "approved",
            Row::Decision {
                approved: false, ..
            } => "changes_requested",
            Row::Recorded(kind) => match kind {
                Kind::Moved { .. } => "moved",
                Kind::RunStarted { .. } => "run_started",
                Kind::NewAttemptAuthorized { .. } => "new_attempt_authorized",
                Kind::ToolUsed { .. } => "tool_used",
                Kind::ToolsOmitted { .. } => "tools_omitted",
                Kind::RunCompleted { .. } => "run_completed",
                Kind::RunResult { .. } => "run_result",
                Kind::RecoveryRequired { .. } => "recovery_required",
                Kind::RunFailed { .. } => "run_failed",
                Kind::Stopped { .. } => "stopped",
                Kind::Interrupted { .. } => "interrupted",
                Kind::AiReviewStarted { .. } => "ai_review_started",
                Kind::AiReviewApproved { .. } => "ai_review_approved",
                Kind::AiReviewChangesRequested { .. } => "ai_review_changes_requested",
                Kind::AiReviewFailed { .. } => "ai_review_failed",
                Kind::AiReviewSkipped { .. } => "ai_review_skipped",
                Kind::CoderabbitReviewFailed { .. } => "coderabbit_review_failed",
                Kind::AiFixStarted { .. } => "ai_fix_started",
                Kind::AiFixApplied { .. } => "ai_fix_applied",
                Kind::AiFixUnchanged { .. } => "ai_fix_unchanged",
                Kind::AiFixFailed { .. } => "ai_fix_failed",
                Kind::ReadyForReview { .. } => "ready_for_review",
                Kind::DeliveryFailed { .. } => "delivery_failed",
                Kind::PrLinked { .. } => "pr_linked",
                Kind::PrMerged { .. } => "pr_merged",
                Kind::PrClosed { .. } => "pr_closed",
                Kind::CompletedLocally {} => "completed_locally",
                Kind::IntegratedLocally { .. } => "integrated_locally",
                Kind::PrCreateUnconfirmedDiscarded { .. } => "pr_create_unconfirmed_discarded",
                Kind::MergedDeliveryReconciled { .. } => "merged_delivery_reconciled",
                Kind::ClosedWithoutDelivery { .. } => "closed_without_delivery",
                Kind::MergedDeliveryAcknowledged { .. } => "merged_delivery_acknowledged",
                Kind::Cancelled { .. } => "cancelled",
                Kind::Superseded { .. } => "superseded",
            },
        }
    }
}

fn nth(label: &str, n: u32) -> String {
    if n > 1 {
        format!("{label} (attempt {n})")
    } else {
        label.to_string()
    }
}

fn kind_title(kind: &Kind) -> String {
    match kind {
        Kind::Moved {
            from: Column::Error,
            to: Column::Queue,
        } => "Retried".to_string(),
        Kind::Moved {
            from: Column::Backlog,
            to: Column::Queue,
        } => "Added to the queue".to_string(),
        Kind::Moved {
            to: Column::Done, ..
        } => "Moved to Done".to_string(),
        Kind::Moved { to, .. } => format!("Moved to {}", to.label()),
        Kind::RunStarted {
            addressing_feedback: true,
            ..
        } => "Coding started on your feedback".to_string(),
        Kind::RunStarted { run, .. } => nth("Coding started", *run),
        Kind::ToolUsed { tool, count, .. } if *count > 1 => format!("Used {tool} ×{count}"),
        Kind::ToolUsed { tool, .. } => format!("Used {tool}"),
        Kind::ToolsOmitted { count, .. } => {
            format!(
                "{count} more tool call{}",
                if *count == 1 { "" } else { "s" }
            )
        }
        Kind::RunCompleted { .. } => "Coding finished".to_string(),
        Kind::RunResult {
            run,
            result: RunResult::Unavailable { .. },
        } => nth("Coding result unavailable", *run),
        Kind::RunResult { run, .. } => nth("Coding result recorded", *run),
        Kind::RecoveryRequired { .. } => "Worker recovery required".to_string(),
        Kind::NewAttemptAuthorized { .. } => "New attempt authorized".to_string(),
        Kind::RunFailed { run: Some(_), .. } => "Coding failed".to_string(),
        Kind::RunFailed { run: None, .. } => "Could not start".to_string(),
        Kind::Stopped { from } => format!("Stopped during {}", from.label()),
        Kind::Interrupted { from } => format!(
            "Returned to the queue from {} when SlashIt restarted",
            from.label()
        ),
        Kind::AiReviewStarted { review } => nth("AI review started", *review),
        Kind::AiReviewApproved { .. } => "AI review approved".to_string(),
        Kind::AiReviewChangesRequested { .. } => "AI review requested changes".to_string(),
        Kind::AiReviewFailed { .. } => "AI review failed".to_string(),
        Kind::AiReviewSkipped { .. } => "AI review skipped".to_string(),
        Kind::CoderabbitReviewFailed { .. } => "CodeRabbit review did not complete".to_string(),
        Kind::AiFixStarted { .. } => "Fixing AI review findings".to_string(),
        Kind::AiFixApplied { .. } => "AI review fixes applied".to_string(),
        Kind::AiFixUnchanged { .. } => "Fix agent changed nothing".to_string(),
        Kind::AiFixFailed { .. } => "AI review fixes failed".to_string(),
        Kind::ReadyForReview { .. } => "Ready for your review".to_string(),
        Kind::DeliveryFailed { .. } => "Pull request not created".to_string(),
        Kind::PrLinked { .. } => "Pull request linked".to_string(),
        Kind::PrMerged { .. } => "Pull request merged".to_string(),
        Kind::PrClosed { .. } => "Pull request closed without merge".to_string(),
        Kind::CompletedLocally {} => "Completed locally, not merged".to_string(),
        Kind::IntegratedLocally { target, .. } => format!("Integrated into {target}"),
        Kind::PrCreateUnconfirmedDiscarded { .. } => {
            "You confirmed that no pull request exists".to_string()
        }
        Kind::MergedDeliveryReconciled { .. } => {
            "Merged delivery reconciled from its content".to_string()
        }
        Kind::ClosedWithoutDelivery { .. } => "Closed without delivery".to_string(),
        Kind::MergedDeliveryAcknowledged { .. } => {
            "Merged delivery acknowledged after later changes".to_string()
        }
        Kind::Cancelled { .. } => "Cancelled, nothing delivered".to_string(),
        Kind::Superseded { .. } => "Superseded, nothing delivered".to_string(),
    }
}

fn kind_detail(kind: &Kind) -> Option<String> {
    match kind {
        Kind::ToolUsed { detail, .. } => detail.clone(),
        Kind::RunFailed { reason, .. }
        | Kind::AiReviewFailed { reason, .. }
        | Kind::AiReviewSkipped { reason, .. }
        | Kind::CoderabbitReviewFailed { reason, .. }
        | Kind::AiFixFailed { reason, .. }
        | Kind::DeliveryFailed { reason }
        | Kind::RecoveryRequired { reason, .. } => Some(reason.clone()),
        Kind::AiReviewChangesRequested { issues, .. } if *issues > 0 => Some(format!(
            "{issues} issue{} found",
            if *issues == 1 { "" } else { "s" }
        )),
        Kind::PrLinked {
            number: Some(number),
            ..
        } => Some(format!("#{number}")),
        Kind::PrMerged { number } | Kind::PrClosed { number } => Some(format!("#{number}")),
        Kind::PrCreateUnconfirmedDiscarded {
            branch,
            commit,
            started_at,
        } => {
            let short: String = commit.chars().take(12).collect();
            Some(format!(
                "Discarded the unconfirmed request to open a pull request for {branch} at {short} \
                 (started {}). Your decision, not confirmed by GitHub.",
                started_at.format("%Y-%m-%d %H:%M UTC")
            ))
        }
        Kind::IntegratedLocally {
            strategy, commit, ..
        } => {
            let short: String = commit.chars().take(12).collect();
            Some(format!("{} {short}", strategy.replace('_', " ")))
        }
        Kind::MergedDeliveryReconciled {
            number,
            merged_head,
            merge_commit,
            approved_commit,
            paths,
        } => {
            let short = |c: &str| c.chars().take(12).collect::<String>();
            Some(format!(
                "#{number} merged {} as {}; the approved commit {} is integrated on all {paths} \
                 path{} it changed. Your decision, on verified content.",
                short(merged_head),
                short(merge_commit),
                short(approved_commit),
                if *paths == 1 { "" } else { "s" }
            ))
        }
        Kind::MergedDeliveryAcknowledged {
            number,
            merged_head,
            merge_commit,
            approved_commit,
            published_commit,
            differing_paths,
            assessment,
            reservation,
        } => {
            let short = |c: &str| c.chars().take(12).collect::<String>();
            Some(format!(
                "#{number} merged {} as {}. The approved commit {} and {} \
                 evolved before the merge, which differs on {differing_paths} path{}; you \
                 acknowledged those later changes. Your decision, not an automatic verification.",
                short(merged_head),
                short(merge_commit),
                short(approved_commit),
                match published_commit {
                    Some(p) => format!("published commit {}", short(p)),
                    None => "historical local publication evidence is unavailable, so the work"
                        .to_string(),
                },
                if *differing_paths == 1 { "" } else { "s" }
            ) + &assessment.as_ref().map_or_else(String::new, |shown| {
                format!(" Assessment shown: {shown}.")
            }) + &reservation.as_ref().map_or_else(String::new, |warning| {
                format!(" Warning shown: {warning}.")
            }))
        }
        Kind::Cancelled { reason, branch_tip } | Kind::Superseded { reason, branch_tip, .. } => {
            let mut detail = format!("Nothing was delivered. {reason}");
            if let Kind::Superseded {
                superseded_by: Some(by),
                ..
            } = kind
            {
                detail.push_str(&format!(" Superseded by {by}."));
            }
            if let Some(tip) = branch_tip {
                let short: String = tip.chars().take(12).collect();
                detail.push_str(&format!(" The branch keeps {short}."));
            }
            Some(detail)
        }
        Kind::ClosedWithoutDelivery {
            number,
            branch_tip,
            reason,
            superseded_by,
            ..
        } => {
            let mut detail = format!("#{number} was closed unmerged; nothing was delivered. {reason}");
            if let Some(by) = superseded_by {
                detail.push_str(&format!(" Superseded by {by}."));
            }
            if let Some(tip) = branch_tip {
                let short: String = tip.chars().take(12).collect();
                detail.push_str(&format!(" The branch keeps {short}."));
            }
            Some(detail)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
