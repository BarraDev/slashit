// SPDX-License-Identifier: MPL-2.0
//! Reconciling a held merged delivery and closing a superseded one, against
//! real repositories: the verified squash, refusals that change nothing, and
//! the closed-without-delivery disposition.

use std::path::{Path, PathBuf};

use super::*;
use crate::domain::publication::MergedDeliveryHold;
use crate::pr_status::{ChecksState, PrState};
use crate::test_helpers::create_test_task_full;

const PR: &str = "https://github.com/o/r/pull/417";
const SUPERSEDING: &str = "https://github.com/o/r/pull/423";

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
    branch: String,
    approved: String,
    head: String,
    merge: String,
}

/// How the pull request's head moved on after the approval.
enum Followup {
    /// A later commit on another path: the approved change lands intact.
    OtherPath,
    /// A later commit rewrote a path the approved change touched.
    SamePath,
}

/// `main` at `M0`; the Task's approved commit `A` (`a.txt`, `b.txt`) in its
/// checkout; a follow-up `H` pushed on top of `A` outside SlashIt; GitHub
/// squash-merges `H` into `main` as `M`. The Task is in PR Created with the
/// Rule D hold that merge produces.
async fn fixture(followup: Followup) -> Fixture {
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
    let origin = tmp.path().join("origin.git");
    git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    let m0 = commit(&repo, "README.md", "base\n", "init");

    let task_id = Uuid::new_v4();
    let branch = crate::worktree::WorktreeManager::branch_for_task(task_id);
    let worktree = tmp.path().join("checkout");
    git(&repo, &["worktree", "add", "-q", "-b", &branch, worktree.to_str().unwrap(), &m0]);
    std::fs::write(worktree.join("a.txt"), "a\n").unwrap();
    let approved = commit(&worktree, "b.txt", "b\n", "task work");

    // The follow-up someone pushed to the pull request, built without
    // touching the Task branch.
    let scratch = tmp.path().join("scratch");
    git(&repo, &["worktree", "add", "-q", "--detach", scratch.to_str().unwrap(), &approved]);
    let head = match followup {
        Followup::OtherPath => commit(&scratch, "c.txt", "c\n", "follow-up"),
        Followup::SamePath => commit(&scratch, "a.txt", "a, rewritten\n", "follow-up"),
    };
    // The squash: `H`'s tree as one commit on `main`.
    let tree = git(&repo, &["rev-parse", &format!("{head}^{{tree}}")]);
    let merge = git(&repo, &["commit-tree", "-p", &m0, "-m", "Squash (#417)", &tree]);
    git(&repo, &["update-ref", "refs/heads/main", &merge]);
    git(&repo, &["worktree", "remove", scratch.to_str().unwrap()]);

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
            name: "reconcile".to_string(),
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

    let mut task = create_test_task_full("delivery", project_id, TaskStatus::PrCreated, 0);
    task.id = task_id;
    task.branch_name = Some(branch.clone());
    task.worktree_path = Some(worktree.to_str().unwrap().to_string());
    task.base_commit = Some(m0);
    task.pr_url = Some(PR.to_string());
    task.external_refs.push(ExternalRef::GithubPr {
        url: PR.to_string(),
        number: 417,
        repo: "o/r".to_string(),
        state: Some("OPEN".to_string()),
        merge_commit: None,
    });
    task.human_review.record_arrival();
    task.human_review.approve(Some(approved.clone()), chrono::Utc::now());
    let message = format!("The pull request is merged, but the task was not finished: held");
    task.error_message = Some(message.clone());
    task.merged_delivery_hold = Some(MergedDeliveryHold {
        pr_url: PR.to_string(),
        head_oid: head.clone(),
        merge_commit: merge.clone(),
        message,
    });
    state.task.tasks.write().await.insert(task_id, task.clone());
    state.storage.save_project_tasks(project_id, &[task]).expect("seed board");

    Fixture { _tmp: tmp, state, repo, worktree, task_id, branch, approved, head, merge }
}

