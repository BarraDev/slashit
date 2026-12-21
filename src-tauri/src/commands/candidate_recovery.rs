// SPDX-License-Identifier: MPL-2.0
//! Recovering an unapproved, unpublished Task candidate onto a verified base
//! after the dependency it was stacked on was squash-integrated.
//!
//! A Task stacked on a dependency's candidate carries that candidate's
//! commits in its ancestry. When the dependency lands on the default branch
//! as a *squash*, the default branch holds the same work under different
//! commits, so a branch opened from the Task would list the dependency's old
//! commits again. For an unapproved, unpublished candidate that is repairable
//! without touching anything a person decided: replay exactly the Task's own
//! commits (`base_commit..candidate`) onto the integrated default branch, and
//! ask a person to review the result as a new Human Review arrival.
//!
//! Three explicit operations, reached from `slashit recover-candidate` and
//! nothing else (approval and publication never rewrite a candidate):
//!
//! - [`preview`] reads and writes no Task, branch or reference. It reports
//!   the identities Apply must be given back, the paths of the Task's own
//!   delta, the paths the replay would produce, conflicts, the resulting tree
//!   and ancestry, and whether the replay changes only the intended paths.
//!   It simulates the replay commit by commit, as the rebase runs it, with
//!   `git merge-tree --write-tree` and `git commit-tree`, which may leave
//!   unreferenced objects in the object database and nothing else. It
//!   does not fetch: it compares with `refs/remotes/origin/<branch>` as the
//!   repository holds it, so the target is exactly what the person saw.
//! - [`apply`] revalidates every expected identity under the Task's lifecycle
//!   lease and PR side-effect reservation, then runs the steps below. Each
//!   step is written before the next begins and is idempotent, so Apply can
//!   be repeated after any interruption:
//!   1. record the intent (`Intent`) on the Task, durably;
//!   2. create the original-candidate reference (never overwritten);
//!   3. record the replay's reflog marker, then replay the Task's commits
//!      with [`crate::worktree::restack::Restack`];
//!   4. create the recovered-candidate reference and record `Replayed`;
//!   5. in one durable write, move the Task's base and origin to the target,
//!      record a new Human Review arrival and mark the recovery `Recovered`.
//!
//!   Nothing is guessed after an interruption. The branch, the references
//!   and the record are compared: a branch that is exactly the verified
//!   replay of the recorded candidate is adopted; a rebase left in progress
//!   is kept on an explicit hold rather than aborted because an application
//!   lease cannot exclude external Checkout writers; anything else also puts
//!   the recovery on an explicit hold that keeps both candidates, and the Task
//!   refuses every other change until Apply or Rollback settles it
//!   ([`crate::domain::Task::republish_pending_refusal`]).
//! - [`rollback`] restores the original branch tip, base, origin and review
//!   arrival count from the record, before any decision was made on the
//!   recovered candidate and before anything was published. It does not write
//!   Checkout files: Git has no atomic compare-and-restore that excludes an
//!   external editor. The index and files are preserved and may appear as
//!   staged changes after the branch moves back. After approval or publication
//!   recovery is forward-only and rollback refuses. The recovered commit stays
//!   reachable from its own reference.
//!
//! The approval of a Task is never copied: the new arrival has no decision,
//! so the recovered commit needs a fresh approval of exactly that commit
//! (`HumanReviewRecord::binds`), and publication re-verifies the outgoing
//! ancestry ([`verify_outgoing_ancestry`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::task::{
    ActivityKind, CandidateRecovery, CandidateRecoveryPhase, DependencyRequirement,
};
use crate::domain::{BranchOrigin, Task, TaskStatus};
use crate::lifecycle::{ExecutionOwnership, RecordFailure, RecordWriteError};
use crate::worktree::restack::{self, RestackFailure};

/// The identities a person saw in the preview, which Apply must be given
/// back unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Expected {
    /// The candidate: the branch tip being recovered.
    pub candidate: String,
    /// The Task's recorded `base_commit`.
    pub base: String,
    /// The integrated default branch the candidate is replayed onto.
    pub target_branch: String,
    /// The commit of `refs/remotes/origin/<target_branch>`.
    pub target: String,
    /// The Task's structured dependency.
    pub dependency: Uuid,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    /// Apply would recover the candidate as previewed.
    Ready,
    /// Apply would refuse; `refusals` says why.
    Refused,
    /// A recovery was started and not finished; Apply resumes it.
    InProgress,
    /// An unfinished recovery is on an explicit hold (`recovery.hold` says
    /// why). `can_apply` says whether what caused it is resolved now, so a
    /// retry of Apply may continue; `refusals` says what still blocks it.
    Held,
    /// A recovery finished; Apply answers with it and changes nothing.
    Recovered,
}

/// What a recovery would do, read without writing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub task_id: Uuid,
    pub state: PreviewState,
    pub candidate: Option<String>,
    pub base: Option<String>,
    pub branch_origin: Option<BranchOrigin>,
    pub dependency: Option<Uuid>,
    pub dependency_title: Option<String>,
    /// How the dependency's integration into the target was verified.
    pub dependency_integration: Option<String>,
    pub target_branch: Option<String>,
    pub target: Option<String>,
    /// The recorded base is not an ancestor of the target: the historical
    /// ancestry the recovery repairs.
    pub ancestry_mismatch: bool,
    /// The Task's own delta: the paths `base..candidate` changes.
    pub intended_paths: Vec<String>,
    /// The paths the replayed result changes relative to the target.
    pub result_paths: Vec<String>,
    /// Commits that would become empty when replayed onto the target. Apply
    /// refuses these because Git would omit them and the recorded history
    /// would no longer match the approved recovery candidate.
    pub empty_replay_commits: Vec<String>,
    pub conflicts: Vec<String>,
    pub result_tree: Option<String>,
    pub commits: u32,
    /// The result changes exactly the intended paths, and no others.
    pub delta_limited_to_task: bool,
    pub ancestry: Option<String>,
    pub recovery: Option<CandidateRecovery>,
    pub refusals: Vec<String>,
    pub can_apply: bool,
}

impl Preview {
    fn new(task_id: Uuid) -> Self {
        Preview {
            task_id,
            state: PreviewState::Refused,
            candidate: None,
            base: None,
            branch_origin: None,
            dependency: None,
            dependency_title: None,
            dependency_integration: None,
            target_branch: None,
            target: None,
            ancestry_mismatch: false,
            intended_paths: Vec::new(),
            result_paths: Vec::new(),
            empty_replay_commits: Vec::new(),
            conflicts: Vec::new(),
            result_tree: None,
            commits: 0,
            delta_limited_to_task: false,
            ancestry: None,
            recovery: None,
            refusals: Vec::new(),
            can_apply: false,
        }
    }
}

/// The answer to Apply and Rollback.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Outcome {
    pub task_id: Uuid,
    pub recovery: CandidateRecovery,
    /// The operation was already finished; nothing was done.
    pub already_done: bool,
    /// The operation continued one an interruption left unfinished.
    pub resumed: bool,
    /// Additional operator guidance when a successful state transition leaves
    /// preserved Checkout content for inspection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Everything Apply acts on, observed together.
struct Plan {
    repo: PathBuf,
    worktree: PathBuf,
    branch: String,
    candidate: String,
    base: String,
    target_branch: String,
    target: String,
    dependency: Uuid,
    expected_tree: String,
    commits: u32,
    paths: Vec<String>,
    origin: Option<BranchOrigin>,
    arrival: u32,
}

/// Where a test makes the process "die": the operation returns early without
/// cleanup, leaving exactly what a crash at that point would.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum Stage {
    AfterIntent,
    AfterPreserved,
    AfterReplayMarked,
    AfterReplay,
    AfterReplayRecorded,
    AfterRecovered,
    AfterRollbackIntent,
    AfterBranchRestored,
}

#[cfg(test)]
thread_local! {
    pub(crate) static CRASH_AFTER: std::cell::Cell<Option<Stage>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn crash_after(stage: Stage) -> Result<(), String> {
    if CRASH_AFTER.with(|c| c.get()) == Some(stage) {
        return Err(format!("injected crash after {stage:?}"));
    }
    Ok(())
}

pub(crate) fn full_oid(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|c| restack::is_full_object_id(c))
}

pub(crate) async fn task_of(state: &crate::AppState, task_id: Uuid) -> Result<Task, String> {
    state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or_else(|| "Task not found".to_string())
}

/// Why the Task's own records rule a recovery out, without asking Git.
async fn task_refusals(state: &crate::AppState, task: &Task) -> Vec<String> {
    let mut why = Vec::new();
    if task.status != TaskStatus::HumanReview {
        why.push("Only a Task in Human Review can have its candidate recovered.".to_string());
    }
    if task.human_review.current_decision().is_some() {
        why.push(
            "The Task has a Human Review decision in its current arrival (approved or changes \
             requested); a recovery never rewrites a decided candidate."
                .to_string(),
        );
    }
    if task.pr_url.is_some() || task.external_refs.iter().any(|r| r.is_pr()) {
        why.push(
            "The Task has a pull request: recovery is forward-only after publication.".to_string(),
        );
    }
    if task.pr_publication.is_some()
        || task.pr_create_unconfirmed.is_some()
        || task.merged_delivery_hold.is_some()
        || task.pending_republish.is_some()
        || task.local_integration.is_some()
    {
        why.push("The Task has publication or integration state recorded.".to_string());
    }
    if state.task.deliveries.contains(task.id) {
        why.push("A delivery of this Task is in flight.".to_string());
    }
    if task.cleanup_in_flight {
        why.push("An earlier cleanup of this Task's checkout is unfinished.".to_string());
    }
    for refusal in [
        task.worker_recovery_refusal(),
        task.review_fix_residue_refusal(),
    ]
    .into_iter()
    .flatten()
    {
        why.push(refusal);
    }
    if task.branch_name.is_none() || task.worktree_path.is_none() {
        why.push("The Task has no recorded branch and Task Checkout.".to_string());
    }
    if task.dependencies.len() != 1 {
        why.push(format!(
            "The Task must have exactly one structured dependency; it has {}.",
            task.dependencies.len()
        ));
    }
    if let Err(removed) =
        crate::commands::project::refuse_if_task_project_removed(state, task.id).await
    {
        why.push(removed);
    }
    // Ownership is checked in preview() via ownership_read_only_snapshot; apply()
    // validates it through reserve() before calling observe(). No check here so
    // that apply() does not see its own SideEffect reservation as a blocker.
    if let Some(branch) = task.branch_name.as_deref() {
        let tasks = state.task.tasks.read().await;
        let other = tasks.values().find(|t| {
            t.id != task.id
                && (t.branch_name.as_deref() == Some(branch)
                    || matches!(&t.branch_origin, Some(BranchOrigin::Stacked { parent_branch }) if parent_branch == branch))
        });
        if let Some(other) = other {
            why.push(format!(
                "Task \"{}\" ({}) also records branch {branch} or is stacked on it, so its owner is not certain.",
                other.title, other.id
            ));
        }
    }
    why
}

