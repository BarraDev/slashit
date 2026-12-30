use super::*;
use crate::domain::task::{QaSignoff, QaStatus};
use crate::test_helpers::create_test_task_full;

async fn test_state() -> (tempfile::TempDir, crate::AppState) {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("runtime"),
    ));
    let (state, _report) = crate::app_core::build_state_with_paths(paths)
        .await
        .expect("state should build under a fresh tempdir");
    (tmp, state)
}

const DESCRIPTION: &str = "Count the words in a file.\n\nKeep the CLI flags unchanged.";

/// A task a run has just carried into Human Review, with an AI review.
/// Its project's repository holds the task's branch at a readable commit,
/// so an approval has a commit to record and a commit to check against.
async fn seed_in_review(state: &crate::AppState, tmp: &tempfile::TempDir) -> (Uuid, Uuid) {
    let (repo, project_id, _base) = repo_and_project(state, tmp).await;
    git(&repo, &["branch", "task-under-review"]);
    let mut task = create_test_task_full("under review", project_id, TaskStatus::HumanReview, 0);
    task.description = Some(DESCRIPTION.to_string());
    task.branch_name = Some("task-under-review".to_string());
    task.worktree_path = Some("/tmp/checkout-under-review".to_string());
    task.overall_progress = 90;
    task.qa_signoff = Some(QaSignoff {
        status: QaStatus::Approved,
        issues_found: Vec::new(),
        timestamp: chrono::Utc::now(),
        session_id: Uuid::new_v4(),
    });
    task.human_review.record_arrival();
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
    (project_id, task_id)
}

fn on_disk(state: &crate::AppState, project_id: Uuid, task_id: Uuid) -> Task {
    state
        .storage
        .load_project_tasks(project_id)
        .expect("read the board back")
        .into_iter()
        .find(|t| t.id == task_id)
        .expect("the task is on disk")
}

/// What the executor does when a run carries the task back into Human
/// Review, for tests that do not run one.
async fn arrive_again(state: &crate::AppState, task_id: Uuid) {
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        let t = staged.get_mut(&task_id).unwrap();
        t.status = TaskStatus::HumanReview;
        t.human_review.record_arrival();
        let arrival = t.human_review.arrivals;
        t.record_activity(crate::domain::task::ActivityKind::ReadyForReview { arrival });
    };
    crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend).await.unwrap();
}

/// Runs the executor's poller until the Task reaches `wanted` or fails.
/// The poller is what starts a queued Task and sends a finished run to
/// review, so nothing here sets the status by hand. A Task that is still
/// running is left alone between passes.
#[cfg(unix)]
async fn poll_until(state: &crate::AppState, task_id: Uuid, wanted: TaskStatus) -> Task {
    let executor = state.executor.get().expect("an executor is attached").clone();
    for _ in 0..400 {
        let task = state.task.tasks.read().await[&task_id].clone();
        if task.status == wanted || task.status == TaskStatus::Error {
            return task;
        }
        if task.status != TaskStatus::InProgress {
            executor.poll_once_for_test().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the Task did not reach {wanted:?}");
}

/// A request for changes that waits on a removal's lease can only proceed
/// after the removal has committed `removed_at`, so it must refuse and
/// leave the Task and its review record as they were.
#[tokio::test]
async fn a_request_for_changes_waiting_on_a_removal_is_refused_and_writes_nothing() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;
    let before = state.task.tasks.read().await[&task_id].clone();
    let removal = state
        .task_lifecycle_locks
        .acquire(task_id)
        .await
        .expect("the removal takes the lease");

    let removal_side = async {
        tokio::task::yield_now().await;
        state.project.projects.write().await.get_mut(&project_id).expect("the Project").removed_at =
            Some(chrono::Utc::now());
        drop(removal);
    };
    let (_, outcome) =
        tokio::join!(removal_side, request_changes(&state, task_id, "Also count lines."));

    assert_eq!(
        outcome.expect_err("the request must be refused"),
        crate::domain::project::PROJECT_REMOVED_REFUSAL
    );
    let after = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(after.status, before.status);
    assert_eq!(
        format!("{:?}", after.human_review),
        format!("{:?}", before.human_review),
        "a refused request leaves the review record exactly as found"
    );
}

/// Two review cycles, then an approval whose pull request fails twice:
/// the timeline read from the task file shows each decision once, in
/// order, and the failed deliveries as failures, never as approvals.
#[tokio::test]
async fn review_cycles_and_delivery_retries_read_truthfully_on_the_timeline() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;

    request_changes(&state, task_id, "Also count lines.").await.expect("first request");
    arrive_again(&state, task_id).await;
    request_changes(&state, task_id, "And bytes.").await.expect("second request");
    arrive_again(&state, task_id).await;
    approve_shown(&state, task_id, false).await.expect("approved");
    approve_shown(&state, task_id, false).await.expect("approving again changes nothing");
    record_pr_failure(&state, task_id, "gh: HTTP 422".to_string()).await;
    record_pr_failure(&state, task_id, "gh: HTTP 422".to_string()).await;

    let task = on_disk(&state, project_id, task_id);
    let timeline = task_timeline(&task);
    assert_eq!(
        timeline,
        [
            "Task created",
            "You requested changes: Also count lines.",
            "Ready for your review",
            "You requested changes: And bytes.",
            "Ready for your review",
            "You approved the changes",
            "Pull request not created: gh: HTTP 422",
            "Pull request not created: gh: HTTP 422",
        ]
    );
    assert!(task.needs_you(false).is_some(), "current state still comes from the record");
}

/// The timeline the drawer shows, one line per row, from the record.
fn task_timeline(task: &Task) -> Vec<String> {
    let decisions = task.human_review.entries.iter().map(|e| slashit_activity::Decision {
        sequence: e.sequence,
        at: e.decided_at,
        approved: e.decision == HumanReviewDecision::Approved,
        feedback: e.feedback.as_deref(),
    });
    slashit_activity::timeline(task.created_at, decisions, &task.activity)
        .iter()
        .map(|item| match item.detail() {
            Some(detail) => format!("{}: {detail}", item.title()),
            None => item.title(),
        })
        .collect()
}

#[tokio::test]
async fn requesting_changes_records_the_feedback_apart_from_the_description_and_requeues() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;

    let task = request_changes(&state, task_id, "  Also count lines.\n").await.expect("recorded");

    assert_eq!(task.status, TaskStatus::Queue);
    assert_eq!(task.description.as_deref(), Some(DESCRIPTION), "the description is untouched");
    assert_eq!(task.human_review.pending_feedback(), vec!["Also count lines."]);
    let entry = task.human_review.entries.last().unwrap();
    assert_eq!(entry.decision, HumanReviewDecision::ChangesRequested);
    assert_eq!((entry.sequence, entry.arrival), (1, 1));
    assert!(task.qa_signoff.is_none(), "the old AI review is about the changes sent back");
    assert_eq!(task.overall_progress, 0, "the execution state is reset for the rerun");
    assert_eq!(task.branch_name.as_deref(), Some("task-under-review"), "the branch is kept");
    assert!(task.worktree_path.is_some(), "the checkout is kept for the next run");

    let persisted = on_disk(&state, project_id, task_id);
    assert_eq!(persisted.status, TaskStatus::Queue);
    assert_eq!(persisted.description.as_deref(), Some(DESCRIPTION));
    assert_eq!(persisted.human_review, task.human_review);

    // The next run's prompt carries it.
    let prompt = crate::queue::prompt::build_task_prompt(&persisted, None);
    assert!(prompt.contains("Also count lines."));
}

/// A Manual run sent back with changes is run again by the executor. Both
/// runs are real Worker runs that the poller starts and routes; neither
/// is a shortcut. Each one reaches Human Review with no reviewer. The
/// second run gets its own record, numbered 2 and in Manual mode, and the
/// run-1 record is not reused.
#[cfg(unix)]
#[tokio::test]
async fn changes_requested_on_a_manual_run_are_run_again_as_a_second_manual_run() {
    use crate::domain::task::{ActivityKind, ReviewMode};
    use std::path::Path;

    let (tmp, state) = test_state().await;
    let (_repo, project_id, _base) = repo_and_project(&state, &tmp).await;
    let mut task = create_test_task_full("count words", project_id, TaskStatus::Queue, 0);
    task.description = Some(DESCRIPTION.to_string());
    task.review_mode = ReviewMode::Manual;
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
    crate::test_helpers::attach_test_executor(&state);

    // The fake Worker writes a number that changes on every run, so the
    // second run makes a real commit. Any reviewer would be a second
    // `claude` launch, and the launch count below would show it.
    let counter = tmp.path().join("worker-runs");
    let agent = crate::test_helpers::FakeProgram::install(
        "claude",
        &format!(
            "cat >/dev/null; n=$(cat {counter:?} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {counter:?}; \
             printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-worker\",\"permissionMode\":\"auto\"}}'; \
             printf 'run %s\\n' $n > agent_work.txt; \
             printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\"}}'"
        ),
    )
    .await;

    // Run 1: the poller starts the Task, and the poller sends the finished
    // Manual run to Human Review.
    let first = poll_until(&state, task_id, TaskStatus::HumanReview).await;
    assert_eq!(first.status, TaskStatus::HumanReview, "{:?}", first.error_message);
    assert!(first.qa_signoff.is_none(), "no AI verdict is invented");
    let first_handoff = first.worker_handoff.clone().expect("run 1 has its record");
    assert_eq!(first_handoff.run, Some(1));
    assert_eq!(first_handoff.review_mode, ReviewMode::Manual);
    assert!(!first_handoff.review_mode_unproven);
    assert_eq!(agent.launches("claude"), 1, "one coding run and no reviewer");

    // A person asks for changes. The Task goes back to Queue with its
    // feedback, and its checkout and branch are kept.
    let queued = request_changes(&state, task_id, "Also count lines.")
        .await
        .expect("changes requested");
    assert_eq!(queued.status, TaskStatus::Queue);

    // Run 2: the poller starts it again through the same executor path.
    let second = poll_until(&state, task_id, TaskStatus::HumanReview).await;
    assert_eq!(second.status, TaskStatus::HumanReview, "{:?}", second.error_message);
    assert!(second.qa_signoff.is_none(), "no AI verdict is invented");
    let handoff = second.worker_handoff.clone().expect("run 2 has its own record");
    assert_eq!(handoff.run, Some(2), "the record is numbered as the second run");
    assert_eq!(handoff.review_mode, ReviewMode::Manual, "Manual is fixed at run 2's start");
    assert!(!handoff.review_mode_unproven, "the record is proven, not rebuilt");
    assert_ne!(
        handoff.start_head, first_handoff.start_head,
        "a new record, started from the commit run 1 made"
    );
    assert_eq!(agent.launches("claude"), 2, "two coding runs, and still no reviewer");
    assert!(second.activity.iter().any(|e| matches!(e.kind, ActivityKind::RunStarted { run: 2, .. })));
    assert!(
        !second.activity.iter().any(|e| matches!(e.kind, ActivityKind::AiReviewStarted { .. })),
        "no AI review ran on either run"
    );
    let skipped: Vec<u32> = second
        .activity
        .iter()
        .filter_map(|e| match e.kind {
            ActivityKind::AiReviewSkipped { review, .. } => Some(review),
            _ => None,
        })
        .collect();
    assert_eq!(skipped, [1, 2], "each Manual run records its skipped AI review once");
    let checkout = second.worktree_path.clone().expect("the checkout is kept");
    assert_eq!(git(Path::new(&checkout), &["show", "HEAD:agent_work.txt"]), "run 2");

    // The records survive a reload from the board on disk.
    let persisted = on_disk(&state, project_id, task_id);
    assert_eq!(persisted.status, TaskStatus::HumanReview);
    assert_eq!(persisted.review_mode, ReviewMode::Manual);
    let persisted_handoff = persisted.worker_handoff.expect("run 2's record is durable");
    assert_eq!(persisted_handoff.run, Some(2));
    assert_eq!(persisted_handoff.review_mode, ReviewMode::Manual);
    assert_eq!(persisted_handoff.start_head, handoff.start_head);
    assert_eq!(persisted.human_review.entries.len(), 1, "one change request was recorded");
}

