use super::*;
use crate::commands::human_review::{approve_again, approve_shown, retry_delivery, PrDelivery};

const PR_URL: &str = "https://github.com/testorg/testrepo/pull/7";

/// An agent's side of review and delivery, driven through the
/// control channel's dispatcher, against the person's side, which
/// only the desktop command reaches.
mod agent_delivery {
    use super::*;
    use crate::commands::agent_requests::{decide, AgentRequestView};
    use crate::domain::agent_request::{RequestState, RequestUse, UseOutcome};
    use crate::ipc::{AppAccess, IpcContext, PeerContext};
    use slashit_ipc::{IpcRequest, IpcResponse};
    use std::sync::Arc;

    const BRANCH: &str = "task-agent";

    struct TestApp {
        state: Arc<crate::AppState>,
        desktop: bool,
    }

    impl AppAccess for TestApp {
        fn state(&self) -> &crate::AppState {
            &self.state
        }

        fn shows_requests_to_a_person(&self) -> bool {
            self.desktop
        }
    }

    struct Fx {
        repo: RepoFixture,
        mock: MockGh,
        state: Arc<crate::AppState>,
        _tmp: tempfile::TempDir,
        ctx: IpcContext,
        task_id: Uuid,
        commit: String,
        // Last, so it is dropped last: `mock` restores `PATH`
        // while the lock is still held.
        _guard: tokio::sync::MutexGuard<'static, ()>,
    }

    fn context(state: &Arc<crate::AppState>, desktop: bool) -> IpcContext {
        let mut ctx = crate::test_helpers::ipc_test_context_with_recovery(
            state.paths.clone(),
            state.storage.clone(),
            state.resource_recovery.clone(),
        );
        ctx.app = Some(Arc::new(TestApp {
            state: state.clone(),
            desktop,
        }));
        ctx
    }

    async fn fixture() -> Fx {
        let guard = PATH_LOCK.lock().await;
        let repo = RepoFixture::new();
        point_origin_at_github(&repo);
        let commit = create_branch(&repo, BRANCH);
        let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
        let (state, _tmp) = build_test_state().await;
        let state = Arc::new(state);
        let task_id = seed_task(
            &state,
            repo.checkout.to_str().unwrap(),
            Some(BRANCH),
            TaskStatus::HumanReview,
        )
        .await;
        let ctx = context(&state, true);
        Fx {
            _guard: guard,
            repo,
            mock,
            state,
            _tmp,
            ctx,
            task_id,
            commit,
        }
    }

    impl Fx {
        async fn send(&self, request: IpcRequest) -> IpcResponse {
            let peer = PeerContext {
                endpoint: slashit_ipc::Endpoint::Unix {
                    path: "/unused".into(),
                },
                os_verified: true,
            };
            crate::ipc::handlers::dispatch(request, &self.ctx, &peer)
                .await
                .response
        }

        async fn ask(&self, operation: &str) -> IpcResponse {
            self.send(IpcRequest::RequestOperation {
                task_id: self.task_id.to_string(),
                operation: operation.to_string(),
                commit: self.commit.clone(),
                actor: "asking-agent".to_string(),
                feedback: None,
            })
            .await
        }

        async fn ask_changes(&self, feedback: &str) -> IpcResponse {
            self.send(IpcRequest::RequestOperation {
                task_id: self.task_id.to_string(),
                operation: "request_changes".to_string(),
                commit: self.commit.clone(),
                actor: "asking-agent".to_string(),
                feedback: Some(feedback.to_string()),
            })
            .await
        }

        async fn person_confirms(&self, id: Uuid, text: &str) -> Result<AgentRequestView, String> {
            decide(&self.state, self.task_id, id, &self.commit, true, Some(text))
                .await
                .map(|outcome| outcome.request)
        }

        async fn asked(&self, operation: &str) -> Uuid {
            let reply = self.ask(operation).await;
            assert!(reply.ok, "{:?}", reply.error);
            Uuid::parse_str(reply.data["id"].as_str().expect("an id")).unwrap()
        }

        async fn open(&self, task_id: Uuid, request_id: Uuid) -> IpcResponse {
            self.send(IpcRequest::OpenPr {
                task_id: task_id.to_string(),
                request_id: request_id.to_string(),
                actor: "executing-agent".to_string(),
            })
            .await
        }

        async fn refused(&self, request_id: Uuid, why: &str) {
            let reply = self.open(self.task_id, request_id).await;
            assert!(!reply.ok, "expected a refusal: {:?}", reply.data);
            let error = reply.error.unwrap_or_default();
            assert!(error.contains(why), "{error}");
        }

        async fn person(&self, id: Uuid, yes: bool) -> Result<AgentRequestView, String> {
            decide(&self.state, self.task_id, id, &self.commit, yes, None)
                .await
                .map(|outcome| outcome.request)
        }

        async fn approve_in_panel(&self) {
            approve_shown(&self.state, self.task_id, false)
                .await
                .expect("approved");
        }

        /// A person approves in the panel, then authorizes the
        /// agent's request to open the pull request.
        async fn authorized(&self) -> Uuid {
            self.approve_in_panel().await;
            let id = self.asked("open_pr").await;
            self.person(id, true).await.expect("authorized");
            id
        }

        async fn task(&self) -> Task {
            self.state.task.tasks.read().await[&self.task_id].clone()
        }

        async fn saved(&self) -> Task {
            let project_id = self.task().await.project_id;
            on_disk(&self.state, project_id, self.task_id)
        }

        async fn amend(&self, change: impl Fn(&mut Task) + Send + Sync) {
            let id = self.task_id;
            crate::lifecycle::record(&self.state.task.tasks, &self.state.storage, id, &|staged| {
                change(staged.get_mut(&id).unwrap())
            })
            .await
            .expect("saved");
        }

        fn move_branch(&self, to: &str) {
            let name = format!("refs/heads/{BRANCH}");
            git(&self.repo.checkout, &["update-ref", &name, to]);
        }

        fn commit_on_branch(&self) {
            let tree = format!("{}^{{tree}}", self.commit);
            let later = git(
                &self.repo.checkout,
                &["commit-tree", "-m", "late", "-p", &self.commit, &tree],
            );
            self.move_branch(&later);
        }

        fn pr_creates(&self) -> usize {
            self.mock.read_log().matches("pr\ncreate\n").count()
        }

