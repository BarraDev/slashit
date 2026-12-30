// SPDX-License-Identifier: MPL-2.0
//! The board this build writes, read and written back by the previous release.
//!
//! The review-plan types below are that release's, copied field by field. Every
//! other type a board holds is unchanged since, so the current one stands for it.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::storage::{ProjectTasksFile, Storage};
use super::task_board_schema_tests::full_task;
use crate::domain::task::{
    FixEffect, FixedContent, PrReviewApplyResult, PrReviewComment, PrReviewDecision, ReviewFixResidue,
    Task,
};

type Time = chrono::DateTime<chrono::Utc>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousPlan {
    generated_at: Time,
    pr_url: String,
    review_decision: Option<String>,
    comments: Vec<PrReviewComment>,
    items: Vec<PreviousItem>,
    raw_plan: String,
    #[serde(default)]
    last_apply: Option<PrReviewApplyResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fixed_content: Vec<FixedContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analyzed_head_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analyzed_worktree_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analyzed_worktree_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analyzed_at: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analyzed_pr_state: Option<String>,
    #[serde(default)]
    human_edit_revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousItem {
    #[serde(default)]
    comment_id: Option<u64>,
    summary: String,
    decision: PrReviewDecision,
    reasoning: String,
    proposed_change: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proposed_change_override: Option<String>,
    #[serde(default)]
    approved: bool,
    #[serde(default)]
    user_note: String,
    #[serde(default)]
    fix_done: bool,
    #[serde(default)]
    fix_uncommitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_effect: Option<FixEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fix_test_evidence: Option<crate::domain::pr_reply_stage::FixTestEvidence>,
    #[serde(default)]
    reply_posted: bool,
    #[serde(default)]
    reply_uncertain: bool,
    #[serde(default)]
    last_agent_summary: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    pr_reply_text: Option<String>,
    #[serde(default)]
    reply_comment_id: Option<u64>,
}

/// The tasks of `board` as the previous release has them in memory, or its
/// refusal of the board. None of the facts it does not know is set in them.
pub(crate) fn previous_release_reads(board: &str) -> Result<Vec<Task>, String> {
    let mut value: toml::Value = toml::from_str(board).map_err(|e| e.to_string())?;
    for task in value["tasks"].as_array_mut().unwrap() {
        if let Some(plan) = task.get_mut("pr_review_plan") {
            let read: PreviousPlan =
                plan.clone().try_into().map_err(|e: toml::de::Error| e.to_string())?;
            *plan = toml::Value::try_from(read).unwrap();
        }
    }
    let file: ProjectTasksFile = value.try_into().map_err(|e: toml::de::Error| e.to_string())?;
    Ok(file.tasks)
}

/// `tasks` as the previous release writes them.
pub(crate) fn previous_release_writes(tasks: Vec<Task>) -> String {
    let board = toml::to_string_pretty(&ProjectTasksFile { version: 1, tasks }).unwrap();
    previous_release_reads(&board).expect("the previous release knows every key it writes");
    board
}

fn storage() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let storage = Storage::with_paths(super::paths::AppPaths::with_roots(
        root.join("config"),
        root.join("data"),
        root.join("cache"),
        root.join("runtime"),
    ));
    (dir, storage)
}

fn saved(storage: &Storage, task: &Task) -> String {
    storage.save_project_tasks(task.project_id, std::slice::from_ref(task)).unwrap();
    std::fs::read_to_string(&storage.tasks_board_files(task.project_id)[0]).unwrap()
}

fn loaded(storage: &Storage, project: Uuid) -> Task {
    storage.load_project_tasks(project).unwrap().remove(0)
}

fn json(task: &Task) -> serde_json::Value {
    serde_json::to_value(task).unwrap()
}

/// A task that sets every field, with the held commits as a load leaves them:
/// the plan names each commit an item names.
fn held_task() -> Task {
    let mut task = full_task(Uuid::new_v4());
    let plan = task.pr_review_plan.as_mut().unwrap();
    assert!(plan.items.iter().any(|i| i.fix_commit_recovered && i.fix_unproven_on_pr));
    plan.recovered_commits = plan.held_recovered_commits();
    assert!(plan.recovered_commits.len() > 1);
    assert!(task.branch_name.is_some() && task.review_fix_residue.is_some());
    task
}

