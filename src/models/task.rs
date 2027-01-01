// SPDX-License-Identifier: MPL-2.0
use serde::{Deserialize, Serialize};
pub use slashit_attention::AttentionReason;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ref_type")]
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
    },
    #[serde(rename = "gitlab_issue")]
    GitlabIssue { url: String },
    #[serde(rename = "jira_ticket")]
    JiraTicket { key: String, project: String },
    #[serde(rename = "linear_ticket")]
    LinearTicket { id: String },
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

/// The coding Worker that runs a Task. Mirrors the backend's `CodingProvider`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CodingProvider {
    #[default]
    Claude,
    OpenCode,
}

/// How a Task's finished coding run is reviewed. Mirrors the backend's
/// `ReviewMode`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReviewMode {
    #[default]
    Automatic,
    Manual,
}

impl ReviewMode {
    /// True for the default mode, which is omitted from stored records.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub id: Uuid,
    pub project_id: Uuid,
    pub title: String,
    pub description: Option<String>,
    /// The commit an agent-prepared public description was written for; the
    /// backend clears it when a person edits or resets the description.
    #[serde(default)]
    pub pr_description_for: Option<String>,
    pub status: TaskStatus,
    pub model: String,
    /// Which coding Worker runs the Task. Absent on older records: Claude.
    #[serde(default)]
    pub provider: CodingProvider,
    /// How the Task's coding runs are reviewed. Absent on older records:
    /// Automatic.
    #[serde(default)]
    pub review_mode: ReviewMode,
    /// The AI Reviewer model as configured. Absent when no reviewer is chosen,
    /// and then an automatic AI Review does not start.
    #[serde(default)]
    pub reviewer_model: Option<String>,
    /// Evidence only: the model the provider last reported for a run. It never
    /// changes `model`, the configured policy.
    #[serde(default)]
    pub last_observed_model: Option<String>,
    pub planning_mode: bool,
    pub dependencies: Vec<Uuid>,
    pub workspace_id: Option<Uuid>,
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
    #[serde(default)]
    pub human_review: HumanReviewRecord,
    /// The latest explicit publication of a commit to the pull request. Not an approval.
    #[serde(default)]
    pub pr_publication: Option<PrPublication>,
    /// What the branch starts from, as the backend recorded it (`kind` and,
    /// when stacked, `parent_branch`). Read only to know a Task is stacked.
    #[serde(default)]
    pub branch_origin: Option<serde_json::Value>,
    /// The recorded disposition of a stacked candidate as superseded by a
    /// merged pull request, if any. Mirrors the backend's `StackSupersession`.
    #[serde(default)]
    pub stack_supersession: Option<StackSupersessionRecord>,
    /// A request to open a pull request that SlashIt sent and never learned
    /// the outcome of. While it is set a pull request may exist that `pr_url`
    /// does not name. Mirrors the backend's `UnconfirmedPrCreate`.
    #[serde(default)]
    pub pr_create_unconfirmed: Option<UnconfirmedPrCreate>,
    pub stuck_since: Option<chrono::DateTime<chrono::Utc>>,

    #[serde(default)]
    pub error_message: Option<String>,

    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub branch_name: Option<String>,

    /// The latest integration of this task's approved work into a local
    /// branch, if one was started. See `models::integration`.
    #[serde(default)]
    pub local_integration: Option<crate::models::integration::LocalIntegration>,

    #[serde(default)]
    pub pr_review_plan: Option<PrReviewPlan>,

    /// Milestones the backend recorded, oldest first. See
    /// `slashit_activity`; the drawer's timeline reads them together with
    /// `created_at` and `human_review`.
    #[serde(default, deserialize_with = "slashit_activity::lenient")]
    pub activity: Vec<slashit_activity::Entry>,
    #[serde(default)]
    pub worker_handoff: Option<WorkerHandoff>,
    /// An AI Review fix whose edits may still be in the Task Checkout. While it
    /// is set, SlashIt commits nothing and removes no checkout for this Task.
    #[serde(default)]
    pub review_fix_residue: Option<ReviewFixResidue>,

    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// The part of the backend's `StackSupersession` the drawer shows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StackSupersessionRecord {
    pub phase: String,
    pub pr_number: u64,
    pub parent_ref: String,
    pub child_ref: String,
    pub target_branch: String,
}

impl Task {
    /// Whether the branch was created on another Task's branch and still is.
    pub fn is_stacked(&self) -> bool {
        self.branch_origin
            .as_ref()
            .and_then(|o| o.get("kind"))
            .and_then(|k| k.as_str())
            == Some("stacked")
    }

    /// The Task's pull request address, derived as the backend derives it
    /// (`authoritative_pr_url`). An approval answer is tagged with it, so a
    /// link that changed after the answer was read makes the answer unknown.
    pub fn authoritative_pr_url(&self) -> Option<&str> {
        self.pr_url.as_deref().or_else(|| {
            self.external_refs.iter().find_map(|r| match r {
                ExternalRef::GithubPr { url, .. } => Some(url.as_str()),
                _ => None,
            })
        })
    }

    /// Whether a person completed this task locally: approved changes
    /// finished without a pull request. Done alone does not say that the
    /// branch was merged, and this says that it was not.
    pub fn completed_locally(&self) -> bool {
        self.status == TaskStatus::Done && slashit_activity::completed_locally(&self.activity)
    }

    /// Whether the current approval's work is being integrated into a local
    /// branch, or already is. Same rule as the backend.
    pub fn integrating_current_approval(&self) -> bool {
        self.local_integration.as_ref().is_some_and(|r| {
            r.state == crate::models::integration::IntegrationState::Pending
                || self.human_review.approved_tip() == Some(r.approved_tip.as_str())
        })
    }

    /// What happened to the task, oldest first.
    pub fn timeline(&self) -> Vec<slashit_activity::Item<'_>> {
        let decisions = self
            .human_review
            .entries
            .iter()
            .map(|e| slashit_activity::Decision {
                sequence: e.sequence,
                at: e.decided_at,
                approved: e.decision == HumanReviewDecision::Approved,
                feedback: e.feedback.as_deref(),
            });
        slashit_activity::timeline(self.created_at, decisions, &self.activity)
    }

    /// Whether the task cannot make progress without the user right now, and
    /// why. The rule is `slashit_attention::Facts::needs_you`, the same one
    /// the backend answers with; this only copies the task's facts into it.
    ///
    /// `delivery_in_flight` is whether its pull request is being opened at
    /// this moment.
    pub fn needs_you(&self, delivery_in_flight: bool) -> Option<AttentionReason> {
        if self.worker_handoff.as_ref().is_some_and(|handoff| {
            matches!(&handoff.stage, WorkerHandoffStage::RecoveryRequired { .. })
        }) {
            return Some(AttentionReason::Recovery);
        }
        use slashit_attention::{Decision, Facts, Status};
        Facts {
            status: match self.status {
                TaskStatus::Error => Status::Error,
                TaskStatus::HumanReview => Status::HumanReview,
                // Resume and Discard are only offered for work completed locally.
                TaskStatus::Done if self.completed_locally() => Status::Done,
                TaskStatus::Backlog
                | TaskStatus::Queue
                | TaskStatus::InProgress
                | TaskStatus::AiReview
                | TaskStatus::PrCreated
                | TaskStatus::Done => Status::Other,
            },
            decision: self
                .human_review
                .current_decision()
                .map(|e| match e.decision {
                    HumanReviewDecision::Approved => Decision::Approved,
                    HumanReviewDecision::ChangesRequested => Decision::ChangesRequested,
                }),
            pr_error_recorded: self.human_review.pr_error.is_some(),
            pr_linked: self.pr_url.is_some() || self.external_refs.iter().any(ExternalRef::is_pr),
            delivery_in_flight,
            integration_pending: self
                .local_integration
                .as_ref()
                .is_some_and(|r| r.state == crate::models::integration::IntegrationState::Pending),
            pr_create_unconfirmed: self.pr_create_unconfirmed.is_some(),
        }
        .needs_you()
    }
}

