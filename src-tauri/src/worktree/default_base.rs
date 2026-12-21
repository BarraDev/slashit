// SPDX-License-Identifier: MPL-2.0
//! The base an ordinary task branch starts from.
//!
//! A task needs a safe, explicit version-control base; a remote is optional.
//! The base is resolved once, before the branch exists, from local refs and
//! the project's own record only: nothing here fetches, runs `git remote
//! set-head --auto`, or asks GitHub. What is resolved is one branch `D` and
//! the exact commit it named, which is then where the task branch is created
//! and what the task records as its base. The primary checkout's `HEAD` is
//! never consulted: it is wherever the user happens to be, which may be a
//! feature branch or, in a JJ-colocated repository, a detached commit
//! holding work nobody pushed.
//!
//! The folder must first be a Git repository root, or a Jujutsu repository
//! colocated with Git (see [`super::vcs`]); anything else is refused saying
//! what to do.
//!
//! A project whose person chose its local base branch over any remote
//! (`ProjectBase::PreferredLocalBranch`) resolves to step 3 below and
//! nothing else: origin is not consulted, so adding, fetching or changing a
//! remote cannot move where its tasks start, and the guard in step 1 has
//! nothing to guard. Every other project goes through the steps in order:
//!
//! 1. `refs/remotes/origin/HEAD`, read as the exact ref, when it is a
//!    symbolic ref that resolves to `refs/remotes/origin/<D>` and that ref
//!    names a commit the repository has. This is what `git clone` records,
//!    and what `git remote set-head origin` records later. Git reports where
//!    a chain of symbolic refs ends, so one that reaches
//!    `refs/remotes/origin/<D>` through another symbolic ref resolves to
//!    `<D>`, that final branch of origin's; one that ends anywhere else is
//!    refused. A remote-backed repository therefore behaves exactly as it
//!    did before projects had a local base: origin's default branch wins
//!    whenever it can be read.
//! 2. When that ref is missing, dangling or not symbolic, and the repository
//!    is also a JJ repository (`<repo>/.jj`), JJ's `trunk()` alias, but only
//!    when it is exactly `<D>@origin` and `refs/remotes/origin/<D>` resolves
//!    as above. Anything else it can be -- the built-in default expression,
//!    another remote, a revset -- is not a branch SlashIt can name. `jj` not
//!    being installed is the same as this step not answering.
//! 3. The project's local base branch (`domain::ProjectBase`), when it has
//!    one: the commit `refs/heads/<D>` names now. It was captured when the
//!    project was registered or initialized, or chosen explicitly, so
//!    switching the primary checkout to another branch does not move it. A
//!    base branch that is gone or unusable is refused, not skipped.
//! 4. Otherwise the task is refused with a message saying what to do. A
//!    remote not called `origin` is never read as a remote default branch.
//!
//! Step 1 has one exception: a repository where SlashIt has integrated work
//! into local branch `D` (it records a marker ref, see
//! `integration::marker_ref`) is not started from `origin/D` while local `D`
//! has commits `origin/D` lacks. Adding or fetching a remote later therefore
//! never silently swaps in a line without that work; the task is refused
//! with what to do.
//!
//! A malformed `refs/remotes/origin/HEAD` (pointing outside `origin`, or at a
//! ref no branch can start from) is refused at step 1 even when the project
//! has a local base: it is a repository setup that needs fixing, not an
//! absent remote.
//!
//! # The latest remote base
//!
//! Everything above reads refs as they are. A project whose policy is
//! `domain::BaseSync::FetchRemote` starts each new Task Checkout from the
//! latest remote base instead ([`resolve_new_task_base`]): origin's default
//! branch `D`, named by `refs/remotes/origin/HEAD` or JJ's `trunk()` exactly
//! as in steps 1 and 2 (it may not have been fetched yet), is fetched
//! explicitly into `refs/remotes/origin/<D>` and only that ref, and the task
//! starts at the origin commit the ref names once that fetch has finished. That
//! is a commit origin had, checked as it is read; it is not necessarily the one
//! this fetch transferred, because another start of the same project may fetch
//! the ref again meanwhile. There is no step 3 or
//! fallback: no origin, no default branch it names, or a fetch that fails or
//! times out refuses the task, saying so, and no other base is used. The
//! guard for locally integrated work applies as in step 1. The fetch moves
//! no local branch and no existing Task Checkout; callers run it only when a
//! new branch is about to be created, never for a checkout being adopted or
//! reattached, and never for a Task stacked on a dependency's branch.
//! [`resolve_base_as_fetched`] answers the same policy without fetching, for
//! what is shown and checked beforehand.

use super::checked_task_branch;
use super::restack::{exact_ref, has_commit};
use super::vcs;
use crate::domain::{BaseSync, BranchOrigin, ProjectBase};
use serde::Serialize;
use std::path::Path;

/// Where a resolved base came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSource {
    /// Origin's default branch, from `refs/remotes/origin/HEAD` or JJ's
    /// `trunk()`: `refs/remotes/origin/<D>`.
    Remote,
    /// The project's local base branch: `refs/heads/<D>`.
    Local,
}

/// The branch an ordinary task branch starts from, and the commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBase {
    /// `D`: a branch of origin's, or a local branch, per [`Self::source`].
    /// A branch name [`checked_task_branch`] accepts.
    pub branch: String,
    /// The full object ID of the commit the ref named when it was resolved.
    pub commit: String,
    pub source: BaseSource,
}

impl ResolvedBase {
    /// What a task branch created at this base records as its origin.
    pub fn branch_origin(&self) -> BranchOrigin {
        match self.source {
            BaseSource::Remote => BranchOrigin::DefaultBase { branch: Some(self.branch.clone()) },
            BaseSource::Local => BranchOrigin::LocalBase { branch: self.branch.clone() },
        }
    }

    /// The ref this base was read from, for messages.
    pub fn describe(&self) -> String {
        match self.source {
            BaseSource::Remote => format!("{}@origin", self.branch),
            BaseSource::Local => format!("the project's base branch {}", self.branch),
        }
    }
}

const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";
const ORIGIN_BRANCHES: &str = "refs/remotes/origin/";
const LOCAL_BRANCHES: &str = "refs/heads/";

/// What `refs/remotes/origin/HEAD` is, read as that exact ref.
pub(super) enum OriginHead {
    /// A symbolic ref to `refs/remotes/origin/<D>`, which exists.
    Branch(String),
    /// A symbolic ref to a ref outside `refs/remotes/origin/`.
    Elsewhere(String),
    /// Not there, dangling, or not a symbolic ref.
    Missing,
}

/// Resolve the base of the repository at `repo_path` for a project whose
/// local base is `project_base`, or say why there is none SlashIt can use.
/// See the module documentation.
pub async fn resolve_default_base(
    repo_path: &str,
    project_base: Option<&ProjectBase>,
) -> Result<ResolvedBase, String> {
    let repo = Path::new(repo_path);
    if let Some(refused) = vcs::detect(repo).await?.refusal(repo_path) {
        return Err(refused);
    }
    if let Some(base) = project_base.filter(|b| b.prefers_local()) {
        return resolve_local_base(repo, repo_path, base.branch()).await;
    }
    if let Some(base) = resolve_remote_base(repo, repo_path).await? {
        refuse_if_local_integration_is_ahead(repo, repo_path, &base).await?;
        return Ok(base);
    }
    match project_base {
        Some(base) => resolve_local_base(repo, repo_path, base.branch()).await,
        None => Err(refusal(repo, repo_path).await),
    }
}

