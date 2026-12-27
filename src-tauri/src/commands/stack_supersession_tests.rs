// SPDX-License-Identifier: MPL-2.0
//! Stack supersession against real repositories: exact identities, unique-work
//! refusal, interruption, durable-write failure, lock release, immutable
//! archive references, and the restack's re-verification.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::*;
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
    parent_wt: PathBuf,
    child_wt: PathBuf,
    parent_id: Uuid,
    child_id: Uuid,
    replacement_id: Uuid,
    replacement_branch: String,
    parent_branch: String,
    child_branch: String,
    parent_tip: String,
    child_tip: String,
    merge: String,
}

/// main `M0`; the landed parent's branch `r2` (`r.txt`); the parent Task's
/// branch on `r2` (`p.txt`); the child on the parent (`c.txt`). `main` then
/// takes everything as one squash `M1` (the merged pull request #457).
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
    commit(&repo, "README.md", "base\n", "init");
    let replacement_id = Uuid::new_v4();
    let replacement_branch = crate::worktree::WorktreeManager::branch_for_task(replacement_id);
    git(&repo, &["checkout", "-q", "-b", &replacement_branch]);
    let r1 = commit(&repo, "r.txt", "r\n", "r2 work");
    git(&repo, &["checkout", "-q", "main"]);

    let (parent_id, child_id) = (Uuid::new_v4(), Uuid::new_v4());
    let parent_branch = crate::worktree::WorktreeManager::branch_for_task(parent_id);
    let child_branch = crate::worktree::WorktreeManager::branch_for_task(child_id);
    let parent_wt = tmp.path().join("parent-checkout");
    let child_wt = tmp.path().join("child-checkout");
    git(&repo, &["worktree", "add", "-q", "-b", &parent_branch, parent_wt.to_str().unwrap(), &r1]);
    let parent_tip = commit(&parent_wt, "p.txt", "p\n", "parent work");
    git(&repo, &["worktree", "add", "-q", "-b", &child_branch, child_wt.to_str().unwrap(), &parent_tip]);
    let child_tip = commit(&child_wt, "c.txt", "c\n", "child work");

    for (f, b) in [("r.txt", "r\n"), ("p.txt", "p\n"), ("c.txt", "c\n")] {
        std::fs::write(repo.join(f), b).unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "PR 457 (squash)"]);
    let merge = git(&repo, &["rev-parse", "HEAD"]);
    let origin = tmp.path().join("origin.git");
    git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &merge]);
    git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);

    let (repository_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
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
            name: "stack".to_string(),
            repository_id: Some(repository_id),
            scope: crate::domain::project::ProjectScope::Standalone,
            state_location: crate::config::paths::StateLocation::External,
            base: Some(crate::domain::project::ProjectBase::LocalBranch { branch: "main".into() }),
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
    let mut parent = create_test_task_full("parent", project_id, TaskStatus::HumanReview, 0);
    parent.id = parent_id;
    parent.branch_name = Some(parent_branch.clone());
    parent.worktree_path = Some(parent_wt.to_str().unwrap().into());
    parent.base_commit = Some(r1.clone());
    parent.branch_origin = Some(BranchOrigin::Stacked { parent_branch: replacement_branch.clone() });
    let mut child = create_test_task_full("child", project_id, TaskStatus::HumanReview, 0);
    child.id = child_id;
    child.branch_name = Some(child_branch.clone());
    child.worktree_path = Some(child_wt.to_str().unwrap().into());
    child.base_commit = Some(parent_tip.clone());
    child.branch_origin = Some(BranchOrigin::Stacked { parent_branch: parent_branch.clone() });
    // PR #457 is the replacement Task's own pull request: head is its branch.
    let mut replacement = create_test_task_full("replacement", project_id, TaskStatus::Done, 0);
    replacement.id = replacement_id;
    replacement.branch_name = Some(replacement_branch.clone());
    replacement.pr_url = Some("https://github.com/org/repo/pull/457".into());
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.insert(parent_id, parent.clone());
        tasks.insert(child_id, child.clone());
        tasks.insert(replacement_id, replacement.clone());
    }
    state.storage.save_project_tasks(project_id, &[parent, child, replacement]).expect("seed board");
    PR_LOOKUP.with(|l| *l.borrow_mut() = Some(Ok(merge.clone())));
    REPO_SLUG.with(|l| *l.borrow_mut() = Some(Ok("org/repo".to_string())));
    CRASH_AFTER.with(|c| c.set(None));
    PR_ASKED.with(|a| a.borrow_mut().clear());
    Fixture { _tmp: tmp, state, repo, parent_wt, child_wt, parent_id, child_id, replacement_id, replacement_branch, parent_branch, child_branch, parent_tip, child_tip, merge }
}

