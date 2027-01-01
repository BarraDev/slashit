// SPDX-License-Identifier: MPL-2.0
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use slashit_attention as attention;
pub use slashit_attention::AttentionReason;
use uuid::Uuid;

pub use slashit_activity::{
    Column as ActivityColumn, Entry as ActivityEntry, Kind as ActivityKind,
};

/// The state recorded on a pull request reference when GitHub was heard to
/// have merged it while the Task was outside the delivery lifecycle. It is
/// information only: no reader treats it as `MERGED`, so it consumes no Rule D
/// delivery evaluation, completes nothing and does not make the merge final.
/// A later real merged reading, judged by Rule D, replaces it.
pub const PR_STATE_MERGE_OBSERVED: &str = "MERGED_OBSERVED";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ref_type", deny_unknown_fields)]
pub enum ExternalRef {
    #[serde(rename = "github_issue")]
    GithubIssue {
        url: String,
        number: u32,
        repo: String,
        state: Option<String>,
    },
    #[serde(rename = "github_pr")]
    GithubPr {
        url: String,
        number: u32,
        repo: String,
        state: Option<String>,
        /// The full commit GitHub reported as this pull request's merge
        /// commit, recorded together with a `MERGED` state. It is what a
        /// dependent Task checks for in its base before it starts. Absent on
        /// a merged reference recorded before it was kept, which a start
        /// refuses until the pull request is refreshed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_commit: Option<String>,
    },
    #[serde(rename = "gitlab_issue")]
    GitlabIssue { url: String },
    #[serde(rename = "jira_ticket")]
    JiraTicket { key: String, project: String },
    #[serde(rename = "linear_ticket")]
    LinearTicket { id: String },
}

/// Durable evidence of the dependency requirements a Task Checkout held when
/// SlashIt admitted it. This is deliberately separate from Worker run and
/// recovery records: neither proves dependency admission.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckoutAdmission {
    /// Version of this serialized record shape.
    pub format_version: u16,
    /// Version of the dependency admission rules that produced the evidence.
    pub policy_version: u16,
    pub task_id: Uuid,
    pub repository_id: Uuid,
    pub branch: String,
    /// A stable commit boundary on the admitted branch. For a newly created
    /// branch this is its starting commit; for a safely requalified adopted
    /// checkout it may be the branch tip observed at requalification. It is
    /// not the Task diff boundary (`Task::base_commit`).
    pub admitted_commit: String,
    /// Exact dependency set observed at admission. An empty vector means the
    /// Task had no dependencies.
    pub dependencies: Vec<DependencyAdmission>,
}

impl CheckoutAdmission {
    pub const FORMAT_VERSION: u16 = 1;
    pub const POLICY_VERSION: u16 = 1;
}

/// The work one dependency required the admitted checkout to contain.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DependencyAdmission {
    pub task_id: Uuid,
    pub requirement: DependencyRequirement,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "commits", rename_all = "snake_case", deny_unknown_fields)]
pub enum DependencyRequirement {
    /// The dependency had no recorded branch and therefore required no work.
    Branchless,
    /// These exact commits were required and verified at admission.
    Commits(Vec<String>),
}

impl ExternalRef {
    pub fn label(&self) -> String {
        match self {
            Self::GithubIssue { number, .. } => format!("#{}", number),
            Self::GithubPr { number, .. } => format!("PR #{}", number),
            Self::GitlabIssue { url } => url
                .rsplit('/')
                .next()
                .map(|n| format!("#{}", n))
                .unwrap_or("Issue".to_string()),
            Self::JiraTicket { key, .. } => key.clone(),
            Self::LinearTicket { id } => id.clone(),
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::GithubIssue { url, .. }
            | Self::GithubPr { url, .. }
            | Self::GitlabIssue { url } => Some(url),
            Self::JiraTicket { .. } | Self::LinearTicket { .. } => None,
        }
    }

    pub fn is_pr(&self) -> bool {
        matches!(self, Self::GithubPr { .. })
    }

    pub fn is_issue(&self) -> bool {
        !self.is_pr()
    }
}

/// A task that can be persisted to TOML files.
/// Tasks are stored per-project in separate files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: Uuid,
    pub project_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    /// The text a person wrote for the public pull request description. Kept
    /// apart from `description`, which is the Worker's internal instruction and
    /// is never published. Absent on records written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_description: Option<String>,
    /// The commit an agent-prepared `pr_description` describes. Present only
    /// while the text is the unedited proposal; a person's edit makes it theirs
    /// and clears it. A description bound to another commit than the one being
    /// published is refused, never published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_description_for: Option<String>,
    pub status: TaskStatus,
    /// The configured model policy: a model identifier, or an empty or
    /// `"default"` value for provider default. Only a person's explicit
    /// configuration changes it. A run's report never does.
    pub model: String,
    /// Which coding Worker runs this Task. A stored Task with no `provider`
    /// runs with Claude. Only a person's explicit choice changes it.
    #[serde(default, skip_serializing_if = "CodingProvider::is_default")]
    pub provider: CodingProvider,
    /// How this Task's coding runs are reviewed. A stored Task with no
    /// `review_mode` is Automatic. Each run keeps the mode it started with on
    /// its [`WorkerHandoff`], so a later change here never redirects a run
    /// that already started.
    #[serde(default, skip_serializing_if = "ReviewMode::is_default")]
    pub review_mode: ReviewMode,
    /// The Claude model the AI Reviewer runs on, as requested. `None` means no
    /// reviewer is configured, so an automatic AI Review does not start:
    /// nothing falls back to the CLI's default model. Each run keeps the value
    /// it started with on its [`WorkerHandoff`]. Reviews run on Claude for
    /// every Worker in this version. See [`parse_reviewer_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    /// The model the provider most recently reported for one of this Task's
    /// runs. It is evidence of what ran, never configuration: approvals,
    /// proposals and launches read `model` only. `None` until a run reports a
    /// model, and for every record written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_observed_model: Option<String>,
    pub planning_mode: bool,
    pub dependencies: Vec<Uuid>,
    /// Per-task git worktree. Renamed from `workspace_id`. The board refuses
    /// unknown keys, so without the alias a pre-rename record would be refused;
    /// with it the legacy key populates this field and is written back under
    /// the new name.
    #[serde(alias = "workspace_id", default)]
    pub worktree_id: Option<Uuid>,
    pub jj_change_id: Option<String>,

    pub category: TaskCategory,
    pub priority: TaskPriority,
    pub complexity: TaskComplexity,
    pub impact: TaskImpact,
    pub security_severity: SecuritySeverity,

    pub phase: TaskPhase,
    pub phase_progress: u8,
    pub overall_progress: u8,
    pub subtasks: Vec<Subtask>,
    pub sequence_number: u32,

    /// Position/order of the task within its column (lower = higher in list)
    #[serde(default)]
    pub position: i32,

    pub github_issue_url: Option<String>,
    pub gitlab_issue_url: Option<String>,
    pub linear_ticket_id: Option<String>,
    #[serde(default)]
    pub jira_issue_key: Option<String>,
    pub pr_url: Option<String>,

    #[serde(default)]
    pub external_refs: Vec<ExternalRef>,

    pub qa_signoff: Option<QaSignoff>,
    /// Decisions made at Human Review. See [`HumanReviewRecord`].
    #[serde(default)]
    pub human_review: HumanReviewRecord,
    pub stuck_since: Option<chrono::DateTime<chrono::Utc>>,

    /// Last error message when task is in Error status
    #[serde(default)]
    pub error_message: Option<String>,

    /// Path to the git worktree for this task (isolates changes per task)
    #[serde(default)]
    pub worktree_path: Option<String>,
    /// Git branch name for this task's worktree
    #[serde(default)]
    pub branch_name: Option<String>,

    /// Versioned evidence of the dependency work this checkout held when it
    /// was admitted. Missing evidence is unknown, never inferred from the
    /// branch, `base_commit`, or Worker activity. Evidence that does not parse
    /// is not unknown: it makes the board unreadable, so it is never trusted
    /// and never dropped by a later write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_admission: Option<CheckoutAdmission>,

    /// The commit the task's worktree started from: the exact commit of the
    /// default branch on `origin`, of the project's local base branch when
    /// there is no remote default (see [`BranchOrigin::LocalBase`]), or of
    /// the parent branch's tip, for a stacked task, resolved once, at the moment the branch is created, and never
    /// re-derived afterward -- a retry reattaches to the same branch and
    /// must keep comparing against the same starting point, not wherever
    /// the branch tip has since moved to. `None` for a task persisted
    /// before this field existed, or one attached to a branch SlashIt
    /// didn't create, including an adopted worktree: there is no reliable
    /// way to recover a boundary for
    /// those after the fact, so their task diff is truthfully "unknown",
    /// never guessed via `merge-base`/`HEAD~1`.
    ///
    /// For a stacked task this is also the fork point: `base_commit..<tip>`
    /// is exactly the task's own commits. It changes only when SlashIt
    /// itself moves the branch onto another base, which today is one
    /// operation: restacking an unpublished stacked branch onto the default
    /// branch after its parent was merged there, before its first pull
    /// request is opened (see `commands::pr::restack_onto_landed_parent`).
    /// That sets it to the exact commit the branch was replayed onto, in the
    /// same durable write that sets [`Self::branch_origin`].
    #[serde(default)]
    pub base_commit: Option<String>,

    /// What the task's branch currently starts from, as far as SlashIt
    /// knows: its ancestry and base as of now, not a history of where it
    /// once started. A pull request for the task is opened against what
    /// this names, not against whatever the task's dependencies look like
    /// by then.
    ///
    /// Recorded when SlashIt creates the branch (or resumes one an
    /// unfinished start left), and never inferred later from mutable task
    /// state such as the task's dependencies or the branch's tip. It changes
    /// afterwards only when SlashIt itself deliberately rewrites the
    /// branch's history onto another base: restacking an unpublished
    /// stacked branch onto the default branch its parent was merged into
    /// turns [`BranchOrigin::Stacked`] into [`BranchOrigin::DefaultBase`],
    /// together with [`Self::base_commit`]. Where the branch started before
    /// that is not kept.
    ///
    /// `None` for a branch created before this field existed, or one SlashIt
    /// reattached without creating it: where those started cannot be
    /// recovered after the fact. `None` too for an ordinary branch created
    /// by a version that could not prove its start was on the default base.
    #[serde(default)]
    pub branch_origin: Option<BranchOrigin>,

    /// A restack of this task's already published branch that has begun and
    /// not finished (see `commands::pr::republish`). `None` when none is
    /// under way, which is what every record written before this field
    /// existed deserializes to.
    ///
    /// While it is set, the pull request on GitHub and the remote branch may
    /// still be what they were before the restack: this record is the only
    /// durable statement that the local branch is ahead of them on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_republish: Option<PendingRepublish>,

    /// The latest recovery of this Task's unapproved, unpublished candidate
    /// onto a verified base, finished or still under way (see
    /// `commands::candidate_recovery`). `None` for a Task never recovered,
    /// which is what every earlier record loads as.
    ///
    /// While the recovery is unfinished this record is the only durable
    /// statement that the branch, the preserved original-candidate reference
    /// and the Task's metadata may disagree on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_recovery: Option<CandidateRecovery>,

    /// An explicit Human disposition that this Task's stacked candidate is
    /// superseded by a verified merged pull request (see
    /// `commands::stack_supersession`). `None` for every earlier record.
    /// It does not claim the Task's own pull request was delivered, does not
    /// change its status, and only lets the parent's existing restack proceed
    /// while the recorded identities still hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_supersession: Option<StackSupersession>,

    /// A pull request SlashIt asked GitHub to open for this task and has not
    /// confirmed either way (see [`UnconfirmedPrCreate`]). `None` when no such
    /// request is outstanding, which is what every earlier record loads as.
    /// It is kept apart from a failure the attempt is known to have had: while
    /// it is set, a pull request may exist that `pr_url` does not name.
    ///
    /// Not [`Self::pr_publication`]: that record is a person's request to
    /// publish one commit to a pull request that already exists, and it names
    /// that pull request. This one is written before there is a pull request
    /// to name, and by a different operation with a different authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_create_unconfirmed: Option<UnconfirmedPrCreate>,

    /// The latest explicit request to publish a commit to this task's pull
    /// request. It is not an approval: see [`super::publication`]. `None`
    /// for a task that was never published this way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_publication: Option<super::publication::PrPublication>,

    /// Stable Rule D verdict for one exact merged PR result. Human-readable
    /// `error_message` is never used as its classification source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_delivery_hold: Option<super::publication::MergedDeliveryHold>,

    /// The latest integration of this task's approved work into a local
    /// branch, finished or still pending. `None` for a task never
    /// integrated by SlashIt, which is what every earlier record loads as.
    /// Whether the task's *current* approved work is integrated is never
    /// answered from this alone; see `commands::integration`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_integration: Option<crate::domain::LocalIntegration>,

    /// A destructive worktree cleanup was started for this task and this
    /// process has not yet durably recorded its outcome.
    ///
    /// Deliberately not a `TaskStatus`: it says nothing about how far the work
    /// got, only that `worktree_path` may name a directory a removal is in the
    /// middle of taking apart. The distinction matters because the two facts
    /// have different lifetimes -- a task can be interrupted mid-cleanup out of
    /// any status -- and because a public status would have to be rendered,
    /// filtered and dragged like the others.
    ///
    /// It exists because nothing else on disk can tell the two cases apart. A
    /// removal deletes the checkout's contents depth-first and takes git's
    /// registration down last, so a crash partway through leaves `status`,
    /// `worktree_path`, the directory and the registration all exactly as a
    /// healthy task's would be. The only remaining difference is which files
    /// inside are already gone, and that is unattributable: an agent that ran
    /// `rm -rf` on its own checkout produces the same shape. Writing the
    /// intent down before the subprocess exists is what makes the interrupted
    /// case observable at all.
    ///
    /// `true` at startup means the recorded worktree is untrusted: see
    /// `app_core::build_state_with_paths`, which quarantines the task rather
    /// than adopting or re-removing it.
    #[serde(default)]
    pub cleanup_in_flight: bool,

    /// Last triage of PR review comments. Cached so reopening the modal does
    /// not re-run the LLM, and so post-apply state survives reloads.
    #[serde(default)]
    pub pr_review_plan: Option<PrReviewPlan>,

    /// Durable record of the PR-level replies this Task's review sent or may
    /// have sent. It is kept apart from `pr_review_plan` because a re-analysis
    /// replaces the plan and must not erase these facts. See
    /// [`super::pr_reply_history`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pr_reply_records: Vec<super::pr_reply_history::PrReplyRecord>,

    /// Milestones nothing else on the record keeps, oldest first: runs, AI
    /// reviews, delivery, moves. Each is appended in the durable write of the
    /// transition it describes. Mostly history, but the next run and review
    /// number, local completion, once-only milestones and the recovery and
    /// new-attempt checks read it, so a milestone is never evicted; only tool
    /// rows are dropped past the cap. See [`slashit_activity`].
    ///
    /// A task written before this existed has none, and its timeline shows
    /// only what the rest of its record proves. An entry of a kind this
    /// version does not know, or with a field it does not know, fails the
    /// load: a skipped entry would be gone after the next save.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<ActivityEntry>,

    /// Durable evidence for the current or most recent coding Worker handoff.
    /// Missing evidence on an older Task is unknown and must never be inferred
    /// from `base_commit` or commit ancestry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_handoff: Option<WorkerHandoff>,

    /// Current-process durability acknowledgement only; always re-proved on
    /// startup, since it is intentionally not serialized.
    #[serde(skip)]
    pub worker_handoff_confirmed: bool,

    /// An AI Review or PR-apply fix attempt whose edits in the Task Checkout
    /// are not settled. Written durably before the fix agent starts and
    /// cleared only when the attempt is known to have left no edits, or when
    /// a person resolves it. While it is present, SlashIt commits nothing into
    /// the checkout and does not remove it. A crash leaves it in place, so its
    /// absence after a restart is proof that no attempt was left unsettled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_fix_residue: Option<ReviewFixResidue>,

    /// A person's authorization to start a new coding attempt after the
    /// recovery of an interrupted run. It is persisted so a restart can see
    /// it, but it authorizes nothing until `new_attempt_confirmed` is set in
    /// this process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_attempt: Option<NewAttemptDecision>,

    /// Current-process durability acknowledgement for `new_attempt` only. It is
    /// never serialized, so a persisted decision is unconfirmed after restart.
    #[serde(skip)]
    pub new_attempt_confirmed: bool,

    /// The instructions a person gave to individual recovery runs, one entry
    /// per run that started with any, oldest first. Each is appended in the
    /// write that records that run's start and is never changed or removed, so
    /// a later recovery adds its own entry and an earlier one is never applied
    /// again. It is run history, not part of the Task's definition: it does not
    /// enter the description, the approval digests or a pull request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuation_instructions: Vec<ContinuationInstructions>,

    /// The coding input a Human approved when the Project Coordinator queued
    /// this Task, bound to the one run that approval may start. The executor
    /// compares it with the Task in the same write that records the run's
    /// start; see [`ApprovedExecution`]. A Task queued any other way has none,
    /// and its absence authorizes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_execution: Option<ApprovedExecution>,

    /// One entry per run whose start consumed an approval binding, written in
    /// the same write that records that start. It outlives the binding, so the
    /// Task can still say which approval authorized each run. Absent in Tasks
    /// saved before it existed, which authorized nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub executed_approvals: Vec<ExecutedApproval>,

    /// What external agents asked a person to approve or authorize, oldest
    /// first, with the decision and the one use of it. See
    /// [`super::agent_request`]. Only the desktop app writes a decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_requests: Vec<super::agent_request::AgentRequest>,

    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Shown on a Task that was refused because it changed after its input was approved.
pub const STALE_APPROVAL_REASON: &str = "This Task was edited after its queue request was approved, so it was not started and nothing was changed. Review it, then move it to Backlog and ask the Coordinator to queue it again, or start it from the board.";

/// The coding input a Human approved for one run of a Task.
///
/// Written in the same write that queues the Task on a Coordinator approval,
/// and ended by the first of: the write that records the run it admits, a
/// failed comparison (which fails the Task closed), or any move of the Task
/// ([`Task::record_move`]). It is scoped to the run `for_run`; a binding left
/// over from another attempt is dropped rather than honored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ApprovedExecution {
    /// The Project action whose approval created this binding.
    pub approval_id: Uuid,
    /// `queue::prompt::task_input_digest` of the input the Human approved.
    pub digest: String,
    /// The number of the run this approval may start.
    pub for_run: u32,
    /// The additional coding request the Human approved, verbatim, when the
    /// approval was an `ExecuteRequest`. Absent for an ordinary queue approval,
    /// whose input is the Task definition alone. It is part of `digest`, so a
    /// request altered after approval fails the comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    /// The existing Task Checkout the approved request runs in, as the Human
    /// was shown it and as approval re-read it. Present only for an approved
    /// request that reuses a checkout. Absent in every older binding, which
    /// therefore never authorizes reuse of a checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<crate::domain::conversation::ExistingCheckoutEvidence>,
}

/// Durable evidence that one run was started under one approval.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutedApproval {
    pub approval_id: Uuid,
    pub run: u32,
    pub digest: String,
    /// The existing Task Checkout this run reused, when the approval named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<crate::domain::conversation::ExistingCheckoutEvidence>,
}

/// Task-owned evidence that binds one coding run to its exact branch state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerHandoff {
    pub task_id: Uuid,
    pub project_id: Uuid,
    #[serde(default)]
    pub repository_id: Option<Uuid>,
    #[serde(default)]
    pub run: Option<u32>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub start_head: Option<String>,
    pub stage: WorkerHandoffStage,
    /// The review mode this run started with. Set once at the run's start
    /// boundary and never changed, so the run's review follows the mode it was
    /// started under. A handoff written before this field existed is Automatic.
    #[serde(default, skip_serializing_if = "ReviewMode::is_default")]
    pub review_mode: ReviewMode,
    /// The AI Reviewer model this run was started with, fixed with
    /// `review_mode` at the run's start boundary. `None` means no reviewer was
    /// configured for the run, including a record written before this field
    /// existed, so an automatic review of that run does not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    /// Set when this record was rebuilt for a run whose own record was lost, so
    /// `review_mode` is not evidence of the mode the run started under. Such a
    /// run is held in Manual review, and no automatic reviewer starts for it,
    /// until a person decides. A record written before this field existed is
    /// proven, so the field defaults to false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_mode_unproven: bool,
    /// The one human decision that resolved this run's recovery, if any. It
    /// lives and dies with the handoff of the run it resolved: the next run
    /// replaces the whole record, and a stale run is refused by its run
    /// ordinal and stage, never by remembering old decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<WorkerResultAcceptance>,
}

/// A person's authorization to start a new coding attempt on the checkout of a
/// run whose recovery is required. It binds exactly what the person inspected:
/// the run, the recovery reason, the branch and its tip, the checkout, the
/// commit observed, and the fingerprint of the uncommitted work that the
/// attempt will build on.
///
/// The recovery reason stands in for a revision number. Recovery is recorded
/// once per run in the activity log, so a second return to recovery for the
/// same run leaves no new entry to point at. Any change that Git can show, and
/// any change to the reason, makes the launch refuse.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NewAttemptDecision {
    /// Client-generated identity of the decision, for idempotent retries.
    pub decision_id: Uuid,
    /// The recovered run this decision is for. A decision for any other run is
    /// stale.
    pub for_run: u32,
    /// The recovery reason the person was shown.
    pub recovery_reason: String,
    pub branch: String,
    pub checkout_path: String,
    /// The commit the recovery evidence had observed, or `None` if it had
    /// observed none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_commit: Option<String>,
    /// The branch tip when the person inspected the checkout.
    pub expected_head: String,
    /// Fingerprint of the uncommitted work, computed at inspection. Launch
    /// recomputes it and refuses on any difference.
    pub dirty_fingerprint: String,
    /// The uncommitted paths the person was shown, which the attempt's commit
    /// will include.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_paths: Vec<String>,
    /// What the person told the new run, if anything. It is part of the
    /// decision's identity, and reaches only the run this decision starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub authorized_at: chrono::DateTime<chrono::Utc>,
}

/// The longest continuation instructions one recovery run accepts.
pub const MAX_CONTINUATION_INSTRUCTIONS_CHARS: usize = 20_000;

