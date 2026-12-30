// SPDX-License-Identifier: MPL-2.0
//! Candidate recovery against real repositories: the squash-integrated
//! dependency case, refusals that change nothing, interruption at every step,
//! rollback, and the outgoing-ancestry guard.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::domain::task::HumanReviewDecision;
use crate::test_helpers::create_test_task_full;
use std::sync::Arc;

struct IpcApp(crate::AppState);

impl crate::ipc::server::AppAccess for IpcApp {
    fn state(&self) -> &crate::AppState {
        &self.0
    }

    fn shows_requests_to_a_person(&self) -> bool {
        false
    }
}

fn ipc_context_for(state: &crate::AppState) -> crate::ipc::server::IpcContext {
    let mut ctx = crate::test_helpers::ipc_test_context(state.paths.clone());
    ctx.tasks = state.task.tasks.clone();
    ctx.projects = state.project.projects.clone();
    ctx.repositories = state.repository.repositories.clone();
    ctx.storage = state.storage.clone();
    ctx.worktree_manager = state.worktree_manager.clone();
    ctx.task_lifecycle_locks = state.task_lifecycle_locks.clone();
    ctx.executor = state.executor.clone();
    ctx.app = Some(Arc::new(IpcApp(state.clone())));
    ctx
}

fn ipc_peer() -> crate::ipc::server::PeerContext {
    crate::ipc::server::PeerContext {
        endpoint: slashit_ipc::Endpoint::Unix {
            path: PathBuf::from("/test/candidate-recovery.sock"),
        },
        os_verified: true,
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, body: &str, message: &str) -> String {
    std::fs::write(dir.join(file), body).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

struct Fixture {
    _tmp: tempfile::TempDir,
    state: crate::AppState,
    repo: PathBuf,
    origin: PathBuf,
    worktree: PathBuf,
    task_id: Uuid,
    dependency_id: Uuid,
    branch: String,
    candidate: String,
    base: String,
    target: String,
}

/// main `M0`; the dependency's commit `d1` (README untouched, `dep.txt`); the
/// Task's commit on top of `d1` (six files, like the real Task, as three here);
/// then `main` takes the dependency as a squash (`M1`, same `dep.txt`) and
/// `origin/main` is `M1`.
async fn fixture() -> Fixture {
    fixture_with(false).await
}

/// [`fixture`], with `main_moved`: `main` also changes `README.md` and adds
/// `main.txt` after the squash, so the recovered candidate's tree differs
/// from the original's outside the Task's own paths.
async fn fixture_with(main_moved: bool) -> Fixture {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("runtime"),
    ));
    let (state, _) = crate::app_core::build_state_with_paths(paths)
        .await
        .expect("state");

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    // A real, empty push remote: recovery asks it whether the Task branch
    // was published.
    let origin = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let m0 = commit(&repo, "README.md", "base\n", "init");
    git(&repo, &["checkout", "-q", "-b", "dependency-work"]);
    let d1 = commit(&repo, "dep.txt", "dependency\n", "dependency work");
    git(&repo, &["checkout", "-q", "main"]);

    let task_id = Uuid::new_v4();
    let branch = crate::worktree::WorktreeManager::branch_for_task(task_id);
    let worktree = tmp.path().join("checkout");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            worktree.to_str().unwrap(),
            &d1,
        ],
    );
    commit(&worktree, "a.txt", "a\n", "task a");
    commit(&worktree, "b.txt", "b\n", "task b");
    let candidate = git(&worktree, &["rev-parse", "HEAD"]);

    // The squash: the same dependency content under a new commit.
    let mut m1 = commit(&repo, "dep.txt", "dependency\n", "Dependency (squash)");
    if main_moved {
        std::fs::write(repo.join("README.md"), "base\nmain\n").unwrap();
        m1 = commit(&repo, "main.txt", "main\n", "main moves on");
    }
    git(&repo, &["update-ref", "refs/remotes/origin/main", &m1]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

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
    state.project.projects.write().await.insert(
        project_id,
        crate::domain::Project {
            id: project_id,
            name: "recovery".to_string(),
            repository_id: Some(repository_id),
            scope: crate::domain::project::ProjectScope::Standalone,
            state_location: crate::config::paths::StateLocation::External,
            base: Some(crate::domain::project::ProjectBase::LocalBranch {
                branch: "main".into(),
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

    let mut dependency = create_test_task_full("dependency", project_id, TaskStatus::Done, 0);
    dependency.base_commit = Some(m0);
    dependency.human_review.record_arrival();
    dependency
        .human_review
        .approve(Some(d1.clone()), chrono::Utc::now());
    let dependency_id = dependency.id;

    let mut task = create_test_task_full("dependent", project_id, TaskStatus::HumanReview, 0);
    task.id = task_id;
    task.dependencies = vec![dependency_id];
    task.branch_name = Some(branch.clone());
    task.worktree_path = Some(worktree.to_str().unwrap().to_string());
    task.base_commit = Some(d1.clone());
    task.branch_origin = Some(BranchOrigin::Stacked {
        parent_branch: "dependency-work".into(),
    });
    task.human_review.record_arrival();
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.insert(task_id, task.clone());
        tasks.insert(dependency_id, dependency.clone());
    }
    state
        .storage
        .save_project_tasks(project_id, &[task, dependency])
        .expect("seed board");

    Fixture {
        _tmp: tmp,
        state,
        repo,
        origin,
        worktree,
        task_id,
        dependency_id,
        branch,
        candidate,
        base: d1,
        target: m1,
    }
}

/// The Task's "ready for review" milestones for `arrival`, with their times.
fn arrival_milestones(t: &Task, arrival: u32) -> Vec<chrono::DateTime<chrono::Utc>> {
    t.activity
        .iter()
        .filter(|e| matches!(e.kind, ActivityKind::ReadyForReview { arrival: a } if a == arrival))
        .map(|e| e.at)
        .collect()
}

impl Fixture {
    fn expected(&self) -> Expected {
        Expected {
            candidate: self.candidate.clone(),
            base: self.base.clone(),
            target_branch: "main".into(),
            target: self.target.clone(),
            dependency: self.dependency_id,
        }
    }
    async fn task(&self) -> Task {
        self.state.task.tasks.read().await[&self.task_id].clone()
    }
    fn refs(&self) -> String {
        git(
            &self.repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }
    fn tip(&self) -> String {
        git(
            &self.repo,
            &["rev-parse", &format!("refs/heads/{}", self.branch)],
        )
    }
    async fn mutate(&self, change: impl Fn(&mut Task) + Send + Sync) {
        let apply =
            |staged: &mut HashMap<Uuid, Task>| change(staged.get_mut(&self.task_id).unwrap());
        crate::lifecycle::record(
            &self.state.task.tasks,
            &self.state.storage,
            self.task_id,
            &apply,
        )
        .await
        .unwrap();
    }
    /// Apply refused: the Task, the refs and the checkout are as they were.
    async fn assert_refused_without_change(&self, expected: &Expected, wanted: &str) {
        let (task, refs, tip) = (self.task().await, self.refs(), self.tip());
        let err = apply(&self.state, self.task_id, expected)
            .await
            .expect_err("must refuse");
        assert!(err.contains(wanted), "{err}");
        assert_eq!(
            serde_json::to_value(self.task().await).unwrap(),
            serde_json::to_value(task).unwrap()
        );
        assert_eq!(self.refs(), refs);
        assert_eq!(self.tip(), tip);
    }
}

#[tokio::test]
async fn preview_shows_the_mismatch_and_exact_paths_and_writes_nothing() {
    let f = fixture().await;
    let (task, refs) = (f.task().await, f.refs());
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert_eq!(p.state, PreviewState::Ready, "{:?}", p.refusals);
    assert!(p.ancestry_mismatch);
    assert_eq!(p.intended_paths, vec!["a.txt", "b.txt"]);
    assert_eq!(p.result_paths, p.intended_paths);
    assert!(p.delta_limited_to_task && p.conflicts.is_empty());
    assert_eq!(p.candidate.as_deref(), Some(f.candidate.as_str()));
    assert_eq!(p.target.as_deref(), Some(f.target.as_str()));
    assert!(p
        .dependency_integration
        .as_deref()
        .unwrap()
        .starts_with("squash"));
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        serde_json::to_value(task).unwrap()
    );
    assert_eq!(f.refs(), refs);
}

#[tokio::test]
async fn ipc_recovery_survives_task_reload_rollback_and_exact_candidate_approval() {
    let f = fixture().await;
    let peer = ipc_peer();
    let mut state = f.state.clone();
    let mut ctx = ipc_context_for(&state);
    let task_id = f.task_id.to_string();

    let preview = crate::ipc::handlers::dispatch(
        slashit_ipc::IpcRequest::PreviewCandidateRecovery {
            task_id: task_id.clone(),
            target_branch: None,
        },
        &ctx,
        &peer,
    )
    .await
    .response;
    assert!(preview.ok, "{:?}", preview.error);
    assert_eq!(preview.data["can_apply"], true);

    let expected = f.expected();
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    let interrupted = crate::ipc::handlers::dispatch(
        slashit_ipc::IpcRequest::ApplyCandidateRecovery {
            task_id: task_id.clone(),
            candidate: expected.candidate.clone(),
            base: expected.base.clone(),
            target_branch: expected.target_branch.clone(),
            target: expected.target.clone(),
            dependency: expected.dependency.to_string(),
        },
        &ctx,
        &peer,
    )
    .await
    .response;
    CRASH_AFTER.with(|c| c.set(None));
    assert!(!interrupted.ok);
    assert!(interrupted
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("injected crash"));
    assert_eq!(f.tip(), f.candidate, "Intent interruption moved no Git ref");

    // Reconstruct a fresh application state from the durable Task board, as a
    // process restart would. Project and repository configuration are restored
    // from the fixture's configured objects.
    let project = state.project.projects.read().await[&f.task().await.project_id].clone();
    let repository =
        state.repository.repositories.read().await[&project.repository_id.unwrap()].clone();
    let paths = state.paths.clone();
    let (restarted, _) = crate::app_core::build_state_with_paths(paths)
        .await
        .expect("restart test app state");
    restarted
        .project
        .projects
        .write()
        .await
        .insert(project.id, project);
    restarted
        .repository
        .repositories
        .write()
        .await
        .insert(repository.id, repository);
    let persisted = restarted
        .storage
        .load_project_tasks(f.task().await.project_id)
        .expect("read durable Task board");
    assert_eq!(persisted.len(), 2);
    restarted
        .task
        .tasks
        .write()
        .await
        .extend(persisted.into_iter().map(|task| (task.id, task)));
    state = restarted;
    ctx = ipc_context_for(&state);

    let persisted_intent = state.task.tasks.read().await[&f.task_id]
        .candidate_recovery
        .clone()
        .unwrap();
    assert_eq!(persisted_intent.phase, CandidateRecoveryPhase::Intent);
    assert_eq!(
        restack::exact_ref(&f.repo, &persisted_intent.original_ref)
            .await
            .unwrap(),
        None
    );

    let rolled_back = crate::ipc::handlers::dispatch(
        slashit_ipc::IpcRequest::RollbackCandidateRecovery {
            task_id: task_id.clone(),
        },
        &ctx,
        &peer,
    )
    .await
    .response;
    assert!(rolled_back.ok, "{:?}", rolled_back.error);
    assert!(rolled_back.data["notice"]
        .as_str()
        .unwrap_or_default()
        .contains("intentionally left untouched"));
    let record = state.task.tasks.read().await[&f.task_id]
        .candidate_recovery
        .clone()
        .unwrap();
    assert_eq!(record.phase, CandidateRecoveryPhase::RolledBack);
    assert_eq!(
        restack::exact_ref(&f.repo, &record.original_ref)
            .await
            .unwrap()
            .as_deref(),
        Some(f.candidate.as_str())
    );
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(
        git(
            &f.worktree,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        ""
    );

    let applied = crate::ipc::handlers::dispatch(
        slashit_ipc::IpcRequest::ApplyCandidateRecovery {
            task_id: task_id.clone(),
            candidate: expected.candidate.clone(),
            base: expected.base.clone(),
            target_branch: expected.target_branch.clone(),
            target: expected.target.clone(),
            dependency: expected.dependency.to_string(),
        },
        &ctx,
        &peer,
    )
    .await
    .response;
    assert!(applied.ok, "{:?}", applied.error);
    let recovered = state.task.tasks.read().await[&f.task_id].clone();
    let recovered_tip = recovered
        .candidate_recovery
        .as_ref()
        .unwrap()
        .recovered_tip
        .clone()
        .unwrap();
    assert!(recovered.unapproved_recovered_delivery_refusal().is_some());
    verify_outgoing_ancestry(&state, f.task_id, f.repo.to_str().unwrap(), &recovered_tip)
        .await
        .unwrap();
    assert!(
        verify_outgoing_ancestry(&state, f.task_id, f.repo.to_str().unwrap(), &f.candidate)
            .await
            .is_err()
    );

    let approved_tip = recovered_tip.clone();
    let approve = |tasks: &mut HashMap<Uuid, Task>| {
        if let Some(task) = tasks.get_mut(&f.task_id) {
            task.human_review
                .approve(Some(approved_tip.clone()), chrono::Utc::now());
        }
    };
    crate::lifecycle::record(&state.task.tasks, &state.storage, f.task_id, &approve)
        .await
        .unwrap();
    let approved = state.task.tasks.read().await[&f.task_id].clone();
    assert!(approved.unapproved_recovered_delivery_refusal().is_none());
    verify_outgoing_ancestry(&state, f.task_id, f.repo.to_str().unwrap(), &recovered_tip)
        .await
        .unwrap();
}

#[tokio::test]
async fn apply_recovers_exactly_the_task_delta_into_a_new_unapproved_arrival() {
    let f = fixture().await;
    let before = f.task().await;
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(!out.already_done && !out.resumed);

    let t = f.task().await;
    let rec = t.candidate_recovery.clone().unwrap();
    assert_eq!(rec.phase, CandidateRecoveryPhase::Recovered);
    // Same Task, Run, Checkout, dependency and admission.
    assert_eq!(t.id, before.id);
    assert_eq!(t.worktree_path, before.worktree_path);
    assert_eq!(t.branch_name, before.branch_name);
    assert_eq!(t.dependencies, before.dependencies);
    assert_eq!(t.checkout_admission, before.checkout_admission);
    assert_eq!(t.human_review.entries, before.human_review.entries);
    // Base and origin reconciled; a new arrival with no decision.
    assert_eq!(t.base_commit.as_deref(), Some(f.target.as_str()));
    assert_eq!(
        t.branch_origin,
        Some(BranchOrigin::DefaultBase {
            branch: Some("main".into())
        })
    );
    assert_eq!(t.human_review.arrivals, before.human_review.arrivals + 1);
    assert!(t.human_review.current_decision().is_none());
    assert!(t.human_review.latest_approved_tip().is_none());
    // The new arrival is on the timeline, stamped with the recovery's finish.
    assert_eq!(
        arrival_milestones(&t, t.human_review.arrivals),
        vec![rec.finished_at.unwrap()]
    );

    // The original is preserved; the branch and Checkout hold the replay.
    let recovered = f.tip();
    assert_ne!(recovered, f.candidate);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.original_ref]), f.candidate);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.recovered_ref]), recovered);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), recovered);
    assert_eq!(rec.recovered_tip.as_deref(), Some(recovered.as_str()));
    assert_eq!(
        git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]),
        rec.expected_tree
    );
    // The transient replay backup is retired, so it cannot block a later recovery.
    assert_eq!(
        git(&f.repo, &["for-each-ref", &restack::backup_ref(f.task_id)]),
        ""
    );
    // Outgoing comparison: target is an ancestor and only the Task delta is above it.
    assert_eq!(
        git(
            &f.repo,
            &["rev-list", "--count", &format!("{}..{recovered}", f.target)]
        ),
        "2"
    );
    assert_eq!(
        git(&f.repo, &["diff", "--name-only", &f.target, &recovered]),
        "a.txt\nb.txt"
    );
    verify_outgoing_ancestry(&f.state, f.task_id, f.repo.to_str().unwrap(), &recovered)
        .await
        .unwrap();
    // The historical candidate (inherited dependency commits) is not publishable.
    let err = verify_outgoing_ancestry(&f.state, f.task_id, f.repo.to_str().unwrap(), &f.candidate)
        .await
        .unwrap_err();
    assert!(err.contains("outgoing ancestry"), "{err}");

    // Approval never carried over: the recovered commit has no coverage until a fresh approval.
    assert!(t.human_review.binds(true, Some(&recovered)).is_ok());
    assert!(!t.human_review.is_approved());

    // Retry is idempotent and creates no second arrival.
    let again = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(again.already_done);
    assert_eq!(
        f.task().await.human_review.arrivals,
        before.human_review.arrivals + 1
    );
    assert_eq!(
        f.task().await.activity,
        t.activity,
        "a retry records no second milestone"
    );
    assert_eq!(f.tip(), recovered);
    // Cleanup can be retried from the durable terminal state if a prior
    // retirement failed after recovery was recorded.
    git(
        &f.repo,
        &[
            "update-ref",
            &restack::backup_ref(f.task_id),
            &f.candidate,
            "",
        ],
    );
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect("idempotent Apply retries owned backup retirement");
    assert_eq!(
        git(&f.repo, &["for-each-ref", &restack::backup_ref(f.task_id)]),
        ""
    );
}

