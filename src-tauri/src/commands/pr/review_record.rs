// SPDX-License-Identifier: MPL-2.0
//! Attaching a review record to a Task's exact commit, and putting it in that
//! commit's pull request description. See [`crate::domain::review_record`].
//!
//! A new pull request includes the record when it is for the commit being
//! published. The description of a pull request that already exists is never
//! edited: GitHub offers no conditional update, so an edit could overwrite a
//! concurrent one. A pull request URL does not show that the record arrived, so
//! the pull request is read back, and the person is told unless it is at the
//! record's commit and carries its section. Nothing here reads or writes the
//! Human Review record.

use super::*;
use crate::domain::review_record::{validate, ReviewRecord};

/// The largest description this attaches a record to: GitHub's limit, in
/// characters.
const BODY_LIMIT: usize = 65_536;

/// Told to the person when a record is not confirmed in a pull request.
const OMITTED_EVENT: &str = "pr-review-record-omitted";

/// The first private location the record names, of the repository it would be
/// published from: the line it starts on, counted from 1, and the text that
/// matched.
fn private_location(record: &ReviewRecord, repo_dir: &str, task: &Task) -> Option<(usize, String)> {
    let markers = description::private_markers(repo_dir, task);
    // Searched as a whole, since a path may itself contain a newline.
    let found = markers.iter().filter_map(|m| record.text.find(m.as_str()).map(|at| (at, m)));
    let (at, marker) = found.min_by_key(|(at, m)| (*at, std::cmp::Reverse(m.len())))?;
    Some((record.text[..at].matches('\n').count() + 1, marker.clone()))
}

/// The new pull request's description with the record, or why it is left out.
/// `repo_dir` is the repository the pull request is opened from.
pub(super) fn add_to_new_body(
    record: &ReviewRecord,
    body: &str,
    repo_dir: &str,
    task: &Task,
) -> Result<String, String> {
    if private_location(record, repo_dir, task).is_some() {
        return Err("it names a private location".to_string());
    }
    let updated = record.append_to(body);
    if updated.chars().count() > BODY_LIMIT {
        return Err("the description with it is too large to send".to_string());
    }
    Ok(updated)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishedBody {
    head_ref_oid: String,
    body: String,
}

async fn read_published(repo_dir: &str, pr_url: &str) -> Result<PublishedBody, String> {
    let args = ["pr", "view", pr_url, "--json", "headRefOid,body"];
    let answer = tokio::time::timeout(COVERAGE_READ_BOUND, run_query("gh", &args, repo_dir))
        .await
        .map_err(|_| "GitHub did not answer in time".to_string())??;
    serde_json::from_str(&answer).map_err(|e| format!("GitHub's answer could not be read: {e}"))
}

/// Tell the person when the pull request is not confirmed to carry the Task's
/// record at the record's commit. Silent when the Task has no record, or when
/// the pull request is read back at that commit with the record's section.
///
/// `pr_url` may also be `#<number>`, for a pull request of `repo_dir`'s
/// repository that the Task has no saved link to.
///
/// `published` is the commit this request put on the branch, when it did, and
/// `left_out` is why a new pull request was not sent the record.
pub(super) async fn report(
    state: &crate::AppState,
    task_id: Uuid,
    repo_dir: &str,
    pr_url: &str,
    published: Option<&str>,
    left_out: Option<String>,
) {
    use crate::events::EventSinkExt;
    let problem = match load(state, task_id) {
        Ok(None) => return,
        Err(e) => format!("its async-safety review record was not added: {e}"),
        Ok(Some(record)) => {
            let found = unconfirmed(state, task_id, repo_dir, pr_url, published, &record).await;
            match (found, left_out) {
                (None, _) => return,
                (Some(problem), Some(reason)) => {
                    format!("{problem} It was left out when opening it: {reason}.")
                }
                (Some(problem), None) => problem,
            }
        }
    };
    let message = format!("For {pr_url}, {problem}");
    eprintln!("[pr] {message}");
    state.events().emit(OMITTED_EVENT, &message);
}

/// Why `record` is not confirmed in the pull request, if it is not. A record is
/// only ever offered for adding by hand to the commit it is about.
async fn unconfirmed(
    state: &crate::AppState,
    task_id: Uuid,
    repo_dir: &str,
    pr_url: &str,
    published: Option<&str>,
    record: &ReviewRecord,
) -> Option<String> {
    let commit = &record.commit;
    if let Some(published) = published.filter(|p| p != commit) {
        return Some(format!(
            "the attached async-safety review record is for commit {commit}, not the published \
             {published}. Do not add it to this pull request; review {published} and attach its \
             record."
        ));
    }
    let found = match read_published(repo_dir, pr_url).await {
        Ok(found) => found,
        Err(e) => {
            return Some(format!(
                "it could not be read back, so it is not known whether it carries the \
                 async-safety review record for commit {commit}: {e}."
            ))
        }
    };
    if found.head_ref_oid != *commit {
        return Some(format!(
            "its head is {}, and the attached async-safety review record is for commit {commit}. \
             The record is not confirmed for that head, so do not add it unless the head is \
             {commit}.",
            found.head_ref_oid
        ));
    }
    if found.body.replace("\r\n", "\n").contains(&record.section()) {
        return None;
    }
    let task = state.task.tasks.read().await.get(&task_id).cloned();
    let advice = match task {
        Some(task) if private_location(record, repo_dir, &task).is_some() => {
            "The record names a private location, so do not add it as it is."
        }
        _ => "Add it by hand: the Task's review record panel copies the section to paste.",
    };
    Some(format!(
        "its description does not carry the async-safety review record for its head {commit}. \
         {advice}"
    ))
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
    /// The record as a pull request description has to carry it, for adding by
    /// hand.
    pub section: Option<String>,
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
    let section = record.as_ref().map(ReviewRecord::section);
    Ok(ReviewRecordStatus { tip, tip_error, record, section })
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
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    // A delivery in flight has already read the record it publishes.
    refuse_while_owned(state, task_id)?;
    let task = state.task.tasks.read().await.get(&task_id).cloned().ok_or("Task not found")?;
    // One resolution, so the privacy check and the commit check are about the
    // same repository even if the Project is relinked meanwhile.
    let dir = resolve_repository_dir(state, task_id).await?;
    let branch = task.branch_name.clone().ok_or("This task has no branch recorded.")?;
    let record = ReviewRecord {
        commit: commit.to_string(),
        text,
        attached_at: chrono::Utc::now(),
    };
    if let Some((line, matched)) = private_location(&record, &dir, &task) {
        return Err(format!(
            "Line {line} of the review record names a private location, \"{matched}\", and the \
             record is published. Remove it and attach again."
        ));
    }
    let tip = branch_tip_read_bounded(&dir, &branch, COVERAGE_READ_BOUND).await?;
    if tip.as_deref() != Some(commit) {
        return Err("The Task's branch is not at the commit this record is for, so nothing was \
                    attached."
            .to_string());
    }
    // An earlier commit's review is not relabelled as this one's.
    let previous = load(state, task_id)?;
    if previous.is_some_and(|r| r.commit != commit && r.text == record.text) {
        return Err("This is the record of an earlier commit, unchanged, so it was not attached. \
                    Review this commit and update the record."
            .to_string());
    }
    state.storage.save_review_record(task_id, &record).map_err(|e| format!("{e:#}"))?;
    Ok(record)
}