impl Fixture {
    fn expected(&self) -> Expected {
        Expected {
            parent_task: self.parent_id,
            replacement_task: self.replacement_id,
            parent_tip: self.parent_tip.clone(),
            child_tip: self.child_tip.clone(),
            pr_number: 457,
            merge_commit: self.merge.clone(),
            target_branch: "main".into(),
        }
    }
    async fn child(&self) -> Task {
        self.state.task.tasks.read().await[&self.child_id].clone()
    }
    fn refs(&self) -> String {
        git(&self.repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
    }
    async fn refuse(&self, wanted: &str) {
        let (task, refs) = (self.child().await, self.refs());
        let err = apply(&self.state, self.child_id, &self.expected()).await.expect_err("must refuse");
        assert!(err.contains(wanted), "{err}");
        assert_eq!(serde_json::to_value(self.child().await).unwrap(), serde_json::to_value(task).unwrap());
        assert_eq!(self.refs(), refs);
        // Lock released: both Tasks can be leased again.
        self.state.task_lifecycle_locks.acquire(self.child_id).await.unwrap();
        self.state.task_lifecycle_locks.acquire(self.parent_id).await.unwrap();
    }
    async fn verified(&self) -> Vec<(Uuid, String)> {
        let tip = git(&self.repo, &["rev-parse", &format!("refs/heads/{}", self.parent_branch)]);
        verified_superseded_children(&self.state, &self.repo, self.parent_id, &self.parent_branch, &tip, &self.merge)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.branch.clone()))
            .collect()
    }
}

#[tokio::test]
async fn success_archives_both_tips_and_changes_nothing_else() {
    let f = fixture().await;
    let before = f.child().await;
    let p = preview(&f.state, f.child_id, f.parent_id, f.replacement_id, 457, None).await.unwrap();
    assert_eq!(p.state, PreviewState::Ready, "{:?}", p.refusals);
    assert_eq!(p.covered_paths, vec!["c.txt"]);
    assert!(f.verified().await.is_empty(), "no record yet: still blocks");

    let out = apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    assert!(!out.already_done);
    // The head asked of GitHub is the replacement Task's branch, base main.
    PR_ASKED.with(|a| {
        assert!(a.borrow().iter().all(|q| *q == (457, f.replacement_branch.clone(), "main".to_string())));
        assert!(!a.borrow().is_empty());
    });
    let rec = f.child().await.stack_supersession.unwrap();
    assert_eq!(rec.phase, StackSupersessionPhase::Superseded);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.parent_ref]), f.parent_tip);
    assert_eq!(git(&f.repo, &["rev-parse", &rec.child_ref]), f.child_tip);
    let after = f.child().await;
    assert_eq!(after.status, TaskStatus::HumanReview);
    assert_eq!(after.branch_name, before.branch_name);
    assert_eq!(after.branch_origin, before.branch_origin);
    assert_eq!(after.human_review, before.human_review);
    assert!(after.pr_url.is_none());
    assert_eq!(f.verified().await, vec![(f.child_id, f.child_branch.clone())]);
    assert!(f.child_wt.is_dir() && f.parent_wt.is_dir());

    let again = apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    assert!(again.already_done);
    assert_eq!(again.supersession.id, rec.id);
}

/// Preview reads the child checkout's status. Rewriting a tracked file with
/// its own bytes leaves the index's stat data stale, which is when an
/// unguarded `git status` refreshes and rewrites the index; Preview must
/// leave the index byte-for-byte as it was.
#[tokio::test]
async fn preview_does_not_rewrite_the_checkout_index() {
    let f = fixture().await;
    // Same bytes, but an mtime far from the index's own: the stat data is
    // stale without any same-second race that Git might treat differently.
    let child_file = f.child_wt.join("c.txt");
    let file = std::fs::OpenOptions::new().write(true).open(&child_file).unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000)).unwrap();
    drop(file);
    let index = f.child_wt.join(git(&f.child_wt, &["rev-parse", "--git-path", "index"]));
    let before = std::fs::read(&index).unwrap();
    let p = preview(&f.state, f.child_id, f.parent_id, f.replacement_id, 457, None).await.unwrap();
    assert_eq!(p.state, PreviewState::Ready, "{:?}", p.refusals);
    assert_eq!(std::fs::read(&index).unwrap(), before, "Preview rewrote the child checkout's index");
}

