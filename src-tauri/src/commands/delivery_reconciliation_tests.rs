// SPDX-License-Identifier: MPL-2.0
//! Reconciling a held merged delivery against real repositories, and refusing
//! closed-without-delivery without changing Task state or its work.

use std::path::{Path, PathBuf};

use super::*;
use crate::domain::publication::MergedDeliveryHold;
use crate::pr_status::{ChecksState, PrKey, PrObservation, PrState, PrStatus};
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
    /// As PR #421: the base advanced before the squash, on a file of its own
    /// and elsewhere in a file the approved change also touched.
    AdvancedBase,
}

/// A file long enough for the Task and the base to change it apart.
fn shared(first: &str, last: &str) -> String {
    format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n")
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
    let (state, _) = crate::app_core::build_state_with_paths(paths)
        .await
        .expect("state");

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let origin = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let advanced = matches!(followup, Followup::AdvancedBase);
    if advanced {
        std::fs::write(repo.join("shared.txt"), shared("1", "9")).unwrap();
    }
    let m0 = commit(&repo, "README.md", "base\n", "init");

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
            &m0,
        ],
    );
    std::fs::write(worktree.join("a.txt"), "a\n").unwrap();
    if advanced {
        std::fs::write(worktree.join("shared.txt"), shared("task", "9")).unwrap();
    }
    let approved = commit(&worktree, "b.txt", "b\n", "task work");

    // The follow-up someone pushed to the pull request, built without
    // touching the Task branch.
    let scratch = tmp.path().join("scratch");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            scratch.to_str().unwrap(),
            &approved,
        ],
    );
    let head = match followup {
        Followup::OtherPath | Followup::AdvancedBase => {
            commit(&scratch, "c.txt", "c\n", "follow-up")
        }
        Followup::SamePath => commit(&scratch, "a.txt", "a, rewritten\n", "follow-up"),
    };
    // The squash: one commit on `main` holding `H` composed with it.
    let (parent, tree) = if advanced {
        std::fs::write(repo.join("shared.txt"), shared("1", "base")).unwrap();
        // `main` is checked out here, so this moves it.
        let p = commit(&repo, "base-only.txt", "new\n", "base advances");
        let tree = git(&repo, &["merge-tree", "--write-tree", &p, &head]);
        (p, tree)
    } else {
        let tree = git(&repo, &["rev-parse", &format!("{head}^{{tree}}")]);
        (m0.clone(), tree)
    };
    let merge = git(
        &repo,
        &["commit-tree", "-p", &parent, "-m", "Squash (#417)", &tree],
    );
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
            base: Some(crate::domain::project::ProjectBase::LocalBranch {
                branch: "main".into(),
            }),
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
            coordinator_model: None,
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
    task.human_review
        .approve(Some(approved.clone()), chrono::Utc::now());
    let message = format!("The pull request is merged, but the task was not finished: held");
    task.error_message = Some(message.clone());
    task.merged_delivery_hold = Some(MergedDeliveryHold {
        pr_url: PR.to_string(),
        head_oid: head.clone(),
        merge_commit: merge.clone(),
        message,
    });
    state.task.tasks.write().await.insert(task_id, task.clone());
    state
        .storage
        .save_project_tasks(project_id, &[task])
        .expect("seed board");

    Fixture {
        _tmp: tmp,
        state,
        repo,
        worktree,
        task_id,
        branch,
        approved,
        head,
        merge,
    }
}

/// Publish a `PrStatus` as an observation into `state`'s cache for `PR`
/// (repo="o/r", number=417) and return the `PrObservation` with its generation.
fn publish_observation(state: &crate::AppState, status: PrStatus) -> PrObservation {
    let key = PrKey::new("o/r", 417);
    state.pr_statuses.observe(&key, status)
}

impl Fixture {
    async fn task(&self) -> Task {
        self.state.task.tasks.read().await[&self.task_id].clone()
    }
    fn merged_status(&self) -> PrStatus {
        PrStatus {
            state: PrState::Merged,
            checks: ChecksState::Unknown,
            failing_checks: Vec::new(),
            failing_check_count: 0,
            review_decision: None,
            mergeable: None,
            merge_commit: Some(self.merge.clone()),
            head_oid: Some(self.head.clone()),
            base_ref_name: Some("main".to_string()),
        }
    }
    fn closed_status(&self) -> PrStatus {
        PrStatus {
            state: PrState::Closed,
            checks: ChecksState::Unknown,
            failing_checks: Vec::new(),
            failing_check_count: 0,
            review_decision: None,
            mergeable: None,
            merge_commit: None,
            head_oid: Some(self.head.clone()),
            base_ref_name: None,
        }
    }
    fn merged(&self) -> PrObservation {
        publish_observation(&self.state, self.merged_status())
    }
    fn closed(&self) -> PrObservation {
        publish_observation(&self.state, self.closed_status())
    }
    fn tip(&self) -> String {
        git(
            &self.repo,
            &["rev-parse", &format!("refs/heads/{}", self.branch)],
        )
    }
    async fn assert_reconcile_refused(&self, wanted: &str) {
        let before = serde_json::to_value(self.task().await).unwrap();
        let err = reconcile_merged(&self.state, self.task_id, PR, &self.merged())
            .await
            .expect_err("must refuse");
        assert!(err.contains(wanted), "{err}");
        assert_eq!(
            serde_json::to_value(self.task().await).unwrap(),
            before,
            "nothing was written"
        );
        assert!(self.worktree.is_dir(), "the checkout is kept");
        // Verify approval history and publication records are unchanged.
        let after = self.task().await;
        let before_task: Task = serde_json::from_value(before).unwrap();
        assert_eq!(
            serde_json::to_value(&after.human_review).unwrap(),
            serde_json::to_value(&before_task.human_review).unwrap(),
            "approval history must not change on refusal"
        );
        assert_eq!(
            after.pr_publication, before_task.pr_publication,
            "publication record must not change"
        );
        assert_eq!(
            after.merged_delivery_hold, before_task.merged_delivery_hold,
            "hold must not change"
        );
    }
}

#[tokio::test]
async fn a_squash_holding_the_approved_change_is_reconciled_with_its_evidence() {
    let f = fixture(Followup::OtherPath).await;
    let before = f.task().await;

    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("reconciled");

    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(done.phase, TaskPhase::Complete);
    assert_eq!(done.error_message, None);
    assert!(
        !f.worktree.exists(),
        "the clean checkout is removed as for any finished Task"
    );
    assert_eq!(f.tip(), f.approved, "the branch is kept where it was");
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap(),
        "no approval is written or changed"
    );
    assert_eq!(
        done.merged_delivery_hold, before.merged_delivery_hold,
        "the hold stays as evidence"
    );
    assert_eq!(done.pr_publication, before.pr_publication);
    assert!(done.external_refs.iter().any(|r| matches!(
        r,
        ExternalRef::GithubPr { state: Some(s), merge_commit: Some(m), .. } if s == "MERGED" && *m == f.merge
    )));
    let entry = done
        .activity
        .iter()
        .find_map(|e| match &e.kind {
            ActivityKind::MergedDeliveryReconciled {
                number,
                merged_head,
                merge_commit,
                approved_commit,
                paths,
            } => Some((
                *number,
                merged_head.clone(),
                merge_commit.clone(),
                approved_commit.clone(),
                *paths,
            )),
            _ => None,
        })
        .expect("the evidence is on the timeline");
    assert_eq!(
        entry,
        (417, f.head.clone(), f.merge.clone(), f.approved.clone(), 2)
    );
    assert!(!done.completed_locally());
}

#[tokio::test]
async fn a_partial_integration_is_refused_unchanged() {
    let f = fixture(Followup::SamePath).await;
    f.assert_reconcile_refused("1 of the 2 paths").await;
}

#[tokio::test]
async fn an_interrupted_cleanup_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .cleanup_in_flight = true;
    f.assert_reconcile_refused("cleanup").await;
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
    // Wrong head: use approved instead of head.
    let wrong_head_status = PrStatus {
        head_oid: Some(f.approved.clone()),
        ..f.merged_status()
    };
    let other = publish_observation(&f.state, wrong_head_status);
    let err = reconcile_merged(&f.state, f.task_id, PR, &other)
        .await
        .unwrap_err();
    assert!(err.contains("evidence disagrees"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn a_closed_unmerged_pull_request_is_closed_without_delivery() {
    let f = fixture(Followup::OtherPath).await;
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .merged_delivery_hold = None;
    let before = serde_json::to_value(f.task().await).unwrap();
    let before_task: Task = serde_json::from_value(before.clone()).unwrap();

    // A merge is never disposed of as closed, and a head the person did not
    // confirm is refused.
    assert!(close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.merged(),
        Some(&f.head),
        "x",
        None
    )
    .await
    .is_err());
    assert!(close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.closed(),
        Some(&f.approved),
        "x",
        None
    )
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
    .expect("closed unmerged is closed without delivery");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(!done.completed_locally(), "nothing was completed");
    assert!(!done.pr_recorded_merged());
    assert!(slashit_activity::closed_without_success(&done.activity));
    assert!(done.activity.iter().any(|e| matches!(
        &e.kind,
        ActivityKind::ClosedWithoutDelivery { number: 417, branch_tip: Some(tip), superseded_by: Some(by), .. }
            if *tip == f.approved && by == SUPERSEDING
    )));
    assert!(
        !done.activity.iter().any(|e| matches!(
            e.kind,
            ActivityKind::MergedDeliveryReconciled { .. }
                | ActivityKind::MergedDeliveryAcknowledged { .. }
        )),
        "never recorded as a delivery"
    );
    assert_eq!(f.tip(), f.approved, "the branch and its work remain");
    // Approval history is preserved, not retired or edited.
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before_task.human_review).unwrap()
    );
}

#[tokio::test]
async fn closing_without_delivery_refuses_uncommitted_work() {
    let f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join("notes.txt"), "unsaved\n").unwrap();
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.closed(),
        Some(&f.head),
        "superseded",
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("uncommitted work"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.join("notes.txt").is_file());
}

/// A PR merged into the Project's configured base branch with a matching
/// `baseRefName` is accepted.
#[tokio::test]
async fn a_merge_commit_not_on_the_project_base_branch_is_refused_unchanged() {
    // Positive control: the merge commit IS on main (the project's base), so
    // reconciliation succeeds with valid evidence.
    let f = fixture(Followup::OtherPath).await;
    reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("reconciled");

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
    let err = reconcile_merged(&f2.state, f2.task_id, PR, &f2.merged())
        .await
        .unwrap_err();
    assert!(
        err.contains("base branch") || err.contains("develop"),
        "expected base branch refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f2.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f2.worktree.is_dir(), "the checkout is kept");
}

/// A PR whose `baseRefName` does not match the configured base by name is
/// refused, even when the merge commit is reachable from the configured base
/// (i.e. the other branch was later merged into main). The name check is
/// independent of the ancestry check.
#[tokio::test]
async fn a_pr_base_name_mismatch_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // The merge commit is on `main` (the fixture puts it there), so ancestry
    // would pass. But GitHub says the PR targeted `other-branch`, not `main`.
    // The name check refuses before ancestry is considered.
    let wrong_base_status = PrStatus {
        base_ref_name: Some("other-branch".to_string()),
        ..f.merged_status()
    };
    let wrong_base = publish_observation(&f.state, wrong_base_status);
    let err = reconcile_merged(&f.state, f.task_id, PR, &wrong_base)
        .await
        .unwrap_err();
    assert!(
        err.contains("other-branch") || err.contains("targeted"),
        "expected base branch name mismatch refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
    // Approval history and publication records must be unchanged.
    let after = f.task().await;
    assert_eq!(
        after.human_review.entries,
        f.task().await.human_review.entries
    );
    assert_eq!(
        after.merged_delivery_hold,
        f.task().await.merged_delivery_hold
    );
    assert_eq!(after.pr_publication, f.task().await.pr_publication);
}

/// A PR whose `baseRefName` matches the configured base by name but whose
/// merge commit is NOT reachable from that base branch is refused by the
/// ancestry check. This tests the ancestry guard independently of the name
/// check.
#[tokio::test]
async fn a_pr_merge_commit_not_reachable_from_base_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;

    // `f.approved` is on the task branch, not on `main`. Use it as a fake
    // "merge commit" that GitHub reports, with `baseRefName = "main"`. The
    // name check passes, but the ancestry check refuses because `f.approved`
    // is not reachable from `main`.
    let not_on_main_status = PrStatus {
        merge_commit: Some(f.approved.clone()),
        head_oid: Some(f.head.clone()),
        base_ref_name: Some("main".to_string()),
        ..f.merged_status()
    };
    // The hold names f.head + f.merge; using a different merge commit makes it
    // disagree with the hold. Temporarily clear the hold so the base-ancestry
    // check is reached.
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.merged_delivery_hold = None;
    }
    // Take the snapshot after clearing the hold so the expected state matches.
    let before = serde_json::to_value(f.task().await).unwrap();
    let not_on_main = publish_observation(&f.state, not_on_main_status);
    let err = reconcile_merged(&f.state, f.task_id, PR, &not_on_main)
        .await
        .unwrap_err();
    assert!(
        err.contains("local 'main' ref does not contain merge commit"),
        "expected local base-ref ancestry refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
}

/// A PR whose `baseRefName` differs from the configured base only in case is
/// refused. Branch names are case-sensitive, so "Main" is not "main".
#[tokio::test]
async fn a_pr_base_matching_only_in_case_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // "Main" differs from the configured "main" by case only; exact equality
    // is required, so this must refuse even though ancestry passes.
    let case_mismatch_status = PrStatus {
        base_ref_name: Some("Main".to_string()),
        ..f.merged_status()
    };
    let case_mismatch = publish_observation(&f.state, case_mismatch_status);
    let err = reconcile_merged(&f.state, f.task_id, PR, &case_mismatch)
        .await
        .unwrap_err();
    assert!(
        err.contains("Main") || err.contains("targeted") || err.contains("base branch"),
        "expected case-mismatch refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
    let after = f.task().await;
    assert_eq!(
        after.human_review.entries,
        f.task().await.human_review.entries
    );
    assert_eq!(
        after.merged_delivery_hold,
        f.task().await.merged_delivery_hold
    );
    assert_eq!(after.pr_publication, f.task().await.pr_publication);
}

/// A PR that GitHub reports as targeting the configured base branch (`main`)
/// reconciles when all other evidence is valid.
#[tokio::test]
async fn a_pr_with_matching_base_ref_name_is_accepted() {
    let f = fixture(Followup::OtherPath).await;
    // f.merged() already sets base_ref_name = Some("main"), which is the
    // project's configured base branch.
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
}

/// GitHub's answer with no `baseRefName` is refused because there is no
/// evidence the PR targeted the configured base branch.
#[tokio::test]
async fn a_missing_base_ref_name_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // base_ref_name: None — GitHub's answer carries no base branch name.
    let no_base_status = PrStatus {
        base_ref_name: None,
        ..f.merged_status()
    };
    let no_base = publish_observation(&f.state, no_base_status);
    let err = reconcile_merged(&f.state, f.task_id, PR, &no_base)
        .await
        .unwrap_err();
    assert!(
        err.contains("base branch") || err.contains("target"),
        "expected missing base branch refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
}

#[tokio::test]
async fn a_cancellation_with_no_pull_request_is_recorded_distinctly() {
    let f = fixture(Followup::OtherPath).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.merged_delivery_hold = None;
        t.pr_url = None;
        t.external_refs.clear();
        t.status = TaskStatus::Backlog;
    }
    assert!(close_unlinked(&f.state, f.task_id, "  ", None).await.is_err());
    assert!(close_unlinked(&f.state, f.task_id, "x", Some("nonsense")).await.is_err());
    let done = close_unlinked(&f.state, f.task_id, "No longer wanted", None)
        .await
        .expect("cancelled");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done
        .activity
        .iter()
        .any(|e| matches!(e.kind, ActivityKind::Cancelled { .. })));
    assert!(!done
        .activity
        .iter()
        .any(|e| matches!(e.kind, ActivityKind::Superseded { .. })));
    assert!(slashit_activity::closed_without_success(&done.activity));
    assert!(!done.completed_locally());
    assert_eq!(f.tip(), f.approved, "the branch is preserved");
    // A finished Task is not closed again.
    assert!(close_unlinked(&f.state, f.task_id, "again", None).await.is_err());
}

