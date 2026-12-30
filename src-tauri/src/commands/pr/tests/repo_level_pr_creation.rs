use super::*;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

// PATH is process-global; serialize the tests in this module that
// mutate it for the fake `gh` on the one shared
// `crate::test_helpers::PATH_LOCK` -- the same lock
// `queue::executor`'s review-lifecycle tests use for their fake
// `claude`, for the same reason. A private, module-local lock here
// would not serialize against that module's own PATH mutations
// under default parallel `cargo test`; see `test_helpers::PATH_LOCK`'s
// doc comment for the corrective-pass evidence that this actually
// raced.
//
// Unix-only: the mock `gh` is a `#!/bin/sh` script made executable
// via `PermissionsExt`, which has no Windows equivalent.
#[cfg(unix)]
use crate::test_helpers::PATH_LOCK;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn jj(dir: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("jj")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run jj");
    assert!(
        output.status.success(),
        "jj {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A bare "remote" plus a checkout with one commit on `main`, already
/// pushed -- no network, just a second local repository standing in
/// for GitHub's copy.
struct RepoFixture {
    _tmp: tempfile::TempDir,
    remote: PathBuf,
    checkout: PathBuf,
}

impl RepoFixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let remote = tmp.path().join("remote.git");
        let checkout = tmp.path().join("checkout");
        git(
            tmp.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        git(
            tmp.path(),
            &["init", "-q", "-b", "main", checkout.to_str().unwrap()],
        );
        git(
            &checkout,
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        );
        git(
            &checkout,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&checkout, &["push", "-q", "-u", "origin", "main"]);
        RepoFixture {
            _tmp: tmp,
            remote,
            checkout,
        }
    }

    /// Create `branch` off `main` with a real commit, without checking
    /// it out, then leave the checkout itself on an unrelated branch
    /// with dirty tracked and untracked changes -- the exact shape of a
    /// `Done` task's repository sitting next to whatever the user has
    /// open.
    fn seed_task_branch_and_dirty_unrelated_checkout(&self, branch: &str) -> String {
        git(&self.checkout, &["checkout", "-q", "-b", branch]);
        std::fs::write(self.checkout.join("taskfile.txt"), "task work").unwrap();
        git(&self.checkout, &["add", "taskfile.txt"]);
        git(&self.checkout, &["commit", "-q", "-m", "task commit"]);
        let task_sha = git(&self.checkout, &["rev-parse", branch]);

        git(&self.checkout, &["checkout", "-q", "main"]);
        git(
            &self.checkout,
            &["checkout", "-q", "-b", "unrelated-branch"],
        );
        std::fs::write(self.checkout.join("tracked.txt"), "orig").unwrap();
        git(&self.checkout, &["add", "tracked.txt"]);
        git(&self.checkout, &["commit", "-q", "-m", "tracked base"]);
        std::fs::write(self.checkout.join("tracked.txt"), "dirty tracked change").unwrap();
        std::fs::write(self.checkout.join("dirty.txt"), "untracked dirty").unwrap();

        task_sha
    }

    fn colocate_jj(&self) {
        jj(&self.checkout, &["git", "init", "--colocate"]);
    }

    fn checked_out_branch(&self) -> String {
        git(&self.checkout, &["rev-parse", "--abbrev-ref", "HEAD"])
    }

    fn dirty_status(&self) -> String {
        git(&self.checkout, &["status", "--short"])
    }

    fn remote_has_branch(&self, branch: &str) -> Option<String> {
        let out = StdCommand::new("git")
            .args([
                "--git-dir",
                self.remote.to_str().unwrap(),
                "for-each-ref",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .expect("for-each-ref");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .map(|s| s.to_string())
    }

    fn worktree_count(&self) -> usize {
        git(&self.checkout, &["worktree", "list"]).lines().count()
    }
}

/// A refusing gate is consulted once and stops the push before git sends
/// anything: the remote branch stays absent.
#[tokio::test]
async fn a_push_gate_refusal_publishes_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let consulted = AtomicUsize::new(0);
    let gate = || -> Result<(), String> {
        consulted.fetch_add(1, Ordering::SeqCst);
        Err("the task was changed while this pull request was being prepared".to_string())
    };

    let err = push_branch_pinned_gated(
        repo.checkout.to_str().unwrap(),
        "task-branch",
        Some(&task_sha),
        &gate,
    )
    .await
    .expect_err("a refusing gate must stop the push");

    assert!(
        err.contains("was changed while this pull request was being prepared"),
        "{err}"
    );
    assert_eq!(
        consulted.load(Ordering::SeqCst),
        1,
        "the gate is consulted exactly once"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing reached the remote"
    );
}

/// The gate runs after the branch was read and before git sends anything:
/// when it is consulted the remote has not received the branch yet, and a
/// passing gate lets the pinned commit through.
#[tokio::test]
async fn the_push_gate_runs_after_preparation_and_before_git_sends_anything() {
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let remote_seen_by_gate = std::sync::Mutex::new(None);
    let gate = || -> Result<(), String> {
        *remote_seen_by_gate.lock().unwrap() = Some(repo.remote_has_branch("task-branch"));
        Ok(())
    };

    push_branch_pinned_gated(
        repo.checkout.to_str().unwrap(),
        "task-branch",
        Some(&task_sha),
        &gate,
    )
    .await
    .expect("a passing gate lets the push proceed");

    assert_eq!(
        remote_seen_by_gate.lock().unwrap().take(),
        Some(None),
        "the remote had no task branch when the gate ran"
    );
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "the remote receives exactly the pinned commit"
    );
}

/// A branch that is no longer at the pinned commit is refused during
/// preparation, so the gate is never consulted.
#[tokio::test]
async fn a_branch_that_moved_off_the_pinned_commit_never_reaches_the_gate() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let repo = RepoFixture::new();
    let _task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let main_sha = git(&repo.checkout, &["rev-parse", "main"]);
    let consulted = AtomicUsize::new(0);
    let gate = || -> Result<(), String> {
        consulted.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };

    let err = push_branch_pinned_gated(
        repo.checkout.to_str().unwrap(),
        "task-branch",
        Some(&main_sha),
        &gate,
    )
    .await
    .expect_err("a branch that is not at the pinned commit must not be pushed");

    assert!(err.contains("changed since you approved it"), "{err}");
    assert_eq!(
        consulted.load(Ordering::SeqCst),
        0,
        "the gate is never reached"
    );
    assert!(
        repo.remote_has_branch("task-branch").is_none(),
        "nothing reached the remote"
    );
}

/// An owed push publishes the fix commit it names. A commit above it, which
/// no plan approved, stays on the local branch.
#[tokio::test]
async fn an_owed_push_publishes_the_fix_commit_and_not_the_tip_above_it() {
    let repo = RepoFixture::new();
    let dir = repo.checkout.to_str().unwrap().to_string();
    git(&repo.checkout, &["checkout", "-q", "-b", "task-branch"]);
    std::fs::write(repo.checkout.join("fix.txt"), "fix").unwrap();
    git(&repo.checkout, &["add", "fix.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "fix"]);
    let fix = git(&repo.checkout, &["rev-parse", "HEAD"]);
    std::fs::write(repo.checkout.join("extra.txt"), "not approved").unwrap();
    git(&repo.checkout, &["add", "extra.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "agent commit"]);
    let tip = git(&repo.checkout, &["rev-parse", "HEAD"]);

    let pushed = push_commit_gated(&dir, "task-branch", &fix, None, &|| Ok(()))
        .await
        .expect("the owed fix commit is pushed");
    assert_eq!(pushed, "task-branch");
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(fix.as_str())
    );
    assert_eq!(
        git(&repo.checkout, &["rev-parse", "task-branch"]),
        tip,
        "the commit above it stays local"
    );
}

/// Phase 5 (plain git): `push_branch` pushes only the named branch, run
/// from the repository root with an unrelated branch checked out and
/// dirty.
#[tokio::test]
async fn push_branch_targets_only_the_named_branch_git() {
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let before_branch = repo.checked_out_branch();
    let before_dirty = repo.dirty_status();

    let pushed = push_branch(repo.checkout.to_str().unwrap(), "task-branch")
        .await
        .expect("push must succeed");

    assert_eq!(pushed, "task-branch");
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "the remote must receive exactly the task's own commit"
    );
    assert!(
        repo.remote_has_branch("unrelated-branch").is_none(),
        "the branch the user happened to have checked out must never be pushed"
    );
    assert_eq!(
        repo.checked_out_branch(),
        before_branch,
        "pushing a named branch must not touch what the user has checked out"
    );
    assert_eq!(
        repo.dirty_status(),
        before_dirty,
        "pushing a named branch must not touch the user's dirty working tree"
    );
    assert_eq!(
        repo.worktree_count(),
        1,
        "no worktree may be created merely to push"
    );
}

/// Same proof for the jj-colocated path. `jj git export` snapshots the
/// working copy by default (nearly every jj command does), so without
/// `--ignore-working-copy` pushing a task's branch from the repository
/// root would fold the user's own dirty state into their own current
/// change. The push also records the branch's upstream, as it does
/// without jj.
#[tokio::test]
async fn push_branch_targets_only_the_named_branch_jj_without_snapshotting_the_dirty_primary_checkout(
) {
    let repo = RepoFixture::new();
    repo.colocate_jj();
    git(&repo.checkout, &["checkout", "-q", "-b", "task-branch"]);
    std::fs::write(repo.checkout.join("taskfile.txt"), "task work").unwrap();
    git(&repo.checkout, &["add", "taskfile.txt"]);
    git(&repo.checkout, &["commit", "-q", "-m", "task commit"]);
    let task_sha = git(&repo.checkout, &["rev-parse", "task-branch"]);
    git(&repo.checkout, &["checkout", "-q", "main"]);
    jj(&repo.checkout, &["--ignore-working-copy", "git", "import"]);

    std::fs::write(repo.checkout.join("jjdirty.txt"), "dirty untracked").unwrap();
    let before_at = jj(
        &repo.checkout,
        &[
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );

    let pushed = push_branch(repo.checkout.to_str().unwrap(), "task-branch")
        .await
        .expect("push must succeed");

    assert_eq!(pushed, "task-branch");
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str())
    );

    let after_at = jj(
        &repo.checkout,
        &[
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    assert_eq!(
        before_at, after_at,
        "pushing the task's bookmark must not snapshot -- and thereby mutate -- \
                 the user's own current jj change"
    );
    assert_eq!(
        std::fs::read_to_string(repo.checkout.join("jjdirty.txt")).unwrap(),
        "dirty untracked",
        "the dirty file must still be exactly what the user left, not folded into a commit"
    );
    assert_eq!(
        git(&repo.checkout, &["config", "branch.task-branch.remote"]),
        "origin"
    );
    assert_eq!(
        git(&repo.checkout, &["config", "branch.task-branch.merge"]),
        "refs/heads/task-branch"
    );
}

/// A jj repository pushes with `git push` alone. `jj git push
/// --bookmark exact:<b>` exits 0 and pushes nothing when the bookmark
/// does not exist ("No matching bookmarks"), so the push must fail
/// the way `git push` does, and a task whose branch is gone is never
/// reported as pushed. The error is git's own: this path no longer
/// tries `jj git push --allow-new` first, an argument jj rejects,
/// whose failure used to lead every such error.
#[tokio::test]
async fn push_branch_fails_for_a_missing_branch_in_a_jj_repository() {
    let repo = RepoFixture::new();
    repo.colocate_jj();

    let err = push_branch(repo.checkout.to_str().unwrap(), "task-gone")
        .await
        .expect_err("a branch that does not exist must not push");

    assert!(
        err.starts_with("git push failed:"),
        "unexpected error: {err}"
    );
    assert!(!err.contains("jj:"), "no jj push may be attempted: {err}");
    assert!(repo.remote_has_branch("task-gone").is_none());
}

/// The commit `refs/heads/<branch>` names in the bare repository
/// `remote`, if it has that branch at all.
fn remote_branch_sha(remote: &Path, branch: &str) -> Option<String> {
    let out = StdCommand::new("git")
        .args([
            "--git-dir",
            remote.to_str().unwrap(),
            "for-each-ref",
            "--format=%(objectname)",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("for-each-ref");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(str::to_string)
}

/// jj with a fixed identity, for the commits these tests make with jj.
fn jj_as_test_user(dir: &Path, args: &[&str]) -> String {
    let mut all = vec![
        "--config",
        "user.name=Test",
        "--config",
        "user.email=test@example.com",
    ];
    all.extend_from_slice(args);
    jj(dir, &all)
}

/// A jj repository that is not colocated: the workspace has no `.git`,
/// and the Git repository backing it lives in `.jj/repo/store/git`,
/// which `git` cannot discover from the workspace. One task commit
/// under the bookmark `branch`, and a bare `origin`.
struct NonColocatedJj {
    _tmp: tempfile::TempDir,
    remote: PathBuf,
    workspace: PathBuf,
    task_sha: String,
}

impl NonColocatedJj {
    fn new(branch: &str) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let remote = tmp.path().join("remote.git");
        let workspace = tmp.path().join("workspace");
        git(
            tmp.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        jj(
            tmp.path(),
            &["git", "init", "--no-colocate", workspace.to_str().unwrap()],
        );
        jj(
            &workspace,
            &["git", "remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(workspace.join("taskfile.txt"), "task work").unwrap();
        jj_as_test_user(&workspace, &["commit", "-m", "task commit"]);
        jj(&workspace, &["bookmark", "create", branch, "-r", "@-"]);
        let task_sha = jj(
            &workspace,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-T",
                "commit_id",
                "-r",
                &jj_exact_bookmark_revset(branch),
            ],
        );
        assert!(
            !workspace.join(".git").exists(),
            "the fixture must not be colocated"
        );
        NonColocatedJj {
            _tmp: tmp,
            remote,
            workspace,
            task_sha,
        }
    }

    fn git_dir(&self) -> PathBuf {
        self.workspace.join(".jj/repo/store/git")
    }

    fn dir(&self) -> &str {
        self.workspace.to_str().unwrap()
    }
}

/// A jj workspace created with `jj git init --git-repo <path>` on a
/// separate Git repository, bare or not: Git cannot discover that
/// repository from the workspace either. Returns the remote, the
/// workspace, the backing Git directory and the task commit.
fn external_backend_jj(
    tmp: &Path,
    bare: bool,
    branch: &str,
) -> (PathBuf, PathBuf, PathBuf, String) {
    let remote = tmp.join("remote.git");
    let workspace = tmp.join("workspace");
    git(tmp, &["init", "-q", "--bare", remote.to_str().unwrap()]);
    let git_dir = if bare {
        let git_dir = tmp.join("backing.git");
        git(
            tmp,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                git_dir.to_str().unwrap(),
            ],
        );
        git_dir
    } else {
        let repo = tmp.join("backing");
        git(tmp, &["init", "-q", "-b", "main", repo.to_str().unwrap()]);
        repo.join(".git")
    };
    let git_dir_arg = format!("--git-dir={}", git_dir.display());
    git(
        tmp,
        &[
            &git_dir_arg,
            "remote",
            "add",
            "origin",
            remote.to_str().unwrap(),
        ],
    );
    jj(
        tmp,
        &[
            "git",
            "init",
            "--git-repo",
            git_dir.to_str().unwrap(),
            workspace.to_str().unwrap(),
        ],
    );
    std::fs::write(workspace.join("taskfile.txt"), "task work").unwrap();
    jj_as_test_user(&workspace, &["commit", "-m", "task commit"]);
    jj(&workspace, &["bookmark", "create", branch, "-r", "@-"]);
    let task_sha = jj(
        &workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            &jj_exact_bookmark_revset(branch),
        ],
    );
    (remote, workspace, git_dir, task_sha)
}

async fn assert_external_backend_pushes(bare: bool) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (remote, workspace, git_dir, task_sha) =
        external_backend_jj(tmp.path(), bare, "task-branch");

    push_branch(workspace.to_str().unwrap(), "task-branch")
        .await
        .expect("push must succeed");

    assert_eq!(
        remote_branch_sha(&remote, "task-branch").as_deref(),
        Some(task_sha.as_str())
    );
    let git_dir_arg = format!("--git-dir={}", git_dir.display());
    assert_eq!(
        git(
            tmp.path(),
            &[&git_dir_arg, "config", "branch.task-branch.remote"]
        ),
        "origin"
    );
}

#[tokio::test]
async fn push_branch_pushes_a_jj_workspace_on_an_external_git_repository() {
    assert_external_backend_pushes(false).await;
}

#[tokio::test]
async fn push_branch_pushes_a_jj_workspace_on_an_external_bare_git_repository() {
    assert_external_backend_pushes(true).await;
}

/// A plain Git repository -- or a task worktree -- that happens to sit
/// inside an unrelated jj workspace. `jj root` succeeds there through
/// the outer `.jj`, and `jj git root` names the outer repository, but
/// Git discovers the inner one, and that is the repository whose
/// branch is pushed, to its own `origin`.
#[tokio::test]
async fn push_branch_pushes_a_git_repository_nested_in_an_unrelated_jj_workspace() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outer_remote = tmp.path().join("outer-remote.git");
    let inner_remote = tmp.path().join("inner-remote.git");
    let outer = tmp.path().join("outer");
    let inner = outer.join("inner");
    git(
        tmp.path(),
        &["init", "-q", "--bare", outer_remote.to_str().unwrap()],
    );
    git(
        tmp.path(),
        &["init", "-q", "--bare", inner_remote.to_str().unwrap()],
    );
    jj(
        tmp.path(),
        &["git", "init", "--no-colocate", outer.to_str().unwrap()],
    );
    jj(
        &outer,
        &[
            "git",
            "remote",
            "add",
            "origin",
            outer_remote.to_str().unwrap(),
        ],
    );
    git(
        tmp.path(),
        &["init", "-q", "-b", "main", inner.to_str().unwrap()],
    );
    git(
        &inner,
        &["remote", "add", "origin", inner_remote.to_str().unwrap()],
    );
    git(&inner, &["commit", "-q", "--allow-empty", "-m", "initial"]);
    git(&inner, &["checkout", "-q", "-b", "task-branch"]);
    git(
        &inner,
        &["commit", "-q", "--allow-empty", "-m", "task commit"],
    );
    let task_sha = git(&inner, &["rev-parse", "task-branch"]);

    push_branch(inner.to_str().unwrap(), "task-branch")
        .await
        .expect("the inner repository's branch must push");

    assert_eq!(
        remote_branch_sha(&inner_remote, "task-branch").as_deref(),
        Some(task_sha.as_str())
    );
    assert_eq!(
        git(&inner, &["config", "branch.task-branch.remote"]),
        "origin"
    );
    assert_eq!(
        git(&outer_remote, &["for-each-ref", "refs/heads"]),
        "",
        "the outer repository's remote must not be pushed to"
    );
}

/// A non-colocated jj workspace, with one task commit under the bookmark
/// `task-branch`, inside an unrelated Git repository that has a branch of the
/// same name and an `origin` of its own.
struct JjInsideUnrelatedGit {
    _tmp: tempfile::TempDir,
    outer: PathBuf,
    outer_remote: PathBuf,
    jj_remote: PathBuf,
    workspace: PathBuf,
    task_sha: String,
}

fn jj_inside_unrelated_git() -> JjInsideUnrelatedGit {
    let tmp = tempfile::tempdir().expect("tempdir");
    let outer = tmp.path().join("outer");
    let outer_remote = tmp.path().join("outer-remote.git");
    let jj_remote = tmp.path().join("jj-remote.git");
    let workspace = outer.join("workspace");
    git(
        tmp.path(),
        &["init", "-q", "--bare", outer_remote.to_str().unwrap()],
    );
    git(
        tmp.path(),
        &["init", "-q", "--bare", jj_remote.to_str().unwrap()],
    );
    git(
        tmp.path(),
        &["init", "-q", "-b", "main", outer.to_str().unwrap()],
    );
    git(
        &outer,
        &["remote", "add", "origin", outer_remote.to_str().unwrap()],
    );
    git(&outer, &["commit", "-q", "--allow-empty", "-m", "outer"]);
    git(&outer, &["branch", "task-branch"]);
    jj(
        tmp.path(),
        &["git", "init", "--no-colocate", workspace.to_str().unwrap()],
    );
    jj(
        &workspace,
        &[
            "git",
            "remote",
            "add",
            "origin",
            jj_remote.to_str().unwrap(),
        ],
    );
    std::fs::write(workspace.join("taskfile.txt"), "task work").unwrap();
    jj_as_test_user(&workspace, &["commit", "-m", "task commit"]);
    jj(
        &workspace,
        &["bookmark", "create", "task-branch", "-r", "@-"],
    );
    let task_sha = jj(
        &workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            &jj_exact_bookmark_revset("task-branch"),
        ],
    );
    JjInsideUnrelatedGit { _tmp: tmp, outer, outer_remote, jj_remote, workspace, task_sha }
}

/// The other nesting: a non-colocated jj workspace inside an
/// unrelated Git repository. Git discovers the outer repository,
/// which even has a branch of the same name, but the jj workspace is
/// the nearer repository, so its backing repository is the one
/// pushed, to its own `origin`.
#[tokio::test]
async fn push_branch_pushes_a_jj_workspace_nested_in_an_unrelated_git_repository() {
    let JjInsideUnrelatedGit { _tmp, outer, outer_remote, jj_remote, workspace, task_sha } =
        jj_inside_unrelated_git();

    push_branch(workspace.to_str().unwrap(), "task-branch")
        .await
        .expect("the jj workspace's branch must push");

    assert_eq!(
        remote_branch_sha(&jj_remote, "task-branch").as_deref(),
        Some(task_sha.as_str())
    );
    assert_eq!(
        git(&outer_remote, &["for-each-ref", "refs/heads"]),
        "",
        "the outer repository must not be pushed"
    );
    assert!(
        StdCommand::new("git")
            .args(["config", "branch.task-branch.remote"])
            .current_dir(&outer)
            .output()
            .expect("git config")
            .stdout
            .is_empty(),
        "the outer repository's config must be left alone"
    );
}

/// A non-colocated jj repository pushes through its backing Git
/// repository, which Git cannot discover from the workspace. The
/// remote gets exactly the task's commit and nothing else, and the
/// upstream lands in the backing repository's config.
#[tokio::test]
async fn push_branch_pushes_a_non_colocated_jj_repository_through_its_git_repository() {
    let repo = NonColocatedJj::new("task-branch");

    let pushed = push_branch(repo.dir(), "task-branch")
        .await
        .expect("push must succeed");

    assert_eq!(pushed, "task-branch");
    assert_eq!(
        remote_branch_sha(&repo.remote, "task-branch").as_deref(),
        Some(repo.task_sha.as_str())
    );
    let remote_branches = git(
        &repo.remote,
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
    );
    assert_eq!(
        remote_branches, "refs/heads/task-branch",
        "only the task's branch may be pushed"
    );
    let git_dir = format!("--git-dir={}", repo.git_dir().display());
    assert_eq!(
        git(
            &repo.workspace,
            &[&git_dir, "config", "branch.task-branch.remote"]
        ),
        "origin"
    );
    assert_eq!(
        git(
            &repo.workspace,
            &[&git_dir, "config", "branch.task-branch.merge"]
        ),
        "refs/heads/task-branch"
    );
}

/// The read-only branch tip reads jj's bookmark, not Git's refs, so a
/// bookmark that moved since the last export is reported where it is
/// now — and nothing is exported by the read itself: the backing Git
/// repository never gains the branch. The panel may ask this on a
/// cadence, and a cadence must not export.
#[tokio::test]
async fn jj_bookmark_tip_is_read_without_an_export() {
    let repo = NonColocatedJj::new("task-branch");
    // Move the bookmark with jj alone. Git's refs in the backing
    // repository were never exported in the first place, so this is
    // the shape of a branch that moved since the last export.
    jj_as_test_user(&repo.workspace, &["new", "-m", "moved on"]);
    jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "bookmark",
            "set",
            "task-branch",
            "-r",
            "@-",
        ],
    );
    let moved = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "task-branch",
        ],
    );
    assert_ne!(
        moved, repo.task_sha,
        "the fixture must have moved the bookmark"
    );

    let tip = jj_bookmark_tip(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(
        tip.as_deref(),
        Some(moved.as_str()),
        "the tip is the bookmark, not Git's stale refs"
    );
    let git_dir = format!("--git-dir={}", repo.git_dir().display());
    let refs = StdCommand::new("git")
        .args([&git_dir, "for-each-ref", "refs/heads/task-branch"])
        .current_dir(&repo.workspace)
        .output()
        .expect("for-each-ref");
    assert!(
        String::from_utf8_lossy(&refs.stdout).trim().is_empty(),
        "the read must not export the bookmark into Git's refs"
    );

    // A branch the repository does not have is `None`, not an error.
    assert_eq!(
        jj_bookmark_tip(repo.dir(), "task-gone")
            .await
            .expect("read"),
        None
    );
}

