// SPDX-License-Identifier: MPL-2.0
//! Candidate recovery against real repositories: the squash-integrated
//! dependency case, refusals that change nothing, interruption at every step,
//! rollback, and the outgoing-ancestry guard.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::domain::task::HumanReviewDecision;
use crate::test_helpers::create_test_task_full;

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
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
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
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("runtime"),
    ));
    let (state, _) = crate::app_core::build_state_with_paths(paths).await.expect("state");

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let m0 = commit(&repo, "README.md", "base\n", "init");
    git(&repo, &["checkout", "-q", "-b", "dependency-work"]);
    let d1 = commit(&repo, "dep.txt", "dependency\n", "dependency work");
    git(&repo, &["checkout", "-q", "main"]);

    let task_id = Uuid::new_v4();
    let branch = crate::worktree::WorktreeManager::branch_for_task(task_id);
    let worktree = tmp.path().join("checkout");
    git(&repo, &["worktree", "add", "-q", "-b", &branch, worktree.to_str().unwrap(), &d1]);
    commit(&worktree, "a.txt", "a\n", "task a");
    commit(&worktree, "b.txt", "b\n", "task b");
    let candidate = git(&worktree, &["rev-parse", "HEAD"]);

    // The squash: the same dependency content under a new commit.
    let m1 = commit(&repo, "dep.txt", "dependency\n", "Dependency (squash)");
    git(&repo, &["update-ref", "refs/remotes/origin/main", &m1]);
    git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);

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
            base: Some(crate::domain::project::ProjectBase::LocalBranch { branch: "main".into() }),
            base_sync: Default::default(),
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
        },
    );

    let mut dependency = create_test_task_full("dependency", project_id, TaskStatus::Done, 0);
    dependency.base_commit = Some(m0);
    dependency.human_review.record_arrival();
    dependency.human_review.approve(Some(d1.clone()), chrono::Utc::now());
    let dependency_id = dependency.id;

    let mut task = create_test_task_full("dependent", project_id, TaskStatus::HumanReview, 0);
    task.id = task_id;
    task.dependencies = vec![dependency_id];
    task.branch_name = Some(branch.clone());
    task.worktree_path = Some(worktree.to_str().unwrap().to_string());
    task.base_commit = Some(d1.clone());
    task.branch_origin = Some(BranchOrigin::Stacked { parent_branch: "dependency-work".into() });
    task.human_review.record_arrival();
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.insert(task_id, task.clone());
        tasks.insert(dependency_id, dependency.clone());
    }
    state.storage.save_project_tasks(project_id, &[task, dependency]).expect("seed board");

    Fixture { _tmp: tmp, state, repo, worktree, task_id, dependency_id, branch, candidate, base: d1, target: m1 }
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
        git(&self.repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
    }
    fn tip(&self) -> String {
        git(&self.repo, &["rev-parse", &format!("refs/heads/{}", self.branch)])
    }
    async fn mutate(&self, change: impl Fn(&mut Task) + Send + Sync) {
        let apply = |staged: &mut HashMap<Uuid, Task>| change(staged.get_mut(&self.task_id).unwrap());
        crate::lifecycle::record(&self.state.task.tasks, &self.state.storage, self.task_id, &apply).await.unwrap();
    }
    /// Apply refused: the Task, the refs and the checkout are as they were.
    async fn assert_refused_without_change(&self, expected: &Expected, wanted: &str) {
        let (task, refs, tip) = (self.task().await, self.refs(), self.tip());
        let err = apply(&self.state, self.task_id, expected).await.expect_err("must refuse");
        assert!(err.contains(wanted), "{err}");
        assert_eq!(serde_json::to_value(self.task().await).unwrap(), serde_json::to_value(task).unwrap());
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
    assert!(p.dependency_integration.as_deref().unwrap().starts_with("squash"));
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), serde_json::to_value(task).unwrap());
    assert_eq!(f.refs(), refs);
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
    assert_eq!(t.branch_origin, Some(BranchOrigin::DefaultBase { branch: Some("main".into()) }));
    assert_eq!(t.human_review.arrivals, before.human_review.arrivals + 1);
    assert!(t.human_review.current_decision().is_none());
    assert!(t.human_review.latest_approved_tip().is_none());

    // The original is preserved; the branch and Checkout hold the replay.
    let recovered = f.tip();
    assert_ne!(recovered, f.candidate);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.original_ref]), f.candidate);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.recovered_ref]), recovered);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), recovered);
    assert_eq!(rec.recovered_tip.as_deref(), Some(recovered.as_str()));
    assert_eq!(git(&f.repo, &["rev-parse", &format!("{recovered}^{{tree}}")]), rec.expected_tree);
    // Outgoing comparison: target is an ancestor and only the Task delta is above it.
    assert_eq!(git(&f.repo, &["rev-list", "--count", &format!("{}..{recovered}", f.target)]), "2");
    assert_eq!(git(&f.repo, &["diff", "--name-only", &f.target, &recovered]), "a.txt\nb.txt");
    verify_outgoing_ancestry(&f.state, f.task_id, f.repo.to_str().unwrap(), &recovered).await.unwrap();
    // The historical candidate (inherited dependency commits) is not publishable.
    let err = verify_outgoing_ancestry(&f.state, f.task_id, f.repo.to_str().unwrap(), &f.candidate).await.unwrap_err();
    assert!(err.contains("outgoing ancestry"), "{err}");

    // Approval never carried over: the recovered commit has no coverage until a fresh approval.
    assert!(t.human_review.binds(true, Some(&recovered)).is_ok());
    assert!(!t.human_review.is_approved());

    // Retry is idempotent and creates no second arrival.
    let again = apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert!(again.already_done);
    assert_eq!(f.task().await.human_review.arrivals, before.human_review.arrivals + 1);
    assert_eq!(f.tip(), recovered);
}