fn observed(state: PrState, head: &str, merge: Option<&str>) -> PrStatus {
    PrStatus {
        state,
        checks: ChecksState::Unknown,
        failing_checks: Vec::new(),
        failing_check_count: 0,
        review_decision: None,
        mergeable: None,
        merge_commit: merge.map(str::to_string),
        head_oid: Some(head.to_string()),
        base_ref_name: None,
    }
}

impl Fixture {
    async fn task(&self) -> Task {
        self.state.task.tasks.read().await[&self.task_id].clone()
    }
    fn merged(&self) -> PrStatus {
        PrStatus {
            base_ref_name: Some("main".to_string()),
            ..observed(PrState::Merged, &self.head, Some(&self.merge))
        }
    }
    fn closed(&self) -> PrStatus {
        observed(PrState::Closed, &self.head, None)
    }
    fn tip(&self) -> String {
        git(&self.repo, &["rev-parse", &format!("refs/heads/{}", self.branch)])
    }
    async fn assert_reconcile_refused(&self, wanted: &str) {
        let before = serde_json::to_value(self.task().await).unwrap();
        let err = reconcile_merged(&self.state, self.task_id, PR, &self.merged())
            .await
            .expect_err("must refuse");
        assert!(err.contains(wanted), "{err}");
        assert_eq!(serde_json::to_value(self.task().await).unwrap(), before, "nothing was written");
        assert!(self.worktree.is_dir(), "the checkout is kept");
    }
}

#[tokio::test]
async fn a_squash_holding_the_approved_change_is_reconciled_with_its_evidence() {
    let f = fixture(Followup::OtherPath).await;
    let before = f.task().await;

    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged()).await.expect("reconciled");

    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(done.phase, TaskPhase::Complete);
    assert_eq!(done.error_message, None);
    assert!(!f.worktree.exists(), "the clean checkout is removed as for any finished Task");
    assert_eq!(f.tip(), f.approved, "the branch is kept where it was");
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap(),
        "no approval is written or changed"
    );
    assert_eq!(done.merged_delivery_hold, before.merged_delivery_hold, "the hold stays as evidence");
    assert_eq!(done.pr_publication, before.pr_publication);
    assert!(done.external_refs.iter().any(|r| matches!(
        r,
        ExternalRef::GithubPr { state: Some(s), merge_commit: Some(m), .. } if s == "MERGED" && *m == f.merge
    )));
    let entry = done
        .activity
        .iter()
        .find_map(|e| match &e.kind {
            ActivityKind::MergedDeliveryReconciled { number, merged_head, merge_commit, approved_commit, paths } => {
                Some((*number, merged_head.clone(), merge_commit.clone(), approved_commit.clone(), *paths))
            }
            _ => None,
        })
        .expect("the evidence is on the timeline");
    assert_eq!(entry, (417, f.head.clone(), f.merge.clone(), f.approved.clone(), 2));
    assert!(!done.completed_locally());
}

#[tokio::test]
async fn a_partial_integration_is_refused_unchanged() {
    let f = fixture(Followup::SamePath).await;
    f.assert_reconcile_refused("1 of the 2 paths").await;
}

#[tokio::test]
async fn uncommitted_work_in_the_checkout_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join("notes.txt"), "unsaved\n").unwrap();
    f.assert_reconcile_refused("uncommitted work").await;
}

#[tokio::test]
async fn unique_committed_work_on_the_branch_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    commit(&f.worktree, "extra.txt", "never published\n", "more work");
    f.assert_reconcile_refused("recover it separately").await;
}

