// SPDX-License-Identifier: MPL-2.0
//! The explicit Human entry point for reconciling a merged pull request when
//! Rule D could not finish the Task. Closed-unmerged Tasks remain open because
//! the lifecycle has no separate truthful terminal state. The rules are in
//! [`crate::domain::delivery_reconciliation`]; this module observes GitHub
//! and the repository and asks them.
//!
//! GitHub is read first, outside the Task's lease (it is the network). Every
//! network or potentially slow git operation (commit fetches, diff, ancestry)
//! also runs outside the lease. After reacquiring the lease, the caller
//! verifies identities did not change and that the observation is still the
//! latest, then writes. Neither path writes an approval, a publication record
//! or a Rule D hold.

use std::collections::HashMap;
use std::path::Path;

use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::domain::delivery_reconciliation::{self as rules, CheckoutState};
use crate::domain::task::{ActivityKind, ExternalRef, Task, TaskPhase, TaskStatus};
use crate::pr_status::{PrKey, PrObservation};
use crate::worktree::restack;
use std::time::Duration;

/// A GitHub object fetch is network work and must not hold a Task lease.
const FETCH_DEADLINE: Duration = Duration::from_secs(60);
const FETCH_OUTPUT_LIMIT: u64 = 32 * 1024;

const CLOSED_WITHOUT_DELIVERY_UNSUPPORTED: &str = "SlashIt cannot close a Task as Done when its pull request was not merged. The current lifecycle has no separate closed-without-delivery state, so the Task and its work remain unchanged.";

/// Starting, locking and releasing the ref transaction are each bounded.
const TRANSACTION_DEADLINE: Duration = Duration::from_secs(10);

/// A prepared `git update-ref --stdin` transaction that only verifies refs.
///
/// Git takes each verified ref's lock at `prepare` and keeps it until the
/// transaction is aborted or the process ends, so a competing `git update-ref`
/// on those refs is refused for as long as this value lives. This protects
/// against Git writers that honor Git's ref locks; it does not stop a direct
/// edit of a ref file or a separate SlashIt process.
///
/// The child is owned here from spawn to release. If the holder is dropped
/// without [`Self::release`] (a cancelled command), stdin closes, which makes
/// Git abort the transaction and remove its locks, and a bounded reaper
/// finishes the child.
struct RefTransaction {
    child: Option<tokio::process::Child>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
}

impl RefTransaction {
    /// Lock every `(ref, expected object ID)` at exactly that value. An
    /// all-zero object ID means the ref must not exist.
    async fn prepare(repo: &Path, expectations: &[(String, String)]) -> Result<Self, String> {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut command = crate::host_process::tokio_command("git");
        command
            .args(["update-ref", "--stdin"])
            .current_dir(repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| {
            format!("Could not start the Git ref transaction: {e}. Nothing was changed.")
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(tokio::io::BufReader::new);
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            reap(child).await;
            return Err("The Git ref transaction has no pipes. Nothing was changed.".to_string());
        };
        let mut held = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout,
        };

        let mut script = String::from("start\n");
        for (name, oid) in expectations {
            script.push_str(&format!("verify {name} {oid}\n"));
        }
        script.push_str("prepare\n");
        let locked = tokio::time::timeout(TRANSACTION_DEADLINE, async {
            let stdin = held.stdin.as_mut().ok_or("no stdin")?;
            stdin
                .write_all(script.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdin.flush().await.map_err(|e| e.to_string())?;
            for wanted in ["start: ok", "prepare: ok"] {
                let mut line = String::new();
                let read = held
                    .stdout
                    .read_line(&mut line)
                    .await
                    .map_err(|e| e.to_string())?;
                if read == 0 || line.trim() != wanted {
                    return Err(format!("expected '{wanted}', got '{}'", line.trim()));
                }
            }
            Ok::<(), String>(())
        })
        .await;
        match locked {
            Ok(Ok(())) => Ok(held),
            Ok(Err(why)) => {
                held.release().await;
                Err(format!(
                    "The Project base or Task branch could not be locked at the verified commit \
                     ({why}). Nothing was changed."
                ))
            }
            Err(_) => {
                held.release().await;
                Err(
                    "Locking the Project base and Task branch timed out. Nothing was changed."
                        .to_string(),
                )
            }
        }
    }

    /// Abort the transaction (releasing every lock) and wait for Git to exit,
    /// killing it if it does not.
    async fn release(mut self) {
        use tokio::io::AsyncWriteExt;
        if let Some(mut stdin) = self.stdin.take() {
            let _ = tokio::time::timeout(TRANSACTION_DEADLINE, async {
                let _ = stdin.write_all(b"abort\n").await;
                let _ = stdin.flush().await;
            })
            .await;
        }
        if let Some(child) = self.child.take() {
            reap(child).await;
        }
    }
}

impl Drop for RefTransaction {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(child) = self.child.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(reap(child));
            }
        }
    }
}