#[tokio::test]
async fn apply_refuses_without_partial_mutation() {
    // Changed expected identities.
    let f = fixture().await;
    let mut e = f.expected();
    e.target = f.candidate.clone();
    f.assert_refused_without_change(&e, "no longer matches")
        .await;
    let mut e = f.expected();
    e.candidate = f.base.clone();
    f.assert_refused_without_change(&e, "changed since the preview")
        .await;

    // Dirty Checkout.
    let f = fixture().await;
    std::fs::write(f.worktree.join("a.txt"), "dirty\n").unwrap();
    f.assert_refused_without_change(&f.expected(), "uncommitted")
        .await;

    // Unresolved dependency.
    let f = fixture().await;
    let dep = f.dependency_id;
    {
        let mut tasks = f.state.task.tasks.write().await;
        tasks.get_mut(&dep).unwrap().status = TaskStatus::HumanReview;
    }
    f.assert_refused_without_change(&f.expected(), "not completed")
        .await;

    // Approved.
    let f = fixture().await;
    f.mutate(|t| t.human_review.approve(Some("x".into()), chrono::Utc::now()))
        .await;
    f.assert_refused_without_change(&f.expected(), "decision")
        .await;

    // Published.
    let f = fixture().await;
    f.mutate(|t| t.pr_url = Some("https://github.com/o/r/pull/1".into()))
        .await;
    f.assert_refused_without_change(&f.expected(), "pull request")
        .await;

    // Another ref owns the candidate.
    let f = fixture().await;
    git(&f.repo, &["branch", "other-owner", &f.candidate]);
    f.assert_refused_without_change(&f.expected(), "not certain")
        .await;

    // Another Task records the branch.
    let f = fixture().await;
    let mut other = create_test_task_full("other", f.task().await.project_id, TaskStatus::Done, 0);
    other.branch_name = Some(f.branch.clone());
    f.state.task.tasks.write().await.insert(other.id, other);
    f.assert_refused_without_change(&f.expected(), "not certain")
        .await;

    // Unverified dependency integration: main lacks the dependency content.
    let f = fixture().await;
    git(
        &f.repo,
        &[
            "update-ref",
            "refs/remotes/origin/main",
            &git(&f.repo, &["rev-parse", "main~1"]),
        ],
    );
    let mut e = f.expected();
    e.target = git(&f.repo, &["rev-parse", "main~1"]);
    f.assert_refused_without_change(&e, "not verified").await;
}

#[tokio::test]
async fn apply_refuses_a_conflicting_replay() {
    let f = fixture().await;
    let m2 = commit(&f.repo, "a.txt", "conflicting\n", "main edits a.txt");
    git(&f.repo, &["update-ref", "refs/remotes/origin/main", &m2]);
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert_eq!(p.conflicts, vec!["a.txt"]);
    assert!(!p.can_apply);
    let mut e = f.expected();
    e.target = m2;
    f.assert_refused_without_change(&e, "conflicts").await;
}

/// A Task commit that conflicts with the target and a later one that undoes
/// it merge cleanly as a whole, but the rebase stops at the first: preview
/// replays commit by commit and refuses.
#[tokio::test]
async fn preview_refuses_a_conflict_hidden_in_an_intermediate_commit() {
    let f = fixture().await;
    commit(&f.worktree, "README.md", "task\n", "task edits README");
    commit(&f.worktree, "README.md", "base\n", "task reverts README");
    let m2 = commit(&f.repo, "README.md", "main\n", "main edits README");
    git(&f.repo, &["update-ref", "refs/remotes/origin/main", &m2]);
    let (task, refs) = (f.task().await, f.refs());
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert_eq!(p.conflicts, vec!["README.md"]);
    assert!(!p.can_apply && p.state != PreviewState::Ready);
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        serde_json::to_value(task).unwrap()
    );
    assert_eq!(f.refs(), refs);
}

#[tokio::test]
async fn preview_and_apply_agree_when_a_task_commit_would_become_empty() {
    let f = fixture().await;
    // The first Task commit is already present on the target. Rebase would
    // silently omit it even though the second Task commit can still replay.
    let target = commit(&f.repo, "a.txt", "a\n", "main already has task a");
    git(
        &f.repo,
        &["update-ref", "refs/remotes/origin/main", &target],
    );
    let mut expected = f.expected();
    expected.target = target;

    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(!p.can_apply);
    assert_eq!(
        p.empty_replay_commits,
        vec![git(
            &f.repo,
            &[
                "rev-list",
                "--reverse",
                &format!("{}..{}", f.base, f.candidate)
            ]
        )
        .lines()
        .next()
        .unwrap()
        .to_string()]
    );
    assert!(
        p.refusals
            .iter()
            .any(|r| r.contains("make commit(s)") && r.contains("empty")),
        "{:?}",
        p.refusals
    );
    f.assert_refused_without_change(&expected, "make commit(s)")
        .await;
}

#[tokio::test]
async fn preview_refuses_a_path_hidden_by_a_later_revert() {
    let f = fixture().await;
    commit(
        &f.worktree,
        "temporary.txt",
        "temporary\n",
        "temporary path",
    );
    git(&f.worktree, &["rm", "-q", "temporary.txt"]);
    git(&f.worktree, &["commit", "-q", "-m", "hide temporary path"]);
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(!p.can_apply);
    assert!(
        p.refusals
            .iter()
            .any(|r| r.contains("cannot prove that intermediate edits are visible")),
        "{:?}",
        p.refusals
    );
    assert!(p.intended_paths.iter().all(|path| path != "temporary.txt"));
}

#[tokio::test]
async fn preview_refuses_intermediate_changes_hidden_on_an_allowed_path() {
    let f = fixture().await;
    commit(
        &f.worktree,
        "a.txt",
        "hidden intermediate\n",
        "intermediate edit",
    );
    commit(&f.worktree, "a.txt", "a\n", "revert intermediate edit");
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(!p.can_apply);
    assert!(
        p.intended_paths.contains(&"a.txt".to_string()),
        "the path is otherwise allowed"
    );
    assert!(
        p.refusals
            .iter()
            .any(|r| r.contains("a.txt") && r.contains("intermediate edits")),
        "{:?}",
        p.refusals
    );
}

#[tokio::test]
async fn preview_and_apply_refuse_a_detached_task_checkout() {
    let f = fixture().await;
    git(&f.worktree, &["checkout", "-q", "--detach", &f.candidate]);
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(!p.can_apply);
    assert!(
        p.refusals.iter().any(|r| r.contains("does not have")),
        "{:?}",
        p.refusals
    );
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("detached Checkout must be refused");
    assert!(err.contains("does not have"), "{err}");
    assert!(f.task().await.candidate_recovery.is_none());
    assert_eq!(f.tip(), f.candidate);
}

/// A filesystem that cannot synchronize the board's directory confirms no
/// record as durable, so recovery starts nothing and continues nothing on it.
#[tokio::test]
async fn an_unsyncable_board_directory_is_never_reported_as_durable() {
    use slashit_durable_fs::{fault, Stage as FsStage};
    let f = fixture().await;
    let refs = f.refs();
    {
        let _fault = fault::fail_every(FsStage::SyncDirectory, std::io::ErrorKind::Unsupported);
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("unconfirmable durability must not succeed");
        assert!(
            err.contains("could not be synchronized") && err.contains("No Git change"),
            "{err}"
        );
        assert_eq!(f.tip(), f.candidate);
        assert_eq!(f.refs(), refs, "no reference moved");

        // Resuming does not move Git on such a filesystem either.
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("resume must not run on an unconfirmable board");
        assert!(err.contains("could not be synchronized"), "{err}");
        assert_eq!(f.refs(), refs);
        assert_eq!(f.tip(), f.candidate);
    }
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect("a filesystem that can answer resumes");
    assert!(f.task().await.candidate_recovery.unwrap().is_recovered());
}