/// Why the Task branch's presence on the push remote rules a recovery out.
/// A branch pushed outside SlashIt (no pull request, no publication record)
/// is still published, so the remote itself is asked; a failed query is a
/// refusal, never read as absence.
async fn push_remote_refusal(dir: &Path, branch: &str) -> Option<String> {
    match crate::commands::pr::branch_head_on_any_push_destination(&dir.to_string_lossy(), branch).await {
        Ok(None) => None,
        Ok(Some(oid)) => Some(format!(
            "Branch {branch} already exists on a push remote (at {oid}): recovery is forward-only after publication."
        )),
        Err(e) => Some(format!(
            "Whether branch {branch} exists on any push remote could not be checked ({e}), so it is not assumed unpublished."
        )),
    }
}

pub(crate) async fn diff_names(repo: &Path, a: &str, b: &str) -> Result<Vec<String>, String> {
    let mut names = restack::git_entries(
        repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--ignore-submodules=none",
            a,
            b,
        ],
    )
    .await?;
    names.sort();
    Ok(names)
}

async fn tree_of(repo: &Path, commit: &str) -> Result<String, String> {
    restack::git_text(
        repo,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )
    .await
}

/// The default branch of `origin` as the repository records it, without
/// asking the network.
async fn origin_default_branch(repo: &Path) -> Result<String, String> {
    let (code, out, _) =
        restack::git_ran(repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]).await?;
    out.strip_prefix("refs/remotes/origin/")
        .filter(|_| code == Some(0))
        .map(str::to_string)
        .ok_or_else(|| {
            "the default branch of origin is not recorded; name the target branch".to_string()
        })
}

/// How the dependency's integration into `target` was verified, or why it
/// was not. The dependency must be a completed Task of the same Project; its
/// approved candidate must be reachable from the target, or the target must
/// hold that candidate's content on every path the candidate changed (a
/// squash). The Task's base must be tied to the dependency's own work.
async fn verify_dependency(
    state: &crate::AppState,
    repo: &Path,
    task: &Task,
    dependency: Uuid,
    base: &str,
    target: &str,
) -> Result<(String, String), String> {
    let dep = task_of(state, dependency)
        .await
        .map_err(|_| "the dependency is not on the board".to_string())?;
    if dep.project_id != task.project_id {
        return Err("the dependency belongs to another Project".to_string());
    }
    if dep.status != TaskStatus::Done {
        return Err(format!(
            "the dependency \"{}\" is not completed ({:?})",
            dep.title, dep.status
        ));
    }
    let approved = dep
        .human_review
        .latest_approved_tip()
        .filter(|c| restack::is_full_object_id(c))
        .ok_or("the dependency has no recorded approved candidate")?
        .to_string();
    if !restack::has_commit(repo, &approved).await? {
        return Err(format!(
            "the dependency's approved candidate {approved} is not in the repository"
        ));
    }
    let dep_base = full_oid(&dep.base_commit)
        .ok_or("the dependency has no recorded base commit")?
        .to_string();
    if !restack::has_commit(repo, &dep_base).await?
        || !restack::is_ancestor(repo, &dep_base, &approved).await?
    {
        return Err(
            "the dependency's recorded base is not an ancestor of its approved candidate".into(),
        );
    }

    // The Task's base must belong to the dependency's work.
    let mut tied = false;
    if let Some(admission) = task.checkout_admission.as_ref() {
        if let Some(entry) = admission
            .dependencies
            .iter()
            .find(|d| d.task_id == dependency)
        {
            if let DependencyRequirement::Commits(commits) = &entry.requirement {
                let mut all = !commits.is_empty();
                for commit in commits {
                    if !restack::has_commit(repo, commit).await?
                        || !restack::is_ancestor(repo, commit, base).await?
                    {
                        all = false;
                        break;
                    }
                }
                tied = all;
            }
        }
    }
    if !tied && !restack::is_ancestor(repo, &dep_base, base).await? {
        return Err(
            "the Task's base cannot be tied to the dependency's work: neither its checkout admission \
             nor the dependency's base is in its ancestry"
                .to_string(),
        );
    }

    if restack::is_ancestor(repo, &approved, target).await? {
        return Ok((
            format!("the dependency's approved candidate {approved} is an ancestor of {target}"),
            dep.title,
        ));
    }
    let dep_paths = diff_names(repo, &dep_base, &approved).await?;
    if dep_paths.is_empty() {
        return Err("the dependency's approved candidate changes nothing, so its integration cannot be shown".into());
    }
    let differing = diff_names(repo, &approved, target).await?;
    if let Some(path) = dep_paths
        .iter()
        .find(|p| differing.binary_search(p).is_ok())
    {
        return Err(format!(
            "the target does not hold the dependency's approved candidate {approved} at {path} (and possibly \
             other paths), so its integration is not verified"
        ));
    }
    Ok((
        format!(
            "squash: {target} holds the dependency's approved candidate {approved} on all {} paths it changed",
            dep_paths.len()
        ),
        dep.title,
    ))
}

/// The replay of `base..tip` onto `target` as Apply's rebase makes it, one
/// commit at a time in order: the final tree, or the paths of the first
/// commit that conflicts. A single merge of the whole range could hide a
/// conflict in an intermediate commit that the rebase would stop at.
///
/// Each step is a `git merge-tree --write-tree` of the commit against its
/// parent; its result becomes an unreferenced commit (`git commit-tree`) that
/// the next step merges onto, because Git before 2.45 does not take a bare
/// tree there. No reference, index or checkout is touched.
async fn merge_preview(
    repo: &Path,
    base: &str,
    target: &str,
    tip: &str,
) -> Result<(Option<String>, Vec<String>, Vec<String>), String> {
    let mut onto = target.to_string();
    let mut tree = None;
    let mut empty_commits = Vec::new();
    for commit in restack::commits_in(repo, base, tip).await? {
        let merge_base = format!("--merge-base={commit}^");
        let (code, out, err) = restack::git_ran(
            repo,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                &merge_base,
                &onto,
                &commit,
            ],
        )
        .await?;
        let step = match code {
            Some(0) => out
                .lines()
                .next()
                .map(str::to_string)
                .ok_or("git merge-tree wrote no tree")?,
            Some(1) => {
                return Ok((
                    None,
                    out.lines()
                        .skip(1)
                        .filter(|l| !l.is_empty())
                        .map(str::to_string)
                        .collect(),
                    empty_commits,
                ));
            }
            _ => return Err(format!("git merge-tree failed: {err}")),
        };
        if tree_of(repo, &onto).await? == step {
            empty_commits.push(commit);
        }
        onto = restack::git_text(
            repo,
            &[
                "-c",
                "user.name=SlashIt",
                "-c",
                "user.email=slashit@localhost",
                "commit-tree",
                "--no-gpg-sign",
                "-p",
                &onto,
                "-m",
                "candidate recovery preview step",
                &step,
            ],
        )
        .await?;
        tree = Some(step);
    }
    Ok((tree, Vec::new(), empty_commits))
}

/// Paths touched by more than one commit. Until recovery has a way to prove
/// line-level history integrity, refuse repeated paths so a later commit
/// cannot hide an earlier change from the final PR diff.
async fn repeated_history_paths(repo: &Path, base: &str, tip: &str) -> Result<Vec<String>, String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut repeated = std::collections::BTreeSet::new();
    for commit in restack::commits_in(repo, base, tip).await? {
        let paths = restack::git_entries(
            repo,
            &[
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-z",
                "-r",
                "--no-renames",
                commit.as_str(),
            ],
        )
        .await?;
        for path in paths {
            if !seen.insert(path.clone()) {
                repeated.insert(path);
            }
        }
    }
    Ok(repeated.into_iter().collect())
}

/// Observe everything a recovery depends on and nothing else; never writes.
async fn observe(
    state: &crate::AppState,
    task_id: Uuid,
    requested_target: Option<&str>,
) -> Result<(Preview, Option<Plan>), String> {
    let task = task_of(state, task_id).await?;
    let mut p = Preview::new(task_id);
    p.recovery = task.candidate_recovery.clone();
    p.base = task.base_commit.clone();
    p.branch_origin = task.branch_origin.clone();
    p.dependency = task.dependencies.first().copied();
    p.refusals = task_refusals(state, &task).await;

    let (Some(branch), Some(worktree)) = (task.branch_name.clone(), task.worktree_path.clone())
    else {
        return Ok((p, None));
    };
    let git_facts = observe_git(state, &task, &branch, &worktree, requested_target, &mut p).await;
    match git_facts {
        Ok(plan) => {
            p.can_apply = p.refusals.is_empty() && plan.is_some();
            if p.can_apply {
                p.state = PreviewState::Ready;
            }
            Ok((p, plan))
        }
        Err(e) => {
            p.refusals.push(e);
            Ok((p, None))
        }
    }
}