/// Wait for `child` to exit after its stdin closed; kill it past the deadline.
async fn reap(mut child: tokio::process::Child) {
    if tokio::time::timeout(TRANSACTION_DEADLINE, child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

/// Deterministic barriers for the concurrency regressions.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum PausePoint {
    AfterVerify,
    AfterPreflight,
    BeforePrepare,
    AfterPrepare,
}

#[cfg(test)]
pub(crate) struct Pause {
    pub reached: std::sync::Arc<tokio::sync::Notify>,
    pub resume: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(test)]
pub(crate) static PAUSES: std::sync::Mutex<Vec<(Uuid, PausePoint, std::sync::Arc<Pause>)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
async fn test_pause(task_id: Uuid, point: PausePoint) {
    let pause = PAUSES
        .lock()
        .unwrap()
        .iter()
        .find(|(id, p, _)| *id == task_id && *p == point)
        .map(|(_, _, pause)| pause.clone());
    if let Some(pause) = pause {
        pause.reached.notify_one();
        // Bounded: a test that never resumes must fail, not hang.
        let _ = tokio::time::timeout(Duration::from_secs(30), pause.resume.notified()).await;
    }
}

/// Reconcile a merged pull request whose merged head is not the approved
/// commit. GitHub is asked again now; the Task finishes only if the merge
/// commit holds the approved change and the Task keeps no other work.
#[tauri::command]
pub async fn reconcile_merged_delivery(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: Option<String>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    let (pr_url, observation) = observe(&state, task_id, pr_url).await?;
    reconcile_merged(&state, task_id, &pr_url, &observation).await
}

/// Record that a Task's pull request was closed without being merged, and
/// close the Task without delivery. `confirmed_head` is the head the person
/// was shown; `reason` is kept on the Task's record.
#[tauri::command]
pub async fn close_task_without_delivery(
    _gui: GuiMutation,
    _state: tauri::State<'_, crate::AppState>,
    _task_id: String,
    _pr_url: Option<String>,
    _confirmed_head: Option<String>,
    _reason: String,
    _superseded_by: Option<String>,
) -> Result<Task, String> {
    Err(CLOSED_WITHOUT_DELIVERY_UNSUPPORTED.to_string())
}

/// GitHub's answer about the named pull request. The URL must be the Task's
/// current authoritative pull request; an obsolete or superseded reference is
/// refused before reaching GitHub. Returns the full observation (with its
/// generation) so the caller can verify freshness under the lease.
async fn observe(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: Option<String>,
) -> Result<(String, PrObservation), String> {
    let auth_url = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .ok_or("Task not found")?
        .authoritative_pr_url()
        .ok_or("This Task links no pull request. Nothing was changed.")?
        .to_string();
    let pr_url = match pr_url {
        Some(url) => {
            if !crate::pr_status::same_pr_url(&auth_url, &url) {
                return Err(format!(
                    "{url} is not this Task's authoritative pull request ({auth_url}). \
                     Nothing was changed."
                ));
            }
            url
        }
        None => auth_url,
    };
    let key = PrKey::from_pr_url(&pr_url).ok_or_else(|| {
        format!("{pr_url} is not a GitHub pull request URL. Nothing was changed.")
    })?;
    let observation = state.pr_statuses.refresh(&key).await.map_err(|e| {
        format!("GitHub could not be asked about {pr_url}, so nothing was changed: {e}")
    })?;
    Ok((pr_url, observation))
}

async fn current(state: &crate::AppState, task_id: Uuid) -> Result<Task, String> {
    state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or_else(|| "Task not found".to_string())
}

/// What the Task Checkout holds uncommitted, tracked or not.
async fn checkout_state(task: &Task) -> Result<CheckoutState, String> {
    let Some(path) = task
        .worktree_path
        .as_deref()
        .map(Path::new)
        .filter(|p| p.is_dir())
    else {
        return Ok(CheckoutState::Absent);
    };
    let entries = restack::git_entries(
        path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .await
    .map_err(|e| {
        format!("The Task Checkout could not be inspected, so nothing was changed: {e}")
    })?;
    // A rename or copy is followed by its source path as its own entry; only
    // entries with a status prefix name a path.
    let paths: Vec<String> = entries
        .iter()
        .filter_map(|e| {
            e.get(3..)
                .filter(|_| e.as_bytes().get(2) == Some(&b' '))
                .map(str::to_string)
        })
        .collect();
    Ok(if entries.is_empty() {
        CheckoutState::Clean
    } else {
        CheckoutState::Uncommitted(paths)
    })
}

/// Git read-only evidence queries ignore replacement objects: a
/// `refs/replace/*` entry must never change what an ancestry or content
/// question answers. (Grafts are refused outright in [`refuse_grafts`].)
const NO_REPLACE: &str = "--no-replace-objects";

async fn has_commit(repo: &Path, oid: &str) -> Result<bool, String> {
    if !restack::is_full_object_id(oid) {
        return Ok(false);
    }
    let spec = format!("{oid}^{{commit}}");
    let (code, _, stderr) = restack::git_ran(repo, &[NO_REPLACE, "cat-file", "-e", &spec]).await?;
    match code {
        Some(0) => Ok(true),
        Some(128) if stderr.contains("Not a valid object name") => Ok(false),
        _ => Err(format!("git could not inspect commit {oid}: {stderr}")),
    }
}

async fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    if !restack::is_full_object_id(ancestor) || !restack::is_full_object_id(descendant) {
        return Err(format!(
            "{ancestor:?} and {descendant:?} must both be full object IDs to be compared"
        ));
    }
    let (code, _, stderr) = restack::git_ran(
        repo,
        &[
            NO_REPLACE,
            "merge-base",
            "--is-ancestor",
            ancestor,
            descendant,
        ],
    )
    .await?;
    match code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git could not tell whether {ancestor} is an ancestor of {descendant}: {stderr}"
        )),
    }
}