/// Changes cannot be requested while an earlier cleanup of the Task's
/// checkout is unfinished: the Task would enter Queue with that work still
/// pending. Nothing is recorded, and the Task stays in Human Review.
#[tokio::test]
async fn changes_cannot_be_requested_while_a_cleanup_is_unfinished() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;
    let mut task = on_disk(&state, project_id, task_id);
    task.cleanup_in_flight = true;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
    let before = on_disk(&state, project_id, task_id);
    let executor = crate::test_helpers::attach_test_executor(&state);
    let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

    let Err(refusal) = request_changes(&state, task_id, "Also count lines.").await else {
        panic!("a Task with unfinished cleanup must not be queued by a review decision");
    };

    assert!(refusal.contains("cleanup"), "{refusal}");
    assert!(
        !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
        "a request that will be refused must not end the owner"
    );
    let after = on_disk(&state, project_id, task_id);
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(after.human_review.entries.len(), before.human_review.entries.len());
    assert!(after.human_review.pending_feedback().is_empty(), "no feedback is recorded");
    assert_eq!(state.task.tasks.read().await[&task_id].status, TaskStatus::HumanReview);
}

/// Requesting changes is a decision, not new work, so it is recorded on
/// a critically low disk. The rerun it asks for is new coding work, and
/// waits in Queue like any other until space returns.
#[tokio::test]
async fn changes_can_be_requested_on_a_critical_disk_and_the_rerun_waits() {
    use crate::domain::storage_usage::GIB;
    use tauri::Manager;
    let disk = crate::test_helpers::FakeDisk::with_available(10 * GIB);
    let (tmp, mut state) = test_state().await;
    state.start_guard = disk.guard();
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;
    // The reviewed run's provider has exited: its lease is there and shows no group.
    let lease_path = crate::queue::task_provider_lease_path(&state.storage, task_id);
    std::fs::create_dir_all(lease_path.parent().unwrap()).unwrap();
    std::fs::write(&lease_path, b"").unwrap();

    let task = request_changes(&state, task_id, "Also count lines.").await.expect("recorded while paused");
    assert_eq!(task.status, TaskStatus::Queue);
    assert_eq!(on_disk(&state, project_id, task_id).status, TaskStatus::Queue);

    crate::test_helpers::attach_test_executor(&state);
    let app = tauri::test::mock_app();
    app.manage(state);
    let waiting = crate::commands::queue::promote_next_task(GuiMutation::untracked(), app.state()).await;
    assert!(waiting.as_ref().is_err_and(|m| m.starts_with("New work paused")), "{waiting:?}");
    let state: tauri::State<'_, crate::AppState> = app.state();
    assert_eq!(on_disk(&state, project_id, task_id).status, TaskStatus::Queue);

    disk.set_available(300 * GIB);
    let promoted = crate::commands::queue::promote_next_task(GuiMutation::untracked(), app.state()).await.expect("promoted");
    assert_eq!(promoted, Some(task_id.to_string()));
}

#[tokio::test]
async fn blank_feedback_is_refused_and_nothing_changes() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;
    let before = on_disk(&state, project_id, task_id);

    for blank in ["", "   ", "\n\t"] {
        let refused = request_changes(&state, task_id, blank).await.expect_err("blank");
        assert!(refused.contains("Describe the changes"), "{refused}");
    }
    let too_long = "x".repeat(MAX_FEEDBACK_CHARS + 1);
    assert!(request_changes(&state, task_id, &too_long).await.is_err());

    let after = on_disk(&state, project_id, task_id);
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(after.human_review, before.human_review);
}

#[tokio::test]
async fn approved_changes_cannot_also_be_sent_back_and_vice_versa() {
    let (tmp, state) = test_state().await;
    let (_project_id, approved) = seed_in_review(&state, &tmp).await;
    approve_shown(&state, approved, false).await.expect("approved");
    let refused = request_changes(&state, approved, "change it").await.expect_err("approved");
    assert!(refused.contains("already approved"), "{refused}");
    let task = current(&state, approved).await.unwrap();
    assert_eq!(task.status, TaskStatus::HumanReview);
    assert_eq!(task.human_review.entries.len(), 1);

    let (_project_id, sent_back) = seed_in_review(&state, &tmp).await;
    request_changes(&state, sent_back, "change it").await.expect("recorded");
    let refused = approve_shown(&state, sent_back, false).await.expect_err("queued now");
    assert!(refused.contains("Human Review"), "{refused}");
}

/// Sending approved changes back to work retires the approval, through
/// every front door that does it, so a manual move back into Human
/// Review cannot open a pull request for commits nobody reviewed.
#[tokio::test]
async fn an_approval_does_not_survive_the_task_going_back_to_work() {
    use tauri::Manager;
    let (tmp, state) = test_state().await;
    let (_p, moved) = seed_in_review(&state, &tmp).await;
    let (_p, queued) = seed_in_review(&state, &tmp).await;
    approve_shown(&state, moved, false).await.expect("approved");
    approve_shown(&state, queued, false).await.expect("approved");
    let app = tauri::test::mock_app();
    app.manage(state);

    for status in [TaskStatus::Queue, TaskStatus::HumanReview] {
        crate::commands::task::update_task_status(GuiMutation::untracked(), app.state(), moved.to_string(), status, None)
            .await
            .expect("moved");
    }
    crate::commands::queue::add_to_queue(GuiMutation::untracked(), app.state(), queued.to_string()).await.expect("queued");
    crate::commands::task::update_task_status(GuiMutation::untracked(), app.state(), queued.to_string(), TaskStatus::HumanReview, None)
        .await
        .expect("moved back");

    let state: tauri::State<'_, crate::AppState> = app.state();
    for id in [moved, queued] {
        let task = current(&state, id).await.unwrap();
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert!(!task.human_review.is_approved(), "the approval was of other changes");
        assert!(task.human_review.current_decision().is_none());
        assert_eq!(task.human_review.entries.len(), 1, "the history keeps it");
        assert!(retry_delivery(&state, id).await.is_err());
        let refused = crate::commands::pr::create_pr_for_approved_task(&state, id)
            .await
            .expect_err("not approved any more");
        assert!(refused.contains("no longer"), "{refused}");
    }
}

#[tokio::test]
async fn changes_already_requested_in_this_review_cannot_also_be_approved() {
    let (tmp, state) = test_state().await;
    let (_p, task_id) = seed_in_review(&state, &tmp).await;
    request_changes(&state, task_id, "fix it").await.expect("recorded");
    // Put back in Human Review without a run, as a manual move would.
    state.task.tasks.write().await.get_mut(&task_id).unwrap().status = TaskStatus::HumanReview;
    let refused = approve_shown(&state, task_id, false).await.expect_err("changes were requested");
    assert!(refused.contains("already requested"), "{refused}");
}

/// A task that comes back from the rerun is a new review: nothing is
/// decided yet, and the history keeps the earlier request.
#[tokio::test]
async fn a_later_review_starts_undecided_and_keeps_the_earlier_feedback() {
    let (tmp, state) = test_state().await;
    let (_project_id, task_id) = seed_in_review(&state, &tmp).await;
    request_changes(&state, task_id, "first round of feedback").await.expect("recorded");

    // What the executor does when the rerun reaches Human Review.
    {
        let mut tasks = state.task.tasks.write().await;
        let t = tasks.get_mut(&task_id).unwrap();
        t.status = TaskStatus::HumanReview;
        t.human_review.record_arrival();
    }

    let task = current(&state, task_id).await.unwrap();
    assert!(task.human_review.current_decision().is_none());
    assert!(task.human_review.pending_feedback().is_empty());
    assert_eq!(task.human_review.arrivals, 2);

    request_changes(&state, task_id, "second round").await.expect("recorded");
    let task = current(&state, task_id).await.unwrap();
    let history: Vec<_> = task
        .human_review
        .entries
        .iter()
        .map(|e| (e.sequence, e.arrival, e.feedback.clone().unwrap()))
        .collect();
    assert_eq!(
        history,
        vec![
            (1, 1, "first round of feedback".to_string()),
            (2, 2, "second round".to_string()),
        ]
    );
    assert_eq!(task.human_review.pending_feedback(), vec!["second round"]);
    assert_eq!(task.description.as_deref(), Some(DESCRIPTION));
}

// ---- Completing approved changes locally ----

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// jj with a fixed identity, for the commits these tests make with jj.
fn jj(dir: &std::path::Path, args: &[&str]) -> String {
    let mut all = vec!["--config", "user.name=Test", "--config", "user.email=test@example.com"];
    all.extend_from_slice(args);
    let out = std::process::Command::new("jj")
        .args(&all)
        .current_dir(dir)
        .output()
        .expect("run jj");
    assert!(out.status.success(), "jj {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The commit `refs/heads/<branch>` names in the backing Git directory of
/// a jj workspace, if it is there at all.
fn git_ref_at(git_dir: &std::path::Path, branch: &str, cwd: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["for-each-ref", "--format=%(objectname)", &format!("refs/heads/{branch}")])
        .current_dir(cwd)
        .output()
        .expect("for-each-ref");
    let listed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!listed.is_empty()).then_some(listed)
}

/// A project whose repository has no remote, a Task Checkout of its own
/// with committed work, and a task in Human Review that owns both.
struct Local {
    _tmp: tempfile::TempDir,
    state: crate::AppState,
    repo: std::path::PathBuf,
    project_id: Uuid,
    task_id: Uuid,
    branch: String,
    worktree: std::path::PathBuf,
}

