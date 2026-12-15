// SPDX-License-Identifier: MPL-2.0
//! The two explicit ways a person finishes a pull request Task that the
//! merged-delivery rule (Rule D) cannot finish: reconciling a merged delivery
//! from verified content, and recording that a pull request closed without
//! merge delivered nothing. The rules are in
//! [`crate::domain::delivery_reconciliation`]; this module observes GitHub
//! and the repository and asks them.
//!
//! GitHub is read first, outside the Task's lease (it is the network). Every
//! other check, and the write, happens under the lease, on the Task as it is
//! then. Both end in the usual terminalization, so a running agent, a
//! protected or quarantined checkout, and a checkout Git refuses to remove
//! all refuse as they do for every other move to Done, leaving the Task as
//! found. Neither writes an approval, a publication record or a Rule D hold.

use std::collections::HashMap;
use std::path::Path;

use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::domain::delivery_reconciliation::{self as rules, CheckoutState};
use crate::domain::task::{ActivityKind, ExternalRef, Task, TaskPhase, TaskStatus};
use crate::pr_status::{PrKey, PrStatus};
use crate::worktree::restack;

/// Reconcile a merged pull request whose merged head is not the approved
/// commit. GitHub is asked again now; the Task finishes only if the merge
/// commit holds the approved change and the Task keeps no other work.
#[tauri::command]
pub async fn reconcile_merged_delivery(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: Option<String>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    let (pr_url, observed) = observe(&state, task_id, pr_url).await?;
    reconcile_merged(&state, task_id, &pr_url, &observed).await
}

/// Record that a Task's pull request was closed without being merged, and
/// close the Task without delivery. `confirmed_head` is the head the person
/// was shown; `reason` is kept on the Task's record.
#[tauri::command]
pub async fn close_task_without_delivery(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: Option<String>,
    confirmed_head: Option<String>,
    reason: String,
    superseded_by: Option<String>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    let (pr_url, observed) = observe(&state, task_id, pr_url).await?;
    close_without_delivery(
        &state,
        task_id,
        &pr_url,
        &observed,
        confirmed_head.as_deref(),
        &reason,
        superseded_by.as_deref(),
    )
    .await
}

/// GitHub's answer about the named pull request, or the Task's own.
async fn observe(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: Option<String>,
) -> Result<(String, PrStatus), String> {
    let pr_url = match pr_url {
        Some(url) => url,
        None => state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .ok_or("Task not found")?
            .authoritative_pr_url()
            .ok_or("This Task links no pull request. Nothing was changed.")?
            .to_string(),
    };
    let key = PrKey::from_pr_url(&pr_url)
        .ok_or_else(|| format!("{pr_url} is not a GitHub pull request URL. Nothing was changed."))?;
    let observation = state
        .pr_statuses
        .refresh(&key)
        .await
        .map_err(|e| format!("GitHub could not be asked about {pr_url}, so nothing was changed: {e}"))?;
    Ok((pr_url, observation.status))
}

async fn current(state: &crate::AppState, task_id: Uuid) -> Result<Task, String> {
    state.task.tasks.read().await.get(&task_id).cloned().ok_or_else(|| "Task not found".to_string())
}

/// What the Task Checkout holds uncommitted, tracked or not.
async fn checkout_state(task: &Task) -> Result<CheckoutState, String> {
    let Some(path) = task.worktree_path.as_deref().map(Path::new).filter(|p| p.is_dir()) else {
        return Ok(CheckoutState::Absent);
    };
    let entries = restack::git_entries(
        path,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignore-submodules=none"],
    )
    .await
    .map_err(|e| format!("The Task Checkout could not be inspected, so nothing was changed: {e}"))?;
    // A rename or copy is followed by its source path as its own entry; only
    // entries with a status prefix name a path.
    let paths: Vec<String> = entries
        .iter()
        .filter_map(|e| e.get(3..).filter(|_| e.as_bytes().get(2) == Some(&b' ')).map(str::to_string))
        .collect();
    Ok(if entries.is_empty() { CheckoutState::Clean } else { CheckoutState::Uncommitted(paths) })
}

/// The Task branch's tip, or `None` when the Task has no branch or it is gone.
async fn branch_tip(repo: &Path, task: &Task) -> Result<Option<String>, String> {
    match task.branch_name.as_deref() {
        None => Ok(None),
        Some(branch) => restack::exact_ref(repo, &format!("refs/heads/{branch}")).await,
    }
}

