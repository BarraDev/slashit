// SPDX-License-Identifier: MPL-2.0
//! Single authoritative source for every persistent, runtime and worktree path.
//!
//! No other module may build a state path by hand. The reason is concrete: an
//! empty `.slashit/` directory used to be created inside every registered
//! workspace root by `WorkspaceRegistry::upsert`, because path construction was
//! scattered and nobody owned the question "where does this belong?". Routing
//! every path through [`AppPaths`] makes that class of mistake reviewable.
//!
//! # State classification
//!
//! Only one of these categories may ever live inside a user's project:
//!
//! | Category | Example | Relocatable |
//! |---|---|---|
//! | Shareable project state | kanban tasks, roadmap features | yes — [`StateLocation`] |
//! | Machine-local state | PTY scrollback, window layout | no — always `data_dir` |
//! | Runtime | daemon socket, PID file | no — always `runtime_dir` |
//! | Logs | agent transcripts, PR helper logs | no — always `data_dir` |
//! | Cache | derived/regenerable data | no — always `cache_dir` |
//! | Secrets | `AgentConfig::api_key`, daemon tokens | no — always `config_dir`, mode 0600 |
//!
//! Secrets are called out explicitly because `config.toml` already carries
//! `AgentConfig::api_key` (see `domain/project.rs`). That file must never become
//! relocatable into a project directory, where it would land in a user's git
//! history.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

/// Application identifiers used to derive OS directories.
///
/// These are deliberately frozen. `ProjectDirs::from("com", "barradev",
/// "slashit-app")` produces `~/.config/slashit-app` on Linux; changing the third
/// component would orphan every existing user's tasks and projects. The GUI
/// binary is renamed to `slashit-ui` separately — the *binary* name and the
/// *application data* name are independent, and only the former changes.
pub const QUALIFIER: &str = "com";
pub const ORGANIZATION: &str = "barradev";
pub const APPLICATION: &str = "slashit-app";

/// Directory name used when project state is stored inside the project.
pub const IN_PROJECT_DIR: &str = ".slashit";

/// Marker file written into a state directory so we can recognise ours.
///
/// Its presence is what makes an `.slashit/` directory "valid" for
/// [`StateLocation::Auto`], and what makes deleting a legacy empty directory
/// safe: we only ever remove a directory we can prove is empty.
pub const STATE_MARKER: &str = ".slashit-state.toml";

/// Where a project's *shareable* state is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateLocation {
    /// Outside the project, under the OS data directory. Keeps repositories
    /// pristine. Default for new projects.
    #[default]
    External,
    /// Inside the project at `<root>/.slashit/`. Opt-in, for teams who want the
    /// board committed to version control.
    InProject,
    /// `InProject` when a valid `.slashit/` already exists, else `External`.
    Auto,
}

impl StateLocation {
    /// `Auto`, as a function so it can be a `#[serde(default = ...)]`.
    ///
    /// Used by `Project::state_location` so that projects written before the
    /// field existed adopt whatever state directory they already have instead
    /// of jumping to the `External` default.
    pub fn auto() -> Self {
        Self::Auto
    }

    /// Resolve `Auto` against the filesystem. `External` and `InProject` are
    /// returned unchanged.
    pub fn resolve(self, project_root: &Path) -> ResolvedLocation {
        match self {
            Self::External => ResolvedLocation::External,
            Self::InProject => ResolvedLocation::InProject,
            Self::Auto => {
                if is_valid_in_project_dir(&project_root.join(IN_PROJECT_DIR)) {
                    ResolvedLocation::InProject
                } else {
                    ResolvedLocation::External
                }
            }
        }
    }
}

/// A [`StateLocation`] with `Auto` already resolved to a concrete choice.
///
/// Serializable because the settings UI shows the user where their state
/// *actually* is, which for `Auto` is only knowable after resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedLocation {
    External,
    InProject,
}