/// The base a new Task Checkout of a project whose local base is
/// `project_base` starts from under its policy `sync`. For
/// [`BaseSync::Local`] this is [`resolve_default_base`] and nothing is
/// fetched; for [`BaseSync::FetchRemote`] origin's default branch is fetched
/// first and the base is the origin commit the ref names after that fetch, an
/// eligible observed remote commit (not necessarily the one it transferred), or the task is
/// refused (see the module documentation). Call it only when a new branch
/// is about to be created at the answer.
pub async fn resolve_new_task_base(
    repo_path: &str,
    project_base: Option<&ProjectBase>,
    sync: BaseSync,
) -> Result<ResolvedBase, String> {
    match sync {
        BaseSync::Local => resolve_default_base(repo_path, project_base).await,
        BaseSync::FetchRemote => resolve_latest_remote_base(repo_path, true).await,
    }
}

/// [`resolve_new_task_base`] without fetching: under
/// [`BaseSync::FetchRemote`], origin's default branch as last fetched, and
/// still never the local base in its place.
pub async fn resolve_base_as_fetched(
    repo_path: &str,
    project_base: Option<&ProjectBase>,
    sync: BaseSync,
) -> Result<ResolvedBase, String> {
    match sync {
        BaseSync::Local => resolve_default_base(repo_path, project_base).await,
        BaseSync::FetchRemote => resolve_latest_remote_base(repo_path, false).await,
    }
}

/// Origin's default branch, fetched first when `fetch` is set; see the
/// module documentation.
async fn resolve_latest_remote_base(repo_path: &str, fetch: bool) -> Result<ResolvedBase, String> {
    let repo = Path::new(repo_path);
    if let Some(refused) = vcs::detect(repo).await?.refusal(repo_path) {
        return Err(refused);
    }
    let branch = configured_origin_branch(repo, repo_path).await?;
    let found = if fetch {
        refuse_a_symbolic_tracking_ref(repo, repo_path, &branch).await?;
        let fetched = super::remote_head::fetch_origin_branch(repo, &branch).await.map_err(|e| {
            format!(
                "This project starts new tasks from the latest {branch}@origin, but fetching \
                 it failed, so the task was not started and no other base was used in its \
                 place: {e}. Check that origin can be reached from {repo_path} and that its \
                 credentials work, or choose the local base revision in Settings > Repository, \
                 then start the task again."
            )
        })?;
        // The commit this fetch left in the ref is checked as it is, not
        // read from the ref again: another start of the same project may
        // fetch and move the ref meanwhile, and either commit is one origin
        // had, but the task must start at the one checked here.
        match checked_commit(repo, &fetched).await? {
            Found::Commit(commit) => {
                OriginBranch::Found(ResolvedBase { branch: branch.clone(), commit, source: BaseSource::Remote })
            }
            Found::Missing => OriginBranch::Missing,
            Found::Unusable(why) => OriginBranch::Unusable(why),
        }
    } else {
        at_origin_branch(repo, &branch).await?
    };
    let base = match found {
        OriginBranch::Found(base) => base,
        OriginBranch::Missing => {
            return Err(format!(
                "{ORIGIN_BRANCHES}{branch} has not been fetched in {repo_path} yet. It is \
                 fetched when a new task starts."
            ))
        }
        OriginBranch::Unusable(why) => {
            return Err(format!(
                "{ORIGIN_BRANCHES}{branch} in {repo_path} {why}, so a task's branch cannot start \
                 there. The task was not started and no other base was used in its place."
            ))
        }
    };
    refuse_if_local_integration_is_ahead(repo, repo_path, &base).await?;
    Ok(base)
}

/// Refuse to fetch into `refs/remotes/origin/<branch>` when it is a symbolic
/// ref: git would follow it and move the ref it points at, which may be a
/// local branch holding unpublished work. An absent ref is created by the
/// fetch; a ref naming an object directly is moved.
async fn refuse_a_symbolic_tracking_ref(repo: &Path, repo_path: &str, branch: &str) -> Result<(), String> {
    let tracking = format!("{ORIGIN_BRANCHES}{branch}");
    // `symbolic-ref` answers for a symbolic ref whether or not its target
    // exists, and fails for a ref that is absent or names an object.
    let target = vcs::git_stdout(repo, &["symbolic-ref", "--quiet", &tracking]).await.ok();
    match target {
        None => Ok(()),
        Some(target) => Err(format!(
            "This project starts new tasks from the latest {branch}@origin, but {tracking} in \
             {repo_path} is a symbolic ref to {target}, and fetching into it would move \
             {target} instead. Nothing was fetched, the task was not started and no other base \
             was used in its place. Delete the symbolic ref (`git symbolic-ref --delete \
             {tracking}`), then start the task again."
        )),
    }
}

/// Whether the project's latest remote base is only waiting for its first
/// fetch: origin names its default branch, but `refs/remotes/origin/<D>`
/// has not been fetched yet. Returns `D` then. A task can still start: its
/// start fetches the branch. Reads local configuration and refs only.
pub async fn remote_base_awaiting_fetch(repo_path: &str) -> Result<Option<String>, String> {
    let repo = Path::new(repo_path);
    if vcs::detect(repo).await?.refusal(repo_path).is_some() {
        return Ok(None);
    }
    let Ok(branch) = configured_origin_branch(repo, repo_path).await else {
        return Ok(None);
    };
    let tracking = format!("{ORIGIN_BRANCHES}{branch}");
    if vcs::git_stdout(repo, &["symbolic-ref", "--quiet", &tracking]).await.is_ok() {
        // A symbolic destination refuses the fetch: that is not pending.
        return Ok(None);
    }
    Ok(matches!(at_origin_branch(repo, &branch).await?, OriginBranch::Missing).then_some(branch))
}

/// Whether a project can use the latest remote base at all: the folder holds
/// Task Checkouts and origin names a default branch SlashIt can fetch. Reads
/// local configuration and refs only; nothing is fetched.
pub async fn check_latest_remote_base(repo_path: &str) -> Result<(), String> {
    let repo = Path::new(repo_path);
    if let Some(refused) = vcs::detect(repo).await?.refusal(repo_path) {
        return Err(refused);
    }
    configured_origin_branch(repo, repo_path).await.map(drop)
}

/// The branch `D` of origin's that a project starting from the latest remote
/// base fetches: what `refs/remotes/origin/HEAD` points at, whether or not
/// `refs/remotes/origin/<D>` has been fetched yet, or else JJ's `trunk()`
/// when it is exactly `<D>@origin`. A remote not called `origin` is never
/// read.
async fn configured_origin_branch(repo: &Path, repo_path: &str) -> Result<String, String> {
    if vcs::git_stdout(repo, &["config", "--get", "remote.origin.url"]).await.is_err() {
        return Err(format!(
            "This project starts new tasks from the latest base on origin, but {repo_path} has \
             no remote named origin. Add origin, or choose the local base revision in Settings > \
             Repository, then start the task again."
        ));
    }
    // `symbolic-ref` follows a chain of symbolic refs to where it ends, and
    // answers for a target that has not been fetched yet. A missing or
    // non-symbolic ref is an error here, which is "not recorded".
    if let Ok(target) = vcs::git_stdout(repo, &["symbolic-ref", "--quiet", ORIGIN_HEAD]).await {
        let Some(branch) = target.strip_prefix(ORIGIN_BRANCHES) else {
            return Err(format!(
                "{ORIGIN_HEAD} in {repo_path} points at {target}, not at a branch of origin, so \
                 SlashIt cannot tell which branch to fetch. Use Detect default branch in \
                 Settings > Repository (`git remote set-head origin --auto`), then start the \
                 task again."
            ));
        };
        return checked_task_branch(branch).map(str::to_string).map_err(|e| {
            format!("{ORIGIN_HEAD} in {repo_path} names a default branch SlashIt cannot use: {e}")
        });
    }
    if repo.join(".jj").is_dir() {
        if let Some(branch) = jj_trunk_branch(repo).await {
            return Ok(branch);
        }
    }
    Err(format!(
        "This project starts new tasks from the latest base on origin, but {repo_path} does not \
         record which branch is origin's default ({ORIGIN_HEAD} is not set), so SlashIt cannot \
         tell which branch to fetch. Use Detect default branch in Settings > Repository (`git \
         remote set-head origin --auto`), then start the task again. No other base is used in \
         its place."
    ))
}

