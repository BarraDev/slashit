use super::*;
use crate::commands::human_review::approve_shown;

const PR_URL: &str = "https://github.com/testorg/testrepo/pull/7";

fn point_origin_at_github(repo: &RepoFixture) {
    git(
        &repo.checkout,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/testorg/testrepo.git",
        ],
    );
    git(
        &repo.checkout,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            repo.remote.to_str().unwrap(),
        ],
    );
}

fn create_branch(repo: &RepoFixture, branch: &str) -> String {
    git(&repo.checkout, &["branch", branch, "main"]);
    git(&repo.checkout, &["rev-parse", branch])
}

async fn task_json(state: &crate::AppState, task_id: Uuid) -> serde_json::Value {
    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .expect("the task exists");
    serde_json::to_value(task).expect("a task serializes")
}

#[tokio::test(flavor = "multi_thread")]
async fn generic_pr_creation_refuses_an_unapproved_human_review_task_without_side_effects() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-unreviewed");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-unreviewed"),
        TaskStatus::HumanReview,
    )
    .await;
    let before = task_json(&state, task_id).await;

    let first = create_pr_inner(&state, &task_id.to_string()).await;
    let second = create_pr_inner(&state, &task_id.to_string()).await;

    assert!(
        first.is_err(),
        "an unapproved Human Review task must be refused, got {first:?}"
    );
    assert_eq!(
        first, second,
        "a repeated refused request must give the same answer"
    );
    assert_eq!(
        repo.remote_has_branch("task-unreviewed"),
        None,
        "a refused request must not push"
    );
    let log = mock.read_log();
    assert!(
        !log.contains("pr\ncreate"),
        "a refused request must not open a pull request: {log}"
    );
    assert_eq!(
        task_json(&state, task_id).await,
        before,
        "a refused request must leave the task, its history and its checkout as they were"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_creation_refuses_the_unreviewed_task_and_still_delivers_the_eligible_one() {
    let _guard = PATH_LOCK.lock().await;
    let unreviewed = RepoFixture::new();
    point_origin_at_github(&unreviewed);
    create_branch(&unreviewed, "task-unreviewed");
    let eligible = RepoFixture::new();
    point_origin_at_github(&eligible);
    let eligible_sha = create_branch(&eligible, "task-done");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let refused_id = seed_task(
        &state,
        unreviewed.checkout.to_str().unwrap(),
        Some("task-unreviewed"),
        TaskStatus::HumanReview,
    )
    .await;
    let done_id = seed_task(
        &state,
        eligible.checkout.to_str().unwrap(),
        Some("task-done"),
        TaskStatus::Done,
    )
    .await;

    let outcomes =
        bulk_create_prs_inner(&state, &[refused_id.to_string(), done_id.to_string()]).await;

    assert_eq!(outcomes.len(), 2);
    assert_eq!(
        outcomes[0].pr_url, None,
        "the unreviewed task must get no pull request: {outcomes:?}"
    );
    assert!(
        outcomes[0].error.is_some(),
        "the unreviewed task must report a refusal: {outcomes:?}"
    );
    assert_eq!(
        outcomes[1].error, None,
        "the eligible task must still be delivered: {outcomes:?}"
    );
    assert_eq!(outcomes[1].pr_url.as_deref(), Some(PR_URL));
    assert_eq!(unreviewed.remote_has_branch("task-unreviewed"), None);
    assert_eq!(
        eligible.remote_has_branch("task-done").as_deref(),
        Some(eligible_sha.as_str())
    );
    assert_eq!(mock.read_log().matches("pr\ncreate").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_human_review_task_still_delivers_through_the_generic_path() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-approved");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-approved"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("the approval is recorded");

    let url = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect("an approved Human Review task is delivered");

    assert_eq!(url, PR_URL);
    assert_eq!(
        repo.remote_has_branch("task-approved").as_deref(),
        Some(sha.as_str())
    );
    assert_eq!(mock.read_log().matches("pr\ncreate").count(), 1);
}

/// An AI review's fix stage moves the task to Human Review while the
/// pull request flow is ending it. The status read before that point
/// was AiReview, so the check made after the owners are ended must
/// refuse the request before anything is pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_that_moves_the_task_to_human_review_while_ended_is_refused_before_any_push() {
    use crate::test_helpers::attach_test_executor;
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-review-race");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-review-race"),
        TaskStatus::AiReview,
    )
    .await;
    let executor = attach_test_executor(&state);
    executor
        .register_fake_reviewing_owner_writing_human_review_for_test(
            task_id,
            state.task.tasks.clone(),
        )
        .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert!(
        result.is_err(),
        "the request must be refused, got {result:?}"
    );
    assert_eq!(
        repo.remote_has_branch("task-review-race"),
        None,
        "nothing may be pushed"
    );
    assert!(
        !mock.read_log().contains("pr\ncreate"),
        "no pull request may be opened"
    );
    assert_eq!(
        state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .map(|t| t.status.clone()),
        Some(TaskStatus::HumanReview),
        "the review's own write is left as it was"
    );
}

/// Approval and a generic request race on the task's lifecycle lease.
/// The gate holds whichever order they take: a delivery that happens
/// is always covered by an approval that is still current afterwards,
/// and a refused request publishes nothing. This is an outcome check
/// over several rounds, not a proof of one schedule.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_racing_a_generic_request_never_delivers_without_one() {
    let _guard = PATH_LOCK.lock().await;
    for round in 0..8 {
        let repo = RepoFixture::new();
        point_origin_at_github(&repo);
        let sha = create_branch(&repo, "task-race");
        let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(
            &state,
            repo.checkout.to_str().unwrap(),
            Some("task-race"),
            TaskStatus::HumanReview,
        )
        .await;

        let id = task_id.to_string();
        let (generic, approval) = tokio::join!(
            create_pr_inner(&state, &id),
            approve_shown(&state, task_id, false),
        );
        let approved_now = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .is_some_and(|t| t.human_review.is_approved());
        let published = repo.remote_has_branch("task-race");

        match generic {
            Ok(_) => {
                assert!(
                    approval.is_ok() && approved_now,
                    "round {round}: a delivery must be covered by an approval that is current afterwards \
                             (approval: {approval:?})"
                );
                assert_eq!(published.as_deref(), Some(sha.as_str()), "round {round}");
            }
            Err(_) => {
                assert_eq!(
                    published, None,
                    "round {round}: a refused request must not push"
                );
                assert!(!mock.read_log().contains("pr\ncreate"), "round {round}");
            }
        }
    }
}
