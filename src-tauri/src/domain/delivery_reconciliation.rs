// SPDX-License-Identifier: MPL-2.0
//! Finishing a pull request Task that Rule D cannot finish, without
//! pretending it can.
//!
//! Two different situations, kept apart on purpose:
//!
//! - **A merged delivery whose merged head is not the approved commit.** Rule
//!   D (see [`super::publication::merged_delivery_for_pr`]) holds it, because
//!   it compares commit identities only: a squash of a head that someone
//!   rebased, amended or extended after approval is held even when the
//!   approved change did land. Reconciliation finishes such a Task only on
//!   content evidence: GitHub reads the pull request as merged at a full head
//!   and merge commit (agreeing with any recorded hold), the current approval
//!   recorded its commit, the publication record is settled and does not
//!   contradict it, the merge commit holds the approved commit's content on
//!   every path the approved change touched, and the Task keeps no other
//!   work, committed or not. Anything less is refused and changes nothing.
//!   Rule D itself is unchanged: the poll still holds such a merge, and only
//!   a person's request, with this evidence, finishes it.
//! - **A pull request closed without being merged** (a delivery superseded
//!   by another pull request, like #417 and #420 by #423). Nothing was
//!   delivered, so nothing here claims it was: a person records a terminal
//!   disposition naming the closed pull request and its head, with a reason.
//!   The Task leaves the board's open columns, its branch keeps the work, and
//!   its activity says it was closed without delivery.
//!
//! Neither path writes an approval, edits an approval or publication record,
//! clears a Rule D hold, or forces the Task Checkout away: the usual
//! terminalization removes it only when Git agrees it is clean and nothing
//! protects it. Recovering unique work is a separate operation (candidate
//! recovery, or a follow-up Task); these paths refuse instead of deciding
//! what to do with it.
//!
//! Everything here is pure, so each refusal is testable without GitHub or a
//! repository. `commands::delivery_reconciliation` observes both and asks.

use super::publication::PublicationState;
use super::task::{HumanReviewDecision, Task, TaskStatus};
use crate::pr_status::{PrKey, PrState, PrStatus};
use crate::worktree::restack::is_full_object_id;

/// What a reconciled merge is recorded with. Every field was observed or
/// read from the Task's own records; none of it is inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedReconciliation {
    pub pr_url: String,
    pub key: PrKey,
    pub merged_head: String,
    pub merge_commit: String,
    pub approved_commit: String,
    /// The Task's recorded fork point, the base of the approved change.
    pub base_commit: String,
    /// Whether this is a Human acknowledgment of evolved work.
    pub evolved: bool,
    /// The commit the publication record says reached the pull request.
    /// `None` for an evolved acknowledgment means the Task has no publication
    /// record at all (historical delivery); the local publication evidence is
    /// then unavailable and is never invented.
    pub published_commit: Option<String>,
    /// The Human Review arrival the current approval was made in.
    pub review_arrival: u32,
}

/// The exact identities a person was shown and acknowledged when the
/// approved work evolved before it merged. Every field must still match what
/// is observed at confirmation time.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EvolvedAcknowledgment {
    /// The authoritative pull request previewed.
    #[serde(default)]
    pub pr_url: String,
    /// The Project base branch, the Task's base and the two bases of the proof.
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub task_base: String,
    #[serde(default)]
    pub common_base: Option<String>,
    #[serde(default)]
    pub real_parent: Option<String>,
    pub approved_commit: String,
    #[serde(default)]
    pub published_commit: Option<String>,
    pub merged_head: String,
    pub merge_commit: String,
    /// The Task branch's tip as previewed, `None` when there was no branch.
    #[serde(default)]
    pub task_branch_tip: Option<String>,
    /// The Human Review arrival as previewed.
    #[serde(default)]
    pub review_arrival: u32,
    /// The commit the Task Checkout had checked out as previewed, `None` when
    /// there was no Checkout.
    #[serde(default)]
    pub checkout_head: Option<String>,
    /// The ref its `HEAD` named, `HEAD` itself when detached.
    #[serde(default)]
    pub checkout_ref: Option<String>,
    /// The exact functional assessment shown: a content hash, `none`,
    /// `unreadable` or `oversized`, one per displayed unavailable state. It
    /// informs the person and authorizes nothing.
    #[serde(default)]
    pub assessment_version: String,
    /// A content hash of the approved-path evidence shown
    /// ([`DeliveryProof::approved_paths`]).
    #[serde(default)]
    pub approved_paths_version: String,
}

/// How the integrated tree was shown to hold the merged head's content. It says
/// nothing about which merge strategy produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofMode {
    /// The merged head's tree is the integrated tree.
    IdenticalTree,
    /// Composing the merged head with the merge commit's only parent, from
    /// their only common base and without conflicts, reproduces the integrated
    /// tree.
    ComposedContent,
}

