// SPDX-License-Identifier: MPL-2.0
//! What version control a project's folder has, as far as a Task Checkout is
//! concerned.
//!
//! Every Task Checkout is a Git worktree added from the project's own
//! repository root (`WorktreeManager` runs `git worktree add` there), so a
//! folder is usable only when `git` itself finds a repository whose top level
//! is that folder. A Jujutsu repository qualifies only when it is colocated
//! with Git: one created with `jj git init --no-colocate` keeps its Git store
//! inside `.jj`, and plain `git` commands at its root find no repository.
//! Nothing here writes anything.

use serde::Serialize;
use std::path::{Path, PathBuf};

/// The one gate for experimental Jujutsu support, from the `experimental_jj`
/// feature flag. Off in a normal build: Git is the supported workflow, and
/// with the gate off SlashIt never starts `jj`, never initializes a Jujutsu
/// repository, and refuses Task Checkouts in a Jujutsu repository rather than
/// running Git semantics on it. [`detect`] still reports what a folder *is*;
/// the gate decides what SlashIt may *do* with it.
///
/// Unit tests default to enabled so the Jujutsu implementation stays covered;
/// they exercise the disabled behavior through [`Vcs::refusal_with`].
pub(crate) static EXPERIMENTAL_JJ: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(test));

/// Whether experimental Jujutsu support is enabled.
pub fn experimental_jj_enabled() -> bool {
    EXPERIMENTAL_JJ.load(std::sync::atomic::Ordering::SeqCst)
}

/// Why a Jujutsu repository is refused while the experimental gate is off.
pub fn jj_disabled_message(path: &str) -> String {
    format!(
        "{path} is a Jujutsu repository, and experimental Jujutsu support is disabled. SlashIt \
         supports Git; it will not run Git operations on a Jujutsu workspace or change it. Enable \
         \"Experimental Jujutsu support\" in Settings > Jujutsu (feature flag `experimental_jj`) \
         to use it. Nothing in the repository was changed."
    )
}

/// The version control of a project folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Vcs {
    /// The folder is not there, or cannot be read.
    Missing,
    /// Neither Git nor Jujutsu.
    None,
    /// A plain subdirectory of the Git repository at `root`.
    InsideRepository { root: String },
    /// A Git repository root with no Jujutsu repository.
    Git,
    /// A Jujutsu repository colocated with Git at this root.
    JjColocated,
    /// A Jujutsu repository whose Git store is inside `.jj`, so `git` at the
    /// root finds no repository of its own.
    JjNotColocated,
}

impl Vcs {
    /// Whether a Task Checkout (a Git worktree) can be created from this
    /// folder at all, commits and base aside.
    pub fn supports_task_checkouts(&self) -> bool {
        self.refusal("").is_none()
    }

    /// Why a Task Checkout cannot be created here, in words a person can act
    /// on, or `None` when it can.
    pub fn refusal(&self, path: &str) -> Option<String> {
        self.refusal_with(path, experimental_jj_enabled())
    }

    /// [`Self::refusal`] with the experimental Jujutsu gate given explicitly.
    pub fn refusal_with(&self, path: &str, jj_enabled: bool) -> Option<String> {
        if !jj_enabled && matches!(self, Self::JjColocated | Self::JjNotColocated) {
            return Some(jj_disabled_message(path));
        }
        match self {
            Self::Git | Self::JjColocated => None,
            Self::Missing => Some(format!(
                "The project folder {path} is not there or cannot be read."
            )),
            Self::None => Some(format!(
                "{path} is not under version control. SlashIt runs every task in its own Git \
                 worktree, so the project needs a Git or Jujutsu repository with at least one \
                 commit. Initialize one from Settings > Repository."
            )),
            Self::InsideRepository { root } => Some(format!(
                "{path} is a folder inside the Git repository at {root}, not its root. Open {root} \
                 as the project instead."
            )),
            Self::JjNotColocated => Some(format!(
                "{path} is a Jujutsu repository that is not colocated with Git: its Git store is \
                 inside .jj, and SlashIt's task checkouts are Git worktrees, which need a Git \
                 repository at the project root. Colocate it with `jj git colocation enable` \
                 (Jujutsu 0.35 or later) in {path}, then try again."
            )),
        }
    }
}