/// The instructions one recovery run was started with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContinuationInstructions {
    /// The run that received the instructions.
    pub run: u32,
    /// The recovered run it continued.
    pub follows_run: u32,
    /// The new-attempt decision that carried them.
    pub decision_id: Uuid,
    pub instructions: String,
    pub authorized_at: chrono::DateTime<chrono::Utc>,
}

/// A person's acceptance of one exact existing commit as the result of an
/// interrupted coding run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerResultAcceptance {
    /// Client-generated identity of the decision, for idempotent retries.
    pub decision_id: Uuid,
    pub commit: String,
    /// The commit the recovery evidence had observed when the person decided,
    /// or `None` if it had observed none. Part of the decision's identity: a
    /// retry that names a different observation is a different request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_commit: Option<String>,
    pub decided_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerHandoffStage {
    /// Empty braces rather than a unit variant: serde ignores extra keys on a
    /// unit variant of an internally tagged enum even under
    /// `deny_unknown_fields`, and a record carrying one must not load.
    Started {},
    CommittedAwaitingReview {
        commit: String,
    },
    RecoveryRequired {
        reason: String,
        #[serde(default)]
        observed_commit: Option<String>,
    },
    ResolvedToAiReview {
        commit: String,
    },
}

/// One AI Review or PR-apply fix attempt that may have left edits in the Task
/// Checkout. `reason` says why it is unsettled: a crash or an unfinished
/// attempt, or a failed fix that changed the checkout. Its edits are kept
/// exactly as found; only a person can resolve it (see
/// `review_fix_residue` in the crate root).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReviewFixResidue {
    /// The attempt this record was written for. Settlement and resolution
    /// name it, so a stale call cannot settle or clear a newer attempt.
    pub attempt_id: Uuid,
    /// The Task branch and the checkout path the attempt ran in. A resolution
    /// must find both unchanged.
    pub branch: String,
    pub checkout_path: String,
    /// HEAD when the attempt started. Evidence only: a person may commit the
    /// retained edits, which moves HEAD, so resolution does not compare it.
    pub base_head: String,
    pub reason: String,
    /// Set once the fix applied over a clean checkout and SlashIt's own commit of
    /// its edits is the next step. Only this attempt may commit under it, and a
    /// restart never does. A commit that fails clears it again.
    #[serde(default)]
    pub commit_authorized: bool,
    /// Set for a PR review apply operation: `attempt_id` is then the operation id,
    /// and the record protects the apply's uncommitted fixes until its one commit settles it.
    #[serde(default)]
    pub apply_scope: bool,
    /// On an apply scope: set once every item succeeded, so the edits may enter
    /// the one consolidated commit or a commit-only continuation. Decisions read
    /// this flag, never `reason`, which is text for a person. Absent from older
    /// records, which therefore refuse until a person resolves them.
    #[serde(default)]
    pub awaiting_commit: bool,
}

/// `text` with the user's home directory written as `~`, for text the task
/// file keeps that may name a path on this machine.
pub(crate) fn without_home_dir(text: &str) -> String {
    match dirs::home_dir().and_then(|h| h.into_os_string().into_string().ok()) {
        Some(home) => with_home_as_tilde(text, &home),
        None => text.to_string(),
    }
}