/// The deterministic Git evidence a person is shown. It alone controls the
/// gate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeliveryProof {
    pub mode: ProofMode,
    pub merged_head_tree: String,
    pub integrated_tree: String,
    /// The only common base of the merged head and the real parent. Always
    /// present for a composition.
    pub common_base: Option<String>,
    /// The merge commit's only parent. Always present for a composition.
    pub real_parent: Option<String>,
    /// The composed tree; `None` when nothing had to be composed.
    pub composed_tree: Option<String>,
    /// The approved paths the merge does not hold exactly as approved. It
    /// informs the person; a path wholly back to the Task's base refuses
    /// instead, unless the Task branch deleted a file the approval added and a
    /// reviewer recorded that exact path as an [`IntentionalRemoval`].
    pub approved_paths: Vec<PathEvolution>,
}

/// Where a commit that changed an approved path after the approval came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOrigin {
    /// The base branch advanced.
    BaseBranch,
    /// A base branch commit with the author, author date and subject of a Task
    /// commit: what a rebase merge or a cherry-pick makes of one.
    TaskCommitCopy,
    /// A merge on the Task's side whose file differs from at least one parent's.
    /// It may only carry a change the other parent made.
    Integration,
    /// A follow-up on the Task's branch.
    TaskBranch,
    /// The merge commit is the merged head, so Git cannot tell the sides apart.
    Undetermined,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LaterChange {
    pub commit: String,
    pub origin: ChangeOrigin,
}

/// What the merge holds of one approved path that later commits changed. Only
/// lines that appear exactly once on one side of the approved change count.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PathEvolution {
    pub path: String,
    /// The merge has the path exactly as the Task's base did.
    pub back_to_task_base: bool,
    /// The file mode the approval set, when the merge has the file with another.
    pub lost_mode: Option<String>,
    pub added_lines: u32,
    /// Added lines still in the merge.
    pub added_lines_present: u32,
    pub removed_lines: u32,
    /// Removed lines the merge has again.
    pub removed_lines_present: u32,
    /// Newest first. Empty when the path's history could not be searched.
    pub changes: Vec<LaterChange>,
    /// Why the reviewer says a follow-up meant to delete this added file. Only
    /// set when that disposition is what let the proof pass.
    pub intentional_removal: Option<String>,
}

/// What a reviewer says became of one requirement or difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    Delivered,
    DeliveredByOtherMeans,
    /// The merged version meets the requirement better.
    Better,
    Discardable,
    /// Left out, and needs a new Task.
    Residual,
    /// Something outside the merge appears better: a pending decision.
    BetterOutsideMerge,
    NotVerified,
}