#[tokio::test]
async fn apply_refuses_without_partial_mutation() {
    // Changed expected identities.
    let f = fixture().await;
    let mut e = f.expected();
    e.target = f.candidate.clone();
    f.assert_refused_without_change(&e, "no longer matches").await;
    let mut e = f.expected();
    e.candidate = f.base.clone();
    f.assert_refused_without_change(&e, "changed since the preview").await;

    // Dirty Checkout.
    let f = fixture().await;
    std::fs::write(f.worktree.join("a.txt"), "dirty\n").unwrap();
    f.assert_refused_without_change(&f.expected(), "uncommitted").await;

    // Unresolved dependency.
    let f = fixture().await;
    let dep = f.dependency_id;
    {
        let mut tasks = f.state.task.tasks.write().await;
        tasks.get_mut(&dep).unwrap().status = TaskStatus::HumanReview;
    }
    f.assert_refused_without_change(&f.expected(), "not completed").await;

    // Approved.
    let f = fixture().await;
    f.mutate(|t| t.human_review.approve(Some("x".into()), chrono::Utc::now())).await;
    f.assert_refused_without_change(&f.expected(), "decision").await;

    // Published.
    let f = fixture().await;
    f.mutate(|t| t.pr_url = Some("https://github.com/o/r/pull/1".into())).await;
    f.assert_refused_without_change(&f.expected(), "pull request").await;

    // Another ref owns the candidate.
    let f = fixture().await;
    git(&f.repo, &["branch", "other-owner", &f.candidate]);
    f.assert_refused_without_change(&f.expected(), "not certain").await;

    // Another Task records the branch.
    let f = fixture().await;
    let mut other = create_test_task_full("other", f.task().await.project_id, TaskStatus::Done, 0);
    other.branch_name = Some(f.branch.clone());
    f.state.task.tasks.write().await.insert(other.id, other);
    f.assert_refused_without_change(&f.expected(), "not certain").await;

    // Unverified dependency integration: main lacks the dependency content.
    let f = fixture().await;
    git(&f.repo, &["update-ref", "refs/remotes/origin/main", &git(&f.repo, &["rev-parse", "main~1"])]);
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

#[tokio::test]
async fn an_interruption_at_any_step_resumes_or_holds_and_never_repeats_the_replay() {
    for stage in [Stage::AfterIntent, Stage::AfterPreserved, Stage::AfterReplay, Stage::AfterReplayRecorded, Stage::AfterRecovered] {
        let f = fixture().await;
        let arrivals = f.task().await.human_review.arrivals;
        CRASH_AFTER.with(|c| c.set(Some(stage)));
        let err = apply(&f.state, f.task_id, &f.expected()).await.expect_err("crash");
        CRASH_AFTER.with(|c| c.set(None));
        assert!(err.contains("injected crash"), "{stage:?}: {err}");

        // While unfinished the Task refuses everything else.
        let mid = f.task().await;
        if stage != Stage::AfterRecovered {
            assert!(mid.republish_pending_refusal().is_some(), "{stage:?}");
        }

        let out = apply(&f.state, f.task_id, &f.expected()).await.unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        assert_eq!(out.already_done, stage == Stage::AfterRecovered, "{stage:?}");
        let t = f.task().await;
        assert_eq!(t.candidate_recovery.as_ref().unwrap().phase, CandidateRecoveryPhase::Recovered, "{stage:?}");
        assert_eq!(t.human_review.arrivals, arrivals + 1, "{stage:?}: exactly one arrival");
        assert_eq!(git(&f.repo, &["rev-list", "--count", &format!("{}..{}", f.target, f.tip())]), "2");
        assert_eq!(git(&f.repo, &["rev-parse", &t.candidate_recovery.unwrap().original_ref]), f.candidate);
    }
}

#[tokio::test]
async fn an_unknown_branch_state_after_an_interruption_holds_and_keeps_both_refs() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    apply(&f.state, f.task_id, &f.expected()).await.expect_err("crash");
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

#[tokio::test]
async fn rollback_restores_the_original_and_keeps_the_recovered_candidate_auditable() {
    let f = fixture().await;
    let before = f.task().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let rec = f.task().await.candidate_recovery.unwrap();
    let recovered = f.tip();

    let out = rollback(&f.state, f.task_id).await.unwrap();
    assert_eq!(out.recovery.phase, CandidateRecoveryPhase::RolledBack);
    let t = f.task().await;
    assert_eq!(f.tip(), f.candidate);
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.candidate);
    assert_eq!(t.base_commit, before.base_commit);
    assert_eq!(t.branch_origin, before.branch_origin);
    assert_eq!(t.dependencies, before.dependencies);
    assert_eq!(t.human_review, before.human_review);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.recovered_ref]), recovered);
    assert!(rollback(&f.state, f.task_id).await.unwrap().already_done);

    // A rolled-back Task can be recovered again.
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    assert_eq!(f.task().await.human_review.arrivals, before.human_review.arrivals + 1);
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
        let out = rollback(&f.state, f.task_id).await.unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        assert!(out.resumed, "{stage:?}");
        let t = f.task().await;
        assert_eq!(f.tip(), f.candidate);
        assert_eq!(t.base_commit, before.base_commit);
        assert_eq!(t.human_review.arrivals, before.human_review.arrivals);
    }
}

