use super::*;
use crate::test_helpers::attach_test_executor;

/// The real command path: an approved, unpublished Task is admitted for
/// description preparation (it gets past `begin_pr_helper` to the next
/// check, here the missing branch), not refused as approved work.
#[tokio::test(flavor = "multi_thread")]
async fn generate_description_is_admitted_for_approved_unpublished_work() {
    use tauri::Manager;
    let (state, _tmp) = build_test_state().await;
    attach_test_executor(&state);
    let id = seed_task(&state, "/nonexistent", None, TaskStatus::HumanReview).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&id).unwrap();
        task.human_review.record_arrival();
        task.human_review.approve(Some("a".repeat(40)), chrono::Utc::now());
    }
    let app = tauri::test::mock_app();
    app.manage(state);
    let error = crate::commands::pr::description::generate_pr_description(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        true,
    )
    .await
    .expect_err("no branch to describe");
    assert!(error.contains("no branch to describe"), "{error}");
    assert!(!error.contains("approved"), "{error}");
}

/// A description write is refused while a delivery (or any PR owner)
/// holds the Task, and accepted once it lets go.
#[tokio::test(flavor = "multi_thread")]
async fn description_write_is_refused_while_a_pr_operation_owns_the_task() {
    use tauri::Manager;
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let id = seed_task(&state, "/nonexistent", Some("b"), TaskStatus::HumanReview).await;
    let owner = executor
        .begin_pr_side_effect_under_lease(id)
        .await
        .expect("delivery reservation");
    let app = tauri::test::mock_app();
    app.manage(state);
    let error = set_task_pr_description(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        Some("text".into()),
    )
    .await
    .expect_err("refused while delivery is in flight");
    assert!(error.contains("in progress"), "{error}");
    drop(owner);
    let saved = set_task_pr_description(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        Some("text".into()),
    )
    .await
    .expect("saved after delivery ends")
    .expect("task");
    assert_eq!(saved.pr_description.as_deref(), Some("text"));
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_refresh_reports_partial_backfill_failure_after_processing_other_refs() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(
        "unused",
        r#"{"state":"MERGED","mergeCommit":{"oid":"1111111111111111111111111111111111111111"}}"#,
    );
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let id = seed_task(&state, "/tmp", None, TaskStatus::InProgress).await;
    let project = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&id).unwrap();
        for number in [7, 8, 9] {
            task.external_refs.push(ExternalRef::GithubPr {
                number,
                repo: "owner/repo".into(),
                url: format!("https://github.com/owner/repo/pull/{number}"),
                state: Some(if number == 9 { "OPEN" } else { "MERGED" }.into()),
                merge_commit: None,
            });
        }
        task.project_id
    };
    state
        .storage
        .save_project_tasks(project, &[state.task.tasks.read().await[&id].clone()])
        .unwrap();
    let lease = state.task_lifecycle_locks.try_acquire(id).await.unwrap();
    let app = tauri::test::mock_app();
    app.manage(state);
    let error = refresh_pr_status(GuiMutation::untracked(), app.state(), id.to_string())
        .await
        .expect_err("both required backfills are busy");
    assert!(error.contains("#7") && error.contains("#8"), "{error}");
    let state = app.state::<crate::AppState>();
    for number in [7, 8, 9] {
        assert!(
            state
                .pr_statuses
                .get(&crate::pr_status::PrKey::new("owner/repo", number))
                .unwrap()
                .status
                .is_some(),
            "each answer was processed"
        );
    }
    assert!(state.task.tasks.read().await[&id]
        .external_refs
        .iter()
        .all(|r| !matches!(
            r,
            ExternalRef::GithubPr {
                merge_commit: Some(_),
                ..
            }
        )));
    drop(lease);
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncTemp,
        std::io::ErrorKind::Other,
    );
    let error = refresh_pr_status(GuiMutation::untracked(), app.state(), id.to_string())
        .await
        .expect_err("the first repair fails, but the next must still persist");
    assert!(error.contains("#7") && !error.contains("#8"), "{error}");
    drop(fault);
    for task in [
        state.task.tasks.read().await[&id].clone(),
        state
            .storage
            .load_project_tasks(project)
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap(),
    ] {
        let commits: Vec<_> = task
            .external_refs
            .iter()
            .filter_map(|r| match r {
                ExternalRef::GithubPr { merge_commit, .. } => Some(merge_commit.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            vec![
                None,
                Some("1111111111111111111111111111111111111111".into()),
                None
            ]
        );
    }
    let entries = refresh_pr_status(GuiMutation::untracked(), app.state(), id.to_string())
        .await
        .expect("idle retry repairs the remaining recorded merge");
    assert_eq!(entries.len(), 2);
    let task = state.task.tasks.read().await[&id].clone();
    assert_eq!(
        task.status,
        TaskStatus::InProgress,
        "a merge outside delivery moves nothing"
    );
    let evidence: Vec<_> = task
        .external_refs
        .iter()
        .filter_map(|r| match r {
            ExternalRef::GithubPr { merge_commit, .. } => Some(merge_commit.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        evidence,
        vec![
            Some("1111111111111111111111111111111111111111".into()),
            Some("1111111111111111111111111111111111111111".into()),
            // The merge outside delivery is only noted, not recorded as
            // merged, so there is no recorded merge to repair.
            None
        ]
    );
    let _ = executor;
}

#[tokio::test(flavor = "multi_thread")]
async fn check_now_reports_pr_state_persistence_failure_without_exposing_it() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(APPROVED_HEAD));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(
        &state,
        id,
        Some(crate::domain::publication::PublicationState::Published {}),
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks
            .get_mut(&id)
            .unwrap()
            .external_refs
            .push(ExternalRef::GithubPr {
                url: CORRECTION_PR.to_string(),
                number: 7,
                repo: "testorg/testrepo".to_string(),
                state: Some("CLOSED".to_string()),
                merge_commit: None,
            });
        state
            .storage
            .save_project_tasks(tasks[&id].project_id, &[tasks[&id].clone()])
            .unwrap();
    }
    let before = state.task.tasks.read().await[&id].clone();
    let app = tauri::test::mock_app();
    app.manage(state);
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncTemp,
        std::io::ErrorKind::Other,
    );

    let error = refresh_pr_status(GuiMutation::untracked(), app.state(), id.to_string())
        .await
        .expect_err("Check Now reports the failed Task persistence");
    drop(fault);
    let after = app.state::<crate::AppState>().task.tasks.read().await[&id].clone();
    assert!(error.contains("recording"), "{error}");
    assert_eq!(after.status, before.status);
    assert_eq!(after.external_refs, before.external_refs);
    assert_eq!(after.pr_publication, before.pr_publication);
    drop(executor);
}

/// A stand-in `claude` for the PR-helper path: prints one valid
/// `stream-json` init line (so `ClaudeRunner`'s reader has
/// something to parse), then backgrounds a real `sleep 300` and
/// waits on it -- a genuine leader-plus-descendant process tree in
/// the same process group (`ClaudeRunner::start_leased` sets
/// `process_group(0)` on the command before spawning it), for
/// proving `kill()`'s `killpg` reaches the descendant too, not
/// just the direct child. Never produces a terminal `result`
/// event on its own: it only ever exits by being killed.
struct BlockingClaude {
    _tmp: tempfile::TempDir,
    leader_pidfile: PathBuf,
    descendant_pidfile: PathBuf,
    saved_path: Option<String>,
}

impl BlockingClaude {
    fn install() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let leader_pidfile = tmp.path().join("leader.pid");
        let descendant_pidfile = tmp.path().join("descendant.pid");

        let script = format!(
            "#!/bin/sh\n\
                     printf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-fixture\",\"model\":\"fixture-model\",\"permissionMode\":\"auto\"}}\\n'\n\
                     sleep 300 &\n\
                     printf '%s\\n' \"$$\" > {leader:?}\n\
                     printf '%s\\n' \"$!\" > {descendant:?}\n\
                     wait\n",
            leader = leader_pidfile,
            descendant = descendant_pidfile,
        );
        let bin = bin_dir.join("claude");
        write_executable(&bin, &script);

        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }

        BlockingClaude {
            _tmp: tmp,
            leader_pidfile,
            descendant_pidfile,
            saved_path,
        }
    }

    fn leader_pid(&self) -> Option<i32> {
        std::fs::read_to_string(&self.leader_pidfile)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn descendant_pid(&self) -> Option<i32> {
        std::fs::read_to_string(&self.descendant_pidfile)
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

impl Drop for BlockingClaude {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// Whether `pid` still exists, on any Unix. Signal 0 sends
/// nothing and only checks: `EPERM` is a process that exists but
/// is not ours to signal. An exited but unreaped process still
/// counts, exactly as its `/proc/<pid>` entry would on Linux, so
/// this keeps the meaning the `/proc` probe had there without
/// being Linux-only under a `cfg(unix)` gate.
fn pid_is_alive(pid: i32) -> bool {
    // Safety: `kill` with signal 0 performs only the existence
    // and permission check; nothing is delivered.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

async fn wait_for_pid(get: impl Fn() -> Option<i32>) -> i32 {
    for _ in 0..400 {
        if let Some(pid) = get() {
            return pid;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("fixture never wrote its pid file");
}

/// `PrHelperLease` intentionally implements neither `Debug` nor
/// `PartialEq` (it owns a live admission permit and cancellation
/// wiring; comparing/printing it is not a thing any real caller
/// does), so `expect_err`/`assert_eq!` cannot be used on the
/// `Result` `try_begin_pr_helper` returns directly. This pulls
/// just the refusal reason out for those macros to work with.
fn expect_refusal(
    r: Result<crate::queue::PrHelperLease, crate::queue::PrHelperRefusal>,
) -> crate::queue::PrHelperRefusal {
    match r {
        Ok(_) => panic!("expected a refusal, got an admitted PR-helper lease"),
        Err(e) => e,
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("condition never became true within the poll budget");
}

/// Another pull request operation must not end a running Apply. Stopping
/// the Task still does, and an unrelated Task stays free.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_operation_refuses_to_end_an_apply_and_a_stop_still_cancels_it() {
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/nonexistent", Some("b"), TaskStatus::InProgress).await;
    let lease = executor
        .try_begin_pr_apply(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("admitted");
    let mut cancelled = lease.cancel_receiver();

    let refusal = match reserve_task_for_pr_side_effect(&state, task_id).await {
        Ok(_) => panic!("a pull request operation must not take over an Apply"),
        Err(refusal) => refusal,
    };
    assert!(refusal.contains("review fixes are being applied"), "{refusal}");
    assert!(!*cancelled.borrow(), "the Apply was not asked to end");
    assert!(executor
        .try_begin_pr_helper(Uuid::new_v4(), crate::queue::PrHelperPurpose::Editing)
        .await
        .is_ok());

    let stopped = tokio::spawn(async move {
        cancelled.changed().await.expect("cancellation is signalled");
        drop(lease);
    });
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    crate::lifecycle::end_active_ownership(running, task_id)
        .await
        .expect("a stop ends the Apply");
    stopped.await.unwrap();
}

/// A second Apply is refused while one runs, and an Apply with nothing left to
/// do runs nothing and leaves the last outcome as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_or_redundant_apply_is_refused() {
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/nonexistent", Some("b"), TaskStatus::InProgress).await;
    let mut item = fix_item(1);
    item.fix_done = true;
    item.fix_commit = Some("c0ffee1".to_string());
    item.fix_effect = Some(crate::domain::task::FixEffect {
        before_tree: "a".to_string(),
        after_tree: "b".to_string(),
    });
    let plan: PrReviewPlan = serde_json::from_value(serde_json::json!({
        "generated_at": "2026-01-01T00:00:00Z",
        "pr_url": "https://github.com/testorg/testrepo/pull/1",
        "review_decision": null,
        "comments": [],
        "items": [item],
        "raw_plan": ""
    }))
    .unwrap();
    let kept = plan.clone();
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .pr_review_plan = Some(plan.clone());
    let apply = |plan: PrReviewPlan| {
        let options = AddressPrReviewOptions {
            auto_push: false,
            dry_run: false,
            remake_unproven: false,
        };
        run_pr_apply(&state, task_id, plan, options, no_progress())
    };

    state
        .pr_applies
        .begin(task_id, false, &kept)
        .expect("earlier")
        .finish(crate::pr_apply::PrApplyOutcome::Completed, None, None, false);
    let earlier = state.pr_applies.get(task_id).expect("kept").attempt_id;

    let refusal = apply(plan.clone()).await.expect_err("nothing is owed");
    assert_eq!(refusal, NOTHING_TO_APPLY);
    let op = state.pr_applies.get(task_id).expect("kept");
    assert_eq!(op.attempt_id, earlier);
    assert_eq!(op.outcome, Some(crate::pr_apply::PrApplyOutcome::Completed));
    assert!(!executor.pr_helper_owns(task_id), "the lease was released");

    let _running = state
        .pr_applies
        .begin(task_id, false, &kept)
        .expect("running");
    let refusal = apply(plan).await.expect_err("one is already running");
    assert_eq!(refusal, crate::pr_apply::ALREADY_RUNNING);
}

/// A Task whose stored plan holds one fix that is made and committed, and not
/// approved: approving it leaves only the approval to save.
async fn task_with_an_unrecorded_approval(
    state: &crate::AppState,
    repo: &RepoFixture,
    worktree: &Path,
) -> (Task, PrReviewPlan) {
    let (task, mut stored) = task_with_one_fix(state, repo, worktree).await;
    // What the analysis recorded, so the preflight can pass.
    git(worktree, &["push", "-q", "origin", "task-branch"]);
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    stored.analyzed_head_oid = Some(facts.tip.clone());
    stored.analyzed_worktree_oid = Some(facts.tip);
    stored.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    let item = &mut stored.items[0];
    item.approved = false;
    item.fix_done = true;
    item.fix_commit = Some(git(worktree, &["rev-parse", "HEAD"]));
    let tree = git(worktree, &["rev-parse", "HEAD^{tree}"]);
    item.fix_effect = Some(crate::domain::task::FixEffect {
        before_tree: tree.clone(),
        after_tree: tree,
    });
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(stored.clone());
    let mut sent = stored;
    sent.items[0].approved = true;
    (task, sent)
}

/// A plan whose only change is a new approval goes through the whole
/// preflight: it is not saved against a checkout nothing was recorded of.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_approval_is_not_saved_without_the_preflight() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let (task, mut sent) = task_with_an_unrecorded_approval(&state, &repo, &worktree).await;
    let mut stored = sent.clone();
    stored.items[0].approved = false;
    stored.analyzed_worktree_oid = None;
    stored.analyzed_worktree_fingerprint = None;
    sent.analyzed_worktree_oid = None;
    sent.analyzed_worktree_fingerprint = None;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(stored.clone());
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: false,
        remake_unproven: false,
    };

    let refusal = run_pr_apply(&state, task.id, sent, options, no_progress())
        .await
        .expect_err("no checkout state is recorded");

    assert!(refusal.contains("does not record the checkout state"), "{refusal}");
    assert_eq!(state.task.tasks.read().await[&task.id].pr_review_plan, Some(stored));
}

/// An approval whose save never reached the file is not held in memory, so
/// asking again saves it instead of refusing it as already recorded.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_that_was_not_saved_can_be_recorded_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let (task, sent) = task_with_an_unrecorded_approval(&state, &repo, &worktree).await;
    let stored = state.task.tasks.read().await[&task.id].pr_review_plan.clone();
    let runs = claude.runs();
    let record = || {
        let options = AddressPrReviewOptions {
            auto_push: false,
            dry_run: false,
            remake_unproven: false,
        };
        run_pr_apply(&state, task.id, sent.clone(), options, no_progress())
    };

    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    record().await.expect_err("the board cannot be written");
    drop(fault);
    assert_eq!(state.task.tasks.read().await[&task.id].pr_review_plan, stored);

    record().await.expect("recorded now");
    let saved = state.task.tasks.read().await[&task.id].clone();
    assert!(stored_plan_after_restart(&state, &saved).await.items[0].approved);
    assert_eq!(claude.runs(), runs, "no agent ran");
}

/// An Apply that fails without a result is recorded as failed, with why, and
/// under the analysis it was started from.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_apply_is_recorded_with_its_error() {
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/nonexistent", Some("b"), TaskStatus::InProgress).await;
    let plan: PrReviewPlan = serde_json::from_value(serde_json::json!({
        "generated_at": "2026-01-01T00:00:00Z",
        "pr_url": "https://github.com/testorg/testrepo/pull/1",
        "review_decision": null,
        "comments": [],
        "items": [fix_item(1)],
        "raw_plan": ""
    }))
    .unwrap();
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: false,
        remake_unproven: false,
    };

    let error = run_pr_apply(&state, task_id, plan.clone(), options, no_progress())
        .await
        .expect_err("there is no checkout");

    let op = state.pr_applies.get(task_id).expect("kept");
    assert_eq!(op.outcome, Some(crate::pr_apply::PrApplyOutcome::Failed));
    assert_eq!(op.error, Some(error));
    assert_eq!(
        (op.pr_url, op.generated_at),
        (plan.pr_url, plan.generated_at)
    );
}

#[test]
fn an_apply_outcome_names_how_it_ended() {
    use crate::pr_apply::PrApplyOutcome;
    let clean: PrReviewApplyResult = serde_json::from_value(serde_json::json!({
        "applied_at": "2026-01-01T00:00:00Z",
        "agent_summary": "",
        "fixed_ids": [1],
        "skipped_ids": []
    }))
    .unwrap();
    let mut failed_push = clean.clone();
    failed_push.push_error = Some("rejected".to_string());
    let mut failed_fix = clean.clone();
    failed_fix.failed_ids = vec![1];

    assert_eq!(apply_outcome(false, Some(&clean)), PrApplyOutcome::Completed);
    for result in [&failed_push, &failed_fix] {
        assert_eq!(
            apply_outcome(false, Some(result)),
            PrApplyOutcome::Partial
        );
    }
    let mut nothing_fixed = failed_fix.clone();
    nothing_fixed.fixed_ids.clear();
    assert_eq!(
        apply_outcome(false, Some(&nothing_fixed)),
        PrApplyOutcome::Failed
    );
    assert_eq!(apply_outcome(true, Some(&clean)), PrApplyOutcome::Cancelled);
    assert_eq!(apply_outcome(true, None), PrApplyOutcome::Cancelled);
    assert_eq!(apply_outcome(false, None), PrApplyOutcome::Failed);
}

/// Sync is refused while an Apply run owns the Task, so the Apply save
/// that ends that run cannot be overwritten, or overwrite a reply
/// record, from a Sync that overlapped it.
#[tokio::test(flavor = "multi_thread")]
async fn sync_is_refused_while_an_apply_run_owns_the_task() {
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = Uuid::new_v4();
    let owner = match executor
        .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
    {
        Ok(lease) => lease,
        Err(refusal) => panic!("the apply run is admitted: {refusal}"),
    };
    let refusal = refuse_sync_while_pr_helper_runs(&state, task_id)
        .expect_err("sync must not overlap the apply run");
    assert!(refusal.contains("Nothing was posted"), "{refusal}");

    drop(owner);
    assert!(refuse_sync_while_pr_helper_runs(&state, task_id).is_ok());
}

/// RED (pre-unit): `run_claude_pr_helper` drew no admission
/// permit at all, so this decline never happened -- an arbitrary
/// number of PR-review helpers could run outside
/// `parallel_task_limit`. GREEN: `try_begin_pr_helper` -- the
/// exact function every PR-helper caller (`analyze_pr_comments`,
/// `discuss_pr_review_questions`, `address_pr_review`) goes
/// through via `begin_pr_helper` -- declines while the one slot
/// this limit allows is held by ordinary execution work, and
/// admits again once that execution's permit is actually
/// released (not merely removed from `running_handles`).
#[tokio::test(flavor = "multi_thread")]
async fn pr_helper_admission_declines_while_executions_own_capacity() {
    let (state, _tmp) = build_test_state().await;
    state
        .queue
        .manager
        .write()
        .await
        .set_config(crate::config::queue::QueueConfig {
            parallel_task_limit: 1,
            ..Default::default()
        })
        .await;
    let executor = attach_test_executor(&state);

    let holder_task = Uuid::new_v4();
    let helper_task = Uuid::new_v4();

    let cleaned_up = executor
        .register_fake_running_execution_holding_permit_for_test(holder_task)
        .await;

    let refusal = expect_refusal(
        executor
            .try_begin_pr_helper(helper_task, crate::queue::PrHelperPurpose::Editing)
            .await,
    );
    assert_eq!(refusal, crate::queue::PrHelperRefusal::NoCapacity);

    // End the execution owner (the same mechanism a lifecycle
    // transition uses) and confirm capacity actually returns --
    // proving the refusal above was a real admission decline, not
    // an unrelated failure that happened to also return `Err`.
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    crate::lifecycle::end_active_ownership(running, holder_task)
        .await
        .expect("ending the fake execution must succeed");
    assert!(
        cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "the fake execution's own cleanup must have run"
    );

    let lease = executor
        .try_begin_pr_helper(helper_task, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("capacity must be free once the execution's permit is released");
    drop(lease);
}

/// GREEN: the product model is one active agent-owning flow per
/// task. A second PR-helper flow for a task that already has one
/// alive is refused through the same command-level gate every PR
/// command uses, not a generic multi-agent scheduler.
#[tokio::test(flavor = "multi_thread")]
async fn same_task_pr_helper_flows_cannot_overlap() {
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = Uuid::new_v4();

    let first = executor
        .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("first flow must be admitted");

    let refusal = expect_refusal(
        executor
            .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
            .await,
    );
    assert_eq!(refusal, crate::queue::PrHelperRefusal::TaskAlreadyOwned);

    drop(first);
    let second = executor
        .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("once the first flow ends, a new one for the same task must be admitted");
    drop(second);
}

/// RED (pre-unit): `run_claude_pr_helper` had no cancellation
/// owner at all -- nothing could stop it, and nothing killed its
/// process group, so a descendant it started (a real shell
/// command the agent ran) would survive. GREEN: cancelling
/// through the real, product-level mechanism every lifecycle
/// front door now goes through (`crate::lifecycle::
/// end_active_ownership`, which `update_task_status`/
/// `reorder_task`/`link_pr_to_task`/`refresh_task_pr_state` all
/// call -- see `commands::task`'s own `lifecycle_ownership` tests
/// for that front-door wiring proven independently) kills the
/// leader *and* its descendant, reaps the direct child, and frees
/// the admission permit only once that cleanup is actually done.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_capable_pr_helper_is_cancelled_through_the_real_ownership_path_descendant_included(
) {
    let _guard = PATH_LOCK.lock().await;
    let mock = BlockingClaude::install();

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = Uuid::new_v4();

    let lease = executor
        .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("first PR-helper flow for this task must be admitted");
    let cancel_rx = lease.cancel_receiver();

    // The exact call every `run_claude_pr_helper` caller makes,
    // holding the lease across the whole subprocess lifetime --
    // the same "permit dropped only once the owning flow
    // actually finishes" contract `AdmissionPermit` documents for
    // execution/review.
    let handle = tokio::spawn(async move {
        let _lease = lease; // held for this future's whole life
        run_claude_pr_helper(
            "fix it".to_string(),
            std::env::temp_dir().display().to_string(),
            true,
            cancel_rx,
            None,
        )
        .await
    });

    let leader_pid = wait_for_pid(|| mock.leader_pid()).await;
    let descendant_pid = wait_for_pid(|| mock.descendant_pid()).await;
    assert!(
        pid_is_alive(leader_pid),
        "the fake claude leader must be running"
    );
    assert!(
        pid_is_alive(descendant_pid),
        "the fake claude's descendant must be running"
    );

    // Capacity is genuinely held while the helper is alive: a
    // fresh task cannot draw the one slot this limit allows.
    state
        .queue
        .manager
        .write()
        .await
        .set_config(crate::config::queue::QueueConfig {
            parallel_task_limit: 1,
            ..Default::default()
        })
        .await;
    assert_eq!(
        expect_refusal(
            executor
                .try_begin_pr_helper(Uuid::new_v4(), crate::queue::PrHelperPurpose::Editing)
                .await
        ),
        crate::queue::PrHelperRefusal::NoCapacity,
        "capacity must be held while the PR helper is alive"
    );

    // The real ownership-ending call every lifecycle front door
    // makes before it commits its own new status.
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    crate::lifecycle::end_active_ownership(running, task_id)
        .await
        .expect("ending a live PR helper must succeed within the bounded shutdown window");

    wait_until(|| !pid_is_alive(leader_pid)).await;
    wait_until(|| !pid_is_alive(descendant_pid)).await;

    let outcome = handle.await.expect("the PR-helper task must not panic");
    let err = outcome
        .expect_err("a cancelled run must report cancellation, not a fabricated success");
    assert!(
        err.contains("cancelled"),
        "the error must say why, not just that it failed: {err}"
    );

    assert!(
        executor
            .try_begin_pr_helper(Uuid::new_v4(), crate::queue::PrHelperPurpose::Editing)
            .await
            .is_ok(),
        "capacity must be free again once the cancelled helper's cleanup finished"
    );
}

/// A `claude` that answers and exits 0 without reading its
/// prompt from stdin fails the helper, read-only or not. The
/// helper judges a run by its exit code rather than by
/// `ClaudeRunner::wait`, so this is its own check.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_helper_whose_claude_never_read_the_prompt_fails() {
    let _guard = PATH_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_executable(
        &bin_dir.join("claude"),
        "#!/bin/sh\n\
                 printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"all done\"}'\n\
                 exit 0\n",
    );

    struct RestorePath(Option<String>);
    impl Drop for RestorePath {
        fn drop(&mut self) {
            // Safety: serialized via PATH_LOCK.
            unsafe {
                match &self.0 {
                    Some(p) => std::env::set_var("PATH", p),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }
    let saved = RestorePath(std::env::var("PATH").ok());
    let new_path = match &saved.0 {
        Some(p) => format!("{}:{}", bin_dir.display(), p),
        None => bin_dir.display().to_string(),
    };
    // Safety: serialized via PATH_LOCK; restored on drop.
    unsafe { std::env::set_var("PATH", new_path) };

    // More than any pipe buffers, so it cannot all be written
    // unless the child reads it.
    let prompt = "review text\n".repeat((4 << 20) / 12);
    for can_edit in [false, true] {
        let error = run_claude_pr_helper(
            prompt.clone(),
            tmp.path().display().to_string(),
            can_edit,
            tokio::sync::watch::channel(false).1,
            None,
        )
        .await
        .expect_err("an answer to a prompt claude never read is not a success");
        assert!(
            error.contains("without the whole prompt"),
            "can_edit={can_edit}: {error}"
        );

        // The transcript is kept and named in the error. It is
        // written to the real helper log directory, so it is
        // removed again here.
        let transcript = error
            .rsplit_once(" (transcript: ")
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("can_edit={can_edit}: no transcript hint: {error}"));
        let logged = std::fs::read_to_string(transcript).expect("the transcript exists");
        assert!(logged.contains("all done"), "{logged}");
        std::fs::remove_file(transcript).expect("remove the test transcript");
    }
}

/// Same-task exclusivity, at the level a command actually calls
/// it: while an edit-capable helper for a task is alive, a
/// second PR-helper flow for the *same* task is refused before
/// it ever spawns a second `claude`, proven by the fixture's own
/// invocation count staying at one descendant tree.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_pr_helper_for_the_same_task_cannot_overlap_a_running_one() {
    let _guard = PATH_LOCK.lock().await;
    let mock = BlockingClaude::install();

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = Uuid::new_v4();

    let first = executor
        .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("first flow must be admitted");
    let cancel_rx = first.cancel_receiver();
    let handle = tokio::spawn(async move {
        let _lease = first;
        run_claude_pr_helper(
            "fix it".to_string(),
            std::env::temp_dir().display().to_string(),
            true,
            cancel_rx,
            None,
        )
        .await
    });
    wait_for_pid(|| mock.leader_pid()).await;

    let refusal = expect_refusal(
        executor
            .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
            .await,
    );
    assert_eq!(refusal, crate::queue::PrHelperRefusal::TaskAlreadyOwned);

    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    crate::lifecycle::end_active_ownership(running, task_id)
        .await
        .expect("end the first flow");
    let _ = handle.await;
}

/// Spec §"REQUIRED ACTIVE-TASK PR REGRESSION": a task whose
/// branch an active owner can still mutate must not have its PR
/// pushed/created out from under that owner. Chosen behaviour
/// (Option A, per `reserve_task_for_pr_side_effect`'s own doc):
/// the owner is safely ended first, then the push/
/// `gh pr create` proceeds. Proven with a real disposable Git
/// repository and a real fake `gh` (no network, no real PR).
#[tokio::test(flavor = "multi_thread")]
async fn active_task_pr_creation_ends_a_live_owner_before_pushing_and_creating_the_pr() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/55",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    let cleaned_up = executor
        .register_fake_running_execution_for_test(task_id)
        .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/55"),
        "the PR must still be created once the active owner is safely ended: {result:?}"
    );
    assert!(
        cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "the active owner must have actually been ended before the push/create ran"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "the branch must be pushed only after ownership was safely ended"
    );
    let log = mock.read_log();
    assert_eq!(
        log.matches("pr\ncreate").count(),
        1,
        "exactly one gh pr create, after ownership ended: {log}"
    );
}

/// The refusal half of the same contract: when the active owner
/// cannot be ended within the bounded shutdown window, PR
/// creation must refuse outright -- zero pushes, zero
/// `gh pr create` calls, and the task's prior status left
/// authoritative.
#[tokio::test(flavor = "multi_thread")]
async fn active_task_pr_creation_refuses_when_ownership_cannot_be_ended_in_time() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/55",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    executor
        .register_unkillable_running_execution_for_test(task_id)
        .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    let err =
        result.expect_err("an owner that cannot be ended in time must refuse PR creation");
    assert!(
        err.contains("still finishing up"),
        "the refusal must be actionable, not generic: {err}"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "the branch must never be pushed when ownership could not be safely ended"
    );
    assert_eq!(
        mock.read_log(),
        "",
        "gh must never be invoked when ownership could not be safely ended"
    );

    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks.get(&task_id).unwrap().status,
        TaskStatus::InProgress,
        "the task's prior status must remain authoritative after a refusal"
    );
}

/// `link_pr_to_task`'s own guard, exercised directly (it is
/// reachable from `create_pr_inner`, `sync_existing_pr` and
/// `recover_private_email_and_create_pr`, and is the one place
/// that actually writes `TaskStatus::PrCreated`): it must not
/// publish that status over a live owner.
#[tokio::test(flavor = "multi_thread")]
async fn link_pr_to_task_ends_a_live_owner_before_writing_pr_created() {
    // The remote state comes from `gh` on PATH; without the lock a
    // sibling test's MERGED mock could make this a merged link.
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::InProgress).await;
    let cleaned_up = executor
        .register_fake_running_execution_for_test(task_id)
        .await;

    link_pr_to_task(
        &state,
        task_id,
        "https://github.com/testorg/testrepo/pull/9",
    )
    .await
    .expect("linking must succeed once the live owner is safely ended");

    // Without this, a failed `gh` read (`fetch_pr_state` = None) would
    // still reach `PrCreated` and pass the assertions below.
    let recorded = state
        .pr_statuses
        .get(&crate::pr_status::PrKey::new("testorg/testrepo", 9))
        .and_then(|entry| entry.status);
    assert_eq!(
        recorded.map(|status| status.state),
        Some(crate::pr_status::PrState::Open),
        "the remote state must be read from the mock, not inferred",
    );

    assert!(cleaned_up.load(std::sync::atomic::Ordering::SeqCst));
    let tasks = state.task.tasks.read().await;
    assert_eq!(tasks.get(&task_id).unwrap().status, TaskStatus::PrCreated);
}

/// `refresh_task_pr_state` had the same unconditional
/// `PrCreated` write as `link_pr_to_task` (Unit 5C2's corrective
/// pass, §M item 4) -- live and reachable from the frontend's
/// poll/refresh call sites (`kanban.rs`) for any task with a
/// `pr_url`, including one still `InProgress` with a live owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_of_an_open_pr_without_a_head_keeps_the_run_and_its_status() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let _ = &mock;

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::InProgress).await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.get_mut(&task_id).unwrap().pr_url =
            Some("https://github.com/testorg/testrepo/pull/9".to_string());
    }
    let cleaned_up = executor
        .register_fake_running_execution_for_test(task_id)
        .await;

    // `refresh_task_pr_state`'s public signature takes
    // `tauri::State`, the same as `commands::task`'s own
    // `lifecycle_ownership` tests build with `tauri::test::
    // mock_app()` + `app.manage(state)` + `app.state()`.
    let app = tauri::test::mock_app();
    app.manage(state);

    let updated =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("refreshing records the observation");

    // G1/G2: an open answer with no head is not evidence that the
    // correction is delivered, so the run is not ended and the
    // status stays where the correction run has it.
    assert!(!cleaned_up.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(updated.unwrap().status, TaskStatus::InProgress);
}

// ──────────────────────────────────────────────
// A published Task's correction (G1 and G2). Each `gh pr view`
// answer below supplies both the state and the full head, and that
// one answer decides the move.
// ──────────────────────────────────────────────

const CORRECTION_PR: &str = "https://github.com/testorg/testrepo/pull/9";
const APPROVED_HEAD: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const OTHER_HEAD: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";

fn open_at(head: &str) -> String {
    format!(r#"{{"state":"OPEN","headRefOid":"{head}","state":"OPEN"}}"#)
}

/// The sentinel a real temporary Task Checkout holds, which every
/// refused transition must leave as it was.
const SENTINEL_FILE: &str = "sentinel.txt";
const SENTINEL_TEXT: &str = "checkout sentinel: a refused transition must not touch it";

/// A real temporary Task Checkout holding the sentinel. The caller
/// keeps the directory alive for as long as the checkout is used.
fn sentinel_checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("checkout dir");
    std::fs::write(dir.path().join(SENTINEL_FILE), SENTINEL_TEXT).expect("sentinel");
    dir
}

/// Whether the sentinel in `checkout` is still the text written at setup.
fn sentinel_kept(checkout: &tempfile::TempDir) -> bool {
    std::fs::read_to_string(checkout.path().join(SENTINEL_FILE))
        .ok()
        .as_deref()
        == Some(SENTINEL_TEXT)
}

/// Stamp `task_id` as a published correction: linked to the
/// correction pull request, approved at `APPROVED_HEAD` in a new
/// arrival, with `publication` recorded for that commit (or none).
async fn stamp_correction(
    state: &crate::AppState,
    task_id: Uuid,
    publication: Option<crate::domain::publication::PublicationState>,
) {
    stamp_correction_recorded(state, task_id, publication, None).await
}

/// [`stamp_correction`], with the state the reference records
/// (`None` as it is stamped by default).
async fn stamp_correction_recorded(
    state: &crate::AppState,
    task_id: Uuid,
    publication: Option<crate::domain::publication::PublicationState>,
    recorded: Option<&str>,
) {
    use crate::domain::publication::PrPublication;
    use crate::domain::task::ExternalRef;
    let mut tasks = state.task.tasks.write().await;
    let t = tasks.get_mut(&task_id).unwrap();
    t.pr_url = Some(CORRECTION_PR.to_string());
    t.external_refs.push(ExternalRef::GithubPr {
        url: CORRECTION_PR.to_string(),
        number: 9,
        repo: "testorg/testrepo".to_string(),
        state: recorded.map(str::to_string),
        merge_commit: None,
    });
    t.human_review.record_arrival();
    t.human_review
        .approve(Some(APPROVED_HEAD.to_string()), chrono::Utc::now());
    t.pr_publication = publication.map(|state| {
        let mut p = PrPublication::pending(
            Uuid::new_v4(),
            APPROVED_HEAD.to_string(),
            "task-branch".to_string(),
            CORRECTION_PR.to_string(),
            None,
            chrono::Utc::now(),
        );
        p.state = state;
        p
    });
}

fn recorded_pr_state(task: &Task) -> Option<String> {
    task.external_refs.iter().find_map(|r| match r {
        crate::domain::task::ExternalRef::GithubPr { state, .. } => state.clone(),
        _ => None,
    })
}

/// One refresh of a stamped correction, and what it left behind.
struct CorrectionRefresh {
    before: Task,
    result: Result<Option<Task>, String>,
    owner_ended: bool,
    after: Task,
    checkout: tempfile::TempDir,
}

/// Run `refresh_task_pr_state` once with `pr_view_json` as GitHub's
/// answer, for a correction in `status` with a live run.
#[cfg(unix)]
async fn refresh_correction(
    status: TaskStatus,
    publication: Option<crate::domain::publication::PublicationState>,
    pr_view_json: &str,
) -> CorrectionRefresh {
    refresh_correction_recorded(status, publication, None, pr_view_json).await
}

/// [`refresh_correction`], for a reference that records `recorded`.
#[cfg(unix)]
async fn refresh_correction_recorded(
    status: TaskStatus,
    publication: Option<crate::domain::publication::PublicationState>,
    recorded: Option<&str>,
    pr_view_json: &str,
) -> CorrectionRefresh {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    let _mock = MockGh::setup(CORRECTION_PR, pr_view_json);
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), status).await;
    stamp_correction_recorded(&state, task_id, publication, recorded).await;
    let checkout = sentinel_checkout();
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .worktree_path = Some(checkout.path().display().to_string());
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();

    let app = tauri::test::mock_app();
    app.manage(state);
    let result =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string()).await;
    let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
    CorrectionRefresh {
        before,
        result,
        owner_ended: owner.load(Ordering::SeqCst),
        after,
        checkout,
    }
}

/// The Task stayed a published correction: in Human Review with its
/// approval of the approved commit still current, the live run not
/// ended, the checkout and review record as they were, and only the
/// pull request's state recorded.
fn assert_correction_held(run: &CorrectionRefresh, state: &str, why: &str) {
    let after = &run.after;
    assert_eq!(after.status, TaskStatus::HumanReview, "{why}");
    assert!(
        after.human_review.is_approved()
            && after.human_review.approved_tip() == Some(APPROVED_HEAD),
        "{why}: the approval of the approved commit stays current"
    );
    assert!(!run.owner_ended, "{why}: the owner is not ended");
    assert_eq!(
        after.branch_name, run.before.branch_name,
        "{why}: checkout branch"
    );
    assert_eq!(
        after.worktree_path, run.before.worktree_path,
        "{why}: checkout path"
    );
    assert!(
        sentinel_kept(&run.checkout),
        "{why}: the checkout's sentinel is kept"
    );
    assert_eq!(after.pr_url, run.before.pr_url, "{why}: link kept");
    assert_eq!(
        after.human_review.entries, run.before.human_review.entries,
        "{why}"
    );
    assert_eq!(after.pr_publication, run.before.pr_publication, "{why}");
    assert_eq!(after.error_message, run.before.error_message, "{why}");
    assert_eq!(
        recorded_pr_state(after).as_deref(),
        Some(state),
        "{why}: state recorded"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_correction_observed_at_its_approved_head_moves_to_pr_created() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction(
        TaskStatus::HumanReview,
        Some(crate::domain::publication::PublicationState::Published {}),
        &open_at(APPROVED_HEAD),
    )
    .await;
    let after = run.result.clone().expect("refresh succeeds").expect("task");
    assert_eq!(after.status, TaskStatus::PrCreated);
    assert!(run.owner_ended, "the live run is ended before the move");
    assert_eq!(after.human_review.entries, run.before.human_review.entries);
}

/// The same answer decides the move as it does the state: a
/// different head is not the approved commit, so nothing moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_correction_observed_at_another_head_keeps_it_in_human_review() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction(
        TaskStatus::HumanReview,
        Some(crate::domain::publication::PublicationState::Published {}),
        &open_at(OTHER_HEAD),
    )
    .await;
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_correction_held(&run, "OPEN", "a different head");
    let error = run
        .after
        .human_review
        .pr_error
        .as_deref()
        .unwrap_or_default();
    assert!(
        error.contains(OTHER_HEAD) && error.contains(APPROVED_HEAD),
        "the error names the observed and the approved commit: {error:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_open_answer_without_a_full_head_keeps_the_correction_in_human_review() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction(
        TaskStatus::HumanReview,
        Some(crate::domain::publication::PublicationState::Published {}),
        r#"{"state":"OPEN"}"#,
    )
    .await;
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_correction_held(&run, "OPEN", "an absent head");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_correction_without_a_published_record_stays_in_human_review() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction(TaskStatus::HumanReview, None, &open_at(APPROVED_HEAD)).await;
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_correction_held(&run, "OPEN", "a missing publication record");
    let error = run
        .after
        .human_review
        .pr_error
        .as_deref()
        .unwrap_or_default();
    assert!(
        error.contains("no publication record") && error.contains(APPROVED_HEAD),
        "the error names what is missing: {error:?}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unsettled_publication_keeps_the_correction_in_human_review() {
    use crate::domain::publication::PublicationState;
    let _guard = PATH_LOCK.lock().await;
    for publication in [
        PublicationState::Pending {},
        PublicationState::Unknown {
            reason: "remote not read".to_string(),
        },
    ] {
        let run = refresh_correction(
            TaskStatus::HumanReview,
            Some(publication.clone()),
            &open_at(APPROVED_HEAD),
        )
        .await;
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_correction_held(&run, "OPEN", &format!("{publication:?}"));
    }
}

/// G1's named CLOSED case: a closure during a correction run records
/// the state and keeps the run, the status and the checkout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_pr_observed_during_a_correction_records_the_state_and_keeps_the_run() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction(
        TaskStatus::InProgress,
        Some(crate::domain::publication::PublicationState::Published {}),
        r#"{"state":"CLOSED"}"#,
    )
    .await;
    let after = run.result.clone().expect("refresh succeeds").expect("task");
    assert_eq!(after.status, TaskStatus::InProgress);
    assert!(!run.owner_ended, "the correction run is not ended");
    assert_eq!(after.branch_name, run.before.branch_name);
    assert_eq!(after.worktree_path, run.before.worktree_path);
    assert_eq!(after.error_message, run.before.error_message);
    assert_eq!(recorded_pr_state(&after).as_deref(), Some("CLOSED"));
}

/// CLOSED-to-OPEN by explicit refresh: a closed correction
/// that GitHub reopens at its approved head moves, as the poll moves
/// it, and only that head does; another or no full head records the
/// reopening and holds the correction with its approval, publication,
/// owner and checkout kept.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_correction_reopened_by_refresh_moves_only_at_its_approved_head() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction_recorded(
        TaskStatus::HumanReview,
        Some(crate::domain::publication::PublicationState::Published {}),
        Some("CLOSED"),
        &open_at(APPROVED_HEAD),
    )
    .await;
    assert!(run.result.is_ok(), "the refresh succeeds");
    assert_eq!(
        run.after.status,
        TaskStatus::PrCreated,
        "the approved head moves it"
    );
    assert_eq!(
        recorded_pr_state(&run.after).as_deref(),
        Some("OPEN"),
        "reopened"
    );
    assert_eq!(run.after.pr_publication, run.before.pr_publication);

    for (json, why) in [
        (open_at(OTHER_HEAD), "another head"),
        (r#"{"state":"OPEN"}"#.to_string(), "no full head"),
    ] {
        let run = refresh_correction_recorded(
            TaskStatus::HumanReview,
            Some(crate::domain::publication::PublicationState::Published {}),
            Some("CLOSED"),
            &json,
        )
        .await;
        assert!(run.result.is_ok(), "{why}: the refresh succeeds");
        assert_correction_held(&run, "OPEN", why);
    }
}

/// A merge recorded on the reference is final. An open
/// reading at the approved head, asked by refresh, moves nothing,
/// ends no owner and reopens nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_merge_read_as_open_by_refresh_keeps_the_correction() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_correction_recorded(
        TaskStatus::HumanReview,
        Some(crate::domain::publication::PublicationState::Published {}),
        Some("MERGED"),
        &open_at(APPROVED_HEAD),
    )
    .await;
    assert!(run.result.is_ok(), "the refresh succeeds");
    assert_correction_held(&run, "MERGED", "a recorded merge is final");
}

/// Relinking the same pull request, read as open, does not
/// reopen a reference recorded merged, and ends no owner.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_relink_that_reads_open_keeps_a_recorded_merge() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(OTHER_HEAD));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction_recorded(
        &state,
        task_id,
        Some(crate::domain::publication::PublicationState::Published {}),
        Some("MERGED"),
    )
    .await;
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();

    link_pr_to_task_reserved(&state, task_id, CORRECTION_PR, None)
        .await
        .expect("the relink succeeds");

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        !owner.load(std::sync::atomic::Ordering::SeqCst),
        "the owner is not ended"
    );
    assert_eq!(after.status, before.status, "status kept");
    assert_eq!(
        recorded_pr_state(&after).as_deref(),
        Some("MERGED"),
        "MERGED is final"
    );
}

/// A Task linked through another spelling of its pull request
/// (case and trailing slash) refreshes the one reference under the URL
/// the Task records, and unlinking that reference clears `pr_url`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_equivalent_spelling_refreshes_one_reference_and_unlinks_with_it() {
    use crate::domain::task::ExternalRef;
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(OTHER_HEAD));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(
        &state,
        task_id,
        Some(crate::domain::publication::PublicationState::Published {}),
    )
    .await;
    let spelled = format!(
        "{}/",
        CORRECTION_PR.replace("testorg/testrepo", "TestOrg/TestRepo")
    );
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .pr_url = Some(spelled.clone());
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;

    let app = tauri::test::mock_app();
    app.manage(state);
    let state = app.state::<crate::AppState>();
    refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
        .await
        .expect("the refresh succeeds");

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        !owner.load(std::sync::atomic::Ordering::SeqCst),
        "held: owner not ended"
    );
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(after.pr_url.as_deref(), Some(spelled.as_str()));
    let refs: Vec<&ExternalRef> = after
        .external_refs
        .iter()
        .filter(|r| matches!(r, ExternalRef::GithubPr { .. }))
        .collect();
    assert_eq!(refs.len(), 1, "one reference");
    assert!(
        matches!(refs[0], ExternalRef::GithubPr { url, state: Some(s), .. }
        if *url == spelled && s == "OPEN"),
        "the reference takes the Task's spelling and records the reading"
    );

    let cleared = crate::commands::task::remove_external_ref_serialized(
        &state.task.tasks,
        &state.storage,
        &state.task_lifecycle_locks,
        task_id,
        0,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        cleared.pr_url, None,
        "unlinking the reference clears the delivery it names"
    );
    assert!(cleared.external_refs.is_empty());
}

/// Relink and unlink through the command paths. Relinking
/// the same pull request in another spelling (case and trailing
/// slash) through `link_pr_to_task_reserved` records that spelling
/// on both `pr_url` and the one reference, keeps the approval and
/// publication, and unlinking that reference through the
/// `remove_external_ref` command clears `pr_url` with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_equivalent_relink_and_unlink_keep_pr_url_and_the_reference_consistent() {
    use crate::domain::task::ExternalRef;
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(APPROVED_HEAD));
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(
        &state,
        task_id,
        Some(crate::domain::publication::PublicationState::Published {}),
    )
    .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let spelled = format!(
        "{}/",
        CORRECTION_PR.replace("testorg/testrepo", "TestOrg/TestRepo")
    );

    link_pr_to_task_reserved(&state, task_id, &spelled, None)
        .await
        .expect("the relink succeeds");

    let linked = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(
        linked.pr_url.as_deref(),
        Some(spelled.as_str()),
        "pr_url takes the spelling given"
    );
    let urls: Vec<String> = linked
        .external_refs
        .iter()
        .filter_map(|r| match r {
            ExternalRef::GithubPr { url, .. } => Some(url.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        urls,
        vec![spelled.clone()],
        "one reference, under the spelling the Task records"
    );
    assert_eq!(
        linked.human_review.entries, before.human_review.entries,
        "approval history kept"
    );
    assert!(
        linked.human_review.is_approved()
            && linked.human_review.approved_tip() == Some(APPROVED_HEAD),
        "the approval of the approved commit stays current"
    );
    assert_eq!(
        linked.pr_publication, before.pr_publication,
        "publication record kept"
    );

    let app = tauri::test::mock_app();
    app.manage(state);
    let cleared = crate::commands::task::remove_external_ref(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        0,
        linked.external_refs[0].clone(),
    )
    .await
    .expect("the unlink succeeds")
    .expect("the task is still there");
    assert_eq!(
        cleared.pr_url, None,
        "unlinking clears the pr_url the reference named"
    );
    assert!(
        cleared.external_refs.is_empty(),
        "the one reference is removed"
    );
}

/// Check now asks the same question as the refresh: the answer's
/// full head decides the move and the run is ended only with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_now_moves_a_correction_only_at_its_approved_head() {
    use crate::domain::publication::PublicationState;
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    for (head, expected) in [
        (APPROVED_HEAD, TaskStatus::PrCreated),
        (OTHER_HEAD, TaskStatus::HumanReview),
    ] {
        let _mock = MockGh::setup(CORRECTION_PR, &open_at(head));
        let (state, _tmp) = build_test_state().await;
        let executor = attach_test_executor(&state);
        let task_id =
            seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        stamp_correction(&state, task_id, Some(PublicationState::Published {})).await;
        let owner = executor
            .register_fake_running_execution_for_test(task_id)
            .await;
        let before = state.task.tasks.read().await[&task_id].clone();
        let app = tauri::test::mock_app();
        app.manage(state);

        refresh_pr_status(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("check now records the answer");
        let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
        assert_eq!(after.status, expected, "head {head}");
        assert_eq!(
            owner.load(std::sync::atomic::Ordering::SeqCst),
            expected == TaskStatus::PrCreated,
            "the run is ended only when the Task moves (head {head})"
        );
        assert_eq!(after.branch_name, before.branch_name);
        assert_eq!(recorded_pr_state(&after).as_deref(), Some("OPEN"));
    }
}

/// Check now holds a correction unless the same answer carries all
/// of G2's evidence, and a closure during a run keeps that run.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_now_holds_a_correction_without_full_delivery_evidence() {
    use crate::domain::publication::PublicationState;
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let cases: Vec<(&str, String, Option<PublicationState>, TaskStatus)> = vec![
        (
            "an absent head",
            r#"{"state":"OPEN"}"#.to_string(),
            Some(PublicationState::Published {}),
            TaskStatus::HumanReview,
        ),
        (
            "a missing publication record",
            open_at(APPROVED_HEAD),
            None,
            TaskStatus::HumanReview,
        ),
        (
            "a pending publication record",
            open_at(APPROVED_HEAD),
            Some(PublicationState::Pending {}),
            TaskStatus::HumanReview,
        ),
        (
            "a closed pull request during a run",
            r#"{"state":"CLOSED"}"#.to_string(),
            Some(PublicationState::Published {}),
            TaskStatus::InProgress,
        ),
    ];
    for (why, json, publication, status) in cases {
        let _mock = MockGh::setup(CORRECTION_PR, &json);
        let (state, _tmp) = build_test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), status.clone()).await;
        stamp_correction(&state, task_id, publication).await;
        let checkout = sentinel_checkout();
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&task_id)
            .unwrap()
            .worktree_path = Some(checkout.path().display().to_string());
        let owner = executor
            .register_fake_running_execution_for_test(task_id)
            .await;
        let before = state.task.tasks.read().await[&task_id].clone();
        let app = tauri::test::mock_app();
        app.manage(state);

        refresh_pr_status(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("check now records the answer");
        let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
        assert_eq!(after.status, status, "{why}");
        assert!(
            !owner.load(Ordering::SeqCst),
            "{why}: the owner is not ended"
        );
        assert_eq!(
            after.branch_name, before.branch_name,
            "{why}: checkout branch"
        );
        assert_eq!(
            after.worktree_path, before.worktree_path,
            "{why}: checkout path"
        );
        assert!(
            sentinel_kept(&checkout),
            "{why}: the checkout's sentinel is kept"
        );
        assert!(
            after.human_review.is_approved()
                && after.human_review.approved_tip() == Some(APPROVED_HEAD),
            "{why}: the approval of the approved commit stays current"
        );
        assert_eq!(after.error_message, before.error_message, "{why}");
    }
}

/// An approved correction whose pull request has not been read yet.
/// The cache holds no reading, so the first one published is the
/// refresh's own, and each test places its barrier around it.
#[cfg(unix)]
async fn open_correction_fixture() -> (
    crate::AppState,
    Uuid,
    std::sync::Arc<crate::queue::TaskExecutor>,
    tempfile::TempDir,
    MockGh,
) {
    use crate::domain::publication::PublicationState;
    let mock = MockGh::setup(CORRECTION_PR, &open_at(APPROVED_HEAD));
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(&state, task_id, Some(PublicationState::Published {})).await;
    (state, task_id, executor, tmp, mock)
}

/// An OPEN reading at `head`, as GitHub reports it.
fn open_reading(head: &str) -> crate::pr_status::PrStatus {
    use crate::pr_status::{ChecksState, PrState, PrStatus};
    PrStatus {
        state: PrState::Open,
        checks: ChecksState::Passing,
        failing_checks: vec![],
        failing_check_count: 0,
        review_decision: None,
        mergeable: None,
        merge_commit: None,
        head_oid: Some(head.to_string()),
        base_ref_name: None,
    }
}

/// Waits, bounded, until a refresh publishes a reading for `key`,
/// and returns that reading.
async fn await_published_reading(
    statuses: &crate::pr_status::PrStatuses,
    key: &crate::pr_status::PrKey,
) -> crate::pr_status::PrObservation {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(entry) = statuses.get(key) {
                if let Some(status) = entry.status {
                    return crate::pr_status::PrObservation {
                        key: key.clone(),
                        generation: entry.generation,
                        status,
                    };
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the refresh did not publish its reading of pull request #{} within 10s",
            key.number
        )
    })
}

/// The barrier between a route's publication and its admission.
/// Waits for the valid OPEN answer at the approved head to be
/// published, then, when `superseding` is set, publishes a newer
/// OPEN reading at that head with its own generation. Returns
/// with the route still ahead of its admission.
async fn barrier_before_admission(
    statuses: &crate::pr_status::PrStatuses,
    key: &crate::pr_status::PrKey,
    superseding: Option<&str>,
) {
    let published = await_published_reading(statuses, key).await;
    assert!(
        matches!(published.status.state, crate::pr_status::PrState::Open)
            && published.status.head_oid.as_deref() == Some(APPROVED_HEAD),
        "the barrier sees the valid OPEN answer at the approved head"
    );
    if let Some(head) = superseding {
        statuses.remember(key, open_reading(head));
        let newer = statuses.get(key).expect("the newer reading is published");
        assert!(
            newer.generation > published.generation,
            "the newer reading has its own generation"
        );
        assert_eq!(newer.status.and_then(|s| s.head_oid).as_deref(), Some(head));
    }
}

/// What one route did across its barrier: the Task before and
/// after, whether the correction run was ended, the route's
/// answer, and the head the cache holds at the end.
struct BarrierRun {
    before: crate::domain::task::Task,
    after: crate::domain::task::Task,
    owner_ended: bool,
    answer: Result<(), String>,
    cached_head: Option<String>,
}

/// Check now on the approved correction, across the barrier. The
/// barrier holds the answer's application at its admission point:
/// the application reads the projects gate after the answer is
/// published and before it takes the lease, so the gate is held
/// until the barrier has run.
#[cfg(unix)]
async fn check_now_across_barrier(superseding: Option<&str>) -> BarrierRun {
    use tauri::Manager;
    let (state, task_id, executor, _tmp, _mock) = open_correction_fixture().await;
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let key = crate::pr_status::PrKey::new("testorg/testrepo", 9);
    let statuses = state.pr_statuses.clone();
    let projects = state.project.projects.clone();
    let gate = projects.write().await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let (answer, ()) = tokio::join!(
        refresh_pr_status(GuiMutation::untracked(), app.state(), task_id.to_string()),
        async move {
            barrier_before_admission(&statuses, &key, superseding).await;
            drop(gate);
        }
    );
    let state = app.state::<crate::AppState>();
    let after = state.task.tasks.read().await[&task_id].clone();
    let cached_head = state
        .pr_statuses
        .get(&crate::pr_status::PrKey::new("testorg/testrepo", 9))
        .and_then(|e| e.status)
        .and_then(|s| s.head_oid);
    BarrierRun {
        before,
        after,
        owner_ended: owner.load(std::sync::atomic::Ordering::SeqCst),
        answer: answer.map(|_| ()),
        cached_head,
    }
}

/// The explicit refresh on the approved correction, across the
/// barrier. The lease is held from before the call, so the
/// refresh's answer waits for it at admission.
#[cfg(unix)]
async fn refresh_task_pr_state_across_barrier(superseding: Option<&str>) -> BarrierRun {
    use tauri::Manager;
    let (state, task_id, executor, _tmp, _mock) = open_correction_fixture().await;
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let key = crate::pr_status::PrKey::new("testorg/testrepo", 9);
    let statuses = state.pr_statuses.clone();
    let lease = state
        .task_lifecycle_locks
        .acquire(task_id)
        .await
        .expect("the lease is free");
    let app = tauri::test::mock_app();
    app.manage(state);

    let (answer, ()) = tokio::join!(
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string()),
        async move {
            barrier_before_admission(&statuses, &key, superseding).await;
            drop(lease);
        }
    );
    let state = app.state::<crate::AppState>();
    let after = state.task.tasks.read().await[&task_id].clone();
    let cached_head = state
        .pr_statuses
        .get(&crate::pr_status::PrKey::new("testorg/testrepo", 9))
        .and_then(|e| e.status)
        .and_then(|s| s.head_oid);
    BarrierRun {
        before,
        after,
        owner_ended: owner.load(std::sync::atomic::Ordering::SeqCst),
        answer: answer.map(|_| ()),
        cached_head,
    }
}

/// Check now's superseded OPEN answer is refused at admission: the
/// newer reading replaces it after publication, so nothing is
/// ended or written, and the newer reading stays cached.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_now_does_not_move_a_correction_on_an_open_answer_a_newer_reading_replaced() {
    let _guard = PATH_LOCK.lock().await;
    let run = check_now_across_barrier(Some(OTHER_HEAD)).await;
    run.answer.expect("check now answers");

    assert_eq!(run.after.status, TaskStatus::HumanReview);
    assert!(!run.owner_ended, "the correction run is not ended");
    assert!(
        run.after.human_review.is_approved()
            && run.after.human_review.approved_tip() == Some(APPROVED_HEAD),
        "the approval of the approved commit stays current"
    );
    assert_eq!(
        run.after.human_review.entries,
        run.before.human_review.entries
    );
    assert_eq!(
        run.after.worktree_path, run.before.worktree_path,
        "checkout path"
    );
    assert_eq!(
        run.after.branch_name, run.before.branch_name,
        "checkout branch"
    );
    assert_eq!(
        run.after.pr_publication, run.before.pr_publication,
        "publication record"
    );
    assert_eq!(
        run.after.external_refs, run.before.external_refs,
        "linked references"
    );
    assert_eq!(
        recorded_pr_state(&run.after),
        recorded_pr_state(&run.before),
        "nothing recorded"
    );
    assert_eq!(
        run.cached_head.as_deref(),
        Some(OTHER_HEAD),
        "the newer reading is kept"
    );
}

/// Positive control for the test above: with no newer reading, the
/// same barrier admits the answer and the approved correction moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_now_moves_a_correction_across_the_same_barrier_without_a_newer_reading() {
    let _guard = PATH_LOCK.lock().await;
    let run = check_now_across_barrier(None).await;
    run.answer.expect("check now answers");

    assert_eq!(run.after.status, TaskStatus::PrCreated);
    assert!(
        run.owner_ended,
        "the admitted answer ends the correction run"
    );
    assert_eq!(run.cached_head.as_deref(), Some(APPROVED_HEAD));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_refuses_an_open_answer_a_newer_reading_replaced() {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_task_pr_state_across_barrier(Some(OTHER_HEAD)).await;
    let error = run.answer.expect_err("a superseded answer is refused");
    assert!(
        error.contains("arrived while GitHub was being asked"),
        "refused at admission, not at publication: {error}"
    );

    assert_eq!(run.after.status, TaskStatus::HumanReview);
    assert!(!run.owner_ended, "the correction run is not ended");
    assert!(
        run.after.human_review.is_approved()
            && run.after.human_review.approved_tip() == Some(APPROVED_HEAD),
        "the approval of the approved commit stays current"
    );
    assert_eq!(
        run.after.human_review.entries,
        run.before.human_review.entries
    );
    assert_eq!(
        run.after.worktree_path, run.before.worktree_path,
        "checkout path"
    );
    assert_eq!(
        run.after.pr_publication, run.before.pr_publication,
        "publication record"
    );
    assert_eq!(
        run.after.external_refs, run.before.external_refs,
        "linked references"
    );
    assert_eq!(
        recorded_pr_state(&run.after),
        recorded_pr_state(&run.before),
        "nothing recorded"
    );
    assert_eq!(
        run.cached_head.as_deref(),
        Some(OTHER_HEAD),
        "the newer reading is kept"
    );
}

/// Positive control for the refresh: with no newer reading, the
/// same barrier admits the answer and the approved correction moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_moves_a_correction_across_the_same_barrier_without_a_newer_reading(
) {
    let _guard = PATH_LOCK.lock().await;
    let run = refresh_task_pr_state_across_barrier(None).await;
    run.answer.expect("the refresh answers");

    assert_eq!(run.after.status, TaskStatus::PrCreated);
    assert!(
        run.owner_ended,
        "the admitted answer ends the correction run"
    );
    assert_eq!(run.cached_head.as_deref(), Some(APPROVED_HEAD));
}

/// PR link, refused before any owner ends: the link's answer is
/// published, then a newer OPEN at another head lands while the
/// Task lifecycle lease is still held by the test. The link waits
/// for that lease at admission, so the answer is stale when it is
/// checked and nothing is recorded.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn pr_link_refuses_an_answer_a_newer_reading_replaced_before_admission() {
    use crate::pr_status::{ChecksState, PrKey, PrState, PrStatus};
    use std::sync::atomic::Ordering;
    let _guard = PATH_LOCK.lock().await;
    let (state, task_id, executor, _tmp, _mock) = correction_at_approved_head().await;
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let key = PrKey::new("testorg/testrepo", 9);
    let statuses = state.pr_statuses.clone();
    let lease = state
        .task_lifecycle_locks
        .acquire(task_id)
        .await
        .expect("the lease is free");

    let (answer, ()) = tokio::join!(
        link_pr_to_task_reserved(&state, task_id, CORRECTION_PR, None),
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while statuses.get(&key).and_then(|e| e.status).is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the link has read the PR status before it waits for the lease");
            statuses.remember(
                &key,
                PrStatus {
                    state: PrState::Open,
                    checks: ChecksState::Passing,
                    failing_checks: vec![],
                    failing_check_count: 0,
                    review_decision: None,
                    mergeable: None,
                    merge_commit: None,
                    head_oid: Some(OTHER_HEAD.to_string()),
                    base_ref_name: None,
                },
            );
            drop(lease);
        },
    );
    assert!(
        answer.is_err(),
        "a superseded answer is refused: {answer:?}"
    );

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        !owner.load(Ordering::SeqCst),
        "the correction run is not ended"
    );
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert!(
        after.human_review.is_approved()
            && after.human_review.approved_tip() == Some(APPROVED_HEAD),
        "the approval of the approved commit stays current"
    );
    assert_eq!(after.human_review.entries, before.human_review.entries);
    assert_eq!(
        after.pr_publication, before.pr_publication,
        "publication record"
    );
    assert_eq!(after.worktree_path, before.worktree_path, "checkout path");
    assert_eq!(
        recorded_pr_state(&after),
        recorded_pr_state(&before),
        "nothing recorded"
    );
}

/// A first link whose read the cache refuses as superseded is not an
/// unavailable status. Superseded deterministically: a reading stamped
/// after this read starts is already published, so the read's own
/// result is refused. The first-link fallback must not record from
/// it, so the task keeps its status, link and references.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_first_link_is_refused_and_not_recorded_as_unavailable() {
    use crate::pr_status::{ChecksState, PrKey, PrState, PrStatus};
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(OTHER_HEAD));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&task_id).unwrap();
        t.human_review.record_arrival();
        t.human_review
            .approve(Some(APPROVED_HEAD.to_string()), chrono::Utc::now());
    }
    let before = state.task.tasks.read().await[&task_id].clone();
    let newer = PrStatus {
        state: PrState::Open,
        checks: ChecksState::Passing,
        failing_checks: vec![],
        failing_check_count: 0,
        review_decision: None,
        mergeable: None,
        merge_commit: None,
        head_oid: Some(OTHER_HEAD.to_string()),
        base_ref_name: None,
    };
    state.pr_statuses.remember_at(
        &PrKey::new("testorg/testrepo", 9),
        newer,
        chrono::Utc::now() + chrono::TimeDelta::hours(1),
    );

    let answer = link_pr_to_task(&state, task_id, CORRECTION_PR).await;
    assert!(
        matches!(answer, Err(PrLinkFailure::NotRecorded(_))),
        "a superseded read is refused, not linked as unavailable: {answer:?}"
    );
    let after = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(after.status, TaskStatus::HumanReview, "status kept");
    assert_eq!(after.pr_url, before.pr_url, "no link recorded");
    assert_eq!(
        after.external_refs, before.external_refs,
        "no reference added"
    );
}

/// A link changed while GitHub is read (here, relinked to another
/// pull request) is refused under the lease, before the owner ends or
/// anything is written. The read was of a pull request the task no
/// longer links, so it is judged as the change it is, not as a first
/// link that would move the task and relink it back.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_relink_while_the_pull_request_is_read_is_refused_before_any_effect() {
    use crate::pr_status::PrKey;
    let _guard = PATH_LOCK.lock().await;
    let (state, task_id, executor, _tmp, _mock) = correction_at_approved_head().await;
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let key = PrKey::new("testorg/testrepo", 9);
    let statuses = state.pr_statuses.clone();
    let tasks = state.task.tasks.clone();
    let lease = state
        .task_lifecycle_locks
        .acquire(task_id)
        .await
        .expect("the lease is free");
    const OTHER_PR: &str = "https://github.com/testorg/testrepo/pull/10";

    let (answer, ()) = tokio::join!(
        link_pr_to_task_reserved(&state, task_id, CORRECTION_PR, None),
        async move {
            // The read has answered, so the link has taken its snapshot
            // and is waiting for the lease this test holds.
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while statuses.get(&key).and_then(|e| e.status).is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the link has read the PR status before it waits for the lease");
            tasks.write().await.get_mut(&task_id).unwrap().pr_url = Some(OTHER_PR.to_string());
            drop(lease);
        },
    );
    assert!(
        matches!(answer, Err(PrLinkFailure::NotRecorded(_))),
        "a relink during the read is refused: {answer:?}"
    );

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        !owner.load(std::sync::atomic::Ordering::SeqCst),
        "the owner is not ended"
    );
    assert_eq!(after.status, TaskStatus::HumanReview, "status kept");
    assert_eq!(
        after.pr_url.as_deref(),
        Some(OTHER_PR),
        "the other link is kept"
    );
    assert_eq!(after.external_refs, before.external_refs, "references kept");
    assert_eq!(
        after.human_review.entries, before.human_review.entries,
        "approval history"
    );
    assert_eq!(
        after.pr_publication, before.pr_publication,
        "publication record"
    );
    assert_eq!(after.worktree_path, before.worktree_path, "checkout path");
}

/// Linking the pull request a task already links under an equivalent
/// URL (trailing slash) is the same pull request, so the correction
/// guard still applies: an OPEN pull request whose head does not
/// contain the approved commit records its state and ends no owner.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_equivalent_url_for_the_linked_pull_request_keeps_the_correction_guard() {
    use crate::domain::task::ExternalRef;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(OTHER_HEAD));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(
        &state,
        task_id,
        Some(crate::domain::publication::PublicationState::Published {}),
    )
    .await;
    let slashed = format!("{CORRECTION_PR}/");
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&task_id).unwrap();
        t.pr_url = Some(slashed.clone());
        for r in t.external_refs.iter_mut() {
            if let ExternalRef::GithubPr { url, .. } = r {
                *url = slashed.clone();
            }
        }
    }
    let owner = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();

    link_pr_to_task_reserved(&state, task_id, CORRECTION_PR, None)
        .await
        .expect("recording the state of the linked pull request succeeds");

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        !owner.load(std::sync::atomic::Ordering::SeqCst),
        "the owner is not ended"
    );
    assert_eq!(after.status, TaskStatus::HumanReview, "status kept");
    assert_eq!(
        after.pr_publication, before.pr_publication,
        "publication record"
    );
    let github_refs = after
        .external_refs
        .iter()
        .filter(|r| matches!(r, ExternalRef::GithubPr { .. }))
        .count();
    assert_eq!(
        github_refs, 1,
        "the equivalent URL is not a second reference"
    );
}

/// PR link, a newer reading published while an admitted move waits
/// on its owner: the admitted move stands, as it does for Check now.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn pr_link_keeps_an_admitted_move_when_a_newer_reading_lands_while_the_owner_ends() {
    let _guard = PATH_LOCK.lock().await;
    let (state, task_id, executor, _tmp, _mock) = correction_at_approved_head().await;
    let gated = executor
        .register_gated_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let statuses = state.pr_statuses.clone();

    let (answer, ()) = tokio::join!(
        link_pr_to_task_reserved(&state, task_id, CORRECTION_PR, None),
        land_newer_open_while_owner_ends(&gated, &statuses),
    );
    answer.expect("the link records the admitted move");

    let after = state.task.tasks.read().await[&task_id].clone();
    assert!(
        gated.cancel_seen.load(std::sync::atomic::Ordering::SeqCst),
        "the owner was ended"
    );
    assert_admitted_move_kept(&after, &before, "pr link");
}

/// A published correction approved at APPROVED_HEAD, with no newer
/// reading cached, so the first freshness check passes and the
/// owner end is the next effect.
#[cfg(unix)]
async fn correction_at_approved_head() -> (
    crate::AppState,
    Uuid,
    std::sync::Arc<crate::queue::TaskExecutor>,
    tempfile::TempDir,
    MockGh,
) {
    use crate::domain::publication::PublicationState;
    let mock = MockGh::setup(CORRECTION_PR, &open_at(APPROVED_HEAD));
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    stamp_correction(&state, task_id, Some(PublicationState::Published {})).await;
    (state, task_id, executor, tmp, mock)
}

/// Lands a newer OPEN reading at OTHER_HEAD after the observation's
/// first freshness check and while its owner is being ended. The
/// owner's cancellation is the first effect after that check, so
/// the gate waits until it is seen, caches the newer reading, and
/// only then lets the owner finish. Both futures are polled by the
/// same task, so this is a fixed ordering, not a timed one.
#[cfg(unix)]
async fn land_newer_open_while_owner_ends(
    gated: &crate::queue::executor::GatedOwner,
    statuses: &crate::pr_status::PrStatuses,
) {
    use crate::pr_status::{ChecksState, PrKey, PrState, PrStatus};
    use std::sync::atomic::Ordering;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !gated.cancel_seen.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the owner is told to stop");
    statuses.remember(
        &PrKey::new("testorg/testrepo", 9),
        PrStatus {
            state: PrState::Open,
            checks: ChecksState::Passing,
            failing_checks: vec![],
            failing_check_count: 0,
            review_decision: None,
            mergeable: None,
            merge_commit: None,
            head_oid: Some(OTHER_HEAD.to_string()),
            base_ref_name: None,
        },
    );
    gated
        .release
        .send(true)
        .expect("the owner is waiting for release");
}

/// An admitted move to PR Created, with the approval, publication
/// record and Checkout the same as before it.
#[cfg(unix)]
fn assert_admitted_move_kept(after: &Task, before: &Task, why: &str) {
    assert_eq!(after.status, TaskStatus::PrCreated, "{why}: admitted move");
    assert!(
        after.human_review.is_approved()
            && after.human_review.approved_tip() == Some(APPROVED_HEAD),
        "{why}: the approval of the approved commit stays current"
    );
    assert_eq!(
        after.human_review.entries, before.human_review.entries,
        "{why}: approval history"
    );
    assert_eq!(
        after.pr_publication, before.pr_publication,
        "{why}: publication record"
    );
    assert_eq!(
        after.worktree_path, before.worktree_path,
        "{why}: checkout path"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_now_keeps_an_admitted_move_when_a_newer_reading_lands_while_the_owner_ends() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let (state, task_id, executor, _tmp, _mock) = correction_at_approved_head().await;
    let gated = executor
        .register_gated_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let app = tauri::test::mock_app();
    app.manage(state);
    let statuses = app.state::<crate::AppState>().pr_statuses.clone();

    let (answer, ()) = tokio::join!(
        refresh_pr_status(GuiMutation::untracked(), app.state(), task_id.to_string()),
        land_newer_open_while_owner_ends(&gated, &statuses),
    );
    answer.expect("check now answers");

    // Admitted before the owner ended: the newer reading that landed
    // during the shutdown does not revoke the move.
    let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
    assert!(
        gated.cancel_seen.load(std::sync::atomic::Ordering::SeqCst),
        "the owner was ended"
    );
    assert_admitted_move_kept(&after, &before, "check now");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_keeps_an_admitted_move_when_a_newer_reading_lands_while_the_owner_ends(
) {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let (state, task_id, executor, _tmp, _mock) = correction_at_approved_head().await;
    let gated = executor
        .register_gated_running_execution_for_test(task_id)
        .await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let app = tauri::test::mock_app();
    app.manage(state);
    let statuses = app.state::<crate::AppState>().pr_statuses.clone();

    let (result, ()) = tokio::join!(
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string()),
        land_newer_open_while_owner_ends(&gated, &statuses),
    );
    result.expect("refresh answers");

    let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
    assert!(
        gated.cancel_seen.load(std::sync::atomic::Ordering::SeqCst),
        "the owner was ended"
    );
    assert_admitted_move_kept(&after, &before, "refresh_task_pr_state");
}

/// The first link of a pull request (Approve & Create PR) keeps the
/// move it has always made: the pull request was just opened from
/// the approved commit, and coverage reports any other head.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_first_pull_request_link_still_moves_the_task_to_pr_created() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(CORRECTION_PR, &open_at(OTHER_HEAD));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&task_id).unwrap();
        t.human_review.record_arrival();
        t.human_review
            .approve(Some(APPROVED_HEAD.to_string()), chrono::Utc::now());
    }

    link_pr_to_task(&state, task_id, CORRECTION_PR)
        .await
        .expect("linking succeeds");

    let after = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(after.status, TaskStatus::PrCreated);
    assert_eq!(after.pr_url.as_deref(), Some(CORRECTION_PR));
}

// ──────────────────────────────────────────────
// Rule D on the command side (`post-pr-corrections.md`): a merged
// answer completes a Task only when the head GitHub merged is the
// commit the Task approved. Each test forces one verdict with a fake
// `gh` answer and checks what was and was not written.
// ──────────────────────────────────────────────

const MERGED_PR: &str = "https://github.com/testorg/testrepo/pull/9";
const MERGE_TIP: &str = "2222222222222222222222222222222222222222";
const MERGE_OTHER: &str = "3333333333333333333333333333333333333333";
const MERGE_COMMIT: &str = "1111111111111111111111111111111111111111";

/// A merged `gh pr view` answer, with or without a head.
fn merged_answer(head: Option<&str>) -> String {
    let head = head
        .map(|h| format!(r#","headRefOid":"{h}""#))
        .unwrap_or_default();
    format!(r#"{{"state":"MERGED","mergeCommit":{{"oid":"{MERGE_COMMIT}"}}{head}}}"#)
}

/// Approve `tip` on the seeded Task, and link it to `MERGED_PR` with
/// its reference, as an open pull request of a PR Created Task.
async fn approve_linked(state: &crate::AppState, task_id: Uuid, tip: Option<&str>) {
    let mut tasks = state.task.tasks.write().await;
    let task = tasks.get_mut(&task_id).unwrap();
    task.pr_url = Some(MERGED_PR.to_string());
    task.external_refs.push(ExternalRef::GithubPr {
        url: MERGED_PR.to_string(),
        number: 9,
        repo: "testorg/testrepo".to_string(),
        state: None,
        merge_commit: None,
    });
    if let Some(tip) = tip {
        task.human_review
            .approve(Some(tip.to_string()), chrono::Utc::now());
    }
}

fn recorded_merge(task: &Task) -> (Option<String>, Option<String>) {
    task.external_refs
        .iter()
        .find_map(|r| match r {
            ExternalRef::GithubPr {
                state,
                merge_commit,
                ..
            } => Some((state.clone(), merge_commit.clone())),
            _ => None,
        })
        .unwrap_or((None, None))
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_completes_a_merge_at_the_approved_commit() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_TIP)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let updated =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("a delivered merge refreshes")
            .expect("the task is returned");

    assert_eq!(updated.status, TaskStatus::Done);
    assert_eq!(
        recorded_merge(&updated),
        (Some("MERGED".to_string()), Some(MERGE_COMMIT.to_string())),
        "the merge and its commit are recorded"
    );
}

/// The approved commit is not the head GitHub merged. The merge is
/// recorded with the reason; the owner is not ended, the status and
/// the approval are unchanged, and no completion runs.
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_holds_a_merge_past_the_approved_commit() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_OTHER)));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let cleaned_up = executor
        .register_fake_running_execution_for_test(task_id)
        .await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let updated =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("a held merge is recorded, not refused")
            .expect("the task is returned");

    assert!(
        !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "no owner is ended"
    );
    assert_eq!(updated.status, TaskStatus::PrCreated);
    assert_eq!(
        recorded_merge(&updated),
        (Some("MERGED".to_string()), Some(MERGE_COMMIT.to_string())),
    );
    let message = updated.error_message.unwrap_or_default();
    assert!(
        message.contains(MERGE_TIP) && message.contains(MERGE_OTHER),
        "{message}"
    );
    assert_eq!(updated.human_review.approved_tip(), Some(MERGE_TIP));
}

#[tokio::test(flavor = "multi_thread")]
async fn refreshing_a_republished_held_merge_keeps_the_same_verdict() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_OTHER)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-republished-held"),
        TaskStatus::PrCreated,
    )
    .await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let first =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("the first merge observation is recorded")
            .expect("the task is returned");
    let hold = first.merged_delivery_hold.clone().expect("Held is durable");
    assert_eq!(first.status, TaskStatus::PrCreated);

    {
        let state = app.state::<crate::AppState>();
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.human_review.record_arrival();
        task.human_review
            .approve(Some(MERGE_OTHER.to_string()), chrono::Utc::now());
        let mut publication = crate::domain::publication::PrPublication::pending(
            Uuid::new_v4(),
            MERGE_OTHER.to_string(),
            "task-branch".to_string(),
            MERGED_PR.to_string(),
            None,
            chrono::Utc::now(),
        );
        publication.state = crate::domain::publication::PublicationState::Published {};
        task.pr_publication = Some(publication);
        task.error_message = Some("a later republish changed the display text".into());
    }

    let second =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("reconciliation of the same merge succeeds")
            .expect("the task is returned");
    assert_eq!(second.status, TaskStatus::PrCreated);
    assert_eq!(second.merged_delivery_hold, Some(hold));
    assert!(second
        .error_message
        .unwrap_or_default()
        .contains("merged head"));
}

/// A premature merge: no approval is current, so the merge is held.
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_holds_a_merge_with_no_current_approval() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_TIP)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    approve_linked(&state, task_id, None).await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let updated =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("a held merge is recorded, not refused")
            .expect("the task is returned");

    assert_eq!(updated.status, TaskStatus::PrCreated);
    assert_eq!(recorded_merge(&updated).0.as_deref(), Some("MERGED"));
    assert!(updated
        .error_message
        .unwrap_or_default()
        .contains("no approval"));
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_lapse_during_owner_cleanup_records_a_stable_hold() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_TIP)));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-approval-lapse"),
        TaskStatus::PrCreated,
    )
    .await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let owner = executor
        .register_gated_running_execution_for_test(task_id)
        .await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let mut refresh = Box::pin(refresh_task_pr_state(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::select! {
            result = &mut refresh => panic!("refresh returned before owner cleanup was released: {result:?}"),
            _ = async {
                while !owner.cancel_seen.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    })
    .await
    .expect("refresh reaches owner cleanup before the gate is released");

    {
        let state = app.state::<crate::AppState>();
        let mut tasks = state.task.tasks.write().await;
        tasks
            .get_mut(&task_id)
            .unwrap()
            .human_review
            .record_arrival();
    }
    owner.release.send(true).expect("release owner cleanup");

    let updated = refresh
        .await
        .expect("a lapse after classification records a hold")
        .expect("the refreshed task is returned");
    assert_eq!(updated.status, TaskStatus::PrCreated);
    assert_eq!(
        updated
            .merged_delivery_hold
            .as_ref()
            .map(|hold| hold.head_oid.as_str()),
        Some(MERGE_TIP)
    );
    assert!(updated
        .error_message
        .unwrap_or_default()
        .contains("no approval"));
}

#[tokio::test(flavor = "multi_thread")]
async fn link_path_approval_lapse_during_owner_cleanup_records_a_hold() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_TIP)));
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-link-approval-lapse"),
        TaskStatus::InProgress,
    )
    .await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .human_review
        .approve(Some(MERGE_TIP.to_string()), chrono::Utc::now());
    let owner = executor
        .register_gated_running_execution_for_test(task_id)
        .await;

    let mut linking = Box::pin(link_pr_to_task_reserved(&state, task_id, MERGED_PR, None));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::select! {
            result = &mut linking => panic!("link returned before owner cleanup was released: {result:?}"),
            _ = async {
                while !owner.cancel_seen.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    })
    .await
    .expect("link reaches owner cleanup before the gate is released");

    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .human_review
        .record_arrival();
    owner.release.send(true).expect("release owner cleanup");

    linking
        .await
        .expect("the merge link is recorded after approval lapses");
    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_eq!(task.pr_url.as_deref(), Some(MERGED_PR));
    assert_eq!(
        task.merged_delivery_hold
            .as_ref()
            .map(|hold| hold.head_oid.as_str()),
        Some(MERGE_TIP)
    );
    assert!(task
        .error_message
        .as_deref()
        .unwrap_or_default()
        .contains("no approval"));
}

#[tokio::test(flavor = "multi_thread")]
async fn project_removal_after_held_merge_prevents_reconciliation_write() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_OTHER)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-project-removal"),
        TaskStatus::PrCreated,
    )
    .await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let held =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("a mismatched merged head is recorded as Held")
            .expect("the task is returned");
    let before = held.clone();
    assert!(held.merged_delivery_hold.is_some());

    {
        let state = app.state::<crate::AppState>();
        let mut projects = state.project.projects.write().await;
        for project in projects.values_mut() {
            project.removed_at = Some(chrono::Utc::now());
        }
    }

    let refusal =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect_err("a removed Project refuses Held reconciliation");
    assert!(
        refusal.ends_with(crate::domain::project::PROJECT_REMOVED_REFUSAL),
        "{refusal}"
    );
    let state = app.state::<crate::AppState>();
    let tasks = state.task.tasks.read().await;
    let after = tasks.get(&task_id).unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn project_removal_during_merged_read_prevents_held_recording() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let gh = GatedGh::install(&merged_answer(Some(MERGE_OTHER)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-project-removal-race"),
        TaskStatus::PrCreated,
    )
    .await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let before = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    let app = tauri::test::mock_app();
    app.manage(state);

    let refresh =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string());
    let remove_project = async {
        gh.asked().await;
        let state = app.state::<crate::AppState>();
        let project_id = state.task.tasks.read().await[&task_id].project_id;
        let removed = crate::commands::project::remove_project_gated(&state, project_id).await;
        let during = state.task.tasks.read().await[&task_id].clone();
        gh.answer();
        removed.expect("normal Project removal completes while GitHub is paused");
        during
    };
    let (refusal, during) = tokio::join!(refresh, remove_project);
    let refusal =
        refusal.expect_err("the merged GitHub answer is refused after Project removal");
    assert!(
        refusal.contains(crate::domain::project::PROJECT_REMOVED_REFUSAL),
        "{refusal}"
    );
    assert_eq!(
        serde_json::to_value(&during).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "Project removal and the paused read do not alter the Task"
    );
    let state = app.state::<crate::AppState>();
    let tasks = state.task.tasks.read().await;
    let after = tasks.get(&task_id).unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

/// A merged answer without a full head is unavailable: nothing is
/// recorded, the reference stays as it was, and the refresh says so.
#[tokio::test(flavor = "multi_thread")]
async fn refresh_task_pr_state_without_a_full_merged_head_changes_nothing() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(None));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    let app = tauri::test::mock_app();
    app.manage(state);

    let refusal =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect_err("unavailable evidence is reported");
    assert!(refusal.contains("Refresh again"), "{refusal}");

    let state = app.state::<crate::AppState>();
    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::PrCreated);
    assert_eq!(recorded_merge(task), (None, None));
    assert_eq!(task.error_message, None);
}

/// Linking a pull request already merged at the approved commit
/// completes the Task, and records the merge commit.
#[tokio::test(flavor = "multi_thread")]
async fn linking_a_pr_merged_at_the_approved_commit_completes_the_task() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_TIP)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::InProgress).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .external_refs
        .clear();

    link_pr_to_task(&state, task_id, MERGED_PR)
        .await
        .expect("a delivered merge links");

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(recorded_merge(task).1.as_deref(), Some(MERGE_COMMIT));
}

/// Linking a pull request merged at another head holds the Task: the
/// merge is recorded with the reason, and the status stays where it was.
#[tokio::test(flavor = "multi_thread")]
async fn linking_a_pr_merged_at_another_head_holds_the_task() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(Some(MERGE_OTHER)));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::InProgress).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .external_refs
        .clear();

    link_pr_to_task(&state, task_id, MERGED_PR)
        .await
        .expect("a held merge links and is recorded");

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_eq!(recorded_merge(task).0.as_deref(), Some("MERGED"));
    let message = task.error_message.clone().unwrap_or_default();
    assert!(
        message.contains(MERGE_TIP) && message.contains(MERGE_OTHER),
        "{message}"
    );
}

/// Without a full merged head, linking records only the link: no merged
/// state, no merge commit, and no completion.
#[tokio::test(flavor = "multi_thread")]
async fn linking_a_merged_pr_without_a_full_head_records_only_the_link() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", &merged_answer(None));
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::InProgress).await;
    approve_linked(&state, task_id, Some(MERGE_TIP)).await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .external_refs
        .clear();

    link_pr_to_task(&state, task_id, MERGED_PR)
        .await
        .expect("the link is recorded");

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.pr_url.as_deref(), Some(MERGED_PR));
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_ne!(
        recorded_merge(task).0.as_deref(),
        Some("MERGED"),
        "no merged state"
    );
    assert_eq!(recorded_merge(task).1, None, "no merge commit");
}

mod pending_local_integration;

// ──────────────────────────────────────────────
// A refresh decided before the lease is held (issue #192 follow-up)
// ──────────────────────────────────────────────

/// A `gh` whose `pr view` announces that it was asked, then holds
/// its answer until the test releases it: the controlled GitHub
/// response that lets a test change the task while the lookup is
/// in flight, in a fixed order and without sleeping on a guess.
#[cfg(unix)]
struct GatedGh {
    _tmp: tempfile::TempDir,
    entered: PathBuf,
    gate: PathBuf,
    saved_path: Option<String>,
}

#[cfg(unix)]
impl GatedGh {
    fn install(state_json: &str) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let entered = tmp.path().join("entered");
        let gate = tmp.path().join("gate");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *'pr view'*) : > {entered:?}; while [ ! -e {gate:?} ]; do sleep 0.01; done; printf '%s' {state_json:?} ;;\n  *) printf '{{}}' ;;\nesac\n"
        );
        // Created by `cp`, never by this process: a descriptor this
        // process holds open for writing can be inherited by a child
        // another test thread forks, and `execve` of the file then
        // fails with ETXTBSY (see `pr_status::tests::process::script`).
        let source = tmp.path().join("gh.source");
        write_executable(&source, &script);
        let copied = std::process::Command::new("/bin/cp")
            .arg(&source)
            .arg(bin_dir.join("gh"))
            .status()
            .unwrap();
        assert!(copied.success(), "could not create the fake gh: {copied}");
        std::fs::remove_file(&source).unwrap();
        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }
        GatedGh {
            _tmp: tmp,
            entered,
            gate,
            saved_path,
        }
    }

    /// Bounded, so a refresh that never reaches `gh` fails the
    /// test instead of hanging it.
    async fn asked(&self) {
        let waiting = async {
            while !self.entered.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
            .await
            .expect("the refresh never asked GitHub");
    }

    fn answer(&self) {
        std::fs::write(&self.gate, b"").unwrap();
    }
}

#[cfg(unix)]
impl Drop for GatedGh {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

const PR_A: &str = "https://github.com/owner/repo/pull/7";
const PR_B: &str = "https://github.com/owner/repo/pull/8";
const PR_OTHER: &str = "https://github.com/other/repo/pull/7";

fn pr_link(url: &str, state: &str) -> crate::domain::task::ExternalRef {
    parse_pr_url_to_ref_with_state(url, state)
}

fn parse_pr_url_to_ref_with_state(url: &str, state: &str) -> crate::domain::task::ExternalRef {
    match parse_pr_url_to_ref(url).expect("a pull request URL") {
        crate::domain::task::ExternalRef::GithubPr {
            url, number, repo, ..
        } => crate::domain::task::ExternalRef::GithubPr {
            url,
            number,
            repo,
            state: Some(state.to_string()),
            merge_commit: None,
        },
        other => other,
    }
}

/// What changes the task while the lookup is out.
enum WhileAsking {
    Nothing,
    /// The user removes the first reference.
    Unlink,
    /// The delivery is relinked to another pull request.
    Relink(&'static str),
    /// The task's file stops accepting writes.
    BlockStorage,
}

struct Refreshed {
    result: Result<Option<Task>, String>,
    /// The task once the change made while asking had landed, and
    /// before GitHub answered.
    during: Task,
    after: Task,
    _tmp: tempfile::TempDir,
}

/// Seed a task in `status` shaped by `fixture`, start a manual
/// refresh, apply `change` once GitHub has been asked and before
/// it answers `answer`, then let it answer.
#[cfg(unix)]
async fn refresh_while(
    answer: &str,
    status: TaskStatus,
    fixture: impl FnOnce(&mut Task),
    change: WhileAsking,
) -> Refreshed {
    use tauri::Manager;
    let gh = GatedGh::install(&format!(r#"{{"state":"{answer}"}}"#));
    let (state, tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-branch"), status).await;
    {
        let mut tasks = state.task.tasks.write().await;
        fixture(tasks.get_mut(&task_id).unwrap());
    }
    let app = tauri::test::mock_app();
    app.manage(state);

    let refresh =
        refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string());
    let driver = async {
        gh.asked().await;
        let st = app.state::<crate::AppState>();
        match change {
            WhileAsking::Nothing => {}
            WhileAsking::Unlink => {
                crate::commands::task::remove_external_ref_serialized(
                    &st.task.tasks,
                    &st.storage,
                    &st.task_lifecycle_locks,
                    task_id,
                    0,
                )
                .await
                .expect("unlinking succeeds");
            }
            WhileAsking::Relink(url) => {
                crate::commands::task::link_pr(
                    GuiMutation::untracked(),
                    app.state(),
                    task_id.to_string(),
                    url.to_string(),
                )
                .await
                .expect("relinking succeeds");
            }
            WhileAsking::BlockStorage => {
                std::fs::create_dir_all(st.storage.paths().config_dir()).unwrap();
                block_task_persistence(&st.storage);
            }
        }
        let during = st.task.tasks.read().await[&task_id].clone();
        gh.answer();
        during
    };
    let (result, during) = tokio::join!(refresh, driver);
    let after = app.state::<crate::AppState>().task.tasks.read().await[&task_id].clone();
    Refreshed {
        result,
        during,
        after,
        _tmp: tmp,
    }
}

fn pr_events(task: &Task) -> usize {
    task.activity
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                crate::domain::task::ActivityKind::PrMerged { .. }
                    | crate::domain::task::ActivityKind::PrClosed { .. }
            )
        })
        .count()
}

fn delivered_through(task: &mut Task, url: &str) {
    task.pr_url = Some(url.to_string());
    task.external_refs.push(pr_link(url, "OPEN"));
}

/// Unlink wins: whatever GitHub says afterwards, a task that no
/// longer links the pull request is not completed, moved,
/// stopped, written or given activity for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_for_an_unlinked_pull_request_changes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    for answer in ["MERGED", "CLOSED", "OPEN"] {
        let r = refresh_while(
            answer,
            TaskStatus::HumanReview,
            |t| delivered_through(t, PR_A),
            WhileAsking::Unlink,
        )
        .await;
        let message = r
            .result
            .expect_err(&format!("{answer}: a stale answer is refused"));
        assert!(message.contains("link changed"), "{answer}: {message}");
        assert_eq!(
            r.during.pr_url, None,
            "{answer}: unlinking cleared the delivery that named it"
        );
        assert!(r.during.external_refs.is_empty());
        assert_eq!(r.after.status, TaskStatus::HumanReview, "{answer}");
        assert_eq!(
            r.after.updated_at, r.during.updated_at,
            "{answer}: nothing was written"
        );
        assert_eq!(r.after.error_message, None, "{answer}");
        assert_eq!(
            r.after.worktree_path, r.during.worktree_path,
            "{answer}: checkout untouched"
        );
        assert!(!r.after.cleanup_in_flight, "{answer}");
        assert_eq!(pr_events(&r.after), 0, "{answer}: no false PR activity");
    }
}

/// The delivery is relinked from A to B while A is being asked
/// about: A's answer applies to neither the task's state nor B.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_for_a_replaced_pull_request_changes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let r = refresh_while(
        "MERGED",
        TaskStatus::PrCreated,
        |t| delivered_through(t, PR_A),
        WhileAsking::Relink(PR_B),
    )
    .await;
    assert!(r.result.is_err(), "the stale answer is refused");
    assert_eq!(r.during.pr_url.as_deref(), Some(PR_B));
    assert_eq!(r.after.status, TaskStatus::PrCreated);
    assert_eq!(
        r.after.updated_at, r.during.updated_at,
        "nothing was written"
    );
    assert_eq!(pr_events(&r.after), 0);
    for ref_ in &r.after.external_refs {
        assert!(
            matches!(ref_, crate::domain::task::ExternalRef::GithubPr { state, .. } if state.as_deref() == Some("OPEN")),
            "neither A nor B was marked: {ref_:?}"
        );
    }
}

/// Same pull request number in two repositories: unlinking the
/// first leaves `other/repo#7`, which is not the pull request that
/// was asked about and authorizes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn another_repositorys_pull_request_does_not_authorize_a_refresh() {
    let _guard = PATH_LOCK.lock().await;
    let r = refresh_while(
        "MERGED",
        TaskStatus::PrCreated,
        |t| {
            delivered_through(t, PR_A);
            t.external_refs.push(pr_link(PR_OTHER, "OPEN"));
        },
        WhileAsking::Unlink,
    )
    .await;
    assert!(r.result.is_err());
    assert_eq!(r.after.status, TaskStatus::PrCreated);
    assert_eq!(r.after.updated_at, r.during.updated_at);
    assert_eq!(pr_events(&r.after), 0);
    assert_eq!(r.after.external_refs.len(), 1);
}

/// A pending local integration stays recoverable when the unlink
/// wins, with its approval and record exactly as they were.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_refresh_leaves_a_pending_integration_recoverable() {
    let _guard = PATH_LOCK.lock().await;
    let pin = crate::domain::LocalIntegration {
        state: crate::domain::IntegrationState::Pending,
        target_branch: "target".to_string(),
        target_old_oid: "0".repeat(40),
        approved_tip: "1".repeat(40),
        result_oid: "2".repeat(40),
        strategy: crate::domain::IntegrationStrategy::FastForward,
        checkout_path: None,
        started_at: chrono::Utc::now(),
        completed_at: None,
        completes_task: false,
    };
    let r = refresh_while(
        "MERGED",
        TaskStatus::HumanReview,
        |t| {
            delivered_through(t, PR_A);
            t.human_review
                .approve(Some(pin.approved_tip.clone()), chrono::Utc::now());
            t.local_integration = Some(pin.clone());
        },
        WhileAsking::Unlink,
    )
    .await;
    assert!(r.result.is_err());
    assert_eq!(r.after.status, TaskStatus::HumanReview);
    assert_eq!(r.after.local_integration, r.during.local_integration);
    assert_eq!(r.after.human_review, r.during.human_review);
    assert_eq!(r.after.error_message, None);
    assert!(
        r.after.integration_unfinished_refusal().is_some(),
        "Resume and Discard still apply"
    );
    assert_eq!(r.after.updated_at, r.during.updated_at);
}

/// Link still present: the refresh records what GitHub says, for a
/// task with a reference and for a legacy task that only has
/// `pr_url`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_for_the_linked_pull_request_still_records_it() {
    let _guard = PATH_LOCK.lock().await;
    let linked = refresh_while(
        "CLOSED",
        TaskStatus::HumanReview,
        |t| delivered_through(t, PR_A),
        WhileAsking::Nothing,
    )
    .await;
    let after = linked.result.expect("refresh succeeds").expect("task");
    // G1: a closure during a published correction records only the
    // pull request's state. The status is kept.
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert!(after.external_refs.iter().any(
        |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. } if state.as_deref() == Some("CLOSED"))
    ));
    assert_eq!(pr_events(&after), 1);

    let legacy = refresh_while(
        "CLOSED",
        TaskStatus::HumanReview,
        |t| t.pr_url = Some(PR_A.to_string()),
        WhileAsking::Nothing,
    )
    .await;
    let after = legacy
        .result
        .expect("a pr_url-only task is still linked")
        .expect("task");
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(after.pr_url.as_deref(), Some(PR_A));
    // The observed closure is persisted as a reference to the pull
    // request, created from the admitted observation, not only cached.
    assert!(
        after.external_refs.iter().any(|r| matches!(
            r,
            crate::domain::task::ExternalRef::GithubPr { url, state, .. }
                if url == PR_A && state.as_deref() == Some("CLOSED")
        )),
        "the legacy pull request reference records CLOSED: {:?}",
        after.external_refs
    );
}

/// A write that fails during a valid refresh is reported and
/// leaves the board as it was: no in-memory-only change.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_during_a_refresh_is_reported_and_changes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let r = refresh_while(
        "CLOSED",
        TaskStatus::HumanReview,
        |t| delivered_through(t, PR_A),
        WhileAsking::BlockStorage,
    )
    .await;
    assert!(r.result.is_err(), "the failed write is reported");
    assert_eq!(
        r.after.status,
        TaskStatus::HumanReview,
        "no in-memory-only change"
    );
    assert!(r.after.external_refs.iter().all(
        |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. } if state.as_deref() == Some("OPEN"))
    ));
}

/// Unlinking removes the `pr_url` that names the pull request, and
/// only that one, durably; a legacy task keeps its `pr_url`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unlinking_clears_only_the_delivery_that_names_the_pull_request() {
    let (state, _tmp) = build_test_state().await;
    let id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&id).unwrap();
        delivered_through(t, PR_B);
        t.external_refs.insert(0, pr_link(PR_A, "OPEN"));
    }
    let remove = |index| {
        crate::commands::task::remove_external_ref_serialized(
            &state.task.tasks,
            &state.storage,
            &state.task_lifecycle_locks,
            id,
            index,
        )
    };
    let kept = remove(0).await.unwrap().unwrap();
    assert_eq!(kept.pr_url.as_deref(), Some(PR_B), "A was not the delivery");
    let cleared = remove(0).await.unwrap().unwrap();
    assert_eq!(cleared.pr_url, None, "B was, and is cleared with it");
    assert!(cleared.external_refs.is_empty());
    let on_disk = state
        .storage
        .load_project_tasks(cleared.project_id)
        .unwrap()
        .into_iter()
        .find(|t| t.id == id)
        .unwrap();
    assert_eq!(on_disk.pr_url, None);

    let legacy = seed_task(&state, "/tmp", Some("task-legacy"), TaskStatus::PrCreated).await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&legacy)
        .unwrap()
        .pr_url = Some(PR_A.to_string());
    let task = crate::commands::task::remove_external_ref_serialized(
        &state.task.tasks,
        &state.storage,
        &state.task_lifecycle_locks,
        legacy,
        0,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        task.pr_url.as_deref(),
        Some(PR_A),
        "nothing to unlink on a pr_url-only task"
    );
}

/// Another removal shifts a different pull request into the chosen
/// position while the removal waits for the lease: nothing is
/// removed and no `pr_url` is cleared for a link nobody chose.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_removal_never_removes_a_reference_that_moved_into_its_position() {
    use futures::FutureExt;
    let (state, _tmp) = build_test_state().await;
    let id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&id).unwrap();
        t.external_refs
            .push(crate::domain::task::ExternalRef::LinearTicket {
                id: "L-1".to_string(),
            });
        t.external_refs.push(pr_link(PR_A, "OPEN"));
        delivered_through(t, PR_B);
    }
    let remove = |index| {
        crate::commands::task::remove_external_ref_serialized(
            &state.task.tasks,
            &state.storage,
            &state.task_lifecycle_locks,
            id,
            index,
        )
    };
    let lease = state.task_lifecycle_locks.acquire(id).await.unwrap();
    // Chosen: pull request A at index 1. It waits for the lease.
    let mut waiting = Box::pin(remove(1));
    assert!(waiting.as_mut().now_or_never().is_none());
    // The ticket before it is removed meanwhile, with no lease, so
    // pull request B now sits at index 1.
    remove(0).await.unwrap().unwrap();
    drop(lease);

    let refused = waiting
        .await
        .expect_err("the chosen reference is no longer there");
    assert!(refused.contains("changed"), "{refused}");
    let task = state.task.tasks.read().await[&id].clone();
    assert_eq!(task.external_refs.len(), 2, "nothing was removed");
    assert_eq!(
        task.pr_url.as_deref(),
        Some(PR_B),
        "and the delivery was not cleared"
    );
}

/// Replacing the delivery waits for the lifecycle lease, as
/// unlinking does.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn relinking_waits_for_the_lifecycle_lease() {
    use futures::FutureExt;
    use tauri::Manager;
    let (state, _tmp) = build_test_state().await;
    let id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::PrCreated).await;
    let lease = state.task_lifecycle_locks.acquire(id).await.unwrap();
    let app = tauri::test::mock_app();
    app.manage(state);
    let mut relink = Box::pin(crate::commands::task::link_pr(
        GuiMutation::untracked(),
        app.state(),
        id.to_string(),
        PR_B.to_string(),
    ));
    assert!(
        relink.as_mut().now_or_never().is_none(),
        "blocked by the lease holder"
    );
    assert_eq!(
        app.state::<crate::AppState>().task.tasks.read().await[&id].pr_url,
        None
    );
    drop(lease);
    let task = relink.await.unwrap().unwrap();
    assert_eq!(task.pr_url.as_deref(), Some(PR_B));
}

// ──────────────────────────────────────────────
// Unit 5C3 evidence-closure pass (final): the three gaps this
// unit's own report recorded and left open in §24 items 4/5/6 --
// `recover_private_email_and_create_pr`'s early ownership guard,
// `address_pr_review`'s full-command stale-write safety, and
// retry-after-partial-success not creating a duplicate PR.
// ──────────────────────────────────────────────

/// Group-2 item 4, case A: `recover_private_email_and_create_pr`'s
/// own early `reserve_task_for_pr_side_effect` call ends a live
/// owner strictly *before* `rewrite_branch_tip_author` -- not
/// merely "by the time the whole command returns". Proven
/// structurally: the fake owner's cancellation probe
/// reads the branch tip's author email synchronously, inside the
/// same `tokio::spawn`ed future `end_task_owners_under_lease`
/// joins to completion -- so whatever it observes is guaranteed
/// to have happened before `reserve_task_for_pr_side_effect(...)
/// .await` can return, which is strictly before
/// this function's next statement can run. If the probe ever saw
/// the *rewritten* email, ownership would have been ended too
/// late (or not by this function's own guard at all).
#[tokio::test(flavor = "multi_thread")]
async fn recover_private_email_ends_a_live_owner_before_rewriting_the_branch_tip_author() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/77",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.get_mut(&task_id).unwrap().worktree_path =
            Some(repo.checkout.to_str().unwrap().to_string());
    }

    let observed_author_at_cleanup: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let probe_checkout = repo.checkout.clone();
    let probe_slot = observed_author_at_cleanup.clone();
    let cleaned_up = executor
        .register_fake_running_execution_with_probe_for_test(task_id, move || {
            let output = StdCommand::new("git")
                .args(["show", "-s", "--format=%ae", "refs/heads/task-branch"])
                .current_dir(&probe_checkout)
                .output()
                .expect("probe: read the branch tip author while cleanup runs");
            *probe_slot.lock().unwrap() =
                Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
        })
        .await;

    let app = tauri::test::mock_app();
    app.manage(state);
    let result = recover_private_email_and_create_pr(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        "recovered+12345@users.noreply.github.com".to_string(),
    )
    .await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/77"),
        "recovery must still succeed once the live owner is safely ended: {result:?}"
    );
    assert!(
        cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "the active owner must actually have been ended, not merely raced"
    );
    assert_eq!(
        observed_author_at_cleanup.lock().unwrap().as_deref(),
        Some("test@example.com"),
        "at the moment ownership-ending completed, the branch tip author must \
                 still be the ORIGINAL author -- proving the rewrite had not happened \
                 yet, not merely that the owner is gone by the time the whole command \
                 returns"
    );

    let after_sha = git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]);
    assert_ne!(
        after_sha, task_sha,
        "the branch tip must have been rewritten"
    );
    let after_author = git(
        &repo.checkout,
        &["show", "-s", "--format=%ae", "refs/heads/task-branch"],
    );
    assert_eq!(
        after_author, "recovered+12345@users.noreply.github.com",
        "the rewrite must land only after ownership was confirmed ended"
    );
    assert_eq!(
        mock.read_log().matches("pr\ncreate").count(),
        1,
        "exactly one gh pr create, after the rewrite: {}",
        mock.read_log()
    );
}

/// A recovered candidate's author cannot be rewritten, and that is
/// refused before the task is reserved, before any `jj git export`, and
/// before the repository's email, the branch or the remote is touched.
#[tokio::test(flavor = "multi_thread")]
async fn recover_private_email_refuses_a_recovered_candidate_before_any_mutation() {
    use crate::domain::task::{CandidateRecovery, CandidateRecoveryPhase};
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/80",
        r#"{"state":"OPEN"}"#,
    );
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.worktree_path = Some(repo.checkout.to_str().unwrap().to_string());
        task.candidate_recovery = Some(CandidateRecovery {
            id: Uuid::new_v4(),
            phase: CandidateRecoveryPhase::Recovered,
            hold: None,
            branch: "task-branch".to_string(),
            original_tip: task_sha.clone(),
            original_base_commit: None,
            original_branch_origin: None,
            dependency: Uuid::new_v4(),
            target_branch: "main".to_string(),
            target_oid: task_sha.clone(),
            expected_tree: String::new(),
            commits: 1,
            paths: Vec::new(),
            original_ref: "refs/slashit/candidate-recovery/x/y/original".to_string(),
            recovered_ref: "refs/slashit/candidate-recovery/x/y/recovered".to_string(),
            recovered_tip: Some(task_sha.clone()),
            replay_marker: None,
            arrival_before: 0,
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
        });
    }
    let owner_ended = executor
        .register_fake_running_execution_with_probe_for_test(task_id, || {})
        .await;
    let local_email = |dir: &std::path::Path| {
        StdCommand::new("git")
            .args(["config", "--local", "--get", "user.email"])
            .current_dir(dir)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap()
    };
    let email_before = local_email(&repo.checkout);

    let app = tauri::test::mock_app();
    app.manage(state);
    let err = recover_private_email_and_create_pr(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        "recovered+12345@users.noreply.github.com".to_string(),
    )
    .await
    .expect_err("author repair must be refused for a recovered candidate");

    assert!(err.contains("author repair is not supported"), "{err}");
    assert!(
        !owner_ended.load(std::sync::atomic::Ordering::SeqCst),
        "the refusal must come before the task's owner is ended"
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]),
        task_sha
    );
    assert_eq!(
        local_email(&repo.checkout),
        email_before,
        "the repository's author email must not have been changed"
    );
    assert!(!mock.read_log().contains("pr\ncreate"), "{}", mock.read_log());
}

/// The recovered-candidate refusal is decided under the lifecycle lease,
/// not before waiting for it: a recovery that is recorded while author
/// repair waits for the lease must still be refused, in a Jujutsu
/// colocated repository where an admitted repair would end the owner, set
/// the email, rewrite the bookmark and run `jj git export`. The control
/// runs the same wait with no recovery recorded and does rewrite.
#[tokio::test(flavor = "multi_thread")]
async fn author_repair_refusal_is_decided_under_the_lease_in_a_jj_repository() {
    use crate::domain::task::{CandidateRecovery, CandidateRecoveryPhase};
    use tauri::Manager;
    for recovered_while_waiting in [false, true] {
        let _guard = PATH_LOCK.lock().await;
        let repo = RepoFixture::new();
        let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
        repo.colocate_jj();
        let mock = MockGh::setup(
            "https://github.com/testorg/testrepo/pull/81",
            r#"{"state":"OPEN"}"#,
        );
        let (state, _tmp) = build_test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed_task(
            &state,
            repo.checkout.to_str().unwrap(),
            Some("task-branch"),
            TaskStatus::InProgress,
        )
        .await;
        {
            let mut tasks = state.task.tasks.write().await;
            tasks.get_mut(&task_id).unwrap().worktree_path =
                Some(repo.checkout.to_str().unwrap().to_string());
        }
        let owner_ended = executor
            .register_fake_running_execution_with_probe_for_test(task_id, || {})
            .await;
        let local_email = |dir: &std::path::Path| {
            StdCommand::new("git")
                .args(["config", "--local", "--get", "user.email"])
                .current_dir(dir)
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap()
        };
        let email_before = local_email(&repo.checkout);
        let bookmarks_before = jj(&repo.checkout, &["bookmark", "list", "--all"]);

        let app = tauri::test::mock_app();
        app.manage(state);
        let app_state = app.state::<crate::AppState>();
        let lease = app_state.task_lifecycle_locks.acquire(task_id).await.unwrap();
        let task_sha_for_record = task_sha.clone();
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if recovered_while_waiting {
                let mut tasks = app_state.task.tasks.write().await;
                tasks.get_mut(&task_id).unwrap().candidate_recovery = Some(CandidateRecovery {
                    id: Uuid::new_v4(),
                    phase: CandidateRecoveryPhase::Recovered,
                    hold: None,
                    branch: "task-branch".to_string(),
                    original_tip: task_sha_for_record.clone(),
                    original_base_commit: None,
                    original_branch_origin: None,
                    dependency: Uuid::new_v4(),
                    target_branch: "main".to_string(),
                    target_oid: task_sha_for_record.clone(),
                    expected_tree: String::new(),
                    commits: 1,
                    paths: Vec::new(),
                    original_ref: "refs/slashit/candidate-recovery/x/y/original".to_string(),
                    recovered_ref: "refs/slashit/candidate-recovery/x/y/recovered".to_string(),
                    recovered_tip: Some(task_sha_for_record.clone()),
                    replay_marker: None,
                    arrival_before: 0,
                    started_at: chrono::Utc::now(),
                    finished_at: Some(chrono::Utc::now()),
                });
            }
            drop(lease);
        };
        let (result, ()) = tokio::join!(
            recover_private_email_and_create_pr(
                GuiMutation::untracked(),
                app.state(),
                task_id.to_string(),
                "recovered+12345@users.noreply.github.com".to_string(),
            ),
            release
        );

        if recovered_while_waiting {
            let err = result.expect_err("a recovery recorded while waiting must refuse the repair");
            assert!(err.contains("author repair is not supported"), "{err}");
            assert!(!owner_ended.load(std::sync::atomic::Ordering::SeqCst), "no owner may be ended");
            assert_eq!(git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]), task_sha);
            assert_eq!(local_email(&repo.checkout), email_before, "configuration untouched");
            assert_eq!(jj(&repo.checkout, &["bookmark", "list", "--all"]), bookmarks_before, "bookmarks untouched");
            assert!(repo.remote_has_branch("task-branch").is_none(), "nothing was pushed");
            assert!(!mock.read_log().contains("pr\ncreate"), "{}", mock.read_log());
        } else {
            assert!(result.is_ok(), "control: without a recovery the repair proceeds: {result:?}");
            assert!(owner_ended.load(std::sync::atomic::Ordering::SeqCst));
            assert_ne!(git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]), task_sha);
        }
    }
}

/// Recovery supplies the whole identity of the commit it rewrites
/// rather than borrowing a committer name from the machine. The
/// checkout's own `user.name` is set empty, which shadows any
/// global or system name on the host running this test -- the
/// same "no identity at all" a fresh CI runner or a new machine
/// has -- so this fails anywhere recovery once again leans on
/// ambient Git identity, not only where none happens to exist.
#[tokio::test(flavor = "multi_thread")]
async fn recover_private_email_rewrites_the_tip_without_any_ambient_git_identity() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");

    // A committer distinct from the author, both on the private
    // address, so the assertions below can tell "kept the original
    // committer name" apart from "copied the author".
    let tree = git(&repo.checkout, &["rev-parse", "task-branch^{tree}"]);
    let parent = git(&repo.checkout, &["rev-parse", "task-branch^"]);
    let output = StdCommand::new("git")
        .args(["commit-tree", &tree, "-p", &parent, "-m", "task commit"])
        .current_dir(&repo.checkout)
        .env("GIT_AUTHOR_NAME", "Task Author")
        .env("GIT_AUTHOR_EMAIL", "private@example.com")
        .env("GIT_COMMITTER_NAME", "Task Committer")
        .env("GIT_COMMITTER_EMAIL", "private@example.com")
        .output()
        .expect("run git commit-tree");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let task_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    git(
        &repo.checkout,
        &["update-ref", "refs/heads/task-branch", &task_sha],
    );

    git(&repo.checkout, &["config", "user.name", ""]);

    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/79",
        r#"{"state":"OPEN"}"#,
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.get_mut(&task_id).unwrap().worktree_path =
            Some(repo.checkout.to_str().unwrap().to_string());
    }

    let app = tauri::test::mock_app();
    app.manage(state);
    let result = recover_private_email_and_create_pr(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        "recovered+12345@users.noreply.github.com".to_string(),
    )
    .await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/79"),
        "recovery must not depend on a configured Git user.name: {result:?}"
    );
    let after_sha = git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]);
    assert_ne!(
        after_sha, task_sha,
        "the branch tip must have been rewritten"
    );
    assert_eq!(
        git(
            &repo.checkout,
            &["show", "-s", "--format=%an <%ae>", "refs/heads/task-branch"]
        ),
        "Task Author <recovered+12345@users.noreply.github.com>",
    );
    assert_eq!(
        git(
            &repo.checkout,
            &["show", "-s", "--format=%cn <%ce>", "refs/heads/task-branch"]
        ),
        "Task Committer <recovered+12345@users.noreply.github.com>",
        "the committer keeps its original name and loses the private address"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(after_sha.as_str()),
        "the rewritten tip, not the original, is what gets pushed"
    );
    assert_eq!(
        mock.read_log().matches("pr\ncreate").count(),
        1,
        "exactly one gh pr create, after the rewrite: {}",
        mock.read_log()
    );
}

/// Group-2 item 4, case B: when the active owner cannot be ended
/// within the bounded shutdown window, recovery must refuse
/// outright -- the branch tip must never move, its author must
/// never be rewritten, and `gh` must never be invoked. This is
/// also the vehicle for this unit's own required mutation proof
/// (recorded in the evidence-closure report, not committed here):
/// temporarily replacing this function's own early
/// `reserve_task_for_pr_side_effect(&state, task_uuid).await?`
/// call with a no-op lets execution reach
/// `rewrite_branch_tip_author` despite the unkillable owner, and
/// the branch-untouched assertions below fail, which is exactly
/// the discriminating power this test exists to prove.
#[tokio::test(flavor = "multi_thread")]
async fn recover_private_email_refuses_when_ownership_cannot_be_ended_in_time_and_never_mutates_the_branch(
) {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/78",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.get_mut(&task_id).unwrap().worktree_path =
            Some(repo.checkout.to_str().unwrap().to_string());
    }

    executor
        .register_unkillable_running_execution_for_test(task_id)
        .await;

    let before_author = git(
        &repo.checkout,
        &["show", "-s", "--format=%ae", "refs/heads/task-branch"],
    );

    let app = tauri::test::mock_app();
    app.manage(state);
    let result = recover_private_email_and_create_pr(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        "recovered+99999@users.noreply.github.com".to_string(),
    )
    .await;

    let err = result
        .expect_err("an owner that cannot be ended in time must refuse recovery outright");
    assert!(
        err.contains("still finishing up"),
        "the refusal must be actionable, not generic: {err}"
    );

    let after_sha = git(&repo.checkout, &["rev-parse", "refs/heads/task-branch"]);
    assert_eq!(
        after_sha, task_sha,
        "the branch tip must never move when ownership could not be safely ended"
    );
    let after_author = git(
        &repo.checkout,
        &["show", "-s", "--format=%ae", "refs/heads/task-branch"],
    );
    assert_eq!(
        after_author, before_author,
        "the branch author must never be rewritten when ownership could not be \
                 safely ended"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "the branch must never be pushed when ownership could not be safely ended"
    );
    assert_eq!(
        mock.read_log(),
        "",
        "gh must never be invoked when ownership could not be safely ended"
    );

    let live: &crate::AppState = app.state::<crate::AppState>().inner();
    let tasks = live.task.tasks.read().await;
    assert_eq!(
        tasks.get(&task_id).unwrap().status,
        TaskStatus::InProgress,
        "the task's prior status must remain authoritative after a refusal"
    );
}

/// Group-2 item 5: the full `address_pr_review` Tauri command --
/// not merely `address_pr_review_inner` -- through cancellation by
/// a real, independent lifecycle operation
/// (`crate::lifecycle::end_active_ownership`, the exact call every
/// lifecycle front door already makes; see e.g.
/// `commands::task`'s own `update_task_status_ends_a_running_
/// execution_before_moving_the_task`), to `save_review_plan_on_
/// task`'s actual write.
///
/// **FULL COMMAND HARNESS BLOCKED, partially**: `address_pr_review`'s
/// own signature is `app: tauri::AppHandle` -- not generic over the
/// runtime -- so `tauri::test::mock_app()`'s `AppHandle<MockRuntime>`
/// does not typecheck against it (`E0308: expected struct
/// AppHandle<tauri_runtime_wry::Wry<EventLoopMessage>>, found struct
/// AppHandle<MockRuntime>`, confirmed by actually trying it before
/// writing this test the current way). The literal outer
/// `#[tauri::command]` wrapper -- one `use tauri::Emitter;` and one
/// `app_handle.emit("pr-review-progress", &ev)` closure -- therefore
/// cannot be invoked from this test binary at all, by any
/// currently-available API in this crate; no other test in this
/// codebase invokes an `AppHandle`-taking command either (checked
/// by grep). Everything else in `address_pr_review`'s body --
/// `resolve_task_workspace`, reading the task, `plan.backfill_
/// lifecycle_from_last_apply()`, `begin_pr_helper` (the real
/// `PrHelperLease`/admission path), `address_pr_review_inner` (the
/// real per-item loop, the real `run_claude_pr_helper`, the real
/// cancellation race), and -- the specific gap this item exists to
/// close -- the real, final `save_review_plan_on_task` call, is
/// reproduced here verbatim, in the same order, with the only
/// substitution being a `ProgressSink` backed by a `Vec` collector
/// instead of `app_handle.emit(...)`. That is the closest this
/// pass can get to the real command boundary without a production
/// change to `address_pr_review`'s signature, which this pass does
/// not make.
#[tokio::test(flavor = "multi_thread")]
async fn address_pr_review_command_never_lands_a_fabricated_success_after_another_lifecycle_operation_cancels_it(
) {
    let _guard = PATH_LOCK.lock().await;
    let mock = BlockingClaude::install();

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let state = Arc::new(state);
    let workdir = tempfile::tempdir().expect("workdir");
    // A checkout the apply can read: it refuses one it cannot.
    git(workdir.path(), &["init", "-q"]);
    git(
        workdir.path(),
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=T",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ],
    );
    // The fix runs only while the checkout is on the task's branch.
    git(workdir.path(), &["checkout", "-q", "-b", "task-branch"]);
    let task_id = seed_task(
        &state,
        "/tmp/unused-repo-for-this-test",
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;
    let project_id = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.worktree_path = Some(workdir.path().display().to_string());
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/321".to_string());
        task.project_id
    };

    let plan = PrReviewPlan {
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        analyzed_pr_state: None,
        human_edit_revision: 0,
        generated_at: chrono::Utc::now(),
        pr_url: "https://github.com/testorg/testrepo/pull/321".to_string(),
        review_decision: None,
        comments: vec![PrReviewComment {
            id: Some(1),
            kind: crate::domain::task::PrCommentKind::Inline,
            author: "reviewer".to_string(),
            author_association: Some("MEMBER".to_string()),
            body: "please fix this".to_string(),
            path: None,
            line: None,
            url: None,
            created_at: None,
            updated_at: None,
        }],
        findings: Vec::new(),
        items: vec![PrReviewItem {
            comment_id: Some(1),
            summary: "fix the thing".to_string(),
            decision: PrReviewDecision::Fix,
            reasoning: String::new(),
            proposed_change: String::new(),
            approved: true,
            user_note: String::new(),
            fix_done: false,
            fix_uncommitted: false,
            reply_posted: false,
            reply_uncertain: false,
            last_agent_summary: None,
            last_error: None,
            pr_reply_text: None,
            reply_comment_id: None,
            fix_test_evidence: None,
            fix_commit: None,
            fix_commit_recovered: false,
            fix_unproven_on_pr: false,
            fix_commit_off_branch: false,
            fix_effect: None,
            proposed_change_override: None,
        }],
        raw_plan: "durable-marker-before-apply".to_string(),
        last_apply: None,
        fixed_content: Vec::new(),
        recovered_commits: Vec::new(),
    };
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: false,
        remake_unproven: true,
    };

    // `address_pr_review`'s own body, verbatim, with the one
    // substitution the AppHandle blocker above forces: a `Vec`-
    // backed `ProgressSink` in place of `app_handle.emit(...)`.
    let events: Arc<std::sync::Mutex<Vec<PrReviewProgress>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_for_sink = events.clone();
    let progress: ProgressSink = Arc::new(move |ev: PrReviewProgress| {
        events_for_sink.lock().unwrap().push(ev);
    });

    let state_for_task = state.clone();
    let apply_handle = tokio::spawn(async move {
        let task_uuid = task_id;
        let working_dir = resolve_task_workspace(&state_for_task.task.tasks, task_uuid).await?;
        let task = {
            let tasks = state_for_task.task.tasks.read().await;
            tasks.get(&task_uuid).cloned().ok_or("Task not found")?
        };
        let mut plan = plan;
        plan.backfill_lifecycle_from_last_apply();
        let (_lease, cancel_rx) = begin_pr_helper(
            &state_for_task,
            task_uuid,
            crate::queue::PrHelperPurpose::Editing,
        )
        .await?;
        let (result, updated_plan) = address_pr_review_inner(
            task,
            working_dir,
            plan,
            options,
            progress,
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state_for_task),
        )
        .await?;
        save_review_plan_on_task(
            &state_for_task.task.tasks,
            &state_for_task.storage,
            task_uuid,
            updated_plan,
        )
        .await?;
        Ok::<PrReviewApplyResult, String>(result)
    });

    let leader_pid = wait_for_pid(|| mock.leader_pid()).await;
    let descendant_pid = wait_for_pid(|| mock.descendant_pid()).await;
    assert!(
        pid_is_alive(leader_pid),
        "the fake claude leader must be running"
    );
    assert!(
        pid_is_alive(descendant_pid),
        "the fake claude's descendant must be running"
    );

    // Step 3: another, independent lifecycle operation ends this
    // PR-helper flow through the real product mechanism -- the
    // exact call `update_task_status`/`reorder_task`/
    // `link_pr_to_task` all make. Bounded by `AGENT_SHUTDOWN_
    // TIMEOUT`; succeeding here means `address_pr_review`'s own
    // `PrHelperLease` has already been dropped, which only
    // happens after `address_pr_review`'s own `save_review_plan_
    // on_task` call has already run and returned.
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    crate::lifecycle::end_active_ownership(running, task_id)
        .await
        .expect("ending the live PR helper must succeed within the bounded window");

    // Step 4: the lifecycle-changing operation completes its own,
    // independent durable write -- `Backlog` is the same status a
    // real Stop moves a task to (see `lifecycle.rs`'s own doc for
    // `end_task_owners_under_lease`). This is the "newer
    // lifecycle result" that must remain authoritative.
    crate::lifecycle::record(
        &state.task.tasks,
        &state.storage,
        task_id,
        &|staged: &mut std::collections::HashMap<Uuid, Task>| {
            if let Some(t) = staged.get_mut(&task_id) {
                t.status = TaskStatus::Backlog;
            }
        },
    )
    .await
    .expect("the newer lifecycle write must succeed");

    // Step 5/6: let the cancelled command's own future actually
    // settle, then read both in-memory and on-disk state.
    let apply_result = tokio::time::timeout(std::time::Duration::from_secs(5), apply_handle)
        .await
        .expect("address_pr_review must settle promptly once its lease has dropped")
        .expect("the command task must not panic");
    let result = apply_result.expect(
        "a per-item cancellation is reported as a failed item, not a hard command error",
    );
    assert!(
        result.fixed_ids.is_empty(),
        "the cancelled item must not be reported fixed"
    );
    assert_eq!(
        result.failed_ids,
        vec![1],
        "the cancelled item must be reported failed, not silently dropped"
    );
    assert!(
        result.fix_errors.iter().any(|e| e.contains("cancelled")),
        "the failure reason must say why: {:?}",
        result.fix_errors
    );
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.kind == "item_failed"),
        "the real progress channel must have reported the cancelled item as \
                 failed, not silently skipped it: {:?}",
        events.lock().unwrap()
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.kind == "item_succeeded"),
        "no 'item succeeded' progress event may land for an item that was \
                 actually killed mid-flight: {:?}",
        events.lock().unwrap()
    );

    wait_until(|| !pid_is_alive(leader_pid)).await;
    wait_until(|| !pid_is_alive(descendant_pid)).await;

    let live: &crate::AppState = &state;
    let tasks = live.task.tasks.read().await;
    let final_task = tasks.get(&task_id).unwrap();
    assert_eq!(
        final_task.status,
        TaskStatus::Backlog,
        "the newer, independent lifecycle write must remain authoritative -- a \
                 stale save from the cancelled helper must not have landed after it and \
                 reverted it"
    );
    let plan = final_task
        .pr_review_plan
        .as_ref()
        .expect("the plan must have been saved");
    assert!(
        !plan.items[0].fix_done,
        "the cancelled item must not be recorded as fixed on the task"
    );
    assert!(
        plan.items[0]
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("cancelled")),
        "the cancelled item's own last_error must say so: {:?}",
        plan.items[0].last_error
    );
    let last_apply = plan
        .last_apply
        .as_ref()
        .expect("a real apply always records last_apply");
    assert!(last_apply.fixed_ids.is_empty());
    assert_eq!(last_apply.failed_ids, vec![1]);
    drop(tasks);

    let persisted = live
        .storage
        .load_project_tasks(project_id)
        .expect("reload tasks");
    let stored = persisted
        .iter()
        .find(|t| t.id == task_id)
        .expect("task on disk");
    assert_eq!(
        stored.status,
        TaskStatus::Backlog,
        "the newer lifecycle status must also be what is durable on disk"
    );
    let stored_plan = stored
        .pr_review_plan
        .as_ref()
        .expect("the plan must be durable");
    assert!(!stored_plan.items[0].fix_done);
}

/// Group-2 item 6: `create_pr_inner`'s retry path -- not
/// `find_existing_pr_for_branch` in isolation -- through a real
/// partial-success shape: `gh pr create` genuinely ran and
/// returned a real PR URL, but this process's own durable link
/// write failed immediately after (the same deterministic
/// mechanism `save_review_plan_on_task`'s own failure tests use,
/// `block_task_persistence`: a regular file where the tasks
/// directory has to be). The fake `gh pr create` puts that file in
/// place itself, after the write that records the request as
/// unconfirmed: blocked before the flow starts, nothing would be
/// asked of GitHub at all. A retry, once the local condition alone
/// is fixed, must rediscover the PR `gh pr list` now reports and
/// must not call `gh pr create` a second time.
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_retries_after_a_local_link_failure_without_creating_a_duplicate_pr() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let (state, _tmp) = build_test_state().await;
    let gh = RetryAwareGh::install(
        "https://github.com/testorg/testrepo/pull/501",
        &state.storage.paths().config_dir().join("tasks"),
    );
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    // The local durable link write fails, after the remote side
    // effects (push, `gh pr create`) have genuinely happened: the
    // fake `gh pr create` blocks task persistence as it opens the
    // pull request.
    let first = create_pr_inner(&state, &task_id.to_string()).await;
    let first_err = first.expect_err(
        "a local link failure after a real remote create must be reported, not \
                 swallowed as success",
    );
    assert!(
        first_err.contains("https://github.com/testorg/testrepo/pull/501"),
        "the PR is real; the caller must be able to rediscover it from the \
                 error text: {first_err}"
    );
    assert!(
        !first_err.to_lowercase().contains("open a new pull request")
            && !first_err.to_lowercase().contains("create a new pr"),
        "recovery text must not encourage creating another PR: {first_err}"
    );

    assert_eq!(
        gh.read_log().matches("pr\ncreate").count(),
        1,
        "the first invocation must reach gh pr create exactly once: {}",
        gh.read_log()
    );
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "the branch must have been pushed for real before the local link failed"
    );
    {
        let tasks = state.task.tasks.read().await;
        let task = tasks.get(&task_id).unwrap();
        assert!(
            task.pr_url.is_none(),
            "a failed local write must not leave a half-applied pr_url in memory"
        );
        assert_eq!(
            task.status,
            TaskStatus::InProgress,
            "a failed local write must not leave a half-applied status in memory"
        );
        assert!(
            task.pr_create_unconfirmed.is_some(),
            "the pull request was opened but not linked, so the request stays unconfirmed"
        );
    }

    // Remove ONLY the local failure condition -- GitHub's state
    // (the PR the first invocation genuinely created) is
    // untouched.
    let blocker = state.storage.paths().config_dir().join("tasks");
    std::fs::remove_file(&blocker).expect("remove the persistence blocker");

    let second = create_pr_inner(&state, &task_id.to_string()).await;
    let second_url = second
        .expect("the retry must rediscover the PR gh pr list now reports, not fail again");
    assert_eq!(second_url, "https://github.com/testorg/testrepo/pull/501");

    assert_eq!(
        gh.read_log().matches("pr\ncreate").count(),
        1,
        "the retry must rediscover the existing PR rather than creating a \
                 second one: {}",
        gh.read_log()
    );

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(
        task.pr_url.as_deref(),
        Some("https://github.com/testorg/testrepo/pull/501")
    );
    assert_eq!(task.status, TaskStatus::PrCreated);
    let project_id = task.project_id;
    drop(tasks);

    let persisted = state
        .storage
        .load_project_tasks(project_id)
        .expect("reload tasks");
    let stored = persisted
        .iter()
        .find(|t| t.id == task_id)
        .expect("task on disk");
    assert_eq!(
        stored.pr_url.as_deref(),
        Some("https://github.com/testorg/testrepo/pull/501")
    );
    assert_eq!(stored.status, TaskStatus::PrCreated);
}

/// A fake `gh` for the retry-without-duplicate proof above:
/// `pr list` answers `[]` until `pr create` has genuinely run
/// once (a `created.flag` file the `pr create` branch writes,
/// the `pr list` branch reads), then reports the created PR from
/// then on -- truthfully simulating GitHub's real state across
/// two independent `create_pr_inner` calls in the same test,
/// since the flag lives in this fixture's own tempdir, kept alive
/// for the test's whole body (unlike `MockGh`, whose tempdir a
/// caller cannot keep past its own `Drop`).
struct RetryAwareGh {
    _tmp: tempfile::TempDir,
    call_log: PathBuf,
    saved_path: Option<String>,
}

impl RetryAwareGh {
    /// `pr create` also replaces `tasks_dir` with a regular file, as
    /// `block_task_persistence` does, so every task write after it
    /// fails.
    fn install(pr_url: &str, tasks_dir: &Path) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let call_log = tmp.path().join("gh-calls.log");
        let created_flag = tmp.path().join("created.flag");
        let empty_json = tmp.path().join("empty.json");
        let existing_json = tmp.path().join("existing.json");
        let view_json = tmp.path().join("view.json");
        let pr_url_file = tmp.path().join("pr_url.txt");

        std::fs::write(&empty_json, "[]").unwrap();
        std::fs::write(&existing_json, format!(r#"[{{"url":"{pr_url}","headRefName":"task-branch","isCrossRepository":false}}]"#)).unwrap();
        std::fs::write(&view_json, r#"{"state":"OPEN"}"#).unwrap();
        std::fs::write(&pr_url_file, pr_url).unwrap();

        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {call_log:?}; done\nprintf '%s\\n' '---END-ARGS---' >> {call_log:?}\ncase \"$*\" in\n  *'pr list'*) if [ -f {created_flag:?} ]; then cat {existing_json:?}; else cat {empty_json:?}; fi ;;\n  *'pr create'*) rm -rf {tasks_dir:?}; printf 'not a directory' > {tasks_dir:?}; touch {created_flag:?}; printf '%s' \"$(cat {pr_url_file:?})\" ;;\n  *'pr view'*) cat {view_json:?} ;;\n  *) printf '{{}}' ;;\nesac\n",
            call_log = call_log,
            tasks_dir = tasks_dir,
            created_flag = created_flag,
            existing_json = existing_json,
            empty_json = empty_json,
            pr_url_file = pr_url_file,
            view_json = view_json,
        );
        let bin = bin_dir.join("gh");
        write_executable(&bin, &script);

        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }

        RetryAwareGh {
            _tmp: tmp,
            call_log,
            saved_path,
        }
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(&self.call_log).unwrap_or_default()
    }
}

impl Drop for RetryAwareGh {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// A fake `claude` whose first run fixes its item and exits, and
/// whose every later run blocks until killed, next to a fake `jj`
/// that only records how it was called (and says the checkout is
/// not a jj repository, so a push goes through plain `git` to the
/// fixture's bare remote, where it can be seen).
struct FixThenBlockTools {
    _tmp: tempfile::TempDir,
    blocked_pidfile: PathBuf,
    jj_log: PathBuf,
    fake_jj: PathBuf,
    saved_path: Option<String>,
}

impl FixThenBlockTools {
    fn install() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let counter = tmp.path().join("claude-runs");
        let blocked_pidfile = tmp.path().join("blocked.pid");
        let jj_log = tmp.path().join("jj.log");

        let claude = format!(
            "#!/bin/sh\n\
                     cat > /dev/null\n\
                     printf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-fixture\",\"model\":\"fixture-model\",\"permissionMode\":\"auto\"}}\\n'\n\
                     n=$(cat {counter:?} 2>/dev/null || echo 0)\n\
                     n=$((n + 1))\n\
                     printf '%s\\n' \"$n\" > {counter:?}\n\
                     if [ \"$n\" -ge 2 ]; then\n\
                     \x20 printf '%s\\n' \"$$\" > {blocked:?}\n\
                     \x20 exec sleep 300\n\
                     fi\n\
                     printf 'fixed\\n' > \"review-fix-$n.txt\"\n\
                     printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s-fixture\",\"result\":\"fixed it <pr_reply>Fixed it.</pr_reply>\"}}\\n'\n\
                     exit 0\n",
            counter = counter,
            blocked = blocked_pidfile,
        );
        write_executable(&bin_dir.join("claude"), &claude);
        let jj = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {jj_log:?}\n[ \"$1\" = root ] && exit 1\nexit 0\n",
            jj_log = jj_log,
        );
        // `jj` is handed to the apply flow through
        // `test_programs::scope`, not put on `PATH`, where every
        // test running real jj at the same time would find it.
        let fake_jj = tmp.path().join("jj");
        write_executable(&fake_jj, &jj);

        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }

        FixThenBlockTools {
            _tmp: tmp,
            blocked_pidfile,
            jj_log,
            fake_jj,
            saved_path,
        }
    }

    fn blocked_pid(&self) -> Option<i32> {
        std::fs::read_to_string(&self.blocked_pidfile)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn jj_log(&self) -> String {
        std::fs::read_to_string(&self.jj_log).unwrap_or_default()
    }
}

impl Drop for FixThenBlockTools {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

fn fix_item(comment_id: u64) -> PrReviewItem {
    PrReviewItem {
        comment_id: Some(comment_id),
        summary: format!("fix thing {comment_id}"),
        decision: PrReviewDecision::Fix,
        reasoning: String::new(),
        proposed_change: String::new(),
        approved: true,
        user_note: String::new(),
        fix_done: false,
        fix_uncommitted: false,
        reply_posted: false,
        reply_uncertain: false,
        last_agent_summary: None,
        last_error: None,
        pr_reply_text: None,
        reply_comment_id: None,
        fix_test_evidence: None,
        fix_commit: None,
        fix_commit_recovered: false,
        fix_unproven_on_pr: false,
        fix_commit_off_branch: false,
        fix_effect: None,
        proposed_change_override: None,
    }
}

/// Once the apply flow has been asked to end, it begins no new
/// VCS or remote side effect, even though an earlier item already
/// produced a fix: no commit, no jj command, no push.
/// The first item's fix is kept and reported; the second item was
/// killed mid-run; the push is reported as not having happened.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_review_apply_does_not_commit_export_or_push_its_earlier_fixes() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    // The apply refuses edits no fix made, and this test is about
    // cancellation, so its checkout starts clean.
    git(&repo.checkout, &["reset", "-q", "--hard"]);
    git(&repo.checkout, &["clean", "-fdq"]);
    // Fixes run only while the checkout is on the task's branch.
    git(&repo.checkout, &["checkout", "-q", "task-branch"]);
    let head_before = git(&repo.checkout, &["rev-parse", "HEAD"]);
    let tools = FixThenBlockTools::install();

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::PrCreated,
    )
    .await;
    let pr_url = "https://github.com/testorg/testrepo/pull/404";
    let task = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some(pr_url.to_string());
        task.clone()
    };
    let plan = PrReviewPlan {
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        analyzed_pr_state: None,
        human_edit_revision: 0,
        generated_at: chrono::Utc::now(),
        pr_url: pr_url.to_string(),
        review_decision: None,
        comments: Vec::new(),
        findings: Vec::new(),
        items: vec![fix_item(1), fix_item(2)],
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
        recovered_commits: Vec::new(),
    };
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let working_dir = repo.checkout.to_str().unwrap().to_string();
    let apply = tokio::spawn(test_programs::scope(
        [("jj", tools.fake_jj.clone())],
        address_pr_review_inner(
            task,
            working_dir,
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    ));

    // The first item has been fixed by the time the second one is
    // running; cancel while that second run is in flight.
    let blocked = wait_for_pid(|| tools.blocked_pid()).await;
    cancel_tx
        .send(true)
        .expect("the apply flow is still listening");

    let (result, updated_plan) =
        tokio::time::timeout(std::time::Duration::from_secs(10), apply)
            .await
            .expect("a cancelled apply must settle promptly")
            .expect("the apply task must not panic")
            .expect("cancellation is reported per item, not as a command error");

    assert_eq!(
        result.fixed_ids,
        vec![1],
        "the fix made before cancellation stays reported"
    );
    assert_eq!(
        result.failed_ids,
        vec![2],
        "the item killed mid-run is reported failed"
    );
    assert!(updated_plan.items[0].fix_done);
    assert!(!result.pushed, "nothing may be pushed after cancellation");
    assert!(
        result
            .push_error
            .as_deref()
            .is_some_and(|e| e.contains("not committed or pushed")),
        "the result must say the fixes were not pushed: {:?}",
        result.push_error
    );
    let jj_log = tools.jj_log();
    assert!(
        !jj_log.contains("describe") && !jj_log.contains("export"),
        "no jj describe or jj git export may begin after cancellation: {jj_log}"
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "HEAD"]),
        head_before,
        "no commit may begin after cancellation"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "no push may begin after cancellation"
    );
    wait_until(|| !pid_is_alive(blocked)).await;
}

/// Two fixtures alive at once: each fake `gh` answers `pr view` from
/// its own remote. A shared remote variable would let the second
/// fixture's head reach the first fixture's shim.
#[cfg(unix)]
#[tokio::test]
async fn each_fixtures_fake_gh_reports_its_own_remote_head() {
    fn push_task_tip(repo: &RepoFixture, message: &str) -> String {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo.checkout)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["commit", "-q", "--allow-empty", "-m", message]);
        run(&["push", "-q", "origin", "HEAD:refs/heads/task-branch"]);
        run(&["rev-parse", "HEAD"])
    }

    let _guard = crate::test_helpers::PATH_LOCK.lock().await;
    let repo_a = RepoFixture::new();
    let repo_b = RepoFixture::new();
    let head_a = push_task_tip(&repo_a, "task tip of fixture a");
    let head_b = push_task_tip(&repo_b, "task tip of fixture b");
    assert_ne!(
        head_a, head_b,
        "the two fixtures must differ to discriminate"
    );

    let claude_a = EditingClaude::install(&repo_a.remote, "");
    let claude_b = EditingClaude::install(&repo_b.remote, "");
    // Both shims run from the same directory, so the answer cannot come
    // from the working directory either.
    let pr_view = |claude: &EditingClaude| {
        let out = std::process::Command::new(&claude.gh)
            .args(["pr", "view", "405"])
            .current_dir(&repo_b.checkout)
            .output()
            .expect("run the fake gh");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        pr_view(&claude_a).contains(&head_a),
        "fixture a's shim: {}",
        pr_view(&claude_a)
    );
    assert!(
        pr_view(&claude_b).contains(&head_b),
        "fixture b's shim: {}",
        pr_view(&claude_b)
    );
}

/// A fake `claude` on `PATH` that makes a fix: each run runs
/// `before_fix` (shell), writes `review-fix-<n>.txt` into its
/// working directory and succeeds. Beside it, a fake `gh` that
/// answers every reply it is asked to post with a comment id.
struct EditingClaude {
    _tmp: tempfile::TempDir,
    runs: PathBuf,
    gh: PathBuf,
    saved_path: Option<String>,
}

impl EditingClaude {
    /// `remote` is the bare remote of the fixture whose fake `gh` this
    /// installs; each fixture binds its own, so none reads another's.
    fn install(remote: &Path, before_fix: &str) -> Self {
        Self::install_editing(remote, before_fix, true)
    }

    /// A fix agent that reports success without changing a file.
    fn install_changing_nothing(remote: &Path) -> Self {
        Self::install_editing(remote, "", false)
    }

    fn install_editing(remote: &Path, before_fix: &str, edits: bool) -> Self {
        let edit = if edits {
            "printf 'fixed\\n' > \"review-fix-$n.txt\""
        } else {
            ":"
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let runs = tmp.path().join("claude-runs");
        let claude = format!(
            "#!/bin/sh\n\
                     cat > /dev/null\n\
                     printf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-fixture\",\"model\":\"fixture-model\",\"permissionMode\":\"auto\"}}\\n'\n\
                     n=$(cat {runs:?} 2>/dev/null || echo 0)\n\
                     n=$((n + 1))\n\
                     printf '%s\\n' \"$n\" > {runs:?}\n\
                     {before_fix}\n\
                     {edit}\n\
                     printf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s-fixture\",\"result\":\"fixed it <pr_reply>Fixed it.</pr_reply>\"}}\\n'\n\
                     exit 0\n",
            runs = runs,
        );
        write_executable(&bin_dir.join("claude"), &claude);
        let gh = bin_dir.join("gh");
        // `pr view` answers the head a test records in pr_head.json; without
        // one, it answers the HEAD of the directory gh runs in, the commit
        // a fix was pushed at.
        write_executable(
            &gh,
            &"#!/bin/sh\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}]' ;;\n  *'--paginate'*) echo '[]' ;;\n  *'pr view'*) if [ -f HEAD_FILE ]; then cat HEAD_FILE; else printf '{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\"; fi ;;\n  *) echo 4242 ;;\nesac\n"
                .replace("HEAD_FILE", &bin_dir.join("pr_head.json").display().to_string())
                .replace("REMOTE_PATH", &crate::test_helpers::shell_single_quote(remote)),
        );
        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }
        EditingClaude {
            _tmp: tmp,
            runs,
            gh,
            saved_path,
        }
    }

    /// How many times `claude` has run.
    fn runs(&self) -> usize {
        std::fs::read_to_string(&self.runs)
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Make the forge report a different own PR for the task
    /// branch, as stale task metadata or an imported association
    /// could do in production.
    fn set_pr_list_url(&self, url: &str) {
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"{url}\",\"isCrossRepository\":false}}]' ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n"
        );
        write_executable(&self.gh, &script);
    }
}

impl Drop for EditingClaude {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// `task-branch` checked out in its own Git worktree beside the
/// repository, the shape of a Task Checkout, with a
/// repository-local identity so committing works where none is
/// set globally.
fn task_checkout_for_review(repo: &RepoFixture, colocated: bool) -> PathBuf {
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    git(&repo.checkout, &["config", "user.email", "t@example.com"]);
    git(&repo.checkout, &["config", "user.name", "T"]);
    if colocated {
        repo.colocate_jj();
    }
    let worktree = repo.checkout.parent().unwrap().join("task-checkout");
    git(
        &repo.checkout,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "task-branch",
        ],
    );
    worktree
}

/// Make every commit in `repo` fail, until the returned hook is
/// removed.
fn reject_commits(repo: &RepoFixture) -> PathBuf {
    let hook = repo.checkout.join(".git/hooks/pre-commit");
    write_executable(
        &hook,
        "#!/bin/sh\necho 'commits are refused here' >&2\nexit 1\n",
    );
    hook
}

/// Make every push to `repo`'s remote fail, until the returned
/// hook is removed.
fn reject_push(repo: &RepoFixture) -> PathBuf {
    let hook = repo.remote.join("hooks/pre-receive");
    write_executable(
        &hook,
        "#!/bin/sh\necho 'pushes are refused here' >&2\nexit 1\n",
    );
    hook
}

/// A task for `worktree` with a pull request, and a plan of one
/// approved fix item.
async fn task_with_one_fix(
    state: &crate::AppState,
    repo: &RepoFixture,
    worktree: &Path,
) -> (Task, PrReviewPlan) {
    let task_id = seed_task(
        state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::PrCreated,
    )
    .await;
    let pr_url = "https://github.com/testorg/testrepo/pull/405";
    let task = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some(pr_url.to_string());
        task.worktree_path = Some(worktree.to_str().unwrap().to_string());
        task.clone()
    };
    let plan = PrReviewPlan {
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        analyzed_pr_state: None,
        human_edit_revision: 0,
        generated_at: chrono::Utc::now(),
        pr_url: pr_url.to_string(),
        review_decision: None,
        comments: vec![PrReviewComment {
            id: Some(1),
            kind: PrCommentKind::Inline,
            author: "rev".to_string(),
            author_association: None,
            body: "please fix".to_string(),
            path: None,
            line: None,
            url: None,
            created_at: None,
            updated_at: None,
        }],
        findings: Vec::new(),
        items: vec![fix_item(1)],
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
        recovered_commits: Vec::new(),
    };
    (task, plan)
}

/// Apply `plan` in `worktree` with `auto_push`, backfilling it
/// from its last apply first as `address_pr_review` does. `jj`
/// is what the flow runs as `jj`: a missing program stands in
/// for a machine without jj.
async fn apply(
    task: &Task,
    plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
) -> (PrReviewApplyResult, PrReviewPlan) {
    // Fixes on disk that no commit holds yet are always protected by a durable
    // scope record in the Task. A plan that owes a commit is applied to a Task
    // that carries one, based on the checkout's HEAD now.
    let mut task = task.clone();
    // Only edits no commit holds yet need a scope record (`owes_a_commit`). A fix
    // with no effect has nothing to protect, and production re-runs it under its own record.
    let owes_commit = plan
        .items
        .iter()
        .any(|i| i.fix_done && i.fix_commit.is_none() && i.fix_effect.is_some());
    if owes_commit && task.review_fix_residue.is_none() {
        task.review_fix_residue = Some(crate::domain::task::ReviewFixResidue {
            attempt_id: Uuid::new_v4(),
            branch: task.branch_name.clone().unwrap(),
            checkout_path: worktree.to_str().unwrap().to_string(),
            base_head: git(worktree, &["rev-parse", "HEAD"]),
            reason: crate::review_fix_apply::APPLY_CLEAN_REASON.to_string(),
            commit_authorized: false,
            apply_scope: true,
            awaiting_commit: true,
        });
    }
    apply_observed(&task, plan, worktree, jj, no_progress())
        .await
        .expect("the apply flow reports per step, not as a command error")
}

/// [`apply`], with the command-level result and a progress sink
/// a test can act from, to change the checkout at a chosen step.
/// A residue ledger over a board that holds `task`, with storage in a
/// fresh temporary directory, for apply helpers that have no AppState. The
/// returned directory must outlive the ledger.
fn detached_ledger(task: &Task) -> (tempfile::TempDir, crate::review_fix_residue::Ledger) {
    let root = tempfile::tempdir().expect("tempdir");
    let paths = crate::config::paths::AppPaths::with_roots(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
        root.path().join("runtime"),
    );
    let storage = crate::config::Storage::with_paths(paths);
    let resource_recovery = std::sync::Arc::new(
        crate::resource_recovery::ResourceRecovery::open(storage.clone())
            .expect("resource recovery for detached ledger"),
    );
    let ledger = crate::review_fix_residue::Ledger {
        authority: std::sync::Arc::new(crate::lifecycle::TaskLifecycleLocks::new()),
        tasks: std::sync::Arc::new(tokio::sync::RwLock::new(HashMap::from([(
            task.id,
            task.clone(),
        )]))),
        storage,
        resource_recovery,
    };
    (root, ledger)
}

async fn apply_observed(
    task: &Task,
    plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
    progress: ProgressSink,
) -> Result<(PrReviewApplyResult, PrReviewPlan), String> {
    let (_ledger_root, ledger) = detached_ledger(task);
    apply_observed_on(&ledger, task, plan, worktree, jj, progress).await
}

/// [`apply_observed`] over a caller's ledger, so a record one apply
/// leaves is still there for the next apply on the same Task.
async fn apply_observed_on(
    ledger: &crate::review_fix_residue::Ledger,
    task: &Task,
    mut plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
    progress: ProgressSink,
) -> Result<(PrReviewApplyResult, PrReviewPlan), String> {
    plan.backfill_lifecycle_from_last_apply();
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    test_programs::scope(
        [("jj", jj)],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            progress,
            cancel_rx,
            ledger.clone(),
        ),
    )
    .await
}

/// [`apply`] with these options.
async fn apply_with(
    task: &Task,
    plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
    options: AddressPrReviewOptions,
) -> (PrReviewApplyResult, PrReviewPlan) {
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (_ledger_root, ledger) = detached_ledger(task);
    test_programs::scope(
        [("jj", jj)],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            ledger,
        ),
    )
    .await
    .expect("the apply flow reports per step, not as a command error")
}

/// Apply one approved fix item in `worktree`, with `auto_push`.
async fn apply_one_fix(
    state: &crate::AppState,
    repo: &RepoFixture,
    worktree: &Path,
    jj: PathBuf,
) -> PrReviewApplyResult {
    let (task, plan) = task_with_one_fix(state, repo, worktree).await;
    let (result, _plan) = apply(&task, plan, worktree, jj).await;
    assert_eq!(result.fixed_ids, vec![1], "{result:?}");
    result
}

fn remote_branch_has_file(repo: &RepoFixture, file: &str) -> bool {
    StdCommand::new("git")
        .args(["--git-dir", repo.remote.to_str().unwrap(), "cat-file", "-e"])
        .arg(format!("refs/heads/task-branch:{file}"))
        .status()
        .unwrap()
        .success()
}

/// Plain Git with no `jj` at all: the fix is committed on the
/// task branch, and the pushed branch carries it.
#[tokio::test(flavor = "multi_thread")]
async fn pr_review_fixes_are_committed_and_pushed_without_jj() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");

    let result = apply_one_fix(&state, &repo, &worktree, no_jj).await;

    assert!(result.pushed, "{:?}", result.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "the fix is committed"
    );
    assert_eq!(
        git(&worktree, &["log", "-1", "--format=%s", "task-branch"]),
        "task: pr-creation-test (PR review fixes: 1 of 1)"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        Some(git(&worktree, &["rev-parse", "task-branch"])),
        "the pushed branch is the committed one"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the pushed branch carries the fix"
    );
}

/// A Task in Human Review that nobody has approved is awaiting
/// a decision on its changes, and "Auto-push branch" is a request to
/// publish review fixes, not that decision. The fix is committed locally
/// as it is with auto-push off, but nothing reaches the remote branch, so
/// the pull request and its replies do not move. This holds whether or
/// not the Task already has a pull request.
#[tokio::test(flavor = "multi_thread")]
async fn review_fixes_for_an_unapproved_human_review_task_are_committed_but_not_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (mut task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    task.status = TaskStatus::HumanReview;

    let (result, _plan) = apply(&task, plan, &worktree, no_jj).await;

    assert!(
        !result.pushed,
        "an unapproved Human Review task must not be pushed: {result:?}"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing may reach the remote branch"
    );
    assert!(
        !remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the fix is not published"
    );
    assert_ne!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the fix is committed locally"
    );
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "nothing is left uncommitted"
    );
}

/// A cancellation that lands after the review fixes were committed, and
/// before git is spawned, stops the push. The fixes stay in the local
/// checkout, and the remote branch is not touched. The hook delivers the
/// cancellation in exactly that window.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancellation_after_the_review_fix_commit_stops_the_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    plan.backfill_lifecycle_from_last_apply();
    let remote_before = repo.remote_has_branch("task-branch");

    let working_dir = worktree.to_str().unwrap().to_string();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    super::before_gate_hook::arm(&working_dir, move || {
        let _ = cancel_tx.send(true);
    });
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };
    let (result, _plan) = test_programs::scope(
        [("jj", no_jj)],
        address_pr_review_inner(
            task.clone(),
            working_dir,
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    )
    .await
    .expect("the apply flow reports per step, not as a command error");

    assert!(!result.pushed, "a cancelled flow must not push");
    let error = result.push_error.expect("the stopped push is reported");
    assert!(error.contains("nothing was pushed"), "{error}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        remote_before,
        "the remote branch is untouched"
    );
}

/// With the branch already on the remote, a held push fails nothing, so the
/// run completes. It still says the requested push did not happen.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_apply_says_its_auto_push_was_held() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let published = repo.remote_has_branch("task-branch");
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (mut task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    task.status = TaskStatus::HumanReview;

    let (result, _plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    assert_eq!(repo.remote_has_branch("task-branch"), published);
    let ended = super::apply_outcome(false, Some(&result));
    assert_eq!(ended, crate::pr_apply::PrApplyOutcome::Completed, "{result:?}");
    let detail = super::apply_outcome_detail(ended, &result, None).unwrap_or_default();
    assert!(detail.contains("pushed nothing"), "{detail:?}");
}

/// The other side of the same rule: an approved Human Review task still
/// gets its review fixes pushed when auto-push is on.
#[tokio::test(flavor = "multi_thread")]
async fn review_fixes_for_an_approved_human_review_task_are_still_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (mut task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    task.status = TaskStatus::HumanReview;
    task.human_review.approve(
        Some(git(&worktree, &["rev-parse", "task-branch"])),
        chrono::Utc::now(),
    );

    let (result, _plan) = apply(&task, plan, &worktree, no_jj).await;

    assert!(result.pushed, "{:?}", result.push_error);
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the approved task's fix is pushed"
    );
}

/// jj-colocated: the fix is a real Git commit on the task
/// branch, jj's bookmark follows it, and it is what is pushed.
#[tokio::test(flavor = "multi_thread")]
async fn pr_review_fixes_in_a_jj_colocated_repository_are_committed_and_pushed() {
    let _guard = PATH_LOCK.lock().await;
    if !StdCommand::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipped: no jj is installed");
        return;
    }
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, true);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;

    let result = apply_one_fix(&state, &repo, &worktree, PathBuf::from("jj")).await;

    assert!(result.pushed, "{:?}", result.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "the fix is committed"
    );
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(repo.remote_has_branch("task-branch"), Some(tip.clone()));
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the pushed branch carries the fix"
    );
    assert_eq!(
        jj(
            &repo.checkout,
            &[
                "log",
                "--no-graph",
                "-r",
                "exactly(bookmarks(exact:\"task-branch\"), 1)",
                "-T",
                "commit_id",
            ]
        ),
        tip,
        "jj's bookmark names the fix commit"
    );
}

/// A commit Git refuses is reported, and a branch that lacks the
/// fixes is never pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_review_fix_commit_git_refuses_is_reported_and_nothing_is_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");

    let result = apply_one_fix(&state, &repo, &worktree, no_jj).await;

    assert!(!result.pushed, "uncommitted fixes must not be pushed");
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing may be pushed"
    );
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("could not be committed") && error.contains("commits are refused here"),
        "the result must say the fixes were not committed, and why: {error:?}"
    );
}

/// A rebase that stops on a conflict, with the conflict resolved to
/// the upstream content, leaves no checkout edit that no fix made.
/// The ownership check passes and the commit guard reports the
/// rebase; nothing is committed or pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_genuine_rebase_conflict_is_reported_as_a_rebase() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install(
        &repo.remote,
        "git checkout -q -b conflicting main && printf 'other\\n' > taskfile.txt \
                 && git add -A && git commit -q -m conflicting && git checkout -q task-branch \
                 && git rebase -q conflicting; git checkout -q --ours -- taskfile.txt \
                 && git add taskfile.txt; true",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");

    let result = apply_one_fix(&state, &repo, &worktree, no_jj).await;
    drop(claude);

    assert!(!result.pushed, "nothing may be pushed: {result:?}");
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing may be pushed"
    );
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("could not be committed") && error.contains("in the middle of a rebase"),
        "{error:?}"
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );
}

/// Fixes the agent left anywhere but on the task branch are not
/// committed, and the unmoved task branch is not pushed.
#[tokio::test(flavor = "multi_thread")]
async fn pr_review_fixes_left_off_the_task_branch_are_not_committed_or_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let cases = [
        ("detached HEAD", "git checkout -q --detach", "not the task branch"),
        ("another branch", "git checkout -q -b elsewhere", "not the task branch"),
        (
            // The conflict markers are checkout edits no fix made, so the
            // ownership refusal comes first; the rebase diagnosis is covered
            // by `a_genuine_rebase_conflict_is_reported_as_a_rebase`.
            "a conflicted rebase with unexplained edits",
            "git checkout -q -b conflicting main && printf 'other\\n' > taskfile.txt \
                     && git add -A && git commit -q -m conflicting && git checkout -q task-branch \
                     && git rebase -q conflicting; true",
            "none of this plan's fixes made",
        ),
    ];
    for (label, before_fix, reason) in cases {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let tip = git(&worktree, &["rev-parse", "task-branch"]);
        let claude = EditingClaude::install(&repo.remote, before_fix);
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");

        let result = apply_one_fix(&state, &repo, &worktree, no_jj).await;
        drop(claude);

        assert!(!result.pushed, "{label}: nothing may be pushed");
        assert!(
            repo.remote_has_branch("task-branch").is_none(),
            "{label}: nothing may be pushed"
        );
        let error = result.push_error.as_deref().unwrap_or_default();
        assert!(
            error.contains("could not be committed") && error.contains(reason),
            "{label}: {error:?}"
        );
        assert_eq!(
            git(&worktree, &["rev-parse", "task-branch"]),
            tip,
            "{label}: the branch did not move"
        );
        let status = git(&worktree, &["status", "--porcelain"]);
        assert!(
            status.contains("?? review-fix-1.txt"),
            "{label}: nothing is staged: {status}"
        );
    }
}

/// Applying again after a commit failure commits and pushes the
/// fixes already on disk, without running the agent again.
#[tokio::test(flavor = "multi_thread")]
async fn applying_again_after_a_commit_failure_commits_and_pushes_the_fixes() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let base_head = git(&worktree, &["rev-parse", "HEAD"]);
    let hook = reject_commits(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    assert!(plan.items[0].fix_done, "the fix is on disk");

    std::fs::remove_file(&hook).unwrap();
    // The first apply's scope record is durable in the Task. Each apply
    // helper here starts from a snapshot of the Task, so the persisted
    // clean scope record is put on the snapshot explicitly, with the base
    // HEAD that was in place before the first apply.
    let mut persisted = task.clone();
    persisted.review_fix_residue = Some(crate::domain::task::ReviewFixResidue {
        attempt_id: Uuid::new_v4(),
        branch: task.branch_name.clone().unwrap(),
        checkout_path: worktree.to_str().unwrap().to_string(),
        base_head: base_head.clone(),
        reason: crate::review_fix_apply::APPLY_CLEAN_REASON.to_string(),
        commit_authorized: false,
        apply_scope: true,
        awaiting_commit: true,
    });
    let (second, _plan) = apply(&persisted, plan, &worktree, no_jj).await;

    assert_eq!(claude.runs(), 1, "the fix is not made again");
    assert!(second.pushed, "{:?}", second.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "the fix is committed"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the pushed branch carries the fix"
    );
    let error = first.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("apply again"),
        "the failure says how to recover: {error:?}"
    );
}

/// Apply `plan` once more with `fix_item(id)` added and approved.
fn with_item(mut plan: PrReviewPlan, id: u64) -> PrReviewPlan {
    plan.items.push(fix_item(id));
    plan
}

/// Nothing may have left the checkout or reached the remote: the
/// branch tip is `tip`, the remote has no `task-branch`, and the
/// edit at `path` is still on disk, untouched.
fn assert_checkout_untouched(repo: &RepoFixture, worktree: &Path, tip: &str, path: &str) {
    assert_eq!(
        git(worktree, &["rev-parse", "task-branch"]),
        tip,
        "no commit is made"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing is pushed"
    );
    assert!(worktree.join(path).exists(), "{path} is still on disk");
}

/// Edits that existed before the apply, and that no fix of the
/// plan made, are not committed with its fixes and published by
/// Auto-push: the apply refuses before it runs a fix agent, and
/// the checkout, the branch and the remote are as they were.
#[tokio::test(flavor = "multi_thread")]
async fn unexplained_uncommitted_edits_block_an_apply_before_any_agent_commit_or_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    std::fs::write(worktree.join("leftover.txt"), "from a failed fix\n").unwrap();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);

    let error = apply_observed(&task, plan.clone(), &worktree, no_jj, no_progress())
        .await
        .expect_err("unexplained edits refuse the apply");

    assert!(error.contains("none of this plan's fixes"), "{error}");
    assert_eq!(claude.runs(), 0, "no fix agent ran");
    assert_checkout_untouched(&repo, &worktree, &tip, "leftover.txt");
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "?? leftover.txt",
        "the checkout is as it was"
    );
}

/// A matching analysis fingerprint is not a clean checkout: the
/// analysis binds the dirt it saw, the checkout check accepts it,
/// and the apply still refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_matching_fingerprint_does_not_make_dirt_acceptable() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    std::fs::write(worktree.join("leftover.txt"), "from a failed fix\n").unwrap();
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    plan.analyzed_worktree_oid = Some(facts.tip);
    plan.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    check_plan_matches_worktree(&plan, worktree.to_str().unwrap(), Some("task-branch"))
        .await
        .expect("the analysis fingerprint matches the dirty checkout");

    let outcome = apply_observed(&task, plan, &worktree, no_jj, no_progress()).await;

    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(claude.runs(), 0, "no fix agent ran");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing is pushed"
    );
}

/// A failed fix agent leaves partial edits, and its unresolved record
/// stops the later items before any agent runs over them. Nothing is
/// committed, pushed or cleaned up.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_fix_stops_the_remaining_items_until_its_residue_is_resolved() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(
        &repo.remote,
        "if [ \"$n\" -eq 1 ]; then printf 'partial\\n' > partial.txt; exit 1; fi",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, _plan) = apply(&task, with_item(plan, 2), &worktree, no_jj).await;

    assert_eq!(
        claude.runs(),
        1,
        "the second item's agent did not run over the residue"
    );
    assert_eq!(result.failed_ids, vec![1, 2], "{result:?}");
    assert!(result.fixed_ids.is_empty(), "{result:?}");
    assert!(!result.pushed, "nothing is pushed after a failure");
    assert_eq!(repo.remote_has_branch("task-branch"), None);
    assert!(
        worktree.join("partial.txt").exists(),
        "the failed fix's partial edit is kept"
    );
}

/// A fix whose outcome cannot be recorded is not a fix: nothing is
/// marked fixed, committed or pushed, and the checkout stays unresolved.
#[tokio::test]
async fn a_fix_whose_settlement_cannot_be_recorded_is_not_fixed_committed_or_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "printf 'applied\\n' > applied.txt");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    // The attempt's record write goes through; the write that settles it fails.
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        2,
    );

    let ledger = crate::review_fix_residue::Ledger::of(&state);
    let (result, _plan) =
        apply_observed_on(&ledger, &task, plan, &worktree, no_jj, no_progress())
            .await
            .expect("the apply flow reports per step, not as a command error");
    drop(fault);

    assert_eq!(claude.runs(), 1, "the fix agent ran");
    assert!(result.fixed_ids.is_empty(), "{result:?}");
    assert!(!result.pushed, "{result:?}");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "nothing was committed"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing was pushed"
    );
    assert!(
        worktree.join("applied.txt").exists(),
        "the edit is kept in the checkout"
    );
    let residue = ledger
        .tasks
        .read()
        .await
        .get(&task.id)
        .and_then(|t| t.review_fix_residue.clone());
    assert!(residue.is_some(), "the checkout stays unresolved");
}

/// The same refusal holds for a tracked file edited by hand and
/// for a tracked file deleted by hand.
#[tokio::test(flavor = "multi_thread")]
async fn a_tracked_edit_or_deletion_is_unexplained_dirt_too() {
    let _guard = PATH_LOCK.lock().await;
    for (label, edit) in [("modified", "modify"), ("deleted", "delete")] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let tracked = git(&worktree, &["ls-files"])
            .lines()
            .next()
            .unwrap()
            .to_string();
        match edit {
            "modify" => std::fs::write(worktree.join(&tracked), "edited by hand\n").unwrap(),
            _ => std::fs::remove_file(worktree.join(&tracked)).unwrap(),
        }
        let tip = git(&worktree, &["rev-parse", "task-branch"]);

        let outcome = apply_observed(&task, plan, &worktree, no_jj, no_progress()).await;

        let error = outcome.expect_err(label);
        assert!(
            error.contains("none of this plan's fixes"),
            "{label}: {error}"
        );
        assert_eq!(claude.runs(), 0, "{label}: no fix agent ran");
        assert_eq!(
            git(&worktree, &["rev-parse", "task-branch"]),
            tip,
            "{label}: no commit"
        );
        assert_eq!(
            repo.remote_has_branch("task-branch"),
            None,
            "{label}: no push"
        );
        assert!(
            !git(&worktree, &["status", "--porcelain"]).is_empty(),
            "{label}: dirt kept"
        );
    }
}

/// Edits a plan's own earlier fixes left owed a commit are the
/// plan's: a later apply, with another fix agent on top, commits
/// and pushes both.
#[tokio::test(flavor = "multi_thread")]
async fn edits_the_plans_own_earlier_fixes_left_are_still_committed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!first.pushed, "{first:?}");
    assert!(
        worktree.join("review-fix-1.txt").exists(),
        "the first fix is owed a commit"
    );
    std::fs::remove_file(&hook).unwrap();

    let (second, plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, true).await;

    assert_eq!(claude.runs(), 2, "only the new item ran an agent");
    assert!(second.pushed, "{:?}", second.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "both fixes are committed"
    );
    assert!(remote_branch_has_file(&repo, "review-fix-1.txt"));
    assert!(remote_branch_has_file(&repo, "review-fix-2.txt"));
    assert!(
        plan.items.iter().all(|i| i.fix_commit.is_some()),
        "{:?}",
        plan.items
    );
}

/// An edit made by someone else after the apply began, between one
/// fix and the next, is not the plan's: the next fix agent is not
/// launched, nothing is committed or pushed, and every edit stays.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_between_two_fixes_is_not_swept_into_the_commit() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let outside = worktree.join("outside.txt");
    let writer = outside.clone();
    let progress: ProgressSink = std::sync::Arc::new(move |event: PrReviewProgress| {
        if event.kind == "item_started" && event.current == Some(2) {
            std::fs::write(&writer, "someone else\n").unwrap();
        }
    });

    let (result, plan) = apply_observed(&task, with_item(plan, 2), &worktree, no_jj, progress)
        .await
        .expect("the apply reports per step");

    assert_eq!(claude.runs(), 1, "the second fix agent was not launched");
    assert_eq!(result.failed_ids, vec![2], "{result:?}");
    assert!(!result.pushed, "{result:?}");
    assert_checkout_untouched(&repo, &worktree, &tip, "outside.txt");
    assert!(
        worktree.join("review-fix-1.txt").exists(),
        "the first fix's edit stays"
    );
    assert!(
        plan.items[0].fix_uncommitted,
        "the first fix is still owed a commit"
    );
}

/// The overlap path-level accounting missed: a fix owes a commit
/// for `review-fix-1.txt`, and someone else then edits that same
/// file. The commit would publish that edit with the fix, so the
/// apply refuses it and leaves the file as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_outside_edit_to_a_file_a_pending_fix_changed_is_refused() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    std::fs::remove_file(&hook).unwrap();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    std::fs::write(worktree.join("review-fix-1.txt"), "someone else\n").unwrap();

    let error = apply_observed(&task, plan, &worktree, no_jj, no_progress())
        .await
        .expect_err("an edit no fix made refuses the apply");

    assert!(error.contains("none of this plan's fixes"), "{error}");
    assert_checkout_untouched(&repo, &worktree, &tip, "review-fix-1.txt");
    assert_eq!(
        std::fs::read_to_string(worktree.join("review-fix-1.txt")).unwrap(),
        "someone else\n",
        "the outside edit is untouched"
    );
}

/// A path that begins with a space must come out of the listings
/// as it is, or its content would be compared under another name.
#[tokio::test]
async fn tree_listings_keep_a_leading_space_in_a_path() {
    let repo = RepoFixture::new();
    let dir = repo.checkout.to_str().unwrap().to_string();
    let before = git(&repo.checkout, &["rev-parse", "HEAD^{tree}"]);
    std::fs::write(repo.checkout.join(" lead.txt"), "x\n").unwrap();
    git(&repo.checkout, &["add", "--", " lead.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "lead"]);
    let after = git(&repo.checkout, &["rev-parse", "HEAD^{tree}"]);

    assert_eq!(
        tree_paths(&dir, &before, &after).await.unwrap(),
        vec![" lead.txt".to_string()]
    );
    assert_eq!(blob_at(&dir, &before, " lead.txt").await.unwrap(), None);
    assert!(blob_at(&dir, &after, " lead.txt").await.unwrap().is_some());
}

/// A mode change alone is a different file: the content is the same,
/// but an executable bit someone else set must not be accepted.
#[tokio::test]
async fn a_mode_change_alone_is_a_different_file() {
    let repo = RepoFixture::new();
    let dir = repo.checkout.to_str().unwrap().to_string();
    std::fs::write(repo.checkout.join("m.txt"), "same\n").unwrap();
    git(&repo.checkout, &["add", "m.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "m"]);
    let before = git(&repo.checkout, &["rev-parse", "HEAD^{tree}"]);
    git(&repo.checkout, &["update-index", "--chmod=+x", "m.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "mode"]);
    let after = git(&repo.checkout, &["rev-parse", "HEAD^{tree}"]);

    assert_eq!(
        tree_paths(&dir, &before, &after).await.unwrap(),
        vec!["m.txt".to_string()]
    );
    let (a, b) = (
        blob_at(&dir, &before, "m.txt").await.unwrap(),
        blob_at(&dir, &after, "m.txt").await.unwrap(),
    );
    assert!(a.is_some() && b.is_some() && a != b, "{a:?} vs {b:?}");
}

/// After a fix agent failed, its unresolved record refuses every later
/// fix before its agent starts, so an edit someone else makes is never
/// run over and is left exactly as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_outside_edit_after_a_failed_fix_is_refused_before_the_next_agent() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(
        &repo.remote,
        "if [ \"$n\" -eq 1 ]; then printf 'partial\\n' > partial.txt; exit 1; fi",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let writer = worktree.join("outside.txt");
    let progress: ProgressSink = std::sync::Arc::new(move |event: PrReviewProgress| {
        if event.kind == "item_started" && event.current == Some(3) {
            std::fs::write(&writer, "someone else\n").unwrap();
        }
    });

    let (result, _) = apply_observed(
        &task,
        with_item(with_item(plan, 2), 3),
        &worktree,
        no_jj,
        progress,
    )
    .await
    .expect("the apply reports per step");

    assert_eq!(
        claude.runs(),
        1,
        "no later fix agent ran over the residue or the outside edit"
    );
    assert_eq!(result.failed_ids, vec![1, 2, 3], "{result:?}");
    assert!(!result.pushed, "{result:?}");
    assert_eq!(
        std::fs::read_to_string(worktree.join("outside.txt")).unwrap(),
        "someone else\n",
        "the outside edit is untouched"
    );
}

/// A refused launch must not turn the check off for the items
/// after it: with three fixes, the third agent does not run over
/// the edit that stopped the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_fix_keeps_refusing_the_items_after_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let writer = worktree.join("outside.txt");
    let progress: ProgressSink = std::sync::Arc::new(move |event: PrReviewProgress| {
        if event.kind == "item_started" && event.current == Some(2) {
            std::fs::write(&writer, "someone else\n").unwrap();
        }
    });

    let (result, _) = apply_observed(
        &task,
        with_item(with_item(plan, 2), 3),
        &worktree,
        no_jj,
        progress,
    )
    .await
    .expect("the apply reports per step");

    assert_eq!(claude.runs(), 1, "neither later fix agent was launched");
    assert_eq!(result.failed_ids, vec![2, 3], "{result:?}");
    assert!(!result.pushed, "{result:?}");
    assert_checkout_untouched(&repo, &worktree, &tip, "outside.txt");
}

/// The same for an apply that only replays an owed commit: an
/// edit made after the apply began and before it commits is
/// refused at the commit, which is not made.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_before_the_commit_is_not_swept_into_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    std::fs::remove_file(&hook).unwrap();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let writer = worktree.join("outside.txt");
    let progress: ProgressSink = std::sync::Arc::new(move |event: PrReviewProgress| {
        if event.kind == "item_succeeded" {
            std::fs::write(&writer, "someone else\n").unwrap();
        }
    });

    let (second, plan) = apply_observed(&task, plan, &worktree, no_jj, progress)
        .await
        .expect("the apply reports per step");

    assert!(!second.pushed, "{second:?}");
    let error = second.push_error.as_deref().unwrap_or_default();
    assert!(error.contains("none of this plan's fixes"), "{error}");
    assert_checkout_untouched(&repo, &worktree, &tip, "outside.txt");
    assert!(
        worktree.join("review-fix-1.txt").exists(),
        "the fix's edit stays"
    );
    assert!(plan.items[0].fix_uncommitted && plan.items[0].fix_commit.is_none());
}

/// A dry run neither edits nor commits, so unexplained edits do
/// not stop it from inspecting.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_over_unexplained_edits_is_not_refused() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    std::fs::write(worktree.join("leftover.txt"), "kept\n").unwrap();
    plan.backfill_lifecycle_from_last_apply();
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: true,
        remake_unproven: true,
    };
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

    address_pr_review_inner(
        task,
        worktree.to_str().unwrap().to_string(),
        plan,
        options,
        no_progress(),
        cancel_rx,
        crate::review_fix_residue::Ledger::of(&state),
    )
    .await
    .expect("a dry run is not refused");
}

/// Previewing a completed fix that was asked to be made again runs the agent on
/// it, and the returned plan still says that the fix is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_remake_previews_a_completed_fix_without_reopening_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install_changing_nothing(&repo.remote);
    let (state, _tmp) = build_test_state().await;
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    plan.items[0].fix_done = true;
    assert!(plan.items[0].fix_has_no_provenance());
    for (remake_unproven, runs) in [(false, 0), (true, 1)] {
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let (result, returned) = address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan.clone(),
            AddressPrReviewOptions { auto_push: false, dry_run: true, remake_unproven },
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        )
        .await
        .expect("a preview reports per item");
        assert_eq!(claude.runs(), runs, "{result:?}");
        assert_eq!(returned, plan, "a preview changes nothing");
    }
}

/// A fix committed and pushed by an earlier apply is not
/// committed again: a later apply whose own fix agent fails part
/// way commits and pushes nothing, and its partial edit stays
/// uncommitted for the user to judge.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_apply_whose_fix_fails_commits_and_pushes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(
        &repo.remote,
        "if [ \"$n\" -ge 2 ]; then printf 'partial\\n' > partial.txt; exit 1; fi",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);

    let (second, _plan) = apply(&task, with_item(plan, 2), &worktree, no_jj).await;

    assert_eq!(second.failed_ids, vec![2], "{second:?}");
    assert!(second.fixed_ids.is_empty(), "{second:?}");
    assert!(!second.pushed, "nothing new may be pushed");
    assert_eq!(second.push_error, None, "nothing was due to be committed");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "no commit is made"
    );
    assert_eq!(repo.remote_has_branch("task-branch"), Some(tip));
    let status = git(&worktree, &["status", "--porcelain"]);
    assert!(
        status.contains("?? partial.txt"),
        "the partial edit stays uncommitted: {status}"
    );
}

/// A fix agent that fails part way writes `partial.txt` on its
/// second run and exits non-zero; every other run succeeds.
const SECOND_RUN_FAILS_PART_WAY: &str =
    "if [ \"$n\" -eq 2 ]; then printf 'partial\\n' > partial.txt; exit 1; fi";

/// `plan` with a second approved fix item, with or without a
/// comment id: a fix item need not answer a comment.
fn with_second_item(mut plan: PrReviewPlan, comment_id: Option<u64>) -> PrReviewPlan {
    let mut item = fix_item(2);
    item.comment_id = comment_id;
    plan.items.push(item);
    plan
}

/// Nothing was committed or pushed, the successful fix is still
/// owed a commit, the failed one is not marked fixed, and both
/// edits are still on disk, the failed fix's unstaged.
fn assert_withheld(
    label: &str,
    repo: &RepoFixture,
    worktree: &Path,
    tip: &str,
    result: &PrReviewApplyResult,
    plan: &PrReviewPlan,
) {
    assert!(!result.pushed, "{label}: nothing may be pushed: {result:?}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "{label}: nothing may be pushed"
    );
    assert_eq!(
        git(worktree, &["rev-parse", "task-branch"]),
        tip,
        "{label}: no commit is made"
    );
    assert!(
        plan.items[0].fix_done,
        "{label}: the successful fix stays recorded"
    );
    assert!(
        plan.items[0].fix_uncommitted,
        "{label}: the successful fix is still owed a commit"
    );
    assert!(
        !plan.items[1].fix_done,
        "{label}: the failed fix is not marked fixed"
    );
    assert!(
        !plan.items[1].fix_uncommitted,
        "{label}: the failed fix is not owed a commit"
    );
    let status = git(worktree, &["status", "--porcelain"]);
    assert!(
        status.contains(" review-fix-1.txt"),
        "{label}: the successful fix stays on disk: {status}"
    );
    assert!(
        status.contains("?? partial.txt"),
        "{label}: the partial edit stays on disk: {status}"
    );
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("a review fix failed") && error.contains("not committed or pushed"),
        "{label}: the result must say why nothing was committed: {error:?}"
    );
}

/// One apply where one fix succeeds and a later one fails part
/// way commits and pushes nothing: the failed agent may have
/// edited any file, so the checkout cannot be committed as a
/// batch. Holds whether or not the failed item has a comment id.
#[tokio::test(flavor = "multi_thread")]
async fn an_apply_where_one_fix_fails_commits_none_of_its_fixes() {
    let _guard = PATH_LOCK.lock().await;
    for comment_id in [Some(2), None] {
        let label = format!("failed item comment id {comment_id:?}");
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let tip = git(&worktree, &["rev-parse", "task-branch"]);
        let claude = EditingClaude::install(&repo.remote, SECOND_RUN_FAILS_PART_WAY);
        let (state, tmp) = build_test_state().await;
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

        let (result, plan) = apply(
            &task,
            with_second_item(plan, comment_id),
            &worktree,
            tmp.path().join("no-such-jj"),
        )
        .await;
        drop(claude);

        assert_eq!(result.fixed_ids, vec![1], "{label}: {result:?}");
        assert_withheld(&label, &repo, &worktree, &tip, &result, &plan);
        assert_eq!(
            git(&worktree, &["diff", "--cached", "--name-only"]),
            "",
            "{label}: nothing is staged"
        );
    }
}

/// A fix an earlier apply left uncommitted is not committed
/// together with the partial edit of a fix that fails in a
/// later apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_fix_is_not_committed_with_a_later_failed_fixs_partial_edit() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let hook = reject_commits(&repo);
    let claude = EditingClaude::install(&repo.remote, SECOND_RUN_FAILS_PART_WAY);
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!first.pushed, "{first:?}");
    assert!(
        plan.items[0].fix_done && plan.items[0].fix_uncommitted,
        "{:?}",
        plan.items[0]
    );
    std::fs::remove_file(&hook).unwrap();

    let (second, plan) = apply_on_board(
        &state,
        &task,
        with_second_item(plan, Some(2)),
        &worktree,
        no_jj,
        true,
    )
    .await;

    assert_eq!(claude.runs(), 2, "the pending fix is not made again");
    assert!(second.fixed_ids.is_empty(), "{second:?}");
    assert_withheld("pending fix", &repo, &worktree, &tip, &second, &plan);
}

/// Fix A fails part way and leaves `shared.txt` holding its partial
/// edit; fix B then succeeds over that same file. A later apply that
/// no longer runs A must not commit A's partial edit as part of B.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_apply_does_not_publish_a_failed_fixs_residue() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install_editing(&repo.remote,
        "if [ \"$n\" -eq 1 ]; then printf 'partial\\n' > shared.txt; exit 1; fi; printf 'b\\n' >> shared.txt",
        true,
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (_ledger_root, ledger) = detached_ledger(&task);
    let (first, plan) = apply_observed_on(
        &ledger,
        &task,
        with_second_item(plan, Some(2)),
        &worktree,
        no_jj.clone(),
        no_progress(),
    )
    .await
    .expect("the apply reports per step");
    assert_eq!(
        claude.runs(),
        1,
        "only A ran; B was refused over A's residue: {first:?}"
    );
    assert_eq!(first.failed_ids, vec![1, 2], "{first:?}");
    assert!(
        !first.pushed,
        "the withheld apply pushes nothing: {first:?}"
    );

    // The Human drops fix A and applies again without cleaning up.
    let mut plan = plan;
    plan.items[0].approved = false;
    let error =
        match apply_observed_on(&ledger, &task, plan, &worktree, no_jj, no_progress()).await {
            Err(error) => error,
            Ok((second, _)) => panic!("the residue must refuse the apply: {second:?}"),
        };
    assert!(error.contains("none of this plan's fixes made"), "{error}");
    assert_eq!(
        claude.runs(),
        1,
        "no fix agent runs over the unresolved residue"
    );

    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );
    assert!(
        git(&worktree, &["status", "--porcelain"]).contains("shared.txt"),
        "the residue stays in the checkout"
    );
}

/// A later apply of an unrelated plan (its own item, no fix effect
/// owed) finds the earlier apply's clean scope and its uncommitted
/// edit. The ledger resumes that scope for any operation, so this
/// plan's ownership check must refuse it: no agent runs, nothing
/// commits or pushes, and the other plan's edit stays on disk.
#[tokio::test(flavor = "multi_thread")]
async fn an_unrelated_plan_is_refused_over_another_plans_clean_scope() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!first.pushed, "{first:?}");
    assert!(
        worktree.join("review-fix-1.txt").exists(),
        "the first fix is owed a commit"
    );
    std::fs::remove_file(&hook).unwrap();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);

    let mut unrelated = with_second_item(plan, Some(2));
    unrelated.items.remove(0);
    let error = match apply_observed_on(
        &crate::review_fix_residue::Ledger::of(&state),
        &task,
        unrelated,
        &worktree,
        no_jj,
        no_progress(),
    )
    .await
    {
        Err(error) => error,
        Ok((second, _)) => panic!("the unrelated plan must be refused: {second:?}"),
    };
    assert!(error.contains("none of this plan's fixes made"), "{error}");
    assert!(error.contains("Nothing was changed"), "{error}");
    assert_eq!(claude.runs(), 1, "no agent ran for the unrelated plan");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );
    assert!(
        worktree.join("review-fix-1.txt").exists(),
        "the other plan's edit stays in place"
    );
}

/// A fix that builds on a failed fix's residue is refused even when
/// an earlier successful fix on the same file starts from the
/// committed content: only the residue's own edit can explain it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_built_on_residue_behind_an_earlier_fix_publishes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install_editing(&repo.remote,
        "case \"$n\" in 1) printf 'b\\n' >> shared.txt ;; 2) printf 'partial\\n' > shared.txt; exit 1 ;; *) printf 'c\\n' >> shared.txt ;; esac",
        true,
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let mut plan = with_second_item(plan, Some(2));
    plan.items.push(fix_item(3));

    let (_ledger_root, ledger) = detached_ledger(&task);
    let (first, plan) = apply_observed_on(
        &ledger,
        &task,
        plan,
        &worktree,
        no_jj.clone(),
        no_progress(),
    )
    .await
    .expect("the apply reports per step");
    assert!(
        !first.pushed,
        "the withheld apply pushes nothing: {first:?}"
    );
    assert_eq!(
        claude.runs(),
        2,
        "B then A ran, and C was refused over A's residue: {first:?}"
    );
    assert_eq!(first.failed_ids, vec![2, 3], "{first:?}");

    let mut plan = plan;
    plan.items[1].approved = false;
    let error =
        match apply_observed_on(&ledger, &task, plan, &worktree, no_jj, no_progress()).await {
            Err(error) => error,
            Ok((second, _)) => panic!("the residue must refuse the apply: {second:?}"),
        };
    assert!(error.contains("none of this plan's fixes made"), "{error}");
    assert_eq!(
        claude.runs(),
        2,
        "no fix agent runs over the unresolved residue"
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing may be pushed"
    );
}

/// Items that run out of plan order across applies still publish:
/// the first item's retry starts from the second item's committed
/// edit, which is content the plan explains.
#[tokio::test(flavor = "multi_thread")]
async fn items_on_one_file_applied_out_of_plan_order_are_published() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install_editing(&repo.remote,
        "case \"$n\" in 1) exit 1 ;; 2) printf 'b\\n' >> shared.txt ;; *) printf 'a\\n' >> shared.txt ;; esac",
        true,
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let plan = with_second_item(plan, Some(2));

    let (first, plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!first.pushed, "{first:?}");
    assert_eq!(claude.runs(), 2, "A failed, then B ran: {first:?}");

    let (second, _plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, true).await;
    assert_eq!(claude.runs(), 3, "only A runs again: {second:?}");
    assert!(second.pushed, "{:?}", second.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "both fixes are committed"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-2.txt"),
        "B is pushed"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-3.txt"),
        "A's retry is pushed"
    );
}

/// Whether a review fix reached the pull request is read from the repository backing
/// the jj workspace, not from the Git repository around it, whose `origin` has a
/// `task-branch` too. Without that repository nothing is proven and no evidence is lost.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_in_a_nested_jj_workspace_is_read_from_its_own_repository() {
    let _guard = PATH_LOCK.lock().await;
    let fx = jj_inside_unrelated_git();
    let dir = fx.workspace.to_str().unwrap();
    git(&fx.outer, &["push", "-q", "origin", "task-branch"]);
    push_branch(dir, "task-branch").await.expect("the fix is published");
    let store = fx.workspace.join(".jj/repo/store/git");
    let tree = git(&store, &["rev-parse", &format!("{}^{{tree}}", fx.task_sha)]);
    let empty = git(&store, &["hash-object", "-t", "tree", "-w", "/dev/null"]);

    let (mut task, mut plan) = crate::test_helpers::create_test_pr_review_setup();
    let pr_url = "https://github.com/testorg/testrepo/pull/405";
    task.branch_name = Some("task-branch".to_string());
    task.pr_url = Some(pr_url.to_string());
    let item = &mut plan.items[0];
    item.approved = true;
    item.decision = PrReviewDecision::Fix;
    item.fix_done = true;
    item.fix_uncommitted = true;
    item.fix_commit = Some(fx.task_sha.clone());
    item.fix_effect = Some(crate::domain::task::FixEffect { before_tree: empty, after_tree: tree });
    // Answers `pr list` with that pull request only where Git finds the workspace's remote.
    let claude = EditingClaude::install(&fx.jj_remote, "");
    let gh = std::fs::read_to_string(&claude.gh).unwrap();
    write_executable(
        &claude.gh,
        &gh.replacen(
            "#!/bin/sh\n",
            &format!(
                "#!/bin/sh\n[ \"$(git remote get-url origin)\" = {} ] || {{ echo '[]'; exit 0; }}\n",
                crate::test_helpers::shell_single_quote(&fx.jj_remote)
            ),
            1,
        ),
    );

    let mut read = plan.clone();
    let settled = settle_delivery(dir, &task, &mut read, Some(0), None).await;
    assert_eq!(settled.unavailable, None);
    assert_eq!(settled.remote_tip.as_deref(), Some(fx.task_sha.as_str()), "its own origin");
    assert!(settled.indices.contains(&0), "the fix is found there");
    assert!(!read.items[0].fix_uncommitted);

    let mut unread = plan.clone();
    let no_jj = fx.outer.join("no-such-jj");
    let settled = test_programs::scope(
        [("jj", no_jj)],
        settle_delivery(dir, &task, &mut unread, Some(0), None),
    )
    .await;
    assert!(settled.unavailable.is_some_and(|why| why.contains("not colocated")));
    assert!(settled.indices.is_empty() && settled.remote_tip.is_none());
    assert_eq!(unread, plan, "nothing recorded changes");
}

/// The second fix replaces the file the first one added approved text to. With binary
/// content the text is gone and Git shows no lines for that, so Auto-push publishes
/// nothing, and the first fix is not delivered once a person publishes the commit.
/// With text added after it, both fixes are found, pushed and delivered.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_replaced_by_binary_content_is_not_auto_pushed_or_delivered() {
    let _guard = PATH_LOCK.lock().await;
    for (second_fix, proven) in [
        ("printf 'a\\000b' > notes.txt", false),
        ("printf 'second\\n' >> notes.txt", true),
    ] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        std::fs::write(worktree.join("notes.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "notes"]);
        let edits = format!(
            "case \"$n\" in 1) printf 'approved text\\n' >> notes.txt ;; *) {second_fix} ;; esac"
        );
        let _claude = EditingClaude::install_editing(&repo.remote, &edits, false);
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let plan = with_second_item(plan, Some(2));

        let (result, mut plan) = apply(&task, plan, &worktree, no_jj).await;
        let commit = git(&worktree, &["rev-parse", "task-branch"]);
        assert_eq!(result.pushed, proven, "{result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), proven.then(|| commit.clone()));
        assert_eq!(plan.items[0].fix_uncommitted, !proven, "{plan:?}");
        // The dialog is told, so that it does not offer an Apply that pushes nothing.
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone()).await.unwrap();
        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert_eq!(read.auto_push_held, !proven, "{read:?}");
        if proven {
            continue;
        }
        assert!(result.agent_summary.contains("Auto-push pushed nothing"), "{result:?}");

        git(&worktree, &["push", "-q", "origin", "task-branch"]);
        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert!(!read.auto_push_held, "nothing is left to push: {read:?}");
        let dir = worktree.to_str().unwrap();
        let settled = settle_delivery(dir, &task, &mut plan, None, None).await;
        assert_eq!(settled.remote_tip, Some(commit));
        assert_eq!(settled.indices, [1].into(), "only the fix whose exact content is there");
        assert_eq!(settled.unproven, [0].into());
        assert!(plan.items[0].fix_uncommitted && plan.items[0].fix_unproven_on_pr);
    }
}

/// A failed fix whose partial edit is still in the checkout is
/// approved again without cleanup. Its rerun would build on that
/// edit, so the apply refuses before the agent runs and publishes
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn rerunning_a_failed_fix_over_its_own_leftover_publishes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install_editing(&repo.remote,
        "if [ \"$n\" -eq 1 ]; then printf 'partial\\n' > shared.txt; exit 1; fi; printf 'b\\n' >> shared.txt",
        true,
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    assert_eq!(claude.runs(), 1, "{first:?}");

    let error = match apply_observed(&task, plan, &worktree, no_jj, no_progress()).await {
        Err(error) => error,
        Ok((second, _)) => panic!("the leftover must refuse the rerun: {second:?}"),
    };
    assert!(error.contains("none of this plan's fixes made"), "{error}");
    assert_eq!(claude.runs(), 1, "no fix agent runs again");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing is pushed"
    );
    assert!(
        git(&worktree, &["status", "--porcelain"]).contains("shared.txt"),
        "the leftover stays in the checkout"
    );
}

/// A fix that deletes a tracked file and makes another one
/// executable is committed and pushed as the fix made it: the
/// owed-edit check accepts the deletion and the mode change.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_that_deletes_a_file_and_changes_a_mode_is_committed_and_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    std::fs::write(worktree.join("old.txt"), "old\n").unwrap();
    std::fs::write(worktree.join("run.sh"), "echo\n").unwrap();
    git(&worktree, &["add", "old.txt", "run.sh"]);
    git(
        &worktree,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "add files",
        ],
    );
    let claude =
        EditingClaude::install_editing(&repo.remote, "rm -f old.txt; chmod +x run.sh", true);
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, _plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(claude.runs(), 1, "{result:?}");
    assert!(result.pushed, "{:?}", result.push_error);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "the fix is committed"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the fix is pushed"
    );
    assert!(
        !remote_branch_has_file(&repo, "old.txt"),
        "the deletion is pushed"
    );
    let mode = git(&worktree, &["ls-tree", "task-branch", "--", "run.sh"]);
    assert!(
        mode.starts_with("100755 "),
        "the mode change is committed: {mode}"
    );
}

/// Once a person has resolved the unresolved record, the next apply
/// runs only the fix that failed and commits it. The earlier fix is found in
/// the commit the person made, so Auto-push leaves both to an explicit
/// publication, and once that is made both commit markers are cleared.
/// Removing the partial edit alone does not release the record.
#[tokio::test(flavor = "multi_thread")]
async fn applying_again_after_a_failed_fix_commits_the_withheld_fixes() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install(&repo.remote, SECOND_RUN_FAILS_PART_WAY);
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_ledger_root, ledger) = detached_ledger(&task);

    let (first, plan) = apply_observed_on(
        &ledger,
        &task,
        with_second_item(plan, None),
        &worktree,
        no_jj.clone(),
        no_progress(),
    )
    .await
    .expect("the apply reports per step");
    assert_withheld("first apply", &repo, &worktree, &tip, &first, &plan);

    // The user discards the failed fix's partial edit. The record stays.
    std::fs::remove_file(worktree.join("partial.txt")).unwrap();
    let (refused, plan) = apply_observed_on(
        &ledger,
        &task,
        plan,
        &worktree,
        no_jj.clone(),
        no_progress(),
    )
    .await
    .expect("the apply reports per step");
    assert_eq!(
        claude.runs(),
        2,
        "the retry is refused while the record is unresolved"
    );
    assert!(!refused.pushed, "{refused:?}");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "the branch did not move"
    );

    // A person commits the retained edit by hand, then resolves the record.
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "manual"]);
    let attempt = ledger
        .tasks
        .read()
        .await
        .get(&task.id)
        .and_then(|t| t.review_fix_residue.clone())
        .expect("the record is open")
        .attempt_id;
    crate::review_fix_residue::resolve(
        &ledger.authority,
        &ledger.tasks,
        &tokio::sync::RwLock::new(std::collections::HashMap::new()),
        &ledger.storage,
        task.id,
        attempt,
        None,
    )
    .await
    .expect("a clean checkout on the Task branch resolves");
    let (second, plan) =
        apply_observed_on(&ledger, &task, plan, &worktree, no_jj.clone(), no_progress())
            .await
            .expect("the apply reports per step");

    assert_eq!(claude.runs(), 3, "only the failed fix runs again");
    assert!(!second.pushed, "{second:?}");
    assert!(plan.items[0].fix_commit_recovered && !plan.items[1].fix_commit_recovered, "{plan:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None, "the manual commit is not auto-pushed");
    // A person publishes the branch; the next apply sees both fixes on it.
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let (_, plan) = apply_observed_on(&ledger, &task, plan, &worktree, no_jj, no_progress())
        .await
        .expect("the apply reports per step");
    assert_eq!(claude.runs(), 3, "no fix is made again");
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "both fixes are committed"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        Some(git(&worktree, &["rev-parse", "task-branch"])),
        "the pushed branch is the committed one"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-1.txt"),
        "the earlier fix is pushed"
    );
    assert!(
        remote_branch_has_file(&repo, "review-fix-3.txt"),
        "the retried fix is pushed"
    );
    assert!(
        !remote_branch_has_file(&repo, "partial.txt"),
        "the discarded partial edit is not"
    );
    assert!(
        plan.items.iter().all(|i| i.fix_done && !i.fix_uncommitted),
        "{:?}",
        plan.items
    );
}

/// A fix agent killed part way by cancellation counts as a failed
/// fix: nothing is committed with its partial edit (as with any
/// cancellation), and the result gives the failed fix as the
/// reason, so the user reviews the checkout before applying
/// again, not only the cancellation.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_killed_by_cancellation_withholds_the_commit_like_any_failed_fix() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let pidfile = repo.checkout.parent().unwrap().join("blocked.pid");
    let _claude = EditingClaude::install(
        &repo.remote,
        &format!(
            "if [ \"$n\" -eq 2 ]; then printf 'partial\\n' > partial.txt; \
                 printf '%s\\n' \"$$\" > {pidfile:?}; exec sleep 300; fi"
        ),
    );
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let apply = tokio::spawn(test_programs::scope(
        [("jj", tmp.path().join("no-such-jj"))],
        address_pr_review_inner(
            task,
            worktree.to_str().unwrap().to_string(),
            with_second_item(plan, None),
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    ));

    let blocked =
        wait_for_pid(|| std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()).await;
    wait_until(|| worktree.join("partial.txt").exists()).await;
    cancel_tx
        .send(true)
        .expect("the apply flow is still listening");
    let (result, plan) = tokio::time::timeout(std::time::Duration::from_secs(10), apply)
        .await
        .expect("a cancelled apply must settle promptly")
        .expect("the apply task must not panic")
        .expect("cancellation is reported per item, not as a command error");

    assert_eq!(result.fixed_ids, vec![1], "{result:?}");
    assert_withheld("cancelled", &repo, &worktree, &tip, &result, &plan);
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("also changed"),
        "the cancellation is reported too: {error:?}"
    );
    assert_eq!(
        git(&worktree, &["diff", "--cached", "--name-only"]),
        "",
        "nothing is staged"
    );
    wait_until(|| !pid_is_alive(blocked)).await;
}

/// A stopped Apply does not call a fix that is already on the pull request
/// unpushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_apply_does_not_report_a_delivered_fix_as_unpushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let pidfile = repo.checkout.parent().unwrap().join("blocked.pid");
    let _claude = EditingClaude::install(
        &repo.remote,
        &format!(
            "if [ \"$n\" -eq 2 ]; then printf '%s\\n' \"$$\" > {pidfile:?}; exec sleep 300; fi"
        ),
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed && !plan.items[0].fix_uncommitted, "{first:?}");

    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let apply = tokio::spawn(test_programs::scope(
        [("jj", no_jj)],
        address_pr_review_inner(
            task,
            worktree.to_str().unwrap().to_string(),
            with_second_item(plan, Some(2)),
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    ));
    let blocked =
        wait_for_pid(|| std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()).await;
    cancel_tx
        .send(true)
        .expect("the apply flow is still listening");
    let (result, _plan) = tokio::time::timeout(std::time::Duration::from_secs(10), apply)
        .await
        .expect("a cancelled apply must settle promptly")
        .expect("the apply task must not panic")
        .expect("cancellation is reported per item, not as a command error");

    assert_eq!(result.failed_ids, vec![2], "{result:?}");
    assert_eq!(result.push_error, None, "{result:?}");
    wait_until(|| !pid_is_alive(blocked)).await;
}

/// A cancelled apply that made no new fix still says the fixes an
/// earlier apply left uncommitted were not committed or pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_apply_reports_fixes_left_uncommitted_earlier() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(plan.items[0].fix_uncommitted, "{:?}", plan.items[0]);
    std::fs::remove_file(&hook).unwrap();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);

    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    cancel_tx.send(true).unwrap();
    let (result, plan) = test_programs::scope(
        [("jj", no_jj)],
        address_pr_review_inner(
            task,
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    )
    .await
    .expect("cancellation is reported, not a command error");

    assert_eq!(claude.runs(), 1, "no fix agent runs");
    assert!(!result.pushed, "{result:?}");
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "no commit is made"
    );
    assert!(
        plan.items[0].fix_uncommitted,
        "the fix is still owed a commit"
    );
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("not committed or pushed"),
        "the result must say the pending fix was not committed: {error:?}"
    );
}

/// Applying again to a plan whose fixes are all committed and
/// pushed commits nothing, whatever else the checkout holds.
#[tokio::test(flavor = "multi_thread")]
async fn applying_again_to_a_done_plan_commits_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    std::fs::write(worktree.join("stray.txt"), "a local edit\n").unwrap();

    let (second, _plan) = apply(&task, plan, &worktree, no_jj).await;

    assert_eq!(claude.runs(), 1, "the fix is not made again");
    assert!(!second.pushed, "{second:?}");
    assert_eq!(second.push_error, None);
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        tip,
        "no commit is made"
    );
    let status = git(&worktree, &["status", "--porcelain"]);
    assert!(
        status.contains("?? stray.txt"),
        "the local edit stays uncommitted: {status}"
    );
}

/// A commit failure defers the new item's reply -- it is never
/// posted for a fix that did not reach the pull request -- while
/// leaving an earlier item's own delivered-and-replied state
/// alone. See #79.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_failure_defers_the_new_items_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);
    assert_eq!(first.replies_posted, 0, "apply publishes no reply");
    reject_commits(&repo);

    let (second, plan) = apply(&task, with_item(plan, 2), &worktree, no_jj.clone()).await;

    assert_eq!(second.fixed_ids, vec![2], "{second:?}");
    assert_eq!(second.replies_posted, 0, "{second:?}");
    assert!(
        plan.items[1].fix_done && plan.items[1].fix_uncommitted,
        "{:?}",
        plan.items[1]
    );
    assert!(!plan.items[1].reply_posted, "{:?}", plan.items[1]);
    assert!(
        !plan.items[0].reply_posted,
        "the delivered fix's reply waits for approval in Sync, not Apply"
    );
    let error = second.push_error.as_deref().unwrap_or_default();
    assert!(error.contains("could not be committed"), "{error:?}");

    // Once the checkout accepts commits again, the next apply
    // delivers the deferred fix. Sync then offers both delivered
    // fixes, and posts each reply once.
    std::fs::remove_file(repo.checkout.join(".git/hooks/pre-commit")).unwrap();
    let (third, plan) = apply(&task, plan, &worktree, no_jj).await;
    assert!(third.pushed, "{:?}", third.push_error);
    assert_eq!(third.replies_posted, 0, "apply publishes no reply");
    // The second fix's comment must be in the plan for Sync to name it.
    let mut plan = plan;
    plan.comments.push(comment(2));
    attest_delivered_fixes(&mut plan);
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 2, "{synced:?}");
    assert!(
        plan.items[0].reply_posted && plan.items[1].reply_posted,
        "{:?}",
        plan.items
    );
    let (again, _plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(again.replied, 0, "no reply is posted twice: {again:?}");
}

/// A fix that changes nothing leaves no scope record behind. It owes
/// nothing, so the record used to stay and refuse every later apply and commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_that_changes_nothing_leaves_no_record_behind() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install_changing_nothing(&repo.remote);
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_root, ledger) = detached_ledger(&task);

    let (result, _plan) = apply_observed_on(
        &ledger,
        &task,
        plan,
        &worktree,
        tmp.path().join("no-such-jj"),
        no_progress(),
    )
    .await
    .expect("the apply flow reports per step, not as a command error");

    let record = ledger
        .tasks
        .read()
        .await
        .get(&task.id)
        .and_then(|t| t.review_fix_residue.clone());
    assert!(
        record.is_none(),
        "a fix that changed nothing left {record:?} behind: {result:?}"
    );
}

/// A commit failure posts no reply claiming the fix is done: the
/// fix never reached the pull request. See #79.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_failure_posts_no_fixed_replies() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(!result.pushed);
    assert!(
        plan.items[0].fix_done && plan.items[0].fix_uncommitted,
        "{:?}",
        plan.items[0]
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    let error = result.push_error.as_deref().unwrap_or_default();
    assert!(
        error.contains("could not be committed"),
        "the result must say the fix was not committed: {error:?}"
    );
}

/// #109, end to end through the real apply: the comment is edited
/// after the analysis the apply used but long before the apply
/// finishes, so its `updated_at` is well before `applied_at`. The
/// next analysis and the backfill must not treat the edited
/// wording as already fixed and answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_edited_while_an_apply_ran_is_not_carried_as_fixed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;

    // (1) The analysis captured wording A, long before the apply.
    let now = chrono::Utc::now();
    let text_a = PrReviewComment {
        body: "use a slice here".to_string(),
        updated_at: Some(now - chrono::Duration::seconds(180)),
        ..comment(1)
    };
    plan.generated_at = now - chrono::Duration::seconds(120);
    plan.comments = vec![text_a.clone()];
    let text_a_fingerprint = text_a.fingerprint();

    // (2) The apply fixes and answers from A.
    let (result, applied) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert_eq!(
        (result.fixed_ids.clone(), result.replies_posted),
        (vec![1], 0),
        "{result:?}"
    );
    assert!(applied.items[0].fix_done && !applied.items[0].reply_posted);

    // (3) While it ran, the reviewer changed the comment to B. GitHub
    // stamped that 100 seconds ago: after the analysis, before
    // `applied_at`, a whole second clear of both.
    let text_b = PrReviewComment {
        body: "use an iterator here, not a slice".to_string(),
        updated_at: Some(now - chrono::Duration::seconds(100)),
        ..text_a
    };
    assert!(text_b.updated_at.unwrap() < result.applied_at - chrono::Duration::seconds(50));

    // (5) The next analysis sees B.
    assert_eq!(
        applied.fixed_fingerprint(1),
        Some(text_a_fingerprint.as_str()),
        "the apply records the text it used, A"
    );
    let next = reanalyze(&applied, vec![text_b]);

    // (6) B was never fixed or answered.
    assert!(
        !next.items[0].fix_done,
        "B was carried or restored as fixed: {:?}",
        next.items[0]
    );
    assert!(
        !next.items[0].reply_posted,
        "B was carried or restored as answered: {:?}",
        next.items[0]
    );
}

/// A push failure posts no reply claiming the fix is done
/// either: the fix is committed locally, but has not reached
/// the pull request's branch on GitHub. See #79.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_failure_posts_no_fixed_replies() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    reject_push(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(!result.pushed, "{:?}", result.push_error);
    assert!(
        result.push_error.is_some(),
        "a rejected push must be reported"
    );
    assert!(
        plan.items[0].fix_done && plan.items[0].fix_uncommitted,
        "{:?}",
        plan.items[0]
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// After a push failure, Sync replies still posts nothing for the
/// committed-but-unpushed fix, and neither Sync nor the next
/// apply mistakes the reply it never attempted for a posted one:
/// the apply that finally pushes the existing commit -- without a
/// second commit -- posts the reply, exactly once. See #79.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_deferred_by_a_push_failure_is_posted_once_the_retry_pushes() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_push(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed && first.replies_posted == 0, "{first:?}");
    let head_after_first = git(&worktree, &["rev-parse", "HEAD"]);

    // Sync runs the same backfill as the real command first. It
    // offers nothing for a fix the remote does not hold yet.
    let mut for_sync = plan;
    for_sync.backfill_lifecycle_from_last_apply();
    attest_delivered_fixes(&mut for_sync);
    let (synced, plan) = sync_plan(&task, &worktree, for_sync).await.unwrap();
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);

    std::fs::remove_file(hook).unwrap();
    let (second, plan) = apply(&task, plan, &worktree, no_jj).await;
    assert!(second.pushed, "{:?}", second.push_error);
    assert_eq!(
        second.replies_posted, 0,
        "apply publishes no reply: {second:?}"
    );
    assert!(
        !plan.items[0].reply_posted && !plan.items[0].fix_uncommitted,
        "{:?}",
        plan.items[0]
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]),
        head_after_first,
        "the retry pushes the existing commit, it does not commit again"
    );
    assert_eq!(
        git(&repo.remote, &["rev-parse", "refs/heads/task-branch"]),
        head_after_first,
        "the reply is offered after the push of the commit that holds the fix"
    );

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
    let (again, _plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(
        (again.replied, again.fix_pending),
        (0, 0),
        "no duplicate reply: {again:?}"
    );
}

/// The login the sync fixture's `gh` reports for `gh api user`.
const SYNC_FIXTURE_LOGIN: &str = "slashit-fixture";

/// A fake `gh` for Sync's reply path that logs every call to
/// `log`. `post` is the shell run for a threaded POST, `existing`
/// the JSON answered to the list of inline comments. It posts as
/// the account `login`.
/// The fake `gh`. Its `pr view` answers the pull request head: the
/// JSON in `pr_head.json` beside `log` when a test wrote one, else the
/// worktree's HEAD, the commit a delivered fix was pushed at.
fn sync_gh(claude: &EditingClaude, log: &Path, worktree: &Path, post: &str, existing: &str) {
    let head_file = log.with_file_name("pr_head.json");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo {login:?} ;;\n  *'-X POST'*) {post} ;;\n  *'pr comment'*) echo done ;;\n  *'pr view'*) if [ -f {head_file:?} ]; then cat {head_file:?}; else printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git -C {wt:?} rev-parse HEAD)\"; fi ;;\n  *'--paginate'*) printf '%s' '{existing}' ;;\n  *) echo 4242 ;;\nesac\n",
        login = SYNC_FIXTURE_LOGIN,
        wt = worktree,
    );
    write_executable(&claude.gh, &script);
}

/// A delivered fix whose reply has not been posted yet, and the
/// Sync entry point for it.
async fn delivered_unanswered_fix(
    state: &crate::AppState,
    repo: &RepoFixture,
    worktree: &Path,
    tmp: &Path,
) -> (Task, PrReviewPlan) {
    let (task, plan) = task_with_one_fix(state, repo, worktree).await;
    let (first, mut plan) = apply(&task, plan, worktree, tmp.join("no-such-jj")).await;
    assert!(first.pushed && first.replies_posted == 0, "{first:?}");
    plan.backfill_lifecycle_from_last_apply();
    attest_delivered_fixes(&mut plan);
    (task, plan)
}

/// The attestation a Human records for each made fix, bound to the
/// tree that fix produced. Replies need it to say the fix was tested.
fn attest_delivered_fixes(plan: &mut PrReviewPlan) {
    for item in plan.items.iter_mut() {
        let (Some(comment_id), Some(effect)) = (item.comment_id, item.fix_effect.as_ref())
        else {
            continue;
        };
        item.fix_test_evidence = Some(FixTestEvidence {
            comment_id,
            source: TestEvidenceSource::HumanAttested,
            command: "cargo test".into(),
            exit_code: None,
            tested_tree: effect.after_tree.clone(),
            recorded_at: chrono::Utc::now(),
            attested_by: Some(SYNC_FIXTURE_LOGIN.into()),
        });
    }
}

/// A delivered fix with no evidence for it, or evidence that does not
/// apply, gets no reply: nothing is posted and the reason is named.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_reply_is_not_posted_without_applicable_test_evidence() {
    for (case, mutate) in [("no evidence", None), ("another tree", Some("other-tree"))] {
        let _guard = PATH_LOCK.lock().await;
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let (task, mut plan) =
            delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
        match mutate {
            None => plan.items[0].fix_test_evidence = None,
            Some(tree) => {
                if let Some(e) = plan.items[0].fix_test_evidence.as_mut() {
                    e.tested_tree = tree.into();
                }
            }
        }
        let log = tmp.path().join("gh.log");
        sync_gh(&claude, &log, &worktree, "echo 9001", "[]");

        let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

        assert_eq!(call_count(&log, "-X POST"), 0, "{case}: {synced:?}");
        assert_eq!(call_count(&log, "pr comment"), 0, "{case}: {synced:?}");
        assert_eq!(
            (synced.replied, synced.fix_pending),
            (0, 1),
            "{case}: {synced:?}"
        );
        assert!(
            synced
                .errors
                .iter()
                .any(|e| e.contains("no passing test evidence")),
            "{case}: {synced:?}"
        );
        assert!(!plan.items[0].reply_posted, "{case}: {:?}", plan.items[0]);
    }
}

/// A failed execution is not evidence: its exit status is not 0, so
/// the fix gets no reply and the reason is named.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_reply_is_not_posted_after_a_failed_test_run() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    if let Some(e) = plan.items[0].fix_test_evidence.as_mut() {
        e.source = TestEvidenceSource::Executed;
        e.attested_by = None;
        e.exit_code = Some(1);
    }
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 9001", "[]");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(call_count(&log, "pr comment"), 0, "{synced:?}");
    assert!(
        synced
            .errors
            .iter()
            .any(|e| e.contains("no passing test evidence")),
        "{synced:?}"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// Evidence for another review comment does not stand for this one.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_reply_is_not_posted_with_evidence_for_another_comment() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    if let Some(e) = plan.items[0].fix_test_evidence.as_mut() {
        e.comment_id = 999_999;
    }
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 9001", "[]");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// A publication record for the fix commit is not the evidence a
/// reply needs. Delivery is established for real first (the branch
/// holds the fix, the PR head is at it), so the only thing that
/// varies is the test evidence: missing evidence alone posts
/// nothing, and the same state with evidence posts exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn a_publication_record_without_test_evidence_does_not_post_a_fix_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (mut task, mut plan) =
        delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let commit = plan.items[0]
        .fix_commit
        .clone()
        .expect("a delivered fix records its commit");
    let mut record = crate::domain::publication::PrPublication::pending(
        uuid::Uuid::nil(),
        commit,
        "task-branch".into(),
        "https://github.com/testorg/testrepo/pull/405".into(),
        None,
        chrono::Utc::now(),
    );
    record.state = crate::domain::publication::PublicationState::Published {};
    task.pr_publication = Some(record);
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 9001", "[]");

    // Negative: the record is present, the evidence is not.
    plan.items[0].fix_test_evidence = None;
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);

    // Positive control: the same delivery with the evidence posts once.
    let mut plan = plan;
    attest_delivered_fixes(&mut plan);
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 1, "{synced:?}");
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
    let stages: Vec<_> = synced.reply_stages.iter().map(|s| s.stage).collect();
    assert_eq!(
        stages,
        vec![crate::domain::pr_reply_stage::ReplyStage::VerifiedRemotely],
        "{synced:?}"
    );
}

/// Sync posts nothing when the pull request's head is not the branch
/// tip its delivery read observed: the head moved on, so the reply
/// would not be about the commit GitHub is showing.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_reply_is_not_posted_when_the_pr_head_is_not_the_branch_tip() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    attest_delivered_fixes(&mut plan);
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 9001", "[]");
    std::fs::write(
        tmp.path().join("pr_head.json"),
        format!(r#"{{"headRefOid":"{}","state":"OPEN"}}"#, "0".repeat(40)),
    )
    .unwrap();

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(
        synced
            .errors
            .iter()
            .any(|e| e.contains("pull request head is now")),
        "{synced:?}"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// The attestation names the command, binds to the fix's tree and
/// the attesting account, and refuses an item with no fix made.
#[tokio::test(flavor = "multi_thread")]
async fn an_attestation_binds_to_the_fix_it_describes_and_refuses_unfixed_items() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (_task, mut plan) =
        delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let comment = plan.items[0].comment_id.unwrap();
    let tree = plan.items[0]
        .fix_effect
        .as_ref()
        .unwrap()
        .after_tree
        .clone();
    plan.items[0].fix_test_evidence = None;
    let at = chrono::Utc::now();

    record_attestation(&mut plan, comment, "cargo test", &tree, "reviewer", at).unwrap();

    let evidence = plan.items[0].fix_test_evidence.clone().unwrap();
    assert_eq!(evidence.tested_tree, tree);
    assert_eq!(evidence.comment_id, comment);
    assert_eq!(evidence.command, "cargo test");
    assert_eq!(evidence.attested_by.as_deref(), Some("reviewer"));
    assert_eq!(evidence.source, TestEvidenceSource::HumanAttested);
    assert_eq!(evidence.recorded_at, at);
    // The stored record survives a restart as the same record.
    let json = serde_json::to_string(&plan).unwrap();
    let back: PrReviewPlan = serde_json::from_str(&json).unwrap();
    assert_eq!(back.items[0].fix_test_evidence, Some(evidence.clone()));

    // A comment that another item shares names no single fix: refused,
    // and the recorded attestation is left as it was.
    let copy = plan.items[0].clone();
    plan.items.push(copy);
    let shared = record_attestation(&mut plan, comment, "cargo test", &tree, "other", at);
    assert!(shared.unwrap_err().contains("More than one review item"));
    assert_eq!(plan.items[0].fix_test_evidence, Some(evidence.clone()));
    plan.items.pop();

    // Only a Fix takes an attestation.
    plan.items[0].decision = PrReviewDecision::Skip;
    assert!(record_attestation(&mut plan, comment, "cargo test", &tree, "other", at).is_err());
    plan.items[0].decision = PrReviewDecision::Fix;

    // A made fix with no recorded effect has nothing to bind to.
    let effect_before = plan.items[0].fix_effect.take();
    assert!(record_attestation(&mut plan, comment, "cargo test", &tree, "other", at).is_err());
    plan.items[0].fix_effect = effect_before;
    assert_eq!(plan.items[0].fix_test_evidence, Some(evidence.clone()));

    // A tree other than the one this fix produced is refused, and nothing changes.
    let other = record_attestation(
        &mut plan,
        comment,
        "cargo test",
        "not-the-fix-tree",
        "reviewer",
        at,
    );
    assert!(other.unwrap_err().contains("not run on the tree"));
    assert_eq!(plan.items[0].fix_test_evidence, Some(evidence.clone()));

    plan.items[0].fix_done = false;
    assert!(
        record_attestation(&mut plan, comment, "cargo test", &tree, "reviewer", at).is_err()
    );
    assert!(
        record_attestation(&mut plan, 999_999, "cargo test", &tree, "reviewer", at).is_err()
    );
    assert_eq!(
        plan.items[0]
            .fix_test_evidence
            .as_ref()
            .map(|e| e.comment_id),
        Some(comment)
    );
}

/// Approves every reply the plan would post, each with the text it
/// holds now: what the person sees in the approval panel.
fn approve_all_owed(plan: &PrReviewPlan) -> Vec<ApprovedPublicReply> {
    plan.items
        .iter()
        .filter(|i| i.approved && matches!(i.decision, PrReviewDecision::Fix))
        .filter_map(|i| {
            // Only a reply the panel offers can be approved.
            Some(ApprovedPublicReply {
                comment_id: i.comment_id?,
                body: outgoing_reply_text(plan, i)?,
                accept_possible_duplicate: i.reply_uncertain,
            })
        })
        .collect()
}

async fn sync_plan(
    task: &Task,
    worktree: &Path,
    plan: PrReviewPlan,
) -> Result<(SyncPrRepliesResult, PrReviewPlan), String> {
    let approved = approve_all_owed(&plan);
    sync_pr_review_replies_inner(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        plan,
        &approved,
    )
    .await
}

fn call_count(log: &Path, needle: &str) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(needle))
        .count()
}

/// Sync answers an inline comment once, in its own thread.
#[tokio::test(flavor = "multi_thread")]
async fn sync_answers_an_inline_comment_only_in_its_thread() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1);
    assert_eq!(call_count(&log, "pr comment"), 0);
    assert!(
        plan.items[0].reply_posted && plan.items[0].reply_comment_id == Some(777),
        "{:?}",
        plan.items[0]
    );
}

/// A failed threaded POST posts nothing else and is retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_threaded_reply_is_not_replaced_and_is_retried() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "exit 1", "[]");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(!synced.errors.is_empty(), "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1);
    assert_eq!(
        call_count(&log, "pr comment"),
        0,
        "no unnamed PR-level fallback"
    );
    assert!(
        !plan.items[0].reply_posted
            && plan.items[0].pr_reply_text.as_deref() == Some("Fixed it."),
        "{:?}",
        plan.items[0]
    );

    // The endpoint works again: one threaded reply, no PR comment.
    std::fs::remove_file(&log).unwrap();
    sync_gh(&claude, &log, &worktree, "echo 778", "[]");
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1);
    assert_eq!(call_count(&log, "pr comment"), 0);
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// An earlier POST whose response was lost is found, not repeated.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_already_on_github_is_adopted_not_posted_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 1",
        r#"[{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"}]"#,
    );

    let (_synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 0);
    assert_eq!(call_count(&log, "pr comment"), 0);
    assert!(
        plan.items[0].reply_posted && plan.items[0].reply_comment_id == Some(901),
        "{:?}",
        plan.items[0]
    );
}

/// A thread where this account already wrote other text is held:
/// the approved reply is neither adopted nor posted, and the other
/// reply is left as it is.
#[tokio::test(flavor = "multi_thread")]
async fn an_own_reply_with_other_text_is_held_not_adopted_or_posted() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 777",
        r#"[{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"I will investigate.","created_at":"2026-01-01T00:00:00Z"}]"#,
    );

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(
        (synced.replied, synced.held_uncertain),
        (0, 1),
        "{synced:?}"
    );
    assert!(
        synced.errors.iter().any(|e| e.contains("comment 901")),
        "the existing reply is named: {:?}",
        synced.errors
    );
    assert_eq!(call_count(&log, "-X POST"), 0, "no duplicate POST");
    assert_eq!(
        call_count(&log, "-X PATCH"),
        0,
        "the existing reply is not rewritten"
    );
    assert!(
        !plan.items[0].reply_posted && plan.items[0].reply_comment_id.is_none(),
        "{:?}",
        plan.items[0]
    );
}

/// Two copies of the approved reply on one thread: neither is
/// chosen as the delivery, and nothing is posted.
#[tokio::test(flavor = "multi_thread")]
async fn two_own_copies_of_the_approved_reply_are_held_as_ambiguous() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 777",
        r#"[{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"},{"id":902,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-02T00:00:00Z"}]"#,
    );

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(
        (synced.replied, synced.held_uncertain),
        (0, 1),
        "{synced:?}"
    );
    assert_eq!(call_count(&log, "-X POST"), 0);
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// The approved reply is found on a later page of the thread and
/// adopted, not posted again.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_on_a_later_page_is_adopted_not_posted_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 777",
        r#"[{"id":5,"in_reply_to_id":7,"user":{"login":"someone-else"},"body":"x"}][{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"}]"#,
    );

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!((synced.replied, synced.discovered), (0, 1), "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 0);
    assert_eq!(
        plan.items[0].reply_comment_id,
        Some(901),
        "{:?}",
        plan.items[0]
    );
}

/// An unreadable thread stops the reply: nothing is posted on a
/// guess, and the error is reported.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_thread_posts_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "not json");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(!synced.errors.is_empty(), "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 0);
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// The authenticated login is what the `gh` in use reports for
/// `gh api user --jq .login`, and `None` when it cannot be answered.
#[tokio::test(flavor = "multi_thread")]
async fn the_authenticated_login_is_what_gh_reports_and_none_when_it_cannot() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[(
            "api user --jq .login".to_string(),
            "printf 'someone'".to_string(),
        )],
    );
    assert_eq!(gh_authenticated_login().await.as_deref(), Some("someone"));

    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[("api user --jq .login".to_string(), "exit 1".to_string())],
    );
    assert!(gh_authenticated_login().await.is_none());
}

/// Discovery picks our latest reply, even when another user's
/// newer reply sits on the same thread, and never a comment that
/// is not a reply.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_returns_only_our_replies_even_when_another_user_replied_later() {
    let _guard = PATH_LOCK.lock().await;
    let comments = r#"[
                    {"id":333,"body":"not a reply"},
                    {"id":111,"in_reply_to_id":99,"user":{"login":"slashit-fixture"},"created_at":"2026-01-01T00:00:00Z"},
                    {"id":222,"in_reply_to_id":99,"user":{"login":"someone-else"},"created_at":"2026-01-02T00:00:00Z"}
                ]"#;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[
            (
                "api user --jq .login".to_string(),
                "printf 'slashit-fixture'".to_string(),
            ),
            (
                "api --paginate repos/owner/repo/pulls/42/comments?per_page=100".to_string(),
                format!("printf '{comments}'"),
            ),
        ],
    );

    let own = discover_own_replies("owner/repo", "42", 99, "slashit-fixture")
        .await
        .expect("discovery reads the thread");
    assert_eq!(
        own.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![111],
        "another user's reply is not ours"
    );
    let caseless = discover_own_replies("owner/repo", "42", 99, "SLaShIt-FiXtUrE")
        .await
        .expect("discovery reads the thread");
    assert_eq!(caseless.len(), 1, "the author check ignores ASCII case");
}

/// A reply written only by someone else is never adopted as ours.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_adopts_no_reply_written_by_someone_else() {
    let _guard = PATH_LOCK.lock().await;
    let comments = r#"[
                    {"id":222,"in_reply_to_id":99,"user":{"login":"someone-else"},"created_at":"2026-01-02T00:00:00Z"}
                ]"#;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[
            (
                "api user --jq .login".to_string(),
                "printf 'slashit-fixture'".to_string(),
            ),
            (
                "api --paginate repos/owner/repo/pulls/42/comments?per_page=100".to_string(),
                format!("printf '{comments}'"),
            ),
        ],
    );

    let own = discover_own_replies("owner/repo", "42", 99, "slashit-fixture")
        .await
        .expect("discovery reads the thread");
    assert!(own.is_empty(), "someone else's reply is not ours: {own:?}");
}

/// A candidate whose JSON carries no `user.login` is not a match.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_adopts_no_reply_without_a_user_login() {
    let _guard = PATH_LOCK.lock().await;
    let comments = r#"[
                    {"id":901,"in_reply_to_id":99,"created_at":"2026-01-01T00:00:00Z"}
                ]"#;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[
            (
                "api user --jq .login".to_string(),
                "printf 'slashit-fixture'".to_string(),
            ),
            (
                "api --paginate repos/owner/repo/pulls/42/comments?per_page=100".to_string(),
                format!("printf '{comments}'"),
            ),
        ],
    );

    let own = discover_own_replies("owner/repo", "42", 99, "slashit-fixture")
        .await
        .expect("discovery reads the thread");
    assert!(
        own.is_empty(),
        "a reply with no known author is not ours: {own:?}"
    );
}

/// `gh api --paginate` prints one JSON array per page, back to back.
/// A matching reply on the second page is found, so Sync cannot
/// miss the delivery and post a duplicate.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_reads_every_page_and_finds_a_reply_on_a_later_page() {
    let _guard = PATH_LOCK.lock().await;
    let pages = r#"[{"id":5,"in_reply_to_id":7,"user":{"login":"someone-else"},"body":"x"}][{"id":901,"in_reply_to_id":99,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"}]"#;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[(
            "api --paginate repos/owner/repo/pulls/42/comments?per_page=100".to_string(),
            format!("printf '{pages}'"),
        )],
    );

    let own = discover_own_replies("owner/repo", "42", 99, "slashit-fixture")
        .await
        .expect("every page is read");
    assert_eq!(
        classify_existing_reply(&own, "Fixed it."),
        ExistingReply::Matched(901),
        "{own:?}"
    );
}

/// A page that cannot be read is an error, never an empty thread:
/// an empty answer would look like no reply and permit a POST.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_fails_closed_on_an_unreadable_answer() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[(
            "api --paginate repos/owner/repo/pulls/42/comments?per_page=100".to_string(),
            "printf '[{\"id\":1'".to_string(),
        )],
    );

    assert!(
        discover_own_replies("owner/repo", "42", 99, "slashit-fixture")
            .await
            .is_err()
    );
}

/// The exact approved text is required: other wording is `Differs`,
/// one exact copy is `Matched`, several are `Ambiguous`, and an
/// empty thread is `Absent`.
#[test]
fn an_existing_reply_is_matched_only_on_its_exact_body() {
    let reply = |id: u64, body: &str, secs: i64| OwnReply {
        id,
        body: body.to_string(),
        created: chrono::DateTime::from_timestamp(secs, 0).unwrap(),
    };
    assert_eq!(
        classify_existing_reply(&[], "Fixed it."),
        ExistingReply::Absent
    );
    assert_eq!(
        classify_existing_reply(&[reply(1, "I will investigate.", 10)], "Fixed it."),
        ExistingReply::Differs(vec![1]),
        "a different message is never adopted"
    );
    assert_eq!(
        classify_existing_reply(
            &[reply(1, "Fixed it. ", 10), reply(2, "Fixed it.", 20)],
            "Fixed it."
        ),
        ExistingReply::Matched(2),
        "trailing whitespace is a different body"
    );
    assert_eq!(
        classify_existing_reply(
            &[reply(1, "Fixed it.", 10), reply(2, "Fixed it.", 20)],
            "Fixed it."
        ),
        ExistingReply::Ambiguous(vec![2, 1]),
        "two copies cannot be told apart"
    );
    assert_eq!(
        classify_existing_reply(
            &[reply(1, "Other.", 10), reply(2, "Fixed it.", 20)],
            "Fixed it."
        ),
        ExistingReply::Matched(2),
        "an unrelated reply beside the exact one does not block it"
    );
}

/// With no authenticated login, Sync adopts no reply: each item
/// becomes unmatched rather than letting an unverified comment on
/// the thread stand in for the account's own reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_whose_login_cannot_be_determined_adopts_no_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    // A legacy reply: posted before public drafts were recorded, its
    // GitHub id never tracked — the shape Sync resolves by discovery.
    plan.items[0].reply_posted = true;
    plan.items[0].reply_comment_id = None;
    plan.items[0].pr_reply_text = None;

    let log = tmp.path().join("gh.log");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'api user'*) exit 1 ;;\n  *'pr list'*) printf '[]' ;;\n  *) exit 1 ;;\nesac\n"
    );
    write_executable(&claude.gh, &script);

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(
        (synced.replied, synced.discovered, synced.unmatched),
        (0, 0, 1),
        "{synced:?}"
    );
    assert_eq!(
        call_count(&log, "--paginate"),
        0,
        "no reply list is asked for when the account is unknown"
    );
    assert_eq!(
        call_count(&log, "-X PATCH"),
        0,
        "nothing unverifiable is rewritten"
    );
    assert!(
        plan.items[0].reply_comment_id.is_none(),
        "{:?}",
        plan.items[0]
    );
    assert_eq!(synced.errors.len(), 1, "{synced:?}");
    assert!(
        synced.errors[0].starts_with("comment 1")
            && synced.errors[0].contains("could not be determined"),
        "{synced:?}"
    );
}

/// A thread that holds only another person's reply adopts nothing,
/// and the unmatched item says why.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_adopts_no_reply_names_the_unmatched_item() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    plan.items[0].reply_posted = true;
    plan.items[0].reply_comment_id = None;
    plan.items[0].pr_reply_text = None;
    let log = tmp.path().join("gh.log");
    sync_gh(
        &claude,
        &log,
        &worktree,
        "exit 1",
        r#"[{"id":5,"in_reply_to_id":1,"user":{"login":"someone-else"},"body":"Done."}]"#,
    );

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!((synced.discovered, synced.unmatched), (0, 1), "{synced:?}");
    assert_eq!(synced.errors.len(), 1, "{synced:?}");
    assert!(
        synced.errors[0].starts_with("comment 1")
            && synced.errors[0].contains("no reply by the posting account"),
        "{synced:?}"
    );
    assert_eq!(plan.items[0].reply_comment_id, None, "{:?}", plan.items[0]);
    assert_eq!(call_count(&log, "-X POST"), 0);
}

/// Installs a `gh` for Sync that force-moves the pull request's
/// branch back before the fix when it is asked `trigger`: the remote
/// moves after Sync first read it and before it posts.
fn gh_that_drops_the_fix_on(
    claude: &EditingClaude,
    repo: &RepoFixture,
    log: &Path,
    trigger: &str,
) {
    let before_fix = git(&repo.remote, &["rev-parse", "refs/heads/task-branch~1"]);
    let remote = &repo.remote;
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in *{trigger:?}*) git --git-dir={remote:?} update-ref refs/heads/task-branch {before_fix} || exit 9 ;; esac\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo {login} ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git --git-dir={remote:?} rev-parse refs/heads/task-branch)\" ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
        login = SYNC_FIXTURE_LOGIN,
    );
    write_executable(&claude.gh, &script);
}

/// The branch moves while Sync looks for an existing reply: the fix
/// is no longer on it, so the threaded reply is not posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_threaded_reply_is_not_posted_when_the_remote_head_moves_during_sync() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    gh_that_drops_the_fix_on(&claude, &repo, &log, "--paginate");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(
        synced
            .errors
            .iter()
            .any(|e| e.contains("nothing was posted")),
        "{synced:?}"
    );
    assert!(
        !plan.items[0].reply_posted && plan.items[0].fix_uncommitted,
        "{:?}",
        plan.items[0]
    );
}

/// The same for a PR-level reply, which must also leave no record:
/// nothing was sent, so nothing is held as possibly posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_level_reply_is_not_posted_when_the_remote_head_moves_during_sync() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    plan.comments[0].kind = PrCommentKind::Conversation;
    let log = tmp.path().join("gh.log");
    gh_that_drops_the_fix_on(&claude, &repo, &log, "api user");
    let approved = approve_all_owed(&plan);

    let (synced, plan, records) = sync_pr_review_replies_persisting(
        task,
        worktree.to_str().unwrap().to_string(),
        plan,
        &approved,
        |_, _| async { Ok(()) },
    )
    .await
    .unwrap();

    assert_eq!(call_count(&log, "pr comment"), 0, "{synced:?}");
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(!plan.items[0].reply_uncertain, "{:?}", plan.items[0]);
    assert!(records.is_empty(), "{records:?}");
}

/// A uniquely identified non-inline comment gets one PR-level
/// comment that begins with its URL.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_inline_comment_gets_a_named_pr_level_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    plan.comments[0].kind = PrCommentKind::Conversation;
    plan.comments[0].url =
        Some("https://github.com/testorg/testrepo/pull/405#issuecomment-1".to_string());
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 1", "[]");

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 0);
    assert_eq!(call_count(&log, "pr comment"), 1);
    assert!(
        call_count(
            &log,
            "--body Re https://github.com/testorg/testrepo/pull/405#issuecomment-1"
        ) == 1,
        "{}",
        std::fs::read_to_string(&log).unwrap()
    );
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// A missing or duplicated original identity, like any failed
/// preflight, makes no public call and changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_or_ambiguous_identity_makes_no_public_call() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 1", "[]");

    let mut missing = plan.clone();
    missing.comments.clear();
    let mut duplicate = plan.clone();
    duplicate.comments.push(duplicate.comments[0].clone());
    for broken in [missing, duplicate] {
        let before = broken.items[0].clone();
        let err = sync_plan(&task, &worktree, broken)
            .await
            .expect_err("preflight refuses");
        assert!(err.contains("Nothing was posted"), "{err}");
        assert!(!before.reply_posted);
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "",
        "no gh call at all"
    );
}

/// #96 case 1, a plan persisted by a build that cleared
/// `fix_uncommitted` as soon as the commit succeeded: the fix is
/// committed locally, the push failed, no reply was posted.
/// Neither Apply nor Sync may now post "fixed" for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_plan_whose_fix_was_committed_but_never_pushed_gets_no_fixed_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    reject_push(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, mut plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "the fix never reached the remote"
    );
    // The old build's persisted state: committed, marker cleared,
    // no provenance of any kind.
    plan.items[0].fix_uncommitted = false;
    plan.last_apply = None;

    let mut for_sync = plan.clone();
    for_sync.backfill_lifecycle_from_last_apply();
    let (synced, synced_plan) = sync_plan(&task, &worktree, for_sync).await.unwrap();
    assert_eq!(
        synced.replied, 0,
        "Sync posted a fixed reply for an unpushed fix: {synced:?}"
    );
    assert!(
        !synced_plan.items[0].reply_posted,
        "{:?}",
        synced_plan.items[0]
    );

    let (second, plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(
        second.replies_posted, 0,
        "Apply posted a fixed reply for an unpushed fix: {second:?}"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// #96 case 2: a fix's edits were discarded before any commit
/// held them. The next apply finds nothing to commit and a branch
/// equal to its `origin` tracking ref, which proves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_whose_edits_were_discarded_before_a_commit_gets_no_fixed_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed && first.replies_posted == 0, "{first:?}");
    assert!(plan.items[0].fix_done && plan.items[0].fix_uncommitted);
    // The edits vanish: cleanup after a failure, a recreated checkout.
    git(&worktree, &["reset", "-q", "--hard"]);
    git(&worktree, &["clean", "-fdq"]);
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
    std::fs::remove_file(&hook).unwrap();

    let (second, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert_eq!(
        second.replies_posted, 0,
        "a fix that exists nowhere was reported fixed: {second:?}"
    );
    assert_eq!(
        second.push_error, None,
        "nothing failed, so no push error: {second:?}"
    );
    assert!(
        second.failed_ids.is_empty() && second.fix_errors.is_empty(),
        "{second:?}"
    );
    assert!(
        second
            .agent_summary
            .contains("no longer in the task checkout"),
        "the outcome is explained in the summary: {}",
        second.agent_summary
    );
    assert!(
        second
            .agent_summary
            .contains("does not make them again unless \"Make unconfirmed fixes again\" is ticked"),
        "the way to make them again is the opt-in: {}",
        second.agent_summary
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    assert!(!remote_branch_has_file(&repo, "review-fix-1.txt"));

    let (synced, _plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 0, "{synced:?}");
}

/// Sync replies with the same plan and checkout an apply would use.
async fn sync(
    task: &Task,
    worktree: &Path,
    plan: PrReviewPlan,
) -> (SyncPrRepliesResult, PrReviewPlan) {
    let approved = approve_all_owed(&plan);
    sync_pr_review_replies_inner(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        plan,
        &approved,
    )
    .await
    .expect("sync reports per item, not as a command error")
}

/// A comment of `kind` numbered `id`, for the Sync identity tests.
fn sync_comment(id: Option<u64>, kind: PrCommentKind, url: Option<&str>) -> PrReviewComment {
    PrReviewComment {
        id,
        kind,
        author: "rev".to_string(),
        author_association: Some("MEMBER".to_string()),
        body: format!("comment {id:?}"),
        path: None,
        line: None,
        url: url.map(str::to_string),
        created_at: None,
        updated_at: None,
    }
}

/// A fix pushed to the pull request's branch (so the delivery check
/// confirms it), with the forge replaced by one that logs every call.
/// Returns the plan, the checkout and the log; the plan holds `comments`
/// and `edit` has changed it before Sync runs.
async fn delivered_fix_with_logging_gh(
    claude: &EditingClaude,
    state: &crate::AppState,
    repo: &RepoFixture,
    comments: Vec<PrReviewComment>,
    edit: impl FnOnce(&mut PrReviewPlan),
) -> (Task, PrReviewPlan, PathBuf, PathBuf) {
    let worktree = task_checkout_for_review(repo, false);
    let no_jj = repo.checkout.join("no-such-jj");
    let log = repo.checkout.parent().unwrap().join("gh-calls.log");
    // `pr view` answers the head the fix is pushed at, as the head check
    // Apply and Sync make requires. Installed before the first Apply.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git -C {worktree:?} rev-parse HEAD)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n",
        worktree = worktree,
    );
    write_executable(&claude.gh, &script);
    let (task, plan) = task_with_one_fix(state, repo, &worktree).await;
    let (first, mut plan) = apply(&task, plan, &worktree, no_jj).await;
    assert!(
        first.pushed && plan.items[0].fix_done && !plan.items[0].fix_uncommitted,
        "{first:?}"
    );
    plan.comments = comments;
    edit(&mut plan);
    attest_delivered_fixes(&mut plan);
    (task, plan, worktree, log)
}

/// Every logged `gh` call except the reads: the task branch's own
/// pull request, the authenticated login and the list of inline
/// comments.
fn gh_writes(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            !l.starts_with("pr list")
                && !l.starts_with("api --paginate")
                && !l.starts_with("api user")
                && !l.starts_with("pr view")
        })
        .map(str::to_string)
        .collect()
}

/// A fake `gh` that answers like the default one and logs every call,
/// for a test that must see what Apply itself sends.
fn logging_default_gh(claude: &EditingClaude, log: &Path, worktree: &Path) {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git -C {worktree:?} rev-parse HEAD)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n",
        worktree = worktree,
    );
    write_executable(&claude.gh, &script);
}

/// R1: Apply of a delivered fix publishes nothing. The fix and its
/// proposed reply are kept for review; no GitHub write happens.
#[tokio::test(flavor = "multi_thread")]
async fn apply_of_a_delivered_fix_publishes_no_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let log = repo.checkout.parent().unwrap().join("apply-gh.log");
    logging_default_gh(&claude, &log, &worktree);
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    assert!(
        result.pushed && !plan.items[0].fix_uncommitted,
        "{result:?}"
    );
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    assert_eq!(
        approve_all_owed(&plan).len(),
        1,
        "the reply stays owed for review"
    );
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(call_count(&log, "-X POST"), 0, "{calls}");
    assert_eq!(call_count(&log, "pr comment"), 0, "{calls}");
}

/// R2: Sync posts exactly the text the person approved, once.
#[tokio::test(flavor = "multi_thread")]
async fn sync_posts_the_exact_approved_text_once() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    let shown = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let approved = vec![ApprovedPublicReply {
        comment_id: 1,
        body: shown.clone(),
        accept_possible_duplicate: false,
    }];

    let (result, plan) = sync_pr_review_replies_inner(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        plan,
        &approved,
    )
    .await
    .unwrap();

    assert_eq!(result.replied, 1, "{result:?}");
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
    let writes = gh_writes(&log);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(
        writes[0].contains(&format!("body={shown}")),
        "the posted text is not the approved text: {writes:?}"
    );
}

/// R2: a reply whose text changed after approval is refused as a
/// whole, and nothing is posted; an unapproved reply is never posted.
#[tokio::test(flavor = "multi_thread")]
async fn sync_refuses_changed_or_unapproved_text_and_posts_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    let dir = worktree.to_str().unwrap().to_string();

    let stale = vec![ApprovedPublicReply {
        comment_id: 1,
        body: "wording the person never saw".to_string(),
        accept_possible_duplicate: false,
    }];
    let err = sync_pr_review_replies_inner(task.clone(), dir.clone(), plan.clone(), &stale)
        .await
        .err()
        .expect("a changed text is refused");
    assert!(err.contains("changed after you reviewed it"), "{err}");

    let unknown = vec![ApprovedPublicReply {
        comment_id: 999,
        body: outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply"),
        accept_possible_duplicate: false,
    }];
    let err = sync_pr_review_replies_inner(task.clone(), dir.clone(), plan.clone(), &unknown)
        .await
        .err()
        .expect("an unapproved comment is refused");
    assert!(
        err.contains("has no approved fix in the stored review plan"),
        "{err}"
    );
    assert!(
        err.contains("Ticking Approve") && err.contains("Apply"),
        "{err}"
    );
    assert!(!err.contains("reload"), "{err}");

    assert!(gh_writes(&log).is_empty(), "{:?}", gh_writes(&log));
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// R2: with no reply approved, Sync posts nothing and reports the
/// owed reply as awaiting approval.
#[tokio::test(flavor = "multi_thread")]
async fn sync_with_no_approval_posts_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;

    let (result, plan) = sync_pr_review_replies_inner(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        plan,
        &[],
    )
    .await
    .unwrap();

    assert_eq!(
        (result.replied, result.awaiting_approval),
        (0, 1),
        "{result:?}"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    assert!(gh_writes(&log).is_empty(), "{:?}", gh_writes(&log));
}

/// R3: a threaded POST that fails after GitHub stored the reply is
/// found by the next Sync, which adopts it instead of posting again.
#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_threaded_post_is_adopted_not_repeated() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    // The POST stores the reply, then fails; the listing shows it from then on.
    let stored = log.with_extension("stored");
    // The stored reply carries the text that was POSTed, as GitHub lists it.
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let listing = log.with_extension("listing");
    let reply = serde_json::json!([{
        "id": 777,
        "in_reply_to_id": 1,
        "user": {"login": "slashit-fixture"},
        "body": body,
        "created_at": "2026-01-01T00:00:00Z",
    }]);
    std::fs::write(&listing, reply.to_string()).unwrap();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'-X POST'*) touch {stored:?}; echo 'connection reset' >&2; exit 1 ;;\n  *'--paginate'*) if [ -f {stored:?} ]; then cat {listing:?}; else printf '%s' '[]'; fi ;;\n  *) echo 4242 ;;\nesac\n",
    )
    .replace("REMOTE_PATH", &crate::test_helpers::shell_single_quote(&repo.remote));
    write_executable(&claude.gh, &script);
    let dir = worktree.to_str().unwrap().to_string();
    let approved = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: false,
    }];

    let (first, plan) =
        sync_pr_review_replies_inner(task.clone(), dir.clone(), plan, &approved)
            .await
            .unwrap();
    assert_eq!(first.replied, 0, "{first:?}");
    assert_eq!(first.errors.len(), 1, "{first:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);

    let (second, plan) = sync_pr_review_replies_inner(task.clone(), dir, plan, &approved)
        .await
        .unwrap();
    assert_eq!((second.replied, second.discovered), (0, 1), "{second:?}");
    assert!(
        plan.items[0].reply_posted && plan.items[0].reply_comment_id == Some(777),
        "{:?}",
        plan.items[0]
    );
    assert_eq!(
        call_count(&log, "-X POST"),
        1,
        "{:?}",
        std::fs::read_to_string(&log)
    );
}

/// R3: a PR-level reply whose POST failed may already be on GitHub.
/// It is not posted again without the person accepting that risk.
#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_pr_level_post_is_held_until_the_duplicate_risk_is_accepted() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    // The first PR-level POST fails after it may have landed; later ones succeed.
    let attempted = log.with_extension("attempted");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'pr comment'*) if [ -f {attempted:?} ]; then echo done; else touch {attempted:?}; echo 'timeout' >&2; exit 1; fi ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
    )
    .replace("REMOTE_PATH", &crate::test_helpers::shell_single_quote(&repo.remote));
    write_executable(&claude.gh, &script);
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body: body.clone(),
        accept_possible_duplicate: false,
    }];
    let accepted = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: true,
    }];

    let (first, plan) = sync_pr_review_replies_inner(task.clone(), dir.clone(), plan, &plain)
        .await
        .unwrap();
    assert_eq!(first.errors.len(), 1, "{first:?}");
    assert!(
        plan.items[0].reply_uncertain && !plan.items[0].reply_posted,
        "{:?}",
        plan.items[0]
    );

    let (held, plan) = sync_pr_review_replies_inner(task.clone(), dir.clone(), plan, &plain)
        .await
        .unwrap();
    assert_eq!((held.replied, held.held_uncertain), (0, 1), "{held:?}");
    assert_eq!(
        call_count(&log, "pr comment"),
        1,
        "not retried without acceptance"
    );

    let (retried, plan) = sync_pr_review_replies_inner(task.clone(), dir, plan, &accepted)
        .await
        .unwrap();
    assert_eq!(retried.replied, 1, "{retried:?}");
    assert!(
        plan.items[0].reply_posted && !plan.items[0].reply_uncertain,
        "{:?}",
        plan.items[0]
    );
    assert_eq!(
        call_count(&log, "pr comment"),
        2,
        "accepted retry posts once"
    );
}

/// The plan snapshots that reached the store, in order.
type Stored = std::sync::Arc<std::sync::Mutex<Vec<PrReviewPlan>>>;

async fn save_snapshot(stored: Stored, plan: PrReviewPlan) -> Result<(), String> {
    stored.lock().unwrap().push(plan);
    Ok(())
}

/// Saves a snapshot, signals it, and never returns: the process stops
/// after the record and before the POST.
async fn save_then_stop(
    stored: Stored,
    reached: std::sync::Arc<tokio::sync::Notify>,
    plan: PrReviewPlan,
) -> Result<(), String> {
    stored.lock().unwrap().push(plan);
    reached.notify_one();
    std::future::pending().await
}

/// Saves the first snapshot and fails every later one.
async fn save_first_only(
    stored: Stored,
    saves: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    plan: PrReviewPlan,
) -> Result<(), String> {
    if saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
        stored.lock().unwrap().push(plan);
        Ok(())
    } else {
        Err("simulated write failure".to_string())
    }
}

fn last_stored(stored: &Stored) -> PrReviewPlan {
    stored
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a stored snapshot")
}

/// R3: a PR-level reply is recorded before its POST. A record that
/// cannot be saved means nothing is posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_level_reply_is_not_posted_when_its_record_cannot_be_saved() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let approved = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: false,
    }];
    let dir = worktree.to_str().unwrap().to_string();

    // The save is attempted and fails. Naming the save failure (not
    // only "nothing was posted") shows the refusal was not the head check.
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempts.clone();
    let (result, plan, _) =
        sync_pr_review_replies_persisting(task, dir, plan, &approved, move |_, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err::<(), String>("disk full".to_string()) }
        })
        .await
        .unwrap();

    assert!(
        attempts.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the record was never saved"
    );
    assert_eq!(result.replied, 0, "{result:?}");
    assert!(
        result
            .errors
            .iter()
            .any(|e| e.contains("could not record") && e.contains("disk full")),
        "{result:?}"
    );
    assert_eq!(
        call_count(&log, "pr comment"),
        0,
        "no POST without a saved record"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// Waits until a sync reaches the point where its record is saved. It
/// panics, instead of hanging, when the sync finishes first (no record
/// was saved) or does not reach that point within 60 seconds. Every
/// failing path leaves no spawned task running.
async fn wait_for_persistence_point<T: Send + 'static, E: std::fmt::Debug + Send + 'static>(
    interrupted: &mut tokio::task::JoinHandle<Result<T, E>>,
    reached: &tokio::sync::Notify,
) {
    let abort = interrupted.abort_handle();
    tokio::select! {
        () = reached.notified() => {}
        done = &mut *interrupted => {
            panic!("the sync finished before its record was saved: {:?}", done.map(|r| r.map(|_| ())));
        }
        () = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
            abort.abort();
            panic!("the sync did not reach its record within 60 seconds");
        }
    }
}

/// Negative control for the persistence wait: when GitHub's head is not
/// the branch tip, Sync reports that refusal and saves no record. The
/// test asserts the reported refusal, so an unrelated early return
/// cannot pass it.
#[tokio::test(flavor = "multi_thread")]
async fn a_head_other_than_the_branch_tip_is_refused_and_saves_no_record() {
    // Installing the fake `claude` and `gh` changes PATH, so the test
    // holds the same lock as its siblings, taken before the install.
    let _guard = crate::test_helpers::PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    std::fs::write(
        log.with_file_name("pr_head.json"),
        "{\"headRefOid\":\"0000000000000000000000000000000000000000\",\"state\":\"OPEN\"}",
    )
    .unwrap();
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: false,
    }];
    let stored: Stored = Default::default();
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut interrupted = tokio::spawn({
        let (task, dir, plan, plain) = (task.clone(), dir.clone(), plan.clone(), plain.clone());
        let (stored, reached) = (stored.clone(), reached.clone());
        async move {
            sync_pr_review_replies_persisting(task, dir, plan, &plain, move |p, _| {
                save_then_stop(stored.clone(), reached.clone(), p)
            })
            .await
        }
    });
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), &mut interrupted)
        .await
        .expect("the refused sync finishes within 60 seconds")
        .expect("the sync task does not panic");
    let (result, _, _) = outcome.expect("the refusal is reported as a result");
    assert!(
        result
            .errors
            .iter()
            .any(|e| e.contains("pull request head is now")),
        "{result:?}"
    );
    assert!(
        stored.lock().unwrap().is_empty(),
        "a refused head saves no record"
    );
}

/// R3: a process that stops after the record and before the POST
/// leaves a record that holds the reply. Restarting does not post it
/// until the person accepts the duplicate risk.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_pr_level_reply_survives_a_stop_before_its_post() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body: body.clone(),
        accept_possible_duplicate: false,
    }];
    let stored: Stored = Default::default();

    // Stopped at a known point, so the test does not race a timer.
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let interrupted = tokio::spawn({
        let (task, dir, plan, plain) = (task.clone(), dir.clone(), plan.clone(), plain.clone());
        let (stored, reached) = (stored.clone(), reached.clone());
        async move {
            sync_pr_review_replies_persisting(task, dir, plan, &plain, move |p, _| {
                save_then_stop(stored.clone(), reached.clone(), p)
            })
            .await
        }
    });
    let mut interrupted = interrupted;
    let abort = interrupted.abort_handle();
    wait_for_persistence_point(&mut interrupted, &reached).await;
    abort.abort();
    assert!(interrupted.await.unwrap_err().is_cancelled());
    assert_eq!(call_count(&log, "pr comment"), 0, "stopped before the POST");

    let saved = last_stored(&stored);
    assert!(
        saved.items[0].reply_uncertain && !saved.items[0].reply_posted,
        "{:?}",
        saved.items[0]
    );

    let (held, restarted) =
        sync_pr_review_replies_inner(task.clone(), dir.clone(), saved.clone(), &plain)
            .await
            .unwrap();
    assert_eq!((held.replied, held.held_uncertain), (0, 1), "{held:?}");
    assert_eq!(
        call_count(&log, "pr comment"),
        0,
        "not retried without acceptance"
    );

    let accepted = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: true,
    }];
    let (retried, _) = sync_pr_review_replies_inner(task, dir, restarted, &accepted)
        .await
        .unwrap();
    assert_eq!(retried.replied, 1, "{retried:?}");
    assert_eq!(
        call_count(&log, "pr comment"),
        1,
        "the accepted retry posts once"
    );
}

/// R3: a PR-level POST that may have landed. The record saved before
/// it survives, and after a restart the reply is held. An approval
/// for changed text or another comment is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_pr_level_post_is_held_after_restart_from_the_record() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    // The first PR-level POST fails after it may have landed.
    let attempted = log.with_extension("attempted");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'pr comment'*) if [ -f {attempted:?} ]; then echo done; else touch {attempted:?}; echo 'timeout' >&2; exit 1; fi ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
    )
    .replace("REMOTE_PATH", &crate::test_helpers::shell_single_quote(&repo.remote));
    write_executable(&claude.gh, &script);
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body: body.clone(),
        accept_possible_duplicate: false,
    }];
    let stored: Stored = Default::default();

    let (first, _, _) =
        sync_pr_review_replies_persisting(task.clone(), dir.clone(), plan, &plain, |p, _| {
            save_snapshot(stored.clone(), p)
        })
        .await
        .unwrap();
    assert_eq!(first.errors.len(), 1, "{first:?}");

    // Restart from the saved record, not from the plan Sync returned.
    let saved = last_stored(&stored);
    assert!(
        saved.items[0].reply_uncertain && !saved.items[0].reply_posted,
        "{:?}",
        saved.items[0]
    );
    let (held, restarted) =
        sync_pr_review_replies_inner(task.clone(), dir.clone(), saved, &plain)
            .await
            .unwrap();
    assert_eq!((held.replied, held.held_uncertain), (0, 1), "{held:?}");

    let edited = vec![ApprovedPublicReply {
        comment_id: 1,
        body: format!("{body} (edited)"),
        accept_possible_duplicate: true,
    }];
    assert!(
        sync_pr_review_replies_inner(task.clone(), dir.clone(), restarted.clone(), &edited)
            .await
            .is_err(),
        "changed text must not reuse the earlier acceptance"
    );
    let other_target = vec![ApprovedPublicReply {
        comment_id: 2,
        body: body.clone(),
        accept_possible_duplicate: true,
    }];
    assert!(
        sync_pr_review_replies_inner(
            task.clone(),
            dir.clone(),
            restarted.clone(),
            &other_target
        )
        .await
        .is_err(),
        "another comment must not reuse the earlier acceptance"
    );
    assert_eq!(
        call_count(&log, "pr comment"),
        1,
        "refused approvals post nothing"
    );

    let accepted = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: true,
    }];
    let (retried, _) = sync_pr_review_replies_inner(task, dir, restarted, &accepted)
        .await
        .unwrap();
    assert_eq!(retried.replied, 1, "{retried:?}");
    assert_eq!(
        call_count(&log, "pr comment"),
        2,
        "the accepted retry posts once"
    );
}

/// R3: the POST succeeded but its outcome could not be saved. The
/// record from before the POST still holds the reply, so a restart
/// does not post it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_posted_pr_level_reply_whose_outcome_was_not_saved_is_held_after_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: false,
    }];
    let stored: Stored = Default::default();
    let saves = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let (result, _, _) =
        sync_pr_review_replies_persisting(task.clone(), dir.clone(), plan, &plain, |p, _| {
            save_first_only(stored.clone(), saves.clone(), p)
        })
        .await
        .unwrap();
    assert_eq!(result.replied, 1, "{result:?}");
    assert!(
        result
            .errors
            .iter()
            .any(|e| e.contains("recording it failed")),
        "{result:?}"
    );
    assert_eq!(call_count(&log, "pr comment"), 1);

    let saved = last_stored(&stored);
    let (held, _) = sync_pr_review_replies_inner(task, dir, saved, &plain)
        .await
        .unwrap();
    assert_eq!((held.replied, held.held_uncertain), (0, 1), "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "not posted again");
}

/// R3: a PR-level reply is recorded before and after a successful
/// POST. The saved outcome is the one the store keeps.
#[tokio::test(flavor = "multi_thread")]
async fn a_successful_pr_level_reply_is_recorded_before_and_after_its_post() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let dir = worktree.to_str().unwrap().to_string();
    let body = outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply");
    let plain = vec![ApprovedPublicReply {
        comment_id: 1,
        body,
        accept_possible_duplicate: false,
    }];
    let stored: Stored = Default::default();

    let (result, _, _) = sync_pr_review_replies_persisting(task, dir, plan, &plain, |p, _| {
        save_snapshot(stored.clone(), p)
    })
    .await
    .unwrap();
    assert_eq!(result.replied, 1, "{result:?}");
    assert_eq!(
        stored.lock().unwrap().len(),
        2,
        "one record before the POST, one after"
    );
    let saved = last_stored(&stored);
    assert!(
        saved.items[0].reply_posted && !saved.items[0].reply_uncertain,
        "{:?}",
        saved.items[0]
    );
    assert!(
        saved.items[0].pr_reply_text.is_some(),
        "{:?}",
        saved.items[0]
    );
    assert_eq!(call_count(&log, "pr comment"), 1);
}

/// R2: the approval of a PR-level reply is the full text Sync posts,
/// including the line that names the comment. The bare reply is refused,
/// and the approved full text is what reaches GitHub.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_level_approval_must_match_the_full_posted_text() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-1";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    // The fixture's agent writes no `<pr_reply>`; the item gets one
    // here, because only a public reply can be approved.
    let mut plan = plan;
    plan.items[0].pr_reply_text = Some("Fixed it.".to_string());
    let dir = worktree.to_str().unwrap().to_string();
    let bare = vec![ApprovedPublicReply {
        comment_id: 1,
        body: "Fixed it.".to_string(),
        accept_possible_duplicate: false,
    }];
    assert!(
        sync_pr_review_replies_inner(task.clone(), dir.clone(), plan.clone(), &bare)
            .await
            .is_err(),
        "the bare reply is not what would be posted"
    );
    assert_eq!(
        call_count(&log, "pr comment"),
        0,
        "refused approval posts nothing"
    );

    let full = vec![ApprovedPublicReply {
        comment_id: 1,
        body: outgoing_reply_text(&plan, &plan.items[0]).expect("a public reply"),
        accept_possible_duplicate: false,
    }];
    let (result, _) = sync_pr_review_replies_inner(task, dir, plan, &full)
        .await
        .unwrap();
    assert_eq!(result.replied, 1, "{result:?}");
    let posted = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        posted.contains(&format!("Re {url}")),
        "the posted text names the comment: {posted}"
    );
}

/// The triage reasoning is internal: a fix with no public reply cannot
/// be approved with its reasoning, and posts nothing. The completed
/// fix stands without a reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_without_a_public_reply_is_never_posted_as_its_reasoning() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/406#issuecomment-2";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |p| {
            p.items[0].pr_reply_text = None;
            p.items[0].reasoning = "Internal triage reasoning.".to_string();
        },
    )
    .await;
    let dir = worktree.to_str().unwrap().to_string();

    let forged = vec![ApprovedPublicReply {
        comment_id: 1,
        body: "Internal triage reasoning.".to_string(),
        accept_possible_duplicate: false,
    }];
    let err = sync_pr_review_replies_inner(task.clone(), dir.clone(), plan.clone(), &forged)
        .await
        .unwrap_err();
    assert!(err.contains("no public reply"), "{err}");
    assert_eq!(
        call_count(&log, "pr comment"),
        0,
        "a refused approval posts nothing"
    );
    assert_eq!(
        call_count(&log, "-X POST"),
        0,
        "a refused approval posts nothing"
    );
    assert!(plan.items[0].fix_done && plan.items[0].fix_commit.is_some());

    let (result, _) = sync_pr_review_replies_inner(task, dir, plan, &[])
        .await
        .unwrap();
    assert_eq!(result.replied, 0, "{result:?}");
    assert_eq!(result.awaiting_approval, 1, "{result:?}");
}

/// Sync refuses an approved fix whose comment has no id, before any
/// forge call, and names the item.
#[tokio::test(flavor = "multi_thread")]
async fn sync_refuses_an_approved_fix_without_a_comment_id() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(7), PrCommentKind::Inline, None)],
        |p| p.items[0].comment_id = None,
    )
    .await;
    let before = serde_json::to_value(&plan).unwrap();
    // Setup (the Apply that made the fix) logs its own calls; only the refusal is checked.
    std::fs::remove_file(&log).ok();
    let err = sync_pr_review_replies_inner(
        task,
        worktree.to_str().unwrap().to_string(),
        plan.clone(),
        &approve_all_owed(&plan),
    )
    .await
    .expect_err("an item without identity is refused");
    assert!(err.contains("Nothing was posted"), "{err}");
    assert!(
        !log.exists(),
        "no forge call: {:?}",
        std::fs::read_to_string(&log)
    );
    assert_eq!(serde_json::to_value(&plan).unwrap(), before);
}

/// A number two stored comments share names neither.
#[tokio::test(flavor = "multi_thread")]
async fn sync_refuses_an_approved_fix_whose_comment_number_is_repeated() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![
            sync_comment(Some(1), PrCommentKind::Review, None),
            sync_comment(Some(1), PrCommentKind::Inline, None),
        ],
        |_| {},
    )
    .await;
    let before = serde_json::to_value(&plan).unwrap();
    // Setup (the Apply that made the fix) logs its own calls; only the refusal is checked.
    std::fs::remove_file(&log).ok();
    let err = sync_pr_review_replies_inner(
        task,
        worktree.to_str().unwrap().to_string(),
        plan.clone(),
        &approve_all_owed(&plan),
    )
    .await
    .expect_err("a repeated number is refused");
    assert!(err.contains("Nothing was posted"), "{err}");
    assert!(
        !log.exists(),
        "no forge call: {:?}",
        std::fs::read_to_string(&log)
    );
    assert_eq!(serde_json::to_value(&plan).unwrap(), before);
}

/// A unique inline comment is answered inline, once; a second Sync
/// posts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn sync_replies_inline_once_to_a_unique_inline_comment() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    let (result, plan) = sync(&task, &worktree, plan).await;
    assert_eq!(result.replied, 1, "{result:?}");
    assert!(
        plan.items[0].reply_posted && plan.items[0].fix_done,
        "{:?}",
        plan.items[0]
    );
    let writes = gh_writes(&log);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(
        writes[0].contains("pulls/405/comments/1/replies"),
        "{writes:?}"
    );

    let (again, _plan) = sync(&task, &worktree, plan).await;
    assert_eq!(again.replied, 0, "{again:?}");
    assert_eq!(
        gh_writes(&log).len(),
        1,
        "a second Sync posted again: {:?}",
        gh_writes(&log)
    );
}

/// A unique conversation comment is answered at PR level, and the
/// body says which comment it answers.
#[tokio::test(flavor = "multi_thread")]
async fn sync_answers_a_unique_conversation_comment_at_pr_level_naming_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let (result, plan) = sync(&task, &worktree, plan).await;
    assert_eq!(result.replied, 1, "{result:?}");
    assert!(plan.items[0].reply_posted);
    // A multi-line body spans several log lines.
    let writes = gh_writes(&log);
    assert_eq!(
        writes
            .iter()
            .filter(|l| l.starts_with("pr comment"))
            .count(),
        1,
        "{writes:?}"
    );
    assert!(writes[0].starts_with("pr comment 405"), "{writes:?}");
    assert!(
        writes[0].contains(url),
        "the body names the original comment: {writes:?}"
    );
}

/// Approves every reply the plan would post, without accepting the
/// duplicate risk of a reply that may already be on GitHub. A test
/// accepts that risk only when it means to.
fn approve_without_duplicate_risk(plan: &PrReviewPlan) -> Vec<ApprovedPublicReply> {
    approve_all_owed(plan)
        .into_iter()
        .map(|a| ApprovedPublicReply {
            accept_possible_duplicate: false,
            ..a
        })
        .collect()
}

/// Sync through the real persistence helper, as the command does.
async fn sync_persisting(
    state: &crate::AppState,
    task: &Task,
    worktree: &Path,
    plan: PrReviewPlan,
    approved: &[ApprovedPublicReply],
) -> Result<(SyncPrRepliesResult, PrReviewPlan), String> {
    let persist = |snap: PrReviewPlan, records: Vec<PrReplyRecord>| {
        save_review_state_on_task(
            &state.task.tasks,
            &state.storage,
            task.id,
            snap,
            Some(records),
        )
    };
    sync_pr_review_replies_persisting(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        plan,
        approved,
        persist,
    )
    .await
    .map(|(result, plan, _)| (result, plan))
}

/// The Task's plan as the file holds it: what a restart would load.
async fn stored_plan_after_restart(state: &crate::AppState, task: &Task) -> PrReviewPlan {
    state
        .storage
        .load_project_tasks(task.project_id)
        .expect("the Task board loads")
        .into_iter()
        .find(|t| t.id == task.id)
        .and_then(|t| t.pr_review_plan)
        .expect("the plan was saved")
}

/// A PR-level reply's record cannot be saved: nothing is posted, and
/// the record does not stay behind as a possibly-posted reply, so
/// the next save and the next Sync treat the reply as never attempted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_level_reply_whose_record_fails_is_neither_posted_nor_held() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;

    // The first save of the operation is the record before the POST.
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let approved = approve_without_duplicate_risk(&plan);
    let (failed, updated) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .expect("sync reports per item");
    drop(fault);

    // The cleared record reached the file, not only memory.
    let on_disk = stored_plan_after_restart(&state, &task).await;
    assert!(!on_disk.items[0].reply_uncertain, "{:?}", on_disk.items[0]);
    assert_eq!(call_count(&log, "pr comment"), 0, "{:?}", gh_writes(&log));
    assert!(
        failed.errors.iter().any(|e| e.contains("could not record")),
        "{failed:?}"
    );
    assert!(
        !updated.items[0].reply_posted && !updated.items[0].reply_uncertain,
        "a reply that was never posted must not read as possibly posted: {:?}",
        updated.items[0]
    );

    // The save Sync makes at its end records what is true.
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, updated)
        .await
        .unwrap();
    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(!stored.items[0].reply_uncertain, "{:?}", stored.items[0]);

    // After a restart the reply is offered and posted once, not held.
    let approved = approve_without_duplicate_risk(&stored);
    let (synced, _) = sync_persisting(&state, &task, &worktree, stored, &approved)
        .await
        .unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(synced.held_uncertain, 0, "{synced:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// The record before a PR-level POST and its rollback both cannot be
/// saved: nothing is posted, neither memory nor the file keeps the
/// flag, and a later save and Sync treat the reply as never attempted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_level_record_whose_rollback_also_fails_holds_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;

    // The baseline is on disk before any write is made to fail.
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    // Every write fails, so the record save and its rollback both do.
    let fault = slashit_durable_fs::fault::fail_every(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let approved = approve_without_duplicate_risk(&plan);
    let (failed, updated) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .expect("sync reports per item");
    drop(fault);

    assert_eq!(call_count(&log, "pr comment"), 0, "{:?}", gh_writes(&log));
    assert!(
        failed.errors.iter().any(|e| e.contains("could not record")),
        "{failed:?}"
    );
    assert!(
        !updated.items[0].reply_posted && !updated.items[0].reply_uncertain,
        "{:?}",
        updated.items[0]
    );
    // Shared memory holds no unposted flag and no record for it.
    {
        let tasks = state.task.tasks.read().await;
        let held = tasks.get(&task.id).expect("the Task is in memory");
        assert!(
            !held.pr_review_plan.as_ref().unwrap().items[0].reply_uncertain,
            "{:?}",
            held.pr_review_plan
        );
        assert!(
            held.pr_reply_records.is_empty(),
            "{:?}",
            held.pr_reply_records
        );
    }
    // The file was not replaced, so it holds no flag either.
    let on_disk = stored_plan_after_restart(&state, &task).await;
    assert!(!on_disk.items[0].reply_uncertain, "{:?}", on_disk.items[0]);

    // A later unrelated save succeeds and carries no flag.
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, updated)
        .await
        .unwrap();
    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(!stored.items[0].reply_uncertain, "{:?}", stored.items[0]);
    let persisted = state
        .storage
        .load_project_tasks(task.project_id)
        .unwrap()
        .into_iter()
        .find(|t| t.id == task.id)
        .unwrap();
    assert!(
        persisted.pr_reply_records.is_empty(),
        "{:?}",
        persisted.pr_reply_records
    );

    // Sync offers the reply and posts it once.
    let approved = approve_without_duplicate_risk(&stored);
    let (synced, _) = sync_persisting(&state, &task, &worktree, stored, &approved)
        .await
        .unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(synced.held_uncertain, 0, "{synced:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// A PR-level reply that posted while its outcome could not be saved
/// is reported as not recorded, is not posted again, and after a
/// restart is held for a person to check rather than reposted.
#[tokio::test(flavor = "multi_thread")]
async fn a_posted_pr_level_reply_whose_outcome_is_not_saved_is_held_after_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;

    // Save 1 (the record before the POST) lands; save 2 (the outcome) fails.
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        1,
    );
    let approved = approve_without_duplicate_risk(&plan);
    let (first, updated) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    drop(fault);

    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
    assert!(
        first
            .errors
            .iter()
            .any(|e| e.contains("recording it failed")),
        "the outcome is reported as unrecorded: {first:?}"
    );

    // In this run the posted reply is known, so it is not posted again.
    let approved = approve_without_duplicate_risk(&updated);
    let (again, _) = sync_persisting(&state, &task, &worktree, updated, &approved)
        .await
        .unwrap();
    assert_eq!(again.replied, 0, "{again:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));

    // After a restart the file holds the record before the POST, so the
    // reply is held until a person decides, and nothing is posted.
    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(
        stored.items[0].reply_uncertain && !stored.items[0].reply_posted,
        "{:?}",
        stored.items[0]
    );
    let approved = approve_without_duplicate_risk(&stored);
    let (after_restart, _) = sync_persisting(&state, &task, &worktree, stored, &approved)
        .await
        .unwrap();
    assert_eq!(after_restart.replied, 0, "{after_restart:?}");
    assert_eq!(after_restart.held_uncertain, 1, "{after_restart:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// The Task's reply records as the file holds them: what a restart loads.
async fn stored_records_after_restart(
    state: &crate::AppState,
    task: &Task,
) -> Vec<PrReplyRecord> {
    state
        .storage
        .load_project_tasks(task.project_id)
        .expect("the Task board loads")
        .into_iter()
        .find(|t| t.id == task.id)
        .map(|t| t.pr_reply_records)
        .expect("the Task is stored")
}

/// A threaded reply's record is written before its POST, and the
/// confirmed outcome is saved with the record, through real storage.
#[tokio::test(flavor = "multi_thread")]
async fn a_threaded_reply_is_recorded_before_its_post_and_survives_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let approved = approve_without_duplicate_risk(&plan);

    let (synced, _) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();

    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1);
    let records = stored_records_after_restart(&state, &task).await;
    let record = records
        .iter()
        .find(|r| r.comment_id == 1)
        .expect("a record for the threaded reply");
    assert_eq!(record.kind, Some(PrCommentKind::Inline), "{record:?}");
    assert_eq!(
        record.state,
        reply_history::PrReplyState::Confirmed,
        "{record:?}"
    );
    assert_eq!(record.reply_id, Some(777), "{record:?}");
    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(
        stored.items[0].reply_posted && !stored.items[0].reply_uncertain,
        "{:?}",
        stored.items[0]
    );
}

/// A threaded reply whose record cannot be saved before the POST is
/// not posted, and neither the flag nor a record stays behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_threaded_reply_is_not_posted_when_its_record_cannot_be_saved() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let approved = approve_without_duplicate_risk(&plan);

    // The first write after this point is the pre-POST record.
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        0,
    );
    let (synced, plan) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    drop(fault);

    assert_eq!(synced.replied, 0, "{synced:?}");
    assert_eq!(
        call_count(&log, "-X POST"),
        0,
        "no POST without a saved record"
    );
    assert!(
        synced
            .errors
            .iter()
            .any(|e| e.contains("could not record this reply before posting it")),
        "{synced:?}"
    );
    assert!(
        !plan.items[0].reply_uncertain && !plan.items[0].reply_posted,
        "{:?}",
        plan.items[0]
    );
    let records = stored_records_after_restart(&state, &task).await;
    assert!(records.iter().all(|r| r.comment_id != 1), "{records:?}");
}

/// A threaded POST that landed while its outcome could not be saved is
/// held as uncertain on disk. After a restart the next Sync finds the
/// reply on its thread and adopts it: no second POST.
#[tokio::test(flavor = "multi_thread")]
async fn a_threaded_reply_posted_before_a_lost_outcome_is_adopted_after_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let approved = approve_without_duplicate_risk(&plan);

    // Save 1 (the record before the POST) lands; save 2 (the outcome) fails.
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        1,
    );
    let (first, _) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    drop(fault);
    assert_eq!(call_count(&log, "-X POST"), 1, "{first:?}");
    assert!(
        first
            .errors
            .iter()
            .any(|e| e.contains("recording it failed")),
        "{first:?}"
    );

    // After the restart the file holds the flag and the uncertain record.
    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(
        stored.items[0].reply_uncertain && !stored.items[0].reply_posted,
        "{:?}",
        stored.items[0]
    );
    let records = stored_records_after_restart(&state, &task).await;
    assert!(
        records
            .iter()
            .any(|r| r.comment_id == 1 && r.state == reply_history::PrReplyState::Uncertain),
        "{records:?}"
    );

    // The thread now holds this account's reply, with the approved text.
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 999",
        r#"[{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"}]"#,
    );
    let approved = approve_without_duplicate_risk(&stored);
    let (again, plan) = sync_persisting(&state, &task, &worktree, stored, &approved)
        .await
        .unwrap();

    assert_eq!(again.replied, 0, "{again:?}");
    assert_eq!(call_count(&log, "-X POST"), 1, "posted again after restart");
    assert!(
        plan.items[0].reply_posted && plan.items[0].reply_comment_id == Some(901),
        "{:?}",
        plan.items[0]
    );
    // The adoption confirms the attempt record, and the stored copy says so.
    assert!(!plan.items[0].reply_uncertain, "{:?}", plan.items[0]);
    let records = stored_records_after_restart(&state, &task).await;
    assert!(
        records.iter().any(|r| r.comment_id == 1
            && r.state == reply_history::PrReplyState::Confirmed
            && r.reply_id == Some(901)),
        "{records:?}"
    );
}

/// A recorded effect whose after-tree is not a tree the repository
/// holds can never be shown on the branch. The pull request head is
/// the observed branch tip, so the remote read is confirmed, and the
/// effect is provably absent: the commit, effect and test evidence are
/// cleared, and nothing is posted. The evidence is then missing, not
/// stale, because no recorded evidence applies to the fix any longer.
/// A realistic loss of the change is covered by
/// `reanalysis_then_sync_voids_evidence_when_the_branch_lost_the_fix`,
/// and an evidence-only mismatch by
/// `stale_evidence_alone_refuses_a_reply_while_delivery_holds`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unshowable_recorded_effect_is_cleared_and_posts_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    plan.items[0]
        .fix_effect
        .as_mut()
        .expect("a fix effect")
        .after_tree = "0".repeat(40);

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    assert!(plan.items[0].fix_commit.is_none(), "{:?}", plan.items[0]);
    assert!(plan.items[0].fix_effect.is_none(), "{:?}", plan.items[0]);
    assert!(
        plan.items[0].fix_test_evidence.is_none(),
        "{:?}",
        plan.items[0]
    );
    assert!(plan.items[0].fix_uncommitted, "{:?}", plan.items[0]);
    let stage = &synced.reply_stages[0];
    assert_eq!(stage.evidence, EvidenceStatus::Missing, "{stage:?}");
    assert_eq!(
        stage.stage,
        crate::domain::pr_reply_stage::ReplyStage::AppliedLocally,
        "{stage:?}"
    );
}

/// The evidence gate alone refuses a reply. The branch still holds the
/// fix and its effect (so the delivery read verifies it, and the refusal
/// names the evidence, not the branch), and only the evidence names
/// another tree. The same state with matching evidence posts once.
#[tokio::test(flavor = "multi_thread")]
async fn stale_evidence_alone_refuses_a_reply_while_delivery_holds() {
    use crate::domain::pr_reply_stage::ReplyStage;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let fix_tree = plan.items[0]
        .fix_effect
        .as_ref()
        .expect("a fix effect")
        .after_tree
        .clone();
    plan.items[0]
        .fix_test_evidence
        .as_mut()
        .expect("attested evidence")
        .tested_tree = "0".repeat(40);

    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();

    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(
        synced
            .errors
            .iter()
            .any(|e| e.contains("no passing test evidence")),
        "the evidence gate, not delivery, refuses: {synced:?}"
    );
    assert!(!plan.items[0].reply_posted, "{:?}", plan.items[0]);
    let stage = &synced.reply_stages[0];
    assert_eq!(stage.evidence, EvidenceStatus::Stale, "{stage:?}");
    assert_eq!(stage.stage, ReplyStage::AppliedLocally, "{stage:?}");

    // Positive control: the evidence names the tree the fix produced.
    let mut plan = plan;
    plan.items[0]
        .fix_test_evidence
        .as_mut()
        .expect("attested evidence")
        .tested_tree = fix_tree;
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1, "{synced:?}");
    assert_eq!(synced.reply_stages[0].stage, ReplyStage::VerifiedRemotely);
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// A push is not verification. With the remote head not holding the
/// fix, a recorded publication stops at Published and posts nothing; the
/// same state with the head holding the fix verifies and posts once.
#[tokio::test(flavor = "multi_thread")]
async fn published_without_a_fresh_remote_read_posts_nothing() {
    use crate::domain::pr_reply_stage::ReplyStage;
    use crate::domain::publication::{PrPublication, PublicationState};

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let commit = plan.items[0].fix_commit.clone().expect("a fix commit");
    let mut publication = PrPublication::pending(
        Uuid::new_v4(),
        commit,
        "task-branch".into(),
        "https://github.com/testorg/testrepo/pull/405".into(),
        None,
        chrono::Utc::now(),
    );
    publication.state = PublicationState::Published {};
    let mut published = task.clone();
    published.pr_publication = Some(publication);

    // The remote head is not the fix: the earlier publication is not a read now.
    std::fs::write(
        tmp.path().join("pr_head.json"),
        format!(r#"{{"headRefOid":"{}","state":"OPEN"}}"#, "0".repeat(40)),
    )
    .unwrap();
    let (synced, _) = sync_plan(&published, &worktree, plan.clone())
        .await
        .unwrap();
    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert_eq!(
        synced.reply_stages[0].stage,
        ReplyStage::Published,
        "{synced:?}"
    );

    // Positive control: the fresh read finds the fix, so it verifies and posts once.
    std::fs::remove_file(tmp.path().join("pr_head.json")).unwrap();
    let (synced, plan) = sync_plan(&published, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1, "{synced:?}");
    assert_eq!(synced.reply_stages[0].stage, ReplyStage::VerifiedRemotely);
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// Re-analysis as analysis lists the comment again, carrying the
/// lifecycle of the stored plan.
async fn reanalyzed_delivered_fix(
    state: &crate::AppState,
    task: &Task,
    plan: &PrReviewPlan,
) -> PrReviewPlan {
    reanalyze_saved(
        state,
        task,
        plan,
        Some(plan),
        PR_405,
        plan.comments.clone(),
        plan.items.iter().map(triaged_again).collect(),
    )
    .await
}

/// Commits on the remote branch that restores its parent's tree. The fix
/// commit stays on the branch, but its change is gone from the tip.
/// Returns the new tip.
fn revert_fix_on_remote(repo: &RepoFixture) -> String {
    let before_tree = git(
        &repo.remote,
        &["rev-parse", "refs/heads/task-branch~1^{tree}"],
    );
    let tip = git(&repo.remote, &["rev-parse", "refs/heads/task-branch"]);
    let revert = git(
        &repo.remote,
        &[
            "-c",
            "user.name=slashit-fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit-tree",
            before_tree.as_str(),
            "-p",
            tip.as_str(),
            "-m",
            "Revert the fix",
        ],
    );
    git(
        &repo.remote,
        &["update-ref", "refs/heads/task-branch", revert.as_str()],
    );
    revert
}

/// Re-analysis keeps the test evidence of a fix that the pull request's
/// branch still holds, and Sync then posts the fix's reply once.
#[tokio::test(flavor = "multi_thread")]
async fn reanalysis_keeps_evidence_for_a_fix_the_branch_still_holds() {
    use crate::domain::pr_reply_stage::ReplyStage;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let evidence = plan.items[0]
        .fix_test_evidence
        .clone()
        .expect("attested evidence");
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");

    let relisted = reanalyzed_delivered_fix(&state, &task, &plan).await;
    assert_eq!(relisted.items[0].fix_test_evidence, Some(evidence.clone()));

    let (synced, plan) = sync_plan(&task, &worktree, relisted).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 1, "{synced:?}");
    assert_eq!(synced.reply_stages[0].stage, ReplyStage::VerifiedRemotely);
    assert_eq!(plan.items[0].fix_test_evidence, Some(evidence));
}

/// Re-analysis keeps the test evidence of a delivered fix, and Sync
/// voids that evidence once the branch no longer holds the fix's
/// change. Nothing is posted.
#[tokio::test(flavor = "multi_thread")]
async fn reanalysis_then_sync_voids_evidence_when_the_branch_lost_the_fix() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");

    let relisted = reanalyzed_delivered_fix(&state, &task, &plan).await;
    assert!(
        relisted.items[0].fix_test_evidence.is_some(),
        "{:?}",
        relisted.items[0]
    );
    // The recorded effect is left as it was, and the pull request's head
    // is the new tip, so the head check passes.
    let revert = revert_fix_on_remote(&repo);
    std::fs::write(
        tmp.path().join("pr_head.json"),
        format!("{{\"headRefOid\":\"{revert}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();

    let (synced, plan) = sync_plan(&task, &worktree, relisted).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert!(
        plan.items[0].fix_test_evidence.is_none(),
        "{:?}",
        plan.items[0]
    );
    assert!(plan.items[0].fix_uncommitted, "{:?}", plan.items[0]);
}

/// The branch loses the fix's change, but GitHub still reports the old
/// fix commit as the pull request head. That head is not the tip Sync
/// read, so the fix's provenance is not cleared, and nothing is posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_head_other_than_the_branch_tip_keeps_the_fix_provenance() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let relisted = reanalyzed_delivered_fix(&state, &task, &plan).await;
    let commit = relisted.items[0].fix_commit.clone();
    let uncommitted = relisted.items[0].fix_uncommitted;
    let fix_tip = git(&repo.remote, &["rev-parse", "refs/heads/task-branch"]);
    revert_fix_on_remote(&repo);
    std::fs::write(
        tmp.path().join("pr_head.json"),
        format!("{{\"headRefOid\":\"{fix_tip}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();

    let (synced, plan) = sync_plan(&task, &worktree, relisted).await.unwrap();
    assert_eq!(call_count(&log, "-X POST"), 0, "{synced:?}");
    assert_eq!(synced.replied, 0, "{synced:?}");
    assert_eq!(plan.items[0].fix_commit, commit, "{:?}", plan.items[0]);
    assert_eq!(
        plan.items[0].fix_uncommitted, uncommitted,
        "{:?}",
        plan.items[0]
    );
    assert!(plan.items[0].fix_effect.is_some(), "{:?}", plan.items[0]);
    assert!(
        plan.items[0].fix_test_evidence.is_some(),
        "{:?}",
        plan.items[0]
    );
}

/// Sync cancelled between adopting a threaded reply and its persist
/// (async-safety rule 9) leaves the attempt record Uncertain on disk,
/// not Confirmed. A retry adopts the reply that GitHub holds, with no
/// second POST.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_threaded_adoption_stays_uncertain_and_retries_once() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = delivered_unanswered_fix(&state, &repo, &worktree, tmp.path()).await;
    let log = tmp.path().join("gh.log");
    sync_gh(&claude, &log, &worktree, "echo 777", "[]");
    let approved = approve_without_duplicate_risk(&plan);

    // The POST lands; its outcome is not saved, so the record stays Uncertain.
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        1,
    );
    let (first, _) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    drop(fault);
    assert_eq!(call_count(&log, "-X POST"), 1, "{first:?}");

    // GitHub now shows the reply on the thread, so the next Sync adopts it.
    sync_gh(
        &claude,
        &log,
        &worktree,
        "echo 999",
        r#"[{"id":901,"in_reply_to_id":1,"user":{"login":"slashit-fixture"},"body":"Fixed it.","created_at":"2026-01-01T00:00:00Z"}]"#,
    );
    let stored = stored_plan_after_restart(&state, &task).await;
    let approved = approve_without_duplicate_risk(&stored);

    // The adoption's persist signals, then never completes; the Sync future is dropped.
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel::<()>();
    let reached = std::sync::Mutex::new(Some(reached_tx));
    // Shared references and a copied id, so the closure is `Fn` and can be called repeatedly.
    let tasks = &state.task.tasks;
    let storage = &state.storage;
    let task_id = task.id;
    let persist = |snap: PrReviewPlan, records: Vec<PrReplyRecord>| {
        let signal = if snap.items[0].reply_posted {
            reached.lock().unwrap().take()
        } else {
            None
        };
        async move {
            if let Some(signal) = signal {
                let _ = signal.send(());
                std::future::pending::<()>().await;
            }
            save_review_state_on_task(tasks, storage, task_id, snap, Some(records)).await
        }
    };
    let sync = sync_pr_review_replies_persisting(
        task.clone(),
        worktree.to_str().unwrap().to_string(),
        stored,
        &approved,
        persist,
    );
    tokio::select! {
        _ = sync => panic!("Sync finished without reaching the adoption's persist"),
        _ = reached_rx => {}
    }

    // Nothing confirmed reached the file: the reply is still held, not Confirmed.
    let after_cancel = stored_plan_after_restart(&state, &task).await;
    assert!(
        after_cancel.items[0].reply_uncertain && !after_cancel.items[0].reply_posted,
        "{:?}",
        after_cancel.items[0]
    );
    let records = stored_records_after_restart(&state, &task).await;
    assert!(
        records
            .iter()
            .all(|r| r.state != reply_history::PrReplyState::Confirmed),
        "{records:?}"
    );
    assert_eq!(call_count(&log, "-X POST"), 1, "{:?}", gh_writes(&log));

    // The retry adopts the reply found on the thread: no second POST, and the record is Confirmed.
    let (again, plan) = sync_persisting(&state, &task, &worktree, after_cancel, &approved)
        .await
        .unwrap();
    assert_eq!(again.replied, 0, "{again:?}");
    assert_eq!(call_count(&log, "-X POST"), 1, "{:?}", gh_writes(&log));
    assert!(
        plan.items[0].reply_posted && plan.items[0].reply_comment_id == Some(901),
        "{:?}",
        plan.items[0]
    );
    let records = stored_records_after_restart(&state, &task).await;
    assert!(
        records.iter().any(|r| r.comment_id == 1
            && r.state == reply_history::PrReplyState::Confirmed
            && r.reply_id == Some(901)),
        "{records:?}"
    );
}

/// A plan made for PR 405 is never published to a Task that a later
/// link moved to PR 406: nothing is posted, and the stored plan is
/// left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn sync_refuses_a_plan_for_another_pull_request_and_posts_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (mut task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    task.pr_url = Some("https://github.com/testorg/testrepo/pull/406".to_string());
    // The branch now belongs to PR 406, so the delivery check cannot
    // be what refuses the publication: only the identity check can.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/406\",\"isCrossRepository\":false}}]' ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n"
    );
    write_executable(&claude.gh, &script);
    let before = serde_json::to_string(&plan).unwrap();

    let approved = approve_without_duplicate_risk(&plan);
    let err = sync_persisting(&state, &task, &worktree, plan.clone(), &approved)
        .await
        .expect_err("a plan for another pull request is refused");

    assert!(err.contains("#405") && err.contains("#406"), "{err}");
    assert!(gh_writes(&log).is_empty(), "{:?}", gh_writes(&log));
    assert_eq!(serde_json::to_string(&plan).unwrap(), before);
}

/// The same pull request written with another spelling is the same
/// pull request: Sync proceeds and answers the comment once.
#[tokio::test(flavor = "multi_thread")]
async fn sync_accepts_the_same_pull_request_spelled_differently() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (mut task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |_| {},
    )
    .await;
    task.pr_url = Some("https://github.com/TestOrg/TestRepo/pull/405/".to_string());

    let approved = approve_without_duplicate_risk(&plan);
    let (synced, _) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();

    assert_eq!(synced.replied, 1, "{synced:?}");
    assert_eq!(call_count(&log, "-X POST"), 1, "{:?}", gh_writes(&log));
}

/// Apply's preflight refuses a stored plan made for another pull
/// request before the checkout or GitHub is consulted.
#[tokio::test(flavor = "multi_thread")]
async fn apply_preflight_refuses_a_plan_made_for_another_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let (state, _tmp) = build_test_state().await;
    let (_task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let err = check_apply_preflight(
        Some(&plan),
        &plan,
        "https://github.com/testorg/testrepo/pull/406",
        worktree.to_str().unwrap(),
        Some("task-branch"),
    )
    .await
    .expect_err("a plan for another pull request is refused");

    assert!(err.contains("#405") && err.contains("#406"), "{err}");
}

/// Discuss refuses a plan made for another pull request before its
/// agent runs, so nothing is re-discussed or saved under this Task.
#[tokio::test(flavor = "multi_thread")]
async fn discuss_refuses_a_plan_made_for_another_pull_request_before_any_agent_runs() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let (state, _tmp) = build_test_state().await;
    let (mut task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    task.pr_url = Some("https://github.com/testorg/testrepo/pull/406".to_string());
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(false);

    let err = discuss_pr_review_questions_inner(
        task,
        worktree.to_str().unwrap().to_string(),
        plan,
        cancel_rx,
        state.resource_recovery.clone(),
    )
    .await
    .expect_err("a plan for another pull request is refused");

    assert!(err.contains("#405") && err.contains("#406"), "{err}");
}

/// An uncertain PR-level reply whose comment was edited: re-analysis
/// carries the record, a new Apply of the edited comment does not
/// clear it, and Sync holds the reply until a person accepts the
/// duplicate risk, then posts it once.
#[tokio::test(flavor = "multi_thread")]
async fn an_uncertain_reply_survives_an_edit_and_a_new_apply_until_accepted() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;

    // An earlier POST may have reached GitHub: the record says so.
    let mut stored = plan.clone();
    stored.items[0].reply_posted = false;
    stored.items[0].reply_uncertain = true;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, stored.clone())
        .await
        .unwrap();

    // The comment is edited, and re-analysis carries the record over.
    let mut edited = stored.comments.clone();
    edited[0].body = "please fix it differently".to_string();
    edited[0].updated_at = Some(chrono::Utc::now() + chrono::Duration::seconds(60));
    let mut fresh = stored.items[0].clone();
    fresh.fix_done = false;
    fresh.fix_uncommitted = false;
    fresh.fix_commit = None;
    fresh.fix_effect = None;
    fresh.reply_posted = false;
    fresh.reply_uncertain = false;
    fresh.pr_reply_text = None;
    fresh.reply_comment_id = None;
    let mut items = vec![fresh];
    let fixed_content = carry_forward_reanalysis_lifecycle(&mut items, &stored, &edited);
    let reanalyzed = PrReviewPlan {
        comments: edited,
        items,
        fixed_content,
        ..stored.clone()
    };
    assert!(
        reanalyzed.items[0].reply_uncertain,
        "{:?}",
        reanalyzed.items[0]
    );
    assert!(
        !reanalyzed.items[0].fix_done,
        "the edited wording needs its own fix"
    );

    // A new Apply of the edited comment makes its own fix; the record stays.
    let (applied, applied_plan) =
        apply(&task, reanalyzed, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(applied.pushed, "{applied:?}");
    assert!(
        applied_plan.items[0].fix_done,
        "{:?}",
        applied_plan.items[0]
    );
    assert!(
        applied_plan.items[0].reply_uncertain,
        "a new fix must not clear the uncertain reply: {:?}",
        applied_plan.items[0]
    );

    // Sync holds the reply until the person accepts the duplicate risk.
    let mut applied_plan = applied_plan;
    attest_delivered_fixes(&mut applied_plan);
    let approved = approve_without_duplicate_risk(&applied_plan);
    let (held, held_plan) =
        sync_persisting(&state, &task, &worktree, applied_plan.clone(), &approved)
            .await
            .unwrap();
    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 0, "{:?}", gh_writes(&log));

    let accepted: Vec<ApprovedPublicReply> = approve_all_owed(&held_plan);
    let (posted, _) = sync_persisting(&state, &task, &worktree, held_plan, &accepted)
        .await
        .unwrap();
    assert_eq!(posted.replied, 1, "{posted:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

const PR_405: &str = "https://github.com/testorg/testrepo/pull/405";
const PR_406: &str = "https://github.com/testorg/testrepo/pull/406";

/// A fake `gh` whose PR-level comment call runs `pr_comment` (a shell
/// fragment) and whose list shows pull request `pr`. `remote` is the
/// fixture's own bare remote, which its `pr view` answers from.
fn replacement_gh(
    claude: &EditingClaude,
    remote: &Path,
    log: &Path,
    pr: u32,
    pr_comment: &str,
) {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/{pr}\",\"isCrossRepository\":false}}]' ;;\n  *'pr comment'*) {pr_comment} ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\",\"state\":\"OPEN\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n"
    )
    .replace("REMOTE_PATH", &crate::test_helpers::shell_single_quote(remote));
    write_executable(&claude.gh, &script);
}

/// The item as a re-analysis lists it again: the triage fields stay, the
/// delivery and reply state an analysis never carries for a comment that
/// was absent is reset, and the approval is kept.
fn triaged_again(item: &PrReviewItem) -> PrReviewItem {
    PrReviewItem {
        fix_done: false,
        fix_uncommitted: false,
        fix_commit: None,
        fix_commit_recovered: false,
        fix_unproven_on_pr: false,
        fix_commit_off_branch: false,
        fix_effect: None,
        proposed_change_override: None,
        reply_posted: false,
        reply_uncertain: false,
        reply_comment_id: None,
        fix_test_evidence: None,
        last_agent_summary: None,
        last_error: None,
        ..item.clone()
    }
}

/// Re-analysis as `analyze_pr_comments` saves it: the analyzed checkout
/// and head come from `base`, and the lifecycle is carried only from
/// `carry_from`, which is `None` when the stored plan is for another pull
/// request.
async fn reanalyze_saved(
    state: &crate::AppState,
    task: &Task,
    base: &PrReviewPlan,
    carry_from: Option<&PrReviewPlan>,
    pr_url: &str,
    comments: Vec<PrReviewComment>,
    mut items: Vec<PrReviewItem>,
) -> PrReviewPlan {
    let fixed_content = match carry_from {
        Some(prior) => carry_forward_reanalysis_lifecycle(&mut items, prior, &comments),
        None => Vec::new(),
    };
    let mut plan = PrReviewPlan {
        generated_at: chrono::Utc::now(),
        pr_url: pr_url.to_string(),
        comments,
        items,
        raw_plan: String::new(),
        last_apply: carry_from.and_then(|p| p.last_apply.clone()),
        fixed_content,
        ..base.clone()
    };
    let stored_records = state
        .task
        .tasks
        .read()
        .await
        .get(&task.id)
        .map(|t| t.pr_reply_records.clone())
        .unwrap_or_default();
    let records = pr_reply_records_for(stored_records, Some(base));
    apply_pr_reply_records(&mut plan, &records);
    save_review_state_on_task(
        &state.task.tasks,
        &state.storage,
        task.id,
        plan.clone(),
        Some(records),
    )
    .await
    .unwrap();
    plan
}

/// Sync's first attempt at a PR-level reply fails with an unknown
/// outcome, and the uncertain plan is saved. Returns that plan.
async fn uncertain_pr_level_reply(
    state: &crate::AppState,
    claude: &EditingClaude,
    remote: &Path,
    task: &Task,
    worktree: &Path,
    log: &Path,
    plan: PrReviewPlan,
) -> PrReviewPlan {
    replacement_gh(claude, remote, log, 405, "echo boom >&2; exit 1");
    let approved = approve_without_duplicate_risk(&plan);
    let (failed, failed_plan) = sync_persisting(state, task, worktree, plan, &approved)
        .await
        .unwrap();
    assert!(
        failed_plan.items[0].reply_uncertain && !failed.errors.is_empty(),
        "{failed:?}"
    );
    save_review_plan_on_task(
        &state.task.tasks,
        &state.storage,
        task.id,
        failed_plan.clone(),
    )
    .await
    .unwrap();
    failed_plan
}

/// The re-listed comment is fixed again by Apply, then Sync is asked to
/// post with no duplicate-risk acceptance. Returns Sync's result.
async fn sync_after_relisted_apply(
    state: &crate::AppState,
    repo: &RepoFixture,
    task: &Task,
    worktree: &Path,
    relisted: PrReviewPlan,
) -> SyncPrRepliesResult {
    let (applied, applied_plan) =
        apply(task, relisted, worktree, repo.checkout.join("no-such-jj")).await;
    assert!(applied.pushed, "{applied:?}");
    // The re-listed comment was fixed again: that fix needs its own attestation.
    let mut applied_plan = applied_plan;
    attest_delivered_fixes(&mut applied_plan);
    let approved = approve_without_duplicate_risk(&applied_plan);
    let (result, _) = sync_persisting(state, task, worktree, applied_plan, &approved)
        .await
        .unwrap();
    result
}

/// Analysis no longer lists the comment, then lists it again, and the
/// reply must stay held: one earlier POST, no second one without a person.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_a_replaced_plan_keeps_an_uncertain_reply_held() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let uncertain =
        uncertain_pr_level_reply(&state, &claude, &repo.remote, &task, &worktree, &log, plan)
            .await;

    let gone = reanalyze_saved(&state, &task, &uncertain, None, PR_405, vec![], vec![]).await;
    let relisted = reanalyze_saved(
        &state,
        &task,
        &uncertain,
        Some(&gone),
        PR_405,
        uncertain.comments.clone(),
        vec![triaged_again(&uncertain.items[0])],
    )
    .await;
    let held = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// A relink to PR 406 replaces the plan, and a relink back to PR 405 lists
/// the comment again: the PR 405 hold must still apply.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_a_relink_round_trip_keeps_the_hold() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let uncertain =
        uncertain_pr_level_reply(&state, &claude, &repo.remote, &task, &worktree, &log, plan)
            .await;

    let mut linked_406 = task.clone();
    linked_406.pr_url = Some(PR_406.to_string());
    let other = reanalyze_saved(
        &state,
        &linked_406,
        &uncertain,
        None,
        PR_406,
        vec![],
        vec![],
    )
    .await;
    let relisted = reanalyze_saved(
        &state,
        &task,
        &other,
        None,
        PR_405,
        uncertain.comments.clone(),
        vec![triaged_again(&uncertain.items[0])],
    )
    .await;
    let held = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// A reply that was confirmed on GitHub is not offered again after its
/// plan is replaced and the comment is listed once more.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_a_replaced_plan_does_not_repost_a_confirmed_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    replacement_gh(&claude, &repo.remote, &log, 405, "echo 4242");
    let approved = approve_without_duplicate_risk(&plan);
    let (posted, posted_plan) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    assert_eq!(posted.replied, 1, "{posted:?}");
    save_review_plan_on_task(
        &state.task.tasks,
        &state.storage,
        task.id,
        posted_plan.clone(),
    )
    .await
    .unwrap();

    let gone = reanalyze_saved(&state, &task, &posted_plan, None, PR_405, vec![], vec![]).await;
    let relisted = reanalyze_saved(
        &state,
        &task,
        &posted_plan,
        Some(&gone),
        PR_405,
        posted_plan.comments.clone(),
        vec![triaged_again(&posted_plan.items[0])],
    )
    .await;
    let again = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(again.replied, 0, "{again:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// A changed reply text is not approval to post over an uncertain attempt:
/// the hold stays until a person accepts the duplicate risk.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_changed_reply_text_does_not_clear_the_hold() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let uncertain =
        uncertain_pr_level_reply(&state, &claude, &repo.remote, &task, &worktree, &log, plan)
            .await;

    let gone = reanalyze_saved(&state, &task, &uncertain, None, PR_405, vec![], vec![]).await;
    let mut reworded = triaged_again(&uncertain.items[0]);
    reworded.pr_reply_text = Some("A different reply to the same comment.".to_string());
    let relisted = reanalyze_saved(
        &state,
        &task,
        &uncertain,
        Some(&gone),
        PR_405,
        uncertain.comments.clone(),
        vec![reworded],
    )
    .await;
    let held = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// The POST succeeds but its outcome cannot be saved. After a restart and a
/// re-analysis that drops and re-lists the comment, the reply stays held.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_an_unsaved_outcome_survives_a_replaced_plan() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    replacement_gh(&claude, &repo.remote, &log, 405, "echo 4242");
    let fault = slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
        1,
    );
    let approved = approve_without_duplicate_risk(&plan);
    let (first, _unsaved) = sync_persisting(&state, &task, &worktree, plan, &approved)
        .await
        .unwrap();
    drop(fault);
    assert!(
        first
            .errors
            .iter()
            .any(|e| e.contains("recording it failed")),
        "{first:?}"
    );

    let stored = stored_plan_after_restart(&state, &task).await;
    assert!(stored.items[0].reply_uncertain, "{:?}", stored.items[0]);
    let gone = reanalyze_saved(&state, &task, &stored, None, PR_405, vec![], vec![]).await;
    let relisted = reanalyze_saved(
        &state,
        &task,
        &stored,
        Some(&gone),
        PR_405,
        stored.comments.clone(),
        vec![triaged_again(&stored.items[0])],
    )
    .await;
    let held = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 1, "{:?}", gh_writes(&log));
}

/// A plan saved before publication history existed, with its uncertain
/// flag only on the plan, keeps the hold through a replaced plan.
#[tokio::test(flavor = "multi_thread")]
async fn publication_history_a_legacy_uncertain_flag_survives_a_replaced_plan() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let url = "https://github.com/testorg/testrepo/pull/405#issuecomment-77";
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(
            Some(1),
            PrCommentKind::Conversation,
            Some(url),
        )],
        |_| {},
    )
    .await;
    let mut legacy = plan.clone();
    legacy.items[0].reply_uncertain = true;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, legacy.clone())
        .await
        .unwrap();

    let gone = reanalyze_saved(&state, &task, &legacy, None, PR_405, vec![], vec![]).await;
    let relisted = reanalyze_saved(
        &state,
        &task,
        &legacy,
        Some(&gone),
        PR_405,
        legacy.comments.clone(),
        vec![triaged_again(&legacy.items[0])],
    )
    .await;
    replacement_gh(&claude, &repo.remote, &log, 405, "echo 4242");
    let held = sync_after_relisted_apply(&state, &repo, &task, &worktree, relisted).await;

    assert_eq!(held.replied, 0, "{held:?}");
    assert_eq!(held.held_uncertain, 1, "{held:?}");
    assert_eq!(call_count(&log, "pr comment"), 0, "{:?}", gh_writes(&log));
}

/// A fix whose delivery is not confirmed gets no reply.
#[tokio::test(flavor = "multi_thread")]
async fn sync_does_not_claim_a_fix_that_delivery_does_not_confirm() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan, worktree, log) = delivered_fix_with_logging_gh(
        &claude,
        &state,
        &repo,
        vec![sync_comment(Some(1), PrCommentKind::Inline, None)],
        |p| {
            p.items[0].fix_commit = None;
            p.items[0].fix_effect = None;
        },
    )
    .await;
    let (result, plan) = sync(&task, &worktree, plan).await;
    assert_eq!((result.replied, result.fix_pending), (0, 1), "{result:?}");
    assert!(!plan.items[0].reply_posted);
    assert!(gh_writes(&log).is_empty(), "{:?}", gh_writes(&log));
}

/// [`apply`] with pushing switched off.
async fn apply_without_push(
    task: &Task,
    mut plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
) -> (PrReviewApplyResult, PrReviewPlan) {
    plan.backfill_lifecycle_from_last_apply();
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: false,
        remake_unproven: true,
    };
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (_ledger_root, ledger) = detached_ledger(task);
    test_programs::scope(
        [("jj", jj)],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            ledger,
        ),
    )
    .await
    .expect("the apply flow reports per step, not as a command error")
}

/// One apply over the state's own board, so a record an earlier
/// invocation wrote is the one this one reads, as in production.
async fn apply_on_board(
    state: &crate::AppState,
    task: &Task,
    mut plan: PrReviewPlan,
    worktree: &Path,
    jj: PathBuf,
    auto_push: bool,
) -> (PrReviewApplyResult, PrReviewPlan) {
    plan.backfill_lifecycle_from_last_apply();
    let options = AddressPrReviewOptions {
        auto_push,
        dry_run: false,
        remake_unproven: true,
    };
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    test_programs::scope(
        [("jj", jj)],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(state),
        ),
    )
    .await
    .expect("the apply flow reports per step, not as a command error")
}

/// The plan as the board file stores it and reads it back after a
/// restart.
fn restarted(plan: &PrReviewPlan) -> PrReviewPlan {
    serde_json::from_str(&serde_json::to_string(plan).unwrap()).unwrap()
}

/// A commit on `origin`'s task branch that is not the fix and does
/// not contain it: the base the fix was built on, plus a change.
fn push_an_unrelated_commit(worktree: &Path) -> String {
    let base = git(worktree, &["rev-parse", "task-branch~1"]);
    let tree = git(worktree, &["rev-parse", &format!("{base}^{{tree}}")]);
    let unrelated = git(
        worktree,
        &["commit-tree", &tree, "-p", &base, "-m", "unrelated"],
    );
    git(
        worktree,
        &[
            "push",
            "-q",
            "--force",
            "origin",
            &format!("{unrelated}:refs/heads/task-branch"),
        ],
    );
    unrelated
}

/// A request that leaves `auto_push` out is a request not to push.
#[test]
fn apply_options_without_auto_push_deserialize_as_off() {
    let options: AddressPrReviewOptions =
        serde_json::from_str(r#"{"auto_reply":true}"#).unwrap();
    assert!(!options.auto_push);
    assert!(!options.dry_run);
    let explicit: AddressPrReviewOptions =
        serde_json::from_str(r#"{"auto_push":true,"auto_reply":false}"#).unwrap();
    assert!(explicit.auto_push);
}

/// Recovery wording names a push only when Auto-push is on. With it
/// off, the wording says that applying again does not push and
/// names the publication that does.
#[test]
fn recovery_wording_names_a_push_only_with_auto_push_on() {
    let on = apply_again_instruction(true);
    assert!(on.contains("commit and push them"), "{on}");
    let off = apply_again_instruction(false);
    assert!(!off.contains("and push"), "{off}");
    assert!(
        off.contains("not pushed unless Auto-push branch is on"),
        "{off}"
    );
    assert!(
        off.contains("publish the commit to the pull request"),
        "{off}"
    );
}

/// With `auto_push` off the fixes are committed in the task
/// checkout and nothing reaches `origin`: the remote branch is
/// where it was, the commit exists only locally and stays owed a
/// push, and no reply claims a delivery that did not happen.
#[tokio::test(flavor = "multi_thread")]
async fn with_auto_push_off_the_fix_is_committed_locally_and_not_published() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    // The branch is already on origin, as it is for a task with a
    // pull request, at the commit before the fix.
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let remote_before = repo.remote_has_branch("task-branch");
    assert!(
        remote_before.is_some(),
        "origin holds the branch before the apply"
    );

    let (result, plan) =
        apply_without_push(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert_ne!(
        Some(tip.clone()),
        remote_before,
        "the fix is a new local commit"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        remote_before,
        "origin was not touched"
    );
    assert!(!remote_branch_has_file(&repo, "review-fix-1.txt"));
    assert!(!result.pushed && result.push_branch.is_none(), "{result:?}");
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert!(!plan.items[0].reply_posted);
    assert_eq!(
        git(&worktree, &["status", "--porcelain"]),
        "",
        "the fix is committed, not left as edits"
    );
}

/// Committed and pushed: the item records the commit that carries
/// its fix, `origin` holds that exact commit, and the reply is
/// posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_pushed_fix_records_its_commit_and_its_reply_waits_for_sync() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, mut plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(result.pushed && result.replies_posted == 0, "{result:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert_eq!(repo.remote_has_branch("task-branch"), Some(tip.clone()));
    // GitHub's head is the branch tip just pushed.
    std::fs::write(
        _claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{tip}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();
    assert!(!plan.items[0].reply_posted && !plan.items[0].fix_uncommitted);

    // Sync offers the delivered fix's reply, and posts it once the
    // person has approved it (Sync takes every owed reply here).
    attest_delivered_fixes(&mut plan);
    let (synced, plan) = sync_plan(&task, &worktree, plan).await.unwrap();
    assert_eq!(synced.replied, 1, "{synced:?}");
    assert!(plan.items[0].reply_posted, "{:?}", plan.items[0]);
}

/// One commit carries several fixes: every item records that same
/// commit, and each is proven by it.
#[tokio::test(flavor = "multi_thread")]
async fn one_commit_carrying_several_fixes_proves_each_of_them() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(
        &task,
        with_item(plan, 2),
        &worktree,
        tmp.path().join("no-such-jj"),
    )
    .await;

    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert_eq!(
        git(
            &worktree,
            &["rev-list", "--count", "task-branch~1..task-branch"]
        ),
        "1"
    );
    for item in &plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
        assert!(!item.reply_posted && !item.fix_uncommitted, "{item:?}");
    }
}

/// A fix agent that reports success without changing a file is
/// still a success, but it has no effect for a commit to carry:
/// a commit made for another item is not credited to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_without_an_effect_is_not_credited_with_another_items_commit() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    // The second run succeeds without editing anything.
    let _claude = EditingClaude::install(&repo.remote,
        "if [ \"$n\" -eq 2 ]; then printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"nothing to do\"}'; exit 0; fi",
    );
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(
        &task,
        with_item(plan, 2),
        &worktree,
        tmp.path().join("no-such-jj"),
    )
    .await;

    assert_eq!(
        result.fixed_ids,
        vec![1, 2],
        "the agent's own outcome stands: {result:?}"
    );
    assert!(result.failed_ids.is_empty(), "{result:?}");
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(plan.items[0].fix_commit.is_some() && !plan.items[0].reply_posted);
    assert!(
        plan.items[1].fix_done && plan.items[1].fix_commit.is_none(),
        "{:?}",
        plan.items[1]
    );
    assert!(!plan.items[1].reply_posted && plan.items[1].fix_uncommitted);
}

/// Two fix agents each add a different line to the same file
/// `notes.txt`; `edit_b` is run after B's agent to simulate later
/// changes before the commit.
async fn two_fixes_then(
    a_edit: &str,
    b_edit: &str,
    between: impl FnOnce(&Path),
) -> (PrReviewApplyResult, PrReviewPlan, String) {
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    std::fs::write(
        worktree.join("notes.txt"),
        "one\nkeep\nthree\nfour\nfive\nsix\nseven\neight\n",
    )
    .unwrap();
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "notes"]);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(
        &repo.remote,
        &format!("if [ \"$n\" -eq 1 ]; then {a_edit}; else {b_edit}; fi"),
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    // The first apply makes both fixes and cannot commit them. It writes the
    // Task's record to the same board the second apply reads, as production does.
    let (first, plan) = apply_observed_on(
        &crate::review_fix_residue::Ledger::of(&state),
        &task,
        with_item(plan, 2),
        &worktree,
        no_jj.clone(),
        no_progress(),
    )
    .await
    .expect("the apply flow reports per step, not as a command error");
    assert!(first.replies_posted == 0 && !first.pushed, "{first:?}");
    between(&worktree);
    std::fs::remove_file(&hook).unwrap();
    let events: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let sink: ProgressSink = {
        let events = events.clone();
        Arc::new(move |e: PrReviewProgress| events.lock().unwrap().push(e.kind))
    };
    let mut plan = plan;
    plan.backfill_lifecycle_from_last_apply();
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: true,
    };
    let (second, plan) = test_programs::scope(
        [("jj", no_jj)],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            sink,
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    )
    .await
    .expect("the apply flow reports per step, not as a command error");
    // Whatever an item's change turned out to be, no failure is
    // reported for it and nothing about the commit or push is
    // withheld.
    let kinds = events.lock().unwrap().clone();
    assert_eq!(second.push_error, None, "{second:?}");
    for bad in [
        "commit_failed",
        "commit_withheld",
        "nothing_to_commit",
        "push_failed",
    ] {
        assert!(!kinds.iter().any(|k| k == bad), "{bad} in {kinds:?}");
    }
    assert!(
        second.failed_ids.is_empty() && second.fix_errors.is_empty(),
        "{second:?}"
    );
    (second, plan, git(&worktree, &["rev-parse", "task-branch"]))
}

/// A) both effects survive into one commit: both point to it.
#[tokio::test(flavor = "multi_thread")]
async fn two_items_whose_effects_both_survive_both_point_to_the_commit() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "printf 'a-line\\n' > a.txt",
        "printf 'b-line\\n' > b.txt",
        |_| {},
    )
    .await;
    assert_eq!(result.replies_posted, 0, "{result:?}");
    for item in &plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
    }
}

/// B) A survives, B's edits are discarded before the commit: only
/// A gets the commit, and B gets no reply.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_whose_edits_were_discarded_is_not_credited_with_the_commit() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "printf 'a-line\\n' > a.txt",
        "printf 'b-line\\n' > b.txt",
        |w| std::fs::remove_file(w.join("b.txt")).unwrap(),
    )
    .await;
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert!(!plan.items[0].reply_posted);
    assert_eq!(plan.items[1].fix_commit, None, "{:?}", plan.items[1]);
    assert!(!plan.items[1].reply_posted && plan.items[1].fix_uncommitted);
}

/// C) two items change different lines of the same file and both
/// changes survive: both are proven, though the path is shared.
#[tokio::test(flavor = "multi_thread")]
async fn two_items_editing_one_file_in_different_places_are_both_proven() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "sed -i 's/^one$/ONE/' notes.txt",
        "sed -i 's/^eight$/EIGHT/' notes.txt",
        |_| {},
    )
    .await;
    assert_eq!(result.replies_posted, 0, "{result:?}");
    for item in &plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
    }
}

/// C'') a later item adds lines above an earlier item's change in the same
/// file. The earlier change only moved, so the one commit carries both.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_moved_by_a_later_item_in_the_same_file_keeps_its_commit() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "sed -i 's/^eight$/EIGHT/' notes.txt",
        "sed -i '1i new first\\nnew second' notes.txt",
        |_| {},
    )
    .await;
    assert!(result.pushed, "{result:?}");
    for item in &plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
        assert!(!item.fix_uncommitted, "seen on the pull request's branch: {item:?}");
    }
}

/// Two items each append to the same file. Git can take the first one's lines out
/// only at the end of the file, where they no longer are, but both are in the commit.
#[tokio::test(flavor = "multi_thread")]
async fn two_items_appending_to_one_file_both_keep_their_commit() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "printf 'fn a() {\\n}\\n' >> notes.txt",
        "printf 'fn b() {\\n}\\n' >> notes.txt",
        |_| {},
    )
    .await;
    assert!(result.pushed, "{result:?}");
    for item in &plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
        assert!(!item.fix_uncommitted, "seen on the pull request's branch: {item:?}");
    }
}

/// A later item edits the line beside an earlier item's change. The earlier one is
/// not claimed or auto-pushed, but it keeps its commit and its recorded change.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_whose_neighbouring_line_was_edited_keeps_its_commit_unclaimed() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "sed -i 's/^four$/FOUR/' notes.txt",
        "sed -i 's/^five$/FIVE/' notes.txt",
        |_| {},
    )
    .await;
    assert!(!result.pushed && result.push_error.is_none(), "Auto-push leaves it to a person: {result:?}");
    let first = &plan.items[0];
    assert_eq!(first.fix_commit.as_deref(), Some(tip.as_str()), "{first:?}");
    assert!(first.fix_effect.is_some() && first.fix_uncommitted, "{first:?}");
    let second = &plan.items[1];
    assert_eq!(second.fix_commit.as_deref(), Some(tip.as_str()), "{second:?}");
}

/// Two fixes are in one commit. The change of the first is ambiguous there, so
/// Auto-push leaves it to a person to publish, and the second is overwritten on the
/// pull request later. Both are recorded as on the pull request without being confirmed, with their evidence. An
/// Apply finds nothing to do for them, with Auto-push off or on, until a person
/// asks for them to be made again.
#[tokio::test(flavor = "multi_thread")]
async fn a_published_fix_that_is_ambiguous_or_gone_is_not_pending_work() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let notes = worktree.join("notes.txt");
    std::fs::write(&notes, "one\nkeep\nthree\nfour\nfive\nsix\nseven\neight\n").unwrap();
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "notes"]);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let claude = EditingClaude::install(
        &repo.remote,
        "case \"$n\" in 1) sed -i 's/^four$/FOUR/' notes.txt;; 2) sed -i 's/^five$/FIVE/' notes.txt;; *) echo again > \"again-$n.txt\";; esac",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let before = repo.remote_has_branch("task-branch");
    let (held, mut plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), true).await;
    let commit = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(!held.pushed && held.push_error.is_none(), "{held:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), before, "Auto-push does not publish an ambiguous fix");
    // A person publishes it.
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    settle_delivery(worktree.to_str().unwrap(), &task, &mut plan, None, None).await;
    assert_eq!(repo.remote_has_branch("task-branch").as_deref(), Some(commit.as_str()));
    assert!(plan.items[0].fix_unproven_on_pr && plan.items[0].fix_uncommitted, "{plan:?}");
    assert!(!plan.items[1].fix_unproven_on_pr && !plan.items[1].fix_uncommitted, "{plan:?}");

    let overwritten = std::fs::read_to_string(&notes).unwrap().replace("FIVE", "other");
    std::fs::write(&notes, overwritten).unwrap();
    git(&worktree, &["commit", "-q", "-am", "overwrite the second fix"]);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let set_head = |head: &str| {
        std::fs::write(
            claude.gh.with_file_name("pr_head.json"),
            format!("{{\"headRefOid\":\"{head}\",\"state\":\"OPEN\"}}"),
        )
        .unwrap();
    };
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone()).await.unwrap();
    // A pull request at another head says nothing about either fix.
    set_head(&"f".repeat(40));
    let lagging = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(lagging.refusal.is_some(), "{lagging:?}");
    assert_eq!(lagging.plan.items, plan.items);

    set_head(&tip);
    let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(read.refusal.is_none() && read.verified.is_empty(), "{read:?}");
    for item in &read.plan.items {
        assert!(item.fix_unproven_on_pr && item.fix_uncommitted, "{item:?}");
        assert!(item.fix_commit.as_deref() == Some(commit.as_str()) && item.fix_effect.is_some(), "{item:?}");
    }
    let again = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(again.plan, read.plan, "asking again changes nothing");

    let mut stored = read.plan;
    stored.analyzed_head_oid = Some(tip.clone());
    let runs = claude.runs();
    for (auto_push, remake_unproven) in [(false, false), (true, false), (true, true)] {
        let options = AddressPrReviewOptions { auto_push, dry_run: false, remake_unproven };
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let (result, applied) = test_programs::scope(
            [("jj", no_jj.clone())],
            address_pr_review_inner(
                task.clone(),
                worktree.to_str().unwrap().to_string(),
                stored.clone(),
                options,
                no_progress(),
                cancel_rx,
                crate::review_fix_residue::Ledger::of(&state),
            ),
        )
        .await
        .unwrap();
        if remake_unproven {
            assert_eq!(claude.runs(), runs + 2, "both are made again when asked for: {result:?}");
            assert!(applied.items.iter().all(|i| i.fix_commit.as_deref() != Some(commit.as_str())));
            assert!(applied.items.iter().all(|i| !i.fix_unproven_on_pr), "{applied:?}");
        } else {
            assert_eq!(claude.runs(), runs, "auto_push {auto_push}");
            assert!(!result.pushed && result.push_error.is_none(), "{result:?}");
            assert_eq!(git(&worktree, &["rev-parse", "task-branch"]), tip);
            assert_eq!(applied.items[0], stored.items[0], "the ambiguous fix keeps its evidence");
        }
    }
}

/// Puts binary content in the file of each fix in `items` on the pull request's branch,
/// so the branch holds the fix's commit and the change cannot be found there, and
/// records that in `plan` as a read does. Fix `n` is `review-fix-<n + 1>.txt`.
fn make_unproven_on_pr(worktree: &Path, plan: &mut PrReviewPlan, items: &[usize]) {
    for &idx in items {
        std::fs::write(worktree.join(format!("review-fix-{}.txt", idx + 1)), b"\0binary\0").unwrap();
        plan.items[idx].fix_uncommitted = true;
        plan.items[idx].fix_unproven_on_pr = true;
    }
    git(worktree, &["commit", "-q", "-am", "binary"]);
    git(worktree, &["push", "-q", "origin", "task-branch"]);
    plan.analyzed_head_oid = Some(git(worktree, &["rev-parse", "task-branch"]));
}

/// Three completed fixes are asked to be made again, and the Apply ends before it
/// reaches all of them: cancelled after the first, or refused before any agent
/// starts. A fix whose agent never started keeps its whole record, in the returned
/// plan and on disk, and an ordinary Apply does not make it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_remake_leaves_the_fixes_it_did_not_reach_completed() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Interruption {
        CancelledAfterTheFirst,
        CancelledBeforeTheFirstStarts,
        LeaseHeld,
        SecondAgentFails,
    }
    use Interruption::*;
    let _guard = PATH_LOCK.lock().await;
    for how in [CancelledAfterTheFirst, CancelledBeforeTheFirstStarts, LeaseHeld, SecondAgentFails] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        // Runs 1 to 3 make the batch, so run 5 is the second fix made again.
        let failing = if how == SecondAgentFails { "if [ \"$n\" -eq 5 ]; then exit 1; fi" } else { "" };
        let claude = EditingClaude::install(&repo.remote, failing);
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let batch = with_item(with_item(plan, 2), 3);
        let (_, mut plan) =
            apply_on_board(&state, &task, batch, &worktree, no_jj.clone(), true).await;
        // The first two are on the pull request without being found there, and
        // the third has no change on record.
        make_unproven_on_pr(&worktree, &mut plan, &[0, 1]);
        plan.items[2].fix_commit = None;
        plan.items[2].fix_effect = None;
        // The latest Apply names none of them, so nothing restores a lost flag.
        plan.last_apply = None;
        assert!(plan.items.iter().all(|i| i.fix_may_be_remade()), "{how:?}: {plan:?}");
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
            .await
            .unwrap();
        let runs = claude.runs();
        assert_eq!(runs, 3);

        let working_dir = worktree.to_str().unwrap().to_string();
        let lease_path = crate::queue::task_provider_lease_path(&state.storage, task.id);
        let lease = (how == LeaseHeld)
            .then(|| crate::agents::provider_lease::acquire(&lease_path).unwrap());
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let sink: ProgressSink = Arc::new(move |e: PrReviewProgress| {
            let cancel_on = match how {
                CancelledAfterTheFirst => "item_succeeded",
                CancelledBeforeTheFirstStarts => "item_started",
                LeaseHeld | SecondAgentFails => return,
            };
            if e.kind == cancel_on {
                cancel_tx.send(true).unwrap();
            }
        });
        let apply_plan = |plan, remake_unproven, sink, cancel_rx| {
            test_programs::scope(
                [("jj", no_jj.clone())],
                address_pr_review_inner(
                    task.clone(),
                    working_dir.clone(),
                    plan,
                    AddressPrReviewOptions { auto_push: false, dry_run: false, remake_unproven },
                    sink,
                    cancel_rx,
                    crate::review_fix_residue::Ledger::of(&state),
                ),
            )
        };
        let (result, returned) = apply_plan(plan.clone(), true, sink, cancel_rx).await.unwrap();
        drop(lease);

        let (ran, untouched): (usize, &[usize]) = match how {
            CancelledAfterTheFirst => (1, &[1, 2]),
            CancelledBeforeTheFirstStarts | LeaseHeld => (0, &[0, 1, 2]),
            SecondAgentFails => (3, &[]),
        };
        assert_eq!(claude.runs(), runs + ran, "{how:?}: {result:?}");
        let failed: &[u64] = match how {
            CancelledAfterTheFirst => &[],
            CancelledBeforeTheFirstStarts => &[1],
            LeaseHeld => &[1, 2, 3],
            SecondAgentFails => &[2],
        };
        assert_eq!(result.failed_ids, failed, "{how:?}: {result:?}");
        let stored = state.storage.load_project_tasks(task.project_id).unwrap();
        // Saved by the checkpoint after the first fix, not by the end of the Apply.
        let on_disk = stored[0].pr_review_plan.as_ref().unwrap();
        for &idx in untouched {
            for after in [&returned.items[idx], &on_disk.items[idx]] {
                let before = &plan.items[idx];
                assert!(after.fix_done, "{how:?}: {after:?}");
                assert_eq!(after.fix_commit, before.fix_commit, "{how:?}");
                assert_eq!(after.fix_effect, before.fix_effect, "{how:?}");
            }
        }
        if how == SecondAgentFails {
            assert!(!returned.items[1].fix_done, "its agent started: {:?}", returned.items[1]);
            assert!(returned.items[0].fix_done && returned.items[2].fix_done, "{returned:?}");
            continue;
        }

        let (_open, cancel_rx) = tokio::sync::watch::channel(false);
        let (again, _) = apply_plan(returned, false, no_progress(), cancel_rx).await.unwrap();
        assert_eq!(claude.runs(), runs + ran, "{how:?}: made again without being asked: {again:?}");
    }
}

/// A completed batch is not pending work. Entering Apply again makes none of it
/// again, not even a fix that no commit can be shown to carry, commits nothing
/// and keeps every attribution. Beside a new item, only the new item is made.
#[tokio::test(flavor = "multi_thread")]
async fn completed_items_are_not_applied_again_with_or_without_a_new_one() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), false).await;
    assert!(plan.items.iter().all(|i| i.fix_commit.is_some()), "{plan:?}");
    // Item 2 is the finding whose attribution an earlier version lost.
    plan.items[1].fix_commit = None;
    plan.items[1].fix_effect = None;
    let runs = claude.runs();
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let apply_default = |plan: PrReviewPlan| {
        let options = AddressPrReviewOptions {
            auto_push: false,
            dry_run: false,
            remake_unproven: false,
        };
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let inner = address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        );
        let no_jj = no_jj.clone();
        async move {
            let _open = cancel_tx;
            test_programs::scope([("jj", no_jj)], inner).await.expect("apply reports per step")
        }
    };

    let (again, plan) = apply_default(plan).await;
    assert_eq!(claude.runs(), runs, "no completed fix is made again");
    assert!(again.fixed_ids.is_empty() && !again.pushed, "{again:?}");
    assert_eq!(git(&worktree, &["rev-parse", "task-branch"]), tip, "nothing is committed");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert!(plan.items[1].fix_done && plan.items[1].fix_commit.is_none(), "still unproven, never guessed");

    let (partial, plan) = apply_default(with_item(plan, 3)).await;
    assert_eq!(claude.runs(), runs + 1, "only the new item is made");
    assert_eq!(partial.fixed_ids, vec![3], "{partial:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()), "its own commit, not the new one");
    let new_tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(plan.items[2].fix_commit.as_deref(), Some(new_tip.as_str()));
}

/// The commit was made and SlashIt stopped before recording it. Reconciling
/// names that commit for each fix in it, saves that, and later records the
/// publication once the pull request's branch shows it. Repeating changes
/// nothing, no agent runs, and the approval history is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_record_is_reconciled_once_and_delivery_only_from_the_remote() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let no_jj = tmp.path().join("no-such-jj");
    let (_, plan) = apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, false).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let runs = claude.runs();
    let approvals = {
        let mut tasks = state.task.tasks.write().await;
        let stored = tasks.get_mut(&task.id).unwrap();
        assert_eq!(
            stored.pr_review_plan.as_ref().map(|p| p.items[1].fix_commit.clone()),
            Some(Some(tip.clone())),
            "attribution is saved before the Apply returns"
        );
        let lost = stored.pr_review_plan.as_mut().unwrap();
        lost.items.iter_mut().for_each(|i| i.fix_commit = None);
        stored.human_review.clone()
    };

    let first = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().expect("a plan");
    for item in &first.plan.items {
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{item:?}");
        assert!(item.fix_uncommitted, "a local commit is not a publication: {item:?}");
    }
    let saved = state.storage.load_project_tasks(task.project_id).unwrap();
    assert_eq!(saved[0].pr_review_plan.as_ref(), Some(&first.plan), "it survives a restart");
    let second = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(second.plan, first.plan, "asking again changes nothing");

    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    std::fs::write(
        claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{}\",\"state\":\"OPEN\"}}", "f".repeat(40)),
    )
    .unwrap();
    let lagging = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(lagging.plan, first.plan, "another head on GitHub proves nothing");
    assert!(lagging.refusal.is_some_and(|why| why.contains("pull request head")));
    std::fs::write(
        claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{tip}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();
    let published = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(published.plan.items.iter().all(|i| !i.fix_uncommitted && !i.reply_posted), "{published:?}");
    assert_eq!(published.refusal, None);
    let found: Vec<_> = published.verified.iter().map(|f| (f.comment_id, f.commit.clone())).collect();
    assert_eq!(found, vec![(Some(1), tip.clone()), (Some(2), tip.clone())]);
    assert_eq!(claude.runs(), runs);

    // A read that fails later keeps the record, and says it is not confirmed.
    write_executable(&claude.gh, "#!/bin/sh\necho 'no network' >&2\nexit 1\n");
    let unread = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(unread.plan, published.plan);
    assert!(unread.refusal.is_some(), "{unread:?}");
    assert!(unread.verified.is_empty(), "an earlier check is not this one: {unread:?}");
    let tasks = state.task.tasks.read().await;
    assert_eq!(tasks[&task.id].human_review, approvals, "publication is not an approval");
    assert_eq!(tasks[&task.id].pr_review_plan.as_ref(), Some(&published.plan));
    assert_eq!(plan.items.len(), published.plan.items.len());
}

/// A commit whose record was lost is found again, but that finding cannot be
/// saved. Nothing is pushed then, nor by a later Apply that knows the commit from
/// memory alone. Once a save succeeds, the recovered commit still waits for an
/// explicit publication, no fix is made or committed again, and the approval
/// history is untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_attribution_save_is_never_followed_by_a_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), false).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let runs = claude.runs();
    plan.items.iter_mut().for_each(|i| i.fix_commit = None);
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let approvals = state.task.tasks.read().await[&task.id].human_review.clone();

    let fault = slashit_durable_fs::fault::fail_every(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    for attempt in ["found again", "known from memory"] {
        let (result, returned) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
        plan = returned;
        assert!(!result.pushed, "{attempt}: {result:?}");
        let error = result.push_error.as_deref().unwrap_or_default();
        assert!(error.contains("could not be saved") && error.contains("nothing was pushed"), "{attempt}: {error}");
        assert_eq!(repo.remote_has_branch("task-branch"), None, "{attempt}");
        assert!(plan.items.iter().all(|i| i.fix_commit.as_deref() == Some(tip.as_str())), "{attempt}: {plan:?}");
        let on_disk = stored_plan_after_restart(&state, &task).await;
        assert!(on_disk.items.iter().all(|i| i.fix_commit.is_none()), "{attempt}: {on_disk:?}");
    }
    drop(fault);

    let (resumed, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!resumed.pushed && resumed.agent_summary.contains("Publish to PR"), "{resumed:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None, "a recovered commit is not auto-pushed");
    let on_disk = stored_plan_after_restart(&state, &task).await;
    assert!(
        on_disk.items.iter().all(|i| i.fix_commit.as_deref() == Some(tip.as_str()) && i.fix_commit_recovered),
        "{on_disk:?}"
    );
    git(&worktree, &["push", "-q", "origin", "task-branch"]);

    let (again, _) = apply_on_board(&state, &task, plan, &worktree, no_jj, true).await;
    assert!(!again.pushed && again.push_error.is_none(), "nothing is owed any more: {again:?}");
    assert_eq!(git(&worktree, &["rev-parse", "task-branch"]), tip, "no other commit is made");
    assert_eq!(claude.runs(), runs, "no fix is made again");
    assert_eq!(state.task.tasks.read().await[&task.id].human_review, approvals);
}

/// A reconciliation names a lost commit and cannot save that. Asking again finds
/// nothing new to say, and still reports the failure until the plan is on disk. Once it
/// is, asking again writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconciled_plan_whose_save_failed_is_saved_by_the_next_reconciliation() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let no_jj = tmp.path().join("no-such-jj");
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, false).await;
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();

    let fault = slashit_durable_fs::fault::fail_every(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    for attempt in ["found", "known from memory"] {
        let error = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap_err();
        assert!(error.contains("Failed to save"), "{attempt}: {error}");
        let on_disk = stored_plan_after_restart(&state, &task).await;
        assert_eq!(on_disk.items[0].fix_commit, None, "{attempt}");
    }
    drop(fault);

    let saved = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(saved.plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert_eq!(stored_plan_after_restart(&state, &task).await, saved.plan);
    let board = state.storage.tasks_board_files(task.project_id).remove(0);
    let written = std::fs::read(&board).unwrap();
    let again = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(again.plan, saved.plan);
    assert_eq!(std::fs::read(&board).unwrap(), written, "nothing is owed, so nothing is written");
}

/// The only approval, of a fix already on the pull request, is removed. Apply
/// records the removal, runs no agent, commits and pushes nothing, and keeps the
/// fix's delivery records. With no approval left on record there is nothing to do.
#[tokio::test(flavor = "multi_thread")]
async fn removing_the_last_approval_of_a_delivered_fix_is_recorded() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(first.pushed && !plan.items[0].fix_uncommitted, "{first:?}");
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let task = state.task.tasks.read().await[&task.id].clone();
    let (runs, tip) = (claude.runs(), git(&worktree, &["rev-parse", "task-branch"]));

    let mut removed = plan.clone();
    removed.items[0].approved = false;
    let (result, updated) =
        apply_on_board(&state, &task, removed.clone(), &worktree, no_jj, true).await;
    assert!(!result.pushed && result.fixed_ids.is_empty() && result.push_error.is_none(), "{result:?}");
    assert_eq!(updated, removed, "only the approval changes");
    assert_eq!(claude.runs(), runs, "no fix is made");
    assert_eq!(git(&worktree, &["rev-parse", "task-branch"]), tip);
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, updated)
        .await
        .unwrap();
    assert_eq!(stored_plan_after_restart(&state, &task).await, removed);

    let task = state.task.tasks.read().await[&task.id].clone();
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let refused = address_pr_review_inner(
        task,
        worktree.to_str().unwrap().to_string(),
        removed,
        AddressPrReviewOptions { auto_push: true, dry_run: false, remake_unproven: false },
        no_progress(),
        cancel_rx,
        crate::review_fix_residue::Ledger::of(&state),
    )
    .await;
    assert!(refused.is_err_and(|e| e.contains("No approved fix items")));
}

/// The branch holds a commit nobody approved for publication, under a fix whose
/// record was lost. Finding the fix again does not let Auto-push publish that
/// ancestor, neither with the recovered commit nor with a newer fix made on top
/// of it. After a person published the branch, Auto-push works again.
#[tokio::test(flavor = "multi_thread")]
async fn auto_push_never_publishes_the_ancestors_of_a_recovered_fix_commit() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    std::fs::write(worktree.join("unrelated.txt"), "not for publication\n").unwrap();
    git(&worktree, &["add", "unrelated.txt"]);
    git(&worktree, &["commit", "-q", "-m", "unrelated"]);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();

    let (held, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(recovered.as_str()), "it is found again");
    assert!(plan.items[0].fix_commit_recovered && plan.items[0].fix_uncommitted, "{plan:?}");
    assert!(!held.pushed, "{held:?}");
    assert!(held.agent_summary.contains("Publish to PR"), "{held:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None, "the ancestor stays local");

    let (newer, plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), true).await;
    assert!(plan.items[1].fix_commit.is_some() && !plan.items[1].fix_commit_recovered, "{plan:?}");
    assert!(!newer.pushed, "{newer:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None, "nor does a newer fix carry it along");
    // The dialog is told, so that it does not offer the newer fix for a push again.
    assert!(auto_push_held_for(&state, &task, &plan).await);
    let mut newer_only = plan.clone();
    newer_only.items[0].approved = false;
    assert!(auto_push_held_for(&state, &task, &newer_only).await, "whatever is approved");

    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    assert!(!auto_push_held_for(&state, &task, &plan).await, "a person published it");
    let (after, _) = apply_on_board(&state, &task, with_item(plan, 3), &worktree, no_jj, true).await;
    assert!(after.pushed, "{after:?}");
}

/// What the dialog is told about Auto-push once `plan` is the stored one.
async fn auto_push_held_for(state: &crate::AppState, task: &Task, plan: &PrReviewPlan) -> bool {
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let read = reconcile_pr_review_fixes_inner(state, task.id).await.unwrap().unwrap();
    assert!(read.plan.items.iter().all(|i| i.fix_commit.is_some()), "{read:?}");
    read.auto_push_held
}

/// A committed fix of a Task that awaits its Human Review decision is not pushed by
/// Apply, so the dialog is told that. Without that wait, and once approved, a push is owed.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_waits_for_human_review_is_reported_as_held() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    assert!(!auto_push_held_for(&state, &task, &plan).await, "the push is owed");

    let waiting = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task.id).unwrap();
        task.status = TaskStatus::HumanReview;
        task.human_review.record_arrival();
        task.clone()
    };
    assert!(auto_push_held_for(&state, &waiting, &plan).await);
    let (result, plan) =
        apply_on_board(&state, &waiting, plan, &worktree, no_jj.clone(), true).await;
    assert!(!result.pushed && result.agent_summary.contains("have not been approved"), "{result:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None);

    let approved = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task.id).unwrap();
        task.human_review.entries.push(crate::domain::task::HumanReviewEntry {
            sequence: 1,
            arrival: 1,
            decision: crate::domain::task::HumanReviewDecision::Approved,
            feedback: None,
            decided_at: chrono::Utc::now(),
            approved_tip: Some(git(&worktree, &["rev-parse", "task-branch"])),
            tip_reconfirmed: false,
        });
        assert!(task.human_review.is_approved());
        task.clone()
    };
    assert!(!auto_push_held_for(&state, &approved, &plan).await);
    let (result, plan) = apply_on_board(&state, &approved, plan, &worktree, no_jj, true).await;
    assert!(result.pushed, "{result:?}");
    state.task.tasks.write().await.get_mut(&task.id).unwrap().human_review.entries.clear();
    assert!(!auto_push_held_for(&state, &approved, &plan).await, "nothing is left to push");
}

/// Two fix commits that a merge joined are both on the branch, and neither holds the
/// other. Apply refuses to push them, so the dialog is told that.
#[tokio::test(flavor = "multi_thread")]
async fn fix_commits_off_one_line_of_history_are_reported_as_held() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    assert!(!auto_push_held_for(&state, &task, &plan).await, "one commit is one line");

    let base = git(&worktree, &["rev-parse", "HEAD~1"]);
    git(&worktree, &["checkout", "-q", "-b", "side", &base]);
    std::fs::write(worktree.join("side.txt"), "side\n").unwrap();
    git(&worktree, &["add", "side.txt"]);
    git(&worktree, &["commit", "-q", "-m", "side"]);
    let side = git(&worktree, &["rev-parse", "HEAD"]);
    git(&worktree, &["checkout", "-q", "task-branch"]);
    git(&worktree, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    let mut plan = with_item(plan, 2);
    let item = &mut plan.items[1];
    item.fix_done = true;
    item.fix_uncommitted = true;
    item.fix_effect = Some(crate::domain::task::FixEffect {
        before_tree: git(&worktree, &["rev-parse", &format!("{base}^{{tree}}")]),
        after_tree: git(&worktree, &["rev-parse", &format!("{side}^{{tree}}")]),
    });
    item.fix_commit = Some(side);

    assert!(auto_push_held_for(&state, &task, &plan).await);
    let (result, _) = apply_on_board(&state, &task, plan, &worktree, no_jj, true).await;
    assert!(!result.pushed, "{result:?}");
    assert!(result.push_error.is_some_and(|e| e.contains("not on one line of history")));
}

/// The comment of a recovered, unpublished fix is edited and analyzed again by the
/// real command, and SlashIt restarts. The new wording's item names no commit any
/// more, but the branch still holds it: the fix made for the new wording is its
/// descendant, and Auto-push publishes neither. That is so whether the commit was
/// found before the edit or only by the analysis itself. A person's own
/// publication releases the hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_reanalyzed_comment_does_not_release_the_hold_on_a_recovered_commit() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    // `stopped`: SlashIt stopped after the commit, with its "commit started" record standing.
    for (found_before_the_edit, stopped) in [(true, false), (false, false), (false, true)] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let (_, mut plan) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        let recovered = git(&worktree, &["rev-parse", "task-branch"]);
        plan.items[0].fix_commit = None;
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
            .await
            .unwrap();
        if found_before_the_edit {
            let (held, found) =
                apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
            assert!(!held.pushed && found.items[0].fix_commit_recovered, "{held:?}");
            save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, found)
                .await
                .unwrap();
        }

        // GitHub now has another text for comment 1, and the triage answers it.
        let head = "a".repeat(40);
        write_executable(
            &claude.gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  *'pr list'*) echo '[{{"url":"https://github.com/testorg/testrepo/pull/405","isCrossRepository":false}}]' ;;
  *graphql*) echo '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[]}}}}}}}}}}' ;;
  *'pulls/405/comments'*) echo '[{{"id":1,"body":"please fix it differently","user":{{"login":"rev"}},"author_association":"OWNER"}}]' ;;
  *'--paginate'*) echo '[]' ;;
  *'pr view'*) echo '{{"headRefOid":"{head}","state":"OPEN","reviewDecision":null,"reviews":[],"comments":[]}}' ;;
  *) echo 4242 ;;
esac
"#
            ),
        );
        let agent = claude.gh.with_file_name("claude");
        let fixer = std::fs::read_to_string(&agent).unwrap();
        write_executable(
            &agent,
            r#"#!/bin/sh
cat > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"s","model":"fixture-model","permissionMode":"auto"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"session_id":"s","result":"{\"items\":[{\"comment_id\":1,\"summary\":\"again\",\"decision\":\"fix\"}]}"}'
"#,
        );
        let app = tauri::test::mock_app();
        app.manage(state);
        let state = app.state::<crate::AppState>();
        if stopped {
            let attempt_id = Uuid::new_v4();
            let before = {
                let mut tasks = state.task.tasks.write().await;
                let stored = tasks.get_mut(&task.id).unwrap();
                stored.review_fix_residue = Some(crate::domain::task::ReviewFixResidue {
                    attempt_id,
                    branch: "task-branch".to_string(),
                    checkout_path: worktree.to_str().unwrap().to_string(),
                    base_head: git(&worktree, &["rev-parse", "task-branch~1"]),
                    reason: crate::review_fix_apply::APPLY_COMMIT_STARTED_REASON.to_string(),
                    commit_authorized: false,
                    apply_scope: true,
                    awaiting_commit: false,
                });
                stored.pr_review_plan.clone()
            };
            let refused =
                analyze_pr_comments(GuiMutation::untracked(), app.state(), task.id.to_string())
                    .await
                    .expect_err("the lost commit would be forgotten");
            assert!(refused.contains("Re-analysis refused"), "{refused}");
            assert_eq!(state.task.tasks.read().await[&task.id].pr_review_plan, before);
            let ledger = crate::review_fix_residue::Ledger::of(&state);
            crate::review_fix_residue::resolve(
                &ledger.authority,
                &ledger.tasks,
                &state.project.projects,
                &ledger.storage,
                task.id,
                attempt_id,
                None,
            )
            .await
            .expect("a clean checkout on the Task branch resolves");
        }
        analyze_pr_comments(GuiMutation::untracked(), app.state(), task.id.to_string())
            .await
            .expect("the edited comment is analyzed");
        write_executable(&agent, &fixer);

        // The restart: only the board file is left.
        let task = state
            .storage
            .load_project_tasks(task.project_id)
            .unwrap()
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        state.task.tasks.write().await.insert(task.id, task.clone());
        let stored = task.pr_review_plan.clone().unwrap();
        assert_eq!(stored.comments[0].body, "please fix it differently");
        let item = &stored.items[0];
        assert!(item.approved && !item.fix_done, "the new wording needs its own fix: {item:?}");
        assert!(item.fix_commit.is_none() && !item.fix_commit_recovered, "{item:?}");
        assert_eq!(stored.recovered_commits, [recovered.clone()], "{found_before_the_edit}");

        // The browser's copy knows nothing of the held commits.
        let sent = PrReviewPlan { recovered_commits: Vec::new(), ..stored };
        let (result, after) =
            apply_on_board(&state, &task, sent, &worktree, no_jj.clone(), true).await;
        let newer = after.items[0].fix_commit.clone().expect("the new fix is committed");
        assert_ne!(newer, recovered);
        git(&worktree, &["merge-base", "--is-ancestor", &recovered, &newer]);
        assert!(!result.pushed, "{result:?}");
        assert!(result.agent_summary.contains("Publish to PR"), "{result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), None, "{found_before_the_edit}");

        // A plan saved without the held commits does not drop them either.
        let bare = PrReviewPlan { recovered_commits: Vec::new(), ..after };
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, bare.clone())
            .await
            .unwrap();
        let mut kept = stored_plan_after_restart(&state, &task).await;
        assert_eq!(kept.recovered_commits, [recovered.clone()]);

        // A person publishes it, and the pull request's head is that commit.
        git(&worktree, &["push", "-q", "origin", "task-branch"]);
        let gh = std::fs::read_to_string(&claude.gh).unwrap();
        write_executable(&claude.gh, &gh.replace(&head, &newer));
        kept.analyzed_head_oid = Some(newer);
        let (released, _) =
            apply_on_board(&state, &task, with_item(kept, 2), &worktree, no_jj, true).await;
        assert!(released.pushed, "{released:?}");
    }
}

/// The previous release runs on the board of a Task with a recovered, unpublished
/// commit, and then this one again. The previous release knows no hold, but the
/// record it finds stops its Apply, and its Resolve (the same source as here)
/// refuses to clear that record, so Auto-push publishes neither the commit nor a
/// fix on top of it. A new analysis there does not release the hold here: only a
/// publication does.
#[tokio::test(flavor = "multi_thread")]
async fn a_downgrade_and_a_return_do_not_let_auto_push_publish_a_recovered_commit() {
    use crate::config::fix_attribution_tests::{previous_release_reads, previous_release_writes};

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(plan.items[0].fix_commit_recovered, "{plan:?}");
    let reviews = {
        let mut tasks = state.task.tasks.write().await;
        let human_review = &mut tasks.get_mut(&task.id).unwrap().human_review;
        human_review.arrivals = 1;
        human_review.entries.push(crate::domain::task::HumanReviewEntry {
            sequence: 1,
            arrival: 1,
            decision: crate::domain::task::HumanReviewDecision::Approved,
            feedback: None,
            decided_at: chrono::Utc::now(),
            approved_tip: Some(git(&worktree, &["rev-parse", "task-branch~1"])),
            tip_reconfirmed: false,
        });
        human_review.clone()
    };
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();
    let board = state.storage.tasks_board_files(task.project_id).remove(0);

    // The previous release. Its Apply has the same check of the unresolved record,
    // and nothing in what it read names a recovered commit.
    let mut old = previous_release_reads(&std::fs::read_to_string(&board).unwrap())
        .expect("the previous release reads the board");
    let old_task = old.iter().find(|t| t.id == task.id).unwrap().clone();
    let old_plan = old_task.pr_review_plan.clone().unwrap();
    assert!(old_plan.held_recovered_commits().is_empty());
    assert_eq!(old_plan.items[0].fix_commit.as_deref(), Some(recovered.as_str()));
    state.task.tasks.write().await.insert(task.id, old_task.clone());
    let ledger = crate::review_fix_residue::Ledger::of(&state);
    for plan in [old_plan.clone(), with_item(old_plan, 2)] {
        // The checkout is clean and on the Task branch: all that Resolve asks for
        // otherwise.
        let hold = old_task.review_fix_residue.clone().expect("the record stands");
        let refused = crate::review_fix_residue::resolve(
            &ledger.authority,
            &ledger.tasks,
            &tokio::sync::RwLock::new(std::collections::HashMap::new()),
            &ledger.storage,
            task.id,
            hold.attempt_id,
            None,
        )
        .await
        .unwrap_err();
        assert!(refused.contains("no longer matches"), "{refused}");
        assert_eq!(state.task.tasks.read().await[&task.id].review_fix_residue, Some(hold));

        let (result, _) =
            apply_on_board(&state, &old_task, plan, &worktree, no_jj.clone(), true).await;
        assert!(!result.pushed, "{result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), None);
        assert_eq!(git(&worktree, &["rev-parse", "task-branch"]), recovered, "nothing on top");
    }

    // There, the comments are analyzed again.
    for old_task in old.iter_mut().filter(|t| t.id == task.id) {
        old_task.pr_review_plan.as_mut().unwrap().items.clear();
    }
    std::fs::write(&board, previous_release_writes(old)).unwrap();

    // This release again, from the board file alone.
    let plan = stored_plan_after_restart(&state, &task).await;
    assert_eq!(plan.recovered_commits, [recovered]);
    let back = state.storage.load_project_tasks(task.project_id).unwrap();
    let back = back.into_iter().find(|t| t.id == task.id).unwrap();
    assert!(back.review_fix_residue.is_none(), "the hold is this release's own again");
    assert_eq!(back.human_review, reviews, "the historical approval is kept");
    state.task.tasks.write().await.insert(task.id, back.clone());
    let (held, plan) =
        apply_on_board(&state, &back, with_item(plan, 2), &worktree, no_jj.clone(), true).await;
    assert!(plan.items[0].fix_commit.is_some(), "the new fix is committed: {held:?}");
    assert!(!held.pushed, "{held:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), None);

    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    // Reading the published branch ends the hold, so the previous release is not
    // blocked for this Task any more.
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone()).await.unwrap();
    let held = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert!(held.iter().any(|t| t.id == task.id && t.review_fix_residue.is_some()));
    let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(read.plan.held_recovered_commits().is_empty(), "{read:?}");
    let free = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
    assert!(free.iter().any(|t| t.id == task.id && t.review_fix_residue.is_none()));

    let (after, _) = apply_on_board(&state, &back, with_item(plan, 3), &worktree, no_jj, true).await;
    assert!(after.pushed, "{after:?}");
}

/// A recovered commit that was amended away, of an item no longer approved, can
/// never be published, so it does not hold back the push of another fix.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_commit_the_branch_lost_does_not_hold_auto_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    plan.items[0].fix_commit_recovered = true;
    plan.items[0].approved = false;
    let dir = worktree.to_str().unwrap();
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(check_recovered_ancestors(dir, &task, &plan, &recovered, None).await.is_err());

    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    let amended = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(matches!(check_recovered_ancestors(dir, &task, &plan, &amended, None).await, Ok(None)));
    // The answer is about the commit asked for, not about where the branch is.
    assert!(check_recovered_ancestors(dir, &task, &plan, &recovered, None).await.is_err());
    let (result, plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, true).await;
    assert!(result.pushed, "{result:?}");
    assert!(!plan.items[1].fix_uncommitted, "{plan:?}");
}

/// In a shallow repository Git does not see past the boundary, so a recovered commit
/// behind a merge parent there looks like it is in no history. The push would still
/// publish it, so Auto-push stays held.
#[tokio::test(flavor = "multi_thread")]
async fn a_shallow_boundary_does_not_hide_a_recovered_commit_from_a_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    plan.items[0].fix_commit_recovered = true;
    plan.items[0].approved = false;
    let dir = worktree.to_str().unwrap();
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);

    // The branch without the recovered commit, and then with it behind the second
    // parent of a merge.
    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    let amended = git(&worktree, &["rev-parse", "task-branch"]);
    let tree = format!("{recovered}^{{tree}}");
    let boundary = git(&worktree, &["commit-tree", &tree, "-p", &recovered, "-m", "above"]);
    let merge =
        git(&worktree, &["commit-tree", &tree, "-p", &amended, "-p", &boundary, "-m", "merge"]);
    git(&worktree, &["reset", "-q", "--hard", &merge]);

    let common = git(&worktree, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let shallow = Path::new(&common).join("shallow");
    std::fs::write(&shallow, format!("{boundary}\n")).unwrap();
    assert_eq!(git(&worktree, &["rev-parse", "--is-shallow-repository"]), "true");
    assert!(matches!(is_real_ancestor(dir, &recovered, &merge).await, Ok(false)), "it is hidden");

    assert_eq!(carried_recovered_commits(dir, &plan, &merge).await.unwrap(), [recovered.clone()]);
    assert!(check_recovered_ancestors(dir, &task, &plan, &merge, None).await.is_err());
    let (held, after) =
        apply_on_board(&state, &task, with_item(plan.clone(), 2), &worktree, no_jj, true).await;
    assert!(after.items[1].fix_commit.is_some(), "the new fix is committed: {held:?}");
    assert!(!held.pushed, "{held:?}");
    assert!(
        held.agent_summary.contains("found again after its record was lost"),
        "held for the recovered commit: {held:?}"
    );
    assert_eq!(repo.remote_has_branch("task-branch"), None);

    // One that was amended away stays held while the repository is shallow, and only then.
    assert_eq!(carried_recovered_commits(dir, &plan, &amended).await.unwrap(), [recovered]);
    // A commit the repository does not have is still in no history it can push.
    let mut absent = plan.clone();
    absent.items[0].fix_commit = Some("d".repeat(40));
    assert!(carried_recovered_commits(dir, &absent, &merge).await.unwrap().is_empty());
    std::fs::remove_file(&shallow).unwrap();
    assert!(carried_recovered_commits(dir, &plan, &amended).await.unwrap().is_empty());
}

/// A delivered and answered fix keeps its commit after a rewrite of the branch was
/// force-pushed. That commit is owed no push: applying again reports no push error,
/// and a new fix is still pushed.
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_fix_whose_commit_was_rewritten_away_does_not_block_auto_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, mut plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(first.pushed, "{first:?}");
    plan.items[0].reply_posted = true;
    let lost = plan.items[0].fix_commit.clone().unwrap();

    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    git(&worktree, &["push", "-q", "--force", "origin", "task-branch"]);
    let amended = git(&worktree, &["rev-parse", "task-branch"]);
    assert_ne!(amended, lost);

    let (again, plan) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert!(!again.pushed && again.push_error.is_none(), "{again:?}");
    let item = &plan.items[0];
    assert!(item.approved && item.reply_posted && item.fix_commit_off_branch, "{item:?}");
    assert_eq!(item.fix_commit.as_deref(), Some(lost.as_str()), "the evidence is kept");
    assert_eq!(repo.remote_has_branch("task-branch"), Some(amended.clone()));
    assert_eq!(claude.runs(), 1, "an answered fix is not made again");

    let (result, plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, true).await;
    assert!(result.pushed && result.push_error.is_none(), "{result:?}");
    let newer = git(&worktree, &["rev-parse", "task-branch"]);
    assert_ne!(newer, amended);
    assert_eq!(plan.items[1].fix_commit.as_deref(), Some(newer.as_str()));
    assert!(!plan.items[1].fix_uncommitted, "{plan:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), Some(newer));
}

/// The commit of a fix was amended away, with Auto-push off. Reconciling says so
/// instead of calling the fix committed, keeps its evidence, and lets it be made again.
/// A recovered commit stays held, and keeps blocking the previous release: the branch
/// can be put back on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_commit_amended_away_is_reported_and_can_be_made_again() {
    use crate::config::fix_attribution_tests::previous_release_reads;

    let _guard = PATH_LOCK.lock().await;
    for recovered in [false, true] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
        let base = git(&worktree, &["rev-parse", "task-branch"]);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        let commit = git(&worktree, &["rev-parse", "task-branch"]);
        assert_eq!(plan.items[0].fix_commit.as_deref(), Some(commit.as_str()));
        std::fs::write(
            claude.gh.with_file_name("pr_head.json"),
            format!("{{\"headRefOid\":\"{base}\",\"state\":\"OPEN\"}}"),
        )
        .unwrap();
        if recovered {
            let mut tasks = state.task.tasks.write().await;
            let stored = tasks.get_mut(&task.id).unwrap().pr_review_plan.as_mut().unwrap();
            stored.items[0].fix_commit = None;
        }
        let board = state.storage.tasks_board_files(task.project_id).remove(0);
        let previous_is_blocked = || {
            let tasks = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
            tasks.iter().any(|t| t.id == task.id && t.review_fix_residue.is_some())
        };
        let before = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert!(before.refusal.is_none(), "{before:?}");
        let item = &before.plan.items[0];
        assert!(!item.fix_commit_off_branch && !item.fix_may_be_remade(), "{item:?}");
        assert_eq!(item.fix_commit_recovered, recovered);
        assert_eq!(previous_is_blocked(), recovered);

        git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
        let lost = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        let item = &lost.plan.items[0];
        assert!(item.fix_commit_off_branch && item.fix_may_be_remade(), "{item:?}");
        assert!(item.fix_uncommitted && item.fix_effect.is_some(), "the evidence is kept: {item:?}");
        assert_eq!(item.fix_commit.as_deref(), Some(commit.as_str()));
        assert_eq!(lost.plan.held_recovered_commits().len(), usize::from(recovered));
        assert_eq!(previous_is_blocked(), recovered);
        let after_restart = state.storage.load_project_tasks(task.project_id).unwrap();
        assert_eq!(after_restart[0].pr_review_plan.as_ref(), Some(&lost.plan));
        let again = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert_eq!(again.plan, lost.plan, "asking again changes nothing");

        let amended = git(&worktree, &["rev-parse", "task-branch"]);
        git(&worktree, &["reset", "-q", "--hard", &commit]);
        let back = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert_eq!(back.plan, before.plan, "the branch has the commit again");
        assert_eq!(previous_is_blocked(), recovered);

        git(&worktree, &["reset", "-q", "--hard", &amended]);
        let lost = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        let runs = claude.runs();
        let mut stored = lost.plan;
        stored.analyzed_head_oid = Some(base.clone());
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let (result, applied) = test_programs::scope(
            [("jj", no_jj)],
            address_pr_review_inner(
                task.clone(),
                worktree.to_str().unwrap().to_string(),
                stored,
                AddressPrReviewOptions { auto_push: false, dry_run: false, remake_unproven: true },
                no_progress(),
                cancel_rx,
                crate::review_fix_residue::Ledger::of(&state),
            ),
        )
        .await
        .unwrap();
        assert_eq!(claude.runs(), runs + 1, "{result:?}");
        let item = &applied.items[0];
        let tip = git(&worktree, &["rev-parse", "task-branch"]);
        assert_eq!(item.fix_commit.as_deref(), Some(tip.as_str()), "{result:?}");
        assert!(!item.fix_commit_off_branch && !item.fix_commit_recovered, "{item:?}");
    }
}

/// In a shallow repository a fix commit below the boundary is not found in the branch's
/// history. That does not show it was lost, so it is not offered to be made again.
#[tokio::test(flavor = "multi_thread")]
async fn a_shallow_boundary_does_not_report_a_fix_commit_as_lost() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let base = git(&worktree, &["rev-parse", "task-branch"]);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    apply_on_board(&state, &task, plan, &worktree, no_jj, false).await;
    let fix = git(&worktree, &["rev-parse", "task-branch"]);
    std::fs::write(
        claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{base}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "boundary"]);
    let boundary = git(&worktree, &["rev-parse", "task-branch"]);
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "tip"]);
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    let dir = worktree.to_str().unwrap();
    let common = git(&worktree, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let shallow = Path::new(&common).join("shallow");
    std::fs::write(&shallow, format!("{boundary}\n")).unwrap();
    assert_eq!(git(&worktree, &["rev-parse", "--is-shallow-repository"]), "true");
    assert_eq!(is_real_ancestor(dir, &fix, &tip).await, Ok(false), "Git stops at the boundary");

    let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(read.refusal.is_none(), "{read:?}");
    let item = &read.plan.items[0];
    assert_eq!(item.fix_commit.as_deref(), Some(fix.as_str()));
    assert!(!item.fix_commit_off_branch && !item.fix_may_be_remade(), "{item:?}");
    assert!(history_lacks(dir, &tip, &"0".repeat(fix.len())).await, "no such commit here");

    // With the whole history, a commit that is not in it is lost.
    std::fs::remove_file(&shallow).unwrap();
    assert!(!history_lacks(dir, &tip, &fix).await);
    git(&worktree, &["reset", "-q", "--hard", &base]);
    let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(read.plan.items[0].fix_commit_off_branch, "{read:?}");
}

/// Publishing the tip publishes the fix commits under it, so a reconciliation names
/// them beside the record, and no commit that is not there.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconciliation_names_the_fix_commits_under_a_publication() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let first = git(&worktree, &["rev-parse", "task-branch"]);
    apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, false).await;
    let second = git(&worktree, &["rev-parse", "task-branch"]);
    assert_ne!(first, second);
    let none = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(none.publication_history, None);
    for (published, expected) in [(&first, vec![first.clone()]), (&second, vec![first.clone(), second.clone()])] {
        let now = chrono::Utc::now();
        state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_publication =
            Some(crate::domain::publication::PrPublication {
                request_id: Uuid::new_v4(),
                commit: published.clone(),
                branch: "task-branch".to_string(),
                pr_url: task.pr_url.clone().unwrap(),
                remote_before: None,
                push_destination: None,
                state: crate::domain::publication::PublicationState::Refused { reason: "r".to_string() },
                requested_at: now,
                updated_at: now,
                settled_from_unknown: None,
            });
        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        let history = read.publication_history.expect("a record stands");
        assert_eq!((&history.commit, history.fix_commits), (published, expected));
    }
}

/// What the linked pull request shows while Auto-push decides about a fix made on
/// top of a recovered commit.
#[derive(Debug, Clone, Copy, PartialEq)]
enum LinkedHead {
    /// Its head is from before the recovered commit.
    Before,
    /// Its head is the recovered commit: a person published it.
    Recovered,
    /// `origin`'s branch has the recovered commit, but the pull request's head is
    /// another commit.
    Elsewhere,
}

/// The task branch moves off the recovered commit while Auto-push reads the remote,
/// and is back before the push. What is pushed is one exact commit, so its own history
/// decides: with the recovered commit in it and not in the linked pull request's head,
/// nothing at all is pushed. The control is the same movement with the recovered commit
/// published, where exactly the pinned commit is pushed, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_moves_during_auto_push_does_not_release_a_recovered_commit() {
    let _guard = PATH_LOCK.lock().await;
    for linked in [LinkedHead::Before, LinkedHead::Recovered, LinkedHead::Elsewhere] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let base = git(&worktree, &["rev-parse", "task-branch"]);
        git(&worktree, &["push", "-q", "origin", "task-branch"]);
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let (_, mut plan) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        let recovered = git(&worktree, &["rev-parse", "task-branch"]);
        assert_ne!(recovered, base);
        plan.items[0].fix_commit = None;
        if linked != LinkedHead::Before {
            git(&worktree, &["push", "-q", "origin", "task-branch"]);
        }
        let published = repo.remote_has_branch("task-branch").unwrap();

        // Reading the push destination after the second fix was committed moves the branch away
        // once, and the next read of the pull request moves it back.
        let git_dir = repo.checkout.join(".git");
        let (moved, back) = (tmp.path().join("moved"), tmp.path().join("back"));
        let shim = tmp.path().join("git");
        write_executable(
            &shim,
            &format!(
                "#!/bin/sh\n\
                 case \" $* \" in *' ls-remote '*) reads=1 ;; *) reads= ;; esac\n\
                 if [ -n \"$reads\" ] && [ ! -f {moved:?} ] && git --git-dir={git_dir:?} cat-file -e refs/heads/task-branch:review-fix-2.txt 2>/dev/null; then\n\
                   git --git-dir={git_dir:?} rev-parse refs/heads/task-branch > {moved:?}\n\
                   git --git-dir={git_dir:?} update-ref refs/heads/task-branch {base}\n\
                 fi\n\
                 exec git \"$@\"\n"
            ),
        );
        let head = match linked {
            LinkedHead::Elsewhere => base.clone(),
            _ => "$(git --git-dir=REMOTE rev-parse refs/heads/task-branch)"
                .replace("REMOTE", &crate::test_helpers::shell_single_quote(&repo.remote)),
        };
        write_executable(
            &claude.gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  *'pr list'*) echo '[{{"url":"https://github.com/testorg/testrepo/pull/405","isCrossRepository":false}}]' ;;
  *'pr view'*)
    if [ -f {moved:?} ] && [ ! -f {back:?} ]; then
      git --git-dir={git_dir:?} update-ref refs/heads/task-branch "$(cat {moved:?})" && touch {back:?}
    fi
    printf '{{"headRefOid":"%s","state":"OPEN"}}' "{head}" ;;
  *) echo '[]' ;;
esac
"#
            ),
        );
        let pushes = tmp.path().join("pushes");
        write_executable(
            &repo.remote.join("hooks/pre-receive"),
            &format!("#!/bin/sh\ncat >> {pushes:?}\n"),
        );
        let received = || std::fs::read_to_string(&pushes).unwrap_or_default();

        let mut next = with_item(plan, 2);
        next.analyzed_head_oid =
            Some(if linked == LinkedHead::Elsewhere { base.clone() } else { published.clone() });
        let (result, mut after) = test_programs::scope(
            [("git", shim)],
            apply_on_board(&state, &task, next, &worktree, no_jj.clone(), true),
        )
        .await;
        assert!(after.items[0].fix_commit_recovered, "{linked:?}: {after:?}");
        let newer = after.items[1].fix_commit.clone().expect("the second fix is committed");
        assert_eq!(std::fs::read_to_string(&moved).unwrap().trim(), newer, "{linked:?}: it moved");
        assert!(back.exists(), "{linked:?}: it came back");
        git(&worktree, &["merge-base", "--is-ancestor", &recovered, &newer]);

        if linked == LinkedHead::Recovered {
            assert!(result.pushed, "{result:?}");
            assert_eq!(received().trim(), format!("{recovered} {newer} refs/heads/task-branch"));
            assert_eq!(repo.remote_has_branch("task-branch"), Some(newer));
            continue;
        }
        assert!(!result.pushed && result.push_branch.is_none(), "{linked:?}: {result:?}");
        assert!(result.agent_summary.contains("Publish to PR"), "{linked:?}: {result:?}");
        assert_eq!(received(), "", "{linked:?}: no push reached the remote");
        assert_eq!(repo.remote_has_branch("task-branch"), Some(published), "{linked:?}");

        if linked == LinkedHead::Elsewhere {
            // Opening the review does not release it on the word of `origin` either,
            // also when no approved fix names the commit any more.
            after.items.iter_mut().for_each(|i| i.approved = false);
            save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, after)
                .await
                .unwrap();
            let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
            assert_eq!(read.plan.held_recovered_commits(), [recovered.clone()]);
            let gh = std::fs::read_to_string(&claude.gh).unwrap();
            write_executable(&claude.gh, &gh.replace(&base, &recovered));
            let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
            assert!(read.plan.held_recovered_commits().is_empty(), "{read:?}");
        }
    }
}

/// Evidence that a recovered commit is published names one head at one destination.
/// A remote branch that is not at that head any more receives nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_allowed_by_the_linked_head_needs_that_head_at_its_destination() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let dir = worktree.to_str().unwrap();
    let base = git(&worktree, &["rev-parse", "task-branch"]);
    let commit = |message: &str| {
        git(&worktree, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&worktree, &["rev-parse", "HEAD"])
    };
    let (recovered, newer) = (commit("recovered"), commit("newer"));
    let head = LinkedPrHead {
        destination: repo.remote.to_str().unwrap().to_string(),
        tip: recovered.clone(),
    };

    // The branch went back to before the recovered commit, so an ordinary push would
    // be a fast-forward that publishes it.
    git(&worktree, &["push", "-q", "origin", &format!("{base}:refs/heads/task-branch")]);
    push_commit_gated(dir, "task-branch", &newer, Some(&head), &|| Ok(())).await.unwrap_err();
    assert_eq!(repo.remote_has_branch("task-branch"), Some(base));

    git(&worktree, &["push", "-q", "origin", &format!("{recovered}:refs/heads/task-branch")]);
    push_commit_gated(dir, "task-branch", &newer, Some(&head), &|| Ok(())).await.unwrap();
    assert_eq!(repo.remote_has_branch("task-branch"), Some(newer));
}

/// Which read of the push destination does not answer.
#[derive(Debug, Clone, Copy, PartialEq)]
enum StalledRead {
    /// `git remote get-url`, which names the destination.
    Url,
    /// The destination itself.
    Remote,
}

/// A push destination that is not `origin`'s fetch URL and that can stop answering.
struct StallingDestination {
    _tmp: tempfile::TempDir,
    /// The `git` to run in place of Git, so that naming the destination can stall too.
    git: PathBuf,
    stalled_url: PathBuf,
    stalled: PathBuf,
    pids: PathBuf,
    services: PathBuf,
}

impl StallingDestination {
    /// Makes `repo`'s pushes go to its remote through a transport this controls.
    fn install(repo: &RepoFixture) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let (stalled, pids) = (tmp.path().join("stalled"), tmp.path().join("pids"));
        let (services, transport) = (tmp.path().join("services"), tmp.path().join("transport"));
        write_executable(
            &transport,
            &format!(
                "#!/bin/sh\n\
                 echo \"$1\" >> {services:?}\n\
                 left=$(cat {stalled:?} 2>/dev/null)\n\
                 [ \"${{left:-0}}\" -gt 0 ] && echo $((left - 1)) > {stalled:?}\n\
                 if [ \"$left\" = 0 ]; then\n\
                   sleep 300 &\n\
                   echo \"$$ $!\" > {pids:?}.new && mv {pids:?}.new {pids:?}\n\
                   wait\n\
                 fi\n\
                 exec git \"${{1#git-}}\" {:?}\n",
                repo.remote
            ),
        );
        let (shim, stalled_url) = (tmp.path().join("git"), tmp.path().join("stalled-url"));
        write_executable(
            &shim,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in *'remote get-url --push --all origin'*)\n\
                   left=$(cat {stalled_url:?} 2>/dev/null)\n\
                   [ \"${{left:-0}}\" -gt 0 ] && echo $((left - 1)) > {stalled_url:?}\n\
                   if [ \"$left\" = 0 ]; then\n\
                     sleep 300 &\n\
                     echo \"$$ $!\" > {pids:?}.new && mv {pids:?}.new {pids:?}\n\
                     wait\n\
                   fi ;;\n\
                 esac\n\
                 exec git \"$@\"\n"
            ),
        );
        git(&repo.checkout, &["config", "protocol.ext.allow", "always"]);
        let url = format!("ext::{} %S", transport.display());
        git(&repo.checkout, &["config", "remote.origin.pushurl", &url]);
        Self { _tmp: tmp, git: shim, stalled_url, stalled, pids, services }
    }

    fn stall(&self, read: StalledRead) {
        self.stall_after(read, 0);
    }

    /// Answers `answered` more connections, then stalls.
    fn stall_after(&self, read: StalledRead, answered: usize) {
        let _ = std::fs::remove_file(&self.pids);
        let marker = match read {
            StalledRead::Url => &self.stalled_url,
            StalledRead::Remote => &self.stalled,
        };
        std::fs::write(marker, answered.to_string()).unwrap();
    }

    fn answer(&self) {
        let _ = std::fs::remove_file(&self.stalled_url);
        let _ = std::fs::remove_file(&self.stalled);
    }

    /// The stalled program and the process it started, once a query reached it.
    fn stalled_pids(&self) -> Option<Vec<i32>> {
        let pids = std::fs::read_to_string(&self.pids).ok()?;
        Some(pids.split_whitespace().map(|p| p.parse().unwrap()).collect())
    }

    /// How many pushes were started, whether or not the remote accepted them.
    fn pushes(&self) -> usize {
        let services = std::fs::read_to_string(&self.services).unwrap_or_default();
        services.lines().filter(|s| s.contains("receive-pack")).count()
    }
}

/// The push destination stops answering while Auto-push asks whether the linked pull
/// request holds a recovered commit. The query ends at its deadline, or at once when
/// the Task is moved. Either way its whole process tree is gone, the Task's owner is
/// released, no push is even started, and the previous release stays blocked. That
/// holds also when the commit is published, because nothing showed it. The control:
/// the same destination answers, and exactly the pinned commit is pushed, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_push_destination_releases_the_task_and_pushes_nothing() {
    use crate::config::fix_attribution_tests::previous_release_reads;
    use crate::worktree::remote_read::TEST_DEADLINE;
    use std::time::Duration;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let no_jj = tmp.path().join("no-such-jj");
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let base = git(&worktree, &["rev-parse", "task-branch"]);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    assert_eq!(plan.held_recovered_commits(), [recovered.clone()]);
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone()).await.unwrap();
    let board = state.storage.tasks_board_files(task.project_id).remove(0);
    let previous_is_blocked = || {
        let tasks = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
        tasks.iter().any(|t| t.id == task.id && t.review_fix_residue.is_some())
    };
    let destination = StallingDestination::install(&repo);

    // `moved`: the Task is moved during the query, under the real deadline.
    // `published`: a person already published the commit.
    // `answered`: how much of the destination answers first. With 0 the Apply's first
    // read stalls. The other counts are its two reads of the branch (each names the
    // destination once, and lists and fetches from it), so the linked head's read stalls.
    for (read, answered, moved, published) in [
        (StalledRead::Url, 0, false, false),
        (StalledRead::Url, 0, true, false),
        (StalledRead::Url, 2, true, false),
        (StalledRead::Remote, 0, false, false),
        (StalledRead::Remote, 0, true, false),
        (StalledRead::Remote, 4, true, false),
        (StalledRead::Remote, 0, false, true),
    ] {
        let case = format!("{read:?} after {answered}, moved: {moved}, published: {published}");
        let mut plan = plan.clone();
        if published {
            let remote = repo.remote.to_str().unwrap();
            git(&worktree, &["push", "-q", remote, "task-branch"]);
            // A fix on top, so that a push is still owed.
            plan = with_item(plan, 2);
            plan.analyzed_head_oid = Some(recovered.clone());
        } else {
            plan.analyzed_head_oid = Some(base.clone());
        }
        destination.stall_after(read, answered);
        let lease = executor
            .try_begin_pr_helper(task.id, crate::queue::PrHelperPurpose::Editing)
            .await
            .unwrap_or_else(|_| panic!("{case}: the Task is free"));
        let cancel_rx = lease.cancel_receiver();
        let apply = test_programs::scope(
            [("jj", no_jj.clone()), ("git", destination.git.clone())],
            address_pr_review_inner(
                task.clone(),
                worktree.to_str().unwrap().to_string(),
                plan,
                AddressPrReviewOptions { auto_push: true, dry_run: false, remake_unproven: false },
                no_progress(),
                cancel_rx,
                crate::review_fix_residue::Ledger::of(&state),
            ),
        );
        let owned = async move {
            let _lease = lease;
            apply.await
        };
        let run = if moved {
            tokio::spawn(owned)
        } else {
            tokio::spawn(TEST_DEADLINE.scope(Duration::from_secs(3), owned))
        };
        wait_until(|| destination.stalled_pids().is_some()).await;
        let pids = destination.stalled_pids().unwrap();
        assert!(executor.pr_helper_owns(task.id), "{case}: the Apply owns the Task");
        if moved {
            let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
            crate::lifecycle::end_active_ownership(running, task.id)
                .await
                .expect("a stalled remote does not keep the Task");
        }
        let (result, after) = tokio::time::timeout(Duration::from_secs(40), run)
            .await
            .unwrap_or_else(|_| panic!("{case}: the stall ends"))
            .unwrap()
            .unwrap();
        assert!(!executor.pr_helper_owns(task.id), "{case}");
        wait_until(|| !pids.iter().any(|&pid| pid_is_alive(pid))).await;
        assert!(!result.pushed && result.push_branch.is_none(), "{case}: {result:?}");
        if moved && answered == 0 {
            let error = result.push_error.as_deref().unwrap_or_default();
            assert!(error.contains("are committed") && error.contains("Publish to PR"), "{case}: {result:?}");
        } else {
            assert!(result.agent_summary.contains("Publish to PR"), "{case}: {result:?}");
        }
        assert_eq!(destination.pushes(), 0, "{case}");
        assert_eq!(after.held_recovered_commits(), [recovered.clone()], "{case}");
        let head = if published { &recovered } else { &base };
        assert_eq!(repo.remote_has_branch("task-branch").as_ref(), Some(head), "{case}");
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, after).await.unwrap();
        assert!(previous_is_blocked(), "{case}");
        destination.answer();
    }

    let mut plan = stored_plan_after_restart(&state, &task).await;
    let pinned = plan.items[1].fix_commit.clone().expect("the second fix is committed");
    plan.analyzed_head_oid = Some(recovered);
    let (result, _) = apply_on_board(&state, &task, plan, &worktree, no_jj, true).await;
    assert!(result.pushed, "{result:?}");
    assert_eq!(destination.pushes(), 1);
    assert_eq!(repo.remote_has_branch("task-branch"), Some(pinned));
}

/// A recovered commit was amended away and nobody published it. The previous release
/// stays blocked, because the Task branch can be put back on the commit while only that
/// release runs, and it would push it. That holds whether or not the push destination
/// answers. The control: once the linked head has the commit, the block ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_the_branch_lost_is_never_left_to_the_previous_release() {
    use crate::config::fix_attribution_tests::previous_release_reads;
    use crate::worktree::remote_read::TEST_DEADLINE;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, false).await;
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();
    let board = state.storage.tasks_board_files(task.project_id).remove(0);
    let previous_refusal = || {
        let tasks = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
        tasks.iter().find(|t| t.id == task.id).unwrap().review_fix_residue_refusal()
    };
    let destination = StallingDestination::install(&repo);

    reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(previous_refusal().unwrap().contains(&recovered));
    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    let lost = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(lost.refusal.is_none() && lost.plan.items[0].fix_commit_off_branch, "{lost:?}");
    assert!(previous_refusal().unwrap().contains(&recovered));

    // The ref returns, and the board is only read by the previous release from here.
    git(&worktree, &["reset", "-q", "--hard", &recovered]);
    assert!(previous_refusal().unwrap().contains(&recovered));

    destination.stall(StalledRead::Remote);
    let deadline = std::time::Duration::from_secs(2);
    let back = TEST_DEADLINE
        .scope(deadline, reconcile_pr_review_fixes_inner(&state, task.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.plan.held_recovered_commits(), [recovered]);
    assert!(previous_refusal().is_some());
    destination.answer();

    git(&worktree, &["push", "-q", repo.remote.to_str().unwrap(), "task-branch"]);
    // An agent may be between its own fetch and its use of `FETCH_HEAD`.
    let fetch_head = worktree.join(git(&worktree, &["rev-parse", "--git-path", "FETCH_HEAD"]));
    std::fs::write(&fetch_head, "of the agent\n").unwrap();
    let released = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert!(released.plan.held_recovered_commits().is_empty(), "{released:?}");
    assert!(previous_refusal().is_none());
    assert_eq!(std::fs::read_to_string(&fetch_head).unwrap(), "of the agent\n");
}

/// `origin` fetches from one repository and pushes to another. Whether a fix is
/// delivered is read where the push goes, also while another process moves the refs
/// that every checkout of the repository shares: each fetch here is followed by a
/// write of the opposite answer to the remote-tracking ref and to `FETCH_HEAD`.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_is_read_at_the_push_destination_not_the_fetch_url_or_a_shared_ref() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let base = git(&worktree, &["rev-parse", "task-branch"]);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let no_jj = tmp.path().join("no-such-jj");
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, false).await;
    let fix = plan.items[0].fix_commit.clone().expect("the fix is committed");
    // A commit on top that is in neither the checkout nor its branch: it has to be fetched.
    let later = {
        let clone = tmp.path().join("clone");
        git(tmp.path(), &["clone", "-q", "-b", "task-branch", worktree.to_str().unwrap(), clone.to_str().unwrap()]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "later"]);
        git(&clone, &["push", "-q", repo.remote.to_str().unwrap(), "HEAD:refs/heads/later"]);
        git(&clone, &["rev-parse", "HEAD"])
    };
    let push_remote = tmp.path().join("push.git");
    git(tmp.path(), &["clone", "-q", "--bare", repo.remote.to_str().unwrap(), push_remote.to_str().unwrap()]);
    git(&worktree, &["push", "-q", repo.remote.to_str().unwrap(), "task-branch"]);
    git(&worktree, &["config", "remote.origin.pushurl", push_remote.to_str().unwrap()]);
    let dir = worktree.to_str().unwrap();
    let fetch_head = worktree.join(git(&worktree, &["rev-parse", "--git-path", "FETCH_HEAD"]));

    // `at_push` is where the push destination has the branch, `at_fetch` where the fetch
    // URL and the shared refs say it is.
    for (at_push, at_fetch, delivered) in
        [(Some(&later), &base, true), (Some(&base), &fix, false), (None, &fix, false)]
    {
        let case = format!("push {at_push:?}, fetch {at_fetch}");
        match at_push {
            Some(oid) => git(&push_remote, &["update-ref", "refs/heads/task-branch", oid]),
            None => git(&push_remote, &["update-ref", "-d", "refs/heads/task-branch"]),
        };
        git(&repo.remote, &["update-ref", "refs/heads/task-branch", at_fetch]);
        git(&worktree, &["update-ref", "refs/remotes/origin/task-branch", at_fetch]);
        std::fs::write(&fetch_head, "of the agent\n").unwrap();
        let (shim, raced) = (tmp.path().join("racing-git"), tmp.path().join("raced"));
        let _ = std::fs::remove_file(&raced);
        write_executable(
            &shim,
            &format!(
                "#!/bin/sh\n\
                 git \"$@\"; status=$?\n\
                 case \" $* \" in *' fetch '*)\n\
                   git update-ref refs/remotes/origin/task-branch {at_fetch}\n\
                   printf '%s\\t\\tother\\n' {at_fetch} > {fetch_head:?}\n\
                   touch {raced:?} ;;\n\
                 esac\n\
                 exit $status\n"
            ),
        );

        let mut read = plan.clone();
        let (settled, missing) = test_programs::scope([("git", shim)], async {
            (
                settle_delivery(dir, &task, &mut read, None, None).await,
                not_on_remote(dir, Some("task-branch"), &plan, vec![0], None).await,
            )
        })
        .await;
        assert_eq!(raced.exists(), at_push.is_some(), "{case}: the other writer ran");
        assert_eq!(settled.remote_tip.as_ref(), at_push, "{case}");
        assert_eq!(settled.indices.contains(&0), delivered, "{case}");
        assert_eq!(read.items[0].fix_uncommitted, !delivered, "{case}");
        assert_eq!(missing.is_empty(), delivered, "{case}");
        assert_eq!(read.items[0].fix_commit.as_ref(), Some(&fix), "{case}: attribution is kept");

        // Without another writer, the read itself leaves both alone.
        std::fs::write(&fetch_head, "of the agent\n").unwrap();
        settle_delivery(dir, &task, &mut plan.clone(), None, None).await;
        assert_eq!(std::fs::read_to_string(&fetch_head).unwrap(), "of the agent\n", "{case}");
        assert_eq!(&git(&worktree, &["rev-parse", "refs/remotes/origin/task-branch"]), at_fetch, "{case}");
    }

    // The push destination holding the fix is still no proof for a pull request whose head,
    // as GitHub names it, is another commit: here the one the fetch URL has.
    git(&push_remote, &["update-ref", "refs/heads/task-branch", &later]);
    git(&repo.remote, &["update-ref", "refs/heads/task-branch", &base]);
    let mut read = plan.clone();
    let elsewhere = read_pull_request_fixes(dir, &task, &mut read, None, None).await;
    assert!(elsewhere.verified.is_empty() && elsewhere.refusal.is_some());
    assert_eq!(read.items[0].fix_uncommitted, plan.items[0].fix_uncommitted);
    std::fs::write(
        claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{later}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();
    let own = read_pull_request_fixes(dir, &task, &mut read, None, None).await;
    assert!(own.verified.contains(&0) && own.refusal.is_none(), "{:?}", own.refusal);
    assert!(!read.items[0].fix_uncommitted);

    // More than one push destination has no single answer, so nothing is proven.
    git(&push_remote, &["update-ref", "refs/heads/task-branch", &fix]);
    git(&worktree, &["config", "--add", "remote.origin.pushurl", repo.remote.to_str().unwrap()]);
    let settled = settle_delivery(dir, &task, &mut plan.clone(), None, None).await;
    assert!(settled.indices.is_empty() && settled.unavailable.is_some());
}

/// The branch is replaced between being listed and being fetched, so the listed commit
/// never arrives. The read proves nothing, rather than answering for what did arrive.
#[tokio::test]
async fn a_push_branch_replaced_while_it_is_read_proves_nothing() {
    let repo = RepoFixture::new();
    let main = git(&repo.checkout, &["rev-parse", "main"]);
    let tmp = tempfile::tempdir().unwrap();
    let clone = tmp.path().join("clone");
    git(tmp.path(), &["clone", "-q", repo.remote.to_str().unwrap(), clone.to_str().unwrap()]);
    git(&clone, &["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
    let listed = git(&clone, &["rev-parse", "HEAD"]);
    git(&clone, &["push", "-q", "origin", "HEAD:refs/heads/task-branch"]);
    let shim = tmp.path().join("git");
    write_executable(
        &shim,
        &format!(
            "#!/bin/sh\n\
             case \" $* \" in *' fetch '*) git --git-dir={:?} update-ref refs/heads/task-branch {main} ;; esac\n\
             exec git \"$@\"\n",
            repo.remote
        ),
    );
    let dir = repo.checkout.to_str().unwrap();

    let read = test_programs::scope([("git", shim)], read_push_branch(dir, Some("task-branch"), None)).await;
    assert!(read.unavailable().is_some_and(|why| why.contains("moved")));
    assert!(read.tip().is_none() && !read.is_absent());
    assert!(!read.contains(&main).await && !read.contains(&listed).await);

    let read = read_push_branch(dir, Some("task-branch"), None).await;
    assert_eq!(read.tip(), Some(main.as_str()), "read again, it answers");
}

/// The dialog's read owns neither the Task nor its checkout. While its query of the
/// remote is stalled, an Apply still starts its editing agent and commits the fix. While
/// an editing agent holds the checkout, the read is answered instead of waiting for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_read_and_an_editing_agent_do_not_block_each_other() {
    use crate::worktree::remote_read::TEST_DEADLINE;
    use std::time::Duration;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone()).await.unwrap();
    let destination = StallingDestination::install(&repo);
    let transport = git(&repo.checkout, &["config", "remote.origin.pushurl"]);
    git(&repo.checkout, &["config", "remote.origin.url", &transport]);

    destination.stall(StalledRead::Remote);
    let read = TEST_DEADLINE
        .scope(Duration::from_secs(120), reconcile_pr_review_fixes_inner(&state, task.id));
    let apply = async {
        wait_until(|| destination.stalled_pids().is_some()).await;
        let stalled = destination.stalled_pids().unwrap();
        // Only the read above stalls; the Apply's own reads are answered.
        destination.answer();
        let applied =
            apply_on_board(&state, &task, with_item(plan.clone(), 2), &worktree, no_jj, false).await;
        assert!(stalled.iter().all(|&pid| pid_is_alive(pid)), "the read is still stalled");
        applied
    };
    tokio::select! {
        read = read => panic!("the stalled read ended first: {read:?}"),
        (result, after) = apply => {
            assert_eq!((claude.runs(), result.failed_ids.as_slice()), (2, &[][..]), "{result:?}");
            assert!(after.items[1].fix_commit.is_some(), "{after:?}");
        }
    }

    let editing = crate::acp::v1::process::reserve_task_resource(
        task.id,
        worktree.to_str().unwrap(),
        crate::acp::v1::process::ResourceAccess::Exclusive,
    )
    .await
    .expect("nothing else holds the checkout");
    let read = TEST_DEADLINE
        .scope(Duration::from_secs(10), reconcile_pr_review_fixes_inner(&state, task.id))
        .await
        .unwrap()
        .unwrap();
    assert!(read.refusal.is_none(), "{read:?}");
    drop(editing);
}

/// Whether an approved commit was rewritten is asked of the commits themselves.
#[tokio::test]
async fn approval_coverage_ignores_a_false_parent() {
    for shown_by in [FalseParent::ReplaceRef, FalseParent::Graft] {
        let repo = RepoFixture::new();
        let commit = |message: &str| {
            git(&repo.checkout, &["commit", "-q", "--allow-empty", "-m", message]);
            git(&repo.checkout, &["rev-parse", "HEAD"])
        };
        let (base, approved, tip) = (commit("base"), commit("approved"), commit("tip"));
        shown_by.show(&repo, &tip, &base);
        assert!(!git(&repo.checkout, &["rev-list", &tip]).contains(&approved), "{shown_by:?}");
        let dir = repo.checkout.to_str().unwrap();
        assert_eq!(commit_is_ancestor_read_only(dir, &approved, &tip).await, Ok(true));
        assert_eq!(commit_is_ancestor_read_only(dir, &tip, &approved).await, Ok(false));
    }
}

/// How this repository shows a commit with another parent than it has.
#[derive(Debug, Clone, Copy)]
enum FalseParent {
    ReplaceRef,
    Graft,
}

impl FalseParent {
    fn show(self, repo: &RepoFixture, commit: &str, parent: &str) {
        match self {
            FalseParent::ReplaceRef => {
                git(&repo.checkout, &["replace", "--graft", commit, parent]);
            }
            FalseParent::Graft => {
                std::fs::create_dir_all(repo.checkout.join(".git/info")).unwrap();
                std::fs::write(
                    repo.checkout.join(".git/info/grafts"),
                    format!("{commit} {parent}\n"),
                )
                .unwrap();
            }
        }
    }
}

/// A replace ref or graft hides a recovered commit from the history above it. A push
/// sends the real commits, so the commit still holds Auto-push back, and it is not taken
/// for one the branch lost. The previous release stays blocked. The control: with the
/// same false history in place, a published commit allows the push of what is above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_false_parent_does_not_hide_a_recovered_commit_from_a_push() {
    use crate::config::fix_attribution_tests::previous_release_reads;

    let _guard = PATH_LOCK.lock().await;
    for shown_by in [FalseParent::ReplaceRef, FalseParent::Graft] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let _claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        git(&worktree, &["push", "-q", "origin", "task-branch"]);
        let base = git(&worktree, &["rev-parse", "task-branch"]);
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let (_, mut plan) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        let recovered = git(&worktree, &["rev-parse", "task-branch"]);
        plan.items[0].fix_commit = None;
        let (_, plan) =
            apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), false).await;
        let newer = git(&worktree, &["rev-parse", "task-branch"]);
        assert_eq!(plan.held_recovered_commits(), [recovered.clone()], "{shown_by:?}");
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
            .await
            .unwrap();

        shown_by.show(&repo, &newer, &base);
        let shown = git(&worktree, &["rev-list", "task-branch"]);
        assert!(!shown.contains(&recovered), "{shown_by:?}: Git itself does not show it");
        let (held, after) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
        assert!(!held.pushed, "{shown_by:?}: {held:?}");
        assert!(held.agent_summary.contains("Publish to PR"), "{shown_by:?}: {held:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), Some(base), "{shown_by:?}");

        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert!(read.refusal.is_none(), "{shown_by:?}: {read:?}");
        assert!(!read.plan.items[0].fix_commit_off_branch, "{shown_by:?}: {read:?}");
        let board = state.storage.tasks_board_files(task.project_id).remove(0);
        let old = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
        assert!(
            old.iter().any(|t| t.id == task.id && t.review_fix_residue.is_some()),
            "{shown_by:?}"
        );

        git(&worktree, &["push", "-q", "origin", &format!("{recovered}:refs/heads/task-branch")]);
        let (result, _) = apply_on_board(&state, &task, after, &worktree, no_jj, true).await;
        assert!(result.pushed, "{shown_by:?}: {result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), Some(newer), "{shown_by:?}");
    }
}

/// A replace ref or graft makes the pull request's head look as if it held a recovered
/// fix commit. The remote has neither: the fix is not verified, its hold stays, and
/// nothing is pushed. The control is the real publication of the same commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_false_history_does_not_make_a_fix_published() {
    let _guard = PATH_LOCK.lock().await;
    for shown_by in [FalseParent::ReplaceRef, FalseParent::Graft] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let _claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        let (_, mut plan) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        let recovered = git(&worktree, &["rev-parse", "task-branch"]);
        plan.items[0].fix_commit = None;
        save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();
        let head = push_an_unrelated_commit(&worktree);
        match shown_by {
            // Its tree is shown as the fix's too.
            FalseParent::ReplaceRef => {
                git(&repo.checkout, &["replace", &head, &recovered]);
            }
            FalseParent::Graft => shown_by.show(&repo, &head, &recovered),
        }

        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert!(read.refusal.is_none(), "{shown_by:?}: {read:?}");
        assert!(read.verified.is_empty(), "{shown_by:?}: {read:?}");
        assert!(read.plan.items[0].fix_uncommitted, "{shown_by:?}: {read:?}");
        assert!(!read.plan.items[0].fix_unproven_on_pr, "{shown_by:?}: {read:?}");
        assert_eq!(read.plan.held_recovered_commits(), [recovered.clone()], "{shown_by:?}");
        let (result, _) =
            apply_on_board(&state, &task, read.plan, &worktree, no_jj, true).await;
        assert!(!result.pushed, "{shown_by:?}: {result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), Some(head), "{shown_by:?}");

        // Git itself leaves objects out of a push over a graft, so the person's push is
        // made without it, and the graft is back when the branch is read.
        let (grafts, aside) = (repo.checkout.join(".git/info/grafts"), tmp.path().join("grafts"));
        let grafted = std::fs::rename(&grafts, &aside).is_ok();
        git(&worktree, &["push", "-q", "-f", "origin", "task-branch"]);
        if grafted {
            std::fs::rename(&aside, &grafts).unwrap();
        }
        let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
        assert_eq!(read.verified.len(), 1, "{shown_by:?}: {read:?}");
        assert!(read.plan.held_recovered_commits().is_empty(), "{shown_by:?}: {read:?}");
    }
}

/// A completed fix is made again and SlashIt stops: while its agent runs, or after it
/// failed. The board still holds the earlier Apply that names the fix as made, and
/// that must not complete it after the restart. The other fix of that Apply stays
/// completed, and why the fix failed and the approval on record are kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_remake_is_not_completed_by_an_earlier_apply_after_a_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let board = state.storage.tasks_board_files(task.project_id).remove(0);
    let while_running = tmp.path().join("board-while-running");
    // Runs 1 and 2 make the fixes; run 3 makes the first one again, and fails.
    let claude = EditingClaude::install(
        &repo.remote,
        &format!("if [ \"$n\" -eq 3 ]; then cp {board:?} {while_running:?}; exit 1; fi"),
    );
    let (_, mut plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), true).await;
    make_unproven_on_pr(&worktree, &mut plan, &[0]);
    let made = plan.items[0].clone();
    assert!(made.fix_may_be_remade() && !plan.items[1].fix_may_be_remade(), "{plan:?}");
    let earlier = plan.last_apply.clone().unwrap();
    assert_eq!(earlier.fixed_ids, [1, 2]);
    state.task.tasks.write().await.get_mut(&task.id).unwrap().human_review.arrivals = 1;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let approvals = state.task.tasks.read().await[&task.id].human_review.clone();

    let (result, _) =
        apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    assert_eq!((claude.runs(), result.failed_ids.as_slice()), (3, &[1][..]), "{result:?}");

    // The plan the Apply returned is never saved: this is the stop.
    let after_failure = std::fs::read(&board).unwrap();
    for (when, content) in
        [("while running", std::fs::read(&while_running).unwrap()), ("after failing", after_failure)]
    {
        std::fs::write(&board, content).unwrap();
        let mut back = stored_plan_after_restart(&state, &task).await;
        let last = back.last_apply.clone().expect("the earlier Apply stays on record");
        assert_eq!(last.agent_summary, earlier.agent_summary, "{when}");
        assert_eq!(last.fixed_ids, [2], "{when}");
        back.backfill_lifecycle_from_last_apply();
        assert!(!back.items[0].fix_done, "{when}: {:?}", back.items[0]);
        assert!(back.items[1].fix_done, "{when}: {:?}", back.items[1]);
        assert_eq!(back.items[0].fix_commit, made.fix_commit, "{when}");
        assert_eq!(back.items[0].fix_effect, made.fix_effect, "{when}");
        assert_eq!(back.items[0].last_error.is_some(), when == "after failing", "{when}");
        let stored = state.storage.load_project_tasks(task.project_id).unwrap();
        assert_eq!(stored[0].human_review, approvals, "{when}");
    }
}

/// Going back means restoring the board and the Git state of the same moment. With
/// both from before the recovered commit, the previous release's board names no hold
/// and needs none: Auto-push publishes the new fix without that commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_of_board_and_git_together_publishes_no_recovered_commit() {
    use crate::config::fix_attribution_tests::previous_release_reads;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan.clone())
        .await
        .unwrap();
    let board = state.storage.tasks_board_files(task.project_id).remove(0);
    let backup = (std::fs::read(&board).unwrap(), git(&worktree, &["rev-parse", "task-branch"]));

    let (_, mut plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let recovered = git(&worktree, &["rev-parse", "task-branch"]);
    plan.items[0].fix_commit = None;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), true).await;
    assert_eq!(plan.held_recovered_commits(), [recovered.clone()]);
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();

    std::fs::write(&board, &backup.0).unwrap();
    git(&worktree, &["reset", "-q", "--hard", &backup.1]);
    let old = previous_release_reads(&std::fs::read_to_string(&board).unwrap()).unwrap();
    let old = old.into_iter().find(|t| t.id == task.id).unwrap();
    assert!(old.review_fix_residue.is_none(), "the previous release is not blocked");
    state.task.tasks.write().await.insert(task.id, old.clone());
    let plan = old.pr_review_plan.clone().unwrap();
    let (result, _) = apply_on_board(&state, &old, plan, &worktree, no_jj, true).await;
    assert!(result.pushed, "{result:?}");
    let pushed = repo.remote_has_branch("task-branch").unwrap();
    let history = git(&worktree, &["rev-list", &pushed]);
    assert!(!history.contains(&recovered), "{history}");
}

/// An instruction is saved while the pull request is being read, and the read
/// finds nothing to record. The plan from before the save is not returned as the
/// current one, and the saved instruction stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_changed_during_a_reconciliation_is_not_answered_with_the_old_one() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    apply_on_board(&state, &task, plan, &worktree, tmp.path().join("no-such-jj"), false).await;
    let settled = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    let again = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(again.plan, settled.plan, "nothing is left to record");

    // The next read of the pull request waits until the plan was changed.
    let real = claude.gh.with_file_name("gh-real");
    std::fs::rename(&claude.gh, &real).unwrap();
    let (reading, go) = (tmp.path().join("reading"), tmp.path().join("go"));
    write_executable(
        &claude.gh,
        &format!(
            "#!/bin/sh\ntouch {reading:?}\nwhile [ ! -f {go:?} ]; do sleep 0.05; done\nexec {real:?} \"$@\"\n"
        ),
    );
    let change = async {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !reading.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pull request is read");
        let mut tasks = state.task.tasks.write().await;
        let stored = tasks.get_mut(&task.id).unwrap().pr_review_plan.as_mut().unwrap();
        stored.items[0].proposed_change_override = Some("saved meanwhile".to_string());
        stored.human_edit_revision += 1;
        let changed = stored.clone();
        drop(tasks);
        std::fs::write(&go, "").unwrap();
        changed
    };
    let (read, changed) = tokio::join!(reconcile_pr_review_fixes_inner(&state, task.id), change);
    let refused = read.expect_err("the plan it read is not current");
    assert!(refused.contains("changed while the pull request was being read"), "{refused}");
    let next = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(next.plan, changed, "the saved instruction stays");
}

/// Edits no commit holds, and a commit that also holds something else, are not
/// attributed; nor is anything while the checkout is on record as unresolved.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_record_is_never_guessed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let dir = worktree.to_str().unwrap();
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) =
        apply_on_board(&state, &task, plan, &worktree, tmp.path().join("no-such-jj"), false).await;
    assert!(plan.items[0].fix_effect.is_some() && plan.items[0].fix_commit.is_none());
    assert!(!adopt_committed_fixes(dir, "task-branch", &mut plan).await.unwrap(), "still uncommitted");

    std::fs::remove_file(hook).unwrap();
    std::fs::write(worktree.join("other.txt"), "someone else's\n").unwrap();
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "mixed"]);
    assert!(!adopt_committed_fixes(dir, "task-branch", &mut plan).await.unwrap(), "the commit holds more");

    git(&worktree, &["rm", "-q", "--cached", "other.txt"]);
    git(&worktree, &["commit", "-q", "--amend", "-m", "exact"]);
    let before = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(before.plan.items[0].fix_commit, None, "the open record comes first");
    assert!(adopt_committed_fixes(dir, "task-branch", &mut plan).await.unwrap());
}

/// The person's Resolve of the Task's record, on a clean checkout.
async fn resolve_record(state: &crate::AppState, task_id: Uuid) {
    let attempt = state.task.tasks.read().await[&task_id]
        .review_fix_residue
        .as_ref()
        .expect("a record to resolve")
        .attempt_id;
    let ledger = crate::review_fix_residue::Ledger::of(state);
    crate::review_fix_residue::resolve(
        &ledger.authority,
        &ledger.tasks,
        &state.project.projects,
        &ledger.storage,
        task_id,
        attempt,
        None,
    )
    .await
    .expect("a clean checkout on the Task branch resolves");
}

/// A fix was made, its commit failed, and the person removed its edits and resolved the
/// record. Apply fails nothing over it: the committed fix beside it is still pushed, the
/// removed one becomes unproven, and it can be made again.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_removed_and_resolved_blocks_no_push_and_can_be_made_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let committed = plan.items[0].fix_commit.clone().expect("the first fix is committed");
    let hook = reject_commits(&repo);
    let (failed, plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj.clone(), false).await;
    assert!(failed.push_error.is_some() && plan.items[1].fix_effect.is_some(), "{failed:?}");
    std::fs::remove_file(hook).unwrap();
    git(&worktree, &["reset", "-q", "--hard"]);
    git(&worktree, &["clean", "-fdq"]);
    resolve_record(&state, task.id).await;
    let runs = claude.runs();

    let options = AddressPrReviewOptions { auto_push: true, dry_run: false, remake_unproven: false };
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (result, plan) = test_programs::scope(
        [("jj", no_jj.clone())],
        address_pr_review_inner(
            task.clone(),
            worktree.to_str().unwrap().to_string(),
            plan,
            options,
            no_progress(),
            cancel_rx,
            crate::review_fix_residue::Ledger::of(&state),
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.push_error, None, "{result:?}");
    assert!(result.pushed && result.agent_summary.contains("Make unconfirmed fixes again"), "{result:?}");
    assert_eq!(claude.runs(), runs, "nothing is made again unasked");
    assert_eq!(repo.remote_has_branch("task-branch"), Some(committed));
    assert!(plan.items[1].fix_may_be_remade() && plan.recovered_commits.is_empty(), "{plan:?}");

    let (again, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, true).await;
    assert_eq!((claude.runs(), again.pushed), (runs + 1, true), "{again:?}");
    assert!(plan.items[1].fix_commit.is_some(), "{plan:?}");
}

/// The person committed a fix together with another edit and resolved the record. The next
/// Apply's commit holds that fix too, but did not bring it: it is not recorded for the
/// fix, and Auto-push does not publish the person's commit under the new one. The same
/// holds while another fix still waits in the checkout, so that it is not clean.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_in_an_earlier_mixed_commit_is_not_credited_to_the_next_one() {
    let _guard = PATH_LOCK.lock().await;
    for another_waits in [false, true] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let _claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let no_jj = tmp.path().join("no-such-jj");
        let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
        if another_waits {
            plan = with_item(plan, 2);
        }
        let hook = reject_commits(&repo);
        let (_, plan) =
            apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
        assert!(plan.items.iter().all(|i| i.fix_effect.is_some() && i.fix_commit.is_none()));
        std::fs::remove_file(hook).unwrap();
        let waiting = worktree.join("review-fix-2.txt");
        let kept = std::fs::read(&waiting).ok();
        assert_eq!(kept.is_some(), another_waits);
        if another_waits {
            std::fs::remove_file(&waiting).unwrap();
        }
        std::fs::write(worktree.join("other.txt"), "the person's\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(&worktree, &["commit", "-q", "-m", "mixed"]);
        let mixed = git(&worktree, &["rev-parse", "HEAD"]);
        resolve_record(&state, task.id).await;
        if let Some(kept) = kept {
            std::fs::write(&waiting, kept).unwrap();
        }

        let mut sent = with_item(plan, 3);
        // Not asked to make the lost fix again: only the new one runs.
        sent.items[0].reply_posted = true;
        let (result, after) = apply_on_board(&state, &task, sent, &worktree, no_jj, true).await;
        let new = after.items.last().unwrap().fix_commit.clone().expect("the new fix is committed");
        assert_eq!(git(&worktree, &["rev-parse", &format!("{new}^")]), mixed, "{another_waits}");
        assert!(
            after.items[0].fix_commit.is_none() && after.items[0].fix_effect.is_none(),
            "{another_waits}: {after:?}"
        );
        if another_waits {
            assert_eq!(after.items[1].fix_commit.as_ref(), Some(&new), "its edits were committed now");
        }
        assert_eq!(after.recovered_commits, [mixed], "{another_waits}");
        assert!(!result.pushed && result.agent_summary.contains("Publish to PR"), "{result:?}");
        assert_eq!(repo.remote_has_branch("task-branch"), None, "{another_waits}");
    }
}

/// A lost commit further back than the search goes is not named, but the branch still
/// holds the fix, so its history stays held. A branch that cannot be searched is an
/// error, not an answer that there is no such commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_the_search_does_not_reach_keeps_its_hold() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let dir = worktree.to_str().unwrap();
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) =
        apply_on_board(&state, &task, plan, &worktree, tmp.path().join("no-such-jj"), false).await;
    plan.items[0].fix_commit = None;
    let lost = plan.clone();
    assert!(adopt_committed_fixes(dir, "no-such-branch", &mut plan).await.is_err());
    assert_eq!(plan, lost);

    for n in 0..50 {
        git(&worktree, &["commit", "-q", "--allow-empty", "-m", &n.to_string()]);
    }
    assert!(!adopt_committed_fixes(dir, "task-branch", &mut plan).await.unwrap());
    assert_eq!(settle_lost_fixes(dir, &mut plan).await.unwrap(), [0]);
    assert_eq!(plan.recovered_commits, [git(&worktree, &["rev-parse", "HEAD"])]);
    assert!(plan.items[0].fix_has_no_provenance(), "{plan:?}");
}

/// The dialog's read holds no process admission, so a shutdown does not wait for the
/// remote. Its write needs one: after admission closed, nothing is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconciliation_writes_nothing_after_admission_closed() {
    use crate::worktree::remote_read::TEST_DEADLINE;
    use std::time::Duration;

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, mut plan) =
        apply_on_board(&state, &task, plan, &worktree, tmp.path().join("no-such-jj"), false).await;
    plan.items[0].fix_commit = None;
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan).await.unwrap();
    let stored = stored_plan_after_restart(&state, &task).await;
    let executor = crate::test_helpers::attach_test_executor(&state);
    let destination = StallingDestination::install(&repo);
    destination.stall(StalledRead::Remote);

    let read = TEST_DEADLINE
        .scope(Duration::from_secs(15), reconcile_pr_review_fixes_inner(&state, task.id));
    let shutdown = async {
        wait_until(|| destination.stalled_pids().is_some()).await;
        let stalled = destination.stalled_pids().unwrap();
        tokio::time::timeout(Duration::from_secs(5), executor.close_admission())
            .await
            .expect("the drain does not wait for the stalled read");
        assert!(stalled.iter().all(|&pid| pid_is_alive(pid)), "the read is still stalled");
    };
    let (read, ()) = tokio::join!(read, shutdown);
    read.expect_err("the write is refused");
    assert_eq!(stored_plan_after_restart(&state, &task).await, stored);
}

/// Two fixes were committed one after the other and both records were lost. The
/// later commit still contains the earlier fix, but each fix is found in the
/// commit that made it, so the one the pull request holds counts as delivered.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_fix_is_found_in_its_own_commit_not_in_a_later_one() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj.clone(), false).await;
    let first = git(&worktree, &["rev-parse", "task-branch"]);
    let (_, mut plan) =
        apply_on_board(&state, &task, with_item(plan, 2), &worktree, no_jj, false).await;
    let second = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(git(&worktree, &["rev-parse", "task-branch~1"]), first, "one commit per fix");
    plan.items.iter_mut().for_each(|i| i.fix_commit = None);
    save_review_plan_on_task(&state.task.tasks, &state.storage, task.id, plan)
        .await
        .unwrap();
    git(&worktree, &["push", "-q", "origin", &format!("{first}:refs/heads/task-branch")]);

    let read = reconcile_pr_review_fixes_inner(&state, task.id).await.unwrap().unwrap();
    assert_eq!(read.refusal, None);
    let commits: Vec<_> = read.plan.items.iter().map(|i| i.fix_commit.as_deref()).collect();
    assert_eq!(commits, [Some(first.as_str()), Some(second.as_str())]);
    let delivered: Vec<_> = read.verified.iter().map(|f| (f.comment_id, f.commit.clone())).collect();
    assert_eq!(delivered, [(Some(1), first)], "only the published fix is delivered");
    assert!(!read.plan.items[0].fix_uncommitted && read.plan.items[1].fix_uncommitted);
}

/// C') the same file, one item's change discarded: the other is
/// proven, the discarded one is not.
#[tokio::test(flavor = "multi_thread")]
async fn discarding_one_of_two_edits_to_a_shared_file_leaves_only_it_unproven() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, _tip) = two_fixes_then(
        "sed -i 's/^one$/ONE/' notes.txt",
        "sed -i 's/^eight$/EIGHT/' notes.txt",
        |w| {
            let t = std::fs::read_to_string(w.join("notes.txt")).unwrap();
            std::fs::write(w.join("notes.txt"), t.replace("EIGHT", "eight")).unwrap();
        },
    )
    .await;
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(plan.items[0].fix_commit.is_some() && plan.items[1].fix_commit.is_none());
}

/// D) a later edit overwrites the line an earlier item changed:
/// that item's effect is gone, so it stays unproven.
#[tokio::test(flavor = "multi_thread")]
async fn an_effect_overwritten_by_an_overlapping_edit_stays_unproven() {
    let _guard = PATH_LOCK.lock().await;
    let (result, plan, tip) = two_fixes_then(
        "sed -i 's/^keep$/from-a/' notes.txt",
        "sed -i 's/^from-a$/from-b/' notes.txt",
        |_| {},
    )
    .await;
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert_eq!(
        plan.items[0].fix_commit, None,
        "A's line no longer exists: {:?}",
        plan.items[0]
    );
    assert_eq!(plan.items[1].fix_commit.as_deref(), Some(tip.as_str()));
}

/// An item left unproven (its change gone, or never made) is not a
/// failure and is not stuck: the next apply makes it again, and
/// meanwhile it blocks neither another item's commit nor its push.
#[tokio::test(flavor = "multi_thread")]
async fn an_unproven_item_blocks_no_other_push_and_is_made_again_by_the_next_apply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_push(&repo);
    // Every second run changes nothing.
    let claude = EditingClaude::install(&repo.remote,
        "if [ \"$n\" -eq 2 ]; then printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"nothing to do\"}'; exit 0; fi",
    );
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    // Item 1 is committed, its push fails.
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    std::fs::remove_file(hook).unwrap();

    // Item 2's agent changes nothing; item 1's commit is still pushed.
    let (second, plan) = apply(&task, with_item(plan, 2), &worktree, no_jj.clone()).await;
    assert!(second.pushed, "{:?}", second.push_error);
    assert_eq!(second.push_error, None);
    assert!(second.failed_ids.is_empty(), "{second:?}");
    assert_eq!(
        second.replies_posted, 0,
        "apply publishes no reply: {second:?}"
    );
    assert!(plan.items[1].fix_commit.is_none() && !plan.items[1].reply_posted);

    // Not stuck: the next apply runs item 2's agent again.
    let runs = claude.runs();
    let (third, _plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(claude.runs(), runs + 1, "the unproven fix is made again");
    assert_eq!(
        third.replies_posted, 0,
        "and delivered this time: {third:?}"
    );
}

/// Deliver one fix (an edit to `notes.txt` and a new file) as commit
/// C1 without replying, let `c2` put a later commit on the remote
/// branch, then ask both Sync and Apply to reply. Returns what each
/// did, and each one's plan.
async fn delivered_then_c2(
    c2: impl FnOnce(&Path, &str),
) -> (usize, PrReviewPlan, usize, PrReviewPlan) {
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    std::fs::write(
        worktree.join("notes.txt"),
        "one\nkeep\nthree\nfour\nfive\nsix\nseven\neight\n",
    )
    .unwrap();
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "notes"]);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let _claude = EditingClaude::install(&repo.remote, "sed -i 's/^one$/ONE/' notes.txt");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let c1 = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(c1.as_str()));
    assert!(
        plan.items[0].fix_effect.is_some(),
        "the effect is kept as evidence once delivered"
    );

    c2(&worktree, &c1);
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "c2"]);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    // GitHub's head is the branch tip just pushed.
    let pushed_tip = git(&worktree, &["rev-parse", "task-branch"]);
    std::fs::write(
        _claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{pushed_tip}\",\"state\":\"OPEN\"}}"),
    )
    .unwrap();

    // The plan comes back from the board file after a restart.
    let mut plan = restarted(&plan);
    attest_delivered_fixes(&mut plan);
    assert!(
        plan.items[0].fix_effect.is_some(),
        "the retained effect is persisted"
    );
    let (synced, _) = sync(&task, &worktree, plan.clone()).await;
    let (_, synced_plan) = sync(&task, &worktree, plan.clone()).await;
    let options = AddressPrReviewOptions { auto_push: true, dry_run: false, remake_unproven: false };
    let (applied, applied_plan) = apply_with(&task, plan, &worktree, no_jj, options).await;
    (
        synced.replied as usize,
        synced_plan,
        applied.replies_posted as usize,
        applied_plan,
    )
}

/// C2 leaves C1's change alone: the old commit is still an ancestor
/// and its change is still in the branch, so the reply is allowed,
/// from Apply and from Sync alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_commit_that_keeps_the_effect_keeps_the_proof() {
    let _guard = PATH_LOCK.lock().await;
    for (label, c2) in [
        (
            "empty",
            Box::new(|_: &Path, _: &str| {}) as Box<dyn FnOnce(&Path, &str)>,
        ),
        (
            "unrelated file",
            Box::new(|w: &Path, _: &str| std::fs::write(w.join("other.txt"), "x\n").unwrap()),
        ),
        (
            "same file, other line",
            Box::new(|w: &Path, _: &str| {
                let t = std::fs::read_to_string(w.join("notes.txt")).unwrap();
                std::fs::write(w.join("notes.txt"), t.replace("eight", "EIGHT")).unwrap();
            }),
        ),
    ] {
        let (synced, _, applied, plan) = delivered_then_c2(c2).await;
        assert_eq!((synced, applied), (1, 0), "{label}");
        assert!(
            !plan.items[0].reply_posted && !plan.items[0].fix_uncommitted,
            "{label}"
        );
    }
}

/// C2 edits only the line beside C1's change, or moves the lines around the change
/// to the other side of the lines below them, rewriting all but one of those. No
/// reply claims the fix, its commit, change and tests stay on record, and
/// Auto-push does not push the older commit again, which the remote would refuse.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_commit_that_makes_the_position_ambiguous_keeps_the_evidence() {
    let _guard = PATH_LOCK.lock().await;
    for c2 in [
        "ONE\nKEEP\nthree\nfour\nfive\nsix\nseven\neight\n",
        "new a\nsix\nnew b\nnew c\nONE\nkeep\nthree\nfour\n",
    ] {
        let (synced, synced_plan, applied, applied_plan) =
            delivered_then_c2(|w, _| std::fs::write(w.join("notes.txt"), c2).unwrap()).await;
        assert_eq!((synced, applied), (0, 0), "{c2}");
        for plan in [&synced_plan, &applied_plan] {
            let item = &plan.items[0];
            assert!(item.fix_commit.is_some() && item.fix_effect.is_some(), "{item:?}");
            assert!(item.fix_test_evidence.is_some() && item.fix_uncommitted, "{item:?}");
        }
        let result = applied_plan.last_apply.as_ref().expect("the Apply is recorded");
        assert!(!result.pushed && result.push_error.is_none(), "{result:?}");
    }
}

/// C2 reverts C1, or rewrites the very line C1 changed: C1 stays an
/// ancestor of the branch but the fix is not in it, so neither Apply
/// nor Sync says it is fixed, and a later Apply makes it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_commit_that_removes_the_effect_ends_the_proof() {
    let _guard = PATH_LOCK.lock().await;
    for (label, c2) in [
        (
            "revert",
            Box::new(|w: &Path, c1: &str| {
                git(w, &["revert", "--no-edit", c1]);
            }) as Box<dyn FnOnce(&Path, &str)>,
        ),
        (
            "overwrite",
            Box::new(|w: &Path, _: &str| {
                let t = std::fs::read_to_string(w.join("notes.txt")).unwrap();
                std::fs::write(w.join("notes.txt"), t.replace("ONE", "UNO")).unwrap();
                std::fs::remove_file(w.join("review-fix-1.txt")).unwrap();
            }),
        ),
        (
            "ambiguous: same line moved",
            Box::new(|w: &Path, _: &str| {
                let t = std::fs::read_to_string(w.join("notes.txt")).unwrap();
                std::fs::write(w.join("notes.txt"), format!("new first line\n{t}")).unwrap();
                std::fs::remove_file(w.join("review-fix-1.txt")).unwrap();
            }),
        ),
    ] {
        let (synced, synced_plan, applied, applied_plan) = delivered_then_c2(c2).await;
        assert_eq!((synced, applied), (0, 0), "{label}");
        for plan in [&synced_plan, &applied_plan] {
            assert!(
                !plan.items[0].reply_posted && plan.items[0].fix_uncommitted,
                "{label}: {:?}",
                plan.items[0]
            );
        }
        assert_eq!(
            applied_plan.items[0].fix_commit, None,
            "{label}: nothing is left to push"
        );
    }
}

/// A delivered fix is reverted on the pull request after the review was last read, so
/// the plan still calls it delivered. The first Apply asked to make unconfirmed fixes
/// again does so. One that is still there is not made again.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_reverted_since_the_last_read_is_made_again_by_the_same_apply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed && !plan.items[0].fix_uncommitted, "{first:?}");
    let (_, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert_eq!(claude.runs(), 1, "it is on the pull request");

    let fix = plan.items[0].fix_commit.clone().unwrap();
    git(&worktree, &["revert", "--no-edit", &fix]);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let mut plan = restarted(&plan);
    assert!(!plan.items[0].fix_may_be_remade(), "the plan does not know yet");
    // The pull request moved on, and the review was analyzed there.
    plan.analyzed_head_oid = Some(git(&worktree, &["rev-parse", "task-branch"]));
    let (again, plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(claude.runs(), 2, "{again:?}");
    assert!(again.pushed, "{again:?}");
    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert!(!plan.items[0].fix_uncommitted, "{plan:?}");
}

/// `fix_commit` itself, with pushing off: of two fixes taken by one
/// commit, the one whose edits were discarded is not credited with it.
#[tokio::test(flavor = "multi_thread")]
async fn fix_commit_is_recorded_only_for_the_item_whose_change_is_in_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_commits(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (_first, plan) = apply_on_board(
        &state,
        &task,
        with_item(plan, 2),
        &worktree,
        no_jj.clone(),
        false,
    )
    .await;
    // Item 2's edits (review-fix-2.txt) are discarded.
    std::fs::remove_file(worktree.join("review-fix-2.txt")).unwrap();
    git(&worktree, &["reset", "-q"]);
    std::fs::remove_file(hook).unwrap();

    let (second, plan) = apply_on_board(&state, &task, plan, &worktree, no_jj, false).await;

    let tip = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(!second.pushed, "{second:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(tip.as_str()));
    assert_eq!(plan.items[1].fix_commit, None, "{:?}", plan.items[1]);
    assert!(plan.items[1].fix_effect.is_none(), "weighed and gone");
}

/// A pull request that is only an external reference on the task
/// is not known to be this branch's own, so the branch's contents
/// prove nothing for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_not_recorded_as_the_branchs_own_gets_no_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);

    let mut unlinked = task.clone();
    unlinked
        .external_refs
        .push(parse_pr_url_to_ref(task.pr_url.as_deref().unwrap()).unwrap());
    unlinked.pr_url = None;
    let (second, plan) = apply(&unlinked, plan, &worktree, no_jj).await;
    assert_eq!(second.replies_posted, 0, "{second:?}");
    let (synced, _plan) = sync(&unlinked, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
}

/// A stale task PR URL must not let the task branch prove a reply:
/// the current own PR for that branch is a different URL.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_pr_with_a_different_current_head_gets_no_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    claude.set_pr_list_url("https://github.com/testorg/testrepo/pull/406");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (result, plan) = apply(&task, plan, &worktree, no_jj).await;

    assert_eq!(
        result.replies_posted, 0,
        "a different PR head cannot prove delivery: {result:?}"
    );
    assert!(!plan.items[0].reply_posted, "{plan:?}");
    assert!(
        plan.items[0].fix_uncommitted,
        "the item remains unproven: {plan:?}"
    );
}

/// A commit amended away locally can never reach the remote. Its
/// evidence is dropped once the remote can be asked, and the next
/// Apply makes the fix again, so the item is not stuck.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_commit_the_branch_no_longer_has_is_made_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_push(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    let recorded = plan.items[0].fix_commit.clone().expect("committed");
    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    assert_ne!(git(&worktree, &["rev-parse", "task-branch"]), recorded);
    std::fs::remove_file(hook).unwrap();

    // The remote has no such branch yet, so it cannot be asked
    // about the commit; the push of the amended branch cannot
    // deliver the recorded one either.
    let options = AddressPrReviewOptions { auto_push: true, dry_run: false, remake_unproven: false };
    let (second, plan) = apply_with(&task, plan, &worktree, no_jj.clone(), options).await;
    assert_eq!(second.replies_posted, 0, "{second:?}");
    assert!(
        plan.items[0].fix_commit.is_none() && plan.items[0].fix_effect.is_none(),
        "{:?}",
        plan.items[0]
    );

    let runs = claude.runs();
    let (third, _plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(claude.runs(), runs + 1, "the fix is made again");
    assert_eq!(third.replies_posted, 0, "{third:?}");
}

/// A remote branch that is definitely absent is different from a
/// remote that cannot be queried. If the local branch has since
/// amended away the recorded commit, the evidence is stale even
/// when this apply is not allowed to push.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_remote_branch_clears_unreachable_fix_provenance_without_a_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_push(&repo);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed, "{first:?}");
    let recorded = plan.items[0].fix_commit.clone().expect("committed");

    git(&worktree, &["commit", "-q", "--amend", "-m", "amended"]);
    assert_ne!(git(&worktree, &["rev-parse", "task-branch"]), recorded);
    let options = AddressPrReviewOptions { auto_push: false, dry_run: false, remake_unproven: false };
    let (second, plan) = apply_with(&task, plan, &worktree, no_jj, options).await;

    assert_eq!(second.replies_posted, 0, "{second:?}");
    assert!(
        plan.items[0].fix_commit.is_none() && plan.items[0].fix_effect.is_none(),
        "{:?}",
        plan.items[0]
    );
    std::fs::remove_file(hook).unwrap();
}

/// The commit is made and the push fails: the commit is recorded
/// but not on the remote, so no reply. A restart does not change
/// that, for Apply (pushing off) or Sync. Once a later apply
/// pushes the recorded commit, the reply is posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_never_reached_the_remote_is_not_proof_across_a_restart() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let hook = reject_push(&repo);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    let commit = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(!first.pushed && first.replies_posted == 0, "{first:?}");
    assert_eq!(plan.items[0].fix_commit.as_deref(), Some(commit.as_str()));

    let plan = restarted(&plan);
    assert_eq!(
        plan.items[0].fix_commit.as_deref(),
        Some(commit.as_str()),
        "provenance is persisted"
    );
    let (synced, plan) = sync(&task, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    let (second, plan) = apply_without_push(&task, plan, &worktree, no_jj.clone()).await;
    assert_eq!(second.replies_posted, 0, "{second:?}");

    std::fs::remove_file(hook).unwrap();
    let (third, plan) = apply(&task, restarted(&plan), &worktree, no_jj).await;
    assert!(third.pushed, "{:?}", third.push_error);
    assert_eq!(third.replies_posted, 0, "{third:?}");
    assert_eq!(
        claude.runs(),
        1,
        "the recorded commit is pushed, the fix is not made again"
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "task-branch"]),
        commit,
        "and not committed again"
    );
    assert!(!plan.items[0].reply_posted && !plan.items[0].fix_uncommitted);
}

/// `origin`'s branch moved to a commit that is not the fix: not
/// proof, whatever else `origin` holds. Neither Apply nor Sync
/// replies, and Sync does not resurrect what Apply refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_unrelated_commit_on_the_remote_branch_is_not_the_fix() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply_without_push(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!first.pushed && first.replies_posted == 0, "{first:?}");
    let unrelated = push_an_unrelated_commit(&worktree);

    let (second, plan) = apply_without_push(&task, plan, &worktree, no_jj).await;
    assert_eq!(second.replies_posted, 0, "{second:?}");
    let (synced, plan) = sync(&task, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(!plan.items[0].reply_posted && plan.items[0].fix_uncommitted);
    assert_eq!(repo.remote_has_branch("task-branch"), Some(unrelated));
}

/// The same change under another commit ID is not the fix: the
/// remote holds a patch-equivalent commit, and that is not proof.
#[tokio::test(flavor = "multi_thread")]
async fn an_identical_change_under_another_commit_is_not_the_fix() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) =
        apply_without_push(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert_eq!(first.replies_posted, 0);
    let fix = git(&worktree, &["rev-parse", "task-branch"]);
    // A different commit with the very same tree and parent.
    let twin = git(
        &worktree,
        &[
            "commit-tree",
            &format!("{fix}^{{tree}}"),
            "-p",
            &format!("{fix}~1"),
            "-m",
            "twin",
        ],
    );
    assert_ne!(twin, fix);
    git(
        &worktree,
        &[
            "push",
            "-q",
            "origin",
            &format!("{twin}:refs/heads/task-branch"),
        ],
    );

    let (synced, _plan) = sync(&task, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
}

/// A force-push that drops the fix's commit from the remote
/// leaves it unproven again: no reply, and the fix is owed its
/// push again. The next apply pushes the same commit and replies.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_push_that_drops_the_fix_makes_it_unproven_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;

    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let commit = git(&worktree, &["rev-parse", "task-branch"]);
    assert!(
        !plan.items[0].fix_uncommitted,
        "delivered while the remote holds it"
    );

    push_an_unrelated_commit(&worktree);
    let (synced, plan) = sync(&task, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(
        plan.items[0].fix_uncommitted,
        "no longer proven: {:?}",
        plan.items[0]
    );

    // The branch diverged, so a plain push is refused and the
    // refusal is reported rather than answered with a reply.
    let (second, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(!second.pushed && second.push_error.is_some(), "{second:?}");
    assert_eq!(second.replies_posted, 0, "{second:?}");

    // Once the user has put the commit back, it is proven again.
    git(
        &worktree,
        &["push", "-q", "--force", "origin", "task-branch"],
    );
    let (third, plan) = apply(&task, plan, &worktree, no_jj).await;
    assert_eq!(third.replies_posted, 0, "{third:?}");
    assert_eq!(repo.remote_has_branch("task-branch"), Some(commit));
    assert!(!plan.items[0].fix_uncommitted);
}

async fn has_work_with_auto_push(
    state: &crate::AppState,
    task_id: Uuid,
    plan: &PrReviewPlan,
) -> Result<bool, String> {
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    apply_has_work(state, task_id, plan, &options, None).await
}

/// The records still say the fix was delivered after a force-push
/// dropped it, so Apply reads the branch before refusing.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_fix_is_owed_a_push_before_the_records_say_so() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);
    assert!(!plan.items[0].needs_apply(true, false, false));
    assert_eq!(has_work_with_auto_push(&state, task.id, &plan).await, Ok(false));

    push_an_unrelated_commit(&worktree);

    assert_eq!(has_work_with_auto_push(&state, task.id, &plan).await, Ok(true));
}

/// A pull request that cannot be looked up, or whose head cannot be
/// confirmed, is not read as "nothing to push".
#[tokio::test(flavor = "multi_thread")]
async fn an_unverified_pull_request_is_not_reported_as_nothing_owed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);

    std::fs::write(
        claude.gh.with_file_name("pr_head.json"),
        format!("{{\"headRefOid\":\"{}\",\"state\":\"OPEN\"}}", "0".repeat(40)),
    )
    .unwrap();
    let refusal = has_work_with_auto_push(&state, task.id, &plan)
        .await
        .expect_err("the head is not the branch tip");
    assert!(refusal.contains("could not check"), "{refusal}");

    write_executable(&claude.gh, "#!/bin/sh\necho offline >&2\nexit 1\n");
    let refusal = has_work_with_auto_push(&state, task.id, &plan)
        .await
        .expect_err("the lookup failed");
    assert!(refusal.contains("offline"), "{refusal}");
}

/// A stop that arrives while Apply reads the remote saves no approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_remote_read_records_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, delivered) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let mut stored = delivered.clone();
    stored.items[0].approved = false;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(stored.clone());

    // The lookup is held until the Apply has been asked to stop.
    let gate = GhGate::install(&claude.gh, "pr list", tmp.path());

    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    let (applied, stopped, ()) = tokio::join!(
        run_pr_apply(&state, task.id, delivered, options, no_progress()),
        async {
            wait_until(|| gate.started.exists()).await;
            crate::lifecycle::end_active_ownership(running, task.id).await
        },
        gate.release_once_stopping(&executor, task.id)
    );
    stopped.expect("the stop ends the Apply");

    let refusal = applied.expect_err("cancelled");
    assert!(refusal.starts_with("Apply was cancelled"), "{refusal}");
    let op = state.pr_applies.get(task.id).expect("kept");
    assert_eq!(op.outcome, Some(crate::pr_apply::PrApplyOutcome::Cancelled));
    assert_eq!(
        state.task.tasks.read().await[&task.id].pr_review_plan,
        Some(stored)
    );
}

/// Holds one kind of `gh` call until the test releases it.
struct GhGate {
    started: PathBuf,
    release: PathBuf,
}

impl GhGate {
    /// Parks the first `call` of the fake `gh` script. It fails rather than
    /// answer when it is not released within a minute.
    fn install(gh: &Path, call: &str, dir: &Path) -> Self {
        let gate = GhGate {
            started: dir.join("gh-started"),
            release: dir.join("gh-release"),
        };
        let park = format!(
            "#!/bin/sh\ncase \"$*\" in *'{call}'*) : > '{started}'; i=0; \
             while [ ! -f '{release}' ]; do [ $i -lt 1200 ] || exit 1; sleep 0.05; i=$((i + 1)); done ;; esac\n",
            started = gate.started.display(),
            release = gate.release.display(),
        );
        let answer = std::fs::read_to_string(gh).unwrap();
        write_executable(gh, &answer.replacen("#!/bin/sh\n", &park, 1));
        gate
    }

    /// Releases the held call once the Task's owner has been asked to stop.
    async fn release_once_stopping(
        &self,
        executor: &crate::queue::executor::TaskExecutor,
        task_id: Uuid,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while executor.task_run(task_id).await.status
                != Some(crate::domain::agent::AgentStatus::Stopping)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the stop was never signalled");
        std::fs::write(&self.release, b"").expect("release the held gh");
    }
}

/// A stop that arrives during the pre-flight of an approval-only Apply is not
/// followed by the write of its approvals.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_before_the_approval_only_save_keeps_the_stored_approvals() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, delivered) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);
    // The pre-flight compares the checkout with what an analysis records of it.
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    let mut delivered = delivered;
    delivered.analyzed_head_oid = Some(facts.tip.clone());
    delivered.analyzed_worktree_oid = Some(facts.tip);
    delivered.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    let mut stored = delivered.clone();
    stored.items[0].approved = false;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(stored.clone());

    // Without Auto-push nothing is read before the pre-flight's `pr view`.
    let gate = GhGate::install(&claude.gh, "pr view", tmp.path());
    let options = AddressPrReviewOptions {
        auto_push: false,
        dry_run: false,
        remake_unproven: false,
    };
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    let (applied, stopped, ()) = tokio::join!(
        run_pr_apply(&state, task.id, delivered, options, no_progress()),
        async {
            wait_until(|| gate.started.exists()).await;
            crate::lifecycle::end_active_ownership(running, task.id).await
        },
        gate.release_once_stopping(&executor, task.id)
    );
    stopped.expect("the stop ends the Apply");

    let refusal = applied.expect_err("cancelled");
    assert_eq!(refusal, "Apply was cancelled: no approval was saved");
    let op = state.pr_applies.get(task.id).expect("kept");
    assert_eq!(op.outcome, Some(crate::pr_apply::PrApplyOutcome::Cancelled));
    assert_eq!(
        state.task.tasks.read().await[&task.id].pr_review_plan,
        Some(stored)
    );
}

/// A remote that never answers the has-work check does not outlive the stop of
/// the Apply that asked it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_a_stalled_has_work_remote_query() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, delivered) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);

    // `git ls-remote` never answers. Its pid is what must be gone afterwards.
    let pid_file = tmp.path().join("ls-remote.pid");
    let real = which::which("git").expect("git");
    write_executable(
        &claude.gh.with_file_name("git"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in *ls-remote*) echo $$ > '{pid}.tmp'; mv '{pid}.tmp' '{pid}'; \
             exec sleep 600 ;; esac\nexec '{real}' \"$@\"\n",
            pid = pid_file.display(),
            real = real.display(),
        ),
    );

    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> = Some(executor.as_ref());
    let (applied, stopped) = tokio::join!(
        run_pr_apply(&state, task.id, delivered, options, no_progress()),
        async {
            wait_until(|| pid_file.exists()).await;
            crate::lifecycle::end_active_ownership(running, task.id).await
        }
    );
    stopped.expect("the stop ends the stalled query");

    let refusal = applied.expect_err("cancelled");
    assert!(refusal.starts_with("Apply was cancelled"), "{refusal}");
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .expect("kill -0");
    assert!(!alive.status.success(), "the remote query is still running");
}

/// A dialog reopened after a later save is not answered with the older plan the
/// finished Apply saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_apply_is_answered_with_the_plan_stored_now() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let run = state.pr_applies.begin(task.id, false, &plan).expect("begin");
    let completed = crate::pr_apply::PrApplyOutcome::Completed;
    run.finish(completed, None, None, true);

    let mut later = plan;
    later.items[0].proposed_change_override = Some("rename it instead".to_string());
    later.human_edit_revision += 1;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(later.clone());

    let answered = followed_apply(&state, task.id, None).await.expect("kept");
    assert_eq!(answered.plan, Some(later));
}

/// Linking and refreshing a pull request write state after ending the Task's
/// owner. Neither ends an Apply.
#[tokio::test(flavor = "multi_thread")]
async fn linking_or_refreshing_a_pull_request_does_not_end_an_apply() {
    use tauri::Manager;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let (task, _plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let lease = executor
        .try_begin_pr_apply(task.id, crate::queue::PrHelperPurpose::Editing)
        .await
        .expect("admitted");
    let cancelled = lease.cancel_receiver();
    let url = task.pr_url.clone().unwrap();

    match link_pr_to_task(&state, task.id, &url).await {
        Err(PrLinkFailure::NotRecorded(why)) => {
            assert!(why.contains(crate::queue::APPLY_OWNS_TASK), "{why}")
        }
        _ => panic!("the link must be refused"),
    }
    let app = tauri::test::mock_app();
    app.manage(state);
    let refusal = refresh_task_pr_state(GuiMutation::untracked(), app.state(), task.id.to_string())
        .await
        .expect_err("the refresh must be refused");
    assert!(refusal.contains(crate::queue::APPLY_OWNS_TASK), "{refusal}");
    assert!(!*cancelled.borrow(), "the Apply was not asked to end");
}

/// When the remote cannot be asked, nothing is proven and the
/// result says so; a cached tracking ref is not a fallback.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_remote_proves_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert!(first.pushed, "{:?}", first.push_error);

    git(
        &worktree,
        &["remote", "set-url", "origin", "/nonexistent/remote.git"],
    );
    let (second, plan) = apply_without_push(&task, plan, &worktree, no_jj).await;

    assert_eq!(second.replies_posted, 0, "{second:?}");
    let error = second.push_error.as_deref().unwrap_or_default();
    assert!(error.contains("could not be confirmed"), "{error:?}");
    assert!(
        plan.items[0].fix_commit.is_some() && plan.items[0].fix_effect.is_some(),
        "a remote that cannot be asked loses no evidence: {:?}",
        plan.items[0]
    );
    let (synced, _plan) = sync(&task, &worktree, plan).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
}

/// #109 and #96 answer different questions. With the comment's
/// text exactly as it was fixed (#109 says handled) but the fix's
/// commit not on the remote, no reply is posted.
#[tokio::test(flavor = "multi_thread")]
async fn unchanged_comment_text_with_an_undelivered_fix_gets_no_reply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let text = comment(1);
    plan.comments = vec![text.clone()];

    let (first, plan) = apply_without_push(&task, plan, &worktree, no_jj).await;
    assert_eq!(first.fixed_ids, vec![1]);
    let next = reanalyze(&plan, vec![text]);
    assert!(
        next.items[0].fix_done,
        "#109: the same text is already handled"
    );
    assert_eq!(
        next.items[0].fix_commit, plan.items[0].fix_commit,
        "the commit follows the fix"
    );

    let (synced, next) = sync(&task, &worktree, next).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");
    assert!(!next.items[0].reply_posted);
}

/// The other direction: the old fix was delivered and answered,
/// then the comment changed. #109 reprocesses it on its own, the
/// old commit proves nothing for the new text, and the new fix
/// gets its own commit and reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_comment_needs_its_own_commit_even_when_the_old_one_was_delivered() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let no_jj = tmp.path().join("no-such-jj");
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let text_a = PrReviewComment {
        body: "use a slice here".to_string(),
        ..comment(1)
    };
    plan.comments = vec![text_a.clone()];

    let (first, applied) = apply(&task, plan, &worktree, no_jj.clone()).await;
    assert_eq!(first.replies_posted, 0, "{first:?}");
    let old_commit = applied.items[0].fix_commit.clone().expect("recorded");

    let text_b = PrReviewComment {
        body: "use an iterator here instead".to_string(),
        ..text_a
    };
    let next = reanalyze(&applied, vec![text_b]);
    assert!(
        !next.items[0].fix_done && !next.items[0].reply_posted,
        "{:?}",
        next.items[0]
    );
    assert_eq!(
        next.items[0].fix_commit, None,
        "the old commit does not carry the new text's fix"
    );
    let (synced, next) = sync(&task, &worktree, next).await;
    assert_eq!((synced.replied, synced.fix_pending), (0, 1), "{synced:?}");

    let (second, next) = apply(&task, next, &worktree, no_jj).await;
    assert_eq!(claude.runs(), 2, "the new wording is fixed afresh");
    assert_eq!(second.replies_posted, 0, "{second:?}");
    let new_commit = next.items[0].fix_commit.clone().expect("recorded");
    assert_ne!(new_commit, old_commit);
    assert_eq!(repo.remote_has_branch("task-branch"), Some(new_commit));
}

/// An agent that changes nothing on an item a legacy plan called
/// fixed leaves it unproven: no reply, and one rerun per apply,
/// not a loop inside one.
#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_fix_the_agent_cannot_reproduce_stays_unproven() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "-u", "origin", "task-branch"]);
    let claude = EditingClaude::install_changing_nothing(&repo.remote);
    let (state, tmp) = build_test_state().await;
    let (task, mut plan) = task_with_one_fix(&state, &repo, &worktree).await;
    plan.items[0].fix_done = true;

    let (result, plan) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

    assert_eq!(claude.runs(), 1);
    assert_eq!(result.replies_posted, 0, "{result:?}");
    assert!(
        plan.items[0].fix_commit.is_none() && !plan.items[0].reply_posted,
        "{:?}",
        plan.items[0]
    );
    assert!(
        plan.items[0].fix_uncommitted,
        "unproven, still owed: {:?}",
        plan.items[0]
    );
}

/// A fake `gh` for the PR side-effect ownership tests. `pr list`
/// answers `list_before_create` until a `pr create` has finished,
/// and the created PR after that; `pr view` answers `view_json`.
/// With `park_create`, `pr create` announces itself and then
/// waits for [`Self::release`] before it answers -- a PR-creation
/// flow held in the middle of its externally visible side
/// effects, for as long as the test needs.
struct ParkingGh {
    _tmp: tempfile::TempDir,
    log: PathBuf,
    parked: PathBuf,
    release: PathBuf,
    saved_path: Option<String>,
}

impl ParkingGh {
    fn install(
        pr_url: &str,
        list_before_create: &str,
        view_json: &str,
        park_create: bool,
    ) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let log = tmp.path().join("gh.log");
        let parked = tmp.path().join("parked");
        let release = tmp.path().join("release");
        let created = tmp.path().join("created");
        let before = tmp.path().join("before.json");
        let after = tmp.path().join("after.json");
        let view = tmp.path().join("view.json");
        std::fs::write(&before, list_before_create).unwrap();
        std::fs::write(&after, format!(r#"[{{"url":"{pr_url}","headRefName":"task-branch","isCrossRepository":false}}]"#)).unwrap();
        std::fs::write(&view, view_json).unwrap();

        let park = if park_create {
            format!(
                "touch {parked:?}; i=0; while [ ! -f {release:?} ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i + 1)); done;",
                parked = parked,
                release = release,
            )
        } else {
            String::new()
        };
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {log:?}; done\nprintf '%s\\n' '---END-ARGS---' >> {log:?}\ncase \"$*\" in\n  *'pr list'*) if [ -f {created:?} ]; then cat {after:?}; else cat {before:?}; fi ;;\n  *'pr create'*) {park} touch {created:?}; printf '%s' {pr_url:?} ;;\n  *'pr view'*) cat {view:?} ;;\n  *) printf '{{}}' ;;\nesac\n",
            log = log,
            created = created,
            after = after,
            before = before,
            view = view,
            park = park,
            pr_url = pr_url,
        );
        write_executable(&bin_dir.join("gh"), &script);

        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin_dir.display(), p),
            None => bin_dir.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe {
            std::env::set_var("PATH", new_path);
        }

        ParkingGh {
            _tmp: tmp,
            log,
            parked,
            release,
            saved_path,
        }
    }

    fn is_parked(&self) -> bool {
        self.parked.exists()
    }

    fn release(&self) {
        std::fs::write(&self.release, b"").expect("release the parked gh");
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for ParkingGh {
    fn drop(&mut self) {
        // Never leave a parked `gh` waiting behind a failed test.
        let _ = std::fs::write(&self.release, b"");
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// While a PR-creation flow is between its push and its durable
/// link -- parked inside `gh pr create` here -- the task stays
/// owned by that flow: execution sees it as running, a PR helper
/// is refused, and a second PR operation for the same task is
/// refused without pushing or calling `gh pr create` again. Once
/// the flow links its PR, the task is free again.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_operation_keeps_the_task_owned_until_its_pull_request_is_linked() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let pr_url = "https://github.com/testorg/testrepo/pull/610";
    let gh = ParkingGh::install(pr_url, "[]", r#"{"state":"OPEN"}"#, true);

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let state = Arc::new(state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    let first_state = state.clone();
    let first =
        tokio::spawn(async move { create_pr_inner(&first_state, &task_id.to_string()).await });
    wait_until(|| gh.is_parked()).await;
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "setup: the flow is past its push and inside gh pr create"
    );

    assert!(
        executor.is_task_running(task_id).await,
        "execution must see the task as owned while its PR is being opened"
    );
    assert_eq!(
        expect_refusal(
            executor
                .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
                .await
        ),
        crate::queue::PrHelperRefusal::TaskAlreadyOwned,
        "a PR helper must not start while the PR operation owns the task"
    );
    let second = create_pr_inner(&state, &task_id.to_string()).await;
    let second_err = second.expect_err("a second PR operation must be refused, not overlap");
    assert!(
        second_err.contains("already in progress"),
        "the refusal must say why: {second_err}"
    );
    assert_eq!(
        gh.read_log().matches("pr\ncreate").count(),
        1,
        "the refused operation must not reach gh pr create: {}",
        gh.read_log()
    );

    gh.release();
    let url = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("the released operation must finish")
        .expect("the operation task must not panic")
        .expect("the first operation opens and links its PR");
    assert_eq!(url, pr_url);
    {
        let tasks = state.task.tasks.read().await;
        let task = tasks.get(&task_id).unwrap();
        assert_eq!(task.status, TaskStatus::PrCreated);
        assert_eq!(task.pr_url.as_deref(), Some(pr_url));
    }
    assert!(
        !executor.is_task_running(task_id).await,
        "the reservation must be gone once the PR is linked"
    );
    drop(
        executor
            .try_begin_pr_helper(task_id, crate::queue::PrHelperPurpose::Editing)
            .await
            .expect("a PR helper may start once the PR operation has settled"),
    );
}

/// A lifecycle transition that arrives while a PR operation is
/// inside a `gh` call it cannot interrupt is bounded, and
/// refuses truthfully rather than waiting for the network. The
/// operation it asked to end stops at its next step boundary: the
/// PR it had already opened is reported, not linked, and asking
/// again rediscovers that same PR instead of opening a second.
#[tokio::test(flavor = "multi_thread")]
async fn a_transition_during_a_pr_operation_is_bounded_and_the_retry_finds_the_same_pr() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let pr_url = "https://github.com/testorg/testrepo/pull/611";
    let gh = ParkingGh::install(pr_url, "[]", r#"{"state":"OPEN"}"#, true);

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let state = Arc::new(state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    let first_state = state.clone();
    let first =
        tokio::spawn(async move { create_pr_inner(&first_state, &task_id.to_string()).await });
    wait_until(|| gh.is_parked()).await;

    // The same lease-then-end every status-changing front door
    // performs.
    let started = std::time::Instant::now();
    let refused = {
        let _lease =
            state.task_lifecycle_locks.acquire(task_id).await.expect(
                "the PR operation does not hold the lifecycle lease while it waits on gh",
            );
        let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
            Some(executor.as_ref());
        crate::lifecycle::end_active_ownership(running, task_id).await
    };
    let waited = started.elapsed();
    let reason = refused.expect_err("an operation inside gh cannot be ended on the spot");
    assert!(
        reason.contains("still finishing up"),
        "the refusal must be actionable: {reason}"
    );
    assert!(
        waited < std::time::Duration::from_secs(13),
        "the transition must be bounded by the shutdown window, not by gh: {waited:?}"
    );

    gh.release();
    let first_err = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("the released operation must finish")
        .expect("the operation task must not panic")
        .expect_err("an operation asked to end does not go on to link its PR");
    assert!(
        first_err.contains(pr_url),
        "the PR it had already opened must be named so it can be found again: {first_err}"
    );
    {
        let tasks = state.task.tasks.read().await;
        let task = tasks.get(&task_id).unwrap();
        assert_eq!(task.status, TaskStatus::InProgress, "nothing was linked");
        assert!(task.pr_url.is_none(), "nothing was linked");
    }
    assert!(
        !executor.is_task_running(task_id).await,
        "the ended operation let go"
    );

    let retry = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect("asking again rediscovers the PR and links it");
    assert_eq!(retry, pr_url);
    assert_eq!(
        gh.read_log().matches("pr\ncreate").count(),
        1,
        "the retry must find the existing PR, not open a second: {}",
        gh.read_log()
    );
    let tasks = state.task.tasks.read().await;
    assert_eq!(tasks.get(&task_id).unwrap().status, TaskStatus::PrCreated);
}

/// The flow's own reservation is retired inside the link, under
/// the lease the link takes, so it is never mistaken for another
/// owner: a PR found already merged still finishes the task,
/// rather than the terminalization refusing because "something"
/// -- the linking flow itself -- is attached.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_operation_that_finds_its_pr_merged_is_held_without_an_approval() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let tip = git(&repo.checkout, &["rev-parse", "task-branch"]);
    let pr_url = "https://github.com/testorg/testrepo/pull/612";
    let gh = ParkingGh::install(
        pr_url,
        &format!(
            r#"[{{"url":"{pr_url}","headRefName":"task-branch","isCrossRepository":false}}]"#
        ),
        &format!(
            r#"{{"state":"MERGED","headRefOid":"{tip}","mergeCommit":{{"oid":"0123456789abcdef0123456789abcdef01234567"}}}}"#
        ),
        false,
    );

    let (state, _tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::InProgress,
    )
    .await;

    let url = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        create_pr_inner(&state, &task_id.to_string()),
    )
    .await
    .expect("linking must not wait on the flow's own reservation")
    .expect("an existing merged PR is linked");
    assert_eq!(url, pr_url);
    assert_eq!(gh.read_log().matches("pr\ncreate").count(), 0);

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    // Rule D: nothing was approved, so the merge is held, not completed.
    assert_eq!(task.status, TaskStatus::InProgress);
    assert_eq!(task.pr_url.as_deref(), Some(pr_url));
    assert!(
        task.error_message
            .as_deref()
            .unwrap_or_default()
            .contains("no approval"),
        "{:?}",
        task.error_message
    );
    drop(tasks);
    assert!(!executor.is_task_running(task_id).await);
}

/// With Auto-push on and the fix already delivered, an approval-only Apply
/// leaves the approvals to its final save, which a stop can still withdraw.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_only_apply_with_auto_push_saves_nothing_before_the_end() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    let (first, delivered) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(first.pushed, "{:?}", first.push_error);
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    let mut delivered = delivered;
    delivered.analyzed_head_oid = Some(facts.tip.clone());
    delivered.analyzed_worktree_oid = Some(facts.tip);
    delivered.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    let mut stored = delivered.clone();
    stored.items[0].approved = false;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan = Some(stored);

    let approved_at_the_end = std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink: ProgressSink = {
        let (tasks, seen, id) = (state.task.tasks.clone(), approved_at_the_end.clone(), task.id);
        std::sync::Arc::new(move |event: PrReviewProgress| {
            if event.kind == "all_done" {
                let tasks = tasks.try_read().expect("unlocked");
                let plan = tasks[&id].pr_review_plan.as_ref().expect("stored");
                *seen.lock().unwrap() = Some(plan.items[0].approved);
            }
        })
    };
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    run_pr_apply(&state, task.id, delivered, options, sink)
        .await
        .expect("the approval is saved");

    assert_eq!(*approved_at_the_end.lock().unwrap(), Some(false), "nothing was saved early");
    let tasks = state.task.tasks.read().await;
    assert!(tasks[&task.id].pr_review_plan.as_ref().unwrap().items[0].approved);
}

/// A last save that fails does not hide the commit and push already made.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_final_save_keeps_the_result_of_a_pushed_apply() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    let mut plan = plan;
    plan.analyzed_head_oid = Some(facts.tip.clone());
    plan.analyzed_worktree_oid = Some(facts.tip);
    plan.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan = Some(plan.clone());

    let fault = std::sync::Arc::new(std::sync::Mutex::new(None));
    let sink: ProgressSink = {
        let fault = fault.clone();
        std::sync::Arc::new(move |event: PrReviewProgress| {
            if event.kind == "all_done" {
                *fault.lock().unwrap() = Some(slashit_durable_fs::fault::fail_every(
                    slashit_durable_fs::Stage::Replace,
                    std::io::ErrorKind::Other,
                ));
            }
        })
    };
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };
    let applied = run_pr_apply(&state, task.id, plan, options, sink).await;
    fault.lock().unwrap().take();

    let applied = applied.expect("the result is kept");
    assert!(applied.result.pushed, "{:?}", applied.result);
    assert_eq!(applied.outcome, crate::pr_apply::PrApplyOutcome::Partial);
    let error = applied.outcome_error.unwrap_or_default();
    assert!(error.contains("Failed to save the PR review plan"), "{error}");
    let op = state.pr_applies.get(task.id).expect("kept");
    assert_eq!(op.outcome, Some(crate::pr_apply::PrApplyOutcome::Partial));
    assert!(op.result.is_some_and(|r| r.pushed));
}

/// A cancelled Apply says whether its fixes were published, and why not.
#[test]
fn a_cancelled_apply_says_what_was_published() {
    let mut result = PrReviewApplyResult {
        applied_at: chrono::Utc::now(),
        agent_summary: String::new(),
        fixed_ids: vec![1],
        skipped_ids: Vec::new(),
        pushed: true,
        push_branch: Some("task-branch".to_string()),
        replies_posted: 0,
        reply_errors: Vec::new(),
        dry_run: false,
        failed_ids: Vec::new(),
        fix_errors: Vec::new(),
        push_error: None,
        push_unconfirmed: false,
        push_held: None,
        auto_reply: Some(false),
    };
    let cancelled = crate::pr_apply::PrApplyOutcome::Cancelled;
    let said = apply_outcome_detail(cancelled, &result, None).unwrap();
    assert!(said.contains("task-branch was pushed"), "{said}");

    result.pushed = false;
    result.push_branch = None;
    result.push_error = Some("the remote refused".to_string());
    let said = apply_outcome_detail(cancelled, &result, None).unwrap();
    assert!(said.contains("Nothing was pushed") && said.contains("the remote refused"), "{said}");
}

/// Changing an instruction clears its approval. The checkpoint does not put the
/// approval given for the old instruction back, so a stop before the final save
/// does not leave the changed one approved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_after_the_checkpoint_does_not_approve_a_changed_instruction() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, tmp) = build_test_state().await;
    let executor = attach_test_executor(&state);
    let (mut task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
    // Awaiting Human Review, the fix is committed and its push held: nothing is
    // left to do, but the commit is still owed a push, so a checkpoint is saved.
    task.status = TaskStatus::HumanReview;
    state.task.tasks.write().await.get_mut(&task.id).unwrap().status = TaskStatus::HumanReview;
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let head = git(&worktree, &["rev-parse", "HEAD"]);
    let (first, committed) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;
    assert!(!first.pushed && first.push_error.is_none(), "{first:?}");
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    let mut stored = committed;
    stored.analyzed_head_oid = Some(head);
    stored.analyzed_worktree_oid = Some(facts.tip);
    stored.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    // A second fix, approved and not made yet: a made one's instruction is fixed.
    let mut comment = stored.comments[0].clone();
    comment.id = Some(stored.comments[0].id.unwrap() + 1);
    let item = PrReviewItem {
        comment_id: comment.id,
        approved: true,
        fix_done: false,
        fix_uncommitted: false,
        fix_commit: None,
        fix_effect: None,
        fix_test_evidence: None,
        last_agent_summary: None,
        ..stored.items[0].clone()
    };
    stored.comments.push(comment);
    stored.items.push(item);
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan =
        Some(stored.clone());
    let mut sent = stored;
    sent.items[1].proposed_change_override = Some("do it differently".to_string());
    sent.items[1].approved = false;

    // Holds the Apply between its checkpoint and its final save.
    let gate = std::sync::Arc::new(GhGate {
        started: tmp.path().join("all-done"),
        release: tmp.path().join("all-done-release"),
    });
    let sink: ProgressSink = {
        let gate = gate.clone();
        std::sync::Arc::new(move |event: PrReviewProgress| {
            if event.kind == "all_done" {
                std::fs::write(&gate.started, b"").unwrap();
                tokio::task::block_in_place(|| {
                    for _ in 0..1200 {
                        if gate.release.exists() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                });
            }
        })
    };
    let stopper = tokio::spawn({
        let (executor, gate, id) = (executor.clone(), gate.clone(), task.id);
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(60), async {
                while !gate.started.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the Apply reached its end");
            let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
                Some(executor.as_ref());
            let (stopped, ()) = tokio::join!(
                crate::lifecycle::end_active_ownership(running, id),
                gate.release_once_stopping(&executor, id)
            );
            stopped.expect("the stop ends the Apply");
        }
    });
    let options = AddressPrReviewOptions {
        auto_push: true,
        dry_run: false,
        remake_unproven: false,
    };

    run_pr_apply(&state, task.id, sent, options, sink)
        .await
        .expect_err("stopped before the final save");
    stopper.await.unwrap();

    let tasks = state.task.tasks.read().await;
    let item = &tasks[&task.id].pr_review_plan.as_ref().unwrap().items[1];
    assert_eq!(
        item.proposed_change_override.as_deref(),
        Some("do it differently"),
        "the checkpoint was written"
    );
    assert!(!item.approved, "the old approval is not restored");
}

/// A push that succeeded but could not be tracked is not reported as "nothing
/// was pushed"; one the remote rejected is.
#[tokio::test(flavor = "multi_thread")]
async fn apply_tells_an_unconfirmed_push_from_a_refused_one() {
    let _guard = PATH_LOCK.lock().await;
    for refused in [false, true] {
        let repo = RepoFixture::new();
        let worktree = task_checkout_for_review(&repo, false);
        let claude = EditingClaude::install(&repo.remote, "");
        let (state, tmp) = build_test_state().await;
        let (task, plan) = task_with_one_fix(&state, &repo, &worktree).await;
        if refused {
            write_executable(&repo.remote.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n");
        } else {
            let real = which::which("git").expect("git");
            write_executable(
                &claude.gh.with_file_name("git"),
                &format!(
                    "#!/bin/sh\ncase \"$*\" in *'config branch.task-branch.remote'*) exit 1 ;; esac\n\
                     exec '{}' \"$@\"\n",
                    real.display()
                ),
            );
        }

        let (result, _) = apply(&task, plan, &worktree, tmp.path().join("no-such-jj")).await;

        assert!(!result.pushed && result.push_error.is_some(), "{result:?}");
        assert_eq!(result.push_unconfirmed, !refused, "{result:?}");
        let ended = apply_outcome(false, Some(&result));
        let said = apply_outcome_detail(ended, &result, None).unwrap();
        assert_eq!(said.contains("could not be confirmed. Check the branch"), !refused, "{said}");
        let cancelled = crate::pr_apply::PrApplyOutcome::Cancelled;
        let said = apply_outcome_detail(cancelled, &result, None).unwrap();
        assert_eq!(said.contains("Nothing was pushed."), refused, "{said}");
        assert_eq!(said.contains("could not be confirmed. Check the branch"), !refused, "{said}");
    }
}

/// An analyzed plan of three fixes, none approved, for a branch that is on the
/// remote, with the provenance an analysis records of it now.
async fn analyzed_task(
    state: &crate::AppState,
    repo: &RepoFixture,
    worktree: &Path,
) -> (Task, PrReviewPlan) {
    let (task, mut plan) = task_with_one_fix(state, repo, worktree).await;
    for id in [2, 3] {
        let mut comment = plan.comments[0].clone();
        comment.id = Some(id);
        plan.comments.push(comment);
        plan = with_item(plan, id);
    }
    for item in &mut plan.items {
        item.approved = false;
    }
    let facts = worktree_state_facts(worktree.to_str().unwrap(), "task-branch")
        .await
        .unwrap();
    plan.analyzed_head_oid = repo.remote_has_branch("task-branch");
    plan.analyzed_worktree_oid = Some(facts.tip);
    plan.analyzed_worktree_fingerprint = Some(facts.fingerprint);
    state.task.tasks.write().await.get_mut(&task.id).unwrap().pr_review_plan = Some(plan.clone());
    (task, plan)
}

/// Approves the fix of `approve` on the stored plan and runs the Apply, as the
/// dialog does after reading the plan back.
async fn approve_and_apply(
    state: &crate::AppState,
    task_id: Uuid,
    approve: usize,
    auto_push: bool,
) -> Result<PrApplyResponse, String> {
    let mut plan = state.task.tasks.read().await[&task_id]
        .pr_review_plan
        .clone()
        .expect("a stored plan");
    plan.items[approve].approved = true;
    let options = AddressPrReviewOptions {
        auto_push,
        dry_run: false,
        remake_unproven: false,
    };
    run_pr_apply(state, task_id, plan, options, no_progress()).await
}

/// A person's commit that was on the branch before the Apply is not published
/// with an ordinary fix made on top of it.
#[tokio::test(flavor = "multi_thread")]
async fn auto_push_does_not_publish_a_commit_no_fix_made() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let published = repo.remote_has_branch("task-branch");
    std::fs::write(worktree.join("unrelated.txt"), "not for publication\n").unwrap();
    git(&worktree, &["add", "unrelated.txt"]);
    git(&worktree, &["commit", "-q", "-m", "unrelated"]);
    let unrelated = git(&worktree, &["rev-parse", "HEAD"]);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let (task, _) = analyzed_task(&state, &repo, &worktree).await;

    let applied = approve_and_apply(&state, task.id, 0, true).await.expect("applied");

    assert!(!applied.result.pushed, "{applied:?}");
    let held = applied.result.push_held.expect("held");
    assert!(held.contains(short_oid(&unrelated)), "{held}");
    assert_eq!(repo.remote_has_branch("task-branch"), published);
}

/// The commits and pushes of an Apply do not make its own analysis stale: it
/// can be applied again, without the provenance being recorded anew.
#[tokio::test(flavor = "multi_thread")]
async fn an_apply_can_follow_one_that_committed_or_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let _claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let (task, _) = analyzed_task(&state, &repo, &worktree).await;

    let first = approve_and_apply(&state, task.id, 0, false).await.expect("commits");
    assert!(first.result.failed_ids.is_empty() && !first.result.pushed, "{first:?}");
    let second = approve_and_apply(&state, task.id, 1, true).await.expect("pushes");
    assert!(second.result.pushed, "{second:?}");
    let third = approve_and_apply(&state, task.id, 2, true).await.expect("pushes again");
    assert!(third.result.pushed, "{third:?}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        Some(git(&worktree, &["rev-parse", "task-branch"]))
    );
}

/// A refused commit leaves the fix's edit in the checkout, and applying again
/// commits it. An edit no fix made still refuses the Apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_commit_can_be_retried_by_applying_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let worktree = task_checkout_for_review(&repo, false);
    git(&worktree, &["push", "-q", "origin", "task-branch"]);
    let claude = EditingClaude::install(&repo.remote, "");
    let (state, _tmp) = build_test_state().await;
    let _executor = attach_test_executor(&state);
    let (task, _) = analyzed_task(&state, &repo, &worktree).await;
    let hook = reject_commits(&repo);
    let first = approve_and_apply(&state, task.id, 0, false).await.expect("reports");
    assert!(first.result.push_error.is_some(), "{first:?}");
    std::fs::remove_file(hook).unwrap();

    std::fs::write(worktree.join("leftover.txt"), "someone else's\n").unwrap();
    let refusal = approve_and_apply(&state, task.id, 0, false).await.expect_err("foreign edit");
    assert!(refusal.contains("content is not what"), "{refusal}");
    std::fs::remove_file(worktree.join("leftover.txt")).unwrap();

    let second = approve_and_apply(&state, task.id, 0, false).await.expect("commits");
    assert!(second.result.push_error.is_none(), "{second:?}");
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
    assert_eq!(claude.runs(), 1, "the fix is not made again");
}