/// Origin's branch must not replace a local branch SlashIt has integrated
/// work into while that work is not on origin yet.
///
/// Adding a remote later, or fetching one, makes `origin/<D>` readable, and
/// step 1 would then start new tasks from it: from a line that lacks the
/// integrated work, and with no sign that it was dropped. So when this
/// repository carries the marker that SlashIt integrates into `D`
/// (`integration::marker_ref`), a local `D` that has commits `origin/D` does
/// not is refused, with what to do. A repository without the marker, and a
/// local `D` that origin's contains, behave exactly as before. This asks
/// Git, not any task's record.
async fn refuse_if_local_integration_is_ahead(
    repo: &Path,
    repo_path: &str,
    base: &ResolvedBase,
) -> Result<(), String> {
    if !super::integration::has_marker(repo, &base.branch).await? {
        return Ok(());
    }
    let Some(local) = local_branch_commit(repo, &base.branch).await? else {
        return Ok(());
    };
    if super::restack::is_ancestor(repo, &local, &base.commit).await? {
        return Ok(());
    }
    let branch = &base.branch;
    Err(format!(
        "{repo_path}: the local branch {branch} has work SlashIt integrated into it that \
         {branch}@origin does not contain, so a task started from {branch}@origin would be \
         missing that work. SlashIt does not choose between them for you: choose the local \
         branch {branch} as where tasks start in Settings > Repository, or publish {branch} \
         (`git push origin {branch}`), or bring {branch}@origin and {branch} together, then \
         start the task again."
    ))
}

/// Steps 1 and 2 of the module documentation: origin's default branch, or
/// `None` when neither `refs/remotes/origin/HEAD` nor JJ names one.
pub(super) async fn resolve_remote_base(
    repo: &Path,
    repo_path: &str,
) -> Result<Option<ResolvedBase>, String> {
    match origin_head(repo).await? {
        OriginHead::Branch(branch) => {
            let branch = checked_task_branch(&branch).map_err(|e| {
                format!(
                    "{ORIGIN_HEAD} in {repo_path} names a default branch SlashIt cannot use: \
                     {e}"
                )
            })?;
            match at_origin_branch(repo, branch).await? {
                OriginBranch::Found(base) => return Ok(Some(base)),
                OriginBranch::Unusable(why) => {
                    return Err(format!(
                        "{ORIGIN_HEAD} in {repo_path} names {ORIGIN_BRANCHES}{branch}, which \
                         {why}, so a task's branch cannot start there. Fetch origin again, or \
                         use Detect default branch in Settings > Repository (`git remote \
                         set-head origin --auto`), then start the task again."
                    ));
                }
                OriginBranch::Missing => {}
            }
        }
        OriginHead::Elsewhere(target) => {
            return Err(format!(
                "{ORIGIN_HEAD} in {repo_path} points at {target}, not at a branch of origin, so \
                 SlashIt cannot tell which branch a task should start from. Use Detect default \
                 branch in Settings > Repository (`git remote set-head origin --auto`), or run \
                 `git remote set-head origin <default branch>` there, then start the task again."
            ));
        }
        OriginHead::Missing => {}
    }

    if repo.join(".jj").is_dir() {
        if let Some(branch) = jj_trunk_branch(repo).await {
            match at_origin_branch(repo, &branch).await? {
                OriginBranch::Found(base) => return Ok(Some(base)),
                OriginBranch::Unusable(why) => {
                    return Err(format!(
                        "{ORIGIN_HEAD} is not set in {repo_path}, and JJ's trunk() alias names \
                         {branch}@origin, but {ORIGIN_BRANCHES}{branch} {why}, so a task's branch \
                         cannot start there. Fetch origin again, or run `git remote set-head \
                         origin <default branch>` there, then start the task again."
                    ));
                }
                OriginBranch::Missing => {}
            }
        }
    }
    Ok(None)
}

/// Step 3: the commit the project's local base branch names now.
async fn resolve_local_base(
    repo: &Path,
    repo_path: &str,
    branch: &str,
) -> Result<ResolvedBase, String> {
    let branch = super::checked_base_branch(branch)?;
    match at_branch(repo, LOCAL_BRANCHES, branch).await? {
        Found::Commit(commit) => {
            Ok(ResolvedBase { branch: branch.to_string(), commit, source: BaseSource::Local })
        }
        Found::Missing => Err(format!(
            "This project's base branch {branch} does not exist in {repo_path} any more, so \
             SlashIt cannot tell where a new task should start. Choose the base branch again in \
             Settings > Repository."
        )),
        Found::Unusable(why) => Err(format!(
            "This project's base branch {branch} in {repo_path} {why}, so a task's branch cannot \
             start there. Choose another base branch in Settings > Repository."
        )),
    }
}

/// Whether a local branch `branch` is one a task branch can start at, and
/// its commit. For choosing and capturing a project's base.
pub(super) async fn local_branch_commit(repo: &Path, branch: &str) -> Result<Option<String>, String> {
    Ok(match at_branch(repo, LOCAL_BRANCHES, branch).await? {
        Found::Commit(commit) => Some(commit),
        Found::Missing | Found::Unusable(_) => None,
    })
}

/// What `for-each-ref` says about exactly `refname`.
enum Listed {
    /// Not listed: absent, or a symbolic ref whose target is not there.
    Absent,
    /// A ref naming an object directly.
    Direct,
    /// A symbolic ref, and the ref its chain of symbolic refs ends at.
    Symbolic(String),
}

/// Read `refname` as that exact ref.
///
/// `for-each-ref` matches the full ref name only, never a branch or tag that
/// merely carries the same name, and does not list a symbolic ref whose
/// target is not there. For a symbolic ref, `%(symref)` is where its whole
/// chain of symbolic refs ends, not the next ref along it. Its pattern also matches refs below `refname/`, so
/// only the line for the exact name is taken.
async fn listed(repo: &Path, refname: &str) -> Result<Listed, String> {
    let output = super::registry_lock::output(
        "git".into(),
        &repo.to_string_lossy(),
        &["for-each-ref", "--format=%(refname) %(symref)", refname],
    )
    .await
    .map_err(|e| format!("Failed to run git for-each-ref: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Could not read {refname} in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let target = listed.lines().find_map(|line| {
        let (name, target) = line.split_once(' ')?;
        (name == refname).then(|| target.to_string())
    });
    Ok(match target {
        None => Listed::Absent,
        Some(target) if target.is_empty() => Listed::Direct,
        Some(target) => Listed::Symbolic(target),
    })
}

/// Read `refs/remotes/origin/HEAD`; see [`listed`].
pub(super) async fn origin_head(repo: &Path) -> Result<OriginHead, String> {
    Ok(match listed(repo, ORIGIN_HEAD).await? {
        Listed::Absent | Listed::Direct => OriginHead::Missing,
        Listed::Symbolic(target) => match target.strip_prefix(ORIGIN_BRANCHES) {
            Some(branch) => OriginHead::Branch(branch.to_string()),
            None => OriginHead::Elsewhere(target),
        },
    })
}

