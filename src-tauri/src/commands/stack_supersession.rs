// SPDX-License-Identifier: MPL-2.0
//! Recording that a stacked child Task's candidate is superseded by a merged
//! pull request, so the parent Task's existing restack can proceed.
//!
//! [`crate::commands::pr`]'s restack of a Task onto the default branch its
//! parent landed on refuses while another Task of the repository is stacked on
//! the Task's branch: rewriting the branch would strand that child on the old
//! commits. When the child's work is already delivered by a merged pull
//! request, that refusal can never clear by itself. This module is the one
//! explicit, Human-requested operation that clears it, and nothing else:
//!
//! - [`preview`] reads and writes nothing. It reports the identities Apply
//!   must be given back and every reason Apply would refuse.
//! - [`apply`] revalidates under both Tasks' lifecycle leases and PR
//!   side-effect reservations, then (each step durable before the next, and
//!   idempotent): records the intent on the child; creates the two archive
//!   references (create-only, never moved or deleted: the parent's tip and the
//!   child's tip); records the disposition. Neither Task's status, branch,
//!   Checkout, approvals or review arrivals are touched, no pull request is
//!   opened and nothing is approved or moved to Done.
//!
//! The restack consults [`verified_superseded_children`], which re-verifies
//! every recorded identity at restack time (tips, archive references, the
//! merged pull request's merge commit on the target, clean Checkouts, and that
//! the pull request's merge commit holds every path the child changed exactly
//! as the child's tip does). A child that fails any of it still blocks.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::commands::candidate_recovery::{
    checkout_of_repository, full_oid, ownership_blockers, task_of, write, WriteFailure,
};
use crate::domain::task::{StackSupersession, StackSupersessionPhase};
use crate::domain::{BranchOrigin, Task, TaskStatus};
use crate::lifecycle::ExecutionOwnership;
use crate::worktree::restack;

/// The identities a person saw in the preview, which Apply must be given
/// back unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Expected {
    /// The Task whose branch the child is stacked on and whose restack the
    /// child blocks.
    pub parent_task: Uuid,
    /// The Task whose own pull request `pr_number` is: its recorded branch is
    /// the pull request's head, whatever the parent's history says.
    pub replacement_task: Uuid,
    pub parent_tip: String,
    pub child_tip: String,
    pub pr_number: u64,
    pub merge_commit: String,
    pub target_branch: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    Ready,
    Refused,
    /// A supersession was started and not finished; Apply resumes it.
    InProgress,
    Superseded,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub child_task: Uuid,
    pub parent_task: Uuid,
    pub replacement_task: Uuid,
    pub state: PreviewState,
    pub parent_branch: Option<String>,
    pub parent_tip: Option<String>,
    pub child_branch: Option<String>,
    pub child_tip: Option<String>,
    pub child_base: Option<String>,
    pub pr_number: u64,
    pub merge_commit: Option<String>,
    pub target_branch: Option<String>,
    /// The paths the child's own delta changes, all held by the merge commit.
    pub covered_paths: Vec<String>,
    pub supersession: Option<StackSupersession>,
    pub refusals: Vec<String>,
    pub can_apply: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Outcome {
    pub child_task: Uuid,
    pub supersession: StackSupersession,
    pub already_done: bool,
    pub resumed: bool,
}

/// Everything Apply acts on, observed together.
struct Plan {
    repo: PathBuf,
    parent_branch: String,
    parent_tip: String,
    child_branch: String,
    child_tip: String,
    child_base: String,
    pr_head_branch: String,
    merge_commit: String,
    target_branch: String,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    AfterIntent,
    AfterRefs,
}

