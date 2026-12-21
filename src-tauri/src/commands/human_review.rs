// SPDX-License-Identifier: MPL-2.0
//! Human Review decisions: approving a task's changes, requesting changes to
//! them, and delivering approved changes as a pull request.
//!
//! Approval and delivery are separate on purpose. Approving records what a
//! person decided, durably, before anything talks to a forge; opening the pull
//! request is a second step whose failure is recorded next to the approval
//! and never undoes it. See [`crate::domain::task::HumanReviewRecord`].

use crate::commands::gui_admission::GuiMutation;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use uuid::Uuid;

use crate::commands::pr::{
    create_pr_for_approved_task, create_pr_for_authorized_commit, pr_availability,
    AuthorizedDelivery, PrAvailability,
};
use crate::commands::task::renumber_column;
use crate::domain::task::HumanReviewDecision;
use crate::domain::{Task, TaskStatus};
use crate::lifecycle::{CommitTaskError, RecordWriteError};

/// The longest feedback a change request may carry, in characters. It goes
/// into the next run's prompt whole.
pub const MAX_FEEDBACK_CHARS: usize = 20_000;

/// The tasks whose pull request is being opened right now.
///
/// Process memory only, and deliberately so: an attempt that is running is a
/// fact about this process, and it ends with it. While a task is in here it
/// is waiting on SlashIt, not on a person, even though its record may still
/// carry the failure of an earlier attempt (see
/// [`crate::domain::Task::needs_you`]).
#[derive(Clone, Default)]
pub struct DeliveriesInFlight(Arc<Mutex<HashMap<Uuid, u32>>>);

impl DeliveriesInFlight {
    pub fn contains(&self, task_id: Uuid) -> bool {
        self.lock().contains_key(&task_id)
    }

    /// Mark `task_id` as being delivered until the returned guard is dropped.
    /// Counted, so two overlapping attempts do not end each other's mark.
    pub(crate) fn start(&self, task_id: Uuid) -> DeliveryMark {
        *self.lock().entry(task_id).or_default() += 1;
        DeliveryMark { deliveries: self.clone(), task_id }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, u32>> {
        // The map is always left consistent, so a panic elsewhere while it
        // was held is no reason to stop answering.
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub(crate) struct DeliveryMark {
    deliveries: DeliveriesInFlight,
    task_id: Uuid,
}

impl Drop for DeliveryMark {
    fn drop(&mut self) {
        let mut running = self.deliveries.lock();
        if let Some(count) = running.get_mut(&self.task_id) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.task_id);
            }
        }
    }
}

/// What approving (or retrying delivery of) a task did.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalOutcome {
    /// The task as recorded once everything below had finished.
    pub task: Task,
    /// What happened to the pull request, when one was asked for.
    pub pr: Option<PrDelivery>,
}

/// The pull request side of an approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrDelivery {
    Created { url: String },
    /// The attempt failed. The approval stands, and the reason is also
    /// recorded on the task for as long as no pull request exists.
    Failed { reason: String },
    /// SlashIt cannot open a pull request for this project, so none was
    /// attempted: nothing was pushed.
    Unavailable { reason: String },
}

/// Approve the changes of a task in Human Review, and optionally open a pull
/// request for them.
///
/// `tip` is the branch commit the person was shown when they decided. The
/// approval records that commit, and only that commit: if the branch has moved
/// since, nothing is recorded and the person is asked to review it again.
///
/// `Err` means the approval was not recorded. Once it is recorded, a pull
/// request that cannot be opened is reported in [`ApprovalOutcome::pr`], not
/// as an error, because the approval happened.
#[tauri::command]
pub async fn approve_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    create_pr: bool,
    tip: Option<String>,
) -> Result<ApprovalOutcome, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    approve(&state, task_id, create_pr, tip.as_deref()).await
}

/// Open the pull request for a task whose changes are already approved,
/// without approving them again.
#[tauri::command]
pub async fn create_approved_task_pr(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<ApprovalOutcome, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    retry_delivery(&state, task_id).await
}

/// Finish approved changes without a pull request: for a project SlashIt
/// cannot open one for, or, with `without_pull_request`, for one it can when
/// a person chooses to keep the work local.
///
/// Nothing is merged, pushed or opened: the Task Checkout is removed and the
/// task becomes Done, and its branch keeps the work. Publishing is a later,
/// separate decision.
#[tauri::command]
pub async fn complete_task_locally(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    without_pull_request: Option<bool>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    complete_locally(&state, task_id, without_pull_request.unwrap_or(false)).await
}

/// Record a change request for a task in Human Review and queue it to run
/// again with that feedback.
///
/// One durable write does both, so there is no outcome in which the feedback
/// is saved and the task silently stays put, or the task runs again without
/// the feedback. `Err` means neither happened.
#[tauri::command]
pub async fn request_task_changes(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    feedback: String,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    request_changes(&state, task_id, &feedback).await
}

/// Whether a task's approval still covers its branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalCoverage {
    /// The task is not approved, or has no branch to bind it to.
    NotApplicable,
    /// The branch is at the approved commit.
    Current,
    /// The branch moved on from the approved commit (it is still on the
    /// branch) or replaced it (`rewritten`).
    Moved,
    /// The approval did not record the commit.
    Unrecorded,
    /// The branch cannot be found.
    BranchMissing,
}

/// The head of the Task's published pull request, as the status poll last
/// read it. It is read from memory: asking GitHub is the poll's job, never a
/// question the panel's cadence asks. The approval is not renewed by it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PublishedHead {
    /// The head commit GitHub reported at `observed_at`. `None` when the latest
    /// attempt gave none, so an older head is never offered as current.
    pub head: Option<String>,
    /// When `head` was read from GitHub.
    pub observed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the head is not known: the latest attempt failed, or none has
    /// succeeded yet.
    pub unverified: Option<String>,
}