/// A repository on `main` with one commit and no remote, and a project
/// that uses it with a local branch as its base.
async fn repo_and_project(
    state: &crate::AppState,
    tmp: &tempfile::TempDir,
) -> (std::path::PathBuf, Uuid, crate::domain::project::ProjectBase) {
    // A directory of its own, so one test can seed several projects.
    let repo = tmp.path().join(format!("repo-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    // Repository-local identity: the executor's commits read it, and the
    // test environment has no global configuration.
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let repository_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    state.repository.repositories.write().await.insert(
        repository_id,
        crate::domain::Repository {
            id: repository_id,
            local_path: repo.to_str().unwrap().to_string(),
            remote_url: None,
            remote_type: None,
            created_at: chrono::Utc::now(),
        },
    );
    let base = crate::domain::project::ProjectBase::LocalBranch { branch: "main".to_string() };
    state.project.projects.write().await.insert(
        project_id,
        crate::domain::Project {
            id: project_id,
            name: "no remote".to_string(),
            repository_id: Some(repository_id),
            scope: crate::domain::project::ProjectScope::Standalone,
            state_location: crate::config::paths::StateLocation::External,
            base: Some(base.clone()),
            base_sync: Default::default(),
            lifecycle_commands: Default::default(),
            agent_type: crate::domain::AgentType::ClaudeCode,
            agent_config: crate::domain::AgentConfig {
                agent_type: crate::domain::AgentType::ClaudeCode,
                command: "claude".to_string(),
                args: Vec::new(),
                env: HashMap::new(),
                model: None,
                api_key: None,
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            removed_at: None,
            pr_review_defaults: Default::default(),
            coordinator_model: None,
        },
    );
    (repo, project_id, base)
}

async fn local_project() -> Local {
    let (tmp, state) = test_state().await;
    let (repo, project_id, base) = repo_and_project(&state, &tmp).await;

    let branch = "task-local-done".to_string();
    let (info, _) = state
        .worktree_manager
        .create_or_adopt(repo.to_str().unwrap(), &branch, Some(&base), crate::domain::BaseSync::Local)
        .await
        .expect("a Task Checkout");
    let worktree = std::path::PathBuf::from(&info.path);
    git(&worktree, &["config", "user.email", "test@example.com"]);
    git(&worktree, &["config", "user.name", "Test"]);
    std::fs::write(worktree.join("work.txt"), "work\n").unwrap();
    git(&worktree, &["add", "."]);
    git(&worktree, &["commit", "-q", "-m", "task work"]);

    let mut task = create_test_task_full("finish locally", project_id, TaskStatus::HumanReview, 0);
    task.branch_name = Some(branch.clone());
    task.worktree_path = Some(info.path.clone());
    task.base_commit = Some(git(&repo, &["rev-parse", "main"]));
    task.overall_progress = 90;
    task.human_review.record_arrival();
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
    Local { _tmp: tmp, state, repo, project_id, task_id, branch, worktree }
}

impl Local {
    fn on_disk(&self) -> Task {
        on_disk(&self.state, self.project_id, self.task_id)
    }
    async fn approve(&self) {
        approve_shown(&self.state, self.task_id, false).await.expect("approved");
    }
    async fn complete(&self) -> Result<Task, String> {
        complete_locally(&self.state, self.task_id, false).await
    }
    fn branch_exists(&self) -> bool {
        std::process::Command::new("git")
            .args(["rev-parse", "--verify", "-q", &format!("refs/heads/{}", self.branch)])
            .current_dir(&self.repo)
            .output()
            .unwrap()
            .status
            .success()
    }
    /// Everything about the task and its checkout that a refusal must
    /// leave exactly as it found it.
    async fn untouched(&self) {
        let task = current(&self.state, self.task_id).await.unwrap();
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert!(!task.completed_locally());
        assert_eq!(task.overall_progress, 90, "a refusal does not touch progress");
        assert!(task.worktree_path.is_some());
        assert!(self.worktree.join("work.txt").exists(), "the checkout is still there");
        assert!(self.branch_exists());
        let disk = self.on_disk();
        assert_eq!(disk.status, TaskStatus::HumanReview);
        assert_eq!(disk.overall_progress, 90);
        assert!(!disk.completed_locally());
    }
}

const PUBLISHED_URL: &str = "https://github.com/BarraDev/example/pull/1";

/// A Task in PR Created that delivered its current approval, on disk.
async fn published_project() -> Local {
    let local = local_project().await;
    local.approve().await;
    let task_id = local.task_id;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        let t = staged.get_mut(&task_id).unwrap();
        t.pr_url = Some(PUBLISHED_URL.to_string());
        t.human_review.pr_error = Some("an earlier delivery failed".to_string());
        t.qa_signoff = Some(QaSignoff {
            status: QaStatus::Approved,
            issues_found: Vec::new(),
            timestamp: chrono::Utc::now(),
            session_id: Uuid::new_v4(),
        });
        let from = t.status.clone();
        t.status = TaskStatus::PrCreated;
        t.record_move(&from);
    };
    crate::lifecycle::record(&local.state.task.tasks, &local.state.storage, task_id, &amend)
        .await
        .unwrap();
    local
}

async fn edit(local: &Local, change: impl Fn(&mut Task) + Send + Sync) {
    let task_id = local.task_id;
    let amend = move |staged: &mut HashMap<Uuid, Task>| change(staged.get_mut(&task_id).unwrap());
    crate::lifecycle::record(&local.state.task.tasks, &local.state.storage, task_id, &amend)
        .await
        .unwrap();
}

fn as_value(task: &Task) -> serde_json::Value {
    serde_json::to_value(task).unwrap()
}

/// Moves back to Human Review by the command, the status move and the drag,
/// and asserts each is refused with `why` and changes nothing.
async fn every_reopen_refuses(local: Local, why: &str) -> Local {
    use tauri::Manager;
    let before = as_value(&local.on_disk());
    let in_memory = as_value(&current(&local.state, local.task_id).await.unwrap());
    let (task_id, project_id) = (local.task_id, local.project_id);

    let refused = reopen_review(&local.state, task_id).await.expect_err("command");
    assert!(refused.contains(why), "{refused}");
    let refused = crate::commands::task::set_task_status(&local.state, task_id, TaskStatus::HumanReview, None)
        .await
        .expect_err("status move");
    assert!(refused.contains(why), "{refused}");

    let Local { _tmp, state, repo, branch, worktree, .. } = local;
    let app = tauri::test::mock_app();
    app.manage(state);
    let refused = crate::commands::task::reorder_task(
        GuiMutation::untracked(), app.state(), task_id.to_string(), Some(TaskStatus::HumanReview), 0, None, None,
    )
    .await
    .expect_err("drag");
    assert!(refused.contains(why), "{refused}");

    let state = app.state::<crate::AppState>().inner();
    assert_eq!(as_value(&on_disk(state, project_id, task_id)), before, "nothing was written");
    assert_eq!(as_value(&current(state, task_id).await.unwrap()), in_memory);
    // The same state, for further cases.
    let state = crate::AppState::clone(state);
    Local { _tmp, state, repo, project_id, task_id, branch, worktree }
}

#[tokio::test]
async fn reopening_review_is_refused_while_a_publication_is_unsettled() {
    use crate::domain::publication::{PrPublication, PublicationState};
    let local = published_project().await;
    let record = PrPublication::pending(
        Uuid::new_v4(),
        local.tip(),
        local.branch.clone(),
        PUBLISHED_URL.to_string(),
        None,
        chrono::Utc::now(),
    );
    let pending = record.clone();
    edit(&local, move |t| t.pr_publication = Some(pending.clone())).await;
    let local = every_reopen_refuses(local, "unsettled").await;

    let unknown = record.clone();
    edit(&local, move |t| {
        let mut p = unknown.clone();
        p.state = PublicationState::Unknown { reason: "no answer".to_string() };
        t.pr_publication = Some(p);
    })
    .await;
    let local = every_reopen_refuses(local, "unsettled").await;

    // Once settled the same task reopens, and keeps the record.
    edit(&local, move |t| {
        let mut p = record.clone();
        p.state = PublicationState::Published {};
        t.pr_publication = Some(p);
    })
    .await;
    let task = reopen_review(&local.state, local.task_id).await.expect("settled");
    assert_eq!(task.status, TaskStatus::HumanReview);
    assert!(task.pr_publication.is_some());
}

#[tokio::test]
async fn reopening_review_is_refused_for_a_merged_pull_request_and_during_a_delivery() {
    let local = published_project().await;
    let guard = local.state.task.deliveries.start(local.task_id);
    let local = every_reopen_refuses(local, "delivery").await;
    drop(guard);

    edit(&local, |t| {
        t.external_refs = vec![crate::domain::ExternalRef::GithubPr {
            url: PUBLISHED_URL.to_string(),
            number: 1,
            repo: "BarraDev/example".to_string(),
            state: Some("MERGED".to_string()),
            merge_commit: None,
        }];
    })
    .await;
    every_reopen_refuses(local, "merged or closed").await;
}

#[tokio::test]
async fn reopening_review_by_drag_matches_the_command() {
    use tauri::Manager;
    let by_command = published_project().await;
    let by_drag = published_project().await;
    let approved = by_command.tip();

    let command = reopen_review(&by_command.state, by_command.task_id).await.expect("reopened");

    let app = tauri::test::mock_app();
    let (task_id, project_id) = (by_drag.task_id, by_drag.project_id);
    app.manage(by_drag.state.clone());
    let drag = crate::commands::task::reorder_task(
        GuiMutation::untracked(), app.state(), task_id.to_string(), Some(TaskStatus::HumanReview), 0, None, None,
    )
    .await
    .expect("dragged")
    .expect("the task");

    let shape = |t: &Task| {
        (
            t.status.clone(),
            t.human_review.arrivals,
            t.human_review.entries.len(),
            t.human_review.is_approved(),
            t.human_review.pr_error.clone(),
            t.qa_signoff.is_none(),
            t.pr_url.clone(),
            t.activity.iter().map(|e| e.kind.clone()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(shape(&command), shape(&drag));
    assert_eq!(command.status, TaskStatus::HumanReview);
    assert!(command.human_review.current_decision().is_none());
    assert_eq!(command.human_review.entries[0].approved_tip.as_deref(), Some(approved.as_str()));
    assert!(command.worktree_path.is_some() && command.branch_name.is_some());
    // What a restart reads back is the new, undecided arrival.
    assert_eq!(shape(&by_command.on_disk()), shape(&command));
    assert_eq!(shape(&on_disk(&by_drag.state, project_id, task_id)), shape(&drag));
}

/// A reopen whose board write did not publish says so and leaves the task as
/// it was, in memory and on disk.
#[tokio::test]
async fn a_reopen_that_is_not_written_says_so_and_changes_nothing() {
    let local = published_project().await;
    let before = as_value(&local.on_disk());
    let in_memory = as_value(&current(&local.state, local.task_id).await.unwrap());

    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let refused = reopen_review(&local.state, local.task_id)
        .await
        .expect_err("not written");
    drop(fault);

    assert!(
        refused.starts_with("The review was not reopened: "),
        "{refused}"
    );
    assert_eq!(as_value(&local.on_disk()), before, "nothing was written");
    assert_eq!(
        as_value(&current(&local.state, local.task_id).await.unwrap()),
        in_memory
    );

    // Nothing happened, so the same reopen still goes through.
    let task = reopen_review(&local.state, local.task_id)
        .await
        .expect("reopened");
    assert_eq!(task.status, TaskStatus::HumanReview);
}

/// A reopen that replaced the board file but could not confirm it durable is
/// in place: it is not reported as "not reopened", it adds exactly one
/// arrival, and asking again adds nothing.
#[tokio::test]
async fn a_reopen_written_but_not_confirmed_durable_reports_it_is_in_place() {
    let local = published_project().await;
    let before = current(&local.state, local.task_id).await.unwrap();

    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncDirectory,
        std::io::ErrorKind::Other,
    );
    let failed = reopen_review(&local.state, local.task_id)
        .await
        .expect_err("unconfirmed");
    drop(fault);

    assert!(!failed.contains("not reopened"), "{failed}");
    assert!(
        failed.starts_with("The review was reopened and the task is in Human Review"),
        "{failed}"
    );
    assert!(
        failed.contains("could not be confirmed on disk"),
        "{failed}"
    );
    // The storage error is kept, not replaced.
    assert!(
        failed.contains("the new content is in place but not confirmed durable"),
        "{failed}"
    );

    let adopted = current(&local.state, local.task_id).await.unwrap();
    let disk = local.on_disk();
    for task in [&adopted, &disk] {
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert_eq!(task.human_review.arrivals, before.human_review.arrivals + 1);
        assert!(task.human_review.current_decision().is_none());
        assert_eq!(
            task.human_review.entries.len(),
            before.human_review.entries.len()
        );
        assert_eq!(task.pr_url, before.pr_url);
        assert_eq!(task.branch_name, before.branch_name);
        assert_eq!(task.worktree_path, before.worktree_path);
    }

    // Asking again is refused and adds no arrival and no approval entry.
    let refused = reopen_review(&local.state, local.task_id)
        .await
        .expect_err("already reopened");
    assert!(refused.contains("reviewed again"), "{refused}");
    let after = current(&local.state, local.task_id).await.unwrap();
    assert_eq!(as_value(&after), as_value(&adopted));
    assert_eq!(as_value(&local.on_disk()), as_value(&disk));
}

/// The recovery refusal that guards every lifecycle transition still holds.
#[tokio::test]
async fn a_reopen_is_refused_while_worker_recovery_is_required() {
    let local = published_project().await;
    let task_id = local.task_id;
    edit(&local, move |t| {
        t.worker_handoff = Some(crate::domain::WorkerHandoff {
            review_mode: Default::default(),
            task_id,
            project_id: t.project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            stage: crate::domain::WorkerHandoffStage::RecoveryRequired {
                reason: "the run was stopped before its outcome was recorded".into(),
                observed_commit: None,
            },
            acceptance: None,
            review_mode_unproven: false,
            reviewer_model: None,
        });
    })
    .await;
    let before = as_value(&local.on_disk());
    let refused = reopen_review(&local.state, task_id)
        .await
        .expect_err("recovery required");
    assert!(!refused.contains("is in Human Review"), "{refused}");
    assert_eq!(as_value(&local.on_disk()), before, "nothing was written");
    assert_eq!(
        current(&local.state, task_id).await.unwrap().status,
        TaskStatus::PrCreated
    );
}

/// The recovery after a branch moved outside a Run: review it again, and the
/// new approval is its own history entry for the new commit.
#[tokio::test]
async fn a_published_task_approved_in_human_review_is_reviewed_again_at_a_new_commit() {
    let local = published_project().await;
    let approved = local.tip();
    // As after a refused publication: back in Human Review, still approved.
    edit(&local, |t| t.status = TaskStatus::HumanReview).await;
    let later = local.advance();

    let refused = approve_again(&local.state, local.task_id, &later).await.expect_err("has a pull request");
    assert!(refused.contains("Choose Review again"), "{refused}");

    let reopened = reopen_review(&local.state, local.task_id).await.expect("reopened");
    assert!(reopened.human_review.current_decision().is_none());
    local.approve().await;
    let task = local.on_disk();
    let tips: Vec<_> = task.human_review.entries.iter().map(|e| e.approved_tip.clone()).collect();
    assert_eq!(tips, vec![Some(approved), Some(later)]);

    // Reopened and undecided, there is no approval left to retire.
    edit(&local, |t| t.human_review.record_arrival()).await;
    let refused = reopen_review(&local.state, local.task_id).await.expect_err("nothing delivered here");
    assert!(refused.contains("reviewed again"), "{refused}");
}

fn completions(task: &Task) -> usize {
    task.activity.iter().filter(|e| e.kind == slashit_activity::Kind::CompletedLocally {}).count()
}

#[tokio::test]
async fn an_approved_task_completes_locally_and_keeps_its_branch_and_history() {
    let local = local_project().await;
    local.approve().await;
    let main_before = git(&local.repo, &["rev-parse", "main"]);
    let branch_before = git(&local.repo, &["rev-parse", &local.branch]);

    let done = local.complete().await.expect("completed");

    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.completed_locally());
    assert_eq!(done.overall_progress, 100, "a finished task shows it, as a merged one does");
    assert_eq!(done.phase, crate::domain::task::TaskPhase::Complete);
    assert!(done.worktree_path.is_none(), "the checkout is released");
    assert!(!local.worktree.exists(), "and removed");
    assert!(!done.cleanup_in_flight);
    assert!(done.pr_url.is_none() && done.external_refs.iter().all(|r| !r.is_pr()));
    assert_eq!(done.branch_name.as_deref(), Some(local.branch.as_str()));
    assert!(local.branch_exists(), "the branch survives");
    assert_eq!(git(&local.repo, &["rev-parse", &local.branch]), branch_before, "with its commits");
    assert_eq!(git(&local.repo, &["rev-parse", "main"]), main_before, "and nothing reached main");
    assert!(done.human_review.is_approved(), "the approval stays on the record");
    assert_eq!(done.human_review.entries.len(), 1);
    assert_eq!(done.human_review.arrivals, 1);

    let timeline = task_timeline(&done);
    assert_eq!(
        timeline[timeline.len() - 3..],
        ["You approved the changes", "Moved to Done", "Completed locally, not merged"]
    );

    // A restart reads the same thing.
    let reloaded = local.on_disk();
    assert!(reloaded.completed_locally());
    assert_eq!(reloaded.overall_progress, 100);
    assert_eq!(reloaded.phase, crate::domain::task::TaskPhase::Complete);
    assert_eq!(reloaded.status, TaskStatus::Done);
    assert!(reloaded.worktree_path.is_none());
}

#[tokio::test]
async fn completed_local_task_still_shows_the_approved_changes() {
    let local = local_project().await;
    local.approve().await;
    let before = crate::commands::jj::fetch_task_diff(&local.state, local.task_id)
        .await
        .expect("diff while checkout exists");
    assert!(before.patch.contains("work.txt"), "{}", before.patch);

    local.complete().await.expect("completed locally");
    assert!(!local.worktree.exists(), "the original diff source is gone");
    let after = crate::commands::jj::fetch_task_diff(&local.state, local.task_id)
        .await
        .expect("diff from the approved commit");
    assert_eq!(after, before);

    // A later branch move must not silently change what the person saw
    // and approved. The approved commit remains available by its SHA.
    git(&local.repo, &["branch", "-f", &local.branch, "main"]);
    let after_branch_move = crate::commands::jj::fetch_task_diff(&local.state, local.task_id)
        .await
        .expect("diff still bound to the approved commit");
    assert_eq!(after_branch_move, before);
}

/// Direction 1: an edit that was never committed is not part of an
/// approval, so it is not in the diff the person decides on.
#[tokio::test]
async fn an_uncommitted_addition_is_listed_apart_and_not_in_what_is_approved() {
    let local = local_project().await;
    std::fs::write(local.worktree.join("extra.txt"), "never committed\n").unwrap();
    std::fs::write(local.worktree.join("work.txt"), "work\nunstaged line\n").unwrap();

    let shown = crate::commands::jj::fetch_review_changes(&local.state, local.task_id)
        .await
        .expect("readable")
        .expect("a Task in Human Review");
    assert!(shown.patch.contains("work.txt") && !shown.patch.contains("extra.txt"), "{}", shown.patch);
    assert!(!shown.patch.contains("unstaged line"), "{}", shown.patch);
    assert!(shown.pending_patch.contains("extra.txt") && shown.pending_patch.contains("unstaged line"));
    assert!(!shown.pending_patch.contains("+work\n"), "committed content is not repeated as pending");

    // The plain diff commands show the same primary content.
    let plain = crate::commands::jj::fetch_task_diff(&local.state, local.task_id).await.unwrap();
    assert_eq!((plain.patch, plain.stat), (shown.patch.clone(), shown.stat.clone()));

    // Pending edits do not stop an approval, and it binds the shown commit.
    approve(&local.state, local.task_id, false, Some(&shown.tip)).await.expect("approved");
    assert_eq!(local.on_disk().human_review.approved_tip(), Some(shown.tip.as_str()));
    assert!(local.worktree.join("extra.txt").exists(), "nothing touched the checkout");
}

/// Direction 2, the one that matters: an uncommitted edit that undoes
/// committed content must not hide that content from the person deciding.
#[tokio::test]
async fn an_uncommitted_edit_that_undoes_committed_work_cannot_hide_it() {
    let local = local_project().await;
    std::fs::remove_file(local.worktree.join("work.txt")).unwrap();

    let shown = crate::commands::jj::fetch_review_changes(&local.state, local.task_id)
        .await
        .unwrap()
        .expect("a Task in Human Review");
    assert!(shown.patch.contains("+work"), "the committed content is shown: {}", shown.patch);
    assert!(shown.pending_patch.contains("-work"), "the deletion is shown as pending: {}", shown.pending_patch);
    let plain = crate::commands::jj::fetch_task_diff(&local.state, local.task_id).await.unwrap();
    assert!(plain.patch.contains("+work"), "{}", plain.patch);
}

/// The commit shown and the commit approved cannot drift apart: what was
/// shown carries its tip, and a branch that moved since is refused.
#[tokio::test]
async fn approving_a_commit_that_is_no_longer_the_one_shown_is_refused() {
    let local = local_project().await;
    let shown = crate::commands::jj::fetch_review_changes(&local.state, local.task_id)
        .await
        .unwrap()
        .unwrap();
    std::fs::write(local.worktree.join("later.txt"), "later\n").unwrap();
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "later"]);

    let refused = approve(&local.state, local.task_id, false, Some(&shown.tip)).await.expect_err("moved");
    assert!(!refused.is_empty());
    assert!(local.on_disk().human_review.approved_tip().is_none(), "nothing was recorded");
    let now = crate::commands::jj::fetch_review_changes(&local.state, local.task_id).await.unwrap().unwrap();
    assert_ne!(now.tip, shown.tip);
    assert!(now.patch.contains("later.txt"));
    approve(&local.state, local.task_id, false, Some(&now.tip)).await.expect("the new commit, as shown");
}

/// A Task in Human Review whose branch commit cannot be read shows an error,
/// never the working tree as if it were the approved commit.
#[tokio::test]
async fn an_unreadable_review_commit_is_an_error_not_the_working_tree() {
    let local = local_project().await;
    {
        let mut tasks = local.state.task.tasks.write().await;
        tasks.get_mut(&local.task_id).unwrap().branch_name = Some("no-such-branch".into());
    }
    assert!(crate::commands::jj::fetch_review_changes(&local.state, local.task_id).await.is_err());
    assert!(crate::commands::jj::fetch_task_diff(&local.state, local.task_id).await.is_err());
}

#[tokio::test]
async fn there_are_no_review_changes_outside_human_review() {
    let local = local_project().await;
    {
        let mut tasks = local.state.task.tasks.write().await;
        tasks.get_mut(&local.task_id).unwrap().status = TaskStatus::InProgress;
    }
    assert_eq!(crate::commands::jj::fetch_review_changes(&local.state, local.task_id).await, Ok(None));
    // The checkout's own diff is still the working-tree one for a running Task.
    std::fs::write(local.worktree.join("extra.txt"), "x\n").unwrap();
    let plain = crate::commands::jj::fetch_task_diff(&local.state, local.task_id).await.unwrap();
    assert!(plain.patch.contains("extra.txt"));
}

#[tokio::test]
async fn changes_nobody_approved_cannot_be_completed_locally() {
    let local = local_project().await;
    let refused = local.complete().await.expect_err("undecided");
    assert!(refused.contains("Approve the changes"), "{refused}");
    local.untouched().await;

    // Changes requested then back in review: still no approval.
    request_changes(&local.state, local.task_id, "more").await.expect("sent back");
    {
        let mut tasks = local.state.task.tasks.write().await;
        let t = tasks.get_mut(&local.task_id).unwrap();
        t.status = TaskStatus::HumanReview;
        t.human_review.record_arrival();
    }
    let refused = local.complete().await.expect_err("a new review, undecided");
    assert!(refused.contains("Approve the changes"), "{refused}");
    assert!(local.worktree.join("work.txt").exists());
}

#[tokio::test]
async fn a_task_outside_human_review_cannot_be_completed_locally() {
    let local = local_project().await;
    local.approve().await;
    local.state.task.tasks.write().await.get_mut(&local.task_id).unwrap().status = TaskStatus::InProgress;
    let refused = local.complete().await.expect_err("working");
    assert!(refused.contains("Human Review"), "{refused}");
    assert!(local.worktree.join("work.txt").exists());
    assert!(!current(&local.state, local.task_id).await.unwrap().completed_locally());
}

#[tokio::test]
async fn a_task_an_agent_still_owns_is_refused_and_left_alone() {
    let local = local_project().await;
    local.approve().await;
    let executor = crate::test_helpers::attach_test_executor(&local.state);
    executor.register_fake_reviewing_owner_for_test(local.task_id).await;

    let refused = local.complete().await.expect_err("owned");
    assert!(refused.contains("still running"), "{refused}");
    local.untouched().await;
    assert_eq!(executor.running_task_count().await, 1, "refusing does not stop or end anything");
    assert!(
        crate::lifecycle::ExecutionOwnership::is_task_running(executor.as_ref(), local.task_id).await,
        "the owner is still there"
    );
}

#[tokio::test]
async fn a_pull_request_being_opened_blocks_completing_locally() {
    let local = local_project().await;
    local.approve().await;
    let _mark = local.state.task.deliveries.start(local.task_id);
    let refused = local.complete().await.expect_err("being delivered");
    assert!(refused.contains("being opened"), "{refused}");
    local.untouched().await;
}

#[tokio::test]
async fn a_checkout_git_will_not_remove_keeps_the_task_in_review_and_completes_on_retry() {
    let local = local_project().await;
    local.approve().await;
    std::fs::write(local.worktree.join("unsaved.txt"), "not committed\n").unwrap();

    let refused = local.complete().await.expect_err("uncommitted work");
    assert!(refused.contains("was kept"), "{refused}");
    local.untouched().await;
    let task = current(&local.state, local.task_id).await.unwrap();
    assert!(task.error_message.as_deref().is_some_and(|m| m.contains("was kept")));
    assert!(!task.cleanup_in_flight, "the attempt is over");
    assert!(local.worktree.join("unsaved.txt").exists(), "nothing the person wrote is gone");
    assert_eq!(completions(&task), 0, "and no completion was claimed");

    // Dealt with, asked again.
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "keep it"]);
    // Committing it changed the branch, which the approval did not cover.
    let refused = local.complete().await.expect_err("a commit nobody approved");
    assert!(refused.contains("changed since"), "{refused}");
    approve_again(&local.state, local.task_id, &local.tip()).await.expect("approved as it is now");
    let done = local.complete().await.expect("completed on the second request");
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(completions(&done), 1);
    assert!(done.error_message.is_none(), "the earlier refusal is cleared");
    assert!(!local.worktree.exists());
    assert!(local.branch_exists());
}