/// The Task board's own directory exists and syncs, but the write creates a
/// directory entry (the board directory was removed) whose sync is
/// unsupported: the aggregate result is not durable, so a final-directory
/// probe alone would have called it confirmed. No Git step runs, and a retry
/// on a filesystem that can answer re-syncs the owed entry and continues.
#[tokio::test]
async fn an_unsyncable_created_directory_entry_is_never_reported_as_durable() {
    use slashit_durable_fs::{fault, Stage as FsStage};
    let f = fixture().await;
    let refs = f.refs();
    let project_id = f.task().await.project_id;
    let board = f
        .state
        .storage
        .tasks_board_files(project_id)
        .into_iter()
        .find(|p| p.exists())
        .expect("a board file");
    std::fs::remove_dir_all(board.parent().unwrap()).unwrap();
    {
        let _fault = fault::fail_every(
            FsStage::SyncCreatedDirectory,
            std::io::ErrorKind::Unsupported,
        );
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("an unconfirmed created entry must not succeed");
        assert!(
            err.contains("could not be synchronized") && err.contains("No Git change"),
            "{err}"
        );
        assert_eq!((f.refs(), f.tip()), (refs.clone(), f.candidate.clone()));
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("resume must not run on an unconfirmed entry");
        assert!(err.contains("could not be confirmed durable"), "{err}");
        assert_eq!((f.refs(), f.tip()), (refs, f.candidate.clone()));
    }
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect("the retry re-syncs the owed entry and continues");
    assert!(f.task().await.candidate_recovery.unwrap().is_recovered());
}

/// A recovery interrupted before the replay, then the Checkout was detached:
/// resuming refuses without moving a ref or the record, keeps the candidate,
/// and continues once the branch is checked out again.
#[tokio::test]
async fn resuming_a_recovery_in_a_detached_checkout_refuses_and_keeps_the_candidate() {
    for stage in [Stage::AfterIntent, Stage::AfterPreserved] {
        let f = fixture().await;
        CRASH_AFTER.with(|c| c.set(Some(stage)));
        apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("crash");
        CRASH_AFTER.with(|c| c.set(None));
        git(&f.worktree, &["checkout", "-q", "--detach", &f.candidate]);
        let before = serde_json::to_value(f.task().await).unwrap();

        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("detached resume must be refused");
        assert!(
            err.contains("does not have") || err.contains("on hold"),
            "{stage:?}: {err}"
        );
        assert_eq!(
            f.tip(),
            f.candidate,
            "{stage:?}: the candidate is untouched"
        );
        let rec = f.task().await.candidate_recovery.unwrap();
        assert_eq!(
            git(&f.repo, &["rev-parse", &rec.original_ref]),
            f.candidate,
            "{stage:?}: the original is preserved"
        );
        assert!(
            rec.recovered_tip.is_none() && !f.refs().contains("/recovered"),
            "{stage:?}: nothing was replayed"
        );
        let after = f.task().await;
        assert_eq!(after.human_review.arrivals, 1, "{stage:?}: no arrival");
        assert_eq!(
            after.base_commit.as_deref(),
            Some(f.base.as_str()),
            "{stage:?}"
        );
        if after.candidate_recovery.as_ref().unwrap().hold.is_none() {
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                before,
                "{stage:?}: nothing was recorded"
            );
        }

        // The actionable fix: check the branch out again, then resume.
        git(&f.worktree, &["checkout", "-q", &f.branch]);
        apply(&f.state, f.task_id, &f.expected())
            .await
            .unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        let t = f.task().await;
        assert!(
            t.candidate_recovery.as_ref().unwrap().is_recovered(),
            "{stage:?}"
        );
        assert_eq!(t.human_review.arrivals, 2, "{stage:?}");
    }
}

/// A recovery interrupted after the replay was recorded (`Replayed`), then the
/// Checkout was detached at the recovered commit: resuming refuses without
/// moving a ref, the index, the worktree or any approval state, keeps both
/// candidates, and finishes once the branch is checked out again.
#[tokio::test]
async fn resuming_a_replayed_recovery_in_a_detached_checkout_refuses_without_mutation() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayRecorded)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    let rec = f.task().await.candidate_recovery.unwrap();
    assert!(
        rec.phase == CandidateRecoveryPhase::Replayed,
        "persisted Replayed state"
    );
    let recovered = rec.recovered_tip.clone().expect("replay recorded");
    assert_eq!(f.tip(), recovered);
    git(&f.worktree, &["checkout", "-q", "--detach", &recovered]);
    let refs = f.refs();
    let head = git(&f.worktree, &["rev-parse", "HEAD"]);
    let status = git(&f.worktree, &["status", "--porcelain"]);
    let tree = git(&f.worktree, &["write-tree"]);
    let before = f.task().await;

    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("detached resume must be refused");
    assert!(
        err.contains("does not have") || err.contains("on hold"),
        "{err}"
    );
    assert_eq!(f.refs(), refs, "no reference moved");
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&f.worktree, &["status", "--porcelain"]), status);
    assert_eq!(git(&f.worktree, &["write-tree"]), tree, "index untouched");
    assert_eq!(
        git(&f.repo, &["rev-parse", &rec.original_ref]),
        f.candidate,
        "the original is preserved"
    );
    let after = f.task().await;
    let after_rec = after.candidate_recovery.clone().unwrap();
    assert!(after_rec.phase == CandidateRecoveryPhase::Replayed && !after_rec.is_recovered());
    assert_eq!(after_rec.recovered_tip.as_deref(), Some(recovered.as_str()));
    assert_eq!(
        after.human_review.arrivals, before.human_review.arrivals,
        "no arrival"
    );
    assert_eq!(
        after.human_review.entries.len(),
        before.human_review.entries.len()
    );
    assert!(after
        .human_review
        .entries
        .iter()
        .all(|e| e.decision != HumanReviewDecision::Approved));
    assert_eq!(after.base_commit, before.base_commit);
    assert_eq!(after.branch_origin, before.branch_origin);

    git(&f.worktree, &["checkout", "-q", &f.branch]);
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect("resumes once the branch is checked out");
    let t = f.task().await;
    assert!(t.candidate_recovery.as_ref().unwrap().is_recovered());
    assert_eq!(t.human_review.arrivals, 2);
    assert_eq!(f.tip(), recovered);
}

/// Several push URLs on `origin`: recovery reads every one, and one that
/// cannot be read refuses (absence is not assumed).
#[tokio::test]
async fn an_ambiguous_push_destination_is_refused_before_any_mutation() {
    let configs: [(&str, Vec<String>); 2] = [
        (
            "two push URLs",
            vec![
                "config".into(),
                "--add".into(),
                "remote.origin.pushurl".into(),
                "/nonexistent/one.git".into(),
            ],
        ),
        (
            "pushInsteadOf-free second url",
            vec![
                "remote".into(),
                "set-url".into(),
                "--add".into(),
                "--push".into(),
                "origin".into(),
                "/nonexistent/two.git".into(),
            ],
        ),
    ];
    for (name, args) in configs {
        let f = fixture().await;
        let args: Vec<String> = args
            .into_iter()
            .map(|a| a.replace("BRANCH", &f.branch))
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if name == "two push URLs" {
            // The first push URL must exist so only the second makes it ambiguous.
            git(
                &f.repo,
                &[
                    "config",
                    "remote.origin.pushurl",
                    f.origin.to_str().unwrap(),
                ],
            );
        }
        if name.starts_with("pushInsteadOf") {
            git(
                &f.repo,
                &[
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    f.origin.to_str().unwrap(),
                ],
            );
        }
        git(&f.repo, &args);
        let (refs, before) = (f.refs(), serde_json::to_value(f.task().await).unwrap());

        let p = preview(&f.state, f.task_id, None).await.unwrap();
        assert!(!p.can_apply, "{name}");
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err(name);
        assert!(err.contains("could not be checked"), "{name}: {err}");
        assert_eq!(f.tip(), f.candidate, "{name}");
        assert_eq!(f.refs(), refs, "{name}");
        assert_eq!(
            serde_json::to_value(f.task().await).unwrap(),
            before,
            "{name}"
        );
    }
}

/// `remote.pushDefault` and a branch `pushRemote` do not redirect the
/// application's explicit `git push origin <refspec>`, but a person's push
/// could have used them: a destination they name that is readable and lacks
/// the branch lets recovery proceed, and one that cannot be read refuses.
#[tokio::test]
async fn configured_push_destinations_are_read_not_assumed() {
    for name in ["remote.pushDefault", "branch pushRemote"] {
        for readable in [true, false] {
            let f = fixture().await;
            let other = f.repo.parent().unwrap().join("other.git");
            if readable {
                git(
                    f.repo.parent().unwrap(),
                    &["init", "-q", "--bare", other.to_str().unwrap()],
                );
            }
            let key = if name == "remote.pushDefault" {
                "remote.pushDefault".to_string()
            } else {
                format!("branch.{}.pushRemote", f.branch)
            };
            git(&f.repo, &["config", &key, other.to_str().unwrap()]);
            let p = preview(&f.state, f.task_id, None).await.unwrap();
            assert_eq!(p.can_apply, readable, "{name} readable={readable}");
            let result = apply(&f.state, f.task_id, &f.expected()).await;
            assert_eq!(
                result.is_ok(),
                readable,
                "{name} readable={readable}: {result:?}"
            );
            if !readable {
                assert_eq!(f.tip(), f.candidate);
                assert!(f.task().await.candidate_recovery.is_none());
            }
        }
    }
}

/// A push remote named `origin` that matches the configuration is still read.
#[tokio::test]
async fn a_push_configuration_naming_origin_is_not_ambiguous() {
    let f = fixture().await;
    git(&f.repo, &["config", "remote.pushDefault", "origin"]);
    git(
        &f.repo,
        &[
            "config",
            &format!("branch.{}.pushRemote", f.branch),
            "origin",
        ],
    );
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect("origin-only configuration recovers");
}

#[tokio::test]
async fn an_interruption_at_any_step_resumes_or_holds_and_never_repeats_the_replay() {
    for stage in [
        Stage::AfterIntent,
        Stage::AfterPreserved,
        Stage::AfterReplay,
        Stage::AfterReplayRecorded,
        Stage::AfterRecovered,
    ] {
        let f = fixture().await;
        let arrivals = f.task().await.human_review.arrivals;
        CRASH_AFTER.with(|c| c.set(Some(stage)));
        let err = apply(&f.state, f.task_id, &f.expected())
            .await
            .expect_err("crash");
        CRASH_AFTER.with(|c| c.set(None));
        assert!(err.contains("injected crash"), "{stage:?}: {err}");

        // While unfinished the Task refuses everything else.
        let mid = f.task().await;
        if stage != Stage::AfterRecovered {
            assert!(mid.republish_pending_refusal().is_some(), "{stage:?}");
        }

        let out = apply(&f.state, f.task_id, &f.expected())
            .await
            .unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        assert_eq!(
            out.already_done,
            stage == Stage::AfterRecovered,
            "{stage:?}"
        );
        let t = f.task().await;
        assert_eq!(
            t.candidate_recovery.as_ref().unwrap().phase,
            CandidateRecoveryPhase::Recovered,
            "{stage:?}"
        );
        assert_eq!(
            t.human_review.arrivals,
            arrivals + 1,
            "{stage:?}: exactly one arrival"
        );
        assert_eq!(
            arrival_milestones(&t, arrivals + 1).len(),
            1,
            "{stage:?}: exactly one milestone"
        );
        assert_eq!(
            git(
                &f.repo,
                &["rev-list", "--count", &format!("{}..{}", f.target, f.tip())]
            ),
            "2"
        );
        assert_eq!(
            git(
                &f.repo,
                &["rev-parse", &t.candidate_recovery.unwrap().original_ref]
            ),
            f.candidate
        );
    }
}

#[tokio::test]
async fn an_unknown_branch_state_after_an_interruption_holds_and_keeps_both_refs() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    // Someone moved the branch to something that is neither candidate nor replay.
    git(&f.worktree, &["reset", "-q", "--hard", &f.base]);
    let err = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(err.contains("on hold"), "{err}");
    let t = f.task().await;
    let rec = t.candidate_recovery.unwrap();
    assert!(rec.hold.is_some());
    assert_eq!(git(&f.repo, &["rev-parse", &rec.original_ref]), f.candidate);
    assert_eq!(t.human_review.arrivals, 1, "no arrival while held");
}

/// Hold a recovery: interrupted after its intent, then the branch was moved
/// to something that is neither the candidate nor its replay.
async fn held_fixture() -> Fixture {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    git(&f.worktree, &["reset", "-q", "--hard", &f.base]);
    let err = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(err.contains("on hold"), "{err}");
    f
}

#[tokio::test]
async fn preview_of_a_persistent_hold_reports_it_and_does_not_offer_apply() {
    let f = held_fixture().await;
    let (task, refs) = (f.task().await, f.refs());
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert_eq!(p.state, PreviewState::Held);
    assert!(!p.can_apply);
    let reason = task
        .candidate_recovery
        .as_ref()
        .unwrap()
        .hold
        .clone()
        .unwrap();
    assert!(
        p.refusals[0].contains("on hold") && p.refusals[0].contains(&reason),
        "{:?}",
        p.refusals
    );
    assert!(
        p.refusals
            .iter()
            .any(|r| r.contains("neither the original candidate")),
        "{:?}",
        p.refusals
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        serde_json::to_value(task).unwrap()
    );
    assert_eq!(f.refs(), refs);
    // Apply agrees with the preview: it still holds.
    assert!(apply(&f.state, f.task_id, &f.expected())
        .await
        .unwrap_err()
        .contains("on hold"));
}