/// How old GitHub's answer about the head may be before it is no longer
/// trusted as the head now. A poll that has not answered for two intervals may
/// have missed a push, so the head is then unverified rather than current.
const PUBLISHED_HEAD_FRESH_SECONDS: i64 = 2 * crate::pr_status::POLL_INTERVAL.as_secs() as i64;

/// The published head as the cache holds it at `now`. Only the latest attempt
/// counts: a failed attempt makes the head unknown even when an earlier one
/// read it, and so does an answer older than [`PUBLISHED_HEAD_FRESH_SECONDS`].
pub(crate) fn published_head(entry: Option<&crate::pr_status::PrStatusEntry>, now: chrono::DateTime<chrono::Utc>) -> PublishedHead {
    let unknown = |why: String| PublishedHead { head: None, observed_at: None, unverified: Some(why) };
    let Some(entry) = entry else {
        return unknown("GitHub has not answered about this pull request yet.".to_string());
    };
    if let Some(error) = &entry.error {
        return unknown(format!("GitHub could not be asked: {error}."));
    }
    match entry.status.as_ref().and_then(|s| s.head_oid.clone()) {
        Some(head) => match entry.fetched_at {
            Some(at) if (now - at).num_seconds() <= PUBLISHED_HEAD_FRESH_SECONDS => {
                PublishedHead { head: Some(head), observed_at: Some(at), unverified: None }
            }
            Some(_) => unknown(format!(
                "GitHub's last answer about the pull request's head is more than {} minutes old.",
                PUBLISHED_HEAD_FRESH_SECONDS / 60
            )),
            None => unknown("GitHub's answer about the pull request's head has no read time.".to_string()),
        },
        None => unknown("GitHub's answer did not name the pull request's head commit.".to_string()),
    }
}

/// The pull request the Task publishes to, as the status cache keys it. `None`
/// when the Task has no pull request. The address is the Task's own `pr_url`,
/// or its first GitHub reference when no `pr_url` is recorded. A recorded
/// address whose reference is missing is read from the URL itself, so a Task
/// linked by `pr_url` alone is still checked. An address that cannot be read
/// is an error, which the panel reports as unverified.
pub(crate) fn published_key(task: &Task) -> Option<Result<crate::pr_status::PrKey, String>> {
    let address = task.authoritative_pr_url()?;
    // The same canonical identity a reference and the status cache use, so a
    // spelling that differs in case or by a trailing slash is the same pull
    // request.
    Some(
        crate::pr_status::PrKey::from_pr_url(address)
            .ok_or_else(|| "the pull request's address cannot be read as a GitHub pull request".to_string()),
    )
}

#[cfg(test)]
mod published_head_tests {
    use super::*;
    use crate::pr_status::{parse_pr_status, PrFetchError, PrFetchErrorKind, PrStatus, PrStatusEntry};
    use serde_json::json;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn entry(status: Option<PrStatus>, error: Option<PrFetchError>) -> PrStatusEntry {
        PrStatusEntry {
            repo: "o/r".into(),
            number: 9,
            status,
            fetched_at: Some(chrono::Utc::now()),
            attempted_at: chrono::Utc::now(),
            error,
            generation: 0,
        }
    }

    fn read_head(head: &str) -> PrStatus {
        parse_pr_status(&json!({ "state": "OPEN", "headRefOid": head }))
    }

    #[test]
    fn a_head_the_latest_attempt_read_is_the_published_head() {
        let read = published_head(Some(&entry(Some(read_head(HEAD)), None)), chrono::Utc::now());
        assert_eq!(read.head.as_deref(), Some(HEAD));
        assert!(read.observed_at.is_some());
        assert_eq!(read.unverified, None);
    }

    #[test]
    fn no_answer_or_an_abbreviated_head_is_unverified_never_a_head() {
        let none = published_head(None, chrono::Utc::now());
        assert_eq!(none.head, None);
        assert!(none.unverified.is_some_and(|w| w.contains("not answered")));

        let abbreviated = published_head(Some(&entry(Some(read_head("0123456")), None)), chrono::Utc::now());
        assert_eq!(abbreviated.head, None, "an abbreviated head cannot be checked against a commit");
        assert!(abbreviated.unverified.is_some());
    }

    #[test]
    fn a_failed_latest_attempt_hides_the_head_an_earlier_one_read() {
        let error = PrFetchError { kind: PrFetchErrorKind::Timeout, message: "took too long".into() };
        let failed = published_head(Some(&entry(Some(read_head(HEAD)), Some(error))), chrono::Utc::now());
        assert_eq!(failed.head, None, "an earlier head says nothing about the pull request now");
        assert!(failed.unverified.is_some_and(|w| w.contains("took too long")));
    }

    /// A head read long ago may have been overtaken by a push nobody has seen,
    /// so it is unverified once the poll has been silent for two intervals.
    #[test]
    fn a_head_older_than_two_poll_intervals_is_unverified_not_current() {
        let now = chrono::Utc::now();
        let mut old = entry(Some(read_head(HEAD)), None);
        old.fetched_at = Some(now - chrono::Duration::seconds(PUBLISHED_HEAD_FRESH_SECONDS + 1));
        let stale = published_head(Some(&old), now);
        assert_eq!(stale.head, None, "an old head is not the head now");
        assert!(stale.unverified.is_some_and(|w| w.contains("more than")));

        old.fetched_at = Some(now - chrono::Duration::seconds(PUBLISHED_HEAD_FRESH_SECONDS));
        assert_eq!(published_head(Some(&old), now).head.as_deref(), Some(HEAD), "a head at the limit is still fresh");
    }