#[test]
fn the_previous_release_reads_the_board_and_a_return_restores_every_fact() {
    let (_dir, storage) = storage();
    for own_residue in [true, false] {
        let mut task = held_task();
        if !own_residue {
            task.review_fix_residue = None;
        }
        let board = saved(&storage, &task);
        assert_eq!(json(&loaded(&storage, task.project_id)), json(&task), "a plain restart");

        let previous = previous_release_reads(&board).expect("the previous release reads it");
        let stands = previous[0].review_fix_residue_refusal().expect("it refuses to act");
        for commit in &task.pr_review_plan.as_ref().unwrap().recovered_commits {
            assert!(stands.contains(commit), "{stands}");
        }
        if let Some(own) = &task.review_fix_residue {
            assert!(stands.contains(&own.reason), "the diagnosis stays readable: {stands}");
        }
        let hold = previous[0].review_fix_residue.as_ref().unwrap();
        assert!(!hold.apply_scope && !hold.awaiting_commit && !hold.commit_authorized, "{hold:?}");
        // The previous release resolves only a record of the Task's own branch.
        assert!(hold.branch.contains(' ') && hold.branch.contains(':'), "no branch: {hold:?}");
        assert_eq!(json(&previous[0])["human_review"], json(&task)["human_review"]);

        let path = &storage.tasks_board_files(task.project_id)[0];
        std::fs::write(path, previous_release_writes(previous)).unwrap();
        assert_eq!(json(&loaded(&storage, task.project_id)), json(&task), "after the rollback");
    }
}

/// A Task that records no branch now may record one later, so it is held as well.
#[test]
fn a_task_without_a_branch_is_held_too() {
    let (_dir, storage) = storage();
    let mut task = held_task();
    task.branch_name = None;
    let previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    assert!(previous[0].review_fix_residue_refusal().is_some_and(|r| r.contains("Publish to PR")));
    assert_eq!(json(&loaded(&storage, task.project_id)), json(&task));
}

/// The previous release analyzes the comments again. The protective record is
/// gone, or replaced, only where the board was changed by hand or a development
/// build wrote a record that could be resolved.
#[test]
fn the_hold_survives_what_the_previous_release_does_to_the_plan() {
    let (_dir, storage) = storage();
    let task = held_task();
    let held = task.pr_review_plan.as_ref().unwrap().recovered_commits.clone();
    let path = storage.tasks_board_files(task.project_id).remove(0);
    let newer = ReviewFixResidue { attempt_id: Uuid::new_v4(), ..task.review_fix_residue.clone().unwrap() };
    for (after, expected) in [(None, None), (Some(newer.clone()), Some(newer))] {
        let mut previous = previous_release_reads(&saved(&storage, &task)).unwrap();
        previous[0].review_fix_residue = after;
        previous[0].pr_review_plan.as_mut().unwrap().items.clear();
        std::fs::write(&path, previous_release_writes(previous)).unwrap();

        let back = loaded(&storage, task.project_id);
        assert_eq!(back.pr_review_plan.as_ref().unwrap().recovered_commits, held);
        assert_eq!(back.review_fix_residue, expected);
        assert_eq!(back.pr_reply_records, task.pr_reply_records, "no carrier reaches memory");
        std::fs::remove_file(&path).unwrap();
    }
}

/// A fact about a commit is not given to an item that names another one, nor kept
/// for a fix the previous release has since proved delivered.
#[test]
fn a_fact_returns_only_to_the_fix_it_was_about() {
    let (_dir, storage) = storage();
    let task = held_task();
    let path = storage.tasks_board_files(task.project_id).remove(0);
    let board = saved(&storage, &task);
    let edits: [fn(&mut crate::domain::task::PrReviewItem); 2] =
        [|i| i.fix_commit = Some("f".repeat(40)), |i| i.fix_uncommitted = false];
    for (edit, recovered) in edits.into_iter().zip([false, true]) {
        let mut previous = previous_release_reads(&board).unwrap();
        let items = &mut previous[0].pr_review_plan.as_mut().unwrap().items;
        items.iter_mut().for_each(edit);
        std::fs::write(&path, previous_release_writes(previous)).unwrap();
        let plan = loaded(&storage, task.project_id).pr_review_plan.unwrap();
        assert!(plan.items.iter().all(|i| !i.fix_unproven_on_pr), "{plan:?}");
        assert_eq!(plan.items.iter().any(|i| i.fix_commit_recovered), recovered, "{plan:?}");
    }
}