/// Classify `path`. Only errors when a program cannot be started at all.
pub async fn detect(path: &Path) -> Result<Vcs, String> {
    if !path.is_dir() {
        return Ok(Vcs::Missing);
    }
    let has_jj = path.join(".jj").is_dir();
    let output = crate::host_process::tokio_command("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(path)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("Failed to run git: {e}"))?;
    let toplevel = output
        .status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()));
    let is_root = toplevel.as_ref().is_some_and(|top| same_path(top, path));
    Ok(match (has_jj, is_root, toplevel) {
        (true, true, _) => Vcs::JjColocated,
        (true, false, _) => Vcs::JjNotColocated,
        (false, true, _) => Vcs::Git,
        (false, false, Some(root)) => Vcs::InsideRepository {
            root: root
                .canonicalize()
                .unwrap_or(root)
                .to_string_lossy()
                .to_string(),
        },
        (false, false, None) => Vcs::None,
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Where the primary checkout's `HEAD` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Head {
    /// On the local branch `branch`, which has a commit.
    Branch { branch: String },
    /// On the local branch `branch`, which has no commit yet.
    Unborn { branch: String },
    /// At a commit, on no branch. Normal in a colocated Jujutsu repository.
    Detached,
    /// Git could not say.
    Unknown,
}

/// Read the primary checkout's `HEAD` in the Git repository at `repo`.
pub async fn head(repo: &Path) -> Head {
    let Ok(symbolic) = git_stdout(repo, &["symbolic-ref", "-q", "HEAD"]).await else {
        return match git_stdout(repo, &["rev-parse", "--verify", "-q", "HEAD^{commit}"]).await {
            Ok(_) => Head::Detached,
            Err(_) => Head::Unknown,
        };
    };
    let Some(branch) = symbolic.strip_prefix("refs/heads/") else {
        return Head::Unknown;
    };
    match super::restack::exact_ref(repo, &symbolic).await {
        Ok(Some(_)) => Head::Branch {
            branch: branch.to_string(),
        },
        Ok(None) => Head::Unborn {
            branch: branch.to_string(),
        },
        Err(_) => Head::Unknown,
    }
}

/// Whether the repository at `repo` has any commit reachable from any ref.
pub async fn has_commits(repo: &Path) -> bool {
    git_stdout(repo, &["rev-list", "-n", "1", "--all"])
        .await
        .is_ok_and(|out| !out.is_empty())
}

/// Every local branch, by name, sorted, leaving out task branches SlashIt
/// created (see [`super::looks_like_task_branch`]).
pub async fn local_branches(repo: &Path) -> Vec<String> {
    let Ok(listed) = git_stdout(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    )
    .await
    else {
        return Vec::new();
    };
    let mut branches: Vec<String> = listed
        .lines()
        .filter_map(|line| line.strip_prefix("refs/heads/"))
        .filter(|name| !super::looks_like_task_branch(name))
        .map(str::to_string)
        .collect();
    branches.sort();
    branches
}

/// Whether a `jj` program can be started.
pub async fn jj_available() -> bool {
    if !experimental_jj_enabled() {
        return false;
    }
    tokio::process::Command::new("jj")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

/// `git <args>` in `dir`, its trimmed stdout on success, its stderr otherwise.
pub(super) async fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = super::registry_lock::run_git_with(
        "git".into(),
        &dir.to_string_lossy(),
        args,
        &[("GIT_TERMINAL_PROMPT", "0".to_string())],
        super::registry_lock::Input::None,
    )
    .await
    .map_err(|e| format!("Failed to run git: {e}"))?
    .output;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn folders_are_classified_by_what_git_finds_at_their_root() {
        let temp = tempfile::TempDir::new().unwrap();
        let plain = temp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(detect(&plain).await, Ok(Vcs::None));
        assert_eq!(detect(&temp.path().join("gone")).await, Ok(Vcs::Missing));

        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        git(&repo, &["init", "-q"]);
        assert_eq!(detect(&repo).await, Ok(Vcs::Git));
        assert!(matches!(
            detect(&repo.join("sub")).await,
            Ok(Vcs::InsideRepository { .. })
        ));

        // A `.jj` beside a real `.git` is colocated; a `.jj` alone is not.
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        assert_eq!(detect(&repo).await, Ok(Vcs::JjColocated));
        std::fs::create_dir_all(plain.join(".jj")).unwrap();
        assert_eq!(detect(&plain).await, Ok(Vcs::JjNotColocated));
        assert!(Vcs::JjNotColocated
            .refusal("/p")
            .unwrap()
            .contains("jj git colocation enable"));
    }

    #[test]
    fn disabled_gate_refuses_jujutsu_repositories_but_not_git_ones() {
        for vcs in [Vcs::JjColocated, Vcs::JjNotColocated] {
            let why = vcs.refusal_with("/p", false).expect("refused");
            assert!(why.contains("experimental Jujutsu support is disabled"), "{why}");
            assert!(why.contains("experimental_jj"), "{why}");
        }
        assert_eq!(Vcs::Git.refusal_with("/p", false), None);
        assert_eq!(Vcs::JjColocated.refusal_with("/p", true), None);
    }

    #[tokio::test]
    async fn detection_still_identifies_jujutsu_when_the_gate_is_off() {
        // Identity is not a feature: the gate only changes what may be done.
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        git(&repo, &["init", "-q"]);
        let found = detect(&repo).await.unwrap();
        assert_eq!(found, Vcs::JjColocated);
        assert!(found.refusal_with("/p", false).is_some());
        assert!(repo.join(".jj").is_dir(), "nothing was changed");
    }

    #[tokio::test]
    async fn head_says_attached_unborn_or_detached() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "trunk-xyz"]);
        assert_eq!(
            head(repo).await,
            Head::Unborn {
                branch: "trunk-xyz".to_string()
            }
        );
        assert!(!has_commits(repo).await);
        git(repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        assert_eq!(
            head(repo).await,
            Head::Branch {
                branch: "trunk-xyz".to_string()
            }
        );
        assert!(has_commits(repo).await);
        git(repo, &["checkout", "-q", "--detach"]);
        assert_eq!(head(repo).await, Head::Detached);
    }
}
