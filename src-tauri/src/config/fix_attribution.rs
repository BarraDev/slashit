// SPDX-License-Identifier: MPL-2.0
//! How a Task board stores the review-fix facts the previous release does not know.
//!
//! [`PrReviewPlan::findings`], [`PrReviewPlan::recovered_commits`], [`PrReviewItem::fix_commit_recovered`], [`PrReviewItem::fix_unproven_on_pr`] and
//! [`PrReviewItem::fix_commit_off_branch`] are not declared by the previous release,
//! whose types refuse an unknown key, so one of them written under its own name
//! would make that release refuse the whole board. Dropping them instead would
//! release the hold that keeps Auto-push from publishing a recovered commit.
//!
//! So the board carries them in two fields the previous release has:
//!
//! * a carrier in `pr_reply_records`, a list it keeps verbatim through every save
//!   and re-analysis. The carrier's host is not a host, so no reply matches it;
//! * while a commit is held, a `review_fix_residue` under [`HOLD_ATTEMPT`], also when
//!   the task branch does not have the commit now: the branch can be put back on it
//!   while only the previous release runs, which would then push it. The
//!   previous release cannot know the hold, but it applies, pushes and publishes
//!   nothing while such a record stands. Its Resolve clears a record only when the
//!   record names the Task's own branch, so this one names no branch at all
//!   ([`held_branch`]) and Resolve refuses it. Clearing it there would leave
//!   nothing to stop that release's Auto-push.
//!
//! Loading reverses both, so only this release, which asks for an explicit
//! publication, can release the hold. The previous release publishes nothing of
//! such a Task; `docs/installation.md` describes that and how to go back fully.
//!
//! [`PrReviewPlan::findings`]: crate::domain::task::PrReviewPlan::findings
//! [`PrReviewPlan::recovered_commits`]: crate::domain::task::PrReviewPlan::recovered_commits
//! [`PrReviewItem::fix_commit_recovered`]: crate::domain::task::PrReviewItem::fix_commit_recovered
//! [`PrReviewItem::fix_unproven_on_pr`]: crate::domain::task::PrReviewItem::fix_unproven_on_pr
//! [`PrReviewItem::fix_commit_off_branch`]: crate::domain::task::PrReviewItem::fix_commit_off_branch

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::pr_reply_history::{PrReplyRecord, PrReplyState};
use crate::domain::task::{PrReviewFinding, PrReviewItem, ReviewFixResidue, Task};

/// The `host` of a carrier record. Reply records name github.com only.
const CARRIER_HOST: &str = "slashit.invalid/fix-attribution/v1";

/// The attempt id of the protective record. No fix attempt has it: those are random.
const HOLD_ATTEMPT: Uuid = Uuid::from_u128(0x51a5_4175_0000_4000_8000_f1c0_3317_401d);

/// What a carrier's `repository` holds, as JSON.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Carried {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recovered_commits: Vec<String>,
    /// Written by development builds that did not block the previous release for a
    /// commit the branch had lost. Read so their boards load, and not used.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    off_branch_commits: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recovered: Vec<FixRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unproven: Vec<FixRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    off_branch: Vec<FixRef>,
    /// The Task's own unresolved record, when the protective one stands in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    residue: Option<ReviewFixResidue>,
    /// The findings, with the `generated_at` of the plan that read them: they
    /// say nothing about an analysis the previous release made since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    findings: Option<(chrono::DateTime<chrono::Utc>, Vec<PrReviewFinding>)>,
}

/// A fix, named by its comment and commit: another build may have replaced the
/// items since, and a fact about one commit says nothing about another.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comment_id: Option<u64>,
    commit: String,
}

impl FixRef {
    fn of(item: &PrReviewItem) -> Option<Self> {
        Some(Self { comment_id: item.comment_id, commit: item.fix_commit.clone()? })
    }

    fn names(&self, item: &PrReviewItem) -> bool {
        item.comment_id == self.comment_id && item.fix_commit.as_ref() == Some(&self.commit)
    }
}