/// The `[worktree] placement` setting.
///
/// Every Task Checkout SlashIt creates is placed under its own external
/// root with `git worktree add`, whichever of these the configuration says;
/// the setting no longer chooses anything. It is kept, with both spellings,
/// so that every configuration file already on disk still parses: a
/// variant that stopped existing would fail the strict read of the whole
/// file, and the lenient recovery that follows keeps only what it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreePlacement {
    /// The spelling earlier versions wrote by default, when it meant
    /// "delegate to Worktrunk (`wt`) when it is installed". It now means
    /// the same as [`Self::Managed`]. An earlier version reading it again
    /// would delegate again; see the changelog.
    Auto,
    /// Place worktrees under SlashIt's own external root, using plain
    /// `git worktree add` with an explicit path. Written by default.
    #[default]
    Managed,
}

/// True when `dir` looks like a state directory SlashIt owns.
///
/// A directory counts as valid when it carries our marker file, or when it is
/// non-empty (a pre-marker directory from an earlier version). An empty
/// directory is explicitly *not* valid — that is the dead artefact this
/// architecture removes.
pub fn is_valid_in_project_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if dir.join(STATE_MARKER).is_file() {
        return true;
    }
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => false,
    }
}

/// A stable, collision-resistant identifier for a project directory.
///
/// Format: `<sanitised-directory-name>-<first 8 hex of sha256(absolute path)>`.
///
/// The hash is taken over the path, not over a git remote, on purpose:
///
/// - a fork and its upstream share a remote-derived key but are different
///   checkouts, so a remote-derived key would make them collide;
/// - repositories with no remote at all still need a key;
/// - two checkouts of the same repository (`app` and `app-review`) must not
///   share worktrees or task state.
///
/// The trade-off is that moving a project directory changes its key. That is
/// handled explicitly by [`ProjectKey::for_path`]'s caller: the workspace
/// registry stores the key alongside the path, so a moved project keeps its old
/// key until the user migrates it. Deriving a fresh key on every load would
/// silently orphan state instead.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectKey(String);

impl ProjectKey {
    /// Derive a key from a project root path.
    ///
    /// Canonicalises when possible. When canonicalisation fails — the directory
    /// does not exist yet, or is behind a broken symlink, or permissions deny
    /// the lookup — falls back to lexical absolutisation so the key stays
    /// deterministic instead of erroring. Both branches are recorded in
    /// [`KeyDerivation::canonicalized`] so callers can warn.
    pub fn for_path(root: &Path) -> KeyDerivation {
        let (path, canonicalized) = match root.canonicalize() {
            Ok(p) => (p, true),
            Err(_) => (absolutize(root), false),
        };

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let name = sanitize_component(&name, "project");

        let digest = Sha256::digest(path_bytes(&path));
        let hash = hex::encode(&digest[..4]);

        KeyDerivation {
            key: ProjectKey(format!("{name}-{hash}")),
            canonical_path: path,
            canonicalized,
        }
    }

    /// Reconstruct a key that was previously persisted.
    pub fn from_stored(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProjectKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Result of deriving a [`ProjectKey`], including whether the path resolved.
#[derive(Debug, Clone)]
pub struct KeyDerivation {
    pub key: ProjectKey,
    pub canonical_path: PathBuf,
    /// `false` when the path could not be canonicalised (missing directory,
    /// permission error). The key is still deterministic, but it is derived
    /// from a lexical path and may differ from the key the same directory gets
    /// once it exists.
    pub canonicalized: bool,
}

/// Every root directory SlashIt uses, resolved once at startup.
#[derive(Debug, Clone)]
pub struct AppPaths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    runtime_dir: PathBuf,
}

impl AppPaths {
    /// Resolve OS directories and create the ones we always need.
    pub fn new() -> io::Result<Self> {
        let dirs = directories::ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
            .ok_or_else(|| io::Error::other("could not determine OS project directories"))?;

        let paths = Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_dir().to_path_buf(),
            cache_dir: dirs.cache_dir().to_path_buf(),
            // Deliberately not `dirs.runtime_dir()`. That returns `None` on
            // macOS and Windows, so its fallback — a fixed `<tmp>/slashit` —
            // was the *normal* path there rather than an edge case, and it was
            // wrong twice over. The socket is bound by `slashit_ipc`, which
            // resolves this directory its own way, so `socket_path()` and
            // `pid_file()` described a directory nothing had ever listened in;
            // and an unqualified name in world-writable `/tmp` can be
            // pre-created by another local user. One resolver, in the crate
            // that does the binding, is the only way the two cannot drift.
            runtime_dir: slashit_ipc::endpoint::runtime_dir(),
        };
        paths.ensure_base_dirs()?;
        Ok(paths)
    }