/// What `<prefix><branch>` is.
enum Found {
    /// A ref naming a commit object the repository has.
    Commit(String),
    /// There is no such ref.
    Missing,
    /// There is, but no branch can start at it, for the reason given.
    Unusable(&'static str),
}

/// What `refs/remotes/origin/<branch>` is.
enum OriginBranch {
    Found(ResolvedBase),
    Missing,
    Unusable(&'static str),
}

/// Read `refs/remotes/origin/<branch>` as that exact ref; see [`at_branch`].
async fn at_origin_branch(repo: &Path, branch: &str) -> Result<OriginBranch, String> {
    let branch = checked_task_branch(branch)?;
    Ok(match at_branch(repo, ORIGIN_BRANCHES, branch).await? {
        Found::Commit(commit) => OriginBranch::Found(ResolvedBase {
            branch: branch.to_string(),
            commit,
            source: BaseSource::Remote,
        }),
        Found::Missing => OriginBranch::Missing,
        Found::Unusable(why) => OriginBranch::Unusable(why),
    })
}

/// Read `<prefix><branch>` as that exact ref. Only a ref that names a commit
/// object directly, which the repository has, is a base; a symbolic ref is
/// not, since it says nothing about the branch itself.
async fn at_branch(repo: &Path, prefix: &str, branch: &str) -> Result<Found, String> {
    let refname = format!("{prefix}{branch}");
    match listed(repo, &refname).await? {
        Listed::Absent => return Ok(Found::Missing),
        Listed::Symbolic(_) => return Ok(Found::Unusable("is itself a symbolic ref")),
        Listed::Direct => {}
    }
    let Some(commit) = exact_ref(repo, &refname).await? else {
        return Ok(Found::Missing);
    };
    checked_commit(repo, &commit).await
}

/// Whether the object ID `commit` a ref held is a base: a commit object the
/// repository has.
async fn checked_commit(repo: &Path, commit: &str) -> Result<Found, String> {
    let commit = commit.to_string();
    if !has_commit(repo, &commit).await? {
        return Ok(Found::Unusable("names a commit this repository does not have"));
    }
    if !is_commit_object(repo, &commit).await? {
        return Ok(Found::Unusable("names a tag object, not a commit"));
    }
    Ok(Found::Commit(commit))
}

/// Whether `oid` is itself a commit, rather than a tag that peels to one: a
/// branch created at a tag object is not a branch git can check out.
async fn is_commit_object(repo: &Path, oid: &str) -> Result<bool, String> {
    let output = crate::host_process::tokio_command("git")
        .args(["cat-file", "-t", oid])
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("Failed to run git cat-file: {e}"))?;
    Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "commit")
}

/// `D` when JJ's `trunk()` alias is exactly `<D>@origin`.
async fn jj_trunk_branch(repo: &Path) -> Option<String> {
    let value = jj_trunk_alias(repo).await?;
    let branch = value.strip_suffix("@origin")?;
    checked_task_branch(branch).ok().map(str::to_string)
}

/// The value of JJ's `trunk()` revset alias in the repository at `repo`.
///
/// `--ignore-working-copy` keeps JJ from snapshotting the primary checkout.
/// Reading the configuration can still move a repository's legacy
/// configuration into JJ's per-user configuration directory, which is JJ's
/// own migration and harmless. Any failure, including `jj` not being on
/// `PATH`, answers `None`.
pub(super) async fn jj_trunk_alias(repo: &Path) -> Option<String> {
    if !super::vcs::experimental_jj_enabled() {
        return None;
    }
    let output = tokio::process::Command::new("jj")
        .args([
            "--ignore-working-copy",
            "--color=never",
            "config",
            "get",
            r#"revset-aliases."trunk()""#,
        ])
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    Some(value.strip_suffix('\n').unwrap_or(&value).to_string())
}

