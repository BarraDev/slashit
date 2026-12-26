use super::*;

// ──────────────────────────────────────────────
// A pending local integration pins a task to the column where its
// recovery panel lives (issue #192). Both `PrCreated` writers keep
// the pin: they record the pull request as the remote fact it is
// and leave the lifecycle status -- and so Needs You, Resume and
// Discard -- exactly where they were.
// ──────────────────────────────────────────────

/// Stamp a pending local integration, and approve the seeded
/// review for exactly the commit it names, through the same
/// staged write a real integration uses.
#[cfg(unix)]
async fn pin_pending_integration(state: &crate::AppState, task_id: Uuid, completes_task: bool) {
    use crate::domain::{IntegrationState, IntegrationStrategy, LocalIntegration};
    let record = LocalIntegration {
        state: IntegrationState::Pending,
        target_branch: "target".to_string(),
        target_old_oid: "0000000000000000000000000000000000000000".to_string(),
        approved_tip: "1111111111111111111111111111111111111111".to_string(),
        result_oid: "2222222222222222222222222222222222222222".to_string(),
        strategy: IntegrationStrategy::FastForward,
        checkout_path: None,
        started_at: chrono::Utc::now(),
        completed_at: None,
        completes_task,
    };
    let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.human_review
                .approve(Some(record.approved_tip.clone()), chrono::Utc::now());
            task.local_integration = Some(record.clone());
        }
    };
    crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
        .await
        .expect("the pinned fixture must persist");
}

/// `link_pr_to_task` on an approved Human Review task a pending
/// local integration pins: the pull request is recorded as the
/// remote fact it is, and every lifecycle fact the recovery panel
/// runs on is left untouched -- the column, the record, the
/// approval history, and Needs You's report of the integration.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_records_metadata_on_a_pinned_review_without_moving_it() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, true).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/12",
    )
    .await
    .expect("a pull request that exists is a fact to record, whatever the pin");

    let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert_eq!(
        after.status, before.status,
        "the recoverable column is not PR link's to leave"
    );
    assert_eq!(
        after.local_integration, before.local_integration,
        "the recovery record must survive unchanged"
    );
    assert_eq!(
        after.human_review, before.human_review,
        "approval and its history are not link's to touch either"
    );
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
        "Needs You must go on reporting what Resume and Discard answer to"
    );
    assert_eq!(
        after.pr_url.as_deref(),
        Some("https://github.com/testorg/testrepo/pull/12"),
        "the remote fact is recorded"
    );
    assert!(
        after.external_refs.iter().any(|r| matches!(r, crate::domain::task::ExternalRef::GithubPr { url, state, .. }
            if url == "https://github.com/testorg/testrepo/pull/12" && state.as_deref() == Some("OPEN"))),
        "with the remote state"
    );
}

/// The same pin on a Done task completed locally: the other
/// column Resume and Discard are offered in. Same contract.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_records_metadata_on_a_pinned_done_without_moving_it() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::Done).await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks
            .get_mut(&task_id)
            .unwrap()
            .record_activity(crate::domain::task::ActivityKind::CompletedLocally {});
    }
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert!(before.completed_locally(), "fixture: completed locally");

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/13",
    )
    .await
    .expect("a pull request that exists is a fact to record, whatever the pin");

    let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert_eq!(
        after.status,
        TaskStatus::Done,
        "the recoverable column holds"
    );
    assert_eq!(after.local_integration, before.local_integration);
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
    );
}

/// The whole Sync Existing PR front door on a pinned task, with
/// only the existing pull request on GitHub to find: discovery
/// answers one `pr list`, the link records the pull request, and
/// no second pull request is opened for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sync_existing_pr_records_a_pinned_task_without_creating_anything() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let url = "https://github.com/testorg/testrepo/pull/21";
    let mock = MockGh::setup_answering(
        url,
        r#"{"state":"OPEN"}"#,
        &[(
            "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository"
                .to_string(),
            format!(r#"printf '%s' '[{{"url":{url:?},"headRefName":"task-branch","isCrossRepository":false}}]'"#),
        ),
        ],
    );
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    let app = tauri::test::mock_app();
    app.manage(state);
    let synced = sync_existing_pr(GuiMutation::untracked(), app.state(), task_id.to_string())
        .await
        .expect("an existing pull request is a fact to sync, whatever the pin")
        .expect("the pull request for the branch is found");

    assert_eq!(
        synced.status, before.status,
        "the recovery column never moved"
    );
    assert_eq!(synced.local_integration, before.local_integration);
    assert_eq!(
        synced.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
    );
    assert_eq!(synced.pr_url.as_deref(), Some(url));
    let log = mock.read_log();
    assert!(
        !log.lines().any(|l| l == "create"),
        "discovery must never open another pull request: {log}"
    );
    assert!(
        log.lines().any(|l| l == "--head"),
        "discovery asked for the branch's pull requests: {log}"
    );
}