impl Classification {
    fn leaves_something_open(self) -> bool {
        matches!(self, Self::Residual | Self::BetterOutsideMerge)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssessmentItem {
    pub requirement: String,
    pub classification: Classification,
    #[serde(default)]
    pub explanation: String,
    /// Where the claim can be checked. An AI summary may be one source.
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// Files the approval added that a reviewer says a follow-up deleted on
/// purpose. Each path is matched exactly, never as a pattern or a directory.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentionalRemoval {
    pub paths: Vec<String>,
    pub explanation: String,
    pub evidence: Vec<String>,
}

/// The assessment a coordinator or reviewer supplies, bound to what they
/// examined.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppliedAssessment {
    pub approved_commit: String,
    pub merged_head: String,
    pub merge_commit: String,
    pub review_arrival: u32,
    pub author: String,
    pub items: Vec<AssessmentItem>,
    #[serde(default)]
    pub intentional_removals: Vec<IntentionalRemoval>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recommendation {
    NothingReportedLeftOut,
    /// Something is residual or better outside the merge.
    DoNotCloseSilently,
    NotVerified,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AssessedItem {
    #[serde(flatten)]
    pub item: AssessmentItem,
    /// `item.classification`, or `NotVerified` when the claim lacks what
    /// would support it.
    pub effective: Classification,
}

/// The second layer: it informs the person. The gate asks it one thing only,
/// whether an approved file that a follow-up deleted was meant to go.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FunctionalAssessment {
    pub recommendation: Recommendation,
    /// Why there is no usable assessment, when there is none.
    pub unavailable: Option<String>,
    pub author: Option<String>,
    pub items: Vec<AssessedItem>,
    /// Only those with an explanation and a source.
    pub intentional_removals: Vec<IntentionalRemoval>,
}

impl FunctionalAssessment {
    /// Why the reviewer says exactly `path` was deleted on purpose.
    pub fn intentional_removal(&self, path: &str) -> Option<&str> {
        self.intentional_removals
            .iter()
            .find(|r| r.paths.iter().any(|p| p == path))
            .map(|r| r.explanation.trim())
    }

    /// The warning a person was shown, for the Task's record. It blocks
    /// nothing.
    pub fn reservation(&self) -> Option<String> {
        let why = match self.recommendation {
            Recommendation::NothingReportedLeftOut => return None,
            Recommendation::DoNotCloseSilently => format!(
                "left out or better outside the merge: {}",
                self.items
                    .iter()
                    .filter(|i| i.item.classification.leaves_something_open())
                    .map(|i| i.item.requirement.trim())
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Recommendation::NotVerified => "functional result not verified".to_string(),
        };
        Some(why.chars().take(MAX_DISPOSITION_REASON_CHARS).collect())
    }

    pub fn not_verified(why: impl Into<String>) -> Self {
        Self {
            recommendation: Recommendation::NotVerified,
            unavailable: Some(why.into()),
            author: None,
            items: Vec::new(),
            intentional_removals: Vec::new(),
        }
    }
}

/// Judge a supplied assessment against the identities examined now. One that
/// names others says nothing about this merge. A claim without a requirement
/// and a source is not verified, as is "better" or "discardable" without an
/// explanation. A claim that something is left open warns even when it is
/// unsupported.
pub fn assess(
    supplied: SuppliedAssessment,
    plan: &MergedReconciliation,
) -> FunctionalAssessment {
    if supplied.approved_commit != plan.approved_commit
        || supplied.merged_head != plan.merged_head
        || supplied.merge_commit != plan.merge_commit
        || supplied.review_arrival != plan.review_arrival
    {
        return FunctionalAssessment::not_verified(
            "The supplied assessment examined other commits or another Human Review arrival.",
        );
    }
    let author = supplied.author.trim().to_string();
    if author.is_empty() {
        return FunctionalAssessment::not_verified("The supplied assessment names no author.");
    }
    let blank = |s: &str| s.trim().is_empty();
    let items: Vec<AssessedItem> = supplied
        .items
        .into_iter()
        .map(|item| {
            let needs_explanation = matches!(
                item.classification,
                Classification::Better | Classification::Discardable
            );
            let supported = !blank(&item.requirement)
                && item.evidence.iter().any(|e| !blank(e))
                && !(needs_explanation && blank(&item.explanation));
            let effective = if supported {
                item.classification
            } else {
                Classification::NotVerified
            };
            AssessedItem { item, effective }
        })
        .collect();
    let recommendation = if items
        .iter()
        .any(|i| i.item.classification.leaves_something_open())
    {
        Recommendation::DoNotCloseSilently
    } else if items.is_empty()
        || items
            .iter()
            .any(|i| i.effective == Classification::NotVerified)
    {
        Recommendation::NotVerified
    } else {
        Recommendation::NothingReportedLeftOut
    };
    let intentional_removals = supplied
        .intentional_removals
        .into_iter()
        .filter(|r| !blank(&r.explanation) && r.evidence.iter().any(|e| !blank(e)))
        .collect();
    FunctionalAssessment {
        recommendation,
        unavailable: None,
        author: Some(author),
        items,
        intentional_removals,
    }
}

/// What a closed-without-delivery disposition is recorded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedDisposition {
    pub pr_url: String,
    pub key: PrKey,
    pub head: Option<String>,
    pub reason: String,
    pub superseded_by: Option<String>,
}

/// The longest reason a person may give for a disposition, in characters.
pub const MAX_DISPOSITION_REASON_CHARS: usize = 300;

/// Conditions the merged path shares: the Task is a pull request delivery
/// still on the board, and nothing else owns its branch or record right now.
fn shared_refusal(task: &Task) -> Option<String> {
    if !matches!(task.status, TaskStatus::PrCreated | TaskStatus::HumanReview) {
        return Some(format!(
            "Only a Task in PR Created or Human Review can be finished from its pull request; this \
             one is in {:?}. Nothing was changed.",
            task.status
        ));
    }
    blocking_refusal(task)
}

/// Why a Task may not be closed without delivery, or `None`. Any status but
/// Done may be closed once nothing else owns the Task's branch, record or
/// recovery evidence. A live run or active owner is refused by
/// terminalization, which also keeps a Checkout it cannot safely remove.
pub fn closure_refusal(task: &Task) -> Option<String> {
    if task.status == TaskStatus::Done {
        return Some(
            "This Task is already Done; a finished Task is not closed again. Nothing was changed."
                .to_string(),
        );
    }
    if let Some(refusal) = blocking_refusal(task) {
        return Some(refusal);
    }
    if task.pr_publication.as_ref().is_some_and(|p| p.needs_reconciliation()) {
        return Some(
            "The publication of this Task is not settled, so what reached its pull request is \
             unknown. Nothing was changed."
                .to_string(),
        );
    }
    if matches!(
        task.worker_handoff.as_ref().map(|h| &h.stage),
        Some(super::task::WorkerHandoffStage::RecoveryRequired { .. })
    ) {
        return Some(
            "This Task's Worker outcome is uncertain and its Checkout is the only evidence. \
             Resolve the recovery first. Nothing was changed."
                .to_string(),
        );
    }
    None
}

fn blocking_refusal(task: &Task) -> Option<String> {
    if let Some(refusal) = task.republish_pending_refusal() {
        return Some(refusal);
    }
    if let Some(refusal) = task.candidate_recovery_refusal() {
        return Some(refusal);
    }
    if task
        .local_integration
        .as_ref()
        .is_some_and(|r| r.is_pending())
    {
        return Some(
            "An integration of this Task into a local branch was started and not finished. \
             Resume or discard it first. Nothing was changed."
                .to_string(),
        );
    }
    if task.pr_create_unconfirmed.is_some() {
        return Some(
            "SlashIt asked GitHub to open a pull request for this Task and never learned the \
             outcome. Settle that request first. Nothing was changed."
                .to_string(),
        );
    }
    None
}

/// The pull request a request names, which must be the Task's current authoritative
/// pull request. An obsolete or superseded reference must not authorize reconciliation.
fn authoritative_key(task: &Task, pr_url: &str) -> Result<PrKey, String> {
    let key = PrKey::from_pr_url(pr_url).ok_or_else(|| {
        format!("{pr_url} is not a GitHub pull request URL. Nothing was changed.")
    })?;
    let auth_url = task.authoritative_pr_url().ok_or_else(|| {
        "This Task links no pull request, so none can be finished from it. Nothing was changed."
            .to_string()
    })?;
    if !crate::pr_status::same_pr_url(auth_url, pr_url) {
        return Err(format!(
            "{pr_url} is not this Task's authoritative pull request ({auth_url}). \
             Only the current authoritative pull request may authorize reconciliation. \
             Nothing was changed."
        ));
    }
    Ok(key)
}

/// Whether a merged pull request may be reconciled from content, as far as
/// the Task's records and GitHub's fresh answer can say. The content and
/// checkout evidence is judged afterwards by [`content_refusal`] and
/// [`checkout_refusal`].
///
/// `observed` must be one answer about `pr_url`, read for this request.
pub fn merged_reconciliation(
    task: &Task,
    pr_url: &str,
    observed: &PrStatus,
) -> Result<MergedReconciliation, String> {
    plan_merged(task, pr_url, observed, false)
}

/// The plan for a Human acknowledgment of a merge whose approved work evolved
/// before it merged. The publication record must show a published commit that
/// differs from, or equals, the approval; content is judged by the caller.
pub fn evolved_reconciliation(
    task: &Task,
    pr_url: &str,
    observed: &PrStatus,
) -> Result<MergedReconciliation, String> {
    plan_merged(task, pr_url, observed, true)
}

fn plan_merged(
    task: &Task,
    pr_url: &str,
    observed: &PrStatus,
    evolved: bool,
) -> Result<MergedReconciliation, String> {
    if let Some(refusal) = shared_refusal(task) {
        return Err(refusal);
    }
    let key = authoritative_key(task, pr_url)?;
    if observed.state != PrState::Merged {
        return Err(format!(
            "GitHub does not report {pr_url} as merged ({:?}), so there is no merged delivery to \
             reconcile. Nothing was changed.",
            observed.state
        ));
    }
    let (Some(head), Some(merge_commit)) = (
        observed
            .head_oid
            .as_deref()
            .filter(|h| is_full_object_id(h)),
        observed
            .merge_commit
            .as_deref()
            .filter(|c| is_full_object_id(c)),
    ) else {
        return Err(
            "GitHub reported no full head or merge commit for the merged pull request, so the \
             merge cannot be verified. Nothing was changed; try again."
                .to_string(),
        );
    };
    // A hold for another linked pull request says nothing about this one, as in
    // `merged_delivery_for_pr`; every check below still applies.
    if let Some(hold) = task
        .merged_delivery_hold
        .as_ref()
        .filter(|hold| crate::pr_status::same_pr_url(&hold.pr_url, pr_url))
    {
        if hold.head_oid != head || hold.merge_commit != merge_commit {
            return Err(format!(
                "The recorded Rule D hold names merged head {} and merge commit {} of {}, but \
                 GitHub now reports head {head} and merge commit {merge_commit} of {pr_url}. The \
                 evidence disagrees, so nothing was changed.",
                hold.head_oid, hold.merge_commit, hold.pr_url
            ));
        }
    }
    let approved =
        match task.human_review.current_decision() {
            Some(entry) if entry.decision == HumanReviewDecision::Approved => entry,
            _ => return Err(
                "No approval of this Task is current, so there is no approved change to show as \
                 integrated. An approval is never recorded on a person's behalf here. Nothing was \
                 changed."
                    .to_string(),
            ),
        };
    let Some(approved_commit) = approved
        .approved_tip
        .as_deref()
        .filter(|t| is_full_object_id(t))
    else {
        return Err(
            "The current approval records no commit, so what was approved cannot be compared \
             with what was merged. Nothing was changed."
                .to_string(),
        );
    };
    if let Some(record) = task.pr_publication.as_ref() {
        if record.needs_reconciliation() {
            return Err(format!(
                "The publication of {} is not settled, so what reached the pull request is \
                 unknown. Nothing was changed.",
                record.commit
            ));
        }
        let commit_disagrees = record.commit != approved_commit && !evolved;
        if matches!(record.state, PublicationState::Published {})
            && (commit_disagrees || !crate::pr_status::same_pr_url(&record.pr_url, pr_url))
        {
            return Err(format!(
                "The publication record shows {} published to {}, not the approved commit \
                 {approved_commit} to this pull request. The evidence disagrees, so nothing was \
                 changed.",
                record.commit, record.pr_url
            ));
        }
    }
    let Some(base_commit) = task.base_commit.as_deref().filter(|b| is_full_object_id(b)) else {
        return Err(
            "This Task records no base commit, so what the approved change touched cannot be \
             shown. Nothing was changed."
                .to_string(),
        );
    };
    // A Task with a publication record keeps every check above; the record must
    // be settled and name a full commit. A Task with none (a historical delivery)
    // is judged on the merge, ancestry, tree and Checkout evidence alone.
    let published_commit = if evolved {
        match task.pr_publication.as_ref() {
            None => None,
            Some(record) => Some(
                Some(record)
                    .filter(|r| matches!(r.state, PublicationState::Published {}))
                    .filter(|r| is_full_object_id(&r.commit))
                    .ok_or_else(|| {
                        "No settled publication record names the commit that reached this pull \
                         request, so the published work cannot be compared. Nothing was changed."
                            .to_string()
                    })?
                    .commit
                    .clone(),
            ),
        }
    } else {
        None
    };
    Ok(MergedReconciliation {
        evolved,
        published_commit,
        pr_url: pr_url.to_string(),
        key,
        merged_head: head.to_string(),
        merge_commit: merge_commit.to_string(),
        approved_commit: approved_commit.to_string(),
        base_commit: base_commit.to_string(),
        review_arrival: approved.arrival,
    })
}

/// Whether `commit`'s change is integrated in `merge_commit`: `changed` are
/// the paths `base..commit` touched, and `differing` the paths on which
/// `commit` and `merge_commit` differ, both sorted. Every changed path must
/// hold `commit`'s exact content in the merge commit. A change that touches
/// nothing proves nothing, and one path that differs is a partial (or a
/// later-altered) integration: both refuse.
pub fn content_refusal(
    what: &str,
    commit: &str,
    changed: &[String],
    differing: &[String],
) -> Option<String> {
    if changed.is_empty() {
        return Some(format!(
            "The {what} {commit} changes nothing relative to the Task's base, so its integration \
             cannot be shown. Nothing was changed."
        ));
    }
    let missing: Vec<&str> = changed
        .iter()
        .filter(|p| differing.binary_search(p).is_ok())
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return None;
    }
    let shown: Vec<&str> = missing.iter().take(5).copied().collect();
    Some(format!(
        "The merge commit does not hold the {what} {commit} on {} of the {} paths it changed \
         ({}{}). The integration is partial or ambiguous, so nothing was changed.",
        missing.len(),
        changed.len(),
        shown.join(", "),
        if missing.len() > shown.len() {
            ", …"
        } else {
            ""
        }
    ))
}

/// What the Task Checkout holds that is not committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutState {
    /// No Task Checkout is recorded, or its directory is gone.
    Absent,
    /// Nothing uncommitted, tracked or not.
    Clean,
    /// These paths are changed or untracked.
    Uncommitted(Vec<String>),
}

