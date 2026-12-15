// SPDX-License-Identifier: MPL-2.0
//! Human-guided recovery of an interrupted coding Worker.
//!
//! A Worker whose outcome SlashIt could not attribute (see
//! [`crate::domain::task::WorkerHandoffStage::RecoveryRequired`]) leaves its
//! Task Checkout and branch untouched. This module offers exactly two things
//! on top of that: a read-only snapshot of the preserved evidence, and one
//! human decision that accepts an exact, verified, existing commit as the
//! run's result so the Task continues into the ordinary AI Review lifecycle.
//!
//! Nothing here starts, retries or resumes a Worker, and nothing moves a Git
//! reference or touches the checkout: every Git call is a read, with optional
//! index locks disabled. The snapshot is informational only; acceptance
//! re-reads every consequential fact under the Task's lifecycle lease.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::domain::task::ActivityKind;
use crate::domain::task::{
    Task, TaskPhase, TaskStatus, WorkerHandoffStage, WorkerResultAcceptance,
};

/// The most commits listed in a snapshot; more are reported as truncated.
const MAX_LISTED_COMMITS: usize = 20;
/// The most dirty paths listed in a snapshot.
const MAX_LISTED_PATHS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceCommit {
    pub sha: String,
    pub subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckoutEvidence {
    pub path: String,
    pub exists: bool,
    /// Git lists exactly one unlocked registration of this path on the
    /// recorded branch.
    pub registered: bool,
    pub head: Option<String>,
    pub clean: Option<bool>,
    /// A bounded sample of the dirty paths, as `git status --porcelain`
    /// prints them.
    pub dirty_paths: Vec<String>,
}

/// What SlashIt can see about an interrupted Worker right now. Informational
/// only: accepting a result re-verifies everything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerRecoveryEvidence {
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub repository_id: Option<Uuid>,
    /// `started`, `committed_awaiting_review`, `recovery_required`,
    /// `resolved_to_ai_review`, or `none` when the Task has no handoff.
    pub stage: String,
    pub reason: Option<String>,
    pub run: Option<u32>,
    pub branch: Option<String>,
    pub start_head: Option<String>,
    pub observed_commit: Option<String>,
    /// The exact tip of the recorded branch now.
    pub branch_tip: Option<String>,
    /// Commits from `start_head` to the tip, newest first, bounded.
    pub commits: Vec<EvidenceCommit>,
    pub commits_truncated: bool,
    pub checkout: Option<CheckoutEvidence>,
    /// An executor or review currently owns the Task in this process.
    pub active_execution: bool,
    pub eligible: bool,
    /// Why the tip cannot be accepted now; empty when `eligible`.
    pub refusals: Vec<String>,
}

/// The human decision that accepts a result. Every field is a compare-and-set
/// expectation: the decision applies only if the Task is exactly as shown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptWorkerResultRequest {
    /// Client-generated; identifies this decision across retries.
    pub decision_id: Uuid,
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub run: u32,
    /// Must be `recovery_required`.
    pub stage: String,
    pub branch: String,
    pub checkout: String,
    #[serde(default)]
    pub observed_commit: Option<String>,
    /// The exact tip the person inspected and approves.
    pub tip: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcceptWorkerResultOutcome {
    /// The decision was recorded durably and the Task is in AI Review.
    Accepted { task: Task },
    /// An identical earlier decision had already been applied.
    AlreadyApplied { task: Task },
    /// The decision was not accepted. Nothing was recorded, except when the
    /// reason says the branch moved after the decision was recorded: then the
    /// Task has been returned to recovery and must be inspected again.
    Refused { reason: String },
    /// The decision is published on the board but its durability could not be
    /// confirmed. It must not be repeated blindly: the Task stays held until
    /// SlashIt re-validates the commit and confirms the write.
    DurabilityUnconfirmed { task: Task, detail: String },
}