#[tokio::test]
async fn a_resolved_hold_is_offered_for_retry_and_apply_then_recovers() {
    let f = held_fixture().await;
    // The cause is resolved: the branch is back at the original candidate.
    git(&f.worktree, &["reset", "-q", "--hard", &f.candidate]);
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert_eq!(
        p.state,
        PreviewState::Held,
        "the earlier hold is still reported"
    );
    assert!(p.recovery.as_ref().unwrap().hold.is_some());
    assert!(p.can_apply && p.refusals.is_empty(), "{:?}", p.refusals);

    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(out.resumed);
    let rec = f.task().await.candidate_recovery.unwrap();
    assert_eq!(rec.phase, CandidateRecoveryPhase::Recovered);
    assert!(rec.hold.is_none());
    assert_eq!(
        preview(&f.state, f.task_id, None).await.unwrap().state,
        PreviewState::Recovered
    );
}

#[tokio::test]
async fn rollback_restores_the_original_and_keeps_the_recovered_candidate_auditable() {
    let f = fixture().await;
    // Unrelated history: the current arrival's own milestone.
    let current = f.task().await.human_review.arrivals;
    f.mutate(move |t| {
        t.record_activity(ActivityKind::ReadyForReview { arrival: current });
    })
    .await;
    let before = f.task().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let rec = f.task().await.candidate_recovery.unwrap();
    let recovered = f.tip();
    assert_eq!(arrival_milestones(&f.task().await, current + 1).len(), 1);
    // A transient backup left at the original candidate is retired by the rollback too.
    git(
        &f.repo,
        &[
            "update-ref",
            &restack::backup_ref(f.task_id),
            &f.candidate,
            "",
        ],
    );

    let out = rollback(&f.state, f.task_id).await.unwrap();
    assert_eq!(
        git(&f.repo, &["for-each-ref", &restack::backup_ref(f.task_id)]),
        ""
    );
    assert!(out
        .notice
        .as_deref()
        .unwrap_or_default()
        .contains("intentionally left untouched"));
    assert_eq!(out.recovery.phase, CandidateRecoveryPhase::RolledBack);
    let t = f.task().await;
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.candidate);
    assert_eq!(t.base_commit, before.base_commit);
    assert_eq!(t.branch_origin, before.branch_origin);
    assert_eq!(t.dependencies, before.dependencies);
    assert_eq!(t.human_review, before.human_review);
    // Only the reverted arrival's milestone is withdrawn; the rest stays.
    let after: Vec<_> = t
        .activity
        .iter()
        .filter(|e| !matches!(e.kind, ActivityKind::Moved { .. }))
        .collect();
    let kept: Vec<_> = before
        .activity
        .iter()
        .filter(|e| !matches!(e.kind, ActivityKind::Moved { .. }))
        .collect();
    assert_eq!(after, kept);
    assert!(arrival_milestones(&t, current + 1).is_empty());
    assert_eq!(arrival_milestones(&t, current).len(), 1);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.recovered_ref]), recovered);
    assert!(rollback(&f.state, f.task_id).await.unwrap().already_done);
    assert_eq!(f.task().await.activity, t.activity);
    git(
        &f.repo,
        &[
            "update-ref",
            &restack::backup_ref(f.task_id),
            &f.candidate,
            "",
        ],
    );
    let repeated = rollback(&f.state, f.task_id).await.unwrap();
    assert!(repeated.already_done);
    assert!(repeated
        .notice
        .as_deref()
        .unwrap_or_default()
        .contains("intentionally left untouched"));
    assert_eq!(
        git(&f.repo, &["for-each-ref", &restack::backup_ref(f.task_id)]),
        ""
    );

    // A rolled-back Task can be recovered again, and that arrival is on the
    // timeline: the withdrawn milestone does not suppress it.
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let t = f.task().await;
    assert_eq!(t.human_review.arrivals, before.human_review.arrivals + 1);
    let again = t.candidate_recovery.as_ref().unwrap().finished_at.unwrap();
    assert_eq!(arrival_milestones(&t, current + 1), vec![again]);
}

#[tokio::test]
async fn rollback_keeps_a_milestone_for_the_same_arrival_that_the_recovery_did_not_record() {
    let f = fixture().await;
    let next = f.task().await.human_review.arrivals + 1;
    let earlier = chrono::Utc::now() - chrono::Duration::hours(1);
    f.mutate(move |t| {
        t.record_activity_at(earlier, ActivityKind::ReadyForReview { arrival: next });
    })
    .await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    // Once-only per arrival: the recovery added no second one.
    assert_eq!(arrival_milestones(&f.task().await, next), vec![earlier]);
    rollback(&f.state, f.task_id).await.unwrap();
    assert_eq!(arrival_milestones(&f.task().await, next), vec![earlier]);
}

#[tokio::test]
async fn an_interrupted_rollback_resumes() {
    for stage in [Stage::AfterRollbackIntent, Stage::AfterBranchRestored] {
        let f = fixture().await;
        let before = f.task().await;
        apply(&f.state, f.task_id, &f.expected()).await.unwrap();
        CRASH_AFTER.with(|c| c.set(Some(stage)));
        rollback(&f.state, f.task_id).await.expect_err("crash");
        CRASH_AFTER.with(|c| c.set(None));
        let out = rollback(&f.state, f.task_id)
            .await
            .unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        assert!(out.resumed, "{stage:?}");
        let t = f.task().await;
        assert_eq!(f.tip(), f.candidate);
        assert_eq!(t.base_commit, before.base_commit);
        assert_eq!(t.human_review.arrivals, before.human_review.arrivals);
        assert!(
            arrival_milestones(&t, before.human_review.arrivals + 1).is_empty(),
            "{stage:?}"
        );
    }
}

/// A rollback interrupted after its compare-and-swap branch update. The
/// Checkout index and files remain exactly at the recovered candidate.
async fn interrupted_between_ref_and_files() -> (Fixture, String) {
    let f = fixture_with(true).await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();
    assert_ne!(
        git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]),
        git(
            &f.repo,
            &["rev-parse", &format!("{}^{{tree}}", f.candidate)]
        ),
        "the fixture must make the two candidates' files differ"
    );
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterBranchRestored)));
    rollback(&f.state, f.task_id).await.expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.candidate);
    assert!(f.worktree.join("main.txt").exists());
    (f, recovered)
}

impl Fixture {
    async fn assert_rolled_back_ref_only(&self, recovered_tree: &str) {
        let t = self.task().await;
        assert_eq!(
            t.candidate_recovery.as_ref().unwrap().phase,
            CandidateRecoveryPhase::RolledBack
        );
        assert_eq!(self.tip(), self.candidate);
        assert_eq!(git(&self.worktree, &["rev-parse", "HEAD"]), self.candidate);
        assert_eq!(
            git(&self.worktree, &["write-tree"]),
            recovered_tree,
            "rollback does not rewrite the index"
        );
    }
    async fn assert_held_unchanged(&self, err: &str, wanted: &str, path: &str, body: Option<&str>) {
        assert!(err.contains(wanted), "{err}");
        let rec = self.task().await.candidate_recovery.unwrap();
        assert_eq!(rec.phase, CandidateRecoveryPhase::RollingBack);
        assert!(rec.hold.is_some());
        assert_eq!(self.tip(), self.candidate);
        assert_eq!(
            std::fs::read_to_string(self.worktree.join(path))
                .ok()
                .as_deref(),
            body
        );
    }
}

#[tokio::test]
async fn a_rollback_interrupted_between_the_branch_ref_and_the_files_resumes() {
    let (f, recovered) = interrupted_between_ref_and_files().await;
    let recovered_tree = git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]);
    let out = rollback(&f.state, f.task_id).await.unwrap();
    assert!(out.resumed);
    f.assert_rolled_back_ref_only(&recovered_tree).await;
    let rec = f.task().await.candidate_recovery.unwrap();
    assert_eq!(git(&f.repo, &["rev-parse", &rec.recovered_ref]), recovered);
    // Repeating it changes nothing.
    assert!(rollback(&f.state, f.task_id).await.unwrap().already_done);
    f.assert_rolled_back_ref_only(&recovered_tree).await;
}

#[tokio::test]
async fn interrupted_reference_only_rollback_preserves_external_staged_untracked_and_ignored_edits()
{
    let (f, recovered) = interrupted_between_ref_and_files().await;
    let recovered_tree = git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]);
    std::fs::write(f.worktree.join("a.txt"), "external edit\n").unwrap();
    std::fs::write(f.worktree.join("new.txt"), "untracked\n").unwrap();
    std::fs::write(f.worktree.join("staged.txt"), "staged\n").unwrap();
    git(&f.worktree, &["add", "staged.txt"]);
    let common = PathBuf::from(git(
        &f.worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    std::fs::write(common.join("info/exclude"), "ignored.txt\n").unwrap();
    std::fs::write(f.worktree.join("ignored.txt"), "ignored external edit\n").unwrap();
    let index_tree = git(&f.worktree, &["write-tree"]);

    rollback(&f.state, f.task_id).await.unwrap();
    f.assert_rolled_back_ref_only(&index_tree).await;
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("a.txt")).unwrap(),
        "external edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("new.txt")).unwrap(),
        "untracked\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("staged.txt")).unwrap(),
        "staged\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("ignored.txt")).unwrap(),
        "ignored external edit\n"
    );
    assert_eq!(
        recovered_tree,
        git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]),
        "recovered candidate stays reachable"
    );
}

#[tokio::test]
async fn reference_only_rollback_preserves_external_changes_of_every_kind() {
    // An edit to a file both candidates share.
    let (f, _) = interrupted_between_ref_and_files().await;
    std::fs::write(f.worktree.join("a.txt"), "edited\n").unwrap();
    let out = rollback(&f.state, f.task_id).await.unwrap();
    assert!(out
        .notice
        .as_deref()
        .unwrap_or_default()
        .contains("intentionally left untouched"));
    f.assert_rolled_back_ref_only(&git(&f.worktree, &["write-tree"]))
        .await;
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("a.txt")).unwrap(),
        "edited\n"
    );
    assert!(rollback(&f.state, f.task_id).await.unwrap().already_done);
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("a.txt")).unwrap(),
        "edited\n"
    );

    // An edit to a file the restore would change.
    let (f, _) = interrupted_between_ref_and_files().await;
    std::fs::write(f.worktree.join("main.txt"), "mine\n").unwrap();
    rollback(&f.state, f.task_id).await.unwrap();
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("main.txt")).unwrap(),
        "mine\n"
    );

    // An untracked file.
    let (f, _) = interrupted_between_ref_and_files().await;
    std::fs::write(f.worktree.join("notes.txt"), "notes\n").unwrap();
    rollback(&f.state, f.task_id).await.unwrap();
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("notes.txt")).unwrap(),
        "notes\n"
    );

    // A staged change is left in the index while only the branch ref is restored.
    let (f, recovered) = interrupted_between_ref_and_files().await;
    std::fs::write(f.worktree.join("staged.txt"), "staged\n").unwrap();
    git(&f.worktree, &["add", "staged.txt"]);
    let index = git(&f.worktree, &["write-tree"]);
    rollback(&f.state, f.task_id).await.unwrap();
    f.assert_rolled_back_ref_only(&index).await;
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("staged.txt")).unwrap(),
        "staged\n"
    );
    assert_eq!(
        git(
            &f.worktree,
            &["diff", "--cached", "--name-only", &recovered]
        ),
        "staged.txt"
    );
}

#[tokio::test]
async fn an_interrupted_restore_without_this_recoverys_candidate_is_held() {
    let (f, recovered) = interrupted_between_ref_and_files().await;
    let rec = f.task().await.candidate_recovery.unwrap();
    git(
        &f.repo,
        &["update-ref", "-d", &rec.recovered_ref, &recovered],
    );
    let err = rollback(&f.state, f.task_id).await.unwrap_err();
    f.assert_held_unchanged(&err, "is missing", "main.txt", Some("main\n"))
        .await;
}

#[tokio::test]
async fn rollback_is_forward_only_after_approval_or_publication() {
    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();
    f.mutate(move |t| {
        t.human_review
            .approve(Some(recovered.clone()), chrono::Utc::now())
    })
    .await;
    let err = rollback(&f.state, f.task_id).await.unwrap_err();
    assert!(err.contains("forward-only"), "{err}");
    assert_eq!(
        f.tip(),
        git(
            &f.repo,
            &[
                "rev-parse",
                &f.task().await.candidate_recovery.unwrap().recovered_ref
            ]
        )
    );

    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    f.mutate(|t| t.pr_url = Some("https://github.com/o/r/pull/2".into()))
        .await;
    assert!(rollback(&f.state, f.task_id)
        .await
        .unwrap_err()
        .contains("forward-only"));
}