#[tokio::test]
async fn asking_again_after_completion_changes_nothing() {
    let local = local_project().await;
    local.approve().await;
    let first = local.complete().await.expect("completed");
    let on_disk_first = serde_json::to_value(local.on_disk()).unwrap();

    let second = local.complete().await.expect("idempotent");
    let third = local.complete().await.expect("idempotent");

    for again in [&second, &third] {
        assert_eq!(again.status, TaskStatus::Done);
        assert_eq!(completions(again), 1);
        assert_eq!(again.activity, first.activity, "no second entry, no second move");
        assert_eq!(again.updated_at, first.updated_at, "nothing was written");
    }
    assert_eq!(serde_json::to_value(local.on_disk()).unwrap(), on_disk_first);
}

#[tokio::test]
async fn two_requests_at_once_complete_the_task_once() {
    let local = local_project().await;
    local.approve().await;
    let (a, b) = tokio::join!(local.complete(), local.complete());
    let (a, b) = (a.expect("one completes"), b.expect("the other sees it done"));
    assert_eq!(a.status, TaskStatus::Done);
    assert_eq!(b.status, TaskStatus::Done);
    let task = current(&local.state, local.task_id).await.unwrap();
    assert_eq!(completions(&task), 1);
    assert_eq!(
        task.activity.iter().filter(|e| matches!(e.kind, slashit_activity::Kind::Moved { .. })).count(),
        1
    );
}