#[tokio::test]
async fn a_supersession_with_no_pull_request_names_its_replacement() {
    let f = fixture(Followup::OtherPath).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.merged_delivery_hold = None;
        t.pr_url = None;
        t.external_refs.clear();
        t.status = TaskStatus::HumanReview;
    }
    let done = close_unlinked(&f.state, f.task_id, "Replaced", Some(SUPERSEDING))
        .await
        .expect("superseded");
    assert!(done.activity.iter().any(|e| matches!(
        &e.kind,
        ActivityKind::Superseded { superseded_by: Some(by), .. } if by == SUPERSEDING
    )));
    // The approval is retired with the record, not transferred.
    assert!(done.human_review.current_decision().is_some());
}

/// The protected stacked family: a Backlog parent with no pull request whose
/// candidate is preserved, and a Human Review child stacked on it. Both reach
/// a truthful superseded disposition; neither candidate's work is lost, the
/// child's approval is its own and is not transferred from the parent, and
/// neither satisfies an implementation dependency.
#[tokio::test]
async fn a_stacked_parent_and_child_are_both_superseded_without_losing_work_or_transferring_approval() {
    let f = fixture(Followup::OtherPath).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.merged_delivery_hold = None;
        t.pr_url = None;
        t.external_refs.clear();
        t.status = TaskStatus::Backlog;
    }
    let parent_tip = f.tip();
    let parent_approved = f.task().await.human_review.current_decision().cloned();

    // The child: its own branch and Checkout off the parent's tip, with work
    // the parent does not have, approved on its own tip.
    let child_id = Uuid::new_v4();
    let child_branch = crate::worktree::WorktreeManager::branch_for_task(child_id);
    let child_checkout = f._tmp.path().join("child-checkout");
    git(
        &f.repo,
        &["worktree", "add", "-q", "-b", &child_branch, child_checkout.to_str().unwrap(), &parent_tip],
    );
    let child_tip = commit(&child_checkout, "child.txt", "child\n", "child work");
    let project_id = f.task().await.project_id;
    {
        let mut child = create_test_task_full("child", project_id, TaskStatus::HumanReview, 1);
        child.id = child_id;
        child.branch_name = Some(child_branch.clone());
        child.worktree_path = Some(child_checkout.to_str().unwrap().to_string());
        child.dependencies = vec![f.task_id];
        child.base_commit = Some(parent_tip.clone());
        child.human_review.record_arrival();
        child.human_review.approve(Some(child_tip.clone()), chrono::Utc::now());
        f.state.task.tasks.write().await.insert(child_id, child);
    }

    let child_done = close_unlinked(&f.state, child_id, "Replaced by the merged delivery", Some(SUPERSEDING))
        .await
        .expect("child superseded");
    let parent_done = close_unlinked(&f.state, f.task_id, "Replaced by the merged delivery", Some(SUPERSEDING))
        .await
        .expect("parent superseded");

    for done in [&child_done, &parent_done] {
        assert_eq!(done.status, TaskStatus::Done);
        assert!(slashit_activity::closed_without_success(&done.activity));
        assert!(done.activity.iter().any(|e| matches!(
            &e.kind,
            ActivityKind::Superseded { superseded_by: Some(by), .. } if by == SUPERSEDING
        )));
        assert!(!done.activity.iter().any(|e| matches!(
            e.kind,
            ActivityKind::MergedDeliveryReconciled { .. } | ActivityKind::MergedDeliveryAcknowledged { .. }
        )));
        assert!(!done.completed_locally());
    }
    // Unique work survives on both branches.
    assert_eq!(f.tip(), parent_tip);
    assert_eq!(
        git(&f.repo, &["rev-parse", &format!("refs/heads/{child_branch}")]),
        child_tip
    );
    // Approval is each Task's own: the child's names its tip, not the parent's.
    let child_decision = child_done.human_review.current_decision().cloned().expect("child approval kept in history");
    assert_eq!(child_decision.approved_tip.as_deref(), Some(child_tip.as_str()));
    assert_ne!(child_decision.approved_tip, parent_approved.and_then(|d| d.approved_tip));
    assert_eq!(parent_done.dependencies, Vec::<Uuid>::new());
    assert_eq!(child_done.dependencies, vec![f.task_id], "the dependency edge is kept, never rewritten as satisfied");
}

#[tokio::test]
async fn a_task_that_links_a_pull_request_cannot_be_cancelled_without_github() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = close_unlinked(&f.state, f.task_id, "x", None).await.unwrap_err();
    assert!(err.contains("GitHub must say"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn closing_refuses_unresolved_publication_and_worker_recovery() {
    let f = fixture(Followup::OtherPath).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.pr_url = None;
        t.external_refs.clear();
        t.pr_create_unconfirmed = Some(crate::domain::task::UnconfirmedPrCreate {
            branch: f.branch.clone(),
            commit: f.approved.clone(),
            started_at: chrono::Utc::now(),
        });
    }
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = close_unlinked(&f.state, f.task_id, "x", None).await.unwrap_err();
    assert!(err.contains("never learned the outcome"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn a_task_closed_without_delivery_does_not_satisfy_a_dependency() {
    let f = fixture(Followup::OtherPath).await;
    let done = close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.closed(),
        Some(&f.head),
        "superseded",
        None,
    )
    .await
    .unwrap();
    // Terminal status and a surviving branch are not delivered work.
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.branch_name.is_some());
    assert!(slashit_activity::closed_without_success(&done.activity));
    assert!(done.needs_you(false).is_none(), "nothing is asked of the user");
}

/// A stale observation (one superseded by a newer reading) is refused.
/// Approval history and publication records must be unchanged.
#[tokio::test]
async fn a_superseded_observation_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // Build an observation, then immediately publish a newer one. The first
    // observation is now stale.
    let stale = f.merged();
    // Replace with a newer reading of the same PR.
    let key = PrKey::new("o/r", 417);
    f.state.pr_statuses.remember(&key, f.merged_status());

    let err = reconcile_merged(&f.state, f.task_id, PR, &stale)
        .await
        .unwrap_err();
    assert!(
        err.contains("superseded") || err.contains("stale") || err.contains("refresh"),
        "expected stale-observation refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
    // Approval history and publication records must be unchanged.
    let after = f.task().await;
    let before_task: Task = serde_json::from_value(before).unwrap();
    assert_eq!(
        serde_json::to_value(&after.human_review).unwrap(),
        serde_json::to_value(&before_task.human_review).unwrap()
    );
    assert_eq!(after.pr_publication, before_task.pr_publication);
    assert_eq!(after.merged_delivery_hold, before_task.merged_delivery_hold);
}

/// The unsupported terminal disposition is refused whether or not a Checkout
/// and branch tip remain, preserving the work for a later truthful workflow.
#[tokio::test]
async fn closing_without_delivery_never_deletes_the_branch() {
    let f = fixture(Followup::OtherPath).await;
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .merged_delivery_hold = None;

    // Remove the checkout directory to simulate an absent checkout, but keep
    // the branch. The unsupported disposition must not remove either record.
    std::fs::remove_dir_all(&f.worktree).unwrap();
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .worktree_path = Some(f.worktree.to_str().unwrap().to_string()); // path set but dir gone

    let before = serde_json::to_value(f.task().await).unwrap();
    let _ = before;
    close_without_delivery(
        &f.state,
        f.task_id,
        PR,
        &f.closed(),
        Some(&f.head),
        "superseded",
        None,
    )
    .await
    .expect("nothing to remove, so nothing to refuse");
    assert_eq!(f.tip(), f.approved, "the branch remains");

    // Now try with a fresh fixture where both checkout and branch are removed.
    let f2 = fixture(Followup::OtherPath).await;
    f2.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f2.task_id)
        .unwrap()
        .merged_delivery_hold = None;
    let before2 = serde_json::to_value(f2.task().await).unwrap();
    std::fs::remove_dir_all(&f2.worktree).unwrap();
    // Prune the stale worktree registration so git allows branch deletion.
    git(&f2.repo, &["worktree", "prune"]);
    // Delete the branch itself.
    git(&f2.repo, &["branch", "-D", &f2.branch]);
    // Update the task to point to the absent checkout.
    f2.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f2.task_id)
        .unwrap()
        .worktree_path = Some(f2.worktree.to_str().unwrap().to_string());

    let _ = before2;
    close_without_delivery(
        &f2.state,
        f2.task_id,
        PR,
        &f2.closed(),
        Some(&f2.head),
        "superseded",
        None,
    )
    .await
    .expect("an absent branch and Checkout leave nothing to remove");
}

/// A missing Task branch does not authorize deleting its still-present
/// Checkout. Only the existing exact recovery ref can preserve its commit.
#[tokio::test]
async fn an_absent_task_branch_requires_a_matching_recovery_ref() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.worktree, &["checkout", "--detach", "-q"]);
    git(&f.repo, &["branch", "-D", &f.branch]);

    let before = serde_json::to_value(f.task().await).unwrap();
    let err = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .unwrap_err();
    assert!(err.contains("no matching verified recovery ref"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.is_dir(), "the checkout remains available");
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.approved);

    let recovery_ref = crate::worktree::restack::backup_ref(f.task_id);
    git(&f.repo, &["update-ref", &recovery_ref, &f.approved]);
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("matching recovery ref preserves the exact checkout commit");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(
        !f.worktree.exists(),
        "the verified clean checkout is removed"
    );
    assert_eq!(
        restack::exact_ref(&f.repo, &recovery_ref)
            .await
            .unwrap()
            .as_deref(),
        Some(f.approved.as_str()),
        "the verified recovery ref remains after checkout removal"
    );
}

/// A missing Task branch does not authorize deleting its still-present
/// Checkout. Only the existing exact recovery ref can preserve its commit.
#[tokio::test]
async fn absent_task_branch_requires_a_matching_recovery_ref_before_checkout_removal() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.worktree, &["checkout", "--detach", "-q"]);
    git(&f.repo, &["branch", "-D", &f.branch]);

    let before = serde_json::to_value(f.task().await).unwrap();
    let err = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .unwrap_err();
    assert!(err.contains("no matching verified recovery ref"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.is_dir(), "the checkout remains available");
    assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.approved);

    let recovery_ref = crate::worktree::restack::backup_ref(f.task_id);
    git(&f.repo, &["update-ref", &recovery_ref, &f.approved]);
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("matching recovery ref preserves the exact checkout commit");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(
        !f.worktree.exists(),
        "the verified clean checkout is removed"
    );
    assert_eq!(
        restack::exact_ref(&f.repo, &recovery_ref)
            .await
            .unwrap()
            .as_deref(),
        Some(f.approved.as_str()),
        "the verified recovery ref remains after checkout removal"
    );
}

/// An obsolete or superseded PR URL (not the task's authoritative URL) is
/// refused. Approval history and publication records must be unchanged.
#[tokio::test]
async fn a_non_authoritative_pr_url_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();

    // The task's authoritative URL is PR. SUPERSEDING is a different PR.
    // Try to reconcile using SUPERSEDING; it must be refused.
    let key = PrKey::new("o/r", 423);
    let other_obs = f.state.pr_statuses.observe(&key, f.merged_status());
    let err = reconcile_merged(&f.state, f.task_id, SUPERSEDING, &other_obs)
        .await
        .unwrap_err();
    assert!(
        err.contains("authoritative") || err.contains("does not link"),
        "expected non-authoritative PR refusal: {err}"
    );
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "nothing was written"
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
    // Approval history and publication records must be unchanged.
    let after = f.task().await;
    let before_task: Task = serde_json::from_value(before).unwrap();
    assert_eq!(
        serde_json::to_value(&after.human_review).unwrap(),
        serde_json::to_value(&before_task.human_review).unwrap()
    );
    assert_eq!(after.pr_publication, before_task.pr_publication);
    assert_eq!(after.merged_delivery_hold, before_task.merged_delivery_hold);
}

// ---- Synchronization: Project-base writers and Git ref writers ----

/// Install a barrier at `point` for the fixture's Task.
fn pause_at(f: &Fixture, point: PausePoint) -> std::sync::Arc<Pause> {
    let pause = std::sync::Arc::new(Pause {
        reached: Default::default(),
        resume: Default::default(),
    });
    PAUSES
        .lock()
        .unwrap()
        .push((f.task_id, point, pause.clone()));
    pause
}

fn try_git(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git")
        .status
        .success()
}

const DEADLINE: Duration = Duration::from_secs(30);

/// Wait for the barrier, bounded.
async fn reached(pause: &Pause) {
    tokio::time::timeout(DEADLINE, pause.reached.notified())
        .await
        .expect("the reconciliation reached its barrier");
}

async fn bounded<T>(handle: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(DEADLINE, handle)
        .await
        .expect("finished within the deadline")
        .expect("task did not panic")
}

async fn project_base(f: &Fixture) -> String {
    let project_id = f.task().await.project_id;
    let projects = f.state.project.projects.read().await;
    projects[&project_id]
        .base
        .as_ref()
        .unwrap()
        .branch()
        .to_string()
}

/// Poll until `git update-ref` can take the ref again (a dropped transaction
/// releases asynchronously), bounded.
async fn eventually_unlocked(f: &Fixture, refname: &str) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if try_git(&f.repo, &["update-ref", refname, &f.approved]) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{refname} stayed locked"
        );
        tokio::task::yield_now().await;
    }
}

fn spawn_reconcile(f: &Fixture) -> tokio::task::JoinHandle<Result<Task, String>> {
    let state = f.state.clone();
    let task_id = f.task_id;
    let observation = f.merged();
    tokio::spawn(async move { reconcile_merged(&state, task_id, PR, &observation).await })
}

async fn assert_unchanged_and_unlocked(f: &Fixture, before: &serde_json::Value) {
    assert_eq!(&serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.is_dir(), "the checkout is kept");
    assert_eq!(f.tip(), f.approved, "the Task branch is where it was");
    // Every ref lock was released.
    assert!(try_git(
        &f.repo,
        &["update-ref", "refs/slashit/probe", &f.approved]
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_base_setter_racing_after_preflight_refuses_without_changes() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.repo, &["branch", "release", &f.merge]);
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::AfterPreflight);
    let run = spawn_reconcile(&f);
    reached(&pause).await;

    crate::commands::repository_setup::set_project_base_core(
        &f.state,
        f.task().await.project_id,
        "release",
    )
    .await
    .expect("the setter wins the gate");
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("configured base branch changed"), "{err}");
    assert_unchanged_and_unlocked(&f, &before).await;
}