    /// A Task linked by `pr_url` alone is still checked at the address it names,
    /// and an address that is not a GitHub pull request is an error, not no pull request.
    #[test]
    fn a_task_linked_only_by_its_pr_url_is_checked_at_that_address() {
        let mut task = crate::test_helpers::create_test_task_full(
            "published",
            uuid::Uuid::new_v4(),
            crate::domain::TaskStatus::PrCreated,
            0,
        );
        task.pr_url = Some("https://github.com/BarraDev/slashit/pull/355".to_string());
        let key = published_key(&task).expect("a pull request is recorded").expect("its address is readable");
        assert_eq!(key, crate::pr_status::PrKey::new("BarraDev/slashit", 355));

        task.pr_url = Some("https://example.com/not-github".to_string());
        assert!(published_key(&task).expect("a pull request is recorded").is_err());

        task.pr_url = None;
        assert!(published_key(&task).is_none(), "no pull request is recorded");
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ApprovalStatus {
    pub coverage: ApprovalCoverage,
    pub approved_tip: Option<String>,
    /// The branch's tip now: the commit approving again would cover.
    pub branch_tip: Option<String>,
    /// For `Moved`: whether the approved commit is no longer on the branch. `None`
    /// when Git could not answer, which is not the same as a branch that only moved on.
    pub rewritten: Option<bool>,
    /// The published pull request's head, when the Task has a pull request.
    /// It may differ from `approved_tip` even while `coverage` is `Current`,
    /// because another clone can move the pull request without moving the branch.
    pub published: Option<PublishedHead>,
    /// The pull request address the Task had when this answer was read, so the
    /// panel can tell an answer for a link it no longer shows (none, or another
    /// pull request) from the current one.
    pub pull_request: Option<String>,
    /// What a person can act on, when the approval does not cover the branch.
    pub reason: Option<String>,
}

/// Whether the approval of a task still covers the branch as it is. Reads
/// only.
#[tauri::command]
pub async fn get_approval_status(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<ApprovalStatus, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    // The whole answer is bounded, both Git reads in it. A stopped read drops
    // its queries, and each query's child is killed with it.
    tokio::time::timeout(crate::commands::pr::COVERAGE_READ_BOUND, approval_status(&state, task_id))
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "Reading the approval's coverage took longer than {} seconds and was stopped.",
                crate::commands::pr::COVERAGE_READ_BOUND.as_secs()
            ))
        })
}

pub(crate) async fn approval_status(state: &crate::AppState, task_id: Uuid) -> Result<ApprovalStatus, String> {
    let task = current(state, task_id).await.ok_or("Task not found")?;
    let approved_tip = task.human_review.approved_tip().map(str::to_string);
    // Read from the status cache: no GitHub request and no repository access.
    let published = published_key(&task).map(|key| match key {
        Ok(key) => published_head(state.pr_statuses.get(&key).as_ref(), chrono::Utc::now()),
        Err(why) => PublishedHead { head: None, observed_at: None, unverified: Some(why) },
    });
    let none = |coverage| ApprovalStatus {
        coverage,
        approved_tip: approved_tip.clone(),
        branch_tip: None,
        rewritten: None,
        reason: None,
        published: published.clone(),
        pull_request: task.authoritative_pr_url().map(str::to_string),
    };
    if task.branch_name.is_none() {
        return Ok(none(ApprovalCoverage::NotApplicable));
    }
    if !task.human_review.is_approved() {
        // Not approved yet: name the commit an approval would record now, so
        // the person can see it before deciding. A failed read is an error, so
        // the panel can say so and offer a retry; a branch that does not exist
        // is `Ok(None)`, which the panel reports as a missing branch. Read
        // without touching the repository: this is asked again while the panel
        // is shown, and a read must not export.
        let branch_tip = crate::commands::pr::task_branch_tip_read_only(state, task_id).await?;
        return Ok(ApprovalStatus { branch_tip, ..none(ApprovalCoverage::NotApplicable) });
    }
    let branch_tip = crate::commands::pr::task_branch_tip_read_only(state, task_id).await?;
    let refusal = match task.human_review.binds(true, branch_tip.as_deref()) {
        Ok(()) => return Ok(ApprovalStatus { branch_tip, ..none(ApprovalCoverage::Current) }),
        Err(refusal) => refusal,
    };
    let coverage = match refusal {
        crate::domain::task::ApprovalBindingRefusal::Unrecorded => ApprovalCoverage::Unrecorded,
        crate::domain::task::ApprovalBindingRefusal::Moved { .. } => ApprovalCoverage::Moved,
        crate::domain::task::ApprovalBindingRefusal::BranchMissing { .. } => ApprovalCoverage::BranchMissing,
    };
    let mut rewritten = None;
    if let (ApprovalCoverage::Moved, Some(approved), Some(tip), Ok(repo)) = (
        coverage,
        approved_tip.as_deref(),
        branch_tip.as_deref(),
        crate::commands::integration::repo_path_of(state, task.project_id).await,
    ) {
        // Only a definite answer from Git says whether the approved commit is
        // gone; a failed query leaves it unknown. The query is read-only and
        // killed if the read is stopped (see get_approval_status).
        rewritten = crate::commands::pr::commit_is_ancestor_read_only(&repo, approved, tip)
            .await
            .ok()
            .map(|is_ancestor| !is_ancestor);
    }
    Ok(ApprovalStatus { branch_tip, rewritten, reason: Some(refusal.to_string()), ..none(coverage) })
}

/// Review a published task again: from PR Created, or from Human Review with an
/// approval and a pull request, to Human Review with a new arrival and no
/// decision. The earlier approval stays in the history; the branch, checkout
/// and pull request are kept. Nothing is published.
#[tauri::command]
pub async fn reopen_task_review(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    reopen_review(&state, task_id).await
}

/// Whether the task holds delivered work whose review can be reopened.
fn is_reopenable(task: &Task) -> bool {
    match task.status {
        TaskStatus::PrCreated => true,
        TaskStatus::HumanReview => {
            task.human_review.is_approved() && task.authoritative_pr_url().is_some()
        }
        _ => false,
    }
}