/// A process that died while removing the checkout leaves the task in
/// Human Review with `cleanup_in_flight` set. Asking again finishes the
/// job once, whether the removal got as far as the directory or not.
#[tokio::test]
async fn a_completion_interrupted_by_a_crash_is_finished_by_asking_again() {
    for removed_before_crash in [false, true] {
        let local = local_project().await;
        local.approve().await;
        {
            let mut tasks = local.state.task.tasks.write().await;
            let t = tasks.get_mut(&local.task_id).unwrap();
            t.cleanup_in_flight = true;
            let snapshot = t.clone();
            local.state.storage.save_project_tasks(local.project_id, &[snapshot]).unwrap();
        }
        if removed_before_crash {
            git(&local.repo, &["worktree", "remove", "--force", local.worktree.to_str().unwrap()]);
        }
        // What a restart sees: nothing is Done, nothing is lost.
        let after_crash = local.on_disk();
        assert_eq!(after_crash.status, TaskStatus::HumanReview);
        assert_eq!(completions(&after_crash), 0);
        assert!(after_crash.human_review.is_approved());

        let done = local.complete().await.expect("finished");
        assert_eq!(done.status, TaskStatus::Done, "removed_before_crash={removed_before_crash}");
        assert!(!done.cleanup_in_flight);
        assert!(done.worktree_path.is_none());
        assert_eq!(completions(&done), 1);
        assert!(local.branch_exists());
        assert_eq!(completions(&local.on_disk()), 1);
    }
}

#[tokio::test]
async fn a_project_that_can_open_a_pull_request_is_not_completed_locally() {
    let local = local_project().await;
    git(&local.repo, &["remote", "add", "origin", "https://github.com/BarraDev/example.git"]);
    local.approve().await;

    let refused = local.complete().await.expect_err("delivered by pull request");
    assert!(refused.contains("Create PR"), "{refused}");
    local.untouched().await;

    // Delivery still sees the project as it did.
    assert_eq!(pr_availability(&local.state, local.task_id).await, Ok(PrAvailability::Available));
}

/// Asked for by name, a project with a GitHub remote finishes locally:
/// no pull request, no push, nothing merged, the branch kept, and the
/// project's default delivery unchanged afterwards.
#[tokio::test]
async fn a_project_with_a_github_remote_finishes_locally_when_that_is_chosen() {
    let local = local_project().await;
    git(&local.repo, &["remote", "add", "origin", "https://github.com/BarraDev/example.git"]);
    local.approve().await;
    let main_before = git(&local.repo, &["rev-parse", "main"]);

    let done = complete_locally(&local.state, local.task_id, true).await.expect("chosen explicitly");
    assert!(done.completed_locally());
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.pr_url.is_none());
    assert!(local.branch_exists(), "the branch keeps the work");
    assert!(done.worktree_path.is_none());
    assert_eq!(git(&local.repo, &["rev-parse", "main"]), main_before, "nothing was merged");
    assert!(!local.state.task.deliveries.contains(local.task_id), "no pull request was started");
    assert_eq!(completions(&done), 1);

    // Asked again, it answers and records nothing more.
    let again = complete_locally(&local.state, local.task_id, true).await.unwrap();
    assert_eq!(completions(&again), 1);
    // The project's default delivery is still the pull request.
    assert_eq!(pr_availability(&local.state, local.task_id).await, Ok(PrAvailability::Available));
}

/// The explicit choice never reaches a task that has, or is getting, a
/// pull request, and never skips the approval.
#[tokio::test]
async fn choosing_to_finish_locally_does_not_override_a_pull_request_or_the_approval() {
    let local = local_project().await;
    git(&local.repo, &["remote", "add", "origin", "https://github.com/BarraDev/example.git"]);

    let refused = complete_locally(&local.state, local.task_id, true).await.expect_err("not approved");
    assert!(refused.contains("Approve the changes"), "{refused}");
    local.approve().await;

    let guard = local.state.task.deliveries.start(local.task_id);
    let refused = complete_locally(&local.state, local.task_id, true).await.expect_err("being opened");
    assert!(refused.contains("pull request"), "{refused}");
    drop(guard);
    local.state.task.tasks.write().await.get_mut(&local.task_id).unwrap().pr_url =
        Some("https://github.com/BarraDev/example/pull/1".to_string());
    let refused = complete_locally(&local.state, local.task_id, true).await.expect_err("has one");
    assert!(refused.contains("pull request"), "{refused}");
    assert!(local.worktree.join("work.txt").exists(), "the checkout was left alone");
}

#[tokio::test]
async fn a_task_with_a_pull_request_is_not_completed_locally() {
    let local = local_project().await;
    local.approve().await;
    local.state.task.tasks.write().await.get_mut(&local.task_id).unwrap().pr_url =
        Some("https://github.com/BarraDev/example/pull/1".to_string());
    let refused = local.complete().await.expect_err("has a pull request");
    assert!(refused.contains("pull request"), "{refused}");
    assert!(local.worktree.join("work.txt").exists());
}

#[tokio::test]
async fn a_remote_that_is_not_github_still_completes_locally() {
    let local = local_project().await;
    git(&local.repo, &["remote", "add", "origin", "https://gitlab.example.com/o/r.git"]);
    local.approve().await;
    let done = local.complete().await.expect("completed");
    assert!(done.completed_locally());
}

/// An attempt marks its task until it ends, and one attempt ending never
/// clears another's mark on the same task.
#[test]
fn a_delivery_mark_lasts_exactly_as_long_as_its_attempts() {
    let deliveries = DeliveriesInFlight::default();
    let task_id = Uuid::new_v4();
    assert!(!deliveries.contains(task_id));
    let first = deliveries.start(task_id);
    let second = deliveries.start(task_id);
    drop(first);
    assert!(deliveries.contains(task_id), "the second attempt is still running");
    drop(second);
    assert!(!deliveries.contains(task_id));
}

#[tokio::test]
async fn an_approval_records_the_exact_commit_that_was_approved() {
    let local = local_project().await;
    let tip = git(&local.repo, &["rev-parse", &format!("refs/heads/{}", local.branch)]);
    local.approve().await;
    let task = local.on_disk();
    assert_eq!(task.human_review.approved_tip(), Some(tip.as_str()));

    // Work committed afterwards is not covered by it.
    git(&local.worktree, &["config", "user.email", "test@example.com"]);
    std::fs::write(local.worktree.join("later.txt"), "later\n").unwrap();
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "after the approval"]);
    assert_eq!(local.on_disk().human_review.approved_tip(), Some(tip.as_str()));
}

#[tokio::test]
async fn a_task_without_a_branch_is_approved_without_a_commit() {
    let (tmp, state) = test_state().await;
    let (project_id, task_id) = seed_in_review(&state, &tmp).await;
    // Without a branch there is no commit to show, so none is required.
    state.task.tasks.write().await.get_mut(&task_id).expect("seeded").branch_name = None;
    approve_shown(&state, task_id, false).await.expect("approved");
    let task = on_disk(&state, project_id, task_id);
    assert!(task.human_review.is_approved());
    assert_eq!(task.human_review.approved_tip(), None);
}

/// A Task that never had a branch can be moved into Human Review, approved and
/// linked to a pull request, each by the command that does it. Its approval then
/// names no commit, and the status still reports the pull request it is linked to.
#[tokio::test]
async fn a_branchless_task_linked_to_a_pull_request_has_no_commit_to_cover_it() {
    use tauri::Manager;
    let (tmp, state) = test_state().await;
    let (_repo, project_id, _base) = repo_and_project(&state, &tmp).await;
    let mut task = create_test_task_full("never run", project_id, TaskStatus::Backlog, 0);
    task.branch_name = None;
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");

    crate::commands::task::set_task_status(&state, task_id, TaskStatus::HumanReview, None)
        .await
        .expect("a Backlog task can be moved into Human Review");
    approve_shown(&state, task_id, false).await.expect("approved without a branch");

    let app = tauri::test::mock_app();
    app.manage(state);
    crate::commands::task::link_pr(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        "https://github.com/BarraDev/slashit/pull/7".to_string(),
    )
    .await
    .expect("a pull request can be linked by URL");

    let state = app.state::<crate::AppState>();
    let linked = on_disk(&state, project_id, task_id);
    assert!(linked.human_review.is_approved(), "the approval is recorded");
    assert_eq!(linked.human_review.approved_tip(), None, "no commit was bound to it");
    let status = approval_status(&state, task_id).await.expect("the status is read");
    assert_eq!(status.coverage, ApprovalCoverage::NotApplicable);
    assert_eq!(status.approved_tip, None);
    assert!(status.published.is_some(), "the linked pull request is reported, not hidden");
    assert_eq!(
        status.pull_request.as_deref(),
        Some("https://github.com/BarraDev/slashit/pull/7"),
        "the answer names the pull request it was read for, so a later link change is seen"
    );
}

// ---- Approval is bound to the commit that was approved ----