#[tokio::test]
async fn approval_of_a_task_with_an_unfinished_recovery_is_refused() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayRecorded)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    let before = f.task().await;
    let refusal = before
        .candidate_recovery_refusal()
        .expect("recovery is unfinished");
    let recovered = f.tip();
    let err = crate::commands::human_review::approve(&f.state, f.task_id, false, Some(&recovered))
        .await
        .expect_err("approval must be refused");
    assert_eq!(err, refusal);
    let t = f.task().await;
    assert_eq!(
        t.human_review.entries.len(),
        before.human_review.entries.len()
    );
    assert!(t
        .human_review
        .entries
        .iter()
        .all(|e| e.decision != HumanReviewDecision::Approved));
}

#[tokio::test]
async fn rollback_recovers_after_intent_before_original_ref_creation() {
    let f = fixture().await;
    let before = f.task().await;

    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("injected crash after durable intent");
    CRASH_AFTER.with(|c| c.set(None));
    assert!(err.contains("injected crash"), "{err}");

    let intent = f.task().await.candidate_recovery.expect("durable intent");
    assert_eq!(intent.phase, CandidateRecoveryPhase::Intent);
    assert_eq!(intent.original_tip, f.candidate);
    assert_eq!(
        restack::exact_ref(&f.repo, &intent.original_ref)
            .await
            .unwrap(),
        None
    );
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(f.task().await.base_commit, before.base_commit);
    assert_eq!(f.task().await.branch_origin, before.branch_origin);

    // Interrupt Rollback after it records its own intent but before it can
    // reconstruct the original-candidate ref.
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterRollbackIntent)));
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("injected rollback crash");
    CRASH_AFTER.with(|c| c.set(None));
    assert!(err.contains("injected crash"), "{err}");
    let rolling_back = f
        .task()
        .await
        .candidate_recovery
        .expect("durable rollback intent");
    assert_eq!(rolling_back.phase, CandidateRecoveryPhase::RollingBack);
    assert_eq!(
        restack::exact_ref(&f.repo, &rolling_back.original_ref)
            .await
            .unwrap(),
        None
    );

    let outcome = rollback(&f.state, f.task_id)
        .await
        .unwrap_or_else(|e| panic!("safe recovery should resume: {e}"));
    assert!(outcome.resumed);
    assert_eq!(outcome.recovery.phase, CandidateRecoveryPhase::RolledBack);
    let restored = f.task().await;
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(
        restack::exact_ref(&f.repo, &rolling_back.original_ref)
            .await
            .unwrap()
            .as_deref(),
        Some(f.candidate.as_str())
    );
    assert_eq!(restored.base_commit, before.base_commit);
    assert_eq!(restored.branch_origin, before.branch_origin);
    assert_eq!(restored.dependencies, before.dependencies);
    assert_eq!(restored.human_review, before.human_review);
    assert_eq!(restored.worktree_path, before.worktree_path);

    let repeated = rollback(&f.state, f.task_id).await.unwrap();
    assert!(repeated.already_done, "repeated rollback is idempotent");
}

#[tokio::test]
async fn rollback_refuses_to_recreate_missing_original_ref_when_checkout_is_ambiguous() {
    let f = fixture().await;
    let before = f.task().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("injected crash after intent");
    CRASH_AFTER.with(|c| c.set(None));

    let intent = f.task().await.candidate_recovery.expect("durable intent");
    assert_eq!(
        restack::exact_ref(&f.repo, &intent.original_ref)
            .await
            .unwrap(),
        None
    );
    let branch_ref = format!("refs/heads/{}", f.branch);
    git(&f.repo, &["update-ref", &branch_ref, &f.base, &f.candidate]);
    let checkout_head = git(&f.worktree, &["rev-parse", "HEAD"]);
    let checkout_status = git(
        &f.worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    );

    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("ambiguous Checkout must be held");
    assert!(
        err.contains("on hold") && err.contains("verify the refs and registered Checkout"),
        "{err}"
    );
    let held = f.task().await;
    let recovery = held.candidate_recovery.expect("explicit recovery hold");
    assert_eq!(recovery.phase, CandidateRecoveryPhase::RollingBack);
    assert!(recovery.hold.is_some());
    assert_eq!(
        restack::exact_ref(&f.repo, &recovery.original_ref)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        f.tip(),
        f.base,
        "rollback must not move an unexpected branch tip"
    );
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), checkout_head);
    assert_eq!(
        git(
            &f.worktree,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        checkout_status
    );
    assert_eq!(held.base_commit, before.base_commit);
    assert_eq!(held.branch_origin, before.branch_origin);
    assert_eq!(held.dependencies, before.dependencies);
    assert_eq!(held.human_review, before.human_review);

    let repeated = rollback(&f.state, f.task_id)
        .await
        .expect_err("repeated ambiguous rollback remains refused");
    assert!(repeated.contains("on hold"), "{repeated}");
    assert_eq!(
        restack::exact_ref(&f.repo, &recovery.original_ref)
            .await
            .unwrap(),
        None
    );
    assert_eq!(f.tip(), f.base);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), checkout_head);
    assert_eq!(
        git(
            &f.worktree,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        checkout_status
    );
}

#[tokio::test]
async fn an_unfinished_recovery_keeps_the_task_in_human_review() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayRecorded)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    let before = serde_json::to_value(f.task().await).unwrap();
    for target in [TaskStatus::Backlog, TaskStatus::InProgress] {
        let err = crate::commands::task::set_task_status(&f.state, f.task_id, target, None)
            .await
            .expect_err("a move out of Human Review must be refused");
        assert!(err.contains("recovery"), "{err}");
    }
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert_eq!(f.task().await.status, TaskStatus::HumanReview);
}

#[tokio::test]
async fn a_task_branch_already_on_the_push_remote_is_not_rewritten() {
    let f = fixture().await;
    // Pushed by hand, with no pull request or publication record.
    git(
        &f.repo,
        &[
            "push",
            "-q",
            "origin",
            &format!("refs/heads/{0}:refs/heads/{0}", f.branch),
        ],
    );
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("a pushed branch must be refused");
    assert!(err.contains("push remote"), "{err}");
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

/// A person pushed the Task branch from a terminal to a remote other than
/// `origin` (the application's own push names `origin`): recovery still sees it
/// as published and refuses with no Task or ref change, on every route that
/// names that destination. A second remote that lacks the branch is the
/// negative control: it does not block recovery.
#[tokio::test]
async fn a_task_branch_pushed_to_another_remote_is_not_rewritten() {
    let f = fixture().await;
    let tmp = f.repo.parent().unwrap().to_path_buf();
    let fork = tmp.join("fork.git");
    git(&tmp, &["init", "-q", "--bare", fork.to_str().unwrap()]);
    git(&f.repo, &["remote", "add", "fork", fork.to_str().unwrap()]);

    // Negative control: a configured remote without the branch is not publication.
    let p = preview(&f.state, f.task_id, Some("main")).await.unwrap();
    assert!(p.can_apply, "{:?}", p.refusals);

    let refspec = format!("refs/heads/{0}:refs/heads/{0}", f.branch);
    git(&f.repo, &["push", "-q", "fork", &refspec]);
    let before = serde_json::to_value(f.task().await).unwrap();
    let refs = f.refs();
    let p = preview(&f.state, f.task_id, Some("main")).await.unwrap();
    assert!(
        !p.can_apply,
        "preview must refuse a branch present on the secondary remote"
    );
    assert!(
        p.refusals.iter().any(|r| r.contains("push remote")),
        "{:?}",
        p.refusals
    );
    assert_eq!((f.refs(), f.tip()), (refs.clone(), f.candidate.clone()));
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("a branch on another remote must be refused");
    assert!(err.contains("push remote"), "{err}");
    assert_eq!((f.refs(), f.tip()), (refs, f.candidate.clone()));
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

/// `branch.<x>.pushRemote` naming a destination that cannot be read is not
/// evidence of absence: recovery refuses instead of assuming unpublished.
#[tokio::test]
async fn an_unreadable_configured_push_destination_is_not_read_as_unpublished() {
    let f = fixture().await;
    let missing = f.repo.parent().unwrap().join("missing.git");
    git(
        &f.repo,
        &[
            "config",
            &format!("branch.{}.pushRemote", f.branch),
            missing.to_str().unwrap(),
        ],
    );
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("unreadable destination must be refused");
    assert!(err.contains("could not be checked"), "{err}");
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

/// A `git` stand-in that runs the real Git, but answers the
/// `config --get branch.*.pushRemote` query with `status` (when given) after
/// logging every invocation. Only that one query is touched; remote
/// enumeration and everything else reach the real Git unchanged.
/// Unix-only: the stand-in is a `sh` script, so this test and its Windows
/// counterpart gap (no portable executable shim) are gated with `cfg(unix)`.
#[cfg(unix)]
fn git_shim(dir: &Path, status: Option<i32>) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("git-shim.log");
    let script = dir.join("git-shim.sh");
    let real = String::from_utf8(
        std::process::Command::new("which")
            .arg("git")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let intercept = match status {
        Some(code) => format!("echo 'injected config failure' >&2; exit {code}"),
        None => String::new(),
    };
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{log}'\n\
             case \" $* \" in\n *' config --get branch.'*'.pushRemote '*) {intercept} ;;\nesac\n\
             exec {real} \"$@\"\n",
            log = log.display(),
            real = real.trim(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

/// A configuration query that fails for a reason other than "key not set"
/// leaves the push destination unknown: Preview and Apply refuse for that
/// reason, and nothing changes. Only the `branch.<x>.pushRemote` query is made
/// to fail (status 128); remote enumeration succeeds and the query is reached.
/// The control run answers the same query as a genuinely unset key (real Git,
/// status 1) and recovery proceeds.
#[tokio::test]
#[cfg(unix)]
async fn a_failing_push_configuration_query_refuses_instead_of_reading_as_unset() {
    use crate::commands::pr::test_programs;
    let f = fixture().await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let refs = f.refs();
    let index = git(&f.worktree, &["ls-files", "-s"]);
    let status = git(&f.worktree, &["status", "--porcelain"]);
    let dir = f._tmp.path().join("shim");
    std::fs::create_dir_all(&dir).unwrap();
    let (script, log) = git_shim(&dir, Some(128));
    let (p, applied) = test_programs::scope([("git", script)], async {
        (
            preview(&f.state, f.task_id, None).await,
            apply(&f.state, f.task_id, &f.expected()).await,
        )
    })
    .await;
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.lines().any(|l| l.trim() == "remote"),
        "remotes must have been enumerated: {logged}"
    );
    assert!(
        logged.contains(&format!("config --get branch.{}.pushRemote", f.branch)),
        "the configuration query must have been reached: {logged}"
    );
    let reason = "could not read the git configuration";
    match p {
        Ok(p) => {
            assert!(!p.can_apply, "preview must not allow apply");
            assert!(
                p.refusals.iter().any(|r| r.contains(reason)),
                "{:?}",
                p.refusals
            );
        }
        Err(e) => assert!(e.contains(reason), "{e}"),
    }
    let err = applied.expect_err("an unreadable configuration must refuse");
    assert!(err.contains(reason), "{err}");
    assert_eq!((f.refs(), f.tip()), (refs, f.candidate.clone()));
    assert_eq!(git(&f.worktree, &["ls-files", "-s"]), index);
    assert_eq!(git(&f.worktree, &["status", "--porcelain"]), status);
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);

    // Positive control: the same query answered as "not set" does not refuse.
    let (script, log) = git_shim(&dir, None);
    let p = test_programs::scope([("git", script)], preview(&f.state, f.task_id, None))
        .await
        .expect("an unset key is not an error");
    assert!(p.can_apply, "{:?}", p.refusals);
    assert!(std::fs::read_to_string(&log)
        .unwrap()
        .contains(&format!("config --get branch.{}.pushRemote", f.branch)));
}

#[tokio::test]
async fn rollback_refuses_when_the_branch_was_pushed_after_recovery() {
    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();
    git(
        &f.repo,
        &[
            "push",
            "-q",
            "origin",
            &format!("refs/heads/{0}:refs/heads/{0}", f.branch),
        ],
    );
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("a pushed branch must be refused");
    assert!(err.contains("push remote"), "{err}");
    assert_eq!(f.tip(), recovered);
    assert!(f.task().await.candidate_recovery.unwrap().is_recovered());
}

#[tokio::test]
async fn a_branch_published_during_unfinished_recovery_is_held_for_forward_reconciliation() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplay)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("interruption after replay");
    CRASH_AFTER.with(|c| c.set(None));
    let candidate = f.tip();
    git(
        &f.repo,
        &[
            "push",
            "-q",
            "origin",
            &format!("refs/heads/{0}:refs/heads/{0}", f.branch),
        ],
    );
    let before_refs = f.refs();

    let apply_error = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("published branch must not be replayed again");
    assert!(
        apply_error.contains("push remote") && apply_error.contains("Do not delete or rewrite"),
        "{apply_error}"
    );
    let record = f.task().await.candidate_recovery.unwrap();
    assert_eq!(record.phase, CandidateRecoveryPhase::Intent);
    assert!(record.hold.is_some());
    assert_eq!(f.tip(), candidate);
    assert_eq!(
        git(
            &f.origin,
            &["rev-parse", &format!("refs/heads/{}", f.branch)]
        ),
        candidate
    );
    assert_eq!(f.refs(), before_refs);

    let rollback_error = rollback(&f.state, f.task_id)
        .await
        .expect_err("published branch cannot be rolled back");
    assert!(
        rollback_error.contains("push remote") && rollback_error.contains("reconcile forward"),
        "{rollback_error}"
    );
    assert_eq!(f.tip(), candidate);
    assert_eq!(
        git(
            &f.origin,
            &["rev-parse", &format!("refs/heads/{}", f.branch)]
        ),
        candidate
    );
    assert!(f.task().await.candidate_recovery.unwrap().hold.is_some());
}

#[tokio::test]
async fn an_unreachable_push_remote_is_a_refusal_not_an_absence() {
    let f = fixture().await;
    let missing = f._tmp.path().join("gone.git");
    git(
        &f.repo,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            missing.to_str().unwrap(),
        ],
    );
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("an unanswered query must be refused");
    assert!(err.contains("could not be checked"), "{err}");
    assert_eq!(f.tip(), f.candidate);
    assert!(f.task().await.candidate_recovery.is_none());
}