pub(crate) async fn reopen_review(state: &crate::AppState, task_id: Uuid) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let task = current(state, task_id).await.ok_or("Task not found")?;
    if !is_reopenable(&task) {
        return Err(
            "Only a task in PR Created, or an approved task in Human Review that has a pull \
             request, can be reviewed again."
                .to_string(),
        );
    }
    let running = crate::commands::task::executor_of(state);
    if let Some(refusal) =
        crate::lifecycle::reopen_review_refusal(&task, running, Some(&state.task.deliveries)).await
    {
        return Err(refusal);
    }
    crate::lifecycle::end_active_ownership(running, task_id).await?;
    // Ending a pull request helper can leave residue or an unsettled
    // publication, so the record is checked again before the write.
    let stopped = current(state, task_id).await.ok_or("Task not found")?;
    if let Some(refusal) = stopped.reopen_review_record_refusal() {
        return Err(refusal);
    }

    let project_id = task.project_id;
    let arrival_before = stopped.human_review.arrivals;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        let Some(t) = staged.get_mut(&task_id) else { return };
        if !is_reopenable(t) {
            return;
        }
        if t.status == TaskStatus::PrCreated {
            t.status = TaskStatus::HumanReview;
            t.record_move(&TaskStatus::PrCreated);
            renumber_column(staged, project_id, task_id, &TaskStatus::HumanReview, i32::MAX);
        } else {
            // An approved Human Review has no move to record, but the new
            // arrival needs its own marker so the earlier arrival's AI review
            // outcome is not read as this one's.
            t.retire_delivered_review();
            let arrival = t.human_review.arrivals;
            t.record_activity(crate::domain::task::ActivityKind::ReadyForReview { arrival });
        }
    };
    let reopened =
        |t: &Task| t.status == TaskStatus::HumanReview && t.human_review.arrivals > arrival_before;
    let written =
        crate::lifecycle::commit_task_typed(&state.task.tasks, &state.storage, task_id, &amend)
            .await;
    let task = match written {
        Ok(task) => task.ok_or("Task not found")?,
        Err(
            CommitTaskError::Refused(e) | CommitTaskError::Write(RecordWriteError::NotPublished(e)),
        ) => {
            return Err(format!("The review was not reopened: {e}"));
        }
        // The board file already holds the write and memory adopted it, so the
        // answer says what is now in place, not that nothing happened.
        Err(CommitTaskError::Write(RecordWriteError::PublishedNotDurable(e))) => {
            let now = current(state, task_id).await;
            if !now.as_ref().is_some_and(reopened) {
                return Err(format!(
                    "The task changed while its review was being reopened, so the review was not \
                     reopened. Saving the board could not be confirmed on disk: {e}"
                ));
            }
            crate::lifecycle::supersede_pending_stop(running, task_id);
            return Err(format!(
                "The review was reopened and the task is in Human Review, but the change could not \
                 be confirmed on disk: {e}. Do not reopen it again; if the task is back in its \
                 earlier state after the next start, this change was lost."
            ));
        }
    };
    if !reopened(&task) {
        return Err("The task changed while its review was being reopened, so nothing was changed.".to_string());
    }
    crate::lifecycle::supersede_pending_stop(running, task_id);
    Ok(task)
}

/// Approve the Task branch as it is now, after it moved past the commit that
/// was approved. `tip` is the commit the person was shown.
///
/// The earlier approval stays in the history; this adds a new one for `tip`,
/// which is the current decision because it is the last. Nothing is delivered
/// or completed by it.
#[tauri::command]
pub async fn approve_task_again(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    tip: String,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    approve_again(&state, task_id, &tip).await
}

pub(crate) async fn approve_again(
    state: &crate::AppState,
    task_id: Uuid,
    tip: &str,
) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let task = current(state, task_id).await.ok_or("Task not found")?;
    check_reviewable(&task, "approved again")?;
    if !task.human_review.is_approved() {
        return Err("Approve the changes first; this task has no approval to renew.".to_string());
    }
    if task.pr_url.is_some()
        || task.external_refs.iter().any(|r| r.is_pr())
        || state.task.deliveries.contains(task.id)
    {
        return Err(
            "This task has a pull request, or one is being opened, so its approval is not \
             renewed. Choose Review again to review the branch as it is now."
                .to_string(),
        );
    }
    if task.integrating_current_approval() {
        return Err(
            "An integration of this task into a local branch was started, and it uses the commit \
             that was approved. Resume or discard it first."
                .to_string(),
        );
    }
    if let Some(executor) = state.executor.get() {
        if crate::lifecycle::ExecutionOwnership::is_task_running(executor.as_ref(), task_id).await {
            return Err("An agent is still running for this task. Stop the run first.".to_string());
        }
    }
    let now_tip = crate::commands::pr::task_branch_tip(state, task_id).await?;
    match task.human_review.binds(true, now_tip.as_deref()) {
        Ok(()) => return Ok(task),
        // An approval that never recorded its commit is renewed the same way:
        // the person was shown this commit and approves it.
        Err(
            crate::domain::task::ApprovalBindingRefusal::Moved { .. }
            | crate::domain::task::ApprovalBindingRefusal::Unrecorded,
        ) => {}
        Err(other) => return Err(other.to_string()),
    }
    if now_tip.as_deref() != Some(tip) {
        return Err(
            "The branch moved after it was shown to you, so nothing was approved. Review it again."
                .to_string(),
        );
    }
    let now = chrono::Utc::now();
    let wanted = tip.to_string();
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            if t.status == TaskStatus::HumanReview
                && t.human_review.is_approved()
                && t.human_review.approved_tip() != Some(wanted.as_str())
            {
                t.human_review.approve_again(wanted.clone(), now);
                t.human_review.pr_error = None;
            }
        }
    };
    let task = crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend)
        .await
        .map_err(|e| format!("The approval was not saved: {e}"))?
        .ok_or("Task not found")?;
    if task.human_review.approved_tip() != Some(tip) {
        return Err("The task changed while it was being approved, so nothing was recorded.".to_string());
    }
    Ok(task)
}