        fn nothing_was_published(&self) {
            assert_eq!(self.repo.remote_has_branch(BRANCH), None);
            assert_eq!(self.pr_creates(), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unconfirmed_agent_request_publishes_and_approves_nothing() {
        let fx = fixture().await;

        // No approved commit: the request to open a PR is refused.
        let reply = fx.ask("open_pr").await;
        assert!(!reply.ok);
        let error = reply.error.unwrap_or_default();
        assert!(
            error.contains("not approved exactly this commit"),
            "{error}"
        );

        // Asking for approval records a question, never an approval.
        let approval = fx.asked("approve").await;
        assert!(fx.saved().await.human_review.entries.is_empty());
        fx.refused(approval, "does not authorize opening").await;
        fx.refused(Uuid::new_v4(), "no such request").await;

        fx.person(approval, true)
            .await
            .expect("approved by a person");
        let id = fx.asked("open_pr").await;
        fx.refused(id, "has not authorized").await;
        fx.person(id, false).await.expect("refused by a person");
        fx.refused(id, "refused this request").await;
        assert!(!fx.ask("open_pr").await.ok, "a refusal is not asked again");
        fx.nothing_was_published();
    }

    fn request_id(reply: &IpcResponse) -> Uuid {
        assert!(reply.ok, "{:?}", reply.error);
        Uuid::parse_str(reply.data["id"].as_str().expect("an id")).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn filing_a_request_for_changes_changes_nothing_and_keeps_the_feedback() {
        let fx = fixture().await;
        let before = fx.task().await;
        assert!(!fx.ask_changes("  ").await.ok, "feedback is required");
        assert!(!fx.ask("request_changes").await.ok, "feedback is required");
        let id = request_id(&fx.ask_changes("fix the parser").await);
        assert_eq!(request_id(&fx.ask_changes("fix the parser").await), id, "a lost reply is retried");
        let other = fx.ask_changes("something else").await;
        assert!(!other.ok, "a duplicate with other text is refused");

        let saved = fx.saved().await;
        assert_eq!(saved.status, TaskStatus::HumanReview);
        assert_eq!(saved.human_review.entries, before.human_review.entries);
        assert_eq!(saved.agent_requests.len(), 1);
        assert_eq!(saved.agent_requests[0].feedback.as_deref(), Some("fix the parser"));
        assert!(saved.agent_requests[0].decision.is_none());
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirming_sends_the_edited_text_through_request_changes_once() {
        let fx = fixture().await;
        let id = request_id(&fx.ask_changes("fix the parser").await);
        assert!(fx.person_confirms(id, "  ").await.is_err(), "empty text is not a confirmation");
        assert_eq!(fx.saved().await.status, TaskStatus::HumanReview);

        let confirmed = fx.person_confirms(id, "  fix the lexer instead \n").await.expect("confirmed");
        assert_eq!(confirmed.state, RequestState::Confirmed);
        let saved = fx.saved().await;
        assert_eq!(saved.status, TaskStatus::Queue);
        assert_eq!(saved.human_review.pending_feedback(), ["fix the lexer instead"]);
        let request = &saved.agent_requests[0];
        assert_eq!(request.feedback.as_deref(), Some("fix the parser"), "the proposal is kept");
        let decision = request.decision.as_ref().unwrap();
        assert_eq!(decision.feedback.as_deref(), Some("fix the lexer instead"));
        assert!(request.invalidated_at.is_none());
        assert_eq!(saved.human_review.entries.len(), 1);

        // A retried click answers the same decision, and changes nothing.
        let again = fx.person_confirms(id, "fix the lexer instead").await.expect("a retried click");
        assert_eq!(again.request.decision, confirmed.request.decision);
        let conflicting = fx.person_confirms(id, "other").await.expect_err("different text");
        assert!(conflicting.contains("different feedback"), "{conflicting}");
        assert_eq!(fx.saved().await.agent_requests[0].decision, confirmed.request.decision);
        assert!(fx.person(id, false).await.is_err(), "already decided");
        assert_eq!(fx.saved().await.human_review.entries.len(), 1);
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn declining_a_request_for_changes_leaves_the_task_in_review() {
        let fx = fixture().await;
        let id = request_id(&fx.ask_changes("fix").await);
        let declined = fx.person(id, false).await.expect("declined");
        assert_eq!(declined.state, RequestState::Refused);
        let saved = fx.saved().await;
        assert_eq!(saved.status, TaskStatus::HumanReview);
        assert!(saved.human_review.entries.is_empty());
        assert!(fx.person_confirms(id, "fix").await.is_err());
        assert!(!fx.ask_changes("fix").await.ok, "a refusal is not asked again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_for_changes_on_a_moved_branch_cannot_be_confirmed() {
        let fx = fixture().await;
        let id = request_id(&fx.ask_changes("fix").await);
        fx.commit_on_branch();
        let refusal = fx.person_confirms(id, "fix").await.expect_err("moved");
        assert!(refusal.contains("no longer at the commit"), "{refusal}");
        let saved = fx.saved().await;
        assert_eq!(saved.status, TaskStatus::HumanReview);
        assert!(saved.agent_requests[0].invalidated_at.is_some());
        assert!(saved.human_review.entries.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_request_for_changes_cannot_be_confirmed() {
        let fx = fixture().await;
        let id = request_id(&fx.ask_changes("fix").await);
        let past = chrono::Utc::now() - chrono::Duration::seconds(1);
        fx.amend(move |t| t.agent_requests[0].expires_at = past).await;
        assert!(fx.person_confirms(id, "fix").await.is_err());
        assert_eq!(fx.saved().await.status, TaskStatus::HumanReview);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_for_changes_from_an_earlier_arrival_cannot_be_confirmed() {
        let fx = fixture().await;
        let id = request_id(&fx.ask_changes("fix").await);
        fx.amend(|t| t.human_review.record_arrival()).await;
        assert!(fx.person_confirms(id, "fix").await.is_err());
        assert_eq!(fx.saved().await.status, TaskStatus::HumanReview);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_approved_task_takes_no_request_for_changes_until_it_is_reopened() {
        let fx = fixture().await;
        fx.approve_in_panel().await;
        let refused = fx.ask_changes("fix").await;
        assert!(!refused.ok);
        assert!(refused.error.unwrap_or_default().contains("already recorded"));

        // Published, and back in review through the supported operation.
        fx.amend(|t| {
            t.status = TaskStatus::PrCreated;
            t.pr_url = Some(PR_URL.to_string());
        })
        .await;
        assert!(!fx.ask_changes("fix").await.ok, "not in Human Review");
        crate::commands::human_review::reopen_review(&fx.state, fx.task_id)
            .await
            .expect("reopened");
        let id = request_id(&fx.ask_changes("fix the published one").await);
        fx.person_confirms(id, "fix the published one").await.expect("confirmed");
        let saved = fx.saved().await;
        assert_eq!(saved.status, TaskStatus::Queue);
        assert_eq!(saved.pr_url.as_deref(), Some(PR_URL));
        assert_eq!(saved.human_review.pending_feedback(), ["fix the published one"]);
        assert!(
            saved.human_review.entries.iter().any(|e| e.approved_tip.as_deref() == Some(fx.commit.as_str())),
            "the earlier approval stays in the history"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_request_is_recorded_only_by_the_persons_decision() {
        let fx = fixture().await;
        let id = fx.asked("approve").await;
        assert_eq!(fx.asked("approve").await, id, "a lost reply is retried");

        let first = fx.person(id, true).await.expect("approved");
        assert_eq!(first.state, RequestState::Approved);
        let again = fx.person(id, true).await.expect("a retried click");
        assert_eq!(again.request.decision, first.request.decision);
        assert!(fx.person(id, false).await.is_err());

        let saved = fx.saved().await;
        assert_eq!(saved.human_review.approved_tip(), Some(fx.commit.as_str()));
        assert_eq!(saved.human_review.entries.len(), 1);
        assert_eq!(saved.agent_requests.len(), 1);
        assert_eq!(saved.agent_requests[0].requested_by, "asking-agent");
        assert!(saved.agent_requests[0].used.is_none());
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_authorization_opens_one_pull_request_and_cannot_be_replayed() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        // The authorization must be consumed on disk before the push.
        let at_push = Arc::new(std::sync::Mutex::new(None::<RequestUse>));
        {
            let (seen, storage) = (at_push.clone(), fx.state.storage.clone());
            let (project_id, task_id) = (fx.task().await.project_id, fx.task_id);
            crate::commands::pr::before_gate_hook::arm(
                fx.repo.checkout.to_str().unwrap(),
                move || {
                    let tasks = storage.load_project_tasks(project_id).unwrap();
                    let task = tasks.into_iter().find(|t| t.id == task_id).unwrap();
                    *seen.lock().unwrap() = task.agent_requests[0].used.clone();
                },
            );
        }

        let reply = fx.open(fx.task_id, id).await;
        assert!(reply.ok, "{:?}", reply.error);
        let consumed = at_push.lock().unwrap().clone().expect("consumed first");
        assert_eq!(consumed.outcome, None);
        assert_eq!(
            fx.repo.remote_has_branch(BRANCH).as_deref(),
            Some(fx.commit.as_str())
        );

        fx.refused(id, "already used").await;
        assert_eq!(fx.pr_creates(), 1);

        // The person's decision and the executing agent are told apart.
        let request = fx.saved().await.agent_requests[0].clone();
        assert!(request.decision.expect("the person").authorized);
        assert_eq!(request.requested_by, "asking-agent");
        let used = request.used.expect("the use");
        assert_eq!(used.executed_by, "executing-agent");
        assert_eq!(
            used.outcome,
            Some(UseOutcome::PrOpened {
                url: PR_URL.to_string()
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_executions_of_one_authorization_publish_once() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        let (a, b) = tokio::join!(fx.open(fx.task_id, id), fx.open(fx.task_id, id));
        assert_ne!(a.ok, b.ok, "{:?} {:?}", a.error, b.error);
        assert_eq!(fx.pr_creates(), 1);
    }

    /// The process ended after consuming the authorization and
    /// before recording an outcome. What the board holds is what a
    /// restart loads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_crash_after_consumption_leaves_nothing_to_use_again() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        fx.amend(|t| {
            t.agent_requests[0].used = Some(RequestUse {
                executed_by: "executing-agent".to_string(),
                started_at: chrono::Utc::now(),
                outcome: None,
            });
        })
        .await;
        let loaded = fx.saved().await;
        fx.state.task.tasks.write().await.insert(fx.task_id, loaded);

        fx.refused(id, "already used").await;
        fx.person(id, true)
            .await
            .expect("repeating a click is harmless");
        fx.refused(id, "already used").await;
        fx.nothing_was_published();
    }

    /// What the board is told waits for a person, through each way a
    /// request stops waiting.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_request_still_waiting_for_a_person_is_listed_as_pending() {
        async fn listed(fx: &Fx) -> Vec<(Uuid, Uuid)> {
            crate::commands::agent_requests::pending_requests(&fx.state)
                .await
                .into_iter()
                .map(|r| (r.task_id, r.request.id))
                .collect()
        }
        let fx = fixture().await;
        assert!(listed(&fx).await.is_empty());

        // Answered.
        fx.approve_in_panel().await;
        let id = fx.asked("open_pr").await;
        assert_eq!(listed(&fx).await, [(fx.task_id, id)]);
        fx.person(id, true).await.expect("authorized");
        assert!(listed(&fx).await.is_empty(), "the agent's turn, not a person's");

        // Expired.
        fx.amend(|t| {
            t.agent_requests.clear();
        })
        .await;
        fx.asked("open_pr").await;
        let past = chrono::Utc::now() - chrono::Duration::seconds(1);
        fx.amend(move |t| t.agent_requests[0].expires_at = past).await;
        assert!(listed(&fx).await.is_empty());

        // Refused.
        fx.amend(|t| t.agent_requests.clear()).await;
        let id = fx.asked("open_pr").await;
        fx.person(id, false).await.expect("refused");
        assert!(listed(&fx).await.is_empty());

        // Cancelled: the branch leaves the commit, then the task leaves review.
        fx.amend(|t| t.agent_requests.clear()).await;
        let id = fx.asked("open_pr").await;
        fx.commit_on_branch();
        assert!(listed(&fx).await.is_empty());
        fx.move_branch(&fx.commit);
        assert_eq!(listed(&fx).await, [(fx.task_id, id)], "a read records nothing");

        // A branch that cannot be read is not a deleted one.
        let loose = fx.repo.checkout.join(".git/refs/heads").join(BRANCH);
        std::fs::write(&loose, "not-an-object\n").expect("break the ref");
        assert_eq!(listed(&fx).await, [(fx.task_id, id)]);
        // Git will not update a broken ref, so the file is written back.
        std::fs::write(&loose, format!("{}\n", fx.commit)).expect("restore the ref");

        // The branch is deleted: nothing can authorize the request.
        git(&fx.repo.checkout, &["update-ref", "-d", &format!("refs/heads/{BRANCH}")]);
        assert!(listed(&fx).await.is_empty());
        let drawer = crate::commands::agent_requests::requests(&fx.state, fx.task_id)
            .await
            .expect("requests");
        assert_eq!(
            drawer[0].state,
            crate::domain::agent_request::RequestState::Invalidated
        );
        fx.move_branch(&fx.commit);
        assert_eq!(listed(&fx).await, [(fx.task_id, id)]);
        fx.amend(|t| t.status = TaskStatus::Backlog).await;
        assert!(listed(&fx).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_that_moves_after_authorization_invalidates_it_for_good() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        fx.commit_on_branch();

        fx.refused(id, "no longer at the commit").await;
        assert!(fx.saved().await.agent_requests[0].invalidated_at.is_some());

        fx.move_branch(&fx.commit);
        fx.refused(id, "no longer valid").await;
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_that_moves_before_the_decision_cannot_be_approved_by_it() {
        let fx = fixture().await;
        let id = fx.asked("approve").await;
        fx.commit_on_branch();

        let refusal = fx.person(id, true).await.expect_err("moved");
        assert!(refusal.contains("no longer at the commit"), "{refusal}");
        let saved = fx.saved().await;
        assert!(saved.human_review.entries.is_empty());
        assert!(saved.agent_requests[0].decision.is_none());
        assert!(saved.agent_requests[0].invalidated_at.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_request_or_authorization_is_refused() {
        let fx = fixture().await;
        let past = chrono::Utc::now() - chrono::Duration::seconds(1);
        let id = fx.authorized().await;
        fx.amend(move |t| {
            t.agent_requests[0].decision.as_mut().unwrap().expires_at = Some(past);
        })
        .await;
        fx.refused(id, "expired").await;

        // A request nobody decided in time cannot be decided.
        let next = fx.asked("open_pr").await;
        fx.amend(move |t| t.agent_requests[1].expires_at = past)
            .await;
        assert!(fx.person(next, true).await.is_err());
        fx.refused(next, "expired").await;
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_authorization_does_not_transfer() {
        let fx = fixture().await;
        fx.approve_in_panel().await;
        let id = fx.asked("open_pr").await;
        let other = "89abcdef0123456789abcdef0123456789abcdef";
        assert!(
            decide(&fx.state, fx.task_id, id, other, true, None)
                .await
                .is_err(),
            "a decision names the commit that was shown"
        );
        fx.person(id, true).await.expect("authorized");

        // Another Task, even one on the same branch and commit.
        let mut twin = fx.task().await;
        twin.id = Uuid::new_v4();
        twin.agent_requests.clear();
        let twin_id = twin.id;
        fx.state.task.tasks.write().await.insert(twin_id, twin);
        let reply = fx.open(twin_id, id).await;
        let error = reply.error.unwrap_or_default();
        assert!(error.contains("no such request"), "{error}");

        // The same commit approved again after the Task went back to work.
        let commit = fx.commit.clone();
        fx.amend(move |t| {
            t.human_review.record_arrival();
            t.human_review
                .approve(Some(commit.clone()), chrono::Utc::now());
        })
        .await;
        fx.refused(id, "no longer valid").await;
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_human_review_retires_requests_a_return_cannot_revive() {
        let fx = fixture().await;
        // Undecided: an approval nobody answered.
        let undecided = fx.asked("approve").await;
        fx.amend(|t| t.status = TaskStatus::Backlog).await;
        assert!(fx.saved().await.agent_requests[0].invalidated_at.is_some());
        fx.amend(|t| t.status = TaskStatus::HumanReview).await;
        assert!(fx.person(undecided, true).await.is_err());
        assert!(fx.saved().await.human_review.entries.is_empty());

        // Authorized and unused.
        let authorized = fx.authorized().await;
        fx.amend(|t| t.status = TaskStatus::Backlog).await;
        fx.amend(|t| t.status = TaskStatus::HumanReview).await;
        fx.refused(authorized, "no longer valid").await;
        fx.nothing_was_published();
    }

    /// Makes one later board write of this thread fail at `stage`,
    /// counting from the first write after `gh` is asked to open
    /// the pull request: `skip` writes are let through.
    fn fail_after_pr_create(fx: &Fx, stage: slashit_durable_fs::Stage, skip: u32) {
        crate::commands::pr::after_slug_hook::arm(fx.repo.checkout.to_str().unwrap(), move || {
            // Fires once; dropping the guard would disarm it.
            std::mem::forget(slashit_durable_fs::fault::fail_after(
                stage,
                std::io::ErrorKind::Other,
                skip,
            ));
        });
    }

    async fn used_outcome(fx: &Fx) -> UseOutcome {
        let request = fx.task().await.agent_requests[0].clone();
        request.used.expect("used").outcome.expect("an outcome")
    }

    // The fault injection is per thread, so these run on one.
    #[tokio::test]
    async fn a_pull_request_that_could_not_be_recorded_is_reported_as_open() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        fail_after_pr_create(&fx, slashit_durable_fs::Stage::Replace, 0);

        let reply = fx.open(fx.task_id, id).await;
        let error = reply.error.unwrap_or_default();
        assert!(!reply.ok);
        assert!(error.contains("The pull request is at"), "{error}");
        assert!(error.contains("could not record it"), "{error}");
        assert!(!error.contains("nothing was pushed"), "{error}");
        assert!(matches!(
            used_outcome(&fx).await,
            UseOutcome::PrUnsettled { url, .. } if url == PR_URL
        ));
        fx.refused(id, "already used").await;

        // A new authorization does not open a second pull request:
        // the request left unconfirmed on the Task blocks it.
        let next = fx.asked("open_pr").await;
        fx.person(next, true).await.expect("authorized");
        assert!(!fx.open(fx.task_id, next).await.ok);
        assert_eq!(fx.pr_creates(), 1);
    }

    #[tokio::test]
    async fn a_pull_request_link_not_confirmed_durable_says_it_is_saved() {
        let fx = fixture().await;
        let id = fx.authorized().await;
        fail_after_pr_create(&fx, slashit_durable_fs::Stage::SyncDirectory, 0);

        let reply = fx.open(fx.task_id, id).await;
        let error = reply.error.unwrap_or_default();
        assert!(error.contains("saved but not confirmed durable"), "{error}");
        assert!(!error.contains("could not record it"), "{error}");
        assert_eq!(fx.saved().await.authoritative_pr_url(), Some(PR_URL));
        assert!(matches!(
            used_outcome(&fx).await,
            UseOutcome::PrUnsettled { .. }
        ));
        fx.refused(id, "already used").await;
    }

    #[tokio::test]
    async fn an_outcome_that_cannot_be_saved_still_reports_the_pull_request() {
        for (stage, says) in [
            (
                slashit_durable_fs::Stage::Replace,
                "could not save this outcome",
            ),
            (
                slashit_durable_fs::Stage::SyncDirectory,
                "saved on the request, but not confirmed durable",
            ),
        ] {
            let fx = fixture().await;
            let id = fx.authorized().await;
            // After the link and the cleared delivery error.
            fail_after_pr_create(&fx, stage, 2);

            let reply = fx.open(fx.task_id, id).await;
            let error = reply.error.unwrap_or_default();
            assert!(error.contains("was opened at"), "{error}");
            assert!(error.contains(says), "{error}");
            fx.refused(id, "").await;
            assert_eq!(fx.pr_creates(), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_says_whether_a_push_was_started() {
        // The approval is withdrawn before git is spawned.
        let fx = fixture().await;
        let id = fx.authorized().await;
        let (state, task_id) = (fx.state.clone(), fx.task_id);
        crate::commands::pr::before_gate_hook::arm(fx.repo.checkout.to_str().unwrap(), move || {
            let mut tasks = state.task.tasks.try_write().expect("unlocked");
            tasks
                .get_mut(&task_id)
                .unwrap()
                .human_review
                .record_arrival();
        });
        let error = fx.open(fx.task_id, id).await.error.unwrap_or_default();
        assert!(error.contains("nothing was pushed"), "{error}");
        assert!(matches!(used_outcome(&fx).await, UseOutcome::Failed { .. }));
        fx.nothing_was_published();
        drop(fx);

        // Git is spawned and the push fails.
        let fx = fixture().await;
        let id = fx.authorized().await;
        let checkout = fx.repo.checkout.clone();
        crate::commands::pr::before_gate_hook::arm(fx.repo.checkout.to_str().unwrap(), move || {
            git(
                &checkout,
                &["remote", "set-url", "--push", "origin", "/nowhere"],
            );
        });
        let error = fx.open(fx.task_id, id).await.error.unwrap_or_default();
        assert!(error.contains("a push was started"), "{error}");
        assert!(matches!(
            used_outcome(&fx).await,
            UseOutcome::Unconfirmed { .. }
        ));
    }

    #[tokio::test]
    async fn writes_not_confirmed_durable_say_the_change_is_in_place() {
        use slashit_durable_fs::{fault, Stage};
        let fx = fixture().await;
        fx.approve_in_panel().await;
        let unsynced = || fault::fail_at(Stage::SyncDirectory, std::io::ErrorKind::Other);

        let guard = unsynced();
        let error = fx.ask("open_pr").await.error.unwrap_or_default();
        drop(guard);
        assert!(
            error.contains("is filed, but not confirmed durable"),
            "{error}"
        );
        let id = fx.asked("open_pr").await;
        assert_eq!(fx.task().await.agent_requests.len(), 1);

        let guard = unsynced();
        let error = fx.person(id, true).await.expect_err("unconfirmed");
        drop(guard);
        assert!(error.contains("recorded and in effect"), "{error}");

        // A consumption that may not survive publishes nothing.
        let guard = unsynced();
        let error = fx.open(fx.task_id, id).await.error.unwrap_or_default();
        drop(guard);
        assert!(error.contains("marked used"), "{error}");
        fx.refused(id, "already used").await;
        fx.nothing_was_published();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_headless_instance_files_no_request_and_reads_still_answer() {
        let mut fx = fixture().await;
        fx.ctx = context(&fx.state, false);
        let reply = fx.ask("approve").await;
        let error = reply.error.unwrap_or_default();
        assert!(error.contains("desktop app"), "{error}");

        let task_id = fx.task_id.to_string();
        let review = fx
            .send(IpcRequest::GetReviewState {
                task_id: task_id.clone(),
            })
            .await;
        assert!(review.ok, "{:?}", review.error);
        assert_eq!(review.data["approval"]["branch_tip"], fx.commit.as_str());
        let delivery = fx.send(IpcRequest::GetDeliveryState { task_id }).await;
        assert!(delivery.ok, "{:?}", delivery.error);
        assert_eq!(delivery.data["pull_request"], serde_json::Value::Null);
        assert!(fx.task().await.agent_requests.is_empty());
    }
}

/// `origin` reads as GitHub, as `gh` and the availability check
/// see it, while pushes still land in the fixture's local bare
/// repository.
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

fn on_disk(state: &crate::AppState, project_id: Uuid, task_id: Uuid) -> Task {
    state
        .storage
        .load_project_tasks(project_id)
        .expect("read the board back")
        .into_iter()
        .find(|t| t.id == task_id)
        .expect("the task is on disk")
}

async fn project_of(state: &crate::AppState, task_id: Uuid) -> Uuid {
    state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .unwrap()
        .project_id
}

/// The gate reads the approval synchronously. An unapproved task is
/// refused, an approved one passes, and a task map that cannot be read
/// at that instant is refused rather than assumed approved.
#[tokio::test(flavor = "multi_thread")]
async fn the_push_gate_approval_read_refuses_unapproved_and_fails_closed_when_locked() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-gate"),
        TaskStatus::HumanReview,
    )
    .await;

    let err = refuse_unless_still_approved_now(&state, task_id)
        .expect_err("an unapproved task must not be pushed");
    assert!(err.contains("no longer in Human Review"), "{err}");

    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .approve(
            Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            chrono::Utc::now(),
        );
    refuse_unless_still_approved_now(&state, task_id).expect("an approved task passes the gate");

    {
        let _held = state.task.tasks.write().await;
        let err = refuse_unless_still_approved_now(&state, task_id)
            .expect_err("a locked task map must fail closed");
        assert!(err.contains("could not be read"), "{err}");
    }
}

/// The two admissions differ in exactly one thing. For the same
/// unapproved Human Review Task, generic admission is refused and the
/// explicit publication admission is granted, and neither changes the
/// Task's Human Review record or status.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_explicit_publication_admission_passes_an_unapproved_human_review_task() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-admission"),
        TaskStatus::HumanReview,
    )
    .await;
    let before = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .expect("the seeded task");

    let refusal = reserve_task_for_pr_side_effect(&state, task_id)
        .await
        .err()
        .expect("generic admission refuses an unapproved Human Review task");
    assert!(refusal.contains("have not been approved"), "{refusal}");

    reserve_task_for_explicit_publication(&state, task_id)
        .await
        .expect("explicit publication admission is granted");

    let after = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .expect("the task");
    assert_eq!(
        after.human_review, before.human_review,
        "admission records no decision"
    );
    assert_eq!(after.status, TaskStatus::HumanReview);
}

/// A removed Project admits no pull request side effect: neither an
/// explicit publication, nor a republish, nor a recovery. The Task
/// itself is Done here, so only the Project decides.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_projects_task_admits_no_pull_request_side_effect() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-removed"),
        TaskStatus::Done,
    )
    .await;
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }

    let publication = reserve_task_for_explicit_publication(&state, task_id)
        .await
        .err()
        .expect("explicit publication refuses a removed Project's Task");
    assert_eq!(publication, crate::domain::project::PROJECT_REMOVED_REFUSAL);
    let republish = reserve_task_for_republish(&state, task_id)
        .await
        .err()
        .expect("republish refuses a removed Project's Task");
    assert_eq!(republish, crate::domain::project::PROJECT_REMOVED_REFUSAL);
    let generic = reserve_task_for_pr_side_effect(&state, task_id)
        .await
        .err()
        .expect("the generic admission refuses a removed Project's Task");
    assert_eq!(generic, crate::domain::project::PROJECT_REMOVED_REFUSAL);
}

/// Linking a pull request is the path `sync_existing_pr` takes with no
/// reservation at all, so the lease check is the only guard it has.
/// A removed Project's Task records nothing, and an active one links.
#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn linking_a_pull_request_refuses_a_removed_project_without_recording_it() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-link-removed"),
        TaskStatus::InProgress,
    )
    .await;
    let pr_url = "https://github.com/BarraDev/slashit/pull/9001";
    let before = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();

    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }
    match link_pr_to_task_reserved(&state, task_id, pr_url, None).await {
        Err(PrLinkFailure::NotRecorded(message)) => {
            assert_eq!(message, crate::domain::project::PROJECT_REMOVED_REFUSAL)
        }
        Err(_) => panic!("a removed Project's link was not refused as NotRecorded"),
        Ok(()) => panic!("a removed Project's Task accepted a pull request link"),
    }
    let after = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "a refused link changes no Task state or evidence"
    );
    assert_eq!(mock.read_log(), "", "the refusal comes before any gh call");

    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = None;
    }
    link_pr_to_task_reserved(&state, task_id, pr_url, None)
        .await
        .unwrap_or_else(|_| panic!("an active Project's Task links its pull request"));
}

/// Syncing review replies refuses a removed Project under the Task lease,
/// before any GitHub call: the fake `gh` records no invocation at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn syncing_review_replies_for_a_removed_project_makes_no_github_call() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-sync-removed"), TaskStatus::Done).await;
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }
    let app = tauri::test::mock_app();
    app.manage(state);

    let refusal = sync_pr_review_replies(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        Vec::new(),
    )
    .await
    .expect_err("a removed Project's review replies are not synced");

    assert_eq!(refusal, crate::domain::project::PROJECT_REMOVED_REFUSAL);
    assert_eq!(mock.read_log(), "", "no GitHub call was made");
}

/// Analyzing a removed Project's pull request is refused before the
/// checkout is read or GitHub is asked for review data, even when the
/// PR has no comments (the early return that would skip the lease).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn analyzing_a_removed_projects_comments_makes_no_github_call() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-analyze-removed"),
        TaskStatus::HumanReview,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/19".into());
    }
    let before = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }
    let app = tauri::test::mock_app();
    app.manage(state);

    let refusal = analyze_pr_comments(GuiMutation::untracked(), app.state(), task_id.to_string())
        .await
        .expect_err("a removed Project's comments are not analyzed");

    assert_eq!(refusal, crate::domain::project::PROJECT_REMOVED_REFUSAL);
    assert_eq!(mock.read_log(), "", "no GitHub call was made");
    let after = app
        .state::<crate::AppState>()
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "a refused analysis changes no Task state"
    );
}

/// Discussing a removed Project's review questions is refused by the helper
/// lease, after the Task's workspace is resolved and before any agent or
/// GitHub call. The Task has a worktree so the workspace check passes first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn discussing_a_removed_projects_review_questions_makes_no_github_call() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-discuss-removed"),
        TaskStatus::HumanReview,
    )
    .await;
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some("https://github.com/testorg/testrepo/pull/19".into());
        // No worktree: the removal, not a missing checkout, must be the refusal.
        task.worktree_path = None;
    }
    let before = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }
    let plan = crate::domain::task::PrReviewPlan {
        generated_at: chrono::Utc::now(),
        pr_url: "https://github.com/testorg/testrepo/pull/19".into(),
        review_decision: None,
        comments: Vec::new(),
        items: Vec::new(),
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        analyzed_pr_state: None,
        human_edit_revision: 0,
    };
    let app = tauri::test::mock_app();
    app.manage(state);

    let refusal = discuss_pr_review_questions(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        plan,
    )
    .await
    .expect_err("a removed Project's review questions are not discussed");

    assert_eq!(refusal, crate::domain::project::PROJECT_REMOVED_REFUSAL);
    assert_eq!(mock.read_log(), "", "no GitHub call was made");
    let after = app
        .state::<crate::AppState>()
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "a refused discussion changes no Task state"
    );
}