/// Make sure `commit` is in the repository, fetching it from `origin` by its
/// object ID when it is not (GitHub serves a merge commit that way).
async fn ensure_commit(repo: &Path, commit: &str, what: &str) -> Result<(), String> {
    if restack::has_commit(repo, commit).await? {
        return Ok(());
    }
    let _ = restack::git_text(repo, &["fetch", "--no-tags", "--quiet", "origin", commit]).await;
    if restack::has_commit(repo, commit).await? {
        Ok(())
    } else {
        Err(format!(
            "The {what} {commit} is not in the repository and could not be fetched from origin, \
             so nothing could be verified. Nothing was changed."
        ))
    }
}

/// The content evidence: what the approved change touched is all in the merge
/// commit, and so is anything else the Task branch holds.
async fn verify_integrated(
    repo: &Path,
    task: &Task,
    plan: &rules::MergedReconciliation,
) -> Result<u32, String> {
    ensure_commit(repo, &plan.merge_commit, "merge commit").await?;
    ensure_commit(repo, &plan.approved_commit, "approved commit").await?;
    ensure_commit(repo, &plan.base_commit, "Task base commit").await?;
    if !restack::is_ancestor(repo, &plan.base_commit, &plan.approved_commit).await? {
        return Err(format!(
            "The Task's base {} is not an ancestor of the approved commit {}, so what the approval \
             changed cannot be shown. Nothing was changed.",
            plan.base_commit, plan.approved_commit
        ));
    }
    let diff = crate::commands::candidate_recovery::diff_names;
    let changed = diff(repo, &plan.base_commit, &plan.approved_commit).await?;
    let differing = diff(repo, &plan.approved_commit, &plan.merge_commit).await?;
    if let Some(refusal) =
        rules::content_refusal("approved commit", &plan.approved_commit, &changed, &differing)
    {
        return Err(refusal);
    }

    // Unique committed work: a branch moved past (or away from) the approval
    // is accepted only when the merge holds everything it changed as well.
    match branch_tip(repo, task).await? {
        Some(tip) if tip != plan.approved_commit => {
            if !restack::is_ancestor(repo, &plan.base_commit, &tip).await? {
                return Err(format!(
                    "The Task branch is at {tip}, which is not built on the Task's base. It may \
                     hold work nothing delivered; recover it separately. Nothing was changed."
                ));
            }
            let changed = diff(repo, &plan.base_commit, &tip).await?;
            let differing = diff(repo, &tip, &plan.merge_commit).await?;
            if let Some(refusal) = rules::content_refusal("Task branch tip", &tip, &changed, &differing) {
                return Err(format!(
                    "The Task branch holds work beyond the approved commit that the merge does not \
                     contain; recover it separately. {refusal}"
                ));
            }
        }
        _ => {}
    }
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(task).await?) {
        return Err(refusal);
    }
    Ok(u32::try_from(changed.len()).unwrap_or(u32::MAX))
}

/// Record `state` (and the merge commit, for a merge) on the reference to
/// `key`, as the merged poll does.
fn record_pr_reference(task: &mut Task, key: &PrKey, state: &str, merge_commit: Option<&str>) {
    task.record_pr_state(key.number, state);
    for r in &mut task.external_refs {
        if let ExternalRef::GithubPr { number, repo, state: s, merge_commit: m, .. } = r {
            if key.names(repo, *number) {
                *s = Some(state.to_string());
                if let Some(commit) = merge_commit {
                    *m = Some(commit.to_string());
                }
            }
        }
    }
}

/// Refuse if the pull request's `base_ref_name` does not match the Project's
/// configured base branch, or if the merge commit is not reachable from that
/// branch. Both checks are required: ancestry alone does not prove the PR
/// targeted the configured branch (a merge commit can become reachable from
/// any branch after a later merge).
async fn verify_base_branch(
    state: &crate::AppState,
    repo: &Path,
    project_id: uuid::Uuid,
    merge_commit: &str,
    pr_base_ref: Option<&str>,
) -> Result<(), String> {
    let base_branch = state
        .project
        .projects
        .read()
        .await
        .get(&project_id)
        .and_then(|p| p.base.as_ref())
        .map(|b| b.branch().to_string())
        .ok_or_else(|| {
            "The Project has no configured base branch, so the pull request's target branch \
             cannot be verified. Nothing was changed."
                .to_string()
        })?;
    let pr_base = pr_base_ref.ok_or_else(|| {
        "GitHub's answer includes no base branch name for the pull request, so its target \
         branch cannot be verified. Nothing was changed."
            .to_string()
    })?;
    if pr_base != base_branch {
        return Err(format!(
            "The pull request targeted '{pr_base}', not '{base_branch}', the Project's \
             configured base branch. Nothing was changed."
        ));
    }
    ensure_commit(repo, merge_commit, "merge commit").await?;
    let base_tip = restack::exact_ref(repo, &format!("refs/heads/{base_branch}"))
        .await
        .map_err(|e| format!("Could not read branch '{base_branch}': {e}"))?
        .ok_or_else(|| {
            format!(
                "The Project's configured base branch '{base_branch}' is not in the repository, \
                 so the pull request's target branch cannot be verified. Nothing was changed."
            )
        })?;
    if !restack::is_ancestor(repo, merge_commit, &base_tip).await? {
        return Err(format!(
            "The merge commit {merge_commit} is not on '{base_branch}', the Project's configured \
             base branch. The pull request did not target it. Nothing was changed."
        ));
    }
    Ok(())
}

