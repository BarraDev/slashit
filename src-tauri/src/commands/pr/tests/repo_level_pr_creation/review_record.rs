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
    assert!(refusal.contains("private location, \"slashit-private\""), "{refusal}");
    assert!(refusal.starts_with("Line 1 "), "{refusal}");
    assert_eq!(attached(&app, id).map(|r| r.commit), Some(earlier));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_repository_path_containing_a_newline_is_refused() {
    let mut repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let renamed = repo.checkout.with_file_name("private\ncheckout");
    std::fs::rename(&repo.checkout, &renamed).expect("rename checkout");
    repo.checkout = renamed;
    let (app, id, _tmp) = seeded(&repo).await;

    let path = repo.checkout.to_str().unwrap();
    let text = complete().replacen("stated", &format!("stated\nsee {path} for more"), 1);
    let refusal = attach_task_review_record(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        tip,
        text,
    )
    .await
    .expect_err("private location");
    assert!(refusal.starts_with("Line 2 "), "{refusal}");
    assert!(refusal.contains(&format!("private location, \"{path}\"")), "{refusal}");
    assert!(attached(&app, id).is_none());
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
    /// What `gh pr create` was given as its description.
    body: String,
    /// The log of every argument `gh` was given.
    log: String,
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

/// What reading the pull request back answers.
fn view_answer(head: &str, body: &str) -> String {
    serde_json::json!({ "headRefOid": head, "body": body }).to_string()
}

/// [`created`], with `prepare` free to leave anything where the record is kept.
async fn created_with(prepare: impl FnOnce(&crate::AppState, Uuid, &str)) -> Created {
    created_reading_back(prepare, |_| None).await
}

/// [`created_with`], where `read_back` is GitHub's answer when the pull request
/// is read back. `None` leaves it unreadable.
async fn created_reading_back(
    prepare: impl FnOnce(&crate::AppState, Uuid, &str),
    read_back: impl FnOnce(&str) -> Option<String>,
) -> Created {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let views = tempfile::tempdir().expect("tempdir");
    let view = views.path().join("view.json");
    if let Some(answer) = read_back(&tip) {
        std::fs::write(&view, answer).unwrap();
    }
    let mock = MockGh::setup_answering(
        URL,
        r#"{"state":"OPEN"}"#,
        &[(
            format!("pr view {URL} --json headRefOid,body"),
            format!("cat '{}'", view.display()),
        )],
    );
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
    // A file, removed once `gh` is done: not an argument and not a pipe.
    let mut args = log.lines().skip_while(|line| *line != "--body-file").skip(1);
    let body_file = args.next().expect("a body file");
    assert!(body_file != "-" && !Path::new(body_file).exists(), "{log}");
    Created { tip, body: mock.read_body(), log, notices }
}

/// The body a new pull request is given for a record of `tip`.
fn body_with_record(tip: &str) -> String {
    format!(
        "Adds the feature.\n\n## Async-safety review record\n\nReviewed commit: {tip}\n\nThis \
         record is evidence. It is not an approval, and does not by itself show an \
         independent review.\n\n```text\n{}\n```",
        complete()
    )
}

/// A new pull request for a branch with a record, read back as `read_back`
/// answers for the published commit.
async fn created_and_read_back(read_back: impl FnOnce(&str) -> Option<String>) -> Created {
    created_reading_back(|state, id, tip| store(state, id, &record_for(tip)), read_back).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_pull_request_carries_the_record_of_the_published_commit() {
    let plain = created(|_| None).await;
    assert_eq!(plain.body, "Adds the feature.");
    assert!(plain.notices.is_empty(), "{:?}", plain.notices);
    let with = created_and_read_back(|tip| {
        Some(view_answer(tip, &body_with_record(tip).replace('\n', "\r\n")))
    })
    .await;
    assert_eq!(with.body, body_with_record(&with.tip));
    assert!(with.notices.is_empty(), "{:?}", with.notices);
}

/// A pull request URL alone does not show that the record arrived, for example
/// when another creator opened it while this request failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_read_back_without_the_section_or_head_is_not_taken_as_confirmed() {
    let missing = created_and_read_back(|tip| Some(view_answer(tip, "Adds the feature."))).await;
    let other = "b".repeat(40);
    let moved =
        created_and_read_back(|tip| Some(view_answer(&other, &body_with_record(tip)))).await;
    let unread = created_and_read_back(|_| None).await;

    for (result, expected) in [
        (missing, "Add it by hand"),
        (moved, "do not add it unless the head is"),
        (unread, "could not be read back"),
    ] {
        let [notice] = result.notices.as_slice() else {
            panic!("one notice: {:?}", result.notices);
        };
        assert!(notice.contains(expected) && notice.contains(&result.tip), "{notice}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_another_commit_is_left_out_not_offered_and_blocks_nothing() {
    let other = "a".repeat(40);
    let result = created(|_| Some(record_for(&other))).await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains(&other) && notice.contains(&result.tip), "{notice}");
    assert!(notice.contains("Do not add it"), "{notice}");
}

/// Longer in bytes than one argument of `gh` can be, and within GitHub's
/// limit in characters: it arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_multibyte_record_within_githubs_character_limit_is_sent_whole() {
    let text = "\u{1F512}".repeat(40_000);
    let stored = text.clone();
    let result = created_with(move |state, id, tip| {
        store(state, id, &ReviewRecord { text: stored, ..record_for(tip) });
    })
    .await;
    assert!(result.body.len() > 131_072 && result.body.contains(&text));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_over_githubs_character_limit_is_left_out_and_blocks_nothing() {
    let result = created_reading_back(
        |state, id, tip| {
            let text = "\u{e9}".repeat(65_536);
            store(state, id, &ReviewRecord { text, ..record_for(tip) });
        },
        |tip| Some(view_answer(tip, "Adds the feature.")),
    )
    .await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains("too large"), "{notice}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_title_and_description_with_quotes_and_non_ascii_text_arrive_unchanged() {
    const TITLE: &str = r#"Corrige "aspas", 'simples' e $HOME `x` \ — ação 🔒"#;
    const BODY: &str = "Diz \"olá\" e 'tchau' com %PATH% ^& \\ — ação 🔒.";
    let result = created_with(|state, id, _| {
        let mut tasks = state.task.tasks.try_write().expect("no one else");
        let task = tasks.get_mut(&id).unwrap();
        task.title = TITLE.to_string();
        task.pr_description = Some(BODY.to_string());
    })
    .await;
    assert!(result.log.contains(&format!("\n--title\n{TITLE}\n")), "{}", result.log);
    assert_eq!(result.body, BODY);
}

/// The record is checked again against the repository it is published from,
/// which may not be the one it was attached against.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_naming_a_private_location_is_not_published() {
    let result = created_reading_back(
        |state, id, tip| {
            let text = complete().replacen("stated", "see slashit-private/notes", 1);
            store(state, id, &ReviewRecord { text, ..record_for(tip) });
        },
        |tip| Some(view_answer(tip, "Adds the feature.")),
    )
    .await;
    assert_eq!(result.body, "Adds the feature.");
    let [notice] = result.notices.as_slice() else {
        panic!("one notice: {:?}", result.notices);
    };
    assert!(notice.contains("do not add it as it is"), "{notice}");
    assert!(!notice.contains("slashit-private"), "{notice}");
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
    assert!(notice.contains(URL), "{notice}");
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

/// What the panel copies, pasted below an existing description with the line
/// endings GitHub's editor saves.
#[tokio::test(flavor = "multi_thread")]
async fn a_pasted_section_reads_back_as_confirmed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    store(&state, id, &record_for(&tip));
    let section = get_task_review_record(app.state(), id.to_string())
        .await
        .expect("status")
        .section
        .expect("a section to copy");
    let body = format!("Written by hand.\n\n{section}\n").replace('\n', "\r\n");
    let views = tempfile::tempdir().expect("tempdir");
    let view = views.path().join("view.json");
    std::fs::write(&view, view_answer(&tip, &body)).unwrap();
    let mock = mock_with_existing_pr(vec![(
        format!("pr view {URL} --json headRefOid,body"),
        format!("cat '{}'", view.display()),
    )]);
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());

    create_pr_inner(&state, &id.to_string()).await.expect("link");

    assert!(mock.read_log().contains("headRefOid,body"), "read back");
    let notices = omitted_notices(&sink);
    assert!(notices.is_empty(), "{notices:?}");
}