/// Why no base could be resolved for a project with no local base branch,
/// and what to do about it.
async fn refusal(repo: &Path, repo_path: &str) -> String {
    let has_origin = crate::host_process::tokio_command("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .is_ok_and(|output| output.status.success());
    let jj = if repo.join(".jj").is_dir() {
        " JJ's trunk() alias did not name one either: it is only used when it is exactly \
         `<branch>@origin` and that branch has been fetched."
    } else {
        ""
    };
    let no_commits = !vcs::has_commits(repo).await;
    if no_commits {
        return format!(
            "The repository at {repo_path} has no commits yet, so there is nothing a task's \
             branch can start from. Create an initial snapshot from Settings > Repository, or \
             commit there yourself, then start the task again."
        );
    }
    if !has_origin && vcs::local_branches(repo).await.is_empty() {
        return format!(
            "This project has no base branch for new tasks, and {repo_path} has neither a remote \
             named origin nor a local branch to start from.{jj} Create a branch first (for \
             example `git switch -c <name>`), then choose it in Settings > Repository and start \
             the task again. A remote is not required."
        );
    }
    if has_origin {
        format!(
            "SlashIt could not tell which branch a new task should start from in {repo_path}: \
             {ORIGIN_HEAD} is not set, or names a branch that has not been fetched, and this \
             project has no local base branch.{jj} In Settings > Repository, use Detect default \
             branch (`git remote set-head origin --auto`, which asks origin) or choose a local \
             base branch, then start the task again. SlashIt does not fetch or ask the network \
             on its own."
        )
    } else {
        format!(
            "This project has no base branch for new tasks, and {repo_path} has no remote named \
             origin to take one from.{jj} Choose the local branch tasks should start from in \
             Settings > Repository, then start the task again. A remote is not required."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A repository at `<temp>/repo` with one commit on `trunk` -- not
    /// `main`, so that nothing below can pass by assuming the name --
    /// pushed to a bare `origin`, with `refs/remotes/origin/HEAD` recorded
    /// the way `git clone` leaves it.
    fn cloned_repo() -> (tempfile::TempDir, PathBuf, String) {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let origin = temp.path().join("origin.git");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "trunk"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&repo, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git(&repo, &["push", "-q", "origin", "trunk"]);
        git(&repo, &["remote", "set-head", "origin", "trunk"]);
        let tip = git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]);
        (temp, repo, tip)
    }

    async fn resolve(repo: &Path) -> Result<ResolvedBase, String> {
        resolve_default_base(repo.to_str().unwrap(), None).await
    }

    #[tokio::test]
    async fn origin_head_names_the_default_branch_and_its_exact_commit() {
        let (_temp, repo, tip) = cloned_repo();
        // Where the primary checkout is plays no part.
        git(&repo, &["checkout", "-q", "--detach"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local"]);

        assert_eq!(
            resolve(&repo).await,
            Ok(ResolvedBase { branch: "trunk".to_string(), commit: tip, source: BaseSource::Remote })
        );
    }

    /// A default branch under a path, as `git remote set-head` records it
    /// for one, is read whole.
    #[tokio::test]
    async fn a_default_branch_with_a_slash_is_read_whole() {
        let (_temp, repo, tip) = cloned_repo();
        git(&repo, &["push", "-q", "origin", "trunk:refs/heads/release/v2"]);
        git(&repo, &["fetch", "-q", "origin"]);
        git(&repo, &["remote", "set-head", "origin", "release/v2"]);

        assert_eq!(
            resolve(&repo).await,
            Ok(ResolvedBase { branch: "release/v2".to_string(), commit: tip, source: BaseSource::Remote })
        );
    }

    /// Missing, dangling, not symbolic, or pointing outside `origin`: with
    /// no JJ repository to ask, each is refused, saying what to run.
    #[tokio::test]
    async fn an_unusable_origin_head_is_refused_with_what_to_run() {
        type Arrange = fn(&Path, &str);
        let cases: [(&str, Arrange, &str); 6] = [
            ("missing", |repo, _| {
                git(repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
            }, "git remote set-head origin --auto"),
            ("dangling", |repo, _| {
                git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/gone"]);
            }, "git remote set-head origin --auto"),
            ("not symbolic", |repo, tip| {
                git(repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
                git(repo, &["update-ref", "refs/remotes/origin/HEAD", tip]);
            }, "git remote set-head origin --auto"),
            ("another remote", |repo, tip| {
                git(repo, &["update-ref", "refs/remotes/upstream/trunk", tip]);
                git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/upstream/trunk"]);
            }, "not at a branch of origin"),
            ("a name SlashIt will not pass on", |repo, tip| {
                git(repo, &["update-ref", "refs/remotes/origin/we@ird", tip]);
                git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/we@ird"]);
            }, "cannot use"),
            ("a tag object, not a commit", |repo, _| {
                git(repo, &["tag", "-a", "-m", "annotated", "v1"]);
                let tag = git(repo, &["rev-parse", "refs/tags/v1"]);
                git(repo, &["update-ref", "refs/remotes/origin/trunk", &tag]);
            }, "names a tag object, not a commit"),
        ];
        for (name, arrange, expected) in cases {
            let (_temp, repo, tip) = cloned_repo();
            arrange(&repo, &tip);
            let refused = resolve(&repo).await.expect_err(name);
            assert!(refused.contains(expected), "{name}: {refused}");
        }
    }

    /// `refs/remotes/origin/HEAD` pointing at another symbolic ref resolves
    /// to the branch of origin's the chain ends at, which is where a branch
    /// started from it is created. A chain that ends outside `origin` is
    /// refused.
    #[tokio::test]
    async fn an_origin_head_through_another_symbolic_ref_resolves_to_where_the_chain_ends() {
        let (_temp, repo, tip) = cloned_repo();
        git(&repo, &["symbolic-ref", "refs/remotes/origin/alias", "refs/remotes/origin/trunk"]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/alias"]);

        assert_eq!(
            resolve(&repo).await,
            Ok(ResolvedBase { branch: "trunk".to_string(), commit: tip.clone(), source: BaseSource::Remote })
        );

        git(&repo, &["update-ref", "refs/remotes/upstream/trunk", &tip]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/alias", "refs/remotes/upstream/trunk"]);
        let refused = resolve(&repo).await.expect_err("a chain ending outside origin");
        assert!(refused.contains("not at a branch of origin"), "{refused}");
    }

    /// A branch or tag that merely carries the name of the ref, or of the
    /// branch it names, is never read in its place.
    #[tokio::test]
    async fn refs_that_only_share_a_name_are_not_read() {
        let (_temp, repo, tip) = cloned_repo();
        git(&repo, &["checkout", "-q", "-b", "elsewhere"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
        let other = git(&repo, &["rev-parse", "HEAD"]);
        for name in [
            "refs/heads/refs/remotes/origin/HEAD",
            "refs/tags/refs/remotes/origin/HEAD",
            "refs/heads/origin/trunk",
            "refs/tags/origin/trunk",
            "refs/heads/refs/remotes/origin/trunk",
        ] {
            git(&repo, &["update-ref", name, &other]);
        }
        assert_eq!(resolve(&repo).await.map(|b| b.commit), Ok(tip.clone()));

        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        assert!(resolve(&repo).await.is_err(), "the look-alikes do not stand in for it");
    }

    /// No remote named `origin`, whether a local-only repository or one
    /// whose remote has another name, and no project base: refused, saying
    /// to choose a base branch. A remote of another name is never read.
    #[tokio::test]
    async fn a_repository_without_origin_is_refused() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let refused = resolve(&repo).await.expect_err("local-only");
        assert!(refused.contains("no remote named origin"), "{refused}");

        let upstream = temp.path().join("upstream.git");
        git(&repo, &["init", "-q", "--bare", upstream.to_str().unwrap()]);
        git(&repo, &["remote", "add", "upstream", upstream.to_str().unwrap()]);
        git(&repo, &["push", "-q", "upstream", "main"]);
        git(&repo, &["remote", "set-head", "upstream", "main"]);
        let refused = resolve(&repo).await.expect_err("another remote");
        assert!(refused.contains("no remote named origin"), "{refused}");
    }

    fn local(branch: &str) -> ProjectBase {
        ProjectBase::LocalBranch { branch: branch.to_string() }
    }

    async fn resolve_with(repo: &Path, base: &ProjectBase) -> Result<ResolvedBase, String> {
        resolve_default_base(repo.to_str().unwrap(), Some(base)).await
    }

    /// A local-only repository starts tasks from the project's base branch,
    /// at the commit it names now, wherever the primary checkout has gone.
    #[tokio::test]
    async fn a_local_only_repository_starts_from_the_project_base() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "trunk-xyz"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "-b", "feature"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "feature work"]);

        let base = resolve_with(&repo, &local("trunk-xyz")).await.expect("local base");
        assert_eq!(
            base,
            ResolvedBase { branch: "trunk-xyz".to_string(), commit: tip, source: BaseSource::Local }
        );
        assert_eq!(base.branch_origin(), BranchOrigin::LocalBase { branch: "trunk-xyz".to_string() });

        let refused = resolve_with(&repo, &local("gone")).await.expect_err("missing base");
        assert!(refused.contains("does not exist"), "{refused}");
        let refused = resolve_with(&repo, &local("-evil")).await.expect_err("unsafe name");
        assert!(refused.contains("will not use it"), "{refused}");
    }

    /// Origin's default branch wins over the project's local base whenever it
    /// can be read, so remote-backed projects start where they always did;
    /// with `origin/HEAD` gone the local base answers; with it malformed the
    /// task is refused rather than quietly falling back.
    #[tokio::test]
    async fn origin_head_takes_precedence_over_the_project_base() {
        let (_temp, repo, tip) = cloned_repo();
        git(&repo, &["checkout", "-q", "-b", "local-base"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local only"]);
        let local_tip = git(&repo, &["rev-parse", "HEAD"]);
        let base = local("local-base");

        assert_eq!(resolve_with(&repo, &base).await.map(|b| (b.commit, b.source)), Ok((tip, BaseSource::Remote)));

        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        assert_eq!(resolve_with(&repo, &base).await.map(|b| (b.commit, b.source)), Ok((local_tip.clone(), BaseSource::Local)));

        git(&repo, &["update-ref", "refs/remotes/upstream/trunk", &local_tip]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/upstream/trunk"]);
        let refused = resolve_with(&repo, &base).await.expect_err("origin/HEAD outside origin");
        assert!(refused.contains("not at a branch of origin"), "{refused}");
    }

    /// No version control, a Jujutsu repository without Git colocation, and
    /// a repository with no commit are each refused saying what to do.
    #[tokio::test]
    async fn folders_that_cannot_hold_a_task_checkout_are_refused_with_what_to_do() {
        let temp = tempfile::TempDir::new().unwrap();
        let plain = temp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let refused = resolve_with(&plain, &local("trunk")).await.expect_err("no vcs");
        assert!(refused.contains("not under version control"), "{refused}");

        std::fs::create_dir_all(plain.join(".jj")).unwrap();
        let refused = resolve_with(&plain, &local("trunk")).await.expect_err("jj without git");
        assert!(refused.contains("not colocated with Git"), "{refused}");

        let empty = temp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        git(&empty, &["init", "-q"]);
        let refused = resolve_default_base(empty.to_str().unwrap(), None).await.expect_err("no commit");
        assert!(refused.contains("no commits yet"), "{refused}");
    }

    /// The JJ fallback, with a fake `jj` answering `config get` with
    /// `answer`, in a repository whose `origin/HEAD` is gone.
    #[cfg(unix)]
    async fn with_jj_answering(answer: &str) -> (Result<ResolvedBase, String>, String, String) {
        let fake = crate::test_helpers::FakeProgram::install("jj", &format!("printf '%s\\n' '{answer}'")).await;
        let (_temp, repo, tip) = cloned_repo();
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        let resolved = resolve(&repo).await;
        (resolved, fake.invocations(), tip)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn jj_trunk_naming_a_fetched_origin_branch_is_the_default_base() {
        let (resolved, invocations, tip) = with_jj_answering("trunk@origin").await;
        assert_eq!(resolved, Ok(ResolvedBase { branch: "trunk".to_string(), commit: tip, source: BaseSource::Remote }));
        assert_eq!(
            invocations,
            "jj --ignore-working-copy --color=never config get revset-aliases.\"trunk()\"\n",
            "only the configuration is read, without snapshotting the working copy"
        );
    }

    /// Anything but exactly `<branch>@origin` for a fetched branch is not a
    /// default base: JJ's built-in expression, another remote, a revset, a
    /// bookmark with no remote-tracking ref, or no answer at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn any_other_jj_trunk_is_refused() {
        for answer in [
            r#"latest((present(trunk@origin) | present(main@origin)) & remote_bookmarks())"#,
            "trunk@upstream",
            "trunk",
            "present(trunk@origin)",
            "trunk@origin | main@origin",
            "dev@origin",
            "-evil@origin",
            "",
        ] {
            let (resolved, _, _) = with_jj_answering(answer).await;
            let refused = resolved.expect_err(answer);
            assert!(refused.contains("trunk() alias did not name one"), "{answer:?}: {refused}");
        }
    }

    /// A `refs/remotes/origin/<D>` that JJ's `trunk()` names but that no
    /// branch can start at -- itself a symbolic ref, a commit the repository
    /// does not have, or a tag object -- is refused saying so, not with the
    /// message for a branch that was never fetched.
    #[cfg(unix)]
    #[tokio::test]
    async fn jj_trunk_naming_an_unusable_origin_ref_is_refused_with_the_reason() {
        type Arrange = fn(&Path);
        let cases: [(&str, Arrange, &str); 3] = [
            ("symbolic ref", |repo| {
                git(repo, &["symbolic-ref", "refs/remotes/origin/alias", "refs/remotes/origin/trunk"]);
            }, "is itself a symbolic ref"),
            ("missing commit", |repo| {
                std::fs::write(
                    repo.join(".git/refs/remotes/origin/alias"),
                    "0123456789abcdef0123456789abcdef01234567\n",
                )
                .unwrap();
            }, "names a commit this repository does not have"),
            ("tag object", |repo| {
                git(repo, &["tag", "-a", "-m", "annotated", "v1"]);
                let tag = git(repo, &["rev-parse", "refs/tags/v1"]);
                git(repo, &["update-ref", "refs/remotes/origin/alias", &tag]);
            }, "names a tag object, not a commit"),
        ];
        let fake = crate::test_helpers::FakeProgram::install("jj", "printf 'alias@origin\\n'").await;
        for (name, arrange, why) in cases {
            let (_temp, repo, _) = cloned_repo();
            std::fs::create_dir_all(repo.join(".jj")).unwrap();
            git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
            arrange(&repo);

            let refused = resolve(&repo).await.expect_err(name);
            assert!(refused.contains("trunk() alias names alias@origin"), "{name}: {refused}");
            assert!(refused.contains(&format!("refs/remotes/origin/alias {why}")), "{name}: {refused}");
            assert!(!refused.contains("has not been fetched"), "{name}: {refused}");
        }
        assert!(fake.invocations().contains("config get"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_jj_that_fails_or_is_absent_answers_nothing() {
        let fake = crate::test_helpers::FakeProgram::install(
            "jj",
            "echo 'Config error: Value not found' >&2; exit 1",
        )
        .await;
        let (_temp, repo, _) = cloned_repo();
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        assert!(resolve(&repo).await.is_err());
        drop(fake);

        let _absent = crate::test_helpers::FakeProgram::without(&["wt", "jj"]).await;
        let refused = resolve(&repo).await.expect_err("jj is not installed");
        assert!(refused.contains("git remote set-head origin --auto"), "{refused}");
    }

    /// JJ is asked only in a JJ repository, and only when `origin/HEAD`
    /// does not answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn jj_is_consulted_only_when_it_is_needed() {
        let fake = crate::test_helpers::FakeProgram::install("jj", "printf 'trunk@origin\\n'").await;

        let (_temp, repo, tip) = cloned_repo();
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        assert_eq!(resolve(&repo).await.map(|b| b.commit), Ok(tip));

        let (_temp, repo, _) = cloned_repo();
        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        assert!(resolve(&repo).await.is_err(), "not a JJ repository");

        assert_eq!(fake.invocations(), "");
    }
    /// Locally integrated work that origin does not have yet must not be
    /// silently left behind when a remote is added: new tasks are refused,
    /// not started from the older `origin/<D>`.
    #[tokio::test]
    async fn a_local_branch_with_integrated_work_ahead_of_origin_is_not_silently_replaced() {
        let (_temp, repo, origin_tip) = cloned_repo();
        // A repository SlashIt has not integrated into behaves as it always
        // did, however far ahead its local branch is.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        assert_eq!(resolve(&repo).await.unwrap().commit, origin_tip);

        // Once it has integrated into `trunk`, the same state is refused.
        let local = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["update-ref", &super::super::integration::marker_ref("trunk"), &local]);
        let refused = resolve(&repo).await.unwrap_err();
        assert!(refused.contains("integrated") && refused.contains("git push origin trunk"), "{refused}");
        assert!(!refused.contains("  "), "no runs of spaces in the message: {refused}");

        // The same when the project names `trunk` as its local base: the
        // answer comes from the repository, not from the project record.
        let base = ProjectBase::LocalBranch { branch: "trunk".to_string() };
        assert!(resolve_default_base(repo.to_str().unwrap(), Some(&base)).await.is_err());

        // Publishing it, or origin being ahead of it, ends the refusal.
        git(&repo, &["push", "-q", "origin", "trunk"]);
        git(&repo, &["fetch", "-q", "origin"]);
        assert_eq!(resolve(&repo).await.unwrap().commit, local);
    }

    #[tokio::test]
    async fn a_diverged_local_branch_with_integrated_work_is_refused_and_a_behind_one_is_not() {
        let (_temp, repo, _) = cloned_repo();
        let first = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["update-ref", &super::super::integration::marker_ref("trunk"), &first]);

        // Origin moves on; the local branch is behind: origin's contains it.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "origin only"]);
        git(&repo, &["push", "-q", "origin", "trunk"]);
        git(&repo, &["reset", "-q", "--hard", &first]);
        assert!(resolve(&repo).await.is_ok(), "behind origin: starting from origin loses nothing");

        // Local work that origin lacks, on top of the old commit: diverged.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local only"]);
        assert!(resolve(&repo).await.is_err());
    }

    fn preferring(branch: &str) -> ProjectBase {
        ProjectBase::PreferredLocalBranch { branch: branch.to_string() }
    }

    /// A project that chose its local branch starts there when the local
    /// branch is ahead of origin's, behind it, or has diverged from it, and
    /// records the exact local commit. The project that did not choose
    /// starts from origin's, as it always did.
    #[tokio::test]
    async fn a_chosen_local_base_is_used_ahead_behind_and_diverged_and_an_unchosen_one_is_not() {
        let (_temp, repo, origin_tip) = cloned_repo();
        let path = repo.to_str().unwrap();
        let chosen = preferring("trunk");
        let legacy = local("trunk");

        // Same commit: either way the same answer, from different sources.
        let base = resolve_default_base(path, Some(&chosen)).await.unwrap();
        assert_eq!((base.commit.as_str(), base.source), (origin_tip.as_str(), BaseSource::Local));

        // Local ahead (with work SlashIt integrated: the guard would refuse
        // an unchosen project, and does not apply to a chosen one).
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local ahead"]);
        let local_tip = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["update-ref", &super::super::integration::marker_ref("trunk"), &origin_tip]);
        let base = resolve_default_base(path, Some(&chosen)).await.unwrap();
        assert_eq!((base.commit.as_str(), base.source), (local_tip.as_str(), BaseSource::Local));
        assert_eq!(base.branch_origin(), BranchOrigin::LocalBase { branch: "trunk".into() });
        assert!(resolve_default_base(path, Some(&legacy)).await.is_err(), "the guard still protects an unchosen project");

        // Remote ahead: origin gained commits that were fetched; the chosen
        // local branch is still where tasks start.
        let clone = _temp.path().join("other");
        git(_temp.path(), &["clone", "-q", "-b", "trunk", _temp.path().join("origin.git").to_str().unwrap(), clone.to_str().unwrap()]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "remote only"]);
        git(&clone, &["push", "-q", "origin", "HEAD:trunk"]);
        git(&repo, &["fetch", "-q", "origin"]);
        let remote_tip = git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]);
        assert_ne!(remote_tip, local_tip);
        let base = resolve_default_base(path, Some(&chosen)).await.unwrap();
        assert_eq!(base.commit, local_tip, "diverged: the chosen local branch, exactly");
        git(&repo, &["reset", "-q", "--hard", &origin_tip]);
        let behind = resolve_default_base(path, Some(&chosen)).await.unwrap();
        assert_eq!(behind.commit, origin_tip, "behind origin: still the local branch, not origin's newer commit");
        assert_ne!(behind.commit, remote_tip);
        assert_eq!(resolve_default_base(path, Some(&legacy)).await.unwrap().commit, remote_tip);
    }

    /// Choosing the local branch makes origin irrelevant: a remote added
    /// later, one with a malformed `origin/HEAD`, or none at all changes
    /// nothing. A missing or unusable branch is refused, never replaced.
    #[tokio::test]
    async fn a_chosen_local_base_ignores_origin_and_is_refused_when_unusable() {
        let (_temp, repo, _) = cloned_repo();
        let path = repo.to_str().unwrap();
        let chosen = preferring("trunk");
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local"]);
        let local_tip = git(&repo, &["rev-parse", "refs/heads/trunk"]);

        git(&repo, &["update-ref", "refs/remotes/upstream/elsewhere", &local_tip]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/upstream/elsewhere"]);
        assert_eq!(resolve_default_base(path, Some(&chosen)).await.unwrap().commit, local_tip, "a malformed origin/HEAD is not read");
        assert!(resolve_default_base(path, Some(&local("trunk"))).await.is_err(), "an unchosen project still reads it");

        let refused = resolve_default_base(path, Some(&preferring("gone"))).await.unwrap_err();
        assert!(refused.contains("does not exist"), "{refused}");
        let refused = resolve_default_base(path, Some(&preferring("-evil"))).await.unwrap_err();
        assert!(refused.contains("will not use it"), "{refused}");
    }

    /// The choice is part of the stored project, and projects stored before
    /// it existed load as an unchosen one, byte for byte.
    #[test]
    fn the_choice_is_stored_with_the_base_and_earlier_records_are_unchanged() {
        let legacy = r#"{"kind":"local_branch","branch":"main"}"#;
        let loaded: ProjectBase = serde_json::from_str(legacy).unwrap();
        assert_eq!(loaded, local("main"));
        assert!(!loaded.prefers_local());
        assert_eq!(serde_json::to_string(&loaded).unwrap(), legacy, "writing it back changes nothing");

        let chosen = loaded.choosing(true);
        let stored = serde_json::to_string(&chosen).unwrap();
        assert_eq!(stored, r#"{"kind":"preferred_local_branch","branch":"main"}"#);
        assert_eq!(serde_json::from_str::<ProjectBase>(&stored).unwrap(), chosen);
        assert_eq!(chosen.choosing(false), loaded, "the branch is kept when the choice is withdrawn");
    }

    /// Origin gains a commit this repository has not fetched: pushed from
    /// another clone. Returns that commit.
    fn advance_origin(temp: &Path, message: &str) -> String {
        let clone = temp.join(format!("clone-{}", message.replace(' ', "-")));
        git(temp, &["clone", "-q", "-b", "trunk", temp.join("origin.git").to_str().unwrap(), clone.to_str().unwrap()]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&clone, &["push", "-q", "origin", "HEAD:trunk"]);
        git(&clone, &["rev-parse", "HEAD"])
    }

    /// The latest remote base fetches origin's default branch and starts at
    /// the origin commit the fetch leaves in that ref, not at the stale
    /// remote-tracking ref, the local branch or the primary checkout. Only
    /// that one remote-tracking ref moves.
    #[tokio::test]
    async fn the_latest_remote_base_fetches_and_starts_at_the_fetched_commit() {
        let (temp, repo, stale) = cloned_repo();
        let path = repo.to_str().unwrap();
        let newer = advance_origin(temp.path(), "remote only");
        git(&repo, &["checkout", "-q", "-b", "feature"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local work"]);
        let local_trunk = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        let feature = git(&repo, &["rev-parse", "HEAD"]);

        let shown = resolve_base_as_fetched(path, Some(&local("trunk")), BaseSync::FetchRemote).await.unwrap();
        assert_eq!(shown.commit, stale, "nothing is fetched to show it");

        let base = resolve_new_task_base(path, Some(&preferring("trunk")), BaseSync::FetchRemote).await.unwrap();
        assert_eq!(base, ResolvedBase { branch: "trunk".into(), commit: newer.clone(), source: BaseSource::Remote });
        assert_eq!(git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]), newer);
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/trunk"]), local_trunk, "the local branch is not moved");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), feature, "the primary checkout is not touched");
        assert_eq!(git(&repo, &["tag", "--list"]), "", "no tags come along");
    }

    /// `origin/HEAD` naming a branch not fetched yet is enough: the branch
    /// is fetched.
    #[tokio::test]
    async fn the_latest_remote_base_fetches_a_default_branch_never_fetched_before() {
        let (_temp, repo, tip) = cloned_repo();
        git(&repo, &["update-ref", "-d", "refs/remotes/origin/trunk"]);
        let base = resolve_new_task_base(repo.to_str().unwrap(), None, BaseSync::FetchRemote).await.unwrap();
        assert_eq!(base.commit, tip);
    }

    /// A fetch that fails refuses the task saying so, and neither the stale
    /// remote-tracking ref nor the project's local base is used instead.
    #[tokio::test]
    async fn a_failed_fetch_refuses_the_task_without_falling_back() {
        let (temp, repo, stale) = cloned_repo();
        let path = repo.to_str().unwrap();
        git(&repo, &["remote", "set-url", "origin", temp.path().join("gone.git").to_str().unwrap()]);

        for base in [None, Some(local("trunk")), Some(preferring("trunk"))] {
            let refused = resolve_new_task_base(path, base.as_ref(), BaseSync::FetchRemote).await.unwrap_err();
            assert!(refused.contains("fetching it failed"), "{refused}");
            assert!(refused.contains("no other base was used"), "{refused}");
        }
        assert_eq!(git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]), stale);
        // The local base revision is still there for the person to choose.
        assert_eq!(resolve_new_task_base(path, Some(&local("trunk")), BaseSync::Local).await.unwrap().commit, stale);
    }

    /// With no default branch recorded for origin, or no origin, the latest
    /// remote base is refused rather than replaced by the local base, and a
    /// remote of another name is never read.
    #[tokio::test]
    async fn the_latest_remote_base_needs_origin_and_its_default_branch() {
        let (_temp, repo, tip) = cloned_repo();
        let path = repo.to_str().unwrap();
        git(&repo, &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        let refused = resolve_new_task_base(path, Some(&local("trunk")), BaseSync::FetchRemote).await.unwrap_err();
        assert!(refused.contains("git remote set-head origin --auto"), "{refused}");
        assert!(check_latest_remote_base(path).await.is_err());

        git(&repo, &["update-ref", "refs/remotes/upstream/trunk", &tip]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/upstream/trunk"]);
        let refused = resolve_new_task_base(path, None, BaseSync::FetchRemote).await.unwrap_err();
        assert!(refused.contains("not at a branch of origin"), "{refused}");

        git(&repo, &["remote", "rename", "origin", "upstream2"]);
        let refused = resolve_new_task_base(path, Some(&local("trunk")), BaseSync::FetchRemote).await.unwrap_err();
        assert!(refused.contains("no remote named origin"), "{refused}");
    }

    /// Local work SlashIt integrated and origin lacks is not silently left
    /// behind by the latest remote base either.
    #[tokio::test]
    async fn the_latest_remote_base_keeps_the_guard_for_integrated_local_work() {
        let (_temp, repo, _) = cloned_repo();
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "integrated"]);
        let local_tip = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["update-ref", &super::super::integration::marker_ref("trunk"), &local_tip]);
        let refused = resolve_new_task_base(repo.to_str().unwrap(), None, BaseSync::FetchRemote).await.unwrap_err();
        assert!(refused.contains("integrated"), "{refused}");
    }

    /// The local base revision fetches nothing: a stale remote-tracking ref
    /// stays where it is and is the base for a project that did not choose
    /// its local branch, and a chosen local branch that is stale or has
    /// diverged from origin is used exactly as it is.
    #[tokio::test]
    async fn the_local_base_revision_fetches_nothing_and_uses_a_stale_or_diverged_branch_as_is() {
        let (temp, repo, stale) = cloned_repo();
        let path = repo.to_str().unwrap();
        let newer = advance_origin(temp.path(), "remote only");

        let base = resolve_new_task_base(path, Some(&local("trunk")), BaseSync::Local).await.unwrap();
        assert_eq!((base.commit.as_str(), base.source), (stale.as_str(), BaseSource::Remote));
        assert_eq!(git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]), stale, "nothing was fetched");

        // Stale: the chosen local branch is behind origin, which has `newer`.
        let base = resolve_new_task_base(path, Some(&preferring("trunk")), BaseSync::Local).await.unwrap();
        assert_eq!((base.commit.as_str(), base.source), (stale.as_str(), BaseSource::Local));

        // Diverged: local work origin lacks, and origin's work fetched.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "local only"]);
        let local_tip = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["fetch", "-q", "origin"]);
        assert_eq!(git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]), newer);
        let base = resolve_new_task_base(path, Some(&preferring("trunk")), BaseSync::Local).await.unwrap();
        assert_eq!((base.commit.as_str(), base.source), (local_tip.as_str(), BaseSource::Local));
        assert_ne!(base.commit, newer);
    }

    /// A remote-tracking destination that is a symbolic ref to a local
    /// branch would make the fetch move that branch. The fetch is refused
    /// before it runs, so unpublished local commits stay where they are,
    /// and no other base is used.
    #[tokio::test]
    async fn a_symbolic_tracking_destination_is_refused_and_the_local_branch_is_kept() {
        let (temp, repo, _) = cloned_repo();
        let path = repo.to_str().unwrap();
        advance_origin(temp.path(), "remote only");
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "unpublished"]);
        let unpublished = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["checkout", "-q", "--detach"]);
        git(&repo, &["symbolic-ref", "refs/remotes/origin/trunk", "refs/heads/trunk"]);

        // `origin/HEAD` resolves through the chain to the local branch, which
        // already refuses; the destination is checked on its own too, for
        // a default branch named by JJ's `trunk()` instead.
        let refused = resolve_new_task_base(path, None, BaseSync::FetchRemote).await.unwrap_err();
        assert!(refused.contains("not at a branch of origin"), "{refused}");
        let refused = refuse_a_symbolic_tracking_ref(&repo, path, "trunk").await.unwrap_err();
        assert!(refused.contains("symbolic ref to refs/heads/trunk"), "{refused}");
        assert!(refused.contains("no other base was used"), "{refused}");
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/trunk"]), unpublished, "the local branch is not moved");
        assert!(remote_base_awaiting_fetch(path).await.unwrap().is_none(), "refused, not pending");
    }

    /// A fetch mapping configured for origin that writes origin's branches
    /// onto local ones plays no part: only `refs/remotes/origin/<D>` is
    /// updated and an unpublished local commit stays on the local branch.
    #[tokio::test]
    async fn a_configured_fetch_mapping_onto_local_branches_moves_no_local_branch() {
        let (temp, repo, _) = cloned_repo();
        let path = repo.to_str().unwrap();
        let newer = advance_origin(temp.path(), "remote only");
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "unpublished"]);
        let unpublished = git(&repo, &["rev-parse", "refs/heads/trunk"]);
        git(&repo, &["checkout", "-q", "--detach"]);
        git(&repo, &["config", "--add", "remote.origin.fetch", "+refs/heads/*:refs/heads/*"]);

        let base = resolve_new_task_base(path, None, BaseSync::FetchRemote).await.unwrap();
        assert_eq!(base.commit, newer);
        assert_eq!(git(&repo, &["rev-parse", "refs/remotes/origin/trunk"]), newer);
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/trunk"]), unpublished, "the local branch is not moved");
    }

    /// Several new tasks of one project starting together each fetch the
    /// same branch. None is refused for the others' fetches, and each
    /// starts at the commit origin has.
    #[tokio::test]
    async fn concurrent_starts_under_the_latest_remote_base_all_resolve() {
        let (temp, repo, _) = cloned_repo();
        let path = repo.to_str().unwrap().to_string();
        let newer = advance_origin(temp.path(), "remote only");
        let starts = (0..6).map(|_| {
            let path = path.clone();
            tokio::spawn(async move { resolve_new_task_base(&path, None, BaseSync::FetchRemote).await })
        });
        for start in futures::future::join_all(starts).await {
            assert_eq!(start.unwrap().unwrap().commit, newer);
        }
    }

    /// Origin's default branch named but never fetched is pending, not a
    /// refusal: the start fetches it.
    #[tokio::test]
    async fn a_remote_base_never_fetched_is_pending() {
        let (_temp, repo, _) = cloned_repo();
        let path = repo.to_str().unwrap();
        assert_eq!(remote_base_awaiting_fetch(path).await.unwrap(), None, "fetched already");
        git(&repo, &["update-ref", "-d", "refs/remotes/origin/trunk"]);
        assert_eq!(remote_base_awaiting_fetch(path).await.unwrap().as_deref(), Some("trunk"));
        // `readiness` runs `jj --version` to answer `jj_available`. A fake
        // `jj` another test installed would record that call in its own log,
        // so hold `PATH_LOCK` while it runs: no fixture can be on `PATH`,
        // and no fixture's invocation count changes because of this test.
        let _path = crate::test_helpers::PATH_LOCK.lock().await;
        let ready = super::super::readiness::readiness(path, None, BaseSync::FetchRemote).await.unwrap();
        assert_eq!((ready.base, ready.blocked, ready.pending_fetch.as_deref()), (None, None, Some("trunk")));
    }

    /// The policy is stored only when it is not the default, so a project
    /// record written by a build that predates it reads the same.
    #[test]
    fn the_base_sync_policy_defaults_to_local_and_is_stored_by_name() {
        assert_eq!(BaseSync::default(), BaseSync::Local);
        assert_eq!(serde_json::to_string(&BaseSync::FetchRemote).unwrap(), r#""fetch_remote""#);
        assert_eq!(serde_json::from_str::<BaseSync>(r#""local""#).unwrap(), BaseSync::Local);
    }
}