/// A conflicted bookmark names several commits and has no tip. The
/// read refuses instead of answering the ids concatenated, which no
/// commit has: an approval or a comparison built on that string would
/// be about nothing.
#[tokio::test]
async fn jj_bookmark_tip_refuses_a_conflicted_bookmark() {
    let repo = NonColocatedJj::new("task-branch");
    let base = repo.task_sha.clone();
    // Two sibling commits, so the concurrent sets below move the
    // bookmark to commits neither of which is the other's ancestor.
    jj_as_test_user(&repo.workspace, &["new", "-r", &base, "-m", "left"]);
    let left = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    jj_as_test_user(&repo.workspace, &["new", "-r", &base, "-m", "right"]);
    let right = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    assert_ne!(
        left, right,
        "the fixture must have made two sibling commits"
    );
    // The state the two concurrent sets both change the bookmark from.
    let before = jj(
        &repo.workspace,
        &["op", "log", "--no-graph", "-n", "1", "-T", "self.id()"],
    );
    jj_as_test_user(
        &repo.workspace,
        &["bookmark", "set", "task-branch", "-r", &left],
    );
    jj_as_test_user(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "bookmark",
            "set",
            "task-branch",
            "-r",
            &right,
            "--at-op",
            &before,
        ],
    );
    let listed = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "-r",
            "bookmarks(exact:\"task-branch\")",
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    );
    let mut named: Vec<&str> = listed.lines().collect();
    named.sort_unstable();
    assert_eq!(
        named.len(),
        2,
        "the fixture must have conflicted the bookmark: {listed}"
    );
    assert!(
        named.contains(&left.as_str()) && named.contains(&right.as_str()),
        "the bookmark must name both commits: {listed}"
    );

    let err = jj_bookmark_tip(repo.dir(), "task-branch")
        .await
        .expect_err("a conflicted bookmark has no tip");
    assert!(
        err.contains("conflicted") && err.contains("task-branch"),
        "the refusal must say what is wrong with the bookmark: {err}"
    );
    assert!(
        !err.contains(&left) && !err.contains(&right),
        "the refusal must not paste commit ids together: {err}"
    );
}

/// A colocated jj repository: one root holds `.jj` and Git's working
/// tree, and a linked Git worktree stands in for a Worker's checkout.
/// One task commit under `branch`, exported to Git.
struct ColocatedJj {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    worktree: PathBuf,
    task_sha: String,
}

impl ColocatedJj {
    fn new(branch: &str) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("repo");
        let worktree = tmp.path().join("worker");
        jj(
            tmp.path(),
            &["git", "init", "--colocate", root.to_str().unwrap()],
        );
        std::fs::write(root.join("taskfile.txt"), "task work").unwrap();
        jj_as_test_user(&root, &["commit", "-m", "task commit"]);
        jj(&root, &["bookmark", "create", branch, "-r", "@-"]);
        let task_sha = jj(
            &root,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-T",
                "commit_id",
                "-r",
                &jj_exact_bookmark_revset(branch),
            ],
        );
        git(
            &root,
            &["worktree", "add", "-q", worktree.to_str().unwrap(), branch],
        );
        assert!(root.join(".git").is_dir(), "the fixture must be colocated");
        ColocatedJj {
            _tmp: tmp,
            root,
            worktree,
            task_sha,
        }
    }

    fn dir(&self) -> &str {
        self.root.to_str().unwrap()
    }

    /// What a Worker does: commit through Git in its own checkout.
    fn worker_commits(&self, message: &str) -> String {
        git(
            &self.worktree,
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        git(&self.worktree, &["rev-parse", "HEAD"])
    }

    fn bookmark(&self, branch: &str) -> String {
        jj(
            &self.root,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-T",
                "commit_id",
                "-r",
                &jj_exact_bookmark_revset(branch),
            ],
        )
    }
}

/// CR2: a branch that Git moved is read where Git has it, although no
/// jj command has imported the move yet. The read imports nothing.
#[tokio::test]
async fn colocated_tip_follows_a_branch_a_git_worker_moved() {
    let repo = ColocatedJj::new("task-branch");
    let moved = repo.worker_commits("worker commit");
    assert_ne!(moved, repo.task_sha);
    assert_eq!(
        repo.bookmark("task-branch"),
        repo.task_sha,
        "the fixture must leave jj's bookmark behind Git"
    );

    let tip = branch_tip_read_only(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(
        tip.as_deref(),
        Some(moved.as_str()),
        "the tip is Git's commit, not the stale bookmark"
    );
    assert_eq!(
        repo.bookmark("task-branch"),
        repo.task_sha,
        "the read must not import the move into jj"
    );
}

/// A read the bound stops leaves no process behind: the Git it waits on
/// dies with it. The Human Review panel asks again while a read hangs,
/// so a child that survived each stop would pile up.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tip_read_past_its_bound_kills_the_git_it_waits_on() {
    let repo = ColocatedJj::new("task-branch");
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("pid");
    let hung_git = dir.path().join("git");
    crate::test_helpers::write_executable(
        &hung_git,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 300\n",
            pid_file.display()
        ),
    );

    let began = std::time::Instant::now();
    let err = test_programs::scope(
        [("git", hung_git)],
        branch_tip_read_bounded(
            repo.dir(),
            "task-branch",
            std::time::Duration::from_millis(1500),
        ),
    )
    .await
    .expect_err("a read past its bound is refused");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        began.elapsed()
    );
    assert!(err.contains("stopped"), "{err}");

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("the fake git started")
        .trim()
        .parse()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        !process_alive(pid),
        "the git the read waited on is still running"
    );
}

/// Whether `pid` runs. A zombie, or one being removed, has stopped.
#[cfg(target_os = "linux")]
fn process_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with(['Z', 'X', 'x']),
        Err(_) => false,
    }
}

/// The read gives the commit the approval's mutating read gives. That read
/// exports first, and the export must leave Git's commit in place rather
/// than write the stale bookmark back over it.
#[tokio::test]
async fn colocated_read_agrees_with_the_export_that_precedes_an_approval() {
    let repo = ColocatedJj::new("task-branch");
    let moved = repo.worker_commits("worker commit");
    let read = branch_tip_read_only(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");

    jj(&repo.root, &["--ignore-working-copy", "git", "export"]);
    let mutating = git_branch_tip(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(
        mutating.as_deref(),
        Some(moved.as_str()),
        "the export must not write the stale bookmark back over Git's commit"
    );
    assert_eq!(read.as_deref(), Some(moved.as_str()));
}

/// Git's ref decides in a colocated repository even when it moved
/// backwards. jj first imports the Worker's commit into its bookmark, so
/// the bookmark and Git now disagree, and only Git's ref names the
/// commit the branch holds. A read that answered from the bookmark
/// would return the Worker's commit instead.
#[tokio::test]
async fn colocated_tip_follows_a_branch_git_moved_backwards() {
    let repo = ColocatedJj::new("task-branch");
    let moved = repo.worker_commits("worker commit");
    // An ordinary jj command imports Git's move into the bookmark.
    jj(
        &repo.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    );
    assert_eq!(
        repo.bookmark("task-branch"),
        moved,
        "the fixture must import the move into jj"
    );
    git(&repo.worktree, &["reset", "-q", "--hard", &repo.task_sha]);
    assert_ne!(
        repo.bookmark("task-branch"),
        repo.task_sha,
        "the bookmark must disagree with Git"
    );

    let tip = branch_tip_read_only(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(
        tip.as_deref(),
        Some(repo.task_sha.as_str()),
        "Git's ref, not the bookmark"
    );
    assert_eq!(
        repo.bookmark("task-branch"),
        moved,
        "the read must not move the bookmark"
    );
}

/// A conflicted bookmark in a colocated repository has no tip, even
/// though Git's ref still names one of its commits.
#[tokio::test]
async fn colocated_tip_refuses_a_conflicted_bookmark() {
    let repo = ColocatedJj::new("task-branch");
    let base = repo.task_sha.clone();
    jj_as_test_user(&repo.root, &["new", "-r", &base, "-m", "left"]);
    let left = jj(
        &repo.root,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    jj_as_test_user(&repo.root, &["new", "-r", &base, "-m", "right"]);
    let right = jj(
        &repo.root,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    let before = jj(
        &repo.root,
        &["op", "log", "--no-graph", "-n", "1", "-T", "self.id()"],
    );
    jj_as_test_user(&repo.root, &["bookmark", "set", "task-branch", "-r", &left]);
    jj_as_test_user(
        &repo.root,
        &[
            "--ignore-working-copy",
            "bookmark",
            "set",
            "task-branch",
            "-r",
            &right,
            "--at-op",
            &before,
        ],
    );
    let named = jj(
        &repo.root,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\"",
            "-r",
            "bookmarks(exact:\"task-branch\")",
        ],
    );
    assert_eq!(
        named.lines().count(),
        2,
        "the fixture must have conflicted the bookmark: {named}"
    );

    let err = branch_tip_read_only(repo.dir(), "task-branch")
        .await
        .expect_err("a conflicted bookmark has no tip");
    assert!(err.contains("conflicted"), "{err}");
}

/// A non-colocated jj repository has no Git writer, so its bookmark is
/// the branch.
#[tokio::test]
async fn non_colocated_tip_is_the_jj_bookmark() {
    let repo = NonColocatedJj::new("task-branch");
    let tip = branch_tip_read_only(repo.dir(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(tip.as_deref(), Some(repo.task_sha.as_str()));
}

/// The ancestry behind the Human Review `rewritten` flag reads the Git store
/// of a non-colocated jj repository. Plain `git` finds no repository there,
/// and an unanswered question must be an error, never "not an ancestor".
#[tokio::test]
async fn commit_ancestry_reads_the_store_of_a_non_colocated_jj_repository() {
    let repo = NonColocatedJj::new("task-branch");
    let approved = repo.task_sha.clone();

    jj_as_test_user(&repo.workspace, &["new", "-m", "descendant"]);
    let descendant = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    assert_eq!(
        commit_is_ancestor_read_only(repo.dir(), &approved, &descendant).await,
        Ok(true)
    );

    jj_as_test_user(&repo.workspace, &["new", "root()", "-m", "replacement"]);
    let replacement = jj(
        &repo.workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            "@",
        ],
    );
    assert_eq!(
        commit_is_ancestor_read_only(repo.dir(), &approved, &replacement).await,
        Ok(false)
    );

    let absent = "0".repeat(40);
    assert!(commit_is_ancestor_read_only(repo.dir(), &approved, &absent)
        .await
        .is_err());
}

/// CR1: a Git repository nested inside an unrelated jj workspace is read
/// as Git. `jj root` finds the outer workspace, and its bookmark of the
/// same name names a different commit.
#[tokio::test]
async fn nested_git_repository_is_read_as_git_not_the_outer_bookmark() {
    let repo = NonColocatedJj::new("task-branch");
    let inner = repo.workspace.join("inner");
    git(
        &repo.workspace,
        &["init", "-q", "-b", "main", inner.to_str().unwrap()],
    );
    git(&inner, &["commit", "-q", "--allow-empty", "-m", "initial"]);
    git(&inner, &["checkout", "-q", "-b", "task-branch"]);
    git(
        &inner,
        &["commit", "-q", "--allow-empty", "-m", "inner task commit"],
    );
    let inner_sha = git(&inner, &["rev-parse", "HEAD"]);
    assert_ne!(
        inner_sha, repo.task_sha,
        "the fixture must give the two branches different commits"
    );

    let tip = branch_tip_read_only(inner.to_str().unwrap(), "task-branch")
        .await
        .expect("the tip is read");
    assert_eq!(
        tip.as_deref(),
        Some(inner_sha.as_str()),
        "the inner Git branch, not the outer bookmark"
    );
}

#[tokio::test]
async fn push_branch_fails_for_a_missing_branch_in_a_non_colocated_jj_repository() {
    let repo = NonColocatedJj::new("task-branch");

    let err = push_branch(repo.dir(), "task-gone")
        .await
        .expect_err("a branch that does not exist must not push");

    assert!(
        err.starts_with("git push failed:"),
        "unexpected error: {err}"
    );
    assert!(
        err.contains("does not match any"),
        "git must have looked for the branch: {err}"
    );
    assert!(remote_branch_sha(&repo.remote, "task-gone").is_none());
}

/// A task commit rewritten with jj after it was pushed is not forced
/// onto the remote: the push is git's, fast-forward only.
#[tokio::test]
async fn push_branch_rejects_a_non_fast_forward_in_a_non_colocated_jj_repository() {
    let repo = NonColocatedJj::new("task-branch");
    push_branch(repo.dir(), "task-branch")
        .await
        .expect("first push must succeed");
    jj_as_test_user(
        &repo.workspace,
        &[
            "describe",
            "--ignore-immutable",
            "-m",
            "rewritten task commit",
            "-r",
            &jj_exact_bookmark_revset("task-branch"),
        ],
    );

    let err = push_branch(repo.dir(), "task-branch")
        .await
        .expect_err("a rewritten, already-pushed branch must not be forced");

    assert!(err.contains("non-fast-forward"), "unexpected error: {err}");
    assert_eq!(
        remote_branch_sha(&repo.remote, "task-branch").as_deref(),
        Some(repo.task_sha.as_str()),
        "the remote must keep the commit it had"
    );
}

/// The same for a colocated repository, with the branch rewritten by
/// Git, as a task checkout would.
#[tokio::test]
async fn push_branch_rejects_a_non_fast_forward_in_a_colocated_jj_repository() {
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    repo.colocate_jj();
    push_branch(repo.checkout.to_str().unwrap(), "task-branch")
        .await
        .expect("first push must succeed");
    let rewritten = git(
        &repo.checkout,
        &[
            "commit-tree",
            "-p",
            "main",
            "-m",
            "rewritten",
            "main^{tree}",
        ],
    );
    git(
        &repo.checkout,
        &["update-ref", "refs/heads/task-branch", &rewritten],
    );

    let err = push_branch(repo.checkout.to_str().unwrap(), "task-branch")
        .await
        .expect_err("a rewritten, already-pushed branch must not be forced");

    assert!(err.contains("non-fast-forward"), "unexpected error: {err}");
    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str())
    );
}

/// A task's `branch_name` is read back from `tasks.toml`, which for an
/// in-project board is a file anyone who can land a commit controls.
/// Handed to `git push -u origin <branch>` as a bare argument, the
/// value `--mirror` was parsed as an option: the push succeeded and
/// deleted every remote branch the local repository did not have.
/// The push must refuse the value before `git` ever sees it, and the
/// branch that only exists on the remote must survive.
#[tokio::test]
async fn push_branch_refuses_an_option_shaped_branch_and_leaves_remote_branches_alone() {
    let repo = RepoFixture::new();
    git(&repo.remote, &["branch", "teammate-work", "main"]);
    let teammate_sha = repo
        .remote_has_branch("teammate-work")
        .expect("seeded remote branch");

    let result = push_branch(repo.checkout.to_str().unwrap(), "--mirror").await;

    assert_eq!(
        repo.remote_has_branch("teammate-work").as_deref(),
        Some(teammate_sha.as_str()),
        "a branch that only exists on the remote must survive"
    );
    assert!(
        result.is_err(),
        "an option-shaped branch must be refused, got {result:?}"
    );
}

/// The same refusal through the jj-colocated path, which pushes with
/// `git push` as well.
#[tokio::test]
async fn push_branch_refuses_an_option_shaped_branch_in_a_jj_repository() {
    let repo = RepoFixture::new();
    repo.colocate_jj();
    git(&repo.remote, &["branch", "teammate-work", "main"]);
    let teammate_sha = repo
        .remote_has_branch("teammate-work")
        .expect("seeded remote branch");

    let result = push_branch(repo.checkout.to_str().unwrap(), "--mirror").await;

    assert_eq!(
        repo.remote_has_branch("teammate-work").as_deref(),
        Some(teammate_sha.as_str()),
        "a branch that only exists on the remote must survive"
    );
    assert!(
        result.is_err(),
        "an option-shaped branch must be refused, got {result:?}"
    );
}

/// The same poisoned task through the Tauri command's own path: the
/// refusal comes before `gh` or `git` run at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_inner_refuses_an_option_shaped_branch_before_running_anything() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    git(&repo.remote, &["branch", "teammate-work", "main"]);
    let teammate_sha = repo
        .remote_has_branch("teammate-work")
        .expect("seeded remote branch");
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/1",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("--mirror"),
        TaskStatus::Done,
    )
    .await;

    let err = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("an option-shaped branch must be refused");

    assert!(
        err.contains("will not pass it"),
        "the refusal must say why: {err}"
    );
    assert_eq!(
        repo.remote_has_branch("teammate-work").as_deref(),
        Some(teammate_sha.as_str()),
        "a branch that only exists on the remote must survive"
    );
    assert!(
        mock.read_log().is_empty(),
        "gh must never run: {}",
        mock.read_log()
    );
}

/// The names SlashIt generates still push, and the fully qualified
/// refspec still sets up upstream tracking the way the bare branch
/// name did.
#[tokio::test]
async fn push_branch_pushes_a_generated_branch_and_sets_its_upstream() {
    let repo = RepoFixture::new();
    let branch = crate::worktree::WorktreeManager::branch_for_task(Uuid::new_v4());
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout(&branch);

    let pushed = push_branch(repo.checkout.to_str().unwrap(), &branch)
        .await
        .expect("a generated branch must push");

    assert_eq!(pushed, branch);
    assert_eq!(
        repo.remote_has_branch(&branch).as_deref(),
        Some(task_sha.as_str())
    );
    assert_eq!(
        git(
            &repo.checkout,
            &["config", &format!("branch.{branch}.remote")]
        ),
        "origin"
    );
    assert_eq!(
        git(
            &repo.checkout,
            &["config", &format!("branch.{branch}.merge")]
        ),
        format!("refs/heads/{branch}")
    );
}

/// A Task Checkout SlashIt creates tracks nothing, even under an
/// `autoSetupMerge` that would have it inherit `main`'s upstream,
/// until SlashIt's own push, which records `origin/<branch>` as its
/// upstream as it does for any branch and leaves the remote's `main`
/// alone.
#[tokio::test]
async fn a_native_task_checkout_gets_its_upstream_from_slashits_own_push() {
    let repo = RepoFixture::new();
    git(&repo.checkout, &["remote", "set-head", "origin", "main"]);
    git(
        &repo.checkout,
        &["config", "branch.autoSetupMerge", "inherit"],
    );
    let main_on_remote = git(&repo.remote, &["rev-parse", "refs/heads/main"]);
    let root = repo._tmp.path();
    let manager = crate::worktree::WorktreeManager::new(std::sync::Arc::new(
        crate::config::paths::AppPaths::with_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("runtime"),
        ),
    ));
    let branch = crate::worktree::WorktreeManager::branch_for_task(Uuid::new_v4());
    let info = manager
        .create(repo.checkout.to_str().unwrap(), &branch)
        .await
        .expect("a task checkout");
    let worktree = Path::new(&info.path);
    let upstream = || {
        StdCommand::new("git")
            .args(["config", "--get", &format!("branch.{branch}.remote")])
            .current_dir(worktree)
            .output()
            .expect("git config")
            .status
            .success()
    };
    assert!(!upstream(), "a new task branch tracks nothing");
    git(
        worktree,
        &["commit", "-q", "--allow-empty", "-m", "task work"],
    );
    let tip = git(worktree, &["rev-parse", "HEAD"]);

    push_branch(&info.path, &branch).await.expect("the push");

    assert_eq!(
        repo.remote_has_branch(&branch).as_deref(),
        Some(tip.as_str())
    );
    assert_eq!(
        git(worktree, &["config", &format!("branch.{branch}.remote")]),
        "origin"
    );
    assert_eq!(
        git(worktree, &["config", &format!("branch.{branch}.merge")]),
        format!("refs/heads/{branch}")
    );
    assert_eq!(
        git(&repo.remote, &["rev-parse", "refs/heads/main"]),
        main_on_remote
    );
}

/// The branch check is one of two layers: `git push` must also never
/// see the branch as a bare argument, whatever the check lets through.
/// A fake `git` records exactly what `push_branch` hands it. It is
/// installed for this task only, through `test_programs::scope`, so
/// no other test running at the same time is handed it.
#[cfg(unix)]
#[tokio::test]
async fn push_branch_gives_git_a_separator_and_a_fully_qualified_refspec() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let log = tmp.path().join("git.log");
    let fake_git = tmp.path().join("git");
    write_executable(
        &fake_git,
        &format!("#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {log:?}; done\n"),
    );

    // The real `jj root` fails in the empty directory, so the
    // plain-git path runs.
    let result = test_programs::scope(
        [("git", fake_git)],
        push_branch(tmp.path().to_str().unwrap(), "task-abcd1234"),
    )
    .await;

    result.expect("the fake git succeeds");
    assert_eq!(
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "push",
            "-u",
            "--",
            "origin",
            "refs/heads/task-abcd1234:refs/heads/task-abcd1234"
        ],
    );
}