/// A branch with no pull request behind it: the pinned task is
/// answered as found-nothing, unchanged.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sync_existing_pr_answers_none_for_a_pinned_task_without_a_pr() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    let app = tauri::test::mock_app();
    app.manage(state);
    let synced = sync_existing_pr(GuiMutation::untracked(), app.state(), task_id.to_string())
        .await
        .expect("asking succeeds");
    assert!(synced.is_none(), "no pull request exists for the branch");

    // Nothing anywhere was written: no pull request, no metadata,
    // and no lifecycle fact moved while nobody was asking.
    let after = app
        .state::<crate::AppState>()
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .unwrap()
        .clone();
    assert_eq!(after.status, before.status);
    assert_eq!(after.pr_url, before.pr_url);
    assert_eq!(after.local_integration, before.local_integration);
    assert_eq!(after.external_refs, before.external_refs);
    assert_eq!(after.error_message, before.error_message);
    assert_eq!(after.updated_at, before.updated_at);
    drop(_tmp);
}

/// The pin never holds a task whose record is integrated or
/// absent: a PR link moves those to PR Created as before.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_still_moves_a_review_without_a_pending_record() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;

    let pinned_but_done = {
        let task_id = seed_task(
            &state,
            "/tmp",
            Some("task-branch2"),
            TaskStatus::HumanReview,
        )
        .await;
        pin_pending_integration(&state, task_id, false).await;
        let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
            if let Some(task) = staged.get_mut(&task_id) {
                task.local_integration
                    .as_mut()
                    .expect("fixture record")
                    .state = crate::domain::IntegrationState::Integrated;
            }
        };
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
            .await
            .expect("fixture must persist");
        task_id
    };
    let still_moved = {
        let task_id = seed_task(
            &state,
            "/tmp",
            Some("task-branch3"),
            TaskStatus::HumanReview,
        )
        .await;
        let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
            if let Some(task) = staged.get_mut(&task_id) {
                task.human_review.approve(None, chrono::Utc::now());
            }
        };
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
            .await
            .expect("fixture must persist");
        task_id
    };

    for task_id in [pinned_but_done, still_moved] {
        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/14",
        )
        .await
        .expect("no pending record holds this task");
        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(
            after.status,
            TaskStatus::PrCreated,
            "an ordinary PR link still moves the task, either way"
        );
    }
}

/// A merged pull request on a pinned task: the merge is recorded,
/// the terminalization it implies refuses on the record
/// (`terminalize_leased` asks the same guard before anything
/// destructive), and what the user gets is the not-finished
/// explanation -- not a Done, not a status move, not a lost PR.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_records_a_merged_pr_without_finishing_a_pinned_task() {
    let _guard = PATH_LOCK.lock().await;
    let url = "https://github.com/testorg/testrepo/pull/15";
    let mock = MockGh::setup(
        "unused",
        r#"{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{"oid":"0123456789abcdef0123456789abcdef01234567"}}"#,
    );
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, true).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    let failure = link_pr_to_task(&state, task_id, url)
        .await
        .expect_err("the merge's terminalization refuses on the pending record");
    assert!(
        matches!(failure, PrLinkFailure::NotTerminalized(ref m) if m.contains(crate::domain::task::INTEGRATION_UNFINISHED_REFUSAL)),
        "the refusal is the guard's own answer: {failure:?}"
    );

    let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert_eq!(
        after.status, before.status,
        "not a status change to answer a refusal with"
    );
    assert_eq!(after.local_integration, before.local_integration);
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
        "the recovery action is still on offer"
    );
    assert_eq!(after.pr_url.as_deref(), Some(url), "the remote fact stands");
    assert!(
        after
            .external_refs
            .iter()
            .any(|r| matches!(r, crate::domain::task::ExternalRef::GithubPr { url, state, .. }
                if url.as_str() == "https://github.com/testorg/testrepo/pull/15" && state.as_deref() == Some("MERGED"))),
        "and so does the merged state, whatever git holds"
    );
    assert!(
        after
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("merged, but the task was not finished")),
        "the card says why the merge did not finish the task: {:?}",
        after.error_message
    );
}