/// A pull request pushed to by another clone, seen the way the status poll
/// sees it. Clone A approves commit A and pushes it. Another clone then pushes
/// B to the same branch, and clone A never fetches. The branch still names
/// A, so the local answer alone says the approval is current. Only GitHub's
/// answer, through the status poll, names B. When GitHub cannot answer, the
/// head is unverified, and the next answer restores it.
#[cfg(unix)]
#[tokio::test]
async fn a_pull_request_pushed_to_by_another_clone_is_seen_only_through_the_status_poll() {
    use crate::domain::ExternalRef;
    use crate::pr_status::{PrKey, PrStatuses};

    let mut local = local_project().await;
    local.approve().await;
    let approved = local.tip();
    let root = local._tmp.path().to_path_buf();

    // Clone A, the Task checkout's repository, publishes its branch.
    let remote = root.join("remote.git");
    git(&root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
    git(&local.repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&local.repo, &["push", "-q", "origin", &local.branch]);

    // Another clone pushes B to the pull request's branch.
    let other = root.join("other");
    git(&root, &["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()]);
    git(&other, &["config", "user.email", "test@example.com"]);
    git(&other, &["config", "user.name", "Test"]);
    git(&other, &["checkout", "-q", &local.branch]);
    std::fs::write(other.join("pushed.txt"), "from another clone\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "pushed by another clone"]);
    git(&other, &["push", "-q", "origin", &local.branch]);
    let head = git(&other, &["rev-parse", "HEAD"]);
    assert_ne!(head, approved);
    assert_eq!(
        git(&local.repo, &["rev-parse", &format!("refs/remotes/origin/{}", local.branch)]),
        approved,
        "clone A has not fetched: its remote-tracking ref still names A"
    );

    // The Task's pull request, and a fake `gh` that answers for it.
    let key = PrKey::new("o/r", 9);
    {
        let mut tasks = local.state.task.tasks.write().await;
        let task = tasks.get_mut(&local.task_id).unwrap();
        let url = "https://github.com/o/r/pull/9".to_string();
        task.pr_url = Some(url.clone());
        task.external_refs.push(ExternalRef::GithubPr {
            url,
            repo: "o/r".into(),
            number: 9,
            state: Some("OPEN".into()),
            merge_commit: None,
        });
    }
    let dir = root.join("gh");
    std::fs::create_dir_all(&dir).unwrap();
    let answer = serde_json::json!({
        "state": "OPEN",
        "headRefOid": head,
        "statusCheckRollup": [],
        "reviewDecision": "",
        "mergeable": "MERGEABLE",
    });
    std::fs::write(dir.join("answer.json"), answer.to_string()).unwrap();
    let gh = dir.join("gh");
    crate::test_helpers::write_executable(
        &gh,
        "#!/bin/sh\nd=\"$(dirname \"$0\")\"\nif [ -f \"$d/fail\" ]; then echo 'connection reset' >&2; exit 1; fi\ncat \"$d/answer.json\"\n",
    );
    local.state.pr_statuses = std::sync::Arc::new(PrStatuses::with_program(gh, std::time::Duration::from_secs(20)));
    let published = |status: &ApprovalStatus| status.published.clone().expect("the pull request is recorded");

    // Before the poll has asked, nothing says what the pull request is.
    let before = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(before.coverage, ApprovalCoverage::Current, "the local branch alone reads current");
    assert_eq!(published(&before).head, None);
    assert!(published(&before).unverified.is_some());

    // The poll asks GitHub: the head is B, while the approval and the branch stay at A.
    local.state.pr_statuses.refresh(&key).await.expect("GitHub answers");
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Current);
    assert_eq!(status.approved_tip.as_deref(), Some(approved.as_str()));
    assert_eq!(published(&status).head.as_deref(), Some(head.as_str()));
    assert!(published(&status).observed_at.is_some());
    assert_eq!(published(&status).unverified, None);

    // GitHub cannot answer: the head is unverified, and the last head is not offered.
    std::fs::write(dir.join("fail"), "").unwrap();
    assert!(local.state.pr_statuses.refresh(&key).await.is_err());
    let failed = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(published(&failed).head, None, "a failed answer never keeps the earlier head as current");
    assert!(published(&failed).unverified.is_some_and(|why| why.contains("could not be asked")));

    // GitHub answers again.
    std::fs::remove_file(dir.join("fail")).unwrap();
    local.state.pr_statuses.refresh(&key).await.expect("GitHub answers again");
    assert_eq!(published(&approval_status(&local.state, local.task_id).await.unwrap()).head.as_deref(), Some(head.as_str()));

    // Nothing was fetched or moved to make that observation.
    assert_eq!(local.tip(), approved);
    assert_eq!(
        git(&local.repo, &["rev-parse", &format!("refs/remotes/origin/{}", local.branch)]),
        approved
    );
}

impl Local {
    fn tip(&self) -> String {
        git(&self.repo, &["rev-parse", &format!("refs/heads/{}", self.branch)])
    }
    /// A later commit on the Task branch, made in its checkout.
    fn advance(&self) -> String {
        std::fs::write(self.worktree.join("later.txt"), "later\n").unwrap();
        git(&self.worktree, &["add", "."]);
        git(&self.worktree, &["commit", "-q", "-m", "after the approval"]);
        self.tip()
    }
    /// The approved commit replaced by another, so it is no longer on the branch.
    fn rewrite(&self) -> String {
        git(&self.worktree, &["commit", "-q", "--amend", "-m", "rewritten after the approval"]);
        self.tip()
    }
}

#[tokio::test]
async fn a_branch_that_advanced_after_approval_is_not_completed_locally() {
    let local = local_project().await;
    local.approve().await;
    let approved = local.tip();
    let later = local.advance();

    let refused = local.complete().await.expect_err("the branch moved");
    assert!(refused.contains("changed since"), "{refused}");
    local.untouched().await;
    assert_eq!(local.tip(), later, "no commit is discarded");
    let task = local.on_disk();
    assert_eq!(task.human_review.approved_tip(), Some(approved.as_str()), "the approval stays as it was");
    assert_eq!(task.human_review.entries.len(), 1);
}

#[tokio::test]
async fn a_branch_rewritten_after_approval_is_not_completed_locally() {
    let local = local_project().await;
    local.approve().await;
    let approved = local.tip();
    let rewritten = local.rewrite();
    assert_ne!(approved, rewritten);

    let refused = local.complete().await.expect_err("the approved commit is gone");
    assert!(refused.contains("changed since"), "{refused}");
    local.untouched().await;
    assert_eq!(local.tip(), rewritten);
    assert_eq!(local.on_disk().human_review.approved_tip(), Some(approved.as_str()));
}

#[tokio::test]
async fn an_approval_without_a_recorded_commit_is_not_completed_locally_for_a_task_with_a_branch() {
    let local = local_project().await;
    local.approve().await;
    {
        let mut tasks = local.state.task.tasks.write().await;
        let entry = &mut tasks.get_mut(&local.task_id).unwrap().human_review.entries[0];
        entry.approved_tip = None;
    }
    let refused = local.complete().await.expect_err("legacy approval");
    assert!(refused.contains("which commit"), "{refused}");
    local.untouched().await;
}

#[tokio::test]
async fn approving_again_needs_the_commit_that_was_shown_and_changes_nothing_else() {
    let local = local_project().await;
    local.approve().await;
    let approved = local.tip();

    // Still at the approved commit: nothing to renew.
    let same = approve_again(&local.state, local.task_id, &approved).await.expect("no-op");
    assert_eq!(same.human_review.entries.len(), 1);

    let later = local.advance();
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Moved);
    assert_eq!(status.rewritten, Some(false));
    assert_eq!(status.branch_tip.as_deref(), Some(later.as_str()));
    assert_eq!(status.approved_tip.as_deref(), Some(approved.as_str()));

    // A commit other than the one on the branch now is refused.
    let stale = approve_again(&local.state, local.task_id, &approved).await.expect_err("not the tip");
    assert!(stale.contains("moved after it was shown"), "{stale}");
    assert_eq!(local.on_disk().human_review.entries.len(), 1);

    let renewed = approve_again(&local.state, local.task_id, &later).await.expect("approved");
    assert_eq!(renewed.human_review.approved_tip(), Some(later.as_str()));
    assert_eq!(local.on_disk().human_review.entries.len(), 2);
    assert_eq!(approval_status(&local.state, local.task_id).await.unwrap().coverage, ApprovalCoverage::Current);
    let done = local.complete().await.expect("the renewed approval completes it");
    assert_eq!(done.status, TaskStatus::Done);
}

/// The stale-approval requirement, proven end to end: approve commit A,
/// let the branch move to B outside SlashIt, and record what the state
/// reports. The approval is reported stale, named by both commits, and an
/// earlier approval stays in the history but is never shown as current:
/// when the branch moves again, it is the later approval that is reported.
#[tokio::test]
async fn an_approval_older_than_the_branch_is_reported_stale_with_both_commits() {
    let local = local_project().await;
    let shown = local.tip();
    local.approve().await;
    let approved = shown.clone();

    // The branch moved outside SlashIt: no task record changed.
    let moved = local.advance();
    assert_ne!(approved, moved);
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Moved);
    assert_eq!(status.approved_tip.as_deref(), Some(approved.as_str()), "the approval covers A, and says so");
    assert_eq!(status.branch_tip.as_deref(), Some(moved.as_str()), "the branch is at B, and that is reported");
    assert_eq!(status.rewritten, Some(false), "A is still on the branch");
    let reason = status.reason.clone().unwrap_or_default();
    assert!(reason.contains(&approved[..12]) && reason.contains(&moved[..12]), "{reason}");

    // Approving the branch as it is now makes that approval the current
    // one; the earlier approval stays in the history.
    approve_again(&local.state, local.task_id, &moved).await.expect("approved");
    let task = local.on_disk();
    assert_eq!(task.human_review.approved_tip(), Some(moved.as_str()), "the renewed approval is the current one");
    assert!(
        task.human_review.entries.iter().any(|e| e.approved_tip.as_deref() == Some(approved.as_str())),
        "the earlier approval is kept in the history"
    );
    assert_eq!(approval_status(&local.state, local.task_id).await.unwrap().coverage, ApprovalCoverage::Current);

    // The branch moves again: the renewed approval is the one reported
    // stale; the first is never shown as current.
    std::fs::write(local.worktree.join("yet_later.txt"), "yet later\n").unwrap();
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "moved again"]);
    let later = local.tip();
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Moved);
    assert_eq!(status.approved_tip.as_deref(), Some(moved.as_str()));
    assert_ne!(status.approved_tip.as_deref(), Some(approved.as_str()), "an earlier approval is never the current one");
    assert_eq!(status.branch_tip.as_deref(), Some(later.as_str()));
    let reason = status.reason.clone().unwrap_or_default();
    assert!(reason.contains(&moved[..12]) && reason.contains(&later[..12]), "{reason}");
}

/// The race the drawer can lose: the person is shown one commit, the
/// branch moves to another, and then they press Approve. The approval
/// must not record the commit they never saw, and the next approval must
/// record the one they are shown after a fresh inspection.
#[tokio::test]
async fn an_approval_is_refused_when_the_branch_moved_after_it_was_shown() {
    let local = local_project().await;
    let shown = local.tip();
    let moved = local.advance();
    assert_ne!(shown, moved);

    let refused = approve(&local.state, local.task_id, false, Some(&shown))
        .await
        .expect_err("the branch moved after it was shown");
    assert!(refused.contains("moved after it was shown"), "{refused}");
    local.untouched().await;
    assert_eq!(local.tip(), moved, "the branch is left where it is");
    let task = local.on_disk();
    assert!(!task.human_review.is_approved(), "nothing was approved");
    assert!(task.human_review.entries.is_empty(), "no decision was recorded");

    // The approval that carries no commit at all is refused the same way.
    let unshown = approve(&local.state, local.task_id, false, None)
        .await
        .expect_err("no commit was shown");
    assert!(unshown.contains("was not shown"), "{unshown}");
    assert!(!local.on_disk().human_review.is_approved());

    // A fresh inspection shows the moved commit, and approving it records it.
    assert_eq!(approval_status(&local.state, local.task_id).await.unwrap().branch_tip.as_deref(), Some(moved.as_str()));
    approve(&local.state, local.task_id, false, Some(&moved)).await.expect("approved as shown");
    assert_eq!(local.on_disk().human_review.approved_tip(), Some(moved.as_str()));
}

#[tokio::test]
async fn an_undecided_task_names_the_commit_an_approval_would_record() {
    let local = local_project().await;
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::NotApplicable);
    assert!(status.approved_tip.is_none());
    assert_eq!(status.branch_tip.as_deref(), Some(local.tip().as_str()));
}

/// A commit that cannot be read is an error. It must not look like a
/// branch that has no commit, which the panel shows without explanation.
#[tokio::test]
async fn an_undecided_task_whose_commit_cannot_be_read_is_an_error() {
    let local = local_project().await;
    let not_a_repository = tempfile::tempdir().unwrap();
    for repo in local.state.repository.repositories.write().await.values_mut() {
        repo.local_path = not_a_repository.path().to_str().unwrap().to_string();
    }
    assert!(approval_status(&local.state, local.task_id).await.is_err());
}

/// A branch that does not exist is a successful read with no commit.
#[tokio::test]
async fn an_undecided_task_whose_branch_is_absent_names_no_commit_without_error() {
    let local = local_project().await;
    local.state.task.tasks.write().await.get_mut(&local.task_id).unwrap().branch_name = Some("no-such-branch".into());
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::NotApplicable);
    assert!(status.branch_tip.is_none());
}

#[tokio::test]
async fn a_rewritten_branch_is_reported_and_can_be_approved_as_it_is() {
    let local = local_project().await;
    local.approve().await;
    let rewritten = local.rewrite();
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!((status.coverage, status.rewritten), (ApprovalCoverage::Moved, Some(true)));
    approve_again(&local.state, local.task_id, &rewritten).await.expect("approved");
}