async fn observe_git(
    state: &crate::AppState,
    task: &Task,
    branch: &str,
    worktree: &str,
    requested_target: Option<&str>,
    p: &mut Preview,
) -> Result<Option<Plan>, String> {
    let branch = crate::worktree::checked_task_branch(branch)?.to_string();
    let repo = PathBuf::from(crate::commands::pr::resolve_repository_dir(state, task.id).await?);
    let worktree = PathBuf::from(worktree);
    if !worktree.is_dir() {
        return Err("the Task Checkout does not exist on disk".to_string());
    }
    checkout_of_repository(&repo, &worktree).await?;
    let branch_ref = format!("refs/heads/{branch}");
    let Some(tip) = restack::exact_ref(&repo, &branch_ref).await? else {
        return Err(format!("{branch_ref} does not exist"));
    };
    p.candidate = Some(tip.clone());
    if let Some(refusal) = push_remote_refusal(&repo, &branch).await {
        p.refusals.push(refusal);
    }

    // The Checkout must be this Task's, on its branch, clean and idle.
    let checkout = restack::worktree_state(&worktree).await?;
    if checkout.head_ref.as_deref() != Some(branch_ref.as_str()) || checkout.head != tip {
        p.refusals.push(format!(
            "The Task Checkout does not have {branch} checked out at {tip}."
        ));
    }
    if let Some(operation) = checkout.in_progress {
        p.refusals.push(format!(
            "The Task Checkout is in the middle of a {operation}."
        ));
    }
    if !checkout.uncommitted.is_empty() {
        p.refusals.push(format!(
            "The Task Checkout has uncommitted changes ({}).",
            checkout.uncommitted.join("; ")
        ));
    }
    for other in restack::branches_containing(&repo, &tip)
        .await?
        .into_iter()
        .filter(|b| b != &branch_ref)
    {
        p.refusals.push(format!(
            "Branch {other} contains the candidate, so the owner of the branch is not certain."
        ));
    }

    let Some(base) = full_oid(&task.base_commit).map(str::to_string) else {
        p.refusals
            .push("The Task has no recorded base commit.".to_string());
        return Ok(None);
    };
    if !restack::has_commit(&repo, &base).await?
        || !restack::is_ancestor(&repo, &base, &tip).await?
    {
        p.refusals
            .push("The candidate no longer contains the Task's recorded base commit.".to_string());
        return Ok(None);
    }
    if let Some(merge) = restack::merges_between(&repo, &base, &tip).await?.first() {
        p.refusals.push(format!(
            "The candidate has a merge commit of its own ({merge}), which a replay would flatten."
        ));
    }

    let target_branch = match requested_target {
        Some(name) => name.to_string(),
        None => origin_default_branch(&repo).await?,
    };
    let target_branch = crate::worktree::checked_task_branch(&target_branch)?.to_string();
    p.target_branch = Some(target_branch.clone());
    let tracking = format!("refs/remotes/origin/{target_branch}");
    let Some(target) = restack::exact_ref(&repo, &tracking).await? else {
        p.refusals.push(format!(
            "{tracking} does not exist; fetch {target_branch} from origin first."
        ));
        return Ok(None);
    };
    p.target = Some(target.clone());
    p.ancestry_mismatch = !restack::is_ancestor(&repo, &base, &target).await?;
    if !p.ancestry_mismatch {
        p.refusals.push(format!(
            "The Task's base {base} is already an ancestor of {target}; there is no ancestry to recover."
        ));
    }

    let dependency = task.dependencies.first().copied();
    if let Some(dependency) = dependency.filter(|_| task.dependencies.len() == 1) {
        match verify_dependency(state, &repo, task, dependency, &base, &target).await {
            Ok((how, title)) => {
                p.dependency_title = Some(title);
                p.dependency_integration = Some(how);
            }
            Err(why) => p
                .refusals
                .push(format!("Dependency integration is not verified: {why}.")),
        }
    }

    p.intended_paths = diff_names(&repo, &base, &tip).await?;
    let repeated_paths = repeated_history_paths(&repo, &base, &tip).await?;
    if !repeated_paths.is_empty() {
        p.refusals.push(format!(
            "More than one candidate commit changes {}; recovery cannot prove that intermediate edits are visible in the final diff, so preserve this candidate and use a separately reviewed recovery path.",
            repeated_paths.join(", ")
        ));
    }
    p.commits = restack::commits_in(&repo, &base, &tip).await?.len() as u32;
    let (tree, conflicts, empty_commits) = merge_preview(&repo, &base, &target, &tip).await?;
    p.conflicts = conflicts;
    p.empty_replay_commits = empty_commits;
    if !p.empty_replay_commits.is_empty() {
        p.refusals.push(format!(
            "Replaying would make commit(s) {} empty, which Apply cannot preserve; no candidate was changed.",
            p.empty_replay_commits.join(", ")
        ));
    }
    if !p.conflicts.is_empty() {
        p.refusals.push(format!(
            "Replaying the candidate onto {target} conflicts in {}.",
            p.conflicts.join(", ")
        ));
    }
    if let Some(tree) = tree.as_ref() {
        p.result_paths = diff_names(&repo, &target, tree).await?;
        p.delta_limited_to_task = p.result_paths == p.intended_paths;
        if !p.delta_limited_to_task {
            p.refusals.push(
                "The replayed result does not change exactly the paths of the Task's own delta, so it may \
                 carry or lose unrelated changes."
                    .to_string(),
            );
        }
        p.ancestry = Some(format!(
            "{target} <- {} replayed commit(s) of {base}..{tip}; resulting tree {tree}",
            p.commits
        ));
    }
    p.result_tree = tree.clone();

    let (Some(dependency), Some(expected_tree)) = (dependency, tree) else {
        return Ok(None);
    };
    Ok(Some(Plan {
        repo,
        worktree,
        branch,
        candidate: tip,
        base,
        target_branch,
        target,
        dependency,
        expected_tree,
        commits: p.commits,
        paths: p.intended_paths.clone(),
        origin: task.branch_origin.clone(),
        arrival: task.human_review.arrivals,
    }))
}

/// Read what [`apply`] would do. Writes no Task, branch or reference.
pub async fn preview(
    state: &crate::AppState,
    task_id: Uuid,
    target_branch: Option<&str>,
) -> Result<Preview, String> {
    let mut p = preview_recovery_state(state, task_id, target_branch).await?;
    // Every state Apply could act on shares one ownership rule with Apply's
    // admission ([`ownership_blockers`]), so no return path advertises Apply
    // that `reserve_under` would refuse. Read-only: no lease, no settlement.
    if p.state != PreviewState::Recovered {
        let blockers = ownership_blockers(state, task_id).await;
        if !blockers.is_empty() {
            p.refusals.extend(blockers);
            p.can_apply = false;
            if p.state == PreviewState::Ready {
                p.state = PreviewState::Refused;
            }
        }
    }
    Ok(p)
}

/// What ownership or an incomplete Stop would make Apply refuse, read without
/// writing or settling anything. Empty with no executor attached. Apply
/// re-reads the same facts under the Task's lease in [`reserve_under`].
pub(crate) async fn ownership_blockers(state: &crate::AppState, task_id: Uuid) -> Vec<String> {
    let Some(executor) = state.executor.get() else {
        return Vec::new();
    };
    let mut why: Vec<String> = executor
        .ownership_read_only_snapshot(task_id)
        .await
        .describe()
        .into_iter()
        .map(|d| {
            format!("The Task is currently owned by {d}; Apply will refuse until ownership ends.")
        })
        .collect();
    if executor.has_pending_stop(task_id) {
        why.push("A Stop for the Task is not complete; Apply will refuse until it is.".to_string());
    }
    why
}

async fn preview_recovery_state(
    state: &crate::AppState,
    task_id: Uuid,
    target_branch: Option<&str>,
) -> Result<Preview, String> {
    let task = task_of(state, task_id).await?;
    if let Some(recovery) = task.candidate_recovery.as_ref() {
        let mut p = Preview::new(task_id);
        p.recovery = Some(recovery.clone());
        match recovery.phase {
            CandidateRecoveryPhase::Recovered => {
                p.state = PreviewState::Recovered;
                return Ok(p);
            }
            CandidateRecoveryPhase::Intent | CandidateRecoveryPhase::Replayed => {
                match recovery.hold.as_ref() {
                    None => {
                        p.state = PreviewState::InProgress;
                        p.can_apply = true;
                        return Ok(p);
                    }
                    Some(reason) => {
                        p.state = PreviewState::Held;
                        p.refusals = held_recovery_refusals(state, &task, recovery).await;
                        if !p.refusals.is_empty() {
                            p.refusals
                                .insert(0, format!("The recovery is on hold: {reason}."));
                        }
                        p.can_apply = p.refusals.is_empty();
                        return Ok(p);
                    }
                }
            }
            CandidateRecoveryPhase::RollingBack => {
                if let Some(reason) = recovery.hold.as_ref() {
                    p.state = PreviewState::Held;
                    p.refusals = held_recovery_refusals(state, &task, recovery).await;
                    if !p.refusals.is_empty() {
                        p.refusals
                            .insert(0, format!("The rollback is on hold: {reason}."));
                    }
                } else {
                    p.state = PreviewState::InProgress;
                    p.refusals.push(
                        "A rollback is unfinished; run rollback again to finish it.".to_string(),
                    );
                }
                return Ok(p);
            }
            CandidateRecoveryPhase::RolledBack => {}
        }
    }
    let (p, _plan) = observe(state, task_id, target_branch).await?;
    Ok(p)
}