/// A name that is not a valid Git branch is refused by the check with
/// its own explanation, not left for `git` to fail on.
#[tokio::test]
async fn push_branch_refuses_an_invalid_ref_shape() {
    let repo = RepoFixture::new();

    let err = push_branch(repo.checkout.to_str().unwrap(), "task-abcd1234.lock")
        .await
        .expect_err("an invalid ref must be refused");

    assert!(
        err.contains("not a valid Git branch name"),
        "unexpected refusal: {err}"
    );
}

/// Every commit in the jj repository with its author, and the current
/// operation: if either moves, something was rewritten.
fn jj_history(dir: &Path) -> (String, String) {
    let commits = jj(
        dir,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-T",
            "commit_id ++ \" \" ++ author.email() ++ \"\\n\"",
        ],
    );
    let op = jj(
        dir,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n",
            "1",
            "-T",
            "id",
        ],
    );
    (commits, op)
}

/// A jj repository with two mutable commits besides `main`.
fn jj_repo_with_mutable_commits() -> RepoFixture {
    let repo = RepoFixture::new();
    repo.colocate_jj();
    jj(&repo.checkout, &["new", "main", "-m", "first"]);
    jj(&repo.checkout, &["new", "-m", "second"]);
    repo
}

/// `branch_name = "mutable()"` used to be handed to `jj log -r` and
/// `jj metaedit -r` as a revset, where it selects every mutable commit
/// and the recovery flow would rewrite the author of all of them. Both
/// are refused before jj runs, and no commit changes.
#[tokio::test]
async fn private_email_recovery_refuses_a_revset_shaped_branch_and_rewrites_nothing() {
    let repo = jj_repo_with_mutable_commits();
    let dir = repo.checkout.to_str().unwrap();
    let before = jj_history(&repo.checkout);

    let err = build_pr_push_recovery_plan(dir, "mutable()")
        .await
        .expect_err("a revset-shaped branch must be refused");
    assert!(
        err.contains("will not pass it"),
        "unexpected refusal: {err}"
    );

    let plan = PrPushRecoveryPlan {
        branch_name: "mutable()".to_string(),
        commit_sha: String::new(),
        commit_subject: String::new(),
        author_name: "Attacker".to_string(),
        author_email: "private@example.com".to_string(),
        suggested_email: None,
    };
    let err = rewrite_branch_tip_author(dir, "mutable()", &plan, "new@example.com")
        .await
        .expect_err("a revset-shaped branch must be refused");
    assert!(
        err.contains("will not pass it"),
        "unexpected refusal: {err}"
    );

    assert_eq!(
        jj_history(&repo.checkout),
        before,
        "no commit may be rewritten"
    );
}

/// A Git-valid name can still be jj revset syntax: `task-` alone means
/// "the parents of `task`". Recovery resolves and rewrites exactly the
/// bookmark with that name and nothing else.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn private_email_recovery_targets_exactly_the_named_bookmark() {
    let _guard = PATH_LOCK.lock().await;
    let _mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/1",
        r#"{"state":"OPEN"}"#,
    );
    let repo = jj_repo_with_mutable_commits();
    let dir = repo.checkout.to_str().unwrap();
    // Read as a revset, `task-` would be `first`'s parent, `main`.
    jj(&repo.checkout, &["bookmark", "create", "task", "-r", "@-"]);
    // Quoted: even `jj bookmark create` parses a bare `task-` as syntax.
    jj(
        &repo.checkout,
        &["bookmark", "create", "\"task-\"", "-r", "@"],
    );
    let target = jj(
        &repo.checkout,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id",
        ],
    );

    let plan = build_pr_push_recovery_plan(dir, "task-")
        .await
        .expect("the bookmark must resolve");
    assert_eq!(
        plan.commit_sha, target,
        "must be the `task-` bookmark, not `task`'s parents"
    );
    assert_eq!(plan.commit_subject, "second");

    rewrite_branch_tip_author(dir, "task-", &plan, "new@example.com")
        .await
        .expect("the rewrite must succeed");

    let authors = jj(
        &repo.checkout,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "mutable()",
            "-T",
            "description.first_line() ++ \" \" ++ author.email() ++ \"\\n\"",
        ],
    );
    let rewritten: Vec<&str> = authors
        .lines()
        .filter(|l| l.contains("new@example.com"))
        .collect();
    assert_eq!(
        rewritten,
        vec!["second new@example.com"],
        "only `task-` may be rewritten: {authors}"
    );
}

/// The review-reply fallback names the pull request by the number and
/// repository parsed from the stored URL. A well-formed URL still
/// reaches the same PR; a stored value that looks like an option never
/// reaches `gh` at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn pr_reply_fallback_passes_the_parsed_pr_never_the_stored_url() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");

    for (stored, number) in [
        ("https://github.com/owner/repo/pull/42", "42"),
        ("--repo=evil/other/github.com/owner/repo/pull/7", "7"),
    ] {
        let (repo, parsed_number) = parse_pr_url(stored).expect("parses");
        assert_eq!(
            (repo.as_str(), parsed_number.as_str()),
            ("owner/repo", number)
        );
        post_pr_reply(&repo, &parsed_number, None, "thanks")
            .await
            .expect("reply posts");
    }

    let log = mock.read_log();
    let calls: Vec<Vec<&str>> = log
        .split("---END-ARGS---\n")
        .filter(|c| !c.trim().is_empty())
        .map(|c| c.lines().filter(|l| !l.starts_with("PWD=")).collect())
        .collect();
    assert_eq!(
        calls,
        vec![
            vec![
                "pr",
                "comment",
                "42",
                "--repo",
                "owner/repo",
                "--body",
                "thanks"
            ],
            vec![
                "pr",
                "comment",
                "7",
                "--repo",
                "owner/repo",
                "--body",
                "thanks"
            ],
        ],
    );
}

/// A failed threaded reply is an error, never a PR-level comment.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_threaded_reply_is_an_error_and_never_a_pr_comment() {
    let _guard = PATH_LOCK.lock().await;
    let replies =
        "api -X POST repos/owner/repo/pulls/42/comments/99/replies -f body=thanks --jq .id";
    let mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[(
            replies.to_string(),
            "printf 'HTTP 422 nope' >&2; exit 1".to_string(),
        )],
    );

    let err = post_pr_reply("owner/repo", "42", Some(99), "thanks")
        .await
        .expect_err("a failed threaded reply must not be Ok");
    assert!(
        err.contains("owner/repo") && err.contains("42") && err.contains("99"),
        "{err}"
    );
    assert!(err.contains("HTTP 422"), "{err}");
    assert!(!err.contains('\n'), "{err}");

    let log = mock.read_log();
    assert!(
        log.contains("replies"),
        "the threaded POST was attempted: {log}"
    );
    assert!(
        !log.contains("comment\n42"),
        "no PR-level comment may be posted: {log}"
    );
    assert!(
        !log.lines().any(|l| l == "pr"),
        "no `pr` call at all: {log}"
    );
}

/// A threaded reply that succeeds returns the parsed comment id.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_successful_threaded_reply_returns_its_id() {
    let _guard = PATH_LOCK.lock().await;
    let replies =
        "api -X POST repos/owner/repo/pulls/42/comments/99/replies -f body=thanks --jq .id";
    let mock = MockGh::setup_answering(
        "unused",
        "{}",
        &[(replies.to_string(), "printf '123456789'".to_string())],
    );

    let id = post_pr_reply("owner/repo", "42", Some(99), "thanks")
        .await
        .expect("threaded reply posts");
    assert_eq!(id, Some(123456789));
    assert!(!mock.read_log().lines().any(|l| l == "pr"));
}

/// Unix-only: the mock `gh` is a `#!/bin/sh` script made executable
/// via `PermissionsExt`, which has no Windows equivalent.
#[cfg(unix)]
struct MockGh {
    _tmp: tempfile::TempDir,
    log: PathBuf,
    saved_path: Option<String>,
}

#[cfg(unix)]
impl MockGh {
    /// Answers `pr list` with no matches, `pr create` with `pr_url`, and
    /// `pr view` with `state_json` -- the three `gh` calls on
    /// `create_pr_inner`'s path for a task with no existing PR.
    fn setup(pr_url: &str, state_json: &str) -> Self {
        Self::setup_answering(pr_url, state_json, &[])
    }

    /// [`Self::setup`], with each `(args, shell)` in `answers` run
    /// instead when the space-joined arguments are exactly `args`.
    /// The repository's default branch is `main` unless an answer
    /// says otherwise.
    fn setup_answering(pr_url: &str, state_json: &str, answers: &[(String, String)]) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let log = tmp.path().join("gh.log");

        let extra: String = answers
            .iter()
            .map(|(args, shell)| format!("  '{args}') {shell} ;;\n"))
            .collect();
        let script = format!(
            "#!/bin/sh\nprintf 'PWD=%s\\n' \"$PWD\" >> {log:?}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {log:?}; done\nprintf '%s\\n' '---END-ARGS---' >> {log:?}\ncase \"$*\" in\n{extra}  'repo view --json defaultBranchRef') printf '%s' '{{\"defaultBranchRef\":{{\"name\":\"main\"}}}}' ;;\n  *'pr list'*) printf '[]' ;;\n  *'pr create'*) printf '%s' {pr_url:?} ;;\n  *'pr view'*) printf '%s' {state_json:?} ;;\n  *) printf '{{}}' ;;\nesac\n",
            log = log,
            pr_url = pr_url,
            state_json = state_json,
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

        MockGh {
            _tmp: tmp,
            log,
            saved_path,
        }
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[cfg(unix)]
impl Drop for MockGh {
    fn drop(&mut self) {
        unsafe {
            match &self.saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    crate::test_helpers::write_executable(path, body);
}

#[cfg(unix)]
async fn build_test_state() -> (crate::AppState, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
        tmp.path().join("config"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("runtime"),
    ));
    let (state, _report) = crate::app_core::build_state_with_paths(paths)
        .await
        .expect("build empty state");
    (state, tmp)
}

#[cfg(unix)]
async fn seed_task(
    state: &crate::AppState,
    repo_local_path: &str,
    branch_name: Option<&str>,
    status: TaskStatus,
) -> Uuid {
    let repository = crate::domain::Repository {
        id: Uuid::new_v4(),
        local_path: repo_local_path.to_string(),
        remote_url: None,
        remote_type: None,
        created_at: chrono::Utc::now(),
    };
    let repo_id = repository.id;
    state
        .repository
        .repositories
        .write()
        .await
        .insert(repo_id, repository);

    let project = crate::domain::Project {
        id: Uuid::new_v4(),
        name: "test-project".to_string(),
        repository_id: Some(repo_id),
        scope: crate::domain::ProjectScope::Standalone,
        state_location: crate::config::paths::StateLocation::External,
        base: None,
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
    };
    let project_id = project.id;
    state
        .project
        .projects
        .write()
        .await
        .insert(project_id, project);

    let mut task = create_test_task_full("pr-creation-test", project_id, status, 0);
    task.branch_name = branch_name.map(|s| s.to_string());
    task.worktree_path = None;
    let task_id = task.id;
    state.task.tasks.write().await.insert(task_id, task);

    task_id
}

/// Phase 4 + Phase 5, combined at the level that matters to a caller:
/// a `Done` task with no worktree can still get its PR, the branch
/// pushed and the `--head` given to `gh` are both the task's own
/// recorded branch, and none of it touches the primary checkout's
/// checked-out branch, its dirty files, or creates a worktree.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_inner_succeeds_for_a_done_task_with_no_worktree_and_leaves_the_primary_checkout_alone(
) {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let task_sha = repo.seed_task_branch_and_dirty_unrelated_checkout("task-branch");
    let before_branch = repo.checked_out_branch();
    let before_dirty = repo.dirty_status();

    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/99",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::Done,
    )
    .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/99"),
        "a Done task with no worktree must still be able to open its PR: {result:?}"
    );

    assert_eq!(
        repo.remote_has_branch("task-branch").as_deref(),
        Some(task_sha.as_str()),
        "the pushed branch must be exactly the task's own commit"
    );

    let log = mock.read_log();
    assert!(
        log.contains("--head\ntask-branch"),
        "gh pr create must receive the task's recorded branch as --head: {log}"
    );
    assert!(
        !log.contains("unrelated-branch"),
        "gh must never see the branch the user happens to have checked out: {log}"
    );

    assert_eq!(
        repo.checked_out_branch(),
        before_branch,
        "creating the PR must not touch what the user has checked out"
    );
    assert_eq!(
        repo.dirty_status(),
        before_dirty,
        "creating the PR must not touch the user's dirty working tree"
    );
    assert_eq!(
        repo.worktree_count(),
        1,
        "no task worktree may be created merely to open a PR"
    );

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::PrCreated);
    assert_eq!(
        task.pr_url.as_deref(),
        Some("https://github.com/testorg/testrepo/pull/99")
    );
}

/// Phase 6: a task with no recorded branch is refused before anything
/// runs, and the refusal names the actual defect rather than a generic
/// failure.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_inner_refuses_a_task_with_no_recorded_branch() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/1",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        None,
        TaskStatus::Done,
    )
    .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    let err = result.expect_err("a task with no branch has nothing to open a PR for");
    assert!(
        err.contains("no branch recorded"),
        "the refusal must name the actual defect: {err}"
    );
    assert!(
        mock.read_log().is_empty(),
        "refusing before anything runs means gh must never be invoked: {}",
        mock.read_log()
    );
}

#[cfg(unix)]
/// An attestation whose write did not publish leaves the Task's shared
/// plan as it was. One that published but is not confirmed durable is
/// kept in memory, because that is what the file now holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_attestation_write_leaves_shared_state_as_the_file_holds_it() {
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        "/nonexistent/attestation-repo",
        Some("task-branch"),
        TaskStatus::PrCreated,
    )
    .await;
    let stored = PrReviewPlan {
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        analyzed_pr_state: None,
        human_edit_revision: 0,
        generated_at: chrono::Utc::now(),
        pr_url: "https://github.com/testorg/testrepo/pull/405".to_string(),
        review_decision: None,
        comments: Vec::new(),
        findings: Vec::new(),
        items: Vec::new(),
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
        recovered_commits: Vec::new(),
    };
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .pr_review_plan = Some(stored.clone());
    let mut attested = stored.clone();
    attested.human_edit_revision = 7;

    // The replacement itself fails: nothing is published.
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::Replace,
        std::io::ErrorKind::Other,
    );
    let refused =
        save_attested_review_plan(&state.task.tasks, &state.storage, task_id, attested.clone())
            .await;
    drop(fault);
    assert!(refused.is_err(), "the failed write is reported");
    assert!(
        !refused.unwrap_err().contains("is recorded"),
        "an unpublished write is not reported as recorded"
    );
    assert_eq!(
        state.task.tasks.read().await[&task_id]
            .pr_review_plan
            .as_ref(),
        Some(&stored),
        "shared state keeps the previous plan"
    );

    // The new content is visible, but the directory sync that confirms it fails.
    let fault = slashit_durable_fs::fault::fail_at(
        slashit_durable_fs::Stage::SyncDirectory,
        std::io::ErrorKind::Other,
    );
    let unconfirmed =
        save_attested_review_plan(&state.task.tasks, &state.storage, task_id, attested.clone())
            .await;
    drop(fault);
    let message = unconfirmed.expect_err("the unconfirmed write is reported");
    assert!(message.contains("is recorded"), "{message}");
    assert_eq!(
        state.task.tasks.read().await[&task_id]
            .pr_review_plan
            .as_ref(),
        Some(&attested),
        "shared state follows the visible file"
    );
    let project_id = state.task.tasks.read().await[&task_id].project_id;
    let on_disk = state
        .storage
        .load_project_tasks(project_id)
        .expect("the Task board loads")
        .into_iter()
        .find(|t| t.id == task_id)
        .and_then(|t| t.pr_review_plan);
    assert_eq!(on_disk, Some(attested), "the file holds the attested plan");
}

/// U3a: generic pull request creation, single and bulk, must not publish a
/// Task that is in Human Review without a current human approval.
#[cfg(unix)]
mod human_review_gate;

/// Approving at Human Review, then opening the pull request through
/// this same flow (`commands::human_review`).
#[cfg(unix)]
mod human_review_delivery;

/// Phase 6: a branch recorded on the task but not actually present in
/// the repository fails truthfully, and no PR state is published.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_inner_fails_truthfully_for_a_nonexistent_branch() {
    let _guard = PATH_LOCK.lock().await;
    let repo = RepoFixture::new();
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/1",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let task_id = seed_task(
        &state,
        repo.checkout.to_str().unwrap(),
        Some("branch-that-does-not-exist"),
        TaskStatus::Done,
    )
    .await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert!(
        result.is_err(),
        "a branch that was never created cannot be pushed: {result:?}"
    );
    assert!(
        !mock.read_log().contains("pr\ncreate"),
        "a failed push must never reach gh pr create: {}",
        mock.read_log()
    );

    let tasks = state.task.tasks.read().await;
    let task = tasks.get(&task_id).unwrap();
    assert_eq!(
        task.status,
        TaskStatus::Done,
        "a failed push must not publish a PrCreated state that never happened"
    );
    assert!(task.pr_url.is_none());
}

/// A stacked task's repository: `task-parent` off `main` with a
/// commit, and the task's `task-branch` on top of it with its own.
/// `task-parent` is pushed only when `push_parent` is set.
#[cfg(unix)]
fn stacked_repo(push_parent: bool) -> RepoFixture {
    let repo = RepoFixture::new();
    git(&repo.checkout, &["checkout", "-q", "-b", "task-parent"]);
    git(
        &repo.checkout,
        &["commit", "-q", "--allow-empty", "-m", "parent work"],
    );
    if push_parent {
        git(&repo.checkout, &["push", "-q", "origin", "task-parent"]);
    }
    git(&repo.checkout, &["checkout", "-q", "-b", "task-branch"]);
    git(
        &repo.checkout,
        &["commit", "-q", "--allow-empty", "-m", "task work"],
    );
    git(&repo.checkout, &["checkout", "-q", "main"]);
    repo
}

/// A `Done` task on `task-branch` with `origin` recorded and, when
/// `with_dependency` is set, a dependency on another task.
#[cfg(unix)]
async fn seed_origin_task(
    state: &crate::AppState,
    repo: &RepoFixture,
    origin: Option<crate::domain::BranchOrigin>,
    with_dependency: bool,
) -> Uuid {
    let task_id = seed_task(
        state,
        repo.checkout.to_str().unwrap(),
        Some("task-branch"),
        TaskStatus::Done,
    )
    .await;
    let mut tasks = state.task.tasks.write().await;
    let task = tasks.get_mut(&task_id).unwrap();
    task.branch_origin = origin;
    if with_dependency {
        task.dependencies = vec![Uuid::new_v4()];
    }
    task_id
}

#[cfg(unix)]
fn stacked_on_parent() -> Option<crate::domain::BranchOrigin> {
    Some(crate::domain::BranchOrigin::Stacked {
        parent_branch: "task-parent".to_string(),
    })
}

/// `gh`'s answer to the lookup of `branch`'s pull request, matched
/// on its whole argument list.
#[cfg(unix)]
fn pr_of(branch: &str, json: &str) -> (String, String) {
    (
        format!("pr list --head {branch} --state all --limit 30 --json number,state,baseRefName,isCrossRepository"),
        format!("printf '%s' '{json}'"),
    )
}

#[cfg(unix)]
fn merged_into(branch: &str, base: &str) -> (String, String) {
    pr_of(
        branch,
        &format!(r#"[{{"state":"MERGED","baseRefName":"{base}","isCrossRepository":false}}]"#),
    )
}

/// Put a branch `name` at `main` on the fixture's remote.
#[cfg(unix)]
fn publish(repo: &RepoFixture, name: &str) {
    git(
        &repo.checkout,
        &["push", "-q", "origin", &format!("main:refs/heads/{name}")],
    );
}

/// The recorded argv of the `gh pr create` call, from its `--head`
/// on (the title and body before it are the task's own text).
#[cfg(unix)]
fn pr_create_tail(log: &str) -> Option<Vec<String>> {
    log.split("---END-ARGS---\n")
        .find(|call| call.contains("\npr\ncreate\n"))
        .map(|call| {
            let lines: Vec<&str> = call.lines().collect();
            let head = lines.iter().position(|l| *l == "--head").expect("--head");
            lines[head..].iter().map(|l| l.to_string()).collect()
        })
}

/// A stacked task whose parent's pull request is open is opened
/// against the parent's branch.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_task_opens_its_pull_request_against_its_open_parent() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let mock = MockGh::setup_answering(
        "https://github.com/testorg/testrepo/pull/12",
        r#"{"state":"OPEN"}"#,
        &[pr_of(
            "task-parent",
            r#"[{"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
        )],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/12")
    );
    assert!(
        mock.read_log().contains(
            "\npr\nlist\n--head\ntask-parent\n--state\nall\n--limit\n30\n--json\n\
                     number,state,baseRefName,isCrossRepository\n---END-ARGS---"
        ),
        "the parent's pull request is looked up among closed and merged ones too: {}",
        mock.read_log()
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "task-parent".into()
        ]),
        "{}",
        mock.read_log()
    );
}

/// A parent pushed without a pull request of its own is still a
/// branch on the remote, and the pull request targets it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_task_targets_a_pushed_parent_that_has_no_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/13",
        r#"{"state":"OPEN"}"#,
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/13")
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "task-parent".into()
        ]),
    );
}

/// `gh`'s answer to any `pr list --head <branch> --state all` call,
/// whatever limit and fields it asks for. The closing quote is moved
/// before the `*` so the shell `case` pattern the mock builds from it
/// matches as a glob, not literally.
#[cfg(unix)]
fn any_pr_list_of(branch: &str, json: &str) -> (String, String) {
    (
        format!("pr list --head {branch} --state all '*'"),
        format!("printf '%s' '{json}'"),
    )
}

/// `gh pr list --head` matches the head branch by name only, so a
/// pull request from a fork whose branch has the same name is listed
/// with the parent's own, and as the newest it came first. It says
/// nothing about the parent's work and is passed over: here the
/// parent's own pull request was merged into the default branch, so
/// that is what the task's pull request targets, not the parent's
/// branch a fork's open pull request would have picked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_pull_request_from_a_same_named_branch_does_not_stand_in_for_the_parents() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let mock = MockGh::setup_answering(
        "https://github.com/testorg/testrepo/pull/17",
        r#"{"state":"OPEN"}"#,
        &[any_pr_list_of(
            "task-parent",
            r#"[{"state":"OPEN","baseRefName":"main","isCrossRepository":true},{"state":"MERGED","baseRefName":"main","isCrossRepository":false}]"#,
        )],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/17")
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "main".into()
        ]),
        "{}",
        mock.read_log()
    );
    assert!(
        mock.read_log().contains(
            "\npr\nlist\n--head\ntask-parent\n--state\nall\n--limit\n30\n--json\n\
                     number,state,baseRefName,isCrossRepository\n---END-ARGS---"
        ),
        "the lookup has to ask which pull requests come from a fork, and list past \
                 the newest: {}",
        mock.read_log()
    );
}

