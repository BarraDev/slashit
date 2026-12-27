// SPDX-License-Identifier: MPL-2.0
//! Attaching a review record to a Task's exact commit, and putting it in that
//! commit's pull request description. See [`crate::domain::review_record`].
//!
//! A new pull request includes the record when it is for the commit being
//! published. A pull request that already exists gets it only on a person's
//! request. Neither path reads or writes the Human Review record.

use super::*;
use crate::domain::review_record::{validate, ReviewRecord};

/// GitHub's limit for a pull request description.
const BODY_LIMIT: usize = 65_536;

/// Told to the person when a new pull request is opened without its record.
const OMITTED_EVENT: &str = "pr-review-record-omitted";

/// The new pull request's description with the record, or why it is left out.
pub(super) fn add_to_new_body(record: &ReviewRecord, body: &str) -> Result<String, String> {
    let updated = record.upsert(body)?;
    if updated.chars().count() > BODY_LIMIT {
        return Err("the description with it is too long for GitHub".to_string());
    }
    Ok(updated)
}

pub(super) fn report_omitted(state: &crate::AppState, pr_url: &str, reason: &str) {
    use crate::events::EventSinkExt;
    let message =
        format!("{pr_url} was opened without the async-safety review record: {reason}.");
    eprintln!("[pr] {message}");
    state.events().emit(OMITTED_EVENT, &message);
}

fn refuse_while_owned(state: &crate::AppState, task_id: Uuid) -> Result<(), String> {
    if state.executor.get().is_some_and(|e| e.pr_helper_owns(task_id)) {
        return Err("A pull request operation for this Task is in progress, so nothing was done \
                    with the review record. Wait for it to finish, then try again."
            .to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReviewRecordStatus {
    /// The commit the Task's branch is at now.
    pub tip: Option<String>,
    pub record: Option<ReviewRecord>,
}

/// The Task's record and the branch tip it would have to be for. Reads only.
#[tauri::command]
pub async fn get_task_review_record(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<ReviewRecordStatus, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let record = state
        .task
        .tasks
        .read()
        .await
        .get(&task_uuid)
        .ok_or("Task not found")?
        .review_record
        .clone();
    let tip = task_branch_tip_read_only(&state, task_uuid).await.ok().flatten();
    Ok(ReviewRecordStatus { tip, record })
}

/// Store the record for `commit`, which must be what the Task's branch is at.
/// One record is kept: a new one replaces it. Nothing is sent anywhere.
#[tauri::command]
pub async fn attach_task_review_record(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    commit: String,
    text: String,
) -> Result<ReviewRecord, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    attach(&state, task_uuid, &commit, &text).await
}

async fn attach(
    state: &crate::AppState,
    task_id: Uuid,
    commit: &str,
    text: &str,
) -> Result<ReviewRecord, String> {
    let text = validate(text)?;
    let dir = resolve_repository_dir(state, task_id).await?;
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    // A delivery in flight has already read the record it publishes.
    refuse_while_owned(state, task_id)?;
    let task = state.task.tasks.read().await.get(&task_id).cloned().ok_or("Task not found")?;
    if description::private_markers(&dir, &task).iter().any(|m| text.contains(m.as_str())) {
        return Err("The review record names a private location, and it is published. Remove it \
                    and attach again."
            .to_string());
    }
    if task_branch_tip_read_only(state, task_id).await?.as_deref() != Some(commit) {
        return Err("The Task's branch is not at the commit this record is for, so nothing was \
                    attached."
            .to_string());
    }
    // An earlier commit's review is not relabelled as this one's.
    if task.review_record.as_ref().is_some_and(|r| r.commit != commit && r.text == text) {
        return Err("This is the record of an earlier commit, unchanged, so it was not attached. \
                    Review this commit and update the record."
            .to_string());
    }
    let record = ReviewRecord {
        commit: commit.to_string(),
        text,
        attached_at: chrono::Utc::now(),
    };
    let amend = |staged: &mut std::collections::HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.review_record = Some(record.clone());
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend)
        .await?
        .ok_or("Task not found")?;
    Ok(record)
}

/// Put the attached record in the description of the Task's pull request, when
/// that pull request's head is the reviewed commit. The rest of the description
/// is kept. Repeating it is safe: the record's section is replaced, not added.
#[tauri::command]
pub async fn publish_task_review_record(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<String, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    publish(&state, task_uuid).await
}

async fn publish(state: &crate::AppState, task_id: Uuid) -> Result<String, String> {
    let dir = resolve_repository_dir(state, task_id).await?;
    // Held until the edit is confirmed, so the record cannot be replaced, no
    // pull request operation can start and the Project cannot be removed.
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    refuse_while_owned(state, task_id)?;
    let task = state.task.tasks.read().await.get(&task_id).cloned().ok_or("Task not found")?;
    let record = task.review_record.as_ref().ok_or("No review record is attached to this Task.")?;
    let pr_url = pr_url_for_task(&task)?;

    let (head, body) = read_description(&dir, &pr_url).await?;
    if head != record.commit {
        return Err(format!(
            "The pull request is at {head}, and the review record is for {}, so the description \
             was not changed.",
            record.commit
        ));
    }
    let updated = record.upsert(&body)?;
    if updated == body {
        return Ok(pr_url);
    }
    if updated.chars().count() > BODY_LIMIT {
        return Err("The description with the review record is too long for GitHub, so it was \
                    not changed."
            .to_string());
    }
    let edited = run_cmd("gh", &["pr", "edit", &pr_url, "--body", &updated], &dir).await;
    // What GitHub holds now decides, not what the command reported.
    let now = read_description(&dir, &pr_url).await;
    let unconfirmed = match now {
        // Exactly one intact section, equal to this record's.
        Ok((head, body)) if head == record.commit => {
            let body = body.replace("\r\n", "\n");
            if record.upsert(&body).is_ok_and(|again| again == body) {
                return Ok(pr_url);
            }
            "Adding it again is safe.".to_string()
        }
        Ok((head, _)) => format!(
            "The pull request moved to {head} during the edit, and the record is for {}. The \
             description may still include it.",
            record.commit
        ),
        Err(e) => format!("{e}. Adding it again is safe."),
    };
    Err(format!(
        "The review record is not confirmed in the pull request description{}. {unconfirmed}",
        edited.err().map(|e| format!(": {e}")).unwrap_or_default()
    ))
}

/// The pull request's head commit and description.
async fn read_description(dir: &str, pr_url: &str) -> Result<(String, String), String> {
    let out = run_cmd("gh", &["pr", "view", pr_url, "--json", "headRefOid,body"], dir)
        .await
        .map_err(|e| format!("could not read the pull request from GitHub: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&out).map_err(|e| format!("could not read gh's answer: {e}"))?;
    let field = |name: &str| {
        json.get(name)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("gh's answer has no {name}"))
    };
    Ok((field("headRefOid")?, field("body")?))
}