#[tokio::test]
async fn unique_child_work_is_refused_before_any_mutation() {
    let f = fixture().await;
    commit(&f.child_wt, "c.txt", "c changed after the squash\n", "unique");
    let mut e = f.expected();
    e.child_tip = git(&f.child_wt, &["rev-parse", "HEAD"]);
    let (task, refs) = (f.child().await, f.refs());
    let err = apply(&f.state, f.child_id, &e).await.unwrap_err();
    assert!(err.contains("c.txt") && err.contains("does not hold"), "{err}");
    assert_eq!(f.refs(), refs);
    assert_eq!(serde_json::to_value(f.child().await).unwrap(), serde_json::to_value(task).unwrap());
}

#[tokio::test]
async fn moved_identities_are_refused() {
    let f = fixture().await;
    let mut e = f.expected();
    e.child_tip = f.parent_tip.clone();
    let err = apply(&f.state, f.child_id, &e).await.unwrap_err();
    assert!(err.contains("changed since the preview"), "{err}");
    let mut e = f.expected();
    e.merge_commit = f.child_tip.clone();
    assert!(apply(&f.state, f.child_id, &e).await.unwrap_err().contains("changed since the preview"));
    let mut e = f.expected();
    e.parent_tip = f.child_tip.clone();
    assert!(apply(&f.state, f.child_id, &e).await.is_err());
    assert!(f.child().await.stack_supersession.is_none());
}

#[tokio::test]
async fn dirty_or_unrelated_checkouts_are_refused() {
    let f = fixture().await;
    std::fs::write(f.child_wt.join("dirty.txt"), "x").unwrap();
    f.refuse("uncommitted changes").await;
    std::fs::remove_file(f.child_wt.join("dirty.txt")).unwrap();
    std::fs::write(f.parent_wt.join("dirty.txt"), "x").unwrap();
    f.refuse("uncommitted changes").await;
}

#[tokio::test]
async fn an_unmerged_pull_request_or_unintegrated_merge_is_refused() {
    let f = fixture().await;
    PR_LOOKUP.with(|l| *l.borrow_mut() = Some(Err("state OPEN".into())));
    f.refuse("not verified merged").await;
    PR_LOOKUP.with(|l| *l.borrow_mut() = Some(Ok(f.child_tip.clone())));
    let mut e = f.expected();
    e.merge_commit = f.child_tip.clone();
    let err = apply(&f.state, f.child_id, &e).await.unwrap_err();
    assert!(err.contains("not integrated"), "{err}");
}

#[tokio::test]
async fn a_child_with_its_own_pull_request_or_another_dependent_is_refused() {
    let f = fixture().await;
    let id = f.child_id;
    let apply_change = |s: &mut HashMap<Uuid, Task>| s.get_mut(&id).unwrap().pr_url = Some("https://example.test/pull/9".into());
    crate::lifecycle::record(&f.state.task.tasks, &f.state.storage, id, &apply_change).await.unwrap();
    f.refuse("own pull request").await;
}

#[tokio::test]
async fn interruption_after_intent_and_after_refs_resumes() {
    for stage in [Stage::AfterIntent, Stage::AfterRefs] {
        let f = fixture().await;
        CRASH_AFTER.with(|c| c.set(Some(stage)));
        assert!(apply(&f.state, f.child_id, &f.expected()).await.unwrap_err().contains("injected"));
        CRASH_AFTER.with(|c| c.set(None));
        let rec = f.child().await.stack_supersession.unwrap();
        assert_eq!(rec.phase, StackSupersessionPhase::Intent);
        assert!(f.verified().await.is_empty(), "an unfinished record never unblocks");
        // The lease is released after the crash.
        drop(f.state.task_lifecycle_locks.acquire(f.child_id).await.unwrap());
        let out = apply(&f.state, f.child_id, &f.expected()).await.unwrap();
        assert!(out.resumed);
        assert_eq!(out.supersession.id, rec.id);
        assert_eq!(f.verified().await.len(), 1);
    }
}