/// Saving instructions works when the PR head moved after the
/// analysis: it reads no head and runs no agent, so the fake `gh`
/// records no call. The save persists; a copy from before it is
/// refused and changes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn saving_instructions_on_a_moved_head_makes_no_github_call() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let moved = format!(r#"{{"headRefOid":"{}","state":"OPEN"}}"#, "b".repeat(40));
    let mock = MockGh::setup("unused", &moved);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-save-instructions"),
        TaskStatus::HumanReview,
    )
    .await;
    let (_, mut plan) = crate::test_helpers::create_test_pr_review_setup();
    plan.analyzed_head_oid = Some("a".repeat(40));
    plan.analyzed_at = Some(chrono::Utc::now());
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .pr_review_plan = Some(plan.clone());
    let app = tauri::test::mock_app();
    app.manage(state);
    let stored_plan = || async {
        app.state::<crate::AppState>().task.tasks.read().await[&task_id]
            .pr_review_plan
            .clone()
            .unwrap()
    };

    let mut sent = plan.clone();
    sent.items[0].proposed_change_override = Some("mine".to_string());
    let saved = save_pr_review_instructions(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        sent,
    )
    .await
    .expect("the override is saved without any agent or head read");
    assert_eq!(saved.human_edit_revision, 1);
    assert_eq!(stored_plan().await, saved, "the save is the stored plan");

    let err = save_pr_review_instructions(
        GuiMutation::untracked(),
        app.state(),
        task_id.to_string(),
        plan,
    )
    .await
    .expect_err("a copy from before the save cannot clear it");
    assert!(err.contains("Reload the review"), "{err}");
    assert_eq!(stored_plan().await, saved, "a refused save changes nothing");
    assert_eq!(mock.read_log(), "", "no GitHub call was made");
}