#[tokio::test]
async fn rollback_is_forward_only_after_approval_or_publication() {
    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    let recovered = f.tip();
    f.mutate(move |t| t.human_review.approve(Some(recovered.clone()), chrono::Utc::now())).await;
    let err = rollback(&f.state, f.task_id).await.unwrap_err();
    assert!(err.contains("forward-only"), "{err}");
    assert_eq!(f.tip(), git(&f.repo, &["rev-parse", &f.task().await.candidate_recovery.unwrap().recovered_ref]));

    let f = fixture().await;
    apply(&f.state, f.task_id, &f.expected()).await.unwrap();
    f.mutate(|t| t.pr_url = Some("https://github.com/o/r/pull/2".into())).await;
    assert!(rollback(&f.state, f.task_id).await.unwrap_err().contains("forward-only"));
}

#[tokio::test]
async fn approval_of_a_task_with_an_unfinished_recovery_is_refused() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterReplayRecorded)));
    apply(&f.state, f.task_id, &f.expected()).await.expect_err("crash");
    CRASH_AFTER.with(|c| c.set(None));
    let t = f.task().await;
    assert!(t.candidate_recovery_refusal().is_some());
    assert!(t.human_review.entries.iter().all(|e| e.decision != HumanReviewDecision::Approved));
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