async fn diff_names(repo: &Path, a: &str, b: &str) -> Result<Vec<String>, String> {
    let mut names = restack::git_entries(
        repo,
        &[
            NO_REPLACE,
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

/// A grafts file rewrites history the same way replacement objects do and
/// cannot be switched off per command, so evidence is refused while one exists.
async fn refuse_grafts(repo: &Path) -> Result<(), String> {
    let grafts = restack::git_text(repo, &["rev-parse", "--git-path", "info/grafts"]).await?;
    let grafts = Path::new(&grafts);
    let grafts = if grafts.is_absolute() {
        grafts.to_path_buf()
    } else {
        repo.join(grafts)
    };
    if grafts.exists() {
        return Err(
            "The repository has a grafts file, which rewrites commit ancestry, so nothing could \
             be verified. Nothing was changed."
                .to_string(),
        );
    }
    Ok(())
}

/// The Task branch's tip, or `None` when the Task has no branch or it is gone.
async fn branch_tip(repo: &Path, task: &Task) -> Result<Option<String>, String> {
    match task.branch_name.as_deref() {
        None => Ok(None),
        Some(branch) => restack::exact_ref(repo, &format!("refs/heads/{branch}")).await,
    }
}

/// Make sure `commit` is in the repository, fetching it from `origin` by its
/// object ID when it is not (GitHub serves a merge commit that way).
/// This may perform a network operation and must be called outside the Task
/// lifecycle lease.
async fn ensure_commit(repo: &Path, commit: &str, what: &str) -> Result<(), String> {
    if has_commit(repo, commit).await? {
        return Ok(());
    }
    let mut command = crate::host_process::tokio_command("git");
    command
        .args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--quiet",
            "origin",
            commit,
        ])
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let resource = repo.to_string_lossy().into_owned();
    let fetched = crate::acp::v1::process::run_bounded_shared_on(
        &resource,
        &mut command,
        FETCH_DEADLINE,
        FETCH_OUTPUT_LIMIT,
        std::future::pending(),
    )
    .await
    .map_err(|error| format!("Could not fetch {what} {commit} safely: {error:?}"))?;
    if !fetched.status.success() {
        return Err(format!(
            "Could not fetch {what} {commit} from origin (git exited {:?}: {}). Nothing was changed.",
            fetched.status.code(),
            String::from_utf8_lossy(&fetched.stderr).trim()
        ));
    }
    if has_commit(repo, commit).await? {
        Ok(())
    } else {
        Err(format!(
            "The {what} {commit} is not in the repository and could not be fetched from origin, \
             so nothing could be verified. Nothing was changed."
        ))
    }
}

/// The name of the Project's configured delivery base branch, or an error.
async fn project_base_branch(state: &crate::AppState, project_id: Uuid) -> Result<String, String> {
    state
        .project
        .projects
        .read()
        .await
        .get(&project_id)
        .and_then(|p| p.base.as_ref())
        .map(|b| b.branch().to_string())
        .ok_or_else(|| {
            "The Project has no configured base branch, so the pull request's target branch \
             cannot be verified. Nothing was changed."
                .to_string()
        })
}

/// The content evidence: what the approved change touched is all in the merge
/// commit, and so is anything else the Task branch holds. All git operations
/// here are local (commits must already be fetched); this must be called
/// outside the Task lifecycle lease.
async fn verify_integrated(
    repo: &Path,
    task: &Task,
    plan: &rules::MergedReconciliation,
) -> Result<(u32, Option<String>), String> {
    refuse_grafts(repo).await?;
    if !is_ancestor(repo, &plan.base_commit, &plan.approved_commit).await? {
        return Err(format!(
            "Local ancestry check failed: the Task's base {} is not an ancestor of the approved \
             commit {}, so what the approval changed cannot be shown. Nothing was changed.",
            plan.base_commit, plan.approved_commit
        ));
    }
    let diff = diff_names;
    let changed = diff(repo, &plan.base_commit, &plan.approved_commit).await?;
    let differing = diff(repo, &plan.approved_commit, &plan.merge_commit).await?;
    if let Some(refusal) = rules::content_refusal(
        "approved commit",
        &plan.approved_commit,
        &changed,
        &differing,
    ) {
        return Err(refusal);
    }

    // Unique committed work: a branch moved past (or away from) the approval
    // is accepted only when the merge holds everything it changed as well.
    // The tip is read once; the same OID is returned so the caller locks
    // exactly what was verified, never a newer tip.
    let verified_tip = branch_tip(repo, task).await?;
    match verified_tip.as_deref() {
        Some(tip) if tip != plan.approved_commit => {
            if !is_ancestor(repo, &plan.base_commit, tip).await? {
                return Err(format!(
                    "The Task branch is at {tip}, which is not built on the Task's base. It may \
                     hold work nothing delivered; recover it separately. Nothing was changed."
                ));
            }
            let changed = diff(repo, &plan.base_commit, tip).await?;
            let differing = diff(repo, tip, &plan.merge_commit).await?;
            if let Some(refusal) =
                rules::content_refusal("Task branch tip", tip, &changed, &differing)
            {
                return Err(format!(
                    "The Task branch holds work beyond the approved commit that the merge does not \
                     contain; recover it separately. {refusal}"
                ));
            }
        }
        _ => {}
    }
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(task).await?) {
        return Err(refusal);
    }
    Ok((
        u32::try_from(changed.len()).unwrap_or(u32::MAX),
        verified_tip,
    ))
}