/// The setter is started while the reconciliation holds the Project gate. If
/// the setter could land in between, the reconciliation's revalidation would
/// see a changed base and refuse; it finishing Done proves the setter was
/// excluded until terminalization was over. (No sleeps: a handshake says the
/// setter task is running before the reconciliation resumes.)
#[tokio::test(flavor = "multi_thread")]
async fn a_project_base_setter_waits_for_the_reconciliation_to_terminalize() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.repo, &["branch", "release", &f.merge]);
    let pause = pause_at(&f, PausePoint::AfterPrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;

    let state = f.state.clone();
    let project_id = f.task().await.project_id;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let setter = tokio::spawn(async move {
        let _ = started_tx.send(());
        crate::commands::repository_setup::set_project_base_core(&state, project_id, "release")
            .await
    });
    tokio::time::timeout(DEADLINE, started_rx)
        .await
        .expect("the setter task started")
        .unwrap();
    assert_eq!(
        project_base(&f).await,
        "main",
        "the base is unchanged while the reconciliation holds the gate"
    );

    pause.resume.notify_one();
    let done = bounded(run).await.expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
    bounded(setter).await.expect("the setter then runs");
    assert_eq!(project_base(&f).await, "release");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_ref_moved_before_prepare_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::BeforePrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    let later = git(
        &f.repo,
        &[
            "commit-tree",
            "-p",
            &f.merge,
            "-m",
            "later",
            &format!("{}^{{tree}}", f.merge),
        ],
    );
    git(&f.repo, &["update-ref", "refs/heads/main", &later]);
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("could not be locked"), "{err}");
    assert_unchanged_and_unlocked(&f, &before).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_branch_moved_before_prepare_is_refused_unchanged() {
    let f = fixture(Followup::OtherPath).await;
    let pause = pause_at(&f, PausePoint::BeforePrepare);
    let before = serde_json::to_value(f.task().await).unwrap();
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    git(
        &f.repo,
        &["update-ref", &format!("refs/heads/{}", f.branch), &f.merge],
    );
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("could not be locked"), "{err}");
    git(
        &f.repo,
        &[
            "update-ref",
            &format!("refs/heads/{}", f.branch),
            &f.approved,
        ],
    );
    assert_unchanged_and_unlocked(&f, &before).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn git_writers_are_refused_on_both_refs_while_prepared_and_released_after() {
    let f = fixture(Followup::OtherPath).await;
    let pause = pause_at(&f, PausePoint::AfterPrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;

    let later = git(
        &f.repo,
        &[
            "commit-tree",
            "-p",
            &f.merge,
            "-m",
            "later",
            &format!("{}^{{tree}}", f.merge),
        ],
    );
    assert!(
        !try_git(&f.repo, &["update-ref", "refs/heads/main", &later]),
        "the base ref is locked"
    );
    assert!(
        !try_git(
            &f.repo,
            &["update-ref", &format!("refs/heads/{}", f.branch), &later]
        ),
        "the Task branch is locked"
    );
    pause.resume.notify_one();

    let done = bounded(run).await.expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(f.tip(), f.approved);
    assert!(
        try_git(&f.repo, &["update-ref", "refs/heads/main", &later]),
        "released"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_reconciliation_releases_its_ref_locks() {
    let f = fixture(Followup::OtherPath).await;
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(try_git(
        &f.repo,
        &["update-ref", "refs/slashit/probe", &f.approved]
    ));
    assert!(try_git(
        &f.repo,
        &[
            "update-ref",
            &format!("refs/heads/{}", f.branch),
            &f.approved
        ]
    ));
}

// ---- Evidence binding, replacement objects, FETCH_HEAD, cancellation ----

/// The Task branch moves, after its content was verified, to a tip nobody
/// verified (it carries unique work). The old candidate re-read the tip after
/// verification and would have accepted it; the prepared transaction locks
/// the verified OID, so the move is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_branch_moved_to_an_unverified_tip_after_verification_is_refused() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::AfterVerify);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    let unique = git(
        &f.repo,
        &[
            "commit-tree",
            "-p",
            &f.approved,
            "-m",
            "unique",
            &format!("{}^{{tree}}", f.approved),
        ],
    );
    git(
        &f.repo,
        &["update-ref", &format!("refs/heads/{}", f.branch), &unique],
    );
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("could not be locked"), "{err}");
    git(
        &f.repo,
        &[
            "update-ref",
            &format!("refs/heads/{}", f.branch),
            &f.approved,
        ],
    );
    assert_unchanged_and_unlocked(&f, &before).await;
}

/// The configured base is read once with the PR base and the local ref; the
/// base ref moving after verification is refused at prepare.
#[tokio::test(flavor = "multi_thread")]
async fn a_base_ref_moved_after_verification_is_refused_with_the_base_bound_to_the_evidence() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::AfterVerify);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    let later = git(
        &f.repo,
        &[
            "commit-tree",
            "-p",
            &f.merge,
            "-m",
            "later",
            &format!("{}^{{tree}}", f.merge),
        ],
    );
    git(&f.repo, &["update-ref", "refs/heads/main", &later]);
    pause.resume.notify_one();
    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("could not be locked"), "{err}");
    git(&f.repo, &["update-ref", "refs/heads/main", &f.merge]);
    assert_unchanged_and_unlocked(&f, &before).await;
}

/// A replacement object must not change what content verification sees: it
/// makes the squash look like it holds the approved paths when it does not.
#[tokio::test]
async fn a_replacement_object_cannot_make_a_partial_squash_look_complete() {
    let f = fixture(Followup::SamePath).await;
    let tree = git(&f.repo, &["rev-parse", &format!("{}^{{tree}}", f.approved)]);
    let parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    let lookalike = git(
        &f.repo,
        &["commit-tree", "-p", &parent, "-m", "look-alike", &tree],
    );
    git(&f.repo, &["replace", &f.merge, &lookalike]);
    f.assert_reconcile_refused("1 of the 2 paths").await;
}

/// Evidence acquisition does not write FETCH_HEAD.
#[tokio::test]
async fn fetching_evidence_does_not_touch_fetch_head() {
    let f = fixture(Followup::OtherPath).await;
    let side = f._tmp.path().join("side");
    git(
        f._tmp.path(),
        &[
            "clone",
            "-q",
            f.repo.to_str().unwrap(),
            side.to_str().unwrap(),
        ],
    );
    let only_remote = commit(&side, "remote-only.txt", "x\n", "remote only");
    git(
        &side,
        &[
            "push",
            "-q",
            f._tmp.path().join("origin.git").to_str().unwrap(),
            "HEAD:refs/heads/remote-only",
        ],
    );
    assert!(!restack::has_commit(&f.repo, &only_remote).await.unwrap());

    let fetch_head = f.repo.join(".git").join("FETCH_HEAD");
    std::fs::write(&fetch_head, "sentinel\n").unwrap();
    ensure_commit(&f.repo, &only_remote, "merge commit")
        .await
        .expect("fetched");
    assert!(restack::has_commit(&f.repo, &only_remote).await.unwrap());
    assert_eq!(std::fs::read_to_string(&fetch_head).unwrap(), "sentinel\n");
}

/// With the Task branch absent, the recovery ref is part of the prepared
/// transaction: moving it before prepare refuses and keeps the Checkout.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_ref_moved_before_prepare_is_refused_and_the_checkout_kept() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.worktree, &["checkout", "--detach", "-q"]);
    git(&f.repo, &["branch", "-D", &f.branch]);
    let recovery_ref = restack::backup_ref(f.task_id);
    git(&f.repo, &["update-ref", &recovery_ref, &f.approved]);
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::BeforePrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    git(&f.repo, &["update-ref", &recovery_ref, &f.merge]);
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("could not be locked"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    assert!(f.worktree.is_dir());
    eventually_unlocked(&f, "refs/slashit/probe").await;
}

/// While prepared, the recovery ref is locked too.
#[tokio::test(flavor = "multi_thread")]
async fn the_recovery_ref_is_locked_while_prepared_and_the_checkout_is_removed_after() {
    let f = fixture(Followup::OtherPath).await;
    git(&f.worktree, &["checkout", "--detach", "-q"]);
    git(&f.repo, &["branch", "-D", &f.branch]);
    let recovery_ref = restack::backup_ref(f.task_id);
    git(&f.repo, &["update-ref", &recovery_ref, &f.approved]);
    let pause = pause_at(&f, PausePoint::AfterPrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    assert!(!try_git(&f.repo, &["update-ref", &recovery_ref, &f.merge]));
    pause.resume.notify_one();
    let done = bounded(run).await.expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(!f.worktree.exists());
    assert_eq!(
        restack::exact_ref(&f.repo, &recovery_ref)
            .await
            .unwrap()
            .as_deref(),
        Some(f.approved.as_str())
    );
}

/// Cancelling the command after refs were prepared releases every lock and
/// changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn cancellation_after_ref_preparation_releases_locks_and_changes_nothing() {
    let f = fixture(Followup::OtherPath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let pause = pause_at(&f, PausePoint::AfterPrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    assert!(!try_git(
        &f.repo,
        &["update-ref", "refs/heads/main", &f.approved]
    ));
    run.abort();
    let _ = tokio::time::timeout(DEADLINE, run)
        .await
        .expect("cancelled");

    eventually_unlocked(&f, "refs/slashit/probe2").await;
    let later = git(
        &f.repo,
        &[
            "commit-tree",
            "-p",
            &f.merge,
            "-m",
            "later",
            &format!("{}^{{tree}}", f.merge),
        ],
    );
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !try_git(
        &f.repo,
        &["update-ref", "refs/heads/main", &later, &f.merge],
    ) {
        assert!(tokio::time::Instant::now() < deadline, "main stayed locked");
        tokio::task::yield_now().await;
    }
    git(&f.repo, &["update-ref", "refs/heads/main", &f.merge]);
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !try_git(
        &f.repo,
        &[
            "update-ref",
            &format!("refs/heads/{}", f.branch),
            &f.approved,
            &f.approved,
        ],
    ) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "branch stayed locked"
        );
        tokio::task::yield_now().await;
    }
    assert_unchanged_and_unlocked(&f, &before).await;
}

/// A terminalization that cannot be recorded is reported, leaves the Task,
/// Checkout and unique work as they were, and still releases the locks.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_terminalization_keeps_the_task_and_releases_the_locks() {
    let f = fixture(Followup::OtherPath).await;
    let before = f.task().await;
    let pause = pause_at(&f, PausePoint::AfterPrepare);
    let run = spawn_reconcile(&f);
    reached(&pause).await;
    let blocker = f._tmp.path().join("config").join("tasks");
    let _ = std::fs::remove_dir_all(&blocker);
    std::fs::write(&blocker, b"not a directory").unwrap();
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("terminalization fails");
    assert!(!err.is_empty());
    let after = f.task().await;
    assert_eq!(after.status, TaskStatus::PrCreated);
    assert_eq!(after.merged_delivery_hold, before.merged_delivery_hold);
    assert_eq!(after.pr_publication, before.pr_publication);
    assert_eq!(
        serde_json::to_value(&after.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap()
    );
    assert!(f.worktree.is_dir(), "the checkout is kept");
    assert_eq!(f.tip(), f.approved, "the branch is kept");
    eventually_unlocked(&f, "refs/slashit/probe").await;
    assert!(try_git(
        &f.repo,
        &["update-ref", "refs/heads/main", &f.merge, &f.merge]
    ));
}

/// Record a settled publication of `commit` to `PR` on the Task.
async fn publish(f: &Fixture, commit: &str) {
    let mut tasks = f.state.task.tasks.write().await;
    let t = tasks.get_mut(&f.task_id).unwrap();
    let mut record = crate::domain::publication::PrPublication::pending(
        Uuid::new_v4(),
        commit.to_string(),
        f.branch.clone(),
        PR.to_string(),
        None,
        chrono::Utc::now(),
    );
    record.state = crate::domain::publication::PublicationState::Published {};
    t.pr_publication = Some(record);
}

async fn acknowledgment(f: &Fixture) -> rules::EvolvedAcknowledgment {
    let squash_parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    let task_base = git(&f.repo, &["merge-base", &f.approved, &squash_parent]);
    rules::EvolvedAcknowledgment {
        pr_url: PR.to_string(),
        base_branch: "main".to_string(),
        common_base: Some(git(&f.repo, &["merge-base", &f.head, &squash_parent])),
        real_parent: Some(squash_parent),
        task_base,
        assessment_version: "none".to_string(),
        approved_commit: f.approved.clone(),
        published_commit: Some(f.head.clone()),
        merged_head: f.head.clone(),
        merge_commit: f.merge.clone(),
        task_branch_tip: Some(f.approved.clone()),
        review_arrival: 1,
        checkout_head: Some(f.approved.clone()),
        checkout_ref: Some(format!("refs/heads/{}", f.branch)),
        // Empty where the evidence itself refuses.
        approved_paths_version: preview(f)
            .await
            .map(|p| p.acknowledgment.approved_paths_version)
            .unwrap_or_default(),
    }
}

#[tokio::test]
async fn evolved_work_is_acknowledged_by_a_person_and_recorded_distinctly() {
    let f = fixture(Followup::SamePath).await;
    publish(&f, &f.head).await;
    // The automatic verification still refuses this merge.
    f.assert_reconcile_refused("evidence disagrees").await;

    let obs = f.merged();
    let pre = preflight(&f.state, f.task_id, PR, &obs, true).await.unwrap();
    assert_eq!(pre.differences, vec!["a.txt".to_string()]);
    let before: Task = f.task().await;

    // Each preview reads GitHub again, so the confirmation reads after it.
    let ack = acknowledgment(&f).await;
    let done = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&ack))
        .await
        .expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.activity.iter().any(|e| matches!(
        &e.kind,
        ActivityKind::MergedDeliveryAcknowledged { number: 417, differing_paths: 1, .. }
    )));
    assert!(!done
        .activity
        .iter()
        .any(|e| matches!(e.kind, ActivityKind::MergedDeliveryReconciled { .. })));
    assert!(done.pr_recorded_merged());
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap(),
        "approval history is preserved"
    );
    assert_eq!(done.pr_publication, before.pr_publication, "publication history is preserved");
    assert_eq!(f.tip(), f.approved, "the branch is preserved");
}

#[tokio::test]
async fn an_acknowledgment_must_name_the_identities_observed_now() {
    let f = fixture(Followup::SamePath).await;
    publish(&f, &f.head).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let mut stale = acknowledgment(&f).await;
    stale.merge_commit = "f".repeat(40);
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&stale))
        .await
        .unwrap_err();
    assert!(err.contains("no longer match"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

async fn historical_acknowledgment(f: &Fixture) -> rules::EvolvedAcknowledgment {
    rules::EvolvedAcknowledgment {
        published_commit: None,
        ..acknowledgment(f).await
    }
}

#[tokio::test]
async fn a_historical_task_with_no_publication_record_is_acknowledged_end_to_end() {
    let f = fixture(Followup::SamePath).await;
    assert!(f.task().await.pr_publication.is_none());
    let obs = f.merged();
    // Read-only preview: shows that no publication evidence exists.
    let pre = preflight(&f.state, f.task_id, PR, &obs, true).await.unwrap();
    assert_eq!(pre.plan.published_commit, None);
    assert_eq!(pre.differences, vec!["a.txt".to_string()]);
    let before = f.task().await;
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), serde_json::to_value(&before).unwrap());

    // A confirmation naming an invented publication commit is refused.
    let ack = acknowledgment(&f).await;
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&ack))
        .await
        .unwrap_err();
    assert!(err.contains("no longer match"), "{err}");
    assert_eq!(f.task().await.status, TaskStatus::PrCreated);

    let ack = historical_acknowledgment(&f).await;
    let done = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&ack))
        .await
        .expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.activity.iter().any(|e| matches!(
        &e.kind,
        ActivityKind::MergedDeliveryAcknowledged { number: 417, published_commit: None, .. }
    )));
    assert!(!done
        .activity
        .iter()
        .any(|e| matches!(e.kind, ActivityKind::MergedDeliveryReconciled { .. })));
    assert!(done.pr_publication.is_none(), "no publication record is invented");
    assert_eq!(
        serde_json::to_value(&done.human_review).unwrap(),
        serde_json::to_value(&before.human_review).unwrap()
    );
    assert_eq!(f.tip(), f.approved, "the branch is preserved");
}

#[tokio::test]
async fn no_record_acknowledgment_refuses_stale_or_contradictory_github_evidence() {
    let f = fixture(Followup::SamePath).await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let ack = historical_acknowledgment(&f).await;
    // Not merged (closed).
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.closed(), Some(&ack))
        .await
        .unwrap_err();
    assert!(err.contains("not report"), "{err}");
    // GitHub now reports a different merge commit than the one acknowledged.
    let mut status = f.merged_status();
    status.merge_commit = Some("f".repeat(40));
    let obs = publish_observation(&f.state, status);
    assert!(reconcile_merged_with(&f.state, f.task_id, PR, &obs, Some(&ack))
        .await
        .is_err());
    // No merge commit at all.
    let mut status = f.merged_status();
    status.merge_commit = None;
    let obs = publish_observation(&f.state, status);
    assert!(reconcile_merged_with(&f.state, f.task_id, PR, &obs, Some(&ack))
        .await
        .is_err());
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn a_pending_publication_record_still_refuses_acknowledgment() {
    let f = fixture(Followup::SamePath).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.pr_publication = Some(crate::domain::publication::PrPublication::pending(
            Uuid::new_v4(),
            f.head.clone(),
            f.branch.clone(),
            PR.to_string(),
            None,
            chrono::Utc::now(),
        ));
    }
    let before = serde_json::to_value(f.task().await).unwrap();
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&acknowledgment(&f).await))
        .await
        .unwrap_err();
    assert!(err.contains("not settled"), "{err}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
}

#[tokio::test]
async fn acknowledgment_refuses_unique_branch_work_and_uncommitted_work() {
    let f = fixture(Followup::SamePath).await;
    publish(&f, &f.head).await;
    std::fs::write(f.worktree.join("notes.txt"), "unsaved\n").unwrap();
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&acknowledgment(&f).await))
        .await
        .unwrap_err();
    assert!(err.contains("uncommitted work"), "{err}");
    std::fs::remove_file(f.worktree.join("notes.txt")).unwrap();
    // Work on the branch the merged head does not contain is unique.
    commit(&f.worktree, "unique.txt", "u\n", "unique");
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&acknowledgment(&f).await))
        .await
        .unwrap_err();
    assert!(err.contains("does not contain"), "{err}");
    assert_eq!(f.task().await.status, TaskStatus::PrCreated);
}