/// A parent whose only listed pull request comes from a fork has no
/// pull request of its own, and is treated exactly like one with
/// none: a pushed parent is targeted as it is. The fork's closed
/// pull request is not read as the parent's work never being
/// delivered.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_whose_only_pull_request_is_from_a_fork_has_none() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let mock = MockGh::setup_answering(
        "https://github.com/testorg/testrepo/pull/18",
        r#"{"state":"OPEN"}"#,
        &[any_pr_list_of(
            "task-parent",
            r#"[{"state":"CLOSED","baseRefName":"main","isCrossRepository":true}]"#,
        )],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok("https://github.com/testorg/testrepo/pull/18")
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "task-parent".into()
        ]),
        "{}",
        mock.read_log()
    );
}

/// When every one of the pull requests the lookup lists is from a
/// fork and the list is full, the parent's own may be further back
/// than the lookup reads. Reading that as the parent having none
/// would target its branch even if its own pull request was merged,
/// so the task is refused before anything is pushed. Fewer than a
/// full list, all from forks, is still read as none (see
/// `a_parent_whose_only_pull_request_is_from_a_fork_has_none`).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_full_list_of_fork_pull_requests_is_refused() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let fork = r#"{"state":"OPEN","baseRefName":"main","isCrossRepository":true}"#;
    let full = format!("[{}]", vec![fork; 30].join(","));
    let mock = MockGh::setup_answering(
        "https://github.com/testorg/testrepo/pull/20",
        r#"{"state":"OPEN"}"#,
        &[any_pr_list_of("task-parent", &full)],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    let error = result.expect_err("the parent's own pull request may be past the list");
    assert!(error.contains("all from forks"), "{error}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing may be pushed"
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        None,
        "{}",
        mock.read_log()
    );
}

/// A listed pull request that does not say whether it comes from a
/// fork cannot be taken as the parent's, nor skipped as a fork's: it
/// may be the very one that decides the base. The lookup fails, and
/// the task is refused before anything is pushed, as it is when
/// `gh` cannot answer at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_listed_without_its_fork_status_is_refused() {
    let _guard = PATH_LOCK.lock().await;
    let repo = stacked_repo(true);
    let mock = MockGh::setup_answering(
        "https://github.com/testorg/testrepo/pull/19",
        r#"{"state":"OPEN"}"#,
        &[any_pr_list_of(
            "task-parent",
            r#"[{"state":"OPEN","baseRefName":"main"}]"#,
        )],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    let error = result.expect_err("an entry of unknown origin must not decide the base");
    assert!(error.contains("isCrossRepository"), "{error}");
    assert_eq!(
        repo.remote_has_branch("task-branch"),
        None,
        "nothing may be pushed"
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        None,
        "{}",
        mock.read_log()
    );
}

/// Once the parent's pull request is merged its work is in the
/// branch that pull request targeted, and so is this one's. That
/// branch is held to the same rules as the parent: the default
/// branch is used as it is, another branch only while it is on the
/// remote and its own pull request is open or absent, and one that
/// was merged in turn is followed to where it went.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_task_whose_parent_was_merged_targets_where_its_work_landed() {
    let _guard = PATH_LOCK.lock().await;
    let cases = [
        (
            "merged into the default branch",
            vec![merged_into("task-parent", "main")],
            vec![],
            "main",
        ),
        (
            "merged into a branch that was merged into the default branch",
            vec![
                merged_into("task-parent", "task-grand"),
                merged_into("task-grand", "main"),
            ],
            vec![],
            "main",
        ),
        (
            "merged into a branch whose pull request is open",
            vec![
                merged_into("task-parent", "task-grand"),
                pr_of(
                    "task-grand",
                    r#"[{"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
                ),
            ],
            vec!["task-grand"],
            "task-grand",
        ),
        (
            "merged into a pushed branch with no pull request",
            vec![merged_into("task-parent", "release/2")],
            vec!["release/2"],
            "release/2",
        ),
    ];
    for (name, answers, pushed, expected_base) in cases {
        let repo = stacked_repo(false);
        for branch in pushed {
            publish(&repo, branch);
        }
        let mock = MockGh::setup_answering(
            "https://github.com/testorg/testrepo/pull/14",
            r#"{"state":"OPEN"}"#,
            &answers,
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_origin_task(&state, &repo, stacked_on_parent(), true).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(
            result.as_deref(),
            Ok("https://github.com/testorg/testrepo/pull/14"),
            "{name}"
        );
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                expected_base.into()
            ]),
            "{name}: {}",
            mock.read_log()
        );
    }
}

/// Every stacked case SlashIt cannot open truthfully is refused
/// before the task's branch is pushed, and nothing reaches
/// `gh pr create`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_task_whose_base_cannot_be_known_is_refused_before_anything_is_pushed() {
    let _guard = PATH_LOCK.lock().await;
    struct Case {
        name: &'static str,
        answers: Vec<(String, String)>,
        pushed: &'static [&'static str],
        origin: Option<crate::domain::BranchOrigin>,
        expected: &'static str,
    }
    let closed = r#"[{"state":"CLOSED","baseRefName":"main","isCrossRepository":false}]"#;
    let open = r#"[{"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#;
    let cases = [
        Case {
            name: "parent closed unmerged",
            answers: vec![pr_of("task-parent", closed)],
            pushed: &["task-parent"],
            origin: stacked_on_parent(),
            expected: "closed without being merged",
        },
        Case {
            name: "parent not on origin",
            answers: vec![],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "task-parent is not on origin",
        },
        Case {
            name: "parent open but not on origin",
            answers: vec![pr_of("task-parent", open)],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "task-parent is not on origin",
        },
        Case {
            name: "gh cannot answer",
            answers: vec![(
                "pr list --head task-parent --state all --limit 30 --json number,state,baseRefName,isCrossRepository"
                    .to_string(),
                "echo 'HTTP 502' >&2; exit 1".to_string(),
            )],
            pushed: &["task-parent"],
            origin: stacked_on_parent(),
            expected: "HTTP 502",
        },
        Case {
            name: "merge base deleted",
            answers: vec![merged_into("task-parent", "task-grand")],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "task-grand is not on origin",
        },
        Case {
            name: "merge base closed unmerged",
            answers: vec![merged_into("task-parent", "task-grand"), pr_of("task-grand", closed)],
            pushed: &["task-grand"],
            origin: stacked_on_parent(),
            expected: "closed without being merged",
        },
        Case {
            name: "merge bases in a cycle",
            answers: vec![
                merged_into("task-parent", "task-grand"),
                merged_into("task-grand", "task-parent"),
            ],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "leads back to",
        },
        Case {
            name: "merge chain too long",
            answers: vec![
                merged_into("task-parent", "s1"),
                merged_into("s1", "s2"),
                merged_into("s2", "s3"),
                merged_into("s3", "s4"),
                merged_into("s4", "s5"),
            ],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "more than 5",
        },
        Case {
            name: "merge base not a branch name",
            answers: vec![merged_into("task-parent", "-evil")],
            pushed: &[],
            origin: stacked_on_parent(),
            expected: "GitHub reported \"-evil\"",
        },
        Case {
            name: "legacy task with a dependency",
            answers: vec![],
            pushed: &["task-parent"],
            origin: None,
            expected: "gh pr create --base",
        },
    ];
    for Case {
        name,
        answers,
        pushed,
        origin,
        expected,
    } in cases
    {
        let repo = stacked_repo(false);
        for branch in pushed {
            publish(&repo, branch);
        }
        let mock = MockGh::setup_answering(
            "https://github.com/testorg/testrepo/pull/15",
            r#"{"state":"OPEN"}"#,
            &answers,
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_origin_task(&state, &repo, origin, true).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        let error = result.expect_err(name);
        assert!(error.contains(expected), "{name}: {error}");
        assert_eq!(
            repo.remote_has_branch("task-branch"),
            None,
            "{name}: nothing may be pushed"
        );
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            None,
            "{name}: {}",
            mock.read_log()
        );
        let tasks = state.task.tasks.read().await;
        assert_eq!(tasks[&task_id].status, TaskStatus::Done, "{name}");
        assert!(tasks[&task_id].pr_url.is_none(), "{name}");
    }
}

/// A task recorded as started from the default base before SlashIt
/// kept which branch that was, and one recorded before origins were
/// kept that has no dependency, get exactly the `gh pr create` they
/// always did: no `--base`, so GitHub's default. Which branch that
/// was is not re-derived from what GitHub says now. A dependency on
/// a task started from the default base does not change that; the
/// stack is what was recorded, not what the dependencies say now.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unstacked_task_opens_its_pull_request_against_the_default_branch() {
    let _guard = PATH_LOCK.lock().await;
    for (origin, with_dependency) in [
        (
            Some(crate::domain::BranchOrigin::DefaultBase { branch: None }),
            false,
        ),
        (
            Some(crate::domain::BranchOrigin::DefaultBase { branch: None }),
            true,
        ),
        (None, false),
    ] {
        let repo = stacked_repo(false);
        let mock = MockGh::setup(
            "https://github.com/testorg/testrepo/pull/16",
            r#"{"state":"OPEN"}"#,
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_origin_task(&state, &repo, origin.clone(), with_dependency).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(
            result.as_deref(),
            Ok("https://github.com/testorg/testrepo/pull/16"),
            "{origin:?}"
        );
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec!["--head".into(), "task-branch".into()]),
            "{origin:?}: {}",
            mock.read_log()
        );
        assert!(!mock.read_log().contains("task-parent"), "{origin:?}");
    }
}

/// A task SlashIt started from `origin/<D>` opens its pull request
/// against `D` explicitly, whatever GitHub reports as the default
/// branch by the time the pull request is opened, and with or
/// without a dependency.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_task_started_from_a_resolved_default_base_opens_its_pull_request_against_it() {
    let _guard = PATH_LOCK.lock().await;
    for with_dependency in [false, true] {
        let repo = stacked_repo(false);
        let mock = MockGh::setup(
            "https://github.com/testorg/testrepo/pull/18",
            r#"{"state":"OPEN"}"#,
        );
        let (state, _tmp) = build_test_state().await;
        let origin = Some(crate::domain::BranchOrigin::DefaultBase {
            branch: Some("main".to_string()),
        });
        let task_id = seed_origin_task(&state, &repo, origin, with_dependency).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(
            result.as_deref(),
            Ok("https://github.com/testorg/testrepo/pull/18")
        );
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
            "{with_dependency}: {}",
            mock.read_log()
        );
    }
}

/// The pull request each of the lookups that link an already-open
/// pull request to a task finds, when `gh` lists `json` for
/// `task-branch`: the lenient one first, then the strict one.
#[cfg(unix)]
async fn existing_pr_lookups(
    json: &str,
) -> (
    Result<Option<String>, String>,
    Result<Option<String>, String>,
    String,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let working_dir = dir.path().to_str().unwrap();
    let mock = MockGh::setup_answering("unused", "{}", &[any_pr_list_of("task-branch", json)]);
    let lenient = find_existing_pr_for_branch(working_dir, "task-branch").await;
    let strict = find_existing_pr_for_branch_strict(working_dir, "task-branch").await;
    (lenient, strict, mock.read_log())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_lenient_existing_pr_lookup_refuses_an_empty_branch_before_asking_gh() {
    let _guard = PATH_LOCK.lock().await;
    let mock = MockGh::setup("unused", "{}");
    let dir = tempfile::tempdir().expect("tempdir");

    let result = find_existing_pr_for_branch(dir.path().to_str().unwrap(), " \t").await;

    assert_eq!(result, Err("Task branch is empty".to_string()));
    assert!(
        !mock.read_log().contains("pr\nlist"),
        "{log}",
        log = mock.read_log()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_pr_lookup_is_bounded_when_gh_stops_answering() {
    let _guard = PATH_LOCK.lock().await;
    let branch = "task-branch";
    let args = format!(
        "pr list --head {branch} --state all --limit {PR_LOOKUP_LIMIT} --json url,headRefName,isCrossRepository"
    );
    let mock = MockGh::setup_answering("unused", "{}", &[(args, "sleep 5".into())]);
    let dir = tempfile::tempdir().expect("tempdir");
    let started = std::time::Instant::now();

    let error = list_existing_prs(
        dir.path().to_str().unwrap(),
        branch,
        std::time::Duration::from_millis(50),
    )
    .await
    .expect_err("a timed-out lookup is not an empty PR list");

    assert!(error.contains("deadline"), "{error}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    assert!(
        mock.read_log().contains("pr\nlist"),
        "gh was not called: {}",
        mock.read_log()
    );
}

/// `gh pr list --head` matches the head branch by name only, so a
/// pull request from a fork whose branch has the same name as the
/// task's is listed too. It is not the task's, and neither lookup
/// that links an existing pull request to a task takes it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_existing_pr_lookups_pass_over_a_same_named_fork_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let (lenient, strict, log) = existing_pr_lookups(
        r#"[{"url":"https://github.com/testorg/testrepo/pull/90","isCrossRepository":true}]"#,
    )
    .await;

    assert_eq!(lenient, Ok(None), "{log}");
    assert_eq!(strict, Ok(None), "{log}");
}

/// The task's own pull request is still found, and both lookups ask
/// `gh` which pull requests come from a fork, listing past the
/// newest so that forks' cannot hide it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_existing_pr_lookups_find_the_tasks_own_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let own = "https://github.com/testorg/testrepo/pull/91";
    let (lenient, strict, log) = existing_pr_lookups(&format!(
        r#"[{{"url":"{own}","headRefName":"task-branch","isCrossRepository":false}}]"#
    ))
    .await;

    assert_eq!(lenient, Ok(Some(own.to_string())), "{log}");
    assert_eq!(strict, Ok(Some(own.to_string())), "{log}");
    assert_eq!(
        log.matches(
            "\npr\nlist\n--head\ntask-branch\n--state\nall\n--limit\n30\n--json\n\
                     url,headRefName,isCrossRepository\n---END-ARGS---"
        )
        .count(),
        2,
        "{log}"
    );
}

/// Listed after a newer pull request from a same-named fork branch,
/// the task's own pull request is the one found.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_existing_pr_lookups_prefer_the_tasks_own_pull_request_over_a_newer_fork_one() {
    let _guard = PATH_LOCK.lock().await;
    let own = "https://github.com/testorg/testrepo/pull/92";
    let (lenient, strict, log) = existing_pr_lookups(&format!(
        r#"[{{"url":"https://github.com/testorg/testrepo/pull/93","isCrossRepository":true}},{{"url":"{own}","headRefName":"task-branch","isCrossRepository":false}}]"#
    ))
    .await;

    assert_eq!(lenient, Ok(Some(own.to_string())), "{log}");
    assert_eq!(strict, Ok(Some(own.to_string())), "{log}");
}

/// A listed pull request that does not say whether it comes from a
/// fork can be neither linked to the task nor skipped as a fork's,
/// so both lookups fail, as they do on output they cannot parse.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_existing_pr_lookups_fail_on_a_pull_request_listed_without_its_fork_status() {
    let _guard = PATH_LOCK.lock().await;
    let (lenient, strict, log) =
        existing_pr_lookups(r#"[{"url":"https://github.com/testorg/testrepo/pull/94"}]"#).await;

    let strict = strict.expect_err("an entry of unknown origin must not be linked");
    assert!(strict.contains("isCrossRepository"), "{strict}\n{log}");
    let lenient = lenient.expect_err("an entry of unknown origin must not be linked");
    assert!(lenient.contains("isCrossRepository"), "{lenient}\n{log}");
}

/// A full list of pull requests from forks may hide the task's own
/// further back. Reading that as none could open a second pull
/// request for the task, so both lookups fail.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_existing_pr_lookups_fail_on_a_full_list_of_fork_pull_requests() {
    let _guard = PATH_LOCK.lock().await;
    let fork = r#"{"url":"https://github.com/testorg/testrepo/pull/95","isCrossRepository":true}"#;
    let (lenient, strict, log) =
        existing_pr_lookups(&format!("[{}]", vec![fork; 30].join(","))).await;

    let strict = strict.expect_err("the task's own pull request may be past the list");
    assert!(strict.contains("all from forks"), "{strict}\n{log}");
    let lenient = lenient.expect_err("the task's own pull request may be past the list");
    assert!(lenient.contains("all from forks"), "{lenient}\n{log}");
}

/// Phase 7: `bulk_create_prs` is `create_pr_inner` called once per task
/// id with no divergent resolution logic of its own (confirmed by
/// reading its body: a loop over `create_pr_inner`, nothing else that
/// touches a workspace or a branch) -- `#[tauri::command]` is the only
/// thing standing between it and this test, so this drives its exact
/// loop body directly and proves two Done, worktree-less tasks in
/// different repositories both get the same repository-level
/// treatment as the single-task path, with no shared mutable state
/// leaking between them.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn bulk_create_prs_applies_the_same_contract_as_create_pr() {
    let _guard = PATH_LOCK.lock().await;
    let repo_a = RepoFixture::new();
    let sha_a = repo_a.seed_task_branch_and_dirty_unrelated_checkout("task-a");
    let repo_b = RepoFixture::new();
    let sha_b = repo_b.seed_task_branch_and_dirty_unrelated_checkout("task-b");

    let mock = MockGh::setup(
        "https://github.com/testorg/testrepo/pull/7",
        r#"{"state":"OPEN"}"#,
    );

    let (state, _tmp) = build_test_state().await;
    let task_a = seed_task(
        &state,
        repo_a.checkout.to_str().unwrap(),
        Some("task-a"),
        TaskStatus::Done,
    )
    .await;
    let task_b = seed_task(
        &state,
        repo_b.checkout.to_str().unwrap(),
        Some("task-b"),
        TaskStatus::Done,
    )
    .await;

    let outcomes = bulk_create_prs_inner(&state, &[task_a.to_string(), task_b.to_string()]).await;

    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes.iter().all(|o| o.error.is_none() && o.pr_url.is_some()),
        "both Done, worktree-less tasks must succeed under the repository-level contract: {outcomes:?}"
    );

    assert_eq!(
        repo_a.remote_has_branch("task-a").as_deref(),
        Some(sha_a.as_str())
    );
    assert_eq!(
        repo_b.remote_has_branch("task-b").as_deref(),
        Some(sha_b.as_str())
    );

    let log = mock.read_log();
    let create_calls = log.matches("pr\ncreate").count();
    assert_eq!(
        create_calls, 2,
        "each task must reach exactly one gh pr create: {log}"
    );
}

// A stacked task whose parent's pull request has been merged into the
// default branch, and whose own branch has never left the machine, is
// restacked onto the default branch before its first pull request is
// opened, so that pull request holds only the task's own commits.
// Every test here builds real histories: a bare `origin`, a checkout,
// the task's own Git worktree, and a second clone standing in for
// GitHub that lands the parent on `main` by squash, by rebase or with
// a merge commit. Only `gh` is faked.
#[cfg(unix)]
mod stack_restack;

// ──────────────────────────────────────────────
// Unit 5C3: PR command ownership.
//
// `run_claude_pr_helper` used to spawn a real `claude` subprocess with
// no admission permit, no cancellation owner and no same-task
// exclusivity, and `link_pr_to_task`/`refresh_task_pr_state` could
// write `TaskStatus::PrCreated` over a task whose execution/review/
// PR-helper flow was still alive. These tests prove the fixes: a
// real fake `claude` (leader + a genuine descendant `sleep`,
// process-group owned exactly like `ClaudeRunner`'s execution/review
// callers), a real fake `gh`, and the shared
// `crate::test_helpers::PATH_LOCK` this whole file already
// serializes PATH mutation on. Nested inside `repo_level_pr_creation`
// to reuse its fixtures (`RepoFixture`, `MockGh`, `build_test_state`,
// `seed_task`, `PATH_LOCK`, `write_executable`) rather than
// duplicating them.
// ──────────────────────────────────────────────
#[cfg(unix)]
mod pr_command_ownership;