/// Record `state` (and the merge commit, for a merge) on the reference to
/// `key`, as the merged poll does.
fn record_pr_reference(task: &mut Task, key: &PrKey, state: &str, merge_commit: Option<&str>) {
    task.record_pr_state(key.number, state);
    for r in &mut task.external_refs {
        if let ExternalRef::GithubPr {
            number,
            repo,
            state: s,
            merge_commit: m,
            ..
        } = r
        {
            if key.names(repo, *number) {
                *s = Some(state.to_string());
                if let Some(commit) = merge_commit {
                    *m = Some(commit.to_string());
                }
            }
        }
    }
}

/// The one configured base branch name that GitHub's PR base, the local ref
/// and the merge-commit ancestry were all verified against, with that ref's
/// tip at the time.
struct BaseEvidence {
    branch: String,
    tip: String,
}

/// Refuse if the pull request's `base_ref_name` does not exactly match the
/// Project's configured base branch (exact string equality, not
/// case-insensitive), or if the merge commit is not reachable from that
/// branch. Both checks are required: ancestry alone does not prove the PR
/// targeted the configured branch (a merge commit can become reachable from
/// any branch after a later merge). The `ensure_commit` call here may fetch
/// from origin; call this outside the Task lifecycle lease.
async fn verify_base_branch(
    state: &crate::AppState,
    repo: &Path,
    project_id: uuid::Uuid,
    merge_commit: &str,
    pr_base_ref: Option<&str>,
) -> Result<BaseEvidence, String> {
    let base_branch = project_base_branch(state, project_id).await?;
    let pr_base = pr_base_ref.ok_or_else(|| {
        "GitHub's answer includes no base branch name for the pull request, so its target \
         branch cannot be verified. Nothing was changed."
            .to_string()
    })?;
    if pr_base != base_branch {
        return Err(format!(
            "The pull request targeted '{pr_base}', not '{base_branch}', the Project's \
             configured base branch. Nothing was changed."
        ));
    }
    refuse_grafts(repo).await?;
    ensure_commit(repo, merge_commit, "merge commit").await?;
    let base_tip = restack::exact_ref(repo, &format!("refs/heads/{base_branch}"))
        .await
        .map_err(|e| format!("Could not read branch '{base_branch}': {e}"))?
        .ok_or_else(|| {
            format!(
                "The Project's configured base branch '{base_branch}' is not in the repository, \
                 so the pull request's target branch cannot be verified. Nothing was changed."
            )
        })?;
    if !is_ancestor(repo, merge_commit, &base_tip).await? {
        return Err(format!(
            "GitHub reports that the pull request targeted the Project's configured base \
             '{base_branch}', but the repository's local '{base_branch}' ref does not contain \
             merge commit {merge_commit}. Fetch and refresh the repository before trying again. \
             Nothing was changed."
        ));
    }
    Ok(BaseEvidence {
        branch: base_branch,
        tip: base_tip,
    })
}