/// Earlier builds refuse a board with a field they do not declare, so an
/// answer adds none. That it was answered survives a restart beside the board.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_question_leaves_the_board_readable_by_earlier_builds() {
    use crate::domain::task::PrReviewDecision;
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(&state, "/tmp", Some("task-answer"), TaskStatus::HumanReview).await;
    let (_, mut plan) = crate::test_helpers::create_test_pr_review_setup();
    plan.items[0].decision = PrReviewDecision::Question;
    let project_id = {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_review_plan = Some(plan.clone());
        task.project_id
    };
    let app = tauri::test::mock_app();
    app.manage(state);
    let state = app.state::<crate::AppState>();
    let save = |sent: PrReviewPlan| {
        save_pr_review_instructions(
            GuiMutation::untracked(),
            app.state(),
            task_id.to_string(),
            sent,
        )
    };
    // What a restart holds: only what the board file says.
    let reload = || async {
        let loaded = state.storage.load_project_tasks(project_id).expect("the board loads");
        let task = loaded.into_iter().find(|t| t.id == task_id).unwrap();
        let plan = task.pr_review_plan.clone().unwrap();
        state.task.tasks.write().await.insert(task_id, task);
        plan
    };

    let mut sent = plan.clone();
    sent.items[0].decision = PrReviewDecision::Skip;
    let saved = save(sent).await.expect("the answer is saved");
    assert!(saved.items[0].question_answered);
    let board = toml::to_string(&reload().await).unwrap();
    assert!(!board.contains("question_answered"), "{board}");

    let mut changed = reload().await;
    changed.items[0].decision = PrReviewDecision::Fix;
    let saved = save(changed).await.expect("the answer can still be changed");
    assert_eq!(saved.items[0].decision, PrReviewDecision::Fix);
    assert!(saved.items[0].question_answered);

    // A decision something else wrote is not the answer that was recorded.
    let mut other = reload().await;
    other.items[0].decision = PrReviewDecision::Skip;
    crate::review_answers::mark(&state.paths, task_id, &mut other).unwrap();
    assert!(!other.items[0].question_answered);
}

/// Address needs the Editing helper lease, which a removed Project's Task
/// must not get. Checked on `begin_pr_helper` directly: `address_pr_review`
/// takes an `AppHandle` that the mock cannot supply on this path.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn addressing_a_removed_projects_review_takes_no_editing_lease() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-address-removed"),
        TaskStatus::HumanReview,
    )
    .await;
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }

    match begin_pr_helper(&state, task_id, PrHelperPurpose::Editing).await {
        Err(refusal) => {
            assert_eq!(refusal, crate::domain::project::PROJECT_REMOVED_REFUSAL)
        }
        Ok(_) => panic!("a removed Project's Task took an Editing PR helper lease"),
    }
    assert_eq!(mock.read_log(), "", "no GitHub call was made");
}

/// A GitHub state change for a removed Project's Task is read, then
/// refused under the lease: the Task record and its evidence are unchanged.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn refreshing_a_removed_projects_pull_request_records_nothing() {
    use tauri::Manager;

    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup("unused", r#"{"state":"CLOSED"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/tmp",
        Some("task-refresh-removed"),
        TaskStatus::HumanReview,
    )
    .await;
    let url = "https://github.com/testorg/testrepo/pull/19";
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.pr_url = Some(url.to_string());
        task.external_refs
            .push(crate::domain::task::ExternalRef::GithubPr {
                url: url.to_string(),
                number: 19,
                repo: "testorg/testrepo".to_string(),
                state: None,
                merge_commit: None,
            });
    }
    let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();
    for project in state.project.projects.write().await.values_mut() {
        project.removed_at = Some(chrono::Utc::now());
    }
    let app = tauri::test::mock_app();
    app.manage(state);

    let refusal = refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
        .await
        .expect_err("a removed Project's pull request state is not recorded");

    assert!(
        refusal.contains(crate::domain::project::PROJECT_REMOVED_REFUSAL),
        "{refusal}"
    );
    let after = app
        .state::<crate::AppState>()
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .unwrap()
        .clone();
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "a refused refresh changes no Task state or evidence"
    );
}