/// What would still stop Apply from continuing the held recovery `rec`, read
/// without writing: the preconditions [`advance`] checks before it records
/// anything. Empty means the cause of the hold is resolved and a retry may
/// continue; Apply revalidates all of it again under the Task's lease.
async fn held_recovery_refusals(
    state: &crate::AppState,
    task: &Task,
    rec: &CandidateRecovery,
) -> Vec<String> {
    let ctx = match Ctx::of(state, task, rec).await {
        Ok(ctx) => ctx,
        Err(e) => return vec![format!("The recovery cannot continue: {e}.")],
    };
    let mut why = Vec::new();
    if let Some(refusal) = push_remote_refusal(&ctx.repo, &rec.branch).await {
        why.push(refusal);
    }
    let mut keep =
        |refname: &str, oid: &str, what: &str, held: Result<Option<String>, String>| match held {
            Ok(Some(held)) if held != oid => {
                why.push(format!("{refname} holds {held}, not the {what} {oid}."))
            }
            Ok(_) => {}
            Err(e) => why.push(format!("{refname} cannot be read: {e}.")),
        };
    keep(
        &rec.original_ref,
        &rec.original_tip,
        "original candidate",
        restack::exact_ref(&ctx.repo, &rec.original_ref).await,
    );
    if let Some(recovered) = rec.recovered_tip.as_deref() {
        keep(
            &rec.recovered_ref,
            recovered,
            "recovered candidate",
            restack::exact_ref(&ctx.repo, &rec.recovered_ref).await,
        );
    }
    let branch_ref = format!("refs/heads/{}", rec.branch);
    let tip = match restack::exact_ref(&ctx.repo, &branch_ref).await {
        Ok(Some(tip)) => tip,
        Ok(None) => {
            why.push(format!("{branch_ref} is missing."));
            return why;
        }
        Err(e) => {
            why.push(format!("{branch_ref} cannot be read: {e}."));
            return why;
        }
    };
    match rec.phase {
        CandidateRecoveryPhase::Intent if tip == rec.original_tip => {
            if full_oid(&rec.original_base_commit).is_none() {
                why.push("The record has no base commit.".to_string());
            }
            if let Err(e) = require_idle_checkout(&ctx, rec, &tip).await {
                why.push(format!("{}.", capitalized(&e)));
            }
            let backup = restack::backup_ref(task.id);
            match restack::exact_ref(&ctx.repo, &backup).await {
                Ok(Some(held)) if held != rec.original_tip => why.push(format!(
                    "{backup} holds {held}, which this recovery does not own."
                )),
                Ok(_) => {}
                Err(e) => why.push(format!("{backup} cannot be read: {e}.")),
            }
        }
        CandidateRecoveryPhase::Intent => {
            if !is_the_replay(&ctx.repo, rec, &tip).await.unwrap_or(false) {
                why.push(format!("{branch_ref} is at {tip}, which is neither the original candidate nor its verified replay."));
            }
        }
        _ => match rec.recovered_tip.as_deref() {
            Some(recovered) if recovered == tip => {}
            Some(recovered) => why.push(format!(
                "{branch_ref} is at {tip} but the recovered candidate is {recovered}."
            )),
            None => why.push("The record has no recovered candidate.".to_string()),
        },
    }
    why
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Reserves the Task for a recovery write, for a caller that already holds its
/// lifecycle `lease`.
/// Settling retained trees can end their processes, so it runs only under it.
async fn reserve_under(
    state: &crate::AppState,
    task_id: Uuid,
    lease: crate::lifecycle::LifecycleLease,
) -> Result<
    (
        crate::lifecycle::LifecycleLease,
        Option<crate::queue::PrHelperLease>,
    ),
    String,
> {
    let Some(executor) = state.executor.get() else {
        return Ok((lease, None));
    };
    // Eligibility reads ownership without settling it: observing never ends a
    // process or releases a retained tree. The poll pass releases a tree its
    // supervisor confirmed, under this same lease, and a later Apply proceeds.
    let snapshot = executor.ownership_read_only_snapshot(task_id).await;
    if !snapshot.is_clear() {
        let lines = snapshot.describe();
        return Err(format!(
            "The Task is owned and cannot be recovered: {}. Nothing was changed.",
            lines.join("; ")
        ));
    }
    // A Stop that is not complete still owes its status settlement, or the
    // confirmation that it is durable. Recovery does not overtake it.
    if executor.has_pending_stop(task_id) {
        return Err(
            "A Stop for the Task is not complete and cannot be bypassed by a recovery. Nothing was changed."
                .to_string(),
        );
    }
    let reservation = executor.begin_republish_under_lease(task_id).await?;
    Ok((lease, Some(reservation)))
}

/// Why a recovery write did not durably record its change.
#[derive(Debug)]
pub(crate) enum WriteFailure {
    /// The board file was not replaced: nothing was recorded anywhere.
    NotPublished(String),
    /// The board file holds the change, and memory adopted it, but its
    /// durability is unconfirmed: it may be lost if the computer stops before
    /// the next successful save. No Git step that depends on it may run.
    PublishedNotDurable(String),
    /// The Task no longer matched what the change requires; nothing was written.
    Changed,
}

impl WriteFailure {
    pub(crate) fn is_published(&self) -> bool {
        matches!(self, Self::PublishedNotDurable(_))
    }
}

impl std::fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPublished(e) => write!(f, "the Task could not be saved: {e}"),
            Self::PublishedNotDurable(e) => {
                write!(
                    f,
                    "the change is in place but its durability is unconfirmed: {e}"
                )
            }
            Self::Changed => f.write_str(
                "the Task changed while the recovery was running, so nothing was recorded",
            ),
        }
    }
}

/// Run `change` on the Task in one durable write; `false` from it, or a Task
/// that is gone, writes nothing and is an error. A write that replaced the
/// board but could not confirm it durable is reported as such, never as
/// success and never as "nothing was recorded".
pub(crate) async fn write<F>(state: &crate::AppState, task_id: Uuid, change: F) -> Result<(), WriteFailure>
where
    F: Fn(&mut Task) -> bool + Send + Sync,
{
    let applied = AtomicBool::new(false);
    let revise = |staged: &mut std::collections::HashMap<Uuid, Task>| {
        let changed = staged.get_mut(&task_id).is_some_and(&change);
        if changed {
            applied.store(true, Ordering::SeqCst);
        }
        changed
    };
    match crate::lifecycle::record_committed_if_changed(&state.task.tasks, &state.storage, task_id, &revise).await {
        // The aggregate result of this very write: the file's entry, the
        // entries of directories the write created, and the board directory.
        // A board save reports success on a filesystem that cannot
        // synchronize one of them; that is not a confirmed durable record.
        Ok(Some(committed)) if committed.is_fully_durable() => Ok(()),
        Ok(Some(_)) => Err(WriteFailure::PublishedNotDurable(
            "a directory entry of the Task board could not be synchronized, so the recovery record cannot be confirmed durable; no recovery step was taken"
                .to_string(),
        )),
        Ok(None) => Err(WriteFailure::Changed),
        // A refused change writes nothing, whatever the save would have said.
        Err(_) if !applied.load(Ordering::SeqCst) => Err(WriteFailure::Changed),
        Err(RecordFailure::TaskAbsent(e) | RecordFailure::Write(RecordWriteError::NotPublished(e))) => {
            Err(WriteFailure::NotPublished(e))
        }
        Err(RecordFailure::Write(RecordWriteError::PublishedNotDurable(e))) => Err(WriteFailure::PublishedNotDurable(e)),
    }
}

/// Confirm that recovery `id`, as recorded in `phase`, is durable before
/// anything depends on it: a resumed recovery about to move Git, or an
/// idempotent retry about to report a finished one. A previous write may have
/// replaced the board without confirming it durable, and memory adopted it.
/// A successful save of the same board is that confirmation.
async fn confirm_durable(
    state: &crate::AppState,
    task_id: Uuid,
    id: Uuid,
    phase: CandidateRecoveryPhase,
) -> Result<(), WriteFailure> {
    write(state, task_id, move |t| {
        t.candidate_recovery
            .as_ref()
            .is_some_and(|r| r.id == id && r.phase == phase)
    })
    .await
}

fn matches_expected(rec: &CandidateRecovery, e: &Expected) -> bool {
    rec.original_tip == e.candidate
        && rec.original_base_commit.as_deref() == Some(e.base.as_str())
        && rec.target_branch == e.target_branch
        && rec.target_oid == e.target
        && rec.dependency == e.dependency
}

fn plan_mismatch(plan: &Plan, e: &Expected) -> Vec<String> {
    let mut why = Vec::new();
    let mut check = |name: &str, expected: &str, now: &str| {
        if expected != now {
            why.push(format!(
                "{name} changed since the preview: expected {expected}, now {now}"
            ));
        }
    };
    check("the candidate", &e.candidate, &plan.candidate);
    check("the recorded base", &e.base, &plan.base);
    check("the target branch", &e.target_branch, &plan.target_branch);
    check("the target revision", &e.target, &plan.target);
    check(
        "the dependency",
        &e.dependency.to_string(),
        &plan.dependency.to_string(),
    );
    why
}

/// The refusal Apply gives before it settles anything, when it can decide from
/// the Task record and a read-only observation alone. Settling retained trees
/// can end their processes, so an Apply that will be refused must not reach it.
/// `None` means Apply may proceed to [`reserve_under`].
async fn apply_refusal_before_settlement(
    state: &crate::AppState,
    task_id: Uuid,
    expected: &Expected,
) -> Result<Option<String>, String> {
    let task = task_of(state, task_id).await?;
    let mismatch_message =
        "A recovery is recorded for different identities than the ones given; nothing was changed.";
    match task.candidate_recovery.as_ref() {
        Some(rec) if rec.is_recovered() => {
            return Ok((!matches_expected(rec, expected)).then(|| mismatch_message.to_string()));
        }
        Some(rec) if rec.phase == CandidateRecoveryPhase::RollingBack => {
            return Ok(Some(
                "A rollback of this recovery is unfinished; run rollback again to finish it."
                    .to_string(),
            ));
        }
        Some(rec) if rec.is_unfinished() => {
            return Ok((!matches_expected(rec, expected)).then(|| mismatch_message.to_string()));
        }
        _ => {}
    }
    let (preview, plan) = observe(state, task_id, Some(&expected.target_branch)).await?;
    let Some(plan) = plan.filter(|_| preview.refusals.is_empty()) else {
        return Ok(Some(format!(
            "The candidate was not recovered, and nothing was changed: {}",
            preview.refusals.join(" ")
        )));
    };
    // A stale identity is refused here too, before settlement, so a refused
    // Apply leaves retained owners registered.
    let mismatch = plan_mismatch(&plan, expected);
    Ok((!mismatch.is_empty()).then(|| {
        format!(
            "The preview no longer matches, so nothing was changed: {}. Preview again.",
            mismatch.join("; ")
        )
    }))
}