/// An independent clone with the Task's branch at the same commit is not the
/// Task Checkout: Preview, Apply and Rollback refuse it before any ref write.
#[tokio::test]
async fn a_checkout_outside_the_project_repository_is_refused() {
    let f = fixture().await;
    let clone = f._tmp.path().join("clone");
    git(
        f._tmp.path(),
        &[
            "clone",
            "-q",
            f.repo.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    git(&clone, &["checkout", "-q", "-b", &f.branch, &f.candidate]);
    let real = f.task().await.worktree_path;
    let elsewhere = clone.to_str().unwrap().to_string();
    f.mutate(move |t| t.worktree_path = Some(elsewhere.clone()))
        .await;

    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(!p.can_apply);
    assert!(
        p.refusals
            .iter()
            .any(|r| r.contains("not a registered worktree")),
        "{:?}",
        p.refusals
    );
    f.assert_refused_without_change(&f.expected(), "not a registered worktree")
        .await;

    // Rollback, after a real recovery, refuses the same substitution.
    f.mutate(move |t| t.worktree_path = real.clone()).await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let (refs, tip) = (f.refs(), f.tip());
    let elsewhere = clone.to_str().unwrap().to_string();
    f.mutate(move |t| t.worktree_path = Some(elsewhere.clone()))
        .await;
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("must refuse");
    assert!(err.contains("not a registered worktree"), "{err}");
    assert_eq!(f.refs(), refs);
    assert_eq!(f.tip(), tip);
}

/// Arm a board write that replaces the file but cannot confirm it durable,
/// after `skip` such writes have gone through.
fn unconfirmed_after(skip: u32) -> slashit_durable_fs::fault::FaultGuard {
    slashit_durable_fs::fault::fail_after(
        slashit_durable_fs::Stage::SyncDirectory,
        std::io::ErrorKind::Other,
        skip,
    )
}

#[tokio::test]
async fn an_unconfirmed_intent_moves_no_git_until_it_is_confirmed_durable() {
    let f = fixture().await;
    let (refs, arrivals) = (f.refs(), f.task().await.human_review.arrivals);

    let fault = unconfirmed_after(0);
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("unconfirmed intent");
    drop(fault);
    assert!(
        err.contains("durability is unconfirmed") && err.contains("No Git change"),
        "{err}"
    );
    assert_eq!(
        f.task().await.candidate_recovery.unwrap().phase,
        CandidateRecoveryPhase::Intent,
        "memory follows the file"
    );
    assert_eq!((f.refs(), f.tip()), (refs.clone(), f.candidate.clone()));

    // The resumed Apply cannot confirm the intent either: still no Git change.
    let fault = unconfirmed_after(0);
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("still unconfirmed");
    drop(fault);
    assert!(
        err.contains("could not be confirmed durable") && err.contains("no Git change"),
        "{err}"
    );
    assert_eq!((f.refs(), f.tip()), (refs, f.candidate.clone()));

    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(out.resumed && !out.already_done);
    let t = f.task().await;
    assert_eq!(
        t.candidate_recovery.unwrap().phase,
        CandidateRecoveryPhase::Recovered
    );
    assert_eq!(t.human_review.arrivals, arrivals + 1);
    assert_eq!(
        git(
            &f.repo,
            &["rev-list", "--count", &format!("{}..{}", f.target, f.tip())]
        ),
        "2"
    );
}

#[tokio::test]
async fn an_unconfirmed_recovery_is_not_reported_done_until_confirmed_durable() {
    let f = fixture().await;
    let arrivals = f.task().await.human_review.arrivals;

    // Intent, the replay's marker and Replayed are confirmed; the Recovered
    // write is not.
    let fault = unconfirmed_after(3);
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("unconfirmed recovery");
    drop(fault);
    assert!(
        err.contains("durability is unconfirmed") && err.contains("apply again to confirm"),
        "{err}"
    );
    assert_eq!(
        f.task().await.candidate_recovery.unwrap().phase,
        CandidateRecoveryPhase::Recovered
    );
    let recovered = f.tip();

    let fault = unconfirmed_after(0);
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("an idempotent retry must confirm");
    drop(fault);
    assert!(err.contains("could not be confirmed durable"), "{err}");

    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(out.already_done);
    assert_eq!(
        f.task().await.human_review.arrivals,
        arrivals + 1,
        "no duplicate arrival"
    );
    assert_eq!(f.tip(), recovered, "no second replay");
}

#[tokio::test]
async fn an_unconfirmed_rollback_is_confirmed_before_git_moves_or_it_reports_done() {
    let f = fixture().await;
    let before = f.task().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();

    // The RollingBack write is unconfirmed: the branch stays where it is,
    // and the resumed rollback moves nothing until it is confirmed.
    let fault = unconfirmed_after(0);
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("unconfirmed rollback intent");
    drop(fault);
    assert!(
        err.contains("durability is unconfirmed") && err.contains("No Git change"),
        "{err}"
    );
    assert_eq!(f.tip(), recovered);
    let fault = unconfirmed_after(0);
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("still unconfirmed");
    drop(fault);
    assert!(err.contains("could not be confirmed durable"), "{err}");
    assert_eq!(f.tip(), recovered);

    // The confirmation succeeds, the RolledBack write is unconfirmed.
    let fault = unconfirmed_after(1);
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("unconfirmed rolled back");
    drop(fault);
    assert!(
        err.contains("durability is unconfirmed") && err.contains("roll back again to confirm"),
        "{err}"
    );
    assert_eq!(
        f.task().await.candidate_recovery.unwrap().phase,
        CandidateRecoveryPhase::RolledBack
    );
    assert_eq!(f.tip(), f.candidate);

    let fault = unconfirmed_after(0);
    let err = rollback(&f.state, f.task_id)
        .await
        .expect_err("an idempotent retry must confirm");
    drop(fault);
    assert!(err.contains("could not be confirmed durable"), "{err}");

    assert!(rollback(&f.state, f.task_id).await.unwrap().already_done);
    let t = f.task().await;
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(t.base_commit, before.base_commit);
    assert_eq!(t.human_review.arrivals, before.human_review.arrivals);
}

/// Interrupt Apply after it recorded its replay's marker and kept the backup,
/// then leave that replay's rebase stopped on a conflict in the Checkout,
/// under the recorded marker, as a process that died before undoing the stop
/// would. The fixture's replay is clean, so the stop comes from a commit put
/// first in the todo list that conflicts with the target on `dep.txt`.
async fn interrupted_inside_the_rebase() -> Fixture {
    let f = fixture().await;
    let m0 = git(&f.repo, &["rev-parse", "main~1"]);
    git(&f.repo, &["checkout", "-q", "-b", "side", &m0]);
    commit(&f.repo, "dep.txt", "other\n", "side dep");
    let conflicting = commit(&f.repo, "dep.txt", "other 2\n", "side dep edit");
    git(&f.repo, &["checkout", "-q", "main"]);
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayMarked)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    let marker = f
        .task()
        .await
        .candidate_recovery
        .unwrap()
        .replay_marker
        .expect("the marker is recorded first");
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "core.logAllRefUpdates=always",
            "-c",
            "rerere.enabled=false",
            "rebase",
            "-i",
            "--merge",
        ])
        .args([
            "--no-autostash",
            "--no-fork-point",
            "--onto",
            &f.target,
            &f.base,
            &f.branch,
        ])
        .current_dir(&f.worktree)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_REFLOG_ACTION", &marker)
        .env(
            "GIT_SEQUENCE_EDITOR",
            format!("sed -i -e '1i pick {conflicting}'"),
        )
        .output()
        .expect("run git rebase");
    assert!(
        !out.status.success(),
        "the rebase must stop on the conflict"
    );
    assert_eq!(
        git(&f.worktree, &["diff", "--name-only", "--diff-filter=U"]),
        "dep.txt"
    );
    assert!(
        restack::interrupted_rebase_of(&f.worktree, &f.branch)
            .await
            .unwrap()
            .is_some(),
        "the rebase is stopped"
    );
    assert_eq!(
        f.tip(),
        f.candidate,
        "a stopped rebase never moves the branch"
    );
    f
}

#[tokio::test]
async fn an_interruption_inside_the_recorded_rebase_is_preserved_for_explicit_recovery() {
    let f = interrupted_inside_the_rebase().await;
    let original_refs = f.refs();
    let original_tip = f.tip();
    let original_head = git(&f.worktree, &["rev-parse", "HEAD"]);
    let original_status = git(
        &f.worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("unsafe automatic abort must be refused");
    assert!(
        err.contains("on hold")
            && err.contains("matches the recorded replay's original candidate and target")
            && err.contains("ownership cannot be confirmed")
            && err.contains("Automatic abort is unavailable"),
        "{err}"
    );
    let t = f.task().await;
    let rec = t.candidate_recovery.unwrap();
    assert_eq!(rec.phase, CandidateRecoveryPhase::Intent);
    assert!(rec.hold.is_some());
    assert_eq!(t.human_review.arrivals, 1, "no review arrival while held");
    assert_eq!(f.tip(), original_tip);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), original_head);
    assert_eq!(
        git(
            &f.worktree,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        original_status
    );
    assert!(restack::interrupted_rebase_of(&f.worktree, &f.branch)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        f.refs(),
        original_refs,
        "both candidates and backup remain reachable"
    );

    // A new external edit while the rebase is stopped is never overwritten by
    // a repeated Apply attempt.
    std::fs::write(f.worktree.join("notes.txt"), "external recovery note\n").unwrap();
    let err = apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("repeated interrupted recovery remains held");
    assert!(err.contains("on hold"), "{err}");
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("notes.txt")).unwrap(),
        "external recovery note\n"
    );
    assert!(restack::interrupted_rebase_of(&f.worktree, &f.branch)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn an_interrupted_rebase_resolved_by_hand_is_held_and_left_alone() {
    let f = interrupted_inside_the_rebase().await;
    // The conflict resolved by hand while the rebase was stopped.
    std::fs::write(f.worktree.join("dep.txt"), "resolved\n").unwrap();
    git(&f.worktree, &["add", "dep.txt"]);
    let head = git(&f.worktree, &["rev-parse", "HEAD"]);
    let err = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(err.contains("on hold"), "{err}");
    let t = f.task().await;
    let rec = t.candidate_recovery.unwrap();
    assert!(rec.hold.is_some());
    assert_eq!(rec.phase, CandidateRecoveryPhase::Intent);
    assert_eq!(t.human_review.arrivals, 1, "no arrival while held");
    assert!(
        restack::interrupted_rebase_of(&f.worktree, &f.branch)
            .await
            .unwrap()
            .is_some(),
        "the rebase is kept"
    );
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(f.worktree.join("dep.txt")).unwrap(),
        "resolved\n",
        "the resolution is kept"
    );
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(
        git(&f.repo, &["rev-parse", &restack::backup_ref(f.task_id)]),
        f.candidate
    );
}

#[tokio::test]
async fn a_rebase_in_progress_without_a_recorded_replay_is_held() {
    let f = interrupted_inside_the_rebase().await;
    f.mutate(|t| t.candidate_recovery.as_mut().unwrap().replay_marker = None)
        .await;
    let err = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(err.contains("recorded no replay of its own"), "{err}");
    assert!(
        restack::interrupted_rebase_of(&f.worktree, &f.branch)
            .await
            .unwrap()
            .is_some(),
        "the rebase is kept"
    );
    assert_eq!(f.tip(), f.candidate);
}

/// Recover the fixture's candidate, returning the recovered commit.
async fn recovered_fixture() -> (Fixture, String) {
    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();
    (f, recovered)
}

impl Fixture {
    async fn approve_tip(&self, tip: &str) {
        let tip = tip.to_string();
        self.mutate(move |t| {
            t.human_review
                .approve(Some(tip.clone()), chrono::Utc::now())
        })
        .await;
    }
    async fn outgoing(&self, tip: &str) -> Result<(), String> {
        verify_outgoing_ancestry(&self.state, self.task_id, self.repo.to_str().unwrap(), tip).await
    }
}