#[tokio::test]
async fn a_merge_that_disagrees_with_the_hold_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let other = observed(PrState::Merged, &f.approved, Some(&f.merge));
    let err = reconcile_merged(&f.state, f.task_id, PR, &other).await.unwrap_err();
    assert!(err.contains("evidence disagrees"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn a_closed_pull_request_is_closed_without_delivery_as_the_person_confirmed() {
    let f = fixture(Followup::OtherPath).await;
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .merged_delivery_hold = None;
    let before = f.task().await;

    // A merge is never disposed of as closed, and a head the person did not
    // confirm is refused.
    assert!(close_without_delivery(&f.state, f.task_id, PR, &f.merged(), Some(&f.head), "x", None)
        .await
        .is_err());
    assert!(close_without_delivery(&f.state, f.task_id, PR, &f.closed(), Some(&f.approved), "x", None)
        .await
        .is_err());
    assert_eq!(f.task().await.status, TaskStatus::PrCreated);

    let done = close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.closed(),
        Some(&f.head),
        "Superseded by the corrected delivery",
        Some(SUPERSEDING),
    )
    .await
    .expect("closed");

    assert_eq!(done.status, TaskStatus::Done);
    assert_ne!(done.phase, TaskPhase::Complete, "nothing was completed");
    assert_eq!(done.overall_progress, before.overall_progress);
    assert!(!done.completed_locally());
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap()
    );
    assert_eq!(f.tip(), f.approved, "the branch keeps the work");
    assert!(done.activity.iter().any(|e| matches!(e.kind, ActivityKind::PrClosed { number: 417 })));
    assert!(!done.activity.iter().any(|e| matches!(e.kind, ActivityKind::PrMerged { .. })));
    let recorded = done
        .activity
        .iter()
        .find_map(|e| match &e.kind {
            ActivityKind::ClosedWithoutDelivery { number, head, branch_tip, reason, superseded_by } => {
                Some((*number, head.clone(), branch_tip.clone(), reason.clone(), superseded_by.clone()))
            }
            _ => None,
        })
        .expect("the disposition is recorded");
    assert_eq!(
        recorded,
        (
            417,
            Some(f.head.clone()),
            Some(f.approved.clone()),
            "Superseded by the corrected delivery".to_string(),
            Some(SUPERSEDING.to_string())
        )
    );
}

#[tokio::test]
async fn closing_refuses_uncommitted_work() {
    let f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join("notes.txt"), "unsaved\n").unwrap();
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = close_without_delivery(&f.state, f.task_id, PR, &f.closed(), Some(&f.head), "superseded", None)
        .await
        .unwrap_err();
    assert!(err.contains("uncommitted work"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.join("notes.txt").is_file());
}

#[tokio::test]
async fn a_merge_commit_not_on_the_project_base_branch_is_refused_unchanged() {
    // Positive control: the merge commit IS on main (the project's base), so
    // reconciliation succeeds with valid evidence.
    let f = fixture(Followup::OtherPath).await;
    reconcile_merged(&f.state, f.task_id, PR, &f.merged()).await.expect("reconciled");

    // Set up a new fixture and change the project's base branch to one that
    // does not exist in the repository, simulating a PR that targeted a
    // different branch than the project is configured to use.
    let f2 = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f2.task().await).unwrap();
    let project_id = f2.task().await.project_id;
    {
        let mut projects = f2.state.project.projects.write().await;
        if let Some(p) = projects.get_mut(&project_id) {
            p.base = Some(crate::domain::project::ProjectBase::LocalBranch {
                branch: "develop".into(),
            });
        }
    }
    let err = reconcile_merged(&f2.state, f2.task_id, PR, &f2.merged()).await.unwrap_err();
    assert!(
        err.contains("base branch") || err.contains("develop"),
        "expected base branch refusal: {err}"
    );
    assert_eq!(serde_json::to_value(f2.task().await).unwrap(), before, "nothing was written");
    assert!(f2.worktree.is_dir(), "the checkout is kept");
}