/// Recover the candidate, or continue a recovery an interruption left
/// unfinished. See the module documentation.
pub async fn apply(
    state: &crate::AppState,
    task_id: Uuid,
    expected: &Expected,
) -> Result<Outcome, String> {
    // The eligibility and identity checks and the settlement share one lease,
    // so nothing can change between the decision and the settlement it allows.
    let lease = crate::commands::project::lease_active_task(state, task_id).await?;
    if let Some(refusal) = apply_refusal_before_settlement(state, task_id, expected).await? {
        return Err(refusal);
    }
    let (_lease, _reservation) = reserve_under(state, task_id, lease).await?;
    let task = task_of(state, task_id).await?;
    let mismatch_message =
        "A recovery is recorded for different identities than the ones given; nothing was changed.";
    match task.candidate_recovery.clone() {
        Some(rec) if rec.is_recovered() => {
            if !matches_expected(&rec, expected) {
                return Err(mismatch_message.to_string());
            }
            confirm_durable(state, task_id, rec.id, rec.phase).await.map_err(|e| {
                format!("The recovery is recorded as finished, but that record could not be confirmed durable ({e}); apply again to confirm it.")
            })?;
            let ctx = Ctx::of(state, &task, &rec).await?;
            retire_own_backup(
                &ctx.repo,
                task_id,
                &rec,
                "The recovery is recorded as finished",
            )
            .await?;
            return Ok(Outcome {
                task_id,
                recovery: rec,
                already_done: true,
                resumed: false,
                notice: None,
            });
        }
        Some(rec) if rec.phase == CandidateRecoveryPhase::RollingBack => {
            return Err(
                "A rollback of this recovery is unfinished; run rollback again to finish it."
                    .to_string(),
            );
        }
        Some(rec) if rec.is_unfinished() => {
            if !matches_expected(&rec, expected) {
                return Err(mismatch_message.to_string());
            }
            let ctx = Ctx::of(state, &task, &rec).await.map_err(|e| {
                format!("The recovery was not continued, and nothing was changed: {e}")
            })?;
            if let Some(refusal) = push_remote_refusal(&ctx.repo, &rec.branch).await {
                return Err(hold(
                    state,
                    task_id,
                    &rec,
                    format!(
                        "{refusal} Do not delete or rewrite the remote branch. Preserve the local references and reconcile through the existing PR or a separately reviewed candidate."
                    ),
                )
                .await);
            }
            // No Git step runs on a recorded phase that is not confirmed durable.
            confirm_durable(state, task_id, rec.id, rec.phase).await.map_err(|e| {
                format!("The recovery was not continued, and no Git change was made: its recorded state could not be confirmed durable ({e}).")
            })?;
            let done = advance(state, task_id, &ctx, rec).await?;
            return Ok(Outcome {
                task_id,
                recovery: done,
                already_done: false,
                resumed: true,
                notice: None,
            });
        }
        _ => {}
    }

    let (preview, plan) = observe(state, task_id, Some(&expected.target_branch)).await?;
    let Some(plan) = plan.filter(|_| preview.refusals.is_empty()) else {
        return Err(format!(
            "The candidate was not recovered, and nothing was changed: {}",
            preview.refusals.join(" ")
        ));
    };
    let mismatch = plan_mismatch(&plan, expected);
    if !mismatch.is_empty() {
        return Err(format!(
            "The preview no longer matches, so nothing was changed: {}. Preview again.",
            mismatch.join("; ")
        ));
    }

    let id = Uuid::new_v4();
    let rec = CandidateRecovery {
        id,
        phase: CandidateRecoveryPhase::Intent,
        hold: None,
        branch: plan.branch.clone(),
        original_tip: plan.candidate.clone(),
        original_base_commit: Some(plan.base.clone()),
        original_branch_origin: plan.origin.clone(),
        dependency: plan.dependency,
        target_branch: plan.target_branch.clone(),
        target_oid: plan.target.clone(),
        expected_tree: plan.expected_tree.clone(),
        commits: plan.commits,
        paths: plan.paths.clone(),
        original_ref: format!("refs/slashit/candidate-recovery/{task_id}/{id}/original"),
        recovered_ref: format!("refs/slashit/candidate-recovery/{task_id}/{id}/recovered"),
        recovered_tip: None,
        replay_marker: None,
        arrival_before: plan.arrival,
        started_at: chrono::Utc::now(),
        finished_at: None,
    };
    let (branch, base, origin, intent) = (
        plan.branch.clone(),
        plan.base.clone(),
        plan.origin.clone(),
        rec.clone(),
    );
    write(state, task_id, move |t| {
        let free = t.candidate_recovery.as_ref().is_none_or(|r| r.phase == CandidateRecoveryPhase::RolledBack);
        if free
            && t.status == TaskStatus::HumanReview
            && t.human_review.current_decision().is_none()
            && t.human_review.arrivals == intent.arrival_before
            && t.branch_name.as_deref() == Some(branch.as_str())
            && t.base_commit.as_deref() == Some(base.as_str())
            && t.branch_origin == origin
        {
            t.candidate_recovery = Some(intent.clone());
            return true;
        }
        false
    })
    .await
    .map_err(|e| {
        if e.is_published() {
            format!("The recovery intent is recorded but {e}. No Git change was made; apply again to confirm it and continue.")
        } else {
            format!("The recovery was not recorded, so nothing was changed: {e}")
        }
    })?;
    #[cfg(test)]
    crash_after(Stage::AfterIntent)?;

    let ctx = Ctx {
        repo: plan.repo,
        worktree: plan.worktree,
    };
    let done = advance(state, task_id, &ctx, rec).await?;
    Ok(Outcome {
        task_id,
        recovery: done,
        already_done: false,
        resumed: false,
        notice: None,
    })
}

/// Where a recovery's Git work happens.
struct Ctx {
    repo: PathBuf,
    worktree: PathBuf,
}

impl Ctx {
    async fn of(
        state: &crate::AppState,
        task: &Task,
        _rec: &CandidateRecovery,
    ) -> Result<Self, String> {
        let worktree = task
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_dir());
        let worktree = worktree.ok_or("the Task Checkout does not exist on disk")?;
        let repo =
            PathBuf::from(crate::commands::pr::resolve_repository_dir(state, task.id).await?);
        checkout_of_repository(&repo, &worktree).await?;
        Ok(Ctx {
            repo: worktree.clone(),
            worktree,
        })
    }
}