/// Repeated sync on a pinned task is metadata-idempotent: the
/// second link changes nothing the first did not already record,
/// and the first moved none of the lifecycle facts either.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_is_idempotent_on_a_pinned_task() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/16",
    )
    .await
    .expect("first sync records the pull request");
    let once = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    assert_eq!(
        once.status, before.status,
        "the first link did not move the pinned task"
    );
    assert_eq!(once.local_integration, before.local_integration);

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/16",
    )
    .await
    .expect("asking again is not a change");
    let twice = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    assert_eq!(
        twice.status, once.status,
        "the status the recovery panel runs on never moved"
    );
    assert_eq!(twice.local_integration, once.local_integration);
    assert_eq!(twice.human_review, once.human_review);
    assert_eq!(
        twice.activity, once.activity,
        "the linked activity repeats identically or not at all"
    );
    assert_eq!(twice.external_refs, once.external_refs);
}

/// A metadata write the file refuses leaves the pinned task
/// exactly as found: persist-before-publish holds, so neither the
/// pull request nor any lifecycle fact is half-known.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_persists_the_pr_or_changes_nothing_on_a_pinned_task() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    // Persistence blocker, the executor tests' way: the tasks
    // directory replaced by a file.
    let blocker = tmp.path().join("config").join("tasks");
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, b"not a directory").expect("place persistence blocker");

    let failure = link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/17",
    )
    .await
    .expect_err("a PR the file refused is not a record");
    assert!(
        matches!(failure, PrLinkFailure::NotRecorded(_)),
        "metadata refusal is NotRecorded: {failure:?}"
    );

    let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert_eq!(
        after.pr_url, before.pr_url,
        "nothing was published that the file refused"
    );
    assert_eq!(after.status, before.status);
    assert_eq!(
        after.local_integration, before.local_integration,
        "the record is exactly as found"
    );
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
        "recovery is exactly as available as it was"
    );
}

/// The metadata-only path proves it does not stop what it used to
/// stop: with a fake live owner attached and the task pinned, the
/// link records the pull request and the owner is left running,
/// because nothing is moved and the merged path's terminalization
/// would refuse on the pin before it ever needed the task free.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_on_a_pinned_task_does_not_end_a_live_owner() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    pin_pending_integration(&state, task_id, false).await;
    let cleaned_up = executor
        .register_fake_running_execution_for_test(task_id)
        .await;

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/22",
    )
    .await
    .expect("the pull request is metadata on a pinned task");

    assert!(
        !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "metadata-only sync must not stop the owner that the pin's recovery depends on"
    );
    let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
    );
}

/// A merge recorded on the reference is final on the Check now path:
/// an OPEN answer does not overwrite its state or move the task, and
/// it is not recorded as a new state, while the evidence it carries
/// is still kept.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_keeps_a_recorded_merge_final() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-branch-merged-final"),
        TaskStatus::PrCreated,
    )
    .await;
    let merge = "d".repeat(40);
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/18".to_string());
        task.external_refs
            .push(crate::domain::task::ExternalRef::GithubPr {
                url: "https://github.com/testorg/testrepo/pull/18".to_string(),
                number: 18,
                repo: "testorg/testrepo".to_string(),
                state: Some("MERGED".to_string()),
                merge_commit: Some(merge.clone()),
            });
    }

    let app = tauri::test::mock_app();
    app.manage(state);
    let after =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("the refresh of a merged reference succeeds")
            .expect("the task is there");

    assert_eq!(
        after.status,
        TaskStatus::PrCreated,
        "a merged task does not move"
    );
    assert!(
        after.external_refs.iter().any(|r| matches!(
            r,
            crate::domain::task::ExternalRef::GithubPr { state, merge_commit, .. }
                if state.as_deref() == Some("MERGED")
                    && merge_commit.as_deref() == Some(merge.as_str())
        )),
        "MERGED stays recorded with its commit: {:?}",
        after.external_refs
    );
}

