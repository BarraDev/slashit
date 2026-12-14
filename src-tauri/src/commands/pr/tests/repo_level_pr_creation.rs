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

    let pushed = push_commit_gated(&dir, "task-branch", &fix, &|| Ok(()))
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

/// The other nesting: a non-colocated jj workspace inside an
/// unrelated Git repository. Git discovers the outer repository,
/// which even has a branch of the same name, but the jj workspace is
/// the nearer repository, so its backing repository is the one
/// pushed, to its own `origin`.
#[tokio::test]
async fn push_branch_pushes_a_jj_workspace_nested_in_an_unrelated_git_repository() {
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
        human_edit_revision: 0,
        generated_at: chrono::Utc::now(),
        pr_url: "https://github.com/testorg/testrepo/pull/405".to_string(),
        review_decision: None,
        comments: Vec::new(),
        items: Vec::new(),
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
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
mod stack_restack {
    use super::*;

    const CHILD_PR_URL: &str = "https://github.com/testorg/testrepo/pull/21";
    const MERGED_PARENT: &str =
        r#"[{"number":7,"state":"MERGED","baseRefName":"main","isCrossRepository":false}]"#;

    /// How the parent's pull request landed on the remote's `main`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Landing {
        /// One new commit holding the parent's changes.
        Squash,
        /// The parent's commits replayed on `main` with new object IDs.
        Rebase,
        /// A merge commit whose second parent is the parent's tip.
        Merge,
    }

    #[derive(Clone, Copy, Debug)]
    struct Spec {
        landing: Landing,
        /// The parent's branch is deleted on `origin` after landing.
        delete_parent: bool,
        /// The parent got another commit after the task forked from
        /// it, and that commit landed with the rest.
        parent_commit_after_fork: bool,
        /// The parent's last commit was amended (and force-pushed)
        /// after the task forked from it, so what landed does not
        /// contain the commit the task was built on.
        amend_parent_after_fork: bool,
        /// `main` itself changed the task's own file before the
        /// parent landed, so replaying the task's commits conflicts.
        main_edits_child_file: bool,
        /// `main` itself already made the task's first change (B1)
        /// before the parent landed, so replaying B1 leaves it empty.
        main_has_first_child_change: bool,
        /// The parent had this many commits of its own (on p.txt)
        /// before A1, all listed in its pull request.
        parent_commits_before_a1: usize,
        /// The task forked from the parent while the parent still had
        /// no commits of its own, so the fork point is `main`'s commit.
        child_forks_before_parent_commits: bool,
        /// A1 also writes c.txt (c1) and A2 rewrites it (c2), so
        /// replaying A1 onto what landed conflicts on a.txt and c.txt.
        parent_touches_a_second_file: bool,
    }

    impl Spec {
        fn new(landing: Landing) -> Self {
            Spec {
                landing,
                delete_parent: false,
                parent_commit_after_fork: false,
                amend_parent_after_fork: false,
                main_edits_child_file: false,
                main_has_first_child_change: false,
                parent_commits_before_a1: 0,
                child_forks_before_parent_commits: false,
                parent_touches_a_second_file: false,
            }
        }
    }

    /// A stack whose parent has landed on the remote's `main`.
    struct Landed {
        repo: RepoFixture,
        /// The task's own Git worktree, with `task-branch` checked out.
        worktree: PathBuf,
        /// The parent's tip the task's branch was created at (`A2`).
        base_commit: String,
        /// The task's branch tip before anything ran (`B2`).
        child_tip: String,
        /// What the parent's pull request listed as its commits.
        pr_commits: Vec<String>,
        /// What GitHub reports as the parent's `mergeCommit`.
        merge_commit: String,
    }

    fn commit_file(dir: &Path, file: &str, content: &str, subject: &str) {
        std::fs::write(dir.join(file), content).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", subject]);
    }

    /// `git` that may fail, for the steps a test expects to fail.
    fn git_status(dir: &Path, args: &[&str]) -> (bool, String) {
        let output = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    }

    /// `main` <- `task-parent` (A1: a.txt v1; A2: a.txt v2 and
    /// a2.txt, so A2 rewrites A1's line) <- `task-branch` (B1, B2 on
    /// b.txt), the parent pushed, the task's branch in a worktree of
    /// its own and never pushed. Then, on a separate clone standing in
    /// for GitHub, `main` gets its own commit M2 and the parent lands
    /// as `spec.landing` says. The checkout's `origin/main` is left
    /// stale on purpose: nothing the code under test relies on may
    /// come from an earlier fetch.
    fn land(spec: Spec) -> Landed {
        let repo = RepoFixture::new();
        let co = repo.checkout.clone();
        git(&co, &["config", "user.name", "Test"]);
        git(&co, &["config", "user.email", "test@example.com"]);
        git(&co, &["checkout", "-q", "-b", "task-parent"]);
        let parent_commits = |co: &Path| {
            for n in 0..spec.parent_commits_before_a1 {
                commit_file(co, "p.txt", &format!("{n}\n"), &format!("P{n}"));
            }
            if spec.parent_touches_a_second_file {
                std::fs::write(co.join("c.txt"), "c1\n").unwrap();
            }
            commit_file(co, "a.txt", "v1\n", "A1");
            std::fs::write(co.join("a2.txt"), "x\n").unwrap();
            if spec.parent_touches_a_second_file {
                std::fs::write(co.join("c.txt"), "c2\n").unwrap();
            }
            commit_file(co, "a.txt", "v2\n", "A2");
        };
        if !spec.child_forks_before_parent_commits {
            parent_commits(&co);
        }
        let base_commit = git(&co, &["rev-parse", "task-parent"]);
        git(&co, &["checkout", "-q", "-b", "task-branch"]);
        commit_file(&co, "b.txt", "b1\n", "B1");
        commit_file(&co, "b.txt", "b2\n", "B2");
        let child_tip = git(&co, &["rev-parse", "task-branch"]);
        if spec.child_forks_before_parent_commits {
            git(&co, &["checkout", "-q", "task-parent"]);
            parent_commits(&co);
        }
        git(&co, &["push", "-q", "origin", "task-parent"]);
        git(&co, &["checkout", "-q", "main"]);
        let worktree = repo._tmp.path().join("task-worktree");
        git(
            &co,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "task-branch",
            ],
        );

        if spec.parent_commit_after_fork {
            git(&co, &["checkout", "-q", "task-parent"]);
            commit_file(&co, "a.txt", "v3\n", "A3");
            git(&co, &["push", "-q", "origin", "task-parent"]);
            git(&co, &["checkout", "-q", "main"]);
        }
        if spec.amend_parent_after_fork {
            git(&co, &["checkout", "-q", "task-parent"]);
            std::fs::write(co.join("a.txt"), "v2 amended\n").unwrap();
            git(&co, &["commit", "-q", "-a", "--amend", "-m", "A2 amended"]);
            git(&co, &["push", "-q", "-f", "origin", "task-parent"]);
            git(&co, &["checkout", "-q", "main"]);
        }

        let hub = repo._tmp.path().join("hub");
        git(
            repo._tmp.path(),
            &[
                "clone",
                "-q",
                "-b",
                "main",
                repo.remote.to_str().unwrap(),
                hub.to_str().unwrap(),
            ],
        );
        let pr_commits: Vec<String> = git(
            &hub,
            &["rev-list", "--reverse", "origin/main..origin/task-parent"],
        )
        .lines()
        .map(str::to_string)
        .collect();
        if spec.main_edits_child_file {
            commit_file(&hub, "b.txt", "main's own b\n", "M2");
        } else if spec.main_has_first_child_change {
            commit_file(&hub, "b.txt", "b1\n", "M2");
        } else {
            commit_file(&hub, "m.txt", "m2\n", "M2");
        }
        match spec.landing {
            Landing::Squash => {
                git(&hub, &["merge", "-q", "--squash", "origin/task-parent"]);
                git(&hub, &["commit", "-q", "-m", "Parent work (#7)"]);
            }
            Landing::Rebase => {
                for commit in &pr_commits {
                    git(&hub, &["cherry-pick", commit]);
                }
            }
            Landing::Merge => {
                git(
                    &hub,
                    &[
                        "merge",
                        "-q",
                        "--no-ff",
                        "origin/task-parent",
                        "-m",
                        "Merge pull request #7",
                    ],
                );
            }
        }
        let merge_commit = git(&hub, &["rev-parse", "HEAD"]);
        git(&hub, &["push", "-q", "origin", "main"]);
        if spec.delete_parent {
            git(&hub, &["push", "-q", "origin", "--delete", "task-parent"]);
        }
        Landed {
            repo,
            worktree,
            base_commit,
            child_tip,
            pr_commits,
            merge_commit,
        }
    }

    /// `gh`'s answers for a parent whose pull request #7 was merged
    /// into `main`: the lookup by head branch, the pull request
    /// itself with its merge commit, and its commits, listed through
    /// the REST API with every page read.
    fn merged_parent_answers(landed: &Landed) -> Vec<(String, String)> {
        merged_parent_answers_listing(landed, &landed.pr_commits)
    }

    /// [`merged_parent_answers`], with `listed` as the commits the
    /// REST API lists for the pull request.
    fn merged_parent_answers_listing(landed: &Landed, listed: &[String]) -> Vec<(String, String)> {
        let view = format!(
            r#"{{"state":"MERGED","baseRefName":"main","headRefName":"task-parent","isCrossRepository":false,"mergeCommit":{{"oid":"{}"}}"#,
            landed.merge_commit,
        );
        vec![
            any_pr_list_of("task-parent", MERGED_PARENT),
            (
                "pr view 7 --json state,baseRefName,headRefName,isCrossRepository,mergeCommit"
                    .to_string(),
                format!("printf '%s' '{view}}}'"),
            ),
            (
                "api --paginate repos/{owner}/{repo}/pulls/7/commits --jq .[].sha".to_string(),
                format!("printf '%s\\n' {}", listed.join(" ")),
            ),
        ]
    }

    /// A task stacked on `task-parent`, on `task-branch` in the
    /// fixture's worktree, whose recorded fork point is `base_commit`.
    async fn seed_stacked_task(
        state: &crate::AppState,
        landed: &Landed,
        base_commit: Option<&str>,
    ) -> Uuid {
        let task_id = seed_origin_task(state, &landed.repo, stacked_on_parent(), true).await;
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        // Not Human Review: a pull request for a task awaiting a decision
        // is refused without an approval (U3a), and restacking reads no
        // status, so this fixture uses a state the delivery is allowed from.
        task.status = TaskStatus::Done;
        task.worktree_path = Some(landed.worktree.to_str().unwrap().to_string());
        task.base_commit = base_commit.map(str::to_string);
        task_id
    }

    fn backup_ref(task_id: Uuid) -> String {
        format!("refs/slashit/restack-backup/{task_id}")
    }

    /// Where `refname` points, read exactly, or `None`.
    fn ref_at(dir: &Path, refname: &str) -> Option<String> {
        git(
            dir,
            &["for-each-ref", "--format=%(refname) %(objectname)", refname],
        )
        .lines()
        .find_map(|line| {
            let (name, oid) = line.split_once(' ')?;
            (name == refname).then(|| oid.to_string())
        })
    }

    fn local_tip(landed: &Landed) -> String {
        ref_at(&landed.repo.checkout, "refs/heads/task-branch").expect("task branch")
    }

    fn remote_main(landed: &Landed) -> String {
        git(
            &landed.repo.checkout,
            &["ls-remote", "origin", "refs/heads/main"],
        )
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
    }

    /// Whether the worktree is in the middle of a rebase or a merge.
    fn mid_operation(worktree: &Path) -> bool {
        ["rebase-merge", "rebase-apply", "MERGE_HEAD"]
            .iter()
            .any(|name| {
                let path = git(worktree, &["rev-parse", "--git-path", name]);
                worktree.join(path).exists()
            })
    }

    fn subjects(dir: &Path, range: &str) -> Vec<String> {
        git(dir, &["log", "--reverse", "--format=%s", range])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Everything a refusal must have left alone: the task's branch
    /// and worktree exactly as they were, no backup ref, nothing on
    /// the remote, no pull request, and the task's record untouched.
    async fn assert_untouched(
        name: &str,
        state: &crate::AppState,
        landed: &Landed,
        task_id: Uuid,
        mock: &MockGh,
    ) {
        assert_eq!(
            local_tip(landed),
            landed.child_tip,
            "{name}: the branch must not move"
        );
        assert_eq!(
            git(&landed.worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/task-branch",
            "{name}: the worktree must be back on its branch"
        );
        assert!(
            !mid_operation(&landed.worktree),
            "{name}: no rebase may be left behind"
        );
        assert_eq!(
            ref_at(&landed.repo.checkout, &backup_ref(task_id)),
            None,
            "{name}"
        );
        assert_eq!(
            landed.repo.remote_has_branch("task-branch"),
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
        let task = &tasks[&task_id];
        assert_eq!(
            task.base_commit.as_deref(),
            Some(landed.base_commit.as_str()),
            "{name}"
        );
        assert_eq!(task.branch_origin, stacked_on_parent(), "{name}");
        assert!(task.pr_url.is_none(), "{name}");
    }

    /// Squash and rebase merges give the parent's work new commits on
    /// `main`, so the task's branch still carries the parent's old
    /// ones and a pull request from it would list them all. Before
    /// the first push the branch is replayed from its recorded fork
    /// point onto `main` as `origin` has it now: the pull request
    /// then holds exactly the task's commits and files, the push is
    /// the branch's creation, and the task records the new base and
    /// that the branch now starts from the default base. Whether the
    /// parent's branch was kept or deleted after merging, and whether
    /// the parent had more commits after the task forked, make no
    /// difference.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unpublished_task_is_restacked_onto_the_default_branch_its_parent_landed_on() {
        let _guard = PATH_LOCK.lock().await;
        let cases = [
            ("squash, parent kept", Spec::new(Landing::Squash)),
            (
                "squash, parent deleted",
                Spec {
                    delete_parent: true,
                    ..Spec::new(Landing::Squash)
                },
            ),
            ("rebase, parent kept", Spec::new(Landing::Rebase)),
            (
                "rebase, parent deleted",
                Spec {
                    delete_parent: true,
                    ..Spec::new(Landing::Rebase)
                },
            ),
            (
                "squash, parent committed after the fork",
                Spec {
                    parent_commit_after_fork: true,
                    ..Spec::new(Landing::Squash)
                },
            ),
        ];
        for (name, spec) in cases {
            let landed = land(spec);
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            let parent_task_id = seed_task(
                &state,
                landed.repo.checkout.to_str().unwrap(),
                Some("task-parent"),
                TaskStatus::Done,
            )
            .await;
            let repository_id = {
                let tasks = state.task.tasks.read().await;
                state.project.projects.read().await[&tasks[&task_id].project_id]
                    .repository_id
                    .unwrap()
            };
            {
                let mut tasks = state.task.tasks.write().await;
                let task = tasks.get_mut(&task_id).unwrap();
                task.dependencies = vec![parent_task_id];
                task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
                    format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                    policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                    task_id,
                    repository_id,
                    branch: "task-branch".to_string(),
                    admitted_commit: landed.base_commit.clone(),
                    dependencies: vec![crate::domain::task::DependencyAdmission {
                        task_id: parent_task_id,
                        requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                            landed.base_commit.clone(),
                        ]),
                    }],
                });
            }
            assert_eq!(landed.repo.remote_has_branch("task-branch"), None, "{name}");

            let result = create_pr_inner(&state, &task_id.to_string()).await;

            assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{name}");
            assert_eq!(
                pr_create_tail(&mock.read_log()),
                Some(vec![
                    "--head".into(),
                    "task-branch".into(),
                    "--base".into(),
                    "main".into()
                ]),
                "{name}: {}",
                mock.read_log()
            );
            let onto = remote_main(&landed);
            let tip = local_tip(&landed);
            assert_ne!(
                tip, landed.child_tip,
                "{name}: the branch must have been restacked"
            );
            assert_eq!(
                landed.repo.remote_has_branch("task-branch").as_deref(),
                Some(tip.as_str()),
                "{name}: the restacked branch is what was pushed"
            );
            let co = &landed.repo.checkout;
            git(co, &["fetch", "-q", "origin"]);
            assert_eq!(
                subjects(co, "origin/main..origin/task-branch"),
                ["B1", "B2"],
                "{name}"
            );
            assert_eq!(
                git(
                    co,
                    &["diff", "--name-only", "origin/main...origin/task-branch"]
                ),
                "b.txt",
                "{name}"
            );
            assert_eq!(git(co, &["rev-parse", "task-branch^^"]), onto, "{name}");
            assert_eq!(
                git(&landed.worktree, &["symbolic-ref", "HEAD"]),
                "refs/heads/task-branch",
                "{name}"
            );
            assert_eq!(
                git(&landed.worktree, &["status", "--porcelain"]),
                "",
                "{name}"
            );
            assert!(!mid_operation(&landed.worktree), "{name}");
            assert_eq!(
                ref_at(co, &backup_ref(task_id)),
                None,
                "{name}: the backup is retired"
            );
            let tasks = state.task.tasks.read().await;
            let task = &tasks[&task_id];
            assert_eq!(task.base_commit.as_deref(), Some(onto.as_str()), "{name}");
            assert_eq!(
                task.branch_origin,
                Some(crate::domain::BranchOrigin::DefaultBase {
                    branch: Some("main".to_string())
                }),
                "{name}"
            );
            assert_eq!(
                task.checkout_admission
                    .as_ref()
                    .map(|a| a.admitted_commit.as_str()),
                Some(onto.as_str()),
                "{name}: admission follows the restacked checkout"
            );
            assert_eq!(
                task.checkout_admission
                    .as_ref()
                    .map(|a| &a.dependencies[0].requirement),
                Some(&crate::domain::task::DependencyRequirement::Commits(vec![
                    landed.merge_commit.clone()
                ])),
                "{name}: parent requirement follows the verified merged parent"
            );
            assert_eq!(task.pr_url.as_deref(), Some(CHILD_PR_URL), "{name}");
        }
    }

    /// A stacked task whose parent landed, approved at its current tip and
    /// not yet delivered, with the mock `gh` that answers for it.
    async fn approved_restackable_task(
    ) -> (Landed, MockGh, crate::AppState, tempfile::TempDir, Uuid) {
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let parent_task_id = seed_task(
            &state,
            landed.repo.checkout.to_str().unwrap(),
            Some("task-parent"),
            TaskStatus::Done,
        )
        .await;
        let repository_id = {
            let tasks = state.task.tasks.read().await;
            state.project.projects.read().await[&tasks[&task_id].project_id]
                .repository_id
                .unwrap()
        };
        let approved = landed.child_tip.clone();
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.dependencies = vec![parent_task_id];
            task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
                format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                task_id,
                repository_id,
                branch: "task-branch".to_string(),
                admitted_commit: landed.base_commit.clone(),
                dependencies: vec![crate::domain::task::DependencyAdmission {
                    task_id: parent_task_id,
                    requirement: crate::domain::task::DependencyRequirement::Commits(vec![landed
                        .base_commit
                        .clone()]),
                }],
            });
            task.status = TaskStatus::HumanReview;
            task.human_review
                .approve(Some(approved), chrono::Utc::now());
        }
        (landed, mock, state, tmp, task_id)
    }

    fn creates(mock: &MockGh) -> usize {
        mock.read_log().matches("\npr\ncreate\n").count()
    }

    /// An approved delivery that restacks replays the approved commits
    /// and publishes the rewritten tip. The approval still names the
    /// commit it was given for, and that is the commit the delivery was
    /// admitted against, so the re-check before `gh pr create` holds and
    /// exactly one pull request is opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_approved_delivery_that_restacks_opens_exactly_one_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let (landed, mock, state, _tmp, task_id) = approved_restackable_task().await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        assert_eq!(creates(&mock), 1, "{}", mock.read_log());
        let tip = local_tip(&landed);
        assert_ne!(tip, landed.child_tip, "the branch was restacked");
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(tip.as_str())
        );
        let task = state.task.tasks.read().await[&task_id].clone();
        assert_eq!(task.pr_url.as_deref(), Some(CHILD_PR_URL));
        assert_eq!(task.pr_create_unconfirmed, None);
    }

    /// The same delivery, with the approval withdrawn after the restack
    /// and the push: no pull request is opened, the pushed rewritten tip
    /// stays, and nothing is left recorded as sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_approval_withdrawn_after_the_restack_and_push_opens_no_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let (landed, mock, state, _tmp, task_id) = approved_restackable_task().await;
        let tasks = state.task.tasks.clone();
        crate::commands::pr::after_record_hook::arm(
            landed.repo.checkout.to_str().unwrap(),
            move || {
                tasks
                    .try_write()
                    .expect("no reader holds the task map in the window")
                    .get_mut(&task_id)
                    .expect("the task")
                    .human_review
                    .withdraw_approval();
            },
        );

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("the approval is gone");

        assert!(error.contains("no longer in Human Review"), "{error}");
        assert_eq!(creates(&mock), 0, "{}", mock.read_log());
        let tip = local_tip(&landed);
        assert_ne!(tip, landed.child_tip, "the branch was restacked");
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(tip.as_str()),
            "the verified push stands"
        );
        let task = state.task.tasks.read().await[&task_id].clone();
        assert_eq!((task.pr_url, task.pr_create_unconfirmed), (None, None));
    }

    /// A different approved commit in the window is still refused after a
    /// restack: the delivery was admitted against the commit that was
    /// approved, not against whatever is approved now.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_approved_commit_after_the_restack_opens_no_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let (landed, mock, state, _tmp, task_id) = approved_restackable_task().await;
        let other = remote_main(&landed);
        let tasks = state.task.tasks.clone();
        crate::commands::pr::after_record_hook::arm(
            landed.repo.checkout.to_str().unwrap(),
            move || {
                let mut tasks = tasks
                    .try_write()
                    .expect("no reader holds the task map in the window");
                let review = &mut tasks.get_mut(&task_id).expect("the task").human_review;
                review.withdraw_approval();
                review.approve(Some(other), chrono::Utc::now());
            },
        );

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("the approval covers another commit");

        assert!(error.contains("different commit"), "{error}");
        assert_eq!(creates(&mock), 0, "{}", mock.read_log());
    }

    /// With a merge commit the parent's own commits are on `main`
    /// unchanged, so the task's branch already differs from `main` by
    /// exactly its own commits. Nothing is rewritten and nothing about
    /// the task's recorded provenance changes; the pull request is
    /// opened against `main` with the branch as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_whose_parent_landed_with_a_merge_commit_is_opened_without_a_rewrite() {
        let _guard = PATH_LOCK.lock().await;
        for delete_parent in [false, true] {
            let landed = land(Spec {
                delete_parent,
                ..Spec::new(Landing::Merge)
            });
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            let parent_task_id = seed_task(
                &state,
                landed.repo.checkout.to_str().unwrap(),
                Some("task-parent"),
                TaskStatus::Done,
            )
            .await;
            let repository_id = {
                let tasks = state.task.tasks.read().await;
                state.project.projects.read().await[&tasks[&task_id].project_id]
                    .repository_id
                    .unwrap()
            };
            let admission = crate::domain::task::CheckoutAdmission {
                format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                task_id,
                repository_id,
                branch: "task-branch".into(),
                admitted_commit: landed.child_tip.clone(),
                dependencies: vec![crate::domain::task::DependencyAdmission {
                    task_id: parent_task_id,
                    requirement: crate::domain::task::DependencyRequirement::Commits(vec![landed
                        .base_commit
                        .clone()]),
                }],
            };
            {
                let mut tasks = state.task.tasks.write().await;
                let task = tasks.get_mut(&task_id).unwrap();
                task.dependencies = vec![parent_task_id];
                task.checkout_admission = Some(admission.clone());
            }

            let result = create_pr_inner(&state, &task_id.to_string()).await;

            assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{delete_parent}");
            assert_eq!(
                pr_create_tail(&mock.read_log()),
                Some(vec![
                    "--head".into(),
                    "task-branch".into(),
                    "--base".into(),
                    "main".into()
                ]),
            );
            assert_eq!(local_tip(&landed), landed.child_tip, "no rewrite");
            assert_eq!(
                landed.repo.remote_has_branch("task-branch").as_deref(),
                Some(landed.child_tip.as_str())
            );
            let co = &landed.repo.checkout;
            git(co, &["fetch", "-q", "origin"]);
            assert_eq!(
                subjects(co, "origin/main..origin/task-branch"),
                ["B1", "B2"]
            );
            assert_eq!(
                git(
                    co,
                    &["diff", "--name-only", "origin/main...origin/task-branch"]
                ),
                "b.txt"
            );
            assert_eq!(ref_at(co, &backup_ref(task_id)), None);
            let tasks = state.task.tasks.read().await;
            assert_eq!(
                tasks[&task_id].base_commit.as_deref(),
                Some(landed.base_commit.as_str())
            );
            assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
            assert_eq!(
                tasks[&task_id].checkout_admission.as_ref(),
                Some(&admission),
                "the required commit already on landed main keeps its admission intact"
            );
        }
    }

    /// Replaying from the recorded fork point is not the same as a
    /// plain `git rebase main`. When a later parent commit rewrites an
    /// earlier one's lines and the parent was squashed, the plain
    /// rebase tries to replay the parent's commits too and conflicts
    /// on the first of them; the restack replays only the task's.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_restack_succeeds_where_a_plain_rebase_onto_main_would_conflict() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));

        let scratch = landed.repo._tmp.path().join("scratch");
        git(
            landed.repo._tmp.path(),
            &[
                "clone",
                "-q",
                landed.repo.checkout.to_str().unwrap(),
                scratch.to_str().unwrap(),
            ],
        );
        git(
            &scratch,
            &["checkout", "-q", "-b", "child", &landed.child_tip],
        );
        git(
            &scratch,
            &[
                "fetch",
                "-q",
                landed.repo.remote.to_str().unwrap(),
                "main:landed-main",
            ],
        );
        let (plain_ok, plain_out) = git_status(&scratch, &["rebase", "landed-main"]);
        assert!(!plain_ok, "a plain rebase must conflict here: {plain_out}");
        assert!(plain_out.contains("a.txt"), "{plain_out}");

        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        let co = &landed.repo.checkout;
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"]
        );
        assert_eq!(git(co, &["show", "origin/task-branch:a.txt"]), "v2");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_required_non_parent_commit_missing_from_landed_base_refuses_without_mutation() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let parent_task_id = seed_task(
            &state,
            landed.repo.checkout.to_str().unwrap(),
            Some("task-parent"),
            TaskStatus::Done,
        )
        .await;
        let other_dependency_id = seed_task(
            &state,
            landed.repo.checkout.to_str().unwrap(),
            Some("another-dependency-branch"),
            TaskStatus::Done,
        )
        .await;
        let repository_id = {
            let tasks = state.task.tasks.read().await;
            state.project.projects.read().await[&tasks[&task_id].project_id]
                .repository_id
                .unwrap()
        };
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.dependencies = vec![parent_task_id, other_dependency_id];
            task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
                format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                task_id,
                repository_id,
                branch: "task-branch".into(),
                admitted_commit: landed.child_tip.clone(),
                dependencies: vec![
                    crate::domain::task::DependencyAdmission {
                        task_id: parent_task_id,
                        requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                            landed.base_commit.clone(),
                        ]),
                    },
                    crate::domain::task::DependencyAdmission {
                        task_id: other_dependency_id,
                        requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                            landed.pr_commits[0].clone(),
                        ]),
                    },
                ],
            });
        }
        let record_before = serde_json::to_value(&state.task.tasks.read().await[&task_id]).unwrap();
        let refs_before = git(
            &landed.repo.checkout,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .filter(|line| !line.starts_with("refs/remotes/"))
        .collect::<Vec<_>>()
        .join("\n");

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("unlanded required work refuses restack");

        assert!(
            error.contains("admitted dependency work is not present on the landed base"),
            "{error}"
        );
        assert_untouched("missing required commit", &state, &landed, task_id, &mock).await;
        let refs_after = git(
            &landed.repo.checkout,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .filter(|line| !line.starts_with("refs/remotes/"))
        .collect::<Vec<_>>()
        .join("\n");
        assert_eq!(refs_after, refs_before, "all local refs stay unchanged");
        assert_eq!(
            serde_json::to_value(&state.task.tasks.read().await[&task_id]).unwrap(),
            record_before,
            "the complete Task record is unchanged"
        );
        assert!(landed.worktree.is_dir(), "the checkout is preserved");
        assert_eq!(
            git(&landed.worktree, &["rev-parse", "HEAD"]),
            landed.child_tip
        );
    }

    /// When the parent was amended after the task forked from it, the
    /// commit the task was built on is not among what landed. Replaying
    /// onto `main` would silently drop what the task inherited, and
    /// opening the branch as it is would list the old parent commits,
    /// so pull request creation is refused before anything changes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_built_on_a_parent_commit_that_did_not_land_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec {
            amend_parent_after_fork: true,
            ..Spec::new(Landing::Squash)
        });
        assert!(!landed.pr_commits.contains(&landed.base_commit));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("refused");

        assert!(
            error.contains("not among the commits of pull request #7"),
            "{error}"
        );
        assert!(error.contains(&landed.base_commit), "{error}");
        assert_untouched("amended parent", &state, &landed, task_id, &mock).await;
    }

    /// A worktree with uncommitted changes is never rebased, and the
    /// refusal comes before the backup ref is written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_worktree_with_uncommitted_changes_is_refused_before_anything_changes() {
        let _guard = PATH_LOCK.lock().await;
        for (name, file, content) in [
            ("tracked change", "b.txt", "not committed\n"),
            ("untracked file", "notes.txt", "scratch\n"),
        ] {
            let landed = land(Spec::new(Landing::Squash));
            std::fs::write(landed.worktree.join(file), content).unwrap();
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

            let error = create_pr_inner(&state, &task_id.to_string())
                .await
                .expect_err(name);

            assert!(error.contains("uncommitted changes"), "{name}: {error}");
            assert!(error.contains(file), "{name}: {error}");
            assert_untouched(name, &state, &landed, task_id, &mock).await;
            assert_eq!(
                std::fs::read_to_string(landed.worktree.join(file)).unwrap(),
                content,
                "{name}"
            );
        }
    }

    /// A task commit that conflicts with `main` stops the rebase. It
    /// is aborted, the branch and the worktree are back exactly where
    /// they were, the backup is retired once that is verified, and
    /// the refusal names the conflicting file. Nothing is pushed and
    /// no pull request is opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_that_conflicts_is_aborted_and_refused() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec {
            main_edits_child_file: true,
            ..Spec::new(Landing::Squash)
        });
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("conflict");

        assert!(error.contains("b.txt"), "{error}");
        assert!(error.contains("Nothing was pushed"), "{error}");
        assert_untouched("conflict", &state, &landed, task_id, &mock).await;
    }

    /// A branch whose recorded fork point is no longer among its
    /// ancestors was already moved off it, by an earlier restack or by
    /// hand. It is not replayed a second time: the pull request is
    /// opened from the branch as it is, as it was before restacking
    /// existed, and the task's record is left alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_already_moved_off_its_fork_point_is_not_restacked_again() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        git(&landed.worktree, &["fetch", "-q", "origin", "main"]);
        git(
            &landed.worktree,
            &[
                "rebase",
                "-q",
                "--onto",
                "FETCH_HEAD",
                &landed.base_commit,
                "task-branch",
            ],
        );
        let moved = local_tip(&landed);
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
        assert_eq!(local_tip(&landed), moved, "not replayed again");
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(moved.as_str())
        );
        assert!(
            !mock.read_log().contains("\npr\nview\n7\n"),
            "{}",
            mock.read_log()
        );
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
    }

    /// A task branch that is already on `origin`, or already has a
    /// pull request, is published and is never rewritten; no push
    /// here is ever forced. On `origin` with no pull request yet (an
    /// earlier push went through and `gh pr create` did not), it is
    /// opened as it is only when no restack is needed, as after a
    /// merge-commit landing. When one would be needed, opening it
    /// would list the parent's commits again, so pull request
    /// creation is refused and the remote branch keeps its commit.
    /// A branch with a pull request already has it linked, as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_task_branch_is_never_rewritten() {
        let _guard = PATH_LOCK.lock().await;

        // Pushed at B2, then committed on locally: the lease the
        // refusal suggests must name what origin has, not the local
        // tip, or it would be stale and the push would be refused.
        let landed = land(Spec::new(Landing::Squash));
        git(
            &landed.repo.checkout,
            &["push", "-q", "origin", "task-branch"],
        );
        commit_file(&landed.worktree, "b.txt", "b3\n", "B3");
        let local = local_tip(&landed);
        assert_ne!(local, landed.child_tip);
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("pushed, needs restack");

        assert!(error.contains("already on origin"), "{error}");
        assert!(error.contains("Restack onto merged parent"), "{error}");
        assert!(!error.contains(&local), "{error}");
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            None,
            "{}",
            mock.read_log()
        );
        assert_eq!(local_tip(&landed), local);
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(landed.child_tip.as_str())
        );
        assert_eq!(ref_at(&landed.repo.checkout, &backup_ref(task_id)), None);
        {
            let tasks = state.task.tasks.read().await;
            assert_eq!(
                tasks[&task_id].base_commit.as_deref(),
                Some(landed.base_commit.as_str())
            );
            assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
            assert!(tasks[&task_id].pr_url.is_none());
        }
        drop(mock);
        drop(state);

        let landed = land(Spec::new(Landing::Merge));
        git(
            &landed.repo.checkout,
            &["push", "-q", "origin", "task-branch"],
        );
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
        );
        assert_eq!(local_tip(&landed), landed.child_tip);
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(landed.child_tip.as_str())
        );
        drop(mock);
        drop(state);

        let landed = land(Spec::new(Landing::Squash));
        let existing = "https://github.com/testorg/testrepo/pull/20";
        let mut answers = merged_parent_answers(&landed);
        answers.push((
            "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository".to_string(),
            format!(r#"printf '%s' '[{{"url":"{existing}","headRefName":"task-branch","isCrossRepository":false}}]'"#),
        ));
        let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(existing));
        assert_eq!(local_tip(&landed), landed.child_tip);
        assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
        assert_eq!(pr_create_tail(&mock.read_log()), None);
    }

    /// A branch another task is stacked on, or another local branch
    /// contains, is not restacked: that dependent would be left on
    /// the old commits, its pull request would list them, and once
    /// this branch landed the dependent's own fork point would be
    /// missing from it, so it could never be restacked. Refused
    /// before anything changes, naming the dependent. A task in a
    /// project of another repository whose recorded stack parent
    /// happens to have the same name is not a dependent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_another_branch_builds_on_is_not_restacked() {
        let _guard = PATH_LOCK.lock().await;
        for dependent_task in [true, false] {
            let name = if dependent_task {
                "dependent task"
            } else {
                "local branch"
            };
            let landed = land(Spec::new(Landing::Squash));
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            if dependent_task {
                let project_id = state.task.tasks.read().await[&task_id].project_id;
                let mut grandchild =
                    create_test_task_full("grandchild work", project_id, TaskStatus::InProgress, 1);
                grandchild.branch_name = Some("task-grandchild".to_string());
                grandchild.branch_origin = Some(crate::domain::BranchOrigin::Stacked {
                    parent_branch: "task-branch".to_string(),
                });
                state
                    .task
                    .tasks
                    .write()
                    .await
                    .insert(grandchild.id, grandchild);
            } else {
                git(
                    &landed.repo.checkout,
                    &["branch", "experiment", "task-branch"],
                );
            }

            let error = create_pr_inner(&state, &task_id.to_string())
                .await
                .expect_err(name);

            if dependent_task {
                assert!(error.contains("grandchild work"), "{name}: {error}");
                assert!(error.contains("task-grandchild"), "{name}: {error}");
            } else {
                assert!(error.contains("experiment"), "{name}: {error}");
            }
            assert!(error.contains("strand"), "{name}: {error}");
            assert_untouched(name, &state, &landed, task_id, &mock).await;
        }

        let landed = land(Spec::new(Landing::Squash));
        let elsewhere = RepoFixture::new();
        let _mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let other = seed_task(
            &state,
            elsewhere.checkout.to_str().unwrap(),
            Some("task-grandchild"),
            TaskStatus::InProgress,
        )
        .await;
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&other)
            .unwrap()
            .branch_origin = Some(crate::domain::BranchOrigin::Stacked {
            parent_branch: "task-branch".to_string(),
        });

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(
            result.as_deref(),
            Ok(CHILD_PR_URL),
            "another repository's task"
        );
        assert_ne!(local_tip(&landed), landed.child_tip, "restacked");
    }

    /// `gh pr view --json commits` lists only a pull request's first
    /// 100 commits. A fork point further in is still found, because
    /// the commits are listed through the REST API, every page read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fork_point_past_the_first_hundred_parent_commits_is_found() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec {
            parent_commits_before_a1: 105,
            ..Spec::new(Landing::Squash)
        });
        assert_eq!(landed.pr_commits.last(), Some(&landed.base_commit));
        assert!(landed.pr_commits.len() > 100);
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        let co = &landed.repo.checkout;
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"]
        );
    }

    /// GitHub lists at most 250 commits of a pull request. When the
    /// listing is that long and the fork point is not in it, it may
    /// simply be past the end, so the refusal says the pull request
    /// is too long to prove it, not that the parent was rewritten.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_parent_pull_request_too_long_to_list_is_refused_as_unprovable() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let listed: Vec<String> = (0..250).map(|n| format!("{n:040x}")).collect();
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers_listing(&landed, &listed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("unprovable");

        assert!(error.contains("250"), "{error}");
        assert!(!error.contains("was rewritten"), "{error}");
        assert_untouched("too long", &state, &landed, task_id, &mock).await;
    }

    /// A task that forked from its parent before the parent had any
    /// commits of its own started from `main`'s commit, which is not
    /// among the parent's pull request commits and never needed to
    /// be. Nothing needs rewriting: the pull request is opened, not
    /// refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_forked_before_its_parent_had_commits_is_opened_without_a_rewrite() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec {
            child_forks_before_parent_commits: true,
            ..Spec::new(Landing::Squash)
        });
        assert!(!landed.pr_commits.contains(&landed.base_commit));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
        );
        assert_eq!(local_tip(&landed), landed.child_tip, "no rewrite");
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
    }

    /// A task commit that `main` already made becomes empty when
    /// replayed, and git drops it. The replayed branch then no longer
    /// holds each of the task's commits, fails verification, and is
    /// put back exactly where it was; pull request creation is
    /// refused with nothing pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replay_that_loses_a_task_commit_is_rolled_back_and_refused() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec {
            main_has_first_child_change: true,
            ..Spec::new(Landing::Squash)
        });
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("unverified");

        assert!(error.contains("did not verify"), "{error}");
        assert!(error.contains("is back at"), "{error}");
        assert_untouched("empty replay", &state, &landed, task_id, &mock).await;
    }

    /// The task's record is compared before the restack is written
    /// onto it. When the branch, fork point or parent it records
    /// changed while the rebase ran, the restack is not recorded over
    /// it: the branch is rolled back and pull request creation is
    /// refused. A `post-rewrite` hook holds the rebase open while the
    /// record is changed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_whose_task_changed_meanwhile_is_rolled_back() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let hooks = landed.repo._tmp.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let entered = landed.repo._tmp.path().join("hook-entered");
        let release = landed.repo._tmp.path().join("hook-release");
        write_executable(
            &hooks.join("post-rewrite"),
            &format!(
                "#!/bin/sh\ncat >/dev/null\ntouch {entered:?}\nwhile [ ! -e {release:?} ]; do sleep 0.05; done\n"
            ),
        );
        git(
            &landed.repo.checkout,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let repository_id = {
            let tasks = state.task.tasks.read().await;
            state.project.projects.read().await[&tasks[&task_id].project_id]
                .repository_id
                .unwrap()
        };
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.dependencies.clear();
            task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
                format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                task_id,
                repository_id,
                branch: "task-branch".to_string(),
                admitted_commit: landed.base_commit.clone(),
                dependencies: Vec::new(),
            });
        }
        let state = std::sync::Arc::new(state);

        let running = tokio::spawn({
            let state = state.clone();
            let task_id = task_id.to_string();
            async move { create_pr_inner(&state, &task_id).await }
        });
        for _ in 0..600 {
            if entered.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            entered.exists(),
            "the rebase never reached its post-rewrite hook"
        );
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&task_id)
            .unwrap()
            .checkout_admission = None;
        std::fs::write(&release, "").unwrap();
        let error = running.await.unwrap().expect_err("changed meanwhile");

        assert!(
            error.contains("changed while the branch was being restacked"),
            "{error}"
        );
        assert!(error.contains("is back at"), "{error}");
        assert_eq!(local_tip(&landed), landed.child_tip);
        assert!(!mid_operation(&landed.worktree));
        assert_eq!(ref_at(&landed.repo.checkout, &backup_ref(task_id)), None);
        assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
        assert_eq!(pr_create_tail(&mock.read_log()), None);
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
    }

    /// A commit made from the task's terminal while the restack runs
    /// is the user's, and a rollback never takes it off the branch.
    /// The `post-rewrite` hook holds the rebase open after it moved
    /// the branch, the test commits on the branch in the worktree as
    /// a terminal would, and the rebased branch then fails to verify.
    /// The branch is left at the user's commit, the backup keeps the
    /// old tip, and pull request creation is refused naming both,
    /// with nothing pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminal_commit_during_a_restack_is_never_rolled_back() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let hooks = landed.repo._tmp.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let entered = landed.repo._tmp.path().join("hook-entered");
        let release = landed.repo._tmp.path().join("hook-release");
        write_executable(
            &hooks.join("post-rewrite"),
            &format!(
                "#!/bin/sh\ncat >/dev/null\ntouch {entered:?}\nwhile [ ! -e {release:?} ]; do sleep 0.05; done\n"
            ),
        );
        git(
            &landed.repo.checkout,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        /// Releases the hook when dropped, so a failing assertion
        /// cannot leave it looping.
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "");
            }
        }
        let release = Release(release);
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let state = std::sync::Arc::new(state);

        let running = tokio::spawn({
            let state = state.clone();
            let task_id = task_id.to_string();
            async move { create_pr_inner(&state, &task_id).await }
        });
        for _ in 0..600 {
            if entered.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            entered.exists(),
            "the rebase never reached its post-rewrite hook"
        );
        commit_file(&landed.worktree, "u.txt", "u\n", "U");
        let user = git(&landed.worktree, &["rev-parse", "HEAD"]);
        drop(release);
        let error = running.await.unwrap().expect_err("moved meanwhile");

        assert!(error.contains("did not write the branch"), "{error}");
        assert!(error.contains(&user), "{error}");
        assert!(error.contains(&backup_ref(task_id)), "{error}");
        assert_eq!(
            local_tip(&landed),
            user,
            "the user's commit stays the branch's tip"
        );
        assert_eq!(
            ref_at(&landed.repo.checkout, &backup_ref(task_id)).as_deref(),
            Some(landed.child_tip.as_str()),
            "the backup keeps the old tip"
        );
        assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
        assert_eq!(pr_create_tail(&mock.read_log()), None);
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
    }

    /// Deleting the backup ref after the restack is recorded can fail.
    /// That does not hold up the pull request, which is pushed and
    /// opened from the restacked branch against `main`, and the task
    /// records the default base. The backup is left holding exactly
    /// the old tip, and nothing uses it again: creating the pull
    /// request again goes nowhere near restacking or recovery, and
    /// leaves the backup as it is. A `post-rewrite` hook locks the
    /// backup ref so that deleting it fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_backup_that_cannot_be_deleted_after_recording_does_not_hold_up_the_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let backup = backup_ref(task_id);
        let common = git(
            &landed.repo.checkout,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let lock = PathBuf::from(&common).join(format!("{backup}.lock"));
        let hooks = landed.repo._tmp.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        write_executable(
            &hooks.join("post-rewrite"),
            &format!("#!/bin/sh\ncat >/dev/null\ntouch {lock:?}\n"),
        );
        git(
            &landed.repo.checkout,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        assert!(lock.exists(), "the hook locked the backup ref");
        let tip = local_tip(&landed);
        assert_ne!(tip, landed.child_tip, "restacked");
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(tip.as_str())
        );
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
        );
        {
            let tasks = state.task.tasks.read().await;
            assert_eq!(
                tasks[&task_id].branch_origin,
                Some(crate::domain::BranchOrigin::DefaultBase {
                    branch: Some("main".to_string())
                })
            );
            assert_eq!(
                tasks[&task_id].base_commit.as_deref(),
                Some(remote_main(&landed).as_str())
            );
        }
        assert_eq!(
            ref_at(&landed.repo.checkout, &backup).as_deref(),
            Some(landed.child_tip.as_str()),
            "the backup holds exactly the old tip"
        );

        git(
            &landed.repo.checkout,
            &["config", "--unset", "core.hooksPath"],
        );
        std::fs::remove_file(&lock).unwrap();
        let again = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(again.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        assert_eq!(local_tip(&landed), tip, "not restacked again");
        assert_eq!(
            ref_at(&landed.repo.checkout, &backup).as_deref(),
            Some(landed.child_tip.as_str()),
            "the retry leaves the backup alone"
        );
    }

    /// A task with no recorded fork point, or one that is not a full
    /// object ID, cannot be proven to carry only the parent's landed
    /// work below its own. It gets exactly what it got before
    /// restacking existed: the pull request against where the parent
    /// landed, the branch as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_without_a_recorded_fork_point_keeps_the_earlier_behavior() {
        let _guard = PATH_LOCK.lock().await;
        for base_commit in [None, Some("abc1234")] {
            let landed = land(Spec::new(Landing::Squash));
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, base_commit).await;

            let result = create_pr_inner(&state, &task_id.to_string()).await;

            assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{base_commit:?}");
            assert_eq!(
                pr_create_tail(&mock.read_log()),
                Some(vec![
                    "--head".into(),
                    "task-branch".into(),
                    "--base".into(),
                    "main".into()
                ]),
            );
            assert_eq!(local_tip(&landed), landed.child_tip, "{base_commit:?}");
            assert!(
                !mock.read_log().contains("\npr\nview\n7\n"),
                "{base_commit:?}"
            );
            let tasks = state.task.tasks.read().await;
            assert_eq!(tasks[&task_id].base_commit.as_deref(), base_commit);
            assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
        }
    }

    /// While the parent's pull request is open the task's pull request
    /// belongs on the parent's branch, and the task's branch is left
    /// exactly as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_whose_parent_is_still_open_is_not_restacked() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &[any_pr_list_of(
                "task-parent",
                r#"[{"number":7,"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
            )],
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "task-parent".into()
            ]),
        );
        assert_eq!(local_tip(&landed), landed.child_tip);
        assert!(
            !mock.read_log().contains("\npr\nview\n7\n"),
            "{}",
            mock.read_log()
        );
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
    }

    /// Leftovers of an earlier restack that did not finish. A rebase
    /// of the task's branch still in progress in its worktree is
    /// aborted only when it is provably SlashIt's: the backup ref
    /// exists and the branch still points at it, which is what an
    /// unfinished rebase leaves, since git moves the branch only at
    /// the end, the rebase replays onto what `origin/main` holds, and
    /// every move of the worktree's `HEAD` since it started carries
    /// one restack's reflog marker. A rebase onto another commit, one
    /// without the marker, or one with a terminal commit on top is
    /// the user's, and so is a stop whose conflict was resolved or
    /// beside which another file was edited or staged, or one conflict
    /// of which was resolved and staged while another is left: undoing it would
    /// discard that work. The restack then runs again from the start. A backup
    /// that still equals the branch is reused. Anything else (a backup
    /// the branch no longer equals, with or without a rebase in
    /// progress, or a rebase SlashIt has no backup for) is refused
    /// with the backup ref or the rebase named, and nothing is
    /// aborted, deleted or pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unfinished_earlier_restack_is_recovered_only_when_provably_its_own() {
        let _guard = PATH_LOCK.lock().await;
        #[derive(Debug, Clone, Copy)]
        enum Leftover {
            OwnRebaseInProgress,
            BackupAtTip,
            RebaseWithBackupElsewhere,
            BackupElsewhere,
            RebaseWithoutBackup,
            RebaseOntoAnotherCommit,
            RebaseWithForeignMoves,
            UnmarkedRebase,
            ResolvedStop,
            EditBesidesTheStop,
            StagedBesidesTheStop,
            PartlyResolvedStop,
        }
        for leftover in [
            Leftover::OwnRebaseInProgress,
            Leftover::BackupAtTip,
            Leftover::RebaseWithBackupElsewhere,
            Leftover::BackupElsewhere,
            Leftover::RebaseWithoutBackup,
            Leftover::RebaseOntoAnotherCommit,
            Leftover::RebaseWithForeignMoves,
            Leftover::UnmarkedRebase,
            Leftover::ResolvedStop,
            Leftover::EditBesidesTheStop,
            Leftover::StagedBesidesTheStop,
            Leftover::PartlyResolvedStop,
        ] {
            let landed = land(Spec {
                parent_touches_a_second_file: matches!(leftover, Leftover::PartlyResolvedStop),
                ..Spec::new(Landing::Squash)
            });
            let mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &merged_parent_answers(&landed),
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            let backup = backup_ref(task_id);
            let wt = &landed.worktree;
            let start_rebase = || {
                git(wt, &["fetch", "-q", "origin", "main"]);
                let (ok, out) = git_status(
                    wt,
                    &[
                        "rebase",
                        "-x",
                        "false",
                        "--onto",
                        "FETCH_HEAD",
                        &landed.base_commit,
                        "task-branch",
                    ],
                );
                assert!(!ok, "the rebase must stop part way: {out}");
                assert!(mid_operation(wt));
            };
            // What SlashIt's own rebase leaves when it stops on a
            // conflict: every move of the worktree's `HEAD` marked
            // with its reflog action, onto `origin/main` as fetched
            // then. Replaying from `main`'s first commit makes A1's
            // a.txt collide with the squashed parent's. Onto any
            // other commit, `-x false` stops it after the first pick.
            let start_marked_rebase = |onto: &str| {
                git(wt, &["fetch", "-q", "origin", "main"]);
                let own_onto = onto == "refs/remotes/origin/main";
                let from = if own_onto {
                    format!("{}~2", landed.base_commit)
                } else {
                    landed.base_commit.clone()
                };
                let stop: &[&str] = if own_onto { &[] } else { &["-x", "false"] };
                let output = StdCommand::new("git")
                    .args([
                        "-c",
                        "core.logAllRefUpdates=always",
                        "-c",
                        "rerere.enabled=false",
                        "rebase",
                    ])
                    .args(stop)
                    .args(["--onto", onto, from.as_str(), "task-branch"])
                    .current_dir(wt)
                    .env(
                        "GIT_REFLOG_ACTION",
                        format!("slashit-restack/{}", Uuid::new_v4()),
                    )
                    .env("GIT_COMMITTER_NAME", "Test")
                    .env("GIT_COMMITTER_EMAIL", "test@example.com")
                    .output()
                    .expect("run git");
                assert!(!output.status.success(), "the rebase must stop part way");
                assert!(mid_operation(wt));
                if own_onto && !matches!(leftover, Leftover::PartlyResolvedStop) {
                    assert_eq!(
                        git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                        "a.txt"
                    );
                }
            };
            match leftover {
                Leftover::OwnRebaseInProgress => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                }
                Leftover::RebaseOntoAnotherCommit => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main~1");
                }
                Leftover::RebaseWithForeignMoves => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                    commit_file(wt, "u.txt", "u\n", "U");
                }
                Leftover::UnmarkedRebase => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_rebase();
                }
                Leftover::ResolvedStop => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                    std::fs::write(wt.join("a.txt"), "resolved\n").unwrap();
                    git(wt, &["add", "a.txt"]);
                }
                Leftover::EditBesidesTheStop => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                    std::fs::write(wt.join("m.txt"), "edited\n").unwrap();
                }
                Leftover::PartlyResolvedStop => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                    assert_eq!(
                        git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                        "a.txt\nc.txt"
                    );
                    std::fs::write(wt.join("a.txt"), "resolved\n").unwrap();
                    git(wt, &["add", "a.txt"]);
                    assert_eq!(
                        git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                        "c.txt"
                    );
                }
                Leftover::StagedBesidesTheStop => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                    start_marked_rebase("refs/remotes/origin/main");
                    std::fs::write(wt.join("m.txt"), "edited\n").unwrap();
                    std::fs::write(wt.join("n.txt"), "new\n").unwrap();
                    git(wt, &["add", "m.txt", "n.txt"]);
                }
                Leftover::BackupAtTip => {
                    git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                }
                Leftover::RebaseWithBackupElsewhere => {
                    git(wt, &["update-ref", &backup, &landed.base_commit, ""]);
                    start_rebase();
                }
                Leftover::BackupElsewhere => {
                    git(wt, &["update-ref", &backup, &landed.base_commit, ""]);
                }
                Leftover::RebaseWithoutBackup => start_rebase(),
            }

            let result = create_pr_inner(&state, &task_id.to_string()).await;

            match leftover {
                Leftover::OwnRebaseInProgress | Leftover::BackupAtTip => {
                    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{leftover:?}");
                    assert!(!mid_operation(wt), "{leftover:?}");
                    let co = &landed.repo.checkout;
                    git(co, &["fetch", "-q", "origin"]);
                    assert_eq!(
                        subjects(co, "origin/main..origin/task-branch"),
                        ["B1", "B2"],
                        "{leftover:?}"
                    );
                    assert_eq!(ref_at(co, &backup), None, "{leftover:?}");
                    let tasks = state.task.tasks.read().await;
                    assert_eq!(
                        tasks[&task_id].branch_origin,
                        Some(crate::domain::BranchOrigin::DefaultBase {
                            branch: Some("main".to_string())
                        })
                    );
                }
                Leftover::RebaseWithBackupElsewhere | Leftover::BackupElsewhere => {
                    let error = result.expect_err("refused");
                    assert!(error.contains(&backup), "{leftover:?}: {error}");
                    assert_eq!(
                        ref_at(&landed.repo.checkout, &backup).as_deref(),
                        Some(landed.base_commit.as_str()),
                        "{leftover:?}: the backup is kept"
                    );
                    assert_eq!(local_tip(&landed), landed.child_tip, "{leftover:?}");
                    assert_eq!(
                        mid_operation(wt),
                        matches!(leftover, Leftover::RebaseWithBackupElsewhere),
                        "{leftover:?}: a rebase that is not provably SlashIt's is not aborted"
                    );
                    assert_eq!(
                        landed.repo.remote_has_branch("task-branch"),
                        None,
                        "{leftover:?}"
                    );
                    assert_eq!(pr_create_tail(&mock.read_log()), None, "{leftover:?}");
                }
                Leftover::RebaseOntoAnotherCommit
                | Leftover::RebaseWithForeignMoves
                | Leftover::UnmarkedRebase
                | Leftover::ResolvedStop
                | Leftover::EditBesidesTheStop
                | Leftover::StagedBesidesTheStop
                | Leftover::PartlyResolvedStop => {
                    let error = result.expect_err("refused");
                    assert!(error.contains(&backup), "{leftover:?}: {error}");
                    if matches!(
                        leftover,
                        Leftover::ResolvedStop
                            | Leftover::EditBesidesTheStop
                            | Leftover::StagedBesidesTheStop
                            | Leftover::PartlyResolvedStop
                    ) {
                        assert!(
                            error.contains("changes SlashIt did not make"),
                            "{leftover:?}: {error}"
                        );
                    }
                    match leftover {
                        Leftover::PartlyResolvedStop => {
                            assert!(error.contains("a.txt staged with content"), "{error}");
                            assert_eq!(
                                std::fs::read_to_string(wt.join("a.txt")).unwrap(),
                                "resolved\n",
                                "the partial resolution is kept"
                            );
                        }
                        Leftover::ResolvedStop => assert_eq!(
                            std::fs::read_to_string(wt.join("a.txt")).unwrap(),
                            "resolved\n",
                            "the resolution is kept"
                        ),
                        Leftover::EditBesidesTheStop => assert_eq!(
                            std::fs::read_to_string(wt.join("m.txt")).unwrap(),
                            "edited\n",
                            "the edit is kept"
                        ),
                        Leftover::StagedBesidesTheStop => {
                            assert_eq!(
                                std::fs::read_to_string(wt.join("m.txt")).unwrap(),
                                "edited\n"
                            );
                            assert_eq!(std::fs::read_to_string(wt.join("n.txt")).unwrap(), "new\n");
                        }
                        _ => {}
                    }
                    assert!(
                        mid_operation(wt),
                        "{leftover:?}: a rebase that is not provably SlashIt's is not aborted"
                    );
                    assert_eq!(
                        ref_at(&landed.repo.checkout, &backup).as_deref(),
                        Some(landed.child_tip.as_str()),
                        "{leftover:?}: the backup is kept"
                    );
                    assert_eq!(local_tip(&landed), landed.child_tip, "{leftover:?}");
                    assert_eq!(
                        landed.repo.remote_has_branch("task-branch"),
                        None,
                        "{leftover:?}"
                    );
                    assert_eq!(pr_create_tail(&mock.read_log()), None, "{leftover:?}");
                }
                Leftover::RebaseWithoutBackup => {
                    let error = result.expect_err("refused");
                    assert!(error.contains("in the middle of a rebase"), "{error}");
                    assert!(
                        mid_operation(wt),
                        "a rebase SlashIt did not start is left alone"
                    );
                    assert_eq!(local_tip(&landed), landed.child_tip);
                    assert_eq!(ref_at(&landed.repo.checkout, &backup), None);
                    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
                    assert_eq!(pr_create_tail(&mock.read_log()), None);
                }
            }
        }
    }

    /// A task whose worktree is gone cannot be restacked there, and
    /// SlashIt does not create one on its own. Opening the branch as
    /// it is would list the parent's commits, so it is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_that_needs_a_restack_but_has_no_worktree_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&task_id)
            .unwrap()
            .worktree_path = None;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("refused");

        assert!(error.contains("no worktree"), "{error}");
        assert_untouched("no worktree", &state, &landed, task_id, &mock).await;
    }

    /// A restack is recorded on the task in one durable write before
    /// anything is pushed. When that write fails, the replayed branch
    /// does not stay behind a task record that still names the old
    /// fork point and parent: it is rolled back to its old tip, the
    /// backup is retired once that is verified, and pull request
    /// creation is refused with nothing pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_the_task_cannot_record_is_rolled_back() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        std::fs::create_dir_all(state.storage.paths().config_dir()).unwrap();
        block_task_persistence(&state.storage);

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err("refused");

        assert!(error.contains("could not record the restack"), "{error}");
        assert!(error.contains("is back at"), "{error}");
        assert_untouched("unrecorded restack", &state, &landed, task_id, &mock).await;
    }

    /// The `jj` on `PATH`, when there is one that runs: the version
    /// `mise.toml` pins, on CI and under `mise exec`.
    fn installed_jj() -> Option<PathBuf> {
        let runs = StdCommand::new("jj")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        runs.then(|| PathBuf::from("jj"))
    }

    /// In a jj-colocated repository the restack is still a Git ref
    /// update. The push path's `jj git export` must not undo it or
    /// leave the bookmark conflicted: jj imports the moved branch, and
    /// the restacked commits are what is pushed and what jj's
    /// bookmark names afterwards. Skipped where no `jj` is installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes() {
        let _guard = PATH_LOCK.lock().await;
        let Some(jj_bin) = installed_jj() else {
            eprintln!("skipped: no jj is installed");
            return;
        };
        let landed = land(Spec::new(Landing::Squash));
        let jj_at = |args: &[&str]| {
            let output = StdCommand::new(&jj_bin)
                .args(args)
                .current_dir(&landed.repo.checkout)
                .env("JJ_USER", "Test")
                .env("JJ_EMAIL", "test@example.com")
                .output()
                .expect("run jj");
            assert!(
                output.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        jj_at(&["git", "init", "--colocate"]);
        assert_eq!(
            jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
            landed.child_tip
        );
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
        let tip = local_tip(&landed);
        assert_ne!(tip, landed.child_tip);
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(tip.as_str())
        );
        assert_eq!(
            jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
            tip,
            "jj's bookmark follows the restacked branch"
        );
        assert_eq!(
            local_tip(&landed),
            tip,
            "a jj command afterwards leaves the branch where it is"
        );
        let bookmarks = jj_at(&["bookmark", "list", "task-branch"]);
        assert!(!bookmarks.contains("conflict"), "{bookmarks}");
    }

    /// A stacked task whose branch is published and whose pull
    /// request is open, after its parent landed. Only `gh` is faked,
    /// and statefully: the child's pull request base, state and the
    /// remote branch's tip at the moment of a retarget live in files.
    mod published {
        use super::*;
        use crate::commands::pr::republish::{self, RepublishStatus, Stage};

        const CHILD_NUMBER: u64 = 21;

        struct Pub {
            landed: Landed,
            state: crate::AppState,
            _tmp: tempfile::TempDir,
            task_id: Uuid,
            mock: MockGh,
            base_file: PathBuf,
            seen_file: PathBuf,
        }

        /// Clears the test hooks however the test ends.
        struct Hooks;
        impl Drop for Hooks {
            fn drop(&mut self) {
                *republish::CRASH_AFTER.lock().unwrap() = None;
                *republish::BEFORE_PUSH.lock().unwrap() = None;
            }
        }

        fn crash_after(stage: Stage) -> Hooks {
            *republish::CRASH_AFTER.lock().unwrap() = Some(stage);
            Hooks
        }

        /// The task's branch pushed, a pull request open for it whose
        /// base is `pr_base`, the parent's pull request merged as
        /// `spec` says.
        async fn published(spec: Spec, pr_base: &str) -> Pub {
            let landed = land(spec);
            let co = landed.repo.checkout.clone();
            git(&co, &["push", "-q", "origin", "task-branch"]);
            let dir = landed.repo._tmp.path().to_path_buf();
            let base_file = dir.join("pr-base");
            let state_file = dir.join("pr-state");
            let seen_file = dir.join("seen-at-retarget");
            std::fs::write(&base_file, pr_base).unwrap();
            std::fs::write(&state_file, "OPEN").unwrap();
            let remote = landed.repo.remote.display();
            let mut answers = merged_parent_answers(&landed);
            answers.push((
                "pr list --head task-branch --state all '*'".to_string(),
                format!(
                    r#"printf '[{{"number":{CHILD_NUMBER},"state":"%s","baseRefName":"%s","isCrossRepository":false}}]' "$(cat {state})" "$(cat {base})""#,
                    state = state_file.display(),
                    base = base_file.display()
                ),
            ));
            answers.push((
                format!("pr view {CHILD_NUMBER} --json state,baseRefName,headRefName"),
                format!(
                    r#"printf '{{"state":"%s","baseRefName":"%s","headRefName":"task-branch"}}' "$(cat {state})" "$(cat {base})""#,
                    state = state_file.display(),
                    base = base_file.display()
                ),
            ));
            answers.push((
                format!("pr edit {CHILD_NUMBER} --base main"),
                format!(
                    "printf main > {base}; git --git-dir {remote} rev-parse refs/heads/task-branch > {seen}",
                    base = base_file.display(),
                    seen = seen_file.display()
                ),
            ));
            let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
            let (state, tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            state
                .task
                .tasks
                .write()
                .await
                .get_mut(&task_id)
                .unwrap()
                .pr_url = Some(CHILD_PR_URL.to_string());
            Pub {
                landed,
                state,
                _tmp: tmp,
                task_id,
                mock,
                base_file,
                seen_file,
            }
        }

        impl Pub {
            fn republish_backup(&self) -> Option<String> {
                ref_at(
                    &self.landed.repo.checkout,
                    &crate::worktree::restack::republish_backup_ref(self.task_id),
                )
            }
            fn remote_child(&self) -> Option<String> {
                self.landed.repo.remote_has_branch("task-branch")
            }
            fn pr_base(&self) -> String {
                std::fs::read_to_string(&self.base_file).unwrap()
            }
            fn retargeted(&self) -> bool {
                self.mock.read_log().contains("\npr\nedit\n")
            }
            async fn task(&self) -> Task {
                self.state.task.tasks.read().await[&self.task_id].clone()
            }
            async fn status(&self) -> Result<Option<RepublishStatus>, String> {
                republish::status(&self.state, self.task_id).await
            }
            async fn restack(&self) -> Result<republish::RepublishOutcome, String> {
                republish::restack(&self.state, self.task_id).await
            }
        }

        /// What a finished restack must leave: the remote branch is
        /// the restacked local one, holding only the task's own
        /// commits and files; the pull request targets `main`; the
        /// task records the new base and no pending restack; and the
        /// previous tip is still recoverable.
        async fn assert_restacked(p: &Pub, name: &str) {
            let co = &p.landed.repo.checkout;
            let tip = local_tip(&p.landed);
            let onto = remote_main(&p.landed);
            assert_ne!(
                tip, p.landed.child_tip,
                "{name}: the branch must have been rewritten"
            );
            assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()), "{name}");
            git(co, &["fetch", "-q", "origin"]);
            assert_eq!(
                subjects(co, "origin/main..origin/task-branch"),
                ["B1", "B2"],
                "{name}"
            );
            assert_eq!(
                git(
                    co,
                    &["diff", "--name-only", "origin/main...origin/task-branch"]
                ),
                "b.txt",
                "{name}"
            );
            assert_eq!(git(co, &["rev-parse", "task-branch^^"]), onto, "{name}");
            assert_eq!(p.pr_base(), "main", "{name}");
            assert_eq!(
                p.republish_backup(),
                None,
                "{name}: dropped only after everything is recorded"
            );
            assert_eq!(
                git(&p.landed.worktree, &["status", "--porcelain"]),
                "",
                "{name}"
            );
            assert_eq!(
                git(&p.landed.worktree, &["symbolic-ref", "HEAD"]),
                "refs/heads/task-branch",
                "{name}"
            );
            assert!(!mid_operation(&p.landed.worktree), "{name}");
            let task = p.task().await;
            assert_eq!(task.pending_republish, None, "{name}");
            assert_eq!(task.base_commit.as_deref(), Some(onto.as_str()), "{name}");
            assert_eq!(
                task.branch_origin,
                Some(crate::domain::BranchOrigin::DefaultBase {
                    branch: Some("main".to_string())
                }),
                "{name}"
            );
        }

        /// Everything a refusal before any rewrite must leave alone.
        async fn assert_unchanged(p: &Pub, name: &str) {
            assert_eq!(
                local_tip(&p.landed),
                p.landed.child_tip,
                "{name}: local branch"
            );
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str()),
                "{name}: remote branch"
            );
            assert_eq!(p.republish_backup(), None, "{name}: no backup");
            assert!(!p.retargeted(), "{name}: {}", p.mock.read_log());
            assert!(!mid_operation(&p.landed.worktree), "{name}");
            let task = p.task().await;
            assert_eq!(task.pending_republish, None, "{name}");
            assert_eq!(
                task.base_commit.as_deref(),
                Some(p.landed.base_commit.as_str()),
                "{name}"
            );
            assert_eq!(task.branch_origin, stacked_on_parent(), "{name}");
        }

        /// 1 and 3: a squash or a rebase landing leaves the parent's
        /// commits on the published child; restacking replaces the
        /// remote branch with the child's own commits, then
        /// retargets, whether the pull request still targets the
        /// parent or GitHub already moved it when the parent's branch
        /// was deleted. 4: the previous tip is kept. 10: a pull
        /// request already on `main` is not edited again.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_published_child_is_restacked_after_a_squash_or_rebase_merge() {
            let _guard = PATH_LOCK.lock().await;
            let cases = [
                (
                    "squash, parent kept",
                    Spec::new(Landing::Squash),
                    "task-parent",
                ),
                (
                    "squash, parent deleted, retargeted by GitHub",
                    Spec {
                        delete_parent: true,
                        ..Spec::new(Landing::Squash)
                    },
                    "main",
                ),
                (
                    "rebase, parent kept",
                    Spec::new(Landing::Rebase),
                    "task-parent",
                ),
                (
                    "rebase, parent deleted, retargeted by GitHub",
                    Spec {
                        delete_parent: true,
                        ..Spec::new(Landing::Rebase)
                    },
                    "main",
                ),
            ];
            for (name, spec, pr_base) in cases {
                let p = published(spec, pr_base).await;
                let before = p.status().await.unwrap();
                assert!(
                    matches!(
                        before,
                        Some(RepublishStatus::NeedsRestack { rewrites: true, .. })
                    ),
                    "{name}: {before:?}"
                );

                let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

                assert!(outcome.rewritten, "{name}");
                assert_eq!(outcome.previous_tip, p.landed.child_tip, "{name}");
                assert_eq!(outcome.new_tip, local_tip(&p.landed), "{name}");
                assert_restacked(&p, name).await;
                assert_eq!(
                    p.retargeted(),
                    pr_base != "main",
                    "{name}: edit only when not already on main: {}",
                    p.mock.read_log()
                );
                assert_eq!(
                    p.status().await.unwrap(),
                    None,
                    "{name}: nothing left to do"
                );
                // And the whole sequence is not repeated.
                let again = p.restack().await;
                assert!(again.is_err(), "{name}: nothing to restack twice");
                assert_eq!(p.remote_child(), Some(local_tip(&p.landed)), "{name}");
            }
        }

        /// A published child whose AI review fix is still unresolved
        /// keeps its unsettled commits off the pull request: the
        /// restack that would replay and push them is refused.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_published_child_with_an_unresolved_review_fix_is_not_restacked() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            {
                let mut tasks = p.state.task.tasks.write().await;
                let task = tasks.get_mut(&p.task_id).unwrap();
                task.review_fix_residue = Some(crate::domain::task::ReviewFixResidue {
                    attempt_id: Uuid::new_v4(),
                    branch: task.branch_name.clone().unwrap(),
                    checkout_path: task.worktree_path.clone().unwrap_or_default(),
                    base_head: p.landed.child_tip.clone(),
                    reason: "the fix committed and its record did not settle".to_string(),
                    commit_authorized: false,
                    apply_scope: false,
                    awaiting_commit: true,
                });
            }
            let before = p.remote_child();
            let Err(refusal) = p.restack().await else {
                panic!("an unresolved review fix must refuse the restack");
            };
            assert!(
                refusal.contains("unresolved"),
                "the refusal must say why: {refusal}"
            );
            assert_eq!(p.remote_child(), before, "nothing was pushed");
        }

        /// 2: with a merge commit the parent's commits are on `main`
        /// as they are, so nothing is rewritten and nothing is
        /// pushed; only the pull request is retargeted.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_published_child_after_a_merge_commit_is_only_retargeted() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Merge), "task-parent").await;
            let before = p.status().await.unwrap();
            assert!(
                matches!(
                    before,
                    Some(RepublishStatus::NeedsRestack {
                        rewrites: false,
                        ..
                    })
                ),
                "{before:?}"
            );

            let outcome = p.restack().await.unwrap();

            assert!(!outcome.rewritten);
            assert_eq!(local_tip(&p.landed), p.landed.child_tip);
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert_eq!(p.republish_backup(), None);
            assert_eq!(p.pr_base(), "main");
            let co = &p.landed.repo.checkout;
            git(co, &["fetch", "-q", "origin"]);
            assert_eq!(
                subjects(co, "origin/main..origin/task-branch"),
                ["B1", "B2"]
            );
            assert_eq!(p.task().await.pending_republish, None);
            assert_eq!(p.status().await.unwrap(), None);
        }

        /// 9: the pull request is retargeted only after the rewritten
        /// branch is on the remote.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_pull_request_is_retargeted_after_the_remote_has_the_new_tip() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            p.restack().await.unwrap();
            let seen = std::fs::read_to_string(&p.seen_file).unwrap();
            assert_eq!(
                seen.trim(),
                local_tip(&p.landed),
                "the remote already had the new tip at the retarget"
            );
            assert_ne!(seen.trim(), p.landed.child_tip);
        }

        /// The task's branch pushed, with no pull request anywhere: what
        /// an earlier push that was never followed by `gh pr create`
        /// leaves. `pr list` answers from a file, so a test can open one.
        async fn pushed_without_pr(spec: Spec) -> Pub {
            let landed = land(spec);
            let co = landed.repo.checkout.clone();
            git(&co, &["push", "-q", "origin", "task-branch"]);
            let dir = landed.repo._tmp.path().to_path_buf();
            let base_file = dir.join("pr-base");
            let seen_file = dir.join("seen-at-retarget");
            let listed = dir.join("pr-listed");
            std::fs::write(&base_file, "main").unwrap();
            std::fs::write(&listed, "[]").unwrap();
            let mut answers = merged_parent_answers(&landed);
            answers.push((
                "pr list --head task-branch --state all '*'".to_string(),
                format!("cat {}", listed.display()),
            ));
            answers.push((
                format!("pr view {CHILD_NUMBER} --json state,baseRefName,headRefName"),
                format!(
                    r#"printf '{{"state":"OPEN","baseRefName":"%s","headRefName":"task-branch"}}' "$(cat {})""#,
                    base_file.display()
                ),
            ));
            answers.push((
                format!("pr edit {CHILD_NUMBER} --base main"),
                format!("printf main > {}", base_file.display()),
            ));
            let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
            let (state, tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            Pub {
                landed,
                state,
                _tmp: tmp,
                task_id,
                mock,
                base_file,
                seen_file,
            }
        }

        impl Pub {
            fn open_a_pull_request(&self) {
                let dir = self.landed.repo._tmp.path();
                std::fs::write(
                    dir.join("pr-listed"),
                    format!(
                        r#"[{{"number":{CHILD_NUMBER},"state":"OPEN","baseRefName":"task-parent","isCrossRepository":false}}]"#
                    ),
                )
                .unwrap();
            }
            fn created_a_pull_request(&self) -> bool {
                self.mock.read_log().contains("\npr\ncreate\n")
            }
        }

        /// The residual gap: pushed to origin, no pull request, parent
        /// squash- or rebase-merged. Creating the pull request refuses
        /// (it never rewrites a pushed branch); the explicit restack
        /// is what moves it, with no retarget because there is no pull
        /// request, and creation then targets the default branch and
        /// lists only the task's own commits.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pushed_child_without_a_pull_request_is_restacked_then_its_pull_request_is_created(
        ) {
            let _guard = PATH_LOCK.lock().await;
            for (name, spec) in [
                ("squash", Spec::new(Landing::Squash)),
                ("rebase", Spec::new(Landing::Rebase)),
                (
                    "squash, parent deleted",
                    Spec {
                        delete_parent: true,
                        ..Spec::new(Landing::Squash)
                    },
                ),
            ] {
                let p = pushed_without_pr(spec).await;
                let refused = create_pr_inner(&p.state, &p.task_id.to_string())
                    .await
                    .expect_err(name);
                assert!(
                    refused.contains("Restack onto merged parent"),
                    "{name}: {refused}"
                );
                assert!(!p.created_a_pull_request(), "{name}");
                assert_unchanged(&p, name).await;

                let before = p.status().await.unwrap();
                assert!(
                    matches!(
                        before,
                        Some(RepublishStatus::NeedsRestack {
                            pr_number: None,
                            rewrites: true,
                            ..
                        })
                    ),
                    "{name}: {before:?}"
                );
                let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

                assert!(outcome.rewritten, "{name}");
                assert_eq!(outcome.previous_tip, p.landed.child_tip, "{name}");
                let co = &p.landed.repo.checkout;
                let tip = local_tip(&p.landed);
                assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()), "{name}");
                git(co, &["fetch", "-q", "origin"]);
                assert_eq!(
                    subjects(co, "origin/main..origin/task-branch"),
                    ["B1", "B2"],
                    "{name}"
                );
                assert_eq!(p.republish_backup(), None, "{name}");
                assert!(
                    !p.retargeted(),
                    "{name}: nothing to retarget: {}",
                    p.mock.read_log()
                );
                let task = p.task().await;
                assert_eq!(task.pending_republish, None, "{name}");
                assert_eq!(
                    task.base_commit.as_deref(),
                    Some(remote_main(&p.landed).as_str()),
                    "{name}"
                );
                assert_eq!(p.status().await.unwrap(), None, "{name}");

                let url = create_pr_inner(&p.state, &p.task_id.to_string())
                    .await
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(url, CHILD_PR_URL, "{name}");
                assert_eq!(
                    pr_create_tail(&p.mock.read_log()),
                    Some(vec![
                        "--head".into(),
                        "task-branch".into(),
                        "--base".into(),
                        "main".into()
                    ]),
                    "{name}"
                );
                assert_eq!(
                    local_tip(&p.landed),
                    tip,
                    "{name}: creation does not rewrite again"
                );
            }
        }

        /// A merge-commit landing needs neither a rewrite nor a
        /// retarget for a branch with no pull request.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pushed_child_without_a_pull_request_after_a_merge_commit_needs_nothing() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Merge)).await;
            assert_eq!(p.status().await.unwrap(), None);
            assert!(p.restack().await.is_err());
            assert_unchanged(&p, "merge landing").await;
        }

        /// A branch not on origin is the unpublished restack's, at
        /// pull request creation: no published restack is offered.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_unpushed_child_is_not_offered_a_published_restack() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            git(
                &p.landed.repo.checkout,
                &["push", "-q", "origin", ":refs/heads/task-branch"],
            );
            assert_eq!(p.status().await.unwrap(), None);
            assert!(p.restack().await.is_err());
        }

        /// The rewrite is refused for a dirty checkout and for a remote
        /// that differs from the local tip, as with a pull request.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pushed_child_without_a_pull_request_keeps_the_published_refusals() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            std::fs::write(p.landed.worktree.join("scratch.txt"), "wip\n").unwrap();
            let err = p.restack().await.expect_err("dirty");
            assert!(err.contains("uncommitted"), "{err}");
            assert_unchanged(&p, "dirty").await;
            drop(p);

            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            commit_file(&p.landed.worktree, "later.txt", "l\n", "local only");
            let remote = p.remote_child();
            let err = p.restack().await.expect_err("remote differs");
            assert!(err.contains("Push or fetch"), "{err}");
            assert_eq!(p.remote_child(), remote);
            assert_eq!(p.republish_backup(), None);
            assert_eq!(p.task().await.pending_republish, None);
        }

        /// A crash at any boundary is finished by a retry that replays
        /// once and ends as an uninterrupted run does.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pushed_child_without_a_pull_request_survives_a_crash_at_any_boundary() {
            let _guard = PATH_LOCK.lock().await;
            for stage in [
                Stage::Planned,
                Stage::BackedUp,
                Stage::Replayed,
                Stage::Recorded,
                Stage::Pushed,
            ] {
                let name = format!("{stage:?}");
                let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
                {
                    let _hooks = crash_after(stage);
                    let err = p.restack().await.expect_err("crash");
                    assert!(err.contains("injected"), "{name}: {err}");
                }
                let before = local_tip(&p.landed);
                p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));
                if matches!(stage, Stage::Replayed | Stage::Recorded | Stage::Pushed) {
                    assert_eq!(local_tip(&p.landed), before, "{name}: not replayed twice");
                }
                assert_eq!(p.remote_child(), Some(local_tip(&p.landed)), "{name}");
                assert_eq!(p.republish_backup(), None, "{name}");
                assert_eq!(p.task().await.pending_republish, None, "{name}");
                assert!(!p.retargeted(), "{name}");
            }
        }

        /// The remote moved after approval: the exact lease refuses and
        /// the other actor's work is intact; the backup keeps the tip.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_remote_that_moved_after_approval_is_not_overwritten_without_a_pull_request() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            let hub = p.landed.repo._tmp.path().join("hub");
            let moved = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            {
                let moved = moved.clone();
                *republish::BEFORE_PUSH.lock().unwrap() = Some(Box::new(move || {
                    git(&hub, &["checkout", "-q", "-b", "other", "origin/main"]);
                    commit_file(&hub, "other.txt", "x\n", "someone else");
                    git(
                        &hub,
                        &["push", "-q", "-f", "origin", "other:refs/heads/task-branch"],
                    );
                    *moved.lock().unwrap() = git(&hub, &["rev-parse", "HEAD"]);
                }));
            }
            let _hooks = Hooks;

            let err = p.restack().await.expect_err("lease");
            let other = moved.lock().unwrap().clone();
            assert!(err.contains("did not overwrite origin"), "{err}");
            assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert!(p.task().await.pending_republish.is_some());
        }

        /// A pull request that appears after the push, before a retry
        /// finishes, is retargeted rather than left on the old parent.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_opened_after_the_push_is_retargeted_on_retry() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            {
                let _hooks = crash_after(Stage::Pushed);
                p.restack().await.expect_err("crash");
            }
            p.open_a_pull_request();
            std::fs::write(&p.base_file, "task-parent").unwrap();
            p.restack().await.expect("finishes");
            assert!(p.retargeted(), "{}", p.mock.read_log());
            assert_eq!(p.task().await.pending_republish, None);
        }

        /// A pull request opened after the approval was never part of
        /// it: nothing is pushed under it.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_opened_after_approval_stops_the_push() {
            let _guard = PATH_LOCK.lock().await;
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            {
                let _hooks = crash_after(Stage::Recorded);
                p.restack().await.expect_err("crash");
            }
            p.open_a_pull_request();

            let err = p.restack().await.expect_err("a pull request appeared");
            assert!(err.contains("opened for it since"), "{err}");
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert!(p.task().await.pending_republish.is_some());
        }

        /// 5: a dirty checkout is refused before anything changes.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_dirty_checkout_is_refused_before_anything_changes() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            std::fs::write(p.landed.worktree.join("scratch.txt"), "wip\n").unwrap();

            let err = p.restack().await.expect_err("dirty checkout");
            assert!(err.contains("uncommitted"), "{err}");
            assert_unchanged(&p, "dirty").await;
            assert!(p.landed.worktree.join("scratch.txt").exists());
            let status = p.status().await.unwrap();
            assert!(
                matches!(status, Some(RepublishStatus::Blocked { .. })),
                "{status:?}"
            );
        }

        /// 6: another task stacked on this branch would be stranded.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_child_with_a_dependent_task_is_refused() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            let project_id = p.task().await.project_id;
            let mut grandchild =
                create_test_task_full("grandchild work", project_id, TaskStatus::InProgress, 1);
            grandchild.branch_name = Some("task-grandchild".to_string());
            grandchild.branch_origin = Some(crate::domain::BranchOrigin::Stacked {
                parent_branch: "task-branch".to_string(),
            });
            p.state
                .task
                .tasks
                .write()
                .await
                .insert(grandchild.id, grandchild);

            let err = p.restack().await.expect_err("dependent");
            assert!(
                err.contains("task-grandchild") && err.contains("strand"),
                "{err}"
            );
            assert_unchanged(&p, "dependent").await;
        }

        /// 7: a merge commit of the child's own would be flattened.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_child_with_its_own_merge_commit_is_refused() {
            let _guard = PATH_LOCK.lock().await;
            let mut p = published(Spec::new(Landing::Squash), "task-parent").await;
            let wt = p.landed.worktree.clone();
            git(
                &wt,
                &["checkout", "-q", "-b", "side", &p.landed.base_commit],
            );
            commit_file(&wt, "side.txt", "s\n", "S1");
            git(&wt, &["checkout", "-q", "task-branch"]);
            git(&wt, &["merge", "-q", "--no-ff", "side", "-m", "merge side"]);
            git(&wt, &["push", "-q", "origin", "task-branch"]);
            p.landed.child_tip = local_tip(&p.landed);

            let err = p.restack().await.expect_err("merge commit");
            assert!(err.contains("merge commit"), "{err}");
            assert_unchanged(&p, "own merge commit").await;
        }

        /// The local and remote tips must be the same, so the update
        /// never publishes commits nobody pushed.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_child_whose_remote_differs_from_its_local_tip_is_refused() {
            let _guard = PATH_LOCK.lock().await;
            let mut p = published(Spec::new(Landing::Squash), "task-parent").await;
            commit_file(&p.landed.worktree, "later.txt", "l\n", "local only");
            let remote = p.remote_child();
            p.landed.child_tip = local_tip(&p.landed);

            let err = p.restack().await.expect_err("unpushed commit");
            assert!(err.contains("Push or fetch"), "{err}");
            assert_eq!(p.remote_child(), remote);
            assert_eq!(local_tip(&p.landed), p.landed.child_tip);
            assert_eq!(p.republish_backup(), None);
            assert_eq!(p.task().await.pending_republish, None);
        }

        /// A local branch that contains the child's tip would be
        /// stranded too.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_child_another_local_branch_builds_on_is_refused() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            git(
                &p.landed.repo.checkout,
                &["branch", "experiment", "task-branch"],
            );

            let err = p.restack().await.expect_err("built on");
            assert!(
                err.contains("experiment") && err.contains("strand"),
                "{err}"
            );
            assert_unchanged(&p, "built on").await;
        }

        /// 11: a replay that conflicts is rolled back before anything
        /// reaches the remote.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_conflicting_replay_leaves_the_remote_and_the_branch_alone() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(
                Spec {
                    main_edits_child_file: true,
                    ..Spec::new(Landing::Squash)
                },
                "task-parent",
            )
            .await;

            let err = p.restack().await.expect_err("conflict");
            assert!(err.contains("failed") || err.contains("conflict"), "{err}");
            assert_unchanged(&p, "conflict").await;
        }

        /// 11: a process that dies after the local rewrite, before
        /// the push, leaves the remote exactly as it was.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_crash_before_the_push_leaves_the_remote_unchanged() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            let _hooks = crash_after(Stage::Recorded);

            let err = p.restack().await.expect_err("crash");
            assert!(err.contains("injected"), "{err}");

            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert!(!p.retargeted());
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            let task = p.task().await;
            let pending = task
                .pending_republish
                .expect("a pending restack is recorded");
            assert_eq!(pending.previous_tip, p.landed.child_tip);
            assert_eq!(
                pending.rewritten_tip.as_deref(),
                Some(local_tip(&p.landed).as_str())
            );
            let status = p.status().await.unwrap();
            assert!(
                matches!(
                    status,
                    Some(RepublishStatus::Interrupted {
                        rewritten: true,
                        ..
                    })
                ),
                "{status:?}"
            );
        }

        /// 12: a crash at any boundary is finished by a retry that
        /// replays the child's commits once, never forces over
        /// anything, and ends in the same state as an uninterrupted
        /// run.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_retry_after_a_crash_at_any_boundary_finishes_without_replaying_twice() {
            let _guard = PATH_LOCK.lock().await;
            for stage in [
                Stage::Planned,
                Stage::BackedUp,
                Stage::Replayed,
                Stage::Recorded,
                Stage::Pushed,
            ] {
                let name = format!("{stage:?}");
                let p = published(Spec::new(Landing::Squash), "task-parent").await;
                {
                    let _hooks = crash_after(stage);
                    let err = p.restack().await.expect_err("crash");
                    assert!(err.contains("injected"), "{name}: {err}");
                }
                let rewritten_before = local_tip(&p.landed);

                let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

                assert!(outcome.rewritten, "{name}");
                if matches!(stage, Stage::Replayed | Stage::Recorded | Stage::Pushed) {
                    assert_eq!(
                        local_tip(&p.landed),
                        rewritten_before,
                        "{name}: the branch is not replayed a second time"
                    );
                }
                assert_restacked(&p, &name).await;
            }
        }

        /// 8: another actor updated the remote branch after the
        /// restack was approved: the guarded push fails, nothing is
        /// overwritten, a retry does not observe the new tip and
        /// force it, and the user can discard the local rewrite.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_remote_that_moved_after_approval_is_never_overwritten() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            let hub = p.landed.repo._tmp.path().join("hub");
            let moved = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            {
                let moved = moved.clone();
                let hub = hub.clone();
                *republish::BEFORE_PUSH.lock().unwrap() = Some(Box::new(move || {
                    git(&hub, &["checkout", "-q", "-b", "other", "origin/main"]);
                    commit_file(&hub, "other.txt", "x\n", "someone else");
                    git(
                        &hub,
                        &["push", "-q", "-f", "origin", "other:refs/heads/task-branch"],
                    );
                    *moved.lock().unwrap() = git(&hub, &["rev-parse", "HEAD"]);
                }));
            }
            let _hooks = Hooks;

            let err = p.restack().await.expect_err("lease");
            let other = moved.lock().unwrap().clone();
            assert!(!other.is_empty(), "the hook ran");
            assert!(err.contains("did not overwrite origin"), "{err}");
            assert_eq!(
                p.remote_child().as_deref(),
                Some(other.as_str()),
                "the other actor's work is intact"
            );
            assert!(!p.retargeted());
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            let pending = p.task().await.pending_republish.expect("still pending");
            assert!(pending.rewritten_tip.is_some());

            // A retry does not look at the remote again and force it.
            let again = p.restack().await.expect_err("still refused");
            assert!(again.contains("origin"), "{again}");
            assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
            assert!(!p.retargeted());

            // Back to the previous tip, recorded as it was.
            republish::discard(&p.state, p.task_id).await.unwrap();
            assert_eq!(local_tip(&p.landed), p.landed.child_tip);
            assert_eq!(git(&p.landed.worktree, &["status", "--porcelain"]), "");
            assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
            assert_eq!(p.republish_backup(), None);
            let task = p.task().await;
            assert_eq!(task.pending_republish, None);
            assert_eq!(
                task.base_commit.as_deref(),
                Some(p.landed.base_commit.as_str())
            );
            assert_eq!(task.branch_origin, stacked_on_parent());
        }

        /// Once origin has the restacked branch, discarding would leave
        /// the local branch behind it, so it is refused and nothing moves.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_restack_origin_already_has_cannot_be_discarded() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            {
                let _hooks = crash_after(Stage::Pushed);
                p.restack().await.expect_err("crash after the push");
            }
            let tip = local_tip(&p.landed);

            let err = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("already published");
            assert!(err.contains("Origin already has"), "{err}");
            assert_eq!(local_tip(&p.landed), tip);
            assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
            assert!(p.task().await.pending_republish.is_some());
            // Finishing it instead works.
            p.restack().await.unwrap();
            assert_restacked(&p, "finished after discard was refused").await;
        }

        /// A restack at `stage`, crashed, so that the task is left with a
        /// pending record and whatever that boundary leaves behind.
        async fn crashed_at(spec: Spec, stage: Stage) -> Pub {
            let p = published(spec, "task-parent").await;
            let _hooks = crash_after(stage);
            p.restack().await.expect_err("crash");
            p
        }

        /// What a refusal of Resume and Discard must leave untouched.
        async fn assert_recovery_intact(p: &Pub, tip: &str, name: &str) {
            assert_eq!(
                local_tip(&p.landed),
                tip,
                "{name}: the branch is where it was"
            );
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str()),
                "{name}: origin"
            );
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str()),
                "{name}: backup"
            );
            assert!(
                p.task().await.pending_republish.is_some(),
                "{name}: the record"
            );
            assert!(!p.retargeted(), "{name}");
        }

        /// 6, 7, 8: a commit made outside SlashIt on top of the rewritten
        /// tip is never adopted, published or discarded: Resume and
        /// Discard both refuse, the commit, the backup and the record
        /// stay, and a manual way back is named.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_commit_on_top_of_the_rewritten_tip_blocks_resume_and_discard() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
            let drifted = local_tip(&p.landed);

            let resume = p.restack().await.expect_err("drift");
            assert!(
                resume.contains("will not adopt")
                    && resume.contains("refs/slashit/republish-backup/"),
                "{resume}"
            );
            assert_recovery_intact(&p, &drifted, "resume").await;

            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("drift");
            assert!(
                discard.contains("will not move")
                    && discard.contains("refs/slashit/republish-backup/"),
                "{discard}"
            );
            assert_recovery_intact(&p, &drifted, "discard").await;
            assert!(subjects(
                &p.landed.repo.checkout,
                &format!("{}~1..{drifted}", drifted)
            )
            .contains(&"outside commit".to_string()));
            let task = p.task().await;
            assert!(task.pending_republish.unwrap().rewritten_tip.is_some());
        }

        /// 9: a branch found after a crash between the replay and its
        /// record is adopted only if it is the replay: a commit on top, or
        /// a different change under the same count, is refused for both
        /// Resume and Discard, with everything kept.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_branch_that_is_not_the_replay_is_not_adopted() {
            let _guard = PATH_LOCK.lock().await;
            for case in ["commit on top", "amended change"] {
                let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
                let wt = &p.landed.worktree;
                if case == "commit on top" {
                    commit_file(wt, "drift.txt", "d\n", "outside commit");
                } else {
                    std::fs::write(wt.join("b.txt"), "something else\n").unwrap();
                    git(wt, &["commit", "-q", "-a", "--amend", "-m", "B2"]);
                }
                let drifted = local_tip(&p.landed);

                let resume = p.restack().await.expect_err(case);
                assert!(
                    resume.contains("not the approved branch"),
                    "{case}: {resume}"
                );
                assert_recovery_intact(&p, &drifted, case).await;
                let discard = republish::discard(&p.state, p.task_id)
                    .await
                    .expect_err(case);
                assert!(
                    discard.contains("not the restack's result"),
                    "{case}: {discard}"
                );
                assert_recovery_intact(&p, &drifted, case).await;
                let task = p.task().await;
                assert_eq!(
                    task.pending_republish.unwrap().rewritten_tip,
                    None,
                    "{case}: still unrecorded"
                );
                assert_eq!(
                    task.base_commit.as_deref(),
                    Some(p.landed.base_commit.as_str()),
                    "{case}"
                );
            }
        }

        /// A restack that crashed before its backup existed, then found
        /// the branch moved from outside, must not send the user to a
        /// backup ref that was never created: Resume and Discard name the
        /// approved commit itself, and change nothing.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_refusal_before_any_backup_does_not_name_a_backup() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Planned).await;
            assert_eq!(
                p.republish_backup(),
                None,
                "the crash came before the backup"
            );
            commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
            let drifted = local_tip(&p.landed);
            let record = p.task().await.pending_republish;

            let resume = p.restack().await.expect_err("drift");
            assert!(resume.contains("not the approved branch"), "{resume}");
            assert!(!resume.contains("republish-backup"), "{resume}");
            assert!(resume.contains(&p.landed.child_tip), "{resume}");
            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("drift");
            assert!(discard.contains("not the restack's result"), "{discard}");
            assert!(!discard.contains("republish-backup"), "{discard}");
            assert!(discard.contains(&p.landed.child_tip), "{discard}");

            assert_eq!(local_tip(&p.landed), drifted);
            assert_eq!(
                p.republish_backup(),
                None,
                "no backup was created by a refusal"
            );
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert_eq!(p.task().await.pending_republish, record);
            assert!(!p.retargeted());
        }

        /// When the backup does exist at the approved tip, the refusal may
        /// say so.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_refusal_with_a_backup_at_the_approved_tip_names_it() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
            commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
            let drifted = local_tip(&p.landed);

            let resume = p.restack().await.expect_err("drift");
            assert!(
                resume.contains("kept in refs/slashit/republish-backup/"),
                "{resume}"
            );
            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("drift");
            assert!(
                discard.contains("kept in refs/slashit/republish-backup/"),
                "{discard}"
            );
            assert_recovery_intact(&p, &drifted, "backup present").await;
        }

        /// The replay SlashIt made, found after a crash between the replay
        /// and its record, is adopted: a rebase changes the commit IDs and
        /// the committer and nothing else, which is what is not compared.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_exact_replay_found_after_a_crash_is_adopted() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
            assert!(p
                .task()
                .await
                .pending_republish
                .unwrap()
                .rewritten_tip
                .is_none());
            let replayed = local_tip(&p.landed);
            assert_ne!(replayed, p.landed.child_tip);

            p.restack()
                .await
                .expect("the exact replay is adopted and published");
            assert_restacked(&p, "adopted").await;
            assert_eq!(
                local_tip(&p.landed),
                replayed,
                "adopted, not replayed again"
            );
        }

        /// The same patches are not enough: a commit someone reworded or
        /// re-attributed after the replay is not the replay SlashIt was
        /// authorized to make. Resume and Discard both refuse, and the
        /// record, the backup, the branch and origin stay as they were.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_replay_with_changed_metadata_is_not_adopted() {
            let _guard = PATH_LOCK.lock().await;
            for case in ["reworded", "re-attributed"] {
                let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
                let wt = &p.landed.worktree;
                let before_patch = git(wt, &["show", "--format=", "HEAD"]);
                if case == "reworded" {
                    git(
                        wt,
                        &["commit", "-q", "--amend", "-m", "a different message"],
                    );
                } else {
                    git(
                        wt,
                        &[
                            "commit",
                            "-q",
                            "--amend",
                            "--no-edit",
                            "--author",
                            "Someone Else <else@example.com>",
                        ],
                    );
                }
                assert_eq!(
                    git(wt, &["show", "--format=", "HEAD"]),
                    before_patch,
                    "{case}: same patch"
                );
                let drifted = local_tip(&p.landed);

                let resume = p.restack().await.expect_err(case);
                assert!(
                    resume.contains("not the approved branch")
                        && resume.contains("message or author"),
                    "{case}: {resume}"
                );
                assert_recovery_intact(&p, &drifted, case).await;
                let discard = republish::discard(&p.state, p.task_id)
                    .await
                    .expect_err(case);
                assert!(
                    discard.contains("not the restack's result"),
                    "{case}: {discard}"
                );
                assert_recovery_intact(&p, &drifted, case).await;
                assert_eq!(
                    p.task().await.pending_republish.unwrap().rewritten_tip,
                    None,
                    "{case}"
                );
            }
        }

        /// A pull request that merged while the restack is unfinished
        /// cannot be turned into a cleanup of the checkout, however the
        /// terminalization is reached: the record, the backup, the branch
        /// and the checkout all survive.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_merged_pull_request_does_not_clean_up_an_unfinished_restack() {
            let _guard = PATH_LOCK.lock().await;
            for stage in [Stage::BackedUp, Stage::Recorded, Stage::Pushed] {
                let p = crashed_at(Spec::new(Landing::Squash), stage).await;
                // A published branch with an open pull request is PrCreated. The
                // fixture's seeded status is not Human Review, so this sets the
                // state the assertions below are about.
                p.state
                    .task
                    .tasks
                    .write()
                    .await
                    .get_mut(&p.task_id)
                    .expect("the fixture task exists")
                    .status = TaskStatus::PrCreated;
                let tip = local_tip(&p.landed);
                for origin in [
                    crate::lifecycle::Origin::Automatic,
                    crate::lifecycle::Origin::User,
                ] {
                    let refusal = crate::lifecycle::terminalize(
                        crate::commands::task::terminalize_ctx(&p.state),
                        p.task_id,
                        origin,
                        crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done),
                    )
                    .await
                    .expect_err("the restack owns the checkout");
                    assert!(matches!(
                        refusal,
                        crate::lifecycle::TerminalizeRefusal::RepublishPending
                    ));
                }
                assert!(p.landed.worktree.exists(), "{stage:?}: the checkout");
                assert_eq!(local_tip(&p.landed), tip, "{stage:?}: the branch");
                assert_eq!(
                    p.republish_backup().as_deref(),
                    Some(p.landed.child_tip.as_str()),
                    "{stage:?}: backup"
                );
                let task = p.task().await;
                assert!(task.pending_republish.is_some(), "{stage:?}: the record");
                assert_ne!(task.status, TaskStatus::Done);
            }
        }

        /// 10: without the task's worktree, Resume still finishes a
        /// recorded restack (it only needs the repository), refuses one
        /// that was not rewritten yet, and Discard works only where the
        /// branch needs no moving back.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_task_without_a_worktree_recovers_only_where_nothing_has_to_be_checked_out() {
            let _guard = PATH_LOCK.lock().await;
            // Recorded: Resume finishes it.
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            p.state
                .task
                .tasks
                .write()
                .await
                .get_mut(&p.task_id)
                .unwrap()
                .worktree_path = None;
            p.restack()
                .await
                .expect("a recorded restack needs no worktree to finish");
            assert_eq!(p.remote_child(), Some(local_tip(&p.landed)));
            assert_eq!(p.pr_base(), "main");

            // Recorded, before the push: Discard needs a worktree to move the branch back.
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            p.state
                .task
                .tasks
                .write()
                .await
                .get_mut(&p.task_id)
                .unwrap()
                .worktree_path = None;
            let tip = local_tip(&p.landed);
            let err = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("no worktree");
            assert!(err.contains("no worktree"), "{err}");
            assert_recovery_intact(&p, &tip, "discard without a worktree").await;

            // Backed up, not rewritten: Resume cannot replay, Discard needs no checkout.
            let p = crashed_at(Spec::new(Landing::Squash), Stage::BackedUp).await;
            p.state
                .task
                .tasks
                .write()
                .await
                .get_mut(&p.task_id)
                .unwrap()
                .worktree_path = None;
            let err = p.restack().await.expect_err("no worktree");
            assert!(err.contains("no worktree"), "{err}");
            assert_recovery_intact(&p, &p.landed.child_tip, "resume without a worktree").await;
            republish::discard(&p.state, p.task_id).await.unwrap();
            assert_unchanged(&p, "discarded without a worktree").await;
        }

        /// 1-3: while a restack is pending, the pull request flows that
        /// could advance the branch are refused by the backend, and a task
        /// without one is not touched. Resume and Discard still run.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_pull_request_flows_are_refused_while_a_restack_is_pending() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            let id = p.task_id.to_string();
            let tip = local_tip(&p.landed);

            let create = create_pr_inner(&p.state, &id).await.expect_err("create");
            assert!(create.contains("unfinished"), "{create}");
            let helper =
                begin_pr_helper(&p.state, p.task_id, crate::queue::PrHelperPurpose::Editing)
                    .await
                    .err()
                    .expect("helper");
            assert!(helper.contains("unfinished"), "{helper}");
            let reserve = reserve_task_for_pr_side_effect(&p.state, p.task_id)
                .await
                .err()
                .expect("reserve");
            assert!(reserve.contains("unfinished"), "{reserve}");
            assert!(
                !p.mock.read_log().contains("\npr\ncreate\n"),
                "{}",
                p.mock.read_log()
            );
            assert_eq!(local_tip(&p.landed), tip);
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );

            // Another task is not affected.
            let other = seed_task(
                &p.state,
                p.landed.repo.checkout.to_str().unwrap(),
                Some("task-other"),
                TaskStatus::Done,
            )
            .await;
            assert!(
                begin_pr_helper(&p.state, other, crate::queue::PrHelperPurpose::Editing)
                    .await
                    .is_ok()
            );
            assert!(reserve_task_for_pr_side_effect(&p.state, other)
                .await
                .is_ok());

            // Reading, Resume and Discard stay available.
            assert!(matches!(
                p.status().await.unwrap(),
                Some(RepublishStatus::Interrupted { .. })
            ));
            p.restack().await.unwrap();
            assert_restacked(&p, "resumed after the guards refused").await;
            assert!(
                begin_pr_helper(&p.state, p.task_id, crate::queue::PrHelperPurpose::Editing)
                    .await
                    .is_ok(),
                "no longer pending"
            );
        }

        /// A rebase the crash left stopped keeps the branch ref where it
        /// was, so Discard must look at the worktree and not only at the
        /// tip: it refuses, and the record and backup stay.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_stopped_rebase_blocks_discard_and_resume() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(
                Spec {
                    main_edits_child_file: true,
                    ..Spec::new(Landing::Squash)
                },
                Stage::BackedUp,
            )
            .await;
            let wt = &p.landed.worktree;
            git(wt, &["fetch", "-q", "origin"]);
            let (ok, out) = git_status(
                wt,
                &[
                    "rebase",
                    "--merge",
                    "--onto",
                    "origin/main",
                    &p.landed.base_commit,
                    "task-branch",
                ],
            );
            assert!(
                !ok && mid_operation(wt),
                "setup: a rebase stopped on a conflict: {out}"
            );

            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err("mid rebase");
            assert!(discard.contains("middle of a rebase"), "{discard}");
            let resume = p.restack().await.expect_err("mid rebase");
            assert!(resume.contains("middle of a rebase"), "{resume}");
            assert!(
                mid_operation(wt),
                "SlashIt never touches a rebase it did not just start"
            );
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert!(p.task().await.pending_republish.is_some());
            assert_eq!(
                p.remote_child().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
        }

        /// If the pull request was merged or closed while the restack
        /// was pending, nothing is pushed over its branch.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_pull_request_that_is_no_longer_open_is_not_republished() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            std::fs::write(p.landed.repo._tmp.path().join("pr-state"), "MERGED").unwrap();
            let tip = local_tip(&p.landed);

            let err = p.restack().await.expect_err("merged meanwhile");
            assert!(err.contains("not open") && err.contains("MERGED"), "{err}");
            assert_recovery_intact(&p, &tip, "merged meanwhile").await;
        }

        /// The status says Discard is blocked once origin has the branch.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_status_says_when_discard_is_blocked() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Pushed).await;
            let status = p.status().await.unwrap();
            assert!(
                matches!(
                    &status,
                    Some(RepublishStatus::Interrupted {
                        rewritten: true,
                        discard_blocked: Some(_),
                        ..
                    })
                ),
                "{status:?}"
            );
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            let status = p.status().await.unwrap();
            assert!(
                matches!(
                    &status,
                    Some(RepublishStatus::Interrupted {
                        rewritten: true,
                        discard_blocked: None,
                        ..
                    })
                ),
                "{status:?}"
            );
        }

        /// A remote that cannot be asked is unknown, not "Discard allowed"
        /// (and Discard itself refuses, so the offer would be a lie).
        #[tokio::test(flavor = "multi_thread")]
        async fn the_status_does_not_offer_discard_when_origin_cannot_be_asked() {
            let _guard = PATH_LOCK.lock().await;
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
            git(
                &p.landed.repo.checkout,
                &["remote", "set-url", "origin", "/nonexistent/remote"],
            );
            let status = p.status().await.unwrap();
            let Some(RepublishStatus::Interrupted {
                discard_blocked: Some(reason),
                ..
            }) = &status
            else {
                panic!("a failed remote query must block Discard: {status:?}");
            };
            assert!(reason.contains("could not be checked"), "{reason}");
            let tip = local_tip(&p.landed);
            republish::discard(&p.state, p.task_id)
                .await
                .expect_err("fails closed");
            assert!(p.task().await.pending_republish.is_some());
            assert_eq!(local_tip(&p.landed), tip);
        }

        /// The explanation the merged-PR poll leaves on a task whose
        /// cleanup a pending restack refused goes with the restack, on
        /// a successful Resume and on a successful Discard; any other
        /// error on the task stays.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolving_the_restack_clears_only_its_own_merge_explanation() {
            let _guard = PATH_LOCK.lock().await;
            for resume in [true, false] {
                for (own, message) in [
                    (
                        true,
                        crate::lifecycle::merged_while_republish_pending_message(),
                    ),
                    (false, "the agent crashed".to_string()),
                ] {
                    let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
                    p.state
                        .task
                        .tasks
                        .write()
                        .await
                        .get_mut(&p.task_id)
                        .unwrap()
                        .error_message = Some(message.clone());
                    if resume {
                        p.restack().await.expect("resume");
                    } else {
                        republish::discard(&p.state, p.task_id)
                            .await
                            .expect("discard");
                    }
                    let task = p.task().await;
                    assert!(task.pending_republish.is_none());
                    let expected = if own { None } else { Some(message) };
                    assert_eq!(task.error_message, expected, "resume={resume} own={own}");
                }
            }
        }

        /// A published branch in a jj-colocated repository: the rewrite is
        /// still a Git ref update, the guarded push sends it, and jj's
        /// bookmark follows it without a conflict. Skipped where no `jj`
        /// is installed.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_published_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes() {
            let _guard = PATH_LOCK.lock().await;
            let Some(jj_bin) = installed_jj() else {
                eprintln!("skipped: no jj is installed");
                return;
            };
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            let jj_at = |args: &[&str]| {
                let output = StdCommand::new(&jj_bin)
                    .args(args)
                    .current_dir(&p.landed.repo.checkout)
                    .env("JJ_USER", "Test")
                    .env("JJ_EMAIL", "test@example.com")
                    .output()
                    .expect("run jj");
                assert!(
                    output.status.success(),
                    "jj {args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            };
            jj_at(&["git", "init", "--colocate"]);

            p.restack()
                .await
                .expect("the published restack in a colocated repository");

            assert_restacked(&p, "colocated").await;
            let tip = local_tip(&p.landed);
            assert_ne!(tip, p.landed.child_tip);
            assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
            assert_eq!(
                jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
                tip,
                "jj's bookmark follows the restacked branch"
            );
            assert_eq!(
                local_tip(&p.landed),
                tip,
                "a jj command afterwards leaves the branch where it is"
            );
            assert!(!jj_at(&["bookmark", "list", "task-branch"]).contains("conflict"));
        }

        /// The same for a pushed branch with no pull request.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_no_pull_request_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes()
        {
            let _guard = PATH_LOCK.lock().await;
            let Some(jj_bin) = installed_jj() else {
                eprintln!("skipped: no jj is installed");
                return;
            };
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            let jj_at = |args: &[&str]| {
                let output = StdCommand::new(&jj_bin)
                    .args(args)
                    .current_dir(&p.landed.repo.checkout)
                    .env("JJ_USER", "Test")
                    .env("JJ_EMAIL", "test@example.com")
                    .output()
                    .expect("run jj");
                assert!(
                    output.status.success(),
                    "jj {args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            };
            jj_at(&["git", "init", "--colocate"]);

            p.restack()
                .await
                .expect("the restack in a colocated repository");

            let tip = local_tip(&p.landed);
            assert_ne!(tip, p.landed.child_tip);
            assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
            assert_eq!(
                jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
                tip
            );
            assert!(!jj_at(&["bookmark", "list", "task-branch"]).contains("conflict"));
            assert!(!p.retargeted());
        }

        /// A restack that is only planned can be discarded too.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_planned_restack_can_be_discarded() {
            let _guard = PATH_LOCK.lock().await;
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            {
                let _hooks = crash_after(Stage::BackedUp);
                p.restack().await.expect_err("crash");
            }
            republish::discard(&p.state, p.task_id).await.unwrap();
            assert_unchanged(&p, "discarded").await;
        }

        /// Nothing is offered while the parent is still open.
        #[tokio::test(flavor = "multi_thread")]
        async fn nothing_is_offered_while_the_parent_is_open() {
            let _guard = PATH_LOCK.lock().await;
            let landed = land(Spec::new(Landing::Squash));
            git(
                &landed.repo.checkout,
                &["push", "-q", "origin", "task-branch"],
            );
            let _mock = MockGh::setup_answering(
                CHILD_PR_URL,
                r#"{"state":"OPEN"}"#,
                &[any_pr_list_of(
                    "task-parent",
                    r#"[{"number":7,"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
                )],
            );
            let (state, _tmp) = build_test_state().await;
            let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
            state
                .task
                .tasks
                .write()
                .await
                .get_mut(&task_id)
                .unwrap()
                .pr_url = Some(CHILD_PR_URL.to_string());

            assert_eq!(republish::status(&state, task_id).await.unwrap(), None);
            assert!(republish::restack(&state, task_id).await.is_err());
            assert_eq!(local_tip(&landed), landed.child_tip);
        }
    }
}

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
mod pr_command_ownership {
    use super::*;
    use crate::test_helpers::attach_test_executor;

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
            "new merges outside delivery stay unrecorded"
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
        format!(r#"{{"state":"OPEN","headRefOid":"{head}"}}"#)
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

    // ──────────────────────────────────────────────
    // A pending local integration pins a task to the column where its
    // recovery panel lives (issue #192). Both `PrCreated` writers keep
    // the pin: they record the pull request as the remote fact it is
    // and leave the lifecycle status -- and so Needs You, Resume and
    // Discard -- exactly where they were.
    // ──────────────────────────────────────────────

    /// Stamp a pending local integration, and approve the seeded
    /// review for exactly the commit it names, through the same
    /// staged write a real integration uses.
    #[cfg(unix)]
    async fn pin_pending_integration(state: &crate::AppState, task_id: Uuid, completes_task: bool) {
        use crate::domain::{IntegrationState, IntegrationStrategy, LocalIntegration};
        let record = LocalIntegration {
            state: IntegrationState::Pending,
            target_branch: "target".to_string(),
            target_old_oid: "0000000000000000000000000000000000000000".to_string(),
            approved_tip: "1111111111111111111111111111111111111111".to_string(),
            result_oid: "2222222222222222222222222222222222222222".to_string(),
            strategy: IntegrationStrategy::FastForward,
            checkout_path: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            completes_task,
        };
        let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
            if let Some(task) = staged.get_mut(&task_id) {
                task.human_review
                    .approve(Some(record.approved_tip.clone()), chrono::Utc::now());
                task.local_integration = Some(record.clone());
            }
        };
        crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
            .await
            .expect("the pinned fixture must persist");
    }

