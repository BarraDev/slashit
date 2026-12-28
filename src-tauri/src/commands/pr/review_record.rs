// SPDX-License-Identifier: MPL-2.0
//! Attaching a review record to a Task's exact commit, and putting it in that
//! commit's pull request description. See [`crate::domain::review_record`].
//!
//! A new pull request includes the record when it is for the commit being
//! published. The description of a pull request that already exists is never
//! edited: GitHub offers no conditional update, so an edit could overwrite a
//! concurrent one. The person is told instead. Nothing here reads or writes the Human Review record.

use super::*;
use crate::domain::review_record::{validate, ReviewRecord};

/// GitHub's limit for a pull request description.
const BODY_LIMIT: usize = 65_536;

/// Told to the person when this request leaves a record out of a pull request.
const OMITTED_EVENT: &str = "pr-review-record-omitted";

/// The new pull request's description with the record, or why it is left out.
pub(super) fn add_to_new_body(record: &ReviewRecord, body: &str) -> Result<String, String> {
    let updated = record.append_to(body);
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

/// Say that a pull request which already existed was not given the Task's
/// record. Silent when the Task has none.
pub(super) fn report_existing(state: &crate::AppState, task_id: Uuid, pr_url: &str) {
    use crate::events::EventSinkExt;
    let reason = match load(state, task_id) {
        Ok(None) => return,
        Ok(Some(record)) => format!(
            "The async-safety review record attached for commit {} was not added by this \
             request. If the description does not already carry it, add it by hand.",
            record.commit
        ),
        Err(e) => format!("The async-safety review record was not added: {e}"),
    };
    let message =
        format!("{pr_url} already existed, so its description was not changed. {reason}");
    eprintln!("[pr] {message}");
    state.events().emit(OMITTED_EVENT, &message);
}

/// The stored record. One that cannot be read is never overwritten, since a
/// newer version may have written it, so the refusal says how to replace it.
fn load(state: &crate::AppState, task_id: Uuid) -> Result<Option<ReviewRecord>, String> {
    state.storage.load_review_record(task_id).map_err(|e| {
        format!(
            "{e:#}. The file was left as it is. To attach a new record, move or delete that file, \
             then reopen the Task."
        )
    })
}

fn refuse_while_owned(state: &crate::AppState, task_id: Uuid) -> Result<(), String> {
    if state.executor.get().is_some_and(|e| e.pr_helper_owns(task_id)) {
        return Err("A pull request operation for this Task is in progress, so the review record \
                    was not attached. Wait for it to finish, then try again."
            .to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReviewRecordStatus {
    /// The commit the Task's branch is at now.
    pub tip: Option<String>,
    /// Why the tip could not be read, which is not the same as having none.
    pub tip_error: Option<String>,
    pub record: Option<ReviewRecord>,
}

/// The Task's record and the branch tip it would have to be for. Reads only.
#[tauri::command]
pub async fn get_task_review_record(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<ReviewRecordStatus, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    status(&state, task_uuid).await
}

async fn status(state: &crate::AppState, task_id: Uuid) -> Result<ReviewRecordStatus, String> {
    if !state.task.tasks.read().await.contains_key(&task_id) {
        return Err("Task not found".to_string());
    }
    let record = load(state, task_id)?;
    let (tip, tip_error) = match task_branch_tip_read_only(state, task_id).await {
        Ok(tip) => (tip, None),
        Err(e) => (None, Some(e)),
    };
    Ok(ReviewRecordStatus { tip, tip_error, record })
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
    let previous = load(state, task_id)?;
    if previous.is_some_and(|r| r.commit != commit && r.text == text) {
        return Err("This is the record of an earlier commit, unchanged, so it was not attached. \
                    Review this commit and update the record."
            .to_string());
    }
    let record = ReviewRecord {
        commit: commit.to_string(),
        text,
        attached_at: chrono::Utc::now(),
    };
    state.storage.save_review_record(task_id, &record).map_err(|e| format!("{e:#}"))?;
    Ok(record)
}