/// The gate's Human Review rule applies to every Task in Human Review
/// that is not approved, whether or not a commit was bound, and to
/// nothing else. A locked task map is refused, not assumed.
#[tokio::test(flavor = "multi_thread")]
async fn the_push_gate_human_review_rule_refuses_only_an_unapproved_human_review_task() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-rule"),
        TaskStatus::HumanReview,
    )
    .await;

    let refusal = refuse_unapproved_human_review_now(&state, task_id)
        .err()
        .expect("an unapproved Human Review task is refused");
    assert!(refusal.contains("have not been approved"), "{refusal}");

    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .approve(
            Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            chrono::Utc::now(),
        );
    refuse_unapproved_human_review_now(&state, task_id).expect("an approved task passes");

    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .status = TaskStatus::PrCreated;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .withdraw_approval();
    refuse_unapproved_human_review_now(&state, task_id)
        .expect("a task outside Human Review passes the rule");

    {
        let _held = state.task.tasks.write().await;
        let refusal = refuse_unapproved_human_review_now(&state, task_id)
            .err()
            .expect("a locked task map fails closed");
        assert!(refusal.contains("could not be read"), "{refusal}");
    }
}

/// An approval withdrawn after the existing-pull-request delivery has
/// finished its reads, and just before its push gate, publishes
/// nothing. The window is reached deterministically by the test hook.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_withdrawn_between_the_reads_and_the_push_gate_publishes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-gate-window");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-gate-window"),
        TaskStatus::HumanReview,
    )
    .await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .approve(Some(sha.clone()), chrono::Utc::now());

    let working_dir = repo.checkout.to_str().unwrap().to_string();
    let tasks = state.task.tasks.clone();
    super::before_gate_hook::arm(&working_dir, move || {
        tasks
            .try_write()
            .expect("no reader holds the task map at the gate")
            .get_mut(&task_id)
            .expect("the task")
            .human_review
            .withdraw_approval();
    });

    let err = publish_approved_to_existing_pr(
        &state,
        task_id,
        &working_dir,
        "task-gate-window",
        &sha,
        PR_URL,
        &None,
        None,
    )
    .await
    .err()
    .expect("an approval withdrawn before the gate must not publish");
    assert!(err.contains("no longer"), "{err}");
    assert_eq!(
        repo.remote_has_branch("task-gate-window"),
        None,
        "nothing reached the remote"
    );
}

/// The approved-existing-PR path writes Pending before starting git.
/// If that durable write fails, the remote branch remains untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pending_write_prevents_the_approved_existing_pr_push() {
    use slashit_durable_fs::{fault, Stage};

    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-pending-gate");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-pending-gate"),
        TaskStatus::HumanReview,
    )
    .await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .approve(Some(sha.clone()), chrono::Utc::now());

    let error = {
        let _fault = fault::fail_at(Stage::Replace, std::io::ErrorKind::Other);
        publish_approved_to_existing_pr(
            &state,
            task_id,
            repo.checkout.to_str().unwrap(),
            "task-pending-gate",
            &sha,
            PR_URL,
            &None,
            None,
        )
        .await
        .expect_err("a failed Pending write must refuse the push")
    };

    assert!(error.contains("Nothing was pushed"), "{error}");
    assert_eq!(
        repo.remote_has_branch("task-pending-gate"),
        None,
        "the external push was never sent"
    );
    assert!(
        state.task.tasks.read().await[&task_id]
            .pr_publication
            .is_none(),
        "the failed pre-push write did not publish a record"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn approving_with_a_pr_records_the_approval_and_links_the_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-approved");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-approved"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(outcome.task.status, TaskStatus::PrCreated);
    assert_eq!(outcome.task.pr_url.as_deref(), Some(PR_URL));
    assert!(outcome.task.human_review.is_approved());
    assert_eq!(outcome.task.human_review.entries.len(), 1);
    assert_eq!(outcome.task.human_review.pr_error, None);
    assert_eq!(
        repo.remote_has_branch("task-approved").as_deref(),
        Some(sha.as_str())
    );

    let persisted = on_disk(&state, project_of(&state, task_id).await, task_id);
    assert_eq!(persisted.status, TaskStatus::PrCreated);
    assert!(persisted.human_review.is_approved());
}

/// A commit on `branch` after the one that was approved, made without
/// touching any checkout.
fn advance_branch(repo: &RepoFixture, branch: &str) -> String {
    let tip = git(&repo.checkout, &["rev-parse", branch]);
    let tree = format!("{tip}^{{tree}}");
    let later = git(
        &repo.checkout,
        &["commit-tree", "-m", "after the approval", "-p", &tip, &tree],
    );
    git(
        &repo.checkout,
        &["update-ref", &format!("refs/heads/{branch}"), &later],
    );
    later
}

/// A `git` ahead of the real one on `PATH` that moves `branch` to
/// `to` just before any `push`: another process advancing the
/// branch after SlashIt checked it and before it published.
struct MoveBranchBeforePush {
    _tmp: tempfile::TempDir,
    saved_path: Option<String>,
}

impl MoveBranchBeforePush {
    fn install(branch: &str, to: &str) -> Self {
        let real = StdCommand::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("which git");
        let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = push ]; then {real} update-ref refs/heads/{branch} {to}; break; fi\ndone\nexec {real} \"$@\"\n"
        );
        write_executable(&bin.join("git"), &script);
        let saved_path = std::env::var("PATH").ok();
        let new_path = match &saved_path {
            Some(p) => format!("{}:{}", bin.display(), p),
            None => bin.display().to_string(),
        };
        // Safety: serialized via PATH_LOCK; restored on Drop.
        unsafe { std::env::set_var("PATH", new_path) };
        Self {
            _tmp: tmp,
            saved_path,
        }
    }
}

impl Drop for MoveBranchBeforePush {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_advanced_after_approval_is_not_published_and_a_new_approval_publishes_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let approved = create_branch(&repo, "task-moved");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-moved"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    let later = advance_branch(&repo, "task-moved");

    let outcome = retry_delivery(&state, task_id).await.expect("asked");
    let Some(PrDelivery::Failed { reason }) = outcome.pr else {
        panic!(
            "the branch moved, so the pull request must not open: {:?}",
            outcome.pr
        );
    };
    assert!(reason.contains("changed since you approved"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-moved"),
        None,
        "nothing was pushed"
    );
    assert!(
        !mock.read_log().contains("pr\ncreate"),
        "no pull request was asked for"
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-moved"]),
        later,
        "no commit was discarded"
    );
    for task in [
        state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .cloned()
            .unwrap(),
        on_disk(&state, project_id, task_id),
    ] {
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert_eq!(task.human_review.approved_tip(), Some(approved.as_str()));
        assert_eq!(task.human_review.entries.len(), 1);
    }

    // A person who was shown the new commit can approve it.
    let task = approve_again(&state, task_id, &later)
        .await
        .expect("approved again");
    assert_eq!(task.human_review.approved_tip(), Some(later.as_str()));
    assert_eq!(
        task.human_review.entries.len(),
        2,
        "the first decision stays on the record"
    );
    assert_eq!(
        task.human_review.entries[0].approved_tip.as_deref(),
        Some(approved.as_str())
    );

    let outcome = retry_delivery(&state, task_id).await.expect("asked");
    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-moved").as_deref(),
        Some(later.as_str())
    );
    assert_eq!(
        git(
            &repo.checkout,
            &["rev-parse", "--abbrev-ref", "task-moved@{upstream}"]
        ),
        "origin/task-moved",
        "the branch still tracks what was pushed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_rewritten_after_approval_is_not_published() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-rewritten");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-rewritten"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    // Replaced by a commit that does not contain the approved one.
    let tree = "main^{tree}";
    let other = git(&repo.checkout, &["commit-tree", "-m", "replacement", tree]);
    git(
        &repo.checkout,
        &["update-ref", "refs/heads/task-rewritten", &other],
    );

    for refusal in [
        create_pr_for_approved_task(&state, task_id)
            .await
            .expect_err("replaced"),
        create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("replaced"),
    ] {
        assert!(refusal.contains("changed since you approved"), "{refusal}");
    }
    assert_eq!(repo.remote_has_branch("task-rewritten"), None);
    assert_eq!(git(&repo.checkout, &["rev-parse", "task-rewritten"]), other);
}

/// The branch moving after the check cannot change what is published:
/// the push names the approved object ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_moves_during_delivery_still_publishes_only_the_approved_commit() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let approved = create_branch(&repo, "task-race");
    let later = {
        let tree = format!("{approved}^{{tree}}");
        git(
            &repo.checkout,
            &["commit-tree", "-m", "late", "-p", &approved, &tree],
        )
    };
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-race"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    let _shim = MoveBranchBeforePush::install("task-race", &later);

    let outcome = retry_delivery(&state, task_id).await.expect("asked");

    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-race"]),
        later,
        "the branch did move"
    );
    assert_eq!(
        repo.remote_has_branch("task-race").as_deref(),
        Some(approved.as_str()),
        "and only the approved commit reached the remote"
    );
}

/// In a colocated jj repository the branch is a bookmark, and a jj
/// rewrite moves it with no SlashIt involvement. Delivery sees the
/// bookmark as a push would, and refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bookmark_rewritten_by_jj_after_approval_is_not_published() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    repo.colocate_jj();
    git(&repo.checkout, &["checkout", "-q", "-b", "task-jj"]);
    std::fs::write(repo.checkout.join("taskfile.txt"), "task work").unwrap();
    git(&repo.checkout, &["add", "taskfile.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "task commit"]);
    let approved = git(&repo.checkout, &["rev-parse", "task-jj"]);
    git(&repo.checkout, &["checkout", "-q", "main"]);
    jj(&repo.checkout, &["--ignore-working-copy", "git", "import"]);
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-jj"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");

    jj_as_test_user(
        &repo.checkout,
        &[
            "describe",
            "--ignore-working-copy",
            "-r",
            "task-jj",
            "-m",
            "reworded",
        ],
    );
    let rewritten = git(&repo.checkout, &["rev-parse", "task-jj"]);
    assert_ne!(rewritten, approved, "jj moved the branch");

    let refusal = create_pr_for_approved_task(&state, task_id)
        .await
        .expect_err("rewritten");
    assert!(refusal.contains("changed since you approved"), "{refusal}");
    assert_eq!(repo.remote_has_branch("task-jj"), None);
    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    assert_eq!(task.human_review.approved_tip(), Some(approved.as_str()));
    assert_eq!(task.status, TaskStatus::HumanReview);
}