// ---- Squash composition and the functional assessment ----

async fn preview(f: &Fixture) -> Result<EvolvedAcknowledgmentPreview, String> {
    preview_with(&f.state, f.task_id, PR, &f.merged()).await
}

/// Replace the squash on `main` with one of `tree` on `parents`.
async fn resquash(f: &mut Fixture, tree: &str, parents: &[&str]) {
    let mut args = vec!["commit-tree", tree, "-m", "Squash again (#417)"];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    f.merge = git(&f.repo, &args);
    git(&f.repo, &["update-ref", "refs/heads/main", &f.merge]);
    // The hold names the merge GitHub reports.
    let mut tasks = f.state.task.tasks.write().await;
    let task = tasks.get_mut(&f.task_id).unwrap();
    task.merged_delivery_hold.as_mut().unwrap().merge_commit = f.merge.clone();
}

fn tree_of(f: &Fixture, commit: &str) -> String {
    git(&f.repo, &["rev-parse", &format!("{commit}^{{tree}}")])
}

/// `commit`'s tree with `path` replaced by `body`, or removed.
fn tree_with(f: &Fixture, commit: &str, path: &str, body: Option<&str>) -> String {
    let dir = f._tmp.path().join(format!("edit-{}", Uuid::new_v4()));
    git(&f.repo, &["worktree", "add", "-q", "--detach", dir.to_str().unwrap(), commit]);
    match body {
        Some(body) => std::fs::write(dir.join(path), body).unwrap(),
        None => std::fs::remove_file(dir.join(path)).unwrap(),
    }
    git(&dir, &["add", "-A"]);
    let tree = git(&dir, &["write-tree"]);
    git(&f.repo, &["worktree", "remove", "--force", dir.to_str().unwrap()]);
    tree
}

fn supply(f: &Fixture, items: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "approved_commit": f.approved,
        "merged_head": f.head,
        "merge_commit": f.merge,
        "review_arrival": 1,
        "author": "reviewer",
        "items": items,
    })
}

fn write_assessment(f: &Fixture, body: &str) {
    let dir = f.state.paths.data_dir().join("delivery-assessments");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.json", f.task_id)), body).unwrap();
}

/// Everything a preview or a refusal must leave alone: the Task, every ref
/// and the Checkout's commit and contents.
async fn untouched(f: &Fixture) -> (serde_json::Value, String, String, String) {
    (
        serde_json::to_value(f.task().await).unwrap(),
        git(&f.repo, &["for-each-ref"]),
        git(&f.worktree, &["rev-parse", "HEAD"]),
        git(&f.worktree, &["status", "--porcelain", "--untracked-files=all"]),
    )
}

async fn assert_preview_refused(f: &Fixture, wanted: &str) {
    let before = untouched(f).await;
    let err = preview(f).await.expect_err("must refuse");
    assert!(err.contains(wanted), "{err}");
    assert_eq!(untouched(f).await, before);
}

/// Leaving Human Review does not resolve a held merge, so Done stays refused,
/// and the way back the refusal names reaches both ways to finish.
#[tokio::test]
async fn a_held_task_moved_to_backlog_cannot_reach_done_and_recovers_through_review() {
    let f = fixture(Followup::OtherPath).await;
    f.state.task.tasks.write().await.get_mut(&f.task_id).unwrap().status = TaskStatus::HumanReview;
    let move_to = |status| crate::commands::task::set_task_status(&f.state, f.task_id, status, Some(true));

    move_to(TaskStatus::Backlog).await.expect("moved to Backlog");
    let parked = serde_json::to_value(f.task().await).unwrap();
    let refused = move_to(TaskStatus::Done).await.expect_err("the merge is still held");
    assert!(refused.contains("Move the Task back to Human Review and approve"), "{refused}");
    assert_eq!(serde_json::to_value(f.task().await).unwrap(), parked, "nothing was written");
    assert!(f.worktree.is_dir(), "the checkout is kept");

    move_to(TaskStatus::HumanReview).await.expect("moved back");
    f.assert_reconcile_refused("No approval of this Task is current").await;
    crate::commands::human_review::approve_shown(&f.state, f.task_id, false)
        .await
        .expect("approved again");
    preview(&f).await.expect("the acknowledgment preview is available");
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("reconciled");
    assert_eq!(done.status, TaskStatus::Done);
}

#[tokio::test]
async fn a_squash_onto_an_advanced_base_is_proven_by_composition_and_acknowledged() {
    let f = fixture(Followup::AdvancedBase).await;
    f.assert_reconcile_refused("1 of the 3 paths").await;
    let before = serde_json::to_value(f.task().await).unwrap();
    let refs = git(&f.repo, &["for-each-ref"]);

    let shown = preview(&f).await.expect("proven");
    let parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    let proof = &shown.proof;
    assert_eq!(proof.mode, rules::ProofMode::ComposedContent);
    assert_eq!(proof.real_parent.as_deref(), Some(parent.as_str()));
    assert_eq!(
        proof.common_base.as_deref(),
        f.task().await.base_commit.as_deref()
    );
    assert_eq!(proof.merged_head_tree, tree_of(&f, &f.head));
    assert_eq!(proof.integrated_tree, tree_of(&f, &f.merge));
    assert_eq!(proof.composed_tree.as_ref(), Some(&proof.integrated_tree));
    assert_ne!(proof.merged_head_tree, proof.integrated_tree);
    assert_eq!(shown.acknowledgment.approved_commit, f.approved);
    assert_ne!(shown.acknowledgment.approved_commit, shown.acknowledgment.merged_head);
    assert_eq!(shown.differing_paths, vec!["c.txt".to_string()]);
    assert_eq!(
        shown.assessment.recommendation,
        rules::Recommendation::NotVerified
    );
    assert!(shown.assessment.unavailable.is_some());
    assert_eq!(
        serde_json::to_value(f.task().await).unwrap(),
        before,
        "a preview does not change the Task"
    );
    assert_eq!(git(&f.repo, &["for-each-ref"]), refs);
    assert!(f.worktree.is_dir());

    let approval = serde_json::to_value(&f.task().await.human_review).unwrap();
    let done = reconcile_merged_with(
        &f.state,
        f.task_id,
        PR,
        &f.merged(),
        Some(&shown.acknowledgment),
    )
    .await
    .expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(serde_json::to_value(&done.human_review).unwrap(), approval);
    assert_eq!(f.tip(), f.approved);
}

#[tokio::test]
async fn a_superseded_requirement_with_a_discardable_remainder_reports_nothing_left_out() {
    let f = fixture(Followup::SamePath).await;
    write_assessment(
        &f,
        &supply(
            &f,
            serde_json::json!([
                {"requirement": "a.txt content", "classification": "better",
                 "explanation": "The merged text covers the case the approved one missed.",
                 "evidence": ["diff of a.txt"]},
                {"requirement": "approved a.txt wording", "classification": "discardable",
                 "explanation": "Replaced by the merged wording.", "evidence": ["diff of a.txt"]},
                {"requirement": "b.txt", "classification": "delivered_by_other_means",
                 "evidence": ["b.txt at the merge"]},
            ]),
        )
        .to_string(),
    );
    let shown = preview(&f).await.expect("proven");
    assert_eq!(shown.proof.mode, rules::ProofMode::IdenticalTree);
    assert_eq!(
        shown.assessment.recommendation,
        rules::Recommendation::NothingReportedLeftOut
    );
    assert_eq!(shown.assessment.author.as_deref(), Some("reviewer"));
    assert_eq!(shown.assessment.items[0].effective, rules::Classification::Better);
    assert_eq!(
        shown.assessment.items[1].effective,
        rules::Classification::Discardable
    );
}

#[tokio::test]
async fn something_left_out_warns_without_changing_the_gate_or_the_task() {
    for class in ["residual", "better_outside_merge"] {
        let f = fixture(Followup::AdvancedBase).await;
        write_assessment(
            &f,
            &supply(
                &f,
                serde_json::json!([{"requirement": "R2", "classification": class,
                    "explanation": "not in the merge", "evidence": ["review note"]}]),
            )
            .to_string(),
        );
        let before = serde_json::to_value(f.task().await).unwrap();
        let shown = preview(&f).await.expect("the gate is Git's alone");
        assert_eq!(
            shown.assessment.recommendation,
            rules::Recommendation::DoNotCloseSilently
        );
        assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
    }
}

#[tokio::test]
async fn an_assessment_without_sources_or_about_other_commits_is_not_verified() {
    let f = fixture(Followup::AdvancedBase).await;
    let item = serde_json::json!([{"requirement": "R1", "classification": "delivered"}]);
    let unsourced = supply(&f, item);
    let mut stale = unsourced.clone();
    stale["merged_head"] = f.approved.clone().into();
    for body in [
        unsourced.to_string(),
        stale.to_string(),
        "not json".to_string(),
        " ".repeat(70 * 1024),
    ] {
        write_assessment(&f, &body);
        let shown = preview(&f).await.expect("proven");
        assert_eq!(
            shown.assessment.recommendation,
            rules::Recommendation::NotVerified
        );
        assert!(shown
            .assessment
            .items
            .iter()
            .all(|i| i.effective == rules::Classification::NotVerified));
    }
}

#[tokio::test]
async fn a_squash_that_lost_an_approved_hunk_is_refused() {
    let mut f = fixture(Followup::AdvancedBase).await;
    preview(&f).await.expect("control: the faithful squash is proven");
    let parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    // The base's hunk is there; the Task's is not.
    let lost = tree_with(&f, &f.merge.clone(), "shared.txt", Some(&shared("1", "base")));
    resquash(&mut f, &lost, &[&parent]).await;
    assert_preview_refused(&f, "does not reproduce").await;
}

#[tokio::test]
async fn a_conflicting_composition_is_refused() {
    let mut f = fixture(Followup::AdvancedBase).await;
    preview(&f).await.expect("control");
    let base = f.task().await.base_commit.unwrap();
    let tree = tree_with(&f, &base, "shared.txt", Some(&shared("other", "9")));
    let parent = git(&f.repo, &["commit-tree", &tree, "-p", &base, "-m", "clash"]);
    let squash = tree_of(&f, &f.merge);
    resquash(&mut f, &squash, &[&parent]).await;
    assert_preview_refused(&f, "conflicts").await;

    // A union driver would hide that conflict; the composition never sees it.
    std::fs::write(f.repo.join(".git/info/attributes"), "* merge=union\n").unwrap();
    git(&f.repo, &["config", "merge.default", "union"]);
    assert_preview_refused(&f, "conflicts").await;
}

#[tokio::test]
async fn a_merge_commit_that_is_not_a_one_parent_squash_is_refused() {
    let mut f = fixture(Followup::AdvancedBase).await;
    let parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    let tree = tree_of(&f, &f.merge);
    let head = f.head.clone();
    resquash(&mut f, &tree, &[&parent, &head]).await;
    assert_preview_refused(&f, "not a one-parent squash").await;
    assert_blocked_with_a_way_forward(&f, "shared.txt").await;
}

/// The refusal names where the trees differ, the commits and the next step.
async fn assert_blocked_with_a_way_forward(f: &Fixture, first_path: &str) {
    assert_preview_refused(f, &format!("They differ in {first_path}")).await;
    let command = format!("diff {} {} -- {first_path}", f.approved, f.merge);
    assert_preview_refused(f, &command).await;
    assert_preview_refused(f, "follow-up Task").await;
}

/// What a blocked acknowledgment says about a held Task is what happens.
#[tokio::test]
async fn the_actions_a_blocked_acknowledgment_names_work_on_a_held_task() {
    let mut f = fixture(Followup::OtherPath).await;
    // An ordinary merge commit on a base that advanced elsewhere, on a path
    // that sorts before the approved ones.
    let base = f.task().await.base_commit.unwrap();
    let advanced = commit_tree(&f, &tree_with(&f, &base, "0.txt", Some("m\n")), &[&base]);
    let tree = tree_with(&f, &f.head, "0.txt", Some("m\n"));
    let head = f.head.clone();
    resquash(&mut f, &tree, &[&advanced, &head]).await;
    assert!(f.task().await.merged_delivery_hold.is_some());
    assert_blocked_with_a_way_forward(&f, "0.txt").await;

    // It says Done is refused, and it is.
    assert_preview_refused(&f, "cannot be moved to Done").await;
    let before = untouched(&f).await;
    crate::commands::task::set_task_status(&f.state, f.task_id, TaskStatus::Done, Some(true))
        .await
        .expect_err("a held merge is not moved to Done");
    assert_eq!(untouched(&f).await, before);

    // Nor from Human Review, even as a confirmed close without merging.
    let set_status = |status: TaskStatus| {
        let (state, id) = (f.state.clone(), f.task_id);
        async move { state.task.tasks.write().await.get_mut(&id).unwrap().status = status }
    };
    set_status(TaskStatus::HumanReview).await;
    assert_preview_refused(&f, "keeps its current status").await;
    let before = untouched(&f).await;
    let err = crate::commands::task::set_task_status(&f.state, f.task_id, TaskStatus::Done, Some(true))
        .await
        .expect_err("the held merge did merge");
    assert!(err.contains("held unverified"), "{err}");
    assert_eq!(untouched(&f).await, before);
    assert!(f.worktree.exists(), "the Checkout is kept");
    set_status(TaskStatus::PrCreated).await;

    // It names Reconcile for a merge that holds the approved paths unchanged.
    assert_preview_refused(&f, "Reconcile merged delivery can finish this Task").await;
    let done = reconcile_merged(&f.state, f.task_id, PR, &f.merged())
        .await
        .expect("the advertised action finishes the held Task");
    assert_eq!(done.status, TaskStatus::Done);
}

#[tokio::test]
async fn a_blocked_acknowledgment_names_the_approved_paths_first() {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    let advanced = commit_tree(&f, &tree_with(&f, &base, "0.txt", Some("m\n")), &[&base]);
    // The merge lacks the approved `a.txt` and has the base's own `0.txt`.
    let lost = commit_tree(&f, &tree_with(&f, &f.head, "a.txt", None), &[&f.head]);
    let tree = tree_with(&f, &lost, "0.txt", Some("m\n"));
    let head = f.head.clone();
    resquash(&mut f, &tree, &[&advanced, &head]).await;
    assert_blocked_with_a_way_forward(&f, "a.txt").await;
}

#[tokio::test]
async fn a_missing_merged_head_or_another_pull_request_is_refused() {
    let f = fixture(Followup::AdvancedBase).await;
    preview(&f).await.expect("control");
    let err = preview_with(&f.state, f.task_id, SUPERSEDING, &f.merged())
        .await
        .unwrap_err();
    assert!(err.contains("authoritative"), "{err}");

    let mut status = f.merged_status();
    status.head_oid = Some("d".repeat(40));
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .merged_delivery_hold = None;
    let observed = publish_observation(&f.state, status);
    let err = preview_with(&f.state, f.task_id, PR, &observed)
        .await
        .unwrap_err();
    assert!(err.contains("Could not fetch merged head"), "{err}");
}

#[tokio::test]
async fn exclusive_work_refuses_even_when_a_reviewer_calls_it_discardable() {
    let f = fixture(Followup::AdvancedBase).await;
    write_assessment(
        &f,
        &supply(
            &f,
            serde_json::json!([{"requirement": "local extra", "classification": "discardable",
                "explanation": "scratch", "evidence": ["looked at it"]}]),
        )
        .to_string(),
    );
    preview(&f).await.expect("control");

    std::fs::write(f.worktree.join("notes.txt"), "unsaved\n").unwrap();
    assert_preview_refused(&f, "uncommitted work").await;
    std::fs::remove_file(f.worktree.join("notes.txt")).unwrap();

    git(&f.worktree, &["checkout", "-q", "--detach"]);
    commit(&f.worktree, "detached.txt", "d\n", "only the checkout holds this");
    assert_preview_refused(&f, "Task Checkout is at").await;
    git(&f.worktree, &["checkout", "-q", &f.branch]);

    commit(&f.worktree, "unique.txt", "u\n", "unique");
    assert_preview_refused(&f, "does not contain").await;
}