    /// `link_pr_to_task` on an approved Human Review task a pending
    /// local integration pins: the pull request is recorded as the
    /// remote fact it is, and every lifecycle fact the recovery panel
    /// runs on is left untouched -- the column, the record, the
    /// approval history, and Needs You's report of the integration.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_records_metadata_on_a_pinned_review_without_moving_it() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, true).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/12",
        )
        .await
        .expect("a pull request that exists is a fact to record, whatever the pin");

        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(
            after.status, before.status,
            "the recoverable column is not PR link's to leave"
        );
        assert_eq!(
            after.local_integration, before.local_integration,
            "the recovery record must survive unchanged"
        );
        assert_eq!(
            after.human_review, before.human_review,
            "approval and its history are not link's to touch either"
        );
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
            "Needs You must go on reporting what Resume and Discard answer to"
        );
        assert_eq!(
            after.pr_url.as_deref(),
            Some("https://github.com/testorg/testrepo/pull/12"),
            "the remote fact is recorded"
        );
        assert!(
            after.external_refs.iter().any(|r| matches!(r, crate::domain::task::ExternalRef::GithubPr { url, state, .. }
                if url == "https://github.com/testorg/testrepo/pull/12" && state.as_deref() == Some("OPEN"))),
            "with the remote state"
        );
    }

    /// The same pin on a Done task completed locally: the other
    /// column Resume and Discard are offered in. Same contract.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_records_metadata_on_a_pinned_done_without_moving_it() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::Done).await;
        {
            let mut tasks = state.task.tasks.write().await;
            tasks
                .get_mut(&task_id)
                .unwrap()
                .record_activity(crate::domain::task::ActivityKind::CompletedLocally {});
        }
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert!(before.completed_locally(), "fixture: completed locally");

        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/13",
        )
        .await
        .expect("a pull request that exists is a fact to record, whatever the pin");

        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(
            after.status,
            TaskStatus::Done,
            "the recoverable column holds"
        );
        assert_eq!(after.local_integration, before.local_integration);
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
        );
    }

    /// The whole Sync Existing PR front door on a pinned task, with
    /// only the existing pull request on GitHub to find: discovery
    /// answers one `pr list`, the link records the pull request, and
    /// no second pull request is opened for it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_existing_pr_records_a_pinned_task_without_creating_anything() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        let url = "https://github.com/testorg/testrepo/pull/21";
        let mock = MockGh::setup_answering(
            url,
            r#"{"state":"OPEN"}"#,
            &[(
                "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository"
                    .to_string(),
                format!(r#"printf '%s' '[{{"url":{url:?},"headRefName":"task-branch","isCrossRepository":false}}]'"#),
            ),
            ],
        );
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let app = tauri::test::mock_app();
        app.manage(state);
        let synced = sync_existing_pr(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("an existing pull request is a fact to sync, whatever the pin")
            .expect("the pull request for the branch is found");

        assert_eq!(
            synced.status, before.status,
            "the recovery column never moved"
        );
        assert_eq!(synced.local_integration, before.local_integration);
        assert_eq!(
            synced.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
        );
        assert_eq!(synced.pr_url.as_deref(), Some(url));
        let log = mock.read_log();
        assert!(
            !log.lines().any(|l| l == "create"),
            "discovery must never open another pull request: {log}"
        );
        assert!(
            log.lines().any(|l| l == "--head"),
            "discovery asked for the branch's pull requests: {log}"
        );
    }

    /// A branch with no pull request behind it: the pinned task is
    /// answered as found-nothing, unchanged.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_existing_pr_answers_none_for_a_pinned_task_without_a_pr() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let app = tauri::test::mock_app();
        app.manage(state);
        let synced = sync_existing_pr(GuiMutation::untracked(), app.state(), task_id.to_string())
            .await
            .expect("asking succeeds");
        assert!(synced.is_none(), "no pull request exists for the branch");

        // Nothing anywhere was written: no pull request, no metadata,
        // and no lifecycle fact moved while nobody was asking.
        let after = app
            .state::<crate::AppState>()
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .unwrap()
            .clone();
        assert_eq!(after.status, before.status);
        assert_eq!(after.pr_url, before.pr_url);
        assert_eq!(after.local_integration, before.local_integration);
        assert_eq!(after.external_refs, before.external_refs);
        assert_eq!(after.error_message, before.error_message);
        assert_eq!(after.updated_at, before.updated_at);
        drop(_tmp);
    }

    /// The pin never holds a task whose record is integrated or
    /// absent: a PR link moves those to PR Created as before.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_still_moves_a_review_without_a_pending_record() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;

        let pinned_but_done = {
            let task_id = seed_task(
                &state,
                "/tmp",
                Some("task-branch2"),
                TaskStatus::HumanReview,
            )
            .await;
            pin_pending_integration(&state, task_id, false).await;
            let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
                if let Some(task) = staged.get_mut(&task_id) {
                    task.local_integration
                        .as_mut()
                        .expect("fixture record")
                        .state = crate::domain::IntegrationState::Integrated;
                }
            };
            crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
                .await
                .expect("fixture must persist");
            task_id
        };
        let still_moved = {
            let task_id = seed_task(
                &state,
                "/tmp",
                Some("task-branch3"),
                TaskStatus::HumanReview,
            )
            .await;
            let amend = move |staged: &mut std::collections::HashMap<Uuid, Task>| {
                if let Some(task) = staged.get_mut(&task_id) {
                    task.human_review.approve(None, chrono::Utc::now());
                }
            };
            crate::lifecycle::record(&state.task.tasks, &state.storage, task_id, &amend)
                .await
                .expect("fixture must persist");
            task_id
        };

        for task_id in [pinned_but_done, still_moved] {
            link_pr_to_task(
                &state,
                task_id,
                "https://github.com/testorg/testrepo/pull/14",
            )
            .await
            .expect("no pending record holds this task");
            let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
            assert_eq!(
                after.status,
                TaskStatus::PrCreated,
                "an ordinary PR link still moves the task, either way"
            );
        }
    }

    /// A merged pull request on a pinned task: the merge is recorded,
    /// the terminalization it implies refuses on the record
    /// (`terminalize_leased` asks the same guard before anything
    /// destructive), and what the user gets is the not-finished
    /// explanation -- not a Done, not a status move, not a lost PR.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_records_a_merged_pr_without_finishing_a_pinned_task() {
        let _guard = PATH_LOCK.lock().await;
        let url = "https://github.com/testorg/testrepo/pull/15";
        let mock = MockGh::setup(
            "unused",
            r#"{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{"oid":"0123456789abcdef0123456789abcdef01234567"}}"#,
        );
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, true).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let failure = link_pr_to_task(&state, task_id, url)
            .await
            .expect_err("the merge's terminalization refuses on the pending record");
        assert!(
            matches!(failure, PrLinkFailure::NotTerminalized(ref m) if m.contains(crate::domain::task::INTEGRATION_UNFINISHED_REFUSAL)),
            "the refusal is the guard's own answer: {failure:?}"
        );

        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(
            after.status, before.status,
            "not a status change to answer a refusal with"
        );
        assert_eq!(after.local_integration, before.local_integration);
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
            "the recovery action is still on offer"
        );
        assert_eq!(after.pr_url.as_deref(), Some(url), "the remote fact stands");
        assert!(
            after
                .external_refs
                .iter()
                .any(|r| matches!(r, crate::domain::task::ExternalRef::GithubPr { url, state, .. }
                    if url.as_str() == "https://github.com/testorg/testrepo/pull/15" && state.as_deref() == Some("MERGED"))),
            "and so does the merged state, whatever git holds"
        );
        assert!(
            after
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("merged, but the task was not finished")),
            "the card says why the merge did not finish the task: {:?}",
            after.error_message
        );
    }

    /// Repeated sync on a pinned task is metadata-idempotent: the
    /// second link changes nothing the first did not already record,
    /// and the first moved none of the lifecycle facts either.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_is_idempotent_on_a_pinned_task() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/16",
        )
        .await
        .expect("first sync records the pull request");
        let once = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        assert_eq!(
            once.status, before.status,
            "the first link did not move the pinned task"
        );
        assert_eq!(once.local_integration, before.local_integration);

        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/16",
        )
        .await
        .expect("asking again is not a change");
        let twice = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        assert_eq!(
            twice.status, once.status,
            "the status the recovery panel runs on never moved"
        );
        assert_eq!(twice.local_integration, once.local_integration);
        assert_eq!(twice.human_review, once.human_review);
        assert_eq!(
            twice.activity, once.activity,
            "the linked activity repeats identically or not at all"
        );
        assert_eq!(twice.external_refs, once.external_refs);
    }

    /// A metadata write the file refuses leaves the pinned task
    /// exactly as found: persist-before-publish holds, so neither the
    /// pull request nor any lifecycle fact is half-known.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_persists_the_pr_or_changes_nothing_on_a_pinned_task() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        // Persistence blocker, the executor tests' way: the tasks
        // directory replaced by a file.
        let blocker = tmp.path().join("config").join("tasks");
        let _ = std::fs::remove_dir_all(&blocker);
        std::fs::write(&blocker, b"not a directory").expect("place persistence blocker");

        let failure = link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/17",
        )
        .await
        .expect_err("a PR the file refused is not a record");
        assert!(
            matches!(failure, PrLinkFailure::NotRecorded(_)),
            "metadata refusal is NotRecorded: {failure:?}"
        );

        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(
            after.pr_url, before.pr_url,
            "nothing was published that the file refused"
        );
        assert_eq!(after.status, before.status);
        assert_eq!(
            after.local_integration, before.local_integration,
            "the record is exactly as found"
        );
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
            "recovery is exactly as available as it was"
        );
    }

    /// The metadata-only path proves it does not stop what it used to
    /// stop: with a fake live owner attached and the task pinned, the
    /// link records the pull request and the owner is left running,
    /// because nothing is moved and the merged path's terminalization
    /// would refuse on the pin before it ever needed the task free.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn link_pr_to_task_on_a_pinned_task_does_not_end_a_live_owner() {
        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        pin_pending_integration(&state, task_id, false).await;
        let cleaned_up = executor
            .register_fake_running_execution_for_test(task_id)
            .await;

        link_pr_to_task(
            &state,
            task_id,
            "https://github.com/testorg/testrepo/pull/22",
        )
        .await
        .expect("the pull request is metadata on a pinned task");

        assert!(
            !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "metadata-only sync must not stop the owner that the pin's recovery depends on"
        );
        let after = state.task.tasks.read().await.get(&task_id).unwrap().clone();
        assert_eq!(after.status, TaskStatus::HumanReview);
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
        );
    }

    /// A merge recorded on the reference is final on the Check now path:
    /// an OPEN answer does not overwrite its state or move the task, and
    /// it is not recorded as a new state, while the evidence it carries
    /// is still kept.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_task_pr_state_keeps_a_recorded_merge_final() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup("unused", r#"{"state":"OPEN"}"#);
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(
            &state,
            "/tmp",
            Some("task-branch-merged-final"),
            TaskStatus::PrCreated,
        )
        .await;
        let merge = "d".repeat(40);
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.pr_url = Some("https://github.com/testorg/testrepo/pull/18".to_string());
            task.external_refs
                .push(crate::domain::task::ExternalRef::GithubPr {
                    url: "https://github.com/testorg/testrepo/pull/18".to_string(),
                    number: 18,
                    repo: "testorg/testrepo".to_string(),
                    state: Some("MERGED".to_string()),
                    merge_commit: Some(merge.clone()),
                });
        }

        let app = tauri::test::mock_app();
        app.manage(state);
        let after =
            refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
                .await
                .expect("the refresh of a merged reference succeeds")
                .expect("the task is there");

        assert_eq!(
            after.status,
            TaskStatus::PrCreated,
            "a merged task does not move"
        );
        assert!(
            after.external_refs.iter().any(|r| matches!(
                r,
                crate::domain::task::ExternalRef::GithubPr { state, merge_commit, .. }
                    if state.as_deref() == Some("MERGED")
                        && merge_commit.as_deref() == Some(merge.as_str())
            )),
            "MERGED stays recorded with its commit: {:?}",
            after.external_refs
        );
    }

    /// `refresh_task_pr_state` on a pinned task: an OPEN and a CLOSED
    /// answer record their state on the reference and never move the
    /// task, asked again and again.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_task_pr_state_records_remote_state_without_moving_a_pinned_task() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        for (attempt, remote_answer) in ["OPEN", "CLOSED", "OPEN"].into_iter().enumerate() {
            let mock = MockGh::setup("unused", &format!(r#"{{"state":{remote_answer:?}}}"#));
            let _ = &mock;

            let (state, _tmp) = build_test_state().await;
            let task_id = seed_task(
                &state,
                "/tmp",
                Some(&format!("task-branch-{attempt}")),
                TaskStatus::HumanReview,
            )
            .await;
            {
                let mut tasks = state.task.tasks.write().await;
                let task = tasks.get_mut(&task_id).unwrap();
                task.pr_url = Some("https://github.com/testorg/testrepo/pull/18".to_string());
                // The ref the refresh updates; see the merged-answer test
                // below.
                task.external_refs
                    .push(crate::domain::task::ExternalRef::GithubPr {
                        url: "https://github.com/testorg/testrepo/pull/18".to_string(),
                        number: 18,
                        repo: "testorg/testrepo".to_string(),
                        state: None,
                        merge_commit: None,
                    });
            }
            pin_pending_integration(&state, task_id, false).await;
            let pinned = state.task.tasks.read().await.get(&task_id).unwrap().clone();

            let app = tauri::test::mock_app();
            app.manage(state);
            let after =
                refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
                    .await
                    .expect("a refreshed remote state is a fact to record, whatever the pin")
                    .expect("the task is there");

            assert_eq!(
                after.status, pinned.status,
                "the recovery column never moved"
            );
            assert_eq!(after.local_integration, pinned.local_integration);
            assert_eq!(
                after.needs_you(false),
                Some(crate::domain::task::AttentionReason::IntegrationUnfinished)
            );
            assert!(
                after.external_refs.iter().any(
                    |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. }
                    if state.as_deref() == Some(remote_answer))
                ),
                "the remote state {remote_answer} was recorded"
            );
            drop(mock);
        }
    }

    /// A merged reference recorded before the merge commit was kept has
    /// no evidence. The explicit refresh asks GitHub again and records
    /// the commit with the merged state it already holds, and it does
    /// not change the task's status or its other references.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refresh_records_the_merge_commit_of_a_legacy_merged_reference() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mock = MockGh::setup(
            "unused",
            &format!(
                r#"{{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{{"oid":"{commit}"}}}}"#
            ),
        );
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.pr_url = Some("https://github.com/testorg/testrepo/pull/21".to_string());
            task.human_review.approve(
                Some("1111111111111111111111111111111111111111".to_string()),
                chrono::Utc::now(),
            );
            task.external_refs
                .push(crate::domain::task::ExternalRef::GithubPr {
                    url: "https://github.com/testorg/testrepo/pull/21".to_string(),
                    number: 21,
                    repo: "testorg/testrepo".to_string(),
                    state: Some("MERGED".to_string()),
                    merge_commit: None,
                });
        }
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let app = tauri::test::mock_app();
        app.manage(state);
        let after =
            refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
                .await
                .expect("recording the evidence does not depend on finishing the task")
                .expect("the task is there");

        assert_eq!(
            after.status, before.status,
            "the refresh does not move the task"
        );
        let recorded: Vec<_> = after
            .external_refs
            .iter()
            .filter_map(|r| match r {
                crate::domain::task::ExternalRef::GithubPr { merge_commit, .. } => {
                    Some(merge_commit.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(recorded, vec![Some(commit.to_string())]);
    }

    /// And a MERGED answer: recorded, then refused by the same guard
    /// `link_pr_to_task` runs into, the command answering with the
    /// task -- which never moved.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_task_pr_state_records_a_merged_pr_without_finishing_a_pinned_task() {
        use tauri::Manager;

        let _guard = PATH_LOCK.lock().await;
        let mock = MockGh::setup(
            "unused",
            r#"{"state":"MERGED","headRefOid":"1111111111111111111111111111111111111111","mergeCommit":{"oid":"0123456789abcdef0123456789abcdef01234567"}}"#,
        );
        let _ = &mock;

        let (state, _tmp) = build_test_state().await;
        let task_id = seed_task(&state, "/tmp", Some("task-branch"), TaskStatus::HumanReview).await;
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.pr_url = Some("https://github.com/testorg/testrepo/pull/19".to_string());
            // The ref the frontend's apply/reply-sync refresh runs
            // against: every task on this path got it when the pull
            // request was linked.
            task.external_refs
                .push(crate::domain::task::ExternalRef::GithubPr {
                    url: "https://github.com/testorg/testrepo/pull/19".to_string(),
                    number: 19,
                    repo: "testorg/testrepo".to_string(),
                    state: Some("OPEN".to_string()),
                    merge_commit: None,
                });
        }
        pin_pending_integration(&state, task_id, false).await;
        let before = state.task.tasks.read().await.get(&task_id).unwrap().clone();

        let app = tauri::test::mock_app();
        app.manage(state);
        let after =
            refresh_task_pr_state(GuiMutation::untracked(), app.state(), task_id.to_string())
                .await
                .expect("the merge is a fact; the pin refuses only the finishing")
                .expect("the task is there");

        assert_eq!(after.status, before.status, "not a status change");
        assert_eq!(after.local_integration, before.local_integration);
        assert_eq!(after.human_review, before.human_review);
        assert_eq!(
            after.needs_you(false),
            Some(crate::domain::task::AttentionReason::IntegrationUnfinished),
            "the recovery action is still on offer"
        );
        assert!(
            after.external_refs.iter().any(
                |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { state, .. }
                    if state.as_deref() == Some("MERGED"))
            ),
            "the merged state was recorded, whatever git holds"
        );
        assert!(
            after.external_refs.iter().any(
                |r| matches!(r, crate::domain::task::ExternalRef::GithubPr { merge_commit, .. }
                if merge_commit.as_deref() == Some("0123456789abcdef0123456789abcdef01234567"))
            ),
            "the merge commit was recorded with the merged state"
        );
        assert!(
            after
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("merged, but the task was not finished")),
            "the card says why the merge did not finish the task: {:?}",
            after.error_message
        );
    }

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
                fix_effect: None,
                proposed_change_override: None,
            }],
            raw_plan: "durable-marker-before-apply".to_string(),
            last_apply: None,
            fixed_content: Vec::new(),
        };
        let options = AddressPrReviewOptions {
            auto_push: false,
            dry_run: false,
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
            human_edit_revision: 0,
            generated_at: chrono::Utc::now(),
            pr_url: pr_url.to_string(),
            review_decision: None,
            comments: Vec::new(),
            items: vec![fix_item(1), fix_item(2)],
            raw_plan: String::new(),
            last_apply: None,
            fixed_content: Vec::new(),
        };
        let options = AddressPrReviewOptions {
            auto_push: true,
            dry_run: false,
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
                &"#!/bin/sh\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}]' ;;\n  *'--paginate'*) echo '[]' ;;\n  *'pr view'*) if [ -f HEAD_FILE ]; then cat HEAD_FILE; else printf '{\"headRefOid\":\"%s\"}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\"; fi ;;\n  *) echo 4242 ;;\nesac\n"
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
            items: vec![fix_item(1)],
            raw_plan: String::new(),
            last_apply: None,
            fixed_content: Vec::new(),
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
    /// runs only the fix that failed, then commits and pushes it with
    /// the one that succeeded earlier, and clears both commit markers.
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
            apply_observed_on(&ledger, &task, plan, &worktree, no_jj, no_progress())
                .await
                .expect("the apply reports per step");

        assert_eq!(claude.runs(), 3, "only the failed fix runs again");
        assert!(second.pushed, "{:?}", second.push_error);
        assert_eq!(second.push_branch.as_deref(), Some("task-branch"));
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo {login:?} ;;\n  *'-X POST'*) {post} ;;\n  *'pr comment'*) echo done ;;\n  *'pr view'*) if [ -f {head_file:?} ]; then cat {head_file:?}; else printf '{{\"headRefOid\":\"%s\"}}' \"$(git -C {wt:?} rev-parse HEAD)\"; fi ;;\n  *'--paginate'*) printf '%s' '{existing}' ;;\n  *) echo 4242 ;;\nesac\n",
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
            format!(r#"{{"headRefOid":"{}"}}"#, "0".repeat(40)),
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in *{trigger:?}*) git --git-dir={remote:?} update-ref refs/heads/task-branch {before_fix} || exit 9 ;; esac\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo {login} ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git --git-dir={remote:?} rev-parse refs/heads/task-branch)\" ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git -C {worktree:?} rev-parse HEAD)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n",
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git -C {worktree:?} rev-parse HEAD)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n",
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'-X POST'*) touch {stored:?}; echo 'connection reset' >&2; exit 1 ;;\n  *'--paginate'*) if [ -f {stored:?} ]; then cat {listing:?}; else printf '%s' '[]'; fi ;;\n  *) echo 4242 ;;\nesac\n",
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'pr comment'*) if [ -f {attempted:?} ]; then echo done; else touch {attempted:?}; echo 'timeout' >&2; exit 1; fi ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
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
            "{\"headRefOid\":\"0000000000000000000000000000000000000000\"}",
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/405\",\"isCrossRepository\":false}}]' ;;\n  *'api user --jq .login'*) echo slashit-fixture ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'pr comment'*) if [ -f {attempted:?} ]; then echo done; else touch {attempted:?}; echo 'timeout' >&2; exit 1; fi ;;\n  *'--paginate'*) printf '%s' '[]' ;;\n  *) echo 4242 ;;\nesac\n",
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
            format!(r#"{{"headRefOid":"{}"}}"#, "0".repeat(40)),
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
            format!("{{\"headRefOid\":\"{revert}\"}}"),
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
            format!("{{\"headRefOid\":\"{fix_tip}\"}}"),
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
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\ncase \"$*\" in\n  *'pr list'*) printf '%s\\n' '[{{\"url\":\"https://github.com/testorg/testrepo/pull/{pr}\",\"isCrossRepository\":false}}]' ;;\n  *'pr comment'*) {pr_comment} ;;\n  *'pr view'*) printf '{{\"headRefOid\":\"%s\"}}' \"$(git --git-dir=REMOTE_PATH rev-parse refs/heads/task-branch 2>/dev/null)\" ;;\n  *'--paginate'*) echo '[]' ;;\n  *) echo 4242 ;;\nesac\n"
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
            format!("{{\"headRefOid\":\"{tip}\"}}"),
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
            format!("{{\"headRefOid\":\"{pushed_tip}\"}}"),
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
        let (applied, applied_plan) = apply(&task, plan, &worktree, no_jj).await;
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
        let (second, plan) = apply(&task, plan, &worktree, no_jj.clone()).await;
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
        let (second, plan) = apply_without_push(&task, plan, &worktree, no_jj).await;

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
}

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
("no repository flag", PR_URL.to_string(), r#"{"number":41,"url":"https://github.com/testorg/testrepo/pull/41","state":"OPEN","headRefName":"task-branch","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string(), "another repository"),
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