/// The refusal for an approval whose shown commit no longer is the branch tip.
const MOVED_BEFORE_APPROVAL: &str =
    "The branch moved after it was shown to you, so nothing was approved. Review it again.";

/// The refusal for an approval whose branch commit cannot be read now, so it
/// cannot be checked against what the person was shown.
const TIP_NOT_READ: &str =
    "The branch's commit could not be read, so nothing was approved. Check the branch, then review it again.";

/// Whether the commit an approval would record is the one the person was
/// shown. A task without a branch has no commit to show, and is approved as
/// before. For a task with a branch, the approval is refused unless both sides
/// name the same commit: a commit that cannot be read now is never approved
/// blind, because the approval would then cover a state nobody was shown.
fn shown_tip_is_current(has_branch: bool, shown: Option<&str>, current: Option<&str>) -> Result<(), String> {
    if !has_branch {
        return Ok(());
    }
    match (shown, current) {
        (Some(shown), Some(current)) if shown == current => Ok(()),
        (_, None) => Err(TIP_NOT_READ.to_string()),
        (None, Some(_)) => Err(
            "The commit to approve was not shown to you, so nothing was approved. Review it again."
                .to_string(),
        ),
        _ => Err(MOVED_BEFORE_APPROVAL.to_string()),
    }
}

pub(crate) async fn approve(
    state: &crate::AppState,
    task_id: Uuid,
    create_pr: bool,
    shown_tip: Option<&str>,
) -> Result<ApprovalOutcome, String> {
    // The delivery marker is taken before the approval is recorded, not
    // inside `deliver`: approving runs outside the task's lifecycle lease
    // after `record_approval` returns, so a Project deletion could otherwise
    // answer "nothing is owed for this Task" in the gap between the
    // approval's durable write and the delivery's registration, and delete
    // the Project out from under a delivery that is about to own the Task.
    // Counted marks nest, so `deliver` keeps starting its own.
    let _in_flight = state.task.deliveries.start(task_id);
    // Approval and publication stay separate for a Task that already has its
    // pull request: approving may not create or target another one. Nothing is
    // recorded when this refuses; publish the linked PR through its explicit
    // publication path after approving.
    if create_pr {
        if let Some(existing) = current(state, task_id).await {
            if let Some(url) = existing.authoritative_pr_url() {
                return Err(format!(
                    "This task already has a pull request ({url}), so approving cannot create \
                     another. Approve without creating a pull request, then publish to the \
                     existing one; nothing was approved."
                ));
            }
        }
    }
    let task = record_approval(state, task_id, shown_tip).await?;
    if !create_pr {
        return Ok(ApprovalOutcome { task, pr: None });
    }
    let pr = deliver(state, task_id, None).await;
    Ok(ApprovalOutcome { task: current(state, task_id).await.unwrap_or(task), pr: Some(pr) })
}

/// Approve as a person would who was shown the branch's current commit. For
/// tests that are not about what was shown.
#[cfg(test)]
pub(crate) async fn approve_shown(
    state: &crate::AppState,
    task_id: Uuid,
    create_pr: bool,
) -> Result<ApprovalOutcome, String> {
    let task = current(state, task_id).await.ok_or("Task not found")?;
    let shown = crate::commands::integration::tip_to_approve(state, &task).await;
    approve(state, task_id, create_pr, shown.as_deref()).await
}

pub(crate) async fn retry_delivery(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<ApprovalOutcome, String> {
    // Same reason as in [`approve`]: the marker must be visible before the
    // checks below read the task, so a concurrent Project deletion cannot
    // slip between this decision and the delivery that follows it.
    let _in_flight = state.task.deliveries.start(task_id);
    let task = current(state, task_id).await.ok_or("Task not found")?;
    if task.status != TaskStatus::HumanReview || !task.human_review.is_approved() {
        return Err(
            "Only a task in Human Review whose changes are approved can have its pull request \
             opened from here."
                .to_string(),
        );
    }
    let pr = deliver(state, task_id, None).await;
    Ok(ApprovalOutcome { task: current(state, task_id).await.unwrap_or(task), pr: Some(pr) })
}

/// Complete an approved task locally: the one lifecycle terminalization, asked
/// for by a person, with the Human Review conditions checked under the task's
/// lease.
///
/// Every refusal leaves the task exactly as it was. The checkout is removed
/// first and `Done` is committed, with the activity entry that says the work
/// was completed locally, in the same write that clears it, so no state
/// exists in which the task is Done while its checkout remains, or the entry
/// is recorded while the checkout was kept. Asked again once it is done, it
/// answers with the task and does nothing. A crash during the removal leaves
/// the task in Human Review with `cleanup_in_flight` set; asking again is the
/// explicit way out that `Origin::User` allows, and it removes what is left
/// and commits once.
///
/// The branch is never touched, and nothing here pushes or opens a pull
/// request. A project that can take one is refused unless a person said, in
/// this very call, that they want the work to stay local
/// (`without_pull_request`): the default delivery of such a project is still
/// its pull request, and nothing here changes it. A task that has a pull
/// request, or is getting one, is refused whatever was said.
pub(crate) async fn complete_locally(
    state: &crate::AppState,
    task_id: Uuid,
    without_pull_request: bool,
) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let task = current(state, task_id).await.ok_or("Task not found")?;
    if task.completed_locally() {
        return Ok(task);
    }
    check_completable(state, &task)?;
    // The approval covers one commit. Done is committed only for a branch
    // that is still at it, before the checkout is touched.
    crate::commands::pr::approved_commit_for_delivery(state, task_id).await?;
    // Asked for by name, finishing locally does not depend on whether a pull
    // request could be opened.
    if !without_pull_request {
        match pr_availability(state, task_id).await {
            Ok(PrAvailability::Unavailable { .. }) => {}
            Ok(PrAvailability::Available) => {
                return Err(
                    "SlashIt can open a pull request for this project, so these changes are \
                     delivered with Create PR. To keep them local instead, choose to finish \
                     them locally without a pull request."
                        .to_string(),
                )
            }
            Err(reason) => {
                return Err(format!(
                    "SlashIt could not tell whether this project can take a pull request, so the \
                     task was not completed: {reason}"
                ))
            }
        }
    }
    complete_leased(state, task_id).await.map_err(|refusal| refusal.to_string())
}