    /// Build with explicit roots. Used by tests to stay inside a tempdir.
    pub fn with_roots(
        config_dir: PathBuf,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        runtime_dir: PathBuf,
    ) -> Self {
        Self {
            config_dir,
            data_dir,
            cache_dir,
            runtime_dir,
        }
    }

    fn ensure_base_dirs(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.data_dir)?;
        Ok(())
    }

    // --- Roots -------------------------------------------------------------

    /// Global configuration. Holds `config.toml`, which contains
    /// `AgentConfig::api_key` — never relocate this into a project.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Machine-local data: external project state, worktrees, PTY scrollback, logs.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Runtime files: daemon socket and PID file. Never inside a project, and
    /// never inside `data_dir` — these must not survive a reboot.
    ///
    /// Resolved by [`slashit_ipc::endpoint::runtime_dir`], which is also what
    /// the IPC server binds against, so the two cannot disagree.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    // --- Global files ------------------------------------------------------

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn workspaces_file(&self) -> PathBuf {
        self.config_dir.join("workspaces.toml")
    }

    /// The SlashIt-managed root of one Workspace: the effective root when the
    /// Workspace has no custom folder. Application-owned, so it never lands in
    /// a Project's repository.
    pub fn workspace_managed_root(&self, workspace_id: Uuid) -> PathBuf {
        self.data_dir.join("workspaces").join(workspace_id.to_string())
    }

    /// Daemon credentials. Separate from `config.toml` so it can be locked to
    /// 0600 independently and excluded from any future config export.
    pub fn credentials_file(&self) -> PathBuf {
        self.config_dir.join("credentials.toml")
    }

    pub fn feature_flags_file(&self) -> PathBuf {
        self.config_dir.join("features.toml")
    }

    /// The update channel the person chose (`config::updates`).
    pub fn update_preferences_file(&self) -> PathBuf {
        self.config_dir.join("updates.toml")
    }

    /// IPC listener configuration: which transports are enabled and, for TCP,
    /// where to bind. Separate from `config.toml` so the CLI can read it
    /// without loading the whole desktop configuration model.
    ///
    /// Configuration, not runtime state: it is written by the user and must
    /// survive a reboot, unlike the socket and PID file it describes.
    pub fn ipc_config_file(&self) -> PathBuf {
        self.config_dir.join("ipc.toml")
    }

    // --- Runtime -----------------------------------------------------------

    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("slashit.sock")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.runtime_dir.join("slashitd.pid")
    }

    pub fn ensure_runtime_dir(&self) -> io::Result<&Path> {
        std::fs::create_dir_all(&self.runtime_dir)?;
        Ok(&self.runtime_dir)
    }

    // --- Logs --------------------------------------------------------------

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn pr_helper_logs_dir(&self) -> PathBuf {
        self.data_dir.join("pr-helper-logs")
    }

    /// Durable Project Conversation documents and their primary references.
    /// Conversation documents are keyed by their own identity; the small
    /// per-Project pointer permits one primary Conversation today without
    /// making additional Conversations impossible later.
    pub fn conversations_dir(&self) -> PathBuf {
        self.data_dir.join("conversations")
    }

    pub fn primary_conversation_file(&self, project_id: Uuid) -> PathBuf {
        self.conversations_dir().join(format!("{project_id}.primary"))
    }

    /// The composer draft of a Project. The name carries no `.json` suffix on
    /// purpose: the strict Conversation scan treats every `*.json` as a document.
    pub fn conversation_draft_file(&self, project_id: Uuid) -> PathBuf {
        self.conversations_dir().join(format!("{project_id}.draft"))
    }

    /// The async-safety review record of a Task. It is not part of the Task
    /// board, so a build without this feature still reads the board.
    pub fn review_record_file(&self, task_id: Uuid) -> PathBuf {
        self.data_dir.join("review-records").join(format!("{task_id}.json"))
    }

    /// Where a review record left behind by an earlier Task with `task_id` is
    /// set aside. `aside_id` keeps one set-aside record from replacing another.
    pub fn orphaned_review_record_file(&self, task_id: Uuid, aside_id: Uuid) -> PathBuf {
        self.review_record_file(task_id)
            .with_extension(format!("{aside_id}.orphaned"))
    }

    /// Durable recovery records for Project deletions whose Conversation
    /// cleanup may not have completed before process exit.
    pub fn pending_project_conversation_deletion_file(&self, project_id: Uuid) -> PathBuf {
        self.conversations_dir().join(format!("{project_id}.delete-pending"))
    }

    /// Durable recovery records for Project deletions whose Task-record
    /// cleanup may not have completed before process exit.
    ///
    /// The records live beside `config.toml` rather than beside the Task
    /// files: a cleanup that failed because the Task directory refused a
    /// deletion must still have been able to record the retry, and the fixed
    /// listing here finds every record however the file it names was routed.
    pub fn pending_project_tasks_deletion_file(&self, project_id: Uuid) -> PathBuf {
        self.config_dir.join(format!("{project_id}.tasks-delete-pending"))
    }

    /// Recovery record for an import of a Project from a bundle. It is written
    /// before the Project is committed and removed once the import is settled.
    /// Beside `config.toml` for the same reason as the deletion records.
    pub fn pending_project_import_file(&self, project_id: Uuid) -> PathBuf {
        self.config_dir.join(format!("{project_id}.import-pending"))
    }

    /// Durable holds for managed executions whose resource is still unresolved.
    pub fn resource_recovery_file(&self, hold_id: Uuid) -> PathBuf {
        self.config_dir.join(format!("resource-hold-{hold_id}.json"))
    }

    pub fn conversation_file(&self, conversation_id: Uuid) -> PathBuf {
        self.conversations_dir().join(format!("{conversation_id}.json"))
    }

    // --- Machine-local files -----------------------------------------------

    /// Terminal session metadata. Machine-local, so always under `data_dir`.
    pub fn terminal_sessions_file(&self) -> PathBuf {
        self.data_dir.join("terminal_sessions.toml")
    }

    /// Pre-`AppPaths` task location: one `<project-uuid>.toml` per project, all
    /// of them under a single global directory. Still read, and still written
    /// for projects that cannot be routed to a state directory of their own.
    pub fn legacy_tasks_dir(&self) -> PathBuf {
        self.config_dir.join("tasks")
    }

    // --- Project state -----------------------------------------------------

    /// Parent of every project's external state root.
    pub fn external_projects_dir(&self) -> PathBuf {
        self.data_dir.join("projects")
    }

    /// External root for one project's shareable state.
    pub fn external_project_state(&self, key: &ProjectKey) -> PathBuf {
        self.external_projects_dir().join(key.as_str())
    }

    /// In-project root for one project's shareable state.
    pub fn in_project_state(project_root: &Path) -> PathBuf {
        project_root.join(IN_PROJECT_DIR)
    }

    /// Resolve where a project's shareable state lives right now.
    ///
    /// The repository-derived key groups state by checkout, while the project
    /// id keeps independent boards for multiple projects attached to that same
    /// checkout from overwriting or deleting each other.
    pub fn project_state_dir(
        &self,
        key: &ProjectKey,
        project_id: Uuid,
        project_root: &Path,
        location: StateLocation,
    ) -> PathBuf {
        let root = match location.resolve(project_root) {
            ResolvedLocation::External => self.external_project_state(key),
            ResolvedLocation::InProject => Self::in_project_state(project_root),
        };
        root.join(project_id.to_string())
    }

    // --- Worktrees ---------------------------------------------------------

    /// Parent of every project's worktree root. SlashIt creates every Task
    /// Checkout it places itself somewhere below this directory.
    pub fn worktrees_dir(&self) -> PathBuf {
        self.data_dir.join("worktrees")
    }

    /// Root for all SlashIt-managed worktrees of one project.
    ///
    /// Keyed by [`ProjectKey`], so two repositories that merely share a
    /// directory name cannot collide.
    pub fn worktrees_root(&self, key: &ProjectKey) -> PathBuf {
        self.worktrees_dir().join(key.as_str())
    }

    /// Full path for one worktree.
    pub fn worktree_path(&self, key: &ProjectKey, branch: &str) -> PathBuf {
        self.worktrees_root(key).join(worktree_dir_name(branch))
    }
}