/// `gh` listing [`URL`] as the branch's open pull request, with `answers`.
fn mock_with_existing_pr(mut answers: Vec<(String, String)>) -> MockGh {
    let listed = format!(
        r#"[{{"url":"{URL}","headRefName":"task-branch","isCrossRepository":false}}]"#
    );
    answers.push((
        "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository"
            .to_string(),
        format!("printf '%s' '{listed}'"),
    ));
    MockGh::setup_answering(URL, r#"{"state":"OPEN"}"#, &answers)
}

/// The read-back waits on GitHub, so the link must not wait behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_read_back_does_not_delay_the_pull_request_link() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let gate = tempfile::tempdir().expect("tempdir");
    let (reading, release) = (gate.path().join("reading"), gate.path().join("release"));
    let _mock = MockGh::setup_answering(
        URL,
        r#"{"state":"OPEN"}"#,
        &[(
            format!("pr view {URL} --json headRefOid,body"),
            format!(
                "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf '{{}}'",
                reading.display(),
                release.display()
            ),
        )],
    );
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    store(&state, id, &record_for(&tip));

    let id_text = id.to_string();
    let watch = async {
        while !reading.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let linked = task_of(&app, id).await.pr_url;
        std::fs::write(&release, "").unwrap();
        linked
    };
    let (created, linked) = tokio::join!(create_pr_inner(&state, &id_text), watch);

    assert_eq!(created.expect("create"), URL);
    assert_eq!(linked.as_deref(), Some(URL), "linked while the read-back was waiting");
}

/// The push lands and a later step of the same delivery fails: here the
/// remote cannot be read again, because its `post-receive` hook moved it away.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_after_the_push_landed_still_reports_the_missing_record() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let tip = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    crate::test_helpers::write_executable(
        &repo.remote.join("hooks").join("post-receive"),
        &format!("#!/bin/sh\nmv '{0}' '{0}.gone'\n", repo.remote.display()),
    );
    let _mock = mock_with_existing_pr(Vec::new());
    let (app, id, _tmp) = seeded(&repo).await;
    let state = app.state::<crate::AppState>();
    crate::lifecycle::record(&state.task.tasks, &state.storage, id, &|staged| {
        let task = staged.get_mut(&id).expect("task");
        task.status = TaskStatus::HumanReview;
        task.human_review.approve(Some(tip.clone()), chrono::Utc::now());
    })
    .await
    .expect("approve");
    store(&state, id, &record_for(&tip));
    let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
    state.set_event_sink(sink.clone());

    create_pr_inner(&state, &id.to_string()).await.expect_err("the remote is gone");

    assert!(repo.remote.with_extension("git.gone").exists(), "the push landed");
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