/// What has to hold for approved changes to be completed locally, whoever
/// asks: the task is in Human Review with its changes approved, it has no
/// pull request and none is being opened, and no integration of it is half
/// done (whichever way that one ends decides what completing means).
pub(crate) fn check_completable(state: &crate::AppState, task: &Task) -> Result<(), String> {
    check_reviewable(task, "completed locally")?;
    if !task.human_review.is_approved() {
        return Err(
            "Approve the changes before completing them locally; this task has no approval."
                .to_string(),
        );
    }
    let has_pr = task.pr_url.is_some() || task.external_refs.iter().any(|r| r.is_pr());
    if has_pr || state.task.deliveries.contains(task.id) {
        return Err(
            "This task has a pull request, or one is being opened, so it is delivered through \
             that pull request, not completed locally."
                .to_string(),
        );
    }
    if task.local_integration.as_ref().is_some_and(|r| r.is_pending()) {
        return Err(
            "An integration of this task into a local branch was started and not finished. \
             Resume or discard it first."
                .to_string(),
        );
    }
    Ok(())
}

/// The terminalization of [`complete_locally`], for a caller that holds the
/// task's lease and has checked [`check_completable`]: the checkout is
/// removed, then `Done` is committed with the activity entry in one write.
pub(crate) async fn complete_leased(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<Task, crate::lifecycle::TerminalizeRefusal> {
    let done = complete_leased_unsuperseded(state, task_id).await?;
    // "Complete locally" is a person's move to Done, made under the caller's lease.
    crate::lifecycle::supersede_pending_stop(crate::commands::task::executor_of(state), task_id);
    Ok(done)
}

/// [`complete_leased`] without the lifecycle supersede. Recovery of an older
/// integration calls this: completing from a recorded plan is not a fresh
/// Human decision, so a Stop recorded since then stays in force.
pub(crate) async fn complete_leased_unsuperseded(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<Task, crate::lifecycle::TerminalizeRefusal> {
    let record = |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            t.overall_progress = 100;
            t.phase = crate::domain::task::TaskPhase::Complete;
            t.record_activity(crate::domain::task::ActivityKind::CompletedLocally {});
        }
    };
    let mut request = crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done);
    request.on_success = Some(&record);
    let done = crate::lifecycle::terminalize_leased(
        crate::commands::task::terminalize_ctx(state),
        task_id,
        crate::lifecycle::Origin::User,
        request,
    )
    .await?;
    Ok(done)
}

async fn record_approval(
    state: &crate::AppState,
    task_id: Uuid,
    shown_tip: Option<&str>,
) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let task = current(state, task_id).await.ok_or("Task not found")?;
    check_reviewable(&task, "approved")?;
    match task.human_review.current_decision().map(|e| e.decision) {
        // Asked twice, recorded once.
        Some(HumanReviewDecision::Approved) => return Ok(task),
        Some(HumanReviewDecision::ChangesRequested) => {
            return Err(
                "Changes were already requested for these changes, so they cannot also be \
                 approved."
                    .to_string(),
            )
        }
        None => {}
    }

    let now = chrono::Utc::now();
    // The exact commit being approved, read while the lease is held so that
    // what is recorded is what the person decided on. Integrating later
    // merges this commit and nothing newer. The person's decision is only
    // valid for the commit they were shown, so a branch that moved since the
    // display is refused here, before anything is written.
    let tip = crate::commands::integration::tip_to_approve(state, &task).await;
    shown_tip_is_current(task.branch_name.is_some(), shown_tip, tip.as_deref())?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            if t.status == TaskStatus::HumanReview && t.human_review.current_decision().is_none() {
                t.human_review.approve(tip.clone(), now);
                t.human_review.pr_error = None;
            }
        }
    };
    let task = crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend)
        .await
        .map_err(|e| format!("The approval was not saved: {e}"))?
        .ok_or("Task not found")?;
    if !task.human_review.is_approved() {
        return Err("The task changed while it was being approved, so nothing was recorded.".to_string());
    }
    Ok(task)
}

async fn request_changes(
    state: &crate::AppState,
    task_id: Uuid,
    feedback: &str,
) -> Result<Task, String> {
    request_changes_bound(state, task_id, feedback, None, None).await
}

/// Refuses when the branch is no longer at the commit the person was shown. A
/// request being confirmed is then recorded as invalid, durably, so it cannot
/// be confirmed again; an unreadable tip leaves it pending.
async fn shown_candidate_is_current(
    state: &crate::AppState,
    task: &Task,
    shown: &str,
    confirming: Option<Uuid>,
) -> Result<(), String> {
    let tip = crate::commands::integration::tip_to_approve(state, task).await;
    if let Err(e) = shown_tip_is_current(task.branch_name.is_some(), Some(shown), tip.as_deref()) {
        if let (Some(request_id), Some(_)) = (confirming, tip.as_deref()) {
            // Its answer says whether the invalidation is durable, adopted but
            // unconfirmed, or could not be recorded; the person is told which.
            let recorded =
                crate::commands::agent_requests::invalidate(state, task.id, request_id).await;
            return Err(recorded.replace("nothing was done", "no changes were requested"));
        }
        return Err(e.replace("nothing was approved", "no changes were requested"));
    }
    Ok(())
}

