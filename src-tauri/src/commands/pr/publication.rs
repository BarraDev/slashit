// SPDX-License-Identifier: MPL-2.0
//! Publish one reviewed commit to a Task's existing pull request.
//!
//! The person chooses Publish to PR after inspecting the commit, its diffs, the
//! branch and the pull request ([`inspect_task_publication`]). This command revalidates that choice against the
//! repository and GitHub, records it durably, pushes exactly that commit
//! through the pinned push, reads the remote branch back, and records the
//! result. The decisions are in [`crate::domain::publication`]; this module
//! observes, asks those rules, and writes.
//!
//! What it never does: approve the Task, change its Human Review record,
//! force-push, create a pull request, or publish any commit other than the one
//! named in the request. A refusal before the push leaves the remote as it
//! was. A push whose outcome cannot be read back is recorded as unknown, and
//! the next request reads the remote again before it may push.

//! Review fixes. A publication that is recorded as `Published` is also an
//! observation of the remote branch, so it settles the Task's PR-review plan:
//! a fix whose commit that read-back branch holds, with its recorded effect
//! still in the tip, stops being marked as not yet on the remote
//! (`fix_uncommitted`). It is the rule Apply and Sync replies use, fed with the
//! branch this request just read, and it is written in the same board write as
//! the `Published` record. It only ever clears that marker. It posts no reply,
//! changes no other field, and is skipped for every outcome that is not
//! `Published`. A repeat answered from an existing record reads nothing and
//! settles nothing.
//!
//! The push is a compare-and-swap on the remote head the person inspected: it
//! updates the branch only while the branch still has that value, and only to a
//! descendant of it. It uses `--force-with-lease` for the comparison, after
//! proving the fast-forward locally; nothing is ever rewritten.
//!
//! Residual limits. A settlement of an unsettled record reads the remote before
//! its compare-and-set write, which is local. A remote move in between is not
//! seen. `updated_at` is the local settlement time, not the time of the remote
//! read, and that read is not stored; the next request reads the remote again.
//! The pull request is read again after the record is written and before the
//! push, but GitHub can still merge or close it in the moments between that
//! read and the push, and the push then reaches the branch. A repeated request
//! for a commit already recorded as published from the same branch to the same
//! pull request is answered from the record, without reading the remote again.
//! A record of another branch or pull request never answers it: a pending one
//! is settled for its own operation first, and the request is then refused for
//! the person to confirm again. A run that starts after the live-run check and
//! before the reservation is not refused.

use std::sync::atomic::{AtomicBool, Ordering};

use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::commands::pr::{
    delivered_against_remote, delivery_candidates, own_pr_url_for_branch, pr_url_for_task,
    origin_push_destination, push_reviewed_commit_to_url_gated, refresh_push_branch,
    refuse_if_pr_operation_cancelled,
    reserve_task_for_explicit_publication, resolve_repository_dir, run_cmd, task_branch_tip,
};
use crate::domain::publication::{
    classify_outcome, reconcile, replay, start_refusal, PrPublication, PublicationState, PullRequestObservation,
    Replay, StartObservation,
};
use crate::domain::task::FixEffect;
use crate::domain::{Task, TaskStatus};
use crate::lifecycle::{self, RecordWriteError};
use crate::worktree::delivery::RemoteBranch;
use crate::worktree::{commit_parents, committed_task_diff, restack, TaskDiff};

/// One revision compared with the publication candidate: what changes going
/// from `from` to the candidate, read from Git objects.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RevisionComparison {
    /// The full object ID compared against.
    pub from: String,
    /// Whether `from` is the candidate or one of its ancestors. `None` when Git
    /// could not say. When it is not, the diff is still the content difference
    /// between the two commits, not a list of changes the candidate adds.
    pub from_is_ancestor: Option<bool>,
    pub patch: String,
    pub stat: String,
    /// Why the diff could not be read. `patch` and `stat` are then empty, which
    /// must not be read as "no changes".
    pub unavailable: Option<String>,
}

/// What a person inspects before confirming a publication.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PublicationInspection {
    /// The full object ID that would be published.
    pub commit: String,
    pub branch: String,
    pub pr_url: String,
    /// The candidate's own changes, against its first parent.
    pub own_changes: RevisionComparison,
    pub is_merge: bool,
    /// Against the commit of the most recent approval that recorded one.
    pub since_approval: Option<RevisionComparison>,
    /// Whether that approval is the Task's current one.
    pub approval_is_current: bool,
    /// Against the pull request branch's head on `origin` as read now.
    pub since_remote: Option<RevisionComparison>,
    /// Why `since_remote` is absent: the remote branch is missing or unreadable.
    pub remote_unavailable: Option<String>,
}

pub(in crate::commands::pr) struct ApprovedPublicationObservation<'a> {
    pub working_dir: &'a str,
    pub branch: &'a str,
    pub commit: &'a str,
    pub pr_url: &'a str,
    pub remote_head: Option<String>,
    pub push_destination: &'a str,
}

/// Read what publishing the task's branch would deliver. It pushes nothing and
/// records nothing; it does ask `origin` for the branch, which updates that
/// remote-tracking ref.
#[tauri::command]
pub async fn inspect_task_publication(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<PublicationInspection, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    inspect(&state, task_id).await
}

async fn compare(repo: &str, from: &str, commit: &str) -> RevisionComparison {
    let from_is_ancestor = restack::is_ancestor(std::path::Path::new(repo), from, commit).await.ok();
    let (diff, unavailable) = match committed_task_diff(repo, from, commit).await {
        Ok(diff) => (diff, None),
        Err(error) => (TaskDiff::default(), Some(error.to_string())),
    };
    RevisionComparison {
        from: from.to_string(),
        from_is_ancestor,
        patch: diff.patch,
        stat: diff.stat,
        unavailable,
    }
}

async fn inspect(state: &crate::AppState, task_id: Uuid) -> Result<PublicationInspection, String> {
    let task = state.task.tasks.read().await.get(&task_id).cloned().ok_or("Task not found")?;
    let branch = task
        .branch_name
        .clone()
        .ok_or("This task has no branch recorded, so there is nothing to publish.")?;
    let pr_url = pr_url_for_task(&task)?;
    let repo = resolve_repository_dir(state, task_id).await?;
    let commit = task_branch_tip(state, task_id)
        .await?
        .ok_or("The task's branch does not exist, so there is nothing to publish.")?;

    let parents = commit_parents(&repo, &commit).await.map_err(|e| e.to_string())?;
    let parent = parents.first().ok_or("The commit has no parent, so its own changes cannot be shown.")?;
    let own_changes = compare(&repo, parent, &commit).await;

    let approved = task.human_review.latest_approved_tip();
    let since_approval = match approved {
        Some(approved) => Some(compare(&repo, approved, &commit).await),
        None => None,
    };
    let approval_is_current = approved.is_some() && task.human_review.approved_tip() == approved;

    let remote = RemoteBranch::refresh(&repo, Some(branch.as_str())).await;
    let (since_remote, remote_unavailable) = match remote_head_of(&remote) {
        Ok(Some(head)) => (Some(compare(&repo, &head, &commit).await), None),
        Ok(None) => (None, Some("The pull request's branch is missing on the remote.".to_string())),
        Err(error) => (None, Some(error)),
    };

    Ok(PublicationInspection {
        commit,
        branch,
        pr_url,
        own_changes,
        is_merge: parents.len() > 1,
        since_approval,
        approval_is_current,
        since_remote,
        remote_unavailable,
    })
}

/// Publish `commit` to the task's pull request. Returns the durable record of
/// the request, whatever its state: the caller shows `Published`, `Refused`
/// and `Unknown` alike, and only for the commit it asked for.
///
/// Authorization. A person's confirmation covers the commit, branch and pull
/// request it showed, and the remote head it compared the commit with
/// (`remote_head`). The request checks the branch and the pull request before it
/// pushes, pushes the commit by object ID, so it never pushes a different
/// commit, and the push succeeds only while the remote branch is still at
/// `remote_head`. The Task's status and its Human Review approval are not part of that
/// consent: publishing does not approve the Task. A move that ends the request's
/// owner is honored at the request's checkpoints: before the pending record is
/// written, after GitHub is read again, and immediately before the push. After
/// the last checkpoint the push is not interrupted. A move that arrives while the
/// push is being prepared is not seen, and the push completes with the confirmed
/// commit. That window is a known limitation.
///
/// `Err` means this call returned no record. It covers four cases: the request
/// could not start (a running task, a pull request that is not this task's, an
/// unreadable repository); a record write did not land before any push; an
/// earlier publication of a different commit, branch or pull request was
/// still pending or unknown; and a push ran but its outcome could not be
/// recorded, in which case the error text says whether the push succeeded. In the
/// third case that earlier record is reconciled against the remote and its settled state is
/// written, so the stored record can change even though the request returns
/// `Err`. A request pushes at most the commit it was given, and only after its
/// pending record was written.
#[tauri::command]
pub async fn publish_task_to_pr(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    branch: String,
    commit: String,
    pr_url: String,
    remote_head: String,
) -> Result<PrPublication, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    publish(&state, task_id, &branch, &commit, &pr_url, &remote_head).await
}