/// A PR whose `baseRefName` does not match the Project's configured base is
/// refused even when the merge commit is reachable from the configured base
/// (e.g. the other branch was later merged into main). Ancestry alone is not
/// enough; the PR must have targeted the configured branch directly.
#[tokio::test]
async fn a_pr_targeting_another_branch_is_refused_even_when_merge_commit_is_reachable() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // The merge commit is on `main` (the fixture puts it there), so ancestry
    // passes. But GitHub says the PR targeted `other-branch`, not `main`.
    let wrong_base = PrStatus {
        base_ref_name: Some("other-branch".to_string()),
        ..observed(PrState::Merged, &f.head, Some(&f.merge))
    };
    let err = reconcile_merged(&f.state, f.task_id, PR, &wrong_base).await.unwrap_err();
    assert!(
        err.contains("other-branch") || err.contains("targeted"),
        "expected base branch mismatch refusal: {err}"
    );
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before, "nothing was written");
    assert!(f.worktree.is_dir(), "the checkout is kept");
    // Verify that approval history and publication records are unchanged.
    let after = f.task().await;
    assert_eq!(after.human_review.entries, f.task().await.human_review.entries);
    assert_eq!(after.merged_delivery_hold, f.task().await.merged_delivery_hold);
    assert_eq!(after.pr_publication, f.task().await.pr_publication);
}

/// A PR whose `baseRefName` differs from the configured base only in case is
/// refused. Branch names are case-sensitive, so "Main" is not "main".
#[tokio::test]
async fn a_pr_base_matching_only_in_case_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // "Main" differs from the configured "main" by case only; exact equality
    // is required, so this must refuse even though ancestry passes.
    let case_mismatch = PrStatus {
        base_ref_name: Some("Main".to_string()),
        ..observed(PrState::Merged, &f.head, Some(&f.merge))
    };
    let err = reconcile_merged(&f.state, f.task_id, PR, &case_mismatch).await.unwrap_err();
    assert!(
        err.contains("Main") || err.contains("targeted") || err.contains("base branch"),
        "expected case-mismatch refusal: {err}"
    );
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before, "nothing was written");
    assert!(f.worktree.is_dir(), "the checkout is kept");
    let after = f.task().await;
    assert_eq!(after.human_review.entries, f.task().await.human_review.entries);
    assert_eq!(after.merged_delivery_hold, f.task().await.merged_delivery_hold);
    assert_eq!(after.pr_publication, f.task().await.pr_publication);
}

/// A PR that GitHub reports as targeting the configured base branch (`main`)
/// reconciles when all other evidence is valid.
#[tokio::test]
async fn a_pr_with_matching_base_ref_name_is_accepted() {
    let f = fixture(Followup::OtherPath).await;
    // f.merged() already sets base_ref_name = Some("main"), which is the
    // project's configured base branch.
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged()).await.expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
}

/// GitHub's answer with no `baseRefName` is refused because there is no
/// evidence the PR targeted the configured base branch.
#[tokio::test]
async fn a_missing_base_ref_name_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // base_ref_name: None — GitHub's answer carries no base branch name.
    let no_base = observed(PrState::Merged, &f.head, Some(&f.merge));
    let err = reconcile_merged(&f.state, f.task_id, PR, &no_base).await.unwrap_err();
    assert!(
        err.contains("base branch") || err.contains("target"),
        "expected missing base branch refusal: {err}"
    );
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before, "nothing was written");
    assert!(f.worktree.is_dir(), "the checkout is kept");
}

#[tokio::test]
async fn closing_a_pr_with_no_remote_head_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    f.state.task.tasks.write().await.get_mut(&f.task_id).unwrap().merged_delivery_hold = None;
    let before = serde_json::to_value(f.task().await).unwrap();

    // GitHub reports no full head — must be refused; two absent heads (None,
    // None) must never satisfy the confirmation check.
    let no_head = observed(PrState::Closed, "", None);
    let err = close_without_delivery(&f.state, f.task_id, PR, &no_head, None, "superseded", None)
        .await
        .unwrap_err();
    assert!(
        err.contains("no full head") || err.contains("confirmed"),
        "expected absent-head refusal: {err}"
    );
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before, "nothing was written");
    assert!(f.worktree.is_dir(), "the checkout is kept");

    // Positive control: a full head the person confirmed accepts normally.
    let done = close_without_delivery(
        &f.state, f.task_id, PR, &f.closed(), Some(&f.head), "superseded", None,
    )
    .await
    .expect("closed with a confirmed full head");
    assert_eq!(done.status, TaskStatus::Done);
}