/// A repository whose remote only fetches `main` never has
/// `origin/<task branch>`; the push must still record what the
/// branch tracks, and the pull request must still open.
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_push_works_when_the_remote_does_not_fetch_the_task_branch() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    git(
        &repo.checkout,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    let sha = create_branch(&repo, "task-narrow");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-narrow"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");

    let outcome = retry_delivery(&state, task_id).await.expect("asked");

    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-narrow").as_deref(),
        Some(sha.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["config", "branch.task-narrow.remote"]),
        "origin"
    );
    assert_eq!(
        git(&repo.checkout, &["config", "branch.task-narrow.merge"]),
        "refs/heads/task-narrow"
    );
}

/// Once the task is out of Human Review the refusal says how to
/// get a decision again, since approving again is a review step.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_branch_of_a_task_outside_human_review_says_how_to_continue() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-done");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-done"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .status = TaskStatus::Done;
    advance_branch(&repo, "task-done");

    let refusal = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("moved");
    assert!(refusal.contains("changed since you approved"), "{refusal}");
    assert!(refusal.contains("send it back to work"), "{refusal}");
    assert_eq!(repo.remote_has_branch("task-done"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_without_a_recorded_commit_is_not_published_for_a_task_with_a_branch() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-legacy");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-legacy"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .human_review
        .entries[0]
        .approved_tip = None;

    let refusal = create_pr_for_approved_task(&state, task_id)
        .await
        .expect_err("unrecorded");
    assert!(refusal.contains("did not record which commit"), "{refusal}");
    assert_eq!(repo.remote_has_branch("task-legacy"), None);
}

/// A forge failure never erases the decision, and retrying the
/// pull request does not ask for, or record, a second approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pull_request_keeps_the_approval_and_a_retry_does_not_approve_again() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    // origin reads as GitHub, but the push goes nowhere, so the first
    // pull request cannot be published.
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
            repo.remote.with_file_name("missing.git").to_str().unwrap(),
        ],
    );

    let (state, _tmp) = build_test_state().await;
    // The branch has a commit a person can see and approve, so the
    // approval records it.
    let sha = create_branch(&repo, "task-late");
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-late"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");
    let Some(PrDelivery::Failed { reason }) = outcome.pr.clone() else {
        panic!("the pull request cannot be opened yet: {:?}", outcome.pr);
    };
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(outcome.task.human_review.is_approved());
    assert_eq!(
        outcome.task.human_review.pr_error.as_deref(),
        Some(reason.as_str())
    );
    let persisted = on_disk(&state, project_id, task_id);
    assert!(
        persisted.human_review.is_approved(),
        "the approval survives a restart"
    );
    assert_eq!(
        persisted.human_review.pr_error.as_deref(),
        Some(reason.as_str())
    );

    // Asking to approve again records nothing new.
    let again = approve_shown(&state, task_id, false)
        .await
        .expect("already approved");
    assert_eq!(again.task.human_review.entries.len(), 1);

    // An approval recorded before the commit was required has no
    // commit on record. A retry must ask for that confirmation and
    // must not approve again.
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .human_review
        .entries[0]
        .approved_tip = None;
    point_origin_at_github(&repo);
    let unconfirmed = retry_delivery(&state, task_id)
        .await
        .expect("a retry is allowed");
    assert!(
        matches!(&unconfirmed.pr, Some(PrDelivery::Failed { reason }) if reason.contains("did not record which commit")),
        "{:?}",
        unconfirmed.pr
    );
    crate::commands::integration::reconfirm(&state, task_id, &sha)
        .await
        .expect("confirmed");
    let retried = retry_delivery(&state, task_id)
        .await
        .expect("a retry is allowed");
    assert_eq!(
        retried.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(retried.task.status, TaskStatus::PrCreated);
    assert_eq!(
        retried.task.human_review.entries.len(),
        1,
        "no second approval"
    );
    assert_eq!(retried.task.human_review.pr_error, None);
    assert_eq!(
        on_disk(&state, project_id, task_id).human_review.pr_error,
        None
    );
}

/// Without a GitHub `origin`, approval still works; nothing is
/// pushed, nothing is merged, and the task stays in Human Review.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_github_origin_approval_is_recorded_and_nothing_is_pushed() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    create_branch(&repo, "task-local");
    let main_before = git(&repo.checkout, &["rev-parse", "main"]);
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-local"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");
    let Some(PrDelivery::Unavailable { reason }) = outcome.pr.clone() else {
        panic!(
            "a non-GitHub origin cannot take a pull request: {:?}",
            outcome.pr
        );
    };
    assert!(reason.contains("not a GitHub repository"), "{reason}");
    assert!(
        !reason.contains(repo.remote.to_str().unwrap()),
        "the URL is never repeated"
    );
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(outcome.task.human_review.is_approved());
    assert_eq!(outcome.task.human_review.pr_error, None);
    assert!(
        mock.read_log().is_empty(),
        "gh was never asked: {}",
        mock.read_log()
    );
    assert_eq!(
        repo.remote_has_branch("task-local"),
        None,
        "nothing was pushed"
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "main"]),
        main_before,
        "nothing was merged"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_task_in_human_review_can_be_approved() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        None,
        TaskStatus::InProgress,
    )
    .await;
    let refused = approve_shown(&state, task_id, false)
        .await
        .expect_err("not in review");
    assert!(refused.contains("Human Review"), "{refused}");
    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .unwrap();
    assert!(task.human_review.entries.is_empty());
    let refused = retry_delivery(&state, task_id)
        .await
        .expect_err("nothing approved");
    assert!(refused.contains("approved"), "{refused}");
}

/// Delivery runs outside the task's lease. An approval withdrawn
/// while it is on its way makes the pull request refuse, and that
/// refusal must not be kept on the task as a delivery failure: the
/// approval it would describe is no longer current, and a task
/// moved back into Human Review by hand would show it as one.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_refused_because_its_approval_was_withdrawn_leaves_no_error_behind() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-withdrawn");
    let mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-withdrawn"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");

    // A `git` that holds the delivery at its first step, the
    // availability check, until the test lets it go.
    let tmp = tempfile::tempdir().expect("tempdir");
    let started = tmp.path().join("started");
    let release = tmp.path().join("release");
    let fake_git = tmp.path().join("git");
    let real_git = String::from_utf8(
        StdCommand::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("find git")
            .stdout,
    )
    .unwrap();
    write_executable(
        &fake_git,
        &format!(
            "#!/bin/sh\ncase \"$*\" in *get-url*) touch {started:?}; while [ ! -f {release:?} ]; do sleep 0.02; done ;; esac\nexec {} \"$@\"\n",
            real_git.trim()
        ),
    );

    let delivery =
        test_programs::scope([("git", fake_git.clone())], retry_delivery(&state, task_id));
    let withdraw = async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            state.task.tasks.read().await[&task_id]
                .human_review
                .is_approved(),
            "the approval is current when delivery starts"
        );
        // What every move back to work does.
        let to_queue = |staged: &mut HashMap<Uuid, Task>| {
            let t = staged.get_mut(&task_id).unwrap();
            t.status = TaskStatus::Queue;
            t.reset_execution_state();
        };
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &to_queue)
            .await
            .expect("sent back to work");
        std::fs::write(&release, "").unwrap();
    };
    let (outcome, ()) = tokio::join!(delivery, withdraw);

    let outcome = outcome.expect("the delivery was attempted");
    let Some(PrDelivery::Failed { reason }) = outcome.pr else {
        panic!("a withdrawn approval must not deliver: {:?}", outcome.pr);
    };
    assert!(
        reason.contains("no longer"),
        "the caller is told why: {reason}"
    );
    assert!(
        !mock.read_log().contains("create"),
        "no pull request was opened"
    );

    let task = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(
        task.human_review.pr_error, None,
        "a stale failure is not kept"
    );
    assert_eq!(
        on_disk(&state, project_id, task_id).human_review.pr_error,
        None
    );

    // Moved back by hand: not approved, and nothing to show as a
    // failed delivery.
    let back = |staged: &mut HashMap<Uuid, Task>| {
        staged.get_mut(&task_id).unwrap().status = TaskStatus::HumanReview;
    };
    crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &back)
        .await
        .expect("moved back");
    let task = state.task.tasks.read().await[&task_id].clone();
    assert!(!task.human_review.is_approved());
    assert_eq!(task.human_review.pr_error, None);
}

/// The `gh pr list` answer for `branch`: its own pull request is
/// already open at [`PR_URL`]. `before` runs first, for a test that
/// needs to hold the lookup.
fn existing_pr_answer(branch: &str, before: &str) -> (String, String) {
    (
        format!("pr list --head {branch} --state all --limit {PR_LOOKUP_LIMIT} --json url,headRefName,isCrossRepository"),
        format!(r#"{before}printf '%s' '[{{"url":"{PR_URL}","headRefName":"{branch}","isCrossRepository":false}}]'"#),
    )
}

/// Publish `branch` to the fixture's remote, as the pull request's
/// branch on GitHub, and return the commit it now names.
fn publish(repo: &RepoFixture, branch: &str) -> String {
    git(&repo.checkout, &["push", "-q", "origin", branch]);
    git(&repo.checkout, &["rev-parse", branch])
}

/// The stranded case: a pull request is already open and its last
/// commit is on GitHub. A review fix was committed locally after
/// that, and its push was held. A person approves the current
/// commit and asks for delivery.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_fix_held_locally_is_published_to_the_existing_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-stranded");
    let published = publish(&repo, "task-stranded");
    let fix = advance_branch(&repo, "task-stranded");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-stranded", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-stranded"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_ne!(
        published, fix,
        "the fix is a commit the pull request did not have"
    );
    assert_eq!(
        repo.remote_has_branch("task-stranded").as_deref(),
        Some(fix.as_str()),
        "the approved commit reached the pull request's branch"
    );
    assert!(
        !mock.read_log().contains("pr\ncreate"),
        "the existing pull request is reused"
    );
    assert_eq!(outcome.task.status, TaskStatus::PrCreated);
    assert_eq!(outcome.task.pr_url.as_deref(), Some(PR_URL));
    assert_eq!(outcome.task.human_review.approved_tip(), Some(fix.as_str()));
    assert_eq!(
        on_disk(&state, project_id, task_id).pr_url.as_deref(),
        Some(PR_URL)
    );
}

/// Approving without delivery records the commit and publishes nothing,
/// even though a pull request already exists for the branch.
#[tokio::test(flavor = "multi_thread")]
async fn approving_without_delivery_records_the_commit_and_publishes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-approve-only");
    let published = publish(&repo, "task-approve-only");
    let fix = advance_branch(&repo, "task-approve-only");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-approve-only", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-approve-only"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;

    let outcome = approve_shown(&state, task_id, false)
        .await
        .expect("the approval is recorded");

    assert_eq!(outcome.pr, None);
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert_eq!(outcome.task.pr_url, None);
    assert_eq!(outcome.task.human_review.approved_tip(), Some(fix.as_str()));
    assert_eq!(
        repo.remote_has_branch("task-approve-only").as_deref(),
        Some(published.as_str()),
        "nothing was published by approving"
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    assert_eq!(
        on_disk(&state, project_id, task_id)
            .human_review
            .approved_tip(),
        Some(fix.as_str()),
        "the approved commit is on disk"
    );
}