/// Whether `commit` has the shape of a full object ID. A short ID is not
/// something a person was shown to confirm.
fn is_full_object_id(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The remote branch head as a publication outcome reads it: `Ok(None)` when
/// the branch is absent, `Err` when the remote could not be asked.
fn remote_head_of(remote: &RemoteBranch) -> Result<Option<String>, String> {
    if let Some(tip) = remote.tip() {
        return Ok(Some(tip.to_string()));
    }
    if remote.is_absent() {
        return Ok(None);
    }
    Err(remote.unavailable().unwrap_or("the remote branch could not be read").to_string())
}

/// Read the pull request's state and head branch from GitHub, by its URL.
/// Reads only.
async fn pull_request_state(working_dir: &str, pr_url: &str) -> Result<(bool, String), String> {
    let listed = run_cmd("gh", &["pr", "view", pr_url, "--json", "state,headRefName"], working_dir)
        .await
        .map_err(|e| format!("could not read the pull request from GitHub: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&listed).map_err(|e| format!("could not read gh's answer: {e}"))?;
    let open = json.get("state").and_then(|s| s.as_str()) == Some("OPEN");
    let head = json
        .get("headRefName")
        .and_then(|h| h.as_str())
        .ok_or("gh's answer has no head branch")?
        .to_string();
    Ok((open, head))
}

/// What GitHub says about the pull request: whether it is open, its head
/// branch, and whether it is the branch's own pull request. Reads only.
///
/// In a unit test a value set by [`test_seam::fix_observation`] stands in for
/// `gh`, which cannot be asked offline. The override is thread-local, so
/// parallel tests cannot see each other's answers.
async fn observe_pull_request(
    working_dir: &str,
    branch: &str,
    pr_url: &str,
) -> Result<(bool, String, bool), String> {
    #[cfg(test)]
    if let Some(fixed) = test_seam::fixed() {
        // The hook runs synchronously, so what it does synchronously is in place
        // before this returns; work it spawned has not finished.
        test_seam::run_hook();
        // Lets whatever a hook started run before the request resumes.
        tokio::task::yield_now().await;
        return Ok(fixed);
    }
    let (open, head_branch) = pull_request_state(working_dir, pr_url).await?;
    let own = own_pr_url_for_branch(working_dir, branch)
        .await?
        .is_some_and(|own| crate::pr_status::same_pr_url(&own, pr_url));
    Ok((open, head_branch, own))
}

#[cfg(test)]
mod test_seam {
    use std::cell::RefCell;

    thread_local! {
        static FIXED: RefCell<Option<(bool, String, bool)>> = const { RefCell::new(None) };
        /// How many observations to let through before the hook runs, and the hook.
        static HOOK: RefCell<Option<(u32, Box<dyn FnOnce()>)>> = const { RefCell::new(None) };
    }

    /// Answer as if GitHub said: open or not, head branch, own or not.
    pub(super) fn fix_observation(open: bool, head_branch: &str, own: bool) {
        FIXED.with(|f| *f.borrow_mut() = Some((open, head_branch.to_string(), own)));
    }

    pub(super) fn fixed() -> Option<(bool, String, bool)> {
        FIXED.with(|f| f.borrow().clone())
    }

    /// Run `hook` at the observation that follows `skip` earlier ones. The
    /// request observes twice: once at its start and once after its pending
    /// record is durable, so `skip = 1` puts the hook in that window.
    pub(super) fn hook_observation_after(skip: u32, hook: Box<dyn FnOnce()>) {
        HOOK.with(|h| *h.borrow_mut() = Some((skip, hook)));
    }

    /// Run the armed hook when its observation is reached.
    pub(super) fn run_hook() {
        let due = HOOK.with(|h| {
            let mut slot = h.borrow_mut();
            let (remaining, _) = slot.as_mut()?;
            if *remaining > 0 {
                *remaining -= 1;
                return None;
            }
            slot.take().map(|(_, hook)| hook)
        });
        if let Some(hook) = due {
            hook();
        }
    }
}

/// A review fix the remote branch, as this request read it, provably holds.
struct DeliveredFix {
    /// The item's place in the plan, and what identifies it there. The write
    /// settles it only if the plan still has the same item and commit.
    index: usize,
    comment_id: Option<u64>,
    commit: String,
    /// The effect the remote read proved present in the branch tip. The write
    /// clears the marker only while the item still records this same effect.
    effect: FixEffect,
}

/// The review fixes of the Task's plan that `remote` provably holds, by the
/// rule Apply and Sync replies use. Empty when the Task has no plan, no branch,
/// or nothing the remote holds. Reads Git only; the plan is worked on as a copy.
async fn delivered_review_fixes(
    state: &crate::AppState,
    task_id: Uuid,
    working_dir: &str,
    remote: &RemoteBranch,
) -> Vec<DeliveredFix> {
    let Some(task) = state.task.tasks.read().await.get(&task_id).cloned() else {
        return Vec::new();
    };
    let (Some(branch), Some(mut plan)) = (task.branch_name.as_deref(), task.pr_review_plan.clone()) else {
        return Vec::new();
    };
    let candidates = delivery_candidates(&plan);
    let delivered = delivered_against_remote(working_dir, branch, &mut plan, remote, &candidates).await;
    let mut fixes: Vec<DeliveredFix> = delivered
        .into_iter()
        .filter_map(|index| {
            let item = &plan.items[index];
            Some(DeliveredFix {
                index,
                comment_id: item.comment_id,
                commit: item.fix_commit.clone()?,
                effect: item.fix_effect.clone()?,
            })
        })
        .collect();
    fixes.sort_by_key(|f| f.index);
    fixes
}

/// Write `record` as the task's publication, but only while the task still
/// holds `expected` (compare-and-set). `Err` says whether the write landed:
/// `NotPublished` means the board is unchanged, including when `expected` no
/// longer matches; `PublishedNotDurable` means the new record is in place but
/// was not confirmed on disk.
async fn write_publication(
    state: &crate::AppState,
    task_id: Uuid,
    expected: Option<&PrPublication>,
    record: &PrPublication,
) -> Result<(), RecordWriteError> {
    write_publication_settling(state, task_id, expected, record, &[]).await
}

/// [`write_publication`], which also clears the not-yet-on-the-remote marker of
/// the review `delivered` fixes in the same board write, so a restart finds the
/// record and the plan agreeing. A fix whose item or commit changed since it
/// was observed is left as it is.
async fn write_publication_settling(
    state: &crate::AppState,
    task_id: Uuid,
    expected: Option<&PrPublication>,
    record: &PrPublication,
    delivered: &[DeliveredFix],
) -> Result<(), RecordWriteError> {
    let recorded = AtomicBool::new(false);
    let apply = |staged: &mut std::collections::HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            if task.pr_publication.as_ref() == expected {
                task.pr_publication = Some(record.clone());
                recorded.store(true, Ordering::SeqCst);
                // A recorded residue is evidence of edits the plan does not account for
                // (a failed fix left them in the checkout). While it stands, no marker
                // is cleared, however the remote reads.
                let residue_free = task.review_fix_residue.is_none();
                if let Some(plan) = task.pr_review_plan.as_mut().filter(|_| residue_free) {
                    for fix in delivered {
                        if let Some(item) = plan.items.get_mut(fix.index) {
                            // Only the commit and effect the remote read proved are cleared:
                            // a later Apply that re-records the item (no commit, or another
                            // commit and effect) keeps its marker.
                            if item.fix_done
                                && item.comment_id == fix.comment_id
                                && item.fix_commit.as_deref() == Some(fix.commit.as_str())
                                && item.fix_effect.as_ref() == Some(&fix.effect)
                            {
                                item.fix_uncommitted = false;
                            }
                        }
                    }
                }
            }
        }
    };
    let written = lifecycle::record_typed(&state.task.tasks, &state.storage, task_id, &apply).await;
    // The compare-and-set decides first: when `expected` no longer matches, the
    // record was not written whatever the save reported.
    if !recorded.load(Ordering::SeqCst) {
        return Err(RecordWriteError::NotPublished(
            "the task's publication record changed while this request was running".to_string(),
        ));
    }
    written
}

/// The message for a publication record that did not land.
fn record_write_failure(error: RecordWriteError) -> String {
    format!("the publication could not be recorded: {error}")
}

/// Record that the approved `commit` is on `branch` for `pr_url`, after the
/// remote was read at it: pushed by this request, or already there. Without
/// this record an approved correction linked to its pull request is not
/// delivered (see `open_delivery`), so a retry that finds the remote already
/// at the commit must write it too.
///
/// A record already `Published` for this exact commit, branch and pull request
/// is left as it is. An unreconciled record for anything else is not
/// overwritten, because its outcome is still unknown; the caller refuses.
#[cfg(test)]
pub(in crate::commands::pr) async fn record_approved_publication(
    state: &crate::AppState,
    task_id: Uuid,
    branch: &str,
    commit: &str,
    pr_url: &str,
) -> Result<(), String> {
    let working_dir = resolve_repository_dir(state, task_id).await?;
    let (push_url, configured_destination) = origin_push_destination(&working_dir).await?;
    let existing = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .and_then(|task| task.pr_publication.clone());
    let (destination, read_url) = existing
        .as_ref()
        .filter(|record| record.needs_reconciliation())
        .and_then(|record| record.push_destination.clone())
        .map_or((configured_destination, push_url), |recorded| {
            (recorded.clone(), recorded)
        });
    let remote = refresh_push_branch(&working_dir, branch, &read_url).await?;
    record_approved_publication_inner(
        state,
        task_id,
        branch,
        commit,
        pr_url,
        Some(remote),
        Some(destination),
    )
    .await
}

/// Record an approved-existing-PR publication from a fresh observation of
/// the same push URL used by its pinned push.
pub(in crate::commands::pr) async fn record_approved_publication_on_observed_remote(
    state: &crate::AppState,
    task_id: Uuid,
    branch: &str,
    commit: &str,
    pr_url: &str,
    remote_head: Option<String>,
    push_destination: &str,
) -> Result<(), String> {
    let working_dir = resolve_repository_dir(state, task_id).await?;
    if commit_on_remote(&working_dir, commit, &remote_head).await != Some(true) {
        return Err(format!(
            "The publication of {} to {} is not confirmed by the push remote. It stays unsettled until GitHub confirms it.",
            short_commit(commit), pr_url
        ));
    }
    let remote = RemoteBranch::from_observed_tip(&working_dir, remote_head);
    record_approved_publication_inner(
        state,
        task_id,
        branch,
        commit,
        pr_url,
        Some(remote),
        Some(push_destination.to_string()),
    )
    .await
}

async fn record_approved_publication_inner(
    state: &crate::AppState,
    task_id: Uuid,
    branch: &str,
    commit: &str,
    pr_url: &str,
    mut observed_remote: Option<RemoteBranch>,
    push_destination: Option<String>,
) -> Result<(), String> {
    let existing = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .and_then(|t| t.pr_publication.clone());
    let same = |r: &PrPublication| {
        r.commit == commit
            && r.branch == branch
            && crate::pr_status::same_pr_url(&r.pr_url, pr_url)
            && r.push_destination == push_destination
    };
    if let Some(record) = existing.as_ref() {
        if same(record) && record.state == (PublicationState::Published {}) {
            return Ok(());
        }
        if record.needs_reconciliation() && !same(record) {
            return Err(format!(
                "An earlier publication of {} to {} is still unsettled, so the approved commit {} was \
                 not recorded as published. Reconcile that publication first.",
                short_commit(&record.commit),
                record.pr_url,
                short_commit(commit),
            ));
        }
    }
    let settles_matching = existing.as_ref().is_some_and(|r| same(r) && r.needs_reconciliation());
    // The review fixes that the same remote read confirms; cleared with the settlement.
    let mut delivered = Vec::new();
    if settles_matching {
        // Settling an unsettled record is a claim that the remote holds the commit.
        // A caller that observed the exact push URL supplies that read here;
        // other publication paths refresh their configured origin.
        // The read precedes the compare-and-set write below. The settled record does not
        // store that read; a remote move between the two is a residual limit (module docs).
        let working_dir = resolve_repository_dir(state, task_id).await?;
        if observed_remote.is_none() {
            observed_remote = Some(RemoteBranch::refresh(&working_dir, Some(branch)).await);
        }
        let remote = observed_remote
            .as_ref()
            .expect("the publication settlement has a remote observation");
        let head = remote_head_of(remote)?;
        if commit_on_remote(&working_dir, commit, &head).await != Some(true) {
            return Err(format!(
                "The publication of {} to {} is not confirmed by the remote branch, so it was not \
                 settled as published. It stays unsettled until GitHub confirms it.",
                short_commit(commit),
                pr_url,
            ));
        }
        delivered = delivered_review_fixes(state, task_id, &working_dir, remote).await;
    }
    let now = chrono::Utc::now();
    let record = match existing.as_ref() {
        // The same publication, settled by the remote read: only its outcome and
        // update time change. Its request, the remote head it was made against and
        // its original request time stay as they were recorded.
        Some(recorded) if settles_matching => PrPublication {
            state: PublicationState::Published {},
            updated_at: now,
            settled_from_unknown: settled_from_unknown_of(recorded),
            ..recorded.clone()
        },
        _ => PrPublication {
            request_id: Uuid::new_v4(),
            commit: commit.to_string(),
            branch: branch.to_string(),
            pr_url: pr_url.to_string(),
            remote_before: None,
            push_destination: push_destination.clone(),
            state: PublicationState::Published {},
            requested_at: now,
            updated_at: now,
            settled_from_unknown: None,
        },
    };
    write_publication_settling(state, task_id, existing.as_ref(), &record, &delivered)
        .await
        .map_err(record_write_failure)
}

/// Persist the approved existing-PR delivery before its push. The caller has
/// already observed the push remote and records that exact head for recovery.
pub(in crate::commands::pr) async fn begin_approved_publication(
    state: &crate::AppState,
    task_id: Uuid,
    branch: &str,
    commit: &str,
    pr_url: &str,
    remote_before: Option<String>,
    push_destination: String,
) -> Result<PrPublication, String> {
    let key = crate::pr_status::PrKey::from_pr_url(pr_url)
        .ok_or_else(|| "The existing pull request has no canonical GitHub identity.".to_string())?;
    let canonical_url = format!("https://github.com/{}/pull/{}", key.repo, key.number);
    let existing = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .and_then(|task| task.pr_publication.clone());
    if existing.as_ref().is_some_and(PrPublication::needs_reconciliation) {
        return Err("An earlier publication is still unsettled; reconcile it before pushing again.".to_string());
    }
    let record = PrPublication::pending(
        Uuid::new_v4(),
        commit.to_string(),
        branch.to_string(),
        canonical_url,
        remote_before,
        chrono::Utc::now(),
    );
    let record = PrPublication {
        push_destination: Some(push_destination),
        ..record
    };
    write_publication(state, task_id, existing.as_ref(), &record)
        .await
        .map_err(|error| format!("{}. Nothing was pushed.", record_write_failure(error)))?;
    Ok(record)
}

/// Settle a prior approved-existing-PR request from a fresh read of the same
/// push remote. A Published result must still pass the usual remote read-back
/// and review-fix settlement path before it is accepted.
pub(in crate::commands::pr) async fn reconcile_approved_publication(
    state: &crate::AppState,
    task_id: Uuid,
    observation: ApprovedPublicationObservation<'_>,
) -> Result<bool, String> {
    let existing = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .and_then(|task| task.pr_publication.clone());
    let Some(record) = existing.filter(PrPublication::needs_reconciliation) else {
        return Ok(false);
    };
    if record.push_destination.as_deref() != Some(observation.push_destination) {
        return Err("The earlier publication has no matching push-destination evidence. Its outcome remains unresolved; no new push was made.".into());
    }
    let remote_now = Ok(observation.remote_head.clone());
    let on_remote =
        commit_on_remote(observation.working_dir, &record.commit, &observation.remote_head).await;
    let Some(settled_state) = reconcile(&record, &remote_now, on_remote) else {
        return Err(format!(
            "The earlier publication of {} to {} is still unsettled; the remote could not confirm its outcome.",
            short_commit(&record.commit), record.pr_url
        ));
    };
    let updated = PrPublication {
        state: settled_state,
        updated_at: chrono::Utc::now(),
        settled_from_unknown: settled_from_unknown_of(&record),
        ..record.clone()
    };
    let same_request = record.commit == observation.commit
        && record.branch == observation.branch
        && crate::pr_status::same_pr_url(&record.pr_url, observation.pr_url);
    if updated.state == (PublicationState::Published {}) {
        record_approved_publication_on_observed_remote(
            state,
            task_id,
            &record.branch,
            &record.commit,
            &record.pr_url,
            observation.remote_head,
            observation.push_destination,
        )
        .await?;
        if same_request {
            return Ok(true);
        }
    } else {
        write_publication_settling(state, task_id, Some(&record), &updated, &[])
            .await
            .map_err(record_write_failure)?;
    }
    Err(format!(
        "An earlier publication of {} to {} was reconciled. Nothing was pushed for the current request; retry it to publish {}.",
        short_commit(&record.commit), record.pr_url, short_commit(observation.commit)
    ))
}

/// Identity needed to read the right push remote before reconciling an
/// interrupted approved-existing-PR request.
pub(in crate::commands::pr) async fn pending_approved_publication_identity(
    state: &crate::AppState,
    task_id: Uuid,
) -> Option<(String, String, Option<String>)> {
    state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .and_then(|task| task.pr_publication.as_ref())
        .filter(|record| record.needs_reconciliation())
        .map(|record| (record.branch.clone(), record.commit.clone(), record.push_destination.clone()))
}

/// Keep a request that passed its pre-push write from blocking future work
/// when approval or ownership changes at the final gate before git starts.
pub(in crate::commands::pr) async fn refuse_approved_publication_before_push(
    state: &crate::AppState,
    task_id: Uuid,
    pending: &PrPublication,
    reason: String,
) -> Result<(), String> {
    let mut refused = pending.clone();
    refused.state = PublicationState::Refused { reason };
    refused.updated_at = chrono::Utc::now();
    write_publication(state, task_id, Some(pending), &refused)
        .await
        .map_err(record_write_failure)
}

/// Settle a request whose push was sent and reported failed, once the remote
/// was read back and the approved commit was not on it. `settled` is the
/// classified `Refused` or `Unknown` outcome.
pub(in crate::commands::pr) async fn settle_unpublished_approved_publication(
    state: &crate::AppState,
    task_id: Uuid,
    pending: &PrPublication,
    settled: PublicationState,
) -> Result<(), String> {
    let mut finished = pending.clone();
    finished.state = settled;
    finished.updated_at = chrono::Utc::now();
    write_publication(state, task_id, Some(pending), &finished)
        .await
        .map_err(record_write_failure)
}

/// Refuse while the task is queued, being worked on, in AI review, or while
/// an agent run is live. Checked before the reservation, because the
/// reservation ends an existing run's ownership and would cancel it.
async fn refuse_while_running(state: &crate::AppState, task_id: Uuid) -> Result<(), String> {
    const REFUSAL: &str = "This task is queued, being worked on, or in AI review. Publish to PR once its run \
                           has finished, so the commit you publish is the one that run left.";
    let status = state.task.tasks.read().await.get(&task_id).map(|t| t.status.clone());
    if matches!(status, Some(TaskStatus::Queue | TaskStatus::InProgress | TaskStatus::AiReview)) {
        return Err(REFUSAL.to_string());
    }
    if let Some(executor) = state.executor.get() {
        if executor.task_run(task_id).await.live {
            return Err(REFUSAL.to_string());
        }
    }
    Ok(())
}

/// Whether `commit` is on the remote: the remote head itself, or reachable from
/// it. `None` when Git could not say.
async fn commit_on_remote(working_dir: &str, commit: &str, head: &Option<String>) -> Option<bool> {
    let dir = std::path::Path::new(working_dir);
    match head {
        None => Some(false),
        Some(h) if h == commit => Some(true),
        Some(h) => restack::is_ancestor(dir, commit, h).await.ok(),
    }
}

/// The reason of the Unknown outcome that `record` carries, or the one an
/// earlier settlement already kept. Every settlement that replaces the state
/// uses it, so the reason survives the change of state.
fn settled_from_unknown_of(record: &PrPublication) -> Option<String> {
    match &record.state {
        PublicationState::Unknown { reason } => Some(reason.clone()),
        _ => record.settled_from_unknown.clone(),
    }
}

/// A commit [`publish_request`] pushed to its pull request's branch, or found
/// there.
struct Landed {
    repo_dir: String,
    pr_url: String,
    commit: String,
}

/// [`publish_request`], then tell the person when the published commit's pull
/// request is not confirmed to carry the Task's review record. That is owed
/// whenever the commit reached the branch, including when reading the remote
/// back or recording the outcome then failed.
async fn publish(
    state: &crate::AppState,
    task_id: Uuid,
    confirmed_branch: &str,
    commit: &str,
    pr_url: &str,
    inspected_remote_head: &str,
) -> Result<PrPublication, String> {
    let mut landed = None;
    let outcome = publish_request(
        state,
        task_id,
        confirmed_branch,
        commit,
        pr_url,
        inspected_remote_head,
        &mut landed,
    )
    .await;
    if let Some(Landed { repo_dir, pr_url, commit }) = landed {
        super::review_record::report(state, task_id, &repo_dir, &pr_url, Some(&commit), None).await;
    }
    outcome
}

async fn publish_request(
    state: &crate::AppState,
    task_id: Uuid,
    confirmed_branch: &str,
    commit: &str,
    pr_url: &str,
    inspected_remote_head: &str,
    landed: &mut Option<Landed>,
) -> Result<PrPublication, String> {
    if !is_full_object_id(commit) {
        return Err("The commit to publish must be a full object ID.".to_string());
    }
    if !is_full_object_id(inspected_remote_head) {
        return Err("The inspected remote head must be a full object ID.".to_string());
    }
    refuse_while_running(state, task_id).await?;
    // Serialized with every other lifecycle change and PR side effect for this
    // task. The reservation also refuses an unfinished restack, integration or
    // worker recovery. It is the explicit admission: the person's confirmation
    // of this commit stands in for the Human Review approval that a generic
    // delivery would need, and nothing here approves the task.
    let lease = reserve_task_for_explicit_publication(state, task_id).await?;

    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or("Task not found")?;
    if task.branch_name.as_deref() != Some(confirmed_branch) {
        return Err(
            "The task's branch is no longer the branch you confirmed, so nothing was published. \
             Review the commit and confirm again."
                .to_string(),
        );
    }
    // An unresolved AI Review fix means the checkout's content is not known to be
    // the one confirmed. Publication waits for a person to resolve it.
    if let Some(refusal) = task.review_fix_residue_refusal() {
        return Err(format!("so nothing was published. {refusal}"));
    }
    let branch = task
        .branch_name
        .clone()
        .ok_or("This task has no branch recorded, so there is nothing to publish.")?;
    if !crate::pr_status::same_pr_url(&pr_url_for_task(&task)?, pr_url) {
        return Err(
            "The pull request you confirmed is not this task's pull request, so nothing was published."
                .to_string(),
        );
    }
    let working_dir = resolve_repository_dir(state, task_id).await?;
    let existing = task.pr_publication.clone();
    let replay = replay(existing.as_ref(), commit, &branch, pr_url);
    let on_branch = |dir: &str| Landed {
        repo_dir: dir.to_string(),
        pr_url: pr_url.to_string(),
        commit: commit.to_string(),
    };
    if replay == Replay::AlreadyPublished {
        *landed = Some(on_branch(&working_dir));
        return Ok(existing.expect("replay names an existing record"));
    }
    let (push_url, push_destination) = origin_push_destination(&working_dir).await?;

    if replay == Replay::MustReconcile {
            let record = existing.expect("replay names an existing record");
            if record.push_destination.as_deref() != Some(push_destination.as_str()) {
                return Err("The earlier publication has missing or changed push-destination evidence. Its outcome remains unresolved; no new push was made.".into());
            }
            let remote = refresh_push_branch(&working_dir, &record.branch, &push_url).await?;
            let remote_now = remote_head_of(&remote);
            let on_remote = match &remote_now {
                Ok(head) => commit_on_remote(&working_dir, &record.commit, head).await,
                Err(_) => None,
            };
            let Some(state_now) = reconcile(&record, &remote_now, on_remote) else {
                return Err(
                    "An earlier publication's outcome is still unknown, because the remote branch could not \
                     confirm it. Nothing new was pushed. Try again once GitHub can be reached."
                        .to_string(),
                );
            };
            let updated = PrPublication {
                state: state_now,
                updated_at: chrono::Utc::now(),
                settled_from_unknown: settled_from_unknown_of(&record),
                ..record.clone()
            };
            // The remote was just read: when it holds the record's commit, it
            // also settles the review fixes it carries, but only for a record
            // of this branch and pull request: another branch's remote says
            // nothing about this Task's plan.
            let delivered = if updated.state == (PublicationState::Published {})
                && record.branch == branch
                && crate::pr_status::same_pr_url(&record.pr_url, pr_url)
            {
                delivered_review_fixes(state, task_id, &working_dir, &remote).await
            } else {
                Vec::new()
            };
            if updated.state == (PublicationState::Published {})
                && updated.commit == commit
                && updated.branch == branch
                && crate::pr_status::same_pr_url(&updated.pr_url, pr_url)
            {
                *landed = Some(on_branch(&working_dir));
            }
            write_publication_settling(state, task_id, Some(&record), &updated, &delivered)
                .await
                .map_err(record_write_failure)?;
            if updated.commit != commit
                || updated.branch != branch
                || !crate::pr_status::same_pr_url(&updated.pr_url, pr_url)
            {
                // The stored record was for another commit, branch or pull request.
                // Its outcome is now settled, but this request was not pushed, and
                // reconciling must not start a push for it.
                return Err(format!(
                    "An earlier publication of {} from {} to {} was settled against the remote. The commit you \
                     confirmed, {}, was not published, and nothing was pushed for it. Confirm the publication \
                     again to publish it.",
                    short_commit(&record.commit),
                    record.branch,
                    record.pr_url,
                    short_commit(commit),
                ));
            }
            return Ok(updated);
    }

    // Observe everything the start rules need. Reads only.
    refuse_if_pr_operation_cancelled(&lease, "reading the pull request")?;
    let local_tip = task_branch_tip(state, task_id).await?;
    let (open, head_branch, own) = observe_pull_request(&working_dir, &branch, pr_url).await?;
    let remote = refresh_push_branch(&working_dir, &branch, &push_url).await?;
    let remote_head = remote_head_of(&remote)?;
    let remote_head_is_ancestor = match &remote_head {
        Some(head) => matches!(restack::is_ancestor(std::path::Path::new(&working_dir), head, commit).await, Ok(true)),
        None => false,
    };
    let observed = StartObservation {
        local_tip,
        remote_head: remote_head.clone(),
        remote_head_is_ancestor,
        pull_request: PullRequestObservation { open, head_branch, is_branch_pull_request: own },
    };

    let now = chrono::Utc::now();
    let mut record = PrPublication::pending(
        Uuid::new_v4(),
        commit.to_string(),
        branch.clone(),
        pr_url.to_string(),
        remote_head.clone(),
        now,
    );
    record.push_destination = Some(push_destination.clone());
    if let Some(reason) = start_refusal(commit, &branch, inspected_remote_head, &observed) {
        // Nothing reached the remote. The refusal is recorded so the outcome
        // stays visible, and a new request may start afterwards.
        record.state = PublicationState::Refused { reason };
        write_publication(state, task_id, existing.as_ref(), &record).await.map_err(record_write_failure)?;
        return Ok(record);
    }

    // The record is durable before the push. If it cannot be written, nothing
    // is pushed.
    refuse_if_pr_operation_cancelled(&lease, "publishing the commit")?;
    write_publication(state, task_id, existing.as_ref(), &record)
        .await
        .map_err(|e| format!("{}. Nothing was pushed.", record_write_failure(e)))?;

    let pending = record.clone();
    // The pull request and the remote branch are read again once the record is
    // durable, so that a merge, close or new remote commit since the first read
    // is not pushed into. This narrows the window; it does not close it (see the
    // module docs).
    let reread = async {
        let (open, head_branch, own) = observe_pull_request(&working_dir, &branch, pr_url)
            .await
            .map_err(|e| format!("the pull request could not be read again before the push, so nothing was pushed: {e}"))?;
        let (_, current_destination) = origin_push_destination(&working_dir)
            .await
            .map_err(|e| format!("the push destination could not be rechecked before publication: {e}"))?;
        if current_destination != push_destination {
            return Err("The push destination changed after inspection. Nothing was pushed; confirm the publication again.".into());
        }
        let remote = refresh_push_branch(&working_dir, &branch, &push_url).await?;
        let head = remote_head_of(&remote)
            .map_err(|e| format!("the remote branch could not be read again before the push, so nothing was pushed: {e}"))?;
        Ok::<_, String>(StartObservation {
            remote_head: head,
            pull_request: PullRequestObservation { open, head_branch, is_branch_pull_request: own },
            ..observed.clone()
        })
    };
    let recheck = match reread.await {
        Ok(observation) => observation,
        Err(reason) => {
            record.state = PublicationState::Refused { reason };
            write_publication(state, task_id, Some(&pending), &record).await.map_err(record_write_failure)?;
            return Ok(record);
        }
    };
    if let Some(reason) = start_refusal(commit, &branch, inspected_remote_head, &recheck) {
        record.state = PublicationState::Refused { reason };
        write_publication(state, task_id, Some(&pending), &record).await.map_err(record_write_failure)?;
        return Ok(record);
    }
    // The owner may have been ended while the pending record was written and
    // GitHub was read again. Nothing has been pushed yet, so that is recorded
    // as a refusal rather than pushed over the move.
    // Checked again by the push itself, after its last preparation step and
    // immediately before git is spawned: a cancellation that lands while the
    // branch is being read still stops the push here, and is recorded as a
    // refusal rather than reported as a push that failed.
    let stopped_before_push = AtomicBool::new(false);
    let gate = || {
        refuse_if_pr_operation_cancelled(&lease, "pushing the branch")
            .inspect_err(|_| stopped_before_push.store(true, Ordering::SeqCst))
    };
    // The push itself requires the remote branch to still be the inspected head,
    // so a move after the re-read above is refused rather than pushed over.
    let (_, current_destination) = origin_push_destination(&working_dir).await?;
    if current_destination != push_destination {
        record.state = PublicationState::Refused {
            reason: "The push destination changed before publication. Nothing was pushed; confirm the publication again.".into(),
        };
        write_publication(state, task_id, Some(&pending), &record).await.map_err(record_write_failure)?;
        return Ok(record);
    }
    let push = push_reviewed_commit_to_url_gated(
        &working_dir,
        &branch,
        commit,
        inspected_remote_head,
        &push_url,
        &gate,
    )
    .await;
    if stopped_before_push.load(Ordering::SeqCst) {
        // The reason is about this request, not the Task: an owner can be ended
        // by a move that was then refused, or by a stop that timed out.
        record.state = PublicationState::Refused {
            reason: "This publication was stopped before the push, because the task's pull request \
                     operation was ended while it was being prepared. Nothing was pushed. Publish \
                     again to retry."
                .to_string(),
        };
        write_publication(state, task_id, Some(&pending), &record).await.map_err(record_write_failure)?;
        return Ok(record);
    }
    // A push that reported success put the commit on the branch, even when the
    // read-back below fails and leaves the record pending.
    if push.is_ok() {
        *landed = Some(on_branch(&working_dir));
    }
    let remote_read = refresh_push_branch(&working_dir, &branch, &push_url).await?;
    let remote_after = remote_head_of(&remote_read);
    let settled = classify_outcome(commit, remote_head.as_deref(), &remote_after, &push);
    // Only a read-back that found the commit is evidence for the review fixes.
    // A refusal, a pending or an unknown outcome proves nothing about them.
    let delivered = if settled == (PublicationState::Published {}) {
        delivered_review_fixes(state, task_id, &working_dir, &remote_read).await
    } else {
        Vec::new()
    };

    // A push that reported failure may still have landed.
    if settled == (PublicationState::Published {}) {
        *landed = Some(on_branch(&working_dir));
    }
    let outcome = if push.is_ok() { "succeeded" } else { "failed" };
    let finished = PrPublication { state: settled, updated_at: chrono::Utc::now(), ..record };
    write_publication_settling(state, task_id, Some(&pending), &finished, &delivered).await.map_err(|e| match e {
        // Nothing changed on disk or in memory: the record still says pending.
        RecordWriteError::NotPublished(_) => format!(
            "The push {outcome}, but its outcome could not be recorded: {e}. The record still says pending, so \
             the next request reads the remote again before it publishes."
        ),
        // The settled record is in memory and was written, but was not confirmed
        // durable. A restart may bring back the pending record, which the next
        // request reconciles against the remote before it publishes.
        RecordWriteError::PublishedNotDurable(_) => format!(
            "The push {outcome}, and its outcome is recorded, but the record could not be confirmed on disk: {e}. \
             If the application restarts first, the next request reads the remote again before it publishes."
        ),
    })?;
    Ok(finished)
}

/// The first twelve characters of a commit, for messages a person reads.
fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

#[cfg(test)]
mod tests {
    use super::is_full_object_id;

    #[test]
    fn only_full_lowercase_object_ids_are_accepted_as_a_publication_commit() {
        assert!(is_full_object_id(&"a".repeat(40)));
        assert!(is_full_object_id(&"0".repeat(64)));
        assert!(!is_full_object_id("abc"));
        assert!(!is_full_object_id(&"A".repeat(40)));
        assert!(!is_full_object_id(&format!("{}g", "a".repeat(39))));
        assert!(!is_full_object_id(&format!("{} ", "a".repeat(39))));
    }
}

#[cfg(test)]
mod orchestration {
    //! The publish command against a real bare remote. GitHub's answer is the
    //! only stand-in ([`super::test_seam`]); every Git effect is real.

    use super::{
        inspect, record_approved_publication, remote_head_of, test_seam, write_publication_settling, DeliveredFix,
    };
    use crate::domain::publication::{PrPublication, PublicationState};
    use crate::domain::task::{
        FixEffect, HumanReviewRecord, PrReviewDecision, PrReviewItem, PrReviewPlan, ReviewFixResidue,
    };
    use crate::domain::{AgentConfig, AgentType, Project, ProjectScope, Repository, Task, TaskStatus};
    use crate::test_helpers::create_test_task_full;
    use crate::worktree::delivery;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    const PR: &str = "https://github.com/BarraDev/slashit/pull/9";
    const BRANCH: &str = "task-branch";

    /// A request confirmed against the remote head as it is now, as by a person
    /// who has just inspected it. When the remote cannot be read, a head that
    /// matches nothing stands in.
    async fn publish(
        state: &crate::AppState,
        task_id: Uuid,
        branch: &str,
        commit: &str,
        pr_url: &str,
    ) -> Result<PrPublication, String> {
        let dir = state.repository.repositories.read().await.values().next().unwrap().local_path.clone();
        let remote = delivery::RemoteBranch::refresh(&dir, Some(BRANCH)).await;
        let head = remote_head_of(&remote).ok().flatten().unwrap_or_else(|| "0".repeat(40));
        super::publish(state, task_id, branch, commit, pr_url, &head).await
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    struct Fx {
        _tmp: tempfile::TempDir,
        state: crate::AppState,
        task_id: Uuid,
        project_id: Uuid,
        remote: PathBuf,
        checkout: PathBuf,
        config: PathBuf,
        base: String,
        paths: std::sync::Arc<crate::config::paths::AppPaths>,
    }

    async fn fixture() -> Fx {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = tmp.path().join("config");
        let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
            config.clone(),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ));
        let (state, _) = crate::app_core::build_state_with_paths(paths.clone()).await.unwrap();

        let remote = tmp.path().join("remote.git");
        let checkout = tmp.path().join("checkout");
        git(tmp.path(), &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(tmp.path(), &["init", "-q", "-b", "main", checkout.to_str().unwrap()]);
        git(&checkout, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&checkout, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&checkout, &["push", "-q", "-u", "origin", "main"]);
        git(&checkout, &["checkout", "-q", "-b", BRANCH]);
        git(&checkout, &["push", "-q", "-u", "origin", BRANCH]);
        let base = git(&checkout, &["rev-parse", "HEAD"]);

        let repository_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        state.repository.repositories.write().await.insert(
            repository_id,
            Repository {
                id: repository_id,
                local_path: checkout.to_string_lossy().to_string(),
                remote_url: None,
                remote_type: None,
                created_at: chrono::Utc::now(),
            },
        );
        state.project.projects.write().await.insert(
            project_id,
            Project {
                id: project_id,
                name: "p".into(),
                repository_id: Some(repository_id),
                scope: ProjectScope::default(),
                state_location: crate::config::paths::StateLocation::External,
                base: None,
                base_sync: Default::default(),
                agent_type: AgentType::ClaudeCode,
                agent_config: AgentConfig {
                    agent_type: AgentType::ClaudeCode,
                    command: "claude".into(),
                    args: Vec::new(),
                    env: HashMap::new(),
                    model: None,
                    api_key: None,
                },
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                removed_at: None,
                pr_review_defaults: Default::default(),
                coordinator_model: None,
            },
        );

        let mut task = create_test_task_full("publish", project_id, TaskStatus::HumanReview, 0);
        task.branch_name = Some(BRANCH.to_string());
        task.pr_url = Some(PR.to_string());
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state.storage.save_project_tasks(project_id, &[task]).unwrap();

        Fx { _tmp: tmp, state, task_id, project_id, remote, checkout, config, base, paths }
    }

    impl Fx {
        /// Make every save of the board fail: a regular file where the legacy
        /// tasks directory has to be, so the atomic write cannot create it.
        /// Behaves the same for every user, root included.
        fn block_persistence(&self) {
            let dir = self.config.join("tasks");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::write(&dir, b"not a directory").expect("place persistence blocker");
        }

        fn unblock_persistence(&self) {
            let dir = self.config.join("tasks");
            let _ = std::fs::remove_file(&dir);
            std::fs::create_dir_all(&dir).expect("restore the tasks directory");
        }

        /// Make the next push to the bare remote block persistence after the
        /// ref has moved: a `post-receive` hook replaces the tasks directory.
        /// The push itself succeeds, so the settled record write is the one that fails.
        #[cfg(unix)]
        fn block_persistence_after_next_push(&self) {
            let dir = self.config.join("tasks");
            let hook = self.remote.join("hooks").join("post-receive");
            let script = format!(
                "#!/bin/sh\nrm -rf '{d}'\nprintf 'not a directory' > '{d}'\n",
                d = dir.display()
            );
            // Published by `write_executable`'s short-lived child, not written
            // by this process, so git's exec of the hook cannot fail with
            // ETXTBSY while a fork still holds it open for writing.
            crate::test_helpers::write_executable(&hook, &script);
        }

        #[cfg(unix)]
        fn remove_post_receive_hook(&self) {
            let _ = std::fs::remove_file(self.remote.join("hooks").join("post-receive"));
        }

        /// Commit one more change on the task branch and return its ID.
        fn commit(&self, name: &str) -> String {
            git(&self.checkout, &["checkout", "-q", BRANCH]);
            std::fs::write(self.checkout.join(name), name).unwrap();
            git(&self.checkout, &["add", name]);
            git(&self.checkout, &["commit", "-q", "-m", name]);
            git(&self.checkout, &["rev-parse", "HEAD"])
        }

        /// The branch head on the remote, read from the bare repository.
        fn remote_head(&self) -> Option<String> {
            let listed = git(&self.remote, &["for-each-ref", "--format=%(objectname)", &format!("refs/heads/{BRANCH}")]);
            (!listed.is_empty()).then_some(listed)
        }

        /// What a fix agent would have done: change `name` in the checkout,
        /// recording the trees before and after, then commit it as the fix's
        /// commit. Returns that commit and the effect.
        async fn fix_committed(&self, name: &str) -> (String, FixEffect) {
            git(&self.checkout, &["checkout", "-q", BRANCH]);
            let dir = self.checkout.to_str().unwrap();
            let before_tree = delivery::checkout_snapshot(dir).await.unwrap();
            std::fs::write(self.checkout.join(name), format!("fix for {name}\n")).unwrap();
            let after_tree = delivery::checkout_snapshot(dir).await.unwrap();
            git(&self.checkout, &["add", name]);
            git(&self.checkout, &["commit", "-q", "-m", &format!("fix {name}")]);
            (git(&self.checkout, &["rev-parse", "HEAD"]), FixEffect { before_tree, after_tree })
        }

        /// Give the Task a review plan whose one approved Fix item was made,
        /// committed (`commit`) and not yet seen on the remote, as a first
        /// Apply with Auto-push off leaves it.
        async fn seed_plan_with_unpublished_fix(&self, commit: &str, effect: FixEffect) {
            let item = PrReviewItem {
                comment_id: Some(7),
                summary: "rename".into(),
                decision: PrReviewDecision::Fix,
                reasoning: String::new(),
                proposed_change: String::new(),
                approved: true,
                user_note: String::new(),
                fix_done: true,
                fix_uncommitted: true,
                fix_commit: Some(commit.to_string()),
                fix_effect: Some(effect),
                proposed_change_override: None,
                reply_posted: false,
                reply_uncertain: false,
                last_agent_summary: Some("done".into()),
                last_error: None,
                pr_reply_text: None,
                reply_comment_id: None,
                fix_test_evidence: None,
            };
            let plan = PrReviewPlan {
                analyzed_head_oid: None,
                analyzed_worktree_oid: None,
                analyzed_worktree_fingerprint: None,
                analyzed_at: None,
                analyzed_pr_state: None,
                human_edit_revision: 0,
                generated_at: chrono::Utc::now(),
                pr_url: PR.to_string(),
                review_decision: None,
                comments: Vec::new(),
                items: vec![item],
                raw_plan: String::new(),
                last_apply: None,
                fixed_content: Vec::new(),
            };
            let mut tasks = self.state.task.tasks.write().await;
            tasks.get_mut(&self.task_id).unwrap().pr_review_plan = Some(plan);
            let board: Vec<Task> = tasks.values().cloned().collect();
            self.state.storage.save_project_tasks(self.project_id, &board).unwrap();
        }

        async fn plan_item(&self) -> PrReviewItem {
            self.task().await.pr_review_plan.expect("the task keeps its plan").items.remove(0)
        }

        /// The plan item as the file holds it, for what a restart would find.
        fn persisted_plan_item(&self) -> PrReviewItem {
            let board = self.state.storage.load_project_tasks(self.project_id).unwrap();
            let task = board.into_iter().find(|t| t.id == self.task_id).unwrap();
            task.pr_review_plan.expect("the plan is on disk").items.remove(0)
        }

        async fn task(&self) -> Task {
            self.state.task.tasks.read().await.get(&self.task_id).cloned().unwrap()
        }

        async fn record(&self) -> Option<PrPublication> {
            self.task().await.pr_publication
        }

        /// The publication record as the board file on disk holds it.
        fn persisted_record(&self) -> Option<PrPublication> {
            let board = self.state.storage.load_project_tasks(self.project_id).unwrap();
            board.into_iter().find(|t| t.id == self.task_id).unwrap().pr_publication
        }

        /// A new instance built from the same directories, as a fresh process
        /// would be: the board is read from disk, and nothing else of the old
        /// instance is shared. The Project and its Repository are configuration,
        /// not board state, so they are copied across as a restart would load them.
        async fn fresh_instance(&self) -> crate::AppState {
            let (fresh, _) = crate::app_core::build_state_with_paths(self.paths.clone()).await.unwrap();
            let projects = self.state.project.projects.read().await.clone();
            *fresh.project.projects.write().await = projects;
            let repositories = self.state.repository.repositories.read().await.clone();
            *fresh.repository.repositories.write().await = repositories;
            fresh
        }

        /// Restart: the in-memory Task is rebuilt from the board file, so what
        /// the next request sees is exactly what was persisted.
        async fn reload_from_disk(&self) {
            let board = self.state.storage.load_project_tasks(self.project_id).unwrap();
            let task = board.into_iter().find(|t| t.id == self.task_id).unwrap();
            self.state.task.tasks.write().await.insert(self.task_id, task);
        }

        /// Write a publication record as a crash would have left it.
        async fn leave_record(&self, record: PrPublication) {
            let mut tasks = self.state.task.tasks.write().await;
            let task = tasks.get_mut(&self.task_id).unwrap();
            task.pr_publication = Some(record);
            let board: Vec<Task> = tasks.values().cloned().collect();
            self.state.storage.save_project_tasks(self.project_id, &board).unwrap();
        }
    }

    fn pending_record(fx: &Fx, commit: &str, remote_before: &str) -> PrPublication {
        let mut record = PrPublication::pending(
            Uuid::new_v4(),
            commit.to_string(),
            BRANCH.to_string(),
            PR.to_string(),
            Some(remote_before.to_string()),
            chrono::Utc::now(),
        );
        record.push_destination = Some(fx.remote.to_string_lossy().into_owned());
        record
    }

    /// Publish `c1` with a record stored for `record_of`, `gh` answering the
    /// read-back with a description that carries no record. Returns the result
    /// and the review-record notices.
    #[cfg(unix)]
    async fn publish_with_record(
        fx: &Fx,
        c1: &str,
        record_of: &str,
    ) -> (Result<PrPublication, String>, Vec<String>) {
        let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
        fx.state.set_event_sink(sink.clone());
        let record = crate::domain::review_record::ReviewRecord {
            commit: record_of.to_string(),
            text: "stored".to_string(),
            attached_at: chrono::Utc::now(),
        };
        fx.state.storage.save_review_record(fx.task_id, &record).unwrap();
        test_seam::fix_observation(true, BRANCH, true);
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        let answer = format!(r#"{{"headRefOid":"{c1}","body":""}}"#);
        crate::test_helpers::write_executable(&gh, &format!("#!/bin/sh\nprintf '%s' '{answer}'\n"));

        let result = crate::commands::pr::test_programs::scope(
            [("gh", gh)],
            publish(&fx.state, fx.task_id, BRANCH, c1, PR),
        )
        .await;

        let told = sink
            .recorded()
            .iter()
            .filter(|(event, _)| event == "pr-review-record-omitted")
            .filter_map(|(_, message)| message.as_str().map(str::to_string))
            .collect();
        (result, told)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publishing_reports_that_the_review_record_is_not_in_the_pull_request() {
        let fx = fixture().await;
        let c1 = fx.commit("one");

        let (result, told) = publish_with_record(&fx, &c1, &c1).await;

        assert_eq!(result.unwrap().state, PublicationState::Published {});
        let [notice] = told.as_slice() else {
            panic!("one notice: {told:?}");
        };
        assert!(notice.contains(PR) && notice.contains("Add it by hand"), "{notice}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publishing_a_newer_commit_does_not_offer_the_earlier_record() {
        let fx = fixture().await;
        let earlier = fx.base.clone();
        let c1 = fx.commit("one");

        let (_, told) = publish_with_record(&fx, &c1, &earlier).await;

        let [notice] = told.as_slice() else {
            panic!("one notice: {told:?}");
        };
        assert!(notice.contains("Do not add it") && notice.contains(&c1), "{notice}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_push_whose_outcome_is_not_recorded_still_reports_the_missing_record() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let dir = fx.config.join("tasks");
        // At the second observation the pending record is durable, so only the
        // write of the outcome fails.
        test_seam::hook_observation_after(
            1,
            Box::new(move || {
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::write(&dir, b"not a directory").expect("place persistence blocker");
            }),
        );

        let (result, told) = publish_with_record(&fx, &c1, &c1).await;

        let error = result.expect_err("the outcome could not be recorded");
        assert!(error.contains("The push succeeded"), "{error}");
        assert_eq!(told.len(), 1, "{told:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_push_whose_remote_read_back_fails_still_reports_the_missing_record() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // The hook runs in the bare repository once the branch has moved.
        // Without its HEAD, the remote can no longer be read.
        crate::test_helpers::write_executable(
            &fx.remote.join("hooks").join("post-receive"),
            "#!/bin/sh\nmv HEAD HEAD.hidden\n",
        );

        let (result, told) = publish_with_record(&fx, &c1, &c1).await;

        result.expect_err("the remote could not be read back");
        assert_eq!(fx.record().await.unwrap().state, PublicationState::Pending {});
        std::fs::rename(fx.remote.join("HEAD.hidden"), fx.remote.join("HEAD")).unwrap();
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()), "the push itself landed");
        let [notice] = told.as_slice() else {
            panic!("one notice: {told:?}");
        };
        assert!(notice.contains(PR) && notice.contains("Add it by hand"), "{notice}");
    }

    #[tokio::test]
    async fn publishes_exactly_the_confirmed_commit_and_does_not_approve_the_task() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
        let task = fx.task().await;
        assert_eq!(task.human_review, HumanReviewRecord::default(), "publication must not record a decision");
        assert_eq!(task.status, TaskStatus::HumanReview);
    }

    #[tokio::test]
    async fn a_commit_the_branch_no_longer_holds_is_refused_without_touching_the_remote() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let _c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert!(matches!(&record.state, PublicationState::Refused { reason } if reason.contains("no longer at the commit")));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "a refusal must not push");
    }

    #[tokio::test]
    async fn a_non_fast_forward_is_refused_and_the_remote_branch_is_left_alone() {
        let fx = fixture().await;
        // Someone else pushes a commit to the branch; the local branch is reset
        // behind it and diverges.
        let x = fx.commit("remote-only");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{x}:refs/heads/{BRANCH}")]);
        git(&fx.checkout, &["reset", "-q", "--hard", &fx.base]);
        let c1 = fx.commit("local");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert!(matches!(&record.state, PublicationState::Refused { reason } if reason.contains("fast-forward")));
        assert_eq!(fx.remote_head().as_deref(), Some(x.as_str()), "the remote commit must survive");
    }

    #[tokio::test]
    async fn a_closed_or_merged_pull_request_is_refused_without_a_push() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(false, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert!(matches!(&record.state, PublicationState::Refused { reason } if reason.contains("closed or merged")));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    #[tokio::test]
    async fn a_pull_request_that_is_not_the_branch_own_is_refused_without_a_push() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, false);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert!(matches!(record.state, PublicationState::Refused { .. }));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    #[tokio::test]
    async fn a_repeated_request_for_a_published_commit_is_answered_by_the_existing_record() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        let first = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        let again = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(again, first, "the same request id means no new publication was started");
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    #[tokio::test]
    async fn a_later_commit_needs_its_own_publication_and_an_older_one_is_refused() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        let c2 = fx.commit("two");

        let first_id = fx.record().await.unwrap().request_id;
        let older = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        // c1 is the record already published to the remote: the same request is
        // answered by that record, and nothing is pushed.
        assert_eq!(older.request_id, first_id, "the existing record answers a repeat of c1");
        assert_eq!(older.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));

        let newer = publish(&fx.state, fx.task_id, BRANCH, &c2, PR).await.unwrap();
        assert_eq!(newer.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c2.as_str()));
    }

    #[tokio::test]
    async fn a_push_that_landed_before_its_record_settled_is_reconciled_without_pushing_again() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // The push landed; the record still says Pending.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(fx.record().await.unwrap().state, PublicationState::Published {});
    }

    #[tokio::test]
    async fn a_pending_record_whose_push_never_landed_is_refused_first_and_can_then_publish() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;
        test_seam::fix_observation(true, BRANCH, true);

        let settled = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert!(matches!(settled.state, PublicationState::Refused { .. }));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));

        let retried = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert_eq!(retried.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    #[tokio::test]
    async fn an_approved_commit_already_on_the_remote_is_recorded_and_the_retry_is_idempotent() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // An earlier attempt pushed it, and only the record was lost.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the approved commit is recorded as published");
        let first = fx.record().await.expect("a record exists");
        assert_eq!(first.state, PublicationState::Published {});
        assert_eq!(first.commit, c1);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("a retry of the same outcome succeeds");
        assert_eq!(
            fx.record().await.expect("the record stays").request_id,
            first.request_id,
            "the retry writes no new record"
        );
    }

    #[tokio::test]
    async fn a_failed_publication_record_is_reported_and_a_retry_records_it() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        fx.block_persistence();

        let error = record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect_err("a persistence failure is returned to the caller");
        assert!(!error.is_empty());
        assert!(fx.record().await.is_none(), "an unwritten record is not published");

        fx.unblock_persistence();
        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the retry records the outcome");
        assert_eq!(fx.record().await.unwrap().state, PublicationState::Published {});
    }

    #[tokio::test]
    async fn a_matching_pending_record_is_settled_in_place_keeping_its_provenance() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = pending_record(&fx, &c1, &fx.base);
        fx.leave_record(recorded.clone()).await;
        // The push landed before the record was settled, so the remote is at c1.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the matching pending record is settled");
        let settled = fx.record().await.expect("a record exists");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id, "the request is the one recorded");
        assert_eq!(settled.remote_before, recorded.remote_before, "the remote head before is kept");
        assert_eq!(settled.requested_at, recorded.requested_at, "the request time is kept");
        assert_eq!(settled.commit, recorded.commit);
        assert_eq!(settled.branch, recorded.branch);
        assert_eq!(settled.pr_url, recorded.pr_url);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("a retry of the settled outcome succeeds");
        assert_eq!(fx.record().await.expect("the record stays"), settled);
    }

    #[tokio::test]
    async fn a_matching_unknown_record_is_settled_in_place_keeping_its_provenance() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = PrPublication {
            state: PublicationState::Unknown { reason: "the push outcome was not read back".into() },
            ..pending_record(&fx, &c1, &fx.base)
        };
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the matching unknown record is settled");
        let settled = fx.record().await.expect("a record exists");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(
            settled.settled_from_unknown.as_deref(),
            Some("the push outcome was not read back"),
            "the earlier unknown outcome survives settlement"
        );
        assert_eq!(settled.request_id, recorded.request_id);
        assert_eq!(settled.remote_before, recorded.remote_before);
        assert_eq!(settled.requested_at, recorded.requested_at);
    }

    /// The explicit Publish settles an unsettled record of the same commit through
    /// its reconcile path, which replaces the record's state. The Unknown reason
    /// it replaces must survive, as it does on the approved path.
    #[tokio::test]
    async fn an_explicit_reconcile_keeps_the_unknown_reason_it_settles() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = PrPublication {
            state: PublicationState::Unknown { reason: "the push outcome was not read back".into() },
            ..pending_record(&fx, &c1, &fx.base)
        };
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        test_seam::fix_observation(true, BRANCH, true);

        let settled = publish(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the explicit publish settles the matching unknown record");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(
            settled.settled_from_unknown.as_deref(),
            Some("the push outcome was not read back"),
            "the Unknown reason survives the explicit reconcile"
        );
        assert_eq!(settled.request_id, recorded.request_id);
        assert_eq!(fx.record().await.expect("a record exists"), settled);
    }

    #[tokio::test]
    async fn a_failed_settlement_keeps_the_pending_request_and_a_retry_settles_it() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = pending_record(&fx, &c1, &fx.base);
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        fx.block_persistence();

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect_err("a persistence failure is returned to the caller");
        assert_eq!(fx.record().await, Some(recorded.clone()), "the unsettled record is unchanged");

        fx.unblock_persistence();
        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the retry settles the record");
        let settled = fx.record().await.expect("a record exists");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id, "the retry keeps the original request");
        assert_eq!(settled.remote_before, recorded.remote_before);
        assert_eq!(settled.requested_at, recorded.requested_at);
    }

    #[tokio::test]
    async fn a_pending_record_for_the_same_pull_request_spelled_differently_settles_without_a_new_request() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let spelled = "https://github.com/barradev/SLASHIT/pull/9/";
        let recorded = PrPublication::pending(
            Uuid::new_v4(),
            c1.clone(),
            BRANCH.to_string(),
            spelled.to_string(),
            Some(fx.base.clone()),
            chrono::Utc::now(),
        );
        let recorded = PrPublication {
            push_destination: Some(fx.remote.to_string_lossy().into_owned()),
            ..recorded
        };
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the same pull request under another spelling settles the record");
        let settled = fx.record().await.expect("a record exists");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id, "no new request is made");
        assert_eq!(settled.pr_url, spelled, "the recorded spelling is kept");
    }

    #[tokio::test]
    async fn a_pending_record_reloaded_from_disk_settles_with_its_full_provenance() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = pending_record(&fx, &c1, &fx.base);
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        // A restart rebuilds the Task from the board file.
        fx.reload_from_disk().await;
        assert_eq!(fx.persisted_record(), Some(recorded.clone()), "the persisted record is the recorded one");

        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the reloaded pending record is settled");
        let settled = fx.persisted_record().expect("the settled record is on disk");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id, "the request survives the reload");
        assert_eq!(settled.remote_before, recorded.remote_before, "the remote head before is kept");
        assert_eq!(settled.requested_at, recorded.requested_at, "the request time is kept");
        assert_eq!(settled.commit, recorded.commit);
        assert_eq!(settled.branch, recorded.branch);
        assert_eq!(settled.pr_url, recorded.pr_url);
    }

    #[tokio::test]
    async fn a_pending_record_settles_in_a_fresh_instance_built_from_the_same_directories() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = pending_record(&fx, &c1, &fx.base);
        fx.leave_record(recorded.clone()).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        let fresh = fx.fresh_instance().await;
        let loaded = fresh.task.tasks.read().await.get(&fx.task_id).and_then(|t| t.pr_publication.clone());
        assert_eq!(loaded, Some(recorded.clone()), "the fresh instance loads the pending record from disk");

        record_approved_publication(&fresh, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the fresh instance settles the pending record");
        let board = fresh.storage.load_project_tasks(fx.project_id).unwrap();
        let settled = board
            .into_iter()
            .find(|t| t.id == fx.task_id)
            .and_then(|t| t.pr_publication)
            .expect("the settled record is on disk");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id, "the request survives the new instance");
        assert_eq!(settled.remote_before, recorded.remote_before);
        assert_eq!(settled.requested_at, recorded.requested_at);
        assert_eq!(settled.commit, recorded.commit);
    }

    #[tokio::test]
    async fn a_pending_record_the_remote_does_not_hold_stays_pending_in_a_fresh_instance() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = pending_record(&fx, &c1, &fx.base);
        fx.leave_record(recorded.clone()).await;

        // Negative control: the remote never received the commit.
        let fresh = fx.fresh_instance().await;
        let error = record_approved_publication(&fresh, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect_err("a pending record the remote does not hold is not settled");
        assert!(error.contains("not confirmed by the remote"), "{error}");
        let board = fresh.storage.load_project_tasks(fx.project_id).unwrap();
        let still = board.into_iter().find(|t| t.id == fx.task_id).and_then(|t| t.pr_publication);
        assert_eq!(still, Some(recorded), "the record on disk is unchanged");
    }

    #[tokio::test]
    async fn an_unknown_record_reloaded_from_disk_settles_only_once_the_remote_confirms_it() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let recorded = PrPublication {
            state: PublicationState::Unknown { reason: "the push outcome was not read back".into() },
            ..pending_record(&fx, &c1, &fx.base)
        };
        fx.leave_record(recorded.clone()).await;
        fx.reload_from_disk().await;

        // Negative control: the remote does not hold the commit, so the unknown
        // outcome is not settled as published, and nothing on disk changes.
        let error = record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect_err("an unconfirmed unknown record is not settled");
        assert!(error.contains("not confirmed by the remote"), "{error}");
        assert_eq!(fx.persisted_record(), Some(recorded.clone()), "the unknown record stays unknown on disk");
        assert_eq!(fx.record().await, Some(recorded.clone()), "and in memory");

        // Once the remote holds the commit, the same record settles, keeping its provenance.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        record_approved_publication(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the confirmed unknown record is settled");
        let settled = fx.persisted_record().expect("the settled record is on disk");
        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(settled.request_id, recorded.request_id);
        assert_eq!(settled.remote_before, recorded.remote_before);
        assert_eq!(settled.requested_at, recorded.requested_at);
    }

    #[tokio::test]
    async fn a_delivered_fix_clears_its_marker_only_for_the_effect_it_proved_and_never_under_a_residue() {
        let fx = fixture().await;
        let (fix_commit, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&fix_commit, effect.clone()).await;
        let record = PrPublication {
            state: PublicationState::Published {},
            ..pending_record(&fx, &fix_commit, &fx.base)
        };
        let delivered = |effect: FixEffect| DeliveredFix {
            index: 0,
            comment_id: Some(7),
            commit: fix_commit.clone(),
            effect,
        };
        // A later Apply recorded another effect for this item: the proof is for
        // a different edit, so the marker stays.
        let other = FixEffect { before_tree: effect.after_tree.clone(), after_tree: effect.before_tree.clone() };
        write_publication_settling(&fx.state, fx.task_id, None, &record, &[delivered(other)])
            .await
            .expect("the settled record is written");
        assert!(fx.plan_item().await.fix_uncommitted, "a different effect does not clear the marker");

        // Residue recorded for the checkout: no marker is cleared, however the
        // remote reads.
        let residue = ReviewFixResidue {
            attempt_id: Uuid::new_v4(),
            branch: BRANCH.to_string(),
            checkout_path: fx.checkout.to_string_lossy().to_string(),
            base_head: fx.base.clone(),
            reason: "an AI Review fix applied, but its edits were not committed".into(),
            commit_authorized: false,
            apply_scope: false,
            awaiting_commit: false,
        };
        fx.state.task.tasks.write().await.get_mut(&fx.task_id).unwrap().review_fix_residue = Some(residue);
        write_publication_settling(&fx.state, fx.task_id, Some(&record), &record, &[delivered(effect.clone())])
            .await
            .expect("the settled record is written");
        assert!(fx.plan_item().await.fix_uncommitted, "a standing residue keeps every marker");

        // The proven effect, with no residue, clears it on disk as well as in memory.
        fx.state.task.tasks.write().await.get_mut(&fx.task_id).unwrap().review_fix_residue = None;
        write_publication_settling(&fx.state, fx.task_id, Some(&record), &record, &[delivered(effect)])
            .await
            .expect("the settled record is written");
        assert!(!fx.plan_item().await.fix_uncommitted, "the proven effect clears the marker");
        assert!(!fx.persisted_plan_item().fix_uncommitted, "and the cleared marker is on disk");
    }

    #[tokio::test]
    async fn an_unsettled_publication_of_another_commit_is_not_overwritten() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;

        let error = record_approved_publication(&fx.state, fx.task_id, BRANCH, &c2, PR)
            .await
            .expect_err("an unsettled record for another commit is not overwritten");
        assert!(error.contains("still unsettled"), "{error}");
        assert_eq!(fx.record().await.unwrap().commit, c1);
    }

    #[tokio::test]
    async fn an_unknown_outcome_blocks_a_new_push_until_the_remote_can_be_read() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        fx.leave_record(PrPublication {
            state: PublicationState::Unknown { reason: "test".into() },
            ..pending_record(&fx, &c1, &fx.base)
        })
        .await;
        test_seam::fix_observation(true, BRANCH, true);
        // Make the remote unreadable for the reconciliation.
        let hidden_remote = fx._tmp.path().join("temporarily-offline.git");
        std::fs::rename(&fx.remote, &hidden_remote).unwrap();

        let blocked = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await;
        assert!(!blocked.unwrap_err().is_empty(), "an unreadable original destination is refused");
        assert_eq!(fx.record().await.unwrap().state, PublicationState::Unknown { reason: "test".into() });

        std::fs::rename(&hidden_remote, &fx.remote).unwrap();
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "nothing was pushed while unknown");
        // The remote is back and still holds the old head: the unknown outcome settles as refused.
        let settled = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert!(matches!(settled.state, PublicationState::Refused { .. }));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));

        let retried = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert_eq!(retried.state, PublicationState::Published {});
    }

    #[tokio::test]
    async fn a_commit_for_another_pull_request_is_refused_before_anything_is_recorded() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, "https://github.com/BarraDev/slashit/pull/10").await.unwrap_err();

        assert!(err.contains("not this task's pull request"));
        assert!(fx.record().await.is_none());
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    #[tokio::test]
    async fn a_record_whose_commit_is_still_on_the_remote_under_later_commits_settles_as_published() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        // Someone else pushes on top of it; the record is still pending.
        let c2 = fx.commit("two");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c2}:refs/heads/{BRANCH}")]);
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;
        test_seam::fix_observation(true, BRANCH, true);

        let settled = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(settled.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c2.as_str()), "reconciling must not push");
    }

    #[tokio::test]
    async fn a_record_whose_remote_moved_without_its_commit_settles_so_the_task_is_not_stuck() {
        let fx = fixture().await;
        // The remote moved to a commit that does not contain c1.
        let x = fx.commit("remote-only");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{x}:refs/heads/{BRANCH}")]);
        git(&fx.checkout, &["reset", "-q", "--hard", &fx.base]);
        let c1 = fx.commit("local");
        fx.leave_record(PrPublication {
            state: PublicationState::Unknown { reason: "test".into() },
            ..pending_record(&fx, &c1, &fx.base)
        })
        .await;
        test_seam::fix_observation(true, BRANCH, true);

        // The first request settles the record as refused, not as an error.
        let settled = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert!(matches!(settled.state, PublicationState::Refused { .. }));

        // A new request now runs the start rules and refuses honestly: the
        // remote holds a commit this branch does not contain. Nothing is forced.
        let retried = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        assert!(matches!(&retried.state, PublicationState::Refused { reason } if reason.contains("fast-forward")));
        assert_eq!(fx.remote_head().as_deref(), Some(x.as_str()));
    }

    #[tokio::test]
    async fn a_request_for_another_commit_is_not_reported_as_published_after_an_earlier_record_settles() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // c1 reached the remote, but its record still says pending.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c2, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()), "reconciling c1 must not push c2");
        let settled = fx.record().await.unwrap();
        assert_eq!(settled.commit, c1, "the stored record is c1's, settled");
        assert_eq!(settled.state, PublicationState::Published {});
    }

    #[tokio::test]
    async fn a_settled_record_for_the_same_commit_on_another_pull_request_is_not_reported_as_published() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // c1 reached the remote for an earlier pull request; its record is still pending.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        let earlier_pr = "https://github.com/BarraDev/slashit/pull/8";
        fx.leave_record(PrPublication { pr_url: earlier_pr.to_string(), ..pending_record(&fx, &c1, &fx.base) }).await;
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        let settled = fx.record().await.unwrap();
        assert_eq!((settled.pr_url.as_str(), settled.state), (earlier_pr, PublicationState::Published {}));
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    // A record answers a request only for the branch, commit and pull request
    // the person confirmed. Another branch's record, pending or published, is
    // settled for its own operation and never answers or authorizes this one.

    #[tokio::test]
    async fn a_published_record_for_another_branch_does_not_answer_a_request_for_this_branch() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let other = "other-branch";
        let earlier = PrPublication { state: PublicationState::Published {}, branch: other.to_string(), ..pending_record(&fx, &c1, &fx.base) };
        fx.leave_record(earlier.clone()).await;
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.branch, BRANCH, "the answer is for the branch that was asked for");
        assert_ne!(record.request_id, earlier.request_id, "the other branch's record is not the answer");
        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()), "this request, which the person confirmed, ran on its own");
        let task = fx.task().await;
        assert_eq!(task.human_review, HumanReviewRecord::default(), "publication must not record a decision");
        assert_eq!(task.status, TaskStatus::HumanReview);
    }

    #[tokio::test]
    async fn a_settled_record_for_the_same_commit_and_pull_request_on_another_branch_is_not_reported_as_published() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // c1 reached another branch of the remote, whose earlier publication is still pending.
        let other = "other-branch";
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{other}")]);
        fx.leave_record(PrPublication { branch: other.to_string(), ..pending_record(&fx, &c1, &fx.base) }).await;
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        let settled = fx.record().await.unwrap();
        assert_eq!((settled.branch.as_str(), settled.state), (other, PublicationState::Published {}));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "reconciling another branch must not push this one");
    }

    #[tokio::test]
    async fn a_refused_settlement_of_another_branch_record_does_not_answer_or_publish_this_request() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        // The earlier publication for another branch never landed: its remote lacks c1.
        let other = "other-branch";
        git(&fx.checkout, &["push", "-q", "origin", &format!("{}:refs/heads/{other}", fx.base)]);
        fx.leave_record(PrPublication { branch: other.to_string(), ..pending_record(&fx, &c1, &fx.base) }).await;
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        let settled = fx.record().await.unwrap();
        assert_eq!(settled.branch, other);
        assert!(matches!(settled.state, PublicationState::Refused { .. }));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "settling the old record pushed nothing");
    }

    #[tokio::test]
    async fn an_unknown_record_for_another_branch_stays_unknown_while_its_remote_cannot_be_read() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let other = "other-branch";
        let earlier = PrPublication {
            state: PublicationState::Unknown { reason: "test".into() },
            branch: other.to_string(),
            ..pending_record(&fx, &c1, &fx.base)
        };
        fx.leave_record(earlier.clone()).await;
        test_seam::fix_observation(true, BRANCH, true);
        let hidden_remote = fx._tmp.path().join("temporarily-offline.git");
        std::fs::rename(&fx.remote, &hidden_remote).unwrap();

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(!err.is_empty(), "an unreadable original destination is refused");
        std::fs::rename(&hidden_remote, &fx.remote).unwrap();
        assert_eq!(fx.record().await, Some(earlier), "an unreadable remote settles nothing");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    #[tokio::test]
    async fn a_failed_pending_write_pushes_nothing() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        fx.block_persistence();

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("Nothing was pushed"), "{err}");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "no push without a durable pending record");
        assert!(fx.record().await.is_none(), "the board is unchanged");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_settled_write_after_a_push_leaves_the_record_pending_and_the_next_request_reconciles() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        fx.block_persistence_after_next_push();

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("still says pending"), "{err}");
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()), "the push itself landed");
        assert_eq!(fx.record().await.unwrap().state, PublicationState::Pending {});

        fx.remove_post_receive_hook();
        fx.unblock_persistence();
        // The next request for c2 must reconcile c1 against the remote first and must not push c2.
        let c2 = fx.commit("two");
        let next = publish(&fx.state, fx.task_id, BRANCH, &c2, PR).await.unwrap_err();

        assert!(next.contains("was not published"), "{next}");
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
        let settled = fx.record().await.unwrap();
        assert_eq!((settled.commit.as_str(), settled.state), (c1.as_str(), PublicationState::Published {}));
    }

    #[tokio::test]
    async fn concurrent_requests_for_different_commits_leave_a_settled_record_that_matches_the_remote() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);

        // This fixture has no executor, so there is no PR owner registration and
        // the two requests are not serialized here. What keeps them apart is the
        // compare-and-set on the stored record. The executor-backed test below
        // covers the registration. c1 is no longer the tip, so only c2 may reach
        // the remote, in whichever order the two requests run. Their results are
        // not asserted individually.
        let (_first, _second) = tokio::join!(
            publish(&fx.state, fx.task_id, BRANCH, &c1, PR),
            publish(&fx.state, fx.task_id, BRANCH, &c2, PR),
        );

        let remote = fx.remote_head();
        assert!(
            remote.as_deref() == Some(fx.base.as_str()) || remote.as_deref() == Some(c2.as_str()),
            "only the current tip may reach the remote, got {remote:?}"
        );
        let stored = fx.record().await.expect("a request leaves a record");
        assert!(!stored.needs_reconciliation(), "no request may leave a pending or unknown record");
        if remote.as_deref() == Some(c2.as_str()) {
            // c2 reached the remote, so the stored record must say so.
            assert_eq!(stored.commit, c2, "a pushed commit must be the stored record's commit");
            assert_eq!(stored.state, PublicationState::Published {}, "a pushed commit must be recorded as published");
        }
    }

    #[tokio::test]
    async fn a_stale_expected_record_does_not_overwrite_the_stored_publication() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let stored = PrPublication { state: PublicationState::Unknown { reason: "x".into() }, ..pending_record(&fx, &c1, &fx.base) };
        fx.leave_record(stored.clone()).await;
        let newer = pending_record(&fx, &c1, &fx.base);

        // The caller believes there is no record; the stored one must survive.
        let result = super::write_publication(&fx.state, fx.task_id, None, &newer).await;

        assert!(matches!(result, Err(crate::lifecycle::RecordWriteError::NotPublished(_))));
        assert_eq!(fx.record().await, Some(stored));
    }

    #[tokio::test]
    async fn a_task_with_a_queued_or_running_run_is_refused_before_anything_is_reserved_or_pushed() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        for status in [TaskStatus::Queue, TaskStatus::InProgress, TaskStatus::AiReview] {
            fx.state.task.tasks.write().await.get_mut(&fx.task_id).unwrap().status = status.clone();
            let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();
            assert!(err.contains("queued, being worked on, or in AI review"), "{status:?}: {err}");
        }
        assert!(fx.record().await.is_none(), "a refused request records nothing");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    /// The executor's PR owner registration is held for the whole publication.
    /// While the first request holds it, a second request for the same task is
    /// refused before anything is recorded or pushed, and it proceeds once the
    /// first has ended. The held reservation stands in for an in-flight request.
    #[tokio::test]
    async fn a_second_request_is_refused_while_a_publication_holds_the_task() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let executor = crate::test_helpers::attach_test_executor(&fx.state);
        test_seam::fix_observation(true, BRANCH, true);
        // The contract for the reservation: the caller holds the task's lifecycle lease.
        let lifecycle = fx.state.task_lifecycle_locks.acquire(fx.task_id).await.expect("the lifecycle lease");
        let in_flight = executor
            .begin_pr_side_effect_under_lease(fx.task_id)
            .await
            .expect("the first request starts");
        drop(lifecycle);

        let refused = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();
        assert!(refused.contains("already in progress"), "{refused}");
        assert!(fx.record().await.is_none(), "a refused request records nothing");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));

        drop(in_flight);
        let published = publish(&fx.state, fx.task_id, BRANCH, &c1, PR)
            .await
            .expect("the request proceeds once the first has ended");
        assert_eq!(published.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    /// A lifecycle move that ends the request's owner while the request re-reads
    /// GitHub, after its pending record is durable, must stop the push. The
    /// request records a refusal, nothing reaches the remote, and the move
    /// completes.
    #[tokio::test]
    async fn a_move_that_ends_the_owner_during_the_pull_request_reread_stops_the_push() {
        use crate::lifecycle::ExecutionOwnership;

        let fx = fixture().await;
        let c1 = fx.commit("one");
        let executor = crate::test_helpers::attach_test_executor(&fx.state);
        test_seam::fix_observation(true, BRANCH, true);
        let task_id = fx.task_id;
        let mover = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = mover.clone();
        let for_move = executor.clone();
        // The second observation is the re-read, after the pending record is durable.
        test_seam::hook_observation_after(
            1,
            Box::new(move || {
                let handle = tokio::spawn(async move {
                    ExecutionOwnership::end_ownership_under_lease(for_move.as_ref(), task_id).await
                });
                *slot.lock().unwrap() = Some(handle);
            }),
        );

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.expect("the refusal is recorded");

        assert!(matches!(record.state, PublicationState::Refused { .. }), "{:?}", record.state);
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "nothing was pushed");
        assert_eq!(fx.record().await, Some(record), "the stored record is the refusal");
        let moved = mover.lock().unwrap().take().expect("the move ran during the re-read");
        moved.await.expect("the move finishes").expect("the move ends the owner");
    }

    /// A settled write that replaced the board but was not confirmed on disk is
    /// reported as such, and memory and the file both hold the settled record.
    /// The request is not left pending, so the next request is not held up.
    #[tokio::test]
    async fn a_settled_write_published_but_not_durable_is_adopted_and_reported() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        // The pending write syncs the board's directory once and passes. The
        // settled write's sync fails after its replacement.
        let fault = slashit_durable_fs::fault::fail_after(
            slashit_durable_fs::Stage::SyncDirectory,
            std::io::ErrorKind::Other,
            1,
        );

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();
        drop(fault);

        assert!(err.contains("The push succeeded, and its outcome is recorded"), "{err}");
        assert!(err.contains("could not be confirmed on disk"), "{err}");
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()), "the push landed");
        let adopted = fx.record().await.expect("the settled record is in memory");
        assert_eq!(adopted.commit, c1);
        assert_eq!(adopted.state, PublicationState::Published {});
        let on_disk = fx.state.storage.load_project_tasks(fx.project_id).unwrap();
        let persisted = on_disk.iter().find(|t| t.id == fx.task_id).and_then(|t| t.pr_publication.clone());
        assert_eq!(persisted, Some(adopted), "the file holds the record memory adopted");

        let c2 = fx.commit("two");
        let next = publish(&fx.state, fx.task_id, BRANCH, &c2, PR).await.expect("the next request publishes");
        assert_eq!(next.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c2.as_str()));
    }

    /// The person confirmed a branch. When the Task has since moved to another
    /// branch, the request is refused before anything is recorded or pushed.
    #[tokio::test]
    async fn a_confirmation_for_a_branch_the_task_no_longer_has_is_refused_before_anything_is_pushed() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        fx.state.task.tasks.write().await.get_mut(&fx.task_id).unwrap().branch_name = Some("renamed-branch".into());

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("no longer the branch you confirmed"), "{err}");
        assert!(fx.record().await.is_none(), "a refused request records nothing");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    // ----- The review plan after a publication -----------------------------
    //
    // Publish to PR pushes the commit a review fix was committed in. The plan
    // marks that fix "not delivered" until something has seen it on the remote,
    // and Sync replies stays unavailable meanwhile. A verified publication is
    // such an observation, so it settles the plan; nothing else about the plan
    // changes, and no reply is posted.

    #[tokio::test]
    async fn a_verified_publication_of_the_fix_commit_settles_the_plan_without_a_reply() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect.clone()).await;
        test_seam::fix_observation(true, BRANCH, true);
        let before = fx.plan_item().await;
        assert!(before.fix_uncommitted, "precondition: the fix is not yet seen on the remote");

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
        let item = fx.plan_item().await;
        assert!(!item.fix_uncommitted, "the remote holds the fix commit and its effect");
        assert_eq!(item, PrReviewItem { fix_uncommitted: false, ..before }, "nothing else on the item changes");
        assert!(!item.reply_posted && item.reply_comment_id.is_none(), "publishing posts no reply");
        assert_eq!(fx.persisted_plan_item(), item, "the file holds what memory holds, so a restart agrees");
        // The one thing Sync's availability asks of the plan.
        assert!(item.fix_done && item.fix_commit.is_some() && !item.fix_uncommitted);
        assert_eq!(item.fix_effect, Some(effect));
    }

    #[tokio::test]
    async fn a_publication_of_a_later_commit_settles_a_fix_it_contains() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        let c2 = fx.commit("unrelated");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c2, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert!(!fx.plan_item().await.fix_uncommitted, "c1 is an ancestor of the published c2");
    }

    #[tokio::test]
    async fn a_refused_publication_never_settles_the_plan() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        test_seam::fix_observation(false, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert!(matches!(record.state, PublicationState::Refused { .. }));
        assert!(fx.plan_item().await.fix_uncommitted, "an attempt is not delivery");
        assert!(fx.persisted_plan_item().fix_uncommitted);
    }

    #[tokio::test]
    async fn a_published_commit_that_reverted_the_fix_does_not_settle_it() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        // The branch tip removes the fix again.
        git(&fx.checkout, &["rm", "-q", "fixed.txt"]);
        git(&fx.checkout, &["commit", "-q", "-m", "revert the fix"]);
        let tip = git(&fx.checkout, &["rev-parse", "HEAD"]);
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &tip, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        let item = fx.plan_item().await;
        assert!(item.fix_uncommitted, "the remote holds the commit but not the change");
        assert_eq!(item.fix_commit.as_deref(), Some(c1.as_str()), "publishing never discards the fix's evidence");
        assert!(item.fix_effect.is_some());
    }

    #[tokio::test]
    async fn a_fix_that_was_never_committed_stays_undelivered_after_a_publication() {
        let fx = fixture().await;
        let (_c1, effect) = fx.fix_committed("fixed.txt").await;
        let tip = fx.commit("other");
        fx.seed_plan_with_unpublished_fix("0000000000000000000000000000000000000001", effect).await;
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &tip, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert!(fx.plan_item().await.fix_uncommitted, "a commit the remote does not hold proves nothing");
    }

    #[tokio::test]
    async fn repeating_a_published_request_changes_nothing_and_posts_no_second_reply() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        test_seam::fix_observation(true, BRANCH, true);
        let first = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();
        let settled = fx.task().await;

        let again = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(again, first);
        let after = fx.task().await;
        assert_eq!(after.pr_review_plan, settled.pr_review_plan);
        assert_eq!(after.updated_at, settled.updated_at, "a replay writes nothing");
        assert!(!after.pr_review_plan.unwrap().items[0].reply_posted);
    }

    #[tokio::test]
    async fn a_push_that_landed_before_its_record_settled_also_settles_the_plan() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        fx.leave_record(pending_record(&fx, &c1, &fx.base)).await;
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert!(!fx.plan_item().await.fix_uncommitted, "the reconciled record is the same observation");
    }

    // An earlier record for another branch or pull request is settled against
    // the remote, but what its remote branch holds says nothing about this
    // Task's plan. The record is written as before; the plan is left alone.

    #[tokio::test]
    async fn a_reconciled_record_for_another_branch_does_not_settle_the_plan() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        // c1 is on a different branch of the remote, whose earlier publication is still pending.
        let other = "other-branch";
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{other}")]);
        fx.leave_record(PrPublication { branch: other.to_string(), ..pending_record(&fx, &c1, &fx.base) }).await;
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        let settled = fx.record().await.unwrap();
        assert_eq!((settled.branch.as_str(), settled.state), (other, PublicationState::Published {}));
        assert!(fx.plan_item().await.fix_uncommitted, "another branch's remote does not speak for this plan");
        assert!(fx.persisted_plan_item().fix_uncommitted);
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "this task's branch was not pushed");
    }

    #[tokio::test]
    async fn a_reconciled_record_for_another_pull_request_does_not_settle_the_plan() {
        let fx = fixture().await;
        let (c1, effect) = fx.fix_committed("fixed.txt").await;
        fx.seed_plan_with_unpublished_fix(&c1, effect).await;
        // c1 reached this task's branch for an earlier pull request; its record is still pending.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        let earlier_pr = "https://github.com/BarraDev/slashit/pull/8";
        fx.leave_record(PrPublication { pr_url: earlier_pr.to_string(), ..pending_record(&fx, &c1, &fx.base) }).await;
        test_seam::fix_observation(true, BRANCH, true);

        let err = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(err.contains("was not published"), "{err}");
        let settled = fx.record().await.unwrap();
        assert_eq!((settled.pr_url.as_str(), settled.state), (earlier_pr, PublicationState::Published {}));
        assert!(fx.plan_item().await.fix_uncommitted, "a record for another pull request settles nothing");
        assert!(fx.persisted_plan_item().fix_uncommitted);
    }

    #[tokio::test]
    async fn a_task_without_a_review_plan_publishes_as_before() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert!(record.push_destination.is_some());
        assert!(fx.task().await.pr_review_plan.is_none());
    }

    #[tokio::test]
    async fn publication_reads_and_pushes_to_the_configured_push_destination() {
        let fx = fixture().await;
        let push_remote = fx._tmp.path().join("push-only.git");
        git(fx._tmp.path(), &["init", "-q", "--bare", push_remote.to_str().unwrap()]);
        git(
            &fx.checkout,
            &[
                "push",
                "-q",
                push_remote.to_str().unwrap(),
                "refs/heads/main:refs/heads/main",
                &format!("refs/heads/{BRANCH}:refs/heads/{BRANCH}"),
            ],
        );
        git(
            &fx.checkout,
            &["remote", "set-url", "--push", "origin", push_remote.to_str().unwrap()],
        );
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(record.push_destination.as_deref(), Some(push_remote.to_str().unwrap()));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()), "fetch mirror is unchanged");
        assert_eq!(
            git(&push_remote, &["rev-parse", &format!("refs/heads/{BRANCH}")]),
            c1,
            "the configured push destination received the approved commit"
        );
    }

    #[tokio::test]
    async fn changed_destination_does_not_settle_an_unresolved_publication() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let (_, original_destination) = super::origin_push_destination(
            fx.checkout.to_str().unwrap(),
        )
        .await
        .unwrap();
        let mut pending = pending_record(&fx, &c1, &fx.base);
        pending.push_destination = Some(original_destination);
        fx.leave_record(pending.clone()).await;
        let replacement = fx._tmp.path().join("replacement.git");
        git(fx._tmp.path(), &["init", "-q", "--bare", replacement.to_str().unwrap()]);
        git(
            &fx.checkout,
            &["remote", "set-url", "--push", "origin", replacement.to_str().unwrap()],
        );

        let error = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(error.contains("missing or changed push-destination evidence"), "{error}");
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
        assert_eq!(fx.record().await, Some(pending));
        assert!(git(&replacement, &["for-each-ref", "--format=%(refname)"]).is_empty());
    }

    #[tokio::test]
    async fn unresolved_legacy_publication_without_destination_stays_unresolved() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let mut pending = pending_record(&fx, &c1, &fx.base);
        pending.push_destination = None;
        assert!(pending.push_destination.is_none());
        fx.leave_record(pending.clone()).await;

        let error = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap_err();

        assert!(error.contains("missing or changed push-destination evidence"), "{error}");
        assert_eq!(fx.record().await, Some(pending));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
    }

    #[tokio::test]
    async fn ambiguous_multiple_push_destinations_are_refused() {
        let fx = fixture().await;
        let extra = fx._tmp.path().join("extra.git");
        git(fx._tmp.path(), &["init", "-q", "--bare", extra.to_str().unwrap()]);
        git(
            &fx.checkout,
            &["remote", "set-url", "--add", "--push", "origin", fx.remote.to_str().unwrap()],
        );
        git(&fx.checkout, &["remote", "set-url", "--add", "--push", "origin", extra.to_str().unwrap()]);

        let error = super::origin_push_destination(fx.checkout.to_str().unwrap())
            .await
            .unwrap_err();

        assert!(error.contains("exactly one configured push destination"), "{error}");
    }

    #[tokio::test]
    async fn unresolved_publication_is_reconciled_at_its_original_destination() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);
        let (_, destination) = super::origin_push_destination(fx.checkout.to_str().unwrap()).await.unwrap();
        let mut pending = pending_record(&fx, &c1, &fx.base);
        pending.push_destination = Some(destination);
        fx.leave_record(pending).await;

        let record = publish(&fx.state, fx.task_id, BRANCH, &c1, PR).await.unwrap();

        assert_eq!(record.state, PublicationState::Published {});
        assert_eq!(record.push_destination, super::origin_push_destination(fx.checkout.to_str().unwrap()).await.ok().map(|(_, id)| id));
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    #[tokio::test]
    async fn inspection_labels_the_candidate_and_its_three_comparisons_without_pushing() {
        let fx = fixture().await;
        let approved = fx.commit("approved");
        let parent = fx.commit("middle");
        let candidate = fx.commit("candidate");
        {
            let mut tasks = fx.state.task.tasks.write().await;
            let review = &mut tasks.get_mut(&fx.task_id).unwrap().human_review;
            review.approve(Some(approved.clone()), chrono::Utc::now());
            review.record_arrival();
        }

        let seen = inspect(&fx.state, fx.task_id).await.unwrap();

        assert_eq!((seen.commit.as_str(), seen.branch.as_str(), seen.pr_url.as_str()), (candidate.as_str(), BRANCH, PR));
        assert_eq!(seen.own_changes.from, parent);
        assert!(seen.own_changes.patch.contains("b/candidate"));
        assert!(!seen.own_changes.patch.contains("b/middle"));
        assert!(!seen.is_merge);
        let since_approval = seen.since_approval.expect("an earlier approval is compared");
        assert_eq!(since_approval.from, approved);
        assert!(since_approval.patch.contains("b/middle") && since_approval.patch.contains("b/candidate"));
        assert!(!since_approval.patch.contains("b/approved"));
        assert!(!seen.approval_is_current, "an approval from an earlier review round is not current");
        let since_remote = seen.since_remote.expect("the remote head is compared");
        assert_eq!(since_remote.from, fx.base);
        assert_eq!(since_remote.from_is_ancestor, Some(true));
        assert!(since_remote.patch.contains("b/approved") && since_remote.patch.contains("b/candidate"));
        assert_eq!(fx.remote_head().as_deref(), Some(fx.base.as_str()));
        assert!(fx.record().await.is_none());
    }

    #[tokio::test]
    async fn inspection_reports_an_unreadable_remote_and_a_missing_approved_commit_as_unavailable() {
        let fx = fixture().await;
        fx.commit("one");
        fx.state
            .task
            .tasks
            .write()
            .await
            .get_mut(&fx.task_id)
            .unwrap()
            .human_review
            .approve(Some("f".repeat(40)), chrono::Utc::now());
        git(&fx.checkout, &["remote", "set-url", "origin", "/nonexistent/remote.git"]);

        let seen = inspect(&fx.state, fx.task_id).await.unwrap();

        let since_approval = seen.since_approval.expect("the approval is still named");
        assert!(since_approval.unavailable.is_some());
        assert!(seen.approval_is_current);
        assert!(seen.since_remote.is_none());
        assert!(seen.remote_unavailable.is_some());
    }

    #[tokio::test]
    async fn a_remote_head_that_moved_after_inspection_is_refused_without_a_push() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);
        // The person inspected `base`; the remote has since advanced to `c1`,
        // from which `c2` would still be a fast-forward.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/{BRANCH}")]);

        let record = super::publish(&fx.state, fx.task_id, BRANCH, &c2, PR, &fx.base).await.unwrap();

        assert!(matches!(&record.state, PublicationState::Refused { reason } if reason.contains("moved after you inspected")));
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }

    /// Advance the remote to `c1` after the request's last observation of it,
    /// where only the push itself can notice, and check the refusal.
    async fn assert_refused_as_stale(fx: &Fx, commit: &str, remote_expected: Option<&str>) {
        let record = super::publish(&fx.state, fx.task_id, BRANCH, commit, PR, &fx.base).await.unwrap();

        let PublicationState::Refused { reason } = &record.state else {
            panic!("expected a refusal, got {:?}", record.state);
        };
        assert!(reason.contains("no longer at the revision you reviewed"), "{reason}");
        assert!(reason.contains(&fx.base), "the reviewed revision is named: {reason}");
        assert_eq!((record.commit.as_str(), record.remote_before.as_deref()), (commit, Some(fx.base.as_str())));
        assert_eq!(fx.remote_head().as_deref(), remote_expected, "the remote branch must not be modified");
        assert_eq!(fx.record().await, Some(record));
    }

    /// `c2` would still be a fast-forward of the new head `c1`, so only the
    /// compare-and-swap refuses it.
    #[tokio::test]
    async fn a_remote_head_that_advances_after_the_last_observation_is_not_pushed_over() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);
        let (checkout, moved) = (fx.checkout.clone(), format!("{c1}:refs/heads/{BRANCH}"));
        crate::commands::pr::before_gate_hook::arm(&fx.checkout.to_string_lossy(), move || {
            git(&checkout, &["push", "-q", "origin", &moved]);
        });

        assert_refused_as_stale(&fx, &c2, Some(&c1)).await;
    }

    /// The move lands after git has compared the advertised head with the lease:
    /// the `pre-push` hook runs between that and the update, so the remote's own
    /// compare-and-swap has to refuse.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_remote_head_that_advances_during_the_push_is_refused_by_the_remote() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);
        // The remote holds the object, on another branch, for the hook to use.
        git(&fx.checkout, &["push", "-q", "origin", &format!("{c1}:refs/heads/other")]);
        let hooks = fx.checkout.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        git(&fx.checkout, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
        crate::test_helpers::write_executable(
            &hooks.join("pre-push"),
            &format!(
                "#!/bin/sh\ngit --git-dir='{}' update-ref refs/heads/{BRANCH} {c1}\n",
                fx.remote.display()
            ),
        );

        assert_refused_as_stale(&fx, &c2, Some(&c1)).await;
    }

    #[tokio::test]
    async fn a_remote_branch_deleted_after_the_last_observation_is_not_recreated() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        test_seam::fix_observation(true, BRANCH, true);
        let remote = fx.remote.clone();
        crate::commands::pr::before_gate_hook::arm(&fx.checkout.to_string_lossy(), move || {
            git(&remote, &["update-ref", "-d", &format!("refs/heads/{BRANCH}")]);
        });

        assert_refused_as_stale(&fx, &c1, None).await;
    }

    /// A lease alone would let a diverged commit replace the reviewed head. A
    /// replace ref that makes it look like a descendant must not change that.
    #[tokio::test]
    async fn a_replace_ref_cannot_turn_the_leased_push_into_a_rewrite() {
        let fx = fixture().await;
        let x = fx.commit("remote-only");
        git(&fx.checkout, &["push", "-q", "origin", &format!("{x}:refs/heads/{BRANCH}")]);
        git(&fx.checkout, &["reset", "-q", "--hard", &fx.base]);
        let c1 = fx.commit("local");
        git(&fx.checkout, &["replace", "--graft", &c1, &x]);
        test_seam::fix_observation(true, BRANCH, true);

        let record = super::publish(&fx.state, fx.task_id, BRANCH, &c1, PR, &x).await.unwrap();

        assert!(
            matches!(&record.state, PublicationState::Refused { reason } if reason.contains("fast-forward")),
            "{:?}",
            record.state
        );
        assert_eq!(fx.remote_head().as_deref(), Some(x.as_str()), "the remote commit must survive");
    }

    #[tokio::test]
    async fn a_remote_head_that_moves_while_the_request_prepares_stops_the_push() {
        let fx = fixture().await;
        let c1 = fx.commit("one");
        let c2 = fx.commit("two");
        test_seam::fix_observation(true, BRANCH, true);
        let (checkout, moved) = (fx.checkout.clone(), format!("{c1}:refs/heads/{BRANCH}"));
        test_seam::hook_observation_after(
            1,
            Box::new(move || {
                git(&checkout, &["push", "-q", "origin", &moved]);
            }),
        );

        let record = super::publish(&fx.state, fx.task_id, BRANCH, &c2, PR, &fx.base).await.unwrap();

        assert!(matches!(&record.state, PublicationState::Refused { reason } if reason.contains("moved after you inspected")));
        assert_eq!(fx.remote_head().as_deref(), Some(c1.as_str()));
    }
}