/// Refuse unless `worktree` is a registered linked worktree of the Project
/// repository `repo`: both must share one git common directory, and `repo`'s
/// worktree list must name `worktree` as other than its main worktree. An
/// independent clone with the same branch and commit is not the Task Checkout.
pub(crate) async fn checkout_of_repository(repo: &Path, worktree: &Path) -> Result<(), String> {
    async fn common_dir(dir: &Path) -> Result<PathBuf, String> {
        let common = restack::git_text(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        PathBuf::from(common.trim())
            .canonicalize()
            .map_err(|e| format!("cannot resolve the git directory of {}: {e}", dir.display()))
    }
    let not_ours = || {
        format!(
            "the Task Checkout {} is not a registered worktree of the Project repository {}",
            worktree.display(),
            repo.display()
        )
    };
    if common_dir(repo).await? != common_dir(worktree).await? {
        return Err(not_ours());
    }
    let wanted = worktree.canonicalize().map_err(|e| {
        format!(
            "cannot resolve the Task Checkout {}: {e}",
            worktree.display()
        )
    })?;
    let listed = restack::git_text(repo, &["worktree", "list", "--porcelain"]).await?;
    let linked = listed
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .skip(1) // The first entry is the main worktree, never a Task Checkout.
        .any(|p| Path::new(p).canonicalize().is_ok_and(|p| p == wanted));
    if !linked {
        return Err(not_ours());
    }
    Ok(())
}

/// Put the recovery on an explicit hold that keeps both candidates, and say so.
async fn hold(
    state: &crate::AppState,
    task_id: Uuid,
    rec: &CandidateRecovery,
    why: String,
) -> String {
    let (id, reason) = (rec.id, why.clone());
    let recorded = write(state, task_id, move |t| {
        match t.candidate_recovery.as_mut() {
            Some(r) if r.id == id && r.is_unfinished() => {
                r.hold = Some(reason.clone());
                true
            }
            _ => false,
        }
    })
    .await;
    let state_of_hold = match recorded {
        Ok(()) => "The recovery is on hold".to_string(),
        Err(e) if e.is_published() => format!("The recovery is on hold, but {e}"),
        Err(e) => format!("The recovery stopped but its hold was not recorded ({e})"),
    };
    format!(
        "{state_of_hold} and nothing was guessed: {why}. The Task records original candidate {} and expected reference {}; \
         verify the refs and registered Checkout before retrying Apply or Rollback. The recovered candidate, if there is one, is the branch's tip or {}.",
        rec.original_tip, rec.original_ref, rec.recovered_ref
    )
}

/// Whether `tip` is exactly the verified replay of the recorded candidate.
async fn is_the_replay(repo: &Path, rec: &CandidateRecovery, tip: &str) -> Result<bool, String> {
    let Some(base) = full_oid(&rec.original_base_commit) else {
        return Ok(false);
    };
    if !restack::is_ancestor(repo, &rec.target_oid, tip).await?
        || tree_of(repo, tip).await? != rec.expected_tree
    {
        return Ok(false);
    }
    Ok(
        restack::replay_matches_exactly(repo, base, &rec.original_tip, &rec.target_oid, tip)
            .await
            .is_ok(),
    )
}

async fn require_idle_checkout(ctx: &Ctx, rec: &CandidateRecovery, at: &str) -> Result<(), String> {
    let branch_ref = format!("refs/heads/{}", rec.branch);
    let ws = restack::worktree_state(&ctx.worktree).await?;
    if ws.head_ref.as_deref() != Some(branch_ref.as_str()) || ws.head != at {
        return Err(format!(
            "the Task Checkout does not have {} checked out at {at}",
            rec.branch
        ));
    }
    if let Some(operation) = ws.in_progress {
        return Err(format!(
            "the Task Checkout is in the middle of a {operation}"
        ));
    }
    if !ws.uncommitted.is_empty() {
        return Err(format!(
            "the Task Checkout has uncommitted changes ({})",
            ws.uncommitted.join("; ")
        ));
    }
    Ok(())
}

/// Move only the registered branch reference with compare-and-swap. Never
/// rewrite index or worktree files: the lifecycle lease cannot exclude an
/// external editor, and checking before a destructive restore is not atomic.
async fn move_branch_ref_back(
    ctx: &Ctx,
    rec: &CandidateRecovery,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let branch_ref = format!("refs/heads/{}", rec.branch);
    let (code, _, err) =
        restack::git_ran(&ctx.repo, &["update-ref", &branch_ref, to, from]).await?;
    if code == Some(0) {
        Ok(())
    } else {
        Err(format!(
            "could not move {branch_ref} from {from} back to {to}: {err}"
        ))
    }
}

/// Carry a recovery in `Intent` or `Replayed` to `Recovered`.
async fn advance(
    state: &crate::AppState,
    task_id: Uuid,
    ctx: &Ctx,
    mut rec: CandidateRecovery,
) -> Result<CandidateRecovery, String> {
    let branch_ref = format!("refs/heads/{}", rec.branch);
    if rec.phase == CandidateRecoveryPhase::Intent {
        if let Err(e) =
            restack::ensure_ref_at(&ctx.repo, &rec.original_ref, &rec.original_tip).await
        {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!("the original-candidate reference cannot be kept: {e}"),
            )
            .await);
        }
        #[cfg(test)]
        crash_after(Stage::AfterPreserved)?;

        let tip = match restack::exact_ref(&ctx.repo, &branch_ref).await {
            Ok(Some(tip)) => tip,
            Ok(None) => {
                return Err(hold(state, task_id, &rec, format!("{branch_ref} is missing")).await)
            }
            Err(e) => return Err(hold(state, task_id, &rec, e).await),
        };
        let recovered = if tip == rec.original_tip {
            if let Some(refusal) = push_remote_refusal(&ctx.repo, &rec.branch).await {
                return Err(hold(state, task_id, &rec, refusal).await);
            }
            replay(state, task_id, ctx, &rec).await?
        } else if is_the_replay(&ctx.repo, &rec, &tip).await.unwrap_or(false) {
            // The branch was moved by an earlier run of this very replay and
            // the record never learned of it: the verified replay is adopted.
            tip
        } else {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!("{branch_ref} is at {tip}, which is neither the original candidate nor its verified replay"),
            )
            .await);
        };
        #[cfg(test)]
        crash_after(Stage::AfterReplay)?;

        if let Err(e) = restack::ensure_ref_at(&ctx.repo, &rec.recovered_ref, &recovered).await {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!("the recovered-candidate reference cannot be kept: {e}"),
            )
            .await);
        }
        if let Some(refusal) = push_remote_refusal(&ctx.repo, &rec.branch).await {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!(
                    "{refusal} The original and recovered candidates remain referenced locally. Do not delete or rewrite the remote branch; reconcile through the existing PR or a separately reviewed candidate."
                ),
            )
            .await);
        }
        let (id, tip) = (rec.id, recovered.clone());
        write(state, task_id, move |t| match t.candidate_recovery.as_mut() {
            Some(r) if r.id == id && r.phase == CandidateRecoveryPhase::Intent => {
                r.phase = CandidateRecoveryPhase::Replayed;
                r.recovered_tip = Some(tip.clone());
                r.hold = None;
                true
            }
            _ => false,
        })
        .await
        .map_err(|e| {
            if e.is_published() {
                format!("The branch holds the recovered candidate {recovered} and the Task records it, but {e}; apply again to confirm it and continue.")
            } else {
                format!("The branch holds the recovered candidate {recovered} but the Task could not record it ({e}); apply again to continue.")
            }
        })?;
        rec.phase = CandidateRecoveryPhase::Replayed;
        rec.recovered_tip = Some(recovered);
        #[cfg(test)]
        crash_after(Stage::AfterReplayRecorded)?;
    }

    let Some(recovered) = rec.recovered_tip.clone() else {
        return Err(hold(
            state,
            task_id,
            &rec,
            "the record has no recovered candidate".to_string(),
        )
        .await);
    };
    match restack::exact_ref(&ctx.repo, &branch_ref).await {
        Ok(Some(tip)) if tip == recovered => {}
        Ok(tip) => {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!(
                    "{branch_ref} is at {} but the recovered candidate is {recovered}",
                    tip.as_deref().unwrap_or("nothing")
                ),
            )
            .await)
        }
        Err(e) => return Err(hold(state, task_id, &rec, e).await),
    }
    if let Err(e) = restack::ensure_ref_at(&ctx.repo, &rec.recovered_ref, &recovered).await {
        return Err(hold(
            state,
            task_id,
            &rec,
            format!("the recovered-candidate reference cannot be kept: {e}"),
        )
        .await);
    }
    // The branch ref alone does not show the Checkout is on it: a detached or
    // dirty Checkout must not be reported as recovered.
    if let Err(e) = require_idle_checkout(ctx, &rec, &recovered).await {
        return Err(hold(state, task_id, &rec, e).await);
    }

    let id = rec.id;
    let now = chrono::Utc::now();
    write(state, task_id, move |t| {
        let Some(r) = t.candidate_recovery.as_mut() else {
            return false;
        };
        if r.id != id
            || r.phase != CandidateRecoveryPhase::Replayed
            || t.status != TaskStatus::HumanReview
            || t.human_review.arrivals != r.arrival_before
            || t.branch_name.as_deref() != Some(r.branch.as_str())
            || t.base_commit != r.original_base_commit
            || t.branch_origin != r.original_branch_origin
        {
            return false;
        }
        // A decision made before the finish blocks it, except the approval of
        // exactly the recovered candidate: that approval is the approval of
        // record, kept as it is, with no new arrival or milestone.
        let approved_recovered = t.human_review.is_approved()
            && r.recovered_tip.is_some()
            && t.human_review.approved_tip() == r.recovered_tip.as_deref();
        if t.human_review.current_decision().is_some() && !approved_recovered {
            return false;
        }
        t.base_commit = Some(r.target_oid.clone());
        t.branch_origin = Some(BranchOrigin::DefaultBase { branch: Some(r.target_branch.clone()) });
        r.phase = CandidateRecoveryPhase::Recovered;
        r.hold = None;
        r.finished_at = Some(now);
        if approved_recovered {
            return true;
        }
        t.human_review.record_arrival();
        // The new arrival's timeline milestone, stamped with the recovery's
        // finish time: that is how a rollback tells it apart from any other
        // record of this arrival. Recording is once-only per arrival.
        let arrival = t.human_review.arrivals;
        t.record_activity_at(now, ActivityKind::ReadyForReview { arrival });
        true
    })
    .await
    .map_err(|e| {
        if e.is_published() {
            format!("The branch holds the recovered candidate {recovered} and the Task records its base, origin and review arrival, but {e}; apply again to confirm it.")
        } else {
            format!("The branch holds the recovered candidate {recovered} but the Task's base, origin and review arrival were not recorded ({e}). A review decision that does not approve exactly the recovered candidate blocks the finish. An approval of a different candidate leaves no supported action that clears it; a change request is resolved by rolling the recovery back.")
        }
    })?;
    #[cfg(test)]
    crash_after(Stage::AfterRecovered)?;
    retire_own_backup(
        &ctx.repo,
        task_id,
        &rec,
        "The candidate is recovered and recorded",
    )
    .await?;
    Ok(task_of(state, task_id)
        .await?
        .candidate_recovery
        .unwrap_or(rec))
}

/// Delete the transient replay backup once the recovery has settled, but only
/// while it still holds this recovery's original candidate. A successful
/// replay leaves it behind, and the next recovery of this Task would refuse to
/// start over a backup it does not own. `original_ref` and `recovered_ref`
/// stay: they are the audit and rollback references.
async fn retire_own_backup(
    repo: &Path,
    task_id: Uuid,
    rec: &CandidateRecovery,
    done: &str,
) -> Result<(), String> {
    let backup = restack::backup_ref(task_id);
    let held = match restack::exact_ref(repo, &backup).await {
        Ok(Some(held)) if held == rec.original_tip => held,
        Ok(_) => return Ok(()),
        Err(e) => {
            return Err(format!(
                "{done}, but {backup} could not be read ({e}); remove it if it holds {}.",
                rec.original_tip
            ))
        }
    };
    restack::retire_backup(repo, &backup, &held).await.map_err(|e| {
        format!("{done}, but the transient backup could not be removed ({e}); run `git update-ref -d {backup} {held}` before recovering this Task again.")
    })
}

