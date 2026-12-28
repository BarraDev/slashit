//! Attaching a review record to an exact commit, and its way into a new pull
//! request's description.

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

fn attached(app: &tauri::App<tauri::test::MockRuntime>, id: Uuid) -> Option<ReviewRecord> {
    let state = app.state::<crate::AppState>();
    state.storage.load_review_record(id).expect("readable record")
}

fn store(state: &crate::AppState, id: Uuid, record: &ReviewRecord) {
    state.storage.save_review_record(id, record).expect("save record");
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
    assert!(attached(&app, id).is_none());

    attach(tip.clone(), complete()).await.expect("attach");
    let after = task_of(&app, id).await;
    assert_eq!(attached(&app, id).map(|r| r.commit), Some(tip.clone()));
    assert_eq!(after.description, before.description);
    assert_eq!(after.pr_description, before.pr_description);
    assert_eq!(after.human_review, before.human_review);
    assert_eq!(after.status, before.status);
}

/// A release without this feature refuses a board with a key it does not know,
/// so attaching a record must leave the board file exactly as it was.
#[tokio::test(flavor = "multi_thread")]
async fn attaching_a_record_leaves_the_task_board_readable_after_a_rollback() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    let task = task_of(&app, id).await;
    state
        .storage
        .save_project_tasks(task.project_id, std::slice::from_ref(&task))
        .expect("save board");
    let files = state.storage.tasks_board_files(task.project_id);
    let board = files.iter().find(|f| f.is_file()).expect("board file");
    let before = std::fs::read(board).unwrap();

    attach_task_review_record(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        tip,
        complete(),
    )
    .await
    .expect("attach");

    assert!(attached(&app, id).is_some());
    assert_eq!(std::fs::read(board).unwrap(), before);
    let saved = task_of(&app, id).await;
    state
        .storage
        .save_project_tasks(saved.project_id, std::slice::from_ref(&saved))
        .expect("save board again");
    let text = std::fs::read_to_string(board).unwrap();
    assert!(!text.contains("review_record") && !text.contains("Verdict:"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_commits_record_is_not_relabelled_and_private_locations_are_refused() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    let earlier = "a".repeat(40);
    store(&state, id, &record_for(&earlier));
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
    assert_eq!(attached(&app, id).map(|r| r.commit), Some(earlier));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owned_task_takes_no_record() {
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

    let refusal = attach_task_review_record(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        tip,
        complete(),
    )
    .await
    .expect_err("owned");
    assert!(refusal.contains("in progress"), "{refusal}");
    assert!(attached(&app, id).is_none());
}

/// What one pull request creation submitted and reported.
struct Created {
    tip: String,
    /// The value `gh pr create` was given for `--body`.
    body: String,
    notices: Vec<String>,
}

fn omitted_notices(sink: &crate::events::RecordingEventSink) -> Vec<String> {
    sink.recorded()
        .iter()
        .filter(|(event, _)| event == "pr-review-record-omitted")
        .filter_map(|(_, message)| message.as_str().map(str::to_string))
        .collect()
}

/// Open a pull request, with `record` deciding what is attached given the
/// published commit.
async fn created(record: impl FnOnce(&str) -> Option<ReviewRecord>) -> Created {
    created_with(|state, id, tip| {
        if let Some(record) = record(tip) {
            store(state, id, &record);
        }
    })
    .await
}

/// [`created`], with `prepare` free to leave anything where the record is kept.
async fn created_with(prepare: impl FnOnce(&crate::AppState, Uuid, &str)) -> Created {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(URL, r#"{"state":"OPEN"}"#);
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    state.task.tasks.write().await.get_mut(&id).unwrap().pr_description =
        Some("Adds the feature.".to_string());
    prepare(&state, id, &tip);
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());
    create_pr_inner(&state, &id.to_string()).await.expect("create");
    let notices = omitted_notices(&sink);
    let log = mock.read_log();
    let (_, rest) = log.split_once("\npr\ncreate\n").expect("pr create");
    let (_, rest) = rest.split_once("\n--body\n").expect("--body");
    let (body, _) = rest.split_once("\n--head\n").expect("--head");
    Created { tip, body: body.to_string(), notices }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_pull_request_carries_the_record_of_the_published_commit() {
    let plain = created(|_| None).await;
    assert_eq!(plain.body, "Adds the feature.");
    let with = created(|tip| Some(record_for(tip))).await;
    let expected = format!(
        "Adds the feature.\n\n## Async-safety review record\n\nReviewed commit: {}\n\nThis \
         record is evidence. It is not an approval, and does not by itself show an \
         independent review.\n\n```text\n{}\n```",
        with.tip,
        complete()
    );
    assert_eq!(with.body, expected);
    assert!(with.notices.is_empty(), "{:?}", with.notices);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_another_commit_is_left_out_reported_and_blocks_nothing() {
    let other = "a".repeat(40);
    let result = created(|_| Some(record_for(&other))).await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains(&other) && notice.contains(&result.tip), "{notice}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_too_long_for_the_new_pull_request_is_left_out_and_reported() {
    let result = created(|tip| {
        Some(ReviewRecord { text: "r".repeat(65_500), ..record_for(tip) })
    })
    .await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains("too long"), "{notice}");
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

/// Leave a record file this build cannot parse.
fn corrupt(state: &crate::AppState, id: Uuid) -> std::path::PathBuf {
    store(state, id, &record_for(&"a".repeat(40)));
    let path = state.storage.paths().review_record_file(id);
    std::fs::write(&path, b"not json").unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_record_blocks_no_pull_request_and_is_reported() {
    let result = created_with(|state, id, _| {
        corrupt(state, id);
    })
    .await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains("Failed to parse review record"), "{notice}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_record_is_not_overwritten_and_the_refusal_says_how_to_recover() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let path = corrupt(&app.state::<crate::AppState>(), id);

    let refusal = attach_task_review_record(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        tip,
        complete(),
    )
    .await
    .expect_err("unreadable record");

    assert!(refusal.contains("move or delete that file"), "{refusal}");
    assert_eq!(std::fs::read(path).unwrap(), b"not json");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_existing_pull_request_is_not_edited_and_the_missing_record_is_reported() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let listed = format!(
        r#"[{{"url":"{URL}","headRefName":"task-branch","isCrossRepository":false}}]"#
    );
    let mock = MockGh::setup_answering(
        URL,
        r#"{"state":"OPEN"}"#,
        &[(
            "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository"
                .to_string(),
            format!("printf '%s' '{listed}'"),
        )],
    );
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    store(&state, id, &record_for(&tip));
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());

    let url = create_pr_inner(&state, &id.to_string()).await.expect("link");

    assert_eq!(url, URL);
    let log = mock.read_log();
    assert!(!log.contains("\npr\ncreate\n") && !log.contains("\npr\nedit\n"), "{log}");
    let notices = omitted_notices(&sink);
    let [notice] = notices.as_slice() else {
        panic!("one notice: {notices:?}");
    };
    assert!(notice.contains(URL) && notice.contains(&tip), "{notice}");
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_task_removes_its_record() {
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    store(&app.state::<crate::AppState>(), id, &record_for(&tip));

    let deleted = crate::commands::task::delete_task(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
    )
    .await
    .expect("delete");

    assert!(deleted);
    assert!(attached(&app, id).is_none());
}