/// The one Request Changes workflow, for the Task Drawer, the CLI and a
/// Human's confirmation of an agent's proposal.
///
/// `shown_commit` is the commit the person was shown: the branch must still be
/// there. `confirming` names an agent request this call decides; the decision
/// is recorded in the same write that sends the Task back, so it is never
/// recorded without the change request or the other way round.
pub(crate) async fn request_changes_bound(
    state: &crate::AppState,
    task_id: Uuid,
    feedback: &str,
    shown_commit: Option<&str>,
    confirming: Option<Uuid>,
) -> Result<Task, String> {
    let feedback = feedback.trim().to_string();
    if feedback.is_empty() {
        return Err("Describe the changes you want before requesting them.".to_string());
    }
    if feedback.chars().count() > MAX_FEEDBACK_CHARS {
        return Err(format!(
            "The feedback is longer than {MAX_FEEDBACK_CHARS} characters. Shorten it and try again."
        ));
    }

    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let task = current(state, task_id).await.ok_or("Task not found")?;
    check_reviewable(&task, "sent back with changes")?;
    if task.human_review.is_approved() {
        return Err(
            "These changes are already approved, so changes cannot be requested for them."
                .to_string(),
        );
    }
    if let Some(shown) = shown_commit {
        shown_candidate_is_current(state, &task, shown, confirming).await?;
    }
    if let Some(request_id) = confirming {
        let waiting = task.agent_requests.iter().any(|r| {
            r.id == request_id
                && r.operation == crate::domain::agent_request::RequestedOperation::RequestChanges
                && Some(r.commit.as_str()) == shown_commit
                && r.state(&task, None, chrono::Utc::now())
                    == crate::domain::agent_request::RequestState::Pending
        });
        if !waiting {
            return Err("This request is no longer waiting for a decision.".to_string());
        }
    }
    // Refused before any owner is ended and before the feedback is written, so
    // a Task with unfinished cleanup, restack, recovery or integration work
    // keeps its status and its feedback is not recorded.
    if let Some(refusal) = crate::lifecycle::queue_move_refusal(&task, &TaskStatus::Queue) {
        return Err(refusal);
    }

    // The task leaves Human Review for the queue, so whatever owns it now (a
    // pull request helper, say) is ended first, exactly as a status move does.
    let running = state
        .executor
        .get()
        .map(|e| e.as_ref() as &dyn crate::lifecycle::ExecutionOwnership);
    crate::lifecycle::end_active_ownership(running, task_id).await?;
    // Ending the owner can leave a Worker in recovery, so the entry is checked
    // again under the lease before the feedback and the Queue move are written.
    let stopped = current(state, task_id).await.ok_or("Task not found")?;
    if let Some(refusal) = crate::lifecycle::queue_move_refusal(&stopped, &TaskStatus::Queue) {
        return Err(refusal);
    }

    // Ending the owner can take time and the branch may have moved meanwhile:
    // the exact candidate the person was shown is read again after it settled.
    if let Some(shown) = shown_commit {
        shown_candidate_is_current(state, &stopped, shown, confirming).await?;
    }

    let project_id = task.project_id;
    // Taken inside the write, under the lifecycle lock, so expiry is judged at
    // the moment the decision lands.
    let decided_at = std::sync::Mutex::new(None::<chrono::DateTime<chrono::Utc>>);
    let amend = |staged: &mut HashMap<Uuid, Task>| {
        let now = chrono::Utc::now();
        let Some(t) = staged.get_mut(&task_id) else { return };
        if t.status != TaskStatus::HumanReview || t.human_review.is_approved() {
            return;
        }
        if let Some(request_id) = confirming {
            use crate::domain::agent_request::{HumanDecision, RequestState};
            let waiting = t.agent_requests.iter().any(|r| {
                r.id == request_id && r.state(t, None, now) == RequestState::Pending
            });
            if !waiting {
                return;
            }
            if let Some(r) = t.agent_requests.iter_mut().find(|r| r.id == request_id) {
                r.decision = Some(HumanDecision {
                    authorized: true,
                    decided_at: now,
                    feedback: Some(feedback.clone()),
                    expires_at: None,
                });
            }
        }
        t.human_review.push(HumanReviewDecision::ChangesRequested, Some(feedback.clone()), now);
        t.human_review.pr_error = None;
        // The AI review described the changes being sent back; the next run
        // gets its own.
        t.qa_signoff = None;
        t.status = TaskStatus::Queue;
        // Worktree and branch are kept: the next run continues from them.
        t.reset_execution_state();
        renumber_column(staged, project_id, task_id, &TaskStatus::Queue, i32::MAX);
        *decided_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(now);
    };
    let landed = |t: &Task| {
        let now = *decided_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        t.status == TaskStatus::Queue
            && t.human_review.entries.last().is_some_and(|e| {
                e.decision == HumanReviewDecision::ChangesRequested && Some(e.decided_at) == now
            })
    };
    let written =
        crate::lifecycle::commit_task_typed(&state.task.tasks, &state.storage, task_id, &amend)
            .await;
    let task = match written {
        Ok(task) => task.ok_or("Task not found")?,
        Err(
            CommitTaskError::Refused(e) | CommitTaskError::Write(RecordWriteError::NotPublished(e)),
        ) => {
            return Err(format!(
                "Your feedback was not saved and the task was not queued to run again: {e}"
            ));
        }
        // The board file holds the write and memory adopted it: say what is in
        // place, not that nothing happened.
        Err(CommitTaskError::Write(RecordWriteError::PublishedNotDurable(e))) => {
            let now = current(state, task_id).await;
            if !now.as_ref().is_some_and(landed) {
                return Err(format!(
                    "The task changed while the feedback was being saved, so nothing was \
                     recorded and the task was not queued. Saving the board could not be \
                     confirmed on disk: {e}"
                ));
            }
            crate::lifecycle::supersede_pending_stop(running, task_id);
            return Err(format!(
                "Your feedback was recorded and the task is queued to run again, but the change \
                 could not be confirmed on disk: {e}. Do not request the changes again; if the \
                 task is back in Human Review after the next start, this change was lost."
            ));
        }
    };
    if !landed(&task) {
        return Err(
            "The task changed while the feedback was being saved, so nothing was recorded and \
             the task was not queued."
                .to_string(),
        );
    }
    crate::lifecycle::supersede_pending_stop(running, task_id);
    Ok(task)
}