/// [`reconcile_merged_delivery`] with GitHub's answer already read.
///
/// Network and potentially slow git operations (commit fetches, diff,
/// ancestry) run before the lifecycle lease. After reacquiring the lease the
/// call verifies identities and that the observation is still the latest
/// reading before writing.
pub(crate) async fn reconcile_merged(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
) -> Result<Task, String> {
    // --- PRE-FLIGHT (outside the lifecycle lease) ---
    // Read task and project without holding any exclusive lock.
    let pre_task = current(state, task_id).await?;
    let repo = crate::commands::integration::repo_path_of(state, pre_task.project_id).await?;

    // Run domain checks on the current task state.
    let pre_plan = rules::merged_reconciliation(&pre_task, pr_url, &observation.status)?;

    // Verify base branch; may fetch the merge commit from origin. The branch
    // name it returns is the one the PR base, the local ref and the ancestry
    // were all checked against.
    let base = verify_base_branch(
        state,
        Path::new(&repo),
        pre_task.project_id,
        &pre_plan.merge_commit,
        observation.status.base_ref_name.as_deref(),
    )
    .await?;

    // Fetch approved and base commits if not already present, then verify
    // content. All of this may hit the network or be slow.
    ensure_commit(
        Path::new(&repo),
        &pre_plan.approved_commit,
        "approved commit",
    )
    .await?;
    ensure_commit(Path::new(&repo), &pre_plan.base_commit, "Task base commit").await?;
    let (paths, pre_tip) = verify_integrated(Path::new(&repo), &pre_task, &pre_plan).await?;
    #[cfg(test)]
    test_pause(task_id, PausePoint::AfterVerify).await;
    let pre_base = base.branch.clone();
    let pre_base_tip = base.tip.clone();

    // --- SERIALIZED PHASE ---
    // Lock order: Project gate, target-branch lock, Task lease, then the Git
    // ref transaction. The exclusive Project gate is the one every
    // Project-base writer takes, so the configured base cannot change from
    // this final read until terminalization is over.
    #[cfg(test)]
    test_pause(task_id, PausePoint::AfterPreflight).await;
    let _gate = state.task.project_gate.write(pre_task.project_id).await;
    if project_base_branch(state, pre_task.project_id).await? != pre_base {
        return Err(
            "The Project's configured base branch changed between verification and \
             terminalization. Nothing was changed."
                .to_string(),
        );
    }
    let _target = state
        .task_lifecycle_locks
        .acquire(crate::commands::integration::target_lock_id(
            pre_task.project_id,
            &pre_base,
        ))
        .await?;
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    // Re-read task under the lease: nothing sampled before waiting is reliable.
    let task = current(state, task_id).await?;
    if task.branch_name != pre_task.branch_name || task.worktree_path != pre_task.worktree_path {
        return Err(
            "The Task's branch or Checkout changed between verification and terminalization. \
             Nothing was changed."
                .to_string(),
        );
    }

    // An interrupted cleanup leaves the checkout in an unknown state. Only the
    // Task's own cleanup recovery may resolve it; reconciliation must not
    // finish over it.
    if task.cleanup_in_flight {
        return Err(
            "The cleanup of this Task's checkout was interrupted and is unfinished. Recover that \
             cleanup through the Task's own cleanup recovery before reconciling the merged \
             delivery. Nothing was changed."
                .to_string(),
        );
    }

    // Verify the observation is still the latest reading of this pull request.
    // The admission gate is taken briefly here and must not be held while
    // waiting for the lifecycle lease (the reverse order would deadlock).
    if !state.pr_statuses.admit(observation).await {
        return Err(
            "The pull request status observation was superseded before this task could be \
             finished; refresh and try again. Nothing was changed."
                .to_string(),
        );
    }

    // Re-verify domain checks under the lease to catch any identity change.
    let plan = rules::merged_reconciliation(&task, pr_url, &observation.status)?;

    // The commit IDs the content was verified against must still match.
    if plan.approved_commit != pre_plan.approved_commit || plan.base_commit != pre_plan.base_commit
    {
        return Err(
            "The Task's approval or base changed between verification and terminalization. \
             Nothing was changed."
                .to_string(),
        );
    }

    // The Checkout is what terminalization removes; it must still be clean.
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(&task).await?) {
        return Err(refusal);
    }

    // Terminalization may remove a clean Task Checkout. If its branch ref is
    // gone, retain the checkout unless an existing SlashIt recovery ref can
    // be verified to preserve the exact commit checked out there.
    let mut recovery_expectation: Option<(String, String)> = None;
    if pre_tip.is_none()
        && task
            .worktree_path
            .as_deref()
            .is_some_and(|path| Path::new(path).is_dir())
    {
        let checkout = task.worktree_path.as_deref().expect("checked above");
        let checkout_head = restack::git_text(
            Path::new(checkout),
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )
        .await
        .map_err(|e| format!("Could not verify the Task Checkout's commit: {e}"))?;
        let recovery_ref = restack::backup_ref(task_id);
        let recovery_tip = restack::exact_ref(Path::new(&repo), &recovery_ref)
            .await
            .map_err(|e| format!("Could not verify recovery ref {recovery_ref}: {e}"))?;
        if recovery_tip.as_deref() != Some(checkout_head.as_str()) {
            return Err(format!(
                "The Task branch is absent and no matching verified recovery ref preserves \
                 Checkout commit {checkout_head}. The Checkout was kept. Nothing was changed."
            ));
        }
        // The recovery ref is locked with the others, so it cannot move or
        // vanish before the Checkout is removed.
        recovery_expectation = Some((recovery_ref, checkout_head));
    }

    // Lock the exact refs the verification read and keep them locked until
    // terminalization is over. A moved ref, or one that cannot be locked,
    // refuses here, before anything is written.
    #[cfg(test)]
    test_pause(task_id, PausePoint::BeforePrepare).await;
    let mut expectations = vec![(format!("refs/heads/{pre_base}"), pre_base_tip.clone())];
    if let Some(branch) = task.branch_name.as_deref() {
        expectations.push((
            format!("refs/heads/{branch}"),
            pre_tip
                .clone()
                .unwrap_or_else(|| "0".repeat(pre_base_tip.len())),
        ));
    }
    expectations.extend(recovery_expectation);
    let transaction = RefTransaction::prepare(Path::new(&repo), &expectations).await?;
    #[cfg(test)]
    test_pause(task_id, PausePoint::AfterPrepare).await;

    let key = plan.key.clone();
    let merge_commit = plan.merge_commit.clone();
    let record_merge = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            record_pr_reference(t, &key, "MERGED", Some(&merge_commit));
        }
    };
    let entry = ActivityKind::MergedDeliveryReconciled {
        number: plan.key.number,
        merged_head: plan.merged_head.clone(),
        merge_commit: plan.merge_commit.clone(),
        approved_commit: plan.approved_commit.clone(),
        paths,
    };
    let complete = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            t.overall_progress = 100;
            t.phase = TaskPhase::Complete;
            t.record_activity(entry.clone());
        }
    };
    let mut request = crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done);
    request.record_first = Some(&record_merge);
    request.on_success = Some(&complete);
    let terminalized = crate::lifecycle::terminalize_leased(
        crate::commands::task::terminalize_ctx(state),
        task_id,
        crate::lifecycle::Origin::User,
        request,
    )
    .await;
    transaction.release().await;
    let done = terminalized.map_err(|refusal| match refusal {
        // Its message already says what happened: a record written but not
        // confirmed durable is not "not finished", so it is reported as is.
        crate::lifecycle::TerminalizeRefusal::NotRecorded(message) => message,
        other => {
            format!("The merged delivery was verified, but the Task was not finished: {other}")
        }
    })?;
    crate::lifecycle::supersede_pending_stop(crate::commands::task::executor_of(state), task_id);
    Ok(done)
}

/// [`close_task_without_delivery`] with GitHub's answer already read.
///
/// The current lifecycle cannot represent closed-without-delivery truthfully,
/// so refuse without changing the Task or its work.
#[cfg(test)]
pub(crate) async fn close_without_delivery(
    _state: &crate::AppState,
    _task_id: Uuid,
    _pr_url: &str,
    _observation: &PrObservation,
    _confirmed_head: Option<&str>,
    _reason: &str,
    _superseded_by: Option<&str>,
) -> Result<Task, String> {
    Err(CLOSED_WITHOUT_DELIVERY_UNSUPPORTED.to_string())
}

#[cfg(test)]
#[path = "delivery_reconciliation_tests.rs"]
mod tests;