/// The read-only read answers in a jj repository too, where the branch's
/// commit now comes from the bookmark rather than from Git's refs. An
/// approval made through the export path recorded what the export had put
/// into Git's refs; when the bookmark moves with jj alone afterwards, a
/// stale approval must be reported against the bookmark's commit. Against
/// Git's stale ref it would not even be stale, and the approval would
/// read as current over changes nobody reviewed.
#[tokio::test]
async fn a_stale_approval_in_a_jj_repository_is_reported_against_the_bookmark() {
    let (tmp, state) = test_state().await;
    // A non-colocated jj workspace: `git` cannot discover its backing
    // repository from the workspace, so a ref read there is a read of the
    // bookmark's export, never of something git can reach on its own.
    let ws = tmp.path().join(format!("jj-{}", Uuid::new_v4()));
    jj(tmp.path(), &["git", "init", "--no-colocate", ws.to_str().unwrap()]);
    std::fs::write(ws.join("README.md"), "base\n").unwrap();
    jj(&ws, &["commit", "-m", "task commit"]);
    jj(&ws, &["bookmark", "create", "task-branch", "-r", "@-"]);
    let approved = jj(&ws, &["--ignore-working-copy", "log", "--no-graph", "-T", "commit_id", "-r", "task-branch"]);

    // A project whose repository is that workspace, and a task in Human
    // Review whose branch is the bookmark.
    let repository_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    state.repository.repositories.write().await.insert(
        repository_id,
        crate::domain::Repository {
            id: repository_id,
            local_path: ws.to_str().unwrap().to_string(),
            remote_url: None,
            remote_type: None,
            created_at: chrono::Utc::now(),
        },
    );
    state.project.projects.write().await.insert(
        project_id,
        crate::domain::Project {
            id: project_id,
            name: "jj".to_string(),
            repository_id: Some(repository_id),
            scope: crate::domain::project::ProjectScope::Standalone,
            state_location: crate::config::paths::StateLocation::External,
            base: Some(crate::domain::project::ProjectBase::LocalBranch {
                branch: "task-branch".to_string(),
            }),
            base_sync: Default::default(),
            lifecycle_commands: Default::default(),
            agent_type: crate::domain::AgentType::ClaudeCode,
            agent_config: crate::domain::AgentConfig {
                agent_type: crate::domain::AgentType::ClaudeCode,
                command: "claude".to_string(),
                args: Vec::new(),
                env: HashMap::new(),
                model: None,
                api_key: None,
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            removed_at: None,
            pr_review_defaults: Default::default(),
            coordinator_model: None,
        },
    );
    let mut task = create_test_task_full("stale in jj", project_id, TaskStatus::HumanReview, 0);
    task.branch_name = Some("task-branch".to_string());
    task.human_review.record_arrival();
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");

    // The approval is made through the export path, as a delivery would
    // read the branch: it records the commit the export put into Git's
    // refs.
    approve_shown(&state, task_id, false).await.expect("approved");
    assert_eq!(on_disk(&state, project_id, task_id).human_review.approved_tip(), Some(approved.as_str()));

    // The bookmark moves with jj alone, as a person working in jj does,
    // and the export that recorded the approval does not happen again:
    // Git's refs still hold the approved commit.
    jj(&ws, &["--ignore-working-copy", "new", "-m", "moved on"]);
    jj(&ws, &["--ignore-working-copy", "bookmark", "set", "task-branch", "-r", "@-"]);
    let moved = jj(&ws, &["--ignore-working-copy", "log", "--no-graph", "-T", "commit_id", "-r", "task-branch"]);
    assert_ne!(moved, approved, "the fixture must have moved the bookmark");
    let git_dir = ws.join(".jj/repo/store/git");
    assert_eq!(
        git_ref_at(&git_dir, "task-branch", tmp.path()),
        Some(approved.clone()),
        "the fixture must have left Git's ref at the approved commit"
    );

    // The read-only status answers the bookmark's commit, so the approval
    // is reported stale against the branch as it is now — and the read
    // exports nothing, being one the panel may ask on a cadence.
    let status = approval_status(&state, task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Moved);
    assert_eq!(status.approved_tip.as_deref(), Some(approved.as_str()), "the approval covers what it recorded");
    assert_eq!(status.branch_tip.as_deref(), Some(moved.as_str()), "the branch is where the bookmark is now");
    assert_eq!(status.rewritten, Some(false), "the approved commit is still on the branch");
    let reason = status.reason.clone().unwrap_or_default();
    assert!(reason.contains(&approved[..12]) && reason.contains(&moved[..12]), "{reason}");
    assert_eq!(
        git_ref_at(&git_dir, "task-branch", tmp.path()),
        Some(approved),
        "the read must not export the bookmark into Git's refs"
    );
}

#[tokio::test]
async fn approving_again_is_refused_while_an_integration_uses_the_earlier_approval() {
    let local = local_project().await;
    local.approve().await;
    local.advance();
    {
        let mut tasks = local.state.task.tasks.write().await;
        let t = tasks.get_mut(&local.task_id).unwrap();
        t.local_integration = Some(crate::domain::integration::LocalIntegration {
            state: crate::domain::integration::IntegrationState::Pending,
            target_branch: "main".into(),
            target_old_oid: "a".repeat(40),
            approved_tip: "b".repeat(40),
            result_oid: "c".repeat(40),
            strategy: crate::domain::integration::IntegrationStrategy::FastForward,
            checkout_path: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            completes_task: true,
        });
    }
    let refused = approve_again(&local.state, local.task_id, &local.tip()).await.expect_err("integrating");
    assert!(refused.contains("integration"), "{refused}");
    assert_eq!(local.on_disk().human_review.entries.len(), 1);
}

#[tokio::test]
async fn an_approval_that_never_recorded_its_commit_is_renewed_by_approving_what_was_shown() {
    let local = local_project().await;
    local.approve().await;
    local.state.task.tasks.write().await.get_mut(&local.task_id).unwrap().human_review.entries[0].approved_tip = None;
    let status = approval_status(&local.state, local.task_id).await.unwrap();
    assert_eq!(status.coverage, ApprovalCoverage::Unrecorded);
    assert_eq!(status.branch_tip.as_deref(), Some(local.tip().as_str()));

    let renewed = approve_again(&local.state, local.task_id, &local.tip()).await.expect("approved");
    assert_eq!(renewed.human_review.approved_tip(), Some(local.tip().as_str()));
    local.complete().await.expect("completes");
}

#[tokio::test]
async fn an_integration_record_of_an_earlier_approval_does_not_stop_approving_again() {
    let local = local_project().await;
    local.approve().await;
    local.advance();
    {
        let mut tasks = local.state.task.tasks.write().await;
        let t = tasks.get_mut(&local.task_id).unwrap();
        // Integrated work from an earlier approval of some other commit.
        t.local_integration = Some(crate::domain::integration::LocalIntegration {
            state: crate::domain::integration::IntegrationState::Integrated,
            target_branch: "main".into(),
            target_old_oid: "a".repeat(40),
            approved_tip: "d".repeat(40),
            result_oid: "c".repeat(40),
            strategy: crate::domain::integration::IntegrationStrategy::FastForward,
            checkout_path: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            completes_task: false,
        });
    }
    approve_again(&local.state, local.task_id, &local.tip()).await.expect("approved");
}

/// A confirmation for a commit the branch has left is refused, and the request
/// is durably invalid, so it cannot be confirmed later; the Task is untouched.
#[tokio::test]
async fn confirming_a_request_for_a_commit_the_branch_left_invalidates_it_durably() {
    use crate::domain::agent_request::RequestState;
    let local = local_project().await;
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("fix it"),
    )
    .await
    .expect("filed");
    std::fs::write(local.worktree.join("later.txt"), "later\n").unwrap();
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "later"]);

    let refused =
        request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(request.request.id)).await;
    assert!(refused.is_err());
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview);
    assert!(disk.human_review.entries.is_empty(), "no decision was recorded");
    let stored = disk.agent_requests.iter().find(|r| r.id == request.request.id).unwrap();
    assert!(stored.invalidated_at.is_some(), "the invalidation is on disk");
    assert!(stored.decision.is_none());
    assert_eq!(stored.state(&disk, None, chrono::Utc::now()), RequestState::Invalidated);
    let again =
        request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(request.request.id)).await;
    assert!(again.is_err());
}

/// A confirmed request is decided at the instant it lands, with the text the
/// person confirmed.
#[tokio::test]
async fn confirming_a_request_sends_the_task_back_with_the_confirmed_text() {
    let local = local_project().await;
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("proposed"),
    )
    .await
    .expect("filed");
    let task = request_changes_bound(&local.state, local.task_id, "edited", Some(&shown), Some(request.request.id))
        .await
        .expect("confirmed");
    assert_eq!(task.status, TaskStatus::Queue);
    let stored = task.agent_requests.iter().find(|r| r.id == request.request.id).unwrap();
    assert_eq!(stored.decision.as_ref().unwrap().feedback.as_deref(), Some("edited"));
    assert_eq!(task.human_review.entries.last().unwrap().feedback.as_deref(), Some("edited"));
}

async fn filed_request_then_branch_moved(local: &Local) -> (String, Uuid) {
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("fix it"),
    )
    .await
    .expect("filed");
    std::fs::write(local.worktree.join("later.txt"), "later\n").unwrap();
    git(&local.worktree, &["add", "."]);
    git(&local.worktree, &["commit", "-q", "-m", "later"]);
    (shown, request.request.id)
}

/// When the invalidation of a mismatched request cannot be written, the refusal
/// says so, and still no decision or queue move exists.
#[tokio::test]
async fn a_late_mismatch_whose_invalidation_is_not_written_says_so() {
    let local = local_project().await;
    let (shown, id) = filed_request_then_branch_moved(&local).await;
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let refused = request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(id))
        .await
        .expect_err("refused");
    drop(fault);
    assert!(refused.contains("That could not be recorded"), "{refused}");
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview);
    assert!(disk.human_review.entries.is_empty());
    assert!(disk.agent_requests.iter().all(|r| r.decision.is_none()));
}

/// An invalidation that is in place but not confirmed durable is reported as
/// such, not as "could not be recorded".
#[tokio::test]
async fn a_late_mismatch_whose_invalidation_is_unconfirmed_says_it_is_in_place() {
    let local = local_project().await;
    let (shown, id) = filed_request_then_branch_moved(&local).await;
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncDirectory,
        std::io::ErrorKind::Other,
    );
    let refused = request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(id))
        .await
        .expect_err("refused");
    drop(fault);
    assert!(refused.contains("not confirmed durable"), "{refused}");
    assert!(!refused.contains("could not be recorded"), "{refused}");
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview);
    assert!(disk.human_review.entries.is_empty());
    assert!(disk.agent_requests.iter().find(|r| r.id == id).unwrap().invalidated_at.is_some());
}

/// An expired request is refused with no decision and no queue move.
#[tokio::test]
async fn confirming_an_expired_request_decides_nothing() {
    let local = local_project().await;
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("fix it"),
    )
    .await
    .expect("filed");
    let id = request.request.id;
    crate::lifecycle::commit_task(&local.state.task.tasks, &local.state.storage, local.task_id, &|staged| {
        let t = staged.get_mut(&local.task_id).unwrap();
        t.agent_requests.iter_mut().find(|r| r.id == id).unwrap().expires_at =
            chrono::Utc::now() - chrono::Duration::seconds(1);
    })
    .await
    .expect("aged");
    let refused = request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(id)).await;
    assert!(refused.is_err());
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview);
    assert!(disk.human_review.entries.is_empty());
    assert!(disk.agent_requests.iter().find(|r| r.id == id).unwrap().decision.is_none());
}

/// Files a Request Changes proposal for the branch tip, with an owner attached
/// that moves the branch at the moment it is ended. The request therefore
/// matches the branch when the call starts and stops matching while the owner
/// settles.
async fn filed_request_with_owner_that_moves_the_branch(local: &Local) -> (String, Uuid, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("fix it"),
    )
    .await
    .expect("filed");
    let executor = crate::test_helpers::attach_test_executor(&local.state);
    let worktree = local.worktree.clone();
    let moved = executor
        .register_fake_running_execution_with_effect_for_test(local.task_id, move || {
            std::fs::write(worktree.join("during.txt"), "during\n").unwrap();
            git(&worktree, &["add", "."]);
            git(&worktree, &["commit", "-q", "-m", "during settlement"]);
        })
        .await;
    (shown, request.request.id, moved)
}

fn assert_nothing_decided(local: &Local, id: Uuid) {
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview, "no Queue transition");
    assert!(disk.human_review.entries.is_empty(), "no Human decision");
    let stored = disk.agent_requests.iter().find(|r| r.id == id).unwrap();
    assert!(stored.decision.is_none(), "the request was not decided");
}

/// A branch that moves while the owner is ended is caught by the second read:
/// the request is durably invalid and nothing is decided or queued.
#[tokio::test]
async fn a_branch_moved_during_owner_settlement_invalidates_the_request_durably() {
    let local = local_project().await;
    let (shown, id, moved) = filed_request_with_owner_that_moves_the_branch(&local).await;
    let refused = request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(id))
        .await
        .expect_err("refused");
    assert!(moved.load(std::sync::atomic::Ordering::SeqCst), "the owner was ended, so the branch moved then");
    assert_ne!(git(&local.worktree, &["rev-parse", "HEAD"]), shown);
    assert!(refused.contains("no changes were requested"), "{refused}");
    assert_nothing_decided(&local, id);
    assert!(local.on_disk().agent_requests.iter().find(|r| r.id == id).unwrap().invalidated_at.is_some());
    // The invalid request cannot be confirmed later, even against the new tip.
    let tip = git(&local.worktree, &["rev-parse", "HEAD"]);
    assert!(request_changes_bound(&local.state, local.task_id, "fix it", Some(&tip), Some(id)).await.is_err());
    assert_nothing_decided(&local, id);
}

/// The same late mismatch with the invalidation write failing: the refusal says
/// it could not be recorded, and still nothing is decided or queued.
#[tokio::test]
async fn a_branch_moved_during_owner_settlement_with_an_unwritable_invalidation_decides_nothing() {
    let local = local_project().await;
    let (shown, id, _moved) = filed_request_with_owner_that_moves_the_branch(&local).await;
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let refused = request_changes_bound(&local.state, local.task_id, "fix it", Some(&shown), Some(id))
        .await
        .expect_err("refused");
    drop(fault);
    assert!(refused.contains("That could not be recorded"), "{refused}");
    assert_nothing_decided(&local, id);
    assert!(local.on_disk().agent_requests.iter().find(|r| r.id == id).unwrap().invalidated_at.is_none());
}

