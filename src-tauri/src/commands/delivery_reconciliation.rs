// SPDX-License-Identifier: MPL-2.0
//! The explicit Human entry points for finishing a Task truthfully when the
//! automatic delivery path cannot: reconciling a merged pull request (from
//! verified content, or by acknowledging work that evolved after approval),
//! and closing a Task without delivery (a closed-unmerged pull request, a
//! cancellation, or a supersession). The rules are in
//! [`crate::domain::delivery_reconciliation`]; this module observes GitHub
//! and the repository and asks them.
//!
//! GitHub is read first, outside the Task's lease (it is the network). Every
//! network or potentially slow git operation (commit fetches, diff, ancestry)
//! also runs outside the lease. After reacquiring the lease, the caller
//! verifies identities did not change and that the observation is still the
//! latest, then writes. Neither path writes an approval, a publication record
//! or a Rule D hold.

use std::collections::{HashMap, HashSet};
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
        let verifies: String = expectations
            .iter()
            .map(|(name, oid)| format!("verify {name} {oid}\n"))
            .collect();
        Self::start(repo, &["update-ref", "--stdin"], &verifies)
            .await
            .map_err(|why| {
                format!(
                    "The Project base or Task branch could not be locked at the verified commit \
                     ({why}). Nothing was changed."
                )
            })
    }

    /// Hold the `HEAD` of the Checkout whose Git directory is `git_dir` at
    /// `oid`, itself and not the branch it names, so Git refuses to switch,
    /// detach or commit there. Git runs in `repo`: the Checkout may be removed
    /// while this is held.
    async fn prepare_head(repo: &Path, git_dir: &str, oid: &str) -> Result<Self, String> {
        let git_dir = format!("--git-dir={git_dir}");
        let verify = format!("option no-deref\nverify HEAD {oid}\n");
        Self::start(repo, &[&git_dir, "update-ref", "--stdin"], &verify).await
    }

    async fn start(repo: &Path, args: &[&str], verifies: &str) -> Result<Self, String> {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mut command = crate::host_process::tokio_command("git");
        command
            .args(args)
            .current_dir(repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|e| format!("could not start the Git ref transaction: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(tokio::io::BufReader::new);
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            reap(child).await;
            return Err("the Git ref transaction has no pipes".to_string());
        };
        let mut held = Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout,
        };

        let script = format!("start\n{verifies}prepare\n");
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
                Err(why)
            }
            Err(_) => {
                held.release().await;
                Err("locking timed out".to_string())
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
    CheckoutHeld,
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
    acknowledgment: Option<rules::EvolvedAcknowledgment>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    let (pr_url, observation) = observe(&state, task_id, pr_url).await?;
    reconcile_merged_with(&state, task_id, &pr_url, &observation, acknowledgment.as_ref()).await
}

/// What a person is shown before acknowledging a merge whose approved work
/// evolved, in two layers: the Git proof that controls the gate, and the
/// reviewer's functional assessment that only informs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EvolvedAcknowledgmentPreview {
    pub acknowledgment: rules::EvolvedAcknowledgment,
    pub differing_paths: Vec<String>,
    pub proof: rules::DeliveryProof,
    pub assessment: rules::FunctionalAssessment,
    /// Where a coordinator or reviewer puts the assessment for this Task.
    pub assessment_path: String,
}

/// Verify, from fresh GitHub evidence and local Git, that a merged Task's
/// approved work evolved and was integrated, and say what changed since the
/// approval. Writes nothing to the Task; confirming is
/// `reconcile_merged_delivery` with the returned acknowledgment.
#[tauri::command]
pub async fn preview_merged_acknowledgment(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: Option<String>,
) -> Result<EvolvedAcknowledgmentPreview, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    let (pr_url, observation) = observe(&state, task_id, pr_url).await?;
    preview_with(&state, task_id, &pr_url, &observation).await
}

/// [`preview_merged_acknowledgment`] with GitHub's answer already read.
async fn preview_with(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
) -> Result<EvolvedAcknowledgmentPreview, String> {
    let pre = preflight(state, task_id, pr_url, observation, true).await?;
    let (proof, review) = pre
        .proof
        .ok_or("No Git proof was made, so nothing can be acknowledged. Nothing was changed.")?;
    Ok(EvolvedAcknowledgmentPreview {
        acknowledgment: acknowledgment_of(
            &pre.plan,
            &pre.base,
            &proof,
            pre.tip,
            pre.checkout.as_ref(),
            review.version,
        ),
        differing_paths: pre.differences,
        proof,
        assessment: review.assessment,
        assessment_path: review.path.display().to_string(),
    })
}

fn assessment_file(state: &crate::AppState, task_id: Uuid) -> std::path::PathBuf {
    state
        .paths
        .data_dir()
        .join("delivery-assessments")
        .join(format!("{task_id}.json"))
}

/// Where what a person was shown at confirmation is kept, outside the board.
fn acknowledgment_record(state: &crate::AppState, task_id: Uuid) -> std::path::PathBuf {
    state
        .paths
        .data_dir()
        .join("delivery-acknowledgments")
        .join(format!("{task_id}.json"))
}

/// What a person was shown when they confirmed. It is kept in this record and
/// not on the Task board, whose readers refuse a field they do not declare: a
/// board holding one could not be opened by the previous release.
#[derive(serde::Serialize)]
struct AcknowledgmentRecord<'a> {
    confirmed_at: chrono::DateTime<chrono::Utc>,
    #[serde(flatten)]
    acknowledgment: &'a rules::EvolvedAcknowledgment,
    /// What the merge held of each approved path that changed since.
    approved_paths: &'a [rules::PathEvolution],
    assessment_author: Option<&'a str>,
    warning: Option<String>,
}

/// Durably write the record, before anything is finished or removed. The board
/// says whether the Task was then finished; a later confirmation replaces it.
fn record_acknowledgment(
    path: &Path,
    acknowledgment: &rules::EvolvedAcknowledgment,
    approved_paths: &[rules::PathEvolution],
    shown: &rules::FunctionalAssessment,
) -> Result<(), String> {
    let record = AcknowledgmentRecord {
        confirmed_at: chrono::Utc::now(),
        acknowledgment,
        approved_paths,
        assessment_author: shown.author.as_deref(),
        warning: shown.reservation(),
    };
    serde_json::to_vec_pretty(&record)
        .map_err(|e| e.to_string())
        .and_then(|bytes| {
            slashit_durable_fs::write_atomic(
                path,
                &bytes,
                slashit_durable_fs::Permissions::OwnerOnly,
            )
            .map_err(|e| e.to_string())
        })
        .map(|_| ())
        .map_err(|e| {
            format!(
                "What you were shown could not be recorded, so the Task was not finished: {e}. \
                 The Task and its Checkout were not changed."
            )
        })
}

/// Everything a preview showed that a confirmation must still find.
fn acknowledgment_of(
    plan: &rules::MergedReconciliation,
    base: &BaseEvidence,
    proof: &rules::DeliveryProof,
    task_branch_tip: Option<String>,
    checkout: Option<&CheckoutIdentity>,
    assessment_version: String,
) -> rules::EvolvedAcknowledgment {
    rules::EvolvedAcknowledgment {
        pr_url: plan.pr_url.clone(),
        base_branch: base.branch.clone(),
        task_base: plan.base_commit.clone(),
        common_base: proof.common_base.clone(),
        real_parent: proof.real_parent.clone(),
        approved_commit: plan.approved_commit.clone(),
        published_commit: plan.published_commit.clone(),
        merged_head: plan.merged_head.clone(),
        merge_commit: plan.merge_commit.clone(),
        task_branch_tip,
        review_arrival: plan.review_arrival,
        checkout_head: checkout.map(|c| c.head.clone()),
        checkout_ref: checkout.map(|c| c.head_ref.clone()),
        assessment_version,
        approved_paths_version: approved_paths_version(&proof.approved_paths),
    }
}

/// The version of the approved-path evidence shown. The commits do not fix it:
/// a shallow repository that is deepened later lists more of their history.
fn approved_paths_version(paths: &[rules::PathEvolution]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    // Debug quotes every string, so no two lists read the same.
    hash.update(format!("{paths:?}"));
    format!("sha256:{}", hex::encode(hash.finalize()))
}