/// Open the pull request for approved changes, and record how that went.
///
/// The task counts as being delivered from the first check until its
/// outcome is recorded, so it never reads as needing the user while this
/// runs, nor as settled before the outcome is on the record.
///
/// `exact` limits the delivery to the commit an authorization names, and is
/// told how far the delivery got.
pub(crate) async fn deliver(
    state: &crate::AppState,
    task_id: Uuid,
    exact: Option<&AuthorizedDelivery>,
) -> PrDelivery {
    let _in_flight = state.task.deliveries.start(task_id);
    match pr_availability(state, task_id).await {
        Ok(PrAvailability::Available) => {}
        Ok(PrAvailability::Unavailable { reason }) => return PrDelivery::Unavailable { reason },
        Err(reason) => return record_pr_failure(state, task_id, reason).await,
    }
    let opened = match exact {
        Some(authorized) => create_pr_for_authorized_commit(state, task_id, authorized).await,
        None => create_pr_for_approved_task(state, task_id).await,
    };
    match opened {
        Ok(url) => {
            // Best effort: the pull request is linked either way, and a stale
            // failure next to it is only shown while no PR is recorded.
            let clear = move |staged: &mut HashMap<Uuid, Task>| {
                if let Some(t) = staged.get_mut(&task_id) {
                    t.human_review.pr_error = None;
                }
            };
            let _ = crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &clear).await;
            PrDelivery::Created { url }
        }
        Err(reason) => record_pr_failure(state, task_id, reason).await,
    }
}

/// Keep why the pull request could not be opened on the task, so it is still
/// explained after a restart. The failure is reported whether or not that
/// write succeeds.
///
/// Kept only while the task is still in Human Review with its changes
/// approved. Delivery runs outside the lease, so the task may have gone back
/// to work meanwhile, which withdraws the approval; a failure recorded then
/// would describe an approval that is no longer current, and would show as a
/// failed delivery if the task were moved back by hand.
async fn record_pr_failure(state: &crate::AppState, task_id: Uuid, reason: String) -> PrDelivery {
    let note = reason.clone();
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            if t.status == TaskStatus::HumanReview && t.human_review.is_approved() {
                t.human_review.pr_error = Some(note.clone());
                t.record_activity(crate::domain::task::ActivityKind::DeliveryFailed {
                    reason: note.clone(),
                });
            }
        }
    };
    let _ = crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend).await;
    PrDelivery::Failed { reason }
}

fn check_reviewable(task: &Task, what: &str) -> Result<(), String> {
    if task.status != TaskStatus::HumanReview {
        return Err(format!(
            "Only a task in Human Review can be {what}; this one is not in Human Review."
        ));
    }
    // Every review decision goes through here: none may land while a recovery
    // of the candidate is unfinished, so decisions and the recovery's finish
    // serialize.
    if let Some(refusal) = task.candidate_recovery_refusal() {
        return Err(refusal);
    }
    Ok(())
}

async fn current(state: &crate::AppState, task_id: Uuid) -> Option<Task> {
    state.task.tasks.read().await.get(&task_id).cloned()
}

#[cfg(test)]
mod shown_tip_tests {
    use super::{shown_tip_is_current, MOVED_BEFORE_APPROVAL, TIP_NOT_READ};

    const TIP: &str = "0123456789abcdef0123456789abcdef01234567";
    const LATER: &str = "89abcdef0123456789abcdef0123456789abcdef";

    /// Current tip: the commit shown is the commit the branch is at.
    #[test]
    fn an_approval_of_the_commit_that_was_shown_is_accepted() {
        assert_eq!(shown_tip_is_current(true, Some(TIP), Some(TIP)), Ok(()));
    }

    /// Missing evidence: the branch has no readable commit now, so the approval
    /// cannot be tied to what was shown. It is refused whether or not a commit
    /// was shown.
    #[test]
    fn an_unreadable_branch_commit_is_refused_and_never_approved_blind() {
        assert_eq!(shown_tip_is_current(true, None, None), Err(TIP_NOT_READ.to_string()));
        assert_eq!(shown_tip_is_current(true, Some(TIP), None), Err(TIP_NOT_READ.to_string()));
    }

    /// Missing evidence on the client: nothing was shown, but a commit is readable.
    #[test]
    fn an_approval_with_no_commit_shown_is_refused() {
        let err = shown_tip_is_current(true, None, Some(TIP)).unwrap_err();
        assert!(err.contains("was not shown to you"), "{err}");
    }

    /// Stale tip: the branch moved after the commit was shown.
    #[test]
    fn an_approval_of_a_commit_the_branch_has_left_is_refused() {
        assert_eq!(shown_tip_is_current(true, Some(TIP), Some(LATER)), Err(MOVED_BEFORE_APPROVAL.to_string()));
    }

    /// A task without a branch has no commit to show, and stays approvable.
    #[test]
    fn a_task_without_a_branch_needs_no_commit() {
        assert_eq!(shown_tip_is_current(false, None, None), Ok(()));
    }
}

#[cfg(test)]
mod tests;