/// Delivery of a recovered Task needs a pinned approval in every column, so
/// moving it out of Human Review cannot skip the ancestry check.
#[tokio::test]
async fn a_recovered_task_without_an_approval_is_refused_delivery_in_any_column() {
    let (f, recovered) = recovered_fixture().await;
    for status in [
        TaskStatus::HumanReview,
        TaskStatus::InProgress,
        TaskStatus::Backlog,
        TaskStatus::Done,
    ] {
        let target = status.clone();
        f.mutate(move |t| t.status = target.clone()).await;
        let refusal = f.task().await.unapproved_recovered_delivery_refusal();
        assert!(
            refusal.is_some_and(|r| r.contains("recovered")),
            "{status:?}"
        );
    }
    f.approve_tip(&recovered).await;
    assert!(f
        .task()
        .await
        .unapproved_recovered_delivery_refusal()
        .is_none());
    // A Task never recovered keeps the delivery it had.
    f.mutate(|t| t.candidate_recovery = None).await;
    f.mutate(|t| t.human_review = Default::default()).await;
    assert!(f
        .task()
        .await
        .unapproved_recovered_delivery_refusal()
        .is_none());
}

#[tokio::test]
async fn terminalization_cannot_finish_a_recovered_candidate_without_exact_approval() {
    let (f, _recovered) = recovered_fixture().await;
    let before = f.task().await;
    let checkout = before.worktree_path.clone().unwrap();
    let refusal =
        crate::commands::task::set_task_status(&f.state, f.task_id, TaskStatus::Done, Some(true))
            .await
            .expect_err("direct terminalization must not bypass recovered-candidate approval");
    assert!(
        refusal.contains("recovered candidate has not been approved"),
        "{refusal}"
    );
    let after = f.task().await;
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "refusal leaves Task and approval history unchanged"
    );
    assert!(
        Path::new(&checkout).exists(),
        "refusal preserves the Task Checkout"
    );
}

#[tokio::test]
async fn outgoing_ancestry_accepts_the_exact_recovered_tip() {
    let (f, recovered) = recovered_fixture().await;
    f.outgoing(&recovered).await.unwrap();
    f.approve_tip(&recovered).await;
    f.outgoing(&recovered).await.unwrap();
}

#[tokio::test]
async fn outgoing_ancestry_refuses_follow_ups_even_with_fresh_approval() {
    let (f, _recovered) = recovered_fixture().await;
    commit(&f.worktree, "a.txt", "a\nfixed\n", "review fix");
    let tip = commit(&f.worktree, "c.txt", "c\n", "follow-up");

    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");
    f.approve_tip(&tip).await;
    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");
}

#[tokio::test]
async fn outgoing_ancestry_refuses_follow_ups_that_merge_back_inherited_history() {
    let (f, _) = recovered_fixture().await;
    // The squashed dependency's own commit, merged back above the recovered candidate.
    git(
        &f.worktree,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "bring back the dependency",
            &f.base,
        ],
    );
    let tip = git(&f.worktree, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(&f.repo, &["diff", "--name-only", &f.target, &tip]),
        "a.txt\nb.txt",
        "the final tree looks clean"
    );
    f.approve_tip(&tip).await;
    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");

    // The original candidate merged back is refused the same way.
    let (f, _) = recovered_fixture().await;
    git(
        &f.worktree,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-s",
            "ours",
            "-m",
            "bring back the original",
            &f.candidate,
        ],
    );
    let tip = git(&f.worktree, &["rev-parse", "HEAD"]);
    f.approve_tip(&tip).await;
    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");
}

#[tokio::test]
async fn outgoing_ancestry_refuses_a_follow_up_that_repeats_a_dependency_commit() {
    let (f, _) = recovered_fixture().await;
    git(&f.worktree, &["rm", "-q", "dep.txt"]);
    git(&f.worktree, &["commit", "-q", "-m", "drop the dependency"]);
    // The same patch as the squashed dependency's original commit.
    let tip = commit(&f.worktree, "dep.txt", "dependency\n", "dependency work");
    assert_eq!(
        git(&f.repo, &["diff", "--name-only", &f.target, &tip]),
        "a.txt\nb.txt",
        "the final tree looks clean"
    );
    f.approve_tip(&tip).await;
    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");
}

#[tokio::test]
async fn outgoing_ancestry_refuses_intermediate_commits_with_changes_the_diff_hides() {
    let (f, _) = recovered_fixture().await;
    commit(
        &f.worktree,
        "unrelated.txt",
        "unrelated\n",
        "unrelated change",
    );
    git(&f.worktree, &["rm", "-q", "unrelated.txt"]);
    git(&f.worktree, &["commit", "-q", "-m", "hide it again"]);
    let tip = commit(&f.worktree, "c.txt", "c\n", "follow-up");
    assert_eq!(
        git(&f.repo, &["diff", "--name-only", &f.target, &tip]),
        "a.txt\nb.txt\nc.txt"
    );
    f.approve_tip(&tip).await;
    let err = f.outgoing(&tip).await.unwrap_err();
    assert!(err.contains("not the exact recovered candidate"), "{err}");
}

// --- Ownership diagnostic regression tests ---
//
// Each of the four ownership sources (Worker, reviewer, PR helper, retained
// unconfirmed tree) must block Apply with a category-specific error and leave
// every piece of Task, Checkout, and Git state exactly as it was.  A confirmed
// retained tree must be settled on the first Apply attempt so the second
// attempt succeeds.  Preview must report live owners as refusals but must
// never settle or mutate ownership state.

#[tokio::test]
async fn preview_refuses_while_a_stop_is_pending_without_mutation() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    executor.mark_stop_pending_for_test(f.task_id);
    let (task_before, refs_before) = (f.task().await, f.refs());

    let p = preview(&f.state, f.task_id, None).await.unwrap();

    assert!(
        p.refusals.iter().any(|r| r.contains("Stop")),
        "{:?}",
        p.refusals
    );
    assert!(!p.can_apply);
    assert_eq!(p.state, PreviewState::Refused);
    assert!(executor.stop_pending_for_test(f.task_id), "preview settles nothing");
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        serde_json::to_value(task_before).unwrap()
    );
    assert_eq!(f.refs(), refs_before);
}

#[tokio::test]
async fn preview_reports_live_owner_as_refusal_without_mutation() {
    // Preview with an active Worker: the refusal names the category and
    // leaves every piece of Task and Git state exactly as it was.
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let (task_before, refs_before) = (f.task().await, f.refs());

    let _owner = executor
        .register_fake_running_execution_for_test(f.task_id)
        .await;
    let p = preview(&f.state, f.task_id, None).await.unwrap();

    assert!(
        p.refusals.iter().any(|r| r.contains("a Worker")),
        "preview must name the Worker category: {:?}",
        p.refusals
    );
    assert!(!p.can_apply, "preview must not offer apply while owned");
    assert_eq!(
        p.state,
        PreviewState::Refused,
        "a candidate that ownership blocks must not preview as Ready"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        serde_json::to_value(task_before).unwrap(),
        "preview must not mutate Task state"
    );
    assert_eq!(f.refs(), refs_before, "preview must not move any ref");
}

#[tokio::test]
async fn preview_does_not_settle_confirmed_retained_tree() {
    // Preview reads a confirmed retained tree via the read-only snapshot,
    // reports it as a potential owner, and leaves it in the registry.
    // Apply reads ownership the same way, so it refuses until the poll pass
    // releases the confirmed tree; then the recovery succeeds.
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);

    // Preview sees the retained tree and reports it as blocking.
    let p = preview(&f.state, f.task_id, None).await.unwrap();
    assert!(
        p.refusals.iter().any(|r| r.contains("retained")),
        "preview must report the confirmed retained tree: {:?}",
        p.refusals
    );

    let refused = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(refused.contains("retained"), "{refused}");
    executor.release_confirmed_retained_for_test(f.task_id).await;
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(
        !out.already_done && !out.resumed,
        "first apply after preview must succeed fresh"
    );
    assert!(
        f.task().await.candidate_recovery.unwrap().is_recovered(),
        "recovery must be complete"
    );
}

#[tokio::test]
async fn apply_refused_while_a_worker_owns_the_task() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _owner = executor
        .register_fake_running_execution_for_test(f.task_id)
        .await;
    // Task, refs, and checkout tip are preserved; error names the category.
    f.assert_refused_without_change(&f.expected(), "a Worker")
        .await;
}

#[tokio::test]
async fn apply_refuses_a_reconstructed_live_reviewer_on_a_fresh_executor() {
    let f = fixture().await;
    // The state has no executor until this point. Attach a fresh executor,
    // then reconstruct a live owner in its process-local map as startup and
    // recovery code may do after restoring the Task record.
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _owner = executor
        .register_fake_reviewing_owner_for_test(f.task_id)
        .await;
    let task_before = f.task().await;
    let checkout_before = git(&f.worktree, &["status", "--porcelain=v1"]);
    let snapshot = executor.ownership_read_only_snapshot(f.task_id).await;
    assert!(snapshot.owners.iter().any(|owner| {
        owner.category == crate::lifecycle::OwnerCategory::Reviewer && !owner.identity.is_empty()
    }));
    f.assert_refused_without_change(&f.expected(), "an AI reviewer")
        .await;
    assert_eq!(
        git(&f.worktree, &["status", "--porcelain=v1"]),
        checkout_before
    );
    let task_after = f.task().await;
    assert_eq!(task_after.human_review, task_before.human_review);
    assert_eq!(task_after.pr_publication, task_before.pr_publication);
    assert_eq!(
        task_after.candidate_recovery,
        task_before.candidate_recovery
    );
}

#[tokio::test]
async fn ownership_identities_survive_snapshots_and_unrelated_tree_settlement() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _reviewer = executor
        .register_fake_reviewing_owner_for_test(f.task_id)
        .await;
    let _helper = executor.register_fake_pr_helper_for_test(f.task_id);
    let settle = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);
    let settle_identity = settle.identity().to_string();
    let retained = executor.register_fake_retained_unconfirmed_tree_for_test(f.task_id);
    let retained_identity = retained.identity().to_string();

    let first = executor.ownership_read_only_snapshot(f.task_id).await;
    let second = executor.ownership_read_only_snapshot(f.task_id).await;
    let identity = |snapshot: &crate::lifecycle::OwnerSnapshot, category| {
        snapshot
            .owners
            .iter()
            .find(|owner| {
                owner.category == category
                    && category != crate::lifecycle::OwnerCategory::RetainedUnconfirmedTree
            })
            .map(|owner| owner.identity.clone())
    };
    let reviewer_id = identity(&first, crate::lifecycle::OwnerCategory::Reviewer)
        .expect("reviewer identity is present");
    let helper_id = identity(&first, crate::lifecycle::OwnerCategory::PrHelper)
        .expect("helper identity is present");
    assert_eq!(
        identity(&second, crate::lifecycle::OwnerCategory::Reviewer),
        Some(reviewer_id.clone())
    );
    assert_eq!(
        identity(&second, crate::lifecycle::OwnerCategory::PrHelper),
        Some(helper_id.clone())
    );
    assert!(first.owners.iter().any(|owner| {
        owner.category == crate::lifecycle::OwnerCategory::RetainedUnconfirmedTree
            && owner.identity == retained_identity
    }));

    // The poll pass releases the confirmed tree on its own; the unconfirmed one stays.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while retained_identities(&executor, f.task_id)
            .await
            .contains(&settle_identity)
        {
            executor.spawn_retained_rechecks_for_test();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the unrelated confirmed tree was released");
    let after = executor.ownership_read_only_snapshot(f.task_id).await;
    assert_eq!(
        identity(&after, crate::lifecycle::OwnerCategory::Reviewer),
        Some(reviewer_id)
    );
    assert_eq!(
        identity(&after, crate::lifecycle::OwnerCategory::PrHelper),
        Some(helper_id)
    );
    assert!(after.owners.iter().any(|owner| {
        owner.category == crate::lifecycle::OwnerCategory::RetainedUnconfirmedTree
            && owner.identity == retained_identity
    }));
}

#[tokio::test]
async fn apply_refused_while_a_pr_helper_owns_the_task() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _lease = executor.register_fake_pr_helper_for_test(f.task_id);
    f.assert_refused_without_change(&f.expected(), "a PR helper or side-effect reservation")
        .await;
}

#[tokio::test]
async fn apply_refused_while_a_retained_unconfirmed_tree_owns_the_task() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _attempt = executor.register_fake_retained_unconfirmed_tree_for_test(f.task_id);
    f.assert_refused_without_change(&f.expected(), "retained process tree")
        .await;
}

#[tokio::test]
async fn apply_succeeds_after_a_confirmed_retained_tree_is_settled() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    // A confirmed tree is released by the poll pass, not by Apply's read-only
    // eligibility check; after that the snapshot is clear.
    let _attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);
    executor.release_confirmed_retained_for_test(f.task_id).await;
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(
        !out.already_done && !out.resumed,
        "first apply after settlement must succeed fresh"
    );

    // A second apply with an already-settled (and gone) confirmed tree is
    // idempotent: no owner remains and Apply is already done.
    let again = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(
        again.already_done,
        "repeated apply after settlement must be already-done"
    );
}