/// The lookup takes a pull request only when GitHub names the branch
/// as its head. Another head, or none, is an error, never "this
/// branch has no pull request"; so is an own entry without a URL.
#[test]
fn the_existing_pr_lookup_verifies_the_head_branch_it_was_asked_for() {
    let url = "https://github.com/testorg/testrepo/pull/5";
    let own = |head: &str| {
        format!(r#"[{{"url":"{url}","headRefName":"{head}","isCrossRepository":false}}]"#)
    };
    assert_eq!(
        delivery_pr_url(own("task-branch").as_bytes(), "task-branch"),
        Ok(Some(url.to_string()))
    );
    assert_eq!(delivery_pr_url(b"[]", "task-branch"), Ok(None));

    let other =
        delivery_pr_url(own("task-other").as_bytes(), "task-branch").expect_err("another head");
    assert!(other.contains("whose head is task-other"), "{other}");
    let unnamed = format!(r#"[{{"url":"{url}","isCrossRepository":false}}]"#);
    let unnamed = delivery_pr_url(unnamed.as_bytes(), "task-branch").expect_err("no head");
    assert!(
        unnamed.contains("did not report the head branch"),
        "{unnamed}"
    );
    let no_url = br#"[{"headRefName":"task-branch","isCrossRepository":false}]"#;
    let no_url = delivery_pr_url(no_url, "task-branch").expect_err("no URL");
    assert!(no_url.contains("did not report the URL"), "{no_url}");
}

/// What the remote and GitHub actually hold decides what a delivery
/// records, not what `git push` or `gh pr create` reported. Failures
/// are injected deterministically: a `git` that stands in for the
/// real one only inside the future under test (see
/// [`test_programs::scope`]), and a fake `gh` whose answers are
/// switched by files between attempts.
#[cfg(unix)]
mod remote_outcome_integrity {
    use super::*;
    use crate::test_helpers::FakeProgram;

    const PR_URL: &str = "https://github.com/testorg/testrepo/pull/41";
    /// A pull request from somebody's fork, whose branch has the task
    /// branch's name.
    const FORK_PR_URL: &str = "https://github.com/testorg/testrepo/pull/99";
    const BRANCH: &str = "task-branch";

    /// A fake `gh` that keeps the pull request it opened in a file.
    /// Behaviour is chosen by files in `state`:
    ///
    /// - `create_mode` (`ok`, `lost`, `refused`, `refused_http`, `moved`,
    ///   `garbled`): `lost` opens the pull request and then reports a
    ///   server error, as a response lost on the way back does, and
    ///   `graphql_timeout` does the same with a GraphQL error that is not
    ///   a refusal;
    ///   `refused` and `refused_http` are GitHub's own rejections, which
    ///   open nothing; `moved` opens it after
    ///   moving the remote branch to the commit named in `moved_to`;
    ///   `garbled` opens it and answers with text that is not its URL;
    /// - `fork_pr_listed`: `pr list` also lists a pull request from a
    ///   fork's same-named branch, newer than any other;
    /// - `repo_view` (holding JSON): the answer to `repo view --json
    ///   nameWithOwner`, otherwise an empty object;
    /// - `pr_view` (holding JSON): the answer to `pr view <url> --json
    ///   ...headRefOid...`, otherwise an empty object;
    /// - `list_hides_created`: `pr list` answers that there is no pull
    ///   request even once one exists, as a listing that has not caught
    ///   up with a pull request just opened does;
    /// - `list_fails_after_attempt`: `pr list` fails once `pr create`
    ///   has been run, whether or not it opened anything;
    /// - `list_fails`: every `pr list` fails;
    /// - `list_fails_after_push`: `pr list` fails once the remote has
    ///   the branch;
    /// - `list_fails_after_create`: `pr list` fails once the pull
    ///   request exists;
    /// - `block_after_push` (holding a path): once the remote has the
    ///   branch, `pr list` replaces that path with a regular file, as
    ///   `block_task_persistence` does, so every task write after the
    ///   push fails.
    struct Gh {
        fake: FakeProgram,
        state: tempfile::TempDir,
    }

    impl Gh {
        async fn install(remote: &Path) -> Self {
            let state = tempfile::tempdir().expect("tempdir");
            let s = state.path().display().to_string();
            let remote = remote.display().to_string();
            let own = format!(
                r#"{{"url":"{PR_URL}","headRefName":"{BRANCH}","isCrossRepository":false}}"#
            );
            let fork = format!(
                r#"{{"url":"{FORK_PR_URL}","headRefName":"{BRANCH}","isCrossRepository":true}}"#
            );
            let body = format!(
                r#"has_branch() {{ git --git-dir={remote} rev-parse -q --verify refs/heads/{BRANCH} >/dev/null 2>&1; }}
case "$*" in
  'repo view --json defaultBranchRef') printf '%s' '{{"defaultBranchRef":{{"name":"main"}}}}' ;;
  'repo view --json nameWithOwner'|'repo view --json nameWithOwner,url') if [ -f {s}/repo_view ]; then cat {s}/repo_view; else printf '{{}}'; fi ;;
  *'pr list'*)
    if [ -f {s}/list_fails ]; then echo 'error connecting to api.github.com' >&2; exit 1; fi
    if [ -f {s}/list_fails_after_push ] && has_branch; then echo 'error connecting to api.github.com' >&2; exit 1; fi
    if [ -f {s}/list_fails_after_create ] && [ -f {s}/created ]; then echo 'error connecting to api.github.com' >&2; exit 1; fi
    if [ -f {s}/list_fails_after_attempt ] && [ -f {s}/attempted ]; then echo 'error connecting to api.github.com' >&2; exit 1; fi
    if [ -f {s}/block_after_push ] && has_branch; then rm -rf "$(cat {s}/block_after_push)"; printf 'not a directory' > "$(cat {s}/block_after_push)"; fi
    if [ -f {s}/created ] && [ ! -f {s}/list_hides_created ]; then
      if [ -f {s}/fork_pr_listed ]; then printf '%s' '[{fork},{own}]'; else printf '%s' '[{own}]'; fi
    elif [ -f {s}/fork_pr_listed ]; then printf '%s' '[{fork}]'; else printf '[]'; fi ;;
  *'pr create'*)
    touch {s}/attempted
    case "$(cat {s}/create_mode 2>/dev/null || echo ok)" in
      ok) touch {s}/created; printf '%s' '{PR_URL}' ;;
      lost) touch {s}/created; echo 'HTTP 502: Bad Gateway (https://api.github.com/graphql)' >&2; exit 1 ;;
      refused) echo 'pull request create failed: GraphQL: No commits between main and {BRANCH}' >&2; exit 1 ;;
      graphql_timeout) touch {s}/created; echo "pull request create failed: GraphQL: We couldn't respond to your request in time. Sorry about that. (createPullRequest)" >&2; exit 1 ;;
      leaky) touch {s}/created; echo "error: could not reach 'https://x-access-token:SECRET@ghe.corp/o/r.git': connection reset" >&2; exit 1 ;;
      refused_http) echo 'HTTP 422: Validation Failed (https://api.github.com/repos/testorg/testrepo/pulls)' >&2; exit 1 ;;
      moved) git --git-dir={remote} update-ref refs/heads/{BRANCH} "$(cat {s}/moved_to)"; touch {s}/created; printf '%s' '{PR_URL}' ;;
      garbled) touch {s}/created; printf '%s' 'created' ;;
    esac ;;
  *'pr view'*headRefOid*) if [ -f {s}/pr_view ]; then cat {s}/pr_view; else printf '{{}}'; fi ;;
  *'pr view'*) printf '%s' '{{"state":"OPEN"}}' ;;
  *) printf '{{}}' ;;