/// `text` with every path under `home` starting `~` instead.
///
/// Matched the way Windows compares paths as well as exactly -- ignoring
/// ASCII case, with `/` and `\` alike -- because a tool may write the
/// profile as `C:/Users/me` or `c:\users\me`. Only a whole path component
/// matches, so `/home/me` leaves `/home/meg` alone. A home at a filesystem
/// or drive root is left alone rather than turning every path into `~`.
fn with_home_as_tilde(text: &str, home: &str) -> String {
    let home = home
        .strip_prefix(r"\\?\")
        .unwrap_or(home)
        .trim_end_matches(['/', '\\']);
    if home.is_empty() || home.len() == 2 && home.ends_with(':') {
        return text.to_string();
    }
    let (bytes, needle) = (text.as_bytes(), home.as_bytes());
    let same = |a: u8, b: u8| {
        a.eq_ignore_ascii_case(&b) || matches!(a, b'/' | b'\\') && matches!(b, b'/' | b'\\')
    };
    let mut out = String::with_capacity(text.len());
    let (mut at, mut copied) = (0, 0);
    // A match starts on `needle`'s first byte and ends on its last, both
    // character boundaries, so the slices below never split a character.
    while at + needle.len() <= bytes.len() {
        let end = at + needle.len();
        let whole = bytes
            .get(end)
            .is_none_or(|&c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')));
        if whole && bytes[at..end].iter().zip(needle).all(|(&a, &b)| same(a, b)) {
            out.push_str(&text[copied..at]);
            out.push('~');
            (at, copied) = (end, end);
        } else {
            at += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// The caller-chosen fields of a new task; everything else starts at its
/// initial value in [`Task::new_backlog`].
#[derive(Debug, Clone)]
pub struct NewTask {
    pub id: Uuid,
    pub project_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    pub model: String,
    /// Already validated by [`parse_reviewer_model`].
    pub reviewer_model: Option<String>,
    pub planning_mode: bool,
    pub dependencies: Vec<Uuid>,
    pub category: TaskCategory,
    pub priority: TaskPriority,
    pub complexity: TaskComplexity,
    pub impact: TaskImpact,
    pub security_severity: SecuritySeverity,
    pub github_issue_url: Option<String>,
    pub gitlab_issue_url: Option<String>,
    pub linear_ticket_id: Option<String>,
}

/// What a person is told when a Task cannot leave its column because an
/// integration of its approved work into a local branch was started and not
/// finished.
pub const INTEGRATION_UNFINISHED_REFUSAL: &str =
    "An integration is unfinished. Resume or Discard it before moving this Task.";

/// What a person is told when a pull request is refused because the Task is in
/// Human Review without an approval of its changes.
pub const HUMAN_REVIEW_DELIVERY_REFUSAL: &str =
    "This task is in Human Review and its changes have not been approved, so no pull request \
     was opened and nothing was pushed. Approve the changes in the Human Review panel first, \
     then create the pull request from there.";

impl Task {
    /// Whether a resolved Worker handoff was followed by a durable human
    /// request for another implementation run. This does not apply to an
    /// interrupted or ambiguous handoff: only a later decision in the current
    /// Human Review arrival can supersede an already completed run.
    pub fn resolved_worker_handoff_was_superseded(&self) -> bool {
        let Some(handoff) = self.worker_handoff.as_ref() else {
            return false;
        };
        let Some(run) = handoff.run else {
            return false;
        };
        if !matches!(handoff.stage, WorkerHandoffStage::ResolvedToAiReview { .. }) {
            return false;
        }

        let Some(completed_at) = self.activity.iter().find_map(|entry| {
            matches!(entry.kind, ActivityKind::RunCompleted { run: completed } if completed == run)
                .then_some(entry.at)
        }) else {
            return false;
        };

        self.human_review
            .current_decision()
            .is_some_and(|decision| {
                decision.decision == HumanReviewDecision::ChangesRequested
                    && decision.decided_at >= completed_at
            })
    }

    /// Whether an AI Review has already been admitted for the current Worker
    /// run's result. Review admission requires the branch to sit exactly on the
    /// handoff commit only before the first review of a result: a later review
    /// of the same result legitimately sees the fix agent's own commits.
    ///
    /// This is a record that an admission decision was made, nothing more. It
    /// does not prove the checkout is still safe or that a reviewer ever
    /// started, so callers still verify the checkout once it exists.
    pub fn review_admitted_for_current_result(&self) -> bool {
        let Some(handoff) = self.worker_handoff.as_ref() else {
            return false;
        };
        let Some(run) = handoff.run else {
            return false;
        };
        let completed_at = self.activity.iter().find_map(|entry| {
            matches!(entry.kind, ActivityKind::RunCompleted { run: r } if r == run)
                .then_some(entry.at)
        });
        let anchor = match (completed_at, handoff.acceptance.as_ref()) {
            (Some(done), Some(accepted)) => done.max(accepted.decided_at),
            (Some(done), None) => done,
            (None, Some(accepted)) => accepted.decided_at,
            (None, None) => return false,
        };
        self.activity.iter().any(|entry| {
            matches!(entry.kind, ActivityKind::AiReviewStarted { .. }) && entry.at >= anchor
        })
    }

    /// Whether this Task's own record shows that no coding provider has ever
    /// been launched for it, so a start may proceed without a provider lease.
    ///
    /// Every launch needs a Task Checkout, and a Worker run records its
    /// checkout (`worktree_path`, `branch_name`), its handoff and its
    /// `RunStarted` entry in the one durable write that precedes the launch.
    /// So a record with none of them has no provider behind it. This is
    /// evidence only for a record that has them to show: a Task written by a
    /// build before the activity log, or a checkout attached by hand before any
    /// run, cannot be told apart from a Task that ran, and is not "never
    /// launched". Callers treat `false` as uncertain, never as a run.
    pub fn never_checked_out(&self) -> bool {
        self.worktree_path.is_none()
            && self.branch_name.is_none()
            && self.worker_handoff.is_none()
            && !self
                .activity
                .iter()
                .any(|entry| matches!(entry.kind, ActivityKind::RunStarted { .. }))
    }

    /// Why SlashIt may not commit into or remove this Task Checkout, or `None`.
    pub fn review_fix_residue_refusal(&self) -> Option<String> {
        self.review_fix_residue.as_ref().map(|residue| {
            format!(
                "A review fix left this Task Checkout unresolved ({}). Its edits were kept and nothing was committed or removed. Inspect the checkout, then resolve the fix explicitly.",
                residue.reason
            )
        })
    }

    /// Why ordinary Queue/status commands may not bypass recovery.
    pub fn worker_recovery_refusal(&self) -> Option<String> {
        self.worker_handoff
            .as_ref()
            .filter(|handoff| match &handoff.stage {
                WorkerHandoffStage::Started {}
                | WorkerHandoffStage::CommittedAwaitingReview { .. }
                | WorkerHandoffStage::RecoveryRequired { .. } => true,
                // A persisted later lifecycle state is itself evidence that
                // the already resolved handoff was followed by another
                // durable Task transition. Startup must not roll HumanReview,
                // Done or PRCreated back into recovery merely because the
                // process-local durability acknowledgement is absent.
                WorkerHandoffStage::ResolvedToAiReview { .. } => {
                    !self.resolved_worker_handoff_was_superseded()
                        && !self.worker_handoff_confirmed
                        && matches!(self.status, TaskStatus::InProgress | TaskStatus::AiReview)
                }
            })
            .map(|_| "This Task has unresolved Worker recovery evidence. Inspect and preserve its Task Checkout before any new attempt.".to_string())
    }

    /// Why this Task's existing Task Checkout cannot carry an additional coding
    /// request, or `None` when the Task's own records allow reuse.
    ///
    /// Reuse needs a Backlog Task with no pending recovery, cleanup, restack or
    /// integration. Its Worker handoff must be absent or settled: a started,
    /// committed-awaiting-review or recovery-required handoff is refused, and a
    /// resolved one is accepted only when a later durable Human Review decision
    /// superseded it. A resolved stage alone is not enough. Checkout identity,
    /// branch and HEAD are checked against Git by the caller, not here.
    pub fn existing_checkout_refusal(&self) -> Option<String> {
        if self.status != TaskStatus::Backlog {
            return Some("An additional request can only reuse the checkout of a Backlog Task".into());
        }
        self.settled_checkout_refusal()
    }

    /// [`Self::existing_checkout_refusal`] without its Backlog condition: the
    /// checks that still apply once an approved request is Queued and about to
    /// start. The Task's own records must show no pending recovery, cleanup,
    /// restack, integration or unsettled Worker handoff.
    pub fn settled_checkout_refusal(&self) -> Option<String> {
        if self.new_attempt.is_some() {
            return Some("A new attempt for this Task's recovered run is pending, so its checkout cannot be reused".into());
        }
        if self.cleanup_in_flight {
            return Some("An earlier cleanup of this Task's checkout is unfinished, so it cannot be reused".into());
        }
        if self.republish_pending_refusal().is_some() || self.integration_unfinished_refusal().is_some() {
            return Some("A checkout operation on this Task is unfinished, so its checkout cannot be reused".into());
        }
        match self.worker_handoff.as_ref().map(|handoff| &handoff.stage) {
            None => None,
            Some(WorkerHandoffStage::Started {}) => {
                Some("This Task's last coding run never recorded its outcome, so its checkout cannot be reused".into())
            }
            Some(WorkerHandoffStage::CommittedAwaitingReview { .. }) => Some(
                "This Task's last coding run is awaiting review, so its checkout cannot be reused".into(),
            ),
            Some(WorkerHandoffStage::RecoveryRequired { .. }) => Some(
                "This Task's last coding run was interrupted and needs recovery, so its checkout cannot be reused".into(),
            ),
            Some(WorkerHandoffStage::ResolvedToAiReview { .. }) => {
                if self.resolved_worker_handoff_was_superseded() {
                    None
                } else {
                    Some(
                        "This Task's last coding run is not yet shown to be settled, so its checkout cannot be reused"
                            .into(),
                    )
                }
            }
        }
    }

    /// Whether the persisted new-attempt decision authorizes one launch of a
    /// Worker on this Task's recovered run.
    ///
    /// Only the new-attempt admission may consult this. It does not lift
    /// [`Self::worker_recovery_refusal`] for any other request. The decision
    /// must be confirmed by a durable write in this process, be for the run the
    /// Task still has in recovery with the same reason and observed commit, and
    /// name the same branch. Git facts are checked by the admission itself.
    pub fn new_attempt_admits(&self) -> bool {
        let Some(decision) = self.new_attempt.as_ref() else {
            return false;
        };
        if !self.new_attempt_confirmed {
            return false;
        }
        let Some(handoff) = self.worker_handoff.as_ref() else {
            return false;
        };
        let WorkerHandoffStage::RecoveryRequired {
            reason,
            observed_commit,
        } = &handoff.stage
        else {
            return false;
        };
        *reason == decision.recovery_reason
            && *observed_commit == decision.observed_commit
            && handoff.run == Some(decision.for_run)
            && handoff.branch.as_deref() == Some(decision.branch.as_str())
    }

    /// Why this task may not change status right now, or `None`.
    ///
    /// A pending [`Self::local_integration`] is a persisted Git operation
    /// that may already have moved its target branch. Resume re-proves the
    /// approval it was planned for, and is offered only where the person can
    /// reach it: an approved Human Review task, or a Done task completed
    /// locally (the same states [`Self::needs_you`] reports it in). A move
    /// out of there withdraws the approval or the column, so it is refused
    /// rather than the record being cleared or left unreachable. A record
    /// found anywhere else offers no control to finish it, so it must not
    /// also pin the task; reordering inside a column is not asked about.
    pub fn integration_unfinished_refusal(&self) -> Option<String> {
        let recoverable_here = match self.status {
            TaskStatus::HumanReview => self.human_review.is_approved(),
            TaskStatus::Done => self.completed_locally(),
            _ => false,
        };
        self.local_integration
            .as_ref()
            .filter(|r| r.is_pending() && recoverable_here)
            .map(|_| INTEGRATION_UNFINISHED_REFUSAL.to_string())
    }

    /// Why a pull request may not be opened for this task right now, or `None`.
    ///
    /// A Task in Human Review is awaiting a person's decision, and opening a
    /// pull request publishes its branch. Creating a pull request is not that
    /// decision: only a current approval authorizes it, and the approved commit
    /// is then bound by the delivery itself. Other states keep the behavior they
    /// had before this check existed.
    pub fn unapproved_human_review_delivery_refusal(&self) -> Option<String> {
        (self.status == TaskStatus::HumanReview && !self.human_review.is_approved())
            .then(|| HUMAN_REVIEW_DELIVERY_REFUSAL.to_string())
    }

    /// Why a Task whose candidate was recovered may not be delivered right
    /// now, or `None`.
    ///
    /// A recovered candidate is published only as the exact commit a current
    /// approval names, because only that commit is checked against the
    /// ancestry the recovery verified. Unlike
    /// [`Self::unapproved_human_review_delivery_refusal`] this holds in every
    /// column: moving the Task out of Human Review does not let its branch be
    /// pushed by name.
    pub fn unapproved_recovered_delivery_refusal(&self) -> Option<String> {
        let recovered = self
            .candidate_recovery
            .as_ref()
            .is_some_and(CandidateRecovery::is_recovered);
        (recovered && self.human_review.approved_tip().is_none()).then(|| {
            "This task's candidate was recovered onto a new base, so it is published only as a \
             commit a person approved after the recovery. Review it in Human Review and approve \
             it, then try again."
                .to_string()
        })
    }

    /// Why nothing but the restack's own recovery may change this task's
    /// branch or checkout right now, or `None`.
    ///
    /// While [`Self::pending_republish`] exists the task is in an exclusive
    /// recovery state: the record is a proof of one exact transaction (the
    /// approved remote tip, the fork point, the target base and the verified
    /// rewritten tip), and anything that advanced the branch would make
    /// resuming or discarding it ambiguous. An agent run, an AI review or
    /// fix, a pull request helper, and pull request creation all ask this
    /// first. Reading the task, and Resume and Discard themselves, do not.
    ///
    /// An unfinished candidate recovery (see [`CandidateRecovery`]) holds the
    /// Task the same way: it also rewrites the branch, and it is finished or
    /// rolled back only by its own Apply and Rollback.
    pub fn republish_pending_refusal(&self) -> Option<String> {
        self.pending_republish
            .as_ref()
            .map(|_| {
                "A restack of this task's published branch is unfinished, so nothing else may change \
                 its branch or checkout until it is resumed or discarded. Resume or discard it in the \
                 task's pull request section."
                    .to_string()
            })
            .or_else(|| self.candidate_recovery_refusal())
    }

    /// Why nothing else may change this Task while its candidate recovery is
    /// unfinished, or `None` when there is none or it is settled.
    pub fn candidate_recovery_refusal(&self) -> Option<String> {
        let recovery = self.candidate_recovery.as_ref().filter(|r| r.is_unfinished())?;
        Some(match &recovery.hold {
            Some(hold) => format!(
                "A recovery of this Task's candidate is on hold ({hold}). The original candidate {} \
                 is expected to be kept in {}, which this hold has not verified; nothing else may \
                 change the branch or the Task until the recovery is applied again or rolled back.",
                recovery.original_tip, recovery.original_ref
            ),
            None => "A recovery of this Task's candidate is unfinished, so nothing else may change \
                     its branch or checkout until it is applied again or rolled back."
                .to_string(),
        })
    }

    /// Why this Task may not enter Queue, for the reasons that need no approval,
    /// or `None`.
    ///
    /// An unfinished cleanup, restack, Worker recovery or local integration
    /// records work that a new run would overwrite or make ambiguous, so every
    /// front door that queues a Task refuses here. A live Worker whose handoff
    /// is still `Started` counts as recovery evidence, so this refusal is what
    /// keeps a queue request from stopping it. The board, the desktop, the CLI
    /// and the Coordinator reach it through `lifecycle::enqueue_leased` or
    /// `lifecycle::enqueue_current`; a move that names Queue as its target
    /// reaches it through `lifecycle::queue_move_refusal`.
    pub fn queue_entry_refusal(&self) -> Option<String> {
        self.cleanup_in_flight
            .then(|| "An earlier cleanup of this Task's checkout is unfinished, so it cannot run yet".to_string())
            .or_else(|| self.republish_pending_refusal())
            .or_else(|| self.worker_recovery_refusal())
            .or_else(|| self.review_fix_residue_refusal())
            .or_else(|| self.integration_unfinished_refusal())
    }

    /// Why the review of this published Task may not be reopened, as far as
    /// the Task's own record can tell, or `None`. A live run and an in-flight
    /// delivery are process facts, checked by
    /// `lifecycle::reopen_review_refusal`, which includes this.
    pub fn reopen_review_record_refusal(&self) -> Option<String> {
        self.queue_entry_refusal()
            .or_else(|| {
                self.pr_publication
                    .as_ref()
                    .is_some_and(|p| p.needs_reconciliation())
                    .then(|| {
                        "A publication to the pull request is unsettled, so the review was not \
                         reopened. Publish again to settle it first."
                            .to_string()
                    })
            })
            .or_else(|| {
                self.pull_request_recorded_finished().then(|| {
                    "The pull request is recorded as merged or closed, so a correction cannot \
                     reach it. Create a follow-up Task instead."
                        .to_string()
                })
            })
    }

    /// [`Self::reopen_review_record_refusal`] for a status move to `target`.
    /// Only a move from PR Created to Human Review reopens a review.
    pub fn reopen_move_record_refusal(&self, target: &TaskStatus) -> Option<String> {
        (self.status == TaskStatus::PrCreated && *target == TaskStatus::HumanReview)
            .then(|| self.reopen_review_record_refusal())
            .flatten()
    }

    /// Whether the pull request the Task is delivered through is recorded as
    /// merged or closed.
    fn pull_request_recorded_finished(&self) -> bool {
        let Some(delivered) = self.authoritative_pr_url() else {
            return false;
        };
        self.external_refs.iter().any(|reference| {
            matches!(
                reference,
                ExternalRef::GithubPr { url, state: Some(state), .. }
                    if crate::pr_status::same_pr_url(url, delivered)
                        && (state.eq_ignore_ascii_case("MERGED")
                            || state.eq_ignore_ascii_case("CLOSED"))
            )
        })
    }

    /// Open a new Human Review arrival with no decision for delivered work.
    /// The earlier approval stays in the history, and the delivery error and AI
    /// review outcome, which described what was delivered, are cleared.
    pub fn retire_delivered_review(&mut self) {
        self.human_review.record_arrival();
        self.qa_signoff = None;
    }

    /// Why this Task's dependencies may not change in its current state, or
    /// `None`.
    ///
    /// The dependency chooses the base of the Task's branch when the branch is
    /// created, and a run reads it when the run starts. Once a checkout exists,
    /// an approved run is bound to this Task, or work is unfinished, the base
    /// on record must not be contradicted. So a change is allowed only while
    /// the Task is in Backlog or Queue with none of those. Clearing a
    /// dependency is subject to the same rule.
    pub fn dependency_change_refusal(&self) -> Option<String> {
        if !matches!(self.status, TaskStatus::Backlog | TaskStatus::Queue) {
            return Some(format!(
                "A dependency can be changed only while the Task is in Backlog or Queue, and this \
                 Task is in {}; nothing was changed",
                crate::domain::task_dependencies::column_name(&self.status)
            ));
        }
        if self.branch_name.is_some() || self.worktree_path.is_some() {
            return Some(
                "This Task already has a checkout, so its dependency cannot change; nothing was changed"
                    .to_string(),
            );
        }
        if self.approved_execution.is_some() {
            return Some(
                "This Task holds an approved run, so its dependency cannot change; nothing was changed"
                    .to_string(),
            );
        }
        self.queue_entry_refusal()
    }

    /// Return the task to a state work can start from again, keeping the work
    /// it has already produced.
    ///
    /// Phase, progress and any recorded error describe a run that is no longer
    /// happening, so leaving them behind would have the board report a run
    /// nothing is driving. `worktree_path` and `branch_name` deliberately
    /// survive: the next execution reattaches to that branch and continues
    /// from what is already there. Discarding a worktree is an explicit
    /// destructive action, never a side effect of a run ending.
    ///
    /// An approval of the changes under review stops being current too: the
    /// task is going back to work, and whatever the next run commits is not
    /// what was approved. See [`HumanReviewRecord::withdraw_approval`].
    pub fn reset_execution_state(&mut self) {
        self.phase = TaskPhase::Idle;
        self.phase_progress = 0;
        self.overall_progress = 0;
        self.error_message = None;
        self.human_review.withdraw_approval();
    }

    /// A brand-new Backlog task: no checkout, no run, no progress.
    ///
    /// The one place a task's initial state is spelled out, shared by the
    /// desktop command, the CLI handler and the Project Coordinator, so a task
    /// is identical whichever front door created it.
    pub fn new_backlog(existing: &HashMap<Uuid, Task>, new: NewTask) -> Task {
        let now = chrono::Utc::now();
        Task {
            review_mode: Default::default(),
            reviewer_model: new.reviewer_model,
            id: new.id,
            project_id: new.project_id,
            title: new.title,
            description: new.description,
            status: TaskStatus::Backlog,
            model: new.model,
            last_observed_model: None,
            planning_mode: new.planning_mode,
            provider: Default::default(),
            dependencies: new.dependencies,
            worktree_id: None,
            jj_change_id: None,
            category: new.category,
            priority: new.priority,
            complexity: new.complexity,
            impact: new.impact,
            security_severity: new.security_severity,
            phase: TaskPhase::Idle,
            phase_progress: 0,
            overall_progress: 0,
            subtasks: Vec::new(),
            sequence_number: 0,
            position: Task::next_backlog_position(existing, new.project_id),
            github_issue_url: new.github_issue_url,
            gitlab_issue_url: new.gitlab_issue_url,
            linear_ticket_id: new.linear_ticket_id,
            jira_issue_key: None,
            pr_description: None,
            pr_description_for: None,
            pr_url: None,
            external_refs: Vec::new(),
            qa_signoff: None,
            human_review: Default::default(),
            stuck_since: None,
            error_message: None,
            worktree_path: None,
            branch_name: None,
            checkout_admission: None,
            base_commit: None,
            branch_origin: None,
            pending_republish: None,
            candidate_recovery: None,
            stack_supersession: None,
            pr_create_unconfirmed: None,
            pr_publication: None,
            merged_delivery_hold: None,
            pr_reply_records: Vec::new(),
            local_integration: None,
            cleanup_in_flight: false,
            pr_review_plan: None,
            activity: Vec::new(),
            worker_handoff: None,
            worker_handoff_confirmed: false,
            review_fix_residue: None,
            new_attempt: None,
            new_attempt_confirmed: false,
            continuation_instructions: Vec::new(),
            approved_execution: None,
            executed_approvals: Vec::new(),
            agent_requests: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    /// The position a newly created task should take in `project_id`'s
    /// Backlog column: one past the highest position already used there, or
    /// the first slot if the column is empty.
    ///
    /// Shared by every front door that creates a task, so a task created
    /// through the CLI lands at the end of the column like one created in the
    /// app, rather than at a hardcoded position that collides with whatever
    /// is already there.
    pub fn next_backlog_position(existing: &HashMap<Uuid, Task>, project_id: Uuid) -> i32 {
        existing
            .values()
            .filter(|t| t.project_id == project_id && t.status == TaskStatus::Backlog)
            .map(|t| t.position)
            .max()
            .map_or(0, |max| max + 1)
    }

    /// Whether the poller should start this task on its next pass.
    ///
    /// `InProgress` alone does not mean "running": it is also what a task
    /// promoted out of the queue looks like in the instant before an agent
    /// exists for it. The idle phase is what distinguishes the two, because
    /// spawning execution moves the task to a working phase before it spawns
    /// anything.
    ///
    /// A cleanup this or an earlier process started and never recorded the
    /// outcome of leaves the recorded checkout untrustworthy, and an agent
    /// started against it would be working inside a directory a removal may
    /// still be taking apart -- so a quarantined task is never ready, no
    /// matter what its status and phase say.
    ///
    /// This is readiness, not capacity and not queue eligibility: it says
    /// nothing about how many tasks may run at once, and nothing about
    /// whether a `Queue` task may be promoted. The executor and the
    /// regression tests that pin its behavior both call this rather than
    /// each keeping their own copy of the condition, so the two cannot drift
    /// the way they once did.
    pub fn is_ready_to_execute(&self) -> bool {
        self.status == TaskStatus::InProgress
            && self.phase == TaskPhase::Idle
            && !self.cleanup_in_flight
            && self.pending_republish.is_none()
            && self.worker_handoff.as_ref().is_none_or(|handoff| {
                matches!(
                    &handoff.stage,
                    WorkerHandoffStage::ResolvedToAiReview { .. }
                ) && (self.worker_handoff_confirmed
                    || self.resolved_worker_handoff_was_superseded())
            })
    }

    /// Record a milestone on the task's timeline now, unless it is a
    /// once-only milestone already there. Returns whether it was added.
    pub fn record_activity(&mut self, kind: ActivityKind) -> bool {
        self.record_activity_at(chrono::Utc::now(), kind)
    }

    /// [`Self::record_activity`] for a milestone that happened at `at`.
    ///
    /// A reason is subprocess or agent text, so the home directory in it is
    /// written as `~` here; the timeline masks credentials in it on the way
    /// in (see [`slashit_activity::sanitize`]).
    pub fn record_activity_at(
        &mut self,
        at: chrono::DateTime<chrono::Utc>,
        mut kind: ActivityKind,
    ) -> bool {
        match &mut kind {
            ActivityKind::RunFailed { reason, .. }
            | ActivityKind::AiReviewFailed { reason, .. }
            | ActivityKind::AiReviewSkipped { reason, .. }
            | ActivityKind::CoderabbitReviewFailed { reason, .. }
            | ActivityKind::AiFixFailed { reason, .. }
            | ActivityKind::DeliveryFailed { reason } => *reason = without_home_dir(reason),
            ActivityKind::RunResult { result, .. } => match result {
                slashit_activity::RunResult::Available { text }
                | slashit_activity::RunResult::Truncated { text, .. } => {
                    *text = without_home_dir(text)
                }
                slashit_activity::RunResult::Unavailable { reason } => {
                    *reason = without_home_dir(reason)
                }
            },
            _ => {}
        }
        slashit_activity::record(&mut self.activity, at, kind)
    }

    /// Fail the Task closed because its coding input is no longer the one a
    /// Human approved. The Task keeps all its data; it leaves the queue (so the
    /// scheduler does not try it again) and shows as failed with the reason. A
    /// person recovers it by moving it back to Backlog, or starting it from the
    /// board, which looks at its current definition; a Coordinator request to
    /// queue it again is a new approval and a new binding.
    pub fn fail_stale_approval(&mut self) {
        let reason = STALE_APPROVAL_REASON;
        let from = self.status.clone();
        self.status = TaskStatus::Error;
        self.phase = TaskPhase::Failed;
        self.worker_handoff_confirmed = false;
        self.error_message = Some(reason.to_string());
        self.record_activity(ActivityKind::RunFailed { run: None, reason: reason.to_string() });
        self.record_move(&from);
        // `record_move` ends the binding only when the column changed.
        self.approved_execution = None;
    }

    /// Fail the Task because its Worker cannot launch what it asks for, decided
    /// before any run started. No run is recorded and the run number is not
    /// spent, so the next attempt is the same run. The approval binding ends
    /// with the failure, as it does for a stale approval: a person re-approves.
    pub fn fail_refused_launch(&mut self, reason: &str) {
        let from = self.status.clone();
        self.status = TaskStatus::Error;
        self.phase = TaskPhase::Failed;
        self.worker_handoff_confirmed = false;
        self.error_message = Some(reason.to_string());
        self.record_activity(ActivityKind::RunFailed { run: None, reason: reason.to_string() });
        self.record_move(&from);
        self.approved_execution = None;
    }

    /// Add what became of the checkout taken for a stale refusal, once cleanup
    /// has run. The Task must still be the one `fail_stale_approval` left
    /// (failed closed, with the stale reason and nothing else), so a Task moved
    /// meanwhile is not rewritten. Returns whether the outcome was recorded.
    pub fn note_stale_cleanup(&mut self, outcome: &str) -> bool {
        if self.status != TaskStatus::Error
            || self.error_message.as_deref() != Some(STALE_APPROVAL_REASON)
        {
            return false;
        }
        self.error_message = Some(format!("{STALE_APPROVAL_REASON} {outcome}"));
        self.record_activity(ActivityKind::RunFailed { run: None, reason: outcome.to_string() });
        true
    }

    /// Add what became of the checkout taken for a refused launch, once cleanup
    /// has run. The Task must still be the one `fail_refused_launch` left with
    /// this refusal and nothing else, so a Task moved meanwhile is not
    /// rewritten. Returns whether the outcome was recorded.
    pub fn note_refused_launch_cleanup(&mut self, refusal: &str, outcome: &str) -> bool {
        if self.status != TaskStatus::Error || self.error_message.as_deref() != Some(refusal) {
            return false;
        }
        self.error_message = Some(format!("{refusal} {outcome}"));
        self.record_activity(ActivityKind::RunFailed { run: None, reason: outcome.to_string() });
        true
    }

    /// Record that the task moved from `from` to its current status, when
    /// that is a move at all.
    pub fn record_move(&mut self, from: &TaskStatus) {
        if *from != self.status {
            // A move is a new decision about the Task, so an earlier approval
            // of its input no longer speaks for it.
            self.approved_execution = None;
            // Leaving Human Review for work or review withdraws the approval of
            // that arrival. A later return to Human Review by a manual move
            // records no arrival, so without this the old approval would be
            // reused for changes that were never decided. Done and PrCreated keep
            // it: integration and the delivered pull request still read it.
            if *from == TaskStatus::HumanReview
                && !matches!(self.status, TaskStatus::HumanReview | TaskStatus::Done | TaskStatus::PrCreated)
            {
                self.human_review.withdraw_approval();
            }
            // Coming back from PR Created reopens the review: the delivered
            // approval is retired into history rather than staying current.
            let reopens = *from == TaskStatus::PrCreated && self.status == TaskStatus::HumanReview;
            if reopens {
                self.retire_delivered_review();
            }
            let kind = ActivityKind::Moved {
                from: from.column(),
                to: self.status.column(),
            };
            self.record_activity(kind);
            if reopens {
                let arrival = self.human_review.arrivals;
                self.record_activity(ActivityKind::ReadyForReview { arrival });
            }
        }
    }

    /// Record what a pull request's remote state says happened to it, when
    /// that is a milestone: merged, or closed without merging.
    pub fn record_pr_state(&mut self, number: u32, state: &str) {
        if state.eq_ignore_ascii_case("MERGED") {
            self.record_activity(ActivityKind::PrMerged { number });
        } else if state.eq_ignore_ascii_case("CLOSED") {
            self.record_activity(ActivityKind::PrClosed { number });
        }
    }

    /// The pull request this task is delivered through: `pr_url` when it is
    /// set, otherwise the first GitHub pull request reference.
    ///
    /// The one place that decides which link a refresh asks GitHub about, so
    /// the same question can be asked again under the task's lifecycle lease:
    /// an answer about a URL that is no longer this one is stale. A legacy
    /// task that only has `pr_url` (no reference) is linked by it alone.
    pub fn authoritative_pr_url(&self) -> Option<&str> {
        self.pr_url.as_deref().or_else(|| {
            self.external_refs.iter().find_map(|r| match r {
                ExternalRef::GithubPr { url, .. } => Some(url.as_str()),
                _ => None,
            })
        })
    }

    /// Whether the authoritative pull request of this Task is recorded as
    /// merged. A merged reference to some other pull request proves nothing.
    pub fn pr_recorded_merged(&self) -> bool {
        let Some(authoritative) = self.authoritative_pr_url() else {
            return false;
        };
        self.external_refs.iter().any(|r| {
            matches!(
                r,
                ExternalRef::GithubPr { url, state: Some(s), .. }
                    if s.eq_ignore_ascii_case("MERGED")
                        && crate::pr_status::same_pr_url(url, authoritative)
            )
        })
    }

    /// Why a person's plain move of this Task to Done is refused, or `None`.
    ///
    /// A Task in PR Created whose delivery is unresolved (a linked pull
    /// request not recorded as merged, an unsettled publication, or a pull
    /// request request whose outcome is unknown) has not delivered anything,
    /// so Done would claim it did. Merged deliveries finish through Rule D or
    /// reconciliation; a pull request closed unmerged is closed through
    /// `close_task_without_delivery`.
    ///
    /// A held merge refuses from every column but Done: it did merge, and moving
    /// the Task elsewhere first resolves nothing. Outside PR Created nothing
    /// else is judged here: closing without merging, once confirmed, and local
    /// completion stay open for a Task that is not held.
    pub fn done_move_refusal(&self) -> Option<String> {
        // A recorded merge does not prove verified delivery while the hold
        // that says the merged evidence disagrees is still unresolved. A hold
        // for another linked pull request does not hold one that has not merged.
        // It refuses beside a recorded merge, because the one record may have
        // replaced the authoritative pull request's own hold. Unlinking the pull
        // request verifies nothing, so the hold also stands when none is linked.
        let linked = self.authoritative_pr_url();
        let held = self.merged_delivery_hold.as_ref().is_some_and(|hold| {
            self.pr_recorded_merged()
                || linked.is_none_or(|url| crate::pr_status::same_pr_url(&hold.pr_url, url))
        });
        // Reconciliation and acknowledgment both act on the linked pull request.
        let relink = match &self.merged_delivery_hold {
            Some(hold) if linked.is_none() => {
                format!("No pull request is linked now, so link {} again first. ", hold.pr_url)
            }
            _ => String::new(),
        };
        match self.status {
            TaskStatus::Done => return None,
            // The pull request merged, so neither waiting for the merge nor
            // closing without delivery can finish a held Task.
            TaskStatus::PrCreated | TaskStatus::HumanReview if held => {
                return Some(format!(
                    "This Task's delivery is not resolved: its pull request merged, but the merged \
                     delivery is held unverified. {relink}Use Reconcile merged delivery, or preview its \
                     acknowledgment if the merged head moved on after the approval. Both need a \
                     current approval, which is given in Human Review: if the Task has none, \
                     review and approve it there first. Nothing was changed."
                ))
            }
            TaskStatus::PrCreated => {}
            // Reconciliation and acknowledgment need Human Review (or PR
            // Created) and a current approval, which leaving review withdrew.
            _ if held => {
                return Some(format!(
                    "This Task's delivery is not resolved: its pull request merged, but the merged \
                     delivery is held unverified. {relink}Move the Task back to Human Review and approve \
                     it, then use Reconcile merged delivery or preview its acknowledgment. Nothing \
                     was changed."
                ))
            }
            _ => return None,
        }
        let unsettled = self.pr_create_unconfirmed.is_some()
            || self
                .pr_publication
                .as_ref()
                .is_some_and(|p| p.needs_reconciliation());
        let unresolved_pr = self.authoritative_pr_url().is_some() && !self.pr_recorded_merged();
        (unsettled || unresolved_pr).then(|| {
            "This Task's delivery is not resolved: its authoritative pull request is not recorded as merged, or a \
             merged delivery is held unverified. Done would claim a delivery that did not happen. Wait for the merge, reconcile a \
             merged delivery, or close the Task without delivery with a reason. Nothing was \
             changed."
                .to_string()
        })
    }

    /// Whether a person completed this task locally: approved changes finished
    /// without a pull request. Done says the task is finished; this says the
    /// branch was never merged by SlashIt.
    pub fn completed_locally(&self) -> bool {
        self.status == TaskStatus::Done && slashit_activity::completed_locally(&self.activity)
    }

    /// Whether the current approval's work is being integrated into a local
    /// branch, or already is: an integration that is pending, or one that
    /// recorded exactly the commit approved now. An integration of earlier
    /// approved work (the task went back to work since) does not count.
    pub fn integrating_current_approval(&self) -> bool {
        self.local_integration.as_ref().is_some_and(|r| {
            r.is_pending() || self.human_review.approved_tip() == Some(r.approved_tip.as_str())
        })
    }

    /// The number the task's next coding run gets.
    pub fn next_run(&self) -> u32 {
        slashit_activity::next_run(&self.activity)
    }

    /// The number the task's next AI review gets.
    pub fn next_review(&self) -> u32 {
        slashit_activity::next_review(&self.activity)
    }

    /// The model a launch for this Task names: `None` when the Task asks for
    /// the provider's default (an empty or `"default"` `model`), otherwise the
    /// configured identifier, unchanged. It reads `model` only, never
    /// `last_observed_model`. The identifier is the provider's to interpret,
    /// so this does not check that it is one, and an alias such as `haiku` is
    /// not resolved to a concrete model here: it is the model requested, and
    /// the provider reports the one that ran. `None` names no model, so it
    /// does not promise an economical one.
    pub fn configured_model(&self) -> Option<&str> {
        match self.model.as_str() {
            "" | "default" => None,
            model => Some(model),
        }
    }

    /// Whether the task cannot make progress without the user right now, and
    /// why. The rule is [`slashit_attention::Facts::needs_you`]; this only
    /// copies the task's facts into it.
    ///
    /// `delivery_in_flight` is whether its pull request is being opened at
    /// this moment, which the record cannot say.
    pub fn needs_you(&self, delivery_in_flight: bool) -> Option<AttentionReason> {
        if matches!(
            self.worker_handoff.as_ref().map(|handoff| &handoff.stage),
            Some(WorkerHandoffStage::RecoveryRequired { .. })
        ) {
            return Some(AttentionReason::Recovery);
        }
        attention::Facts {
            status: match self.status {
                TaskStatus::Error => attention::Status::Error,
                TaskStatus::HumanReview => attention::Status::HumanReview,
                // Resume and Discard are only offered for work completed locally.
                TaskStatus::Done if self.completed_locally() => attention::Status::Done,
                TaskStatus::Backlog
                | TaskStatus::Queue
                | TaskStatus::InProgress
                | TaskStatus::AiReview
                | TaskStatus::PrCreated
                | TaskStatus::Done => attention::Status::Other,
            },
            decision: self
                .human_review
                .current_decision()
                .map(|e| match e.decision {
                    HumanReviewDecision::Approved => attention::Decision::Approved,
                    HumanReviewDecision::ChangesRequested => attention::Decision::ChangesRequested,
                }),
            pr_error_recorded: self.human_review.pr_error.is_some(),
            pr_linked: self.pr_url.is_some() || self.external_refs.iter().any(ExternalRef::is_pr),
            delivery_in_flight,
            integration_pending: self
                .local_integration
                .as_ref()
                .is_some_and(|r| r.is_pending()),
            pr_create_unconfirmed: self.pr_create_unconfirmed.is_some(),
        }
        .needs_you()
    }
}

/// The durable record of one restack of a published stacked branch, from the
/// moment it is planned until its pull request has been retargeted.
///
/// Everything a retry needs is here, so that no step has to be recovered from
/// incidental observations: the tip the user approved and that the remote must
/// still have for the update to go through (`previous_tip`), the commit the
/// branch is replayed onto (`onto`), and, once the replay is verified and the
/// task's base is recorded, the tip it produced (`rewritten_tip`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PendingRepublish {
    /// The branch the task was stacked on, as `BranchOrigin::Stacked` names it.
    pub parent_branch: String,
    /// The parent's merged pull request.
    pub parent_pr: u64,
    /// The task's own pull request, which is retargeted last. `None` for a
    /// branch that is on origin with no pull request yet: there is nothing to
    /// retarget, and the pull request is created afterwards against the
    /// default branch.
    #[serde(default)]
    pub pr_number: Option<u64>,
    /// The default branch the parent landed on, which the pull request is
    /// retargeted to.
    pub default_branch: String,
    /// `Task::base_commit` before the restack: the parent's tip the branch
    /// was created at.
    pub fork_point: String,
    /// The branch's tip, local and on the remote, when the restack was
    /// approved. The guarded push expects the remote to be exactly here.
    pub previous_tip: String,
    /// The commit the branch is replayed onto.
    pub onto: String,
    /// The tip the replay produced, set in the same write that moves the
    /// task's `base_commit` to `onto` and its origin to the default branch.
    /// `None` until then.
    #[serde(default)]
    pub rewritten_tip: Option<String>,
}

/// A request SlashIt sent to GitHub to open this task's pull request, whose
/// outcome it has not confirmed, as recorded on
/// [`Task::pr_create_unconfirmed`].
///
/// Opening a pull request is the one step of a delivery that is not safe to
/// repeat blindly: a push of the same commit is, a second pull request is not.
/// So this is written before the request is sent, and its presence means
/// exactly "a pull request for `branch` at `commit` may exist on GitHub that
/// this task does not record".
///
/// It decides what a retry does, in one rule. While it is set, no further
/// request to open a pull request is made, whatever a lookup answers: a lookup
/// that finds the branch's pull request links it (and that write removes the
/// record), and a lookup that finds none proves nothing, because a listing can
/// lag behind a pull request just opened. It is removed only by that link, or
/// when it is known that no request was made: GitHub answered the request with
/// a refusal, or the request was stopped before it was sent. It is never
/// removed because time passed or because a lookup came back empty. A person
/// can settle it explicitly (`resolve_unconfirmed_pr_create`): by linking a
/// pull request that is verified to be the branch's own, or by confirming
/// after checking GitHub that none exists, which is their decision and is
/// recorded as such on the timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnconfirmedPrCreate {
    /// The branch the pull request was asked for, as its head.
    pub branch: String,
    /// The commit SlashIt had confirmed on the remote branch before asking.
    pub commit: String,
    /// When the request was about to be sent.
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// How far a candidate recovery got. Each phase is written durably before the
/// step after it begins, so what the branch and the references hold can be
/// compared with it after a restart.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CandidateRecoveryPhase {
    /// The intent is on disk. The original-candidate reference, the replay and
    /// the branch may or may not have happened; the references say which.
    Intent,
    /// The branch holds the verified recovered commit (`recovered_tip`); the
    /// Task's base, origin and Human Review arrival are not yet updated.
    Replayed,
    /// Finished: base, origin and a new Human Review arrival are recorded.
    Recovered,
    /// A rollback was started and has not finished.
    RollingBack,
    /// The original candidate and metadata were restored.
    RolledBack,
}

/// One recovery of an unapproved, unpublished Task candidate onto a verified
/// base, as recorded on [`Task::candidate_recovery`].
///
/// It keeps the original candidate, base and origin so the recovery can be
/// rolled back before approval, and names the two references that keep the
/// original and the recovered commit reachable. The Task, its Run, Checkout
/// owner, dependencies, checkout admission and review entries are never
/// changed by it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CandidateRecovery {
    pub id: Uuid,
    pub phase: CandidateRecoveryPhase,
    /// Why the recovery cannot continue by itself, when it cannot. Both
    /// candidates are kept while it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    pub branch: String,
    /// The candidate before the recovery.
    pub original_tip: String,
    pub original_base_commit: Option<String>,
    pub original_branch_origin: Option<BranchOrigin>,
    /// The Task's structured dependency, whose squash integration was verified.
    pub dependency: Uuid,
    pub target_branch: String,
    /// The commit of the integrated default branch the candidate is replayed onto.
    pub target_oid: String,
    /// The tree the replay must produce, computed by the preview's merge.
    pub expected_tree: String,
    /// How many commits the Task's own delta has.
    pub commits: u32,
    /// The paths the Task's own delta changes, sorted.
    pub paths: Vec<String>,
    /// Keeps `original_tip` reachable. Never deleted by SlashIt.
    pub original_ref: String,
    /// Keeps `recovered_tip` reachable once there is one.
    pub recovered_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_tip: Option<String>,
    /// The reflog action (`slashit-restack/<uuid>`) the replay's rebase runs
    /// under, recorded durably before the rebase starts. With `branch`,
    /// `original_base_commit` (the fork point), `original_tip` and
    /// `target_oid` (onto), it identifies that rebase, so a retry after an
    /// interruption inside it can prove a rebase left in progress is this
    /// recovery's own and undo it through the guarded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_marker: Option<String>,
    /// [`HumanReviewRecord::arrivals`] when the recovery began.
    pub arrival_before: u32,
    pub started_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl CandidateRecovery {
    /// Whether the recovery began and has neither finished nor been rolled back.
    pub fn is_unfinished(&self) -> bool {
        matches!(
            self.phase,
            CandidateRecoveryPhase::Intent
                | CandidateRecoveryPhase::Replayed
                | CandidateRecoveryPhase::RollingBack
        )
    }

    /// Whether the Task's branch is the recovered commit, as far as the
    /// record says: the recovery finished.
    pub fn is_recovered(&self) -> bool {
        self.phase == CandidateRecoveryPhase::Recovered
    }
}

/// How far a stack supersession got.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StackSupersessionPhase {
    /// The intent is on disk; the archive references may or may not exist yet.
    Intent,
    /// Both tips are archived and the disposition is recorded.
    Superseded,
}

/// A stacked child Task's candidate recorded as superseded by a merged pull
/// request, as recorded on [`Task::stack_supersession`]. The parent is the
/// Task whose branch the child is stacked on and whose restack the child
/// would otherwise block. Both tips are kept reachable by create-only
/// references that SlashIt never moves or deletes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StackSupersession {
    pub id: Uuid,
    pub phase: StackSupersessionPhase,
    pub parent_task: Uuid,
    pub parent_branch: String,
    pub parent_tip: String,
    pub child_branch: String,
    pub child_tip: String,
    pub child_base_commit: String,
    /// The Task whose pull request replaces the child's work.
    pub replacement_task: Uuid,
    /// The merged pull request that replaces the child's work.
    pub pr_number: u64,
    /// The replacement Task's branch, which that pull request was merged from.
    pub pr_head_branch: String,
    pub merge_commit: String,
    pub target_branch: String,
    pub parent_ref: String,
    pub child_ref: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// What a task's branch currently starts from, as recorded on
/// [`Task::branch_origin`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BranchOrigin {
    /// Starts from the repository's default base.
    ///
    /// `branch` is the default branch `D` the branch was started from or
    /// replayed onto, as SlashIt resolved it then: an ordinary branch it
    /// creates starts at the exact commit `refs/remotes/origin/<D>` named
    /// (see `worktree::default_base::resolve_default_base`), and a restacked one was
    /// replayed onto the default branch its parent was merged into. Its pull
    /// request targets `D` explicitly.
    ///
    /// `None` is what every record written before the branch was kept
    /// deserializes to, and serializes exactly as those records were
    /// written (`kind = "default_base"` and nothing else). Where such a
    /// branch was started is not re-derived: its pull request targets the
    /// repository's default branch as GitHub reports it, as it always did.
    DefaultBase {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// Created at the tip of a dependency's branch, `parent_branch`, so that
    /// it builds on that work, and not moved off it by SlashIt since. Its
    /// pull request targets `parent_branch` while the parent is still open.
    Stacked { parent_branch: String },
    /// Starts from the project's local base branch `branch`
    /// (`domain::ProjectBase`), at the exact commit `refs/heads/<branch>`
    /// named when the branch was created, because the repository had no
    /// usable remote default branch then.
    ///
    /// Nothing about a remote is claimed: a pull request for it targets
    /// `branch` on `origin` only once `origin` has that branch and it
    /// contains the commit the task started from, so that the pull request
    /// carries only the task's own commits.
    LocalBase { branch: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrReviewPlan {
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub pr_url: String,
    pub review_decision: Option<String>,
    pub comments: Vec<PrReviewComment>,
    /// Severity and review status of every reviewer finding the last analysis
    /// read, also the ones in resolved or outdated threads, which are not in
    /// `comments` and are not triaged. The board never stores it under this
    /// name; see `config/fix_attribution.rs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<PrReviewFinding>,
    pub items: Vec<PrReviewItem>,
    /// Raw model output, preserved for fallback display when JSON parsing fails.
    pub raw_plan: String,
    /// Result of the last apply, if any.
    #[serde(default)]
    pub last_apply: Option<PrReviewApplyResult>,
    /// The comment text each fix was made from, one entry per comment id.
    /// Empty for every plan saved before it existed; see
    /// [`PrReviewPlan::fixed_content_is_current`] for what that means.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed_content: Vec<FixedContent>,
    /// Every unpublished commit that was found again after its record was lost (see
    /// [`PrReviewItem::fix_commit_recovered`]). It belongs to the branch, not to an
    /// item: an edited comment, a new analysis or a fix made again drops the
    /// item's `fix_commit`, and the commit is still under everything made after
    /// it. Auto-push pushes no commit above one of these that the linked pull
    /// request does not hold. Only
    /// the backend writes it, and every save keeps what the stored plan holds, so
    /// a copy without it cannot release the hold. A commit the branch lost stays held:
    /// the branch can be put back on it. Only a read that finds the commit
    /// in the linked pull request's head releases it ([`PrReviewPlan::release_recovered_commits`]).
    /// The board never stores it under this name; see `config/fix_attribution.rs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered_commits: Vec<String>,
    /// The pull request's head commit when this plan was analyzed. Apply
    /// refuses unless the head is still this commit. `None` for every plan
    /// saved before it was recorded: such a plan is unknown and must be
    /// analyzed again before it can be applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_head_oid: Option<String>,
    /// The task's branch tip in the checkout the analysis read. The triage
    /// helper reads the checkout, not the pull request, so this is the state
    /// the fix instructions were formed from. Apply refuses unless the tip
    /// is still this commit. `None` for every plan saved before it was
    /// recorded: such a plan is unknown and must be analyzed again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_worktree_oid: Option<String>,
    /// A fingerprint of the checkout's uncommitted content when the analysis
    /// ran: every tracked path that differs from HEAD (staged or unstaged,
    /// deletions and type changes included) and every untracked path, hashed
    /// with its current kind (deleted, regular, executable, symlink target),
    /// size and content. It binds what the triage helper actually read, so
    /// an Apply also refuses when a file that still carries its old status
    /// letter has had its content or mode changed since — or when the edits
    /// the analysis saw are no longer there. Refusing is read-only: nothing
    /// about the checkout is changed, and re-analyzing records the state as
    /// it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_worktree_fingerprint: Option<String>,
    /// When the analysis that recorded `analyzed_head_oid` ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The pull request's state (`OPEN`, `MERGED` or `CLOSED`) when this plan
    /// was analyzed. Informational: Apply reads the state again at mutation
    /// time and never trusts this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_pr_state: Option<String>,
    /// Counts the saved writes that changed a Human override. A copy of the
    /// plan whose count differs from the stored one was loaded before such a
    /// write and is refused, so it cannot silently drop or replace the
    /// override another copy saved.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub human_edit_revision: u64,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// The fingerprint ([`slashit_review_content::fingerprint`]) of the text of
/// comment `comment_id` that a fix agent was given, recorded when the fix
/// succeeded. It is what a later analysis compares the comment's current text
/// with, instead of guessing from timestamps whether it was edited.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FixedContent {
    pub comment_id: u64,
    pub fingerprint: String,
}

impl PrReviewItem {
    /// Whether Apply has something to do for this item. The rule is
    /// [`slashit_review_content::needs_apply`], which the frontend uses too.
    pub fn needs_apply(&self, auto_push: bool, dry_run: bool, remake: bool) -> bool {
        slashit_review_content::needs_apply(
            &slashit_review_content::FixRecord {
                approved_fix: self.approved && matches!(self.decision, PrReviewDecision::Fix),
                done: self.fix_done,
                has_effect: self.fix_effect.is_some(),
                has_commit: self.fix_commit.is_some(),
                uncommitted: self.fix_uncommitted,
                unproven_on_pr: self.fix_unproven_on_pr,
                commit_off_branch: self.fix_commit_off_branch,
                commit_recovered: self.fix_commit_recovered,
                reply_posted: self.reply_posted,
            },
            auto_push,
            dry_run,
            remake,
        )
    }

    /// The one fix instruction every consumer uses: the Human's override when
    /// it has text, otherwise the analysis's original proposal.
    pub fn effective_proposed_change(&self) -> &str {
        match self.proposed_change_override.as_deref() {
            Some(text) if !text.trim().is_empty() => text,
            _ => &self.proposed_change,
        }
    }
}

impl PrReviewPlan {
    /// Keep holding every recovered commit `prior` names, on the plan or on one
    /// of its items.
    pub fn keep_recovered_commits_of(&mut self, prior: &PrReviewPlan) {
        for commit in prior.held_recovered_commits() {
            if !self.recovered_commits.contains(&commit) {
                self.recovered_commits.push(commit);
            }
        }
    }

    /// Stop holding the commits in `published`, which the linked pull request holds: a
    /// person published them, so there is nothing left to hold back.
    pub fn release_recovered_commits(&mut self, published: &[String]) {
        self.recovered_commits.retain(|c| !published.contains(c));
        for item in &mut self.items {
            if item.fix_commit.as_ref().is_some_and(|c| published.contains(c)) {
                item.fix_commit_recovered = false;
            }
        }
    }

    /// The commits [`PrReviewPlan::recovered_commits`] holds, and those only an
    /// item names.
    pub fn held_recovered_commits(&self) -> Vec<String> {
        let mut held = self.recovered_commits.clone();
        for item in self.items.iter().filter(|i| i.fix_commit_recovered) {
            if let Some(commit) = item.fix_commit.as_ref().filter(|c| !held.contains(c)) {
                held.push(commit.clone());
            }
        }
        held
    }

    /// The stored comment `comment_id` names, only when that number is unique
    /// in the plan. The analysis withholds a number that two comments share,
    /// but a legacy plan can still hold one, and a number shared by comments
    /// of different GitHub resource types names none of them. A repeated
    /// number therefore resolves to `None`, never to the first match.
    pub fn comment_for(&self, comment_id: u64) -> Option<&PrReviewComment> {
        self.comment_count_for(comment_id).1
    }

    /// How many stored comments carry `comment_id`, and the one comment when
    /// there is exactly one. Lets a caller tell a missing identity from an
    /// ambiguous one.
    pub fn comment_count_for(&self, comment_id: u64) -> (usize, Option<&PrReviewComment>) {
        let mut matches: Vec<&PrReviewComment> =
            self.comments.iter().filter(|c| c.id == Some(comment_id)).collect();
        let count = matches.len();
        let unique = if count == 1 { matches.pop() } else { None };
        (count, unique)
    }

    /// The id a reply to `comment_id` is addressed by on GitHub's inline reply
    /// endpoint. Only an inline comment has one there: a review or a
    /// conversation comment's number names another resource, and the inline
    /// endpoint would act on an unrelated comment. `None` otherwise, and for an
    /// id the plan does not hold.
    pub fn inline_reply_target(&self, comment_id: Option<u64>) -> Option<u64> {
        comment_id.filter(|&id| {
            self.comment_for(id)
                .is_some_and(|c| c.kind == PrCommentKind::Inline)
        })
    }

    /// Record that a fix for `comment_id` was just made from the text this
    /// plan holds for it. A comment the plan does not hold is not recorded:
    /// nothing is known about what the agent saw, and the entry stays absent
    /// (legacy behavior) rather than guessed.
    pub fn record_fixed_content(&mut self, comment_id: u64) {
        let Some(fingerprint) = self
            .comments
            .iter()
            .find(|c| c.id == Some(comment_id))
            .map(PrReviewComment::fingerprint)
        else {
            return;
        };
        self.fixed_content.retain(|f| f.comment_id != comment_id);
        self.fixed_content.push(FixedContent {
            comment_id,
            fingerprint,
        });
    }

    /// The fingerprint recorded for the text fixed for `comment_id`, if any.
    pub fn fixed_fingerprint(&self, comment_id: u64) -> Option<&str> {
        self.fixed_content
            .iter()
            .find(|f| f.comment_id == comment_id)
            .map(|f| f.fingerprint.as_str())
    }

    /// Whether the fix recorded for `comment_id` still covers the comment as
    /// this plan holds it, judged against an apply made at `applied_at`.
    ///
    /// With a recorded fingerprint: whether the text is the same, whenever it
    /// was edited. A comment edited and then put back to exactly the text
    /// that was fixed is current again: that fix and its reply already
    /// address it. Without one (a fix recorded before fingerprints existed):
    /// the timestamp rule, and only if the plan was generated at or before
    /// the apply, so that its copy of the comment is what the agent was
    /// given; a plan generated after its apply is unproven and restores
    /// nothing. A comment the plan does not hold is current,
    /// as it always was: there is no text to have changed.
    pub fn fixed_content_is_current(
        &self,
        comment_id: u64,
        applied_at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let Some(comment) = self.comments.iter().find(|c| c.id == Some(comment_id)) else {
            return true;
        };
        slashit_review_content::fixed_content_is_current(
            self.fixed_fingerprint(comment_id),
            &comment.body,
            comment.updated_at,
            applied_at,
            self.generated_at <= applied_at,
        )
    }

    /// The completed fix of item `idx` is about to be made again, so it is not done.
    /// The last Apply stops naming it too, or
    /// [`PrReviewPlan::backfill_lifecycle_from_last_apply`] would read a fix that
    /// failed or was interrupted as the completed one after a restart. What is
    /// recorded of the earlier fix's commit and effect stays.
    pub fn withdraw_fix(&mut self, idx: usize) {
        self.items[idx].fix_done = false;
        if let (Some(id), Some(last)) = (self.items[idx].comment_id, self.last_apply.as_mut()) {
            last.fixed_ids.retain(|fixed| *fixed != id);
        }
    }

    /// Derive per-item `fix_done` and `reply_posted` from the persisted
    /// `last_apply`. Used to upgrade plans that pre-date the lifecycle fields
    /// so badges show immediately for items the user already addressed, and
    /// so a re-apply on the same plan correctly skips items whose work landed
    /// in a prior run.
    ///
    /// Only flips flags from `false` to `true` — never undoes user-visible
    /// state. Dry-run results are ignored on purpose. An item whose comment
    /// no longer has the text its fix was made from
    /// ([`PrReviewPlan::fixed_content_is_current`]) gets neither flag back:
    /// the apply fixed and answered the old wording, so the next Apply
    /// processes the comment afresh. `fix_uncommitted` is not touched; it
    /// describes the checkout, not the comment.
    pub fn backfill_lifecycle_from_last_apply(&mut self) {
        let Some(last) = self.last_apply.clone() else {
            return;
        };
        if last.dry_run {
            return;
        }
        // `reply_errors` come back as `"comment <id>: <msg>"`. Lift the ids out
        // so we know which fixed items missed the reply step.
        let failed_reply_ids: std::collections::HashSet<u64> = last
            .reply_errors
            .iter()
            .filter_map(|s| {
                let rest = s.strip_prefix("comment ")?;
                let (id, _) = rest.split_once(':')?;
                id.trim().parse::<u64>().ok()
            })
            .collect();
        for idx in 0..self.items.len() {
            let Some(cid) = self.items[idx].comment_id else {
                continue;
            };
            let current = last.fixed_ids.contains(&cid)
                && self.fixed_content_is_current(cid, last.applied_at);
            let item = &mut self.items[idx];
            if current {
                if !item.fix_done {
                    item.fix_done = true;
                }
                // A fix not yet delivered (`fix_uncommitted`) had no reply
                // attempted -- replies wait for delivery -- so its absence
                // from `reply_errors` says nothing about a reply being posted.
                // Neither does it for any fix with a recorded commit: whether
                // its reply was posted is recorded on the item itself, and
                // only a plan from before delivery was tracked needs this
                // inference.
                if last.auto_reply == Some(true)
                    && !item.reply_posted
                    && !item.fix_uncommitted
                    && item.fix_commit.is_none()
                    && !failed_reply_ids.contains(&cid)
                {
                    item.reply_posted = true;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrReviewComment {
    pub id: Option<u64>,
    pub kind: PrCommentKind,
    pub author: String,
    /// GitHub's `author_association` for the comment's author (`OWNER`,
    /// `MEMBER`, `COLLABORATOR`, `CONTRIBUTOR`, `NONE`, ...). `None` when it
    /// was not fetched, which includes every plan saved before it was.
    #[serde(default)]
    pub author_association: Option<String>,
    pub body: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<i64>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl PrReviewComment {
    /// The fingerprint of the comment's text: which version of it a fix was
    /// made from. See [`slashit_review_content::fingerprint`].
    pub fn fingerprint(&self) -> String {
        slashit_review_content::fingerprint(&self.body)
    }

    /// Whether a Fix triaged from this comment may start out approved.
    ///
    /// Only the repository's owner, its organization's members and invited
    /// collaborators qualify. Everyone else -- contributors, first-time
    /// contributors, anyone with no association, and apps such as review
    /// bots, which GitHub reports as `NONE` -- can still be read and triaged,
    /// but their Fix items wait for the user to approve them one by one. A
    /// bot is not an exception: what a review bot posts can be steered by
    /// whoever talks to it on the PR. An unknown association is not trusted.
    ///
    /// This decides eligibility for pre-approval only. The comment's text is
    /// untrusted data whoever wrote it.
    pub fn author_is_collaborator(&self) -> bool {
        matches!(
            self.author_association.as_deref(),
            Some("OWNER" | "MEMBER" | "COLLABORATOR")
        )
    }
}

/// One reviewer finding as GitHub showed it when it was read. `resolved` and
/// `outdated` describe the thread of an inline comment and are not evidence that
/// anything was corrected. A finding with neither is current.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrReviewFinding {
    pub comment_id: Option<u64>,
    pub kind: PrCommentKind,
    pub author: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<i64>,
    #[serde(default)]
    pub url: Option<String>,
    /// The severity the reviewer wrote in the comment, in its own word. `None`
    /// when it states none: GitHub has no severity of its own, and none is
    /// guessed.
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub outdated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrCommentKind {
    Inline,
    Review,
    Conversation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PrReviewItem {
    #[serde(default)]
    pub comment_id: Option<u64>,
    pub summary: String,
    pub decision: PrReviewDecision,
    pub reasoning: String,
    pub proposed_change: String,
    /// The Human's replacement for `proposed_change`. The analysis never
    /// writes it: `proposed_change` stays the Worker's original proposal and
    /// this sits beside it, so clearing it restores the original. Only a
    /// Human operation sets or clears it; see
    /// [`PrReviewItem::effective_proposed_change`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_change_override: Option<String>,
    #[serde(default)]
    pub approved: bool,
    /// User-provided note for a Question item, fed to the agent on the next
    /// `discuss_pr_review_questions` round. Cleared once the round completes.
    #[serde(default)]
    pub user_note: String,
    /// True once the agent successfully edited code for this item. Survives
    /// across modal reopens. A re-run with `fix_done=true` skips the agent.
    #[serde(default)]
    pub fix_done: bool,
    /// Bookkeeping for the UI and for what an apply still owes, never
    /// evidence: true from the moment this item's fix agent succeeds until an
    /// apply, a sync or a verified Publish to PR has seen the fix delivered
    /// (see [`PrReviewItem::fix_commit`] and [`PrReviewItem::fix_effect`]), and
    /// set again by an apply or a sync if it is no longer. Clearing it proves nothing, and a plan
    /// persisted before commits were recorded has it cleared without any proof
    /// (#96). Whether a reply may say the fix is done is decided only by
    /// delivery as the remote shows it at that moment.
    ///
    /// What is owed follows from the other two fields, not from this flag: a
    /// commit is owed to a fix with a `fix_effect` and no `fix_commit`; a push
    /// is owed to one with a `fix_commit` the remote does not hold; a fix with
    /// neither is unproven and owes nothing (see
    /// [`PrReviewItem::fix_has_no_provenance`]). A commit or push that fails,
    /// is cancelled, or is withheld because another fix agent failed in the
    /// same apply leaves the flag set. It survives an edit to the item's
    /// comment.
    #[serde(default)]
    pub fix_uncommitted: bool,
    /// The commit that carries this item's fix: recorded when an apply's
    /// commit succeeds after the item's fix agent changed the checkout. One
    /// commit may carry several items' fixes. `None` for a fix not yet
    /// committed and for every plan saved before this field existed, which
    /// therefore proves nothing about delivery.
    ///
    /// This is a different question from the one `PrReviewPlan::fixed_content`
    /// answers (#109): that records which version of the comment's text the
    /// fix was made from; this records which commit holds the fix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_commit: Option<String>,
    /// True when `fix_commit` was found again in the branch's history after its
    /// record was lost. That proves which commit holds the fix, not that the
    /// history under it may be published, so Auto-push never pushes it: only a
    /// person's explicit Publish to PR does. It is set and cleared together
    /// with `fix_commit`; the hold itself outlives both, in
    /// [`PrReviewPlan::recovered_commits`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_commit_recovered: bool,
    /// True when the last read of the pull request found `fix_commit` on its
    /// branch but could not find the fix's change there: it was reverted or
    /// overwritten since, or another edit beside it makes its position
    /// ambiguous. It is no delivery, so `fix_uncommitted` stays set and no reply
    /// may claim the fix. It also is no pending work: there is nothing left to
    /// commit or push. It describes `fix_commit` and is cleared with it, and only a
    /// remote that was read changes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_unproven_on_pr: bool,
    /// True when the last read of the pull request found `fix_commit` neither on its
    /// branch nor on the task branch: it was amended or rebased away, so no
    /// push of the branch can deliver it. The change itself may still be on the branch in
    /// another commit, so the fix is made again only on request. The evidence is
    /// kept, because the branch can be put back. It describes `fix_commit` and is
    /// cleared with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_commit_off_branch: bool,
    /// What this item's fix agent changed in the checkout: the trees before
    /// and after its run. It is the evidence behind every claim that the fix
    /// is delivered, so it is kept for as long as the item stands behind a
    /// commit: a commit becomes `fix_commit` only if the change is still in
    /// it, and a reply is allowed only if the change is also still in the
    /// remote branch as refreshed at that moment (a later commit may have
    /// overwritten or reverted it, whatever the ancestry says). The change is
    /// found by its content, not its path, so later unrelated edits keep the
    /// proof, including edits to other parts of the same file that move the
    /// change's lines down or up. An edit that overlaps the change or its
    /// immediate context removes it.
    /// A false negative is acceptable and a false positive is not. The trees
    /// are ordinary unreferenced Git objects, so once Git prunes them the
    /// proof is unavailable and the fix counts as unproven.
    ///
    /// It is dropped when no commit can carry it: a commit or a finding of
    /// nothing to commit weighed it and it was not there, or the remote
    /// branch no longer has it. `None` then, when the agent changed nothing,
    /// and for every plan saved before this existed. Independent of #109's
    /// `fixed_content`, which identifies the comment text, not the change.
    ///
    /// Scope boundary: the effect is everything that changed in the checkout
    /// during the agent's run (a rewritten `Cargo.lock`, a manifest, a
    /// workflow file, generated state), because a legitimate fix may be any
    /// of those. It means "this concrete repository effect was attributed to
    /// this fix agent's run". It does not mean SlashIt checked that the
    /// change satisfies the review comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_effect: Option<FixEffect>,
    /// The test evidence recorded for this item's fix, bound to its comment
    /// and to the tree the fix produced. A fix-related reply is posted only
    /// while this applies (see [`crate::domain::pr_reply_stage`]). Written
    /// only by a Human attestation or a recorded execution, never by an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_test_evidence: Option<crate::domain::pr_reply_stage::FixTestEvidence>,
    /// True once a reply (inline or fallback PR comment) was posted on GitHub
    /// for this item. Decoupled from `fix_done` so a successful fix with a
    /// failed reply leaves the item visibly pending in the "Sync replies" path.
    #[serde(default)]
    pub reply_posted: bool,
    /// Set when a PR-level reply's POST failed after it may have reached
    /// GitHub. A PR-level reply has no id to look up, so Sync posts it again
    /// only after the person accepts the duplicate risk. Cleared on success.
    #[serde(default)]
    pub reply_uncertain: bool,
    /// Agent's per-item report from the run that set `fix_done=true`. Reused
    /// as the body of a deferred reply when the agent does not need to run
    /// again (already fixed, only the reply is missing).
    #[serde(default)]
    pub last_agent_summary: Option<String>,
    /// Last per-item error message, surfaced as the failed-badge tooltip and
    /// kept across reopens so the user remembers which items still need work.
    #[serde(default)]
    pub last_error: Option<String>,
    /// First-person reply text produced by the agent during the fix step.
    /// Used verbatim as the PR reply body — no signature, no labels.
    #[serde(default)]
    pub pr_reply_text: Option<String>,
    /// GitHub comment ID of the reply we posted. Persisted so a future Sync
    /// can PATCH the existing comment instead of duplicating it.
    #[serde(default)]
    pub reply_comment_id: Option<u64>,
}

/// The checkout's tree before and after one fix agent ran.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FixEffect {
    pub before_tree: String,
    pub after_tree: String,
}

impl PrReviewItem {
    /// A fix recorded as done with no change on record to prove it by, with
    /// or without a commit named: every fix a build from before #96 saved, an
    /// agent that changed nothing, and a fix whose change was found missing
    /// from the commit that took the checkout. Nothing can prove it reached
    /// the pull request, so it never gets a reply. An Apply makes it again
    /// only when a person asks for that (`remake_unproven`), because the fix
    /// may already be in the branch.
    pub fn fix_has_no_provenance(&self) -> bool {
        self.fix_done && self.fix_effect.is_none()
    }

    /// Whether an Apply asked to (`remake_unproven`) makes this completed fix
    /// again: nothing can prove it, its commit is on the pull request and its
    /// change was not found there, or the task branch no longer has its commit. An answered fix is never made again.
    pub fn fix_may_be_remade(&self) -> bool {
        !self.reply_posted
            && (self.fix_has_no_provenance() || (self.fix_done && (self.fix_unproven_on_pr || self.fix_commit_off_branch)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrReviewDecision {
    Fix,
    Skip,
    Question,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrReviewApplyResult {
    pub applied_at: chrono::DateTime<chrono::Utc>,
    pub agent_summary: String,
    pub fixed_ids: Vec<u64>,
    pub skipped_ids: Vec<u64>,
    #[serde(default)]
    pub pushed: bool,
    #[serde(default)]
    pub push_branch: Option<String>,
    #[serde(default)]
    pub replies_posted: u32,
    #[serde(default)]
    pub reply_errors: Vec<String>,
    /// True when this result came from a read-only dry run — no edits, push,
    /// or replies actually happened. Lets the UI label the summary as a preview
    /// instead of a real apply.
    #[serde(default)]
    pub dry_run: bool,
    /// Items the agent attempted but failed (e.g. claude exited non-zero for
    /// that item). Distinct from `skipped_ids` (user-marked skip/not approved).
    #[serde(default)]
    pub failed_ids: Vec<u64>,
    /// One human-readable error per failed item, in the form
    /// `"comment <id>: <error>"`. Surfaced in the modal alongside the agent
    /// summary so the user knows which items need manual attention.
    #[serde(default)]
    pub fix_errors: Vec<String>,
    /// Set when at least one fix was applied but the branch did not reach
    /// the remote as it should have: the fixes could not be committed (and
    /// so nothing was pushed), the apply was cancelled before committing, or
    /// `auto_push=true` and the push itself failed. The fixes are still on
    /// disk; this records why.
    #[serde(default)]
    pub push_error: Option<String>,
    /// The push was started and did not say whether the branch was updated.
    /// Read only by the Apply that made it, so it is not persisted.
    #[serde(skip)]
    pub push_unconfirmed: bool,
    /// Why the requested Auto-push published nothing although nothing failed.
    /// Read only by the Apply that made it; `agent_summary` keeps the reason.
    #[serde(skip)]
    pub push_held: Option<String>,
    /// Whether this apply published replies itself. Applies from this change on
    /// never do, so they record `Some(false)`; an older apply may have recorded
    /// `Some(true)`, and `None` marks a result persisted before this field
    /// existed. Needed to distinguish "reply attempted and
    /// succeeded" from "reply intentionally never attempted" when backfilling
    /// `reply_posted` from `fixed_ids` — collapsing the missing-historical-value
    /// case to `false` would make backfill treat "we don't actually know" the
    /// same as "definitely not attempted", when in fact a genuinely old apply
    /// may well have posted replies. `replies_posted > 0` cannot resolve that
    /// ambiguity either: with multiple fixed items it does not say *which*
    /// item's reply succeeded, so backfill must not use it to flip any
    /// individual item's `reply_posted`. The unknown case is left alone here;
    /// `Sync` is the path that may resolve it, using concrete per-comment
    /// evidence (`in_reply_to_id`) rather than a guess.
    #[serde(default)]
    pub auto_reply: Option<bool>,
}

/// Compares what is serialized. The stale-plan guard compares the stored record
/// with the copy the browser sends back, which cannot carry a skipped field.
impl PartialEq for PrReviewApplyResult {
    fn eq(&self, other: &Self) -> bool {
        // Destructured in full, so a new field has to be placed here.
        let Self {
            applied_at,
            agent_summary,
            fixed_ids,
            skipped_ids,
            pushed,
            push_branch,
            replies_posted,
            reply_errors,
            dry_run,
            failed_ids,
            fix_errors,
            push_error,
            push_unconfirmed: _,
            push_held: _,
            auto_reply,
        } = self;
        *applied_at == other.applied_at
            && *agent_summary == other.agent_summary
            && *fixed_ids == other.fixed_ids
            && *skipped_ids == other.skipped_ids
            && *pushed == other.pushed
            && *push_branch == other.push_branch
            && *replies_posted == other.replies_posted
            && *reply_errors == other.reply_errors
            && *dry_run == other.dry_run
            && *failed_ids == other.failed_ids
            && *fix_errors == other.fix_errors
            && *push_error == other.push_error
            && *auto_reply == other.auto_reply
    }
}

/// The coding Worker that runs a Task. Claude Code is the default, and the
/// only provider that existing Tasks have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodingProvider {
    #[default]
    Claude,
    /// OpenCode, over the Agent Client Protocol.
    OpenCode,
}

/// How a Task's finished coding run is reviewed. Automatic is the default and
/// the behavior every existing Task has: the run is followed by an AI review.
/// Manual sends the run straight to Human Review and records that no AI
/// review was run, so no reviewer or review-fix agent starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewMode {
    #[default]
    Automatic,
    Manual,
}

impl ReviewMode {
    /// True for the default mode, which is omitted from stored Tasks and
    /// stored run records.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The longest AI Reviewer model identifier a person can save.
const MAX_REVIEWER_MODEL_LEN: usize = 200;

/// Reads a person's AI Reviewer model choice. An empty value clears the
/// reviewer, and that Task's automatic AI Review does not start until one is
/// chosen. Any other value is kept as requested, an alias included: the
/// provider resolves it, and SlashIt does not.
///
/// Refused: the provider default (`"default"`), which would run whatever model
/// the CLI chose, and a `provider/model` identifier, which only OpenCode can
/// run. Reviews run on Claude in this version.
pub fn parse_reviewer_model(requested: &str) -> Result<Option<String>, String> {
    let model = requested.trim();
    if model.is_empty() {
        return Ok(None);
    }
    if model.eq_ignore_ascii_case("default") {
        return Err(
            "Choose a model for the AI Reviewer. The provider default is not allowed for AI Review, because it is a model nobody chose."
                .to_string(),
        );
    }
    if model.contains('/') {
        return Err(format!(
            "{model} is a provider/model identifier. The AI Reviewer runs on Claude, so it needs a Claude model."
        ));
    }
    // A leading dash would be read by the CLI as one of its own options.
    if model.starts_with('-')
        || model.len() > MAX_REVIEWER_MODEL_LEN
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("The AI Reviewer model must be a single model identifier.".to_string());
    }
    Ok(Some(model.to_string()))
}

/// Why an explicit Automatic review request is refused without a reviewer.
pub const AUTOMATIC_REVIEW_NEEDS_REVIEWER: &str = "Automatic AI Review needs an AI Reviewer model, and none is chosen for this Task. Choose a Claude model for the AI Reviewer, or set review to Manual. Without a reviewer, a finished run waits in Human Review and no AI Review runs.";

/// Refuses a review configuration that asks for Automatic AI Review with no
/// reviewer to run it. Callers apply it only to a write that asks for the
/// configuration, so a Task that already stands this way is left alone.
pub fn check_automatic_has_reviewer(
    review_mode: ReviewMode,
    reviewer_model: Option<&str>,
) -> Result<(), String> {
    if review_mode == ReviewMode::Automatic && reviewer_model.is_none() {
        return Err(AUTOMATIC_REVIEW_NEEDS_REVIEWER.to_string());
    }
    Ok(())
}

/// The model a Task's Worker is saved with, for `provider`. Every write of the
/// field (the desktop form, `create_task`, `update_task` and the control
/// channel) applies this one rule, so the same identifier gets the same answer
/// on each path.
///
/// The rule checks syntax only. A Claude Worker takes an alias such as `sonnet`,
/// the provider default, or a full model ID; an OpenCode Worker takes
/// `provider/model`. Whether the provider knows the model is decided when a run
/// starts, and the run then fails with the provider's own message. Nothing is
/// substituted, and a saved value is never changed to make it valid.
pub fn parse_worker_model(provider: CodingProvider, requested: &str) -> Result<String, String> {
    let model = requested.trim();
    if model.is_empty() {
        return Err(format!(
            "No model is chosen for this Task, so it was not saved. Choose a model for {}.",
            provider.label()
        ));
    }
    let valid = match provider {
        CodingProvider::OpenCode => is_opencode_model_id(model),
        CodingProvider::Claude => is_claude_model_id(model),
    };
    if valid {
        return Ok(model.to_string());
    }
    Err(match provider {
        CodingProvider::OpenCode => format!(
            "OpenCode takes a model as provider/model, for example ollama/llama3.2:3b, and {model} is not one, so it was not saved. Choose an OpenCode model for this Task, or run it with Claude."
        ),
        CodingProvider::Claude => format!(
            "\"{model}\" is not a valid Claude model identifier, so it was not saved. Use an alias such as sonnet, opus or haiku, or a full model ID. A provider/model identifier belongs to an OpenCode Task."
        ),
    })
}

/// Longest Worker model identifier SlashIt stores.
const MAX_WORKER_MODEL_LEN: usize = 200;

/// Syntax of a Claude Worker model: a letter or digit first, then only letters,
/// digits and `-._:@[]`, with each `[` closed by a later `]` and no empty group.
/// `:` and `@` cover the Bedrock and Vertex forms. The identifier is passed as
/// one argument without a shell, and a leading letter or digit means it can
/// never be read as a CLI option. The `[1m]` context suffix is allowed.
pub(crate) fn is_claude_model_id(model: &str) -> bool {
    model.len() <= MAX_WORKER_MODEL_LEN
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '@' | '[' | ']'))
        && brackets_are_paired(model)
}

/// Whether every `[` is closed by the next `]`, with no nesting and no empty group.
fn brackets_are_paired(model: &str) -> bool {
    let mut open = false;
    let mut opened_at = 0;
    for (index, c) in model.char_indices() {
        match c {
            '[' if open => return false,
            '[' => {
                open = true;
                opened_at = index;
            }
            ']' if !open => return false,
            ']' => {
                if index == opened_at + 1 {
                    return false;
                }
                open = false;
            }
            _ => {}
        }
    }
    !open
}

/// Whether `model` is an OpenCode model id, `provider/model`: both parts are
/// present, and the id has no whitespace or control characters. A Claude alias
/// such as `sonnet` has no provider part, so it is not one.
pub(crate) fn is_opencode_model_id(model: &str) -> bool {
    let Some((provider, name)) = model.split_once('/') else {
        return false;
    };
    !provider.is_empty()
        && !name.is_empty()
        && model.len() <= MAX_WORKER_MODEL_LEN
        && model.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

impl CodingProvider {
    /// True for the default provider, which is omitted from stored Tasks.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The name shown to a person.
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::OpenCode => "OpenCode",
        }
    }

    /// The agent type recorded with the run's execution.
    pub fn agent_type(self) -> &'static str {
        match self {
            Self::Claude => "claude-code",
            Self::OpenCode => "opencode",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Backlog,
    Queue,
    InProgress,
    AiReview,
    HumanReview,
    Done,
    PrCreated,
    Error,
}

impl TaskStatus {
    /// The column, as the activity timeline names it.
    pub fn column(&self) -> ActivityColumn {
        match self {
            Self::Backlog => ActivityColumn::Backlog,
            Self::Queue => ActivityColumn::Queue,
            Self::InProgress => ActivityColumn::InProgress,
            Self::AiReview => ActivityColumn::AiReview,
            Self::HumanReview => ActivityColumn::HumanReview,
            Self::Done => ActivityColumn::Done,
            Self::PrCreated => ActivityColumn::PrCreated,
            Self::Error => ActivityColumn::Error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TaskCategory {
    #[default]
    Feature,
    BugFix,
    Refactoring,
    Documentation,
    Security,
    Performance,
    UiUx,
    Infrastructure,
    Testing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TaskPriority {
    Urgent,
    High,
    #[default]
    Medium,
    Low,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TaskComplexity {
    Minimal,
    #[default]
    Moderate,
    Complex,
    Advanced,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TaskImpact {
    Low,
    #[default]
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum SecuritySeverity {
    #[default]
    None,
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TaskPhase {
    #[default]
    Idle,
    Planning,
    Coding,
    QaReview,
    QaFixing,
    Complete,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subtask {
    pub id: Uuid,
    pub title: String,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QaSignoff {
    pub status: QaStatus,
    pub issues_found: Vec<String>,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub session_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QaStatus {
    Approved,
    FixesApplied,
    Rejected,
}

/// What people decided about a task at Human Review, in the order they
/// decided it.
///
/// A decision is about the changes a run produced, so each one is tied to the
/// Human Review *arrival* it was made in: [`Self::arrivals`] counts the times
/// the executor has carried the task into Human Review after a run, and an
/// entry records the count at the moment it was made. The current decision is
/// therefore derived, never stored: it is the last entry made in the current
/// arrival, if any. A new run that reaches Human Review again starts a new
/// arrival, so an approval of the previous changes is not mistaken for an
/// approval of these.
///
/// Approval is not delivery. It never moves the task to another column,
/// never merges anything and never touches the checkout; opening a pull
/// request is a separate step whose failure is recorded in
/// [`Self::pr_error`] without undoing the approval.
///
/// A task written before this existed has no `human_review` table, or one in
/// an earlier, never-populated shape whose keys are ignored, and loads as an
/// empty record: no arrivals, no decisions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewRecord {
    /// How many times a run has carried the task into Human Review, plus
    /// the times an approval was withdrawn because the task went back to
    /// work (see [`Self::withdraw_approval`]).
    #[serde(default)]
    pub arrivals: u32,
    /// Every decision, oldest first.
    #[serde(default)]
    pub entries: Vec<HumanReviewEntry>,
    /// Why the last attempt to open a pull request for the approved changes
    /// failed. Cleared when a later attempt succeeds, and when the task goes
    /// back for another run.
    #[serde(default)]
    pub pr_error: Option<String>,
}

/// One decision a person made at Human Review.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HumanReviewEntry {
    /// Position in the task's review history, starting at 1.
    pub sequence: u32,
    /// The [`HumanReviewRecord::arrivals`] count when the decision was made.
    pub arrival: u32,
    pub decision: HumanReviewDecision,
    /// What the reviewer asked for. Present exactly when
    /// `decision` is [`HumanReviewDecision::ChangesRequested`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    pub decided_at: chrono::DateTime<chrono::Utc>,
    /// The full object ID of the task branch's tip when this approval was
    /// recorded: the exact commit that was reviewed and approved. `None` for
    /// an approval recorded before this existed, or for a task with no
    /// branch. Only an approval carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tip: Option<String>,
    /// The tip was not recorded with the approval but confirmed later by a
    /// person who was shown that exact commit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tip_reconfirmed: bool,
}

/// Why an approval does not cover the Task branch as it is now. See
/// [`HumanReviewRecord::binds`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalBindingRefusal {
    /// The approval did not record which commit was approved (it predates
    /// that), so it cannot be shown to cover this one.
    Unrecorded,
    /// The branch is somewhere other than the approved commit: later commits
    /// were added, or the approved commit was replaced.
    Moved { approved: String, current: String },
    /// The branch the approval was about cannot be found.
    BranchMissing { approved: String },
}

impl std::fmt::Display for ApprovalBindingRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let short = |s: &str| s.chars().take(12).collect::<String>();
        match self {
            Self::Unrecorded => f.write_str(
                "This approval did not record which commit was approved, so SlashIt cannot tell \
                 that it covers the branch as it is now. Confirm the commit shown for this task \
                 first.",
            ),
            Self::Moved { approved, current } => write!(
                f,
                "The task's branch changed since you approved it: you approved {}, and the branch \
                 is now at {}. Nothing was delivered or completed. Review the branch as it is and \
                 approve it again to continue.",
                short(approved),
                short(current)
            ),
            Self::BranchMissing { approved } => write!(
                f,
                "The task's branch no longer exists, so the commit you approved ({}) cannot be \
                 shown to belong to it. Restore the branch to continue.",
                short(approved)
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HumanReviewDecision {
    Approved,
    ChangesRequested,
}

impl HumanReviewRecord {
    /// The decision made in the current arrival, if one was.
    pub fn current_decision(&self) -> Option<&HumanReviewEntry> {
        self.entries.last().filter(|e| e.arrival == self.arrivals)
    }

    pub fn is_approved(&self) -> bool {
        self.current_decision()
            .is_some_and(|e| e.decision == HumanReviewDecision::Approved)
    }

    /// The feedback the next run has to address: every change request made
    /// in the current arrival, oldest first. Empty once a run has carried the
    /// task back into Human Review, because that run was the answer to it.
    pub fn pending_feedback(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.arrival == self.arrivals)
            .filter(|e| e.decision == HumanReviewDecision::ChangesRequested)
            .filter_map(|e| e.feedback.as_deref())
            .collect()
    }

    /// Record that a run carried the task into Human Review again.
    pub fn record_arrival(&mut self) {
        self.arrivals = self.arrivals.saturating_add(1);
        self.pr_error = None;
    }

    /// The task is going back to work after its changes were approved, so
    /// the approval no longer describes what the branch will hold. Closing
    /// the current arrival is what retires it: the entry stays in the
    /// history, and nothing is current until a run brings the task back.
    ///
    /// A change request is left alone. It is meant for the run the task is
    /// going back to, which [`Self::pending_feedback`] reads.
    pub fn withdraw_approval(&mut self) {
        if self.is_approved() {
            self.record_arrival();
        }
    }

    /// Append a decision made now, in the current arrival.
    pub fn push(
        &mut self,
        decision: HumanReviewDecision,
        feedback: Option<String>,
        decided_at: chrono::DateTime<chrono::Utc>,
    ) {
        let sequence = self
            .entries
            .last()
            .map_or(1, |e| e.sequence.saturating_add(1));
        self.entries.push(HumanReviewEntry {
            sequence,
            arrival: self.arrivals,
            decision,
            feedback,
            decided_at,
            approved_tip: None,
            tip_reconfirmed: false,
        });
    }

    /// Append an approval made now, of the commit `tip` (when the task has a
    /// branch).
    pub fn approve(&mut self, tip: Option<String>, decided_at: chrono::DateTime<chrono::Utc>) {
        self.push(HumanReviewDecision::Approved, None, decided_at);
        if let Some(entry) = self.entries.last_mut() {
            entry.approved_tip = tip;
        }
    }

    /// The commit the current approval covers, if the approval recorded one.
    pub fn approved_tip(&self) -> Option<&str> {
        self.current_decision()
            .filter(|e| e.decision == HumanReviewDecision::Approved)
            .and_then(|e| e.approved_tip.as_deref())
    }

    /// The commit of the most recent approval that recorded one, whether or not
    /// that approval is still current.
    pub fn latest_approved_tip(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .filter(|e| e.decision == HumanReviewDecision::Approved)
            .find_map(|e| e.approved_tip.as_deref())
    }

    /// Whether the current approval still covers `branch_tip`, the tip of the
    /// Task branch now (`None` when the branch cannot be found). An approval
    /// authorizes the one commit it recorded and nothing built on or in place
    /// of it, so a descendant, a rewrite and a missing branch all refuse.
    /// A task with no branch has nothing to bind, and a task without a
    /// current approval is for the caller's own approval check.
    pub fn binds(
        &self,
        has_branch: bool,
        branch_tip: Option<&str>,
    ) -> Result<(), ApprovalBindingRefusal> {
        let Some(entry) = self
            .current_decision()
            .filter(|e| e.decision == HumanReviewDecision::Approved)
        else {
            return Ok(());
        };
        if !has_branch {
            return Ok(());
        }
        let Some(approved) = entry.approved_tip.as_deref() else {
            return Err(ApprovalBindingRefusal::Unrecorded);
        };
        match branch_tip {
            Some(tip) if tip == approved => Ok(()),
            Some(tip) => Err(ApprovalBindingRefusal::Moved {
                approved: approved.to_string(),
                current: tip.to_string(),
            }),
            None => Err(ApprovalBindingRefusal::BranchMissing {
                approved: approved.to_string(),
            }),
        }
    }

    /// A new approval of `tip` in the current arrival, made by a person who
    /// was shown that commit after the branch moved past the one they first
    /// approved. The earlier entry stays in the history; this one is the
    /// current decision because it is the last.
    pub fn approve_again(&mut self, tip: String, decided_at: chrono::DateTime<chrono::Utc>) {
        self.approve(Some(tip), decided_at);
    }

    /// Record `tip` on the current approval, which has none, because a
    /// person was shown exactly that commit and confirmed it. Returns
    /// whether anything was recorded.
    pub fn reconfirm_tip(&mut self, tip: &str) -> bool {
        let arrivals = self.arrivals;
        match self.entries.last_mut() {
            Some(e)
                if e.arrival == arrivals
                    && e.decision == HumanReviewDecision::Approved
                    && e.approved_tip.is_none() =>
            {
                e.approved_tip = Some(tip.to_string());
                e.tip_reconfirmed = true;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    /// An unresolved AI Review fix refuses queue entry, so no Worker is admitted
    /// into a checkout that holds its edits.
    #[test]
    fn an_unresolved_review_fix_refuses_queue_entry() {
        let mut task = startable_task();
        assert!(task.queue_entry_refusal().is_none());
        task.review_fix_residue = Some(ReviewFixResidue {
            attempt_id: uuid::Uuid::new_v4(),
            branch: "task-branch".into(),
            checkout_path: "/checkout".into(),
            base_head: "abc".into(),
            reason: "an AI Review fix applied, but its edits were not committed".into(),
            commit_authorized: false,
            apply_scope: false,
            awaiting_commit: false,
        });
        assert!(task.review_fix_residue_refusal().is_some());
        assert!(task.queue_entry_refusal().is_some());
    }

    #[test]
    fn checkout_admission_survives_restart_and_bad_evidence_refuses_the_record() {
        use super::{CheckoutAdmission, DependencyAdmission, DependencyRequirement, Task};
        let mut task = super::tests::startable_task();
        let dependency = uuid::Uuid::new_v4();
        task.dependencies = vec![dependency];
        task.checkout_admission = Some(CheckoutAdmission {
            format_version: CheckoutAdmission::FORMAT_VERSION,
            policy_version: CheckoutAdmission::POLICY_VERSION,
            task_id: task.id,
            repository_id: uuid::Uuid::new_v4(),
            branch: "task-branch".into(),
            admitted_commit: "a".repeat(40),
            dependencies: vec![DependencyAdmission {
                task_id: dependency,
                requirement: DependencyRequirement::Commits(vec!["b".repeat(40)]),
            }],
        });
        let encoded = serde_json::to_vec(&task).unwrap();
        let restarted: Task = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restarted.checkout_admission, task.checkout_admission);

        let mut missing: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        missing.as_object_mut().unwrap().remove("checkout_admission");
        let missing: Task = serde_json::from_value(missing).unwrap();
        assert!(missing.checkout_admission.is_none());

        // Evidence that does not parse is neither trusted nor dropped: the
        // record is refused, so a board holding it stays unreadable.
        let mut malformed: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        malformed["checkout_admission"] = serde_json::Value::String("unknown shape".into());
        assert!(serde_json::from_value::<Task>(malformed).is_err());

        let mut extended: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        extended["checkout_admission"]["added_by_a_newer_build"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Task>(extended).is_err());

        let mut requirement: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        requirement["checkout_admission"]["dependencies"][0]["requirement"]["kind"] =
            serde_json::json!("from_the_future");
        assert!(serde_json::from_value::<Task>(requirement).is_err());

        let mut unsupported: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        unsupported["checkout_admission"]["format_version"] = serde_json::json!(99);
        let unsupported: Task = serde_json::from_value(unsupported).unwrap();
        assert_eq!(unsupported.checkout_admission.unwrap().format_version, 99);
    }

    #[test]
    fn checkout_admission_with_required_commits_round_trips_through_task_toml() {
        use super::{CheckoutAdmission, DependencyAdmission, DependencyRequirement, Task};
        let mut task = super::tests::startable_task();
        let dependency = uuid::Uuid::new_v4();
        let repository = uuid::Uuid::new_v4();
        let commits = vec!["a".repeat(40), "b".repeat(40)];
        task.dependencies = vec![dependency];
        task.checkout_admission = Some(CheckoutAdmission {
            format_version: CheckoutAdmission::FORMAT_VERSION,
            policy_version: CheckoutAdmission::POLICY_VERSION,
            task_id: task.id,
            repository_id: repository,
            branch: "task/checkout".into(),
            admitted_commit: "c".repeat(40),
            dependencies: vec![DependencyAdmission {
                task_id: dependency,
                requirement: DependencyRequirement::Commits(commits),
            }],
        });

        // Task boards use this same production TOML serializer and Task
        // deserializer inside ProjectTasksFile.
        let encoded = toml::to_string_pretty(&task).expect("Task TOML serialization");
        let restarted: Task = toml::from_str(&encoded).expect("Task TOML deserialization");

        assert_eq!(
            restarted.checkout_admission, task.checkout_admission,
            "all attestation identity, version, dependency and commit fields survive"
        );
        let admission = restarted.checkout_admission.unwrap();
        assert_eq!(admission.format_version, CheckoutAdmission::FORMAT_VERSION);
        assert_eq!(admission.policy_version, CheckoutAdmission::POLICY_VERSION);
        assert_eq!(admission.task_id, task.id);
        assert_eq!(admission.repository_id, repository);
        assert_eq!(admission.branch, "task/checkout");
        assert_eq!(admission.admitted_commit, "c".repeat(40));
        assert_eq!(
            admission.dependencies,
            vec![DependencyAdmission {
                task_id: dependency,
                requirement: DependencyRequirement::Commits(vec!["a".repeat(40), "b".repeat(40)]),
            }]
        );
    }
    use super::*;

    /// A pre-rename persisted task record: `workspace_id` (the old field
    /// name), no `worktree_id` at all. Loaded by `Storage::load_project_tasks`
    /// / `load_all_tasks` from an on-disk `tasks.toml` written before the
    /// `worktree_id` rename shipped.
    const LEGACY_TASK_TOML: &str = r#"
        id = "11111111-1111-1111-1111-111111111111"
        project_id = "22222222-2222-2222-2222-222222222222"
        title = "Legacy task"
        status = "backlog"
        model = "test-model"
        planning_mode = false
        dependencies = []
        workspace_id = "33333333-3333-3333-3333-333333333333"
        category = "feature"
        priority = "medium"
        complexity = "moderate"
        impact = "medium"
        security_severity = "none"
        phase = "planning"
        phase_progress = 0
        overall_progress = 0
        subtasks = []
        sequence_number = 0
        created_at = "2024-01-01T00:00:00Z"
        updated_at = "2024-01-01T00:00:00Z"
    "#;

    #[test]
    fn an_approval_binds_only_the_commit_it_recorded() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut review = HumanReviewRecord::default();
        review.record_arrival();
        // Nothing approved: not this check's business.
        assert_eq!(review.binds(true, Some(&a)), Ok(()));
        review.approve(Some(a.clone()), chrono::Utc::now());
        assert_eq!(review.binds(true, Some(&a)), Ok(()));
        assert_eq!(
            review.binds(true, Some(&b)),
            Err(ApprovalBindingRefusal::Moved {
                approved: a.clone(),
                current: b
            })
        );
        assert_eq!(
            review.binds(true, None),
            Err(ApprovalBindingRefusal::BranchMissing { approved: a })
        );
        // A task with no branch has nothing to bind.
        assert_eq!(review.binds(false, None), Ok(()));

        let mut legacy = HumanReviewRecord::default();
        legacy.record_arrival();
        legacy.approve(None, chrono::Utc::now());
        assert_eq!(
            legacy.binds(true, Some(&"c".repeat(40))),
            Err(ApprovalBindingRefusal::Unrecorded)
        );
        assert_eq!(legacy.binds(false, None), Ok(()));
    }

    #[test]
    fn approving_again_keeps_the_earlier_decision_and_does_not_rewrite_it() {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let mut review = HumanReviewRecord::default();
        review.record_arrival();
        review.approve(Some(a.clone()), chrono::Utc::now());
        review.approve_again(b.clone(), chrono::Utc::now());
        assert_eq!(review.entries.len(), 2);
        assert_eq!(review.entries[0].approved_tip.as_deref(), Some(a.as_str()));
        assert_eq!(review.approved_tip(), Some(b.as_str()));
        assert!(review.is_approved());
    }

    /// A run's result is agent text, so a home directory in it is written as
    /// `~`, as it is for a failure reason.
    #[test]
    fn a_run_result_has_the_home_directory_written_as_tilde() {
        let Some(home) = dirs::home_dir().and_then(|h| h.into_os_string().into_string().ok())
        else {
            return;
        };
        let mut task = startable_task();
        let answer = format!("Updated {home}/Repo/x/src/foo.rs");
        task.record_activity(ActivityKind::RunResult {
            run: 1,
            result: slashit_activity::RunResult::from_provider(Ok(answer)),
        });
        let stored = task.activity.last().unwrap().kind.clone();
        assert_eq!(
            stored,
            ActivityKind::RunResult {
                run: 1,
                result: slashit_activity::RunResult::Available {
                    text: "Updated ~/Repo/x/src/foo.rs".into()
                },
            }
        );
    }

    /// A task the poller may start: `InProgress`, idle phase, no cleanup
    /// pending.
    fn startable_task() -> Task {
        let mut task = crate::test_helpers::create_test_task_full(
            "Startable",
            Uuid::new_v4(),
            TaskStatus::InProgress,
            0,
        );
        task.phase = TaskPhase::Idle;
        task.cleanup_in_flight = false;
        task
    }

    #[test]
    fn a_task_with_no_checkout_and_no_run_has_never_checked_out() {
        let task = startable_task();
        assert!(task.never_checked_out());
    }

    /// Each of these is evidence of a run, or of a checkout that a run could
    /// have used, so none of them proves that no provider was launched.
    #[test]
    fn any_recorded_checkout_run_or_handoff_means_the_task_has_checked_out() {
        let mut with_path = startable_task();
        with_path.worktree_path = Some("/checkouts/task".into());
        assert!(!with_path.never_checked_out());

        let mut with_branch = startable_task();
        with_branch.branch_name = Some("task-branch".into());
        assert!(!with_branch.never_checked_out());

        let mut with_run = startable_task();
        with_run.record_activity(ActivityKind::RunStarted {
            run: 1,
            addressing_feedback: false,
        });
        assert!(!with_run.never_checked_out());

        let mut with_handoff = startable_task();
        with_handoff.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: with_handoff.id,
            project_id: with_handoff.project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            stage: WorkerHandoffStage::Started {},
            acceptance: None,
            review_mode_unproven: false,
            reviewer_model: None,
        });
        assert!(!with_handoff.never_checked_out());
    }

    /// A move says nothing about a provider, so it does not by itself make the
    /// Task checked out.
    #[test]
    fn a_move_alone_leaves_the_task_never_checked_out() {
        let mut task = startable_task();
        task.record_activity(ActivityKind::Moved {
            from: slashit_activity::Column::Backlog,
            to: slashit_activity::Column::Queue,
        });
        assert!(task.never_checked_out());
    }

    #[test]
    fn is_ready_to_execute_is_true_for_an_ordinary_in_progress_idle_task() {
        assert!(startable_task().is_ready_to_execute());
    }

    #[test]
    fn is_ready_to_execute_is_false_for_a_queued_or_completed_task() {
        let mut queued = startable_task();
        queued.status = TaskStatus::Queue;
        assert!(!queued.is_ready_to_execute());

        let mut done = startable_task();
        done.status = TaskStatus::Done;
        assert!(!done.is_ready_to_execute());
    }

    #[test]
    fn is_ready_to_execute_is_false_while_an_earlier_phase_has_not_reached_idle() {
        let mut mid_run = startable_task();
        mid_run.phase = TaskPhase::Coding;
        assert!(!mid_run.is_ready_to_execute());
    }

    /// The mutation this unit closed: a task whose interrupted cleanup was
    /// never resolved must never be reported ready, even though its status
    /// and phase alone look exactly like an ordinary startable task. Before
    /// this fix, the regression test that was supposed to pin this
    /// (`executor_would_start` in `task_terminal_cleanup_lifecycle.rs`)
    /// duplicated the condition by hand and had already drifted -- it omitted
    /// this exact clause and so could not have caught its own removal. This
    /// test calls the production predicate directly, so it cannot drift the
    /// same way: deleting the `!cleanup_in_flight` clause from
    /// `is_ready_to_execute` fails this test.
    #[test]
    fn is_ready_to_execute_is_false_for_a_quarantined_task_even_though_status_and_phase_say_go() {
        let mut quarantined = startable_task();
        quarantined.cleanup_in_flight = true;
        assert!(
            !quarantined.is_ready_to_execute(),
            "a task with an unresolved cleanup must never be reported ready to execute"
        );
    }

    /// A task whose published branch has an unfinished restack is not started:
    /// the restack owns it (see `Task::republish_pending_refusal`).
    #[test]
    fn is_ready_to_execute_is_false_while_a_restack_of_its_branch_is_pending() {
        let mut pending = startable_task();
        pending.pending_republish = Some(PendingRepublish {
            parent_branch: "p".to_string(),
            parent_pr: 1,
            pr_number: Some(2),
            default_branch: "main".to_string(),
            fork_point: "a".repeat(40),
            previous_tip: "b".repeat(40),
            onto: "c".repeat(40),
            rewritten_tip: None,
        });
        assert!(!pending.is_ready_to_execute());
        assert!(pending.republish_pending_refusal().is_some());
        assert!(startable_task().republish_pending_refusal().is_none());
    }

    #[test]
    fn task_deserializes_legacy_workspace_id_into_worktree_id() {
        let task: Task = toml::from_str(LEGACY_TASK_TOML)
            .expect("legacy `workspace_id` record must still deserialize via the alias");
        assert_eq!(
            task.worktree_id,
            Some(Uuid::parse_str("33333333-3333-3333-3333-333333333333").unwrap()),
            "worktree_id should be populated from the legacy `workspace_id` key",
        );
        assert!(
            task.worker_handoff.is_none(),
            "historical Tasks have no guessed run evidence"
        );
    }

    #[test]
    fn task_deserializes_without_workspace_id_or_worktree_id() {
        // Belt-and-suspenders: a record with neither key present (the normal
        // case for any task that never had a worktree) must still load, with
        // worktree_id defaulting to None.
        let toml_str = LEGACY_TASK_TOML.replace(
            "workspace_id = \"33333333-3333-3333-3333-333333333333\"\n",
            "",
        );
        let task: Task = toml::from_str(&toml_str)
            .expect("record with no worktree reference at all must still deserialize");
        assert_eq!(task.worktree_id, None);
    }

    #[test]
    fn old_json_and_toml_tasks_load_without_worker_handoff_evidence() {
        let from_toml: Task =
            toml::from_str(LEGACY_TASK_TOML).expect("old Task TOML remains compatible");
        let mut old_json = serde_json::to_value(&from_toml).expect("Task IPC JSON");
        old_json.as_object_mut().unwrap().remove("worker_handoff");
        let from_json: Task =
            serde_json::from_value(old_json).expect("old JSON/IPC Task remains compatible");
        assert!(from_json.worker_handoff.is_none());
        assert!(!from_json.worker_handoff_confirmed);
    }

    /// A record written before `last_observed_model` existed loads with no
    /// observation, and its configured model is kept exactly as stored: nothing
    /// is inferred about what it was configured to before.
    #[test]
    fn old_task_records_load_without_an_observed_model_and_keep_their_configured_model() {
        let task: Task = toml::from_str(LEGACY_TASK_TOML).expect("old Task TOML remains compatible");
        assert_eq!(task.model, "test-model");
        assert_eq!(task.last_observed_model, None);

        let json = serde_json::to_value(&task).expect("serialize the Task");
        assert!(
            json.get("last_observed_model").is_none(),
            "an absent observation is not written"
        );
        let reloaded: Task = serde_json::from_value(json).expect("reload the Task");
        assert_eq!(reloaded.model, "test-model");
        assert_eq!(reloaded.last_observed_model, None);
    }

    /// A launch names the configured model, and nothing else: an empty or
    /// `"default"` value asks for the provider default, and an observed model
    /// never stands in for either.
    #[test]
    fn a_launch_names_the_configured_model_and_never_the_observed_one() {
        let mut task: Task = toml::from_str(LEGACY_TASK_TOML).expect("old Task TOML");
        assert_eq!(task.configured_model(), Some("test-model"));
        for default in ["", "default"] {
            task.model = default.to_string();
            task.last_observed_model = Some("claude-opus-4-0-20250514".to_string());
            assert_eq!(task.configured_model(), None, "{default:?}");
        }
        task.model = "haiku".to_string();
        assert_eq!(task.configured_model(), Some("haiku"));
        // The value is the provider's to interpret, so it is passed as stored.
        task.model = "Default".to_string();
        assert_eq!(task.configured_model(), Some("Default"));
    }

    fn recovered_task_with_decision(run: u32) -> (Task, NewAttemptDecision) {
        let mut task = startable_task();
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(run),
            branch: Some("task/example".into()),
            start_head: Some("a".repeat(40)),
            acceptance: None,
            stage: WorkerHandoffStage::RecoveryRequired {
                reason: "interrupted".into(),
                observed_commit: None,
            },
            review_mode_unproven: false,
            reviewer_model: None,
        });
        let decision = NewAttemptDecision {
            decision_id: Uuid::new_v4(),
            for_run: run,
            recovery_reason: "interrupted".into(),
            branch: "task/example".into(),
            checkout_path: "/checkouts/example".into(),
            observed_commit: None,
            expected_head: "a".repeat(40),
            dirty_fingerprint: "sha256:0".into(),
            dirty_paths: Vec::new(),
            instructions: None,
            authorized_at: chrono::Utc::now(),
        };
        task.new_attempt = Some(decision.clone());
        (task, decision)
    }

    #[test]
    fn a_new_attempt_decision_admits_only_when_confirmed_for_the_recovered_run() {
        let (mut task, _) = recovered_task_with_decision(2);
        assert!(!task.new_attempt_admits(), "an unconfirmed decision never admits");
        task.new_attempt_confirmed = true;
        assert!(task.new_attempt_admits());
        task.new_attempt.as_mut().unwrap().for_run = 1;
        assert!(!task.new_attempt_admits(), "a decision for an earlier run is stale");
    }

    #[test]
    fn a_new_attempt_decision_admits_nothing_once_the_recovery_is_no_longer_required() {
        let (mut task, _) = recovered_task_with_decision(1);
        task.new_attempt_confirmed = true;
        task.worker_handoff.as_mut().unwrap().stage = WorkerHandoffStage::Started {};
        assert!(!task.new_attempt_admits());
    }

    #[test]
    fn a_decision_is_persisted_but_its_confirmation_never_is() {
        let (mut task, _) = recovered_task_with_decision(1);
        task.new_attempt_confirmed = true;
        let json = serde_json::to_value(&task).expect("Task IPC JSON");
        assert!(json.get("new_attempt").is_some());
        assert!(json.get("new_attempt_confirmed").is_none());
        let back: Task = serde_json::from_value(json).expect("round trip");
        assert!(back.new_attempt.is_some());
        assert!(!back.new_attempt_confirmed);
        assert!(!back.new_attempt_admits());
    }

    #[test]
    fn tasks_without_a_new_attempt_decision_load_and_serialize_none() {
        let from_toml: Task =
            toml::from_str(LEGACY_TASK_TOML).expect("old Task TOML remains compatible");
        assert!(from_toml.new_attempt.is_none());
        let json = serde_json::to_value(&from_toml).expect("Task IPC JSON");
        assert!(json.get("new_attempt").is_none());
    }

    #[test]
    fn a_recovery_required_task_is_not_ready_and_needs_the_user() {
        let mut task = startable_task();
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: Some("task/example".into()),
            start_head: Some("a".repeat(40)),
            acceptance: None,
            stage: WorkerHandoffStage::RecoveryRequired {
                reason: "exact commit unknown".into(),
                observed_commit: None,
            },
            review_mode_unproven: false,
            reviewer_model: None,
        });
        assert!(!task.is_ready_to_execute());
        assert_eq!(task.needs_you(false), Some(AttentionReason::Recovery));
        assert!(task.worker_recovery_refusal().is_some());

        for stage in [
            WorkerHandoffStage::Started {},
            WorkerHandoffStage::CommittedAwaitingReview {
                commit: "b".repeat(40),
            },
        ] {
            task.worker_handoff.as_mut().unwrap().stage = stage;
            assert!(
                !task.is_ready_to_execute(),
                "unresolved durable stages must not become eligible"
            );
            assert!(
                task.worker_recovery_refusal().is_some(),
                "lifecycle retry/cleanup must be held too"
            );
        }
    }

    #[test]
    fn only_a_later_current_changes_request_supersedes_a_resolved_handoff() {
        let mut task = startable_task();
        let completed_at = chrono::Utc::now();
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: Some("task/example".into()),
            start_head: Some("a".repeat(40)),
            acceptance: None,
            stage: WorkerHandoffStage::ResolvedToAiReview {
                commit: "b".repeat(40),
            },
            review_mode_unproven: false,
            reviewer_model: None,
        });
        task.record_activity_at(completed_at, ActivityKind::RunCompleted { run: 1 });
        task.human_review.record_arrival();
        task.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("please revise".into()),
            completed_at + chrono::Duration::seconds(1),
        );

        assert!(task.resolved_worker_handoff_was_superseded());
        assert!(task.worker_recovery_refusal().is_none());
        assert!(task.is_ready_to_execute());
    }

    #[test]
    fn an_older_changes_request_does_not_supersede_a_later_resolved_handoff() {
        let mut task = startable_task();
        let prior_decision_at = chrono::Utc::now();
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: Some("task/example".into()),
            start_head: Some("a".repeat(40)),
            acceptance: None,
            stage: WorkerHandoffStage::ResolvedToAiReview {
                commit: "b".repeat(40),
            },
            review_mode_unproven: false,
            reviewer_model: None,
        });
        task.human_review.record_arrival();
        task.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("please revise".into()),
            prior_decision_at,
        );
        task.record_activity_at(
            prior_decision_at + chrono::Duration::seconds(1),
            ActivityKind::RunCompleted { run: 1 },
        );

        assert!(!task.resolved_worker_handoff_was_superseded());
        assert!(task.worker_recovery_refusal().is_some());
        assert!(!task.is_ready_to_execute());
    }

    /// A board written by a build that predates `cleanup_in_flight` loads with
    /// no interrupted cleanup recorded.
    ///
    /// The default has to be `false` and not merely present: `true` is the
    /// quarantine, so a default that leaned the other way would hold back every
    /// task on every existing installation the first time it started.
    #[test]
    fn a_task_written_before_the_field_existed_has_no_cleanup_in_flight() {
        assert!(
            !LEGACY_TASK_TOML.contains("cleanup_in_flight"),
            "this fixture only proves anything while it predates the field"
        );
        let task: Task = toml::from_str(LEGACY_TASK_TOML)
            .expect("a record written before the field existed must still deserialize");
        assert!(!task.cleanup_in_flight);
    }

    /// A board written before `branch_origin` existed loads with no origin
    /// recorded, rather than failing or claiming one it cannot know.
    #[test]
    fn a_task_written_before_branch_origin_existed_has_none() {
        assert!(
            !LEGACY_TASK_TOML.contains("branch_origin"),
            "this fixture only proves anything while it predates the field"
        );
        let task: Task = toml::from_str(LEGACY_TASK_TOML)
            .expect("a record written before the field existed must still deserialize");
        assert_eq!(task.branch_origin, None);

        let json = serde_json::to_value(&task).unwrap();
        let mut object = json.as_object().unwrap().clone();
        object.remove("branch_origin");
        let task: Task = serde_json::from_value(serde_json::Value::Object(object))
            .expect("a JSON task without the field must still deserialize");
        assert_eq!(task.branch_origin, None);
    }

    /// A recorded branch is read back and written out exactly as it was,
    /// whatever form an earlier version gave it, and a record with none
    /// stays without one: the recorded name is what a task is reattached by,
    /// so loading a board never renames a task's branch or gives it one.
    #[test]
    fn a_recorded_branch_of_any_form_reads_and_writes_unchanged() {
        assert!(
            !LEGACY_TASK_TOML.contains("branch_name"),
            "this fixture only proves anything while it records no branch"
        );
        let task: Task = toml::from_str(LEGACY_TASK_TOML).expect("a record with no branch");
        assert_eq!(task.branch_name, None);

        for branch in [
            "task-11111111",
            "task-11111111-1111-1111-1111-111111111111",
            "feature/login",
        ] {
            let toml_text = format!("{LEGACY_TASK_TOML}\nbranch_name = \"{branch}\"\n");
            let task: Task = toml::from_str(&toml_text).expect(branch);
            assert_eq!(task.branch_name.as_deref(), Some(branch));
            let written = toml::to_string(&task).unwrap();
            let reread: Task = toml::from_str(&written).expect(branch);
            assert_eq!(reread.branch_name.as_deref(), Some(branch));
        }
    }

    /// A record written before the default branch was kept, in TOML and
    /// in JSON, reads as a default base with no branch; and such an origin
    /// is written back exactly as it was read, so a board file an older
    /// version shares is not rewritten into something it cannot parse.
    #[test]
    fn a_legacy_default_base_reads_and_writes_as_it_always_did() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Holder {
            origin: BranchOrigin,
        }
        let legacy = BranchOrigin::DefaultBase { branch: None };

        let toml_text = "[origin]\nkind = \"default_base\"\n";
        let read: Holder = toml::from_str(toml_text).expect(toml_text);
        assert_eq!(read.origin, legacy);
        assert_eq!(toml::to_string(&read).unwrap(), toml_text);

        let json_text = r#"{"origin":{"kind":"default_base"}}"#;
        let read: Holder = serde_json::from_str(json_text).expect(json_text);
        assert_eq!(read.origin, legacy);
        assert_eq!(serde_json::to_string(&read).unwrap(), json_text);

        let resolved = Holder {
            origin: BranchOrigin::DefaultBase {
                branch: Some("main".to_string()),
            },
        };
        assert_eq!(
            serde_json::to_string(&resolved).unwrap(),
            r#"{"origin":{"kind":"default_base","branch":"main"}}"#
        );
        let toml_text = toml::to_string(&resolved).unwrap();
        assert_eq!(
            toml_text,
            "[origin]\nkind = \"default_base\"\nbranch = \"main\"\n"
        );
        assert_eq!(toml::from_str::<Holder>(&toml_text).unwrap(), resolved);
    }

    /// A Task or run record written before review modes existed loads as
    /// Automatic, and Automatic is not written back, so an unchanged Task keeps
    /// its stored form.
    #[test]
    fn a_record_written_before_review_modes_is_automatic_and_the_default_is_not_stored() {
        use crate::domain::task::{ReviewMode, WorkerHandoff, WorkerHandoffStage};
        let task = crate::test_helpers::create_test_task_full(
            "legacy",
            Uuid::new_v4(),
            TaskStatus::Backlog,
            0,
        );
        let stored = serde_json::to_value(&task).unwrap();
        assert!(stored.get("review_mode").is_none(), "the default is not written");
        let loaded: Task = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.review_mode, ReviewMode::Automatic);

        let mut manual = task.clone();
        manual.review_mode = ReviewMode::Manual;
        let stored = serde_json::to_value(&manual).unwrap();
        assert_eq!(stored["review_mode"], "manual");
        let loaded: Task = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.review_mode, ReviewMode::Manual);

        let handoff = WorkerHandoff {
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            acceptance: None,
            stage: WorkerHandoffStage::Started {},
            review_mode: ReviewMode::Automatic,
            review_mode_unproven: false,
            reviewer_model: None,
        };
        let stored = serde_json::to_value(&handoff).unwrap();
        assert!(stored.get("review_mode").is_none(), "a run's default is not written");
        let loaded: WorkerHandoff = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.review_mode, ReviewMode::Automatic);
    }

    /// The AI Reviewer model is stored as requested and read back unchanged. An
    /// unset reviewer is not written, so an unchanged Task keeps its stored
    /// form, and a record written before the field existed loads with none.
    #[test]
    fn a_reviewer_model_round_trips_and_an_unset_one_is_not_stored() {
        use crate::domain::task::{ReviewMode, WorkerHandoff, WorkerHandoffStage};
        let task = crate::test_helpers::create_test_task_full(
            "reviewed",
            Uuid::new_v4(),
            TaskStatus::Backlog,
            0,
        );
        let stored = serde_json::to_value(&task).unwrap();
        assert!(
            stored.get("reviewer_model").is_none(),
            "an unset reviewer is not written"
        );
        let loaded: Task = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.reviewer_model, None);

        let mut chosen = task.clone();
        chosen.reviewer_model = Some("claude-opus-4-6".to_string());
        let stored = serde_json::to_value(&chosen).unwrap();
        assert_eq!(stored["reviewer_model"], "claude-opus-4-6");
        let loaded: Task = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.reviewer_model.as_deref(), Some("claude-opus-4-6"));

        let handoff = WorkerHandoff {
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            acceptance: None,
            stage: WorkerHandoffStage::Started {},
            review_mode: ReviewMode::Automatic,
            review_mode_unproven: false,
            reviewer_model: Some("sonnet".to_string()),
        };
        let stored = serde_json::to_value(&handoff).unwrap();
        assert_eq!(stored["reviewer_model"], "sonnet");
        let loaded: WorkerHandoff = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.reviewer_model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn a_worker_model_is_checked_for_its_provider_and_never_substituted() {
        use crate::domain::task::{parse_worker_model, CodingProvider};
        // Claude takes its aliases, the provider default, and a full ID that no
        // catalog has to list. The identifier is kept as given, trimmed.
        for id in [
            "sonnet",
            "opus",
            "haiku",
            "default",
            "sonnet[1m]",
            "claude-sonnet-4-5-20250929",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            "claude-sonnet-4-5@20250929",
        ] {
            assert_eq!(parse_worker_model(CodingProvider::Claude, id).as_deref(), Ok(id), "{id}");
        }
        assert_eq!(parse_worker_model(CodingProvider::Claude, " opus \n").as_deref(), Ok("opus"));
        assert_eq!(
            parse_worker_model(CodingProvider::OpenCode, " ollama/dcostenco/prism-coder:4b ").as_deref(),
            Ok("ollama/dcostenco/prism-coder:4b")
        );
        for provider in [CodingProvider::Claude, CodingProvider::OpenCode] {
            for empty in ["", "   "] {
                let refusal = parse_worker_model(provider, empty).unwrap_err();
                assert!(refusal.contains("No model is chosen"), "{refusal}");
            }
        }
        // A Claude Worker takes no provider/model id, and no option-shaped or
        // malformed identifier.
        for id in [
            "ollama/llama3.2:3b",
            "son net",
            "--model",
            "-opus",
            "sonnet;rm",
            "sonnet[1m",
            "sonnet]1m[",
            "sonnet[[1m]]",
            "sonnet[]",
            &"a".repeat(201),
        ] {
            let refusal = parse_worker_model(CodingProvider::Claude, id).unwrap_err();
            assert!(refusal.contains("was not saved"), "{refusal}");
        }
        // An OpenCode Worker takes only provider/model, and nothing with whitespace.
        for id in ["default", "sonnet", "ollama/", "/llama3.2:3b", "ollama/llama 3"] {
            let refusal = parse_worker_model(CodingProvider::OpenCode, id).unwrap_err();
            assert!(refusal.contains("provider/model"), "{refusal}");
            assert!(refusal.contains("was not saved"), "{refusal}");
        }
    }

    #[test]
    fn an_automatic_review_needs_a_reviewer_and_a_manual_one_does_not() {
        use crate::domain::task::{check_automatic_has_reviewer, ReviewMode, AUTOMATIC_REVIEW_NEEDS_REVIEWER};
        assert_eq!(
            check_automatic_has_reviewer(ReviewMode::Automatic, None),
            Err(AUTOMATIC_REVIEW_NEEDS_REVIEWER.to_string())
        );
        assert!(check_automatic_has_reviewer(ReviewMode::Automatic, Some("sonnet")).is_ok());
        assert!(check_automatic_has_reviewer(ReviewMode::Manual, None).is_ok());
    }

    #[test]
    fn a_reviewer_model_is_kept_as_requested_or_refused() {
        use crate::domain::task::parse_reviewer_model;
        assert_eq!(parse_reviewer_model("").unwrap(), None);
        assert_eq!(parse_reviewer_model("  ").unwrap(), None);
        assert_eq!(
            parse_reviewer_model(" haiku ").unwrap().as_deref(),
            Some("haiku")
        );
        assert_eq!(
            parse_reviewer_model("claude-haiku-4-5-20251001")
                .unwrap()
                .as_deref(),
            Some("claude-haiku-4-5-20251001")
        );
        // The provider default would run whatever model the CLI chose.
        assert!(parse_reviewer_model("default")
            .unwrap_err()
            .contains("not allowed"));
        // A provider/model identifier names an OpenCode model, which Claude cannot run.
        assert!(parse_reviewer_model("ollama/llama3.2:3b")
            .unwrap_err()
            .contains("provider/model"));
        assert!(parse_reviewer_model("son net").is_err());
        // A case variant of the provider default is the same default, and a
        // leading dash would be read by the CLI as one of its options.
        assert!(parse_reviewer_model("Default").is_err());
        assert!(parse_reviewer_model("DEFAULT").is_err());
        assert!(parse_reviewer_model("--permission-mode").is_err());
        assert!(parse_reviewer_model(&"a".repeat(201)).is_err());
    }

    /// A board written before decisions were recorded, with no `human_review`
    /// at all, loads as a task nobody has reviewed yet. The earlier shape of
    /// that table, which nothing ever populated, is not read: it is refused
    /// like any other key this build does not declare.
    #[test]
    fn a_task_written_before_review_decisions_existed_has_an_empty_review_record() {
        assert!(!LEGACY_TASK_TOML.contains("human_review"));
        let task: Task = toml::from_str(LEGACY_TASK_TOML).expect("no human_review table");
        assert_eq!(task.human_review, HumanReviewRecord::default());

        let earlier_shape = format!(
            "{LEGACY_TASK_TOML}\n[human_review]\napproved = true\napprover = \"someone\"\nfeedback = \"old\"\n"
        );
        assert!(task.human_review.current_decision().is_none());
        assert!(task.human_review.pending_feedback().is_empty());
        let error = toml::from_str::<Task>(&earlier_shape).expect_err("the earlier, unused shape");
        assert!(error.message().contains("unknown field"), "{error}");
    }

    /// `Started` and `CompletedLocally` are written as empty struct variants so
    /// that an extra key on them is refused. Their serialized form, which the
    /// frontend's own models read over IPC, is what the unit variants wrote.
    #[test]
    fn the_empty_variants_keep_the_wire_shape_of_unit_variants() {
        assert_eq!(
            serde_json::to_string(&WorkerHandoffStage::Started {}).unwrap(),
            r#"{"state":"started"}"#
        );
        assert_eq!(
            serde_json::to_string(&ActivityKind::CompletedLocally {}).unwrap(),
            r#"{"type":"completed_locally"}"#
        );
        assert_eq!(
            serde_json::from_str::<WorkerHandoffStage>(r#"{"state":"started"}"#).unwrap(),
            WorkerHandoffStage::Started {}
        );
        assert!(serde_json::from_str::<WorkerHandoffStage>(r#"{"state":"started","x":1}"#).is_err());
        assert!(serde_json::from_str::<ActivityKind>(r#"{"type":"completed_locally","x":1}"#).is_err());
    }

    #[test]
    fn review_history_round_trips_through_the_task_file_and_ipc() {
        #[derive(Serialize, Deserialize)]
        struct File {
            tasks: Vec<Task>,
        }
        let mut task = startable_task();
        task.human_review.record_arrival();
        task.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("handle \"quotes\"\nand newlines".to_string()),
            chrono::Utc::now(),
        );
        task.human_review.record_arrival();
        task.human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        task.human_review.pr_error = Some("gh failed".to_string());

        let toml_text = toml::to_string_pretty(&File {
            tasks: vec![task.clone()],
        })
        .unwrap();
        let loaded: File = toml::from_str(&toml_text).expect(&toml_text);
        assert_eq!(
            loaded.tasks[0].human_review, task.human_review,
            "{toml_text}"
        );

        let json = serde_json::to_string(&task).unwrap();
        let loaded: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.human_review, task.human_review);
    }

    #[test]
    fn the_current_decision_belongs_to_the_current_arrival_only() {
        let mut review = HumanReviewRecord::default();
        review.record_arrival();
        assert!(review.current_decision().is_none());

        review.push(
            HumanReviewDecision::ChangesRequested,
            Some("fix it".into()),
            chrono::Utc::now(),
        );
        assert_eq!(review.pending_feedback(), vec!["fix it"]);
        assert!(!review.is_approved());

        // The rerun that answered the request brings the task back.
        review.record_arrival();
        assert!(review.current_decision().is_none());
        assert!(review.pending_feedback().is_empty());

        review.push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        assert!(review.is_approved());
        assert_eq!(
            review
                .entries
                .iter()
                .map(|e| (e.sequence, e.arrival))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 2)]
        );

        // An approval never carries over to changes a later run produced.
        review.pr_error = Some("stale".into());
        review.record_arrival();
        assert!(!review.is_approved());
        assert_eq!(review.pr_error, None);
    }

    /// A task a run has just carried into Human Review.
    fn arrived_in_review() -> Task {
        let mut task = startable_task();
        task.status = TaskStatus::HumanReview;
        task.human_review.record_arrival();
        task
    }

    #[test]
    fn attention_follows_the_review_through_every_decision() {
        let mut task = arrived_in_review();
        assert_eq!(task.needs_you(false), Some(AttentionReason::Review));

        // Request Changes records the request and queues the task in one write.
        task.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("again".into()),
            chrono::Utc::now(),
        );
        task.status = TaskStatus::Queue;
        assert_eq!(task.needs_you(false), None, "queued");
        task.status = TaskStatus::InProgress;
        assert_eq!(task.needs_you(false), None, "running");
        task.status = TaskStatus::AiReview;
        assert_eq!(task.needs_you(false), None, "under AI review");

        // The next run brings it back: a new arrival, undecided again.
        task.status = TaskStatus::HumanReview;
        task.human_review.record_arrival();
        assert_eq!(task.needs_you(false), Some(AttentionReason::Review));

        task.human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        assert_eq!(task.needs_you(false), None, "approved, nothing failed");

        task.human_review.pr_error = Some("gh: HTTP 422".into());
        assert_eq!(task.needs_you(false), Some(AttentionReason::PrNotCreated));
        assert_eq!(
            task.needs_you(true),
            None,
            "while a retry is opening the pull request"
        );

        task.pr_url = Some("https://github.com/o/r/pull/1".into());
        assert_eq!(
            task.needs_you(false),
            None,
            "a linked pull request outranks the old failure"
        );
    }

    /// A change request made on a task that was then moved back into Human
    /// Review by hand is not an undecided review.
    #[test]
    fn human_review_with_changes_requested_is_not_an_undecided_review() {
        let mut task = arrived_in_review();
        task.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("again".into()),
            chrono::Utc::now(),
        );
        assert_eq!(task.needs_you(false), None);
    }

    #[test]
    fn only_error_among_the_other_statuses_needs_the_user() {
        for status in [
            TaskStatus::Backlog,
            TaskStatus::Queue,
            TaskStatus::InProgress,
            TaskStatus::AiReview,
            TaskStatus::PrCreated,
            TaskStatus::Done,
        ] {
            let mut task = startable_task();
            task.status = status.clone();
            assert_eq!(task.needs_you(false), None, "{status:?}");
        }
        let mut failed = startable_task();
        failed.status = TaskStatus::Error;
        assert_eq!(failed.needs_you(false), Some(AttentionReason::Failed));
    }

    fn integration(state: crate::domain::IntegrationState) -> crate::domain::LocalIntegration {
        crate::domain::LocalIntegration {
            state,
            target_branch: "main".into(),
            target_old_oid: "a".repeat(40),
            approved_tip: "b".repeat(40),
            result_oid: "c".repeat(40),
            strategy: crate::domain::IntegrationStrategy::FastForward,
            checkout_path: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            completes_task: false,
        }
    }

    /// Both places a pending record can sit: an approved task still in Human
    /// Review (Complete and Integrate), and a task completed earlier
    /// (Integrate after completion).
    #[test]
    fn a_pending_integration_needs_the_user_until_it_is_integrated_or_discarded() {
        use crate::domain::IntegrationState::{Integrated, Pending};
        let mut review = arrived_in_review();
        review
            .human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        assert_eq!(review.needs_you(false), None);
        review.local_integration = Some(integration(Pending));
        assert_eq!(
            review.needs_you(false),
            Some(AttentionReason::IntegrationUnfinished)
        );
        assert_eq!(
            review.needs_you(true),
            Some(AttentionReason::IntegrationUnfinished),
            "a pull request flag does not hide it"
        );
        review.human_review.pr_error = Some("gh failed".into());
        assert_eq!(
            review.needs_you(false),
            Some(AttentionReason::IntegrationUnfinished),
            "it outranks PR not created"
        );
        review.local_integration = Some(integration(Integrated));
        assert_eq!(
            review.needs_you(false),
            Some(AttentionReason::PrNotCreated),
            "Integrated asks nothing of its own"
        );
        review.local_integration = None;
        assert_eq!(
            review.needs_you(false),
            Some(AttentionReason::PrNotCreated),
            "nor does a discarded record"
        );

        let mut done = startable_task();
        done.status = TaskStatus::Done;
        done.local_integration = Some(integration(Pending));
        assert_eq!(
            done.needs_you(false),
            None,
            "a Done task not completed locally offers no Resume or Discard"
        );
        done.record_activity(ActivityKind::CompletedLocally {});
        assert_eq!(
            done.needs_you(false),
            Some(AttentionReason::IntegrationUnfinished)
        );
        done.local_integration = Some(integration(Integrated));
        assert_eq!(done.needs_you(false), None);

        // A new arrival that is not decided yet asks for its review.
        let mut again = arrived_in_review();
        again.local_integration = Some(integration(Pending));
        assert_eq!(again.needs_you(false), Some(AttentionReason::Review));

        let mut failed = startable_task();
        failed.status = TaskStatus::Error;
        failed.local_integration = Some(integration(Pending));
        assert_eq!(
            failed.needs_you(false),
            Some(AttentionReason::Failed),
            "a failure is repaired first"
        );

        let mut queued = startable_task();
        queued.status = TaskStatus::Queue;
        queued.local_integration = Some(integration(Pending));
        assert_eq!(
            queued.needs_you(false),
            None,
            "no controls to finish it are offered in this status"
        );
    }

    #[test]
    fn only_a_pending_integration_keeps_a_task_from_changing_status() {
        use crate::domain::IntegrationState::{Integrated, Pending};
        let mut task = arrived_in_review();
        task.human_review.approve(None, chrono::Utc::now());
        assert_eq!(task.integration_unfinished_refusal(), None, "no record");
        task.local_integration = Some(integration(Integrated));
        assert_eq!(
            task.integration_unfinished_refusal(),
            None,
            "a finished record holds nothing"
        );
        task.local_integration = Some(integration(Pending));
        assert_eq!(
            task.integration_unfinished_refusal().as_deref(),
            Some(INTEGRATION_UNFINISHED_REFUSAL)
        );

        let mut done = startable_task();
        done.status = TaskStatus::Done;
        done.local_integration = Some(integration(Pending));
        assert_eq!(
            done.integration_unfinished_refusal(),
            None,
            "not completed locally: no control to finish it"
        );
        done.record_activity(ActivityKind::CompletedLocally {});
        assert!(done.integration_unfinished_refusal().is_some());

        let mut stranded = startable_task();
        stranded.status = TaskStatus::Backlog;
        stranded.local_integration = Some(integration(Pending));
        assert_eq!(
            stranded.integration_unfinished_refusal(),
            None,
            "no control exists there, so it must not pin the task"
        );
    }

    /// Nothing about attention is stored, so a restart derives the same
    /// answers from the task file alone.
    #[test]
    fn attention_is_derived_again_from_the_task_file_after_a_restart() {
        #[derive(Serialize, Deserialize)]
        struct File {
            tasks: Vec<Task>,
        }
        let mut failed = startable_task();
        failed.status = TaskStatus::Error;
        let undecided = arrived_in_review();
        let mut pr_failed = arrived_in_review();
        pr_failed
            .human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        pr_failed.human_review.pr_error = Some("gh failed".into());

        let mut unfinished = arrived_in_review();
        unfinished
            .human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        unfinished.local_integration = Some(integration(crate::domain::IntegrationState::Pending));
        let mut unfinished_done = startable_task();
        unfinished_done.status = TaskStatus::Done;
        unfinished_done.record_activity(ActivityKind::CompletedLocally {});
        unfinished_done.local_integration =
            Some(integration(crate::domain::IntegrationState::Pending));

        let tasks = vec![failed, undecided, pr_failed, unfinished, unfinished_done];
        let toml_text = toml::to_string_pretty(&File {
            tasks: tasks.clone(),
        })
        .unwrap();
        assert!(
            !toml_text.contains("attention") && !toml_text.contains("needs_you"),
            "{toml_text}"
        );
        let loaded: File = toml::from_str(&toml_text).unwrap();
        let reasons: Vec<_> = loaded.tasks.iter().map(|t| t.needs_you(false)).collect();
        assert_eq!(
            reasons,
            vec![
                Some(AttentionReason::Failed),
                Some(AttentionReason::Review),
                Some(AttentionReason::PrNotCreated),
                Some(AttentionReason::IntegrationUnfinished),
                Some(AttentionReason::IntegrationUnfinished),
            ]
        );
    }

    /// A board written before activity was recorded loads with none, and is
    /// written back without an `activity` key until something happens.
    #[test]
    fn a_task_written_before_activity_existed_loads_with_none() {
        assert!(!LEGACY_TASK_TOML.contains("activity"));
        let task: Task = toml::from_str(LEGACY_TASK_TOML).expect("no activity");
        assert!(task.activity.is_empty());
        assert!(!toml::to_string(&task).unwrap().contains("activity"));
    }

    /// Recorded milestones are what the task file holds, and read back the
    /// same after a restart, in TOML and over IPC.
    #[test]
    fn a_home_directory_is_found_however_the_path_is_written() {
        for (home, text, expected) in [
            (
                "/home/me",
                "in /home/me/src and /home/meg/x",
                "in ~/src and /home/meg/x",
            ),
            ("/home/me/", "cd /home/me", "cd ~"),
            (r"C:\Users\Me", r"at C:\Users\Me\repo", r"at ~\repo"),
            (
                r"C:\Users\Me",
                "at C:/Users/Me/repo and c:\\users\\me\\x",
                "at ~/repo and ~\\x",
            ),
            (r"\\?\C:\Users\Me", r"at C:\Users\Me\repo", r"at ~\repo"),
            (
                r"C:\",
                r"C:\Program Files and ABC:",
                r"C:\Program Files and ABC:",
            ),
            ("/", "/etc/hosts", "/etc/hosts"),
            ("/home/mé", "in /home/mé/ü", "in ~/ü"),
        ] {
            assert_eq!(with_home_as_tilde(text, home), expected, "{home}: {text}");
        }
    }

    /// A failure reason names no path under the user's home and keeps no
    /// credential, whichever producer wrote it.
    #[test]
    fn failure_reasons_do_not_record_the_home_directory_or_credentials() {
        let Some(home) = dirs::home_dir()
            .and_then(|h| h.into_os_string().into_string().ok())
            .map(|h| h.trim_end_matches(['/', '\\']).to_string())
            .filter(|h| h.contains(['/', '\\']))
        else {
            return;
        };
        let mut task = crate::test_helpers::create_test_task("t");
        task.record_activity(ActivityKind::DeliveryFailed {
            reason: format!(
                "git push failed in {home}/.local/share/slashit/worktrees/t: \
                 https://oauth2:glpat-0123456789abcdefghij@gitlab.com/o/r.git"
            ),
        });
        assert_eq!(
            task.activity[0].kind,
            ActivityKind::DeliveryFailed {
                reason: "git push failed in ~/.local/share/slashit/worktrees/t: https://***@gitlab.com/o/r.git".into()
            }
        );
    }

    #[test]
    fn activity_round_trips_through_the_task_file_and_ipc() {
        #[derive(Serialize, Deserialize)]
        struct File {
            tasks: Vec<Task>,
        }
        let mut task = startable_task();
        let run = task.next_run();
        task.record_activity(ActivityKind::RunStarted {
            run,
            addressing_feedback: false,
        });
        task.record_activity(ActivityKind::RunFailed {
            run: Some(run),
            reason: "exit 1".into(),
        });
        let from = task.status.clone();
        task.status = TaskStatus::Queue;
        task.record_move(&from);
        assert_eq!(task.next_run(), 2);

        let toml_text = toml::to_string_pretty(&File {
            tasks: vec![task.clone()],
        })
        .unwrap();
        let loaded: File = toml::from_str(&toml_text).expect(&toml_text);
        assert_eq!(loaded.tasks[0].activity, task.activity, "{toml_text}");
        let json = serde_json::to_string(&task).unwrap();
        let loaded: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.activity, task.activity);
    }

    #[test]
    fn reopening_review_of_a_published_task_retires_the_approval_into_history() {
        let tip = "1".repeat(40);
        let mut task = startable_task();
        task.human_review.record_arrival();
        task.human_review.approve(Some(tip.clone()), chrono::Utc::now());
        task.human_review.pr_error = Some("an earlier delivery failed".into());
        task.qa_signoff = Some(QaSignoff {
            status: QaStatus::Approved,
            issues_found: Vec::new(),
            timestamp: chrono::Utc::now(),
            session_id: Uuid::new_v4(),
        });
        task.branch_name = Some("task-branch".into());
        task.worktree_path = Some("/tmp/checkout".into());
        task.pr_url = Some("https://github.com/BarraDev/slashit/pull/9".into());
        task.status = TaskStatus::PrCreated;
        let arrival = task.human_review.arrivals;

        task.status = TaskStatus::HumanReview;
        task.record_move(&TaskStatus::PrCreated);

        assert_eq!(task.human_review.arrivals, arrival + 1);
        assert!(task.human_review.current_decision().is_none());
        assert_eq!(task.human_review.entries.len(), 1, "history is not rewritten");
        assert_eq!(task.human_review.entries[0].approved_tip.as_deref(), Some(tip.as_str()));
        assert_eq!(task.human_review.pr_error, None);
        assert!(task.qa_signoff.is_none());
        assert_eq!(task.branch_name.as_deref(), Some("task-branch"));
        assert_eq!(task.worktree_path.as_deref(), Some("/tmp/checkout"));
        assert!(task.pr_url.is_some());
        let kinds: Vec<_> = task.activity.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                ActivityKind::Moved { from: ActivityColumn::PrCreated, to: ActivityColumn::HumanReview },
                ActivityKind::ReadyForReview { arrival: arrival + 1 },
            ]
        );
    }

    #[test]
    fn a_move_is_recorded_only_when_the_column_changes() {
        let mut task = startable_task();
        task.record_move(&TaskStatus::InProgress);
        assert!(task.activity.is_empty());
        task.status = TaskStatus::Queue;
        task.record_move(&TaskStatus::Error);
        assert_eq!(
            task.activity[0].kind,
            ActivityKind::Moved {
                from: ActivityColumn::Error,
                to: ActivityColumn::Queue
            }
        );
    }

    /// A merged or closed pull request is a milestone once, however often
    /// its state is observed; an open one is none.
    #[test]
    fn pull_request_states_are_recorded_once() {
        let mut task = startable_task();
        for _ in 0..3 {
            task.record_pr_state(7, "OPEN");
            task.record_pr_state(7, "MERGED");
            task.record_pr_state(7, "merged");
        }
        assert_eq!(task.activity.len(), 1);
        assert_eq!(task.activity[0].kind, ActivityKind::PrMerged { number: 7 });
    }

    #[test]
    fn pr_create_unconfirmed_round_trips_through_toml_and_json() {
        #[derive(Serialize, Deserialize)]
        struct File {
            tasks: Vec<Task>,
        }
        let record = UnconfirmedPrCreate {
            branch: "task-branch".to_string(),
            commit: "a".repeat(40),
            started_at: chrono::Utc::now(),
        };
        let mut task = startable_task();
        task.pr_create_unconfirmed = Some(record.clone());

        let toml_text = toml::to_string_pretty(&File {
            tasks: vec![task.clone()],
        })
        .unwrap();
        let loaded: File = toml::from_str(&toml_text).expect(&toml_text);
        assert_eq!(
            loaded.tasks[0].pr_create_unconfirmed.as_ref(),
            Some(&record),
            "{toml_text}"
        );

        let json = serde_json::to_string(&task).unwrap();
        let loaded: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(
            loaded.pr_create_unconfirmed.as_ref(),
            Some(&record),
            "{json}"
        );
    }

    #[test]
    fn an_unconfirmed_pr_create_needs_the_user_until_it_is_resolved() {
        let mut task = arrived_in_review();
        task.human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        assert_eq!(task.needs_you(false), None);

        task.pr_create_unconfirmed = Some(UnconfirmedPrCreate {
            branch: "task-branch".to_string(),
            commit: "a".repeat(40),
            started_at: chrono::Utc::now(),
        });
        assert_eq!(
            task.needs_you(false),
            Some(AttentionReason::PrCreateUnconfirmed)
        );
        assert_eq!(
            task.needs_you(true),
            None,
            "a pull request being opened right now is the attempt SlashIt is waiting on"
        );

        task.pr_create_unconfirmed = None;
        assert_eq!(
            task.needs_you(false),
            None,
            "a resolved record asks nothing"
        );
    }

    fn unresolved_pr_create() -> UnconfirmedPrCreate {
        UnconfirmedPrCreate {
            branch: "task-branch".to_string(),
            commit: "a".repeat(40),
            started_at: chrono::Utc::now(),
        }
    }

    fn approved_in_review() -> Task {
        let mut task = arrived_in_review();
        task.human_review
            .push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        task
    }

    #[test]
    fn an_undecided_arrival_is_reviewed_before_an_unresolved_pr_create() {
        let mut task = arrived_in_review();
        task.pr_create_unconfirmed = Some(unresolved_pr_create());
        assert_eq!(task.needs_you(false), Some(AttentionReason::Review));
        assert_eq!(
            task.needs_you(true),
            None,
            "a pull request being opened right now suppresses the review too"
        );
    }

    #[test]
    fn an_unresolved_attempt_is_not_shown_as_a_confirmed_failure() {
        let mut task = approved_in_review();
        task.human_review.pr_error = Some("GitHub refused the pull request.".to_string());
        assert_eq!(task.needs_you(false), Some(AttentionReason::PrNotCreated));

        task.pr_create_unconfirmed = Some(unresolved_pr_create());
        assert_eq!(
            task.needs_you(false),
            Some(AttentionReason::PrCreateUnconfirmed),
            "the earlier refusal is not the outcome: the attempt's answer is unknown"
        );
    }

    #[test]
    fn a_verified_link_settles_the_unresolved_record() {
        let mut task = approved_in_review();
        task.human_review.pr_error = Some("GitHub refused the pull request.".to_string());
        task.pr_create_unconfirmed = Some(unresolved_pr_create());
        assert_eq!(
            task.needs_you(false),
            Some(AttentionReason::PrCreateUnconfirmed)
        );

        // A link clears the record and leaves the pull request linked, so the
        // earlier refusal no longer asks anything either.
        task.pr_create_unconfirmed = None;
        task.pr_url = Some("https://github.com/example/repo/pull/1".to_string());
        assert_eq!(task.needs_you(false), None);
    }

    #[test]
    fn a_confirmed_discard_settles_the_record_to_the_no_pull_request_state() {
        let mut task = approved_in_review();
        task.human_review.pr_error = Some("GitHub refused the pull request.".to_string());
        task.pr_create_unconfirmed = Some(unresolved_pr_create());

        // A discard clears the record and records that no pull request exists.
        task.pr_create_unconfirmed = None;
        task.human_review.pr_error = Some(
            "You confirmed that no pull request exists. Retry to open one.".to_string(),
        );
        assert_eq!(task.needs_you(false), Some(AttentionReason::PrNotCreated));
    }

    #[test]
    fn worker_recovery_outranks_an_unresolved_pr_create() {
        let mut task = startable_task();
        task.pr_create_unconfirmed = Some(unresolved_pr_create());
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id: task.project_id,
            repository_id: None,
            run: Some(1),
            branch: Some("task/example".into()),
            start_head: Some("a".repeat(40)),
            acceptance: None,
            stage: WorkerHandoffStage::RecoveryRequired {
                reason: "exact commit unknown".into(),
                observed_commit: None,
            },
            review_mode_unproven: false,
            reviewer_model: None,
        });
        assert_eq!(task.needs_you(false), Some(AttentionReason::Recovery));
    }

    /// Every origin survives the task file (TOML) and IPC (JSON) unchanged.
    #[test]
    fn branch_origin_round_trips_through_toml_and_json() {
        #[derive(Serialize, Deserialize)]
        struct File {
            tasks: Vec<Task>,
        }
        for origin in [
            BranchOrigin::DefaultBase { branch: None },
            BranchOrigin::DefaultBase {
                branch: Some("main".to_string()),
            },
            BranchOrigin::Stacked {
                parent_branch: "task-parent".to_string(),
            },
            BranchOrigin::LocalBase {
                branch: "trunk".to_string(),
            },
        ] {
            let mut task = startable_task();
            task.branch_origin = Some(origin.clone());

            let toml_text = toml::to_string_pretty(&File {
                tasks: vec![task.clone()],
            })
            .unwrap();
            let loaded: File = toml::from_str(&toml_text).expect(&toml_text);
            assert_eq!(
                loaded.tasks[0].branch_origin.as_ref(),
                Some(&origin),
                "{toml_text}"
            );

            let json = serde_json::to_string(&task).unwrap();
            let loaded: Task = serde_json::from_str(&json).unwrap();
            assert_eq!(loaded.branch_origin.as_ref(), Some(&origin), "{json}");
        }
    }

    #[test]
    fn an_approval_carries_the_commit_it_approved_and_only_an_unrecorded_one_can_be_reconfirmed() {
        let mut review = HumanReviewRecord::default();
        review.record_arrival();
        review.approve(Some("a".repeat(40)), chrono::Utc::now());
        assert_eq!(review.approved_tip(), Some("a".repeat(40).as_str()));
        assert!(
            !review.reconfirm_tip(&"b".repeat(40)),
            "a recorded commit is not replaced"
        );
        assert_eq!(review.approved_tip(), Some("a".repeat(40).as_str()));

        let mut legacy = HumanReviewRecord::default();
        legacy.record_arrival();
        legacy.approve(None, chrono::Utc::now());
        assert_eq!(legacy.approved_tip(), None);
        assert!(legacy.reconfirm_tip(&"b".repeat(40)));
        assert!(legacy.entries[0].tip_reconfirmed);
        assert_eq!(legacy.approved_tip(), Some("b".repeat(40).as_str()));

        // Going back to work retires the approval, and with it the commit.
        legacy.withdraw_approval();
        assert_eq!(legacy.approved_tip(), None);
        assert!(!legacy.reconfirm_tip(&"c".repeat(40)));
    }

    #[test]
    fn records_written_before_approved_commits_and_integrations_load_unchanged() {
        let entry: HumanReviewEntry = serde_json::from_value(serde_json::json!({
            "sequence": 1, "arrival": 1, "decision": "approved", "decided_at": "2024-01-01T00:00:00Z"
        }))
        .expect("an earlier entry");
        assert_eq!((entry.approved_tip, entry.tip_reconfirmed), (None, false));
        let task: Task = toml::from_str(LEGACY_TASK_TOML).expect("an earlier task");
        assert!(task.local_integration.is_none());
        let written = toml::to_string(&task).unwrap();
        assert!(
            !written.contains("local_integration"),
            "an absent record is not written"
        );
    }

    #[test]
    fn a_held_merge_refuses_done_from_every_other_column() {
        for status in [
            TaskStatus::Backlog,
            TaskStatus::Queue,
            TaskStatus::InProgress,
            TaskStatus::AiReview,
            TaskStatus::HumanReview,
            TaskStatus::PrCreated,
            TaskStatus::Error,
            TaskStatus::Done,
        ] {
            let mut task = crate::test_helpers::create_test_task_full("held", Uuid::new_v4(), status.clone(), 0);
            assert_eq!(task.done_move_refusal(), None, "{status:?}: not held");
            task.pr_url = Some("https://github.com/o/r/pull/9".into());
            task.merged_delivery_hold = Some(crate::domain::publication::MergedDeliveryHold {
                pr_url: "https://github.com/o/r/pull/9".into(),
                head_oid: "2".repeat(40),
                merge_commit: "3".repeat(40),
                message: "held".into(),
            });
            let refusal = task.done_move_refusal();
            assert_eq!(refusal.is_some(), status != TaskStatus::Done, "{status:?}");
            let in_review = matches!(status, TaskStatus::PrCreated | TaskStatus::HumanReview);
            if let Some(refusal) = refusal {
                assert!(refusal.contains("Reconcile merged delivery"), "{status:?}: {refusal}");
                assert!(refusal.contains("acknowledgment"), "{status:?}: {refusal}");
                assert_eq!(refusal.contains("back to Human Review and approve"), !in_review, "{status:?}: {refusal}");
                // Approval happens only in Human Review, never in PR Created.
                assert!(refusal.contains("Human Review"), "{status:?}: {refusal}");
                assert_eq!(refusal.contains("approval, which is given in Human Review"), in_review, "{status:?}: {refusal}");
                // Neither can finish a pull request that already merged.
                assert!(!refusal.contains("Wait for the merge"), "{status:?}: {refusal}");
                assert!(!refusal.contains("without delivery"), "{status:?}: {refusal}");
                assert!(!refusal.contains("No pull request is linked"), "{status:?}: {refusal}");
            }
        }
    }

    #[test]
    fn a_hold_refuses_done_when_no_pull_request_is_linked() {
        for status in [TaskStatus::PrCreated, TaskStatus::HumanReview, TaskStatus::Backlog] {
            let mut task = crate::test_helpers::create_test_task_full("unlinked", Uuid::new_v4(), status.clone(), 0);
            task.merged_delivery_hold = Some(crate::domain::publication::MergedDeliveryHold {
                pr_url: "https://github.com/o/r/pull/9".into(),
                head_oid: "2".repeat(40),
                merge_commit: "3".repeat(40),
                message: "held".into(),
            });
            let refusal = task.done_move_refusal().expect("unverified");
            assert!(refusal.contains("link https://github.com/o/r/pull/9 again first"), "{status:?}: {refusal}");
            assert!(refusal.contains("Reconcile merged delivery"), "{status:?}: {refusal}");
        }
    }

    #[test]
    fn a_hold_for_another_pull_request_refuses_done_only_beside_a_recorded_merge() {
        let held_elsewhere = |status, state: &str| {
            let mut task = crate::test_helpers::create_test_task_full("relinked", Uuid::new_v4(), status, 0);
            let url = "https://github.com/o/r/pull/10".to_string();
            task.pr_url = Some(url.clone());
            task.external_refs.push(ExternalRef::GithubPr {
                url,
                number: 10,
                repo: "o/r".into(),
                state: Some(state.into()),
                merge_commit: None,
            });
            task.merged_delivery_hold = Some(crate::domain::publication::MergedDeliveryHold {
                pr_url: "https://github.com/o/r/pull/9".into(),
                head_oid: "2".repeat(40),
                merge_commit: "3".repeat(40),
                message: "held".into(),
            });
            task
        };
        // The current pull request is open: it did not merge, and nothing says so.
        assert_eq!(held_elsewhere(TaskStatus::HumanReview, "OPEN").done_move_refusal(), None);
        let open = held_elsewhere(TaskStatus::PrCreated, "OPEN").done_move_refusal().expect("not delivered");
        assert!(open.contains("Wait for the merge"), "{open}");
        // It merged too, and its own hold may have been replaced by this one.
        for status in [TaskStatus::HumanReview, TaskStatus::PrCreated, TaskStatus::Backlog] {
            let merged = held_elsewhere(status, "MERGED").done_move_refusal().expect("unverified");
            assert!(merged.contains("Reconcile merged delivery"), "{merged}");
        }
    }
}