const PREVIEW_AGAIN: &str =
    "What you previewed is no longer what SlashIt sees: the identities, the base, the \
     evidence for approved paths or the functional assessment no longer match. Preview it again \
     before confirming. Nothing was changed.";

/// The most an assessment file may hold.
const ASSESSMENT_LIMIT: u64 = 64 * 1024;

/// One reading of the assessment. The gate, the preview and the record all use
/// the same one, so what let an acknowledgment pass is what its version names.
struct Review {
    path: std::path::PathBuf,
    version: String,
    assessment: rules::FunctionalAssessment,
}

/// The supplied assessment, judged against `plan`, and the version of what
/// was read. Anything that cannot be read is "not verified", never an error: it
/// then supports no intentional removal, and nothing else in it gates.
async fn read_assessment(
    path: &Path,
    plan: &rules::MergedReconciliation,
) -> (String, rules::FunctionalAssessment) {
    use rules::FunctionalAssessment as Assessment;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    let unread = |version: &str, why: &str| (version.to_string(), Assessment::not_verified(why));
    match tokio::fs::metadata(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return unread("none", "No functional assessment was supplied.")
        }
        Ok(meta) if meta.is_file() => {}
        _ => return unread("unreadable", "The assessment could not be read."),
    }
    let mut bytes = Vec::new();
    let read = match tokio::fs::File::open(path).await {
        Ok(file) => file.take(ASSESSMENT_LIMIT + 1).read_to_end(&mut bytes).await,
        Err(e) => Err(e),
    };
    if read.is_err() {
        return unread("unreadable", "The assessment could not be read.");
    }
    if bytes.len() as u64 > ASSESSMENT_LIMIT {
        return unread("oversized", "The assessment is larger than 64 KiB.");
    }
    let version = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
    let assessment = match serde_json::from_slice(&bytes) {
        Ok(supplied) => rules::assess(supplied, plan),
        Err(e) => Assessment::not_verified(format!("The assessment is not valid: {e}")),
    };
    (version, assessment)
}

/// Close a Task without delivery: its linked pull request was closed
/// unmerged (`confirmed_head` is the head the person was shown), or it links
/// none and is cancelled, or superseded when `superseded_by` names the pull
/// request that replaced it. `reason` is kept on the Task's record. The
/// Task's branch is preserved and nothing is claimed as delivered.
#[tauri::command]
pub async fn close_task_without_delivery(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: Option<String>,
    confirmed_head: Option<String>,
    reason: String,
    superseded_by: Option<String>,
) -> Result<Task, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    if current(&state, task_id).await?.authoritative_pr_url().is_none() {
        return close_unlinked(&state, task_id, &reason, superseded_by.as_deref()).await;
    }
    let (pr_url, observation) = observe(&state, task_id, pr_url).await?;
    close_without_delivery(
        &state,
        task_id,
        &pr_url,
        &observation,
        confirmed_head.as_deref(),
        &reason,
        superseded_by.as_deref(),
    )
    .await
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

/// Which Task Checkout was verified and what it had checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckoutIdentity {
    git_dir: String,
    head: String,
    /// The ref `HEAD` names, or `HEAD` when detached.
    head_ref: String,
}

async fn checkout_identity(task: &Task) -> Result<Option<CheckoutIdentity>, String> {
    let Some(path) = task
        .worktree_path
        .as_deref()
        .map(Path::new)
        .filter(|p| p.is_dir())
    else {
        return Ok(None);
    };
    let read = |args: &'static [&'static str]| async move {
        restack::git_text(path, args).await.map_err(|e| {
            format!("Could not verify the Task Checkout's commit, so nothing was changed: {e}")
        })
    };
    Ok(Some(CheckoutIdentity {
        git_dir: read(&["rev-parse", "--absolute-git-dir"]).await?,
        head: read(&["rev-parse", "--verify", "HEAD^{commit}"]).await?,
        head_ref: read(&["rev-parse", "--symbolic-full-name", "HEAD"]).await?,
    }))
}

const CHECKOUT_CHANGED: &str =
    "The Task Checkout changed after it was verified, so it was kept. Nothing was changed.";