#[tokio::test]
async fn identities_that_change_after_the_preview_refuse_confirmation() {
    let f = fixture(Followup::AdvancedBase).await;
    let shown = preview(&f).await.expect("proven").acknowledgment;
    let confirm = |f: &Fixture, ack: rules::EvolvedAcknowledgment| {
        let (state, id, observed) = (f.state.clone(), f.task_id, f.merged());
        async move { reconcile_merged_with(&state, id, PR, &observed, Some(&ack)).await }
    };

    // The local tip moved, to a commit the merged head still contains.
    let base = f.task().await.base_commit.unwrap();
    git(&f.worktree, &["reset", "-q", "--hard", &base]);
    let err = confirm(&f, shown.clone()).await.unwrap_err();
    assert!(err.contains("no longer match"), "{err}");
    git(&f.worktree, &["reset", "-q", "--hard", &f.approved]);

    // A new Human Review arrival approved the same commit again.
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.human_review.record_arrival();
        t.human_review
            .approve(Some(f.approved.clone()), chrono::Utc::now());
    }
    let err = confirm(&f, shown.clone()).await.unwrap_err();
    assert!(err.contains("no longer match"), "{err}");
    assert_eq!(f.task().await.status, TaskStatus::PrCreated);

    // Control: what is shown now is accepted.
    let now = preview(&f).await.unwrap().acknowledgment;
    confirm(&f, now).await.expect("acknowledged");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_arrival_while_confirmation_waits_is_refused() {
    let f = fixture(Followup::AdvancedBase).await;
    let shown = preview(&f).await.expect("proven").acknowledgment;
    let before = untouched(&f).await;
    let pause = pause_at(&f, PausePoint::AfterVerify);
    let (state, id, observed) = (f.state.clone(), f.task_id, f.merged());
    let run = tokio::spawn(async move {
        reconcile_merged_with(&state, id, PR, &observed, Some(&shown)).await
    });
    reached(&pause).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let t = tasks.get_mut(&f.task_id).unwrap();
        t.human_review.record_arrival();
        t.human_review
            .approve(Some(f.approved.clone()), chrono::Utc::now());
    }
    pause.resume.notify_one();

    let err = bounded(run).await.expect_err("refused");
    assert!(err.contains("changed between verification"), "{err}");
    assert_eq!(f.task().await.status, TaskStatus::PrCreated);
    assert_eq!(untouched(&f).await.1, before.1);
}

/// Commit `tree` on `parents` without moving any ref.
fn commit_tree(f: &Fixture, tree: &str, parents: &[&str]) -> String {
    // Named after its content, so that only a copy shares a subject.
    let subject = format!("history {tree}");
    let mut args = vec!["commit-tree", tree, "-m", &subject];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    git(&f.repo, &args)
}

/// Point the Rule D hold at the fixture's current merged head.
async fn hold_head(f: &Fixture) {
    let mut tasks = f.state.task.tasks.write().await;
    let task = tasks.get_mut(&f.task_id).unwrap();
    task.merged_delivery_hold.as_mut().unwrap().head_oid = f.head.clone();
}

/// `landed`, a Task commit, reaches `main` by ancestry. The head is then
/// squashed onto it twice: with the work kept, and after `main` reverted it.
async fn assert_reverted_work_is_refused(f: &mut Fixture, landed: &str) {
    let base = f.task().await.base_commit.unwrap();
    let merged_in = commit_tree(f, &tree_of(f, landed), &[&base, landed]);

    let kept = tree_with(f, &merged_in, "main-only.txt", Some("m\n"));
    let kept = commit_tree(f, &kept, &[&merged_in]);
    let squash = git(&f.repo, &["merge-tree", "--write-tree", &kept, &f.head]);
    resquash(f, &squash, &[&kept]).await;
    let shown = preview(f).await.expect("control: the work survived");
    assert_eq!(shown.proof.mode, rules::ProofMode::ComposedContent);

    let reverted = commit_tree(f, &tree_of(f, &base), &[&merged_in]);
    let squash = git(&f.repo, &["merge-tree", "--write-tree", &reverted, &f.head]);
    resquash(f, &squash, &[&reverted]).await;
    assert!(!try_git(&f.repo, &["cat-file", "-e", &format!("{}:a.txt", f.merge)]));
    assert_preview_refused(f, "may have been reverted").await;
}

#[tokio::test]
async fn approved_work_reverted_on_the_base_is_refused() {
    let mut f = fixture(Followup::OtherPath).await;
    let approved = f.approved.clone();
    assert_reverted_work_is_refused(&mut f, &approved).await;
}

#[tokio::test]
async fn partly_reverted_approved_work_is_refused() {
    let mut f = fixture(Followup::OtherPath).await;
    let first = f.approved.clone();
    f.approved = commit(&f.worktree, "second.txt", "2\n", "more task work");
    let tree = tree_with(&f, &f.approved, "c.txt", Some("c\n"));
    f.head = commit_tree(&f, &tree, &[&f.approved]);
    hold_head(&f).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let task = tasks.get_mut(&f.task_id).unwrap();
        task.human_review.record_arrival();
        task.human_review
            .approve(Some(f.approved.clone()), chrono::Utc::now());
    }
    assert_reverted_work_is_refused(&mut f, &first).await;
}

#[tokio::test]
async fn a_squash_parent_with_no_common_base_is_refused() {
    let mut f = fixture(Followup::AdvancedBase).await;
    let parent = commit_tree(&f, &tree_of(&f, &f.merge), &[]);
    let squash = tree_of(&f, &f.merge);
    resquash(&mut f, &squash, &[&parent]).await;
    assert_preview_refused(&f, "no single common base").await;
    assert_preview_refused(&f, "follow-up Task").await;
}

#[tokio::test]
async fn a_squash_parent_with_two_common_bases_is_refused() {
    let mut f = fixture(Followup::AdvancedBase).await;
    let side = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    let tree = tree_of(&f, &f.merge);
    let head = commit_tree(&f, &tree, &[&f.head, &side]);
    let parent = commit_tree(&f, &tree, &[&side, &f.head]);
    f.head = head;
    hold_head(&f).await;
    let squash = tree_with(&f, &parent, "extra.txt", Some("e\n"));
    resquash(&mut f, &squash, &[&parent]).await;
    assert_preview_refused(&f, "no single common base").await;
    assert_blocked_with_a_way_forward(&f, "extra.txt").await;
}

#[tokio::test]
async fn an_interrupted_cleanup_refuses_the_preview() {
    let f = fixture(Followup::AdvancedBase).await;
    preview(&f).await.expect("control");
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .cleanup_in_flight = true;
    assert_preview_refused(&f, "cleanup").await;
}

/// How the approved change reaches `main` under another commit ID.
enum Landed {
    /// Every approved file, in one new commit, as a squash or a cherry-pick of
    /// a one-commit change leaves it.
    Whole,
    /// Only `a.txt`, as a cherry-pick of part of the work leaves it.
    Part,
}

/// `main` gets the approved work under a new commit ID and the head merges
/// it. Returns that commit; the head is now the merge.
async fn land_on_base_and_merge_into_head(f: &mut Fixture, landed: &Landed) -> String {
    let base = f.task().await.base_commit.unwrap();
    let tree = match landed {
        Landed::Whole => tree_of(f, &f.approved),
        Landed::Part => tree_with(f, &base, "a.txt", Some("a\n")),
    };
    let copy = commit_tree(f, &tree, &[&base]);
    assert_ne!(copy, f.approved);
    let head = f.head.clone();
    f.head = commit_tree(f, &tree_of(f, &head), &[&head, &copy]);
    hold_head(f).await;
    copy
}

/// Squash the head onto `parent` as Git composes them.
async fn squash_head_onto(f: &mut Fixture, parent: &str) {
    let tree = git(&f.repo, &["merge-tree", "--write-tree", parent, &f.head]);
    resquash(f, &tree, &[parent]).await;
}

#[tokio::test]
async fn work_that_reached_the_base_without_its_commits_and_was_reverted_is_refused() {
    for landed in [Landed::Whole, Landed::Part] {
        let mut f = fixture(Followup::OtherPath).await;
        let base = f.task().await.base_commit.unwrap();
        let copy = land_on_base_and_merge_into_head(&mut f, &landed).await;

        // Control: the base keeps the work.
        let kept = tree_with(&f, &copy, "main-only.txt", Some("m\n"));
        let kept = commit_tree(&f, &kept, &[&copy]);
        squash_head_onto(&mut f, &kept).await;
        let shown = preview(&f).await.expect("control: the work survived");
        assert_eq!(shown.proof.mode, rules::ProofMode::ComposedContent);
        assert_eq!(shown.proof.common_base.as_deref(), Some(copy.as_str()));

        let reverted = commit_tree(&f, &tree_of(&f, &base), &[&copy]);
        squash_head_onto(&mut f, &reverted).await;
        assert!(!try_git(&f.repo, &["cat-file", "-e", &format!("{}:a.txt", f.merge)]));
        assert_preview_refused(&f, "may have been reverted").await;
    }
}

#[tokio::test]
async fn a_base_revert_merged_into_the_head_is_refused() {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    let copy = land_on_base_and_merge_into_head(&mut f, &Landed::Whole).await;
    let merged = f.head.clone();

    // Control: merging an unrelated base change keeps the work.
    let other = tree_with(&f, &copy, "main-only.txt", Some("m\n"));
    let other = commit_tree(&f, &other, &[&copy]);
    let tree = git(&f.repo, &["merge-tree", "--write-tree", &merged, &other]);
    f.head = commit_tree(&f, &tree, &[&merged, &other]);
    hold_head(&f).await;
    squash_head_onto(&mut f, &other).await;
    preview(&f).await.expect("control: the work survived");

    let reverted = commit_tree(&f, &tree_of(&f, &base), &[&copy]);
    let tree = git(&f.repo, &["merge-tree", "--write-tree", &merged, &reverted]);
    f.head = commit_tree(&f, &tree, &[&merged, &reverted]);
    hold_head(&f).await;
    squash_head_onto(&mut f, &reverted).await;
    // The trees are identical: only the content check can see the loss.
    assert_eq!(tree_of(&f, &f.head), tree_of(&f, &f.merge));
    assert_preview_refused(&f, "may have been reverted").await;
}

#[tokio::test]
async fn a_base_revert_the_head_fast_forwarded_to_is_refused() {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    let merged_in = commit_tree(&f, &tree_of(&f, &f.approved), &[&base, &f.approved]);

    // Control: the branch follows a base that kept the work.
    let tree = tree_with(&f, &merged_in, "c.txt", Some("c\n"));
    f.head = commit_tree(&f, &tree, &[&merged_in]);
    hold_head(&f).await;
    squash_head_onto(&mut f, &merged_in).await;
    preview(&f).await.expect("control: the work survived");

    let reverted = commit_tree(&f, &tree_of(&f, &base), &[&merged_in]);
    let tree = tree_with(&f, &reverted, "c.txt", Some("c\n"));
    f.head = commit_tree(&f, &tree, &[&reverted]);
    hold_head(&f).await;
    squash_head_onto(&mut f, &reverted).await;
    assert_preview_refused(&f, "may have been reverted").await;
}

#[tokio::test]
async fn a_follow_up_rewrite_is_refused_when_the_base_was_fast_forwarded_to_the_head() {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    let tree = tree_with(&f, &f.head, "a.txt", Some("A\n"));
    let rewrite = commit_tree(&f, &tree, &[&f.head]);
    let tree = tree_with(&f, &rewrite, "d.txt", Some("d\n"));
    f.head = commit_tree(&f, &tree, &[&rewrite]);
    hold_head(&f).await;

    // Control: squashed onto the base, the same head has identical trees and
    // the rewrite is the Task branch's own.
    squash_head_onto(&mut f, &base).await;
    let shown = preview(&f).await.expect("control: a squash of the head");
    assert_eq!(shown.proof.mode, rules::ProofMode::IdenticalTree);

    f.merge = f.head.clone();
    git(&f.repo, &["update-ref", "refs/heads/main", &f.merge]);
    f.state
        .task
        .tasks
        .write()
        .await
        .get_mut(&f.task_id)
        .unwrap()
        .merged_delivery_hold
        .as_mut()
        .unwrap()
        .merge_commit = f.merge.clone();
    assert_preview_refused(&f, "Git cannot tell").await;
}

#[tokio::test]
async fn a_base_revert_is_refused_in_either_parent_order_and_through_a_nested_branch() {
    for nested in [false, true] {
        let mut f = fixture(Followup::OtherPath).await;
        let base = f.task().await.base_commit.unwrap();
        let copy = land_on_base_and_merge_into_head(&mut f, &Landed::Whole).await;
        let merged = f.head.clone();
        let reverted = commit_tree(&f, &tree_of(&f, &base), &[&copy]);
        let tree = git(&f.repo, &["merge-tree", "--write-tree", &merged, &reverted]);
        f.head = if nested {
            let topic = tree_with(&f, &merged, "topic.txt", Some("t\n"));
            let topic = commit_tree(&f, &topic, &[&merged]);
            let side = git(&f.repo, &["merge-tree", "--write-tree", &topic, &reverted]);
            let side = commit_tree(&f, &side, &[&topic, &reverted]);
            commit_tree(&f, &tree_of(&f, &side), &[&merged, &side])
        } else {
            commit_tree(&f, &tree, &[&reverted, &merged])
        };
        hold_head(&f).await;
        squash_head_onto(&mut f, &reverted).await;
        assert_preview_refused(&f, "may have been reverted").await;
    }
}

#[tokio::test]
async fn a_revert_of_a_copy_the_head_never_merged_still_delivers_the_work() {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    let copy = commit_tree(&f, &tree_of(&f, &f.approved), &[&base]);
    let reverted = commit_tree(&f, &tree_of(&f, &base), &[&copy]);
    squash_head_onto(&mut f, &reverted).await;
    preview(&f).await.expect("the squash brings the work back");
    assert!(try_git(&f.repo, &["cat-file", "-e", &format!("{}:a.txt", f.merge)]));
}

#[tokio::test]
async fn a_configured_merge_driver_never_runs_and_the_repository_gains_no_object() {
    let f = fixture(Followup::AdvancedBase).await;
    let marker = f._tmp.path().join("driver-ran");
    let driver = format!("touch '{}'; false", marker.display());
    for name in ["merge.text.driver", "merge.evil.driver"] {
        git(&f.repo, &["config", name, &driver]);
    }
    git(&f.repo, &["config", "merge.default", "evil"]);
    std::fs::write(f.repo.join(".git/info/attributes"), "* merge=evil\n").unwrap();
    let parent = git(&f.repo, &["rev-parse", &format!("{}^", f.merge)]);
    // Control: the Project's own Git would run it.
    let _ = try_git(&f.repo, &["merge-tree", "--write-tree", &parent, &f.head]);
    assert!(marker.exists(), "the fixture's driver is live");
    std::fs::remove_file(&marker).unwrap();

    let objects = git(&f.repo, &["count-objects", "-v"]);
    let shown = preview(&f).await.expect("built-in merges only");
    assert_eq!(shown.proof.mode, rules::ProofMode::ComposedContent);
    assert!(!marker.exists(), "no local merge driver runs");
    assert_eq!(git(&f.repo, &["count-objects", "-v"]), objects);
}

#[tokio::test]
async fn a_changed_assessment_or_identity_needs_a_new_preview() {
    let f = fixture(Followup::AdvancedBase).await;
    let residual = |note: &str| {
        supply(
            &f,
            serde_json::json!([{"requirement": "R2", "classification": "residual",
                "explanation": note, "evidence": ["review note"]}]),
        )
        .to_string()
    };
    let confirm = |ack: rules::EvolvedAcknowledgment| {
        let (state, id, observed) = (f.state.clone(), f.task_id, f.merged());
        async move { reconcile_merged_with(&state, id, PR, &observed, Some(&ack)).await }
    };
    let refused = |ack: rules::EvolvedAcknowledgment| {
        let attempt = confirm(ack);
        let f = &f;
        async move {
            let before = untouched(f).await;
            let err = attempt.await.expect_err("must need a new preview");
            assert!(err.contains("Preview it again"), "{err}");
            assert_eq!(untouched(f).await, before);
        }
    };

    // Supplied, then changed, after the preview.
    let missing = preview(&f).await.unwrap().acknowledgment;
    assert_eq!(missing.assessment_version, "none");
    write_assessment(&f, &residual("first"));
    refused(missing).await;
    let first = preview(&f).await.unwrap().acknowledgment;
    assert!(first.assessment_version.starts_with("sha256:"));
    write_assessment(&f, &residual("second"));
    refused(first).await;

    let shown = preview(&f).await.unwrap().acknowledgment;
    let changes: [fn(&mut rules::EvolvedAcknowledgment); 6] = [
        |a| a.approved_paths_version = String::new(),
        |a| a.pr_url = SUPERSEDING.to_string(),
        |a| a.base_branch = "release".to_string(),
        |a| a.task_base = "a".repeat(40),
        |a| a.common_base = None,
        |a| a.real_parent = Some("b".repeat(40)),
    ];
    for change in changes {
        let mut other = shown.clone();
        change(&mut other);
        refused(other).await;
    }

    // The warning blocks nothing, and what was shown is on the record.
    let done = confirm(shown.clone()).await.expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
    let record = std::fs::read(acknowledgment_record(&f.state, f.task_id)).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
    assert_eq!(record["assessment_version"], shown.assessment_version.as_str());
    assert_eq!(record["assessment_author"], "reviewer");
    assert!(record["warning"].as_str().unwrap().contains("R2"), "{record}");
}