/// Why uncommitted work in the Task Checkout stops a request, or `None`.
pub fn checkout_refusal(state: &CheckoutState) -> Option<String> {
    match state {
        CheckoutState::Absent | CheckoutState::Clean => None,
        CheckoutState::Uncommitted(paths) => {
            let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
            Some(format!(
                "The Task Checkout has uncommitted work ({}{}), which nothing has delivered. \
                 Recover or discard it first. Nothing was changed.",
                shown.join(", "),
                if paths.len() > shown.len() {
                    ", …"
                } else {
                    ""
                }
            ))
        }
    }
}

/// The reason and optional replacement a person gave, trimmed and checked.
/// `own_pr` is the pull request being closed, which cannot supersede itself.
fn clean_reason(
    reason: &str,
    superseded_by: Option<&str>,
    own_pr: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(
            "Say why this Task is closed without delivery; the reason is kept on its record. \
             Nothing was changed."
                .to_string(),
        );
    }
    if reason.chars().count() > MAX_DISPOSITION_REASON_CHARS {
        return Err(format!(
            "The reason is longer than {MAX_DISPOSITION_REASON_CHARS} characters. Nothing was \
             changed."
        ));
    }
    let superseded_by = superseded_by.map(str::trim).filter(|s| !s.is_empty());
    if let Some(by) = superseded_by {
        if PrKey::from_pr_url(by).is_none() {
            return Err(format!(
                "{by} is not a GitHub pull request URL. Nothing was changed."
            ));
        }
        if own_pr.is_some_and(|own| crate::pr_status::same_pr_url(by, own)) {
            return Err("A pull request cannot supersede itself. Nothing was changed.".to_string());
        }
    }
    Ok((reason.to_string(), superseded_by.map(str::to_string)))
}