/// `refresh_task_pr_state` on a pinned task: an OPEN and a CLOSED
/// answer record their state on the reference and never move the
/// task, asked again and again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_records_remote_state_without_moving_a_pinned_task() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    for (attempt, remote_answer) in ["OPEN", "CLOSED", "OPEN"].into_iter().enumerate() {
        let mock = MockGh::setup("unused", &format!(r#"{{"state":{remote_answer:?}}}"#));
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(
            &state,
            "/tmp",
            Some(&format!("task-branch-{attempt}")),
            TaskStatus::HumanReview,
        )
        .await;
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.pr_url = Some("https://github.com/testorg/testrepo/pull/18".to_string());
            // The ref the refresh updates; see the merged-answer test
            // below.
            task.external_refs
                .push(crate::domain::task::ExternalRef::GithubPr {
                    url: "https://github.com/testorg/testrepo/pull/18".to_string(),
                    number: 18,
                    repo: "testorg/testrepo".to_string(),
                    state: None,
                    merge_commit: None,
                });
        }
        pin_pending_integration(&state, task_id, false).await;
        let pinned = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let app = tauri::test::mock_app();
        app.manage(state);
        let after =
            refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
                .await
                .expect("a refreshed remote state is a fact to record, whatever the pin")
                .expect("the task is there");

        assert_eq!(
            after.status, pinned.status,
            "the recovery column never moved"
        );
        assert_eq!(after.local_integration, pinned.local_integration);
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
        );
        assert!(
            after.external_refs.iter().any(
                |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. }
                if state.as_deref() == Some(remote_answer))
            ),
            "the remote state {remote_answer} was recorded"
        );
        drop(mock);
    }
}

/// A merged reference recorded before the merge commit was kept has
/// no evidence. The explicit refresh asks GitHub again and records
/// the commit with the merged state it already holds, and it does
/// not change the task's status or its other references.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_records_the_merge_commit_of_a_legacy_merged_reference() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let mock = MockGh::setup(
        "unused",
        &format!(
            r#"{{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{{"oid":"{commit}"}}}}"#
        ),
    );
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/21".to_string());
        task.human_review.approve(
            Some("1111111111111111111111111111111111111111".to_string()),
            chrono::Utc::now(),
        );
        task.external_refs
            .push(crate::domain::task::ExternalRef::GithubPr {
                url: "https://github.com/testorg/testrepo/pull/21".to_string(),
                number: 21,
                repo: "testorg/testrepo".to_string(),
                state: Some("MERGED".to_string()),
                merge_commit: None,
            });
    }
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    let app = tauri::test::mock_app();
    app.manage(state);
    let after =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("recording the evidence does not depend on finishing the task")
            .expect("the task is there");

    assert_eq!(
        after.status, before.status,
        "the refresh does not move the task"
    );
    let recorded: Vec<_> = after
        .external_refs
        .iter()
        .filter_map(|r| match r {
            crate::domain::task::ExternalRef::GithubPr { merge_commit, .. } => {
                Some(merge_commit.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(recorded, vec![Some(commit.to_string())]);
}

/// And a MERGED answer: recorded, then refused by the same guard
/// `link_pr_to_task` runs into, the command answering with the
/// task -- which never moved.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_records_a_merged_pr_without_finishing_a_pinned_task() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup(
        "unused",
        r#"{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{"oid":"0123456789abcdef0123456789abcdef01234567"}}"#,
    );
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/19".to_string());
        // The ref the frontend's apply/reply-sync refresh runs
        // against: every task on this path got it when the pull
        // request was linked.
        task.external_refs
            .push(crate::domain::task::ExternalRef::GithubPr {
                url: "https://github.com/testorg/testrepo/pull/19".to_string(),
                number: 19,
                repo: "testorg/testrepo".to_string(),
                state: Some("OPEN".to_string()),
                merge_commit: None,
            });
    }
    pin_pending_integration(&state, task_id, false).await;
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

    let app = tauri::test::mock_app();
    app.manage(state);
    let after =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("the merge is a fact; the pin refuses only the finishing")
            .expect("the task is there");

    assert_eq!(after.status, before.status, "not a status change");
    assert_eq!(after.local_integration, before.local_integration);
    assert_eq!(after.human_review, before.human_review);
    assert_eq!(
        after.needs_you(false),
        Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
        "the recovery action is still on offer"
    );
    assert!(
        after.external_refs.iter().any(
            |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. }
                if state.as_deref() == Some("MERGED"))
        ),
        "the merged state was recorded, whatever git holds"
    );
    assert!(
        after.external_refs.iter().any(
            |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { merge_commit, .. }
            if merge_commit.as_deref() == Some("0123456789abcdef0123456789abcdef01234567"))
        ),
        "the merge commit was recorded with the merged state"
    );
    assert!(
        after
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("merged, but the task was not finished")),
        "the card says why the merge did not finish the task: {:?}",
        after.error_message
    );
}