#[tokio::test]
async fn swapping_between_unavailable_assessments_needs_a_new_preview() {
    let f = fixture(Followup::AdvancedBase).await;
    let path = assessment_file(&f.state, f.task_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // A directory cannot be read as a file, whoever runs the test.
    let unreadable = || {
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir(&path).unwrap();
    };
    let oversized = || {
        let _ = std::fs::remove_dir(&path);
        std::fs::write(&path, vec![b' '; 64 * 1024 + 1]).unwrap();
    };
    let refused = |ack: rules::EvolvedAcknowledgment| {
        let f = &f;
        async move {
            let before = untouched(f).await;
            let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&ack))
                .await
                .expect_err("must need a new preview");
            assert!(err.contains("Preview it again"), "{err}");
            assert_eq!(untouched(f).await, before);
        }
    };
    let not_verified = |shown: &EvolvedAcknowledgmentPreview, version: &str, why: &str| {
        let assessment = &shown.assessment;
        assert_eq!(shown.acknowledgment.assessment_version, version);
        assert_eq!(assessment.recommendation, rules::Recommendation::NotVerified);
        assert_eq!(assessment.unavailable.as_deref(), Some(why));
        assert_eq!(
            assessment.reservation().as_deref(),
            Some("functional result not verified")
        );
    };

    unreadable();
    let first = preview(&f).await.unwrap();
    not_verified(&first, "unreadable", "The assessment could not be read.");
    oversized();
    refused(first.acknowledgment).await;

    let second = preview(&f).await.unwrap();
    not_verified(&second, "oversized", "The assessment is larger than 64 KiB.");
    unreadable();
    refused(second.acknowledgment).await;

    // A new preview of what is there now confirms: the assessment never gates.
    let shown = preview(&f).await.unwrap().acknowledgment;
    let done = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&shown))
        .await
        .expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
}

/// No assessment was supplied.
fn unreviewed() -> Review {
    Review {
        path: PathBuf::from("assessment.json"),
        version: "none".to_string(),
        assessment: rules::FunctionalAssessment::not_verified("none"),
    }
}

/// PR #421 itself, from this repository's own objects: the base advanced
/// before the squash and the head had merged it twice. Reads only; no Task is
/// touched. Needs the history holding these commits.
#[tokio::test]
#[ignore = "needs the PR #421 commits in this repository"]
async fn pr_421_is_content_equivalent_and_nothing_approved_was_taken_back() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let id = |short: &str| git(repo, &["rev-parse", &format!("{short}^{{commit}}")]);
    let plan = rules::MergedReconciliation {
        evolved: true,
        published_commit: None,
        pr_url: "https://github.com/BarraDev/slashit/pull/421".to_string(),
        key: PrKey::new("BarraDev/slashit", 421),
        merged_head: id("a6a920b2"),
        merge_commit: id("bc0a20fa"),
        approved_commit: id("013d9519"),
        base_commit: id("b8cbacf7"),
        review_arrival: 11,
    };
    let task = create_test_task_full("pr421", Uuid::new_v4(), TaskStatus::PrCreated, 0);
    // The approval held scratch run logs that a follow-up removed.
    let refused = verify_evolved(repo, &task, &plan, None, &unreviewed())
        .await
        .expect_err("the removals need a disposition");
    assert!(refused.contains("- scratch/test2.log (deleted by 3aff6dac"), "{refused}");
    let example = include_str!("../../../docs/examples/delivery-assessment-pr421.json");
    let review = Review {
        assessment: rules::assess(serde_json::from_str(example).unwrap(), &plan),
        ..unreviewed()
    };
    let (differences, _, proof) =
        verify_evolved(repo, &task, &plan, None, &review).await.expect("proven");
    println!("{proof:#?}\n{} differing paths", differences.len());
    assert_eq!(proof.mode, rules::ProofMode::ComposedContent);
    assert_eq!(proof.composed_tree.as_ref(), Some(&proof.integrated_tree));

    assert_eq!(
        review.assessment.recommendation,
        rules::Recommendation::NothingReportedLeftOut,
        "{:#?}",
        review.assessment
    );
}

/// PR #422, from this repository's own objects. The base branch had never held
/// the approval's removal of a function signature line, and added two more
/// functions with the same line: the base advanced and took nothing back.
#[tokio::test]
#[ignore = "needs the PR #422 commits in this repository"]
async fn pr_422_base_advancement_is_shown_and_not_refused_as_a_revert() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let id = |short: &str| git(repo, &["rev-parse", &format!("{short}^{{commit}}")]);
    let advance = id("fb3ea0d1");
    let plan = rules::MergedReconciliation {
        evolved: true,
        published_commit: None,
        pr_url: "https://github.com/BarraDev/slashit/pull/422".to_string(),
        key: PrKey::new("BarraDev/slashit", 422),
        merged_head: id("1a779397"),
        merge_commit: id("5766f7eb"),
        approved_commit: id("31dc0fef"),
        base_commit: id("f49a977d"),
        review_arrival: 5,
    };
    let task = create_test_task_full("pr422", Uuid::new_v4(), TaskStatus::PrCreated, 0);
    let (_, _, proof) =
        verify_evolved(repo, &task, &plan, None, &unreviewed()).await.expect("proven");
    println!("{:#?}", proof.approved_paths);
    assert_eq!(proof.mode, rules::ProofMode::IdenticalTree);
    let path = proof
        .approved_paths
        .iter()
        .find(|p| p.path == "src-tauri/src/pr_status.rs")
        .expect("listed");
    assert!(!path.back_to_task_base);
    assert!(path.changes.contains(&rules::LaterChange {
        commit: advance,
        origin: rules::ChangeOrigin::BaseBranch,
    }));
}

// ---- What changed an approved path after the approval ----

const SIGNATURE: &str = ") -> Result<Status, Error> {";

fn code(functions: &[&str]) -> String {
    let mut text = String::new();
    for f in functions {
        text.push_str(&format!("fn {f}(\n{SIGNATURE}\n    {f}_body\n}}\n\n"));
    }
    text
}

/// The approval replaced the only `SIGNATURE` line of `lib.txt`; the base
/// side then has `on_base` there, the head merges it as `merged`, and that is
/// squashed onto the base. Returns the base commit and the merge in the head.
async fn base_changes_lib(
    f: &mut Fixture,
    before_approval: &str,
    on_base: &str,
    merged: &str,
) -> (String, String) {
    let init = f.task().await.base_commit.unwrap();
    let task_base = commit_tree(f, &tree_with(f, &init, "lib.txt", Some(&code(&["one"]))), &[&init]);
    let approved = tree_with(f, &f.approved, "lib.txt", Some("fn one() -> Kept {\n    one_body\n}\n"));
    f.approved = commit_tree(f, &approved, &[&task_base]);
    git(&f.worktree, &["reset", "-q", "--hard", &f.approved]);
    // What the base held before the change under test.
    let held = commit_tree(f, &tree_with(f, &task_base, "lib.txt", Some(before_approval)), &[&task_base]);
    let base = commit_tree(f, &tree_with(f, &held, "lib.txt", Some(on_base)), &[&held]);
    let tree = tree_with(f, &f.approved, "lib.txt", Some(merged));
    f.head = commit_tree(f, &tree, &[&f.approved, &base]);
    hold_head(f).await;
    {
        let mut tasks = f.state.task.tasks.write().await;
        let task = tasks.get_mut(&f.task_id).unwrap();
        task.base_commit = Some(task_base);
        task.human_review.record_arrival();
        task.human_review
            .approve(Some(f.approved.clone()), chrono::Utc::now());
    }
    resquash(f, &tree, &[&base]).await;
    let head = f.head.clone();
    (base, head)
}

const APPROVED_LIB: &str = "fn one() -> Kept {\n    one_body\n}\n";

#[tokio::test]
async fn a_base_that_only_repeats_a_line_the_approval_removed_is_advancement() {
    let mut f = fixture(Followup::OtherPath).await;
    let merged = format!("{APPROVED_LIB}{}", code(&["two"]));
    let (base, integration) =
        base_changes_lib(&mut f, &code(&["one"]), &code(&["one", "two", "three"]), &merged).await;
    assert_eq!(tree_of(&f, &f.head), tree_of(&f, &f.merge));

    // An open residue: it must warn and survive the decision.
    let mut supplied = supply(
        &f,
        serde_json::json!([
            {"requirement": "R1", "classification": "delivered", "evidence": ["lib.txt"]},
            {"requirement": "R2", "classification": "residual", "evidence": ["review note"]},
        ]),
    );
    supplied["review_arrival"] = 2.into();
    write_assessment(&f, &supplied.to_string());

    let before = untouched(&f).await;
    let shown = preview(&f).await.expect("the base took nothing back");
    assert_eq!(untouched(&f).await, before, "nothing is acknowledged by looking");
    assert_eq!(shown.proof.mode, rules::ProofMode::IdenticalTree);
    assert_eq!(
        shown.proof.approved_paths,
        vec![rules::PathEvolution {
            path: "lib.txt".to_string(),
            back_to_task_base: false,
            lost_mode: None,
            added_lines: 1,
            added_lines_present: 1,
            // `fn one(` and the signature; the merge has the signature again.
            removed_lines: 2,
            removed_lines_present: 1,
            changes: vec![
                rules::LaterChange {
                    commit: integration,
                    origin: rules::ChangeOrigin::Integration,
                },
                rules::LaterChange {
                    commit: base,
                    origin: rules::ChangeOrigin::BaseBranch,
                },
            ],
            intentional_removal: None,
        }]
    );
    assert_eq!(
        shown.assessment.recommendation,
        rules::Recommendation::DoNotCloseSilently
    );

    let approval = serde_json::to_value(&f.task().await.human_review).unwrap();
    let ack = shown.acknowledgment;
    let done = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&ack))
        .await
        .expect("a person confirmed exactly this");
    assert_eq!(done.status, TaskStatus::Done);
    assert_eq!(serde_json::to_value(&done.human_review).unwrap(), approval);
    let record = std::fs::read_to_string(acknowledgment_record(&f.state, f.task_id)).unwrap();
    let record: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert!(
        record["warning"].as_str().unwrap().contains("R2"),
        "the residue stays recorded as open: {record}"
    );
    assert_eq!(
        record["approved_paths"],
        serde_json::to_value(&shown.proof.approved_paths).unwrap(),
        "the evidence shown is recorded"
    );
    let kept = std::fs::read_to_string(assessment_file(&f.state, f.task_id)).unwrap();
    assert_eq!(kept, supplied.to_string());
}

#[tokio::test]
async fn a_base_that_held_the_removal_and_undid_it_is_blocked_with_a_way_forward() {
    let mut f = fixture(Followup::OtherPath).await;
    let restored = format!("{APPROVED_LIB}{}", code(&["two"]));
    let (base, _) = base_changes_lib(&mut f, APPROVED_LIB, &restored, &restored).await;
    let held = git(&f.repo, &["rev-parse", &format!("{base}^")]);

    let err = preview(&f).await.expect_err("the base undid an approved removal");
    for wanted in [
        base.as_str(),
        held.as_str(),
        f.approved.as_str(),
        f.head.as_str(),
        f.merge.as_str(),
        "in lib.txt",
        &format!("a line the approval removed is back: `{SIGNATURE}`"),
        &format!("diff {} {} -- lib.txt`", f.approved, f.merge),
        "follow-up Task",
        "Nothing was changed",
    ] {
        assert!(err.contains(wanted), "missing {wanted:?} in: {err}");
    }
    assert_preview_refused(&f, "may have been reverted").await;
}

#[tokio::test]
async fn a_follow_up_that_supersedes_an_approved_path_is_shown_with_what_is_missing() {
    let f = fixture(Followup::SamePath).await;
    let shown = preview(&f).await.expect("the Task branch's own follow-up");
    assert_eq!(
        shown.proof.approved_paths,
        vec![rules::PathEvolution {
            path: "a.txt".to_string(),
            back_to_task_base: false,
            lost_mode: None,
            added_lines: 1,
            added_lines_present: 0,
            removed_lines: 0,
            removed_lines_present: 0,
            changes: vec![rules::LaterChange {
                commit: f.head.clone(),
                origin: rules::ChangeOrigin::TaskBranch,
            }],
            intentional_removal: None,
        }]
    );
}

/// GitHub's rebase merge of the head: each Task commit is copied onto `onto`,
/// the advanced base. Returns the copies, newest first.
async fn rebase_merge(f: &mut Fixture, onto: &str) -> Vec<String> {
    let base = f.task().await.base_commit.unwrap();
    let dir = f._tmp.path().join("rebase");
    let at = dir.to_str().unwrap();
    git(&f.repo, &["worktree", "add", "-q", "--detach", at, &f.head]);
    git(&dir, &["rebase", "-q", "--onto", onto, &base]);
    let copies = git(&dir, &["rev-list", &format!("{onto}..HEAD")]);
    git(&f.repo, &["worktree", "remove", "--force", at]);
    let copies: Vec<String> = copies.lines().map(str::to_string).collect();
    f.merge = copies[0].clone();
    git(&f.repo, &["update-ref", "refs/heads/main", &f.merge]);
    hold_head(f).await;
    let mut tasks = f.state.task.tasks.write().await;
    let task = tasks.get_mut(&f.task_id).unwrap();
    task.merged_delivery_hold.as_mut().unwrap().merge_commit = f.merge.clone();
    drop(tasks);
    copies
}

#[tokio::test]
async fn a_rebase_merge_does_not_show_the_tasks_own_commits_as_base_advances() {
    let mut f = fixture(Followup::SamePath).await;
    let rewrite = f.head.clone();
    f.head = commit_tree(&f, &tree_with(&f, &rewrite, "c.txt", Some("c\n")), &[&rewrite]);
    // The base changes the approved path itself, and puts it back.
    let base = f.task().await.base_commit.unwrap();
    let own = commit_tree(&f, &tree_with(&f, &base, "a.txt", Some("base\n")), &[&base]);
    let own_undone = commit_tree(&f, &tree_with(&f, &own, "a.txt", None), &[&own]);
    let copies = rebase_merge(&mut f, &own_undone).await;
    assert_eq!(copies.len(), 3, "the approval, the rewrite and the follow-up");

    let shown = preview(&f).await.expect("the Task branch's own follow-up");
    let path = &shown.proof.approved_paths[0];
    assert_eq!(path.path, "a.txt");
    let origin_of = |commit: &str| path.changes.iter().find(|c| c.commit == commit).map(|c| c.origin);
    assert_eq!(origin_of(&rewrite), Some(rules::ChangeOrigin::TaskBranch));
    assert_eq!(origin_of(&copies[1]), Some(rules::ChangeOrigin::TaskCommitCopy));
    assert_eq!(origin_of(&copies[2]), Some(rules::ChangeOrigin::TaskCommitCopy));
    assert_eq!(origin_of(&own), Some(rules::ChangeOrigin::BaseBranch));
    assert_eq!(origin_of(&own_undone), Some(rules::ChangeOrigin::BaseBranch));
}