/// Replay the Task's commits onto the target and verify the result against
/// the previewed tree. Returns the recovered tip.
async fn replay(
    state: &crate::AppState,
    task_id: Uuid,
    ctx: &Ctx,
    rec: &CandidateRecovery,
) -> Result<String, String> {
    let Some(base) = full_oid(&rec.original_base_commit).map(str::to_string) else {
        return Err(hold(
            state,
            task_id,
            rec,
            "the record has no base commit".to_string(),
        )
        .await);
    };
    let backup = restack::backup_ref(task_id);
    // An interrupted rebase stays intact. Git's abort may rewrite Checkout
    // files, and the lifecycle lease cannot exclude external editors.
    match restack::interrupted_rebase_of(&ctx.worktree, &rec.branch).await {
        Ok(Some(rebase)) => {
            if let Err(e) = refuse_interrupted_replay(ctx, rec, &backup, &rebase).await {
                return Err(hold(state, task_id, rec, e).await);
            }
        }
        Ok(None) => {}
        Err(e) => return Err(hold(state, task_id, rec, e).await),
    }
    if let Err(e) = require_idle_checkout(ctx, rec, &rec.original_tip).await {
        return Err(hold(state, task_id, rec, e).await);
    }
    // A transient backup left by an interrupted replay holds the same tip.
    match restack::exact_ref(&ctx.repo, &backup).await {
        Ok(Some(held)) if held == rec.original_tip => {
            if let Err(e) = restack::retire_backup(&ctx.repo, &backup, &held).await {
                return Err(hold(state, task_id, rec, e).await);
            }
        }
        Ok(Some(held)) => {
            return Err(hold(
                state,
                task_id,
                rec,
                format!("{backup} holds {held}, which this recovery does not own"),
            )
            .await)
        }
        Ok(None) => {}
        Err(e) => return Err(hold(state, task_id, rec, e).await),
    }
    let replayed = restack::Restack::new(
        &ctx.worktree,
        &rec.branch,
        &base,
        &rec.original_tip,
        &rec.target_oid,
        &backup,
    );
    // The rebase's identity is durable before it starts, so a retry after an
    // interruption inside it can tell this rebase from anybody else's.
    let (id, marker) = (rec.id, replayed.marker().to_string());
    write(state, task_id, move |t| match t.candidate_recovery.as_mut() {
        Some(r) if r.id == id && r.phase == CandidateRecoveryPhase::Intent => {
            r.replay_marker = Some(marker.clone());
            true
        }
        _ => false,
    })
    .await
    .map_err(|e| format!("The replay was not started, and no Git change was made: it could not be recorded ({e}); apply again to continue."))?;
    if let Err(e) = restack::create_backup(&ctx.repo, &backup, &rec.original_tip).await {
        return Err(hold(state, task_id, rec, e).await);
    }
    #[cfg(test)]
    crash_after(Stage::AfterReplayMarked)?;
    let new_tip = match replayed.replay_preserving_failure().await {
        Ok(tip) => tip,
        Err(RestackFailure::Restored(what))
        | Err(RestackFailure::NotRestored(what))
        | Err(RestackFailure::BranchMoved(what)) => {
            return Err(hold(state, task_id, rec, what).await)
        }
    };
    match tree_of(&ctx.repo, &new_tip).await {
        Ok(tree) if tree == rec.expected_tree => Ok(new_tip),
        other => {
            let what = match other {
                Ok(tree) => format!(
                    "the replay produced tree {tree}, not the previewed {}",
                    rec.expected_tree
                ),
                Err(e) => e,
            };
            // Preserve both refs and the Checkout. Automatic rollback can
            // overwrite edits made by an external Checkout writer while the
            // replay was active. The recorded recovery hold is the safe path.
            Err(hold(state, task_id, rec, what).await)
        }
    }
}

/// Preserve an interrupted rebase without aborting it. A proven rebase identity
/// does not prove that an external editor has not changed its Checkout files.
async fn refuse_interrupted_replay(
    ctx: &Ctx,
    rec: &CandidateRecovery,
    backup: &str,
    rebase: &restack::InterruptedRebase,
) -> Result<(), String> {
    let in_progress = format!(
        "a rebase of {} is in progress in the Task Checkout",
        rec.branch
    );
    if rec.replay_marker.is_none() {
        return Err(format!(
            "{in_progress}, and this recovery recorded no replay of its own"
        ));
    }
    if rebase.orig_head != rec.original_tip || rebase.onto != rec.target_oid {
        return Err(format!(
            "{in_progress} from {} onto {}, not this recovery's replay of {} onto {}",
            rebase.orig_head, rebase.onto, rec.original_tip, rec.target_oid
        ));
    }
    match restack::exact_ref(&ctx.repo, backup).await? {
        Some(held) if held == rec.original_tip => {}
        held => {
            return Err(format!(
                "{in_progress}, but {backup} holds {}, not the original candidate",
                held.as_deref().unwrap_or("nothing")
            ))
        }
    }
    if let Some(why) = restack::staged_resolutions_in_the_stop(&ctx.worktree).await? {
        return Err(format!(
            "{in_progress}, and the Checkout holds changes SlashIt did not make ({why}); it was not aborted. Preserve the Checkout and save needed files before choosing a recovery."
        ));
    }
    Err(format!(
        "{in_progress} matches the recorded replay's original candidate and target, but its ownership cannot be confirmed from those values alone. Automatic abort is unavailable because Checkout restoration cannot be made atomic against external edits. Preserve the Checkout and both candidate references; inspect and save its contents before choosing a recovery."
    ))
}

/// Why Rollback refuses this recovery, from the Task record alone: the checks
/// that need neither Git nor ownership, so they can run before settlement.
fn rollback_record_refusal(task: &Task) -> Option<String> {
    let published = task.pr_url.is_some()
        || task.external_refs.iter().any(|r| r.is_pr())
        || task.pr_publication.is_some()
        || task.pr_create_unconfirmed.is_some()
        || task.merged_delivery_hold.is_some()
        || task.local_integration.is_some();
    if published {
        return Some("The Task has been published or integrated, so recovery is forward-only: nothing was rolled back.".into());
    }
    if task.status != TaskStatus::HumanReview {
        return Some("Only a Task in Human Review can have its recovery rolled back.".to_string());
    }
    let arrival_before = task.candidate_recovery.as_ref().map(|rec| rec.arrival_before);
    if task
        .human_review
        .entries
        .iter()
        .any(|e| arrival_before.is_some_and(|before| e.arrival > before))
        || task.human_review.is_approved()
    {
        return Some(
            "A Human Review decision was made after the recovery, so it is forward-only: nothing was rolled back."
                .to_string(),
        );
    }
    None
}