#[cfg(test)]
thread_local! {
    pub(crate) static CRASH_AFTER: std::cell::Cell<Option<Stage>> = const { std::cell::Cell::new(None) };
    /// What the merged-pull-request lookup answers in a test (never `gh`).
    pub(crate) static PR_ASKED: std::cell::RefCell<Vec<(u64, String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(crate) static REPO_SLUG: std::cell::RefCell<Option<Result<String, String>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static PR_LOOKUP: std::cell::RefCell<Option<Result<String, String>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn crash_after(stage: Stage) -> Result<(), String> {
    if CRASH_AFTER.with(|c| c.get()) == Some(stage) {
        return Err(format!("injected crash after {stage:?}"));
    }
    Ok(())
}

/// `owner/name` of the repository `gh` resolves for `repo`.
async fn repo_slug(repo: &Path) -> Result<String, String> {
    #[cfg(test)]
    if let Some(answer) = REPO_SLUG.with(|l| l.borrow().clone()) {
        return answer;
    }
    crate::commands::pr::repo_slug_for_task(&repo.to_string_lossy()).await
}

async fn merged_commit_of(
    repo: &Path,
    number: u64,
    head: &str,
    default: &str,
) -> Result<String, String> {
    #[cfg(test)]
    PR_ASKED.with(|a| a.borrow_mut().push((number, head.to_string(), default.to_string())));
    #[cfg(test)]
    if let Some(answer) = PR_LOOKUP.with(|l| l.borrow().clone()) {
        return answer;
    }
    crate::commands::pr::merged_pull_request_commit(&repo.to_string_lossy(), number, head, default)
        .await
}

/// The paths `a..b` changes, exactly as Git names them: raw bytes, so a path
/// that is not UTF-8 (or that a lossy conversion would merge with another) is
/// never mistaken for a different one.
async fn changed_paths(repo: &Path, a: &str, b: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut paths = restack::git_entries_bytes(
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
    paths.sort();
    Ok(paths)
}

/// Paths the child's own delta (`base..tip`) changes that the merge commit
/// does not hold exactly as the child's tip does: the child's unique work.
/// Compared as two literal path sets (what the delta changes, and what still
/// differs between the merge commit and the tip), so no path is ever passed
/// back to Git as a pathspec, where a glob or magic prefix would be
/// interpreted.
async fn uncovered_paths(
    repo: &Path,
    base: &str,
    tip: &str,
    merge_commit: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let delta = changed_paths(repo, base, tip).await?;
    let differing: std::collections::HashSet<Vec<u8>> =
        changed_paths(repo, merge_commit, tip).await?.into_iter().collect();
    let shown = |p: Vec<u8>| String::from_utf8_lossy(&p).into_owned();
    let (mut covered, mut unique) = (Vec::new(), Vec::new());
    for path in delta {
        if differing.contains(&path) {
            unique.push(shown(path));
        } else {
            covered.push(shown(path));
        }
    }
    Ok((covered, unique))
}

fn same_repository(state_projects: &crate::domain::Project, other: &crate::domain::Project) -> bool {
    state_projects.id == other.id
        || (state_projects.repository_id.is_some()
            && state_projects.repository_id == other.repository_id)
}

fn child_record_refusals(child: &Task) -> Vec<String> {
    let mut why = Vec::new();
    if child.status != TaskStatus::HumanReview {
        why.push("Only a child Task still in Human Review can be recorded as superseded.".into());
    }
    if child.pr_url.is_some() || child.external_refs.iter().any(|r| r.is_pr()) {
        why.push("The child Task has its own pull request; it is not reconciled here.".into());
    }
    if child.pr_publication.is_some()
        || child.pr_create_unconfirmed.is_some()
        || child.merged_delivery_hold.is_some()
        || child.pending_republish.is_some()
        || child.local_integration.is_some()
    {
        why.push("The child Task has publication or integration state recorded.".into());
    }
    if child.cleanup_in_flight {
        why.push("An earlier cleanup of the child Task's checkout is unfinished.".into());
    }
    if let Some(refusal) = child.candidate_recovery_refusal() {
        why.push(refusal);
    }
    for refusal in [child.worker_recovery_refusal(), child.review_fix_residue_refusal()]
        .into_iter()
        .flatten()
    {
        why.push(refusal);
    }
    why
}

async fn checkout_refusals(
    repo: &Path,
    who: &str,
    worktree: Option<&str>,
    branch: &str,
    tip: &str,
    why: &mut Vec<String>,
) -> Result<(), String> {
    let Some(worktree) = worktree.map(PathBuf::from).filter(|p| p.is_dir()) else {
        why.push(format!("The {who} Task Checkout does not exist on disk."));
        return Ok(());
    };
    checkout_of_repository(repo, &worktree).await?;
    let state = restack::worktree_state(&worktree).await?;
    if state.head_ref.as_deref() != Some(&format!("refs/heads/{branch}")) || state.head != tip {
        why.push(format!(
            "The {who} Task Checkout does not have {branch} checked out at {tip}."
        ));
    }
    if let Some(operation) = state.in_progress {
        why.push(format!("The {who} Task Checkout is in the middle of a {operation}."));
    }
    if !state.uncommitted.is_empty() {
        why.push(format!(
            "The {who} Task Checkout has uncommitted changes ({}).",
            state.uncommitted.join("; ")
        ));
    }
    Ok(())
}

/// Observe everything the operation depends on; never writes.
async fn observe(
    state: &crate::AppState,
    reserved: bool,
    child_id: Uuid,
    parent_id: Uuid,
    replacement_id: Uuid,
    pr_number: u64,
    requested_target: Option<&str>,
) -> Result<(Preview, Option<Plan>), String> {
    let child = task_of(state, child_id).await?;
    let mut p = Preview {
        child_task: child_id,
        parent_task: parent_id,
        replacement_task: replacement_id,
        state: PreviewState::Refused,
        parent_branch: None,
        parent_tip: None,
        child_branch: child.branch_name.clone(),
        child_tip: None,
        child_base: child.base_commit.clone(),
        pr_number,
        merge_commit: None,
        target_branch: None,
        covered_paths: Vec::new(),
        supersession: child.stack_supersession.clone(),
        refusals: Vec::new(),
        can_apply: false,
    };
    match observe_facts(state, reserved, &child, parent_id, replacement_id, pr_number, requested_target, &mut p).await {
        Ok(plan) => {
            p.can_apply = p.refusals.is_empty() && plan.is_some();
            if p.can_apply {
                p.state = PreviewState::Ready;
            }
            let ready = p.can_apply;
            Ok((p, plan.filter(|_| ready)))
        }
        Err(e) => {
            p.refusals.push(e);
            Ok((p, None))
        }
    }
}

/// `reserved`: the caller already holds both Tasks' PR side-effect
/// reservations (taken only after ownership was seen clear), so the
/// reservations themselves must not be read back as another owner.
#[allow(clippy::too_many_arguments)]
async fn observe_facts(
    state: &crate::AppState,
    reserved: bool,
    child: &Task,
    parent_id: Uuid,
    replacement_id: Uuid,
    pr_number: u64,
    requested_target: Option<&str>,
    p: &mut Preview,
) -> Result<Option<Plan>, String> {
    if child.id == parent_id {
        p.refusals.push("A Task cannot be stacked on itself.".into());
        return Ok(None);
    }
    let parent = task_of(state, parent_id)
        .await
        .map_err(|_| "The parent Task is not on the board.".to_string())?;
    p.refusals.extend(child_record_refusals(child));
    if let Some(refusal) = parent.republish_pending_refusal() {
        p.refusals.push(format!("The parent Task: {refusal}"));
    }
    if parent.pr_url.is_some() {
        p.refusals
            .push("The parent Task already has a pull request, so its branch is never restacked.".into());
    }
    {
        let projects = state.project.projects.read().await;
        let same = match (projects.get(&child.project_id), projects.get(&parent.project_id)) {
            (Some(c), Some(pp)) => same_repository(c, pp),
            _ => false,
        };
        if !same {
            p.refusals.push("The two Tasks do not belong to one repository.".into());
        }
    }
    if let Err(removed) =
        crate::commands::project::refuse_if_task_project_removed(state, child.id).await
    {
        p.refusals.push(removed);
    }
    if !reserved {
        for id in [child.id, parent_id] {
            p.refusals.extend(ownership_blockers(state, id).await);
        }
    }

    let (Some(parent_branch), Some(child_branch)) =
        (parent.branch_name.clone(), child.branch_name.clone())
    else {
        p.refusals.push("Both Tasks need a recorded branch.".into());
        return Ok(None);
    };
    p.parent_branch = Some(parent_branch.clone());
    let parent_branch = crate::worktree::checked_task_branch(&parent_branch)?.to_string();
    let child_branch = crate::worktree::checked_task_branch(&child_branch)?.to_string();
    if !matches!(&child.branch_origin, Some(BranchOrigin::Stacked { parent_branch: b }) if *b == parent_branch)
    {
        p.refusals.push(format!(
            "The child Task is not recorded as stacked on {parent_branch}."
        ));
    }
    // Another Task of this repository on the same branch would make the
    // restack's ownership uncertain: this operation covers exactly one. A Task
    // of another repository with the same branch name is unrelated.
    let siblings: Vec<Task> = {
        let tasks = state.task.tasks.read().await;
        let projects = state.project.projects.read().await;
        let own = projects.get(&child.project_id);
        tasks
            .values()
            .filter(|t| t.id != child.id && t.id != parent_id)
            .filter(|t| match (own, projects.get(&t.project_id)) {
                (Some(a), Some(b)) => same_repository(a, b),
                _ => false,
            })
            .cloned()
            .collect()
    };
    for other in &siblings {
        let clash = other.branch_name.as_deref() == Some(child_branch.as_str())
            || other.branch_name.as_deref() == Some(parent_branch.as_str());
        if clash {
            p.refusals.push(format!(
                "Task \"{}\" ({}) also records one of these branches, so the owner is not certain.",
                other.title, other.id
            ));
        }
    }
    // The pull request's identity comes from the replacement Task that owns
    // it, not from the parent's recorded history.
    let Some((pr_head, pr_repo)) =
        replacement_head(state, child, &parent, replacement_id, pr_number, p).await?
    else {
        return Ok(None);
    };
    // A Task of this repository stacked on either branch would be stranded by
    // the restack.
    for other in &siblings {
        if let Some(BranchOrigin::Stacked { parent_branch: on }) = &other.branch_origin {
            if *on == child_branch || *on == parent_branch {
                p.refusals.push(format!(
                    "Task \"{}\" ({}) is stacked on {on}, so it would be stranded.",
                    other.title, other.id
                ));
            }
        }
    }

    let repo = PathBuf::from(crate::commands::pr::resolve_repository_dir(state, child.id).await?);
    // The replacement's recorded pull request must be in the repository `gh`
    // names here, not merely carry the same number.
    match repo_slug(&repo).await {
        Ok(slug) if slug.eq_ignore_ascii_case(&pr_repo) => {}
        Ok(slug) => p.refusals.push(format!(
            "The replacement Task's pull request #{pr_number} is in {pr_repo}, not in this repository ({slug})."
        )),
        Err(e) => p.refusals.push(format!(
            "The repository of pull request #{pr_number} could not be confirmed: {e}"
        )),
    }
    // A parent branch already on origin is never restacked by pull request
    // creation, so recording a supersession for it could not be consumed.
    match crate::commands::pr::remote_branch_commit(&repo.to_string_lossy(), &parent_branch).await {
        Ok(None) => {}
        Ok(Some(_)) => p.refusals.push(format!(
            "The parent's branch {parent_branch} is already on origin, so pull request creation never restacks it."
        )),
        Err(e) => p.refusals.push(format!(
            "Whether {parent_branch} is on origin could not be confirmed: {e}"
        )),
    }
    let (parent_ref, child_ref) = (
        format!("refs/heads/{parent_branch}"),
        format!("refs/heads/{child_branch}"),
    );
    let Some(parent_tip) = restack::exact_ref(&repo, &parent_ref).await? else {
        p.refusals.push(format!("{parent_ref} does not exist."));
        return Ok(None);
    };
    let Some(child_tip) = restack::exact_ref(&repo, &child_ref).await? else {
        p.refusals.push(format!("{child_ref} does not exist."));
        return Ok(None);
    };
    p.parent_tip = Some(parent_tip.clone());
    p.child_tip = Some(child_tip.clone());
    checkout_refusals(&repo, "parent", parent.worktree_path.as_deref(), &parent_branch, &parent_tip, &mut p.refusals).await?;
    checkout_refusals(&repo, "child", child.worktree_path.as_deref(), &child_branch, &child_tip, &mut p.refusals).await?;
    for other in restack::branches_containing(&repo, &child_tip).await? {
        if other != child_ref {
            p.refusals.push(format!(
                "Branch {other} contains the child's candidate, so its owner is not certain."
            ));
        }
    }
    for other in restack::branches_containing(&repo, &parent_tip).await? {
        if other != parent_ref && other != child_ref {
            p.refusals.push(format!(
                "Branch {other} is built on the parent's candidate, so its owner is not certain."
            ));
        }
    }

    let Some(base) = full_oid(&child.base_commit).map(str::to_string) else {
        p.refusals.push("The child Task has no recorded base commit.".into());
        return Ok(None);
    };
    if !restack::has_commit(&repo, &base).await?
        || !restack::is_ancestor(&repo, &base, &child_tip).await?
    {
        p.refusals
            .push("The child's candidate no longer contains its recorded base commit.".into());
        return Ok(None);
    }
    if let Some(merge) = restack::merges_between(&repo, &base, &child_tip).await?.first() {
        p.refusals.push(format!("The child's candidate has a merge commit of its own ({merge})."));
    }

    let target_branch = match requested_target {
        Some(name) => name.to_string(),
        None => restack::git_text(&repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
            .await
            .ok()
            .and_then(|r| r.strip_prefix("refs/remotes/origin/").map(str::to_string))
            .ok_or("the default branch of origin is not recorded; name the target branch")?,
    };
    let target_branch = crate::worktree::checked_task_branch(&target_branch)?.to_string();
    p.target_branch = Some(target_branch.clone());
    let tracking = format!("refs/remotes/origin/{target_branch}");
    let Some(target) = restack::exact_ref(&repo, &tracking).await? else {
        p.refusals
            .push(format!("{tracking} does not exist; fetch {target_branch} from origin first."));
        return Ok(None);
    };

    let merge_commit = match merged_commit_of(&repo, pr_number, &pr_head, &target_branch).await {
        Ok(commit) => commit,
        Err(e) => {
            p.refusals.push(format!(
                "Pull request #{pr_number} is not verified merged from {pr_head} into {target_branch}: {e}"
            ));
            return Ok(None);
        }
    };
    p.merge_commit = Some(merge_commit.clone());
    if !restack::has_commit(&repo, &merge_commit).await?
        || !restack::is_ancestor(&repo, &merge_commit, &target).await?
    {
        p.refusals.push(format!(
            "Pull request #{pr_number}'s merge commit {merge_commit} is not integrated into {tracking} ({target}); fetch {target_branch} first."
        ));
        return Ok(None);
    }
    let (covered, unique) = uncovered_paths(&repo, &base, &child_tip, &merge_commit).await?;
    if !unique.is_empty() {
        p.refusals.push(format!(
            "The child has work the merged pull request does not hold ({}); it is not superseded.",
            unique.join(", ")
        ));
    }
    p.covered_paths = covered.clone();
    Ok(Some(Plan {
        repo,
        parent_branch,
        parent_tip,
        child_branch,
        child_tip,
        child_base: base,
        pr_head_branch: pr_head,
        merge_commit,
        target_branch,
    }))
}

/// The branch of the replacement Task, once it is verified to own pull
/// request `pr_number`, to be in the Tasks' repository, and to be the branch
/// the parent is recorded as stacked on.
async fn replacement_head(
    state: &crate::AppState,
    child: &Task,
    parent: &Task,
    replacement_id: Uuid,
    pr_number: u64,
    p: &mut Preview,
) -> Result<Option<(String, String)>, String> {
    if replacement_id == child.id || replacement_id == parent.id {
        p.refusals.push("The replacement Task must be neither the child nor the parent.".into());
        return Ok(None);
    }
    let Ok(replacement) = task_of(state, replacement_id).await else {
        p.refusals.push("The replacement Task is not on the board.".into());
        return Ok(None);
    };
    let recorded = replacement
        .pr_url
        .as_deref()
        .and_then(crate::commands::pr::parse_pr_url_to_ref);
    let pr_repo = match &recorded {
        Some(crate::domain::task::ExternalRef::GithubPr { number, repo, .. })
            if u64::from(*number) == pr_number =>
        {
            Some(repo.clone())
        }
        _ => None,
    };
    if pr_repo.is_none() {
        p.refusals.push(format!(
            "The replacement Task does not record pull request #{pr_number} as its own."
        ));
    }
    {
        let projects = state.project.projects.read().await;
        let same = match (projects.get(&child.project_id), projects.get(&replacement.project_id)) {
            (Some(c), Some(r)) => same_repository(c, r),
            _ => false,
        };
        if !same {
            p.refusals.push("The replacement Task is not in the Tasks' repository.".into());
        }
    }
    let Some(head) = replacement.branch_name.as_deref() else {
        p.refusals.push("The replacement Task has no recorded branch.".into());
        return Ok(None);
    };
    let head = crate::worktree::checked_task_branch(head)?.to_string();
    if !matches!(&parent.branch_origin, Some(BranchOrigin::Stacked { parent_branch }) if *parent_branch == head) {
        p.refusals.push(format!(
            "The parent Task is not recorded as stacked on the replacement's branch {head}."
        ));
    }
    Ok(Some((head, pr_repo.unwrap_or_default())))
}

fn matches_expected(rec: &StackSupersession, e: &Expected) -> bool {
    rec.parent_task == e.parent_task
        && rec.replacement_task == e.replacement_task
        && rec.parent_tip == e.parent_tip
        && rec.child_tip == e.child_tip
        && rec.pr_number == e.pr_number
        && rec.merge_commit == e.merge_commit
        && rec.target_branch == e.target_branch
}

fn plan_mismatch(plan: &Plan, e: &Expected) -> Vec<String> {
    let mut why = Vec::new();
    let mut check = |name: &str, expected: &str, now: &str| {
        if expected != now {
            why.push(format!("{name} changed since the preview: expected {expected}, now {now}"));
        }
    };
    check("the parent's candidate", &e.parent_tip, &plan.parent_tip);
    check("the child's candidate", &e.child_tip, &plan.child_tip);
    check("the merge commit", &e.merge_commit, &plan.merge_commit);
    check("the target branch", &e.target_branch, &plan.target_branch);
    why
}

/// Read what Apply would do; writes no Task, branch or reference.
pub async fn preview(
    state: &crate::AppState,
    child_id: Uuid,
    parent_id: Uuid,
    replacement_id: Uuid,
    pr_number: u64,
    target_branch: Option<&str>,
) -> Result<Preview, String> {
    let (mut p, _) = observe(state, false, child_id, parent_id, replacement_id, pr_number, target_branch).await?;
    match p.supersession.as_ref().map(|r| r.phase) {
        Some(StackSupersessionPhase::Superseded) => p.state = PreviewState::Superseded,
        Some(StackSupersessionPhase::Intent) if p.can_apply => p.state = PreviewState::InProgress,
        _ => {}
    }
    Ok(p)
}

/// Reserve a Task for this operation under its lifecycle lease: ownership
/// must be clear and no PR side effect may be running.
async fn reserve(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<Option<crate::queue::PrHelperLease>, String> {
    let Some(executor) = state.executor.get() else {
        return Ok(None);
    };
    let snapshot = executor.ownership_read_only_snapshot(task_id).await;
    if !snapshot.is_clear() {
        return Err(format!(
            "A Task is owned and the supersession was not recorded: {}. Nothing was changed.",
            snapshot.describe().join("; ")
        ));
    }
    if executor.has_pending_stop(task_id) {
        return Err("A Stop is not complete; nothing was changed.".to_string());
    }
    executor.begin_republish_under_lease(task_id).await.map(Some)
}

/// Record the supersession, or continue one an interruption left unfinished.
pub async fn apply(
    state: &crate::AppState,
    child_id: Uuid,
    expected: &Expected,
) -> Result<Outcome, String> {
    let parent_id = expected.parent_task;
    if child_id == parent_id {
        return Err("A Task cannot be stacked on itself.".into());
    }
    // Leases in one fixed order, so two operations cannot wait on each other.
    let (first, second) = if child_id < parent_id {
        (child_id, parent_id)
    } else {
        (parent_id, child_id)
    };
    let _lease_a = crate::commands::project::lease_active_task(state, first).await?;
    let _lease_b = crate::commands::project::lease_active_task(state, second).await?;

    let existing = task_of(state, child_id).await?.stack_supersession;
    if let Some(rec) = existing.as_ref().filter(|r| r.phase == StackSupersessionPhase::Superseded) {
        if !matches_expected(rec, expected) {
            return Err("A different supersession is already recorded for this Task; nothing was changed.".into());
        }
        let id = rec.id;
        write(state, child_id, move |t| {
            t.stack_supersession
                .as_ref()
                .is_some_and(|r| r.id == id && r.phase == StackSupersessionPhase::Superseded)
        })
        .await
        .map_err(|e| format!("The supersession is recorded, but it could not be confirmed durable ({e}); apply again."))?;
        return Ok(Outcome { child_task: child_id, supersession: rec.clone(), already_done: true, resumed: false });
    }

    // Both Tasks are reserved before anything is read for the decision.
    let _child_reservation = reserve(state, child_id).await?;
    let _parent_reservation = reserve(state, parent_id).await?;

    let (preview, plan) =
        observe(state, true, child_id, parent_id, expected.replacement_task, expected.pr_number, Some(&expected.target_branch)).await?;
    let Some(plan) = plan.filter(|_| preview.refusals.is_empty()) else {
        return Err(format!(
            "The supersession was not recorded, and nothing was changed: {}",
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

    // An unfinished record for the same identities is resumed; a stale one for
    // other identities is replaced (its archive references stay, untouched).
    let resumed = existing.as_ref().is_some_and(|r| matches_expected(r, expected));
    let rec = match existing.filter(|r| matches_expected(r, expected)) {
        Some(rec) => rec,
        None => {
            let id = Uuid::new_v4();
            let base = format!("refs/slashit/stack-supersession/{child_id}/{id}");
            StackSupersession {
                id,
                phase: StackSupersessionPhase::Intent,
                parent_task: parent_id,
                replacement_task: expected.replacement_task,
                parent_branch: plan.parent_branch.clone(),
                parent_tip: plan.parent_tip.clone(),
                child_branch: plan.child_branch.clone(),
                child_tip: plan.child_tip.clone(),
                child_base_commit: plan.child_base.clone(),
                pr_number: expected.pr_number,
                pr_head_branch: plan.pr_head_branch.clone(),
                merge_commit: plan.merge_commit.clone(),
                target_branch: plan.target_branch.clone(),
                parent_ref: format!("{base}/parent"),
                child_ref: format!("{base}/child"),
                started_at: chrono::Utc::now(),
                finished_at: None,
            }
        }
    };
    if !resumed {
        let (intent, branch, base, origin) = (
            rec.clone(),
            plan.child_branch.clone(),
            plan.child_base.clone(),
            task_of(state, child_id).await?.branch_origin,
        );
        write(state, child_id, move |t| {
            let free = t
                .stack_supersession
                .as_ref()
                .is_none_or(|r| r.phase == StackSupersessionPhase::Intent);
            if free
                && t.status == TaskStatus::HumanReview
                && t.branch_name.as_deref() == Some(branch.as_str())
                && t.base_commit.as_deref() == Some(base.as_str())
                && t.branch_origin == origin
            {
                t.stack_supersession = Some(intent.clone());
                return true;
            }
            false
        })
        .await
        .map_err(|e| match e {
            WriteFailure::PublishedNotDurable(_) => format!(
                "The supersession intent is recorded, but it could not be confirmed durable ({e}); no Git change was made. Apply again to confirm it and continue."
            ),
            _ => format!("The supersession was not recorded, so nothing was changed: {e}"),
        })?;
    } else {
        let id = rec.id;
        write(state, child_id, move |t| {
            t.stack_supersession
                .as_ref()
                .is_some_and(|r| r.id == id && r.phase == StackSupersessionPhase::Intent)
        })
        .await
        .map_err(|e| format!("The recorded intent could not be confirmed durable ({e}); no Git change was made."))?;
    }
    #[cfg(test)]
    crash_after(Stage::AfterIntent)?;

    restack::ensure_ref_at(&plan.repo, &rec.parent_ref, &rec.parent_tip)
        .await
        .map_err(|e| format!("The parent's candidate cannot be kept: {e}"))?;
    restack::ensure_ref_at(&plan.repo, &rec.child_ref, &rec.child_tip)
        .await
        .map_err(|e| format!("The child's candidate cannot be kept: {e}"))?;
    #[cfg(test)]
    crash_after(Stage::AfterRefs)?;

    // Nothing moved the branches while the references were created.
    for (branch, tip) in [(&rec.parent_branch, &rec.parent_tip), (&rec.child_branch, &rec.child_tip)] {
        let now = restack::exact_ref(&plan.repo, &format!("refs/heads/{branch}")).await?;
        if now.as_deref() != Some(tip.as_str()) {
            return Err(format!("{branch} moved while the candidates were archived; nothing more was recorded."));
        }
    }
    let (id, at) = (rec.id, chrono::Utc::now());
    write(state, child_id, move |t| match t.stack_supersession.as_mut() {
        Some(r) if r.id == id && r.phase == StackSupersessionPhase::Intent => {
            r.phase = StackSupersessionPhase::Superseded;
            r.finished_at = Some(at);
            true
        }
        _ => false,
    })
    .await
    .map_err(|e| match e {
        WriteFailure::PublishedNotDurable(_) => format!(
            "Both candidates are archived and the disposition is recorded, but it could not be confirmed durable ({e}); apply again to confirm it."
        ),
        _ => format!(
            "Both candidates are archived but the disposition was not recorded ({e}); apply again."
        ),
    })?;
    let done = task_of(state, child_id)
        .await?
        .stack_supersession
        .ok_or("the supersession record disappeared")?;
    Ok(Outcome { child_task: child_id, supersession: done, already_done: false, resumed })
}

/// A superseded child held for the length of the parent's rewrite: its
/// lifecycle lease and PR side-effect reservation keep a run, a Stop, a
/// publication or another disposition from touching it until this is dropped.
pub(crate) struct HeldChild {
    pub id: Uuid,
    pub branch: String,
    _lease: crate::lifecycle::LifecycleLease,
    _reservation: Option<crate::queue::PrHelperLease>,
}

/// The children of `parent_task`'s `branch` whose recorded supersession still
/// holds exactly, for the restack of that branch (at `tip`, onto `onto`).
/// Every recorded identity is read again; a child failing any of it is simply
/// absent, and keeps blocking. A child is only returned once it is held (see
/// [`HeldChild`]); one that is busy right now is not waited for, and blocks.
pub(crate) async fn verified_superseded_children(
    state: &crate::AppState,
    repo: &Path,
    parent_task: Uuid,
    branch: &str,
    tip: &str,
    onto: &str,
) -> Result<Vec<HeldChild>, String> {
    let candidates: Vec<Uuid> = {
        let tasks = state.task.tasks.read().await;
        let projects = state.project.projects.read().await;
        let parent_project = tasks
            .get(&parent_task)
            .and_then(|t| projects.get(&t.project_id).cloned());
        let ids = tasks
            .values()
            .filter(|t| {
                t.id != parent_task
                    && matches!(&t.branch_origin, Some(BranchOrigin::Stacked { parent_branch }) if parent_branch == branch)
                    && t.stack_supersession.is_some()
                    && match (&parent_project, projects.get(&t.project_id)) {
                        (Some(a), Some(b)) => same_repository(a, b),
                        _ => false,
                    }
            })
            .map(|t| t.id)
            .collect();
        ids
    };
    let mut held = Vec::new();
    for id in candidates {
        // Held first, then read: what is verified is what stays true.
        let Some(lease) = state.task_lifecycle_locks.try_acquire(id).await else { continue };
        let Ok(reservation) = reserve(state, id).await else { continue };
        let Ok(child) = task_of(state, id).await else { continue };
        let Some(rec) = child.stack_supersession.clone() else { continue };
        let holds = rec.phase == StackSupersessionPhase::Superseded
            && rec.parent_task == parent_task
            && rec.parent_branch == branch
            && rec.parent_tip == tip
            && child.branch_name.as_deref() == Some(rec.child_branch.as_str())
            && child.base_commit.as_deref() == Some(rec.child_base_commit.as_str())
            && child.status == TaskStatus::HumanReview
            && child.pr_url.is_none()
            && restack::exact_ref(repo, &rec.parent_ref).await?.as_deref() == Some(rec.parent_tip.as_str())
            && restack::exact_ref(repo, &rec.child_ref).await?.as_deref() == Some(rec.child_tip.as_str())
            && restack::exact_ref(repo, &format!("refs/heads/{}", rec.child_branch)).await?.as_deref()
                == Some(rec.child_tip.as_str())
            && restack::has_commit(repo, &rec.merge_commit).await?
            && restack::is_ancestor(repo, &rec.merge_commit, onto).await?
            && uncovered_paths(repo, &rec.child_base_commit, &rec.child_tip, &rec.merge_commit)
                .await?
                .1
                .is_empty();
        if !holds {
            continue;
        }
        let mut dirty = Vec::new();
        checkout_refusals(repo, "child", child.worktree_path.as_deref(), &rec.child_branch, &rec.child_tip, &mut dirty).await?;
        if !dirty.is_empty() {
            continue;
        }
        // The record may be visible in memory without being confirmed durable;
        // the restack rewrites Git, so it is confirmed first (a save of the
        // same board). One that cannot be confirmed does not count.
        let rec_id = rec.id;
        let confirmed = write(state, id, move |t| {
            t.stack_supersession
                .as_ref()
                .is_some_and(|r| r.id == rec_id && r.phase == StackSupersessionPhase::Superseded)
        })
        .await;
        if confirmed.is_err() {
            continue;
        }
        held.push(HeldChild {
            id,
            branch: rec.child_branch.clone(),
            _lease: lease,
            _reservation: reservation,
        });
    }
    Ok(held)
}

/// The parent and replacement Tasks the desktop operation names, found from
/// what the child records: its stacked-on branch, and the one Task of the
/// repository whose own pull request is `pr_number`. Anything ambiguous or
/// missing is a refusal; Preview and Apply still verify every identity.
async fn resolve_gui_identities(
    state: &crate::AppState,
    child_id: Uuid,
    pr_number: u64,
) -> Result<(Uuid, Uuid), String> {
    let tasks = state.task.tasks.read().await;
    let projects = state.project.projects.read().await;
    let child = tasks
        .get(&child_id)
        .ok_or("The Task is not on the board.")?;
    let Some(BranchOrigin::Stacked { parent_branch }) = &child.branch_origin else {
        return Err("This Task is not stacked on another Task's branch.".into());
    };
    let own_project = projects.get(&child.project_id);
    let same_repo = |t: &Task| match (own_project, projects.get(&t.project_id)) {
        (Some(a), Some(b)) => same_repository(a, b),
        _ => false,
    };
    let one = |found: Vec<Uuid>, what: &str| match found.as_slice() {
        [id] => Ok(*id),
        [] => Err(format!("No Task of this repository matches {what}.")),
        _ => Err(format!(
            "More than one Task matches {what}; nothing was chosen."
        )),
    };
    let parents = tasks
        .values()
        .filter(|t| {
            t.id != child_id
                && same_repo(t)
                && t.branch_name.as_deref() == Some(parent_branch.as_str())
        })
        .map(|t| t.id)
        .collect();
    let suffix = format!("/pull/{pr_number}");
    let replacements = tasks
        .values()
        .filter(|t| t.id != child_id && same_repo(t))
        .filter(|t| {
            t.authoritative_pr_url()
                .is_some_and(|u| u.trim_end_matches('/').ends_with(&suffix))
        })
        .map(|t| t.id)
        .collect();
    Ok((
        one(parents, &format!("the branch {parent_branch}"))?,
        one(replacements, &format!("pull request #{pr_number}"))?,
    ))
}

/// What recording the child Task as superseded by merged pull request
/// `pr_number` would do. Reads only.
#[tauri::command]
pub async fn preview_stack_supersession(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_number: u64,
) -> Result<Preview, String> {
    let child = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let (parent, replacement) = resolve_gui_identities(&state, child, pr_number).await?;
    preview(&state, child, parent, replacement, pr_number, None).await
}

/// The identities the preview showed, given back to Apply.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownIdentities {
    pub parent_tip: String,
    pub child_tip: String,
    pub merge_commit: String,
    pub target_branch: String,
}

/// Record the supersession the person confirmed. Never publishes, approves or
/// moves a Task.
#[tauri::command]
pub async fn apply_stack_supersession(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_number: u64,
    shown: ShownIdentities,
) -> Result<Outcome, String> {
    let child = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let (parent_task, replacement_task) = resolve_gui_identities(&state, child, pr_number).await?;
    let expected = Expected {
        parent_task,
        replacement_task,
        parent_tip: shown.parent_tip,
        child_tip: shown.child_tip,
        pr_number,
        merge_commit: shown.merge_commit,
        target_branch: shown.target_branch,
    };
    apply(&state, child, &expected).await
}

#[cfg(test)]
#[path = "stack_supersession_tests.rs"]
mod tests;