/// Mirrors the backend `ReviewFixResidue`: an AI Review fix whose edits may
/// still be in the Task Checkout, until a person resolves it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewFixResidue {
    pub attempt_id: Uuid,
    pub branch: String,
    pub checkout_path: String,
    pub base_head: String,
    pub reason: String,
    #[serde(default)]
    pub commit_authorized: bool,
    /// Set for a PR comment review Apply, not an AI Review fix.
    #[serde(default)]
    pub apply_scope: bool,
    /// On an apply scope: every fix succeeded and only their commit is missing.
    #[serde(default)]
    pub awaiting_commit: bool,
}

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
    /// Mirrors the backend field: the review mode this run started with.
    /// Absent on older records and for Automatic runs.
    #[serde(default, skip_serializing_if = "ReviewMode::is_default")]
    pub review_mode: ReviewMode,
    /// Mirrors the backend field: the AI Reviewer model the run started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    /// Mirrors the backend field: the run's record was rebuilt without its
    /// evidence, so `review_mode` is not what the run started under.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_mode_unproven: bool,
    pub stage: WorkerHandoffStage,
    /// Mirrors the backend field: the human decision that resolved this
    /// run's recovery. Kept so a task round-trips through the frontend whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<WorkerResultAcceptance>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerResultAcceptance {
    pub decision_id: Uuid,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_commit: Option<String>,
    pub decided_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerHandoffStage {
    Started,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrReviewPlan {
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub pr_url: String,
    pub review_decision: Option<String>,
    pub comments: Vec<PrReviewComment>,
    /// Mirrors the backend field: severity and review status of every finding,
    /// also those in resolved or outdated threads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<PrReviewFinding>,
    pub items: Vec<PrReviewItem>,
    pub raw_plan: String,
    #[serde(default)]
    pub last_apply: Option<PrReviewApplyResult>,
    /// Mirrors the backend field of the same name. It must survive a round
    /// trip through the frontend: the plan is sent back to the backend on
    /// apply, and dropping it would make every fix look recorded before
    /// fingerprints existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed_content: Vec<FixedContent>,
    /// Mirrors the backend fields of the same names. They must survive a round
    /// trip, because Apply is refused unless the PR head still matches them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_head_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Mirrors the backend field: the PR state when the plan was analyzed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_pr_state: Option<String>,
    /// Mirrors the backend fields of the same names: the checkout state the
    /// analysis read. They must survive a round trip, because Apply is
    /// refused unless the checkout is still the state the analysis recorded;
    /// dropping them here would refuse every Apply of a valid plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_worktree_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzed_worktree_fingerprint: Option<String>,
    /// Mirrors the backend field: a copy whose count is behind the stored
    /// plan's is refused, so it must round trip unchanged.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub human_edit_revision: u64,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Where one finding's fix is, from what is recorded for that finding alone. A
/// commit that several findings share is named by each of them, and one finding's
/// record never speaks for another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixState {
    /// Not made.
    Pending,
    /// The last attempt to make it failed.
    Failed,
    /// Made in the Task Checkout; no commit holds it.
    Local,
    /// In a commit on the task branch, not verified on the pull request.
    Committed,
    /// Its commit is being published.
    Publishing,
    /// Publishing its commit was refused.
    PublishRefused,
    /// Publishing its commit has an unknown outcome.
    PublishUncertain,
    /// Its commit was amended or rebased away: neither the task branch nor the pull
    /// request has it. The change may still be on the branch in another commit.
    OffBranch,
    /// Made, but no commit can be shown to carry it. It may be in one.
    Unattributed,
    /// Its commit is on the pull request, but its change was not found there: it was
    /// changed or reverted since, or an edit beside it makes that impossible to tell.
    Unproven,
    /// The pull request's branch was read and holds it.
    Verified,
}

impl PrReviewItem {
    /// [`PrReviewItem::fix_state_in`], where only a publication of the fix's own commit counts.
    pub fn fix_state(&self, publication: Option<&PrPublication>) -> FixState {
        self.fix_state_in(publication, None)
    }

    /// The state of this item's fix. `publication` is the Task's record, which
    /// counts only when it names the commit that carries this fix, or a commit that
    /// `history` shows to have that one under it.
    pub fn fix_state_in(
        &self,
        publication: Option<&PrPublication>,
        history: Option<&PublicationHistory>,
    ) -> FixState {
        if !self.fix_done {
            return if self.last_error.is_some() { FixState::Failed } else { FixState::Pending };
        }
        // Without its recorded change nothing can tie the fix to a commit.
        if self.fix_effect.is_none() {
            return FixState::Unattributed;
        }
        let Some(commit) = self.fix_commit.as_deref() else {
            return FixState::Local;
        };
        if !self.fix_uncommitted {
            return FixState::Verified;
        }
        // The commit was seen on the pull request, so publishing it again is moot.
        if self.fix_unproven_on_pr {
            return FixState::Unproven;
        }
        // No push of the branch can publish a commit the branch does not have.
        if self.fix_commit_off_branch {
            return FixState::OffBranch;
        }
        let carries = |p: &&PrPublication| {
            p.commit == commit
                || history.is_some_and(|h| {
                    h.commit == p.commit && h.fix_commits.iter().any(|c| c == commit)
                })
        };
        match publication.filter(carries).map(|p| &p.state) {
            Some(PublicationState::Pending) => FixState::Publishing,
            Some(PublicationState::Refused { .. }) => FixState::PublishRefused,
            Some(PublicationState::Unknown { .. }) => FixState::PublishUncertain,
            Some(PublicationState::Published) | None => FixState::Committed,
        }
    }

    /// Whether Apply has something to do for this item. The rule is
    /// [`slashit_review_content::needs_apply`], which the backend uses too.
    pub fn needs_apply(&self, auto_push: bool, dry_run: bool, remake: bool) -> bool {
        slashit_review_content::needs_apply(
            &slashit_review_content::FixRecord {
                approved_fix: self.approved && matches!(self.decision, PrReviewDecisionKind::Fix),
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

    /// Why the reply of this approved, made fix cannot be posted yet, and what
    /// would allow it. `None` when the fix is verified and its tests are on record.
    /// Mirrors the backend's `reply_claim_allowed`, which decides.
    pub fn reply_refusal(&self) -> Option<&'static str> {
        match self.fix_state(None) {
            FixState::Pending | FixState::Failed => Some("The fix is not made yet. Apply makes it."),
            FixState::Local => Some("The fix is not committed yet. Apply commits it without making it again."),
            FixState::Unattributed => Some(
                "No commit can be shown to carry this fix. Check the published changes. If the fix is missing, use \"Make unconfirmed fixes again\".",
            ),
            FixState::Unproven => Some(
                "The commit is on the pull request, but this fix could not be found there: it was changed or reverted, or an edit beside it makes that unclear. Check the pull request. If the fix is there, answer the comment on GitHub. If it is missing, use \"Make unconfirmed fixes again\".",
            ),
            FixState::OffBranch => Some(
                "The task branch no longer has this fix's commit: it was amended or rebased away. Check the task's changes. If the fix is in them, answer the comment on GitHub after publishing. If it is missing, use \"Make unconfirmed fixes again\".",
            ),
            FixState::Verified => match self.test_evidence_status() {
                TestEvidenceStatus::Current(_) => None,
                TestEvidenceStatus::Invalidated(_) => {
                    Some("The recorded tests no longer apply to this fix. Run them again and confirm them on the item.")
                }
                TestEvidenceStatus::Absent => {
                    Some("No passing tests are recorded for this fix. Run them and confirm them on the item.")
                }
            },
            _ => Some("The fix is committed, but not verified on the pull request. Publish its commit first."),
        }
    }

    /// Sets the Human's instruction; empty or blank text clears it, which
    /// restores the original proposal. Changing the instruction the backend
    /// will act on clears the approval, so it must be given again.
    pub fn set_proposed_change_override(&mut self, text: &str) {
        let before = self.effective_proposed_change().to_string();
        self.proposed_change_override = if text.trim().is_empty() {
            None
        } else {
            Some(text.to_string())
        };
        if self.effective_proposed_change() != before {
            self.approved = false;
        }
    }

    /// Whether a fix for this item stands as made, so its instruction is
    /// no longer editable (the backend refuses the edit as well). A remake that
    /// failed keeps the earlier fix's commit and effect, but is pending again.
    pub fn instruction_is_locked(&self) -> bool {
        self.fix_done
    }

    /// Mirrors the backend rule (`applicable_evidence`): evidence applies only
    /// while the fix is made, the record names this item's comment and is well
    /// formed, and its tree is the tree the fix produced.
    pub fn test_evidence_status(&self) -> TestEvidenceStatus<'_> {
        let Some(evidence) = self.fix_test_evidence.as_ref() else {
            return TestEvidenceStatus::Absent;
        };
        let applies = self.fix_done
            && self.comment_id == Some(evidence.comment_id)
            && evidence.is_passing_and_well_formed()
            && self
                .fix_effect
                .as_ref()
                .is_some_and(|effect| effect.after_tree == evidence.tested_tree);
        if applies {
            TestEvidenceStatus::Current(evidence)
        } else {
            TestEvidenceStatus::Invalidated(evidence)
        }
    }

    /// The comment a Human may attest tests for: a Fix whose change is made and
    /// has a recorded effect, on an item with a comment identity. `None` means no
    /// new attestation is offered. Mirrors the backend's `record_attestation`
    /// refusals; the caller also rules out a comment identity shared by items.
    pub fn test_attestation_target(&self) -> Option<u64> {
        let is_fix = matches!(self.decision, PrReviewDecisionKind::Fix);
        if is_fix && self.fix_done && self.fix_effect.is_some() { self.comment_id } else { None }
    }

    /// The instruction the backend will act on: the override when it has text,
    /// otherwise the Worker's original proposal.
    pub fn effective_proposed_change(&self) -> &str {
        match self.proposed_change_override.as_deref() {
            Some(text) if !text.trim().is_empty() => text,
            _ => &self.proposed_change,
        }
    }
}

/// Mirrors the backend type of the same name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FixEffect {
    pub before_tree: String,
    pub after_tree: String,
}

/// Mirrors the backend type of the same name. An execution SlashIt observed and
/// a Human's attestation are kept apart by `source`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestEvidenceSource {
    Executed,
    HumanAttested,
}