/// `task` as the board stores it.
pub(super) fn stored_form(task: &Task) -> Task {
    let mut task = task.clone();
    let Some(plan) = task.pr_review_plan.as_mut() else {
        return task;
    };
    let mut carried = Carried {
        recovered_commits: plan.held_recovered_commits(),
        ..Carried::default()
    };
    plan.recovered_commits.clear();
    if !plan.findings.is_empty() {
        carried.findings = Some((plan.generated_at, std::mem::take(&mut plan.findings)));
    }
    for item in &mut plan.items {
        if std::mem::take(&mut item.fix_commit_recovered) {
            carried.recovered.extend(FixRef::of(item));
        }
        if std::mem::take(&mut item.fix_unproven_on_pr) {
            carried.unproven.extend(FixRef::of(item));
        }
        if std::mem::take(&mut item.fix_commit_off_branch) {
            carried.off_branch.extend(FixRef::of(item));
        }
    }
    if let Some(held) = carried.recovered_commits.first() {
        let hold = ReviewFixResidue {
            attempt_id: HOLD_ATTEMPT,
            branch: held_branch(task.branch_name.as_deref()),
            checkout_path: task.worktree_path.clone().unwrap_or_default(),
            base_head: held.clone(),
            reason: hold_reason(&carried.recovered_commits, task.review_fix_residue.as_ref()),
            commit_authorized: false,
            apply_scope: false,
            awaiting_commit: false,
        };
        carried.residue = task.review_fix_residue.replace(hold);
    }
    if carried != Carried::default() {
        task.pr_reply_records.push(PrReplyRecord {
            host: CARRIER_HOST.to_string(),
            repository: serde_json::to_string(&carried)
                .expect("strings, numbers and flags serialize"),
            pull_request: 0,
            comment_id: 0,
            state: PrReplyState::Uncertain,
            reply_id: None,
            kind: None,
        });
    }
    task
}

/// What the protective record names as its branch. Git allows neither a space nor
/// a colon in a branch name, so no Task's branch ever equals it, and the previous
/// release's Resolve always refuses the record.
fn held_branch(branch: Option<&str>) -> String {
    format!("held by a newer SlashIt: {}", branch.unwrap_or("no branch"))
}

/// The text a person reads in the previous release, beside its Resolve button.
fn hold_reason(commits: &[String], own: Option<&ReviewFixResidue>) -> String {
    let own = own.map(|r| format!("{}. Also: ", r.reason)).unwrap_or_default();
    format!(
        "{own}a newer SlashIt found the review fix commit {} again after its record was lost, and \
         only a person may publish it and the history under it. This version cannot do that \
         safely, so it refuses to resolve this record and publishes nothing of this Task. Open \
         the Task in the newer SlashIt and use Publish to PR",
        commits.join(", ")
    )
}

/// Puts back what [`stored_form`] moved. A carrier that cannot be read is an
/// error, never ignored: it may hold a commit back from publication.
pub(super) fn restore(task: &mut Task) -> Result<(), String> {
    // Every carrier follows a plan, and no build removes a plan. Should one be
    // gone, both records stay as they are and keep refusing.
    let Some(plan) = task.pr_review_plan.as_mut() else {
        return Ok(());
    };
    let (carriers, replies) = std::mem::take(&mut task.pr_reply_records)
        .into_iter()
        .partition::<Vec<_>, _>(|r| r.host == CARRIER_HOST);
    task.pr_reply_records = replies;
    for carrier in carriers {
        let carried: Carried = serde_json::from_str(&carrier.repository).map_err(|e| {
            format!("the review fix attribution of task {} cannot be read: {e}", task.id)
        })?;
        if let Some((_, findings)) =
            carried.findings.filter(|(read_at, _)| *read_at == plan.generated_at)
        {
            plan.findings = findings;
        }
        for commit in carried.recovered_commits {
            if !plan.recovered_commits.contains(&commit) {
                plan.recovered_commits.push(commit);
            }
        }
        for item in &mut plan.items {
            item.fix_commit_recovered |= carried.recovered.iter().any(|f| f.names(item));
            // The previous release clears `fix_uncommitted` once it proved the fix delivered.
            item.fix_unproven_on_pr |=
                item.fix_uncommitted && carried.unproven.iter().any(|f| f.names(item));
            item.fix_commit_off_branch |=
                item.fix_uncommitted && carried.off_branch.iter().any(|f| f.names(item));
        }
        // The previous release cannot clear the hold. A board without it was changed
        // by hand or written by a development build whose hold could be resolved:
        // the Task's own record, which the hold also stood for, went with it.
        if task.review_fix_residue.as_ref().is_some_and(|r| r.attempt_id == HOLD_ATTEMPT) {
            task.review_fix_residue = carried.residue;
        }
    }
    Ok(())
}