esac"#
            );
            let fake = FakeProgram::install("gh", &body).await;
            Gh { fake, state }
        }

        fn set(&self, flag: &str, value: &str) {
            std::fs::write(self.state.path().join(flag), value).unwrap();
        }

        fn unset(&self, flag: &str) {
            let _ = std::fs::remove_file(self.state.path().join(flag));
        }

        fn creates(&self) -> usize {
            self.fake
                .invocations()
                .lines()
                .filter(|l| l.starts_with("gh pr create"))
                .count()
        }
    }

    /// A `git` in place of the real one for the future it is scoped
    /// to: `push` and `ls-remote` run `push` and `ls_remote` (shell),
    /// everything else is the real `git`.
    fn git_standing_in(dir: &Path, real: &Path, push: &str, ls_remote: &str) -> PathBuf {
        let real = real.display();
        let script = format!(
            "#!/bin/sh\nsub=''\nfor a in \"$@\"; do case \"$a\" in --git-dir=*) ;; *) sub=\"$a\"; break ;; esac; done\ncase \"$sub\" in\n  push) {push} ;;\n  ls-remote) {ls_remote} ;;\nesac\nexec {real} \"$@\"\n"
        );
        let path = dir.join("git");
        write_executable(&path, &script);
        path
    }

    /// Runs the real push, then reports a failure, as a push whose
    /// confirmation is lost on the way back does.
    fn push_lands_then_fails(real: &Path) -> String {
        format!(
            "{} \"$@\" >/dev/null 2>&1; echo 'error: RPC failed; curl 56 Recv failure: Connection reset by peer' >&2; exit 1",
            real.display()
        )
    }

    const PUSH_FAILS: &str =
        "echo 'fatal: unable to access the remote: Could not resolve host' >&2; exit 128";
    const LS_REMOTE_FAILS: &str =
        "echo 'fatal: unable to access the remote: Could not resolve host' >&2; exit 128";
    /// Hands the subcommand on to the real `git`.
    const REAL: &str = ":";

    fn real_git(gh: &Gh) -> PathBuf {
        gh.fake.original("git").expect("git is installed")
    }

    /// The task as the board file holds it, which is what a restart
    /// loads.
    async fn on_disk(state: &crate::AppState, task_id: Uuid) -> Task {
        let project_id = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .unwrap()
            .project_id;
        state
            .storage
            .load_project_tasks(project_id)
            .expect("read the board back")
            .into_iter()
            .find(|t| t.id == task_id)
            .expect("the task is on disk")
    }

    async fn in_memory(state: &crate::AppState, task_id: Uuid) -> Task {
        state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .cloned()
            .unwrap()
    }

    /// Neither in memory nor on disk does the task claim a pull request
    /// or an outstanding request for one.
    async fn assert_nothing_recorded(state: &crate::AppState, task_id: Uuid) {
        for task in [
            in_memory(state, task_id).await,
            on_disk(state, task_id).await,
        ] {
            assert_eq!(task.pr_url, None);
            assert_eq!(task.status, TaskStatus::Done);
            assert_eq!(task.pr_create_unconfirmed, None);
        }
    }

    /// The task holds the pull request, as delivered, and nothing
    /// unconfirmed, in memory and on disk.
    async fn assert_delivered(state: &crate::AppState, task_id: Uuid) {
        for task in [
            in_memory(state, task_id).await,
            on_disk(state, task_id).await,
        ] {
            assert_eq!(task.pr_url.as_deref(), Some(PR_URL));
            assert_eq!(task.status, TaskStatus::PrCreated);
            assert_eq!(task.pr_create_unconfirmed, None);
        }
    }

    const OTHER_PR_URL: &str = "https://github.com/testorg/testrepo/pull/7";

    async fn link_task(state: &crate::AppState, task_id: Uuid, url: &str) {
        let url = url.to_string();
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &move |staged| {
            staged.get_mut(&task_id).expect("the seeded task").pr_url = Some(url.clone());
        })
        .await
        .expect("the link is recorded");
    }

    /// (a) An empty listing is no reason to open a second pull request
    /// while the task is linked to one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_listing_with_a_linked_pr_is_refused_before_any_mutation() {
        let (repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        link_task(&state, task_id, OTHER_PR_URL).await;

        let error = create(&state, task_id, None)
            .await
            .expect_err("the linked pull request is not replaced");

        assert!(error.contains(OTHER_PR_URL), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(repo.remote_has_branch(BRANCH), None, "nothing was pushed");
        let task = in_memory(&state, task_id).await;
        assert_eq!(task.pr_url.as_deref(), Some(OTHER_PR_URL));
        assert_eq!(task.pr_create_unconfirmed, None);
    }

    /// (b) Discovery naming another pull request than the linked one is
    /// refused, and the link is kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_of_a_different_pr_than_the_linked_one_is_refused() {
        let (repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("created", "");
        link_task(&state, task_id, OTHER_PR_URL).await;

        let error = create(&state, task_id, None)
            .await
            .expect_err("the link is not overwritten");

        assert!(error.contains(OTHER_PR_URL) && error.contains(PR_URL), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(repo.remote_has_branch(BRANCH), None, "nothing was pushed");
        assert_eq!(
            in_memory(&state, task_id).await.pr_url.as_deref(),
            Some(OTHER_PR_URL)
        );
    }

    /// (c) With no linked pull request, first publication still opens one.
    #[tokio::test(flavor = "multi_thread")]
    async fn first_publication_without_a_linked_pr_still_opens_one() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// (d) Discovery naming the linked pull request is the supported
    /// same-pull-request path and still succeeds, with no second one.
    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_of_the_linked_pr_still_publishes_to_it() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("created", "");
        link_task(&state, task_id, PR_URL).await;

        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            in_memory(&state, task_id).await.pr_url.as_deref(),
            Some(PR_URL)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_pr_listing_cannot_bypass_an_unresolved_publication() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let pending = crate::domain::publication::PrPublication::pending(
            Uuid::new_v4(),
            sha,
            BRANCH.into(),
            PR_URL.into(),
            None,
            chrono::Utc::now(),
        );
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &|staged| {
            staged.get_mut(&task_id).unwrap().pr_publication = Some(pending.clone());
        })
        .await
        .expect("the earlier pending publication is durable");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the empty listing does not settle the earlier push");

        assert!(error.contains("still unsettled"), "{error}");
        assert_eq!(repo.remote_has_branch(BRANCH), None, "no second push");
        assert_eq!(gh.creates(), 0, "no PR creation request");
        assert_eq!(
            in_memory(&state, task_id).await.pr_publication,
            Some(pending.clone())
        );
        assert_eq!(on_disk(&state, task_id).await.pr_publication, Some(pending));
    }

    /// A push that reached the remote but reported failure is a push
    /// that happened: the remote holds the commit, so exactly one pull
    /// request is opened and recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_that_lands_but_reports_failure_is_read_back_and_delivered() {
        let (repo, sha, gh, state, _tmp, task_id, bin) = setup().await;
        let real = real_git(&gh);
        let git = git_standing_in(bin.path(), &real, &push_lands_then_fails(&real), REAL);

        let url = create(&state, task_id, Some(git))
            .await
            .expect("the remote holds the commit");

        assert_eq!(url, PR_URL);
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// A push that failed and left the remote without the commit is a
    /// failure, with git's own reason, and nothing is asked of GitHub
    /// beyond the lookup that came before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_that_fails_and_changes_nothing_opens_no_pull_request() {
        let (repo, _sha, gh, state, _tmp, task_id, bin) = setup().await;
        let git = git_standing_in(bin.path(), &real_git(&gh), PUSH_FAILS, REAL);

        let error = create(&state, task_id, Some(git))
            .await
            .expect_err("nothing was pushed");

        assert!(error.contains("git push failed"), "{error}");
        assert!(error.contains("Could not resolve host"), "{error}");
        assert_eq!(repo.remote_has_branch(BRANCH), None);
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_nothing_recorded(&state, task_id).await;
    }

    /// A push whose outcome cannot be read back is neither a success
    /// nor a failure. Nothing is opened; pushing the same commit again
    /// is safe, so the next attempt delivers it once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_whose_remote_cannot_be_read_back_is_unknown_and_a_retry_delivers_once() {
        let (repo, sha, gh, state, _tmp, task_id, bin) = setup().await;
        let real = real_git(&gh);
        let git = git_standing_in(
            bin.path(),
            &real,
            &push_lands_then_fails(&real),
            LS_REMOTE_FAILS,
        );

        let error = create(&state, task_id, Some(git))
            .await
            .expect_err("the push is unconfirmed");

        assert!(error.contains("cannot tell whether"), "{error}");
        assert!(error.contains(&sha), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str()),
            "it did land"
        );
        assert_nothing_recorded(&state, task_id).await;

        let url = create(&state, task_id, None)
            .await
            .expect("the retry confirms and delivers");
        assert_eq!(url, PR_URL);
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// A push that reported success while the remote does not hold the
    /// commit is not delivered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_that_reports_success_without_the_commit_on_the_remote_opens_nothing() {
        let (repo, _sha, gh, state, _tmp, task_id, bin) = setup().await;
        let git = git_standing_in(bin.path(), &real_git(&gh), "exit 0", REAL);

        let error = create(&state, task_id, Some(git))
            .await
            .expect_err("the remote lacks the commit");

        assert!(error.contains("reported success"), "{error}");
        assert!(error.contains("missing"), "{error}");
        assert_eq!(repo.remote_has_branch(BRANCH), None);
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_nothing_recorded(&state, task_id).await;
    }

    /// A lookup that fails is not an answer that the branch has no
    /// pull request: nothing is pushed or opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_lookup_is_never_read_as_no_pull_request() {
        let (repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("list_fails", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub could not be asked");

        assert!(error.contains("could not be asked"), "{error}");
        assert_eq!(repo.remote_has_branch(BRANCH), None, "nothing was pushed");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_nothing_recorded(&state, task_id).await;
    }

    /// The same after the push: the branch is on the remote, the lookup
    /// fails, and no pull request is opened until GitHub answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lookup_that_fails_after_the_push_opens_nothing_until_github_answers() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("list_fails_after_push", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub could not be asked");

        assert!(
            error.contains(&format!("{BRANCH} is on the remote at {sha}")),
            "{error}"
        );
        assert!(error.contains("could not be asked"), "{error}");
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_nothing_recorded(&state, task_id).await;

        gh.unset("list_fails_after_push");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// `gh pr create` opened the pull request and its answer was lost.
    /// The lookup that follows finds it, so it is delivered, once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_whose_creation_reported_failure_is_found_and_delivered() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");

        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// GitHub refused to open the pull request, and says the branch has
    /// none: a confirmed failure, with its reason, and the record of
    /// the request is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_creation_that_github_confirms_is_a_failure_and_leaves_no_record() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "refused");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub refused");

        assert!(error.contains("No commits between"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_nothing_recorded(&state, task_id).await;
    }

    /// The answer to `gh pr create` was lost and GitHub cannot be asked
    /// afterwards: the outcome is unknown, the task says so on disk,
    /// and the retry finds the pull request rather than opening a
    /// second one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_creation_is_recorded_and_a_retry_does_not_open_a_second_pull_request() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");
        gh.set("list_fails_after_create", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");

        assert!(
            error.contains("cannot tell whether a pull request"),
            "{error}"
        );
        assert!(error.contains("records this as unconfirmed"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        for task in [
            in_memory(&state, task_id).await,
            on_disk(&state, task_id).await,
        ] {
            let unconfirmed = task
                .pr_create_unconfirmed
                .expect("the request is recorded as unconfirmed");
            assert_eq!(
                (unconfirmed.branch.as_str(), unconfirmed.commit.as_str()),
                (BRANCH, sha.as_str())
            );
            assert_eq!(
                task.pr_url, None,
                "a pull request that is not confirmed is not linked"
            );
            assert_eq!(task.status, TaskStatus::Done);
        }

        // GitHub answers again. Asking once more, and once more after
        // that, opens nothing: the pull request is found and linked.
        gh.unset("list_fails_after_create");
        gh.set("create_mode", "ok");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(
            gh.creates(),
            1,
            "the retries must find the pull request: {}",
            gh.fake.invocations()
        );
        assert_delivered(&state, task_id).await;
    }

    /// A pull request opened while its branch moved away from the
    /// commit that was confirmed is not taken as delivering that
    /// commit: its URL is reported, and the task keeps the request as
    /// unconfirmed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_opened_after_its_branch_moved_is_not_taken_as_delivered() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let elsewhere = git(&repo.checkout, &["rev-parse", "main"]);
        gh.set("create_mode", "moved");
        gh.set("moved_to", &elsewhere);

        let error = create(&state, task_id, None)
            .await
            .expect_err("the commit is not confirmed");

        assert!(error.contains(PR_URL), "{error}");
        assert!(
            error.contains(&format!("could not confirm that it carries {sha}")),
            "{error}"
        );
        assert!(error.contains(&elsewhere), "{error}");
        let task = on_disk(&state, task_id).await;
        assert_eq!(task.pr_url, None);
        assert_eq!(task.pr_create_unconfirmed.map(|u| u.commit), Some(sha));
    }

    /// The approved delivery takes the same path: an unknown creation
    /// keeps the approval, records the request as unconfirmed beside
    /// the delivery's reason, and retrying the delivery links the one
    /// pull request. Pushes go to a push URL that differs from the
    /// fetch URL, and the read-back follows the push URL.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_approved_delivery_is_recorded_and_its_retry_opens_no_second_pull_request() {
        use crate::commands::human_review::{approve_shown, retry_delivery, PrDelivery};
        let repo = RepoFixture::new();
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
        git(&repo.checkout, &["branch", BRANCH, "main"]);
        let sha = git(&repo.checkout, &["rev-parse", BRANCH]);
        let gh = Gh::install(&repo.remote).await;
        gh.set("create_mode", "lost");
        gh.set("list_fails_after_create", "");
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(
            &state,
            repo.checkout.to_str().unwrap(),
            Some(BRANCH),
            TaskStatus::HumanReview,
        )
        .await;

        let outcome = approve_shown(&state, task_id, true)
            .await
            .expect("the approval is recorded");

        let Some(PrDelivery::Failed { reason }) = outcome.pr else {
            panic!("the delivery is unconfirmed: {:?}", outcome.pr);
        };
        assert!(
            reason.contains("cannot tell whether a pull request"),
            "{reason}"
        );
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        let task = on_disk(&state, task_id).await;
        assert!(task.human_review.is_approved(), "the approval stands");
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert_eq!(
            task.pr_create_unconfirmed.map(|u| u.commit),
            Some(sha.clone())
        );

        gh.unset("list_fails_after_create");
        let retried = retry_delivery(&state, task_id).await.expect("asked");
        assert_eq!(
            retried.pr,
            Some(PrDelivery::Created {
                url: PR_URL.to_string()
            })
        );
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        let task = on_disk(&state, task_id).await;
        assert_eq!(task.status, TaskStatus::PrCreated);
        assert_eq!(task.pr_create_unconfirmed, None);
    }

    /// A push the gate refuses never reached git, so a commit that an
    /// earlier attempt already put on the remote must not stand in for
    /// it. The approval is withdrawn in the window between the reads and
    /// the gate; the remote already holds the approved commit; no pull
    /// request is opened and nothing is recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_withdrawn_approval_is_not_overruled_by_a_commit_already_on_the_remote() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        git(&repo.checkout, &["push", "-q", "origin", BRANCH]);
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &|staged| {
            let task = staged.get_mut(&task_id).expect("the seeded task");
            task.status = TaskStatus::HumanReview;
            task.human_review
                .approve(Some(sha.clone()), chrono::Utc::now());
        })
        .await
        .expect("the approval is recorded");
        let tasks = state.task.tasks.clone();
        let working_dir = repo.checkout.to_str().unwrap().to_string();
        crate::commands::pr::before_gate_hook::arm(&working_dir, move || {
            tasks
                .try_write()
                .expect("no reader holds the task map at the gate")
                .get_mut(&task_id)
                .expect("the task")
                .human_review
                .withdraw_approval();
        });

        let error = create(&state, task_id, None)
            .await
            .expect_err("the gate refuses a withdrawn approval");

        assert!(error.contains("have not been approved"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str()),
            "the earlier push is untouched"
        );
        for task in [
            in_memory(&state, task_id).await,
            on_disk(&state, task_id).await,
        ] {
            assert_eq!(task.pr_url, None);
            assert_eq!(task.status, TaskStatus::HumanReview);
            assert_eq!(task.pr_create_unconfirmed, None);
        }
        assert!(
            !in_memory(&state, task_id).await.human_review.is_approved(),
            "the approval was withdrawn in the window"
        );
    }

    /// The same for a lifecycle transition that ended the operation: it
    /// is cancelled before the push, the remote already holds the
    /// commit, and no pull request is opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_operation_opens_no_pull_request_for_a_commit_already_on_the_remote() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        git(&repo.checkout, &["push", "-q", "origin", BRANCH]);
        let executor = crate::test_helpers::attach_test_executor(&state);
        let reservation = reserve_task_for_pr_side_effect(&state, task_id)
            .await
            .expect("the task is reserved for the operation");
        assert!(
            reservation.is_some(),
            "an executor is wired, so a reservation is held"
        );
        let ender = {
            let executor = executor.clone();
            tokio::spawn(async move {
                let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
                    Some(executor.as_ref());
                crate::lifecycle::end_active_ownership(running, task_id).await
            })
        };
        // The ending transition has reached the operation, whose
        // reservation it cancels before waiting for it to let go.
        for _ in 0..400 {
            if reservation.as_ref().is_some_and(|r| r.is_cancelled()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            reservation.as_ref().is_some_and(|r| r.is_cancelled()),
            "the lifecycle transition never cancelled the operation"
        );

        let error = create_pr_reserved(&state, task_id, reservation, None, None)
            .await
            .expect_err("a cancelled operation stops before the push");
        ender
            .await
            .expect("join")
            .expect("the transition ends the operation");

        assert!(
            error.contains("stopped before pushing the branch"),
            "{error}"
        );
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_nothing_recorded(&state, task_id).await;
    }

    /// A cancellation that lands once the request is recorded and before
    /// `gh pr create` starts stops the delivery there. Nothing was sent,
    /// so the record of the request is removed with the refusal and the
    /// retry opens exactly one pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancellation_after_the_request_is_recorded_stops_before_gh_pr_create() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let executor = crate::test_helpers::attach_test_executor(&state);
        let reservation = reserve_task_for_pr_side_effect(&state, task_id)
            .await
            .expect("the task is reserved for the operation");
        let cancelled = reservation
            .as_ref()
            .expect("an executor is wired, so a reservation is held")
            .cancel_receiver();
        let working_dir = repo.checkout.to_str().unwrap().to_string();
        let ender = std::sync::Arc::new(std::sync::Mutex::new(None));
        {
            let ender = ender.clone();
            let executor = executor.clone();
            let mut cancelled = cancelled.clone();
            crate::commands::pr::after_record_hook::arm(&working_dir, move || {
                // The transition that ends the operation runs on another
                // worker; the hook returns once it has cancelled it.
                *ender.lock().unwrap() = Some(tokio::spawn(async move {
                    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
                        Some(executor.as_ref());
                    crate::lifecycle::end_active_ownership(running, task_id).await
                }));
                tokio::task::block_in_place(|| {
                    for _ in 0..400 {
                        if *cancelled.borrow_and_update() {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                });
            });
        }

        let error = create_pr_reserved(&state, task_id, reservation, None, None)
            .await
            .expect_err("a cancelled operation does not open the pull request");
        let joined = ender.lock().unwrap().take().expect("the hook ran");
        joined
            .await
            .expect("join")
            .expect("the transition ends the operation");

        assert!(
            error.contains("stopped before opening the pull request"),
            "{error}"
        );
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_nothing_recorded(&state, task_id).await;

        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// A cancellation that lands while the repository is looked up, after
    /// the request is recorded, stops the delivery before `gh pr create`.
    /// The lookup is a `gh` call, so the refusals are read again after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancellation_during_the_repository_lookup_stops_before_gh_pr_create() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let executor = crate::test_helpers::attach_test_executor(&state);
        let reservation = reserve_task_for_pr_side_effect(&state, task_id)
            .await
            .expect("the task is reserved for the operation");
        let cancelled = reservation
            .as_ref()
            .expect("an executor is wired, so a reservation is held")
            .cancel_receiver();
        let working_dir = repo.checkout.to_str().unwrap().to_string();
        let ender = std::sync::Arc::new(std::sync::Mutex::new(None));
        {
            let ender = ender.clone();
            let executor = executor.clone();
            let mut cancelled = cancelled.clone();
            crate::commands::pr::after_slug_hook::arm(&working_dir, move || {
                // The transition that ends the operation runs on another
                // worker; the hook returns once it has cancelled it.
                *ender.lock().unwrap() = Some(tokio::spawn(async move {
                    let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
                        Some(executor.as_ref());
                    crate::lifecycle::end_active_ownership(running, task_id).await
                }));
                tokio::task::block_in_place(|| {
                    for _ in 0..400 {
                        if *cancelled.borrow_and_update() {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                });
            });
        }

        let error = create_pr_reserved(&state, task_id, reservation, None, None)
            .await
            .expect_err("a cancelled operation does not open the pull request");
        let joined = ender.lock().unwrap().take().expect("the hook ran");
        joined
            .await
            .expect("join")
            .expect("the transition ends the operation");

        assert!(
            error.contains("stopped before opening the pull request"),
            "{error}"
        );
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_nothing_recorded(&state, task_id).await;

        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// The task is in Human Review with its changes approved, as
    /// `commit`, and the delivery has not started.
    async fn approve(state: &crate::AppState, task_id: Uuid, commit: &str) {
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &|staged| {
            let task = staged.get_mut(&task_id).expect("the seeded task");
            task.status = TaskStatus::HumanReview;
            task.human_review
                .approve(Some(commit.to_string()), chrono::Utc::now());
        })
        .await
        .expect("the approval is recorded");
    }

    /// Runs `change` on the task in the window between the record of the
    /// request to open the pull request and the start of `gh pr create`.
    fn in_the_window_before_create(
        state: &crate::AppState,
        repo: &RepoFixture,
        task_id: Uuid,
        change: impl FnOnce(&mut Task) + Send + 'static,
    ) {
        let tasks = state.task.tasks.clone();
        let working_dir = repo.checkout.to_str().unwrap().to_string();
        crate::commands::pr::after_record_hook::arm(&working_dir, move || {
            change(
                tasks
                    .try_write()
                    .expect("no reader holds the task map in the window")
                    .get_mut(&task_id)
                    .expect("the task"),
            );
        });
    }

    /// An approval that is withdrawn after the push and the record of
    /// the request, and before `gh pr create`, stops the delivery there:
    /// the earlier successful push is not renewed approval. The push
    /// stands, nothing is requested of GitHub, the request that was
    /// never sent is taken back, and approving again delivers once.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_withdrawn_after_the_push_opens_no_pull_request() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        approve(&state, task_id, &sha).await;
        in_the_window_before_create(&state, &repo, task_id, |task| {
            task.human_review.withdraw_approval();
        });

        let error = create(&state, task_id, None)
            .await
            .expect_err("the approval is gone");

        assert!(error.contains("no longer in Human Review"), "{error}");
        assert!(error.contains("no pull request was requested"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str()),
            "the push that was already verified stands"
        );
        for task in [
            in_memory(&state, task_id).await,
            on_disk(&state, task_id).await,
        ] {
            assert_eq!(task.pr_url, None);
            assert_eq!(task.status, TaskStatus::HumanReview);
            assert_eq!(task.pr_create_unconfirmed, None, "no request was sent");
        }

        approve(&state, task_id, &sha).await;
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_eq!(on_disk(&state, task_id).await.status, TaskStatus::PrCreated);
    }

    /// An approval of a different commit is not the approval of the one
    /// that was pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_of_another_commit_in_the_window_opens_no_pull_request() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let elsewhere = git(&repo.checkout, &["rev-parse", "main"]);
        approve(&state, task_id, &sha).await;
        in_the_window_before_create(&state, &repo, task_id, move |task| {
            task.human_review.withdraw_approval();
            task.human_review
                .approve(Some(elsewhere), chrono::Utc::now());
        });

        let error = create(&state, task_id, None)
            .await
            .expect_err("the approval no longer covers the pushed commit");

        assert!(error.contains("different commit"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(on_disk(&state, task_id).await.pr_create_unconfirmed, None);
    }

    /// The Human Review rule applies at that point too, for a delivery
    /// that began with no approval to bind: a task that has moved into
    /// Human Review without one in the window is not delivered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_entered_human_review_in_the_window_opens_no_pull_request() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        in_the_window_before_create(&state, &repo, task_id, |task| {
            task.status = TaskStatus::HumanReview;
        });

        let error = create(&state, task_id, None)
            .await
            .expect_err("the task awaits a decision");

        assert!(error.contains("have not been approved"), "{error}");
        assert!(error.contains("no pull request was requested"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(on_disk(&state, task_id).await.pr_create_unconfirmed, None);
    }

    /// The request is written before GitHub is asked to open anything. A
    /// board that stops accepting writes right after the push therefore
    /// stops the delivery there: no pull request is opened, and once the
    /// board accepts writes again the delivery completes once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_record_that_cannot_be_written_stops_the_delivery_before_a_pull_request_is_opened() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let blocker = state.storage.paths().config_dir().join("tasks");
        gh.set("block_after_push", blocker.to_str().unwrap());

        let error = create(&state, task_id, None)
            .await
            .expect_err("the request could not be recorded");

        assert!(
            error.contains("could not record that it was about to open its pull request"),
            "{error}"
        );
        assert!(error.contains("did not open one"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH).as_deref(),
            Some(sha.as_str())
        );
        let task = in_memory(&state, task_id).await;
        assert_eq!((task.pr_url, task.pr_create_unconfirmed), (None, None));

        std::fs::remove_file(&blocker).expect("remove the persistence blocker");
        gh.unset("block_after_push");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// An answer that is not a pull request URL proves nothing about
    /// what was opened. The request stays recorded as unconfirmed, and
    /// the retry finds the pull request GitHub did open.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_is_not_a_pull_request_url_keeps_the_request_unconfirmed() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "garbled");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the answer is not a pull request URL");

        assert!(error.contains("is not a pull request URL"), "{error}");
        let task = on_disk(&state, task_id).await;
        assert_eq!(task.pr_url, None);
        assert_eq!(task.pr_create_unconfirmed.map(|u| u.commit), Some(sha));

        gh.set("create_mode", "ok");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// After a restart nothing but the board file is left. The unknown
    /// creation is reconciled from it: the board is read back from disk
    /// into an empty task map, as startup does, and the retry finds the
    /// pull request instead of opening another. A restart of the
    /// process itself is not exercised here.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_creation_is_reconciled_from_the_board_file_after_a_restart() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");
        gh.set("list_fails_after_create", "");
        create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");

        let project_id = in_memory(&state, task_id).await.project_id;
        let persisted = state
            .storage
            .load_project_tasks(project_id)
            .expect("read the board back");
        {
            let mut tasks = state.task.tasks.write().await;
            tasks.clear();
            tasks.extend(persisted.into_iter().map(|t| (t.id, t)));
        }
        let reloaded = in_memory(&state, task_id).await;
        assert_eq!(
            reloaded
                .pr_create_unconfirmed
                .as_ref()
                .map(|u| u.commit.as_str()),
            Some(sha.as_str()),
            "the unconfirmed request survived on disk"
        );

        gh.unset("list_fails_after_create");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(
            gh.creates(),
            1,
            "the retry must find the pull request: {}",
            gh.fake.invocations()
        );
        assert_delivered(&state, task_id).await;
    }

    /// The board read back from its file into an empty task map, as a
    /// restart loads it.
    async fn restart(state: &crate::AppState, task_id: Uuid) {
        let project_id = in_memory(state, task_id).await.project_id;
        let persisted = state
            .storage
            .load_project_tasks(project_id)
            .expect("read the board back");
        let mut tasks = state.task.tasks.write().await;
        tasks.clear();
        tasks.extend(persisted.into_iter().map(|t| (t.id, t)));
    }

    /// The unconfirmed request is on the task, in memory and on disk,
    /// for `commit`.
    async fn assert_unconfirmed(state: &crate::AppState, task_id: Uuid, commit: &str) {
        for task in [
            in_memory(state, task_id).await,
            on_disk(state, task_id).await,
        ] {
            assert_eq!(
                task.pr_create_unconfirmed.map(|u| u.commit).as_deref(),
                Some(commit),
                "the unconfirmed request must be kept"
            );
            assert_eq!(task.pr_url, None);
        }
    }

    /// The pull request was opened and its answer was lost, and GitHub's
    /// listing does not show it yet. One negative lookup is no proof that
    /// the request failed, so the retry opens nothing while the listing
    /// still hides it, whatever the number of retries, and links the
    /// pull request once the listing shows it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_the_listing_does_not_show_yet_is_not_opened_again() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");
        gh.set("list_hides_created", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");
        assert!(error.contains("cannot tell whether"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_unconfirmed(&state, task_id, &sha).await;

        for _ in 0..2 {
            let error = create(&state, task_id, None)
                .await
                .expect_err("an earlier request may have opened a pull request");
            assert!(error.contains("did not open another"), "{error}");
            assert!(error.contains(BRANCH), "{error}");
            assert_eq!(
                gh.creates(),
                1,
                "no second request while the first is unconfirmed: {}",
                gh.fake.invocations()
            );
            assert_unconfirmed(&state, task_id, &sha).await;
        }

        gh.unset("list_hides_created");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// The same across a restart: only the board file is left, and it
    /// still stops the retry while the listing hides the pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unconfirmed_request_still_stops_a_retry_after_a_restart() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");
        gh.set("list_hides_created", "");
        create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");

        restart(&state, task_id).await;

        let error = create(&state, task_id, None)
            .await
            .expect_err("the request is still unconfirmed after the restart");
        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_unconfirmed(&state, task_id, &sha).await;

        gh.unset("list_hides_created");
        restart(&state, task_id).await;
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// An answer that is not a pull request URL leaves the same
    /// uncertainty, and the same refusal to ask again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_garbled_answer_and_a_hidden_pull_request_open_no_second_one() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "garbled");
        gh.set("list_hides_created", "");
        create(&state, task_id, None)
            .await
            .expect_err("the answer is not a pull request URL");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the first request is unconfirmed");

        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_unconfirmed(&state, task_id, &sha).await;
    }

    /// A lookup that fails does not settle an unconfirmed request, and
    /// neither does the lookup that works again and lists nothing: the
    /// retry that reaches the admission is refused before it pushes
    /// anything, and the record stays throughout.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unconfirmed_request_and_a_failing_lookup_open_nothing() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "lost");
        gh.set("list_hides_created", "");
        create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");
        gh.set("list_fails", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub could not be asked");

        assert!(error.contains("could not be asked"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_unconfirmed(&state, task_id, &sha).await;

        // The listing answers again and still shows nothing. The remote
        // branch is gone, so a push would be visible.
        gh.unset("list_fails");
        std::process::Command::new("git")
            .args(["update-ref", "-d", &format!("refs/heads/{BRANCH}")])
            .current_dir(&repo.remote)
            .status()
            .expect("git runs");
        assert_eq!(repo.remote_has_branch(BRANCH), None);

        let error = create(&state, task_id, None)
            .await
            .expect_err("the earlier request is still unanswered");

        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_eq!(
            repo.remote_has_branch(BRANCH),
            None,
            "refused before anything was pushed"
        );
        assert_unconfirmed(&state, task_id, &sha).await;
    }

    /// A GraphQL error that is not one of GitHub's refusals of the
    /// request (here, that it could not respond in time) may have come
    /// after the pull request was opened. It keeps the record, and a
    /// retry opens nothing while the listing hides the pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_graphql_error_that_is_not_a_refusal_keeps_the_request_unconfirmed() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "graphql_timeout");
        gh.set("list_hides_created", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");

        assert!(error.contains("cannot tell whether"), "{error}");
        assert_unconfirmed(&state, task_id, &sha).await;
        let error = create(&state, task_id, None)
            .await
            .expect_err("the first request is unconfirmed");
        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
    }

    /// A refusal settles the request only when the listing was read and
    /// shows nothing. When the listing cannot be read, a pull request may
    /// exist that the refusal did not prevent, so the record stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_with_a_failing_lookup_keeps_the_request_unconfirmed() {
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "refused_http");
        gh.set("list_fails_after_attempt", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub could not be asked afterwards");

        assert!(error.contains("cannot tell whether"), "{error}");
        assert_unconfirmed(&state, task_id, &sha).await;

        gh.unset("list_fails_after_attempt");
        gh.set("create_mode", "ok");
        // A listing read later that shows nothing does not settle it.
        let error = create(&state, task_id, None)
            .await
            .expect_err("the earlier request is still unconfirmed");
        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
    }

    /// A request GitHub rejected with a client error opened nothing, and
    /// that is known without asking the listing. It leaves no record and
    /// does not stop a new attempt.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_github_rejected_does_not_block_a_new_attempt() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "refused_http");
        gh.set("list_hides_created", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("GitHub rejected the request");
        assert!(error.contains("Validation Failed"), "{error}");
        assert_nothing_recorded(&state, task_id).await;

        gh.set("create_mode", "ok");
        gh.unset("list_hides_created");
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 2, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// A request whose pull request later showed a moved branch is found
    /// again by the retry, which links it without opening another.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_retry_of_a_request_whose_branch_moved_links_the_one_pull_request() {
        let (repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let elsewhere = git(&repo.checkout, &["rev-parse", "main"]);
        gh.set("create_mode", "moved");
        gh.set("moved_to", &elsewhere);
        create(&state, task_id, None)
            .await
            .expect_err("the commit is not confirmed");
        assert_unconfirmed(&state, task_id, &sha).await;

        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;
    }

    /// The check that admits a request and the write that records it are
    /// one step: a request already recorded is not replaced by another.
    #[tokio::test(flavor = "multi_thread")]
    async fn recording_a_request_does_not_replace_an_unconfirmed_one() {
        let (_repo, sha, _gh, state, _tmp, task_id, _bin) = setup().await;
        let first = crate::domain::task::UnconfirmedPrCreate {
            branch: BRANCH.to_string(),
            commit: sha.clone(),
            started_at: chrono::Utc::now(),
        };
        record_pr_create_started(&state, task_id, &first)
            .await
            .expect("the first request is recorded");
        let second = crate::domain::task::UnconfirmedPrCreate {
            commit: "f".repeat(40),
            ..first.clone()
        };

        let error = record_pr_create_started(&state, task_id, &second)
            .await
            .expect_err("an unconfirmed request is already recorded");

        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(
            on_disk(&state, task_id).await.pr_create_unconfirmed,
            Some(first)
        );
    }

    /// Only a failure GitHub answered with a client error is known to
    /// have opened nothing. A gateway or server error, a dropped
    /// connection, a timeout and anything unrecognized may have come
    /// after the pull request was opened.
    #[test]
    fn only_an_answered_rejection_is_known_to_have_opened_nothing() {
        use PrCreateFailure::{NotSent, Rejected, Unknown};
        assert_eq!(
            classify_pr_create_failure(&GhCreateError::NotSpawned(
                "Failed to run gh: No such file or directory (os error 2)".to_string()
            )),
            NotSent
        );
        for (error, expected) in [
            ("Failed to run gh: No such file or directory (os error 2)", Unknown),
            (
                "gh failed: pull request create failed: GraphQL: No commits between main and x (createPullRequest)\n",
                Rejected,
            ),
            ("gh failed: HTTP 422: Validation Failed (https://api.github.com/x)", Rejected),
            ("gh failed: HTTP 403: Resource not accessible", Rejected),
            ("gh failed: HTTP 408: Request Timeout", Unknown),
            ("gh failed: HTTP 502: Bad Gateway (https://api.github.com/graphql)", Unknown),
            ("gh failed: HTTP 504: Gateway Timeout", Unknown),
            ("gh failed: GraphQL: Something went wrong while executing your query.", Unknown),
            (
                "gh failed: GraphQL: We couldn't respond to your request in time. Sorry about that. (createPullRequest)",
                Unknown,
            ),
            ("gh failed: GraphQL: Timeout on validation of query", Unknown),
            ("gh failed: GraphQL: This query exceeded a resource limit", Unknown),
            ("gh failed: GraphQL: A pull request already exists for o:x. (createPullRequest)", Rejected),
            ("gh failed: GraphQL: Head sha can't be blank, Base sha can't be blank, No commits between main and x, Head ref must be a branch (createPullRequest)", Rejected),
            ("gh failed: GraphQL: Base ref must be a branch (createPullRequest)", Rejected),
            ("gh failed: GraphQL: Resource not accessible by integration (createPullRequest)", Rejected),
            ("gh failed: GraphQL: Could not resolve to a Repository with the name 'o/r'.", Rejected),
            ("gh failed: HTTP 502: Bad Gateway (https://api.github.com/graphql) A pull request already exists", Unknown),
            ("gh failed: error connecting to api.github.com", Unknown),
            (
                "gh failed: Post \"https://api.github.com/graphql\": context deadline exceeded",
                Unknown,
            ),
            ("gh failed: ", Unknown),
        ] {
            assert_eq!(
                classify_pr_create_failure(&GhCreateError::Failed(error.to_string())),
                expected,
                "{error}"
            );
        }
    }

    /// A write of the request that reached the board file but could not be
    /// confirmed durable is a request that is recorded, though it is
    /// reported as an error. Nothing was sent, so the record is taken
    /// back and the message does not say that nothing was recorded.
    #[tokio::test]
    async fn a_record_published_but_not_confirmed_durable_is_taken_back() {
        use slashit_durable_fs::{fault, Stage};
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let attempt = crate::domain::task::UnconfirmedPrCreate {
            branch: BRANCH.to_string(),
            commit: sha,
            started_at: chrono::Utc::now(),
        };

        let error = {
            let _fault = fault::fail_at(Stage::SyncDirectory, std::io::ErrorKind::Other);
            record_pr_create_started(&state, task_id, &attempt)
                .await
                .expect_err("the write could not be confirmed durable")
        };

        assert!(error.contains("could not confirm"), "{error}");
        assert!(error.contains("did not open one"), "{error}");
        assert!(!error.contains("could not remove"), "{error}");
        assert_nothing_recorded(&state, task_id).await;
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
    }

    /// When the record cannot be taken back either, the message says so
    /// and what follows from it: the record is still on the task, and a
    /// retry refuses to open another pull request.
    #[tokio::test]
    async fn a_record_that_cannot_be_taken_back_is_reported_and_blocks_a_retry() {
        use slashit_durable_fs::{fault, Stage};
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let attempt = crate::domain::task::UnconfirmedPrCreate {
            branch: BRANCH.to_string(),
            commit: sha.clone(),
            started_at: chrono::Utc::now(),
        };

        let error = {
            let _fault = fault::fail_in_order(&[
                (Stage::SyncDirectory, std::io::ErrorKind::Other, 0),
                (Stage::Replace, std::io::ErrorKind::Other, 0),
            ]);
            record_pr_create_started(&state, task_id, &attempt)
                .await
                .expect_err("the write could not be confirmed durable")
        };

        assert!(error.contains("could not confirm"), "{error}");
        assert!(error.contains("could not remove its record"), "{error}");
        assert!(error.contains("retry may refuse"), "{error}");
        assert_eq!(
            in_memory(&state, task_id).await.pr_create_unconfirmed,
            Some(attempt)
        );
        let error = create(&state, task_id, None)
            .await
            .expect_err("the record that remains refuses a retry");
        assert!(error.contains("did not open another"), "{error}");
        assert_eq!(gh.creates(), 0, "{}", gh.fake.invocations());
    }

    /// A remote URL can carry a token or a password, and what is logged
    /// or shown must not.
    #[test]
    fn a_remote_url_is_shown_without_its_credentials() {
        for (url, expected) in [
            (
                "https://x-access-token:SECRET@ghe.corp/git/owner/repo.git",
                "https://ghe.corp/git/owner/repo.git",
            ),
            (
                "https://user:SECRET@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("https://SECRET@github.com/o/r", "https://github.com/o/r"),
            (
                "https://u:p%2FSECRET@github.com/o/r",
                "https://github.com/o/r",
            ),
            (
                "https://u:p@SECRET@github.com/o/r",
                "https://github.com/o/r",
            ),
            ("ssh://git@host:2222/o/r.git", "ssh://host:2222/o/r.git"),
            ("git@github.com:o/r.git", "github.com:o/r.git"),
            ("git-SECRET@github-work:o/r.git", "github-work:o/r.git"),
            ("https://github.com/o/r.git", "https://github.com/o/r.git"),
            ("/srv/git/o/r.git", "/srv/git/o/r.git"),
            ("/srv/a@b:c", "/srv/a@b:c"),
            ("github-work:o/r.git", "github-work:o/r.git"),
            ("", ""),
        ] {
            let shown = redact_remote_url(url);
            assert_eq!(shown, expected, "{url}");
            assert!(!shown.contains("SECRET"), "{shown}");
        }
    }

    /// The same for the output of `git` and `gh`, which names the URL a
    /// command failed on.
    #[test]
    fn urls_inside_command_output_are_shown_without_their_credentials() {
        for (text, expected) in [
            (
                "fatal: unable to access 'https://u:SECRET@h.example/o/r.git/': Could not resolve host",
                "fatal: unable to access 'https://h.example/o/r.git/': Could not resolve host",
            ),
            (
                "a https://SECRET@one.example/x and (https://u:SECRET@two.example:8443/y)",
                "a https://one.example/x and (https://two.example:8443/y)",
            ),
            ("HTTP 502: Bad Gateway (https://api.github.com/graphql)", "HTTP 502: Bad Gateway (https://api.github.com/graphql)"),
            ("no url here", "no url here"),
        ] {
            let shown = redact_urls_in(text);
            assert_eq!(shown, expected);
            assert!(!shown.contains("SECRET"), "{shown}");
        }
    }

    /// The reason logged when the push URL cannot be judged never carries
    /// the URL's credentials.
    #[test]
    fn the_logged_reason_for_an_unjudged_push_url_carries_no_credentials() {
        for url in [
            "https://x-access-token:SECRET@ghe.corp/owner",
            "https://user:SECRET@host/",
            "SECRET@host:",
        ] {
            let reason = unjudged_push_url_reason(url);
            assert!(!reason.contains("SECRET"), "{reason}");
            assert!(reason.contains("not an owner/repository URL"), "{reason}");
        }
    }

    /// What `gh` printed may name a remote URL with credentials in it, and
    /// the message shown for an unknown outcome must not carry them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_about_an_unknown_outcome_carries_no_credentials() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("create_mode", "leaky");
        gh.set("list_hides_created", "");

        let error = create(&state, task_id, None)
            .await
            .expect_err("the outcome is unknown");

        assert!(error.contains("cannot tell whether"), "{error}");
        assert!(error.contains("https://ghe.corp/o/r.git"), "{error}");
        assert!(!error.contains("SECRET"), "{error}");
    }

    /// When the record and its removal are both published but neither is
    /// confirmed durable, the board and the file hold no record: the
    /// message says it was removed, with the durability of the removal
    /// unconfirmed, and does not predict a refusal.
    #[tokio::test]
    async fn a_removal_that_is_published_but_not_confirmed_durable_is_worded_as_removed() {
        use slashit_durable_fs::{fault, Stage};
        let (_repo, sha, gh, state, _tmp, task_id, _bin) = setup().await;
        let attempt = crate::domain::task::UnconfirmedPrCreate {
            branch: BRANCH.to_string(),
            commit: sha,
            started_at: chrono::Utc::now(),
        };

        let error = {
            let _fault = fault::fail_every(Stage::SyncDirectory, std::io::ErrorKind::Other);
            record_pr_create_started(&state, task_id, &attempt)
                .await
                .expect_err("neither write could be confirmed durable")
        };

        assert!(
            error.contains("could not confirm that its record"),
            "{error}"
        );
        assert!(error.contains("removed its record"), "{error}");
        assert!(
            error.contains("could not confirm that the removal"),
            "{error}"
        );
        assert!(!error.contains("could not remove its record"), "{error}");
        assert!(!error.contains("retry may refuse"), "{error}");
        assert_eq!(in_memory(&state, task_id).await.pr_create_unconfirmed, None);
        assert_eq!(on_disk(&state, task_id).await.pr_create_unconfirmed, None);
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
    }

    /// A `gh` that cannot be started is told from one that was started
    /// and failed, which the text of the error alone cannot do.
    #[tokio::test(flavor = "multi_thread")]
    async fn gh_that_cannot_be_started_is_told_from_gh_that_failed() {
        let bin = tempfile::tempdir().expect("tempdir");
        let dir = bin.path().to_str().unwrap().to_string();
        let missing = bin.path().join("no-such-gh");
        let failing = bin.path().join("failing-gh");
        write_executable(
            &failing,
            "#!/bin/sh\necho 'HTTP 502: Bad Gateway' >&2\nexit 1\n",
        );
        let working = tempfile::tempdir().expect("tempdir");
        let cwd = working.path().to_str().unwrap();

        let not_started =
            test_programs::scope([("gh", missing)], run_gh_pr_create(&["pr", "create"], cwd)).await;
        let failed =
            test_programs::scope([("gh", failing)], run_gh_pr_create(&["pr", "create"], cwd)).await;

        assert!(
            matches!(not_started, Err(GhCreateError::NotSpawned(ref e)) if e.starts_with("Failed to run gh:")),
            "{not_started:?} in {dir}"
        );
        assert!(
            matches!(failed, Err(GhCreateError::Failed(ref e)) if e.contains("HTTP 502")),
            "{failed:?}"
        );
    }

    /// A request that `gh` could not even be started for was never sent:
    /// its record is taken back and a new attempt is not refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_gh_was_never_started_for_leaves_no_record() {
        let (repo, sha, _gh, state, _tmp, task_id, _bin) = setup().await;
        let attempt = crate::domain::task::UnconfirmedPrCreate {
            branch: BRANCH.to_string(),
            commit: sha,
            started_at: chrono::Utc::now(),
        };
        record_pr_create_started(&state, task_id, &attempt)
            .await
            .expect("recorded");

        let error = reconcile_failed_pr_create(
            &state,
            task_id,
            repo.checkout.to_str().unwrap(),
            &attempt,
            GhCreateError::NotSpawned("Failed to run gh: not found".to_string()),
        )
        .await
        .expect_err("nothing was sent");

        assert!(error.contains("Failed to run gh"), "{error}");
        assert_nothing_recorded(&state, task_id).await;
    }

    /// `git` for the future it is scoped to, in a checkout whose origin
    /// is on GitHub as `url`: it says so when asked where pushes go, and
    /// sends the pushes and reads that name `origin` or `url` to the
    /// fixture's real remote.
    fn git_with_origin_on_github(dir: &Path, real: &Path, remote: &Path, url: &str) -> PathBuf {
        let (real, remote) = (real.display(), remote.display());
        let script = format!(
            r#"#!/bin/sh
sub=''
for a in "$@"; do case "$a" in --git-dir=*) ;; *) sub="$a"; break ;; esac; done
case "$sub" in
  remote) case "$*" in *'get-url --push origin'*) printf '%s\n' '{url}'; exit 0 ;; esac ;;
  push|ls-remote)
    for a in "$@"; do
      case "$a" in origin|'{url}') a='{remote}' ;; esac
      set -- "$@" "$a"; shift
    done ;;
