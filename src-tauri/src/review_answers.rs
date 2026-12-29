// SPDX-License-Identifier: MPL-2.0
//! Which decisions of a Task's PR review plan are a person's answer to a
//! question the analysis asked.
//!
//! Kept in a file of its own, not on the board: earlier builds refuse a board
//! holding a field they do not declare, and they never read this file. An entry
//! counts only while the item's comment text and decision are the ones that
//! were answered, so a plan an earlier build analyzed or decided again is not
//! marked by a stale entry. Without the file an answer stays saved as the
//! item's decision; it can no longer be changed, and re-analysis may replace it.

use std::io::ErrorKind;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::paths::AppPaths;
use crate::domain::task::{PrReviewDecision, PrReviewPlan};

#[derive(Default, Serialize, Deserialize)]
struct Answers {
    #[serde(default)]
    answers: Vec<Answer>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Answer {
    comment_id: u64,
    fingerprint: String,
    decision: PrReviewDecision,
}

fn file(paths: &AppPaths, task_id: Uuid) -> PathBuf {
    paths.pr_question_answers_dir().join(format!("{task_id}.toml"))
}

/// Marks the items of `plan` that the Task's record says a person answered,
/// and no others.
pub(crate) fn mark(paths: &AppPaths, task_id: Uuid, plan: &mut PrReviewPlan) -> Result<(), String> {
    let path = file(paths, task_id);
    let failed = |e: String| format!("Could not read {}: {e}", path.display());
    let recorded: Answers = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|e| failed(e.to_string()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => Answers::default(),
        Err(e) => return Err(failed(e.to_string())),
    };
    let marks: Vec<bool> = plan
        .items
        .iter()
        .map(|item| {
            answer(plan, item.comment_id, &item.decision)
                .is_some_and(|current| recorded.answers.contains(&current))
        })
        .collect();
    for (item, marked) in plan.items.iter_mut().zip(marks) {
        item.question_answered = marked;
    }
    Ok(())
}

/// Replaces the Task's record with the items of `plan` marked as answered.
pub(crate) fn record(paths: &AppPaths, task_id: Uuid, plan: &PrReviewPlan) -> Result<(), String> {
    let path = file(paths, task_id);
    let answers: Vec<Answer> = plan
        .items
        .iter()
        .filter(|item| item.question_answered)
        .filter_map(|item| answer(plan, item.comment_id, &item.decision))
        .collect();
    if answers.is_empty() && !path.exists() {
        return Ok(());
    }
    let failed = |e: String| format!("Could not write {}: {e}", path.display());
    let text = toml::to_string(&Answers { answers }).map_err(|e| failed(e.to_string()))?;
    slashit_durable_fs::write_atomic(&path, text.as_bytes(), slashit_durable_fs::Permissions::OwnerOnly)
        .map(drop)
        .map_err(|e| failed(e.into_io().to_string()))
}

fn answer(plan: &PrReviewPlan, comment_id: Option<u64>, decision: &PrReviewDecision) -> Option<Answer> {
    let comment_id = comment_id?;
    Some(Answer {
        comment_id,
        fingerprint: plan.comment_for(comment_id)?.fingerprint(),
        decision: decision.clone(),
    })
}
