// SPDX-License-Identifier: MPL-2.0
//! Whether the GitHub-dependent parts of SlashIt can run here, and if not,
//! which prerequisite is missing.
//!
//! Local use (Projects, Tasks, Runs, conversations, local Git) never depends
//! on `gh`. Only GitHub actions ask this module, and an unavailable
//! prerequisite is never read as success or as proof that no pull request
//! exists: it is reported as its own state with guidance for that state.

use serde::{Deserialize, Serialize};

/// GitHub's official installation page for the CLI.
pub const GH_INSTALL_URL: &str = "https://cli.github.com/";
/// Git's official download page.
pub const GIT_INSTALL_URL: &str = "https://git-scm.com/downloads";

/// Which prerequisite of a GitHub action is in what state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubPrerequisite {
    /// Everything the GitHub action needs is there.
    Ready,
    /// There is no `git` executable.
    GitMissing,
    /// There is no `gh` executable.
    GhMissing,
    /// `gh` is installed but not signed in.
    GhUnauthenticated,
    /// `gh` could not reach GitHub.
    NetworkUnavailable,
    /// The repository has no `origin` remote.
    NoRemote,
    /// The `origin` remote is not on github.com.
    NonGithubRemote,
    /// `gh` ran and failed for another reason.
    CommandFailed,
}

/// The state, the words for it and where to go next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubAvailability {
    pub state: GithubPrerequisite,
    pub message: String,
    /// An official page that fixes the state, when one exists.
    pub help_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }

    fn gh_install_hint(self) -> &'static str {
        match self {
            Self::MacOs => "Install it with Homebrew (`brew install gh`)",
            Self::Windows => "Install it with winget (`winget install --id GitHub.cli`)",
            Self::Linux => "Install it with your distribution's package manager",
            Self::Other => "Install it for your platform",
        }
    }

    fn git_install_hint(self) -> &'static str {
        match self {
            Self::MacOs => "Install it with `xcode-select --install` or Homebrew (`brew install git`)",
            Self::Windows => "Install it with winget (`winget install --id Git.Git`)",
            Self::Linux => "Install it with your distribution's package manager",
            Self::Other => "Install it for your platform",
        }
    }
}

impl GithubAvailability {
    fn new(state: GithubPrerequisite, message: String, help_url: Option<&str>) -> Self {
        Self { state, message, help_url: help_url.map(str::to_string) }
    }

    pub fn is_ready(&self) -> bool {
        self.state == GithubPrerequisite::Ready
    }

    pub fn ready() -> Self {
        Self::new(GithubPrerequisite::Ready, "GitHub is available.".into(), None)
    }

    pub fn git_missing(platform: Platform) -> Self {
        Self::new(
            GithubPrerequisite::GitMissing,
            format!(
                "Git is not installed or not on PATH, so this Git operation cannot run. {}, \
                 or see {GIT_INSTALL_URL}, then check again. Your Projects, Tasks and \
                 conversations are unchanged.",
                platform.git_install_hint()
            ),
            Some(GIT_INSTALL_URL),
        )
    }

    pub fn gh_missing(platform: Platform) -> Self {
        Self::new(
            GithubPrerequisite::GhMissing,
            format!(
                "The GitHub CLI (gh) is not installed or not on PATH. {}, or see \
                 {GH_INSTALL_URL}, then check again. Local work does not need it, and a \
                 known GitHub link still opens in your browser.",
                platform.gh_install_hint()
            ),
            Some(GH_INSTALL_URL),
        )
    }

    pub fn gh_unauthenticated() -> Self {
        Self::new(
            GithubPrerequisite::GhUnauthenticated,
            "The GitHub CLI is not signed in. Run `gh auth login` in a terminal, then check \
             again."
                .into(),
            Some("https://cli.github.com/manual/gh_auth_login"),
        )
    }

    pub fn network_unavailable() -> Self {
        Self::new(
            GithubPrerequisite::NetworkUnavailable,
            "GitHub could not be reached. Check your network connection, then check again. \
             Nothing is concluded about your pull requests until GitHub answers."
                .into(),
            None,
        )
    }