/// Restore the original candidate, base, origin and arrival count, before any
/// decision was made on the recovered candidate and before publication.
pub async fn rollback(state: &crate::AppState, task_id: Uuid) -> Result<Outcome, String> {
    // Refusals decided from the Task record come before reserve(), which
    // settles retained trees and can end their processes.
    let lease = crate::commands::project::lease_active_task(state, task_id).await?;
    let before = task_of(state, task_id).await?;
    match before.candidate_recovery.as_ref() {
        None => {
            return Err("This Task has no candidate recovery to roll back.".to_string());
        }
        Some(rec) if rec.phase != CandidateRecoveryPhase::RolledBack => {
            if let Some(refusal) = rollback_record_refusal(&before) {
                return Err(refusal);
            }
        }
        Some(_) => {}
    }
    let (_lease, _reservation) = reserve_under(state, task_id, lease).await?;
    let task = task_of(state, task_id).await?;
    let Some(rec) = task.candidate_recovery.clone() else {
        return Err("This Task has no candidate recovery to roll back.".to_string());
    };
    if rec.phase == CandidateRecoveryPhase::RolledBack {
        confirm_durable(state, task_id, rec.id, rec.phase).await.map_err(|e| {
            format!("The rollback is recorded as finished, but that record could not be confirmed durable ({e}); roll back again to confirm it.")
        })?;
        let ctx = Ctx::of(state, &task, &rec).await?;
        retire_own_backup(
            &ctx.repo,
            task_id,
            &rec,
            "The rollback is recorded as finished",
        )
        .await?;
        return Ok(Outcome {
            task_id,
            recovery: rec,
            already_done: true,
            resumed: false,
            notice: Some(rollback_checkout_notice()),
        });
    }
    if let Some(refusal) = rollback_record_refusal(&task) {
        return Err(refusal);
    }
    let resumed = rec.phase == CandidateRecoveryPhase::RollingBack;
    let ctx = Ctx::of(state, &task, &rec)
        .await
        .map_err(|e| format!("Nothing was rolled back: {e}"))?;
    if let Some(refusal) = push_remote_refusal(&ctx.repo, &rec.branch).await {
        if rec.is_unfinished() {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!(
                    "{refusal} Nothing on the remote was changed. Preserve the original and recovered references; reconcile forward through the existing PR or a separately reviewed candidate."
                ),
            )
            .await);
        }
        return Err(format!(
            "Nothing was rolled back: {refusal} Preserve the local recovery references and reconcile forward through the existing PR or a separately reviewed candidate."
        ));
    }
    if !resumed {
        let id = rec.id;
        write(state, task_id, move |t| match t.candidate_recovery.as_mut() {
            Some(r) if r.id == id && (r.is_unfinished() || r.is_recovered()) => {
                r.phase = CandidateRecoveryPhase::RollingBack;
                true
            }
            _ => false,
        })
        .await
        .map_err(|e| {
            if e.is_published() {
                format!("The rollback is recorded but {e}. No Git change was made; roll back again to confirm it and continue.")
            } else {
                format!("The rollback was not recorded, so nothing was changed: {e}")
            }
        })?;
    } else {
        // No Git step runs on a rollback whose record is not confirmed durable.
        confirm_durable(state, task_id, rec.id, rec.phase).await.map_err(|e| {
            format!("The rollback was not continued, and no Git change was made: its recorded state could not be confirmed durable ({e}).")
        })?;
    }
    #[cfg(test)]
    crash_after(Stage::AfterRollbackIntent)?;

    // Normally Apply kept the candidate before moving the branch. If Rollback
    // was the first operation after the durable Intent write, the reference
    // may not exist yet. Reconstruct it only when the Task metadata, exact
    // branch tip, and clean registered Checkout prove Apply never moved it.
    match restack::exact_ref(&ctx.repo, &rec.original_ref).await {
        Ok(Some(held)) if held == rec.original_tip => {}
        Ok(Some(held)) => {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!(
                    "{} holds {held}, not the recorded original candidate",
                    rec.original_ref
                ),
            )
            .await)
        }
        Err(e) => return Err(hold(state, task_id, &rec, e).await),
        Ok(None) => {
            let pre_replay = matches!(
                rec.phase,
                CandidateRecoveryPhase::Intent | CandidateRecoveryPhase::RollingBack
            ) && rec.recovered_tip.is_none()
                && task.branch_name.as_deref() == Some(rec.branch.as_str())
                && task.base_commit == rec.original_base_commit
                && task.branch_origin == rec.original_branch_origin
                && task.dependencies.contains(&rec.dependency)
                && task.human_review.arrivals == rec.arrival_before
                && task.human_review.current_decision().is_none()
                && !task.human_review.is_approved();
            if !pre_replay {
                return Err(hold(
                    state,
                    task_id,
                    &rec,
                    format!(
                        "{} is missing and the persisted Task state no longer proves an untouched pre-replay candidate; verify the branch, Checkout, base, origin, dependency and review history before recovery",
                        rec.original_ref
                    ),
                )
                .await);
            }
            match restack::has_commit(&ctx.repo, &rec.original_tip).await {
                Ok(true) => {}
                Ok(false) => {
                    return Err(hold(
                        state,
                        task_id,
                        &rec,
                        format!("the recorded original candidate {} is absent; no reference was reconstructed", rec.original_tip),
                    )
                    .await)
                }
                Err(e) => {
                    return Err(hold(state, task_id, &rec, format!("the recorded original candidate cannot be verified: {e}")).await)
                }
            }
            let branch_ref = format!("refs/heads/{}", rec.branch);
            match restack::exact_ref(&ctx.repo, &branch_ref).await {
                Ok(Some(tip)) if tip == rec.original_tip => {}
                Ok(tip) => {
                    return Err(hold(
                        state,
                        task_id,
                        &rec,
                        format!(
                            "{} is at {}, not the recorded original candidate {}; restore a verified Checkout before retrying rollback",
                            branch_ref,
                            tip.as_deref().unwrap_or("nothing"),
                            rec.original_tip
                        ),
                    )
                    .await)
                }
                Err(e) => return Err(hold(state, task_id, &rec, e).await),
            }
            if let Err(e) = require_idle_checkout(&ctx, &rec, &rec.original_tip).await {
                return Err(hold(
                    state,
                    task_id,
                    &rec,
                    format!(
                        "the missing original reference cannot be reconstructed until the registered Checkout is verified clean at {}: {e}",
                        rec.original_tip
                    ),
                )
                .await);
            }
            match restack::exact_ref(&ctx.repo, &rec.recovered_ref).await {
                Ok(None) => {}
                Ok(Some(recovered)) => {
                    return Err(hold(
                        state,
                        task_id,
                        &rec,
                        format!(
                            "{} already exists at {recovered} while the original reference is missing; inspect both candidates before retrying",
                            rec.recovered_ref
                        ),
                    )
                    .await)
                }
                Err(e) => return Err(hold(state, task_id, &rec, e).await),
            }
            if let Err(e) =
                restack::ensure_ref_at(&ctx.repo, &rec.original_ref, &rec.original_tip).await
            {
                return Err(hold(
                    state,
                    task_id,
                    &rec,
                    format!(
                        "the verified original-candidate reference could not be reconstructed: {e}"
                    ),
                )
                .await);
            }
        }
    }
    let branch_ref = format!("refs/heads/{}", rec.branch);
    let tip = match restack::exact_ref(&ctx.repo, &branch_ref).await {
        Ok(Some(tip)) => tip,
        Ok(None) => {
            return Err(hold(state, task_id, &rec, format!("{branch_ref} is missing")).await)
        }
        Err(e) => return Err(hold(state, task_id, &rec, e).await),
    };
    if tip != rec.original_tip {
        let known = rec.recovered_tip.as_deref() == Some(tip.as_str())
            || is_the_replay(&ctx.repo, &rec, &tip).await.unwrap_or(false);
        if !known {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!(
                    "{branch_ref} is at {tip}, which is not a recovered candidate of this recovery"
                ),
            )
            .await);
        }
        if let Err(e) = restack::ensure_ref_at(&ctx.repo, &rec.recovered_ref, &tip).await {
            return Err(hold(
                state,
                task_id,
                &rec,
                format!("the recovered candidate cannot be kept: {e}"),
            )
            .await);
        }
        if let Err(e) = require_idle_checkout(&ctx, &rec, &tip).await {
            return Err(hold(state, task_id, &rec, e).await);
        }
        if let Err(e) = move_branch_ref_back(&ctx, &rec, &tip, &rec.original_tip).await {
            return Err(hold(state, task_id, &rec, e).await);
        }
    } else if let Err(dirty) = require_idle_checkout(&ctx, &rec, &tip).await {
        // A previous version could be interrupted after moving the branch ref
        // but while restoring files. Confirm that this is the recorded
        // rollback, then leave every file and index entry untouched.
        if let Err(e) = finish_interrupted_restore(&ctx, &rec).await {
            return Err(hold(state, task_id, &rec, format!("{dirty}, and it is not a recorded reference-only rollback: {e}. Preserve and inspect the Checkout before retrying")).await);
        }
    }
    #[cfg(test)]
    crash_after(Stage::AfterBranchRestored)?;

    let id = rec.id;
    let now = chrono::Utc::now();
    write(state, task_id, move |t| {
        let Some(r) = t.candidate_recovery.as_mut() else {
            return false;
        };
        if r.id != id || r.phase != CandidateRecoveryPhase::RollingBack || t.status != TaskStatus::HumanReview {
            return false;
        }
        if t.human_review.entries.iter().any(|e| e.arrival > r.arrival_before) {
            return false;
        }
        t.base_commit = r.original_base_commit.clone();
        t.branch_origin = r.original_branch_origin.clone();
        t.human_review.arrivals = r.arrival_before;
        // Withdraw only the arrival milestone this recovery recorded: the
        // reverted arrival's number, at the recovery's finish time. Leaving it
        // would suppress the milestone of the next real arrival with that
        // number; every other activity and review record stays. Only finalization
        // sets `finished_at` before this point.
        let recovered_at = r.finished_at;
        let reverted = r.arrival_before + 1;
        r.phase = CandidateRecoveryPhase::RolledBack;
        r.hold = None;
        r.finished_at = Some(now);
        if let Some(at) = recovered_at {
            t.activity.retain(|e| {
                !(e.at == at && matches!(e.kind, ActivityKind::ReadyForReview { arrival } if arrival == reverted))
            });
        }
        true
    })
    .await
    .map_err(|e| {
        if e.is_published() {
            format!("The branch is back at the original candidate and the Task's metadata is restored, but {e}; roll back again to confirm it.")
        } else {
            format!("The branch is back at the original candidate but the Task's metadata was not restored ({e}); roll back again to continue.")
        }
    })?;
    retire_own_backup(
        &ctx.repo,
        task_id,
        &rec,
        "The recovery is rolled back and recorded",
    )
    .await?;
    Ok(Outcome {
        task_id,
        recovery: task_of(state, task_id)
            .await?
            .candidate_recovery
            .unwrap_or(rec),
        already_done: false,
        resumed,
        notice: Some(rollback_checkout_notice()),
    })
}

fn rollback_checkout_notice() -> String {
    "The branch reference and Task metadata were rolled back. Checkout files and index were intentionally left untouched to avoid overwriting external edits; inspect the preserved changes before another Run, commit, or Checkout cleanup.".to_string()
}

/// Complete a rollback interrupted after the branch ref was moved back. The
/// recovered-candidate reference must prove which candidate this rollback
/// began from. This confirmation never writes the Checkout index or files.
async fn finish_interrupted_restore(ctx: &Ctx, rec: &CandidateRecovery) -> Result<(), String> {
    if rec.phase != CandidateRecoveryPhase::RollingBack {
        return Err("no rollback of this recovery has moved the branch".to_string());
    }
    let recovered = match restack::exact_ref(&ctx.repo, &rec.recovered_ref).await? {
        Some(held) => held,
        None => {
            return Err(format!(
                "{} is missing, so no recovered candidate was moved away from",
                rec.recovered_ref
            ))
        }
    };
    match rec.recovered_tip.as_deref() {
        Some(recorded) if recorded != recovered => {
            return Err(format!(
                "{} holds {recovered}, not the recorded recovered candidate {recorded}",
                rec.recovered_ref
            ))
        }
        Some(_) => {}
        None if is_the_replay(&ctx.repo, rec, &recovered).await? => {}
        None => {
            return Err(format!(
                "{} holds {recovered}, which is not this recovery's verified replay",
                rec.recovered_ref
            ))
        }
    }
    let state = restack::worktree_state(&ctx.worktree).await?;
    let branch_ref = format!("refs/heads/{}", rec.branch);
    if state.head_ref.as_deref() != Some(branch_ref.as_str()) || state.head != rec.original_tip {
        return Err(format!(
            "the registered Checkout is not on {branch_ref} at the original candidate {}",
            rec.original_tip
        ));
    }
    if let Some(operation) = state.in_progress {
        return Err(format!(
            "the registered Checkout is in the middle of a {operation}; no files were changed"
        ));
    }
    Ok(())
}

/// Before a recovered candidate is published, prove its outgoing ancestry is
/// exactly the recovered Task delta. Recovered candidates cannot include
/// descendant follow-up commits. A Task without a finished recovery is not
/// affected.
pub async fn verify_outgoing_ancestry(
    state: &crate::AppState,
    task_id: Uuid,
    repo: &str,
    tip: &str,
) -> Result<(), String> {
    let task = task_of(state, task_id).await?;
    let Some(rec) = task
        .candidate_recovery
        .as_ref()
        .filter(|r| r.is_recovered())
    else {
        return Ok(());
    };
    let repo = Path::new(repo);
    let refuse = |why: String| {
        format!("The recovered candidate's outgoing ancestry is not the verified Task delta, so nothing was published: {why}.")
    };
    let Some(recovered) = rec.recovered_tip.as_deref() else {
        return Err(refuse(
            "the recovery records no recovered commit".to_string(),
        ));
    };
    if tip != recovered {
        return Err(refuse(format!("{tip} is not the exact recovered candidate {recovered}; recovered candidates cannot include follow-up commits")));
    }
    if !restack::is_ancestor(repo, &rec.target_oid, tip)
        .await
        .map_err(&refuse)?
    {
        return Err(refuse(format!(
            "{tip} does not contain the verified base {}",
            rec.target_oid
        )));
    }
    let commits = restack::commits_in(repo, &rec.target_oid, tip)
        .await
        .map_err(&refuse)?;
    if commits.len() as u32 != rec.commits {
        return Err(refuse(format!(
            "{} commits are outgoing, the Task's delta has {}",
            commits.len(),
            rec.commits
        )));
    }
    let mut expected = rec.paths.clone();
    expected.sort();
    if diff_names(repo, &rec.target_oid, tip)
        .await
        .map_err(&refuse)?
        != expected
    {
        return Err(refuse(
            "the outgoing paths differ from the Task's own delta".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "candidate_recovery_tests.rs"]
mod tests;