/// [`reconcile_merged_delivery`] with GitHub's answer already read.
pub(crate) async fn reconcile_merged(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observed: &PrStatus,
) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    let task = current(state, task_id).await?;
    let plan = rules::merged_reconciliation(&task, pr_url, observed)?;
    let repo = crate::commands::integration::repo_path_of(state, task.project_id).await?;
    verify_base_branch(
        state,
        Path::new(&repo),
        task.project_id,
        &plan.merge_commit,
        observed.base_ref_name.as_deref(),
    )
    .await?;
    let paths = verify_integrated(Path::new(&repo), &task, &plan).await?;

    let key = plan.key.clone();
    let merge_commit = plan.merge_commit.clone();
    let record_merge = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            record_pr_reference(t, &key, "MERGED", Some(&merge_commit));
        }
    };
    let entry = ActivityKind::MergedDeliveryReconciled {
        number: plan.key.number,
        merged_head: plan.merged_head.clone(),
        merge_commit: plan.merge_commit.clone(),
        approved_commit: plan.approved_commit.clone(),
        paths,
    };
    let complete = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            t.overall_progress = 100;
            t.phase = TaskPhase::Complete;
            t.record_activity(entry.clone());
        }
    };
    let mut request = crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done);
    request.record_first = Some(&record_merge);
    request.on_success = Some(&complete);
    let done = crate::lifecycle::terminalize_leased(
        crate::commands::task::terminalize_ctx(state),
        task_id,
        crate::lifecycle::Origin::User,
        request,
    )
    .await
    .map_err(|refusal| format!("The merged delivery was verified, but the Task was not finished: {refusal}"))?;
    crate::lifecycle::supersede_pending_stop(crate::commands::task::executor_of(state), task_id);
    Ok(done)
}

/// [`close_task_without_delivery`] with GitHub's answer already read.
pub(crate) async fn close_without_delivery(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observed: &PrStatus,
    confirmed_head: Option<&str>,
    reason: &str,
    superseded_by: Option<&str>,
) -> Result<Task, String> {
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    let task = current(state, task_id).await?;
    let disposition =
        rules::closed_disposition(&task, pr_url, observed, confirmed_head, reason, superseded_by)?;
    // Uncommitted work would be lost with the checkout; committed work stays
    // on the branch, whose tip the record names.
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(&task).await?) {
        return Err(refusal);
    }
    let repo = crate::commands::integration::repo_path_of(state, task.project_id).await?;
    let tip = branch_tip(Path::new(&repo), &task).await?;

    let key = disposition.key.clone();
    let record_closed = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            record_pr_reference(t, &key, "CLOSED", None);
        }
    };
    let entry = ActivityKind::ClosedWithoutDelivery {
        number: disposition.key.number,
        head: disposition.head.clone(),
        branch_tip: tip,
        reason: disposition.reason.clone(),
        superseded_by: disposition.superseded_by.clone(),
    };
    // Phase and progress are left as they were: nothing was completed.
    let close = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            t.record_activity(entry.clone());
        }
    };
    let mut request = crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done);
    request.record_first = Some(&record_closed);
    request.on_success = Some(&close);
    let done = crate::lifecycle::terminalize_leased(
        crate::commands::task::terminalize_ctx(state),
        task_id,
        crate::lifecycle::Origin::User,
        request,
    )
    .await
    .map_err(|refusal| format!("The Task was not closed: {refusal}"))?;
    crate::lifecycle::supersede_pending_stop(crate::commands::task::executor_of(state), task_id);
    Ok(done)
}

#[cfg(test)]
#[path = "delivery_reconciliation_tests.rs"]
mod tests;