/// The findings describe the analysis that read them, not one made since.
#[test]
fn findings_do_not_follow_an_analysis_the_previous_release_made() {
    let (_dir, storage) = storage();
    let task = held_task();
    let mut previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    previous[0].pr_review_plan.as_mut().unwrap().generated_at += chrono::Duration::seconds(1);
    let path = storage.tasks_board_files(task.project_id).remove(0);
    std::fs::write(path, previous_release_writes(previous)).unwrap();
    assert!(loaded(&storage, task.project_id).pr_review_plan.unwrap().findings.is_empty());
}

#[test]
fn a_fact_that_holds_nothing_back_leaves_no_protective_record() {
    let (_dir, storage) = storage();
    let mut task = held_task();
    task.review_fix_residue = None;
    let plan = task.pr_review_plan.as_mut().unwrap();
    plan.recovered_commits.clear();
    plan.items.iter_mut().for_each(|i| i.fix_commit_recovered = false);
    let previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    assert!(previous[0].review_fix_residue.is_none());
    assert_eq!(json(&loaded(&storage, task.project_id)), json(&task));

    // Nothing to carry at all: the board is what the previous release writes itself.
    let plan = task.pr_review_plan.as_mut().unwrap();
    plan.findings.clear();
    plan.items.iter_mut().for_each(|i| {
        i.fix_unproven_on_pr = false;
        i.fix_commit_off_branch = false;
    });
    let previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    assert_eq!(json(&previous[0]), json(&task));
}

/// A held commit the branch was found to have lost still blocks the previous release:
/// the branch can be put back on it while only that release runs. A development build
/// wrote such a commit without the block; its board loads and is blocked at the next save.
#[test]
fn a_commit_the_branch_lost_still_blocks_the_previous_release() {
    let (_dir, storage) = storage();
    let mut task = held_task();
    task.review_fix_residue = None;
    let plan = task.pr_review_plan.as_mut().unwrap();
    plan.items.iter_mut().for_each(|i| i.fix_commit_off_branch = i.fix_commit.is_some());
    let held = plan.recovered_commits.clone();
    let mut previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    let refusal = previous[0].review_fix_residue_refusal().expect("it refuses to act");
    assert!(held.iter().all(|commit| refusal.contains(commit)), "{refusal}");

    previous[0].review_fix_residue = None;
    let carrier = &mut previous[0].pr_reply_records.last_mut().unwrap().repository;
    let mut carried: serde_json::Value = serde_json::from_str(carrier).unwrap();
    carried["off_branch_commits"] = serde_json::json!(held);
    *carrier = carried.to_string();
    let path = storage.tasks_board_files(task.project_id).remove(0);
    std::fs::write(&path, previous_release_writes(previous)).unwrap();
    let read = loaded(&storage, task.project_id);
    assert_eq!(json(&read), json(&task));
    let previous = previous_release_reads(&saved(&storage, &read)).unwrap();
    assert!(previous[0].review_fix_residue_refusal().is_some());
}

/// Builds made before this form wrote the facts under their own names.
#[test]
fn a_board_with_the_facts_under_their_own_names_loads_and_is_rewritten() {
    let (_dir, storage) = storage();
    let task = held_task();
    let path = storage.tasks_board_files(task.project_id).remove(0);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let direct = ProjectTasksFile { version: 1, tasks: vec![task.clone()] };
    let board = toml::to_string_pretty(&direct).unwrap();
    let refused = previous_release_reads(&board).unwrap_err();
    assert!(refused.contains("unknown field"), "the previous release refuses it: {refused}");
    std::fs::write(&path, board).unwrap();

    let read = loaded(&storage, task.project_id);
    assert_eq!(json(&read), json(&task));
    previous_release_reads(&saved(&storage, &read)).expect("a save makes it readable");
}

#[test]
fn an_unreadable_carrier_refuses_the_board_and_keeps_the_file() {
    let (_dir, storage) = storage();
    let task = held_task();
    let path = storage.tasks_board_files(task.project_id).remove(0);
    let mut previous = previous_release_reads(&saved(&storage, &task)).unwrap();
    previous[0].pr_reply_records.last_mut().unwrap().repository = "{".into();
    let damaged = previous_release_writes(previous);
    std::fs::write(&path, &damaged).unwrap();

    let error = storage.load_project_tasks(task.project_id).unwrap_err();
    assert!(format!("{error:#}").contains("attribution"), "{error:#}");
    storage.save_project_tasks(task.project_id, &[task]).unwrap_err();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged);
}