fn stage_name(stage: &WorkerHandoffStage) -> &'static str {
    match stage {
        WorkerHandoffStage::Started {} => "started",
        WorkerHandoffStage::CommittedAwaitingReview { .. } => "committed_awaiting_review",
        WorkerHandoffStage::RecoveryRequired { .. } => "recovery_required",
        WorkerHandoffStage::ResolvedToAiReview { .. } => "resolved_to_ai_review",
    }
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A read-only Git call. `--no-optional-locks` keeps `status` from refreshing
/// the index, so inspection leaves the checkout byte-for-byte alone.
async fn git_read(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::host_process::tokio_command("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .await
        .map_err(|e| format!("git could not run: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub(crate) async fn commit_at(dir: &Path, rev: &str) -> Option<String> {
    git_read(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .await
    .ok()
    .map(|out| out.trim().to_string())
    .filter(|sha| is_object_id(sha))
}

/// Everything read for one evaluation: the snapshot, plus the facts acceptance
/// compares against.
struct Evaluation {
    evidence: WorkerRecoveryEvidence,
}

async fn evaluate(state: &crate::AppState, task: &Task) -> Evaluation {
    let handoff = task.worker_handoff.as_ref();
    let mut refusals: Vec<String> = Vec::new();
    let mut evidence = WorkerRecoveryEvidence {
        task_id: task.id,
        project_id: task.project_id,
        repository_id: handoff.and_then(|h| h.repository_id),
        stage: handoff.map_or("none", |h| stage_name(&h.stage)).to_string(),
        reason: None,
        run: handoff.and_then(|h| h.run),
        branch: handoff.and_then(|h| h.branch.clone()),
        start_head: handoff.and_then(|h| h.start_head.clone()),
        observed_commit: None,
        branch_tip: None,
        commits: Vec::new(),
        commits_truncated: false,
        checkout: None,
        active_execution: false,
        eligible: false,
        refusals: Vec::new(),
    };

    let Some(handoff) = handoff else {
        refusals.push("This Task has no Worker recovery evidence.".into());
        evidence.refusals = refusals;
        return Evaluation { evidence };
    };
    if let WorkerHandoffStage::RecoveryRequired {
        reason,
        observed_commit,
    } = &handoff.stage
    {
        evidence.reason = Some(reason.clone());
        evidence.observed_commit = observed_commit.clone();
    } else {
        refusals.push("This Worker is not waiting for a recovery decision.".into());
    }

    if let Some(executor) = state.executor.get() {
        if crate::lifecycle::ExecutionOwnership::is_task_running(executor.as_ref(), task.id).await {
            evidence.active_execution = true;
            refusals.push("An execution or review currently owns this Task.".into());
        }
    }

    // Identity: every recorded fact must still agree with the Task.
    if handoff.task_id != task.id || handoff.project_id != task.project_id {
        refusals.push("The recovery record does not belong to this Task and Project.".into());
    }
    let run = handoff.run;
    if run.is_none() {
        refusals.push("The recovery record has no run ordinal (legacy evidence).".into());
    }
    let start_head = handoff.start_head.clone().filter(|sha| is_object_id(sha));
    if start_head.is_none() {
        refusals.push(
            "The branch HEAD before this run was not reliably recorded, so a result cannot be \
             accepted."
                .into(),
        );
    }
    let branch = handoff.branch.clone().filter(|b| !b.is_empty());
    if branch.is_none() || branch.as_deref() != task.branch_name.as_deref() {
        refusals.push("The recorded branch is missing or differs from the Task's branch.".into());
    }
    if let Some(observed) = evidence.observed_commit.as_deref() {
        if !is_object_id(observed) {
            refusals.push("The recorded observed commit is not a valid object id.".into());
        }
    }

    // Lifecycle: nothing durable may already have ended or advanced this run.
    if !matches!(task.status, TaskStatus::Error | TaskStatus::Backlog) {
        refusals
            .push("The Task has moved to a lifecycle state this decision cannot override.".into());
    }
    if task.cleanup_in_flight
        || task.pending_republish.is_some()
        || task.local_integration.is_some()
        || task.pr_url.is_some()
    {
        refusals.push(
            "The Task has an unfinished cleanup, restack, integration or pull request.".into(),
        );
    }
    if let Some(run) = run {
        // A completion left by an earlier acceptance or reconciliation whose
        // result no longer verified is not a reason to refuse a fresh decision:
        // completions are once-only, so accepting again cannot duplicate it.
        let resolved_before = handoff.acceptance.is_some() || evidence.observed_commit.is_some();
        let ended = task.activity.iter().any(|entry| match &entry.kind {
            ActivityKind::RunCompleted { run: r } => *r == run && !resolved_before,
            ActivityKind::RunFailed { run: Some(r), .. } => *r == run,
            _ => false,
        });
        if ended {
            refusals.push("This run already has a durable completion or failure.".into());
        }
    }

    // Project, repository and checkout.
    let project = state
        .project
        .projects
        .read()
        .await
        .get(&task.project_id)
        .cloned();
    let repo_path = match &project {
        None => {
            refusals.push("The owning Project is unavailable.".into());
            None
        }
        Some(project) => {
            if project.repository_id.is_none() || project.repository_id != handoff.repository_id {
                refusals.push(
                    "The Project repository differs from the one recorded for this run.".into(),
                );
            }
            evidence.repository_id = handoff.repository_id;
            match project.repository_id {
                Some(id) => state
                    .repository
                    .repositories
                    .read()
                    .await
                    .get(&id)
                    .map(|r| r.local_path.clone()),
                None => None,
            }
        }
    };
    if repo_path.is_none() {
        refusals.push("The owning repository is unavailable.".into());
    }

    let checkout_path = task.worktree_path.clone();
    if checkout_path.is_none() {
        refusals.push("The Task Checkout path is missing from the Task record.".into());
    }

    if let (Some(repo), Some(branch)) = (repo_path.as_deref(), branch.as_deref()) {
        let repo_dir = Path::new(repo);
        evidence.branch_tip = commit_at(repo_dir, &format!("refs/heads/{branch}")).await;
        if evidence.branch_tip.is_none() {
            refusals.push("The recorded branch cannot be resolved to a commit.".into());
        }

        if let (Some(tip), Some(start)) = (evidence.branch_tip.as_deref(), start_head.as_deref()) {
            if tip == start {
                // Only a completed commit step can have observed the unchanged
                // start head: a run that finished and found nothing to commit
                // (`observed_commit == start_head`). Without that observation
                // the tip's stationarity points at no result at all, so keep
                // refusing — fail closed for anything else.
                if evidence.observed_commit.as_deref() != Some(start) {
                    refusals.push("The branch tip is still the commit the run started from; there is no result to accept.".into());
                }
            } else {
                match crate::worktree::restack::is_ancestor(repo_dir, start, tip).await {
                    Ok(true) => {}
                    Ok(false) => refusals.push(
                        "The branch tip does not descend from the commit the run started from."
                            .into(),
                    ),
                    Err(e) => refusals.push(format!("Ancestry could not be verified: {e}")),
                }
                if let Some(observed) = evidence
                    .observed_commit
                    .as_deref()
                    .filter(|o| is_object_id(o))
                {
                    if observed != tip {
                        match crate::worktree::restack::is_ancestor(repo_dir, observed, tip).await {
                            Ok(true) => {}
                            Ok(false) => refusals.push(
                                "The recorded observed commit is not an ancestor of the branch tip."
                                    .into(),
                            ),
                            Err(e) => refusals.push(format!("Ancestry could not be verified: {e}")),
                        }
                    }
                }
                if let Ok(listing) = git_read(
                    repo_dir,
                    &[
                        "log",
                        "--format=%H%x1f%s",
                        &format!("-n{}", MAX_LISTED_COMMITS + 1),
                        &format!("{start}..{tip}"),
                    ],
                )
                .await
                {
                    let mut commits: Vec<EvidenceCommit> = listing
                        .lines()
                        .filter_map(|line| {
                            let (sha, subject) = line.split_once('\u{1f}')?;
                            Some(EvidenceCommit {
                                sha: sha.to_string(),
                                subject: subject.to_string(),
                            })
                        })
                        .collect();
                    if commits.len() > MAX_LISTED_COMMITS {
                        commits.truncate(MAX_LISTED_COMMITS);
                        evidence.commits_truncated = true;
                    }
                    evidence.commits = commits;
                }
            }
        }

        if let Some(path) = checkout_path.as_deref() {
            let mut checkout = CheckoutEvidence {
                path: path.to_string(),
                exists: Path::new(path).is_dir(),
                registered: false,
                head: None,
                clean: None,
                dirty_paths: Vec::new(),
            };
            if checkout.exists {
                let dir = Path::new(path);
                checkout.head = commit_at(dir, "HEAD").await;
                if let Ok(status) =
                    git_read(dir, &["status", "--porcelain=v1", "--untracked-files=all"]).await
                {
                    checkout.clean = Some(status.trim().is_empty());
                    checkout.dirty_paths = status
                        .lines()
                        .take(MAX_LISTED_PATHS)
                        .map(str::to_string)
                        .collect();
                }
            }
            if let Some(tip) = evidence.branch_tip.as_deref() {
                match crate::queue::executor::TaskExecutor::verify_worker_checkout(
                    repo,
                    path,
                    branch,
                    tip,
                    crate::queue::executor::WorkerCommitProof::ExactTip,
                )
                .await
                {
                    Ok(()) => checkout.registered = true,
                    Err(refusal) => {
                        // A dirty checkout is registered correctly; only the
                        // cleanliness fact is missing.
                        checkout.registered =
                            matches!(refusal, crate::queue::executor::CheckoutRefusal::Dirty);
                        refusals.push(refusal.to_string());
                    }
                }
            }
            evidence.checkout = Some(checkout);
        }

        // Another Task claiming the same branch makes ownership ambiguous.
        let (snapshot, repo_map) = {
            let all: Vec<Task> = state.task.tasks.read().await.values().cloned().collect();
            let projects = state.project.projects.read().await;
            let repositories = state.repository.repositories.read().await;
            let paths: HashMap<Uuid, String> = projects
                .iter()
                .filter_map(|(id, p)| {
                    Some((*id, repositories.get(&p.repository_id?)?.local_path.clone()))
                })
                .collect();
            (all, paths)
        };
        if crate::worktree::tasks_sharing_a_recorded_branch(&snapshot, &repo_map)
            .await
            .contains_key(&task.id)
        {
            refusals.push("Another Task records ownership of this Git branch.".into());
        }
    }

    refusals.dedup();
    evidence.eligible = refusals.is_empty();
    evidence.refusals = refusals;
    Evaluation { evidence }
}

/// Read-only snapshot of an interrupted Worker's preserved evidence.
#[tauri::command]
pub async fn get_worker_recovery_evidence(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<WorkerRecoveryEvidence, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    worker_recovery_evidence(&state, task_id).await
}

pub(crate) async fn worker_recovery_evidence(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<WorkerRecoveryEvidence, String> {
    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or("Task not found")?;
    Ok(evaluate(state, &task).await.evidence)
}

/// Accept one exact, verified commit as the result of the interrupted run.
#[tauri::command]
pub async fn accept_worker_result(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    request: AcceptWorkerResultRequest,
) -> Result<AcceptWorkerResultOutcome, String> {
    accept_result(&state, request).await
}

fn refused(reason: impl Into<String>) -> Result<AcceptWorkerResultOutcome, String> {
    Ok(AcceptWorkerResultOutcome::Refused {
        reason: reason.into(),
    })
}

/// Whether `request` repeats the decision already recorded on the handoff.
///
/// Only the latest acceptance is retained, so idempotency is bounded: a
/// `decision_id` that a later decision has superseded is not recognized, and
/// replaying it is treated as a new decision. It never bypasses the Task's
/// current state: it must match the current recovery evidence field by field
/// (run, checkout, observed commit, exact tip), pass the lock-time
/// compare-and-set and `evaluate`, and `RunCompleted` is once-only, so it
/// cannot act on another run or tip, duplicate a completion or start a
/// Worker. Known limit: if the Task has returned to an identical recovery
/// tuple, a superseded id with identical content is accepted as a fresh
/// decision for that episode without the person re-deciding. The desktop
/// panel cannot produce this; only a client holding an old request can.
fn repeats(task: &Task, request: &AcceptWorkerResultRequest) -> Option<bool> {
    let handoff = task.worker_handoff.as_ref()?;
    let recorded = handoff.acceptance.as_ref()?;
    if recorded.decision_id != request.decision_id {
        return None;
    }
    Some(
        handoff.run == Some(request.run)
            && handoff.task_id == request.task_id
            && handoff.project_id == request.project_id
            && handoff.repository_id == Some(request.repository_id)
            && handoff.branch.as_deref() == Some(request.branch.as_str())
            && task.worktree_path.as_deref() == Some(request.checkout.as_str())
            && recorded.commit == request.tip
            && recorded.observed_commit == request.observed_commit,
    )
}

async fn branch_still_at(state: &crate::AppState, task: &Task, tip: &str) -> bool {
    let (Some(branch), Ok(repo)) = (
        task.branch_name.as_deref(),
        crate::commands::integration::repo_path_of(state, task.project_id).await,
    ) else {
        return false;
    };
    commit_at(Path::new(&repo), &format!("refs/heads/{branch}"))
        .await
        .as_deref()
        == Some(tip)
}

/// The final compare-and-set and, only if it holds, the whole acceptance.
/// Answers whether it changed the Task; a `false` leaves it untouched.
fn apply_acceptance(
    current: &mut Task,
    expected: &AcceptWorkerResultRequest,
    decision: &WorkerResultAcceptance,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let still_current = current.id == expected.task_id
        && current.project_id == expected.project_id
        && matches!(current.status, TaskStatus::Error | TaskStatus::Backlog)
        && !current.cleanup_in_flight
        && current.pending_republish.is_none()
        && current.local_integration.is_none()
        && current.pr_url.is_none()
        && current.branch_name.as_deref() == Some(expected.branch.as_str())
        && current.worktree_path.as_deref() == Some(expected.checkout.as_str())
        && current.worker_handoff.as_ref().is_some_and(|h| {
            h.run == Some(expected.run)
                && h.task_id == expected.task_id
                && h.project_id == expected.project_id
                && h.repository_id == Some(expected.repository_id)
                && h.branch.as_deref() == Some(expected.branch.as_str())
                && h.acceptance
                    .as_ref()
                    .is_none_or(|a| a.decision_id != expected.decision_id)
                && matches!(&h.stage,
                    WorkerHandoffStage::RecoveryRequired { observed_commit, .. }
                        if *observed_commit == expected.observed_commit)
        });
    if !still_current {
        return false;
    }
    // A new acceptance replaces whatever was confirmed before. The process-local
    // acknowledgement belongs to the previous evidence, so it is withdrawn in the
    // same transition and re-earned only after this decision's own durable write.
    current.worker_handoff_confirmed = false;
    current.status = TaskStatus::AiReview;
    current.phase = TaskPhase::QaReview;
    current.phase_progress = 80;
    current.overall_progress = 80;
    current.error_message = None;
    current.record_activity_at(now, ActivityKind::RunCompleted { run: expected.run });
    // The run was interrupted, so its provider result was never kept. A person
    // accepting its commit does not make that result available.
    current.record_activity_at(
        now,
        ActivityKind::RunResult {
            run: expected.run,
            result: slashit_activity::RunResult::Unavailable {
                reason: crate::queue::executor::TaskExecutor::RESULT_NOT_KEPT_REASON.to_string(),
            },
        },
    );
    if let Some(handoff) = current.worker_handoff.as_mut() {
        handoff.stage = WorkerHandoffStage::ResolvedToAiReview {
            commit: expected.tip.clone(),
        };
        handoff.acceptance = Some(decision.clone());
    }
    true
}

pub(crate) async fn accept_result(
    state: &crate::AppState,
    request: AcceptWorkerResultRequest,
) -> Result<AcceptWorkerResultOutcome, String> {
    if !is_object_id(&request.tip) {
        return refused("The commit to accept is not a full object id.");
    }
    if request.stage != "recovery_required" {
        return refused("Only a Worker waiting in recovery can be accepted.");
    }
    let task_id = request.task_id;
    let _lease = state.task_lifecycle_locks.acquire(task_id).await?;
    // Checked under the lease: removal holds this lease while it writes `removed_at`.
    crate::commands::project::refuse_if_project_removed(&state.project.projects, request.project_id).await?;

    let task = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or("Task not found")?;

    // Idempotency first: the same decision never has an effect twice, and the
    // same id with different content is never silently reinterpreted.
    match repeats(&task, &request) {
        Some(true) => {
            let resolved = task.worker_handoff.as_ref().is_some_and(|h| {
                matches!(&h.stage, WorkerHandoffStage::ResolvedToAiReview { commit } if *commit == request.tip)
            });
            // "Applied" needs more than the record: the acceptance must be
            // confirmed durable and re-proved in this process, or a later
            // durable lifecycle state must already prove it (the same rule
            // startup uses to decide whether recovery still holds).
            return if resolved && task.worker_recovery_refusal().is_none() {
                Ok(AcceptWorkerResultOutcome::AlreadyApplied { task })
            } else if resolved {
                // Applied, but this process has not confirmed the write or
                // re-proved the commit. Say so; do not repeat the transition.
                Ok(AcceptWorkerResultOutcome::DurabilityUnconfirmed {
                    task,
                    detail: "This decision is recorded but not yet confirmed durable and \
                             re-validated. SlashIt will confirm it before review starts."
                        .into(),
                })
            } else {
                refused(
                    "This decision was applied earlier, but the Task has since returned to \
                     recovery. Inspect it again and make a new decision.",
                )
            };
        }
        Some(false) => {
            return refused("This decision id was already used for a different request.");
        }
        None => {}
    }

    // Compare-and-set against what the person was shown.
    let Some(handoff) = task.worker_handoff.as_ref() else {
        return refused("This Task has no Worker recovery evidence.");
    };
    let WorkerHandoffStage::RecoveryRequired {
        observed_commit, ..
    } = &handoff.stage
    else {
        return refused("This Worker is no longer waiting for a recovery decision.");
    };
    let stale = handoff.run != Some(request.run)
        || handoff.task_id != request.task_id
        || handoff.project_id != request.project_id
        || task.project_id != request.project_id
        || handoff.repository_id != Some(request.repository_id)
        || handoff.branch.as_deref() != Some(request.branch.as_str())
        || task.worktree_path.as_deref() != Some(request.checkout.as_str())
        || *observed_commit != request.observed_commit;
    if stale {
        return refused(
            "The recovery evidence changed after it was shown to you. Inspect it again.",
        );
    }

    let evaluation = evaluate(state, &task).await;
    if evaluation.evidence.branch_tip.as_deref() != Some(request.tip.as_str()) {
        return refused(
            "The branch tip is not the commit you approved. Inspect the current tip and decide \
             again.",
        );
    }
    if !evaluation.evidence.eligible {
        return refused(evaluation.evidence.refusals.join(" "));
    }

    let now = chrono::Utc::now();
    let decision = WorkerResultAcceptance {
        decision_id: request.decision_id,
        commit: request.tip.clone(),
        observed_commit: request.observed_commit.clone(),
        decided_at: now,
    };
    // Evaluated under the board's write lock, with the save that follows: the
    // checks above were a preliminary read. Answering `false` writes nothing.
    let revise = |staged: &mut HashMap<Uuid, Task>| -> bool {
        staged
            .get_mut(&task_id)
            .is_some_and(|current| apply_acceptance(current, &request, &decision, now))
    };

    match crate::lifecycle::record_typed_if_changed(
        &state.task.tasks,
        &state.storage,
        task_id,
        &revise,
    )
    .await
    {
        Err(crate::lifecycle::RecordWriteError::NotPublished(reason)) => {
            refused(format!("Nothing was recorded: {reason}"))
        }
        Err(crate::lifecycle::RecordWriteError::PublishedNotDurable(detail)) => {
            let task = state
                .task
                .tasks
                .read()
                .await
                .get(&task_id)
                .cloned()
                .ok_or("Task not found")?;
            // Left unconfirmed on purpose: startup and the executor poll
            // re-validate the commit before AI Review is admitted.
            Ok(AcceptWorkerResultOutcome::DurabilityUnconfirmed { task, detail })
        }
        Ok(false) => refused(
            "The Task changed while the decision was being recorded, so nothing was recorded.",
        ),
        Ok(true) => {
            // The write is confirmed durable. The acknowledgement that lets
            // review start is earned only if the branch still sits on the
            // accepted commit. SlashIt's own Git changes are serialized by the
            // lease held here; a Git writer outside SlashIt is not, so this is
            // a point-in-time read. If the tip has moved, the Task goes straight
            // back to recovery rather than waiting for the next poll.
            let current = state
                .task
                .tasks
                .read()
                .await
                .get(&task_id)
                .cloned()
                .ok_or("Task not found")?;
            if !branch_still_at(state, &current, &request.tip).await {
                let returned = crate::queue::executor::TaskExecutor::record_recovery_required(
                    &state.task.tasks,
                    &state.storage,
                    task_id,
                    Some(request.run),
                    None,
                    "The branch moved away from the commit you accepted while the decision was \
                     being recorded. Inspect the current tip and decide again.",
                )
                .await;
                return refused(match returned {
                    Ok(()) => "The decision was recorded, but the branch moved away from the \
                               commit you approved before review could start. The Task is back \
                               in recovery; inspect the current tip and decide again."
                        .to_string(),
                    Err(e) => format!(
                        "The decision was recorded, but the branch moved away from the commit \
                         you approved. Review is held and SlashIt will return the Task to \
                         recovery on its next check ({e})."
                    ),
                });
            }
            // A confirmed, re-proved acceptance is a person's move to AI Review,
            // so it supersedes a refused Stop. Not reached for a replay or for
            // an unconfirmed write.
            crate::lifecycle::supersede_pending_stop(
                crate::commands::task::executor_of(state),
                task_id,
            );
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).ok_or("Task not found")?;
            task.worker_handoff_confirmed = true;
            Ok(AcceptWorkerResultOutcome::Accepted { task: task.clone() })
        }
    }
}

#[cfg(test)]
#[path = "worker_recovery_tests.rs"]
mod tests;