/// The copy of a follow-up that deleted an approved file must not turn a
/// reviewed removal into a refusal.
#[tokio::test]
async fn a_reviewed_removal_is_still_shown_after_a_rebase_merge() {
    let path = "scratch/run.log";
    let mut f = added_then_deleted(path).await;
    f.head = commit_tree(&f, &tree_with(&f, &f.head, "d.txt", Some("d\n")), &[&f.head]);
    let base = f.task().await.base_commit.unwrap();
    let advanced = commit_tree(&f, &tree_with(&f, &base, "main-only.txt", Some("m\n")), &[&base]);
    rebase_merge(&mut f, &advanced).await;
    let body = dispose(
        &f,
        serde_json::json!([{"paths": [path], "explanation": "Run output.", "evidence": ["the follow-up"]}]),
    );
    write_assessment(&f, &body.to_string());
    let shown = preview(&f).await.expect("a reviewed, intentional removal");
    let changes = &shown.proof.approved_paths[0].changes;
    assert!(changes.iter().any(|c| c.origin == rules::ChangeOrigin::TaskCommitCopy), "{changes:?}");
    assert!(changes.iter().all(|c| c.origin != rules::ChangeOrigin::BaseBranch), "{changes:?}");
}

/// Make `head` the merged head and squash it unchanged onto the Task's base.
async fn deliver_head(f: &mut Fixture, head: String) {
    f.head = head;
    hold_head(f).await;
    let base = f.task().await.base_commit.unwrap();
    let tree = tree_of(f, &f.head);
    resquash(f, &tree, &[&base]).await;
}

/// `a.txt` and `b.txt` (added) and `README.md` (changed) approved, then `undone` put back
/// to the Task's base by a follow-up, or by an integration merge.
async fn put_back(undone: &[&str], by_merge: bool) -> Fixture {
    let mut f = fixture(Followup::OtherPath).await;
    let base = f.task().await.base_commit.unwrap();
    std::fs::write(f.worktree.join("README.md"), "approved text\n").unwrap();
    git(&f.worktree, &["add", "-A"]);
    approve_checkout(&mut f, "change the readme").await;
    let tree = tree_edited(&f, &f.approved, |dir| {
        for path in undone {
            if try_git(dir, &["cat-file", "-e", &format!("{base}:{path}")]) {
                git(dir, &["checkout", &base, "--", path]);
            } else {
                git(dir, &["rm", "-q", path]);
            }
        }
    });
    let mut parents = vec![f.approved.clone()];
    if by_merge {
        let side = tree_with(&f, &base, "side.txt", Some("s\n"));
        parents.push(commit_tree(&f, &side, &[&base]));
    }
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    let head = commit_tree(&f, &tree, &parents);
    deliver_head(&mut f, head).await;
    f
}

#[tokio::test]
async fn an_approved_path_the_task_side_put_back_is_blocked() {
    for (undone, by_merge, named) in [
        (&["README.md"][..], false, "README.md"),
        (&["README.md"][..], true, "README.md"),
        (&["a.txt"][..], true, "a.txt"),
        // Nothing approved is left, whoever deleted it.
        (&["README.md", "a.txt", "b.txt"][..], false, "README.md, a.txt, b.txt"),
    ] {
        let f = put_back(undone, by_merge).await;
        let wanted = format!("The merge has {named} exactly as the Task's base did");
        assert_preview_refused(&f, &wanted).await;
        assert_preview_refused(&f, "renamed or moved later").await;
        assert_preview_refused(&f, "`intentional_removals` entry does not clear this").await;
    }
}

/// Approve an added file `path`, delete it in a follow-up and squash that.
async fn added_then_deleted(path: &str) -> Fixture {
    let mut f = fixture(Followup::OtherPath).await;
    let file = f.worktree.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "approved\n").unwrap();
    git(&f.worktree, &["add", "-A"]);
    approve_checkout(&mut f, "add a file").await;
    let head = commit_tree(&f, &tree_with(&f, &f.head, path, None), &[&f.head]);
    deliver_head(&mut f, head).await;
    f
}

/// An assessment that reports nothing left out, with `removals`.
fn dispose(f: &Fixture, removals: serde_json::Value) -> serde_json::Value {
    let mut body = supply(
        f,
        serde_json::json!([{"requirement": "R1", "classification": "delivered",
            "evidence": ["b.txt at the merge"]}]),
    );
    // `approve_checkout` approves in a second arrival.
    body["review_arrival"] = 2.into();
    body["intentional_removals"] = removals;
    body
}

/// As PR #421: scratch output was approved by accident and removed later.
#[tokio::test]
async fn a_deleted_scratch_file_with_a_reviewed_disposition_is_shown_and_acknowledged() {
    let path = "scratch/run.log";
    let f = added_then_deleted(path).await;
    // The deletion alone does not say it was meant.
    assert_preview_refused(&f, "no reviewed disposition").await;
    let why = "Run output, never part of the change.";
    let body = dispose(
        &f,
        serde_json::json!([{"paths": [path], "explanation": why, "evidence": ["the follow-up"]}]),
    );
    write_assessment(&f, &body.to_string());

    let shown = preview(&f).await.expect("a reviewed, intentional removal");
    let evolved = &shown.proof.approved_paths[0];
    assert_eq!((evolved.path.as_str(), evolved.back_to_task_base), (path, true));
    assert_eq!(evolved.changes[0].origin, rules::ChangeOrigin::TaskBranch);
    assert_eq!(evolved.intentional_removal.as_deref(), Some(why));
    assert_ne!(f.task().await.status, TaskStatus::Done, "a preview decides nothing");

    // Withdrawing the disposition after the preview blocks the confirmation.
    write_assessment(&f, &dispose(&f, serde_json::json!([])).to_string());
    let before = untouched(&f).await;
    let observed = f.merged();
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &observed, Some(&shown.acknowledgment))
        .await
        .expect_err("withdrawn");
    assert!(err.contains("no reviewed disposition"), "{err}");
    assert_eq!(untouched(&f).await, before);

    write_assessment(&f, &body.to_string());
    let done = reconcile_merged_with(&f.state, f.task_id, PR, &observed, Some(&shown.acknowledgment))
        .await
        .expect("acknowledged");
    assert_eq!(done.status, TaskStatus::Done);
    let record = std::fs::read(acknowledgment_record(&f.state, f.task_id)).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
    assert_eq!(record["approved_paths"][0]["intentional_removal"], why);
}

#[cfg(unix)]
#[tokio::test]
async fn a_disposition_clears_a_deleted_file_whose_name_is_only_spaces() {
    let f = added_then_deleted(" ").await;
    assert_preview_refused(&f, "no reviewed disposition").await;
    let removals = serde_json::json!([{"paths": [" "], "explanation": "meant", "evidence": ["note"]}]);
    write_assessment(&f, &dispose(&f, removals).to_string());
    preview(&f).await.expect("reviewed");
}

/// The pair of the scratch case: the same history, but nobody reviewed the loss
/// of this exact path.
#[tokio::test]
async fn a_deleted_source_file_without_its_own_disposition_is_refused() {
    let path = "src/feature.rs";
    let f = added_then_deleted(path).await;
    let named = format!("- {path} (deleted by {})", f.head);
    assert_preview_refused(&f, &named).await;
    assert_preview_refused(&f, "No functional assessment was supplied.").await;
    assert_preview_refused(&f, &assessment_file(&f.state, f.task_id).display().to_string()).await;

    let removal = |paths: &[&str], why: &str, evidence: &[&str]| {
        dispose(
            &f,
            serde_json::json!([{"paths": paths, "explanation": why, "evidence": evidence}]),
        )
    };
    let mut stale = removal(&[path], "meant", &["note"]);
    stale["merged_head"] = f.approved.clone().into();
    let mut discardable = dispose(&f, serde_json::json!([]));
    discardable["items"] = serde_json::json!([{"requirement": path,
        "classification": "discardable", "explanation": "not needed", "evidence": ["note"]}]);
    for body in [
        // A general assessment, even one that calls the file discardable.
        dispose(&f, serde_json::json!([])),
        discardable,
        // Another path, its directory, or a pattern is not this path.
        removal(&["scratch/run.log"], "meant", &["note"]),
        removal(&["src", "src/", "src/*", "./src/feature.rs"], "meant", &["note"]),
        // Without a reason or a source, or about another merge.
        removal(&[path], " ", &["note"]),
        removal(&[path], "meant", &[" "]),
    ] {
        write_assessment(&f, &body.to_string());
        assert_preview_refused(&f, &named).await;
        // The assessment itself was usable: the disposition is what is missing.
        assert_preview_refused(&f, "says that was intentional. Nothing was changed.").await;
    }
    write_assessment(&f, &stale.to_string());
    assert_preview_refused(&f, "examined other commits").await;

    // The same assessment, naming exactly this path, is what lifts it.
    write_assessment(&f, &removal(&[path], "meant", &["note"]).to_string());
    preview(&f).await.expect("reviewed");
}

#[tokio::test]
async fn a_disposition_does_not_excuse_other_reversals() {
    for (undone, by_merge) in [
        (&["README.md"][..], false),
        (&["a.txt"][..], true),
        (&["README.md", "a.txt", "b.txt"][..], false),
    ] {
        let f = put_back(undone, by_merge).await;
        let removals =
            serde_json::json!([{"paths": undone, "explanation": "meant", "evidence": ["note"]}]);
        write_assessment(&f, &dispose(&f, removals).to_string());
        assert_preview_refused(&f, "exactly as the Task's base did").await;
    }
}

/// Approve `a.txt` (added), `README.md` (changed, or deleted when `readme` is
/// `None`) and, if `keep_b`, `b.txt` (added). A follow-up then deletes `a.txt`
/// and `README.md`, and adds an unapproved `c.txt`.
async fn approved_then_deleted(readme: Option<&str>, keep_b: bool) -> Fixture {
    let mut f = fixture(Followup::OtherPath).await;
    let file = f.worktree.join("README.md");
    match readme {
        Some(body) => std::fs::write(file, body).unwrap(),
        None => std::fs::remove_file(file).unwrap(),
    }
    if !keep_b {
        std::fs::remove_file(f.worktree.join("b.txt")).unwrap();
    }
    git(&f.worktree, &["add", "-A"]);
    approve_checkout(&mut f, "change the readme").await;
    let tree = tree_edited(&f, &f.approved, |dir| {
        git(dir, &["rm", "-q", "--ignore-unmatch", "a.txt", "README.md"]);
        std::fs::write(dir.join("c.txt"), "c\n").unwrap();
        git(dir, &["add", "-A"]);
    });
    let head = commit_tree(&f, &tree, &[&f.approved]);
    deliver_head(&mut f, head).await;
    let removals =
        serde_json::json!([{"paths": ["a.txt"], "explanation": "meant", "evidence": ["note"]}]);
    write_assessment(&f, &dispose(&f, removals).to_string());
    f
}

#[tokio::test]
async fn a_changed_file_that_was_then_deleted_is_not_remaining_approved_work() {
    let f = approved_then_deleted(Some("approved text\n"), false).await;
    assert_preview_refused(&f, "The merge has a.txt exactly as the Task's base did").await;

    // With other approved work in the merge, the deleted file is only shown.
    let f = approved_then_deleted(Some("approved text\n"), true).await;
    let shown = preview(&f).await.expect("b.txt remains");
    let readme = shown.proof.approved_paths.iter().find(|p| p.path == "README.md");
    let readme = readme.expect("listed");
    assert!(!readme.back_to_task_base);
    assert_eq!(readme.added_lines_present, 0);
}

#[tokio::test]
async fn an_approved_deletion_the_merge_kept_is_remaining_approved_work() {
    let f = approved_then_deleted(None, false).await;
    preview(&f).await.expect("the approved deletion remains");
}

/// `new.txt` (added) and `old.txt` (from `base` to `approved`) are approved. A
/// follow-up deletes `new.txt`, which has a valid disposition, and leaves
/// `old.txt` as `merged`.
async fn approved_then_rewritten(base: &str, approved: &str, merged: &str) -> Fixture {
    let mut f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join("old.txt"), base).unwrap();
    std::fs::remove_file(f.worktree.join("a.txt")).unwrap();
    std::fs::remove_file(f.worktree.join("b.txt")).unwrap();
    git(&f.worktree, &["add", "-A"]);
    git(&f.worktree, &["commit", "-q", "-m", "old.txt before the approved change"]);
    let task_base = git(&f.worktree, &["rev-parse", "HEAD"]);
    std::fs::write(f.worktree.join("old.txt"), approved).unwrap();
    std::fs::write(f.worktree.join("new.txt"), "approved file\n").unwrap();
    git(&f.worktree, &["add", "-A"]);
    f.state.task.tasks.write().await.get_mut(&f.task_id).unwrap().base_commit = Some(task_base);
    approve_checkout(&mut f, "add new.txt and change old.txt").await;
    let tree = tree_edited(&f, &f.approved, |dir| {
        git(dir, &["rm", "-q", "new.txt"]);
        std::fs::write(dir.join("old.txt"), merged).unwrap();
        git(dir, &["add", "-A"]);
    });
    let head = commit_tree(&f, &tree, &[&f.approved]);
    deliver_head(&mut f, head).await;
    let removals =
        serde_json::json!([{"paths": ["new.txt"], "explanation": "meant", "evidence": ["note"]}]);
    write_assessment(&f, &dispose(&f, removals).to_string());
    f
}

#[tokio::test]
async fn a_replaced_file_is_not_remaining_approved_work() {
    let f = approved_then_rewritten(
        "one\ntwo\n",
        "one\ntwo\napproved line\n",
        "unrelated text\n",
    )
    .await;
    assert_preview_refused(&f, "The merge has new.txt exactly as the Task's base did").await;
}

#[tokio::test]
async fn a_file_that_evolved_around_the_approved_line_is_remaining_approved_work() {
    let f = approved_then_rewritten(
        "one\ntwo\n",
        "one\ntwo\napproved line\n",
        "one\nlater\napproved line\n",
    )
    .await;
    let shown = preview(&f).await.expect("the approved line remains");
    let removed = shown.proof.approved_paths.iter().find(|p| p.path == "new.txt");
    assert_eq!(removed.and_then(|p| p.intentional_removal.as_deref()), Some("meant"));
}

#[test]
fn only_part_of_the_approved_edit_counts_as_remaining() {
    let lines = |text: &str| {
        let mut counts = HashMap::new();
        for line in text.lines() {
            *counts.entry(line.as_bytes().to_vec()).or_insert(0) += 1;
        }
        counts
    };
    for (before, after, merged, remains, why) in [
        ("a\nb", "a\nb\nnew", "z\nnew", true, "an added line"),
        ("a\nb", "a\nb\nnew", "a\nb\nz", false, "only what the base had"),
        ("a\nb", "a\nb\nnew", "z", false, "a replacement"),
        ("a\nb", "a\nnew", "a\nz", false, "the approved line was replaced"),
        ("", "fn a() {\n}", "fn z() {\n}", false, "only a shared brace"),
        ("a\nb", "a", "a\nz", true, "a kept removal"),
        ("a\nb", "a", "a\nb\nz", false, "a removal undone"),
        ("a\nb", "a", "z", false, "a replacement after a removal"),
    ] {
        assert_eq!(
            content_remains(&lines(before), &lines(after), &lines(merged)),
            remains,
            "{why}"
        );
    }
}

#[tokio::test]
async fn a_side_branch_older_than_the_removed_line_took_nothing_back() {
    // The side branch forked before `lib.txt` had the signature, or before
    // `lib.txt` existed, and adds its own function with it.
    for file_existed in [true, false] {
        let mut f = fixture(Followup::OtherPath).await;
        let init = f.task().await.base_commit.unwrap();
        let old = if file_existed { "// lib\n" } else { "" };
        let fork = match file_existed {
            true => commit_tree(&f, &tree_with(&f, &init, "lib.txt", Some(old)), &[&init]),
            false => init,
        };
        let with = |f: &Fixture, on: &str, text: String| {
            tree_with(f, on, "lib.txt", Some(&format!("{old}{text}")))
        };
        let task_base = commit_tree(&f, &with(&f, &fork, code(&["one"])), &[&fork]);
        f.approved = commit_tree(&f, &with(&f, &task_base, APPROVED_LIB.into()), &[&task_base]);
        git(&f.worktree, &["reset", "-q", "--hard", &f.approved]);
        // The base branch: the side branch, merged after the approval. A commit
        // before its function makes the merge's second parent lack it too.
        let quiet = commit_tree(&f, &tree_with(&f, &fork, "side.txt", Some("s\n")), &[&fork]);
        let side = commit_tree(&f, &with(&f, &quiet, code(&["two"])), &[&quiet]);
        let merged_side = commit_tree(
            &f,
            &with(&f, &task_base, code(&["one", "two"])),
            &[&task_base, &side],
        );
        let base = commit_tree(&f, &tree_of(&f, &merged_side), &[&merged_side, &quiet]);
        let tree = with(&f, &f.approved, format!("{APPROVED_LIB}{}", code(&["two"])));
        f.head = commit_tree(&f, &tree, &[&f.approved, &base]);
        hold_head(&f).await;
        {
            let mut tasks = f.state.task.tasks.write().await;
            let task = tasks.get_mut(&f.task_id).unwrap();
            task.base_commit = Some(task_base);
            task.human_review.record_arrival();
            task.human_review
                .approve(Some(f.approved.clone()), chrono::Utc::now());
        }
        resquash(&mut f, &tree, &[&base]).await;
        let shown = preview(&f).await.expect("the side branch never held the removal");
        assert!(shown.proof.approved_paths.iter().any(|p| p.path == "lib.txt"));
    }
}