    pub fn no_remote() -> Self {
        Self::new(
            GithubPrerequisite::NoRemote,
            "This repository has no `origin` remote, so there is nowhere to open a pull \
             request. Tasks still run, commit and are reviewed locally; add a GitHub \
             repository as `origin` to use GitHub actions."
                .into(),
            None,
        )
    }

    pub fn non_github_remote() -> Self {
        Self::new(
            GithubPrerequisite::NonGithubRemote,
            "This repository's `origin` remote is not on github.com, and SlashIt can only \
             use GitHub actions with GitHub repositories. Local work is unaffected."
                .into(),
            None,
        )
    }

    pub fn command_failed(detail: &str) -> Self {
        let line = detail.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let line: String = line.chars().take(300).collect();
        let message = if line.is_empty() {
            "The GitHub CLI failed without saying why.".to_string()
        } else {
            format!("The GitHub CLI failed: {line}")
        };
        Self::new(GithubPrerequisite::CommandFailed, message, None)
    }
}

/// Classify the exit of `gh auth status`.
pub fn classify_gh_auth(code: Option<i32>, stderr: &str, platform: Platform) -> GithubAvailability {
    let _ = platform;
    let lower = stderr.to_lowercase();
    let network = lower.contains("error connecting to")
        || lower.contains("could not resolve host")
        || lower.contains("no such host")
        || lower.contains("network is unreachable")
        || lower.contains("dial tcp")
        || lower.contains("i/o timeout")
        || lower.contains("connection refused")
        || lower.contains("tls handshake timeout");
    if code == Some(0) {
        return GithubAvailability::ready();
    }
    if network {
        return GithubAvailability::network_unavailable();
    }
    let unauth = code == Some(4)
        || lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("http 401")
        || lower.contains("bad credentials");
    if unauth {
        return GithubAvailability::gh_unauthenticated();
    }
    GithubAvailability::command_failed(stderr)
}

/// Classify the `origin` URL (`None` when there is no such remote).
pub fn classify_remote(origin: Option<&str>) -> GithubAvailability {
    match origin.map(str::trim) {
        None | Some("") => GithubAvailability::no_remote(),
        Some(url) if crate::commands::pr::is_github_remote(url) => GithubAvailability::ready(),
        Some(_) => GithubAvailability::non_github_remote(),
    }
}

/// Run `gh auth status` for github.com's active account and classify it. The
/// plain command spans every configured host and account, so an expired
/// enterprise credential would otherwise make github.com look unavailable.
pub async fn check_gh_status() -> GithubAvailability {
    let platform = Platform::current();
    match tokio::process::Command::new("gh")
        .args(["auth", "status", "--hostname", "github.com", "--active"])
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
    {
        Ok(out) => {
            // `gh auth status` writes its report to stderr on failure and
            // stdout on success; either may carry the cause.
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            );
            classify_gh_auth(out.status.code(), &text, platform)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => GithubAvailability::gh_missing(platform),
        Err(e) => GithubAvailability::command_failed(&e.to_string()),
    }
}

/// Read the `origin` URL of `repo_path`, or classify why it cannot be read.
async fn origin_of(repo_path: &str) -> Result<Option<String>, GithubAvailability> {
    origin_of_with("git", repo_path).await
}

/// [`origin_of`] with the Git executable named, so a missing one is testable.
async fn origin_of_with(git: &str, repo_path: &str) -> Result<Option<String>, GithubAvailability> {
    // A moved or deleted repository path makes the spawn fail with NotFound
    // exactly as a missing executable does; check the path first.
    if !std::path::Path::new(repo_path).is_dir() {
        return Err(GithubAvailability::command_failed(&format!(
            "the repository folder {repo_path} does not exist or is not a directory"
        )));
    }
    match tokio::process::Command::new(git)
        .args(["remote", "get-url", "origin"])
        .current_dir(repo_path)
        // The stderr text is parsed below; pin it to English for this
        // invocation only (the user's own locale is untouched).
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
    {
        Ok(out) => classify_origin_output(out.status.code(), &out.stdout, &out.stderr),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(GithubAvailability::git_missing(Platform::current()))
        }
        Err(e) => Err(GithubAvailability::command_failed(&e.to_string())),
    }
}