#[tokio::test]
async fn an_unconfirmable_board_writes_nothing_to_git() {
    use slashit_durable_fs::{fault, Stage as FsStage};
    let f = fixture().await;
    let refs = f.refs();
    {
        let _fault = fault::fail_every(FsStage::SyncDirectory, std::io::ErrorKind::Unsupported);
        let err = apply(&f.state, f.child_id, &f.expected()).await.unwrap_err();
        assert!(err.contains("could not be synchronized"), "{err}");
        // The record is visible, so the message must not claim nothing was recorded.
        assert!(err.contains("intent is recorded") && !err.contains("not recorded"), "{err}");
        assert_eq!(f.refs(), refs);
        let err = apply(&f.state, f.child_id, &f.expected()).await.unwrap_err();
        assert!(err.contains("durable"), "{err}");
        assert_eq!(f.refs(), refs);
        assert!(f.verified().await.is_empty());
    }
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    assert_eq!(f.verified().await.len(), 1);
}

#[tokio::test]
async fn archive_references_are_never_moved() {
    let f = fixture().await;
    CRASH_AFTER.with(|c| c.set(Some(Stage::AfterIntent)));
    let _ = apply(&f.state, f.child_id, &f.expected()).await;
    CRASH_AFTER.with(|c| c.set(None));
    let rec = f.child().await.stack_supersession.unwrap();
    // Something else already holds the child's reference at another commit.
    git(&f.repo, &["update-ref", &rec.child_ref, &f.parent_tip]);
    let err = apply(&f.state, f.child_id, &f.expected()).await.unwrap_err();
    assert!(err.contains("already holds"), "{err}");
    assert_eq!(git(&f.repo, &["rev-parse", &rec.child_ref]), f.parent_tip);
    assert!(f.verified().await.is_empty());
}

#[tokio::test]
async fn the_restack_reverifies_and_a_changed_child_blocks_again() {
    let f = fixture().await;
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    assert_eq!(f.verified().await.len(), 1);

    // The child gains work after the disposition: it no longer matches.
    commit(&f.child_wt, "c.txt", "newer\n", "later work");
    assert!(f.verified().await.is_empty());
    git(&f.child_wt, &["reset", "-q", "--hard", &f.child_tip]);
    assert_eq!(f.verified().await.len(), 1);

    // A dirty child Checkout blocks.
    std::fs::write(f.child_wt.join("dirty.txt"), "x").unwrap();
    assert!(f.verified().await.is_empty());
    std::fs::remove_file(f.child_wt.join("dirty.txt")).unwrap();

    // A moved archive reference blocks.
    let rec = f.child().await.stack_supersession.unwrap();
    git(&f.repo, &["update-ref", &rec.parent_ref, &f.child_tip]);
    assert!(f.verified().await.is_empty());
    git(&f.repo, &["update-ref", &rec.parent_ref, &f.parent_tip]);

    // A merge commit that is not on the restack's target blocks.
    let tip = f.parent_tip.clone();
    let unrelated = f.parent_tip.clone();
    let none = verified_superseded_children(&f.state, &f.repo, f.parent_id, &f.parent_branch, &tip, &unrelated)
        .await
        .unwrap();
    assert!(none.is_empty());

    // A parent that moved is a different identity.
    let none = verified_superseded_children(&f.state, &f.repo, f.parent_id, &f.parent_branch, &f.child_tip, &f.merge)
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn the_replacement_must_own_the_pull_request_in_this_repository() {
    let f = fixture().await;
    let id = f.replacement_id;
    // Another pull request number.
    crate::lifecycle::record(&f.state.task.tasks, &f.state.storage, id, &|s: &mut HashMap<Uuid, Task>| {
        s.get_mut(&id).unwrap().pr_url = Some("https://github.com/org/repo/pull/12".into())
    })
    .await
    .unwrap();
    f.refuse("does not record pull request #457").await;
    // A replacement on another branch than the one the parent is stacked on.
    crate::lifecycle::record(&f.state.task.tasks, &f.state.storage, id, &|s: &mut HashMap<Uuid, Task>| {
        let t = s.get_mut(&id).unwrap();
        t.pr_url = Some("https://github.com/org/repo/pull/457".into());
        t.branch_name = Some("task-other".into());
    })
    .await
    .unwrap();
    f.refuse("not recorded as stacked on the replacement's branch").await;
}

#[tokio::test]
async fn a_separate_downstream_task_stacked_on_the_child_is_refused() {
    let f = fixture().await;
    let project_id = f.child().await.project_id;
    let mut downstream = create_test_task_full("downstream", project_id, TaskStatus::Backlog, 0);
    downstream.branch_name = Some(crate::worktree::WorktreeManager::branch_for_task(downstream.id));
    downstream.branch_origin = Some(BranchOrigin::Stacked { parent_branch: f.child_branch.clone() });
    let did = downstream.id;
    f.state.task.tasks.write().await.insert(did, downstream);
    let parent_before = f.state.task.tasks.read().await[&f.parent_id].clone();
    f.refuse("so it would be stranded").await;
    assert_eq!(
        serde_json::to_value(&f.state.task.tasks.read().await[&f.parent_id]).unwrap(),
        serde_json::to_value(parent_before).unwrap()
    );
    assert!(f.child_wt.is_dir() && f.parent_wt.is_dir());
}

/// A path that a lossy conversion or a glob would confuse with another is
/// compared literally and byte for byte. Unix only: the fixture names files
/// with raw non-UTF-8 bytes, which `OsStr` can express only on Unix.
#[cfg(unix)]
#[tokio::test]
async fn coverage_compares_literal_byte_exact_paths() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "main"]);
    let base = commit(repo, "README.md", "base\n", "init");
    let name = |b: &[u8]| repo.join(std::ffi::OsStr::from_bytes(b));
    for (n, body) in [(&b"\xff1"[..], "X"), (&b"\xfe1"[..], "X"), (&b"a*b"[..], "G"), (&b"[ab]"[..], "G"), (&b":colon"[..], "C")] {
        std::fs::write(name(n), body).unwrap();
    }
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "tip"]);
    let tip = git(repo, &["rev-parse", "HEAD"]);
    // The merge commit holds the same content for all but `\xfe1` (another
    // byte that a lossy conversion would render like `\xff1`) and `[ab]`.
    git(repo, &["checkout", "-q", "-b", "merged", &base]);
    for (n, body) in [(&b"\xff1"[..], "X"), (&b"\xfe1"[..], "DIFFERENT"), (&b"a*b"[..], "G"), (&b"[ab]"[..], "OTHER"), (&b"ab"[..], "G"), (&b":colon"[..], "C")] {
        std::fs::write(name(n), body).unwrap();
    }
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "merge"]);
    let merge = git(repo, &["rev-parse", "HEAD"]);
    let (covered, unique) = uncovered_paths(repo, &base, &tip, &merge).await.unwrap();
    assert_eq!(covered.len(), 3, "{covered:?}");
    assert_eq!(unique.len(), 2, "{unique:?}");
    assert!(unique.iter().any(|p| p == "[ab]") && covered.iter().any(|p| p == "a*b"));
    assert!(covered.iter().any(|p| p == ":colon"), "{covered:?}");
}