#[tokio::test]
async fn fresh_apply_with_a_stale_candidate_keeps_a_retained_owner_until_the_identity_matches() {
    // A fresh Apply whose expected candidate is stale is refused, and the
    // retained owner stays registered. The matching candidate is the positive
    // control: it is still refused while the tree is retained, and recovers once
    // the poll pass has released the confirmed tree.
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);
    let mut stale = f.expected();
    stale.candidate = "1".repeat(40);

    f.assert_refused_without_change(&stale, "no longer matches")
        .await;
    let snapshot = executor.ownership_read_only_snapshot(f.task_id).await;
    assert!(
        snapshot
            .describe()
            .iter()
            .any(|line| line.contains("retained")),
        "the refused Apply must not settle the retained owner: {:?}",
        snapshot.describe()
    );

    let owned = apply(&f.state, f.task_id, &f.expected()).await.unwrap_err();
    assert!(owned.contains("retained"), "{owned}");
    assert!(
        !retained_identities(&executor, f.task_id).await.is_empty(),
        "a refused Apply must not settle the retained owner"
    );
    executor.release_confirmed_retained_for_test(f.task_id).await;
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(
        !out.already_done && !out.resumed,
        "the matching candidate recovers fresh"
    );
    assert!(f.task().await.candidate_recovery.unwrap().is_recovered());
    assert!(
        executor
            .ownership_read_only_snapshot(f.task_id)
            .await
            .owners
            .is_empty(),
        "the released tree leaves nothing owning the Task"
    );
}

#[tokio::test]
async fn apply_and_rollback_refuse_while_a_stop_is_pending() {
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    executor.mark_stop_pending_for_test(f.task_id);
    f.assert_refused_without_change(&f.expected(), "Stop")
        .await;
    assert!(executor.stop_pending_for_test(f.task_id));

    let (g, _recovered) = recovered_fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&g.state);
    executor.mark_stop_pending_for_test(g.task_id);
    let err = rollback(&g.state, g.task_id).await.unwrap_err();
    assert!(err.contains("Stop"), "{err}");
    assert!(executor.stop_pending_for_test(g.task_id));
    assert!(g.task().await.candidate_recovery.unwrap().is_recovered());
}

#[tokio::test]
async fn apply_does_not_block_when_no_executor_is_attached() {
    // After an application restart the process-local retained-tree registry is
    // empty: state.executor is None and the ownership check is skipped. This
    // is a regression guard: a post-restart refusal must never be attributed
    // to old retained entries that do not exist in the new process.
    let f = fixture().await;
    // No attach_test_executor call: state.executor.get() returns None.
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(
        !out.already_done && !out.resumed,
        "apply must succeed with no executor attached"
    );
}

#[tokio::test]
async fn ownership_snapshot_settled_count_is_accurate() {
    // The settled_count in OwnerSnapshot must equal the number of retained
    // trees actually released in this call. With exactly one confirmed tree
    // and no other owners, settled_count must be 1 and the snapshot must be
    // clear after settlement.
    let f = fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let _attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);

    let snapshot = executor.ownership_snapshot(f.task_id).await;
    assert_eq!(
        snapshot.settled_count, 1,
        "exactly one retained tree should be settled"
    );
    assert!(
        snapshot.is_clear(),
        "snapshot must be clear after the confirmed tree is settled: {:?}",
        snapshot.owners
    );
}

/// Retained-tree identities the read-only snapshot reports for `task_id`.
async fn retained_identities(executor: &crate::queue::TaskExecutor, task_id: Uuid) -> Vec<String> {
    executor
        .ownership_read_only_snapshot(task_id)
        .await
        .owners
        .into_iter()
        .filter(|owner| owner.category == crate::lifecycle::OwnerCategory::RetainedUnconfirmedTree)
        .map(|owner| owner.identity)
        .collect()
}

#[tokio::test]
async fn refused_apply_does_not_settle_a_confirmed_retained_tree() {
    // Settling a retained tree can end its processes. An Apply that is refused
    // on the record alone must refuse before that settlement.
    let (f, _recovered) = recovered_fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);
    let mut expected = f.expected();
    expected.candidate = "0".repeat(40);

    let err = apply(&f.state, f.task_id, &expected).await.unwrap_err();
    assert!(err.contains("different identities"), "{err}");
    assert!(
        retained_identities(&executor, f.task_id)
            .await
            .contains(&attempt.identity().to_string()),
        "a refused Apply must leave the retained tree registered and unsettled"
    );
}

#[tokio::test]
async fn refused_rollback_does_not_settle_a_confirmed_retained_tree() {
    let (f, _recovered) = recovered_fixture().await;
    let executor = crate::test_helpers::attach_test_executor(&f.state);
    let attempt = executor.register_fake_retained_confirmed_tree_for_test(f.task_id);

    // Move the Task out of Human Review, so Rollback refuses on the record alone.
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .status = TaskStatus::AiReview;
    let err = rollback(&f.state, f.task_id).await.unwrap_err();
    assert!(err.contains("Human Review"), "{err}");
    assert!(
        retained_identities(&executor, f.task_id)
            .await
            .contains(&attempt.identity().to_string()),
        "a refused Rollback must leave the retained tree registered and unsettled"
    );
}

// Preview and Apply share one ownership and pending-Stop rule. For every
// Recovery state Apply could act on, Preview advertises Apply only when the
// rule is clear, and never writes or settles anything while reporting it.
#[tokio::test]
async fn preview_eligibility_matches_apply_admission_in_every_recovery_state() {
    #[derive(Clone, Copy, Debug)]
    enum Blocker {
        None,
        PendingStop,
        Worker,
    }
    #[derive(Clone, Copy, Debug)]
    enum Case {
        Fresh,
        InProgress,
        HeldResolved,
        HeldUnresolved,
        RollingBack,
    }

    for case in [
        Case::Fresh,
        Case::InProgress,
        Case::HeldResolved,
        Case::HeldUnresolved,
        Case::RollingBack,
    ] {
        for blocker in [Blocker::None, Blocker::PendingStop, Blocker::Worker] {
            let label = format!("{case:?}/{blocker:?}");
            let f = match case {
                Case::Fresh => fixture().await,
                Case::InProgress => {
                    let f = fixture().await;
                    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
                    apply(&f.state, f.task_id, &f.expected())
                        .await
                        .expect_err("crash");
                    CRASH_AFTER.with(|c| c.set(None));
                    f
                }
                Case::HeldResolved => {
                    let f = held_fixture().await;
                    git(&f.worktree, &["reset", "-q", "--hard", &f.candidate]);
                    f
                }
                Case::HeldUnresolved => held_fixture().await,
                Case::RollingBack => {
                    let (f, _) = recovered_fixture().await;
                    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterRollbackIntent)));
                    rollback(&f.state, f.task_id).await.expect_err("crash");
                    CRASH_AFTER.with(|c| c.set(None));
                    f
                }
            };
            let executor = crate::test_helpers::attach_test_executor(&f.state);
            let _owner = match blocker {
                Blocker::None => None,
                Blocker::PendingStop => {
                    executor.mark_stop_pending_for_test(f.task_id);
                    None
                }
                Blocker::Worker => Some(
                    executor
                        .register_fake_running_execution_for_test(f.task_id)
                        .await,
                ),
            };
            let (task_before, refs_before) = (f.task().await, f.refs());

            let p = preview(&f.state, f.task_id, None).await.unwrap();

            let positive = matches!(blocker, Blocker::None)
                && matches!(case, Case::Fresh | Case::InProgress | Case::HeldResolved);
            assert_eq!(p.can_apply, positive, "{label}: {p:?}");
            if !matches!(blocker, Blocker::None) {
                let needle = if matches!(blocker, Blocker::Worker) {
                    "a Worker"
                } else {
                    "Stop"
                };
                assert!(
                    p.refusals.iter().any(|r| r.contains(needle)),
                    "{label}: {:?}",
                    p.refusals
                );
            }
            if !positive {
                assert!(!p.refusals.is_empty(), "{label}: refusals explain it");
            }
            // Preview is read-only: no termination, no Stop settlement, no write.
            assert_eq!(
                executor.stop_pending_for_test(f.task_id),
                matches!(blocker, Blocker::PendingStop),
                "{label}"
            );
            assert_eq!(
                serde_json::to_value(f.task().await).unwrap(),
                serde_json::to_value(&task_before).unwrap(),
                "{label}"
            );
            assert_eq!(f.refs(), refs_before, "{label}");

            // Apply revalidates under the lease and agrees with what was offered.
            if !matches!(case, Case::RollingBack) {
                let applied = apply(&f.state, f.task_id, &f.expected()).await;
                if !matches!(blocker, Blocker::None) {
                    assert!(applied.is_err(), "{label}: apply must refuse");
                    assert_eq!(f.refs(), refs_before, "{label}");
                } else if positive {
                    assert!(applied.is_ok(), "{label}: {applied:?}");
                }
            }
        }
    }
}

/// Replay done and recorded, bookkeeping unfinished.
async fn replayed_unfinished() -> Fixture {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayRecorded)));
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    f
}

#[tokio::test]
async fn finish_keeps_an_approval_of_the_recovered_tip_and_adds_no_arrival() {
    let f = replayed_unfinished().await;
    let recovered = f.tip();
    let tip = recovered.clone();
    f.mutate(move |t| {
        t.human_review
            .approve(Some(tip.clone()), chrono::Utc::now())
    })
    .await;
    let before = f.task().await;
    let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(!out.already_done);
    let t = f.task().await;
    let rec = t.candidate_recovery.as_ref().unwrap();
    assert_eq!(rec.phase, CandidateRecoveryPhase::Recovered);
    assert!(rec.hold.is_none() && rec.finished_at.is_some());
    assert_eq!(t.base_commit.as_deref(), Some(f.target.as_str()));
    assert_eq!(t.human_review.arrivals, before.human_review.arrivals);
    assert_eq!(
        serde_json::to_value(&t.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap()
    );
    assert!(t.human_review.is_approved());
    assert_eq!(t.human_review.approved_tip(), Some(recovered.as_str()));
    assert!(arrival_milestones(&t, before.human_review.arrivals + 1).is_empty());
    // Applying again is a no-op success; rollback stays forward-only.
    assert!(
        apply(&f.state, f.task_id, &f.expected())
            .await
            .unwrap()
            .already_done
    );
    assert!(rollback(&f.state, f.task_id)
        .await
        .unwrap_err()
        .contains("forward-only"));
}

/// Apply refuses and records nothing: the Task (bar its save stamp), the refs
/// and the checkout are as they were, and the recovery stays unfinished.
async fn refused_unchanged(f: &Fixture) {
    let strip = |t: Task| {
        let mut v = serde_json::to_value(t).unwrap();
        v.as_object_mut().unwrap().remove("updated_at");
        v
    };
    let (task, refs, tip) = (strip(f.task().await), f.refs(), f.tip());
    apply(&f.state, f.task_id, &f.expected())
        .await
        .expect_err("must refuse");
    assert_eq!(strip(f.task().await), task);
    assert_eq!(f.refs(), refs);
    assert_eq!(f.tip(), tip);
    assert!(f.task().await.candidate_recovery.unwrap().is_unfinished());
}

#[tokio::test]
async fn finish_refuses_an_approval_of_another_tip_or_drifted_state() {
    let f = replayed_unfinished().await;
    let other = f.candidate.clone();
    f.mutate(move |t| {
        t.human_review
            .approve(Some(other.clone()), chrono::Utc::now())
    })
    .await;
    refused_unchanged(&f).await;
    assert!(f.task().await.candidate_recovery.unwrap().is_unfinished());

    let f = replayed_unfinished().await;
    let tip = f.tip();
    f.mutate(move |t| {
        t.human_review
            .approve(Some(tip.clone()), chrono::Utc::now());
        t.branch_name = Some("elsewhere".into());
    })
    .await;
    refused_unchanged(&f).await;

    let f = replayed_unfinished().await;
    let tip = f.tip();
    f.mutate(move |t| {
        t.human_review
            .approve(Some(tip.clone()), chrono::Utc::now());
        t.candidate_recovery.as_mut().unwrap().arrival_before += 1;
    })
    .await;
    refused_unchanged(&f).await;
}

#[tokio::test]
async fn approving_again_while_a_recovery_is_unfinished_is_refused() {
    let f = replayed_unfinished().await;
    let tip = f.tip();
    let t2 = tip.clone();
    f.mutate(move |t| t.human_review.approve(Some(t2.clone()), chrono::Utc::now()))
        .await;
    let refusal = f.task().await.candidate_recovery_refusal().unwrap();
    let err = crate::commands::human_review::approve_again(&f.state, f.task_id, &tip)
        .await
        .unwrap_err();
    assert_eq!(err, refusal);
}