/// Lock the verified Checkout's `HEAD` and confirm it is still what was
/// verified. The lock is held by the returned transaction and keeps Git from
/// moving `HEAD` until the Checkout is removed; it does not stop a process
/// that ignores Git's locks.
async fn hold_checkout(
    repo: &Path,
    task: &Task,
    verified: Option<&CheckoutIdentity>,
) -> Result<Option<RefTransaction>, String> {
    let held = match verified {
        None => None,
        Some(identity) => Some(
            RefTransaction::prepare_head(repo, &identity.git_dir, &identity.head)
                .await
                .map_err(|why| format!("{CHECKOUT_CHANGED} ({why})"))?,
        ),
    };
    if checkout_identity(task).await?.as_ref() != verified {
        if let Some(held) = held {
            held.release().await;
        }
        return Err(CHECKOUT_CHANGED.to_string());
    }
    Ok(held)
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

/// The paths that differ, for display and for comparisons that only refuse
/// more when two names look alike. Not for naming a file back to Git.
async fn diff_names(repo: &Path, a: &str, b: &str) -> Result<Vec<String>, String> {
    Ok(diff_paths(repo, a, b)
        .await?
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// The paths that differ, as the bytes Git stores.
async fn diff_paths(repo: &Path, a: &str, b: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut names = restack::git_entries_bytes(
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

/// Everything verified before the Task's lease is taken.
struct Preflight {
    pre_task: Task,
    repo: String,
    plan: rules::MergedReconciliation,
    base: BaseEvidence,
    /// Paths the approved change touched (verified mode) or that differ
    /// between the approved commit and the merged head (evolved mode).
    differences: Vec<String>,
    paths: u32,
    tip: Option<String>,
    /// Read before the verification, which judges this commit.
    checkout: Option<CheckoutIdentity>,
    /// Made for a Human acknowledgment only, with the assessment it was made with.
    proof: Option<(rules::DeliveryProof, Review)>,
}

/// Network and slow git checks, outside the lease. `evolved` selects the
/// Human acknowledgment evidence instead of the automatic content check.
async fn preflight(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
    evolved: bool,
) -> Result<Preflight, String> {
    let pre_task = current(state, task_id).await?;
    let repo = crate::commands::integration::repo_path_of(state, pre_task.project_id).await?;
    let checkout = checkout_identity(&pre_task).await?;
    let plan = if evolved {
        rules::evolved_reconciliation(&pre_task, pr_url, &observation.status)?
    } else {
        rules::merged_reconciliation(&pre_task, pr_url, &observation.status)?
    };
    // The branch name returned is the one the PR base, the local ref and the
    // ancestry were all checked against; it may fetch the merge commit.
    let base = verify_base_branch(
        state,
        Path::new(&repo),
        pre_task.project_id,
        &plan.merge_commit,
        observation.status.base_ref_name.as_deref(),
    )
    .await?;
    let repo_path = Path::new(&repo);
    ensure_commit(repo_path, &plan.approved_commit, "approved commit").await?;
    ensure_commit(repo_path, &plan.base_commit, "Task base commit").await?;
    if evolved {
        if let Some(published) = plan.published_commit.as_deref() {
            ensure_commit(repo_path, published, "published commit").await?;
        }
        ensure_commit(repo_path, &plan.merged_head, "merged head").await?;
        let path = assessment_file(state, task_id);
        let (version, assessment) = read_assessment(&path, &plan).await;
        let review = Review {
            path,
            version,
            assessment,
        };
        let (differences, tip, proof) =
            verify_evolved(repo_path, &pre_task, &plan, checkout.as_ref(), &review).await?;
        let paths = u32::try_from(differences.len()).unwrap_or(u32::MAX);
        let proof = Some((proof, review));
        return Ok(Preflight {
            pre_task,
            repo,
            plan,
            base,
            differences,
            paths,
            tip,
            checkout,
            proof,
        });
    }
    let (paths, tip) = verify_integrated(repo_path, &pre_task, &plan).await?;
    Ok(Preflight {
        pre_task,
        repo,
        plan,
        base,
        differences: Vec::new(),
        paths,
        tip,
        checkout,
        proof: None,
    })
}

/// A throwaway bare repository that borrows the Project's objects. It has no
/// attributes, hooks or configuration of its own, and Git is told to read no
/// other, so a composition made in it can only use the built-in text and binary
/// merges: no local merge driver exists there to run, and nothing is written to
/// the Project's repository.
struct Composer {
    dir: tempfile::TempDir,
}

impl Composer {
    async fn new(repo: &Path) -> Result<Self, String> {
        let dir = tempfile::tempdir()
            .map_err(|e| format!("No scratch repository could be made: {e}. Nothing was changed."))?;
        let objects = restack::git_text(repo, &["rev-parse", "--git-path", "objects"]).await?;
        let objects = repo.join(objects);
        let format = restack::git_text(repo, &["rev-parse", "--show-object-format"]).await?;
        let composer = Self { dir };
        let format = format!("--object-format={format}");
        let (code, _, stderr) = composer
            .git(&["init", "--quiet", "--bare", "--template=", &format, "."])
            .await?;
        if code != Some(0) {
            return Err(format!(
                "No scratch repository could be made: {stderr}. Nothing was changed."
            ));
        }
        let alternates = composer.dir.path().join("objects/info");
        std::fs::create_dir_all(&alternates)
            .and_then(|()| {
                std::fs::write(
                    alternates.join("alternates"),
                    format!("{}\n", objects.display()),
                )
            })
            .map_err(|e| format!("No scratch repository could be made: {e}. Nothing was changed."))?;
        Ok(composer)
    }

    /// Git in the scratch repository: its exit code, its output as the entries
    /// of a NUL-separated listing (`-z`), and its errors. The output is not
    /// trimmed, since a path may start or end with whitespace.
    async fn git(&self, args: &[&str]) -> Result<(Option<i32>, Vec<String>, String), String> {
        let mut command = crate::host_process::tokio_command("git");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_ATTR_SOURCE",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ] {
            command.env_remove(name);
        }
        // `core.attributesFile` has a default outside any configuration file.
        let output = command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .args([NO_REPLACE, "-c", "core.attributesFile=/dev/null"])
            .args(args)
            .current_dir(self.dir.path())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("Failed to run git: {e}"))?;
        let listed = String::from_utf8_lossy(&output.stdout);
        let mut entries: Vec<String> = listed.split('\0').map(str::to_string).collect();
        if entries.last().is_some_and(String::is_empty) {
            entries.pop();
        }
        Ok((
            output.status.code(),
            entries,
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }

    /// Compose `head` with `parent` in memory, from `merge_base` when given
    /// (Git 2.40) and from their own common base otherwise. Exit 1 is a
    /// conflict. The first entry is the composed tree.
    async fn compose(
        &self,
        merge_base: Option<&str>,
        parent: &str,
        head: &str,
    ) -> Result<(Option<i32>, Vec<String>, String), String> {
        let merge_base = merge_base.map(|base| format!("--merge-base={base}"));
        let mut args = vec!["merge-tree", "--write-tree", "--name-only", "-z"];
        args.extend(merge_base.as_deref());
        args.extend([parent, head]);
        self.git(&args).await
    }

    /// The paths on which two trees differ, one of them possibly only here.
    async fn differing(&self, a: &str, b: &str) -> Result<Vec<String>, String> {
        let args = ["diff-tree", "-r", "-z", "--name-only", "--no-renames", a, b];
        match self.git(&args).await? {
            (Some(0), paths, _) => Ok(paths),
            (_, _, stderr) => Err(format!(
                "Git could not compare the composed tree: {stderr}. Nothing was changed."
            )),
        }
    }
}

/// The paths a conflicted `merge-tree --name-only` lists: after the tree, up
/// to the empty entry before its messages.
fn conflicted_paths(out: &[String]) -> Vec<String> {
    out.iter()
        .skip(1)
        .take_while(|entry| !entry.is_empty())
        .cloned()
        .collect()
}

/// `paths` for a sentence, bounded.
fn named(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    match (shown.is_empty(), paths.len() - shown.len()) {
        (true, _) => "paths Git did not name".to_string(),
        (_, 0) => shown.join(", "),
        (_, more) => format!("{} and {more} more", shown.join(", ")),
    }
}

/// `commit`'s files: path to mode, type and object ID.
async fn tree_entries(repo: &Path, commit: &str) -> Result<HashMap<Vec<u8>, String>, String> {
    let listed = restack::git_entries_bytes(
        repo,
        &[NO_REPLACE, "ls-tree", "-r", "-z", "--full-tree", commit],
    )
    .await?;
    listed
        .into_iter()
        .map(|entry| {
            let tab = entry
                .iter()
                .position(|b| *b == b'\t')
                .ok_or("git ls-tree gave an incomplete answer. Nothing was changed.")?;
            Ok((
                entry[tab + 1..].to_vec(),
                String::from_utf8_lossy(&entry[..tab]).into_owned(),
            ))
        })
        .collect()
}

/// The file mode of a [`tree_entries`] value.
fn mode(entry: Option<&String>) -> Option<&str> {
    entry.and_then(|e| e.split(' ').next())
}

/// The file mode the approval set: `after`'s, when `before` had another. A file
/// the approval added had the plain mode to go back to.
fn set_mode<'a>(before: Option<&String>, after: Option<&'a String>) -> Option<&'a str> {
    mode(after).filter(|m| *m != mode(before).unwrap_or("100644"))
}

/// The files at each best common ancestor of the Task's base and `commit`: the
/// Task's base itself when `commit` descends from it. None for unrelated
/// histories.
async fn fork_points(
    repo: &Path,
    task_base: &str,
    commit: &str,
) -> Result<Vec<HashMap<Vec<u8>, String>>, String> {
    let (code, out, stderr) = restack::git_ran(
        repo,
        &[NO_REPLACE, "merge-base", "--all", task_base, commit],
    )
    .await?;
    if !matches!(code, Some(0 | 1)) {
        return Err(format!(
            "git could not find where {commit} left the Task's base: {stderr}. Nothing was changed."
        ));
    }
    let mut forks = Vec::new();
    for fork in out.lines() {
        forks.push(tree_entries(repo, fork).await?);
    }
    Ok(forks)
}

/// How often each non-blank line appears in the file `entry` names.
async fn line_counts(
    repo: &Path,
    entry: Option<&String>,
) -> Result<HashMap<Vec<u8>, usize>, String> {
    let mut counts = HashMap::new();
    let Some(oid) = entry.and_then(|e| e.split_once(" blob ")).map(|(_, o)| o) else {
        return Ok(counts);
    };
    let bytes = restack::git_entries_bytes(repo, &[NO_REPLACE, "cat-file", "blob", oid])
        .await?
        .join(&0);
    for line in bytes.split(|b| *b == b'\n') {
        if !line.trim_ascii().is_empty() {
            *counts.entry(line.to_vec()).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

/// One three-way step that produced delivered content: `result` came from
/// `ours` and the base branch's `theirs`, whose common base is `held`.
struct BaseStep<'a> {
    held: &'a str,
    ours: &'a str,
    theirs: &'a str,
    result: &'a str,
}

/// Approved work a step took back: where, and what shows it.
struct TookBack {
    path: String,
    how: String,
}

/// `line`, bounded for a message.
fn shown_line(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    let mut shown: String = text.chars().take(80).collect();
    if shown.len() < text.len() {
        shown.push('…');
    }
    shown
}

/// How often `line` appears.
fn count_of(counts: &HashMap<Vec<u8>, usize>, line: &[u8]) -> usize {
    counts.get(line).copied().unwrap_or(0)
}

/// The lines only `counts` has, exactly once: in `counts` and not in `other`.
fn own_lines<'a>(
    counts: &'a HashMap<Vec<u8>, usize>,
    other: &'a HashMap<Vec<u8>, usize>,
) -> impl Iterator<Item = &'a Vec<u8>> {
    counts
        .iter()
        .filter(|(line, count)| **count == 1 && count_of(other, line) == 0)
        .map(|(line, _)| line)
}

/// The first path on which the base branch took back part of the approved
/// change that it already held by content, whatever commits brought it there
/// (a cherry-pick, a squash), or `None`.
///
/// "Part of the change" is a line the approval added that appears once in the
/// approved file and not in the Task's base, the reverse for a removed line,
/// a file mode the approval set, or a whole file entry. Repeated lines such as
/// closing braces say nothing about whose they are.
///
/// Only what the base held can be taken back. A base that still had a line the
/// approval removed never held that removal, so adding more copies of the line
/// (another function with the same signature, say) is the base advancing. Nor
/// did a side branch that forked before the line or the file existed: what it
/// lacks counts as removed only if it was there when it left the Task's base
/// ([`fork_points`]).
async fn base_took_back(
    repo: &Path,
    task_base: &str,
    approved: &str,
    step: BaseStep<'_>,
) -> Result<Option<TookBack>, String> {
    let before = tree_entries(repo, task_base).await?;
    let after = tree_entries(repo, approved).await?;
    let held = tree_entries(repo, step.held).await?;
    let ours = tree_entries(repo, step.ours).await?;
    let theirs = tree_entries(repo, step.theirs).await?;
    let result = tree_entries(repo, step.result).await?;
    let mut paths: Vec<&Vec<u8>> = before.keys().chain(after.keys()).collect();
    paths.sort();
    paths.dedup();
    // Read only when something the approval removed is back.
    let mut forks: Option<Vec<HashMap<Vec<u8>, String>>> = None;
    for path in paths {
        let (b, a) = (before.get(path), after.get(path));
        let (h, t) = (held.get(path), theirs.get(path));
        // Only a path the approval changed and the base side then changed.
        if a == b || h == t {
            continue;
        }
        let took_back = |how: String| {
            Some(TookBack {
                path: String::from_utf8_lossy(path).into_owned(),
                how,
            })
        };
        // An absent file is not the approved deletion if it was never there; the
        // line check below judges that case.
        if h == a && a.is_some() && ours.get(path) == a && t == b && result.get(path) == b {
            return Ok(took_back(
                "the whole file is back to what the Task's base had".to_string(),
            ));
        }
        // The mode is judged apart from the content, which may have evolved.
        let approved_mode = set_mode(b, a);
        if approved_mode.is_some()
            && mode(h) == approved_mode
            && mode(ours.get(path)) == approved_mode
            && mode(t) != approved_mode
            && mode(result.get(path)) != approved_mode
        {
            return Ok(took_back(format!(
                "the approved file mode {} is gone",
                approved_mode.unwrap_or_default()
            )));
        }
        let b = line_counts(repo, b).await?;
        let a = line_counts(repo, a).await?;
        let h = line_counts(repo, h).await?;
        let t = line_counts(repo, t).await?;
        let o = line_counts(repo, ours.get(path)).await?;
        let r = line_counts(repo, result.get(path)).await?;
        // The smallest line, so the same evidence always names the same one.
        let lost = own_lines(&a, &b)
            .filter(|l| count_of(&h, l) > count_of(&t, l) && count_of(&o, l) > count_of(&r, l))
            .min();
        if let Some(line) = lost {
            return Ok(took_back(format!(
                "a line the approval added is gone: `{}`",
                shown_line(line)
            )));
        }
        let mut restored: Vec<&Vec<u8>> = own_lines(&b, &a)
            .filter(|l| {
                count_of(&h, l) == 0 && count_of(&t, l) > 0 && count_of(&r, l) > count_of(&o, l)
            })
            .collect();
        if restored.is_empty() {
            continue;
        }
        let forks = match &mut forks {
            Some(read) => read,
            unread => unread.insert(fork_points(repo, task_base, step.held).await?),
        };
        let mut had = HashSet::new();
        for fork in forks.iter() {
            had.extend(line_counts(repo, fork.get(path)).await?.into_keys());
        }
        restored.retain(|l| had.contains(*l));
        if let Some(line) = restored.into_iter().min() {
            return Ok(took_back(format!(
                "a line the approval removed is back: `{}`",
                shown_line(line)
            )));
        }
    }
    Ok(None)
}

/// Why an acknowledgment stays blocked and what a person can do about it.
/// `finding` names the commits; `paths` are where the merge is in doubt.
///
/// Only actions that work on a held Task are offered: a plain move to Done is
/// refused while the hold stands ([`Task::done_move_refusal`]), so the text says so.
/// A path read lossily (it holds U+FFFD) may not be the file's name, so the
/// command then names no path and shows the whole difference.
fn blocked(plan: &rules::MergedReconciliation, finding: &str, paths: &[String]) -> String {
    let named = &paths[..paths.len().min(5)];
    let quoted: Vec<String> = named
        .iter()
        .map(|p| crate::worktree::integration::shell_quote(p))
        .collect();
    let unnameable = named.iter().any(|p| p.contains(char::REPLACEMENT_CHARACTER));
    let scope = if quoted.is_empty() || unnameable {
        String::new()
    } else {
        format!(" -- {}", quoted.join(" "))
    };
    let (approved, merge) = (&plan.approved_commit, &plan.merge_commit);
    format!(
        "{finding} Nothing was changed.\n\
         Compared: Task base {}, approved commit {approved}, merged head {}, merge commit \
         {merge}.\n\
         What you can do: inspect it with `git --literal-pathspecs diff {approved} {merge}{scope}`. \
         If approved work is missing, open a follow-up Task that restores it from the approved \
         commit. If the merge holds every approved path unchanged, Reconcile merged delivery can \
         finish this Task. Otherwise this merge cannot be acknowledged, and while it is held the \
         Task cannot be moved to Done either: it keeps its current status, its branch and its \
         Checkout.",
        plan.base_commit, plan.merged_head
    )
}

/// The paths on which the merged head and the merge commit differ, those the
/// approval changed first: an advanced base can differ on many others.
async fn undelivered_paths(
    repo: &Path,
    plan: &rules::MergedReconciliation,
) -> Result<Vec<String>, String> {
    let approved: HashSet<String> = diff_names(repo, &plan.base_commit, &plan.approved_commit)
        .await?
        .into_iter()
        .collect();
    let mut paths = diff_names(repo, &plan.merged_head, &plan.merge_commit).await?;
    paths.sort_by_key(|path| !approved.contains(path));
    Ok(paths)
}

/// Refuse when a commit of the base branch that reached the head after the
/// approval took approved work back, and the head still lacks it. However it got
/// there (a merge in either parent order, a nested branch, a fast-forward) does
/// not matter. `integrated_on` is the commit the delivery was integrated on.
///
/// When the merge commit is the merged head itself (the base was fast-forwarded
/// to it), `integrated_on` is a commit of the head's own history, and Git cannot
/// tell the Task branch's follow-ups from base commits merged into it. All are
/// judged, so a follow-up that rewrote approved work refuses too.
async fn refuse_base_reverts(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    integrated_on: &str,
) -> Result<(), String> {
    let (approved, head) = (plan.approved_commit.as_str(), plan.merged_head.as_str());
    // Only a path the approval changed and the head no longer holds as approved.
    let since: HashSet<Vec<u8>> = diff_paths(repo, approved, head).await?.into_iter().collect();
    let mut changed = diff_paths(repo, &plan.base_commit, approved).await?;
    changed.retain(|path| since.contains(path));
    // The history search names these files back to Git, and a lossy name
    // would match nothing and hide a revert.
    let paths = changed
        .into_iter()
        .map(String::from_utf8)
        .collect::<Result<Vec<String>, _>>()
        .map_err(|e| {
            // No path for the command: the shown name is not the file's.
            blocked(
                plan,
                &format!(
                    "The approved path {} changed after the approval and is not valid UTF-8, so \
                     SlashIt cannot search the history for a revert of it.",
                    String::from_utf8_lossy(e.as_bytes())
                ),
                &[],
            )
        })?;
    if paths.is_empty() {
        return Ok(());
    }
    let without = format!("^{approved}");
    let mut args = vec![
        NO_REPLACE,
        "--literal-pathspecs",
        "rev-list",
        "--full-history",
        "--parents",
        head,
        &without,
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    // `--parents` with paths rewrites parents, so the real ones are read below.
    let listed = restack::git_text(repo, &args).await?;
    for commit in listed.lines().filter_map(|l| l.split_whitespace().next()) {
        if !is_ancestor(repo, commit, integrated_on).await? {
            continue;
        }
        let line = restack::git_text(
            repo,
            &[NO_REPLACE, "rev-list", "--parents", "-n", "1", commit],
        )
        .await?;
        for parent in line.split_whitespace().skip(1) {
            let step = BaseStep {
                held: parent,
                ours: approved,
                theirs: commit,
                result: head,
            };
            if let Some(TookBack { path, how }) =
                base_took_back(repo, &plan.base_commit, approved, step).await?
            {
                let which = if head == plan.merge_commit {
                    format!(
                        "Commit {commit}, which may belong to the base branch or the Task branch \
                         (the merge commit is the merged head, so Git cannot tell),"
                    )
                } else {
                    format!("Base branch commit {commit}, now part of the merged head,")
                };
                return Err(blocked(
                    plan,
                    &format!(
                        "{which} took back approved work that its parent {parent} held in {path}: \
                         {how}. The approved work may have been reverted."
                    ),
                    &[path],
                ));
            }
        }
    }
    Ok(())
}

/// The commits only the base side holds that are likely copies of a Task commit:
/// same author, author date and subject, which a rebase merge and a cherry-pick
/// keep. This is an inference, since independent commits can match too. A patch
/// comparison would miss a copy whose context the base changed.
async fn task_commit_copies(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    integrated_on: &str,
) -> Result<HashSet<String>, String> {
    let listed = |of: String, without: Vec<String>| async move {
        let mut args = vec![
            NO_REPLACE,
            "rev-list",
            "--no-merges",
            "--no-commit-header",
            "--format=%H%x1f%an%x1f%ae%x1f%at%x1f%s",
            &of,
        ];
        args.extend(without.iter().map(String::as_str));
        restack::git_text(repo, &args).await
    };
    let not = |commit: &str| format!("^{commit}");
    let ours = listed(
        plan.merged_head.clone(),
        vec![not(integrated_on), not(&plan.base_commit)],
    )
    .await?;
    let theirs = listed(integrated_on.to_string(), vec![not(&plan.merged_head)]).await?;
    let ours: HashSet<&str> = ours
        .lines()
        .filter_map(|l| l.split_once('\u{1f}').map(|(_, origin)| origin))
        .collect();
    Ok(theirs
        .lines()
        .filter_map(|l| l.split_once('\u{1f}'))
        .filter(|(_, origin)| ours.contains(origin))
        .map(|(commit, _)| commit.to_string())
        .collect())
}

/// What became, by the merge commit, of each path the approval changed that
/// the merge does not hold as approved, and which commits changed it since.
/// Evidence for the person: it says what is there, never why.
async fn path_evolution(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    integrated_on: &str,
) -> Result<Vec<rules::PathEvolution>, String> {
    let (approved, merge) = (plan.approved_commit.as_str(), plan.merge_commit.as_str());
    let since: HashSet<Vec<u8>> = diff_paths(repo, approved, merge).await?.into_iter().collect();
    let mut changed = diff_paths(repo, &plan.base_commit, approved).await?;
    changed.retain(|path| since.contains(path));
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let before = tree_entries(repo, &plan.base_commit).await?;
    let after = tree_entries(repo, approved).await?;
    let merged = tree_entries(repo, merge).await?;
    let copies = task_commit_copies(repo, plan, integrated_on).await?;
    let without = format!("^{approved}");
    let mut evolved = Vec::with_capacity(changed.len());
    for path in changed {
        let mut changes = Vec::new();
        // A lossy name would search for another file, so none is listed.
        if let Ok(name) = std::str::from_utf8(&path) {
            // A merge is left out only when its file matches every parent's, so
            // one that just carries a side's change is listed too.
            let listed = restack::git_text(
                repo,
                &[
                    NO_REPLACE,
                    "--literal-pathspecs",
                    "rev-list",
                    "--full-history",
                    "--no-commit-header",
                    "--format=%H %P",
                    &plan.merged_head,
                    integrated_on,
                    &without,
                    "--",
                    name,
                ],
            )
            .await?;
            for line in listed.lines() {
                let mut ids = line.split_whitespace();
                let Some(commit) = ids.next() else { continue };
                let origin = if plan.merged_head == plan.merge_commit {
                    rules::ChangeOrigin::Undetermined
                } else if copies.contains(commit) {
                    rules::ChangeOrigin::TaskCommitCopy
                } else if is_ancestor(repo, commit, integrated_on).await? {
                    rules::ChangeOrigin::BaseBranch
                } else if ids.count() > 1 {
                    rules::ChangeOrigin::Integration
                } else {
                    rules::ChangeOrigin::TaskBranch
                };
                changes.push(rules::LaterChange {
                    commit: commit.to_string(),
                    origin,
                });
            }
        }
        let b = line_counts(repo, before.get(&path)).await?;
        let a = line_counts(repo, after.get(&path)).await?;
        let m = line_counts(repo, merged.get(&path)).await?;
        let size = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        evolved.push(rules::PathEvolution {
            back_to_task_base: merged.get(&path) == before.get(&path),
            lost_mode: set_mode(before.get(&path), after.get(&path))
                .filter(|m| merged.get(&path).is_some_and(|e| mode(Some(e)) != Some(*m)))
                .map(str::to_string),
            added_lines: size(own_lines(&a, &b).count()),
            added_lines_present: size(own_lines(&a, &b).filter(|l| count_of(&m, l) > 0).count()),
            removed_lines: size(own_lines(&b, &a).count()),
            removed_lines_present: size(own_lines(&b, &a).filter(|l| count_of(&m, l) > 0).count()),
            path: String::from_utf8_lossy(&path).into_owned(),
            changes,
            intentional_removal: None,
        });
    }
    Ok(evolved)
}

/// The latest ordinary follow-up on the Task's branch that deleted `path`, a file
/// the approval added, unless a merge on the Task's side dropped it too.
async fn follow_up_deleted(
    repo: &Path,
    path: &rules::PathEvolution,
) -> Result<Option<String>, String> {
    let mut deleted = None;
    for change in &path.changes {
        // A copy on the base side repeats a Task commit that is judged itself.
        if matches!(
            change.origin,
            rules::ChangeOrigin::BaseBranch | rules::ChangeOrigin::TaskCommitCopy
        ) {
            continue;
        }
        // With `-m`, a merge is compared with each of its parents.
        // Read as entries: a name may be only whitespace.
        let dropped = restack::git_entries_bytes(
            repo,
            &[
                NO_REPLACE,
                "--literal-pathspecs",
                "diff-tree",
                "-r",
                "-m",
                "-z",
                "--no-commit-id",
                "--no-renames",
                "--diff-filter=D",
                "--name-only",
                &change.commit,
                "--",
                &path.path,
            ],
        )
        .await?;
        if dropped.is_empty() {
            continue;
        }
        if change.origin != rules::ChangeOrigin::TaskBranch {
            return Ok(None);
        }
        deleted.get_or_insert_with(|| change.commit.clone());
    }
    Ok(deleted)
}

/// Whether the merge still holds part of the approved change to at least one
/// path. A path that merely differs from the Task's base proves nothing: its
/// approved content may have been replaced by something unrelated.
///
/// A path counts when the merge has it exactly as approved (a deletion
/// included), or when [`content_remains`] finds the approved edit in it.
async fn approved_work_remains(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    merged: &HashMap<Vec<u8>, String>,
) -> Result<bool, String> {
    let approved = diff_paths(repo, &plan.base_commit, &plan.approved_commit).await?;
    let before = tree_entries(repo, &plan.base_commit).await?;
    let after = tree_entries(repo, &plan.approved_commit).await?;
    if approved.iter().any(|path| merged.get(path) == after.get(path)) {
        return Ok(true);
    }
    for path in &approved {
        // A file on one side only is an approved deletion undone, or an
        // approved file gone.
        let (Some(a), Some(m)) = (after.get(path), merged.get(path)) else {
            continue;
        };
        let b = before.get(path);
        // The approval changed only the mode, so the mode is its whole change.
        if b.is_some_and(|b| b.split_once(' ').map(|e| e.1) == a.split_once(' ').map(|e| e.1)) {
            if mode(Some(m)) == mode(Some(a)) {
                return Ok(true);
            }
            continue;
        }
        let b = line_counts(repo, b).await?;
        let a = line_counts(repo, Some(a)).await?;
        let m = line_counts(repo, Some(m)).await?;
        if content_remains(&b, &a, &m) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `merged` keeps part of the approved edit from `before` to `after`:
/// a line it added, or, when it only removed lines, a removal in a file that
/// still has other lines the approval left in place. An unrelated replacement
/// lacks the removed lines too, so their absence alone shows nothing. Lines
/// without a letter or digit, such as a closing brace, say nothing either.
fn content_remains(
    before: &HashMap<Vec<u8>, usize>,
    after: &HashMap<Vec<u8>, usize>,
    merged: &HashMap<Vec<u8>, usize>,
) -> bool {
    let telling = |line: &[u8]| String::from_utf8_lossy(line).chars().any(char::is_alphanumeric);
    if own_lines(after, before).any(|l| telling(l) && count_of(merged, l) > 0) {
        return true;
    }
    let only_removed = after.iter().all(|(l, n)| *n <= count_of(before, l));
    only_removed
        && own_lines(before, after).any(|l| telling(l) && count_of(merged, l) == 0)
        && after.keys().any(|l| telling(l) && count_of(merged, l) > 0)
}

/// Refuse when the merge has an approved path exactly as the Task's base did,
/// whichever side put it back: nothing of the approved change to it is there.
///
/// One case is shown with a warning instead: a follow-up on the Task's branch
/// deleted a file the approval had added (a stray log, say), other approved
/// changes remain, and the assessment records that exact path as removed on
/// purpose. What counts as remaining is [`approved_work_remains`]. Git shows the
/// deletion, never whether it was meant, so without that disposition it refuses
/// too.
async fn refuse_full_reversions(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    evolved: &mut [rules::PathEvolution],
    review: &Review,
) -> Result<(), String> {
    let back: Vec<&mut rules::PathEvolution> =
        evolved.iter_mut().filter(|p| p.back_to_task_base).collect();
    if back.is_empty() {
        return Ok(());
    }
    let merged = tree_entries(repo, &plan.merge_commit).await?;
    let nothing_left = !approved_work_remains(repo, plan, &merged).await?;
    let mut refused = Vec::new();
    let mut undisposed = Vec::new();
    for path in back {
        let absent = !merged.contains_key(path.path.as_bytes());
        let deleted_by = if nothing_left || !absent {
            None
        } else {
            follow_up_deleted(repo, path).await?
        };
        let Some(commit) = deleted_by else {
            refused.push(path.path.clone());
            continue;
        };
        path.intentional_removal = review
            .assessment
            .intentional_removal(&path.path)
            .map(str::to_string);
        if path.intentional_removal.is_none() {
            undisposed.push((path.path.clone(), commit));
        }
    }
    if !refused.is_empty() {
        return Err(blocked(
            plan,
            &format!(
                "The merge has {} exactly as the Task's base did, so none of the approved change \
                 there is in it. The approved work may have been reverted, or a file the Task \
                 added may have been renamed or moved later; SlashIt cannot tell the two apart. An \
                 `intentional_removals` entry does not clear this: it covers only a file the \
                 approval added that ordinary follow-ups on the Task branch deleted (not an \
                 integration merge), while other approved work remains.",
                named(&refused)
            ),
            &refused,
        ));
    }
    if !undisposed.is_empty() {
        return Err(undisposed_removals(plan, &undisposed, review));
    }
    Ok(())
}

/// Why approved files that follow-ups deleted block an acknowledgment, and the
/// two ways out. Each `(path, commit)` is listed, because a disposition must
/// name every path exactly.
fn undisposed_removals(
    plan: &rules::MergedReconciliation,
    removals: &[(String, String)],
    review: &Review,
) -> String {
    const SHOWN: usize = 100;
    let mut listed: Vec<String> = removals
        .iter()
        .take(SHOWN)
        .map(|(path, commit)| format!("- {path} (deleted by {commit})"))
        .collect();
    if removals.len() > SHOWN {
        listed.push(format!("- and {} more", removals.len() - SHOWN));
    }
    let found = match review.assessment.unavailable.as_deref() {
        Some(why) => format!(" {why}"),
        None => String::new(),
    };
    format!(
        "The approved change added {} file(s) that follow-ups on the Task branch deleted before \
         the merge, and no reviewed disposition says that was intentional.{found} Nothing was \
         changed.\n{}\n\
         Compared: Task base {}, approved commit {}, merged head {}, merge commit {}, Human \
         Review arrival {}.\n\
         What you can do: inspect a deletion with `git show <commit>`. If the work is missing, open \
         a follow-up Task that restores it from the approved commit. If a deletion was \
         intentional, a reviewer records its exact path under `intentional_removals`, with an \
         explanation and evidence, in the assessment {}; then preview again. Until then the Task, \
         its branch and its Checkout are kept.",
        removals.len(),
        listed.join("\n"),
        plan.base_commit,
        plan.approved_commit,
        plan.merged_head,
        plan.merge_commit,
        plan.review_arrival,
        review.path.display(),
    )
}

/// Whether `common_base` already contains any commit the Task added up to
/// `approved`.
async fn holds_task_commits(
    repo: &Path,
    task_base: &str,
    approved: &str,
    common_base: &str,
) -> Result<bool, String> {
    let added = format!("{task_base}..{approved}");
    let without = format!("^{common_base}");
    let all = restack::git_text(repo, &[NO_REPLACE, "rev-list", "--count", &added]).await?;
    let outside =
        restack::git_text(repo, &[NO_REPLACE, "rev-list", "--count", &added, &without]).await?;
    Ok(all != outside)
}

/// Show that `merge` holds the content of the plan's merged head: either the
/// trees are identical, or `merge` has one parent, that parent and the head have one
/// common base, and composing the two without conflicts gives `merge`'s tree.
///
/// A common base that already holds Task commits hides a later revert of them
/// on the parent's side, so composing from the Task's base must then give the
/// same tree too. A base that holds approved work under other commit IDs is
/// judged by content ([`base_took_back`]). This shows equivalent content, not
/// how the merge was made. All commits must already be present. Writes nothing
/// to the repository.
async fn prove_delivery(
    repo: &Path,
    plan: &rules::MergedReconciliation,
    review: &Review,
) -> Result<rules::DeliveryProof, String> {
    let (head, merge) = (plan.merged_head.as_str(), plan.merge_commit.as_str());
    let tree_of = |commit: &str| {
        let spec = format!("{commit}^{{tree}}");
        async move { restack::git_text(repo, &[NO_REPLACE, "rev-parse", "--verify", &spec]).await }
    };
    let merged_head_tree = tree_of(head).await?;
    let integrated_tree = tree_of(merge).await?;
    let line = restack::git_text(
        repo,
        &[NO_REPLACE, "rev-list", "--parents", "-n", "1", merge],
    )
    .await?;
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let real_parent = match parents.as_slice() {
        [parent] => Some(parent.to_string()),
        _ => None,
    };
    let mut bases = Vec::new();
    if let Some(parent) = real_parent.as_deref() {
        let (code, out, stderr) =
            restack::git_ran(repo, &[NO_REPLACE, "merge-base", "--all", head, parent]).await?;
        match code {
            Some(0) => bases = out.lines().map(str::to_string).collect(),
            Some(1) => {}
            _ => return Err(format!("git could not find the common base: {stderr}")),
        }
    }
    let common_base = match bases.as_slice() {
        [base] => Some(base.clone()),
        _ => None,
    };
    let mut proof = rules::DeliveryProof {
        mode: rules::ProofMode::IdenticalTree,
        merged_head_tree,
        integrated_tree,
        common_base,
        real_parent,
        composed_tree: None,
        approved_paths: Vec::new(),
    };
    let first_parent = format!("{merge}^1^{{commit}}");
    let integrated_on =
        restack::git_text(repo, &[NO_REPLACE, "rev-parse", "--verify", &first_parent]).await?;
    refuse_base_reverts(repo, plan, &integrated_on).await?;
    if proof.merged_head_tree == proof.integrated_tree {
        proof.approved_paths = path_evolution(repo, plan, &integrated_on).await?;
        refuse_full_reversions(repo, plan, &mut proof.approved_paths, review).await?;
        return Ok(proof);
    }
    let differ = format!(
        "The merged head's tree ({}) is not the integrated tree ({}) of merge commit {merge}",
        proof.merged_head_tree, proof.integrated_tree
    );
    let Some(parent) = proof.real_parent.as_deref() else {
        let paths = undelivered_paths(repo, plan).await?;
        return Err(blocked(
            plan,
            &format!(
                "{differ}, and the merge commit is not a one-parent squash. They differ in {}.",
                named(&paths)
            ),
            &paths,
        ));
    };
    let Some(base) = proof.common_base.as_deref() else {
        let paths = undelivered_paths(repo, plan).await?;
        return Err(blocked(
            plan,
            &format!(
                "{differ}, and the merged head and the squash's parent {parent} have no single \
                 common base. They differ in {}.",
                named(&paths)
            ),
            &paths,
        ));
    };
    let composer = Composer::new(repo).await?;
    let (code, out, stderr) = composer.compose(None, parent, head).await?;
    let composed = match code {
        Some(0) => out.first().cloned().unwrap_or_default(),
        Some(1) => {
            let paths = conflicted_paths(&out);
            return Err(blocked(
                plan,
                &format!(
                    "{differ}, and composing the merged head with the squash's parent {parent} \
                     conflicts in {}.",
                    named(&paths)
                ),
                &paths,
            ));
        }
        _ => {
            return Err(format!(
                "Git could not compose the merged head with the squash's parent (Git 2.38 or \
                 newer is needed): {stderr}. Nothing was changed."
            ))
        }
    };
    if composed != proof.integrated_tree {
        let paths = composer.differing(&composed, &proof.integrated_tree).await?;
        return Err(blocked(
            plan,
            &format!(
                "{differ}, and composing the merged head with the squash's parent {parent} gives \
                 {composed}, which does not reproduce it in {}.",
                named(&paths)
            ),
            &paths,
        ));
    }
    if holds_task_commits(repo, &plan.base_commit, &plan.approved_commit, base).await? {
        let task_base = plan.base_commit.as_str();
        let (code, out, stderr) = composer.compose(Some(task_base), parent, head).await?;
        let doubtful = match code {
            Some(0) => match out.first().map(String::as_str).unwrap_or_default() {
                tree if tree == proof.integrated_tree => None,
                tree => Some(composer.differing(tree, &proof.integrated_tree).await?),
            },
            Some(1) => Some(conflicted_paths(&out)),
            _ => {
                return Err(format!(
                    "The common base {base} already holds approved commits, and Git could not \
                     check that their change survived (Git 2.40 or newer is needed): {stderr}. \
                     Nothing was changed."
                ))
            }
        };
        if let Some(paths) = doubtful {
            return Err(blocked(
                plan,
                &format!(
                    "The common base {base} already holds commits between the Task's base {task_base} \
                     and the approval, and the merge does not keep everything the merged head changed \
                     since that Task base, in {}. The approved work may have been reverted, or those \
                     are base branch commits merged into the Task branch before approval that the base \
                     changed later; SlashIt cannot tell the two apart.",
                    named(&paths)
                ),
                &paths,
            ));
        }
    }
    // The base moved past the Task's base and may hold approved work under
    // other commit IDs, which ancestry cannot see.
    if base != plan.base_commit {
        let step = BaseStep {
            held: base,
            ours: head,
            theirs: parent,
            result: merge,
        };
        if let Some(TookBack { path, how }) =
            base_took_back(repo, &plan.base_commit, &plan.approved_commit, step).await?
        {
            return Err(blocked(
                plan,
                &format!(
                    "The common base {base} already held approved work in {path} and the merge \
                     commit's parent {parent} took it back: {how}. The approved work may have \
                     been reverted."
                ),
                &[path],
            ));
        }
    }
    proof.mode = rules::ProofMode::ComposedContent;
    proof.composed_tree = Some(composed);
    proof.approved_paths = path_evolution(repo, plan, &integrated_on).await?;
    refuse_full_reversions(repo, plan, &mut proof.approved_paths, review).await?;
    Ok(proof)
}

/// The evidence for acknowledging evolved work: the approval is an ancestor
/// of the published commit, which is an ancestor of the merged head;
/// [`prove_delivery`] shows the merge commit delivers that head; and the Task
/// keeps no committed or uncommitted work the merge does not hold. Returns the
/// paths that differ since the approval, the branch tip read, and the proof.
async fn verify_evolved(
    repo: &Path,
    task: &Task,
    plan: &rules::MergedReconciliation,
    checkout: Option<&CheckoutIdentity>,
    review: &Review,
) -> Result<(Vec<String>, Option<String>, rules::DeliveryProof), String> {
    if task.cleanup_in_flight {
        return Err(
            "The cleanup of this Task's checkout was interrupted and is unfinished. Recover that \
             cleanup first. Nothing was changed."
                .to_string(),
        );
    }
    refuse_grafts(repo).await?;
    if let Some(published) = plan.published_commit.as_deref() {
        if !is_ancestor(repo, &plan.approved_commit, published).await? {
            return Err(format!(
                "The published commit {published} does not descend from the approved commit {}, \
                 so the publication is not the approved work evolved. Nothing was changed.",
                plan.approved_commit
            ));
        }
        if !is_ancestor(repo, published, &plan.merged_head).await? {
            return Err(format!(
                "The merged head {} does not descend from the published commit {published}. \
                 Nothing was changed.",
                plan.merged_head
            ));
        }
    } else if !is_ancestor(repo, &plan.approved_commit, &plan.merged_head).await? {
        // No publication record exists (a historical delivery): ancestry of the
        // approved commit in the merged head is the remaining link.
        return Err(format!(
            "The merged head {} does not descend from the approved commit {}: the branch was \
             restacked, rebased or replaced after the approval, so what changed since cannot be \
             shown. Nothing was changed. Reconcile merged delivery can still finish the Task if \
             the merge holds every approved path unchanged; otherwise open a follow-up Task for \
             what is missing.",
            plan.merged_head, plan.approved_commit
        ));
    }
    let proof = prove_delivery(repo, plan, review).await?;
    let differences = diff_names(repo, &plan.approved_commit, &plan.merged_head).await?;
    let tip = branch_tip(repo, task).await?;
    if let Some(tip) = tip.as_deref() {
        if !is_ancestor(repo, tip, &plan.merged_head).await? {
            return Err(format!(
                "The Task branch is at {tip}, which the merged head does not contain. It may hold \
                 work nothing delivered; recover it separately. Nothing was changed."
            ));
        }
    }
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(task).await?) {
        return Err(refusal);
    }
    // A clean Checkout can still be detached on commits only it holds.
    if let Some(checked_out) = checkout.map(|c| c.head.as_str()) {
        if !is_ancestor(repo, checked_out, &plan.merged_head).await? {
            return Err(format!(
                "The Task Checkout is at {checked_out}, which the merged head does not contain. \
                 It may hold work nothing delivered; recover it separately. Nothing was changed."
            ));
        }
    }
    Ok((differences, tip, proof))
}

/// [`reconcile_merged_delivery`] with GitHub's answer already read, for the
/// automatic content verification.
#[cfg(test)]
pub(crate) async fn reconcile_merged(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
) -> Result<Task, String> {
    reconcile_merged_with(state, task_id, pr_url, observation, None).await
}

/// Network and potentially slow git operations run before the lifecycle
/// lease. After reacquiring the lease the call verifies identities and that
/// the observation is still the latest reading before writing. With an
/// acknowledgment the evolved-work evidence applies instead, and the
/// acknowledgment must name exactly the identities observed now.
pub(crate) async fn reconcile_merged_with(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
    acknowledgment: Option<&rules::EvolvedAcknowledgment>,
) -> Result<Task, String> {
    // --- PRE-FLIGHT (outside the lifecycle lease) ---
    let evolved = acknowledgment.is_some();
    let Preflight {
        pre_task,
        repo,
        plan: pre_plan,
        base,
        paths,
        tip: pre_tip,
        checkout: pre_checkout,
        proof,
        ..
    } = preflight(state, task_id, pr_url, observation, evolved).await?;
    let assessment_path = assessment_file(state, task_id);
    // What was shown, kept for the record when a person confirms.
    let mut shown = None;
    if let Some(ack) = acknowledgment {
        let (proof, review) = proof.ok_or(PREVIEW_AGAIN)?;
        let observed = acknowledgment_of(
            &pre_plan,
            &base,
            &proof,
            pre_tip.clone(),
            pre_checkout.as_ref(),
            review.version,
        );
        if *ack != observed {
            return Err(PREVIEW_AGAIN.to_string());
        }
        shown = Some((proof.approved_paths, review.assessment));
    }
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
    let plan = if evolved {
        rules::evolved_reconciliation(&task, pr_url, &observation.status)?
    } else {
        rules::merged_reconciliation(&task, pr_url, &observation.status)?
    };

    // The commit IDs and the Human Review arrival verified above must still match.
    if plan.approved_commit != pre_plan.approved_commit
        || plan.base_commit != pre_plan.base_commit
        || plan.published_commit != pre_plan.published_commit
        || plan.merged_head != pre_plan.merged_head
        || plan.merge_commit != pre_plan.merge_commit
        || plan.review_arrival != pre_plan.review_arrival
    {
        return Err(
            "The Task's approval or base changed between verification and terminalization. \
             Nothing was changed."
                .to_string(),
        );
    }

    // The assessment is a file anyone may rewrite while this waited.
    if let Some(ack) = acknowledgment {
        if read_assessment(&assessment_path, &plan).await.0 != ack.assessment_version {
            return Err(PREVIEW_AGAIN.to_string());
        }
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
    // Held, like the refs, until terminalization has removed the Checkout.
    let checkout_lock = hold_checkout(Path::new(&repo), &task, pre_checkout.as_ref()).await?;
    #[cfg(test)]
    test_pause(task_id, PausePoint::CheckoutHeld).await;
    if let (Some(ack), Some((approved_paths, assessment))) = (acknowledgment, shown.as_ref()) {
        let record = acknowledgment_record(state, task_id);
        record_acknowledgment(&record, ack, approved_paths, assessment)?;
    }

    let key = plan.key.clone();
    let merge_commit = plan.merge_commit.clone();
    let record_merge = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            record_pr_reference(t, &key, "MERGED", Some(&merge_commit));
        }
    };
    let entry = match plan.evolved.then(|| plan.published_commit.clone()) {
        Some(published_commit) => ActivityKind::MergedDeliveryAcknowledged {
            number: plan.key.number,
            merged_head: plan.merged_head.clone(),
            merge_commit: plan.merge_commit.clone(),
            approved_commit: plan.approved_commit.clone(),
            published_commit,
            differing_paths: paths,
        },
        None => ActivityKind::MergedDeliveryReconciled {
            number: plan.key.number,
            merged_head: plan.merged_head.clone(),
            merge_commit: plan.merge_commit.clone(),
            approved_commit: plan.approved_commit.clone(),
            paths,
        },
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
    if let Some(lock) = checkout_lock {
        lock.release().await;
    }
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

/// [`close_task_without_delivery`] for a Task whose linked pull request
/// GitHub's answer says was closed unmerged.
pub(crate) async fn close_without_delivery(
    state: &crate::AppState,
    task_id: Uuid,
    pr_url: &str,
    observation: &PrObservation,
    confirmed_head: Option<&str>,
    reason: &str,
    superseded_by: Option<&str>,
) -> Result<Task, String> {
    let decide = |task: &Task, branch_tip: Option<String>| {
        let d = rules::closed_disposition(
            task,
            pr_url,
            &observation.status,
            confirmed_head,
            reason,
            superseded_by,
        )?;
        Ok((
            ActivityKind::ClosedWithoutDelivery {
                number: d.key.number,
                head: d.head,
                branch_tip,
                reason: d.reason,
                superseded_by: d.superseded_by,
            },
            Some(d.key),
        ))
    };
    close_with(state, task_id, Some(observation), &decide).await
}

/// Cancel (no replacement named) or supersede (one named) a Task that links
/// no pull request.
pub(crate) async fn close_unlinked(
    state: &crate::AppState,
    task_id: Uuid,
    reason: &str,
    superseded_by: Option<&str>,
) -> Result<Task, String> {
    let decide = |task: &Task, branch_tip: Option<String>| {
        let d = rules::unlinked_disposition(task, reason, superseded_by)?;
        Ok((
            match d.superseded_by {
                Some(by) => ActivityKind::Superseded {
                    reason: d.reason,
                    branch_tip,
                    superseded_by: Some(by),
                },
                None => ActivityKind::Cancelled {
                    reason: d.reason,
                    branch_tip,
                },
            },
            None,
        ))
    };
    close_with(state, task_id, None, &decide).await
}

type Decision = Result<(ActivityKind, Option<PrKey>), String>;

/// The one terminal write for a close without delivery. Everything that can
/// be refused is judged under the Task's lease, immediately before the write:
/// the rules, a still-latest GitHub reading, an unchanged branch and Checkout,
/// no uncommitted work, and a Checkout that can safely go. Terminalization
/// itself refuses a live run or other owner and keeps a Checkout it cannot
/// remove. The branch is never touched.
async fn close_with(
    state: &crate::AppState,
    task_id: Uuid,
    observation: Option<&PrObservation>,
    decide: &(dyn Fn(&Task, Option<String>) -> Decision + Sync),
) -> Result<Task, String> {
    let pre_task = current(state, task_id).await?;
    let repo = crate::commands::integration::repo_path_of(state, pre_task.project_id).await?;
    let repo = Path::new(&repo);
    let pre_tip = branch_tip(repo, &pre_task).await?;

    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    let task = current(state, task_id).await?;
    if task.branch_name != pre_task.branch_name || task.worktree_path != pre_task.worktree_path {
        return Err(
            "The Task's branch or Checkout changed while this was prepared. Nothing was changed."
                .to_string(),
        );
    }
    if task.cleanup_in_flight {
        return Err(
            "The cleanup of this Task's checkout was interrupted and is unfinished. Recover that \
             cleanup first. Nothing was changed."
                .to_string(),
        );
    }
    if let Some(observation) = observation {
        if !state.pr_statuses.admit(observation).await {
            return Err(
                "The pull request status observation was superseded; refresh and try again. \
                 Nothing was changed."
                    .to_string(),
            );
        }
    }
    let tip = branch_tip(repo, &task).await?;
    if tip != pre_tip {
        return Err(
            "The Task branch moved while this was prepared. Nothing was changed.".to_string(),
        );
    }
    let (entry, closed_pr) = decide(&task, tip.clone())?;
    if let Some(refusal) = rules::checkout_refusal(&checkout_state(&task).await?) {
        return Err(refusal);
    }
    // A Checkout whose branch is gone is removed only when a recovery ref
    // preserves exactly the commit checked out there.
    if tip.is_none() {
        if let Some(checkout) = task
            .worktree_path
            .as_deref()
            .filter(|path| Path::new(path).is_dir())
        {
            let head = restack::git_text(
                Path::new(checkout),
                &["rev-parse", "--verify", "HEAD^{commit}"],
            )
            .await
            .map_err(|e| format!("Could not verify the Task Checkout's commit: {e}"))?;
            let recovery = restack::exact_ref(repo, &restack::backup_ref(task_id))
                .await
                .map_err(|e| format!("Could not verify the recovery ref: {e}"))?;
            if recovery.as_deref() != Some(head.as_str()) {
                return Err(format!(
                    "The Task branch is absent and no verified recovery ref preserves Checkout \
                     commit {head}. The Checkout was kept. Nothing was changed."
                ));
            }
        }
    }

    let record_closed = move |staged: &mut HashMap<Uuid, Task>| {
        if let (Some(t), Some(key)) = (staged.get_mut(&task_id), closed_pr.as_ref()) {
            record_pr_reference(t, key, "CLOSED", None);
        }
    };
    let complete = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(t) = staged.get_mut(&task_id) {
            t.record_activity(entry.clone());
        }
    };
    let mut request = crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done);
    request.record_first = Some(&record_closed);
    request.on_success = Some(&complete);
    let terminalized = crate::lifecycle::terminalize_leased(
        crate::commands::task::terminalize_ctx(state),
        task_id,
        crate::lifecycle::Origin::User,
        request,
    )
    .await;
    let done = terminalized.map_err(|refusal| match refusal {
        crate::lifecycle::TerminalizeRefusal::NotRecorded(message) => message,
        other => format!("The Task was not closed: {other}"),
    })?;
    crate::lifecycle::supersede_pending_stop(crate::commands::task::executor_of(state), task_id);
    Ok(done)
}

#[cfg(test)]
#[path = "delivery_reconciliation_tests.rs"]
mod tests;