/// Classify the exit of `git remote get-url origin`. Only an established
/// absence of `origin` (exit 2, "No such remote") is `Ok(None)`; any other
/// failure, such as exit 128 for a missing `.git`, stays its own failure.
fn classify_origin_output(
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Option<String>, GithubAvailability> {
    if code == Some(0) {
        return Ok(Some(String::from_utf8_lossy(stdout).trim().to_string()));
    }
    let err = String::from_utf8_lossy(stderr);
    if code == Some(2) && err.to_lowercase().contains("no such remote") {
        return Ok(None);
    }
    Err(GithubAvailability::command_failed(&format!(
        "git could not read the repository's remote: {}",
        err.trim()
    )))
}

/// Full check for one repository (when given) and the CLI.
pub async fn check(repo_path: Option<&str>) -> GithubAvailability {
    if let Some(path) = repo_path {
        match origin_of(path).await {
            Err(unavailable) => return unavailable,
            Ok(origin) => {
                let remote = classify_remote(origin.as_deref());
                if !remote.is_ready() {
                    return remote;
                }
            }
        }
    }
    check_gh_status().await
}

/// Re-verify GitHub's prerequisites; the user's recheck action.
#[tauri::command]
pub async fn check_github_availability(repo_path: Option<String>) -> Result<GithubAvailability, String> {
    Ok(check(repo_path.as_deref()).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_git_executable_is_classified_not_read_as_no_remote() {
        let err = origin_of_with("slashit-no-such-git-executable", ".").await.unwrap_err();
        assert_eq!(err.state, GithubPrerequisite::GitMissing);
        assert_eq!(err.help_url.as_deref(), Some(GIT_INSTALL_URL));
    }

    #[tokio::test]
    async fn a_repository_without_origin_is_no_remote_and_git_is_not_missing() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target").join(format!("slashit-avail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let init = std::process::Command::new("git").arg("init").arg("-q").arg(&dir).status();
        if init.map(|s| s.success()).unwrap_or(false) {
            let origin = origin_of(dir.to_str().unwrap()).await.unwrap();
            assert_eq!(classify_remote(origin.as_deref()).state, GithubPrerequisite::NoRemote);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_localized_git_still_reports_no_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git").arg("init").arg("-q").arg(tmp.path()).status();
        if !init.map(|s| s.success()).unwrap_or(false) {
            return;
        }
        let saved: Vec<_> = ["LC_ALL", "LANGUAGE"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        // Safety: only this test touches these two variables.
        unsafe {
            std::env::set_var("LC_ALL", "pt_BR.UTF-8");
            std::env::set_var("LANGUAGE", "pt_BR.UTF-8");
        }
        let origin = origin_of(tmp.path().to_str().unwrap()).await;
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(classify_remote(origin.unwrap().as_deref()).state, GithubPrerequisite::NoRemote);
    }

    #[test]
    fn only_an_established_missing_origin_is_no_remote() {
        let missing = classify_origin_output(Some(2), b"", b"error: No such remote 'origin'\n");
        assert_eq!(missing.unwrap(), None);
        let lost = classify_origin_output(Some(128), b"", b"fatal: not a git repository\n").unwrap_err();
        assert_eq!(lost.state, GithubPrerequisite::CommandFailed);
        assert!(lost.message.contains("not a git repository"));
        assert_eq!(
            classify_origin_output(Some(0), b"git@github.com:o/r.git\n", b"").unwrap().as_deref(),
            Some("git@github.com:o/r.git")
        );
    }

    #[tokio::test]
    async fn a_missing_repository_path_is_not_a_missing_git() {
        let err = origin_of_with("git", "/nonexistent/slashit-moved-repository").await.unwrap_err();
        assert_eq!(err.state, GithubPrerequisite::CommandFailed);
        assert!(err.message.contains("does not exist"));
    }

    #[tokio::test]
    async fn a_folder_that_is_not_a_repository_is_not_no_remote() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        // Skip when the temp folder sits inside a repository.
        let probe = std::process::Command::new("git").args(["rev-parse", "--git-dir"]).current_dir(tmp.path()).output();
        if matches!(probe, Ok(o) if !o.status.success()) {
            let err = origin_of(tmp.path().to_str().unwrap()).await.unwrap_err();
            assert_eq!(err.state, GithubPrerequisite::CommandFailed);
        }
    }

    const ALL: [Platform; 4] = [Platform::Linux, Platform::MacOs, Platform::Windows, Platform::Other];

    #[test]
    fn gh_absent_is_missing_with_portable_guidance() {
        for p in ALL {
            let a = GithubAvailability::gh_missing(p);
            assert_eq!(a.state, GithubPrerequisite::GhMissing);
            assert_eq!(a.help_url.as_deref(), Some(GH_INSTALL_URL));
            assert!(a.message.contains(GH_INSTALL_URL));
            assert!(!a.message.contains("pacman"), "{}", a.message);
        }
        assert!(GithubAvailability::gh_missing(Platform::MacOs).message.contains("brew"));
        assert!(GithubAvailability::gh_missing(Platform::Windows).message.contains("winget"));
    }

    #[test]
    fn unauthenticated_gh_is_told_apart() {
        for (code, err) in [(Some(1), "You are not logged into any GitHub hosts. Run gh auth login"), (Some(4), "")] {
            let a = classify_gh_auth(code, err, Platform::Linux);
            assert_eq!(a.state, GithubPrerequisite::GhUnauthenticated);
            assert!(a.message.contains("gh auth login"));
        }
    }

    #[test]
    fn authenticated_gh_is_ready() {
        assert!(classify_gh_auth(Some(0), "Logged in to github.com", Platform::Linux).is_ready());
    }

    #[test]
    fn network_failure_is_not_auth_or_success() {
        let a = classify_gh_auth(Some(1), "error connecting to api.github.com", Platform::Linux);
        assert_eq!(a.state, GithubPrerequisite::NetworkUnavailable);
        assert!(!a.is_ready());
    }

    #[test]
    fn other_failure_keeps_its_cause() {
        let a = classify_gh_auth(Some(1), "\nsomething odd\nmore", Platform::Linux);
        assert_eq!(a.state, GithubPrerequisite::CommandFailed);
        assert!(a.message.contains("something odd"));
    }

    #[test]
    fn remotes_are_classified() {
        assert_eq!(classify_remote(None).state, GithubPrerequisite::NoRemote);
        assert_eq!(classify_remote(Some("  ")).state, GithubPrerequisite::NoRemote);
        assert_eq!(
            classify_remote(Some("https://gitlab.com/o/r.git")).state,
            GithubPrerequisite::NonGithubRemote
        );
        assert_eq!(classify_remote(Some("/srv/git/r.git")).state, GithubPrerequisite::NonGithubRemote);
        assert!(classify_remote(Some("git@github.com:o/r.git")).is_ready());
    }

    #[test]
    fn missing_git_is_its_own_state() {
        for p in ALL {
            let a = GithubAvailability::git_missing(p);
            assert_eq!(a.state, GithubPrerequisite::GitMissing);
            assert!(a.message.contains(GIT_INSTALL_URL));
            assert!(!a.message.contains("pacman"));
        }
    }

    #[test]
    fn every_state_has_distinct_guidance() {
        let all = [
            GithubAvailability::git_missing(Platform::Linux),
            GithubAvailability::gh_missing(Platform::Linux),
            GithubAvailability::gh_unauthenticated(),
            GithubAvailability::network_unavailable(),
            GithubAvailability::no_remote(),
            GithubAvailability::non_github_remote(),
            GithubAvailability::command_failed("x"),
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a.state, b.state);
                assert_ne!(a.message, b.message);
            }
        }
    }

    #[tokio::test]
    async fn repository_without_remote_is_not_a_gh_problem() {
        let tmp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let dir = tmp.path();
        let ok = std::process::Command::new("git").arg("init").arg("-q").current_dir(&dir).status();
        if matches!(ok, Ok(s) if s.success()) {
            let a = check(dir.to_str()).await;
            assert_eq!(a.state, GithubPrerequisite::NoRemote);
        }
    }
}