/// Mirrors the backend type of the same name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FixTestEvidence {
    pub comment_id: u64,
    pub source: TestEvidenceSource,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub tested_tree: String,
    pub recorded_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
}

impl FixTestEvidence {
    /// Mirrors the backend rule of the same name: a record that is complete and
    /// states a passing result. An attestation carries a login and no exit
    /// status; an execution carries exit status 0 and no login.
    pub fn is_passing_and_well_formed(&self) -> bool {
        if self.command.trim().is_empty() || self.tested_tree.trim().is_empty() {
            return false;
        }
        match self.source {
            TestEvidenceSource::Executed => self.exit_code == Some(0) && self.attested_by.is_none(),
            TestEvidenceSource::HumanAttested => {
                self.exit_code.is_none()
                    && self.attested_by.as_deref().is_some_and(|login| !login.trim().is_empty())
            }
        }
    }
}

/// What the stored test evidence says about an item's fix now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestEvidenceStatus<'a> {
    /// Evidence that applies to the fix as it stands.
    Current(&'a FixTestEvidence),
    /// Evidence is recorded but no longer applies: the fix changed after it was
    /// tested, or the record is malformed or names another comment.
    Invalidated(&'a FixTestEvidence),
    /// No evidence is recorded.
    Absent,
}

/// Mirrors the backend type of the same name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FixedContent {
    pub comment_id: u64,
    pub fingerprint: String,
}

impl PrReviewPlan {
    /// Takes from `stored` what only the backend writes: which fixes are made,
    /// which commit carries each, whether it is on the pull request, its tests and
    /// its reply, and the checkout state the analysis now holds for. The person's own unsaved decisions, approvals, notes and
    /// instructions stay. The instruction revision is taken only when both hold the
    /// same instructions, so a copy that would undo a newer edit is still refused.
    /// Refused (`false`) when `stored` is another analysis.
    pub fn adopt_delivery(&mut self, stored: &PrReviewPlan) -> bool {
        let same = self.generated_at == stored.generated_at
            && self.pr_url == stored.pr_url
            && self.items.len() == stored.items.len()
            && self.items.iter().zip(&stored.items).all(|(a, b)| a.comment_id == b.comment_id);
        if !same {
            return false;
        }
        for (item, from) in self.items.iter_mut().zip(&stored.items) {
            item.fix_done = from.fix_done;
            item.fix_uncommitted = from.fix_uncommitted;
            item.fix_commit = from.fix_commit.clone();
            item.fix_commit_recovered = from.fix_commit_recovered;
            item.fix_unproven_on_pr = from.fix_unproven_on_pr;
            item.fix_commit_off_branch = from.fix_commit_off_branch;
            item.fix_effect = from.fix_effect.clone();
            item.fix_test_evidence = from.fix_test_evidence.clone();
            item.reply_posted = from.reply_posted;
            item.reply_uncertain = from.reply_uncertain;
            item.reply_comment_id = from.reply_comment_id;
            item.pr_reply_text = from.pr_reply_text.clone();
            item.last_agent_summary = from.last_agent_summary.clone();
            item.last_error = from.last_error.clone();
        }
        self.last_apply = stored.last_apply.clone();
        self.fixed_content = stored.fixed_content.clone();
        self.findings = stored.findings.clone();
        // An Apply that commits moves the checkout state to its own commit, and
        // one that pushes moves the head too. The backend refuses a plan sent
        // back with the earlier ones.
        self.analyzed_head_oid = stored.analyzed_head_oid.clone();
        self.analyzed_worktree_oid = stored.analyzed_worktree_oid.clone();
        self.analyzed_worktree_fingerprint = stored.analyzed_worktree_fingerprint.clone();
        let same_instructions = self
            .items
            .iter()
            .zip(&stored.items)
            .all(|(a, b)| a.proposed_change_override == b.proposed_change_override);
        if same_instructions {
            self.human_edit_revision = stored.human_edit_revision;
        }
        true
    }

    /// The comments whose Fix this plan approves. The dialog keeps a copy of
    /// this as loaded from the backend, so a checkbox ticked in the browser is
    /// not mistaken for a recorded approval.
    pub fn approved_fix_ids(&self) -> Vec<u64> {
        self.items
            .iter()
            .filter(|i| i.approved && matches!(i.decision, PrReviewDecisionKind::Fix))
            .filter_map(|i| i.comment_id)
            .collect()
    }

    /// How many approvals differ from the `recorded` ones (`approved_fix_ids` of
    /// the stored plan), in either direction: given here and not recorded, or
    /// recorded and since removed or switched away from Fix.
    pub fn unrecorded_approval_changes(&self, recorded: &[u64]) -> usize {
        let approved = self.approved_fix_ids();
        let added = approved.iter().filter(|id| !recorded.contains(id)).count();
        let removed = recorded.iter().filter(|id| !approved.contains(id)).count();
        added + removed
    }

    /// Mirrors the backend rule of the same name, through the same shared
    /// `slashit_review_content` functions.
    pub fn fixed_content_is_current(
        &self,
        comment_id: u64,
        applied_at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let Some(comment) = self.comments.iter().find(|c| c.id == Some(comment_id)) else {
            return true;
        };
        let recorded = self
            .fixed_content
            .iter()
            .find(|f| f.comment_id == comment_id)
            .map(|f| f.fingerprint.as_str());
        slashit_review_content::fixed_content_is_current(
            recorded,
            &comment.body,
            comment.updated_at,
            applied_at,
            self.generated_at <= applied_at,
        )
    }