/// Expiry is judged under the lifecycle lock: a request that expires while the
/// call waits for the lock is refused when the lock is finally taken.
///
/// The handshake is deterministic, not timed. The test waits on the acquire
/// probe, which fires inside the call's first poll of the held lock, and the
/// current-thread runtime does not resume this test until the call has parked.
/// So the expiry write happens only after the call is queued behind the lease.
#[tokio::test]
async fn a_request_that_expires_while_the_lifecycle_lock_is_held_decides_nothing() {
    let local = local_project().await;
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some("fix it"),
    )
    .await
    .expect("filed");
    let id = request.request.id;
    let task_id = local.task_id;
    // The request is pending and bound to the shown tip before the call starts.
    let before = local.on_disk();
    let stored = before.agent_requests.iter().find(|r| r.id == id).unwrap();
    assert_eq!(stored.commit, shown);
    assert!(stored.decision.is_none() && stored.invalidated_at.is_none());

    let lease = local.state.task_lifecycle_locks.acquire(task_id).await.expect("lock held");
    let (probe_tx, mut probe_rx) = tokio::sync::mpsc::unbounded_channel();
    local.state.task_lifecycle_locks.install_acquire_probe(probe_tx);
    let state = local.state.clone();
    let shown_for_call = shown.clone();
    let call = tokio::spawn(async move {
        request_changes_bound(&state, task_id, "fix it", Some(&shown_for_call), Some(id)).await
    });
    // Parked behind the held lease: the probe fired from the call's own lock wait.
    assert_eq!(probe_rx.recv().await, Some(task_id), "the call reached the held lock");
    assert!(!call.is_finished(), "the call waits for the lock");

    crate::lifecycle::commit_task(&local.state.task.tasks, &local.state.storage, task_id, &|staged| {
        let t = staged.get_mut(&task_id).unwrap();
        t.agent_requests.iter_mut().find(|r| r.id == id).unwrap().expires_at =
            chrono::Utc::now() - chrono::Duration::seconds(1);
    })
    .await
    .expect("expired while waiting");
    drop(lease);
    let refused = call.await.expect("joined");
    assert!(refused.is_err(), "{refused:?}");
    assert_nothing_decided(&local, id);
}

/// An approved Human Review Task with a linked pull request reopens into an
/// arrival of its own: an AI review failure recorded for the earlier arrival
/// is history, not this arrival's outcome.
#[tokio::test]
async fn reopening_an_approved_review_does_not_inherit_the_earlier_ai_review_outcome() {
    let local = published_project().await;
    edit(&local, |t| {
        t.status = TaskStatus::HumanReview;
        t.activity.clear();
        t.record_activity(crate::domain::task::ActivityKind::AiReviewFailed {
            review: 1,
            reason: "could not read the changes".to_string(),
        });
        let arrival = t.human_review.arrivals;
        t.record_activity(crate::domain::task::ActivityKind::ReadyForReview { arrival });
    })
    .await;
    assert!(slashit_activity::no_verdict(&local.on_disk().activity).is_some(), "the earlier arrival failed");

    let task = reopen_review(&local.state, local.task_id).await.expect("reopened");
    assert_eq!(task.status, TaskStatus::HumanReview);
    assert!(matches!(
        task.activity.last().map(|e| &e.kind),
        Some(crate::domain::task::ActivityKind::ReadyForReview { arrival }) if *arrival == task.human_review.arrivals
    ));
    assert_eq!(slashit_activity::no_verdict(&task.activity), None);
    assert_eq!(slashit_activity::no_verdict(&local.on_disk().activity), None);
}

/// Approving a Task that already has its pull request never creates or
/// targets another one, and records nothing when it refuses.
#[tokio::test]
async fn approving_with_a_pull_request_for_a_linked_task_is_refused_and_records_nothing() {
    let local = published_project().await;
    edit(&local, |t| {
        t.status = TaskStatus::HumanReview;
        t.human_review.record_arrival();
    })
    .await;
    let before = as_value(&local.on_disk());
    let refused = approve_shown(&local.state, local.task_id, true).await.expect_err("refused");
    assert!(refused.contains("already has a pull request"), "{refused}");
    assert_eq!(as_value(&local.on_disk()), before);
}

async fn filed_request(local: &Local, feedback: &str) -> (String, Uuid) {
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let request = crate::commands::agent_requests::create_request(
        &local.state,
        local.task_id,
        crate::domain::agent_request::RequestedOperation::RequestChanges,
        &shown,
        "reviewer-bot",
        Some(feedback),
    )
    .await
    .expect("filed");
    (shown, request.request.id)
}

/// A confirmation whose write did not publish leaves the Task, the request and
/// the Human decision exactly as they were, and says nothing was saved.
#[tokio::test]
async fn a_confirmation_that_did_not_publish_changes_nothing() {
    let local = local_project().await;
    let (shown, id) = filed_request(&local, "proposed").await;
    let before = as_value(&current(&local.state, local.task_id).await.unwrap());
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let refused = request_changes_bound(&local.state, local.task_id, "edited", Some(&shown), Some(id))
        .await
        .expect_err("not published");
    drop(fault);
    assert!(refused.starts_with("Your feedback was not saved"), "{refused}");
    assert_eq!(as_value(&current(&local.state, local.task_id).await.unwrap()), before);
    let disk = local.on_disk();
    assert_eq!(disk.status, TaskStatus::HumanReview);
    assert!(disk.human_review.entries.is_empty());
    assert!(disk.agent_requests.iter().all(|r| r.decision.is_none()));
}

/// A confirmation published but not confirmed durable is reported as in place:
/// memory and disk hold the decision and the Queue move, and a replay with the
/// same text answers with that decision while other text is refused.
#[tokio::test]
async fn a_confirmation_published_but_not_durable_reports_it_is_in_place() {
    let local = local_project().await;
    let (shown, id) = filed_request(&local, "proposed").await;
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncDirectory,
        std::io::ErrorKind::Other,
    );
    let failed = request_changes_bound(&local.state, local.task_id, "edited", Some(&shown), Some(id))
        .await
        .expect_err("unconfirmed");
    drop(fault);
    assert!(failed.starts_with("Your feedback was recorded"), "{failed}");
    assert!(!failed.contains("was not saved"), "{failed}");
    let memory = current(&local.state, local.task_id).await.unwrap();
    for task in [&memory, &local.on_disk()] {
        assert_eq!(task.status, TaskStatus::Queue);
        assert_eq!(task.human_review.entries.last().unwrap().feedback.as_deref(), Some("edited"));
        let stored = task.agent_requests.iter().find(|r| r.id == id).unwrap();
        assert_eq!(stored.decision.as_ref().unwrap().feedback.as_deref(), Some("edited"));
    }

    let same = crate::commands::agent_requests::decide(&local.state, local.task_id, id, &shown, true, Some(" edited "))
        .await
        .expect("identical replay");
    assert_eq!(same.task.human_review.entries.len(), 1);
    let other = crate::commands::agent_requests::decide(&local.state, local.task_id, id, &shown, true, Some("different"))
        .await
        .expect_err("conflicting replay");
    assert!(other.contains("different feedback"), "{other}");
    let after = current(&local.state, local.task_id).await.unwrap();
    assert_eq!(after.human_review.entries.len(), 1);
    let stored = after.agent_requests.iter().find(|r| r.id == id).unwrap();
    assert_eq!(stored.decision.as_ref().unwrap().feedback.as_deref(), Some("edited"));
}

/// Retained multibyte proposals cannot push the review answer past the
/// transport frame limit, and the current approval and candidate stay in it.
#[test]
fn retained_feedback_is_bounded_in_a_review_answer() {
    let text = "é".repeat(crate::commands::human_review::MAX_FEEDBACK_CHARS);
    let mut requests = serde_json::Value::Array(
        (0..50)
            .map(|i| {
                serde_json::json!({
                    "id": i, "state": if i == 49 { "pending" } else { "confirmed" },
                    "feedback": text, "decision": { "feedback": text },
                })
            })
            .collect(),
    );
    let unbounded = serde_json::to_string(&requests).unwrap().len();
    assert!(unbounded as u64 > slashit_ipc::protocol::MAX_REQUEST_BYTES);
    crate::commands::agent_requests::bound_retained_feedback(&mut requests, 256 * 1024);
    let bounded = serde_json::to_string(&requests).unwrap().len();
    assert!((bounded as u64) < slashit_ipc::protocol::MAX_REQUEST_BYTES / 2, "{bounded}");
    let list = requests.as_array().unwrap();
    assert_eq!(list[49]["feedback"].as_str().unwrap().chars().count(), text.chars().count());
    assert!(list[0]["feedback"].is_null());
    assert_eq!(list[0]["feedback_omitted_chars"], text.chars().count());
}

/// Valid proposals whose text escapes on the wire (each control character is
/// six bytes of JSON) keep the final serialized response within the frame
/// limit, while the pending request, the candidate and the persisted feedback
/// stay whole.
#[tokio::test]
async fn escape_heavy_feedback_keeps_the_serialized_review_answer_in_the_frame() {
    use crate::domain::agent_request::{AgentRequest, HumanDecision, RequestedOperation};
    use crate::domain::task::{HumanReviewDecision, HumanReviewEntry};

    let local = local_project().await;
    let shown = git(&local.worktree, &["rev-parse", "HEAD"]);
    let now = chrono::Utc::now();
    // Each character serializes as `\u0001`: six bytes for one raw byte.
    let escaped = "\u{1}".repeat(MAX_FEEDBACK_CHARS);
    {
        let mut tasks = local.state.task.tasks.write().await;
        let task = tasks.get_mut(&local.task_id).unwrap();
        let arrival = task.human_review.arrivals;
        // Decisions from an earlier arrival, so they are history and do not
        // decide the current arrival.
        for sequence in 1..=40u32 {
            task.human_review.entries.push(HumanReviewEntry {
                sequence,
                arrival: arrival - 1,
                decision: HumanReviewDecision::ChangesRequested,
                feedback: Some(escaped.clone()),
                decided_at: now,
                approved_tip: None,
                tip_reconfirmed: false,
            });
        }
        // Confirmed requests from the same arrival, each with its own decision.
        for i in 0..49 {
            let mut request = AgentRequest::new(
                RequestedOperation::RequestChanges,
                shown.clone(),
                arrival,
                format!("reviewer-{i}"),
                now,
            );
            request.feedback = Some(escaped.clone());
            request.decision = Some(HumanDecision {
                authorized: true,
                decided_at: now,
                feedback: Some(escaped.clone()),
                expires_at: None,
            });
            task.agent_requests.push(request);
        }
        local.state.storage.save_project_tasks(local.project_id, std::slice::from_ref(task)).unwrap();
    }
    let (_, pending_id) = filed_request(&local, &escaped).await;

    let answer = crate::commands::agent_requests::review_state(&local.state, local.task_id)
        .await
        .expect("the review answer");
    let wire = serde_json::to_string(&slashit_ipc::protocol::IpcResponse::success(answer.clone()))
        .unwrap();
    assert!(
        (wire.len() as u64 + 1) <= slashit_ipc::protocol::MAX_REQUEST_BYTES,
        "the serialized answer is {} bytes",
        wire.len()
    );

    // The candidate is still the one the answer names.
    assert_eq!(answer["approval"]["branch_tip"].as_str(), Some(shown.as_str()));
    // The pending request is kept whole.
    let requests = answer["requests"].as_array().unwrap();
    let pending = requests.iter().find(|r| r["id"] == pending_id.to_string()).unwrap();
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["feedback"].as_str(), Some(escaped.as_str()));
    // The bound did fire, so some retained feedback was reduced in the answer.
    assert!(requests.iter().any(|r| r["feedback_omitted_chars"] == MAX_FEEDBACK_CHARS));
    // Persisted records keep every proposal and decision whole.
    let stored = on_disk(&local.state, local.project_id, local.task_id);
    assert_eq!(stored.agent_requests.len(), 50);
    assert!(stored.agent_requests.iter().all(|r| r.feedback.as_deref() == Some(escaped.as_str())));
    assert_eq!(stored.human_review.entries.len(), 40);
    assert!(stored
        .human_review
        .entries
        .iter()
        .all(|e| e.feedback.as_deref() == Some(escaped.as_str())));
}