/// A commit the pull request already has is not pushed again, and
/// asking for delivery again opens nothing new.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_already_on_the_pull_request_is_not_pushed_again_and_repeating_delivery_is_idempotent(
) {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-repeat");
    publish(&repo, "task-repeat");
    let fix = advance_branch(&repo, "task-repeat");
    let fix_on_remote = publish(&repo, "task-repeat");
    assert_eq!(fix_on_remote, fix);
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-repeat", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-repeat"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");
    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-repeat").as_deref(),
        Some(fix.as_str())
    );

    let again = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect("asked again");
    assert_eq!(again, PR_URL);
    assert_eq!(
        repo.remote_has_branch("task-repeat").as_deref(),
        Some(fix.as_str())
    );
    assert!(
        !mock.read_log().contains("pr\ncreate"),
        "no second pull request"
    );
    let task = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(task.human_review.entries.len(), 1, "no second approval");
    assert_eq!(task.pr_url.as_deref(), Some(PR_URL));
}

/// GitHub's branch has a commit this task does not have. The approved
/// commit is refused without a force push, and the approval and the
/// local branch both stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_branch_that_diverged_is_refused_without_a_force_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let base = create_branch(&repo, "task-diverged");
    publish(&repo, "task-diverged");
    let fix = advance_branch(&repo, "task-diverged");
    // Someone else pushed a different commit to the same branch.
    let other = git(
        &repo.checkout,
        &[
            "commit-tree",
            "-m",
            "pushed from elsewhere",
            "-p",
            &base,
            "main^{tree}",
        ],
    );
    git(
        &repo.checkout,
        &[
            "push",
            "-q",
            "origin",
            &format!("{other}:refs/heads/task-diverged"),
        ],
    );
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-diverged", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-diverged"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    let Some(PrDelivery::Failed { reason }) = outcome.pr.clone() else {
        panic!("a diverged branch must not be published: {:?}", outcome.pr);
    };
    assert!(reason.contains("nothing was overwritten"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-diverged").as_deref(),
        Some(other.as_str()),
        "the remote branch was not force-pushed"
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-diverged"]),
        fix,
        "the local fix is kept"
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(outcome.task.human_review.is_approved());
    assert_eq!(
        outcome.task.human_review.pr_error.as_deref(),
        Some(reason.as_str())
    );
    assert_eq!(outcome.task.pr_url, None);
}

/// A commit made after the approval was recorded is not published to
/// the existing pull request under that approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_fix_committed_after_the_approval_is_not_published_to_the_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-moved-after");
    let published = publish(&repo, "task-moved-after");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-moved-after", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-moved-after"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    let later = advance_branch(&repo, "task-moved-after");

    let outcome = retry_delivery(&state, task_id).await.expect("asked");
    let Some(PrDelivery::Failed { reason }) = outcome.pr else {
        panic!(
            "the branch moved after approval, so nothing may be published: {:?}",
            outcome.pr
        );
    };
    assert!(reason.contains("changed since you approved"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-moved-after").as_deref(),
        Some(published.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-moved-after"]),
        later,
        "no commit was discarded"
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    for task in [
        state.task.tasks.read().await[&task_id].clone(),
        on_disk(&state, project_id, task_id),
    ] {
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert_eq!(task.human_review.approved_tip(), Some(published.as_str()));
        assert_eq!(task.human_review.entries.len(), 1);
    }
}

/// The push to the existing pull request fails. The approval and the
/// local fix survive, the failure is recorded, and asking again once
/// the remote is reachable publishes the same commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_publication_keeps_the_approval_and_the_local_fix() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-publish-fails");
    let published = publish(&repo, "task-publish-fails");
    let fix = advance_branch(&repo, "task-publish-fails");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-publish-fails", "")],
    );
    git(
        &repo.checkout,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            repo.remote.with_file_name("missing.git").to_str().unwrap(),
        ],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-publish-fails"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");
    let Some(PrDelivery::Failed { reason }) = outcome.pr.clone() else {
        panic!("the push cannot reach the remote: {:?}", outcome.pr);
    };
    assert!(!reason.is_empty());
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(
        outcome.task.human_review.is_approved(),
        "the approval survives"
    );
    assert_eq!(outcome.task.human_review.approved_tip(), Some(fix.as_str()));
    assert_eq!(
        outcome.task.human_review.pr_error.as_deref(),
        Some(reason.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-publish-fails"]),
        fix,
        "the local fix is kept"
    );
    assert_eq!(
        repo.remote_has_branch("task-publish-fails").as_deref(),
        Some(published.as_str())
    );
    assert_eq!(
        on_disk(&state, project_id, task_id)
            .human_review
            .pr_error
            .as_deref(),
        Some(reason.as_str())
    );
    assert!(!mock.read_log().contains("pr\ncreate"));

    point_origin_at_github(&repo);
    let retried = retry_delivery(&state, task_id)
        .await
        .expect("a retry is allowed");
    assert_eq!(
        retried.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-publish-fails").as_deref(),
        Some(fix.as_str())
    );
    assert_eq!(
        retried.task.human_review.entries.len(),
        1,
        "no second approval"
    );
    assert_eq!(retried.task.human_review.pr_error, None);
}

/// Review fixes made after an earlier approval are not covered by it.
/// Delivery refuses them until a person approves the new commit, and
/// the earlier decision stays on the record.
#[tokio::test(flavor = "multi_thread")]
async fn fixes_committed_after_an_earlier_approval_are_covered_only_by_a_new_approval() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-reapproved");
    let first = publish(&repo, "task-reapproved");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-reapproved", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-reapproved"),
        TaskStatus::HumanReview,
    )
    .await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");
    let fix = advance_branch(&repo, "task-reapproved");

    let refused = retry_delivery(&state, task_id).await.expect("asked");
    let Some(PrDelivery::Failed { reason }) = refused.pr else {
        panic!(
            "the earlier approval does not cover the new fix: {:?}",
            refused.pr
        );
    };
    assert!(reason.contains("changed since you approved"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-reapproved").as_deref(),
        Some(first.as_str())
    );

    let approved_again = approve_again(&state, task_id, &fix)
        .await
        .expect("approved again");
    assert_eq!(
        approved_again.human_review.entries.len(),
        2,
        "the first decision stays on the record"
    );
    assert_eq!(
        approved_again.human_review.entries[0]
            .approved_tip
            .as_deref(),
        Some(first.as_str())
    );
    assert_eq!(
        approved_again.human_review.approved_tip(),
        Some(fix.as_str())
    );

    let outcome = retry_delivery(&state, task_id).await.expect("asked");
    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-reapproved").as_deref(),
        Some(fix.as_str())
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
}