/// While the parent's rewrite runs, the child it verified stays leased and
/// reserved: nothing else can take it.
#[tokio::test]
async fn a_verified_child_is_held_through_the_rewrite() {
    let f = fixture().await;
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    let tip = git(&f.repo, &["rev-parse", &format!("refs/heads/{}", f.parent_branch)]);
    let held = verified_superseded_children(&f.state, &f.repo, f.parent_id, &f.parent_branch, &tip, &f.merge)
        .await
        .unwrap();
    assert_eq!(held.len(), 1);
    assert!(f.state.task_lifecycle_locks.try_acquire(f.child_id).await.is_none());
    // A second look while it is held does not wait and does not count it.
    let again = verified_superseded_children(&f.state, &f.repo, f.parent_id, &f.parent_branch, &tip, &f.merge)
        .await
        .unwrap();
    assert!(again.is_empty());
    drop(held);
    assert!(f.state.task_lifecycle_locks.try_acquire(f.child_id).await.is_some());
    assert_eq!(f.verified().await.len(), 1);
}

/// A record whose durability cannot be confirmed never unblocks the restack.
#[tokio::test]
async fn an_unconfirmable_record_does_not_unblock_the_restack() {
    use slashit_durable_fs::{fault, Stage as FsStage};
    let f = fixture().await;
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    let _fault = fault::fail_every(FsStage::SyncDirectory, std::io::ErrorKind::Unsupported);
    assert!(f.verified().await.is_empty());
    assert!(f.state.task_lifecycle_locks.try_acquire(f.child_id).await.is_some());
}

#[tokio::test]
async fn a_parent_already_on_origin_is_refused() {
    let f = fixture().await;
    git(&f.repo, &["push", "-q", "origin", &format!("refs/heads/{0}:refs/heads/{0}", f.parent_branch)]);
    f.refuse("already on origin").await;
}