/// Directory name for a branch's worktree.
///
/// Branch names may contain `/`, which cannot appear in a single directory
/// component. Sanitising alone would make `feat/login` and `feat-login` collide,
/// so whenever sanitisation actually changes the name we append a short hash of
/// the *original* branch. Names that need no sanitisation stay readable and
/// stable.
pub fn worktree_dir_name(branch: &str) -> String {
    let sanitized = sanitize_component(branch, "branch");
    if sanitized == branch {
        return sanitized;
    }
    let digest = Sha256::digest(branch.as_bytes());
    format!("{sanitized}-{}", hex::encode(&digest[..3]))
}

/// Reduce an arbitrary string to a safe single path component.
///
/// Keeps `A-Za-z0-9._-`, replaces every other byte with `-`, collapses runs,
/// trims leading/trailing separators and dots, caps length, and rejects the
/// reserved names `.` and `..`. Returns `fallback` when nothing survives.
pub fn sanitize_component(input: &str, fallback: &str) -> String {
    const MAX: usize = 64;

    let mut out = String::with_capacity(input.len().min(MAX));
    let mut last_dash = false;
    for ch in input.chars() {
        let keep = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if keep {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }

    let trimmed = out.trim_matches(['-', '.']);
    let mut result: String = trimmed.chars().take(MAX).collect();
    let result_trimmed = result.trim_end_matches(['-', '.']);
    if result_trimmed.len() != result.len() {
        result = result_trimmed.to_string();
    }

    if result.is_empty() || result == "." || result == ".." {
        return fallback.to_string();
    }
    result
}

/// Make a path absolute without touching the filesystem.
///
/// Used when `canonicalize` fails. Resolves `.` and `..` lexically; a `..` that
/// would escape the root is dropped, matching `Path::components` semantics.
fn absolutize(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };

    let mut out = base;
    for component in path.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(Component::RootDir.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Bytes to hash for a path.
///
/// On Unix the raw OS bytes are used so that two distinct non-UTF-8 paths
/// cannot collide through lossy conversion. Other platforms fall back to the
/// lossy string, which is deterministic there because Windows paths are
/// UTF-16 and convert without loss in practice.
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

/// Serializes any test in this crate's unit-test binary that mutates a real
/// process environment variable a resolver reads — `XDG_RUNTIME_DIR` here, and
/// feature-flag environment variables in [`crate::config::features`]. Scoped
/// to the whole process environment rather than to one variable, because
/// concurrent `setenv`, and `setenv` concurrent with `getenv`, are undefined
/// behavior in the platform C library regardless of which variable each side
/// touches — `cargo test` runs every test in this binary as parallel threads
/// of one process, so a lock scoped to a single variable in a single module
/// does not protect a different variable mutated, unlocked, in another.
///
/// Async-aware because one holder — `commands::features`'s override test —
/// has to keep the environment pinned across an `.await`, and a
/// `std::sync::MutexGuard` may not be held across one. Synchronous holders
/// take it with `blocking_lock()`; they are plain `#[test]` functions with no
/// runtime on the thread, so that cannot deadlock.
#[cfg(test)]
pub(crate) use crate::test_helpers::PATH_LOCK as ENV_LOCK;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths_in(tmp: &TempDir) -> AppPaths {
        let root = tmp.path();
        AppPaths::with_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("runtime"),
        )
    }

    /// Evaluate `f` with `XDG_RUNTIME_DIR` set to `value`, then restore it.
    ///
    /// Assertions belong to the caller, not to `f`: a panic inside the closure
    /// would skip the restore and leak the override into every later test.
    /// Held under [`super::ENV_LOCK`], shared with every other test in this
    /// binary that mutates real process environment variables.
    fn with_xdg_runtime_dir<T>(value: &str, f: impl FnOnce() -> T) -> T {
        let _guard = super::ENV_LOCK.blocking_lock();
        let previous = std::env::var("XDG_RUNTIME_DIR").ok();
        // SAFETY: the guard above makes this the only thread touching the
        // variable, and it is restored before the guard drops.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", value) };

        let out = f();

        match previous {
            // SAFETY: as above.
            Some(v) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", v) },
            None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
        }
        out
    }

    #[test]
    fn runtime_dir_is_the_one_the_ipc_crate_resolves() {
        // `socket_path()` and `pid_file()` are diagnostics about a socket this
        // process does not bind: `slashit_ipc` does. Deriving the directory
        // twice let them describe a path nothing ever listened in.
        let tmp = TempDir::new().unwrap();
        let xdg = tmp.path().join("xdg-runtime");
        std::fs::create_dir_all(&xdg).unwrap();

        let (ours, theirs) = with_xdg_runtime_dir(&xdg.to_string_lossy(), || {
            (
                AppPaths::new().unwrap().runtime_dir().to_path_buf(),
                slashit_ipc::endpoint::runtime_dir(),
            )
        });
        assert_eq!(ours, theirs, "with XDG_RUNTIME_DIR set");

        // An unset variable is the shape macOS and Windows always have, so this
        // branch is the normal one on two of three platforms.
        let (ours, theirs) = with_xdg_runtime_dir("", || {
            (
                AppPaths::new().unwrap().runtime_dir().to_path_buf(),
                slashit_ipc::endpoint::runtime_dir(),
            )
        });
        assert_eq!(ours, theirs, "with XDG_RUNTIME_DIR absent");
    }

    #[test]
    fn the_runtime_temp_fallback_is_qualified_per_user() {
        // The temp directory is world-writable and shared between accounts, so
        // a fixed name there can be pre-created by another local user, who then
        // owns the directory our socket is bound in.
        let dir =
            with_xdg_runtime_dir("", || AppPaths::new().unwrap().runtime_dir().to_path_buf());
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("slashit-") && name.len() > "slashit-".len(),
            "temp fallback must be qualified per user, got {name}"
        );
    }

    #[test]
    fn the_application_identity_matches_the_ipc_crate() {
        // Both crates derive per-user runtime paths from this name. Renaming it
        // on one side alone splits the runtime directory in two.
        assert_eq!(APPLICATION, slashit_ipc::APPLICATION);
    }

    #[test]
    fn ipc_configuration_is_configuration_not_runtime_state() {
        // It is written by the user and must survive a reboot, unlike the
        // socket and PID file it describes.
        let tmp = TempDir::new().unwrap();
        let p = paths_in(&tmp);
        assert!(p.ipc_config_file().starts_with(p.config_dir()));
        assert!(!p.ipc_config_file().starts_with(p.runtime_dir()));
    }

    #[test]
    fn project_key_is_stable_across_calls() {
        let tmp = TempDir::new().unwrap();
        let a = ProjectKey::for_path(tmp.path());
        let b = ProjectKey::for_path(tmp.path());
        assert_eq!(a.key, b.key);
        assert!(a.canonicalized);
    }

    #[test]
    fn project_key_differs_for_same_name_in_different_places() {
        let tmp = TempDir::new().unwrap();
        let one = tmp.path().join("a/myapp");
        let two = tmp.path().join("b/myapp");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();

        let ka = ProjectKey::for_path(&one).key;
        let kb = ProjectKey::for_path(&two).key;

        assert_ne!(ka, kb, "same directory name in different parents must differ");
        assert!(ka.as_str().starts_with("myapp-"));
        assert!(kb.as_str().starts_with("myapp-"));
    }

    #[test]
    fn project_key_falls_back_when_path_missing() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let d = ProjectKey::for_path(&missing);
        assert!(!d.canonicalized, "missing path cannot be canonicalized");
        assert!(d.key.as_str().starts_with("does-not-exist-"));
        // Still deterministic.
        assert_eq!(d.key, ProjectKey::for_path(&missing).key);
    }

    #[test]
    fn project_key_survives_relative_paths() {
        let d = ProjectKey::for_path(Path::new("./nonexistent-rel-dir"));
        assert!(!d.canonicalized);
        assert!(d.canonical_path.is_absolute());
    }

    #[test]
    fn sanitize_component_handles_hostile_input() {
        assert_eq!(sanitize_component("feat/login", "x"), "feat-login");
        assert_eq!(sanitize_component("../../etc/passwd", "x"), "etc-passwd");
        assert_eq!(sanitize_component("", "fallback"), "fallback");
        assert_eq!(sanitize_component("...", "fallback"), "fallback");
        assert_eq!(sanitize_component("..", "fallback"), "fallback");
        assert_eq!(sanitize_component("a b c", "x"), "a-b-c");
        assert_eq!(sanitize_component("ok-name_1.2", "x"), "ok-name_1.2");
        assert!(sanitize_component(&"z".repeat(200), "x").len() <= 64);
        // No component may contain a separator after sanitising.
        for probe in ["a/b", "a\\b", "a\0b", "..", "."] {
            let s = sanitize_component(probe, "fallback");
            assert!(!s.contains('/') && !s.contains('\\') && !s.contains('\0'));
            assert!(s != "." && s != "..");
        }
    }

    #[test]
    fn worktree_dir_name_avoids_collisions() {
        // Distinct branches that sanitise to the same string must not collide.
        let a = worktree_dir_name("feat/login");
        let b = worktree_dir_name("feat-login");
        assert_ne!(a, b);
        // A name needing no sanitisation stays readable.
        assert_eq!(b, "feat-login");
        assert!(a.starts_with("feat-login-"));
    }

    #[test]
    fn worktree_paths_do_not_collide_between_same_named_repos() {
        let tmp = TempDir::new().unwrap();
        let p = paths_in(&tmp);
        let one = tmp.path().join("a/myapp");
        let two = tmp.path().join("b/myapp");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();

        let k1 = ProjectKey::for_path(&one).key;
        let k2 = ProjectKey::for_path(&two).key;
        assert_ne!(p.worktree_path(&k1, "main"), p.worktree_path(&k2, "main"));
    }

    #[test]
    fn worktrees_live_outside_the_project() {
        let tmp = TempDir::new().unwrap();
        let p = paths_in(&tmp);
        let project = tmp.path().join("repo");
        std::fs::create_dir_all(&project).unwrap();
        let key = ProjectKey::for_path(&project).key;

        let wt = p.worktree_path(&key, "task-1");
        assert!(!wt.starts_with(&project), "worktree must not be inside the repo");
        assert!(wt.starts_with(p.data_dir()));
    }

    #[test]
    fn auto_resolves_to_external_for_a_clean_project() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("clean");
        std::fs::create_dir_all(&project).unwrap();
        assert_eq!(
            StateLocation::Auto.resolve(&project),
            ResolvedLocation::External
        );
    }

    #[test]
    fn auto_ignores_an_empty_legacy_dir() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("legacy");
        std::fs::create_dir_all(project.join(IN_PROJECT_DIR)).unwrap();
        // An empty .slashit/ is the dead artefact — it must not opt the project in.
        assert_eq!(
            StateLocation::Auto.resolve(&project),
            ResolvedLocation::External
        );
    }

    #[test]
    fn auto_honours_a_populated_dir() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("adopted");
        let state = project.join(IN_PROJECT_DIR);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(STATE_MARKER), "version = 1\n").unwrap();
        assert_eq!(
            StateLocation::Auto.resolve(&project),
            ResolvedLocation::InProject
        );
    }

    /// Pins what lets a migrated directory be found again when writing its
    /// marker failed: validity needs the marker or any entry, not the marker.
    #[test]
    fn auto_honours_a_populated_dir_without_a_marker() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("adopted");
        let state = project.join(IN_PROJECT_DIR);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("roadmap.toml"), "x = 1\n").unwrap();
        assert!(!state.join(STATE_MARKER).exists());
        assert_eq!(
            StateLocation::Auto.resolve(&project),
            ResolvedLocation::InProject
        );
    }

    #[test]
    fn explicit_locations_ignore_the_filesystem() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        assert_eq!(
            StateLocation::External.resolve(&project),
            ResolvedLocation::External
        );
        assert_eq!(
            StateLocation::InProject.resolve(&project),
            ResolvedLocation::InProject
        );
    }

    #[test]
    fn project_state_dirs_do_not_collide_for_one_repository() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_in(&tmp);
        let repository = tmp.path().join("repo");
        std::fs::create_dir_all(&repository).unwrap();
        let key = ProjectKey::for_path(&repository).key;
        let project_a = Uuid::new_v4();
        let project_b = Uuid::new_v4();

        for location in [StateLocation::External, StateLocation::InProject] {
            let a = paths.project_state_dir(&key, project_a, &repository, location);
            let b = paths.project_state_dir(&key, project_b, &repository, location);
            assert_ne!(a, b);
            assert_eq!(a.file_name().unwrap(), project_a.to_string().as_str());
            assert_eq!(b.file_name().unwrap(), project_b.to_string().as_str());
        }
    }

    #[test]
    fn secrets_and_runtime_never_land_in_a_project() {
        let tmp = TempDir::new().unwrap();
        let p = paths_in(&tmp);
        let project = tmp.path().join("repo");
        std::fs::create_dir_all(&project).unwrap();

        for path in [
            p.config_file(),
            p.credentials_file(),
            p.workspaces_file(),
            p.feature_flags_file(),
            p.ipc_config_file(),
            p.socket_path(),
            p.pid_file(),
            p.logs_dir(),
            p.pr_helper_logs_dir(),
            p.terminal_sessions_file(),
            p.legacy_tasks_dir(),
        ] {
            assert!(
                !path.starts_with(&project),
                "{} must never live inside a project",
                path.display()
            );
        }
    }

    #[test]
    fn state_location_serde_roundtrip() {
        for loc in [
            StateLocation::External,
            StateLocation::InProject,
            StateLocation::Auto,
        ] {
            let s = toml::to_string(&Wrap { location: loc }).unwrap();
            let back: Wrap = toml::from_str(&s).unwrap();
            assert_eq!(back.location, loc);
        }
        // Default must be External so new projects stay pristine.
        assert_eq!(StateLocation::default(), StateLocation::External);
        // And an absent field must deserialize to that default.
        let back: Wrap = toml::from_str("").unwrap();
        assert_eq!(back.location, StateLocation::External);
    }

    #[derive(Serialize, Deserialize)]
    struct Wrap {
        #[serde(default)]
        location: StateLocation,
    }
}