/// A task awaiting its decision is not published by any creation path
/// while a pull request is open for its branch.
#[tokio::test(flavor = "multi_thread")]
async fn an_unapproved_review_with_an_open_pull_request_is_not_pushed_by_any_creation_path() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-held");
    let published = publish(&repo, "task-held");
    let fix = advance_branch(&repo, "task-held");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-held", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-held"),
        TaskStatus::HumanReview,
    )
    .await;

    let generic = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("refused");
    assert!(!generic.is_empty());
    let approved = create_pr_for_approved_task(&state, task_id)
        .await
        .expect_err("refused");
    assert!(approved.contains("no longer"), "{approved}");

    assert_eq!(
        repo.remote_has_branch("task-held").as_deref(),
        Some(published.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-held"]),
        fix,
        "the held fix is kept"
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    let task = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(task.status, TaskStatus::HumanReview);
    assert!(!task.human_review.is_approved());
    assert_eq!(task.pr_url, None);
}

/// Approval is withdrawn while the existing pull request is being
/// looked up, after the delivery has its reservation. The approved
/// commit must not be published afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_withdrawn_while_the_existing_pull_request_is_looked_up_publishes_nothing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-withdrawn-mid");
    let published = publish(&repo, "task-withdrawn-mid");
    let fix = advance_branch(&repo, "task-withdrawn-mid");

    let tmp = tempfile::tempdir().expect("tempdir");
    let started = tmp.path().join("started");
    let release = tmp.path().join("release");
    let hold = format!("touch {started:?}; while [ ! -f {release:?} ]; do sleep 0.02; done; ");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-withdrawn-mid", &hold)],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-withdrawn-mid"),
        TaskStatus::HumanReview,
    )
    .await;
    let project_id = project_of(&state, task_id).await;
    approve_shown(&state, task_id, false)
        .await
        .expect("approved");

    let delivery = retry_delivery(&state, task_id);
    let withdraw = async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // What a move back to work does: the approval is closed with it.
        let to_queue = |staged: &mut HashMap<Uuid, Task>| {
            let t = staged.get_mut(&task_id).unwrap();
            t.status = TaskStatus::Queue;
            t.human_review.withdraw_approval();
            t.reset_execution_state();
        };
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &to_queue)
            .await
            .expect("sent back to work");
        std::fs::write(&release, "").unwrap();
    };
    let (outcome, ()) = tokio::join!(delivery, withdraw);

    let outcome = outcome.expect("the delivery was attempted");
    let Some(PrDelivery::Failed { reason }) = outcome.pr else {
        panic!("a withdrawn approval must not publish: {:?}", outcome.pr);
    };
    assert!(reason.contains("no longer"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-withdrawn-mid").as_deref(),
        Some(published.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-withdrawn-mid"]),
        fix
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    let persisted = on_disk(&state, project_id, task_id);
    assert_eq!(persisted.status, TaskStatus::Queue);
    assert_eq!(persisted.pr_url, None, "no link was recorded");
}

/// The remote branch already has the approved commit, with a later
/// commit on top (an update made on GitHub, say). Nothing is pushed:
/// the remote is not rewound, and the existing pull request is linked.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_commit_under_later_remote_commits_is_linked_without_a_push() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-ahead");
    let approved = advance_branch(&repo, "task-ahead");
    let later = git(
        &repo.checkout,
        &[
            "commit-tree",
            "-m",
            "update made on GitHub",
            "-p",
            &approved,
            "main^{tree}",
        ],
    );
    git(
        &repo.checkout,
        &[
            "push",
            "-q",
            "origin",
            &format!("{later}:refs/heads/task-ahead"),
        ],
    );
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-ahead", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-ahead"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    assert_eq!(
        outcome.pr,
        Some(PrDelivery::Created {
            url: PR_URL.to_string()
        })
    );
    assert_eq!(
        repo.remote_has_branch("task-ahead").as_deref(),
        Some(later.as_str()),
        "the remote branch was neither rewound nor pushed over"
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    assert_eq!(
        outcome.task.human_review.approved_tip(),
        Some(approved.as_str())
    );
}

/// Another clone pushed a commit the checkout has never seen, so the
/// approved commit cannot fast-forward the branch. It is refused and the
/// remote commit is left as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_commit_unknown_to_the_checkout_is_refused_without_overwriting_it() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-remote-only");
    publish(&repo, "task-remote-only");
    let fix = advance_branch(&repo, "task-remote-only");
    let elsewhere_parent = tempfile::tempdir().expect("tempdir");
    let elsewhere = elsewhere_parent.path().join("elsewhere");
    git(
        elsewhere_parent.path(),
        &[
            "clone",
            "-q",
            repo.remote.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    git(
        &elsewhere,
        &["checkout", "-q", "-b", "other", "origin/task-remote-only"],
    );
    git(
        &elsewhere,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "pushed from elsewhere",
        ],
    );
    let other = git(&elsewhere, &["rev-parse", "HEAD"]);
    git(
        &elsewhere,
        &["push", "-q", "origin", "HEAD:refs/heads/task-remote-only"],
    );
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"OPEN"}"#,
        &[existing_pr_answer("task-remote-only", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-remote-only"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    let Some(PrDelivery::Failed { reason }) = outcome.pr.clone() else {
        panic!(
            "a remote commit the approval does not cover must not be overwritten: {:?}",
            outcome.pr
        );
    };
    assert!(reason.contains("nothing was overwritten"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-remote-only").as_deref(),
        Some(other.as_str())
    );
    assert_eq!(git(&repo.checkout, &["rev-parse", "task-remote-only"]), fix);
    assert!(!mock.read_log().contains("pr\ncreate"));
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(outcome.task.human_review.is_approved());
}

/// The pull request for the branch was merged and its branch lacks the
/// approved commit. A merged or closed pull request's branch is not
/// updated, so nothing is pushed and the approval stays.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_commit_is_not_pushed_to_the_branch_of_a_merged_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    create_branch(&repo, "task-merged");
    let published = publish(&repo, "task-merged");
    advance_branch(&repo, "task-merged");
    let mock = MockGh::setup_answering(
        PR_URL,
        r#"{"state":"MERGED"}"#,
        &[existing_pr_answer("task-merged", "")],
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-merged"),
        TaskStatus::HumanReview,
    )
    .await;

    let outcome = approve_shown(&state, task_id, true)
        .await
        .expect("the approval is recorded");

    let Some(PrDelivery::Failed { reason }) = outcome.pr.clone() else {
        panic!(
            "a merged pull request's branch must not be updated: {:?}",
            outcome.pr
        );
    };
    assert!(reason.contains("is merged"), "{reason}");
    assert!(reason.contains("was not pushed"), "{reason}");
    assert_eq!(
        repo.remote_has_branch("task-merged").as_deref(),
        Some(published.as_str())
    );
    assert!(!mock.read_log().contains("pr\ncreate"));
    assert_eq!(outcome.task.status, TaskStatus::HumanReview);
    assert!(outcome.task.human_review.is_approved());
    assert_eq!(outcome.task.pr_url, None);
}

#[test]
fn github_remotes_are_recognised_by_host_alone() {
    for url in [
        "https://github.com/o/r.git",
        "https://github.com/o/r",
        "http://GitHub.com/o/r",
        "https://x-access-token:secret@github.com/o/r.git",
        "ssh://git@github.com/o/r.git",
        "ssh://git@github.com:22/o/r.git",
        "git@github.com:o/r.git",
        "github.com:o/r.git",
    ] {
        assert!(is_github_remote(url), "{url}");
    }
    for url in [
        "/srv/git/r.git",
        "file:///srv/git/r.git",
        "https://gitlab.com/o/r.git",
        "git@gitlab.com:o/r.git",
        "https://github.example.com/o/r.git",
        "https://evil.com/github.com/o/r.git",
        "https://github.com.evil.com/o/r.git",
        "../relative/github.com:o/r",
        "",
    ] {
        assert!(!is_github_remote(url), "{url}");
    }
}

/// A task in Human Review whose approval records `sha`, ready for
/// `publish_approved_to_existing_pr`.
async fn approved_task_for_push(
    repo: &RepoFixture,
    state: &crate::AppState,
    branch: &str,
    sha: &str,
) -> Uuid {
    let task_id = seed_task(
        state,
        repo.checkout.to_str().unwrap(),
        Some(branch),
        TaskStatus::HumanReview,
    )
    .await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .expect("the seeded task")
        .human_review
        .approve(Some(sha.to_string()), chrono::Utc::now());
    task_id
}

#[cfg(unix)]
fn install_receive_hook(repo: &RepoFixture, name: &str, script: &str) {
    crate::test_helpers::write_executable(&repo.remote.join("hooks").join(name), script);
}

#[cfg(unix)]
fn install_pre_push_hook(repo: &RepoFixture, script: &str) {
    crate::test_helpers::write_executable(&repo.checkout.join(".git/hooks/pre-push"), script);
}

async fn push_to_existing_pr(
    state: &crate::AppState,
    repo: &RepoFixture,
    task_id: Uuid,
    branch: &str,
    sha: &str,
) -> Result<(), String> {
    publish_approved_to_existing_pr(
        state,
        task_id,
        repo.checkout.to_str().unwrap(),
        branch,
        sha,
        PR_URL,
        &None,
        None,
    )
    .await
}

/// The push reaches the remote, then the receiving side dies before git can
/// report it: git says "failed", the commit is on the remote.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_sent_but_failed_push_whose_commit_landed_is_recorded_as_published() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-landed");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-landed", &sha).await;
    install_receive_hook(&repo, "post-receive", "#!/bin/sh\nkill -9 $PPID\n");

    push_to_existing_pr(&state, &repo, task_id, "task-landed", &sha)
        .await
        .expect("a push that landed is reported as success");

    assert_eq!(
        repo.remote_has_branch("task-landed").as_deref(),
        Some(sha.as_str())
    );
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert_eq!(
        record.state,
        crate::domain::publication::PublicationState::Published {}
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_sent_but_failed_push_with_the_remote_unchanged_settles_refused() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-declined");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-declined", &sha).await;
    install_receive_hook(&repo, "pre-receive", "#!/bin/sh\nexit 1\n");

    let error = push_to_existing_pr(&state, &repo, task_id, "task-declined", &sha)
        .await
        .expect_err("a declined push is refused");

    assert!(!error.contains("not confirmed as published"), "{error}");
    assert_eq!(repo.remote_has_branch("task-declined"), None);
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert!(
        matches!(
            record.state,
            crate::domain::publication::PublicationState::Refused { .. }
        ),
        "{:?}",
        record.state
    );
}

/// The push fails and the remote disappears, so the read-back cannot answer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_sent_but_failed_push_with_an_unreadable_remote_settles_unknown() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-unreadable");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-unreadable", &sha).await;
    let remote = repo.remote.display().to_string();
    install_receive_hook(
        &repo,
        "pre-receive",
        &format!("#!/bin/sh\nmv '{remote}' '{remote}.gone'\nexit 1\n"),
    );

    let error = push_to_existing_pr(&state, &repo, task_id, "task-unreadable", &sha)
        .await
        .expect_err("an unconfirmed push is not reported as success");

    assert!(error.contains("not confirmed as published"), "{error}");
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert!(
        matches!(
            record.state,
            crate::domain::publication::PublicationState::Unknown { .. }
        ),
        "{:?}",
        record.state
    );
}

/// The gate stops the push before git is spawned: settled Refused at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_stopped_before_it_was_sent_settles_refused_immediately() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-gated");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-gated", &sha).await;
    let tasks = state.task.tasks.clone();
    super::before_gate_hook::arm(repo.checkout.to_str().unwrap(), move || {
        tasks
            .try_write()
            .expect("no reader holds the task map at the gate")
            .get_mut(&task_id)
            .expect("the task")
            .human_review
            .withdraw_approval();
    });

    push_to_existing_pr(&state, &repo, task_id, "task-gated", &sha)
        .await
        .expect_err("an approval withdrawn at the gate stops the push");

    assert_eq!(repo.remote_has_branch("task-gated"), None);
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert!(matches!(
        record.state,
        crate::domain::publication::PublicationState::Refused { .. }
    ));
}

/// A push that landed before the request was interrupted leaves a Pending
/// record behind. The next publish settles it from the remote, and pushes
/// nothing again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_record_whose_push_landed_is_settled_without_pushing() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-pending-landed");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-pending-landed", &sha).await;
    let destination = origin_push_destination(repo.checkout.to_str().unwrap())
        .await
        .expect("the push destination")
        .1;
    publication::begin_approved_publication(
        &state,
        task_id,
        "task-pending-landed",
        &sha,
        PR_URL,
        None,
        destination,
    )
    .await
    .expect("the pending record");
    git(
        &repo.checkout,
        &[
            "push",
            "-q",
            "origin",
            &format!("{sha}:refs/heads/task-pending-landed"),
        ],
    );
    let marker = repo.checkout.parent().unwrap().join("pre-push-ran");
    install_pre_push_hook(&repo, &format!("#!/bin/sh\ntouch '{}'\n", marker.display()));

    push_to_existing_pr(&state, &repo, task_id, "task-pending-landed", &sha)
        .await
        .expect("a publication that already landed is settled as success");

    assert!(!marker.exists(), "the landed commit was not pushed again");
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert_eq!(
        record.state,
        crate::domain::publication::PublicationState::Published {}
    );
}

/// A push that could not start for a reason other than the gate (here the
/// branch moved after approval) is not proof that nothing was sent. The
/// record stays Pending for the next publish to reconcile, and nothing is pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_could_not_start_leaves_the_publication_pending() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    point_origin_at_github(&repo);
    let sha = create_branch(&repo, "task-not-started");
    let _mock = MockGh::setup(PR_URL, r#"{"state":"OPEN"}"#);
    let (state, _tmp) = build_test_state().await;
    let task_id = approved_task_for_push(&repo, &state, "task-not-started", &sha).await;
    let moved = git(
        &repo.checkout,
        &["commit-tree", "main^{tree}", "-p", &sha, "-m", "moved"],
    );
    git(
        &repo.checkout,
        &["update-ref", "refs/heads/task-not-started", moved.trim()],
    );

    push_to_existing_pr(&state, &repo, task_id, "task-not-started", &sha)
        .await
        .expect_err("a branch that moved after approval is not published");

    assert_eq!(repo.remote_has_branch("task-not-started"), None);
    let record = state.task.tasks.read().await[&task_id]
        .pr_publication
        .clone()
        .expect("a publication record");
    assert!(
        matches!(
            record.state,
            crate::domain::publication::PublicationState::Pending {}
        ),
        "{:?}",
        record.state
    );
}