#[tokio::test]
async fn tasks_of_another_repository_do_not_block_or_count() {
    let f = fixture().await;
    let (other_project, other_repository) = (Uuid::new_v4(), Uuid::new_v4());
    {
        let mut projects = f.state.project.projects.write().await;
        let mut p = projects[&f.child().await.project_id].clone();
        p.id = other_project;
        p.repository_id = Some(other_repository);
        projects.insert(other_project, p);
    }
    // Same branch names and a stacked dependent, but in another repository.
    let mut same_name = create_test_task_full("same name", other_project, TaskStatus::Backlog, 0);
    same_name.branch_name = Some(f.child_branch.clone());
    let mut dependent = create_test_task_full("dependent", other_project, TaskStatus::Backlog, 0);
    dependent.branch_name = Some("task-elsewhere".into());
    dependent.branch_origin = Some(BranchOrigin::Stacked { parent_branch: f.child_branch.clone() });
    {
        let mut tasks = f.state.task.tasks.write().await;
        tasks.insert(same_name.id, same_name);
        tasks.insert(dependent.id, dependent);
    }
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
}

/// The replacement's recorded pull request must be in this repository: a
/// foreign repository's pull request with the same number and branch is refused.
#[tokio::test]
async fn a_foreign_repository_replacement_is_refused() {
    let f = fixture().await;
    let id = f.replacement_id;
    crate::lifecycle::record(&f.state.task.tasks, &f.state.storage, id, &|s: &mut HashMap<Uuid, Task>| {
        s.get_mut(&id).unwrap().pr_url = Some("https://github.com/other/repo/pull/457".into())
    })
    .await
    .unwrap();
    f.refuse("not in this repository").await;
    REPO_SLUG.with(|l| *l.borrow_mut() = Some(Err("gh unavailable".into())));
    f.refuse("could not be confirmed").await;
}

struct IpcApp(crate::AppState);

impl crate::ipc::server::AppAccess for IpcApp {
    fn state(&self) -> &crate::AppState {
        &self.0
    }

    fn shows_requests_to_a_person(&self) -> bool {
        false
    }
}

/// A local agent on the control channel can only look. Recording the
/// disposition needs the Human's confirmation in the desktop app, so the wire
/// has no apply verb, and the confirmed path still works afterwards.
#[tokio::test]
async fn ipc_cannot_record_the_disposition_but_the_confirmed_path_still_does() {
    let f = fixture().await;
    let mut ctx = crate::test_helpers::ipc_test_context(f.state.paths.clone());
    ctx.tasks = f.state.task.tasks.clone();
    ctx.projects = f.state.project.projects.clone();
    ctx.repositories = f.state.repository.repositories.clone();
    ctx.storage = f.state.storage.clone();
    ctx.worktree_manager = f.state.worktree_manager.clone();
    ctx.task_lifecycle_locks = f.state.task_lifecycle_locks.clone();
    ctx.executor = f.state.executor.clone();
    ctx.app = Some(std::sync::Arc::new(IpcApp(f.state.clone())));
    let peer = crate::ipc::server::PeerContext {
        endpoint: slashit_ipc::Endpoint::Unix { path: PathBuf::from("/test/stack-supersession.sock") },
        os_verified: true,
    };

    // The apply request a forging agent would send does not decode.
    let forged = serde_json::json!({
        "cmd": "apply_stack_supersession",
        "task_id": f.child_id.to_string(),
        "parent_task": f.parent_id.to_string(),
        "replacement_task": f.replacement_id.to_string(),
        "parent_tip": f.parent_tip,
        "child_tip": f.child_tip,
        "pr_number": 457,
        "merge_commit": f.merge,
        "target_branch": "main",
    });
    assert!(serde_json::from_value::<slashit_ipc::IpcRequest>(forged).is_err());

    // The read-only preview is still served, and writes nothing.
    let refs_before = f.refs();
    let preview = crate::ipc::handlers::dispatch(
        slashit_ipc::IpcRequest::PreviewStackSupersession {
            task_id: f.child_id.to_string(),
            parent_task: f.parent_id.to_string(),
            replacement_task: f.replacement_id.to_string(),
            pr_number: 457,
            target_branch: None,
        },
        &ctx,
        &peer,
    )
    .await
    .response;
    assert!(preview.ok, "{:?}", preview.error);
    assert!(f.child().await.stack_supersession.is_none());
    assert_eq!(f.refs(), refs_before);
    assert!(f.verified().await.is_empty());

    // The Human-confirmed path records it.
    apply(&f.state, f.child_id, &f.expected()).await.unwrap();
    let rec = f.child().await.stack_supersession.unwrap();
    assert_eq!(rec.phase, StackSupersessionPhase::Superseded);
}
