//! Attaching a review record to an exact commit, and its two ways into a pull
//! request description.

use super::*;
use crate::domain::review_record::{ReviewRecord, FIELDS};
use tauri::Manager;

const URL: &str = "https://github.com/testorg/testrepo/pull/99";

fn complete() -> String {
    FIELDS
        .iter()
        .map(|f| match *f {
            "Verdict:" => format!("{f} INCONCLUSIVE"),
            _ => format!("{f} stated"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn record_for(commit: &str) -> ReviewRecord {
    ReviewRecord {
        commit: commit.to_string(),
        text: complete(),
        attached_at: chrono::Utc::now(),
    }
}

async fn seeded(
    repo: &RepoFixture,
) -> (tauri::App<tauri::test::MockRuntime>, Uuid, tempfile::TempDir) {
    let (state, tmp) = build_test_state().await;
    let id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::Done,
    )
    .await;
    let app = tauri::test::mock_app();
    app.manage(state);
    (app, id, tmp)
}

async fn task_of(app: &tauri::App<tauri::test::MockRuntime>, id: Uuid) -> Task {
    let state = app.state::<crate::AppState>();
    let task = state.task.tasks.read().await.get(&id).cloned();
    task.expect("task")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_attaches_only_to_the_branch_commit_and_changes_nothing_else() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let before = task_of(&app, id).await;

    let attach = |commit: String, text: String| {
        attach_task_review_record(
            GuiMutation::untracked(),
            app.state(),
            id.to_string(),
            commit,
            text,
        )
    };
    let other = git(&repo.checkout, &["rev-parse", "main"]);
    attach(other, complete()).await.expect_err("another commit");
    attach(tip.clone(), "Verdict: APPROVE".into())
        .await
        .expect_err("incomplete record");
    assert!(task_of(&app, id).await.review_record.is_none());

    attach(tip.clone(), complete()).await.expect("attach");
    let after = task_of(&app, id).await;
    assert_eq!(
        after.review_record.as_ref().map(|r| r.commit.as_str()),
        Some(tip.as_str())
    );
    assert_eq!(after.description, before.description);
    assert_eq!(after.pr_description, before.pr_description);
    assert_eq!(after.human_review, before.human_review);
    assert_eq!(after.status, before.status);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_commits_record_is_not_relabelled_and_private_locations_are_refused() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    let earlier = "a".repeat(40);
    state.task.tasks.write().await.get_mut(&id).unwrap().review_record =
        Some(record_for(&earlier));
    let attach = |text: String| {
        attach_task_review_record(
            GuiMutation::untracked(),
            app.state(),
            id.to_string(),
            tip.clone(),
            text,
        )
    };

    let refusal = attach(complete()).await.expect_err("unchanged record");
    assert!(refusal.contains("earlier commit"), "{refusal}");
    let private = complete().replacen("stated", "see slashit-private/notes", 1);
    let refusal = attach(private).await.expect_err("private location");
    assert!(refusal.contains("private location"), "{refusal}");
    assert_eq!(
        task_of(&app, id).await.review_record.map(|r| r.commit),
        Some(earlier)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owned_task_takes_no_record_and_publishes_none() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    let executor = crate::test_helpers::attach_test_executor(&state);
    let Ok(_owner) = executor
        .try_begin_pr_helper(id, crate::queue::PrHelperPurpose::Editing)
        .await
    else {
        panic!("the helper is admitted");
    };

    let attached = attach_task_review_record(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        tip,
        complete(),
    )
    .await
    .expect_err("owned");
    let published =
        publish_task_review_record(GuiMutation::untracked(), app.state(), id.to_string())
            .await
            .expect_err("owned");
    for refusal in [attached, published] {
        assert!(refusal.contains("in progress"), "{refusal}");
    }
    assert!(task_of(&app, id).await.review_record.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_too_long_for_the_new_pull_request_is_left_out_and_reported() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(URL, r#"{"state":"OPEN"}"#);
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&id).unwrap();
        task.review_record = Some(record_for(&tip));
        task.pr_description = Some("d".repeat(65_500));
    }

    create_pr_inner(&state, &id.to_string()).await.expect("create");

    assert!(!mock.read_log().contains("Async-safety review record"));
    assert!(sink.recorded().iter().any(|(event, message)| {
        event == "pr-review-record-omitted"
            && message.as_str().is_some_and(|m| m.contains("too long"))
    }));
}

/// Open a pull request with a record for `record_commit`, or for the published
/// commit. Returns that commit, what `gh` was given and the omission notices.
async fn created_body(record_commit: Option<&str>) -> (String, String, Vec<String>) {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(URL, r#"{"state":"OPEN"}"#);
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    state.task.tasks.write().await.get_mut(&id).unwrap().review_record =
        Some(record_for(record_commit.unwrap_or(&tip)));
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());
    create_pr_inner(&state, &id.to_string()).await.expect("create");
    let notices = sink
        .recorded()
        .iter()
        .filter(|(event, _)| event == "pr-review-record-omitted")
        .filter_map(|(_, message)| message.as_str().map(str::to_string))
        .collect();
    (tip, mock.read_log(), notices)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_pull_request_carries_the_record_of_the_published_commit() {
    let (tip, log, notices) = created_body(None).await;
    assert!(notices.is_empty(), "{notices:?}");
    assert!(log.contains("## Async-safety review record"), "{log}");
    assert!(log.contains(&format!("Reviewed commit: {tip}")), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_another_commit_is_left_out_reported_and_blocks_nothing() {
    let other = "a".repeat(40);
    let (tip, log, notices) = created_body(Some(&other)).await;
    assert!(!log.contains("Async-safety review record"), "{log}");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains(&other) && notices[0].contains(&tip), "{notices:?}");
}

/// Publish with a `gh` that never answers the `hung` subcommand.
async fn publish_with_hung_gh(hung: &str) -> String {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let dir = tempfile::tempdir().unwrap();
    let view = serde_json::json!({ "headRefOid": tip, "body": "Original" }).to_string();
    std::fs::write(dir.path().join("view"), view).unwrap();
    let gh = dir.path().join("gh");
    write_executable(
        &gh,
        &format!(
            "#!/bin/sh\ncd '{}'\n[ \"$2\" = {hung} ] && exec sleep 600\ncat view\n",
            dir.path().display()
        ),
    );
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&id).unwrap();
        task.review_record = Some(record_for(&tip));
        task.pr_url = Some(URL.to_string());
    }
    let publication = super::super::super::review_record::publish(
        &state,
        id,
        std::time::Duration::from_secs(3),
    );
    let answer = test_programs::scope(
        [("gh", gh.clone())],
        tokio::time::timeout(std::time::Duration::from_secs(60), publication),
    )
    .await;
    answer.expect("bounded").expect_err("hung gh")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gh_that_never_answers_the_read_ends_the_publication() {
    let refusal = publish_with_hung_gh("view").await;
    assert!(refusal.contains("did not answer"), "{refusal}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gh_that_never_answers_the_edit_is_reported_as_unconfirmed() {
    let refusal = publish_with_hung_gh("edit").await;
    assert!(refusal.contains("not confirmed"), "{refusal}");
    assert!(refusal.contains("did not answer"), "{refusal}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_branch_is_reported_and_not_taken_for_a_moved_one() {
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    state.task.tasks.write().await.get_mut(&id).unwrap().branch_name = None;

    let status = get_task_review_record(app.state(), id.to_string())
        .await
        .expect("status");
    assert_eq!(status.tip, None);
    assert!(status.tip_error.is_some());
}

/// Add the record twice, with a `gh` whose `pr view` answers the original
/// description until `pr edit` ran. With `edit_fails`, the edit changes nothing
/// and reports failure. `head` is the pull request's, or the record's commit;
/// `head_after_edit` is one it advances to while being edited.
async fn publish_twice(
    head: Option<&str>,
    head_after_edit: Option<&str>,
    edit_fails: bool,
) -> (Result<String, String>, Result<String, String>, usize) {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let head = head.unwrap_or(&tip);
    let record = record_for(&tip);
    let dir = tempfile::tempdir().unwrap();
    let view = |head: &str, body: &str| {
        serde_json::json!({ "headRefOid": head, "body": body }).to_string()
    };
    std::fs::write(dir.path().join("view"), view(head, "Original")).unwrap();
    std::fs::write(
        dir.path().join("after"),
        view(
            head_after_edit.unwrap_or(head),
            &record.upsert("Original").unwrap(),
        ),
    )
    .unwrap();
    let edit = if edit_fails { "exit 1" } else { "cp after view" };
    let gh = dir.path().join("gh");
    write_executable(
        &gh,
        &format!(
            "#!/bin/sh\ncd '{}'\ncase \"$1 $2\" in\n  'pr view') cat view ;;\n  'pr edit') echo x >> edits; {edit} ;;\nesac\n",
            dir.path().display()
        ),
    );
    let (app, id, _tmp) = seeded(&repo).await;
    {
        let state = app.state::<crate::AppState>();
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&id).unwrap();
        task.review_record = Some(record);
        task.pr_url = Some(URL.to_string());
    }
    let call =
        || publish_task_review_record(GuiMutation::untracked(), app.state(), id.to_string());
    let (first, second) = test_programs::scope([("gh", gh.clone())], async {
        (call().await, call().await)
    })
    .await;
    let edits = std::fs::read_to_string(dir.path().join("edits"))
        .map(|e| e.lines().count())
        .unwrap_or(0);
    (first, second, edits)
}

#[tokio::test(flavor = "multi_thread")]
async fn adding_the_record_to_a_pull_request_twice_edits_it_once() {
    let result = publish_twice(None, None, false).await;
    assert_eq!(result, (Ok(URL.into()), Ok(URL.into()), 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_at_another_commit_is_not_edited() {
    let (first, _, edits) = publish_twice(Some(&"b".repeat(40)), None, false).await;
    assert!(first.unwrap_err().contains("was not changed"));
    assert_eq!(edits, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_edit_is_not_reported_as_added() {
    let (first, _, _) = publish_twice(None, None, true).await;
    assert!(first.unwrap_err().contains("not confirmed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_head_that_advances_during_the_edit_is_not_reported_as_added() {
    let advanced = "c".repeat(40);
    let (first, second, edits) = publish_twice(None, Some(&advanced), false).await;
    let refusal = first.unwrap_err();
    assert!(refusal.contains("not confirmed"), "{refusal}");
    assert!(refusal.contains(&format!("moved to {advanced}")), "{refusal}");
    assert!(second.unwrap_err().contains("was not changed"));
    assert_eq!(edits, 1);
}