    /// Derive per-item `fix_done` / `reply_posted` from a persisted
    /// `last_apply`. Mirrors the backend helper of the same name so the
    /// frontend can backfill the cached plan on modal open without a round
    /// trip — old plans created before lifecycle tracking surface their
    /// badges immediately.
    /// A comment whose text is no longer the text its fix was made from
    /// regains neither flag.
    pub fn backfill_lifecycle_from_last_apply(&mut self) {
        let Some(last) = self.last_apply.clone() else {
            return;
        };
        if last.dry_run {
            return;
        }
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
                // Replies wait for delivery: see the backend helper.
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
pub struct PrReviewComment {
    pub id: Option<u64>,
    pub kind: PrCommentKind,
    pub author: String,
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
    /// Mirrors the backend rule of the same name: only an owner, member or
    /// collaborator's Fix items may start out approved.
    pub fn author_is_collaborator(&self) -> bool {
        matches!(
            self.author_association.as_deref(),
            Some("OWNER" | "MEMBER" | "COLLABORATOR")
        )
    }
}

/// Mirrors the backend type of the same name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub outdated: bool,
}

impl PrReviewFinding {
    /// Its severity and review status, as one line. Only an inline comment has
    /// a thread that can be resolved or outdated.
    pub fn label(&self) -> String {
        let status = match (self.kind == PrCommentKind::Inline, self.resolved, self.outdated) {
            (false, ..) => "PR-level",
            (true, true, true) => "resolved, outdated",
            (true, true, false) => "resolved",
            (true, false, true) => "outdated",
            (true, false, false) => "current",
        };
        let severity = self.severity.as_deref().unwrap_or("not stated");
        format!("Severity: {severity} · Status: {status}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrCommentKind {
    Inline,
    Review,
    Conversation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrReviewItem {
    #[serde(default)]
    pub comment_id: Option<u64>,
    pub summary: String,
    pub decision: PrReviewDecisionKind,
    pub reasoning: String,
    pub proposed_change: String,
    /// Mirrors the backend field: the Human's replacement for
    /// `proposed_change`, which stays the Worker's original proposal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_change_override: Option<String>,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub user_note: String,
    #[serde(default)]
    pub fix_done: bool,
    /// Mirrors the backend field: a fix not yet committed and pushed.
    #[serde(default)]
    pub fix_uncommitted: bool,
    /// Mirrors the backend field: the commit carrying this item's fix. It
    /// must survive a round trip through the frontend, or every fix would
    /// look like one saved before commits were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_commit: Option<String>,
    /// Mirrors the backend field: `fix_commit` was found again after its record
    /// was lost, so only Publish to PR pushes it, never Auto-push.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_commit_recovered: bool,
    /// Mirrors the backend field: `fix_commit` is on the pull request, but the
    /// last read did not find the fix's change there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_unproven_on_pr: bool,
    /// Mirrors the backend field: the last read found `fix_commit` neither on the task
    /// branch nor on the pull request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fix_commit_off_branch: bool,
    /// Mirrors the backend field; it must round trip for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_effect: Option<FixEffect>,
    /// Mirrors the backend field. Dropping it here would erase recorded
    /// evidence on the next instruction save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_test_evidence: Option<FixTestEvidence>,
    #[serde(default)]
    pub reply_posted: bool,
    /// Mirrors the backend: a PR-level reply may already be on GitHub.
    #[serde(default)]
    pub reply_uncertain: bool,
    #[serde(default)]
    pub last_agent_summary: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub pr_reply_text: Option<String>,
    #[serde(default)]
    pub reply_comment_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrReviewDecisionKind {
    Fix,
    Skip,
    Question,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub failed_ids: Vec<u64>,
    #[serde(default)]
    pub fix_errors: Vec<String>,
    #[serde(default)]
    pub push_error: Option<String>,
    /// Whether this apply ran with `auto_reply=true` — `None` for a result
    /// persisted before this field existed. Mirrors the backend field
    /// exactly, including the tri-state: backfill must not treat a missing
    /// historical value as `false`, and must not use `replies_posted` to
    /// guess which individual item it belongs to. See the backend
    /// `PrReviewApplyResult::auto_reply` doc for the full reasoning.
    #[serde(default)]
    pub auto_reply: Option<bool>,
    /// How the Apply that answered this ended. `None` for a stored result,
    /// and for an answer that does not say. Never persisted.
    #[serde(default, skip_serializing)]
    pub outcome: Option<crate::services::pr_service::PrApplyOutcome>,
    #[serde(default, skip_serializing)]
    pub outcome_error: Option<String>,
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

impl std::fmt::Display for TaskCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Feature => write!(f, "Feature"),
            Self::BugFix => write!(f, "Bug Fix"),
            Self::Refactoring => write!(f, "Refactoring"),
            Self::Documentation => write!(f, "Documentation"),
            Self::Security => write!(f, "Security"),
            Self::Performance => write!(f, "Performance"),
            Self::UiUx => write!(f, "UI/UX"),
            Self::Infrastructure => write!(f, "Infrastructure"),
            Self::Testing => write!(f, "Testing"),
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Subtask {
    pub id: Uuid,
    pub title: String,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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

/// Mirrors the backend `PrPublication`: the latest explicit request to push
/// one commit to the task's pull request. It never approves the task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrPublication {
    pub request_id: String,
    pub commit: String,
    pub branch: String,
    pub pr_url: String,
    #[serde(default)]
    pub remote_before: Option<String>,
    pub state: PublicationState,
    pub requested_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Mirrors the backend type of the same name: the fix commits in the history of the
/// publication's `commit`. It says nothing about a publication of another commit.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PublicationHistory {
    pub commit: String,
    pub fix_commits: Vec<String>,
}

/// Mirrors the backend `RevisionComparison`: what changes going from `from` to
/// the publication candidate.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RevisionComparison {
    pub from: String,
    #[serde(default)]
    pub from_is_ancestor: Option<bool>,
    pub patch: String,
    pub stat: String,
    /// Why the diff could not be read; an empty `patch` then means nothing.
    #[serde(default)]
    pub unavailable: Option<String>,
}

/// Mirrors the backend `PublicationInspection`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PublicationInspection {
    pub commit: String,
    pub branch: String,
    pub pr_url: String,
    pub own_changes: RevisionComparison,
    pub is_merge: bool,
    #[serde(default)]
    pub since_approval: Option<RevisionComparison>,
    pub approval_is_current: bool,
    #[serde(default)]
    pub since_remote: Option<RevisionComparison>,
    #[serde(default)]
    pub remote_unavailable: Option<String>,
}

/// Mirrors the backend `UnconfirmedPrCreate`: the request to open a pull
/// request whose outcome was never learned. It is also the token a recovery
/// names, so the backend refuses a confirmation made for another attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnconfirmedPrCreate {
    pub branch: String,
    pub commit: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// What a person chose to do about an [`UnconfirmedPrCreate`]. Mirrors the
/// backend `UnconfirmedResolution`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnconfirmedResolution {
    LinkExisting { pr_url: String },
    ConfirmNoPullRequest { acknowledged: bool },
}

/// How the backend answered a recovery. Mirrors `UnconfirmedOutcome`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum UnconfirmedOutcome {
    Linked { url: String },
    Discarded { durable: bool },
    PullRequestFound { url: String },
    NotThisPullRequest { reason: String },
    Stale { reason: String },
}

/// The answer to a recovery: the task as it is now, and what happened.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ResolveUnconfirmedOutcome {
    pub task: Option<Task>,
    pub result: UnconfirmedOutcome,
}

/// Mirrors the backend `PublicationState`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicationState {
    Pending,
    Published,
    Refused { reason: String },
    Unknown { reason: String },
}

/// Mirrors the backend `HumanReviewRecord`: decisions made at Human Review,
/// each tied to the Human Review arrival it was made in.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HumanReviewRecord {
    #[serde(default)]
    pub arrivals: u32,
    #[serde(default)]
    pub entries: Vec<HumanReviewEntry>,
    /// Why the last attempt to open a pull request for the approved changes
    /// failed.
    #[serde(default)]
    pub pr_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HumanReviewEntry {
    pub sequence: u32,
    pub arrival: u32,
    pub decision: HumanReviewDecision,
    #[serde(default)]
    pub feedback: Option<String>,
    /// The commit an approval was made on, when it recorded one.
    #[serde(default)]
    pub approved_tip: Option<String>,
    pub decided_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HumanReviewDecision {
    Approved,
    ChangesRequested,
}

impl HumanReviewRecord {
    /// The decision made in the current arrival, if one was. Same rule as
    /// the backend.
    pub fn current_decision(&self) -> Option<&HumanReviewEntry> {
        self.entries.last().filter(|e| e.arrival == self.arrivals)
    }

    pub fn is_approved(&self) -> bool {
        self.current_decision()
            .is_some_and(|e| e.decision == HumanReviewDecision::Approved)
    }

    /// The commit the current approval covers, if it recorded one.
    pub fn approved_tip(&self) -> Option<&str> {
        self.current_decision()
            .filter(|e| e.decision == HumanReviewDecision::Approved)
            .and_then(|e| e.approved_tip.as_deref())
    }

    /// The commit of the most recent approval that recorded one, current or
    /// not. Same rule as the backend.
    pub fn latest_approved_tip(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .filter(|e| e.decision == HumanReviewDecision::Approved)
            .find_map(|e| e.approved_tip.as_deref())
    }

    /// Changes requested in earlier reviews, oldest first: the feedback the
    /// changes now under review were made to answer.
    pub fn earlier_requests(&self) -> Vec<&HumanReviewEntry> {
        self.entries
            .iter()
            .filter(|e| e.arrival < self.arrivals)
            .filter(|e| e.decision == HumanReviewDecision::ChangesRequested)
            .collect()
    }
}

/// The AI review's findings, ready to show: list markers and `ISSUE:`
/// prefixes removed, blank lines dropped, and exact repeats shown once, in
/// the order they were first reported.
pub fn review_findings(issues: &[String]) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    for issue in issues {
        let text = strip_finding_prefixes(issue);
        if !text.is_empty() && !findings.iter().any(|f| f == text) {
            findings.push(text.to_string());
        }
    }
    findings
}

fn strip_finding_prefixes(issue: &str) -> &str {
    let mut text = issue.trim();
    loop {
        let before = text;
        for marker in ["- ", "* "] {
            if let Some(rest) = text.strip_prefix(marker) {
                text = rest.trim_start();
            }
        }
        if text
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("issue:"))
        {
            text = text[6..].trim_start();
        }
        if text == before {
            return text;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConfig {
    pub parallel_task_limit: u32,
    pub auto_promote: bool,
    pub fifo_ordering: bool,
    pub use_coderabbit: bool,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            parallel_task_limit: 3,
            auto_promote: true,
            fifo_ordering: true,
            use_coderabbit: false,
        }
    }
}

/// A pull request, as GitHub identifies it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PrKey {
    pub repo: String,
    pub number: u32,
}