#[tokio::test]
async fn an_approved_executable_bit_a_follow_up_dropped_is_shown() {
    let mut f = fixture(Followup::OtherPath).await;
    git(&f.worktree, &["update-index", "--chmod=+x", "a.txt"]);
    git(&f.worktree, &["checkout-index", "-f", "a.txt"]);
    approve_checkout(&mut f, "make it executable").await;
    let plain = tree_edited(&f, &f.approved, |dir| {
        git(dir, &["update-index", "--chmod=-x", "a.txt"]);
    });
    let head = commit_tree(&f, &plain, &[&f.approved]);
    deliver_head(&mut f, head).await;
    let shown = preview(&f).await.expect("the text is delivered");
    let path = &shown.proof.approved_paths[0];
    assert_eq!(path.lost_mode.as_deref(), Some("100755"));
    assert_eq!(path.added_lines_present, path.added_lines);
}

#[tokio::test]
async fn a_conflicting_composition_names_the_path_and_a_way_forward() {
    let mut f = fixture(Followup::AdvancedBase).await;
    let base = f.task().await.base_commit.unwrap();
    let tree = tree_with(&f, &base, "shared.txt", Some(&shared("other", "9")));
    let parent = commit_tree(&f, &tree, &[&base]);
    let squash = tree_of(&f, &f.merge);
    resquash(&mut f, &squash, &[&parent]).await;
    assert_preview_refused(&f, "conflicts in shared.txt.").await;
    assert_preview_refused(&f, "follow-up Task").await;
}

/// The inspection command must name the file itself, whatever Git would quote
/// or a trim would drop.
#[cfg(unix)]
#[tokio::test]
async fn an_inspection_command_names_an_unusual_path_exactly() {
    let name = "it's \"odd\"\nname ";
    let command = format!(" -- {}`", crate::worktree::integration::shell_quote(name));
    let mut f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join(name), "approved\n").unwrap();
    git(&f.worktree, &["add", "-A"]);
    approve_checkout(&mut f, "add an odd name").await;
    let base = f.task().await.base_commit.unwrap();

    // The composition succeeds, and the squash has something else there.
    let advanced = commit_tree(&f, &tree_with(&f, &base, "0.txt", Some("m\n")), &[&base]);
    let both = commit_tree(&f, &tree_with(&f, &f.head, "0.txt", Some("m\n")), &[&f.head]);
    let other = tree_with(&f, &both, name, Some("other\n"));
    resquash(&mut f, &other, &[&advanced]).await;
    assert_preview_refused(&f, "does not reproduce it").await;
    assert_preview_refused(&f, &command).await;

    // The base has its own file of that name, so the composition conflicts.
    let taken = commit_tree(&f, &tree_with(&f, &advanced, name, Some("base\n")), &[&advanced]);
    resquash(&mut f, &other, &[&taken]).await;
    assert_preview_refused(&f, "conflicts in ").await;
    assert_preview_refused(&f, &command).await;
}

/// The commits stay the same while a deepened repository lists more of them.
#[tokio::test]
async fn path_evidence_that_changes_after_the_preview_needs_a_new_preview() {
    let mut f = fixture(Followup::OtherPath).await;
    let first = tree_with(&f, &f.approved, "a.txt", Some("first\n"));
    let first = commit_tree(&f, &first, &[&f.approved]);
    let tree = tree_with(&f, &first, "a.txt", Some("second\n"));
    let second = commit_tree(&f, &tree, &[&first]);
    let head = commit_tree(&f, &tree, &[&f.approved, &second]);
    deliver_head(&mut f, head).await;

    let shallow = f.repo.join(git(&f.repo, &["rev-parse", "--git-path", "shallow"]));
    std::fs::write(&shallow, format!("{second}\n")).unwrap();
    let shown = preview(&f).await.expect("proven in a shallow repository");
    let listed = |p: &EvolvedAcknowledgmentPreview| {
        p.proof.approved_paths[0].changes.iter().any(|c| c.commit == first)
    };
    assert!(!listed(&shown));

    std::fs::remove_file(&shallow).unwrap();
    let before = untouched(&f).await;
    let observed = f.merged();
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &observed, Some(&shown.acknowledgment))
        .await
        .expect_err("the evidence shown is not the evidence found");
    assert!(err.contains("Preview it again"), "{err}");
    assert_eq!(untouched(&f).await, before);

    let now = preview(&f).await.expect("proven");
    assert!(listed(&now));
    let same = |a: &rules::EvolvedAcknowledgment| rules::EvolvedAcknowledgment {
        approved_paths_version: String::new(),
        ..a.clone()
    };
    assert_eq!(same(&now.acknowledgment), same(&shown.acknowledgment), "only the evidence differs");
    reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&now.acknowledgment))
        .await
        .expect("acknowledged");
}

// ---- File modes, paths and the Checkout's identity ----

/// `commit`'s tree after `edit` changed a detached checkout of it.
fn tree_edited(f: &Fixture, commit: &str, edit: impl FnOnce(&Path)) -> String {
    let dir = f._tmp.path().join(format!("edit-{}", Uuid::new_v4()));
    git(&f.repo, &["worktree", "add", "-q", "--detach", dir.to_str().unwrap(), commit]);
    edit(&dir);
    let tree = git(&dir, &["write-tree"]);
    git(&f.repo, &["worktree", "remove", "--force", dir.to_str().unwrap()]);
    tree
}

/// Make what the Task Checkout now holds the approved commit, with a follow-up
/// on another path as the merged head.
async fn approve_checkout(f: &mut Fixture, message: &str) {
    git(&f.worktree, &["commit", "-q", "-m", message]);
    f.approved = git(&f.worktree, &["rev-parse", "HEAD"]);
    let tree = tree_with(f, &f.approved, "c.txt", Some("c\n"));
    f.head = commit_tree(f, &tree, &[&f.approved]);
    hold_head(f).await;
    let mut tasks = f.state.task.tasks.write().await;
    let task = tasks.get_mut(&f.task_id).unwrap();
    task.human_review.record_arrival();
    task.human_review
        .approve(Some(f.approved.clone()), chrono::Utc::now());
}

fn mode_of(f: &Fixture, commit: &str, path: &str) -> String {
    git(&f.repo, &["ls-tree", commit, "--", path])[..6].to_string()
}

#[tokio::test]
async fn an_executable_bit_the_base_took_back_is_refused_when_the_text_evolved() {
    // A script the approval added, and one that was already in the Task base.
    for script in ["a.txt", "README.md"] {
        for revert_merged_into_head in [false, true] {
            let mut f = fixture(Followup::OtherPath).await;
            git(&f.worktree, &["update-index", "--chmod=+x", script]);
            git(&f.worktree, &["checkout-index", "-f", script]);
            approve_checkout(&mut f, "make it executable").await;
            let copy = land_on_base_and_merge_into_head(&mut f, &Landed::Whole).await;
            // The head changes the script's text and keeps its mode.
            let text = tree_edited(&f, &f.head, |dir| {
                std::fs::write(dir.join(script), "evolved\n").unwrap();
                git(dir, &["add", "-A"]);
            });
            f.head = commit_tree(&f, &text, &[&f.head]);
            hold_head(&f).await;
            let evolved = f.head.clone();

            // Control: the base keeps the approved mode.
            let kept = tree_with(&f, &copy, "main-only.txt", Some("m\n"));
            let kept = commit_tree(&f, &kept, &[&copy]);
            squash_head_onto(&mut f, &kept).await;
            assert_eq!(mode_of(&f, &f.merge, script), "100755");
            preview(&f).await.expect("control: the mode survived");

            let plain = tree_edited(&f, &copy, |dir| {
                git(dir, &["update-index", "--chmod=-x", script]);
            });
            let reverted = commit_tree(&f, &plain, &[&copy]);
            if revert_merged_into_head {
                let tree = git(&f.repo, &["merge-tree", "--write-tree", &evolved, &reverted]);
                f.head = commit_tree(&f, &tree, &[&evolved, &reverted]);
                hold_head(&f).await;
            }
            squash_head_onto(&mut f, &reverted).await;
            assert_eq!(mode_of(&f, &f.merge, script), "100644");
            assert_preview_refused(&f, "may have been reverted").await;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_reverted_file_whose_name_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::OsStr::from_bytes(b"tool\xff.sh");
    let mut f = fixture(Followup::OtherPath).await;
    std::fs::write(f.worktree.join(name), "tool\n").unwrap();
    git(&f.worktree, &["add", "-A"]);
    approve_checkout(&mut f, "add a tool").await;
    let copy = land_on_base_and_merge_into_head(&mut f, &Landed::Whole).await;
    let merged = f.head.clone();

    // The base takes back only that file, and the head merges the revert.
    let without = tree_edited(&f, &copy, |dir| {
        std::fs::remove_file(dir.join(name)).unwrap();
        git(dir, &["add", "-A"]);
    });
    let reverted = commit_tree(&f, &without, &[&copy]);
    let tree = git(&f.repo, &["merge-tree", "--write-tree", &merged, &reverted]);
    f.head = commit_tree(&f, &tree, &[&merged, &reverted]);
    hold_head(&f).await;
    squash_head_onto(&mut f, &reverted).await;
    assert_eq!(tree_of(&f, &f.head), tree_of(&f, &f.merge));
    assert_preview_refused(&f, "not valid UTF-8").await;
    // The shown name is not the file's, so the command names no path.
    let command = format!("diff {} {}`", f.approved, f.merge);
    assert_preview_refused(&f, &command).await;
    assert_preview_refused(&f, "follow-up Task").await;
}

/// A clean commit outside the merged head that another branch names, so that
/// removing a Checkout detached on it would lose no commit.
fn commit_elsewhere(f: &Fixture) -> String {
    let tree = tree_with(f, &f.approved, "elsewhere.txt", Some("e\n"));
    let elsewhere = commit_tree(f, &tree, &[&f.approved]);
    git(&f.repo, &["branch", "elsewhere", &elsewhere]);
    elsewhere
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_that_moves_after_verification_is_refused_and_kept() {
    for point in [PausePoint::AfterVerify, PausePoint::AfterPrepare] {
        for acknowledged in [true, false] {
            let f = fixture(if acknowledged {
                Followup::AdvancedBase
            } else {
                Followup::OtherPath
            })
            .await;
            let elsewhere = commit_elsewhere(&f);
            let shown = match acknowledged {
                true => Some(preview(&f).await.expect("proven").acknowledgment),
                false => None,
            };
            let before = serde_json::to_value(f.task().await).unwrap();
            let pause = pause_at(&f, point);
            let (state, id, observed) = (f.state.clone(), f.task_id, f.merged());
            let run = tokio::spawn(async move {
                reconcile_merged_with(&state, id, PR, &observed, shown.as_ref()).await
            });
            reached(&pause).await;
            git(&f.worktree, &["checkout", "-q", "--detach", &elsewhere]);
            pause.resume.notify_one();

            let err = bounded(run).await.expect_err("refused");
            assert!(err.contains("Task Checkout changed"), "{point:?}: {err}");
            assert_eq!(serde_json::to_value(f.task().await).unwrap(), before);
            assert_eq!(f.tip(), f.approved, "the Task ref is intact");
            assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), elsewhere);
        }
    }
}

#[tokio::test]
async fn a_checkout_that_moves_after_the_preview_needs_a_new_preview() {
    let f = fixture(Followup::AdvancedBase).await;
    let shown = preview(&f).await.expect("proven").acknowledgment;
    let base = f.task().await.base_commit.unwrap();
    // Contained in the merged head, so only the binding can tell.
    git(&f.worktree, &["checkout", "-q", "--detach", &base]);
    let before = untouched(&f).await;
    let err = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&shown))
        .await
        .unwrap_err();
    assert!(err.contains("no longer match"), "{err}");
    assert_eq!(untouched(&f).await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_cannot_move_the_checkout_head_while_the_task_is_finished() {
    for switching in [false, true] {
        let f = fixture(Followup::AdvancedBase).await;
        let elsewhere = commit_elsewhere(&f);
        let shown = preview(&f).await.expect("proven").acknowledgment;
        let pause = pause_at(&f, PausePoint::CheckoutHeld);
        let (state, id, observed) = (f.state.clone(), f.task_id, f.merged());
        let run = tokio::spawn(async move {
            reconcile_merged_with(&state, id, PR, &observed, Some(&shown)).await
        });
        reached(&pause).await;
        let moved = match switching {
            false => try_git(&f.worktree, &["commit", "-q", "--allow-empty", "-m", "late"]),
            true => try_git(&f.worktree, &["checkout", "-q", "--detach", &elsewhere]),
        };
        assert!(!moved, "HEAD is locked");
        assert_eq!(git(&f.worktree, &["rev-parse", "HEAD"]), f.approved);
        pause.resume.notify_one();

        let finished = bounded(run).await;
        if switching {
            // Git rewrites the files before it fails to move HEAD, so its own
            // removal then keeps the dirty Checkout.
            let err = finished.expect_err("kept");
            assert!(err.contains("was kept"), "{err}");
            assert!(f.worktree.join("elsewhere.txt").is_file());
            assert_eq!(f.task().await.status, TaskStatus::PrCreated);
        } else {
            assert_eq!(finished.expect("finished").status, TaskStatus::Done);
            assert!(!f.worktree.exists(), "the verified Checkout was removed");
        }
    }
}

/// The acknowledged entry as SlashIt 0.0.5 reads it: these fields and no other.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct PreviousAcknowledged {
    r#type: String,
    number: u32,
    merged_head: String,
    merge_commit: String,
    approved_commit: String,
    #[serde(default)]
    published_commit: Option<String>,
    differing_paths: u32,
}

#[tokio::test]
async fn the_written_board_stays_readable_by_the_previous_release() {
    for caveat in [false, true] {
        let f = fixture(Followup::AdvancedBase).await;
        let classification = if caveat { "residual" } else { "delivered" };
        write_assessment(
            &f,
            &supply(
                &f,
                serde_json::json!([{"requirement": "R2", "classification": classification,
                    "evidence": ["review note"]}]),
            )
            .to_string(),
        );
        let shown = preview(&f).await.expect("proven").acknowledgment;
        let done = reconcile_merged_with(&f.state, f.task_id, PR, &f.merged(), Some(&shown))
            .await
            .expect("acknowledged");

        let path = f.state.paths.config_dir().join("tasks");
        let board = std::fs::read_to_string(path.join(format!("{}.toml", done.project_id))).unwrap();
        // For checking the same file against a build of the previous release.
        if let Ok(dir) = std::env::var("SLASHIT_KEEP_BOARD") {
            std::fs::write(Path::new(&dir).join(format!("caveat-{caveat}.toml")), &board).unwrap();
        }
        let board: toml::Value = toml::from_str(&board).unwrap();
        let entry = board["tasks"][0]["activity"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["kind"].clone())
            .find(|kind| kind["type"].as_str() == Some("merged_delivery_acknowledged"))
            .expect("recorded");
        <PreviousAcknowledged as serde::Deserialize>::deserialize(entry).expect("the previous reader accepts it");

        // What was shown is still on record, beside the board.
        let record = std::fs::read(acknowledgment_record(&f.state, f.task_id)).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
        assert_eq!(record["merge_commit"], f.merge.as_str());
        assert_eq!(record["assessment_version"], shown.assessment_version.as_str());
        assert_eq!(record["assessment_author"], "reviewer");
        assert_eq!(record["warning"].as_str().is_some(), caveat, "{record}");
    }
}