esac
exec {real} "$@"
"#
        );
        let path = dir.join("git");
        write_executable(&path, &script);
        path
    }

    /// A fork as `origin` while `gh` works in the upstream repository:
    /// the branch would be pushed to the fork and the pull request named
    /// by the same branch in the upstream. Its identity cannot be
    /// verified, so nothing is looked up, pushed or opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fork_as_origin_is_refused_before_anything_is_pushed_or_opened() {
        let (repo, _sha, gh, state, _tmp, task_id, bin) = setup().await;
        gh.set("repo_view", r#"{"nameWithOwner":"testorg/testrepo"}"#);
        let git = git_with_origin_on_github(
            bin.path(),
            &real_git(&gh),
            &repo.remote,
            "git@github.com:somebody/testrepo.git",
        );

        let error = create(&state, task_id, Some(git))
            .await
            .expect_err("the pull request's repository is not the pushed one");

        assert!(error.contains("somebody/testrepo"), "{error}");
        assert!(error.contains("testorg/testrepo"), "{error}");
        assert!(error.contains("Nothing was pushed or opened"), "{error}");
        assert_eq!(repo.remote_has_branch(BRANCH), None);
        let invoked = gh.fake.invocations();
        assert!(!invoked.contains("pr list"), "{invoked}");
        assert_eq!(gh.creates(), 0, "{invoked}");
        assert_nothing_recorded(&state, task_id).await;
    }

    /// The same repository under another spelling (an ssh alias form, a
    /// different case) is the same repository: the delivery goes on, and
    /// the pull request is asked for by its branch alone, which `gh`
    /// reads as a branch of its own repository.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_repository_under_another_spelling_is_delivered() {
        let (repo, _sha, gh, state, _tmp, task_id, bin) = setup().await;
        gh.set("repo_view", r#"{"nameWithOwner":"testorg/testrepo"}"#);
        let git = git_with_origin_on_github(
            bin.path(),
            &real_git(&gh),
            &repo.remote,
            "git@github-work:TestOrg/TestRepo.git",
        );

        let url = create(&state, task_id, Some(git))
            .await
            .expect("origin and gh use the same repository");

        assert_eq!(url, PR_URL);
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        let invoked = gh.fake.invocations();
        let create_call = invoked
            .lines()
            .find(|l| l.starts_with("gh pr create"))
            .expect("gh pr create ran");
        assert!(
            create_call.contains(&format!("--head {BRANCH}")),
            "the head names the branch alone: {create_call}"
        );
        assert_delivered(&state, task_id).await;
    }

    /// A pull request from somebody's fork, listed for the same branch
    /// name, is not the task's: it is not linked, a pull request is
    /// opened, and the one linked is the task's own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_same_named_fork_pull_request_is_not_linked_as_the_tasks_own() {
        let (_repo, _sha, gh, state, _tmp, task_id, _bin) = setup().await;
        gh.set("fork_pr_listed", "");

        let url = create(&state, task_id, None)
            .await
            .expect("the task's own pull request is opened");

        assert_eq!(url, PR_URL);
        assert_ne!(url, FORK_PR_URL);
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
        assert_delivered(&state, task_id).await;

        // Asked again, the newest entry listed is the fork's, and the
        // task's own is the one found.
        assert_eq!(create(&state, task_id, None).await.as_deref(), Ok(PR_URL));
        assert_eq!(gh.creates(), 1, "{}", gh.fake.invocations());
    }

    /// Remote URLs are read for the repository they name and nothing
    /// else.
    #[test]
    fn a_remote_url_names_its_repository_only_when_it_has_that_shape() {
        for (url, expected) in [
            ("https://github.com/Owner/Repo.git", Some(("owner", "repo"))),
            ("https://github.com/owner/repo", Some(("owner", "repo"))),
            (
                "https://user@github.example.com:8443/owner/repo.git/",
                Some(("owner", "repo")),
            ),
            (
                "ssh://git@github.com/owner/repo.git",
                Some(("owner", "repo")),
            ),
            ("git@github.com:owner/repo.git", Some(("owner", "repo"))),
            ("github-work:owner/repo", Some(("owner", "repo"))),
            ("/srv/git/owner/repo.git", None),
            ("../repo.git", None),
            ("C:/work/repo.git", None),
            ("https://github.com/owner", None),
            ("https://github.com/org/team/repo.git", None),
            ("file:///srv/git/repo.git", None),
            ("", None),
        ] {
            assert_eq!(
                github_repository_of_remote_url(url),
                expected.map(|(o, r)| (o.to_string(), r.to_string())),
                "{url}"
            );
        }
    }

    /// `gh` answers with the host of the repository it ran in, so the
    /// shape is checked without naming a host.
    #[test]
    fn only_a_single_pull_request_url_is_taken_as_what_gh_pr_create_opened() {
        assert!(is_pull_request_url("https://github.com/o/r/pull/12"));
        assert!(is_pull_request_url(
            "https://github.example.com/o/r/pull/12/"
        ));
        for not in [
            "",
            "created",
            "https://github.com/o/r/pull/",
            "https://github.com/o/r/pull/x",
            "https://github.com/o/r/issues/12",
            "https://github.com/o/r/pull/12 extra",
            "Warning: x\nhttps://github.com/o/r/pull/12",
            "ftp://github.com/o/r/pull/12",
        ] {
            assert!(!is_pull_request_url(not), "{not:?}");
        }
    }

    /// A person's recovery from a request whose outcome was never learned.
    mod human_recovery {
        use super::*;
        use crate::commands::pr::unconfirmed::after_lookup_hook;

        const GH_REPO: &str =
            r#"{"nameWithOwner":"testorg/testrepo","url":"https://github.com/testorg/testrepo"}"#;
        const ORIGIN: &str = "git@github.com:testorg/testrepo.git";

        /// A task whose request to open a pull request was sent and never
        /// answered, and whose listing does not show the pull request.
        struct Stuck {
            repo: RepoFixture,
            sha: String,
            gh: Gh,
            state: crate::AppState,
            _tmp: tempfile::TempDir,
            task_id: Uuid,
            bin: tempfile::TempDir,
        }

        async fn stuck() -> Stuck {
            let (repo, sha, gh, state, tmp, task_id, bin) = setup().await;
            gh.set("repo_view", GH_REPO);
            gh.set("create_mode", "lost");
            gh.set("list_hides_created", "");
            create(&state, task_id, None)
                .await
                .expect_err("the outcome is unknown");
            assert_unconfirmed(&state, task_id, &sha).await;
            Stuck {
                repo,
                sha,
                gh,
                state,
                _tmp: tmp,
                task_id,
                bin,
            }
        }

        fn pr_json(url: &str, head: &str, oid: &str, cross: &str) -> String {
            format!(
                r#"{{"number":41,"url":"{url}","state":"OPEN","headRefName":"{head}","headRefOid":"{oid}","baseRefName":"main","isCrossRepository":{cross}}}"#
            )
        }

        impl Stuck {
            async fn token(&self) -> UnconfirmedToken {
                token_of(&in_memory(&self.state, self.task_id).await)
            }

            /// `git` that says origin is `url` on GitHub.
            fn git_for(&self, url: &str) -> PathBuf {
                git_with_origin_on_github(
                    self.bin.path(),
                    &real_git(&self.gh),
                    &self.repo.remote,
                    url,
                )
            }

            async fn resolve(
                &self,
                token: UnconfirmedToken,
                resolution: UnconfirmedResolution,
            ) -> Result<ResolveOutcome, String> {
                test_programs::scope(
                    [("git", self.git_for(ORIGIN))],
                    unconfirmed::resolve(&self.state, self.task_id, token, resolution),
                )
                .await
            }

            async fn link(&self, url: &str) -> Result<ResolveOutcome, String> {
                let token = self.token().await;
                self.resolve(
                    token,
                    UnconfirmedResolution::LinkExisting {
                        pr_url: url.to_string(),
                    },
                )
                .await
            }

            async fn discard(&self) -> Result<ResolveOutcome, String> {
                let token = self.token().await;
                self.resolve(token, confirm()).await
            }

            /// The PR GitHub would show for the branch's pull request.
            fn matching_pr(&self) {
                self.gh
                    .set("pr_view", &pr_json(PR_URL, BRANCH, &self.sha, "false"));
            }

            fn drop_remote_branch(&self) {
                let status = std::process::Command::new("git")
                    .args(["update-ref", "-d", &format!("refs/heads/{BRANCH}")])
                    .current_dir(&self.repo.remote)
                    .status()
                    .expect("git runs");
                assert!(status.success());
                assert_eq!(self.repo.remote_has_branch(BRANCH), None);
            }

            /// Nothing was pushed or opened by the recovery, and the
            /// record is as it was.
            async fn assert_still_unconfirmed_and_untouched(&self) {
                assert_unconfirmed(&self.state, self.task_id, &self.sha).await;
                assert_eq!(self.gh.creates(), 1, "{}", self.gh.fake.invocations());
            }
        }

        fn token_of(task: &Task) -> UnconfirmedToken {
            let record = task.pr_create_unconfirmed.clone().expect("a record");
            UnconfirmedToken {
                branch: record.branch,
                commit: record.commit,
                started_at: record.started_at,
            }
        }

        fn confirm() -> UnconfirmedResolution {
            UnconfirmedResolution::ConfirmNoPullRequest { acknowledged: true }
        }

        /// A commit that contains `sha`.
        fn child_of(stuck: &Stuck) -> String {
            let co = &stuck.repo.checkout;
            git(
                co,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit-tree",
                    &format!("{}^{{tree}}", stuck.sha),
                    "-p",
                    &stuck.sha,
                    "-m",
                    "more",
                ],
            )
        }

        // ---- linking the pull request the person found

        /// 3: a pull request that is the branch's own, from this
        /// repository, at the attempted commit, is linked, and the
        /// record is settled by the link.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_verified_pull_request_is_linked_and_the_record_is_gone() {
            let s = stuck().await;
            s.matching_pr();
            s.drop_remote_branch();

            let outcome = s.link(PR_URL).await.expect("linked");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Linked {
                    url: PR_URL.to_string()
                }
            );
            assert_delivered(&s.state, s.task_id).await;
            let task = on_disk(&s.state, s.task_id).await;
            assert!(
                task.activity
                    .iter()
                    .any(|e| matches!(e.kind, slashit_activity::Kind::PrLinked { .. })),
                "{:?}",
                task.activity
            );
            assert_eq!(
                s.gh.creates(),
                1,
                "no request was made: {}",
                s.gh.fake.invocations()
            );
            assert_eq!(s.repo.remote_has_branch(BRANCH), None, "nothing was pushed");
        }

        /// A pull request whose head contains the attempted commit (it
        /// was pushed to since) is the same work, and is linked.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_whose_head_contains_the_attempted_commit_is_linked() {
            let s = stuck().await;
            let child = child_of(&s);
            s.gh.set("pr_view", &pr_json(PR_URL, BRANCH, &child, "false"));

            let outcome = s.link(PR_URL).await.expect("linked");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Linked {
                    url: PR_URL.to_string()
                }
            );
            assert_delivered(&s.state, s.task_id).await;
        }

        /// 4: a pull request that is not provably this branch's own, in
        /// this repository, at this work, is refused, and the record
        /// stays.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_that_is_not_provably_the_branchs_own_is_refused() {
            let other_commit = "b".repeat(40);
            let main_commit = "@main".to_string();
            let cases: Vec<(&str, String, String, &str)> = vec![
("another branch", PR_URL.to_string(), pr_json(PR_URL, "other-branch", &"a".repeat(40), "false"), "task-branch"),
("a fork's pull request", PR_URL.to_string(), pr_json(PR_URL, BRANCH, &"a".repeat(40), "true"), "another repository"),
("no repository flag", PR_URL.to_string(), r#"{"number":41,"url":"https://github.com/testorg/testrepo/pull/41","state":"OPEN","headRefName":"task-branch","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","state":"OPEN"}"#.to_string(), "another repository"),
("another repository", "https://github.com/testorg/other/pull/41".to_string(), pr_json("https://github.com/testorg/other/pull/41", BRANCH, &"a".repeat(40), "false"), "testorg/other"),
("a different pull request than named", PR_URL.to_string(), pr_json("https://github.com/testorg/testrepo/pull/42", BRANCH, &"a".repeat(40), "false"), "different pull request"),
("not a pull request URL", "https://github.com/testorg/testrepo/pull/41/files".to_string(), pr_json(PR_URL, BRANCH, &"a".repeat(40), "false"), "pull request URL"),
("unrelated head commit", PR_URL.to_string(), pr_json(PR_URL, BRANCH, &main_commit, "false"), "does not contain"),
("head commit unknown here", PR_URL.to_string(), pr_json(PR_URL, BRANCH, &other_commit, "false"), "cannot establish"),
("no head commit", PR_URL.to_string(), r#"{"number":41,"url":"https://github.com/testorg/testrepo/pull/41","state":"OPEN","headRefName":"task-branch","isCrossRepository":false}"#.to_string(), "head commit"),
];
            for (name, url, json, expected) in cases {
                let s = stuck().await;
                let json = json.replace("@main", &git(&s.repo.checkout, &["rev-parse", "main"]));
                s.gh.set("pr_view", &json);
                let outcome = s.link(&url).await.unwrap_or_else(|e| panic!("{name}: {e}"));
                let UnconfirmedOutcome::NotThisPullRequest { reason } = outcome.result else {
                    panic!("{name}: {:?}", outcome.result);
                };
                assert!(reason.contains(expected), "{name}: {reason}");
                s.assert_still_unconfirmed_and_untouched().await;
                assert_eq!(on_disk(&s.state, s.task_id).await.pr_url, None, "{name}");
            }
        }

        /// The repository `gh` works in and the one origin pushes to must
        /// agree with the pull request's. When origin cannot be judged
        /// the pull request is not linked.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_is_not_linked_when_origin_and_gh_disagree_or_cannot_be_judged() {
            for (name, origin, expected) in [
                (
                    "a fork as origin",
                    Some("git@github.com:somebody/testrepo.git"),
                    "somebody/testrepo",
                ),
                ("origin that is a local path", None, "cannot check"),
            ] {
                let s = stuck().await;
                s.matching_pr();
                let token = s.token().await;
                let resolution = UnconfirmedResolution::LinkExisting {
                    pr_url: PR_URL.to_string(),
                };
                let outcome = match origin {
                    Some(url) => {
                        test_programs::scope(
                            [("git", s.git_for(url))],
                            unconfirmed::resolve(&s.state, s.task_id, token, resolution),
                        )
                        .await
                    }
                    None => unconfirmed::resolve(&s.state, s.task_id, token, resolution).await,
                }
                .unwrap_or_else(|e| panic!("{name}: {e}"));
                let UnconfirmedOutcome::NotThisPullRequest { reason } = outcome.result else {
                    panic!("{name}: {:?}", outcome.result);
                };
                assert!(reason.contains(expected), "{name}: {reason}");
                s.assert_still_unconfirmed_and_untouched().await;
            }
        }

        /// `link_pr` takes any URL on trust. For a task that holds an
        /// unanswered request it does not: the verified path is the only
        /// way to settle it.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_unverified_link_is_refused_for_a_task_holding_an_unanswered_request() {
            use tauri::Manager;
            let s = stuck().await;
            let (task_id, sha) = (s.task_id, s.sha.clone());
            let app = tauri::test::mock_app();
            app.manage(s.state);

            let refused = crate::commands::task::link_pr(
                GuiMutation::untracked(),
                app.state(),
                task_id.to_string(),
                PR_URL.to_string(),
            )
            .await
            .expect_err("an unanswered request is settled by the verified path");

            assert!(refused.contains("unanswered"), "{refused}");
            let st = app.state::<crate::AppState>();
            assert_unconfirmed(&st, task_id, &sha).await;
        }

        // ---- confirming that no pull request exists

        /// 7 and the audit: the person's confirmation discards the record
        /// and says so on the timeline. It pushes nothing and opens
        /// nothing.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_confirmed_discard_removes_the_record_and_is_recorded_without_any_remote_effect()
        {
            let s = stuck().await;
            s.gh.unset("list_hides_created");
            // Nothing exists on GitHub, as the person says.
            let _ = std::fs::remove_file(s.gh.state.path().join("created"));
            s.drop_remote_branch();
            let attempt = in_memory(&s.state, s.task_id)
                .await
                .pr_create_unconfirmed
                .unwrap();

            let outcome = s.discard().await.expect("discarded");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Discarded { durable: true }
            );
            for task in [
                in_memory(&s.state, s.task_id).await,
                on_disk(&s.state, s.task_id).await,
            ] {
                assert_eq!(
                    (task.pr_url.clone(), task.pr_create_unconfirmed.clone()),
                    (None, None)
                );
                let entry = task
                    .activity
                    .iter()
                    .find_map(|e| match &e.kind {
                        slashit_activity::Kind::PrCreateUnconfirmedDiscarded {
                            branch,
                            commit,
                            started_at,
                        } => Some((branch.clone(), commit.clone(), *started_at)),
                        _ => None,
                    })
                    .expect("the decision is on the timeline");
                assert_eq!(
                    entry,
                    (
                        attempt.branch.clone(),
                        attempt.commit.clone(),
                        attempt.started_at
                    )
                );
            }
            assert_eq!(
                s.gh.creates(),
                1,
                "no request was made: {}",
                s.gh.fake.invocations()
            );
            assert_eq!(s.repo.remote_has_branch(BRANCH), None, "nothing was pushed");
        }

        /// The confirmation is a deliberate act: without it nothing is
        /// discarded.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_discard_that_was_not_acknowledged_is_refused() {
            let s = stuck().await;
            let token = s.token().await;

            let error = s
                .resolve(
                    token,
                    UnconfirmedResolution::ConfirmNoPullRequest {
                        acknowledged: false,
                    },
                )
                .await
                .expect_err("not acknowledged");

            assert!(error.contains("confirm"), "{error}");
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// The one lookup the discard makes: when GitHub lists the
        /// pull request, the discard is refused and linking is offered.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_discard_is_refused_when_github_lists_the_pull_request() {
            let s = stuck().await;
            s.gh.unset("list_hides_created");

            let outcome = s.discard().await.expect("answered");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::PullRequestFound {
                    url: PR_URL.to_string()
                }
            );
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// A lookup that cannot be answered proves nothing either: the
        /// record stays.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_discard_is_refused_while_github_cannot_be_asked() {
            let s = stuck().await;
            s.gh.set("list_fails", "");

            let error = s.discard().await.expect_err("GitHub could not be asked");

            assert!(error.contains("could not be asked"), "{error}");
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// A negative lookup is not proof: the discard goes ahead only on
        /// the person's confirmation, and the listing here still hides a
        /// pull request that exists.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_discard_rests_on_the_confirmation_not_on_the_listing() {
            let s = stuck().await;
            // The listing is empty although the fake GitHub has the pull request.
            assert!(s.gh.state.path().join("created").exists());

            let outcome = s.discard().await.expect("discarded");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Discarded { durable: true }
            );
        }

        // ---- binding to the exact attempt

        /// 5 and 6: a confirmation names the attempt the person saw. One
        /// for another attempt, another branch, a record that has been
        /// replaced, or no record at all is refused as stale.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_confirmation_for_another_attempt_is_refused_as_stale() {
            let s = stuck().await;
            let good = s.token().await;
            let wrong = [
                UnconfirmedToken {
                    commit: "c".repeat(40),
                    ..good.clone()
                },
                UnconfirmedToken {
                    branch: "other-branch".into(),
                    ..good.clone()
                },
                UnconfirmedToken {
                    started_at: good.started_at + chrono::Duration::seconds(1),
                    ..good.clone()
                },
            ];
            for token in wrong {
                for resolution in [
                    confirm(),
                    UnconfirmedResolution::LinkExisting {
                        pr_url: PR_URL.to_string(),
                    },
                ] {
                    let outcome = s
                        .resolve(token.clone(), resolution)
                        .await
                        .expect("answered");
                    assert!(
                        matches!(outcome.result, UnconfirmedOutcome::Stale { .. }),
                        "{:?}",
                        outcome.result
                    );
                    s.assert_still_unconfirmed_and_untouched().await;
                }
            }
        }

        /// The record is replaced by a newer attempt while the person is
        /// looking: the old confirmation does not discard the new one.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_confirmation_does_not_discard_a_newer_attempt() {
            let s = stuck().await;
            let shown = s.token().await;
            let newer = crate::domain::task::UnconfirmedPrCreate {
                branch: shown.branch.clone(),
                commit: shown.commit.clone(),
                started_at: shown.started_at + chrono::Duration::minutes(5),
            };
            let replacement = newer.clone();
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                s.task_id,
                &move |staged| {
                    staged.get_mut(&s.task_id).unwrap().pr_create_unconfirmed =
                        Some(replacement.clone());
                },
            )
            .await
            .expect("replaced");

            let outcome = s.resolve(shown, confirm()).await.expect("answered");

            assert!(
                matches!(outcome.result, UnconfirmedOutcome::Stale { .. }),
                "{:?}",
                outcome.result
            );
            assert_eq!(
                on_disk(&s.state, s.task_id).await.pr_create_unconfirmed,
                Some(newer)
            );
        }

        /// 11: asking again after the record was settled is refused as
        /// stale and changes and sends nothing.
        #[tokio::test(flavor = "multi_thread")]
        async fn repeating_the_recovery_is_refused_and_sends_nothing() {
            let s = stuck().await;
            let token = s.token().await;
            s.resolve(token.clone(), confirm())
                .await
                .expect("discarded");
            let before = on_disk(&s.state, s.task_id).await;

            let again = s.resolve(token.clone(), confirm()).await.expect("answered");
            let link = s
                .resolve(
                    token,
                    UnconfirmedResolution::LinkExisting {
                        pr_url: PR_URL.to_string(),
                    },
                )
                .await
                .expect("answered");

            for outcome in [again, link] {
                let UnconfirmedOutcome::Stale { reason } = outcome.result else {
                    panic!("{:?}", outcome.result)
                };
                assert!(reason.contains("no unanswered request"), "{reason}");
            }
            let after = on_disk(&s.state, s.task_id).await;
            assert_eq!(
                after.activity.len(),
                before.activity.len(),
                "one decision, recorded once"
            );
            assert_eq!(s.gh.creates(), 1, "{}", s.gh.fake.invocations());
        }

        /// 5: a confirmation made for one task does not touch another.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_confirmation_is_bound_to_its_task() {
            let s = stuck().await;
            let other = seed_task(
                &s.state,
                s.repo.checkout.to_str().unwrap(),
                Some("other-task"),
                TaskStatus::Done,
            )
            .await;
            let theirs = crate::domain::task::UnconfirmedPrCreate {
                branch: "other-task".to_string(),
                commit: "d".repeat(40),
                started_at: chrono::Utc::now(),
            };
            let seeded = theirs.clone();
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                other,
                &move |staged| {
                    staged.get_mut(&other).unwrap().pr_create_unconfirmed = Some(seeded.clone());
                },
            )
            .await
            .expect("seeded");
            let ours = s.token().await;

            let outcome = unconfirmed::resolve(&s.state, other, ours, confirm())
                .await
                .expect("answered");

            assert!(
                matches!(outcome.result, UnconfirmedOutcome::Stale { .. }),
                "{:?}",
                outcome.result
            );
            assert_eq!(
                in_memory(&s.state, other).await.pr_create_unconfirmed,
                Some(theirs)
            );
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// 1: the record, and so the recovery, survives a restart.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_recovery_works_from_the_record_on_disk_after_a_restart() {
            let s = stuck().await;
            restart(&s.state, s.task_id).await;

            let outcome = s.discard().await.expect("discarded");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Discarded { durable: true }
            );
            assert_nothing_recorded_but_done(&s.state, s.task_id).await;
        }

        /// The task stays Done / unlinked: only the record is gone.
        async fn assert_nothing_recorded_but_done(state: &crate::AppState, task_id: Uuid) {
            for task in [
                in_memory(state, task_id).await,
                on_disk(state, task_id).await,
            ] {
                assert_eq!((task.pr_url, task.pr_create_unconfirmed), (None, None));
                assert_eq!(task.status, TaskStatus::Done);
            }
        }

        // ---- the lifecycle rules

        /// 9: a task that is running is not recovered under its run.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_running_task_is_not_recovered() {
            let s = stuck().await;
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                s.task_id,
                &|staged| {
                    staged
                        .values_mut()
                        .for_each(|t| t.status = TaskStatus::InProgress);
                },
            )
            .await
            .expect("running");

            let error = s.discard().await.expect_err("the task is running");

            assert!(error.contains("running"), "{error}");
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// 9: another pull request operation holding the task keeps the
        /// recovery out until it lets go.
        #[tokio::test(flavor = "multi_thread")]
        async fn another_pull_request_operation_holding_the_task_blocks_the_recovery() {
            let s = stuck().await;
            crate::test_helpers::attach_test_executor(&s.state);
            let held = reserve_task_for_pr_side_effect(&s.state, s.task_id)
                .await
                .expect("reserved");
            assert!(held.is_some());

            let error = s
                .discard()
                .await
                .expect_err("another operation holds the task");

            assert!(!error.is_empty());
            s.assert_still_unconfirmed_and_untouched().await;
            drop(held);
            assert_eq!(
                s.discard().await.expect("free again").result,
                UnconfirmedOutcome::Discarded { durable: true }
            );
        }

        /// 9: an operation a lifecycle transition ended while the lookup
        /// was out does not discard anything.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_recovery_ended_by_a_lifecycle_transition_discards_nothing() {
            let s = stuck().await;
            s.gh.unset("list_hides_created");
            let _ = std::fs::remove_file(s.gh.state.path().join("created"));
            let executor = crate::test_helpers::attach_test_executor(&s.state);
            let task_id = s.task_id;
            let ender = std::sync::Arc::new(std::sync::Mutex::new(None));
            {
                let ender = ender.clone();
                after_lookup_hook::arm(s.repo.checkout.to_str().unwrap(), move |reservation| {
                    *ender.lock().unwrap() = Some(tokio::spawn(async move {
                        let running: Option<&dyn crate::lifecycle::ExecutionOwnership> =
                            Some(executor.as_ref());
                        crate::lifecycle::end_active_ownership(running, task_id).await
                    }));
                    tokio::task::block_in_place(|| {
                        for _ in 0..400 {
                            if reservation.as_ref().is_some_and(|r| r.is_cancelled()) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                    });
                });
            }

            let error = s.discard().await.expect_err("ended by a transition");
            let joined = ender.lock().unwrap().take().expect("the hook ran");
            joined
                .await
                .expect("join")
                .expect("the transition ends the operation");

            assert!(error.contains("stopped before"), "{error}");
            s.assert_still_unconfirmed_and_untouched().await;
        }

        // ---- persistence

        /// 10: a write that published nothing leaves the record, and the
        /// answer is an error, not a success.
        #[tokio::test]
        async fn a_discard_that_could_not_be_saved_leaves_the_record() {
            use slashit_durable_fs::{fault, Stage};
            let s = stuck().await;
            let token = s.token().await;

            let error = {
                let _fault = fault::fail_at(Stage::Replace, std::io::ErrorKind::Other);
                s.resolve(token, confirm()).await.expect_err("not saved")
            };

            assert!(error.contains("nothing was changed"), "{error}");
            s.assert_still_unconfirmed_and_untouched().await;
            let task = on_disk(&s.state, s.task_id).await;
            assert!(!task.activity.iter().any(|e| matches!(
                e.kind,
                slashit_activity::Kind::PrCreateUnconfirmedDiscarded { .. }
            )));
        }

        /// 10: a write that reached the file without being confirmed durable
        /// is reported as such: the record is gone, and the answer says the
        /// removal is not confirmed.
        #[tokio::test]
        async fn a_discard_published_but_not_confirmed_durable_says_so() {
            use slashit_durable_fs::{fault, Stage};
            let s = stuck().await;
            let token = s.token().await;

            let outcome = {
                let _fault = fault::fail_at(Stage::SyncDirectory, std::io::ErrorKind::Other);
                s.resolve(token, confirm()).await.expect("published")
            };

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Discarded { durable: false }
            );
            assert_eq!(
                in_memory(&s.state, s.task_id).await.pr_create_unconfirmed,
                None
            );
        }

        /// 10: the same for a link.
        #[tokio::test]
        async fn a_link_that_could_not_be_saved_leaves_the_record() {
            use slashit_durable_fs::{fault, Stage};
            let s = stuck().await;
            s.matching_pr();
            let token = s.token().await;

            let error = {
                let _fault = fault::fail_at(Stage::Replace, std::io::ErrorKind::Other);
                s.resolve(
                    token,
                    UnconfirmedResolution::LinkExisting {
                        pr_url: PR_URL.to_string(),
                    },
                )
                .await
                .expect_err("not saved")
            };

            assert!(error.contains(PR_URL), "{error}");
            assert_unconfirmed(&s.state, s.task_id, &s.sha).await;
        }

        // ---- what follows a discard

        /// 8: the discard approves nothing and delivers nothing. A later
        /// request meets the Human Review rules as before, and once
        /// approved opens exactly one pull request.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_later_request_after_a_discard_needs_its_normal_authorization() {
            let (repo, sha, gh, state, _tmp, task_id, bin) = setup().await;
            gh.set("repo_view", GH_REPO);
            approve(&state, task_id, &sha).await;
            gh.set("create_mode", "lost");
            gh.set("list_hides_created", "");
            create(&state, task_id, None)
                .await
                .expect_err("the outcome is unknown");
            let s = Stuck {
                repo,
                sha: sha.clone(),
                gh,
                state,
                _tmp,
                task_id,
                bin,
            };
            assert_eq!(s.gh.creates(), 1);

            let outcome = s.discard().await.expect("discarded");
            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Discarded { durable: true }
            );
            assert!(
                on_disk(&s.state, s.task_id)
                    .await
                    .human_review
                    .is_approved(),
                "the approval is untouched"
            );
            assert_eq!(s.gh.creates(), 1, "the discard opened nothing");

            // The approval goes: the next request is refused as before.
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                s.task_id,
                &|staged| {
                    staged
                        .values_mut()
                        .for_each(|t| t.human_review.withdraw_approval());
                },
            )
            .await
            .expect("withdrawn");
            let refused = create(&s.state, s.task_id, None)
                .await
                .expect_err("not approved");
            assert!(refused.contains("have not been approved"), "{refused}");
            assert_eq!(s.gh.creates(), 1, "{}", s.gh.fake.invocations());

            // Approved again, the normal path opens exactly one.
            approve(&s.state, s.task_id, &sha).await;
            s.gh.set("create_mode", "ok");
            assert_eq!(
                create(&s.state, s.task_id, None).await.as_deref(),
                Ok(PR_URL)
            );
            assert_eq!(
                s.gh.creates(),
                2,
                "exactly one more: {}",
                s.gh.fake.invocations()
            );
        }

        /// The reason a failed delivery showed is replaced by what is true
        /// after the discard, and the person's decision is not presented as
        /// a failure to try again.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_failure_reason_after_a_discard_says_what_the_person_decided() {
            let s = stuck().await;
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                s.task_id,
                &|staged| {
                    staged.values_mut().for_each(|t| {
                        t.human_review.pr_error = Some("SlashIt cannot tell whether".into())
                    });
                },
            )
            .await
            .expect("recorded");

            s.discard().await.expect("discarded");

            let reason = on_disk(&s.state, s.task_id)
                .await
                .human_review
                .pr_error
                .expect("still a delivery to retry");
            assert!(reason.contains("You confirmed"), "{reason}");
            assert!(!reason.contains("cannot tell"), "{reason}");
        }

        /// M1: the task is checked for a live owner under the lifecycle
        /// lease, before the reservation can end anything. An owner that is
        /// there when the reservation is taken is left running and the
        /// recovery is refused.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_live_owner_is_left_running_and_the_recovery_is_refused() {
            let s = stuck().await;
            let executor = crate::test_helpers::attach_test_executor(&s.state);
            // Started after any earlier look at the task's status: the
            // status the task shows is not Queue, InProgress or AI Review.
            let ended = executor
                .register_fake_running_execution_for_test(s.task_id)
                .await;

            let error = s.discard().await.expect_err("a run owns the task");

            assert!(error.contains("running"), "{error}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                !ended.load(std::sync::atomic::Ordering::SeqCst),
                "the recovery ended a run it had no right to"
            );
            assert!(executor.is_task_running(s.task_id).await);
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// M1: a queued task is refused under the lease too, and its status
        /// is left as it was.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_queued_task_is_refused_under_the_lease_and_left_queued() {
            let s = stuck().await;
            crate::test_helpers::attach_test_executor(&s.state);
            crate::lifecycle::record(
                &s.state.task.tasks,
                &s.state.storage,
                s.task_id,
                &|staged| {
                    staged
                        .values_mut()
                        .for_each(|t| t.status = TaskStatus::Queue);
                },
            )
            .await
            .expect("queued");

            let error = s.discard().await.expect_err("the task is waiting to run");

            assert!(error.contains("running"), "{error}");
            assert_eq!(
                in_memory(&s.state, s.task_id).await.status,
                TaskStatus::Queue
            );
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// M2: the record is replaced by a newer attempt in the window between
        /// the lookup and the write. The write itself compares the record, so
        /// the confirmation does not discard the newer one.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_record_replaced_between_the_lookup_and_the_write_is_not_discarded() {
            let s = stuck().await;
            s.gh.unset("list_hides_created");
            let _ = std::fs::remove_file(s.gh.state.path().join("created"));
            let shown = s.token().await;
            let newer = crate::domain::task::UnconfirmedPrCreate {
                branch: shown.branch.clone(),
                commit: shown.commit.clone(),
                started_at: shown.started_at + chrono::Duration::minutes(5),
            };
            let tasks = s.state.task.tasks.clone();
            let task_id = s.task_id;
            let replacement = newer.clone();
            after_lookup_hook::arm(s.repo.checkout.to_str().unwrap(), move |_| {
                tasks
                    .try_write()
                    .expect("no reader holds the task map in the window")
                    .get_mut(&task_id)
                    .expect("the task")
                    .pr_create_unconfirmed = Some(replacement.clone());
            });

            let outcome = s.resolve(shown, confirm()).await.expect("answered");

            assert!(
                matches!(outcome.result, UnconfirmedOutcome::Stale { .. }),
                "{:?}",
                outcome.result
            );
            for task in [
                in_memory(&s.state, s.task_id).await,
                on_disk(&s.state, s.task_id).await,
            ] {
                assert_eq!(task.pr_create_unconfirmed, Some(newer.clone()));
                assert!(
                    !task.activity.iter().any(|e| matches!(
                        e.kind,
                        slashit_activity::Kind::PrCreateUnconfirmedDiscarded { .. }
                    )),
                    "no decision is recorded for a record that was not discarded"
                );
            }
        }

        /// L2: what is linked is GitHub's own spelling of the URL, not the
        /// person's.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_pull_request_linked_is_the_url_github_answers_with() {
            let s = stuck().await;
            s.matching_pr();

            let outcome = s
                .link("  https://GitHub.com/TestOrg/TestRepo/pull/41/ ")
                .await
                .expect("linked");

            assert_eq!(
                outcome.result,
                UnconfirmedOutcome::Linked {
                    url: PR_URL.to_string()
                }
            );
            assert_eq!(
                on_disk(&s.state, s.task_id).await.pr_url.as_deref(),
                Some(PR_URL)
            );
        }

        /// L3: the pull request must be on the host of the repository gh works
        /// in; origin's host is not compared (an ssh alias names another host).
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_on_another_host_is_refused() {
            let s = stuck().await;
            let other = "https://ghe.example.com/testorg/testrepo/pull/41";
            s.gh.set("pr_view", &pr_json(other, BRANCH, &s.sha, "false"));

            let outcome = s.link(other).await.expect("answered");

            let UnconfirmedOutcome::NotThisPullRequest { reason } = outcome.result else {
                panic!("{:?}", outcome.result);
            };
            assert!(
                reason.contains("ghe.example.com") && reason.contains("github.com"),
                "{reason}"
            );
            s.assert_still_unconfirmed_and_untouched().await;
        }

        /// The panel names the repository gh works in; when gh cannot say,
        /// it says nothing rather than guess.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_panel_can_name_the_repository_gh_works_in() {
            let s = stuck().await;
            assert_eq!(
                unconfirmed::repository_gh_works_in(s.repo.checkout.to_str().unwrap())
                    .await
                    .as_deref(),
                Some("testorg/testrepo")
            );
            s.gh.set("repo_view", "{}");
            assert_eq!(
                unconfirmed::repository_gh_works_in(s.repo.checkout.to_str().unwrap()).await,
                None
            );
        }

        /// What the frontend sends and receives.
        #[test]
        fn the_wire_shapes_are_what_the_frontend_sends_and_reads() {
            let link: UnconfirmedResolution = serde_json::from_str(
                r#"{"kind":"link_existing","pr_url":"https://github.com/o/r/pull/1"}"#,
            )
            .unwrap();
            assert_eq!(
                link,
                UnconfirmedResolution::LinkExisting {
                    pr_url: "https://github.com/o/r/pull/1".into()
                }
            );
            let confirm: UnconfirmedResolution =
                serde_json::from_str(r#"{"kind":"confirm_no_pull_request","acknowledged":true}"#)
                    .unwrap();
            assert_eq!(
                confirm,
                UnconfirmedResolution::ConfirmNoPullRequest { acknowledged: true }
            );
            assert_eq!(
                serde_json::to_value(UnconfirmedOutcome::Discarded { durable: false }).unwrap(),
                serde_json::json!({"outcome":"discarded","durable":false})
            );
            assert_eq!(
                serde_json::to_value(UnconfirmedOutcome::PullRequestFound { url: "u".into() })
                    .unwrap(),
                serde_json::json!({"outcome":"pull_request_found","url":"u"})
            );
        }
    }

    async fn create(
        state: &crate::AppState,
        task_id: Uuid,
        git: Option<PathBuf>,
    ) -> Result<String, String> {
        match git {
            Some(git) => {
                test_programs::scope([("git", git)], create_pr_inner(state, &task_id.to_string()))
                    .await
            }
            None => create_pr_inner(state, &task_id.to_string()).await,
        }
    }

    async fn setup() -> (
        RepoFixture,
        String,
        Gh,
        crate::AppState,
        tempfile::TempDir,
        Uuid,
        tempfile::TempDir,
    ) {
        let repo = RepoFixture::new();
        let sha = repo.seed_task_branch_and_dirty_unrelated_checkout(BRANCH);
        let gh = Gh::install(&repo.remote).await;
        let (state, tmp) = build_test_state().await;
        let task_id = seed_task(
            &state,
            repo.checkout.to_str().unwrap(),
            Some(BRANCH),
            TaskStatus::Done,
        )
        .await;
        // On disk before anything runs, so that the board file read
        // back afterwards is evidence of what was, or was not, written.
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &|_| {})
            .await
            .expect("the board is written");
        let bin = tempfile::tempdir().expect("tempdir");
        (repo, sha, gh, state, tmp, task_id, bin)
    }
}