/// What a disposition of a Task with no linked pull request is recorded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlinkedDisposition {
    pub reason: String,
    pub superseded_by: Option<String>,
}

/// Whether a Task that links no pull request may be cancelled (no
/// replacement named) or superseded (one named). A Task that links one needs
/// GitHub's answer about it and goes through [`closed_disposition`].
pub fn unlinked_disposition(
    task: &Task,
    reason: &str,
    superseded_by: Option<&str>,
) -> Result<UnlinkedDisposition, String> {
    if let Some(refusal) = closure_refusal(task) {
        return Err(refusal);
    }
    if let Some(url) = task.authoritative_pr_url() {
        return Err(format!(
            "This Task links {url}, so GitHub must say what became of it first. Nothing was \
             changed."
        ));
    }
    let (reason, superseded_by) = clean_reason(reason, superseded_by, None)?;
    Ok(UnlinkedDisposition { reason, superseded_by })
}

/// Whether a person's disposition of a pull request closed without merge
/// may be recorded. `confirmed_head` is the head the person was shown and
/// confirmed; it must be GitHub's fresh answer, so the decision is bound to
/// the closed pull request as it is.
pub fn closed_disposition(
    task: &Task,
    pr_url: &str,
    observed: &PrStatus,
    confirmed_head: Option<&str>,
    reason: &str,
    superseded_by: Option<&str>,
) -> Result<ClosedDisposition, String> {
    if let Some(refusal) = closure_refusal(task) {
        return Err(refusal);
    }
    let key = authoritative_key(task, pr_url)?;
    match observed.state {
        PrState::Closed => {}
        PrState::Merged => {
            return Err(format!(
                "GitHub reports {pr_url} as merged, so it was not closed without delivery. A merge \
                 is finished by Rule D or by reconciling the merged delivery. Nothing was changed."
            ))
        }
        state => {
            return Err(format!(
                "GitHub does not report {pr_url} as closed ({state:?}), so it cannot be disposed \
                 of as closed. Nothing was changed."
            ))
        }
    }
    let head = observed
        .head_oid
        .as_deref()
        .filter(|h| is_full_object_id(h));
    let Some(head) = head else {
        return Err(
            "GitHub reported no full head for the closed pull request, so it cannot be confirmed. \
             Nothing was changed."
                .to_string(),
        );
    };
    if Some(head) != confirmed_head {
        return Err(format!(
            "The closed pull request's head is {head}, not the {} you confirmed. Review it again. \
             Nothing was changed.",
            confirmed_head.unwrap_or("unknown head")
        ));
    }
    let (reason, superseded_by) = clean_reason(reason, superseded_by, Some(pr_url))?;
    let superseded_by = superseded_by.as_deref();
    Ok(ClosedDisposition {
        pr_url: pr_url.to_string(),
        key,
        head: Some(head.to_string()),
        reason: reason.to_string(),
        superseded_by: superseded_by.map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::publication::{MergedDeliveryHold, PrPublication};
    use crate::domain::ExternalRef;
    use crate::pr_status::{ChecksState, PrState};

    const PR: &str = "https://github.com/BarraDev/slashit/pull/9";
    const OTHER_PR: &str = "https://github.com/BarraDev/slashit/pull/10";
    const BASE: &str = "0000000000000000000000000000000000000001";
    const APPROVED: &str = "1111111111111111111111111111111111111111";
    const HEAD: &str = "2222222222222222222222222222222222222222";
    const MERGE: &str = "3333333333333333333333333333333333333333";

    fn status(state: PrState, head: Option<&str>, merge: Option<&str>) -> PrStatus {
        PrStatus {
            state,
            checks: ChecksState::Unknown,
            failing_checks: Vec::new(),
            failing_check_count: 0,
            review_decision: None,
            mergeable: None,
            merge_commit: merge.map(str::to_string),
            head_oid: head.map(str::to_string),
            base_ref_name: None,
        }
    }

    fn merged() -> PrStatus {
        status(PrState::Merged, Some(HEAD), Some(MERGE))
    }

    fn task() -> Task {
        let mut t = crate::test_helpers::create_test_task_full(
            "t",
            uuid::Uuid::new_v4(),
            TaskStatus::PrCreated,
            0,
        );
        t.pr_url = Some(PR.to_string());
        t.external_refs.push(ExternalRef::GithubPr {
            url: PR.to_string(),
            number: 9,
            repo: "BarraDev/slashit".to_string(),
            state: Some("MERGED".to_string()),
            merge_commit: Some(MERGE.to_string()),
        });
        t.base_commit = Some(BASE.to_string());
        t.human_review.record_arrival();
        t.human_review
            .approve(Some(APPROVED.to_string()), chrono::Utc::now());
        t
    }

    #[test]
    fn a_held_squash_with_matching_records_is_eligible() {
        let mut t = task();
        t.merged_delivery_hold = Some(MergedDeliveryHold {
            pr_url: PR.into(),
            head_oid: HEAD.into(),
            merge_commit: MERGE.into(),
            message: "held".into(),
        });
        let r = merged_reconciliation(&t, PR, &merged()).expect("eligible");
        assert_eq!(r.approved_commit, APPROVED);
        assert_eq!(r.merged_head, HEAD);
        assert_eq!(r.merge_commit, MERGE);
        assert_eq!(r.base_commit, BASE);
        assert_eq!(r.key.number, 9);
    }

    #[test]
    fn anything_but_a_full_merged_answer_refuses() {
        let t = task();
        for observed in [
            status(PrState::Open, Some(HEAD), None),
            status(PrState::Closed, Some(HEAD), None),
            status(PrState::Merged, None, Some(MERGE)),
            status(PrState::Merged, Some(HEAD), Some("abc123")),
        ] {
            assert!(
                merged_reconciliation(&t, PR, &observed).is_err(),
                "{observed:?}"
            );
        }
    }

    #[test]
    fn a_hold_for_another_merge_is_contradictory_evidence() {
        let mut t = task();
        t.merged_delivery_hold = Some(MergedDeliveryHold {
            pr_url: PR.into(),
            head_oid: APPROVED.into(),
            merge_commit: MERGE.into(),
            message: "held".into(),
        });
        let err = merged_reconciliation(&t, PR, &merged()).unwrap_err();
        assert!(err.contains("evidence disagrees"), "{err}");

        // Another pull request's hold is not evidence about this one.
        t.merged_delivery_hold.as_mut().unwrap().pr_url = "https://github.com/o/r/pull/1".into();
        assert!(merged_reconciliation(&t, PR, &merged()).is_ok());
    }

    #[test]
    fn no_current_recorded_approval_is_never_manufactured() {
        let mut none = task();
        none.human_review.record_arrival();
        assert!(merged_reconciliation(&none, PR, &merged())
            .unwrap_err()
            .contains("No approval"));

        let mut legacy = task();
        legacy.human_review.record_arrival();
        legacy.human_review.approve(None, chrono::Utc::now());
        assert!(merged_reconciliation(&legacy, PR, &merged())
            .unwrap_err()
            .contains("records no commit"));

        let mut changes = task();
        changes.human_review.record_arrival();
        changes.human_review.push(
            HumanReviewDecision::ChangesRequested,
            Some("no".into()),
            chrono::Utc::now(),
        );
        assert!(merged_reconciliation(&changes, PR, &merged()).is_err());
    }

    #[test]
    fn publication_records_must_be_settled_and_agree() {
        let record = |commit: &str, url: &str, state: PublicationState| {
            let mut r = PrPublication::pending(
                uuid::Uuid::nil(),
                commit.into(),
                "b".into(),
                url.into(),
                None,
                chrono::Utc::now(),
            );
            r.state = state;
            r
        };
        let mut t = task();
        t.pr_publication = Some(record(APPROVED, PR, PublicationState::Pending {}));
        assert!(merged_reconciliation(&t, PR, &merged())
            .unwrap_err()
            .contains("not settled"));
        t.pr_publication = Some(record(HEAD, PR, PublicationState::Published {}));
        assert!(merged_reconciliation(&t, PR, &merged())
            .unwrap_err()
            .contains("disagrees"));
        t.pr_publication = Some(record(APPROVED, OTHER_PR, PublicationState::Published {}));
        assert!(merged_reconciliation(&t, PR, &merged()).is_err());
        t.pr_publication = Some(record(APPROVED, PR, PublicationState::Published {}));
        assert!(merged_reconciliation(&t, PR, &merged()).is_ok());
        t.pr_publication = Some(record(
            HEAD,
            PR,
            PublicationState::Refused { reason: "x".into() },
        ));
        assert!(
            merged_reconciliation(&t, PR, &merged()).is_ok(),
            "a refused push reached nothing"
        );
    }

    #[test]
    fn an_unlinked_pull_request_or_a_busy_task_refuses() {
        let t = task();
        assert!(merged_reconciliation(&t, OTHER_PR, &merged())
            .unwrap_err()
            .contains("authoritative"));
        let mut done = task();
        done.status = TaskStatus::Done;
        assert!(merged_reconciliation(&done, PR, &merged()).is_err());
        let mut no_base = task();
        no_base.base_commit = None;
        assert!(merged_reconciliation(&no_base, PR, &merged())
            .unwrap_err()
            .contains("base commit"));
    }

    #[test]
    fn content_must_cover_every_changed_path() {
        let s = |v: &[&str]| v.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(
            content_refusal("approved commit", APPROVED, &s(&["a", "b"]), &s(&["c"])),
            None
        );
        let partial =
            content_refusal("approved commit", APPROVED, &s(&["a", "b"]), &s(&["b"])).unwrap();
        assert!(partial.contains("1 of the 2 paths"), "{partial}");
        assert!(content_refusal("approved commit", APPROVED, &[], &[]).is_some());
    }

    #[test]
    fn an_assessment_counts_only_when_bound_and_sourced() {
        let plan = evolved_reconciliation(&task(), PR, &merged()).unwrap();
        let item = |classification, explanation: &str, evidence: &[&str]| AssessmentItem {
            requirement: "R1".into(),
            classification,
            explanation: explanation.into(),
            evidence: evidence.iter().map(|e| e.to_string()).collect(),
        };
        let supplied = |items| SuppliedAssessment {
            approved_commit: APPROVED.into(),
            merged_head: HEAD.into(),
            merge_commit: MERGE.into(),
            review_arrival: plan.review_arrival,
            author: "reviewer".into(),
            items,
            intentional_removals: Vec::new(),
        };

        let unsourced = assess(
            supplied(vec![item(Classification::Delivered, "yes", &[" "])]),
            &plan,
        );
        assert_eq!(unsourced.items[0].effective, Classification::NotVerified);
        assert_eq!(unsourced.recommendation, Recommendation::NotVerified);

        for class in [Classification::Better, Classification::Discardable] {
            let unexplained = assess(supplied(vec![item(class, "", &["diff"])]), &plan);
            assert_eq!(unexplained.items[0].effective, Classification::NotVerified);
        }

        let unsourced_residual = assess(
            supplied(vec![item(Classification::Residual, "", &[])]),
            &plan,
        );
        assert_eq!(
            unsourced_residual.recommendation,
            Recommendation::DoNotCloseSilently,
            "a reported gap warns even without a source"
        );

        assert_eq!(
            assess(supplied(Vec::new()), &plan).recommendation,
            Recommendation::NotVerified
        );
        let mut anonymous = supplied(vec![item(Classification::Delivered, "", &["diff"])]);
        anonymous.author = " ".into();
        assert!(assess(anonymous, &plan).unavailable.is_some());

        let delivered = supplied(vec![item(Classification::Delivered, "", &["diff"])]);
        assert_eq!(
            assess(delivered.clone(), &plan).recommendation,
            Recommendation::NothingReportedLeftOut
        );
        for stale in [
            SuppliedAssessment {
                review_arrival: plan.review_arrival + 1,
                ..delivered.clone()
            },
            SuppliedAssessment {
                merge_commit: BASE.into(),
                ..delivered.clone()
            },
        ] {
            let judged = assess(stale, &plan);
            assert_eq!(judged.recommendation, Recommendation::NotVerified);
            assert!(judged.items.is_empty());
        }
    }

    #[test]
    fn uncommitted_work_refuses() {
        assert_eq!(checkout_refusal(&CheckoutState::Absent), None);
        assert_eq!(checkout_refusal(&CheckoutState::Clean), None);
        assert!(checkout_refusal(&CheckoutState::Uncommitted(vec!["x".into()])).is_some());
    }

    fn closed_task() -> Task {
        let mut t = task();
        t.external_refs.clear();
        t.external_refs.push(ExternalRef::GithubPr {
            url: PR.to_string(),
            number: 9,
            repo: "BarraDev/slashit".to_string(),
            state: Some("CLOSED".to_string()),
            merge_commit: None,
        });
        t
    }

    #[test]
    fn a_closed_pull_request_is_disposed_of_only_as_confirmed() {
        let t = closed_task();
        let closed = status(PrState::Closed, Some(HEAD), None);
        let d = closed_disposition(&t, PR, &closed, Some(HEAD), " superseded ", Some(OTHER_PR))
            .unwrap();
        assert_eq!(d.reason, "superseded");
        assert_eq!(d.head.as_deref(), Some(HEAD));
        assert_eq!(d.superseded_by.as_deref(), Some(OTHER_PR));

        assert!(
            closed_disposition(&t, PR, &closed, Some(APPROVED), "x", None)
                .unwrap_err()
                .contains("confirmed")
        );
        assert!(closed_disposition(&t, PR, &closed, Some(HEAD), "  ", None).is_err());
        assert!(closed_disposition(&t, PR, &closed, Some(HEAD), "x", Some(PR)).is_err());
        assert!(closed_disposition(&t, PR, &closed, Some(HEAD), "x", Some("not a url")).is_err());
        assert!(closed_disposition(&t, PR, &closed, Some(HEAD), &"x".repeat(301), None).is_err());
    }

    #[test]
    fn a_merged_or_open_pull_request_is_not_closed_without_delivery() {
        let t = closed_task();
        let err = closed_disposition(&t, PR, &merged(), Some(HEAD), "x", None).unwrap_err();
        assert!(err.contains("merged"), "{err}");
        let open = status(PrState::Open, Some(HEAD), None);
        assert!(closed_disposition(&t, PR, &open, Some(HEAD), "x", None).is_err());
    }

    #[test]
    fn two_absent_heads_do_not_satisfy_closed_disposition() {
        let t = closed_task();
        // A closed PR where GitHub reports no full head.
        let no_head = status(PrState::Closed, None, None);
        let err = closed_disposition(&t, PR, &no_head, None, "superseded", None).unwrap_err();
        assert!(err.contains("no full head"), "{err}");
        // A short, non-full OID is also absent.
        let short_head = status(PrState::Closed, Some("abc123"), None);
        assert!(closed_disposition(&t, PR, &short_head, None, "superseded", None).is_err());
        // Positive control: a full head the person confirmed accepts normally.
        let closed = status(PrState::Closed, Some(HEAD), None);
        let d = closed_disposition(&t, PR, &closed, Some(HEAD), "superseded", None).unwrap();
        assert_eq!(d.head.as_deref(), Some(HEAD));
    }
}