impl PrKey {
    /// The key the backend's `pr_status::PrKey::new` builds: the repository is
    /// lowercased, because GitHub names are case-insensitive, so a reference
    /// spelled `Owner/Repo` matches the status the backend keeps.
    pub fn new(repo: impl Into<String>, number: u32) -> Self {
        Self {
            repo: repo.into().to_ascii_lowercase(),
            number,
        }
    }
}

/// What GitHub last said about one pull request, as the backend's
/// `pr_status::PrStatusEntry` holds it. Mirrored by hand: both sides test
/// against the same JSON literal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatusEntry {
    pub repo: String,
    pub number: u32,
    /// The last status read successfully. A later failure never clears it.
    pub status: Option<PrStatus>,
    /// When `status` was read.
    pub fetched_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the latest attempt started.
    pub attempted_at: chrono::DateTime<chrono::Utc>,
    /// Why the latest attempt failed, if it did.
    pub error: Option<PrFetchError>,
}

impl PrStatusEntry {
    pub fn key(&self) -> PrKey {
        PrKey {
            repo: self.repo.clone(),
            number: self.number,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatus {
    pub state: PrState,
    pub checks: ChecksState,
    pub failing_checks: Vec<String>,
    pub failing_check_count: u32,
    pub review_decision: Option<ReviewDecision>,
    pub mergeable: Option<Mergeability>,
    /// The full head commit GitHub reported; what a closed-unmerged
    /// disposition is confirmed against.
    #[serde(default)]
    pub head_oid: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
    Unknown,
}

/// What a pull request's checks add up to. Only `Passing` is good news.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Passing,
    Failing,
    Pending,
    NoChecks,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mergeability {
    Mergeable,
    Conflicting,
    /// GitHub has not finished computing it.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFetchError {
    pub kind: PrFetchErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFetchErrorKind {
    Timeout,
    Auth,
    RateLimited,
    NotInstalled,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same literal the backend's `pr_status` tests serialize to.
    #[test]
    fn a_pull_request_status_entry_reads_the_backend_shape() {
        let entry: PrStatusEntry = serde_json::from_value(serde_json::json!({
            "repo": "o/r",
            "number": 7,
            "status": {
                "state": "open",
                "checks": "no_checks",
                "failing_checks": [],
                "failing_check_count": 0,
                "review_decision": "review_required",
                "mergeable": "mergeable"
            },
            "fetched_at": "2026-09-30T12:00:00Z",
            "attempted_at": "2026-09-30T12:00:00Z",
            "error": { "kind": "timeout", "message": "slow" }
        }))
        .expect("the backend's shape");
        let status = entry.status.clone().unwrap();
        assert_eq!(status.checks, ChecksState::NoChecks);
        assert_eq!(status.review_decision, Some(ReviewDecision::ReviewRequired));
        assert_eq!(status.mergeable, Some(Mergeability::Mergeable));
        assert_eq!(
            entry.error.as_ref().map(|e| e.kind),
            Some(PrFetchErrorKind::Timeout)
        );
        assert_eq!(
            entry.key(),
            PrKey {
                repo: "o/r".to_string(),
                number: 7
            }
        );
    }

    /// Two Fix items, comments 1 and 2, fixed and answered by an apply at
    /// `applied_at` whose lifecycle flags are not set yet.
    #[test]
    fn a_finding_shows_its_severity_and_thread_status() {
        let mut finding = PrReviewFinding {
            comment_id: Some(1),
            kind: PrCommentKind::Inline,
            author: "rev".into(),
            path: None,
            line: None,
            url: None,
            severity: Some("Major".into()),
            resolved: true,
            outdated: true,
        };
        assert_eq!(finding.label(), "Severity: Major · Status: resolved, outdated");
        (finding.severity, finding.resolved, finding.outdated) = (None, false, false);
        assert_eq!(finding.label(), "Severity: not stated · Status: current");
        finding.kind = PrCommentKind::Review;
        assert_eq!(finding.label(), "Severity: not stated · Status: PR-level");
    }

    fn plan_applied_at(applied_at: &str, updated: [Option<&str>; 2]) -> PrReviewPlan {
        let comment = |id: u64, updated_at: Option<&str>| {
            serde_json::json!({
                "id": id, "kind": "inline", "author": "r", "body": "b",
                "updated_at": updated_at,
            })
        };
        let item = |id: u64| {
            serde_json::json!({
                "comment_id": id, "summary": "s", "decision": "fix",
                "reasoning": "r", "proposed_change": "c", "approved": true,
            })
        };
        serde_json::from_value(serde_json::json!({
            "generated_at": "2026-09-30T12:00:00Z",
            "pr_url": "https://github.com/o/r/pull/1",
            "review_decision": null,
            "comments": [comment(1, updated[0]), comment(2, updated[1])],
            "items": [item(1), item(2)],
            "raw_plan": "",
            "last_apply": {
                "applied_at": applied_at,
                "agent_summary": "",
                "fixed_ids": [1, 2],
                "skipped_ids": [],
                "auto_reply": true,
            },
        }))
        .expect("a plan in the backend's shape")
    }

    /// The checkout-provenance mirror fields survive the frontend round trip:
    /// a plan without them deserializes to `None`, and they are carried back
    /// out when the plan is serialized to the backend for Apply, which
    /// compares them with the stored plan.
    #[test]
    fn checkout_provenance_survives_the_frontend_round_trip() {
        let mut plan = plan_applied_at("2026-09-30T12:30:00Z", [None, None]);
        assert!(
            plan.analyzed_worktree_oid.is_none() && plan.analyzed_worktree_fingerprint.is_none(),
            "absent provenance stays unset"
        );
        plan.analyzed_worktree_oid = Some("1111111111111111111111111111111111111111".into());
        plan.analyzed_worktree_fingerprint = Some("fp".into());
        let text = serde_json::to_string(&plan).expect("the mirror plan serializes");
        let back: PrReviewPlan = serde_json::from_str(&text).expect("the round trip parses");
        assert_eq!(
            back.analyzed_worktree_oid.as_deref(),
            Some("1111111111111111111111111111111111111111"),
        );
        assert_eq!(back.analyzed_worktree_fingerprint.as_deref(), Some("fp"),);
    }

    /// An Apply committed and pushed its fix, but the read of the pull request after it
    /// failed, so the dialog still holds the plan it sent. The backend refuses
    /// a plan whose head or checkout state differs from the stored one, so the
    /// next reconciliation has to bring both over for Apply to be accepted.
    #[test]
    fn reconciling_after_a_missed_refresh_takes_the_checkout_state_the_apply_left() {
        let mut shown = plan_applied_at("2026-09-30T12:30:00Z", [None, None]);
        shown.analyzed_head_oid = Some("1111111111111111111111111111111111111111".into());
        shown.analyzed_worktree_oid = Some("1111111111111111111111111111111111111111".into());
        shown.analyzed_worktree_fingerprint = Some("before".into());
        let mut stored = shown.clone();
        stored.items[0].fix_done = true;
        stored.analyzed_head_oid = Some("2222222222222222222222222222222222222222".into());
        stored.analyzed_worktree_oid = Some("2222222222222222222222222222222222222222".into());
        stored.analyzed_worktree_fingerprint = Some("after".into());
        shown.items[1].approved = false;
        shown.items[1].decision = PrReviewDecisionKind::Skip;
        shown.items[1].set_proposed_change_override("a draft");
        let draft = shown.items[1].clone();

        assert!(shown.adopt_delivery(&stored));

        assert_eq!(shown.analyzed_head_oid, stored.analyzed_head_oid);
        assert_eq!(shown.analyzed_worktree_oid, stored.analyzed_worktree_oid);
        assert_eq!(
            shown.analyzed_worktree_fingerprint,
            stored.analyzed_worktree_fingerprint
        );
        assert!(shown.items[0].fix_done);
        assert_eq!(shown.items[1], draft, "the person's draft is kept");
    }

    #[test]
    fn backfill_skips_a_comment_edited_after_the_last_apply() {
        let mut plan = plan_applied_at(
            "2026-09-30T12:00:30.500Z",
            [Some("2026-09-30T12:05:00Z"), Some("2026-09-30T11:00:00Z")],
        );
        plan.items[0].fix_uncommitted = true;

        plan.backfill_lifecycle_from_last_apply();

        assert!(!plan.items[0].fix_done && !plan.items[0].reply_posted);
        assert!(
            plan.items[0].fix_uncommitted,
            "the checkout fact survives the edit"
        );
        assert!(
            plan.items[1].fix_done && plan.items[1].reply_posted,
            "unchanged comments keep the backfill"
        );
    }

    #[test]
    fn backfill_treats_a_same_second_update_as_a_possible_edit() {
        let mut plan = plan_applied_at(
            "2026-09-30T12:00:30.700Z",
            [Some("2026-09-30T12:00:30Z"), Some("2026-09-30T12:00:29Z")],
        );

        plan.backfill_lifecycle_from_last_apply();

        assert!(!plan.items[0].fix_done && !plan.items[0].reply_posted);
        assert!(plan.items[1].fix_done && plan.items[1].reply_posted);
    }

    // The backend asserts the same table in `commands::pr` tests.
    const BACKFILL_CASES: [(Option<&str>, &str, Option<&str>, bool); 7] = [
        (Some("a"), "a", Some("2024-06-05T00:00:00Z"), true),
        (Some("a"), "b", Some("2024-05-01T00:00:00Z"), false),
        (Some("a"), "a\r\n", None, true),
        (Some("a"), "b", None, false),
        (None, "b", Some("2024-06-01T00:00:29Z"), true),
        (None, "b", Some("2024-06-01T00:00:30Z"), false),
        (None, "b", None, true),
    ];

    #[test]
    fn backfill_follows_the_recorded_text_and_falls_back_to_timestamps_only_without_one() {
        for (recorded, current, updated_at, restored) in BACKFILL_CASES {
            let fixed: Vec<serde_json::Value> = recorded
                .map(|r| {
                    serde_json::json!({
                        "comment_id": 1,
                        "fingerprint": slashit_review_content::fingerprint(r),
                    })
                })
                .into_iter()
                .collect();
            let mut plan: PrReviewPlan = serde_json::from_value(serde_json::json!({
                "generated_at": "2024-05-31T00:00:00Z",
                "pr_url": "https://github.com/o/r/pull/1",
                "review_decision": null,
                "comments": [{
                    "id": 1, "kind": "inline", "author": "r",
                    "body": current, "updated_at": updated_at,
                }],
                "items": [{
                    "comment_id": 1, "summary": "s", "decision": "fix",
                    "reasoning": "r", "proposed_change": "c", "approved": true,
                }],
                "raw_plan": "",
                "last_apply": {
                    "applied_at": "2024-06-01T00:00:30.500Z",
                    "agent_summary": "", "fixed_ids": [1], "skipped_ids": [],
                    "auto_reply": true,
                },
                "fixed_content": fixed,
            }))
            .expect("a plan in the backend's shape");

            plan.backfill_lifecycle_from_last_apply();

            let case = (recorded, current, updated_at);
            assert_eq!(plan.items[0].fix_done, restored, "{case:?}");
            assert_eq!(plan.items[0].reply_posted, restored, "{case:?}");
        }
    }

    #[test]
    fn backfill_does_not_restore_a_legacy_plan_generated_after_its_apply() {
        let mut plan: PrReviewPlan = serde_json::from_value(serde_json::json!({
            "generated_at": "2024-06-01T00:30:00Z",
            "pr_url": "https://github.com/o/r/pull/1",
            "review_decision": null,
            "comments": [{
                "id": 42, "kind": "inline", "author": "r",
                "body": "B", "updated_at": "2024-06-01T00:05:00Z",
            }],
            "items": [{
                "comment_id": 42, "summary": "s", "decision": "fix",
                "reasoning": "r", "proposed_change": "c", "approved": true,
            }],
            "raw_plan": "",
            "last_apply": {
                "applied_at": "2024-06-01T00:10:00Z",
                "agent_summary": "", "fixed_ids": [42], "skipped_ids": [],
                "auto_reply": true,
            },
        }))
        .expect("a plan in the backend's shape");
        plan.items[0].fix_uncommitted = true;

        plan.backfill_lifecycle_from_last_apply();

        assert!(!plan.items[0].fix_done && !plan.items[0].reply_posted);
        assert!(plan.items[0].fix_uncommitted);
    }

    #[test]
    fn the_recorded_text_survives_a_round_trip_through_the_frontend() {
        let plan = plan_applied_at("2024-06-01T00:00:30Z", [None, None]);
        assert!(plan.fixed_content.is_empty());
        let mut recorded = plan;
        recorded.fixed_content.push(FixedContent {
            comment_id: 1,
            fingerprint: "sha256-v1:x".to_string(),
        });
        let back: PrReviewPlan =
            serde_json::from_str(&serde_json::to_string(&recorded).unwrap()).unwrap();
        assert_eq!(back.fixed_content, recorded.fixed_content);
        let none = plan_applied_at("2024-06-01T00:00:30Z", [None, None]);
        assert!(serde_json::to_value(&none)
            .unwrap()
            .get("fixed_content")
            .is_none());
    }

    #[test]
    fn backfill_keeps_a_comment_without_an_update_time_as_unchanged() {
        let mut plan = plan_applied_at("2026-09-30T12:00:30Z", [None, None]);

        plan.backfill_lifecycle_from_last_apply();

        assert!(plan.items.iter().all(|i| i.fix_done && i.reply_posted));
    }

    fn issues(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn findings_lose_their_prefixes_and_repeats() {
        let found = review_findings(&issues(&[
            "- ISSUE: [high] src/lib.rs:4 - panics on empty input",
            "- - ISSUE: ISSUE: [high] src/lib.rs:4 - panics on empty input",
            "ISSUE: [low] README.md:1 - typo",
            "issue: [low] README.md:1 - typo",
            "   ",
            "* [medium] src/main.rs:9 - flag ignored",
            "The review fixes could not be committed: git said no.",
        ]));
        assert_eq!(
            found,
            vec![
                "[high] src/lib.rs:4 - panics on empty input",
                "[low] README.md:1 - typo",
                "[medium] src/main.rs:9 - flag ignored",
                "The review fixes could not be committed: git said no.",
            ]
        );
    }

    #[test]
    fn findings_that_only_look_like_prefixes_are_kept_intact() {
        assert_eq!(
            review_findings(&issues(&["Issues found in parser"])),
            vec!["Issues found in parser"]
        );
        assert_eq!(
            review_findings(&issues(&["ÉISSUE: accent"])),
            vec!["ÉISSUE: accent"]
        );
        assert_eq!(review_findings(&issues(&["ISSUE:"])), Vec::<String>::new());
    }

    fn entry(
        sequence: u32,
        arrival: u32,
        decision: HumanReviewDecision,
        feedback: Option<&str>,
    ) -> HumanReviewEntry {
        HumanReviewEntry {
            sequence,
            arrival,
            decision,
            feedback: feedback.map(str::to_string),
            approved_tip: None,
            decided_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn the_current_decision_and_earlier_requests_follow_the_arrivals() {
        let mut review = HumanReviewRecord {
            arrivals: 1,
            ..Default::default()
        };
        assert!(review.current_decision().is_none());
        review.entries.push(entry(
            1,
            1,
            HumanReviewDecision::ChangesRequested,
            Some("fix it"),
        ));
        assert!(
            review.earlier_requests().is_empty(),
            "not earlier yet: it is this review's"
        );

        review.arrivals = 2;
        assert!(review.current_decision().is_none());
        assert_eq!(review.earlier_requests().len(), 1);

        review
            .entries
            .push(entry(2, 2, HumanReviewDecision::Approved, None));
        assert!(review.is_approved());
    }

    /// A task exactly as the backend sends it over IPC.
    /// A Manual run's handoff carries `review_mode`, and the frontend model
    /// must read it back: the model denies unknown fields.
    #[test]
    fn a_manual_run_handoff_round_trips_through_the_frontend_model() {
        let handoff = WorkerHandoff {
            task_id: Uuid::nil(),
            project_id: Uuid::nil(),
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            review_mode: ReviewMode::Manual,
            review_mode_unproven: false,
            reviewer_model: None,
            stage: WorkerHandoffStage::Started {},
            acceptance: None,
        };
        let value = serde_json::to_value(&handoff).unwrap();
        assert_eq!(value["review_mode"], "manual");
        let loaded: WorkerHandoff = serde_json::from_value(value).unwrap();
        assert_eq!(loaded.review_mode, ReviewMode::Manual);
    }

    /// A run whose record was rebuilt after it was lost carries the unproven
    /// flag, and the frontend model must read it, or the Task cannot load.
    #[test]
    fn an_unproven_run_handoff_round_trips_through_the_frontend_model() {
        let handoff = WorkerHandoff {
            task_id: Uuid::nil(),
            project_id: Uuid::nil(),
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            review_mode: ReviewMode::Manual,
            review_mode_unproven: true,
            reviewer_model: None,
            stage: WorkerHandoffStage::RecoveryRequired {
                reason: "run record lost".to_string(),
                observed_commit: None,
            },
            acceptance: None,
        };
        let value = serde_json::to_value(&handoff).unwrap();
        assert_eq!(value["review_mode_unproven"], true);
        let loaded: WorkerHandoff = serde_json::from_value(value).unwrap();
        assert!(loaded.review_mode_unproven);
        assert_eq!(loaded, handoff);
    }

    fn task_json(status: &str, review: serde_json::Value, pr_url: Option<&str>) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "project_id": "22222222-2222-2222-2222-222222222222",
            "title": "t", "description": null, "status": status, "model": "m",
            "planning_mode": false, "dependencies": [], "workspace_id": null, "jj_change_id": null,
            "category": "feature", "priority": "medium", "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": pr_url, "qa_signoff": null, "human_review": review, "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn decided(decision: &str, pr_error: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "arrivals": 1,
            "entries": [{ "sequence": 1, "arrival": 1, "decision": decision, "decided_at": "2026-01-01T00:00:00Z" }],
            "pr_error": pr_error,
        })
    }

    #[test]
    fn attention_reads_the_record_the_backend_sends() {
        let undecided = serde_json::json!({ "arrivals": 1, "entries": [] });
        assert_eq!(
            task_json("error", undecided.clone(), None).needs_you(false),
            Some(AttentionReason::Failed)
        );
        assert_eq!(
            task_json("human_review", undecided.clone(), None).needs_you(false),
            Some(AttentionReason::Review)
        );
        assert_eq!(
            task_json("human_review", undecided.clone(), None).needs_you(true),
            None
        );
        assert_eq!(
            task_json("human_review", decided("approved", None), None).needs_you(false),
            None
        );
        assert_eq!(
            task_json("human_review", decided("approved", Some("gh failed")), None)
                .needs_you(false),
            Some(AttentionReason::PrNotCreated)
        );
        assert_eq!(
            task_json(
                "human_review",
                decided("approved", Some("gh failed")),
                Some("https://x/pull/1")
            )
            .needs_you(false),
            None
        );
        assert_eq!(
            task_json("human_review", decided("changes_requested", None), None).needs_you(false),
            None
        );
        for status in [
            "backlog",
            "queue",
            "in_progress",
            "ai_review",
            "pr_created",
            "done",
        ] {
            assert_eq!(
                task_json(status, undecided.clone(), None).needs_you(false),
                None,
                "{status}"
            );
        }
    }

    fn with_integration(mut task: Task, state: &str) -> Task {
        task.local_integration = Some(
            serde_json::from_value(serde_json::json!({
                "state": state, "target_branch": "main",
                "target_old_oid": "a".repeat(40), "approved_tip": "b".repeat(40), "result_oid": "c".repeat(40),
                "strategy": "fast_forward", "started_at": "2026-01-01T00:00:00Z",
            }))
            .unwrap(),
        );
        task
    }

    /// The same answer as the backend's `an_unconfirmed_pr_create_needs_the_user_until_it_is_resolved`.
    #[test]
    fn an_unconfirmed_pr_create_needs_the_user_until_it_is_resolved() {
        let approved = decided("approved", None);
        let mut task = task_json("human_review", approved, None);
        assert_eq!(task.needs_you(false), None);
        task.pr_create_unconfirmed = serde_json::from_value(serde_json::json!({
            "branch": "task-branch",
            "commit": "a".repeat(40),
            "started_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        assert_eq!(
            task.needs_you(false),
            Some(AttentionReason::PrCreateUnconfirmed)
        );
        assert_eq!(task.needs_you(true), None);
        task.pr_create_unconfirmed = None;
        assert_eq!(task.needs_you(false), None);
    }

    /// The same table as the backend's `a_pending_integration_needs_the_user_...`.
    #[test]
    fn a_pending_integration_needs_the_user_exactly_as_the_backend_says() {
        let approved = decided("approved", None);
        let unfinished = AttentionReason::IntegrationUnfinished;
        let review =
            |state| with_integration(task_json("human_review", approved.clone(), None), state);
        assert_eq!(review("pending").needs_you(false), Some(unfinished));
        assert_eq!(review("pending").needs_you(true), Some(unfinished));
        assert_eq!(review("integrated").needs_you(false), None);
        let pr_failed = decided("approved", Some("gh failed"));
        assert_eq!(
            with_integration(task_json("human_review", pr_failed, None), "pending")
                .needs_you(false),
            Some(unfinished)
        );
        let undecided = serde_json::json!({ "arrivals": 1, "entries": [] });
        let other =
            |status, state| with_integration(task_json(status, undecided.clone(), None), state);
        assert_eq!(
            other("done", "pending").needs_you(false),
            None,
            "not completed locally: no controls"
        );
        let completed = |state| {
            let mut task = other("done", state);
            task.activity = serde_json::from_value(serde_json::json!([
                { "seq": 1, "at": "2026-01-01T00:00:00Z", "kind": { "type": "completed_locally" } }
            ]))
            .unwrap();
            task
        };
        assert_eq!(completed("pending").needs_you(false), Some(unfinished));
        assert_eq!(completed("integrated").needs_you(false), None);
        assert_eq!(
            other("human_review", "pending").needs_you(false),
            Some(AttentionReason::Review)
        );
        assert_eq!(
            other("error", "pending").needs_you(false),
            Some(AttentionReason::Failed)
        );
        assert_eq!(other("queue", "pending").needs_you(false), None);
    }

    /// The backend sends `human_review` as a table; a task from before it
    /// existed sends none at all.
    #[test]
    fn a_task_without_a_review_record_deserializes_as_unreviewed() {
        let json = serde_json::json!({ "arrivals": 0 });
        let review: HumanReviewRecord = serde_json::from_value(json).unwrap();
        assert_eq!(review, HumanReviewRecord::default());
    }
}

/// What the pull request section offers for a stacked task whose branch is
/// published, as the backend's `commands::pr::RepublishStatus` serializes it.
/// Mirrored by hand: both sides test against the same JSON literal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepublishStatus {
    /// The parent landed and the task can be moved onto it. `rewrites` is
    /// false when only the pull request's base has to change.
    NeedsRestack {
        parent_branch: String,
        parent_pr: u64,
        default_branch: String,
        /// `None` for a branch pushed without a pull request.
        pr_number: Option<u64>,
        rewrites: bool,
    },
    /// The parent landed, but a restack is not possible as things are.
    Blocked { reason: String },
    /// A restack was started and did not finish. `discard_blocked` says why
    /// Discard would be refused, when it already is known to be.
    Interrupted {
        rewritten: bool,
        detail: String,
        discard_blocked: Option<String>,
    },
}

/// What a finished restack did, as `commands::pr::RepublishOutcome` serializes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepublishOutcome {
    pub rewritten: bool,
    pub base: String,
    pub previous_tip: String,
    pub new_tip: String,
}

#[cfg(test)]
mod test_evidence_tests {
    use super::*;

    fn item(fix_done: bool, tree: &str) -> PrReviewItem {
        serde_json::from_value(serde_json::json!({
            "comment_id": 7, "summary": "s", "decision": "fix",
            "reasoning": "r", "proposed_change": "p", "approved": true,
            "fix_done": fix_done,
            "fix_effect": { "before_tree": "before", "after_tree": tree },
        }))
        .unwrap()
    }

    fn attested(comment_id: u64, tree: &str) -> FixTestEvidence {
        FixTestEvidence {
            comment_id,
            source: TestEvidenceSource::HumanAttested,
            command: "cargo test -p slashit-frontend".into(),
            exit_code: None,
            tested_tree: tree.into(),
            recorded_at: chrono::DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            attested_by: Some("reviewer".into()),
        }
    }

    #[test]
    fn evidence_survives_the_frontend_round_trip_with_its_provenance() {
        let mut plan_item = item(true, "tree-a");
        plan_item.fix_test_evidence = Some(attested(7, "tree-a"));
        let json = serde_json::to_value(&plan_item).unwrap();
        assert_eq!(json["fix_test_evidence"]["source"], "human_attested");
        assert_eq!(json["fix_test_evidence"]["attested_by"], "reviewer");
        assert!(json["fix_test_evidence"].get("exit_code").is_none(), "{json}");
        let back: PrReviewItem = serde_json::from_value(json).unwrap();
        assert_eq!(back, plan_item);
    }

    #[test]
    fn an_executed_record_round_trips_with_its_exit_status() {
        let record = FixTestEvidence {
            source: TestEvidenceSource::Executed,
            attested_by: None,
            exit_code: Some(0),
            ..attested(7, "tree-a")
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["source"], "executed");
        assert_eq!(json["exit_code"], 0);
        let back: FixTestEvidence = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn an_item_without_evidence_keeps_the_field_absent() {
        let json = serde_json::to_value(item(true, "tree-a")).unwrap();
        assert!(json.get("fix_test_evidence").is_none(), "{json}");
    }

    #[test]
    fn unknown_evidence_fields_are_refused() {
        let json = serde_json::json!({
            "comment_id": 7, "source": "human_attested", "command": "x",
            "tested_tree": "tree-a", "recorded_at": "2026-11-28T10:00:00Z",
            "attested_by": "reviewer", "passed": true,
        });
        assert!(serde_json::from_value::<FixTestEvidence>(json).is_err());
    }

    #[test]
    fn evidence_is_current_only_for_the_tree_the_fix_produced() {
        let mut current = item(true, "tree-a");
        current.fix_test_evidence = Some(attested(7, "tree-a"));
        assert!(matches!(current.test_evidence_status(), TestEvidenceStatus::Current(_)));

        let mut changed = item(true, "tree-b");
        changed.fix_test_evidence = Some(attested(7, "tree-a"));
        assert!(matches!(changed.test_evidence_status(), TestEvidenceStatus::Invalidated(_)));
    }

    #[test]
    fn evidence_for_another_comment_or_an_unmade_fix_is_invalidated() {
        let mut other_comment = item(true, "tree-a");
        other_comment.fix_test_evidence = Some(attested(8, "tree-a"));
        assert!(matches!(other_comment.test_evidence_status(), TestEvidenceStatus::Invalidated(_)));

        let mut unmade = item(false, "tree-a");
        unmade.fix_test_evidence = Some(attested(7, "tree-a"));
        assert!(matches!(unmade.test_evidence_status(), TestEvidenceStatus::Invalidated(_)));
    }

    #[test]
    fn a_failed_execution_is_recorded_but_not_current() {
        let mut failed = item(true, "tree-a");
        failed.fix_test_evidence = Some(FixTestEvidence {
            source: TestEvidenceSource::Executed,
            attested_by: None,
            exit_code: Some(101),
            ..attested(7, "tree-a")
        });
        assert!(matches!(failed.test_evidence_status(), TestEvidenceStatus::Invalidated(_)));
    }

    #[test]
    fn no_evidence_is_absent() {
        assert_eq!(item(true, "tree-a").test_evidence_status(), TestEvidenceStatus::Absent);
    }

    fn made_fix(id: u64) -> PrReviewItem {
        serde_json::from_value(serde_json::json!({
            "comment_id": id, "summary": "s", "decision": "fix", "reasoning": "r",
            "proposed_change": "p", "approved": true, "fix_done": true, "fix_uncommitted": true,
            "fix_effect": { "before_tree": "before", "after_tree": format!("after-{id}") },
        }))
        .unwrap()
    }

    fn publication(commit: &str, state: serde_json::Value) -> PrPublication {
        serde_json::from_value(serde_json::json!({
            "request_id": "r", "commit": commit, "branch": "b", "pr_url": "u", "state": state,
            "requested_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn every_fix_state_is_told_apart() {
        let local = made_fix(1);
        assert_eq!(local.fix_state(None), FixState::Local);
        assert_eq!(PrReviewItem { fix_done: false, ..local.clone() }.fix_state(None), FixState::Pending);
        let failed = PrReviewItem { fix_done: false, last_error: Some("e".into()), ..local.clone() };
        assert_eq!(failed.fix_state(None), FixState::Failed);
        let failed_remake = PrReviewItem { fix_commit: Some("c1".into()), ..failed.clone() };
        assert!(local.instruction_is_locked() && !failed_remake.instruction_is_locked());
        assert_eq!(PrReviewItem { fix_effect: None, ..local.clone() }.fix_state(None), FixState::Unattributed);

        let committed = PrReviewItem { fix_commit: Some("c1".into()), ..local };
        assert_eq!(committed.fix_state(None), FixState::Committed);
        for (state, expected) in [
            (serde_json::json!({ "kind": "pending" }), FixState::Publishing),
            (serde_json::json!({ "kind": "refused", "reason": "r" }), FixState::PublishRefused),
            (serde_json::json!({ "kind": "unknown", "reason": "r" }), FixState::PublishUncertain),
            // The record of a past push is not a read of the pull request.
            (serde_json::json!({ "kind": "published" }), FixState::Committed),
        ] {
            assert_eq!(committed.fix_state(Some(&publication("c1", state.clone()))), expected);
            assert_eq!(
                committed.fix_state(Some(&publication("c2", state))),
                FixState::Committed,
                "another commit's record says nothing about this fix"
            );
        }
        let unproven = PrReviewItem { fix_unproven_on_pr: true, ..committed.clone() };
        assert_eq!(unproven.fix_state(None), FixState::Unproven);
        let published = publication("c1", serde_json::json!({ "kind": "published" }));
        assert_eq!(unproven.fix_state(Some(&published)), FixState::Unproven);
        let refusal = unproven.reply_refusal().expect("nothing is claimed");
        assert!(!refusal.contains("Publish its commit") && refusal.contains("again"), "{refusal}");
        let off_branch = PrReviewItem { fix_commit_off_branch: true, ..committed.clone() };
        assert_eq!(off_branch.fix_state(None), FixState::OffBranch);
        let refused = publication("c1", serde_json::json!({ "kind": "refused", "reason": "r" }));
        assert_eq!(off_branch.fix_state(Some(&refused)), FixState::OffBranch, "publishing cannot help");
        let refusal = off_branch.reply_refusal().expect("nothing is claimed");
        assert!(!refusal.contains("Publish its commit") && refusal.contains("again"), "{refusal}");
        let verified = PrReviewItem { fix_uncommitted: false, ..committed };
        assert_eq!(verified.fix_state(None), FixState::Verified);
    }

    /// Publishing a newer commit publishes the fix commits under it, so its state is
    /// theirs too, but only for the commit whose history was read.
    #[test]
    fn a_publication_speaks_for_the_fix_commits_under_it() {
        let fix = PrReviewItem { fix_commit: Some("c1".into()), ..made_fix(1) };
        let history = |commit: &str, fixes: &[&str]| PublicationHistory {
            commit: commit.into(),
            fix_commits: fixes.iter().map(|c| c.to_string()).collect(),
        };
        for (state, expected) in [
            (serde_json::json!({ "kind": "pending" }), FixState::Publishing),
            (serde_json::json!({ "kind": "refused", "reason": "r" }), FixState::PublishRefused),
            (serde_json::json!({ "kind": "unknown", "reason": "r" }), FixState::PublishUncertain),
            (serde_json::json!({ "kind": "published" }), FixState::Committed),
        ] {
            let tip = publication("tip", state);
            assert_eq!(fix.fix_state_in(Some(&tip), Some(&history("tip", &["c1"]))), expected);
            for other in [history("tip", &["c2"]), history("earlier", &["c1"])] {
                assert_eq!(fix.fix_state_in(Some(&tip), Some(&other)), FixState::Committed);
            }
        }
    }

    #[test]
    fn only_unfinished_fixes_are_pending_apply_work() {
        let local = made_fix(1);
        assert!(local.needs_apply(false, false, false), "it still owes a commit");
        assert!(!local.needs_apply(false, true, false), "a preview makes nothing for it");
        let committed = PrReviewItem { fix_commit: Some("c1".into()), ..local.clone() };
        assert!(!committed.needs_apply(false, false, false), "committed is done when nothing is pushed");
        assert!(committed.needs_apply(true, false, false), "Auto-push still owes it a push");
        let recovered = PrReviewItem { fix_commit_recovered: true, ..committed.clone() };
        assert!(!recovered.needs_apply(true, false, true), "only Publish to PR pushes it");
        assert_eq!(recovered.fix_state(None), FixState::Committed, "so Publish to PR is offered");
        let verified = PrReviewItem { fix_uncommitted: false, ..committed };
        assert!(!verified.needs_apply(true, false, true));
        let unattributed = PrReviewItem { fix_effect: None, ..local.clone() };
        assert!(!unattributed.needs_apply(true, false, false), "never repeated by itself");
        assert!(unattributed.needs_apply(true, false, true), "only when asked for");
        for (commit_recovered, off_branch) in [(false, false), (true, false), (false, true), (true, true)] {
            let unproven = PrReviewItem {
                fix_commit: Some("c1".into()),
                fix_unproven_on_pr: !off_branch,
                fix_commit_off_branch: off_branch,
                fix_commit_recovered: commit_recovered,
                ..local.clone()
            };
            for auto_push in [false, true] {
                assert!(!unproven.needs_apply(auto_push, false, false), "no push is left to make");
                assert!(unproven.needs_apply(auto_push, false, true), "the person can ask for it again");
            }
            let answered = PrReviewItem { reply_posted: true, ..unproven };
            assert!(!answered.needs_apply(true, false, true));
        }
        let unapproved = PrReviewItem { approved: false, fix_done: false, ..local };
        assert!(!unapproved.needs_apply(true, false, true));
    }
}
