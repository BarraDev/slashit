// SPDX-License-Identifier: MPL-2.0
use crate::commands::gui_admission::GuiMutation;
use crate::domain::{
    Task, NewTask, TaskStatus, TaskCategory, TaskPriority, TaskComplexity,
    TaskImpact, SecuritySeverity, TaskPhase, Subtask,
};
use crate::domain::task::{CodingProvider, ExternalRef};
use crate::domain::github_issue_link::{
    already_linked_message, attach_github_issue, holds_issue, parse_issue_url,
};
use crate::commands::github::read_issue_state;
use crate::lifecycle::{classify_status_transition, StatusTransitionEffect};
use crate::queue::{PromotionChoice, PromotionOutcome};
use uuid::Uuid;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Assemble the handles [`crate::lifecycle::terminalize`] needs out of an
/// `AppState`.
///
/// Kept here rather than on `AppState` because `crate::lifecycle` is
/// deliberately free of every `tauri::` reference so the daemon links it, and
/// `AppState` is not: the daemon builds the same context from its own handles.
pub(crate) fn terminalize_ctx(state: &crate::AppState) -> crate::lifecycle::TerminalizeCtx<'_> {
    crate::lifecycle::TerminalizeCtx {
        tasks: &state.task.tasks,
        projects: &state.project.projects,
        repositories: &state.repository.repositories,
        worktree_manager: &state.worktree_manager,
        storage: &state.storage,
        authority: &state.task_lifecycle_locks,
        // `get()` rather than waiting: before the executor is initialised there
        // is no queue, so there is nothing that could be running.
        running: state
            .executor
            .get()
            .map(|e| e.as_ref() as &dyn crate::lifecycle::ExecutionOwnership),
    }
}

pub type Tasks = Arc<RwLock<HashMap<Uuid, Task>>>;

#[derive(Clone)]
pub struct TaskState {
    pub tasks: Tasks,
    /// Tasks whose pull request is being opened right now.
    pub deliveries: crate::commands::human_review::DeliveriesInFlight,
    /// The Project lifecycle gate: Project deletions hold it exclusively for
    /// their whole transaction; Task creation takes it shared from its first
    /// board read.
    pub project_gate: crate::lifecycle::ProjectLifecycleGate,
}

impl TaskState {
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(RwLock::new(HashMap::new())),
            deliveries: Default::default(),
            project_gate: crate::lifecycle::ProjectLifecycleGate::new(),
        }
    }
}

impl Default for TaskState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskParams {
    pub project_id: String,
    pub title: String,
    pub description: Option<String>,
    pub model: String,
    /// The AI Reviewer model. Empty or absent leaves no reviewer configured.
    pub reviewer_model: Option<String>,
    pub planning_mode: bool,
    pub dependencies: Vec<String>,
    pub category: Option<TaskCategory>,
    pub priority: Option<TaskPriority>,
    pub complexity: Option<TaskComplexity>,
    pub impact: Option<TaskImpact>,
    pub security_severity: Option<SecuritySeverity>,
    pub github_issue_url: Option<String>,
    pub gitlab_issue_url: Option<String>,
    pub linear_ticket_id: Option<String>,
    /// How a finished run is reviewed. Absent keeps the default, Automatic.
    pub review_mode: Option<crate::domain::task::ReviewMode>,
    /// The coding Worker. Absent keeps the default, Claude Code.
    pub provider: Option<CodingProvider>,
}

#[tauri::command]
pub async fn create_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    params: CreateTaskParams,
) -> Result<Task, String> {
    let project_id = Uuid::parse_str(&params.project_id).map_err(|e| e.to_string())?;
    let dependencies = crate::domain::task_dependencies::parse_requested(&params.dependencies)?;
    let reviewer_model = crate::domain::task::parse_reviewer_model(
        params.reviewer_model.as_deref().unwrap_or_default(),
    )?;
    let id = Uuid::new_v4();
    // Checked against every Task first, so a Task of another Project is named
    // as such. The write checks again against the Tasks it stages.
    crate::domain::task_dependencies::check_targets(
        &*state.task.tasks.read().await,
        id,
        project_id,
        &dependencies,
    )?;

    let review_mode = params.review_mode.unwrap_or_default();
    // Only an explicit mode is judged; an absent one keeps the default.
    if params.review_mode.is_some() {
        crate::domain::task::check_automatic_has_reviewer(review_mode, reviewer_model.as_deref())?;
    }
    let provider = params.provider.unwrap_or_default();
    let model = crate::domain::task::parse_worker_model(provider, &params.model)?;
    let new = NewTask {
        id,
        project_id,
        title: params.title,
        description: params.description,
        model,
        reviewer_model,
        planning_mode: params.planning_mode,
        dependencies: dependencies.clone(),
        category: params.category.unwrap_or_default(),
        priority: params.priority.unwrap_or_default(),
        complexity: params.complexity.unwrap_or_default(),
        impact: params.impact.unwrap_or_default(),
        security_severity: params.security_severity.unwrap_or_default(),
        github_issue_url: params.github_issue_url,
        gitlab_issue_url: params.gitlab_issue_url,
        linear_ticket_id: params.linear_ticket_id,
    };
    crate::lifecycle::create_checked(
        &state.task.project_gate,
        &state.task.tasks,
        &state.project.projects,
        &state.storage,
        project_id,
        move |existing| {
            crate::domain::task_dependencies::check_targets(existing, id, project_id, &dependencies)?;
            let mut task = Task::new_backlog(existing, new);
            task.review_mode = review_mode;
            task.provider = provider;
            Ok(task)
        },
    )
    .await
}

#[tauri::command]
pub async fn list_tasks(
    state: tauri::State<'_, crate::AppState>,
    project_id: String,
) -> Result<Vec<Task>, String> {
    let project_id = Uuid::parse_str(&project_id).map_err(|e| e.to_string())?;
    let tasks = state.task.tasks.read().await;
    Ok(tasks
        .values()
        .filter(|t| t.project_id == project_id)
        .cloned()
        .collect())
}

/// Move a task to `status`, doing whatever that transition actually requires
/// before saying it happened.
///
/// A move into `Done` is not a field assignment: it is the claim that the task
/// is finished with its worktree, so it goes through
/// [`crate::lifecycle::terminalize`], which removes the checkout first and
/// commits `Done` only if that succeeded. A refusal comes back as `Err` with
/// git's own reason, and the task is exactly where it was -- the frontend
/// already surfaces that and leaves the card in place.
///
/// Every other transition takes the same per-task lease before touching
/// anything. Not for symmetry: a move back into a working column resets the
/// task's execution state, and doing that while a cleanup is midway through
/// removing the checkout would either make the task executable against a
/// directory that is being deleted, or be silently overwritten by the
/// terminal commit that cleanup is about to make. The lease is what makes the
/// two orderings the only two possible.
///
/// A task in Human Review is only moved to `Done` when `close_without_merge`
/// is `Some(true)`; see [`refuse_unconfirmed_close`].
#[tauri::command]
pub async fn update_task_status(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    status: TaskStatus,
    close_without_merge: Option<bool>,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    set_task_status(&state, task_id, status, close_without_merge).await
}

/// Refuses a status move that would reopen the review of a published Task, for
/// the reasons `reopen_task_review` refuses. The caller holds the Task's lease.
async fn refuse_reopen_move(
    state: &crate::AppState,
    task_id: Uuid,
    target: &TaskStatus,
) -> Result<(), String> {
    let Some(task) = state.task.tasks.read().await.get(&task_id).cloned() else {
        return Ok(());
    };
    match crate::lifecycle::reopen_move_refusal(&task, target, executor_of(state), Some(&state.task.deliveries)).await {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// The executor's ownership handle, where one exists yet.
pub(crate) fn executor_of(state: &crate::AppState) -> Option<&dyn crate::lifecycle::ExecutionOwnership> {
    state.executor.get().map(|e| e.as_ref() as &dyn crate::lifecycle::ExecutionOwnership)
}

/// The status move behind [`update_task_status`], for callers that hold the
/// application state rather than a Tauri `State`.
pub(crate) async fn set_task_status(
    state: &crate::AppState,
    task_id: Uuid,
    status: TaskStatus,
    close_without_merge: Option<bool>,
) -> Result<Option<Task>, String> {
    if matches!(status, TaskStatus::Done) {
        let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
        let previous = state.task.tasks.read().await.get(&task_id).map(|t| t.status.clone());
        if let Some(old_status) = &previous {
            refuse_unconfirmed_close(old_status, close_without_merge)?;
        }
        if let Some(refusal) = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .and_then(Task::done_move_refusal)
        {
            return Err(refusal);
        }
        let moves = previous.is_some_and(|old| old != TaskStatus::Done);
        return match crate::lifecycle::terminalize_leased(
            terminalize_ctx(state),
            task_id,
            crate::lifecycle::Origin::User,
            crate::lifecycle::TerminalizeRequest::new(status),
        )
        .await
        {
            Ok(task) => {
                if moves {
                    crate::lifecycle::supersede_pending_stop(executor_of(state), task_id);
                }
                Ok(Some(task))
            }
            Err(crate::lifecycle::TerminalizeRefusal::TaskNotFound) => Ok(None),
            Err(refusal) => Err(refusal.to_string()),
        };
    }

    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;

    let Some((old_status, unfinished_integration, unfinished_recovery, queue_refusal, repeated_queue)) = ({
        let tasks = state.task.tasks.read().await;
        tasks.get(&task_id).map(|t| {
            (
                t.status.clone(),
                t.integration_unfinished_refusal(),
                t.candidate_recovery_refusal(),
                crate::lifecycle::queue_move_refusal(t, &status),
                crate::lifecycle::is_repeated_queue_move(t, &status),
            )
        })
    }) else {
        return Ok(None);
    };
    // A removed Project's Tasks do not enter Queue. Read under the lease held
    // above, so removal cannot happen between this check and the write.
    let queue_refusal = match queue_refusal {
        Some(refusal) => Some(refusal),
        None => {
            crate::lifecycle::removed_project_queue_refusal(&state.task.tasks, &state.project.projects, task_id, &status)
                .await
        }
    };

    refuse_reopen_move(state, task_id, &status).await?;

    // A request for the column a queued Task already holds is answered with the
    // Task as it is. Nothing is reset, withdrawn or recorded, and nothing is
    // written, so the error and recovery evidence it carries survives.
    if repeated_queue {
        return Ok(state.task.tasks.read().await.get(&task_id).cloned());
    }

    // A pending local integration is recovered from the column it was made
    // in, so no move out of it is made until a person resumes or discards it.
    // Refused before an owner is ended or anything is written.
    if old_status != status {
        if let Some(refusal) = unfinished_integration {
            return Err(refusal);
        }
    }

    // An unfinished candidate recovery is applied or rolled back only in
    // Human Review, so the Task does not leave that column until it is.
    // Refused before an owner is ended or anything is written.
    if old_status == TaskStatus::HumanReview && status != TaskStatus::HumanReview {
        if let Some(refusal) = unfinished_recovery {
            return Err(refusal);
        }
    }

    // A move into Queue is refused for the same reasons as every other queue
    // entry, before a current owner is ended or anything is written.
    if let Some(refusal) = queue_refusal {
        return Err(refusal);
    }

    // A move into In Progress asks for a new execution; while new work is
    // paused for disk space it is refused here, before a current owner is
    // ended or anything is written.
    state.start_guard.check_move(&old_status, &status).await?;

    // Any status this branch can be asked for actually changes the task's
    // lifecycle column (`Done` returned above, through `terminalize`, which
    // has its own dedicated refuse-rather-than-end contract). A previous
    // owner left alive by this write is exactly the hole this closes: end it
    // *before* the durable write below, under the lease already held, or
    // refuse the whole transition rather than publish a status the old owner
    // might still act on afterward.
    if old_status != status {
        let running = state
            .executor
            .get()
            .map(|e| e.as_ref() as &dyn crate::lifecycle::ExecutionOwnership);
        crate::lifecycle::end_active_ownership(running, task_id).await?;
        // Ending the owner can leave a Worker in recovery, so a move into
        // Queue or back into review is checked again under the lease before
        // the write.
        let recorded = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .and_then(|t| {
                crate::lifecycle::queue_move_refusal(t, &status)
                    .or_else(|| t.reopen_move_record_refusal(&status))
            });
        if let Some(refusal) = recorded {
            return Err(refusal);
        }
    }

    // Queue -> In Progress is a promotion: it takes an admission permit before
    // its write, as the scheduler's own promotion does.
    if old_status == TaskStatus::Queue && status == TaskStatus::InProgress {
        let executor = state
            .executor
            .get()
            .ok_or_else(|| crate::commands::queue::NO_EXECUTOR_PROMOTION.to_string())?;
        let record_move = move |staged: &mut HashMap<Uuid, Task>, promoted_id: Uuid| {
            if let Some(task) = staged.get_mut(&promoted_id) {
                task.record_move(&TaskStatus::Queue);
            }
        };
        return match executor
            .promote_queued(PromotionChoice::Exact(task_id), record_move)
            .await?
        {
            PromotionOutcome::Promoted(task) => {
                crate::lifecycle::supersede_pending_stop(executor_of(state), task_id);
                Ok(Some(*task))
            }
            refused => Err(executor.queued_promotion_refusal(Some(task_id), &refused).await),
        };
    }

    let effect = classify_status_transition(&old_status, &status);
    let moves = old_status != status;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            let from = task.status.clone();
            task.status = status.clone();
            task.record_move(&from);

            match effect {
                StatusTransitionEffect::ResetExecutionState => {
                    // `worktree_path` and `branch_name` survive on purpose: the
                    // next execution reattaches to them. See
                    // `StatusTransitionEffect`.
                    task.reset_execution_state();
                }
                // Unreachable: `CleanUpWorktree` is exactly the `Done` case, and
                // that returned above. Left as an explicit arm rather than a
                // catch-all so a future classifier that starts returning it from
                // somewhere else fails to compile here instead of silently
                // skipping the cleanup.
                StatusTransitionEffect::CleanUpWorktree => {}
                StatusTransitionEffect::None => {}
            }
        }
    };

    let committed = crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await?;
    // `None` means no write happened, so nothing is superseded.
    if moves && committed.is_some() {
        crate::lifecycle::supersede_pending_stop(executor_of(state), task_id);
    }
    Ok(committed)
}

#[tauri::command]
pub async fn set_task_dependencies(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    dependencies: Vec<String>,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    set_task_dependencies_via(
        &state.task.tasks,
        &state.project.projects,
        &state.storage,
        &state.task_lifecycle_locks,
        task_id,
        dependencies,
    )
    .await
}

/// Change one Task's structured dependencies, the way the desktop's
/// `set_task_dependencies` does.
///
/// The desktop command and the IPC handler for `SetTaskDependencies` both call
/// this, so the typed command line cannot decide dependencies by different
/// rules: the same parser, the same lifecycle lease, the same two-stage check
/// and the same refuses-nothing-on-failure write. `Ok(None)` answers a Task id
/// that is not on the board; every refusal leaves the Task and its board
/// exactly as they were.
pub(crate) async fn set_task_dependencies_via(
    tasks: &crate::lifecycle::Tasks,
    projects: &tokio::sync::RwLock<std::collections::HashMap<Uuid, crate::domain::project::Project>>,
    storage: &crate::config::Storage,
    task_lifecycle_locks: &crate::lifecycle::TaskLifecycleLocks,
    task_id: Uuid,
    dependencies: Vec<String>,
) -> Result<Option<Task>, String> {
    let requested = crate::domain::task_dependencies::parse_requested(&dependencies)?;
    let _lease =
        crate::commands::project::lease_active_task_in(task_lifecycle_locks, tasks, projects, task_id).await?;

    // Checked against every Task first, so a Task of another Project is named
    // as such. The write checks again against the Tasks it stages.
    {
        let tasks = tasks.read().await;
        if !tasks.contains_key(&task_id) {
            return Ok(None);
        }
        dependency_change(&tasks, task_id, &requested)?;
    }

    let refusal = std::sync::Mutex::new(None::<String>);
    let revise = |staged: &mut HashMap<Uuid, Task>| -> bool {
        match dependency_change(staged, task_id, &requested) {
            Ok(true) => {
                if let Some(task) = staged.get_mut(&task_id) {
                    task.dependencies = requested.clone();
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                *refusal.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                false
            }
        }
    };
    // Classified at the write: a delete landing after a failed write must not
    // turn the failure into an absent Task.
    let written =
        crate::lifecycle::record_classified_if_changed(tasks, storage, task_id, &revise).await;
    #[cfg(test)]
    crate::lifecycle::after_write_seam();
    if let Some(error) = refusal.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(error);
    }
    match written {
        Ok(_) => {}
        Err(crate::lifecycle::RecordFailure::TaskAbsent(_)) => return Ok(None),
        Err(crate::lifecycle::RecordFailure::Write(error)) => return Err(error.to_string()),
    }
    Ok(tasks.read().await.get(&task_id).cloned())
}

/// Whether `task_id`'s dependencies may become `requested` in `graph`, and
/// whether they differ from what is recorded.
///
/// The one decision both the checks ahead of the write and the write itself
/// make, so the two cannot disagree. A request that changes nothing is `false`
/// and is never refused.
fn dependency_change(
    graph: &HashMap<Uuid, Task>,
    task_id: Uuid,
    requested: &[Uuid],
) -> Result<bool, String> {
    let Some(task) = graph.get(&task_id) else {
        return Ok(false);
    };
    if let Some(refusal) = crate::domain::task_dependencies::change_refusal(task, requested) {
        return Err(refusal);
    }
    if task.dependencies == requested {
        return Ok(false);
    }
    crate::domain::task_dependencies::check_targets(graph, task_id, task.project_id, requested)?;
    Ok(true)
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "the parameters are the frontend's invoke() contract; the admission argument is the eighth"
)]
pub async fn update_task_metadata(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    category: Option<TaskCategory>,
    priority: Option<TaskPriority>,
    complexity: Option<TaskComplexity>,
    impact: Option<TaskImpact>,
    security_severity: Option<SecuritySeverity>,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            if let Some(cat) = category.clone() {
                task.category = cat;
            }
            if let Some(pri) = priority.clone() {
                task.priority = pri;
            }
            if let Some(comp) = complexity.clone() {
                task.complexity = comp;
            }
            if let Some(imp) = impact.clone() {
                task.impact = imp;
            }
            if let Some(sec) = security_severity.clone() {
                task.security_severity = sec;
            }
        }
    };
    // Like every Task edit, this takes the Task's lease, which refuses a removed Project.
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

#[tauri::command]
pub async fn update_task_progress(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    phase: TaskPhase,
    phase_progress: u8,
    overall_progress: u8,
    sequence_number: u32,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.phase = phase.clone();
            task.phase_progress = phase_progress.min(100);
            task.overall_progress = overall_progress.min(100);
            task.sequence_number = sequence_number;
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

#[tauri::command]
pub async fn add_subtask(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    title: String,
) -> Result<Option<Subtask>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    let subtask = Subtask {
        id: Uuid::new_v4(),
        title,
        completed: false,
    };
    let subtask_for_amend = subtask.clone();
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.subtasks.push(subtask_for_amend.clone());
        }
    };
    match crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await? {
        Some(_) => Ok(Some(subtask)),
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn toggle_subtask(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    subtask_id: String,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let subtask_id = Uuid::parse_str(&subtask_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;

    // Checked before staging so a subtask that does not exist never triggers
    // a write: `commit_task` cannot itself tell "nothing to change" apart
    // from "changed", and every ordinary command has always answered a
    // missing subtask with `Ok(None)` and no side effect, not a no-op save.
    let has_subtask = state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .is_some_and(|t| t.subtasks.iter().any(|s| s.id == subtask_id));
    if !has_subtask {
        return Ok(None);
    }

    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            if let Some(subtask) = task.subtasks.iter_mut().find(|s| s.id == subtask_id) {
                subtask.completed = !subtask.completed;
            }
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

/// Link a GitHub Issue to a Task. The address is parsed, and GitHub is asked
/// about the Issue, before anything is written: a refused address, a repeated
/// link or an Issue GitHub does not confirm changes nothing. The legacy
/// `github_issue_url` field and existing references are left as they are.
#[tauri::command]
pub async fn link_github_issue(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    issue_url: String,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    let issue = parse_issue_url(&issue_url)?;
    if state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .is_some_and(|task| holds_issue(task, &issue))
    {
        return Err(already_linked_message(&issue));
    }
    let issue_state = read_issue_state(OsStr::new("gh"), &issue.repo, issue.number).await?;
    attach_github_issue_serialized(&state.task.tasks, &state.storage, task_id, &issue, &issue_state)
        .await
}

/// The write behind [`link_github_issue`]. The repeated-link check runs again
/// under the write, so two requests that both passed the check before the
/// network read cannot both add the Issue. A refusal under the write persists
/// nothing: the Task keeps its bytes and its `updated_at`.
pub(crate) async fn attach_github_issue_serialized(
    tasks: &crate::lifecycle::Tasks,
    storage: &crate::config::Storage,
    task_id: Uuid,
    issue: &crate::domain::github_issue_link::IssueAddress,
    issue_state: &str,
) -> Result<Option<Task>, String> {
    if !tasks.read().await.contains_key(&task_id) {
        return Ok(None);
    }
    let refusal = std::sync::Mutex::new(None::<String>);
    let revise = |staged: &mut HashMap<Uuid, Task>| {
        let Some(task) = staged.get_mut(&task_id) else {
            return false;
        };
        // The same refusal `commit_task` gave before this write was conditional.
        if let Some(recovery) = task.worker_recovery_refusal() {
            *refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(recovery);
            return false;
        }
        match attach_github_issue(task, issue, issue_state) {
            Ok(()) => true,
            Err(e) => {
                *refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                false
            }
        }
    };
    let changed =
        crate::lifecycle::record_classified_if_changed(tasks, storage, task_id, &revise).await;
    #[cfg(test)]
    crate::lifecycle::after_write_seam();
    if let Some(refusal) = refusal.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(refusal);
    }
    match changed {
        Ok(_) => Ok(tasks.read().await.get(&task_id).cloned()),
        Err(crate::lifecycle::RecordFailure::TaskAbsent(_)) => Ok(None),
        Err(crate::lifecycle::RecordFailure::Write(error)) => Err(error.to_string()),
    }
}

#[tauri::command]
pub async fn link_pr(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    pr_url: String,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    // Replacing `pr_url` changes which pull request the task is delivered
    // through, which a refresh decided before it held this lease (see
    // `refresh_task_pr_state`), so it is written under the same lease.
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    // This links whatever URL it is given. A task that holds a request to
    // open its pull request that was never answered is settled only by the
    // recovery that checks the pull request is this branch's own, in this
    // repository, at this work.
    if state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .is_some_and(|task| task.pr_create_unconfirmed.is_some())
    {
        return Err(
            "This task has an unanswered request to open its pull request, so a pull request \
             cannot be linked by URL alone. Use the pull request recovery in the task drawer, \
             which checks that the pull request is this branch's own."
                .to_string(),
        );
    }
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.pr_url = Some(pr_url.clone());
            // A reference to the same pull request under another spelling
            // (case, trailing slash) takes this spelling, so `pr_url` and the
            // reference agree; otherwise the reference is added.
            let mut linked = false;
            for r in task.external_refs.iter_mut() {
                if let ExternalRef::GithubPr { url, .. } = r {
                    if crate::commands::pr::same_pull_request(url, &pr_url) {
                        *url = pr_url.clone();
                        linked = true;
                    }
                }
            }
            if !linked {
                // Parse: https://github.com/{owner}/{repo}/pull/{number}
                let parts: Vec<&str> = pr_url.trim_end_matches('/').split('/').collect();
                if let Some(pull_idx) = parts.iter().position(|&p| p == "pull") {
                    if let Some(gh_idx) = parts.iter().position(|&p| p == "github.com") {
                        if let (Some(number_str), true) = (parts.get(pull_idx + 1), gh_idx + 2 < pull_idx) {
                            if let Ok(number) = number_str.parse::<u32>() {
                                let repo = format!("{}/{}", parts[gh_idx + 1], parts[gh_idx + 2]);
                                task.external_refs.push(ExternalRef::GithubPr {
                                    url: pr_url.clone(),
                                    number,
                                    repo,
                                    state: Some("OPEN".to_string()),
                                    merge_commit: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

#[tauri::command]
pub async fn mark_task_stuck(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.stuck_since = Some(chrono::Utc::now());
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

#[tauri::command]
pub async fn unstick_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_id) {
            task.stuck_since = None;
        }
    };
    crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await
}

/// Write a Task's Worker model and review mode, storing each field exactly as
/// the desktop's `update_task` stores it: only a `Some` changes its field, the
/// value is kept as it is given, and the write goes through the same lifecycle
/// boundary (`commit_task`), so its refusals — a Task whose last run needs
/// recovery, for one — arrive before anything is changed.
///
/// `reviewer_model` is `None` when the request does not name the reviewer,
/// `Some(None)` to clear it and `Some(Some(m))` to set it. The IPC handlers for
/// `SetTaskModel`, `SetTaskReviewMode` and `SetTaskReviewerModel` call this
/// instead of re-deciding how the fields are stored.
#[expect(
    clippy::too_many_arguments,
    reason = "the Task configuration fields are independent inputs; a struct would only rename them"
)]
pub(crate) async fn set_task_model_and_review_mode(
    tasks: &crate::lifecycle::Tasks,
    projects: &tokio::sync::RwLock<std::collections::HashMap<Uuid, crate::domain::project::Project>>,
    locks: &crate::lifecycle::TaskLifecycleLocks,
    storage: &crate::config::Storage,
    task_id: Uuid,
    model: Option<String>,
    review_mode: Option<crate::domain::task::ReviewMode>,
    reviewer_model: Option<Option<String>>,
) -> Result<Option<Task>, String> {
    let _lease = crate::commands::project::lease_active_task_in(locks, tasks, projects, task_id).await?;
    let amend = move |staged: &mut HashMap<Uuid, Task>| -> Result<(), String> {
        if let Some(task) = staged.get_mut(&task_id) {
            if let Some(m) = model.clone() {
                task.model = m;
            }
            if let Some(reviewer) = reviewer_model.clone() {
                task.reviewer_model = reviewer;
            }
            // An explicit request for Automatic is refused without a reviewer.
            // A request that names no mode leaves the stored configuration alone,
            // and clearing the reviewer of an Automatic Task is stored, as the
            // desktop stores it: its runs then stop in Human Review with the skip.
            if let Some(review_mode) = review_mode {
                task.review_mode = review_mode;
                crate::domain::task::check_automatic_has_reviewer(
                    task.review_mode,
                    task.reviewer_model.as_deref(),
                )?;
            }
        }
        Ok(())
    };
    crate::lifecycle::commit_task_checked(tasks, storage, task_id, &amend).await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskParams {
    pub task_id: String,
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub category: Option<TaskCategory>,
    pub priority: Option<TaskPriority>,
    pub complexity: Option<TaskComplexity>,
    pub impact: Option<TaskImpact>,
    pub security_severity: Option<SecuritySeverity>,
    pub model: Option<String>,
    /// The AI Reviewer model. Applied only when given; an empty value clears
    /// it, and then no automatic AI Review starts for the Task's next run.
    pub reviewer_model: Option<String>,
    /// The coding Worker for the Task. Applied only when given, so an edit
    /// that does not name it leaves the Task's provider as it was.
    pub provider: Option<CodingProvider>,
    /// How the Task's coding runs are reviewed. Applied only when given. A
    /// change affects only runs that have not started, because each run keeps
    /// the mode it started with.
    pub review_mode: Option<crate::domain::task::ReviewMode>,
    pub planning_mode: Option<bool>,
    /// The Task's dependencies, as Task ids. Applied only when given, in the
    /// same write as the other fields, so a refused dependency writes nothing
    /// else and a refused field writes no dependency.
    pub dependencies: Option<Vec<String>>,
}

/// The model an Edit stores, judged against the provider the staged Task has
/// after the write. An Edit that names a provider and no model re-judges the
/// stored model under that provider. `None` when it names neither.
fn edit_model(
    staged: &HashMap<Uuid, Task>,
    task_id: Uuid,
    named_provider: Option<CodingProvider>,
    named_model: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(current) = staged.get(&task_id) else {
        return Ok(None);
    };
    let provider = named_provider.unwrap_or(current.provider);
    let requested = match (named_model, named_provider.is_some()) {
        (Some(model), _) => model,
        (None, true) => current.model.as_str(),
        (None, false) => return Ok(None),
    };
    crate::domain::task::parse_worker_model(provider, requested).map(Some)
}

#[tauri::command]
pub async fn update_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    params: UpdateTaskParams,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&params.task_id).map_err(|e| e.to_string())?;
    // Refused before anything is written, so a bad reviewer leaves the Task as it was.
    let reviewer_model = params
        .reviewer_model
        .as_deref()
        .map(crate::domain::task::parse_reviewer_model)
        .transpose()?;
    let dependencies = params
        .dependencies
        .as_deref()
        .map(crate::domain::task_dependencies::parse_requested)
        .transpose()?;
    // Every edit takes the Task's lease and refuses a removed Project under it,
    // so no field can be written to a Task that is read-only by removal.
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    if let Some(requested) = &dependencies {
        // Checked against every Task first, so a Task of another Project is
        // named as such. The write checks the staged Tasks again.
        dependency_change(&*state.task.tasks.read().await, task_id, requested)?;
    }
    // The model is judged inside the staged write, against the provider the
    // Task has after it, so a provider change committed by another write is
    // seen rather than a value read before this call.
    let amend = move |staged: &mut HashMap<Uuid, Task>| -> Result<(), String> {
        let model = edit_model(staged, task_id, params.provider, params.model.as_deref())?;
        let mode_before = staged.get(&task_id).map(|t| t.review_mode);
        if let Some(requested) = &dependencies {
            if dependency_change(staged, task_id, requested)? {
                if let Some(task) = staged.get_mut(&task_id) {
                    task.dependencies = requested.clone();
                }
            }
        }
        if let Some(task) = staged.get_mut(&task_id) {
            if let Some(reviewer_model) = reviewer_model.clone() {
                task.reviewer_model = reviewer_model;
            }
            if let Some(t) = params.title.clone() {
                task.title = t;
            }
            if let Some(d) = params.description.clone() {
                task.description = d;
            }
            if let Some(c) = params.category.clone() {
                task.category = c;
            }
            if let Some(p) = params.priority.clone() {
                task.priority = p;
            }
            if let Some(c) = params.complexity.clone() {
                task.complexity = c;
            }
            if let Some(i) = params.impact.clone() {
                task.impact = i;
            }
            if let Some(s) = params.security_severity.clone() {
                task.security_severity = s;
            }
            if let Some(m) = model.clone() {
                task.model = m;
            }
            if let Some(provider) = params.provider {
                task.provider = provider;
            }
            if let Some(review_mode) = params.review_mode {
                task.review_mode = review_mode;
            }
            if let Some(p) = params.planning_mode {
                task.planning_mode = p;
            }
        }
        // An explicit Automatic request is judged even when it matches the
        // stored configuration, and so is a write that switches the mode to
        // Automatic. Clearing the reviewer of an Automatic Task is not judged:
        // its runs then stop in Human Review with the skip reason, as the
        // reviewer field documents. An unrelated edit still saves a legacy Task
        // with no reviewer.
        let explicit_automatic = params.review_mode == Some(crate::domain::task::ReviewMode::Automatic);
        if let Some(task) = staged.get(&task_id) {
            let switched = mode_before.is_some_and(|before| before != task.review_mode);
            if explicit_automatic || switched {
                crate::domain::task::check_automatic_has_reviewer(
                    task.review_mode,
                    task.reviewer_model.as_deref(),
                )?;
            }
        }
        Ok(())
    };
    crate::lifecycle::commit_task_checked(&state.task.tasks, &state.storage, task_id, &amend).await
}

#[tauri::command]
pub async fn delete_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<bool, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;

    // The whole policy -- take the lease, prove no agent owns the task, clean
    // the checkout up safely, and only then remove the record, persisting
    // before publishing -- lives in `lifecycle::delete`, which the daemon's IPC
    // handler calls too. A refusal is returned rather than logged past: the
    // task keeps its record, its `worktree_path`, its branch and its work, and
    // the user can put the checkout right and ask again.
    let deleted = crate::lifecycle::delete(terminalize_ctx(&state), task_id).await;
    // Also after a refusal that removed the record but not durably.
    let tasks = state.task.tasks.read().await;
    state.pr_applies.retain(|id| tasks.contains_key(&id));
    deleted.map_err(|refusal| refusal.to_string())
}

/// Refuse to finish a task in Human Review unless the caller says, explicitly,
/// that it is closing the task without merging it.
///
/// `Done` from Human Review is not delivery: no pull request is opened,
/// nothing reaches the default branch, and the task's checkout is removed,
/// leaving its work only on its branch. The board used to do that silently
/// for a drop onto the Done column. The frontend now asks first and passes
/// `close_without_merge: Some(true)` only after the person confirmed; this
/// check is what makes a path that forgot to ask fail instead of closing the
/// task anyway. The command-line client is not covered here: it goes through
/// `ipc::handlers`, where the move is typed out on purpose.
pub(crate) fn refuse_unconfirmed_close(
    old_status: &TaskStatus,
    close_without_merge: Option<bool>,
) -> Result<(), String> {
    if *old_status == TaskStatus::HumanReview && close_without_merge != Some(true) {
        return Err(CLOSE_WITHOUT_MERGE_REQUIRED.to_string());
    }
    Ok(())
}

/// Why [`refuse_unconfirmed_close`] refused.
pub const CLOSE_WITHOUT_MERGE_REQUIRED: &str =
    "Moving a task from Human Review to Done closes it without merging it: no pull request is \
     created and nothing is merged. SlashIt only does that after you confirm it, so the task was \
     left in Human Review.";

pub(crate) use crate::lifecycle::renumber_column;

/// Reorder a task within its column or when moving to a new column.
/// `new_position` is the target position index in the destination column.
///
/// Dragging a card onto `Done` is the same lifecycle decision as calling
/// [`update_task_status`] with `Done`, and reaches the same
/// [`crate::lifecycle::terminalize_leased`], so the two cannot diverge: the
/// worktree is removed first, and the card only lands in the column if that
/// succeeded. The new column positions are computed inside that operation's
/// final write rather than before the removal, so they describe the board as it
/// is when they are saved.
///
/// The lease is taken before anything is read, and the transition is classified
/// exactly once from that one reading. Deciding first and locking afterwards
/// looks equivalent and is not: the status a pre-lease read returns is the
/// status the task had before whatever was holding the lease finished with it,
/// so a drag classified as an ordinary move could become a move into `Done` by
/// the time it was applied -- and would then write `Done` itself, with no
/// cleanup, which is the one thing this design exists to make impossible.
///
/// Dropping a card from Human Review onto `Done` needs `close_without_merge`,
/// as [`update_task_status`] does.
///
/// `expected_status` is the column the caller saw the task in. When given and
/// the task is no longer there, nothing is changed and the answer is the task
/// as it now is, so a caller can tell a refusal from success by the returned
/// status. Enqueuing from the UI (Start, Retry, "Add to Queue") always passes
/// it: without it, a request from a view that is behind -- the task already
/// started by the scheduler -- would end the running agent and queue the task
/// again. Every other caller (a drag, the card menu's "Move to", closing
/// without merging) passes `None` and keeps its existing behavior.
#[tauri::command]
pub async fn reorder_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    new_status: Option<TaskStatus>,
    new_position: i32,
    close_without_merge: Option<bool>,
    expected_status: Option<TaskStatus>,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;

    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;

    let Some((project_id, old_status, unfinished_integration, unfinished_recovery, queue_refusal)) = ({
        let tasks = state.task.tasks.read().await;
        tasks.get(&task_id).map(|t| {
            (
                t.project_id,
                t.status.clone(),
                t.integration_unfinished_refusal(),
                t.candidate_recovery_refusal(),
                t.queue_entry_refusal(),
            )
        })
    }) else {
        return Ok(None);
    };
    // A stale request: the caller acted on a column the task has since left
    // (a drawer still showing Backlog after the scheduler started the task).
    // Refused before anything else, under the lease, so no owner is ended, no
    // status written and no execution state reset -- and answered with the
    // task as it is, which the caller shows instead of what it expected.
    if expected_status.as_ref().is_some_and(|expected| *expected != old_status) {
        return Ok(state.task.tasks.read().await.get(&task_id).cloned());
    }

    let target_status = new_status.unwrap_or_else(|| old_status.clone());

    // Same as `update_task_status`: a card leaves its column only once a
    // pending local integration is resolved. Moving it inside its own column
    // changes no status and stays allowed.
    if old_status != target_status {
        if let Some(refusal) = unfinished_integration {
            return Err(refusal);
        }
    }

    // Same as `update_task_status`: an unfinished candidate recovery keeps the
    // card in Human Review, where it is applied or rolled back.
    if old_status == TaskStatus::HumanReview && target_status != TaskStatus::HumanReview {
        if let Some(refusal) = unfinished_recovery {
            return Err(refusal);
        }
    }

    // A card entering Queue by any gesture is refused for the same reasons as
    // every other queue entry (`Task::queue_entry_refusal`), so a drag cannot
    // queue what Add to Queue refuses. The drop position is still the card's.
    if target_status == TaskStatus::Queue && old_status != TaskStatus::Queue {
        if let Some(refusal) = queue_refusal {
            return Err(refusal);
        }
        // A removed Project's Tasks do not enter Queue. The lease held above
        // keeps removal from landing between this check and the write.
        if crate::lifecycle::project_is_removed(&state.project.projects, project_id).await {
            return Err(crate::domain::project::PROJECT_REMOVED_REFUSAL.to_string());
        }
    }

    refuse_reopen_move(&state, task_id, &target_status).await?;

    // Same as `update_task_status`: refused before anything is ended or
    // written while new work is paused for disk space.
    state.start_guard.check_move(&old_status, &target_status).await?;

    let effect = if old_status == target_status {
        StatusTransitionEffect::None
    } else {
        classify_status_transition(&old_status, &target_status)
    };

    if effect == StatusTransitionEffect::CleanUpWorktree {
        refuse_unconfirmed_close(&old_status, close_without_merge)?;
        if let Some(refusal) = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .and_then(Task::done_move_refusal)
        {
            return Err(refusal);
        }
        let moves = old_status != target_status;
        let column = target_status.clone();
        let reposition = move |staged: &mut HashMap<Uuid, Task>| {
            renumber_column(staged, project_id, task_id, &column, new_position);
        };
        let mut request = crate::lifecycle::TerminalizeRequest::new(target_status);
        request.on_success = Some(&reposition);

        return match crate::lifecycle::terminalize_leased(
            terminalize_ctx(&state),
            task_id,
            crate::lifecycle::Origin::User,
            request,
        )
        .await
        {
            // Read back rather than used directly, because the caller wants
            // the whole committed record and the position it landed at, which
            // is the one the board and the file now agree on.
            Ok(_) => {
                if moves {
                    crate::lifecycle::supersede_pending_stop(executor_of(&state), task_id);
                }
                Ok(state.task.tasks.read().await.get(&task_id).cloned())
            }
            Err(crate::lifecycle::TerminalizeRefusal::TaskNotFound) => Ok(None),
            Err(refusal) => Err(refusal.to_string()),
        };
    }

    let status_changed = old_status != target_status;

    // Same rule as `update_task_status`: a move that actually leaves the
    // task's current lifecycle column must end whatever owns it first.
    // Reordering within the same column (`status_changed == false`) is
    // deliberately exempt -- see this function's own doc -- so dragging a
    // running task's card to a new position inside its own column never
    // touches the agent working on it.
    if status_changed {
        let running = state
            .executor
            .get()
            .map(|e| e.as_ref() as &dyn crate::lifecycle::ExecutionOwnership);
        crate::lifecycle::end_active_ownership(running, task_id).await?;
        // Ending the owner can record a refusal of its own: a Worker stopped
        // mid-run is left in recovery. The entry is checked again under the
        // lease, before anything is written.
        let recorded = state
            .task
            .tasks
            .read()
            .await
            .get(&task_id)
            .and_then(|t| {
                crate::lifecycle::queue_move_refusal(t, &target_status)
                    .or_else(|| t.reopen_move_record_refusal(&target_status))
            });
        if let Some(refusal) = recorded {
            return Err(refusal);
        }
    }

    // Queue -> In Progress is a promotion, so it takes an admission permit
    // before its write, the same as the scheduler's own promotion. Dropping
    // the card in In Progress is refused when no run slot is free.
    if old_status == TaskStatus::Queue && target_status == TaskStatus::InProgress {
        let executor = state
            .executor
            .get()
            .ok_or_else(|| crate::commands::queue::NO_EXECUTOR_PROMOTION.to_string())?;
        let place = move |staged: &mut HashMap<Uuid, Task>, promoted_id: Uuid| {
            if let Some(task) = staged.get_mut(&promoted_id) {
                task.record_move(&TaskStatus::Queue);
            }
            renumber_column(staged, project_id, promoted_id, &TaskStatus::InProgress, new_position);
        };
        return match executor
            .promote_queued(PromotionChoice::Exact(task_id), place)
            .await?
        {
            PromotionOutcome::Promoted(task) => {
                crate::lifecycle::supersede_pending_stop(executor_of(&state), task_id);
                Ok(Some(*task))
            }
            refused => Err(executor.queued_promotion_refusal(Some(task_id), &refused).await),
        };
    }

    let amend = move |staged: &mut HashMap<Uuid, Task>| {
        if effect != StatusTransitionEffect::None || status_changed {
            if let Some(task) = staged.get_mut(&task_id) {
                let from = task.status.clone();
                task.status = target_status.clone();
                task.record_move(&from);
                if effect == StatusTransitionEffect::ResetExecutionState {
                    // Worktree and branch preserved; see `StatusTransitionEffect`.
                    task.reset_execution_state();
                }
            }
        }

        renumber_column(staged, project_id, task_id, &target_status, new_position);
    };

    let committed = crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_id, &amend).await?;
    if status_changed && committed.is_some() {
        crate::lifecycle::supersede_pending_stop(executor_of(&state), task_id);
    }
    Ok(committed)
}

#[tauri::command]
pub async fn add_external_ref(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    external_ref: ExternalRef,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    add_external_ref_serialized(&state.task.tasks, &state.storage, task_id, external_ref).await
}

/// The write behind [`add_external_ref`].
pub(crate) async fn add_external_ref_serialized(
    tasks: &crate::lifecycle::Tasks,
    storage: &crate::config::Storage,
    task_id: Uuid,
    external_ref: ExternalRef,
) -> Result<Option<Task>, String> {
    // The duplicate check runs under the write, so two references to one Issue
    // cannot both be added. The refusals are checked here, not in the caller:
    // a refused reference persists nothing.
    let refusal = std::sync::Mutex::new(None::<String>);
    let revise = |staged: &mut HashMap<Uuid, Task>| {
        let Some(task) = staged.get_mut(&task_id) else {
            return false;
        };
        let duplicate =
            crate::domain::github_issue_link::duplicate_issue_refusal(task, &external_ref);
        if let Some(recovery) = task.worker_recovery_refusal().or(duplicate) {
            *refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(recovery);
            return false;
        }
        task.external_refs.push(external_ref.clone());
        true
    };
    let changed =
        crate::lifecycle::record_classified_if_changed(tasks, storage, task_id, &revise).await;
    #[cfg(test)]
    crate::lifecycle::after_write_seam();
    if let Some(refusal) = refusal.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(refusal);
    }
    match changed {
        Ok(_) => Ok(tasks.read().await.get(&task_id).cloned()),
        Err(crate::lifecycle::RecordFailure::TaskAbsent(_)) => Ok(None),
        Err(crate::lifecycle::RecordFailure::Write(error)) => Err(error.to_string()),
    }
}

#[tauri::command]
pub async fn remove_external_ref(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    ref_index: usize,
    expected: ExternalRef,
) -> Result<Option<Task>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let _lease = crate::commands::project::lease_active_task(&state, task_id).await?;
    remove_external_ref_chosen_locked(&state.task.tasks, &state.storage, task_id, ref_index, &expected).await
}

/// [`remove_external_ref_serialized`] for a caller that names the reference it
/// chose. The reference at `ref_index` must still be `expected` under the
/// write, so the caller removes what it saw and nothing that moved into that
/// position since. Otherwise nothing is removed and the caller is told to ask
/// again. Two references to one Issue or pull request are the same link when
/// their URLs are; their recorded state is not identity.
#[cfg(test)]
pub(crate) async fn remove_external_ref_chosen_serialized(
    tasks: &crate::lifecycle::Tasks,
    storage: &crate::config::Storage,
    locks: &crate::lifecycle::TaskLifecycleLocks,
    task_id: Uuid,
    ref_index: usize,
    expected: &ExternalRef,
) -> Result<Option<Task>, String> {
    let guards_lifecycle = matches!(expected, ExternalRef::GithubPr { .. });
    let _lease = if guards_lifecycle { Some(locks.acquire(task_id).await?) } else { None };
    remove_external_ref_chosen_locked(tasks, storage, task_id, ref_index, expected).await
}

/// The write of [`remove_external_ref_chosen_serialized`], for a caller that
/// already holds the Task's lease (see `lease_active_task`).
pub(crate) async fn remove_external_ref_chosen_locked(
    tasks: &crate::lifecycle::Tasks,
    storage: &crate::config::Storage,
    task_id: Uuid,
    ref_index: usize,
    expected: &ExternalRef,
) -> Result<Option<Task>, String> {
    let same_link = |a: &ExternalRef, b: &ExternalRef| match (a, b) {
        // Identical stored text names the same record even when it does not
        // parse as a GitHub pull request; removal must be able to find it.
        (ExternalRef::GithubPr { url: a, .. }, ExternalRef::GithubPr { url: b, .. }) => {
            a == b || crate::commands::pr::same_pull_request(a, b)
        }
        (ExternalRef::GithubIssue { url: a, .. }, ExternalRef::GithubIssue { url: b, .. }) => {
            a == b
        }
        _ => a == b,
    };
    let moved = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let revise = {
        let moved = moved.clone();
        let expected = expected.clone();
        move |staged: &mut HashMap<Uuid, Task>| {
            let Some(task) = staged.get_mut(&task_id) else {
                return false;
            };
            if !task.external_refs.get(ref_index).is_some_and(|now| same_link(&expected, now)) {
                moved.store(true, std::sync::atomic::Ordering::SeqCst);
                return false;
            }
            let removed = task.external_refs.remove(ref_index);
            // Unlinking the pull request unlinks the delivery that names it,
            // in the same write: a `pr_url` left behind would keep naming a
            // pull request the task no longer links, and a refresh would go
            // on acting on it. A different `pr_url` is another link and
            // stays.
            if let ExternalRef::GithubPr { url, .. } = &removed {
                if task
                    .pr_url
                    .as_deref()
                    .is_some_and(|linked| linked == url || crate::commands::pr::same_pull_request(linked, url))
                {
                    task.pr_url = None;
                }
            }
            // The same goes for the legacy `github_issue_url`: left behind, the
            // next load migrates it back into the reference just removed.
            if let ExternalRef::GithubIssue { repo, number, .. } = &removed {
                if task
                    .github_issue_url
                    .as_deref()
                    .is_some_and(|legacy| legacy_names_issue(legacy, repo, *number))
                {
                    task.github_issue_url = None;
                }
            }
            true
        }
    };
    let written =
        crate::lifecycle::record_classified_if_changed(tasks, storage, task_id, &revise).await;
    #[cfg(test)]
    crate::lifecycle::after_write_seam();
    match written {
        Ok(_) if moved.load(std::sync::atomic::Ordering::SeqCst) => Err(
            "the task's references changed while this was waiting; nothing was removed, so this can be asked for again"
                .to_string(),
        ),
        Ok(_) => Ok(tasks.read().await.get(&task_id).cloned()),
        Err(crate::lifecycle::RecordFailure::TaskAbsent(_)) => Ok(None),
        Err(crate::lifecycle::RecordFailure::Write(error)) => Err(error.to_string()),
    }
}

/// Whether a legacy `github_issue_url` names this Issue, read the way the
/// load-time migration reads it: that reading is what would recreate the
/// reference.
fn legacy_names_issue(legacy: &str, repo: &str, number: u32) -> bool {
    matches!(
        crate::config::parse_github_url(legacy, false),
        Some(ExternalRef::GithubIssue { repo: r, number: n, .. })
            if n == number && r.eq_ignore_ascii_case(repo)
    )
}

/// Remove the external reference at `ref_index`, serialized against the
/// task's lifecycle transitions when the reference is a GitHub pull request.
///
/// A merged pull request completes the task that links it (see
/// `TaskExecutor::complete_merged_task`), and it decides that under the
/// task's lifecycle lease from a reading taken before the lease was held.
/// Removing the reference is the one way to take that justification away, so
/// it takes the same lease for the whole read-modify-persist-publish: either
/// the completion finished first and the removal then sees the finished task,
/// or the removal did and the completion finds no reference and does nothing.
/// Any other reference (an issue, a ticket) has no lifecycle consequence and
/// does not wait behind a transition that may be running `git`.
///
/// Removing a pull request reference also clears the `pr_url` that names it,
/// in the same write, so a delivery link left behind cannot keep authorizing
/// a refresh of a pull request the task no longer links (see
/// `Task::authoritative_pr_url`).
///
/// The index is only meaningful against the list it was chosen from, so the
/// reference at `ref_index` is read before the lease is awaited (never holding
/// the task map across the wait) and compared again under the write. If
/// another removal moved a different reference into that position meanwhile,
/// nothing is removed and the caller is told to ask again, rather than
/// removing, or clearing the `pr_url` of, a reference nobody chose. Two pull
/// request references are the same link when their URLs are; their recorded
/// state changes under a poll and is not identity.
/// Test-only: production removals name the reference they chose (see
/// [`remove_external_ref_chosen_serialized`]).
#[cfg(test)]
pub(crate) async fn remove_external_ref_serialized(
    tasks: &crate::lifecycle::Tasks,
    storage: &crate::config::Storage,
    locks: &crate::lifecycle::TaskLifecycleLocks,
    task_id: Uuid,
    ref_index: usize,
) -> Result<Option<Task>, String> {
    let chosen = {
        let tasks = tasks.read().await;
        let Some(task) = tasks.get(&task_id) else {
            return Ok(None);
        };
        task.external_refs.get(ref_index).cloned()
    };
    match chosen {
        Some(chosen) => {
            remove_external_ref_chosen_serialized(tasks, storage, locks, task_id, ref_index, &chosen)
                .await
        }
        // Nothing is at that index, so there is nothing to remove.
        None => Ok(tasks.read().await.get(&task_id).cloned()),
    }
}

/// Core update_task_status logic extracted for testability.
///
/// Applies status transition rules without Tauri state, worktree removal, or
/// persistence. Classification is delegated to [`classify_status_transition`]
/// — the same function `update_task_status`/`reorder_task` use — so this
/// helper cannot drift into teaching a different contract than production.
///
/// Deliberately does **not** clear `worktree_path`: production only clears it
/// in the same durable write [`crate::lifecycle::terminalize`] makes once the
/// removal has actually succeeded, and this helper runs no removal. Clearing it
/// here would model a cleanup that never happened, exactly the bug the
/// worktree-lifecycle work closed.
#[cfg(test)]
pub fn update_task_status_logic(
    tasks: &mut HashMap<Uuid, Task>,
    task_id: Uuid,
    status: TaskStatus,
) -> Option<Task> {
    if let Some(task) = tasks.get_mut(&task_id) {
        let old_status = task.status.clone();
        task.status = status.clone();
        task.updated_at = chrono::Utc::now();

        if let StatusTransitionEffect::ResetExecutionState = classify_status_transition(&old_status, &status) {
            task.reset_execution_state();
        }

        Some(task.clone())
    } else {
        None
    }
}

/// Core add_external_ref logic extracted for testability
#[cfg(test)]
pub fn add_external_ref_logic(
    tasks: &mut HashMap<Uuid, Task>,
    task_id: Uuid,
    external_ref: ExternalRef,
) -> Option<Task> {
    if let Some(task) = tasks.get_mut(&task_id) {
        task.external_refs.push(external_ref);
        task.updated_at = chrono::Utc::now();
        Some(task.clone())
    } else {
        None
    }
}

/// Core remove_external_ref logic extracted for testability
#[cfg(test)]
pub fn remove_external_ref_logic(
    tasks: &mut HashMap<Uuid, Task>,
    task_id: Uuid,
    ref_index: usize,
) -> Option<Task> {
    if let Some(task) = tasks.get_mut(&task_id) {
        if ref_index < task.external_refs.len() {
            task.external_refs.remove(ref_index);
        }
        task.updated_at = chrono::Utc::now();
        Some(task.clone())
    } else {
        None
    }
}


/// Core reorder logic extracted for testability.
///
/// Delegates the position arithmetic to the production [`renumber_column`] and
/// the transition decision to the production [`classify_status_transition`], so
/// the tests below exercise the code the commands run rather than a copy of it.
/// What it deliberately does not do is any worktree removal: a `Done`
/// transition in the real `reorder_task` goes through
/// [`crate::lifecycle::terminalize`], which needs a repository and a
/// filesystem, so the cases covered here are the column arithmetic and the
/// execution-state reset.
#[cfg(test)]
pub fn reorder_task_logic(
    tasks: &mut HashMap<Uuid, Task>,
    task_id: Uuid,
    new_status: Option<TaskStatus>,
    new_position: i32,
) -> Option<Task> {
    let (project_id, old_status, target_status) = {
        let task = tasks.get(&task_id)?;
        let target = new_status.unwrap_or_else(|| task.status.clone());
        (task.project_id, task.status.clone(), target)
    };

    if old_status != target_status {
        if let Some(task) = tasks.get_mut(&task_id) {
            task.status = target_status.clone();
            if let StatusTransitionEffect::ResetExecutionState =
                classify_status_transition(&old_status, &target_status)
            {
                task.reset_execution_state();
            }
        }
    }

    renumber_column(tasks, project_id, task_id, &target_status, new_position);

    tasks.get(&task_id).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{create_test_task_full, Uuid};
    use crate::domain::TaskStatus;

    /// Helper to create a HashMap of tasks for testing
    fn create_test_tasks_map(tasks: Vec<Task>) -> HashMap<Uuid, Task> {
        tasks.into_iter().map(|t| (t.id, t)).collect()
    }
    /// Every status the board has today, so the exhaustive cases below stay
    /// exhaustive when a new one is added.
    const ALL_STATUSES: [TaskStatus; 8] = [
        TaskStatus::Backlog, TaskStatus::Queue, TaskStatus::InProgress, TaskStatus::AiReview,
        TaskStatus::HumanReview, TaskStatus::Done, TaskStatus::PrCreated, TaskStatus::Error,
    ];

    /// A task that failed a run: it carries the error the run reported, and
    /// still points at the worktree and branch that run produced.
    fn failed_task_with_worktree(project_id: Uuid) -> Task {
        let mut task = create_test_task_full("Failed task", project_id, TaskStatus::Error, 0);
        task.phase = TaskPhase::Failed;
        task.phase_progress = 40;
        task.overall_progress = 30;
        task.error_message = Some("the agent reported a failure".to_string());
        task.worktree_path = Some("/tmp/wt/task-abcd1234".to_string());
        task.branch_name = Some("task-abcd1234".to_string());
        task
    }

    #[test]
    fn requeuing_a_failed_task_resets_execution_state_but_keeps_its_work() {
        // The decided retry path: the user drags the card out of Error into
        // Queue, the queue promotes it, and the next execution reattaches to
        // the branch that is still there. Destroying the worktree here would
        // throw away everything the failed attempt had already done, and --
        // because the removal is asynchronous while the task is immediately
        // eligible to run again -- could just as easily destroy what the
        // *retry* produces at that same path.
        assert_eq!(
            classify_status_transition(&TaskStatus::Error, &TaskStatus::Queue),
            StatusTransitionEffect::ResetExecutionState,
            "retrying through Queue must not select worktree cleanup"
        );

        let project_id = Uuid::new_v4();
        let task = failed_task_with_worktree(project_id);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        let updated = update_task_status_logic(&mut tasks, task_id, TaskStatus::Queue)
            .expect("the task exists");

        assert_eq!(updated.status, TaskStatus::Queue);
        assert_eq!(updated.phase, TaskPhase::Idle, "phase must reset so the poller picks it up");
        assert_eq!(updated.phase_progress, 0);
        assert_eq!(updated.overall_progress, 0);
        assert_eq!(updated.error_message, None, "the previous failure must not linger");
        assert_eq!(
            updated.worktree_path.as_deref(),
            Some("/tmp/wt/task-abcd1234"),
            "the retry continues in the existing worktree"
        );
        assert_eq!(
            updated.branch_name.as_deref(),
            Some("task-abcd1234"),
            "the retry reattaches to the existing branch"
        );
    }

    #[test]
    fn reordering_a_failed_task_into_queue_resets_execution_state_but_keeps_its_work() {
        // The drawer's Retry and a card dragged out of Error both reach the
        // backend as `reorder_task`, not `update_task_status`. They must reset
        // the same execution state and keep the same work.
        let project_id = Uuid::new_v4();
        let task = failed_task_with_worktree(project_id);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        let reordered = reorder_task_logic(&mut tasks, task_id, Some(TaskStatus::Queue), 0)
            .expect("the task exists");

        assert_eq!(reordered.status, TaskStatus::Queue);
        assert_eq!(reordered.phase, TaskPhase::Idle, "phase must reset so the poller picks it up");
        assert_eq!(reordered.phase_progress, 0);
        assert_eq!(reordered.overall_progress, 0);
        assert_eq!(reordered.error_message, None, "the previous failure must not linger");
        assert_eq!(
            reordered.worktree_path.as_deref(),
            Some("/tmp/wt/task-abcd1234"),
            "the retry continues in the existing worktree"
        );
        assert_eq!(
            reordered.branch_name.as_deref(),
            Some("task-abcd1234"),
            "the retry reattaches to the existing branch"
        );
    }

    #[test]
    fn retrying_straight_into_progress_preserves_the_worktree_too() {
        // Error -> InProgress skips the Queue column but means the same thing.
        // A caller taking the shortcut must not get a different, destructive
        // lifecycle than one going through Queue.
        assert_eq!(
            classify_status_transition(&TaskStatus::Error, &TaskStatus::InProgress),
            StatusTransitionEffect::ResetExecutionState,
        );

        let project_id = Uuid::new_v4();
        let task = failed_task_with_worktree(project_id);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        let updated = update_task_status_logic(&mut tasks, task_id, TaskStatus::InProgress)
            .expect("the task exists");

        assert_eq!(updated.phase, TaskPhase::Idle);
        assert_eq!(updated.overall_progress, 0);
        assert_eq!(updated.error_message, None);
        assert_eq!(updated.worktree_path.as_deref(), Some("/tmp/wt/task-abcd1234"));
        assert_eq!(updated.branch_name.as_deref(), Some("task-abcd1234"));
    }

    #[test]
    fn moving_a_task_back_into_the_workflow_never_destroys_its_worktree() {
        // Backlog, Queue and InProgress are places work continues from, not
        // places it is abandoned. Preserving the worktree is the safe default;
        // discarding one is a separate explicit action.
        for old in &ALL_STATUSES {
            for new in [TaskStatus::Backlog, TaskStatus::Queue, TaskStatus::InProgress] {
                assert_eq!(
                    classify_status_transition(old, &new),
                    StatusTransitionEffect::ResetExecutionState,
                    "{old:?} -> {new:?} must reset execution state without cleaning up"
                );
            }
        }
    }

    #[test]
    fn finishing_a_task_still_cleans_up_its_worktree() {
        // The fix must not disable terminal cleanup. Done is the point where
        // the product genuinely no longer needs the directory.
        for old in &ALL_STATUSES {
            assert_eq!(
                classify_status_transition(old, &TaskStatus::Done),
                StatusTransitionEffect::CleanUpWorktree,
                "{old:?} -> Done must still clean up"
            );
        }
    }

    #[test]
    fn abandoning_a_failed_task_as_done_cleans_up_instead_of_resetting() {
        // The one transition that satisfies both conditions: old_status is
        // Error *and* new_status is Done. It must resolve to the terminal
        // meaning -- a task deliberately called finished releases its
        // worktree -- rather than being captured by the reset path and
        // silently keeping a directory nothing will ever look at again.
        assert_eq!(
            classify_status_transition(&TaskStatus::Error, &TaskStatus::Done),
            StatusTransitionEffect::CleanUpWorktree,
            "Error -> Done is terminal, not a retry"
        );
    }

    #[test]
    fn every_transition_cleans_up_exactly_when_it_reaches_done() {
        // Exhaustive: cleanup is selected if and only if the task is becoming
        // Done. No other transition may reach `crate::lifecycle::terminalize`,
        // and each pair yields exactly one effect, so no call site can start
        // two cleanups by matching two overlapping conditions.
        for old in &ALL_STATUSES {
            for new in &ALL_STATUSES {
                let effect = classify_status_transition(old, new);
                assert_eq!(
                    effect == StatusTransitionEffect::CleanUpWorktree,
                    *new == TaskStatus::Done,
                    "{old:?} -> {new:?} disagrees with 'cleanup happens only on Done'"
                );
                if effect == StatusTransitionEffect::None {
                    assert!(
                        *old != TaskStatus::Error
                            && !matches!(
                                new,
                                TaskStatus::Backlog | TaskStatus::Queue | TaskStatus::InProgress
                            ),
                        "{old:?} -> {new:?} classified None but should reset execution state"
                    );
                }
            }
        }
    }

    #[test]
    fn dragging_a_card_and_updating_its_status_agree_on_lifecycle() {
        // Two entry points, one classifier. A retry started by dropping a card
        // into Queue must leave the task in exactly the state the direct
        // command leaves it in -- including still holding its worktree.
        //
        // Restricted to transitions that actually change the status. Only
        // `reorder_task` guards on `old != target`, so re-setting a task to
        // the status it already has resets execution state through one entry
        // point and not the other. That predates this fix, is not part of any
        // retry path, and is left alone here rather than silently widened
        // into.
        for new in ALL_STATUSES.iter().filter(|s| **s != TaskStatus::Error) {
            let project_id = Uuid::new_v4();
            let task = failed_task_with_worktree(project_id);
            let task_id = task.id;

            let mut by_command = create_test_tasks_map(vec![task.clone()]);
            let mut by_drag = create_test_tasks_map(vec![task]);

            let commanded = update_task_status_logic(&mut by_command, task_id, new.clone())
                .expect("the task exists");
            let dragged = reorder_task_logic(&mut by_drag, task_id, Some(new.clone()), 0)
                .expect("the task exists");

            assert_eq!(commanded.status, dragged.status, "status differs for -> {new:?}");
            assert_eq!(commanded.phase, dragged.phase, "phase differs for -> {new:?}");
            assert_eq!(
                commanded.phase_progress, dragged.phase_progress,
                "phase_progress differs for -> {new:?}"
            );
            assert_eq!(
                commanded.overall_progress, dragged.overall_progress,
                "overall_progress differs for -> {new:?}"
            );
            assert_eq!(
                commanded.error_message, dragged.error_message,
                "error_message differs for -> {new:?}"
            );
            assert_eq!(
                commanded.worktree_path, dragged.worktree_path,
                "worktree_path differs for -> {new:?}"
            );
            assert_eq!(
                commanded.branch_name, dragged.branch_name,
                "branch_name differs for -> {new:?}"
            );
        }
    }

    #[test]
    fn test_reorder_within_same_column_move_down() {
        // Setup: 3 tasks in Backlog at positions 0, 1, 2
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        let task3 = create_test_task_full("Task 3", project_id, TaskStatus::Backlog, 2);
        
        let task1_id = task1.id;
        let task2_id = task2.id;
        let task3_id = task3.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2, task3]);
        
        // Move task1 from position 0 to position 2 (end)
        let result = reorder_task_logic(&mut tasks, task1_id, None, 2);
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        assert_eq!(updated_task.position, 2);
        assert_eq!(updated_task.status, TaskStatus::Backlog);
        
        // Verify other tasks shifted up
        assert_eq!(tasks.get(&task2_id).unwrap().position, 0);
        assert_eq!(tasks.get(&task3_id).unwrap().position, 1);
    }

    #[test]
    fn test_reorder_within_same_column_move_up() {
        // Setup: 3 tasks in Backlog at positions 0, 1, 2
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        let task3 = create_test_task_full("Task 3", project_id, TaskStatus::Backlog, 2);
        
        let task1_id = task1.id;
        let task2_id = task2.id;
        let task3_id = task3.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2, task3]);
        
        // Move task3 from position 2 to position 0 (start)
        let result = reorder_task_logic(&mut tasks, task3_id, None, 0);
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        assert_eq!(updated_task.position, 0);
        
        // Verify other tasks shifted down
        assert_eq!(tasks.get(&task1_id).unwrap().position, 1);
        assert_eq!(tasks.get(&task2_id).unwrap().position, 2);
    }

    #[test]
    fn test_reorder_to_different_column() {
        // Setup: 2 tasks in Backlog, 1 task in InProgress
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        let task3 = create_test_task_full("Task 3", project_id, TaskStatus::InProgress, 0);
        
        let task1_id = task1.id;
        let task2_id = task2.id;
        let task3_id = task3.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2, task3]);
        
        // Move task1 from Backlog to InProgress at position 0 (before task3)
        let result = reorder_task_logic(
            &mut tasks,
            task1_id,
            Some(TaskStatus::InProgress),
            0,
        );
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        assert_eq!(updated_task.status, TaskStatus::InProgress);
        assert_eq!(updated_task.position, 0);
        
        // task3 should have shifted to position 1
        assert_eq!(tasks.get(&task3_id).unwrap().position, 1);
        
        // task2 should remain at position 0 in Backlog (now only task in that column)
        // Actually, task2 stays in Backlog but since we don't reorder it, its position stays 1
        // But it's the only one left in Backlog, so logically it would be "first"
        assert_eq!(tasks.get(&task2_id).unwrap().status, TaskStatus::Backlog);
    }

    #[test]
    fn test_reorder_clamps_position_to_valid_range() {
        // Setup: 2 tasks in Backlog
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        
        let task1_id = task1.id;
        let task2_id = task2.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2]);
        
        // Try to move task1 to position 100 (way beyond valid range)
        let result = reorder_task_logic(&mut tasks, task1_id, None, 100);
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        // Should be clamped to position 1 (max valid position with 2 tasks)
        assert_eq!(updated_task.position, 1);
        
        // task2 should be at position 0
        assert_eq!(tasks.get(&task2_id).unwrap().position, 0);
    }

    #[test]
    fn test_reorder_clamps_negative_position_to_zero() {
        // Setup: 2 tasks in Backlog
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        
        let task2_id = task2.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2]);
        
        // Try to move task2 to position -5 (negative)
        let result = reorder_task_logic(&mut tasks, task2_id, None, -5);
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        // Should be clamped to position 0
        assert_eq!(updated_task.position, 0);
    }

    #[test]
    fn test_reorder_nonexistent_task_returns_none() {
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        
        let mut tasks = create_test_tasks_map(vec![task1]);
        
        // Try to reorder a task that doesn't exist
        let fake_id = Uuid::new_v4();
        let result = reorder_task_logic(&mut tasks, fake_id, None, 0);
        
        assert!(result.is_none());
    }

    #[test]
    fn test_reorder_to_empty_column() {
        // Setup: 2 tasks in Backlog, no tasks in InProgress
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        
        let task1_id = task1.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2]);
        
        // Move task1 to InProgress (empty column)
        let result = reorder_task_logic(
            &mut tasks,
            task1_id,
            Some(TaskStatus::InProgress),
            0,
        );
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        assert_eq!(updated_task.status, TaskStatus::InProgress);
        assert_eq!(updated_task.position, 0);
    }

    #[test]
    fn test_reorder_preserves_task_data() {
        // Ensure reordering doesn't corrupt other task fields
        let project_id = Uuid::new_v4();
        let mut task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        task1.description = Some("Important description".to_string());
        task1.priority = crate::domain::TaskPriority::High;
        
        let original_id = task1.id;
        let original_title = task1.title.clone();
        let original_description = task1.description.clone();
        
        let mut tasks = create_test_tasks_map(vec![task1]);
        
        // Move to a different column
        let result = reorder_task_logic(
            &mut tasks,
            original_id,
            Some(TaskStatus::InProgress),
            0,
        );
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        
        // Verify other fields are preserved
        assert_eq!(updated_task.id, original_id);
        assert_eq!(updated_task.title, original_title);
        assert_eq!(updated_task.description, original_description);
        assert_eq!(updated_task.priority, crate::domain::TaskPriority::High);
    }

    #[test]
    fn test_reorder_multiple_tasks_same_column() {
        // Setup: 5 tasks in Backlog
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task2 = create_test_task_full("Task 2", project_id, TaskStatus::Backlog, 1);
        let task3 = create_test_task_full("Task 3", project_id, TaskStatus::Backlog, 2);
        let task4 = create_test_task_full("Task 4", project_id, TaskStatus::Backlog, 3);
        let task5 = create_test_task_full("Task 5", project_id, TaskStatus::Backlog, 4);
        
        let task1_id = task1.id;
        let task2_id = task2.id;
        let task3_id = task3.id;
        let task4_id = task4.id;
        let task5_id = task5.id;
        
        let mut tasks = create_test_tasks_map(vec![task1, task2, task3, task4, task5]);
        
        // Move task5 (position 4) to position 1
        let result = reorder_task_logic(&mut tasks, task5_id, None, 1);
        
        assert!(result.is_some());
        let updated_task = result.unwrap();
        assert_eq!(updated_task.position, 1);
        
        // Expected order: task1(0), task5(1), task2(2), task3(3), task4(4)
        assert_eq!(tasks.get(&task1_id).unwrap().position, 0);
        assert_eq!(tasks.get(&task5_id).unwrap().position, 1);
        assert_eq!(tasks.get(&task2_id).unwrap().position, 2);
        assert_eq!(tasks.get(&task3_id).unwrap().position, 3);
        assert_eq!(tasks.get(&task4_id).unwrap().position, 4);
    }

    #[test]
    fn test_reorder_different_projects_isolated() {
        // Ensure tasks from different projects don't affect each other
        let project_a = Uuid::new_v4();
        let project_b = Uuid::new_v4();
        
        let task_a1 = create_test_task_full("Task A1", project_a, TaskStatus::Backlog, 0);
        let task_a2 = create_test_task_full("Task A2", project_a, TaskStatus::Backlog, 1);
        let task_b1 = create_test_task_full("Task B1", project_b, TaskStatus::Backlog, 0);
        let task_b2 = create_test_task_full("Task B2", project_b, TaskStatus::Backlog, 1);
        
        let task_a1_id = task_a1.id;
        let task_b1_id = task_b1.id;
        let task_b2_id = task_b2.id;
        
        let mut tasks = create_test_tasks_map(vec![task_a1, task_a2, task_b1, task_b2]);
        
        // Move task_a1 to position 1 in project A
        let result = reorder_task_logic(&mut tasks, task_a1_id, None, 1);
        
        assert!(result.is_some());
        
        // Project B tasks should be unaffected
        assert_eq!(tasks.get(&task_b1_id).unwrap().position, 0);
        assert_eq!(tasks.get(&task_b2_id).unwrap().position, 1);
    }

    #[test]
    fn test_reorder_updates_timestamp() {
        let project_id = Uuid::new_v4();
        let task1 = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let original_updated_at = task1.updated_at;
        let task1_id = task1.id;

        let mut tasks = create_test_tasks_map(vec![task1]);

        // Small delay to ensure timestamp difference
        std::thread::sleep(std::time::Duration::from_millis(10));

        let result = reorder_task_logic(
            &mut tasks,
            task1_id,
            Some(TaskStatus::InProgress),
            0,
        );

        assert!(result.is_some());
        let updated_task = result.unwrap();

        // Timestamp should be updated
        assert!(updated_task.updated_at > original_updated_at);
    }

    // ===== update_task_status tests =====

    #[test]
    fn test_status_backlog_to_queue_resets_phase_and_progress() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        task.phase = TaskPhase::Coding;
        task.phase_progress = 50;
        task.overall_progress = 30;
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Queue);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Queue);
        assert_eq!(updated.phase, TaskPhase::Idle);
        assert_eq!(updated.phase_progress, 0);
        assert_eq!(updated.overall_progress, 0);
    }

    #[test]
    fn test_status_queue_to_in_progress_resets_and_clears_error() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::Queue, 0);
        task.phase = TaskPhase::Planning;
        task.error_message = Some("old error".to_string());
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::InProgress);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::InProgress);
        assert_eq!(updated.phase, TaskPhase::Idle);
        assert!(updated.error_message.is_none());
    }

    #[test]
    fn test_status_in_progress_to_error_preserves_error_message() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::InProgress, 0);
        task.phase = TaskPhase::Coding;
        task.phase_progress = 75;
        task.overall_progress = 60;
        task.error_message = Some("build failed".to_string());
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Error);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Error);
        // Error status is not in the reset branch (Backlog|Queue|InProgress),
        // and old_status is InProgress (not Error), so no reset happens.
        // The error_message, phase, and progress are preserved.
        assert_eq!(updated.error_message, Some("build failed".to_string()));
        assert_eq!(updated.phase, TaskPhase::Coding);
        assert_eq!(updated.phase_progress, 75);
    }

    #[test]
    fn test_status_any_to_done_retains_worktree_path_until_cleanup_succeeds() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::InProgress, 0);
        task.worktree_path = Some("/tmp/wt-test".to_string());
        task.branch_name = Some("feature-branch".to_string());
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Done);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Done);
        // This helper never runs worktree removal, so it must not model
        // removal as already successful — production only clears
        // `worktree_path` in the write that commits a removal that worked.
        assert_eq!(updated.worktree_path, Some("/tmp/wt-test".to_string()));
        // branch_name kept for PR creation either way.
        assert_eq!(updated.branch_name, Some("feature-branch".to_string()));
    }

    #[test]
    fn test_status_error_to_queue_requeue_clears_phase_and_error() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::Error, 0);
        task.phase = TaskPhase::Failed;
        task.phase_progress = 100;
        task.overall_progress = 40;
        task.error_message = Some("compilation error".to_string());
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Queue);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Queue);
        assert_eq!(updated.phase, TaskPhase::Idle);
        assert_eq!(updated.phase_progress, 0);
        assert_eq!(updated.overall_progress, 0);
        assert!(updated.error_message.is_none());
    }

    #[test]
    fn test_status_update_nonexistent_task_returns_none() {
        let mut tasks: HashMap<Uuid, Task> = HashMap::new();
        let fake_id = Uuid::new_v4();

        let result = update_task_status_logic(&mut tasks, fake_id, TaskStatus::Queue);
        assert!(result.is_none());
    }

    #[test]
    fn test_status_in_progress_to_backlog_resets_phase_and_progress() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::InProgress, 0);
        task.phase = TaskPhase::Coding;
        task.phase_progress = 80;
        task.overall_progress = 50;
        let task_id = task.id;

        let mut tasks = create_test_tasks_map(vec![task]);

        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Backlog);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Backlog);
        assert_eq!(updated.phase, TaskPhase::Idle);
        assert_eq!(updated.phase_progress, 0);
        assert_eq!(updated.overall_progress, 0);
    }

    #[test]
    fn test_status_multiple_rapid_transitions() {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("Task 1", project_id, TaskStatus::Queue, 0);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        // Queue -> InProgress
        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::InProgress);
        assert!(result.is_some());
        assert_eq!(result.unwrap().status, TaskStatus::InProgress);

        // Simulate some progress
        if let Some(t) = tasks.get_mut(&task_id) {
            t.phase = TaskPhase::Coding;
            t.phase_progress = 50;
            t.error_message = Some("timeout".to_string());
        }

        // InProgress -> Error
        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Error);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Error);
        // Error_message preserved (old_status=InProgress, new_status=Error: no reset)
        assert_eq!(updated.error_message, Some("timeout".to_string()));

        // Error -> Queue (requeue)
        let result = update_task_status_logic(&mut tasks, task_id, TaskStatus::Queue);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.status, TaskStatus::Queue);
        assert_eq!(updated.phase, TaskPhase::Idle);
        assert_eq!(updated.phase_progress, 0);
        assert!(updated.error_message.is_none());
    }

    // ===== add_external_ref / remove_external_ref tests =====

    fn make_github_issue_ref(number: u32) -> ExternalRef {
        ExternalRef::GithubIssue {
            url: format!("https://github.com/owner/repo/issues/{}", number),
            number,
            repo: "owner/repo".to_string(),
            state: Some("OPEN".to_string()),
        }
    }

    fn make_jira_ref(key: &str) -> ExternalRef {
        ExternalRef::JiraTicket {
            key: key.to_string(),
            project: "PROJ".to_string(),
        }
    }

    #[test]
    fn test_add_external_ref_to_empty_refs() {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        let ext_ref = make_github_issue_ref(42);
        let result = add_external_ref_logic(&mut tasks, task_id, ext_ref);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.external_refs.len(), 1);
        assert!(matches!(
            &updated.external_refs[0],
            ExternalRef::GithubIssue { number: 42, .. }
        ));
    }

    #[test]
    fn test_add_multiple_external_refs() {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        add_external_ref_logic(&mut tasks, task_id, make_github_issue_ref(1));
        add_external_ref_logic(&mut tasks, task_id, make_jira_ref("PROJ-100"));
        let result = add_external_ref_logic(&mut tasks, task_id, make_github_issue_ref(3));

        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.external_refs.len(), 3);
        assert!(matches!(&updated.external_refs[0], ExternalRef::GithubIssue { number: 1, .. }));
        assert!(matches!(&updated.external_refs[1], ExternalRef::JiraTicket { .. }));
        assert!(matches!(&updated.external_refs[2], ExternalRef::GithubIssue { number: 3, .. }));
    }

    #[test]
    fn test_remove_external_ref_at_index_zero() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        task.external_refs = vec![make_github_issue_ref(1), make_jira_ref("PROJ-50"), make_github_issue_ref(3)];
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        let result = remove_external_ref_logic(&mut tasks, task_id, 0);
        assert!(result.is_some());
        let updated = result.unwrap();
        assert_eq!(updated.external_refs.len(), 2);
        // First element should now be the Jira ref (shifted from index 1)
        assert!(matches!(&updated.external_refs[0], ExternalRef::JiraTicket { .. }));
        assert!(matches!(&updated.external_refs[1], ExternalRef::GithubIssue { number: 3, .. }));
    }

    #[test]
    fn test_remove_external_ref_out_of_bounds_no_change() {
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        task.external_refs = vec![make_github_issue_ref(1)];
        let task_id = task.id;
        let mut tasks = create_test_tasks_map(vec![task]);

        // Index 5 is out of bounds for a vec with 1 element
        let result = remove_external_ref_logic(&mut tasks, task_id, 5);
        assert!(result.is_some());
        let updated = result.unwrap();
        // No change: still 1 ref
        assert_eq!(updated.external_refs.len(), 1);
    }

    #[test]
    fn test_add_external_ref_nonexistent_task_returns_none() {
        let mut tasks: HashMap<Uuid, Task> = HashMap::new();
        let fake_id = Uuid::new_v4();
        let result = add_external_ref_logic(&mut tasks, fake_id, make_github_issue_ref(1));
        assert!(result.is_none());
    }

    #[test]
    fn test_remove_external_ref_nonexistent_task_returns_none() {
        let mut tasks: HashMap<Uuid, Task> = HashMap::new();
        let fake_id = Uuid::new_v4();
        let result = remove_external_ref_logic(&mut tasks, fake_id, 0);
        assert!(result.is_none());
    }

    // The delete_task tests that stood here exercised a `#[cfg(test)]` shim
    // that was a bare `HashMap::remove`. `delete_task` now routes through
    // `lifecycle::delete`, which takes the lease, refuses while an agent owns
    // the task, cleans the checkout up first and persists before publishing --
    // none of which the shim could see, so passing it proved nothing about the
    // command. That contract is pinned in `crate::lifecycle::tests` and, for
    // the daemon's front door, in `crate::ipc::handlers::tests`.

    // ===== Edge case: reorder with invalid task_id =====

    #[test]
    fn test_reorder_with_invalid_task_id_returns_none() {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("Task 1", project_id, TaskStatus::Backlog, 0);
        let mut tasks = create_test_tasks_map(vec![task]);

        let fake_id = Uuid::new_v4();
        let result = reorder_task_logic(&mut tasks, fake_id, Some(TaskStatus::Queue), 0);
        assert!(result.is_none());
    }
}

/// Unit 5C2's corrective pass: a lifecycle-changing status transition must
/// end whatever execution/review ownership a task has *before* it commits a
/// new status, or refuse the transition outright.
///
/// Driven through the real `#[tauri::command]` bodies -- `update_task_status`
/// and `reorder_task`, not a copy of their logic -- against a real `AppState`
/// with a real `TaskExecutor` wired into `state.executor`, the same way
/// `crate::test_helpers::attach_test_executor`'s own doc explains. The IPC
/// equivalent of every scenario here (`handle_move_task`) is pinned in
/// `crate::ipc::handlers::lifecycle_ownership`, over the same fake owners, so
/// the two front doors are proven against the same conditions rather than
/// each trusted on its own telling.
#[cfg(test)]
mod lifecycle_ownership {
    use super::*;
    use crate::test_helpers::{attach_test_executor, create_test_task_full};
    use tauri::Manager;

    async fn test_state() -> (tempfile::TempDir, crate::AppState) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ));
        let (state, _report) = crate::app_core::build_state_with_paths(paths)
            .await
            .expect("state should build under a fresh tempdir");
        (tmp, state)
    }

    async fn seed(state: &crate::AppState, status: TaskStatus) -> Uuid {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("under test", project_id, status, 0);
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state
            .storage
            .save_project_tasks(project_id, &[task])
            .expect("seed the board");
        task_id
    }

    /// Human Review to Done closes the task without merging it, so neither
    /// front door does it unless the caller confirmed exactly that.
    #[tokio::test]
    async fn human_review_to_done_needs_an_explicit_close_without_merge() {
        let (_tmp, state) = test_state().await;
        let by_status = seed(&state, TaskStatus::HumanReview).await;
        let by_drag = seed(&state, TaskStatus::HumanReview).await;
        let app = tauri::test::mock_app();
        app.manage(state);

        for confirmed in [None, Some(false)] {
            let refused = update_task_status(GuiMutation::untracked(), app.state(), by_status.to_string(), TaskStatus::Done, confirmed)
                .await
                .expect_err("not confirmed");
            assert_eq!(refused, CLOSE_WITHOUT_MERGE_REQUIRED);
            let refused = reorder_task(GuiMutation::untracked(), app.state(), by_drag.to_string(), Some(TaskStatus::Done), 0, confirmed, None)
                .await
                .expect_err("not confirmed");
            assert_eq!(refused, CLOSE_WITHOUT_MERGE_REQUIRED);
        }
        let state: tauri::State<'_, crate::AppState> = app.state();
        for id in [by_status, by_drag] {
            assert_eq!(state.task.tasks.read().await[&id].status, TaskStatus::HumanReview);
        }

        let closed = update_task_status(GuiMutation::untracked(), app.state(), by_status.to_string(), TaskStatus::Done, Some(true))
            .await
            .expect("confirmed")
            .expect("the task exists");
        assert_eq!(closed.status, TaskStatus::Done);
        let closed = reorder_task(GuiMutation::untracked(), app.state(), by_drag.to_string(), Some(TaskStatus::Done), 0, Some(true), None)
            .await
            .expect("confirmed")
            .expect("the task exists");
        assert_eq!(closed.status, TaskStatus::Done);
    }

    /// Human Review is guarded by confirmation, and PR Created by its delivery
    /// evidence. Other columns, and a PR Created Task with no delivery to
    /// resolve or one recorded as merged, still move to Done.
    #[tokio::test]
    async fn done_from_pr_created_is_refused_while_delivery_is_unresolved() {
        let (_tmp, state) = test_state().await;
        let from_backlog = seed(&state, TaskStatus::Backlog).await;
        let from_pr = seed(&state, TaskStatus::PrCreated).await;
        let unlinked_pr = seed(&state, TaskStatus::PrCreated).await;
        let merged_pr = seed(&state, TaskStatus::PrCreated).await;
        let url = "https://github.com/BarraDev/slashit/pull/9".to_string();
        {
            let mut tasks = state.task.tasks.write().await;
            for id in [from_pr, merged_pr] {
                let t = tasks.get_mut(&id).unwrap();
                t.pr_url = Some(url.clone());
                t.external_refs.push(crate::domain::task::ExternalRef::GithubPr {
                    url: url.clone(),
                    number: 9,
                    repo: "BarraDev/slashit".into(),
                    state: Some(if id == merged_pr { "MERGED" } else { "OPEN" }.into()),
                    merge_commit: None,
                });
            }
        }
        // A held merge, and an unrelated historical PR marked merged beside an
        // authoritative PR that is still open, do not prove verified delivery.
        let held = seed(&state, TaskStatus::PrCreated).await;
        let unrelated_merged = seed(&state, TaskStatus::PrCreated).await;
        {
            let mut tasks = state.task.tasks.write().await;
            let t = tasks.get_mut(&held).unwrap();
            t.pr_url = Some(url.clone());
            t.external_refs.push(crate::domain::task::ExternalRef::GithubPr {
                url: url.clone(),
                number: 9,
                repo: "BarraDev/slashit".into(),
                state: Some("MERGED".into()),
                merge_commit: None,
            });
            t.merged_delivery_hold = Some(crate::domain::publication::MergedDeliveryHold {
                pr_url: url.clone(),
                head_oid: "2".repeat(40),
                merge_commit: "3".repeat(40),
                message: "held".into(),
            });
            let t = tasks.get_mut(&unrelated_merged).unwrap();
            t.pr_url = Some(url.clone());
            t.external_refs.push(crate::domain::task::ExternalRef::GithubPr {
                url: "https://github.com/BarraDev/slashit/pull/3".into(),
                number: 3,
                repo: "BarraDev/slashit".into(),
                state: Some("MERGED".into()),
                merge_commit: None,
            });
        }
        let app = tauri::test::mock_app();
        app.manage(state);

        for id in [held, unrelated_merged] {
            let refused = update_task_status(GuiMutation::untracked(), app.state(), id.to_string(), TaskStatus::Done, None)
                .await
                .expect_err("not verified delivery");
            assert!(refused.contains("delivery is not resolved"), "{refused}");
            let refused = reorder_task(GuiMutation::untracked(), app.state(), id.to_string(), Some(TaskStatus::Done), 0, None, None)
                .await
                .expect_err("not verified delivery");
            assert!(refused.contains("delivery is not resolved"), "{refused}");
            let still = app.state::<crate::AppState>().task.tasks.read().await.get(&id).cloned().unwrap();
            assert_eq!(still.status, TaskStatus::PrCreated);
        }

        let done = update_task_status(GuiMutation::untracked(), app.state(), from_backlog.to_string(), TaskStatus::Done, None)
            .await
            .expect("no guard")
            .expect("exists");
        assert_eq!(done.status, TaskStatus::Done);
        let refused = update_task_status(GuiMutation::untracked(), app.state(), from_pr.to_string(), TaskStatus::Done, None)
            .await
            .expect_err("delivery unresolved");
        assert!(refused.contains("delivery is not resolved"), "{refused}");
        let refused = reorder_task(GuiMutation::untracked(), app.state(), from_pr.to_string(), Some(TaskStatus::Done), 0, None, None)
            .await
            .expect_err("delivery unresolved");
        assert!(refused.contains("delivery is not resolved"), "{refused}");
        let still = app.state::<crate::AppState>().task.tasks.read().await.get(&from_pr).cloned().unwrap();
        assert_eq!(still.status, TaskStatus::PrCreated);
        for id in [unlinked_pr, merged_pr] {
            let done = reorder_task(GuiMutation::untracked(), app.state(), id.to_string(), Some(TaskStatus::Done), 0, None, None)
                .await
                .expect("nothing unresolved")
                .expect("exists");
            assert_eq!(done.status, TaskStatus::Done);
        }
    }

    /// Unlinking a held pull request verifies nothing, so Done stays refused.
    #[tokio::test]
    async fn unlinking_a_held_pull_request_does_not_open_done() {
        let (_tmp, state) = test_state().await;
        let url = "https://github.com/BarraDev/slashit/pull/9".to_string();
        let from_pr = seed(&state, TaskStatus::PrCreated).await;
        let from_review = seed(&state, TaskStatus::HumanReview).await;
        for id in [from_pr, from_review] {
            let mut tasks = state.task.tasks.write().await;
            let t = tasks.get_mut(&id).unwrap();
            t.pr_url = Some(url.clone());
            t.external_refs = vec![ExternalRef::GithubPr {
                url: url.clone(),
                number: 9,
                repo: "BarraDev/slashit".into(),
                state: Some("MERGED".into()),
                merge_commit: None,
            }];
            t.merged_delivery_hold = Some(crate::domain::publication::MergedDeliveryHold {
                pr_url: url.clone(),
                head_oid: "2".repeat(40),
                merge_commit: "3".repeat(40),
                message: "held".into(),
            });
        }
        let app = tauri::test::mock_app();
        app.manage(state);

        for (id, status) in [(from_pr, TaskStatus::PrCreated), (from_review, TaskStatus::HumanReview)] {
            let state = app.state::<crate::AppState>();
            let unlinked = remove_external_ref_serialized(
                &state.task.tasks,
                &state.storage,
                &state.task_lifecycle_locks,
                id,
                0,
            )
            .await
            .expect("unlinked")
            .expect("exists");
            assert_eq!(unlinked.authoritative_pr_url(), None);

            // Confirming a close without merging does not get past the hold.
            let refused = update_task_status(GuiMutation::untracked(), app.state(), id.to_string(), TaskStatus::Done, Some(true))
                .await
                .expect_err("not verified delivery");
            assert!(refused.contains(&format!("link {url} again first")), "{refused}");
            let refused = reorder_task(GuiMutation::untracked(), app.state(), id.to_string(), Some(TaskStatus::Done), 0, Some(true), None)
                .await
                .expect_err("not verified delivery");
            assert!(refused.contains(&format!("link {url} again first")), "{refused}");
            assert_eq!(state.task.tasks.read().await[&id].status, status);
        }
    }

    /// The Task as the board file holds it.
    fn persisted_task(state: &crate::AppState, project_id: Uuid, task_id: Uuid) -> Task {
        state
            .storage
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .find(|t| t.id == task_id)
            .expect("the task must be on disk")
    }

    /// The desktop twin of the IPC test: a repeated request for Queue returns
    /// the Task as it is and writes nothing.
    #[tokio::test]
    async fn a_repeated_update_into_queue_keeps_the_evidence_a_queued_task_carries() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let project_id = Uuid::new_v4();
        // Once without recovery evidence, where a reset would be written, and
        // once with it, where the board refuses any write.
        let mut seeded = Vec::new();
        for with_recovery in [false, true] {
            let mut task = create_test_task_full("queued with evidence", project_id, TaskStatus::Queue, 0);
            task.error_message = Some("the last run failed".into());
            task.human_review.approve(Some("a".repeat(40)), chrono::Utc::now());
            if with_recovery {
                task.worker_handoff = Some(crate::domain::WorkerHandoff {
                    review_mode: Default::default(),
                    task_id: task.id,
                    project_id,
                    repository_id: None,
                    run: Some(1),
                    branch: None,
                    start_head: None,
                    stage: crate::domain::WorkerHandoffStage::RecoveryRequired {
                        reason: "the run was interrupted".into(),
                        observed_commit: None,
                    },
                    acceptance: None,
                    review_mode_unproven: false,
                    reviewer_model: None,
                });
            }
            // A fixed, old timestamp: any rewrite of the record moves it.
            task.updated_at = chrono::DateTime::from_timestamp(0, 0).expect("the epoch");
            let task_id = task.id;
            let board = {
                let mut tasks = state.task.tasks.write().await;
                tasks.insert(task_id, task);
                tasks.values().filter(|t| t.project_id == project_id).cloned().collect::<Vec<_>>()
            };
            state.storage.save_project_tasks(project_id, &board).expect("seed the board");
            let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;
            let memory_before = serde_json::to_value(state.task.tasks.read().await[&task_id].clone()).unwrap();
            let disk_before = serde_json::to_value(persisted_task(&state, project_id, task_id)).unwrap();
            seeded.push((with_recovery, task_id, cleaned_up, memory_before, disk_before));
        }

        let app = tauri::test::mock_app();
        app.manage(state);

        for (with_recovery, task_id, cleaned_up, memory_before, disk_before) in seeded {
            let answer = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::Queue, None)
                .await
                .unwrap_or_else(|error| panic!("with recovery {with_recovery}: a repeated request is answered, not refused: {error}"))
                .expect("the Task exists");

            assert_eq!(answer.status, TaskStatus::Queue);
            assert!(
                !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
                "with recovery {with_recovery}: a request that changes nothing must not end the owner"
            );
            let state = app.state::<crate::AppState>();
            let memory_after = serde_json::to_value(state.task.tasks.read().await[&task_id].clone()).unwrap();
            let disk_after = serde_json::to_value(persisted_task(&state, project_id, task_id)).unwrap();
            assert_eq!(memory_after, memory_before, "with recovery {with_recovery}: memory is unchanged");
            assert_eq!(disk_after, disk_before, "with recovery {with_recovery}: the record is not rewritten");
            let written = persisted_task(&state, project_id, task_id);
            assert_eq!(written.error_message.as_deref(), Some("the last run failed"));
            assert!(written.human_review.is_approved());
            assert_eq!(written.worker_handoff.is_some(), with_recovery);
        }
    }

    #[tokio::test]
    async fn update_task_status_ends_a_running_execution_before_moving_the_task() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::Backlog, None).await;

        assert!(result.is_ok(), "the transition must succeed: {result:?}");
        assert!(
            cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "the previous execution owner must be driven to its own cleanup, not merely \
             forgotten about, before the move is reported as done"
        );
        assert!(
            executor.running_task_count().await == 0,
            "no owner may still be tracked once the move has committed"
        );
        let live: &crate::AppState = app.state::<crate::AppState>().inner();
        assert_eq!(
            live.task.tasks.read().await.get(&task_id).unwrap().status,
            TaskStatus::Backlog,
            "the requested status must be the one that actually commits"
        );
    }

    #[tokio::test]
    async fn update_task_status_ends_a_running_review_before_moving_the_task() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::AiReview).await;
        let cleaned_up = executor.register_fake_reviewing_owner_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::Backlog, None).await;

        assert!(result.is_ok(), "the transition must succeed: {result:?}");
        assert!(
            cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "the previous review/fix owner must be driven to its own cleanup before the \
             move is reported as done"
        );
        assert!(executor.running_task_count().await == 0);
    }

    #[tokio::test(start_paused = true)]
    async fn update_task_status_refuses_when_ownership_cannot_be_ended_in_time() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        executor.register_unkillable_running_execution_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::Backlog, None).await;

        assert!(
            result.is_err(),
            "an owner that cannot be ended within the bounded shutdown must refuse the \
             transition, not silently proceed: {result:?}"
        );
        let live: &crate::AppState = app.state::<crate::AppState>().inner();
        assert_eq!(
            live.task.tasks.read().await.get(&task_id).unwrap().status,
            TaskStatus::InProgress,
            "the previous durable status must survive a refused transition"
        );
        assert!(
            executor.is_task_running(task_id).await,
            "the unended owner must still be tracked as owning the task -- nothing about a \
             refused transition may make it disappear from ownership bookkeeping"
        );
    }

    #[tokio::test]
    async fn update_task_status_never_lands_a_write_behind_the_owner_it_ended() {
        // The stale-write guarantee, exercised at the front door rather than
        // only at `end_task_owners_under_lease` itself: an owner that does
        // something durable on its way out (a real review writes
        // `transition_to_human_review` before returning) must be fully
        // finished -- including that write -- before this command's own
        // commit runs, so the two can never be observed out of order and the
        // owner's work can never land *after* the front door's answer.
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        executor
            .register_fake_running_execution_with_writeback_for_test(
                task_id,
                state.task.tasks.clone(),
                state.storage.clone(),
            )
            .await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::Backlog, None).await;
        assert!(result.is_ok(), "{result:?}");

        let live: &crate::AppState = app.state::<crate::AppState>().inner();
        let after = live.task.tasks.read().await.get(&task_id).cloned().unwrap();
        assert_eq!(
            after.status,
            TaskStatus::Backlog,
            "the front door's own status must be the final word"
        );
        assert_eq!(
            after.title,
            "owner's own cleanup ran",
            "the owner's own write, made on its way out while this command held the lease, \
             must have already landed -- proving it ran fully before the front door's commit \
             rather than racing or following it"
        );
    }

    #[tokio::test]
    async fn reorder_task_same_column_move_does_not_touch_a_running_execution() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        // Same column: `new_status` names the column the task is already in.
        let result = reorder_task(GuiMutation::untracked(), app.state(), task_id.to_string(), Some(TaskStatus::InProgress), 0, None, None).await;

        assert!(result.is_ok(), "{result:?}");
        assert!(
            !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "a reorder that does not change the task's lifecycle column must never touch \
             the agent working on it"
        );
        assert!(
            executor.is_task_running(task_id).await,
            "the running execution must still be tracked as owning the task"
        );
    }

    #[tokio::test]
    async fn a_live_run_refuses_reopening_a_review_and_is_not_ended() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::PrCreated).await;
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let refused = set_task_status(&state, task_id, TaskStatus::HumanReview, None)
            .await
            .expect_err("a run is live");
        assert!(refused.contains("still running"), "{refused}");
        let refused = crate::commands::human_review::reopen_review(&state, task_id)
            .await
            .expect_err("a run is live");
        assert!(refused.contains("still running"), "{refused}");

        assert!(!cleaned_up.load(std::sync::atomic::Ordering::SeqCst));
        assert!(executor.is_task_running(task_id).await);
        assert_eq!(state.task.tasks.read().await[&task_id].status, TaskStatus::PrCreated);
    }

    #[tokio::test]
    async fn reorder_task_column_change_ends_a_running_execution_first() {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = reorder_task(GuiMutation::untracked(), app.state(), task_id.to_string(), Some(TaskStatus::Backlog), 0, None, None).await;

        assert!(result.is_ok(), "{result:?}");
        assert!(
            cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "moving a task out of its column must end its previous owner first"
        );
        assert!(!executor.is_task_running(task_id).await);
    }

    /// A card dragged into Queue meets the refusal that Add to Queue meets, so
    /// the two gestures cannot queue different Tasks. Nothing is written.
    #[tokio::test]
    async fn a_drag_into_queue_is_refused_while_a_cleanup_is_unfinished() {
        let (_tmp, state) = test_state().await;
        let task_id = seed(&state, TaskStatus::Backlog).await;
        state.task.tasks.write().await.get_mut(&task_id).expect("seeded").cleanup_in_flight = true;
        let app = tauri::test::mock_app();
        app.manage(state);

        let refused = reorder_task(
            GuiMutation::untracked(),
            app.state(),
            task_id.to_string(),
            Some(TaskStatus::Queue),
            0,
            None,
            None,
        )
        .await
        .expect_err("an unfinished cleanup refuses the drag");

        assert!(refused.contains("cleanup"), "{refused}");
        let live = app.state::<crate::AppState>();
        let task = live.task.tasks.read().await[&task_id].clone();
        assert_eq!(task.status, TaskStatus::Backlog);
        assert!(task.cleanup_in_flight, "the refusal leaves the record as it was");
    }

    /// A stale enqueue: the person saw the task in one column and asked to
    /// queue it, but by the time the request holds the lease the task has
    /// moved on -- here, the scheduler has already started it.
    async fn stale_enqueue(expected: TaskStatus) {
        let (_tmp, state) = test_state().await;
        let executor = attach_test_executor(&state);
        let task_id = seed(&state, TaskStatus::InProgress).await;
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.phase = TaskPhase::Coding;
            task.phase_progress = 40;
            task.overall_progress = 30;
        }
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let result = reorder_task(GuiMutation::untracked(), 
            app.state(),
            task_id.to_string(),
            Some(TaskStatus::Queue),
            0,
            None,
            Some(expected.clone()),
        )
        .await;

        let answered = result.expect("a stale enqueue answers with the task as it is");
        assert_eq!(
            answered.map(|t| t.status),
            Some(TaskStatus::InProgress),
            "the answer must be the task's actual state, not a Queue that was never written"
        );
        assert!(
            !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "a stale enqueue expecting {expected:?} must not end the running agent"
        );
        assert!(executor.is_task_running(task_id).await);
        assert_eq!(executor.running_task_count().await, 1);
        let live: &crate::AppState = app.state::<crate::AppState>().inner();
        let after = live.task.tasks.read().await.get(&task_id).cloned().unwrap();
        assert_eq!(after.status, TaskStatus::InProgress);
        assert_eq!(
            (after.phase, after.phase_progress, after.overall_progress),
            (TaskPhase::Coding, 40, 30),
            "the running attempt's execution state must not be reset"
        );
    }

    #[tokio::test]
    async fn a_stale_start_does_not_restart_a_task_the_scheduler_already_started() {
        stale_enqueue(TaskStatus::Backlog).await;
    }

    #[tokio::test]
    async fn a_stale_retry_does_not_restart_a_task_already_running_again() {
        stale_enqueue(TaskStatus::Error).await;
    }

    #[tokio::test]
    async fn a_stale_retry_leaves_an_already_queued_task_as_it_is() {
        let (_tmp, state) = test_state().await;
        let task_id = seed(&state, TaskStatus::Queue).await;
        let before = state.task.tasks.read().await.get(&task_id).cloned().unwrap();

        let app = tauri::test::mock_app();
        app.manage(state);

        let answered = reorder_task(GuiMutation::untracked(), 
            app.state(),
            task_id.to_string(),
            Some(TaskStatus::Queue),
            5,
            None,
            Some(TaskStatus::Error),
        )
        .await
        .expect("a stale retry answers with the task as it is")
        .expect("the task exists");
        assert_eq!(answered.status, TaskStatus::Queue);
        assert_eq!(
            (answered.position, answered.updated_at),
            (before.position, before.updated_at),
            "nothing about the task may be rewritten"
        );
    }

    #[tokio::test]
    async fn an_enqueue_from_the_expected_column_still_queues_the_task() {
        let (_tmp, state) = test_state().await;
        let task_id = seed(&state, TaskStatus::Backlog).await;

        let app = tauri::test::mock_app();
        app.manage(state);

        let answered = reorder_task(GuiMutation::untracked(), 
            app.state(),
            task_id.to_string(),
            Some(TaskStatus::Queue),
            0,
            None,
            Some(TaskStatus::Backlog),
        )
        .await
        .expect("enqueue")
        .expect("the task exists");
        assert_eq!(answered.status, TaskStatus::Queue);
    }
}

/// While new work is paused for disk space, every desktop front door that
/// would begin a task execution is refused before it ends an owner or writes
/// anything, and every other move -- queuing in particular -- still works.
#[cfg(test)]
mod disk_pressure {
    use super::*;
    use crate::domain::storage_usage::GIB;
    use crate::test_helpers::{attach_test_executor, create_test_task_full, FakeDisk};
    use tauri::Manager;

    async fn state_on(disk: &FakeDisk) -> (tempfile::TempDir, crate::AppState) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ));
        let (mut state, _report) = crate::app_core::build_state_with_paths(paths)
            .await
            .expect("state should build under a fresh tempdir");
        state.start_guard = disk.guard();
        (tmp, state)
    }

    async fn seed(state: &crate::AppState, status: TaskStatus) -> (Uuid, Uuid) {
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("under test", project_id, status, 0);
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
        (task_id, project_id)
    }

    fn on_disk(state: &crate::AppState, project_id: Uuid, task_id: Uuid) -> Task {
        state
            .storage
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .find(|t| t.id == task_id)
            .expect("the task must be on disk")
    }

    fn paused(result: &Result<Option<Task>, String>) -> bool {
        result.as_ref().is_err_and(|m| m.starts_with("New work paused"))
    }

    #[tokio::test]
    async fn moving_a_task_into_in_progress_is_refused_on_a_critical_disk() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let (by_status, project_a) = seed(&state, TaskStatus::Backlog).await;
        let (by_drag, project_b) = seed(&state, TaskStatus::Error).await;
        let app = tauri::test::mock_app();
        app.manage(state);
        let state: &crate::AppState = app.state::<crate::AppState>().inner();

        let result = update_task_status(GuiMutation::untracked(), app.state(), by_status.to_string(), TaskStatus::InProgress, None).await;
        assert!(paused(&result), "{result:?}");
        assert_eq!(on_disk(state, project_a, by_status).status, TaskStatus::Backlog);
        assert_eq!(state.task.tasks.read().await[&by_status].status, TaskStatus::Backlog);

        let result =
            reorder_task(GuiMutation::untracked(), app.state(), by_drag.to_string(), Some(TaskStatus::InProgress), 0, None, None).await;
        assert!(paused(&result), "{result:?}");
        let task = on_disk(state, project_b, by_drag);
        assert_eq!(task.status, TaskStatus::Error, "not reset, not moved");
    }

    #[tokio::test]
    async fn a_refused_move_leaves_a_running_review_alone() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let executor = attach_test_executor(&state);
        let (task_id, _) = seed(&state, TaskStatus::AiReview).await;
        let review_ended = executor.register_fake_reviewing_owner_for_test(task_id).await;
        let app = tauri::test::mock_app();
        app.manage(state);

        let result =
            reorder_task(GuiMutation::untracked(), app.state(), task_id.to_string(), Some(TaskStatus::InProgress), 0, None, None).await;

        assert!(paused(&result), "{result:?}");
        assert!(!review_ended.load(std::sync::atomic::Ordering::SeqCst), "the review keeps running");
        assert!(executor.is_task_running(task_id).await);
    }

    #[tokio::test]
    async fn a_failed_disk_check_refuses_the_move_the_same_way() {
        let disk = FakeDisk::with_available(300 * GIB);
        disk.fail();
        let (_tmp, state) = state_on(&disk).await;
        let (task_id, project_id) = seed(&state, TaskStatus::Queue).await;
        let app = tauri::test::mock_app();
        app.manage(state);
        let state: &crate::AppState = app.state::<crate::AppState>().inner();

        let result = update_task_status(GuiMutation::untracked(), app.state(), task_id.to_string(), TaskStatus::InProgress, None).await;

        assert!(
            result.as_ref().is_err_and(|m| m.contains("couldn't verify free disk space")),
            "{result:?}"
        );
        let task = on_disk(state, project_id, task_id);
        assert_eq!(task.status, TaskStatus::Queue);
        assert!(task.error_message.is_none());
    }

    #[tokio::test]
    async fn start_still_queues_the_task_and_warning_blocks_nothing() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let (started, _) = seed(&state, TaskStatus::Backlog).await;
        let (dragged, _) = seed(&state, TaskStatus::Backlog).await;
        let app = tauri::test::mock_app();
        app.manage(state);

        // The drawer's Start: enqueue, as seen in Backlog.
        let queued = reorder_task(GuiMutation::untracked(), 
            app.state(),
            started.to_string(),
            Some(TaskStatus::Queue),
            0,
            None,
            Some(TaskStatus::Backlog),
        )
        .await
        .expect("queuing is not a start")
        .expect("the task exists");
        assert_eq!(queued.status, TaskStatus::Queue, "it waits in the queue");

        disk.set_available(100 * GIB); // Warning
        let moved = update_task_status(GuiMutation::untracked(), app.state(), dragged.to_string(), TaskStatus::InProgress, None)
            .await
            .expect("Warning does not pause new work")
            .expect("the task exists");
        assert_eq!(moved.status, TaskStatus::InProgress);
    }

    #[tokio::test]
    async fn promoting_from_the_queue_waits_for_disk_space() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let (task_id, project_id) = seed(&state, TaskStatus::Queue).await;
        crate::test_helpers::attach_test_executor(&state);
        let app = tauri::test::mock_app();
        app.manage(state);
        let state: &crate::AppState = app.state::<crate::AppState>().inner();

        let result = crate::commands::queue::promote_next_task(GuiMutation::untracked(), app.state()).await;
        assert!(result.as_ref().is_err_and(|m| m.starts_with("New work paused")), "{result:?}");
        assert_eq!(on_disk(state, project_id, task_id).status, TaskStatus::Queue);

        disk.set_available(300 * GIB);
        let promoted = crate::commands::queue::promote_next_task(GuiMutation::untracked(), app.state()).await.expect("promoted");
        assert_eq!(promoted, Some(task_id.to_string()));
    }

    #[tokio::test]
    async fn attaching_a_checkout_is_refused_on_a_critical_disk() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let (task_id, project_id) = seed(&state, TaskStatus::Backlog).await;
        let app = tauri::test::mock_app();
        app.manage(state);
        let state: &crate::AppState = app.state::<crate::AppState>().inner();

        let refused = crate::commands::worktree::create_worktree(GuiMutation::untracked(), app.state(), task_id.to_string()).await;
        assert!(refused.as_ref().is_err_and(|m| m.starts_with("New work paused")), "{refused:?}");
        assert!(on_disk(state, project_id, task_id).worktree_path.is_none());
        assert!(state.agent.executions.read().await.is_empty(), "nothing was recorded");
    }

    #[tokio::test]
    async fn the_pause_is_reported_from_a_fresh_reading() {
        let disk = FakeDisk::with_available(10 * GIB);
        let (_tmp, state) = state_on(&disk).await;
        let app = tauri::test::mock_app();
        app.manage(state);

        let pause = crate::commands::storage_usage::get_new_work_pause(app.state()).await.unwrap();
        assert_eq!(
            pause,
            Some(crate::domain::storage_usage::StartBlock::CriticalDisk {
                available_bytes: 10 * GIB,
                critical_below_bytes: 40 * GIB,
            })
        );
        disk.set_available(100 * GIB);
        assert_eq!(crate::commands::storage_usage::get_new_work_pause(app.state()).await.unwrap(), None);
        disk.fail();
        assert!(matches!(
            crate::commands::storage_usage::get_new_work_pause(app.state()).await.unwrap(),
            Some(crate::domain::storage_usage::StartBlock::DiskSpaceUnavailable { .. })
        ));
    }
}

/// U3a: the desktop's explicit close-without-merge is unchanged. A Human Review
/// task closes only when the person has confirmed it.
#[cfg(test)]
mod human_review_close_confirmation {
    use super::*;
    use crate::test_helpers::create_test_task_full;

    async fn test_state() -> (tempfile::TempDir, crate::AppState) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ));
        let (state, _report) = crate::app_core::build_state_with_paths(paths)
            .await
            .expect("state should build under a fresh tempdir");
        (tmp, state)
    }

    #[tokio::test]
    async fn a_confirmed_close_from_human_review_still_closes_and_an_unconfirmed_one_does_not() {
        let (_tmp, state) = test_state().await;
        let project_id = Uuid::new_v4();
        let task = create_test_task_full("under test", project_id, TaskStatus::HumanReview, 0);
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");

        let refused = set_task_status(&state, task_id, TaskStatus::Done, None)
            .await
            .expect_err("an unconfirmed close from Human Review must be refused");
        assert_eq!(refused, CLOSE_WITHOUT_MERGE_REQUIRED);
        assert_eq!(
            state.task.tasks.read().await.get(&task_id).map(|t| t.status.clone()),
            Some(TaskStatus::HumanReview),
            "a refused close must leave the task in Human Review"
        );

        let closed = set_task_status(&state, task_id, TaskStatus::Done, Some(true))
            .await
            .expect("a confirmed close is allowed")
            .expect("the task is found");
        assert_eq!(closed.status, TaskStatus::Done);
    }

    /// Leaving Human Review for work withdraws the approval of that arrival. A
    /// return by a manual move records no arrival, so it must come back undecided
    /// rather than reuse the earlier approval.
    #[tokio::test]
    async fn leaving_human_review_withdraws_the_approval_so_a_return_is_undecided() {
        let (_tmp, state) = test_state().await;
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("under test", project_id, TaskStatus::HumanReview, 0);
        task.human_review.approve(Some("a".repeat(40)), chrono::Utc::now());
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");

        let away = set_task_status(&state, task_id, TaskStatus::AiReview, None)
            .await
            .expect("a move out of Human Review is allowed")
            .expect("the task is found");
        assert_eq!(away.status, TaskStatus::AiReview);
        assert!(!away.human_review.is_approved(), "the approval is withdrawn when the task leaves review");

        let back = set_task_status(&state, task_id, TaskStatus::HumanReview, None)
            .await
            .expect("a manual move back into review is allowed")
            .expect("the task is found");
        assert_eq!(back.status, TaskStatus::HumanReview);
        assert!(!back.human_review.is_approved(), "a return without a new arrival is undecided");
    }
}

/// A status move into Queue, asked from the desktop, is refused for the same
/// reasons as every other queue entry, and a refused move changes nothing.
#[cfg(test)]
mod queue_entry_from_a_status_move {
    use super::*;
    use crate::domain::{TaskStatus, WorkerHandoff, WorkerHandoffStage};
    use crate::test_helpers::create_test_task_full;

    async fn test_state() -> (tempfile::TempDir, crate::AppState) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let paths = std::sync::Arc::new(crate::config::paths::AppPaths::with_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ));
        let (state, _report) = crate::app_core::build_state_with_paths(paths)
            .await
            .expect("state should build under a fresh tempdir");
        (tmp, state)
    }

    async fn seed(state: &crate::AppState, task: Task) -> (Uuid, Uuid) {
        let project_id = task.project_id;
        let task_id = task.id;
        state.task.tasks.write().await.insert(task_id, task.clone());
        state.storage.save_project_tasks(project_id, &[task]).expect("seed the board");
        (project_id, task_id)
    }

    fn persisted(state: &crate::AppState, project_id: Uuid, task_id: Uuid) -> Task {
        state
            .storage
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .find(|t| t.id == task_id)
            .expect("the task must be on disk")
    }

    #[tokio::test]
    async fn a_status_move_into_queue_refuses_unfinished_cleanup() {
        let (_tmp, state) = test_state().await;
        let mut task = create_test_task_full("cleaning up", Uuid::new_v4(), TaskStatus::HumanReview, 0);
        task.cleanup_in_flight = true;
        let (project_id, task_id) = seed(&state, task).await;
        let executor = crate::test_helpers::attach_test_executor(&state);
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let Err(refusal) = set_task_status(&state, task_id, TaskStatus::Queue, None).await else {
            panic!("a Task with unfinished cleanup must not enter Queue");
        };

        assert!(refusal.contains("cleanup"), "{refusal}");
        assert!(
            !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "a move that will be refused must not end the owner"
        );
        assert!(executor.is_task_running(task_id).await);
        assert_eq!(state.task.tasks.read().await[&task_id].status, TaskStatus::HumanReview);
        assert_eq!(persisted(&state, project_id, task_id).status, TaskStatus::HumanReview);
    }

    #[tokio::test]
    async fn a_status_move_into_queue_refuses_a_live_worker_without_stopping_it() {
        let (_tmp, state) = test_state().await;
        let project_id = Uuid::new_v4();
        let mut task = create_test_task_full("running", project_id, TaskStatus::InProgress, 0);
        task.worker_handoff = Some(WorkerHandoff {
            review_mode: Default::default(),
            task_id: task.id,
            project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            stage: WorkerHandoffStage::Started {},
            acceptance: None,
            review_mode_unproven: false,
            reviewer_model: None,
        });
        let (project_id, task_id) = seed(&state, task).await;
        let executor = crate::test_helpers::attach_test_executor(&state);
        let cleaned_up = executor.register_fake_running_execution_for_test(task_id).await;

        let Err(refusal) = set_task_status(&state, task_id, TaskStatus::Queue, None).await else {
            panic!("a Task whose Worker is still running must not enter Queue");
        };

        assert!(refusal.contains("recovery"), "{refusal}");
        assert!(
            !cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "a queue request that cannot be written must leave the live Worker running"
        );
        assert!(executor.is_task_running(task_id).await);
        assert_eq!(state.task.tasks.read().await[&task_id].status, TaskStatus::InProgress);
        assert_eq!(persisted(&state, project_id, task_id).status, TaskStatus::InProgress);
    }

    #[tokio::test]
    async fn a_status_move_into_queue_that_is_not_refused_is_written_once() {
        let (_tmp, state) = test_state().await;
        let task = create_test_task_full("ready", Uuid::new_v4(), TaskStatus::Backlog, 0);
        let (project_id, task_id) = seed(&state, task).await;

        let moved = set_task_status(&state, task_id, TaskStatus::Queue, None)
            .await
            .expect("an unrefused move is written")
            .expect("the task exists");
        assert_eq!(moved.status, TaskStatus::Queue);
        let activity = persisted(&state, project_id, task_id).activity.len();

        // A repeated request changes nothing, and records no second move.
        set_task_status(&state, task_id, TaskStatus::Queue, None)
            .await
            .expect("a repeat is not an error");
        let repeated = persisted(&state, project_id, task_id);
        assert_eq!(repeated.status, TaskStatus::Queue);
        assert_eq!(repeated.activity.len(), activity);
    }
}

/// The Task dependency contract at the commands that create and change it:
/// valid requests are written, refused ones change nothing in memory or on
/// disk, and recorded dependencies survive edits that do not name them.
#[cfg(test)]
mod task_dependency_contract {
    use super::*;
    use crate::commands::gui_admission::GuiMutation;
    use crate::config::paths::{AppPaths, StateLocation};
    use crate::config::Storage;
    use crate::domain::{AgentConfig, AgentType, Project, ProjectScope, TaskStatus};
    use crate::test_helpers::create_test_task_full;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tauri::Manager;

    type App = tauri::App<tauri::test::MockRuntime>;

    fn paths_in(tmp: &tempfile::TempDir) -> Arc<AppPaths> {
        Arc::new(AppPaths::with_roots(
            tmp.path().join("config"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("runtime"),
        ))
    }

    /// A running application over a fresh state root, with two Projects that
    /// each hold Tasks added by the caller.
    async fn app_with(tasks: Vec<Task>, projects: &[Uuid]) -> (tempfile::TempDir, Arc<AppPaths>, App) {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let paths = paths_in(&tmp);
        let (state, _report) = crate::app_core::build_state_with_paths(paths.clone())
            .await
            .expect("state should build under a fresh tempdir");
        for id in projects {
            state.project.projects.write().await.insert(*id, project(*id));
        }
        {
            let mut memory = state.task.tasks.write().await;
            for task in &tasks {
                memory.insert(task.id, task.clone());
            }
            for id in projects {
                let board: Vec<Task> = memory.values().filter(|t| t.project_id == *id).cloned().collect();
                state.storage.save_project_tasks(*id, &board).expect("seed the board");
            }
        }
        let app = tauri::test::mock_app();
        app.manage(state);
        (tmp, paths, app)
    }

    fn project(id: Uuid) -> Project {
        Project {
            id,
            name: "Dependency Project".to_string(),
            repository_id: None,
            scope: ProjectScope::Standalone,
            state_location: StateLocation::External,
            base: None,
            base_sync: Default::default(),
            agent_type: AgentType::ClaudeCode,
            agent_config: AgentConfig {
                agent_type: AgentType::ClaudeCode,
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
            coordinator_model: None,
        }
    }

    fn task(project_id: Uuid, title: &str, status: TaskStatus, dependencies: Vec<Uuid>) -> Task {
        let mut task = create_test_task_full(title, project_id, status, 0);
        task.dependencies = dependencies;
        task
    }

    /// Both copies of a Task: the one in memory and the one the board file holds.
    async fn both_copies(app: &App, project_id: Uuid, task_id: Uuid) -> (serde_json::Value, serde_json::Value) {
        let state = app.state::<crate::AppState>();
        let memory = state.task.tasks.read().await[&task_id].clone();
        let disk = state
            .storage
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .find(|t| t.id == task_id)
            .expect("the task must be on disk");
        (serde_json::to_value(memory).unwrap(), serde_json::to_value(disk).unwrap())
    }

    /// The Tasks of `project_id` as the board file holds them, in id order.
    fn board_ids(app: &App, project_id: Uuid) -> Vec<Uuid> {
        let state = app.state::<crate::AppState>();
        let mut ids: Vec<Uuid> = state
            .storage
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .map(|t| t.id)
            .collect();
        ids.sort();
        ids
    }

    async fn create(app: &App, project_id: Uuid, dependencies: Vec<String>) -> Result<Task, String> {
        create_task(
            GuiMutation::untracked(),
            app.state(),
            CreateTaskParams {
                reviewer_model: None,
                project_id: project_id.to_string(),
                title: "Dependent".to_string(),
                description: None,
                model: "default".to_string(),
                planning_mode: false,
                dependencies,
                category: None,
                priority: None,
                complexity: None,
                impact: None,
                security_severity: None,
                github_issue_url: None,
                gitlab_issue_url: None,
                linear_ticket_id: None,
                review_mode: None,
                provider: None,
            },
        )
        .await
    }

    async fn create_in_mode(
        app: &App,
        project_id: Uuid,
        review_mode: Option<crate::domain::task::ReviewMode>,
    ) -> Result<Task, String> {
        create_task(
            GuiMutation::untracked(),
            app.state(),
            CreateTaskParams {
                // An explicit Automatic needs a reviewer to be created at all.
                reviewer_model: Some("sonnet".to_string()),
                project_id: project_id.to_string(),
                title: "Moded".to_string(),
                description: None,
                model: "default".to_string(),
                planning_mode: false,
                dependencies: vec![],
                category: None,
                priority: None,
                complexity: None,
                impact: None,
                security_severity: None,
                github_issue_url: None,
                gitlab_issue_url: None,
                linear_ticket_id: None,
                review_mode,
                provider: None,
            },
        )
        .await
    }

    /// Each mode is written in the creating write and survives a reload. That
    /// the mode reaches the Worker handoff is proved by the next test.
    #[tokio::test]
    async fn a_new_task_keeps_the_review_mode_it_was_created_with() {
        use crate::domain::task::ReviewMode::{Automatic, Manual};
        let project_id = Uuid::new_v4();
        let (_tmp, _paths, app) = app_with(vec![], &[project_id]).await;

        for (asked, expected) in [(Some(Manual), Manual), (Some(Automatic), Automatic), (None, Automatic)] {
            let created = create_in_mode(&app, project_id, asked).await.expect("created");
            assert_eq!(created.review_mode, expected);
            let (memory, disk) = both_copies(&app, project_id, created.id).await;
            let mode = |v: &serde_json::Value| v.get("review_mode").and_then(|m| m.as_str()).map(str::to_owned);
            let stored = (mode(&memory), mode(&disk));
            match expected {
                Manual => assert_eq!(stored, (Some("manual".into()), Some("manual".into()))),
                Automatic => assert_eq!(stored, (None, None), "the default is omitted"),
            }
            let reloaded = app.state::<crate::AppState>().storage.load_project_tasks(project_id).expect("reload");
            let reloaded = reloaded.into_iter().find(|t| t.id == created.id).expect("present");
            assert_eq!(reloaded.review_mode, expected);
        }
    }

    /// An explicit Automatic create with no reviewer is refused and writes no
    /// Task. Its absence would otherwise create a Task whose review is skipped.
    #[tokio::test]
    async fn an_explicit_automatic_create_without_a_reviewer_writes_nothing() {
        use crate::domain::task::ReviewMode::Automatic;
        let project_id = Uuid::new_v4();
        let (_tmp, _paths, app) = app_with(vec![], &[project_id]).await;

        let refused = create_task(
            GuiMutation::untracked(),
            app.state(),
            CreateTaskParams {
                reviewer_model: None,
                project_id: project_id.to_string(),
                title: "Refused".to_string(),
                description: None,
                model: "default".to_string(),
                planning_mode: false,
                dependencies: vec![],
                category: None,
                priority: None,
                complexity: None,
                impact: None,
                security_severity: None,
                github_issue_url: None,
                gitlab_issue_url: None,
                linear_ticket_id: None,
                review_mode: Some(Automatic),
                provider: None,
            },
        )
        .await;

        assert!(refused.is_err(), "an explicit Automatic without a reviewer must be refused");
        assert!(app.state::<crate::AppState>().task.tasks.read().await.is_empty());
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A Task created through `create_task` and then passed through the
    /// shared run-start write (via the `cfg(test)` `record_run_start`
    /// wrapper, which skips new-attempt authorization and the
    /// additional-directory refusal) records the selected mode in the stored
    /// `worker_handoff`, in memory and on disk. No test helper sets the mode;
    /// an omitted mode keeps the Automatic default. Only the Manual iteration
    /// discriminates the propagation: the Some(Automatic) and None iterations
    /// would pass even if the mode were dropped, because Automatic is the
    /// default.
    #[tokio::test]
    async fn the_mode_chosen_at_creation_reaches_the_stored_worker_handoff() {
        use crate::domain::task::ReviewMode::{Automatic, Manual};
        let project_id = Uuid::new_v4();
        let (tmp, _paths, app) = app_with(vec![], &[project_id]).await;
        let state = app.state::<crate::AppState>();

        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let repository_id = Uuid::new_v4();
        state.repository.repositories.write().await.insert(
            repository_id,
            crate::domain::Repository {
                id: repository_id,
                local_path: repo.to_string_lossy().to_string(),
                remote_url: None,
                remote_type: None,
                created_at: chrono::Utc::now(),
            },
        );
        {
            let mut projects = state.project.projects.write().await;
            let project = projects.get_mut(&project_id).unwrap();
            project.repository_id = Some(repository_id);
            project.base = Some(crate::domain::project::ProjectBase::LocalBranch {
                branch: "main".to_string(),
            });
        }
        let executor = crate::test_helpers::attach_test_executor(&state);

        for (asked, expected) in [(Some(Manual), Manual), (Some(Automatic), Automatic), (None, Automatic)] {
            let created = create_in_mode(&app, project_id, asked).await.expect("created");
            executor
                .record_run_start_for_test(created.id, repo.to_str().unwrap())
                .await
                .expect("the run start is recorded");

            let memory = state.task.tasks.read().await[&created.id].clone();
            let disk = state
                .storage
                .load_project_tasks(project_id)
                .expect("reload")
                .into_iter()
                .find(|t| t.id == created.id)
                .expect("present");
            for task in [memory, disk] {
                let handoff = task.worker_handoff.expect("the start wrote a handoff");
                assert!(matches!(handoff.stage, crate::domain::WorkerHandoffStage::Started {}));
                assert_eq!(handoff.review_mode, expected, "asked {asked:?}");
                assert!(!handoff.review_mode_unproven);
            }
        }
    }

    async fn set(app: &App, task_id: Uuid, dependencies: Vec<Uuid>) -> Result<Option<Task>, String> {
        set_task_dependencies(
            GuiMutation::untracked(),
            app.state(),
            task_id.to_string(),
            dependencies.iter().map(Uuid::to_string).collect(),
        )
        .await
    }

    #[tokio::test]
    async fn a_new_task_with_one_dependency_is_written_with_it() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(vec![parent.clone()], &[project_id]).await;

        let created = create(&app, project_id, vec![parent.id.to_string()]).await.expect("a valid dependency is written");

        assert_eq!(created.dependencies, vec![parent.id]);
        let (memory, disk) = both_copies(&app, project_id, created.id).await;
        assert_eq!(memory["dependencies"], serde_json::json!([parent.id]));
        assert_eq!(disk["dependencies"], serde_json::json!([parent.id]));
    }

    /// A create request that names neither keeps the defaults, as before.
    #[tokio::test]
    async fn a_create_request_without_a_worker_or_mode_keeps_the_defaults() {
        let project_id = Uuid::new_v4();
        let (_tmp, _paths, app) = app_with(vec![], &[project_id]).await;

        let created = create(&app, project_id, vec![])
            .await
            .expect("the Task is created");

        assert_eq!(created.provider, CodingProvider::Claude);
        assert_eq!(
            created.review_mode,
            crate::domain::task::ReviewMode::Automatic
        );
    }

    #[tokio::test]
    async fn a_new_task_refuses_each_bad_request_and_writes_nothing() {
        let project_id = Uuid::new_v4();
        let foreign_project = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let other = task(project_id, "other", TaskStatus::Backlog, vec![]);
        let foreign = task(foreign_project, "foreign", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(
            vec![parent.clone(), other.clone(), foreign.clone()],
            &[project_id, foreign_project],
        )
        .await;
        let before_board = board_ids(&app, project_id);
        let before_memory = app.state::<crate::AppState>().task.tasks.read().await.len();

        let cases: Vec<(&str, Vec<String>, &str)> = vec![
            ("malformed", vec!["not-a-task".to_string()], "not a valid Task identifier"),
            ("duplicate", vec![parent.id.to_string(), parent.id.to_string()], "more than once"),
            ("two dependencies", vec![parent.id.to_string(), other.id.to_string()], "one other Task"),
            ("nonexistent", vec![Uuid::new_v4().to_string()], "not found in this Project"),
            ("another Project", vec![foreign.id.to_string()], "belongs to another Project"),
        ];
        for (label, dependencies, expected) in cases {
            let error = create(&app, project_id, dependencies).await.expect_err(label);
            assert!(error.contains(expected), "{label}: {error}");
        }

        assert_eq!(board_ids(&app, project_id), before_board, "no Task was written");
        assert_eq!(app.state::<crate::AppState>().task.tasks.read().await.len(), before_memory);
    }

    #[tokio::test]
    async fn a_dependency_can_be_set_and_cleared_on_a_backlog_task() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(vec![parent.clone(), child.clone()], &[project_id]).await;

        let set_once = set(&app, child.id, vec![parent.id]).await.expect("set").expect("the task exists");
        assert_eq!(set_once.dependencies, vec![parent.id]);
        assert_eq!(both_copies(&app, project_id, child.id).await.1["dependencies"], serde_json::json!([parent.id]));

        let cleared = set(&app, child.id, vec![]).await.expect("clear").expect("the task exists");
        assert!(cleared.dependencies.is_empty());
        assert_eq!(both_copies(&app, project_id, child.id).await.1["dependencies"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn a_change_that_is_malformed_self_nonexistent_or_foreign_is_refused_unchanged() {
        let project_id = Uuid::new_v4();
        let foreign_project = Uuid::new_v4();
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let foreign = task(foreign_project, "foreign", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(vec![child.clone(), foreign.clone()], &[project_id, foreign_project]).await;
        let before = both_copies(&app, project_id, child.id).await;

        let self_error = set(&app, child.id, vec![child.id]).await.expect_err("self");
        assert!(self_error.contains("itself"), "{self_error}");
        let missing = set(&app, child.id, vec![Uuid::new_v4()]).await.expect_err("nonexistent");
        assert!(missing.contains("not found in this Project"), "{missing}");
        let foreign_error = set(&app, child.id, vec![foreign.id]).await.expect_err("foreign");
        assert!(foreign_error.contains("another Project"), "{foreign_error}");
        let malformed = set_task_dependencies(
            GuiMutation::untracked(),
            app.state(),
            child.id.to_string(),
            vec!["nope".to_string()],
        )
        .await
        .expect_err("malformed");
        assert!(malformed.contains("not a valid Task identifier"), "{malformed}");

        assert_eq!(both_copies(&app, project_id, child.id).await, before);
    }

    #[tokio::test]
    async fn a_direct_or_indirect_cycle_is_refused_without_partial_mutation() {
        let project_id = Uuid::new_v4();
        let a = task(project_id, "a", TaskStatus::Backlog, vec![]);
        let b = task(project_id, "b", TaskStatus::Backlog, vec![a.id]);
        let c = task(project_id, "c", TaskStatus::Backlog, vec![b.id]);
        let (_tmp, _paths, app) = app_with(vec![a.clone(), b.clone(), c.clone()], &[project_id]).await;
        let before_a = both_copies(&app, project_id, a.id).await;
        let before_b = both_copies(&app, project_id, b.id).await;

        let direct = set(&app, a.id, vec![b.id]).await.expect_err("direct cycle");
        assert!(direct.contains("depend on itself"), "{direct}");
        let indirect = set(&app, a.id, vec![c.id]).await.expect_err("indirect cycle");
        assert!(indirect.contains("depend on itself"), "{indirect}");

        assert_eq!(both_copies(&app, project_id, a.id).await, before_a);
        assert_eq!(both_copies(&app, project_id, b.id).await, before_b, "the cycle partner is untouched");
    }

    #[tokio::test]
    async fn a_task_with_a_checkout_keeps_its_dependency() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        // Backlog isolates the checkout rule: a Task past Backlog is refused
        // by its status before the checkout is looked at.
        let mut running = task(project_id, "running", TaskStatus::Backlog, vec![]);
        running.branch_name = Some("slashit/running".to_string());
        let (_tmp, _paths, app) = app_with(vec![parent.clone(), running.clone()], &[project_id]).await;
        let before = both_copies(&app, project_id, running.id).await;

        let error = set(&app, running.id, vec![parent.id]).await.expect_err("a checkout exists");
        assert!(error.contains("checkout"), "{error}");
        assert_eq!(both_copies(&app, project_id, running.id).await, before);
    }

    /// A reviewer the command refuses leaves the Task, in memory and on the
    /// board, as it was, and a run already started keeps the reviewer it
    /// started with. A valid change then applies to the Task but not to that run.
    #[tokio::test]
    async fn a_refused_reviewer_leaves_the_task_and_its_started_run_unchanged() {
        let project_id = Uuid::new_v4();
        // A resolved run is history; an unresolved one would refuse every edit.
        let mut running = task(project_id, "running", TaskStatus::Backlog, vec![]);
        running.reviewer_model = Some("sonnet".to_string());
        running.worker_handoff = Some(crate::domain::WorkerHandoff {
            review_mode: Default::default(),
            task_id: running.id,
            project_id,
            repository_id: None,
            run: Some(1),
            branch: None,
            start_head: None,
            stage: crate::domain::WorkerHandoffStage::ResolvedToAiReview {
                commit: "0000000".to_string(),
            },
            acceptance: None,
            review_mode_unproven: false,
            reviewer_model: Some("sonnet".to_string()),
        });
        let (_tmp, _paths, app) = app_with(vec![running.clone()], &[project_id]).await;
        let before = both_copies(&app, project_id, running.id).await;
        let edit = |reviewer: &str| UpdateTaskParams {
            task_id: running.id.to_string(),
            title: None,
            description: None,
            category: None,
            priority: None,
            complexity: None,
            impact: None,
            security_severity: None,
            model: None,
            reviewer_model: Some(reviewer.to_string()),
            provider: None,
            review_mode: None,
            planning_mode: None,
            dependencies: None,
        };

        for refused in ["default", "ollama/llama3.2:3b", "sonnet\nopus"] {
            let error = update_task(GuiMutation::untracked(), app.state(), edit(refused))
                .await
                .expect_err(refused);
            assert!(
                !error.is_empty(),
                "{refused:?} must be refused with a reason"
            );
            assert_eq!(
                both_copies(&app, project_id, running.id).await,
                before,
                "a refused reviewer {refused:?} must leave the Task and the board unchanged"
            );
        }

        update_task(GuiMutation::untracked(), app.state(), edit("opus"))
            .await
            .expect("a valid reviewer is written")
            .expect("the task exists");
        let (memory, disk) = both_copies(&app, project_id, running.id).await;
        assert_eq!(memory["reviewer_model"], "opus");
        assert_eq!(disk["reviewer_model"], "opus");
        assert_eq!(
            memory["worker_handoff"]["reviewer_model"], "sonnet",
            "the started run keeps the reviewer it started with"
        );
        assert_eq!(disk["worker_handoff"]["reviewer_model"], "sonnet");
    }

    /// An explicit Automatic review needs a reviewer in the same save. Clearing
    /// the reviewer of an Automatic Task is refused, but re-saving a Task whose
    /// review configuration does not change is not judged, so a legacy Task with
    /// no reviewer still saves its other fields.
    #[tokio::test]
    async fn an_automatic_review_needs_a_reviewer_only_when_the_save_asks_for_one() {
        use crate::domain::task::ReviewMode;
        let project_id = Uuid::new_v4();
        let mut manual = task(project_id, "manual", TaskStatus::Backlog, vec![]);
        manual.review_mode = ReviewMode::Manual;
        let mut legacy = task(project_id, "legacy", TaskStatus::Backlog, vec![]);
        legacy.review_mode = ReviewMode::Automatic;
        let mut reviewed = task(project_id, "reviewed", TaskStatus::Backlog, vec![]);
        reviewed.reviewer_model = Some("sonnet".to_string());
        let (manual_id, legacy_id, reviewed_id) = (manual.id, legacy.id, reviewed.id);
        let (_tmp, _paths, app) =
            app_with(vec![manual, legacy, reviewed], &[project_id]).await;
        let edit = |task_id: Uuid, title: &str, review_mode: Option<ReviewMode>, reviewer: Option<&str>| {
            UpdateTaskParams {
                task_id: task_id.to_string(),
                title: Some(title.to_string()),
                description: None,
                category: None,
                priority: None,
                complexity: None,
                impact: None,
                security_severity: None,
                model: None,
                reviewer_model: reviewer.map(str::to_string),
                provider: None,
                review_mode,
                planning_mode: None,
                dependencies: None,
            }
        };

        let error = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit(manual_id, "manual", Some(ReviewMode::Automatic), None),
        )
        .await
        .expect_err("an explicit Automatic without a reviewer is refused");
        assert!(error.contains("AI Reviewer"), "{error}");
        let (memory, disk) = both_copies(&app, project_id, manual_id).await;
        assert_eq!(memory["title"], "manual", "a refused save writes nothing");
        assert_eq!(disk["title"], "manual");

        // An unrelated update that names no review settings still saves a
        // legacy Automatic Task that has no reviewer.
        update_task(
            GuiMutation::untracked(),
            app.state(),
            edit(legacy_id, "legacy renamed", None, None),
        )
        .await
        .expect("an update that omits review settings still saves")
        .expect("the task exists");
        // Re-sending the stored Automatic configuration is an explicit request,
        // so it is refused without a reviewer.
        let error = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit(legacy_id, "legacy again", Some(ReviewMode::Automatic), None),
        )
        .await
        .expect_err("an explicit Automatic matching the stored one still needs a reviewer");
        assert!(error.contains("AI Reviewer"), "{error}");
        let (memory, disk) = both_copies(&app, project_id, legacy_id).await;
        assert_eq!(memory["title"], "legacy renamed");
        assert_eq!(disk["title"], "legacy renamed");

        let error = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit(reviewed_id, "reviewed", Some(ReviewMode::Automatic), Some("")),
        )
        .await
        .expect_err("clearing the reviewer of an Automatic Task is refused");
        assert!(error.contains("AI Reviewer"), "{error}");

        update_task(
            GuiMutation::untracked(),
            app.state(),
            edit(manual_id, "manual", Some(ReviewMode::Automatic), Some("opus")),
        )
        .await
        .expect("a reviewer in the same save makes the explicit Automatic valid")
        .expect("the task exists");
        assert_eq!(
            app.state::<crate::AppState>().task.tasks.read().await[&manual_id].review_mode,
            ReviewMode::Automatic,
        );
    }

    /// The `update_task` request the desktop form sends for an Edit save: every
    /// field present, and a review field null when the form did not change it.
    /// The regression is the explicit `reviewMode`/`reviewerModel` the form used
    /// to send on every save, which a legacy Task with no reviewer refuses.
    #[tokio::test]
    async fn the_desktop_edit_request_leaves_a_legacy_automatic_task_alone() {
        use crate::domain::task::ReviewMode;
        let project_id = Uuid::new_v4();
        let mut legacy = task(project_id, "legacy", TaskStatus::Backlog, vec![]);
        legacy.review_mode = ReviewMode::Automatic;
        let legacy_id = legacy.id;
        let (_tmp, _paths, app) = app_with(vec![legacy], &[project_id]).await;
        let gui_edit = |review_mode: serde_json::Value, reviewer: serde_json::Value| {
            serde_json::from_value::<UpdateTaskParams>(serde_json::json!({
                "taskId": legacy_id.to_string(),
                "title": "legacy renamed",
                "description": null,
                "category": "feature",
                "priority": "medium",
                "complexity": null,
                "impact": null,
                "securitySeverity": null,
                "model": "default",
                "reviewerModel": reviewer,
                "provider": "claude",
                "reviewMode": review_mode,
                "planningMode": false,
                "dependencies": null,
            }))
            .expect("the desktop request deserializes")
        };

        update_task(
            GuiMutation::untracked(),
            app.state(),
            gui_edit(serde_json::Value::Null, serde_json::Value::Null),
        )
        .await
        .expect("an unrelated Edit of a legacy Automatic Task without a reviewer saves")
        .expect("the task exists");
        let (memory, disk) = both_copies(&app, project_id, legacy_id).await;
        assert_eq!(memory["title"], "legacy renamed");
        assert_eq!(disk["title"], "legacy renamed");

        // The request the form sent before the fix names the stored Automatic
        // configuration as explicit, so the same Edit is refused.
        let error = update_task(
            GuiMutation::untracked(),
            app.state(),
            gui_edit(serde_json::json!("automatic"), serde_json::json!("")),
        )
        .await
        .expect_err("an explicit Automatic with no reviewer is refused");
        assert!(error.contains("AI Reviewer"), "{error}");
    }

    /// An Edit with every field unchanged except the ones a test names.
    fn edit_of(task_id: Uuid, model: Option<&str>, dependencies: Option<Vec<Uuid>>) -> UpdateTaskParams {
        UpdateTaskParams {
            task_id: task_id.to_string(),
            title: Some("renamed".to_string()),
            description: None,
            category: None,
            priority: None,
            complexity: None,
            impact: None,
            security_severity: None,
            model: model.map(str::to_string),
            reviewer_model: None,
            provider: None,
            review_mode: None,
            planning_mode: None,
            dependencies: dependencies.map(|ids| ids.iter().map(Uuid::to_string).collect()),
        }
    }

    /// An Edit's model is judged against the staged Task's provider. A Task that
    /// another write has already made an OpenCode Task refuses a Claude alias,
    /// and a Claude Task refuses a provider/model identifier.
    #[test]
    fn an_edit_judges_its_model_against_the_staged_provider() {
        let project_id = Uuid::new_v4();
        let mut child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        child.provider = CodingProvider::OpenCode;
        child.model = "ollama/llama3.2:3b".to_string();
        let id = child.id;
        let staged = HashMap::from([(id, child)]);

        let alias = edit_model(&staged, id, None, Some("sonnet")).expect_err("a Claude alias is not an OpenCode model");
        assert!(alias.contains("was not saved"), "{alias}");
        assert_eq!(edit_model(&staged, id, None, None), Ok(None), "an Edit naming nothing judges nothing");
        assert_eq!(
            edit_model(&staged, id, Some(CodingProvider::OpenCode), None),
            Ok(Some("ollama/llama3.2:3b".to_string())),
            "a provider named alone re-judges the stored model under it"
        );
        assert!(
            edit_model(&staged, id, Some(CodingProvider::Claude), None).is_err(),
            "switching to Claude refuses the stored OpenCode model"
        );
        assert_eq!(
            edit_model(&staged, Uuid::new_v4(), None, Some("sonnet")),
            Ok(None),
            "a Task absent from the staged map is left to the write's own checks"
        );
    }

    /// An Edit is one write: a refused model refuses its dependency and its
    /// title, and a refused dependency refuses the model. Each refusal leaves
    /// the Task unchanged in memory and on the board.
    #[tokio::test]
    async fn a_refused_part_of_an_edit_refuses_the_whole_edit() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(vec![parent.clone(), child.clone()], &[project_id]).await;
        let before = both_copies(&app, project_id, child.id).await;

        let bad_model = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(child.id, Some("son net"), Some(vec![parent.id])),
        )
        .await
        .expect_err("a malformed model is refused");
        assert!(bad_model.contains("was not saved"), "{bad_model}");
        assert_eq!(both_copies(&app, project_id, child.id).await, before, "no dependency, title or model is written");

        let bad_dependency = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(child.id, Some("opus"), Some(vec![child.id])),
        )
        .await
        .expect_err("a Task cannot depend on itself");
        assert!(!bad_dependency.is_empty(), "the refusal has a reason");
        assert_eq!(both_copies(&app, project_id, child.id).await, before, "no model or title is written either");
    }

    /// A valid Edit writes its dependency, model and title in the one write,
    /// to memory and to the board file alike.
    #[tokio::test]
    async fn a_valid_edit_writes_its_dependency_model_and_title_together() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) = app_with(vec![parent.clone(), child.clone()], &[project_id]).await;

        let updated = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(child.id, Some("opus"), Some(vec![parent.id])),
        )
        .await
        .expect("the edit is written")
        .expect("the task exists");
        assert_eq!(updated.dependencies, vec![parent.id]);
        assert_eq!(updated.model, "opus");

        let (memory, disk) = both_copies(&app, project_id, child.id).await;
        assert_eq!(memory["dependencies"], serde_json::json!([parent.id.to_string()]));
        assert_eq!(disk["dependencies"], serde_json::json!([parent.id.to_string()]));
        assert_eq!(disk["model"], "opus");
        assert_eq!(disk["title"], "renamed");
    }

    /// The checkout rule still refuses a dependency change in an Edit, and the
    /// model and title in that Edit are not written either.
    #[tokio::test]
    async fn an_edit_that_changes_a_checked_out_tasks_dependency_writes_nothing() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let mut running = task(project_id, "running", TaskStatus::Backlog, vec![]);
        running.branch_name = Some("slashit/running".to_string());
        let (_tmp, _paths, app) = app_with(vec![parent.clone(), running.clone()], &[project_id]).await;
        let before = both_copies(&app, project_id, running.id).await;

        let error = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(running.id, Some("opus"), Some(vec![parent.id])),
        )
        .await
        .expect_err("a checkout exists");
        assert!(error.contains("checkout"), "{error}");
        assert_eq!(both_copies(&app, project_id, running.id).await, before);
    }

    #[tokio::test]
    async fn a_recorded_dependency_survives_edits_that_do_not_name_it() {
        let project_id = Uuid::new_v4();
        let parent_a = task(project_id, "a", TaskStatus::Backlog, vec![]);
        let parent_b = task(project_id, "b", TaskStatus::Backlog, vec![]);
        let legacy = task(project_id, "legacy", TaskStatus::Backlog, vec![parent_a.id, parent_b.id]);
        let (_tmp, _paths, app) = app_with(vec![parent_a.clone(), parent_b.clone(), legacy.clone()], &[project_id]).await;

        update_task(
            GuiMutation::untracked(),
            app.state(),
            UpdateTaskParams {
                reviewer_model: None,
                task_id: legacy.id.to_string(),
                title: Some("renamed".to_string()),
                description: None,
                category: None,
                priority: None,
                complexity: None,
                impact: None,
                security_severity: None,
                model: None,
                provider: None,
                review_mode: None,
                planning_mode: None,
                dependencies: None,
            },
        )
        .await
        .expect("an unrelated edit is written")
        .expect("the task exists");

        let (memory, disk) = both_copies(&app, project_id, legacy.id).await;
        assert_eq!(memory["title"], "renamed");
        assert_eq!(disk["dependencies"], serde_json::json!([parent_a.id, parent_b.id]));
    }

    #[tokio::test]
    async fn a_multi_dependency_record_refuses_a_change_and_keeps_its_set() {
        let project_id = Uuid::new_v4();
        let parent_a = task(project_id, "a", TaskStatus::Backlog, vec![]);
        let parent_b = task(project_id, "b", TaskStatus::Backlog, vec![]);
        let legacy = task(project_id, "legacy", TaskStatus::Backlog, vec![parent_a.id, parent_b.id]);
        let (_tmp, _paths, app) = app_with(vec![parent_a.clone(), parent_b.clone(), legacy.clone()], &[project_id]).await;
        let before = both_copies(&app, project_id, legacy.id).await;

        for requested in [vec![], vec![parent_a.id]] {
            let error = set(&app, legacy.id, requested).await.expect_err("refused");
            assert!(error.contains("more than one dependency"), "{error}");
        }

        assert_eq!(both_copies(&app, project_id, legacy.id).await, before);
    }

    /// A removed Project's Task is read-only: a title edit, a metadata edit and
    /// a dependency edit are each refused, and the stored Task does not change.
    /// The control at the end shows the same title edit succeeds once the
    /// Project is active again, so the refusal is caused by the removal.
    #[tokio::test]
    async fn a_removed_projects_task_refuses_title_metadata_and_dependency_edits() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let (_tmp, _paths, app) =
            app_with(vec![parent.clone(), child.clone()], &[project_id]).await;
        let state = app.state::<crate::AppState>();
        state
            .project
            .projects
            .write()
            .await
            .get_mut(&project_id)
            .unwrap()
            .removed_at = Some(chrono::Utc::now());
        let before = both_copies(&app, project_id, child.id).await;

        let title = update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(child.id, None, None),
        )
        .await
        .expect_err("a title edit is refused for a removed Project");
        assert_eq!(title, crate::domain::project::PROJECT_REMOVED_REFUSAL);
        let metadata = update_task_metadata(
            GuiMutation::untracked(),
            app.state(),
            child.id.to_string(),
            None,
            Some(TaskPriority::High),
            None,
            None,
            None,
        )
        .await
        .expect_err("a metadata edit is refused for a removed Project");
        assert_eq!(metadata, crate::domain::project::PROJECT_REMOVED_REFUSAL);
        let dependency = set(&app, child.id, vec![parent.id])
            .await
            .expect_err("a dependency edit is refused");
        assert_eq!(dependency, crate::domain::project::PROJECT_REMOVED_REFUSAL);
        assert_eq!(
            both_copies(&app, project_id, child.id).await,
            before,
            "nothing was written"
        );

        state
            .project
            .projects
            .write()
            .await
            .get_mut(&project_id)
            .unwrap()
            .removed_at = None;
        update_task(
            GuiMutation::untracked(),
            app.state(),
            edit_of(child.id, None, None),
        )
        .await
        .expect("an active Project's Task is edited")
        .expect("the task exists");
    }

    #[tokio::test]
    async fn a_recorded_dependency_is_read_back_from_disk_by_a_new_process() {
        let project_id = Uuid::new_v4();
        let parent = task(project_id, "parent", TaskStatus::Backlog, vec![]);
        let child = task(project_id, "child", TaskStatus::Backlog, vec![]);
        let (_tmp, paths, app) = app_with(vec![parent.clone(), child.clone()], &[project_id]).await;
        set(&app, child.id, vec![parent.id]).await.expect("set");

        let restarted = Storage::with_paths((*paths).clone());
        let on_disk = restarted
            .load_project_tasks(project_id)
            .expect("the board must be readable")
            .into_iter()
            .find(|t| t.id == child.id)
            .expect("the task must be on disk");
        assert_eq!(on_disk.dependencies, vec![parent.id]);
    }
}

#[cfg(test)]
mod issue_reference_write_tests {
    use super::*;
    use crate::config::paths::AppPaths;
    use crate::domain::github_issue_link::{attach_github_issue, parse_issue_url};
    use crate::test_helpers::create_test_task;

    fn issue_ref(repo: &str, number: u32) -> ExternalRef {
        ExternalRef::GithubIssue {
            url: format!("https://github.com/{repo}/issues/{number}"),
            number,
            repo: repo.to_string(),
            state: Some("OPEN".to_string()),
        }
    }

    /// One Task on a real board in a temporary directory: held in memory the
    /// way the application holds it, and saved so a start reads it back.
    struct Board {
        _dir: tempfile::TempDir,
        tasks: crate::lifecycle::Tasks,
        storage: crate::config::Storage,
        locks: crate::lifecycle::TaskLifecycleLocks,
        project_id: Uuid,
        task_id: Uuid,
    }

    impl Board {
        async fn new(task: Task) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let root = dir.path();
            for name in ["config", "data"] {
                std::fs::create_dir_all(root.join(name)).unwrap();
            }
            let storage = crate::config::Storage::with_paths(AppPaths::with_roots(
                root.join("config"),
                root.join("data"),
                root.join("cache"),
                root.join("runtime"),
            ));
            let (project_id, task_id) = (task.project_id, task.id);
            storage
                .save_project_tasks(project_id, std::slice::from_ref(&task))
                .unwrap();
            Self {
                _dir: dir,
                tasks: Arc::new(RwLock::new(HashMap::from([(task_id, task)]))),
                storage,
                locks: crate::lifecycle::TaskLifecycleLocks::new(),
                project_id,
                task_id,
            }
        }

        /// The Task as the next start reads it from disk, legacy migration included.
        fn reloaded(&self) -> Task {
            self.storage
                .load_project_tasks(self.project_id)
                .unwrap()
                .into_iter()
                .find(|t| t.id == self.task_id)
                .unwrap()
        }
    }

    /// Finding 6: a link refused inside the write must not rewrite the Task.
    #[tokio::test]
    async fn a_link_refused_inside_the_write_leaves_the_record_and_its_timestamp_alone() {
        let issue = parse_issue_url("https://github.com/o/r/issues/7").unwrap();
        let mut task = create_test_task("linked");
        attach_github_issue(&mut task, &issue, "OPEN").unwrap();
        let board = Board::new(task).await;
        let before = board.reloaded();

        // The repeated-link check ran before the GitHub read; a link that landed
        // in between is refused here, under the write.
        let refusal = attach_github_issue_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            &issue,
            "CLOSED",
        )
        .await
        .unwrap_err();
        assert!(refusal.contains("already links issue #7"), "{refusal}");

        let after = board.reloaded();
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(
            serde_json::to_string(&after).unwrap(),
            serde_json::to_string(&before).unwrap()
        );
        let in_memory = board.tasks.read().await[&board.task_id].clone();
        assert_eq!(in_memory.updated_at, before.updated_at);
    }

    /// Finding 4: the reference removed is the one the caller chose, never
    /// whatever now sits at its index.
    #[tokio::test]
    async fn a_removal_refuses_when_the_reference_at_the_index_is_not_the_chosen_one() {
        let mut task = create_test_task("refs");
        // The caller chose `o/r#3` while it sat at index 1. Another reference
        // then took index 1, so index 1 is now `o/r#2`.
        task.external_refs = vec![issue_ref("o/r", 1), issue_ref("o/r", 2), issue_ref("o/r", 3)];
        let board = Board::new(task).await;

        let refusal = remove_external_ref_chosen_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            1,
            &issue_ref("o/r", 3),
        )
        .await;
        assert!(refusal.is_err(), "{refusal:?}");
        assert_eq!(
            board.reloaded().external_refs,
            vec![issue_ref("o/r", 1), issue_ref("o/r", 2), issue_ref("o/r", 3)]
        );
    }

    #[tokio::test]
    async fn a_removal_takes_the_reference_the_caller_chose() {
        let mut task = create_test_task("refs");
        task.external_refs = vec![issue_ref("o/r", 1), issue_ref("o/r", 2), issue_ref("o/r", 3)];
        let board = Board::new(task).await;

        let updated = remove_external_ref_chosen_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            1,
            &issue_ref("o/r", 2),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(updated.external_refs, vec![issue_ref("o/r", 1), issue_ref("o/r", 3)]);
        assert_eq!(board.reloaded().external_refs, updated.external_refs);
    }

    /// Deletes the Task right after the next conditional write releases its
    /// lock, the gap in which the caller used to look the Task up again.
    /// Returns a flag the hook sets when it has run, so a test can prove the
    /// delete landed in the gap rather than passing on the injected failure alone.
    fn delete_task_after_the_next_write(
        tasks: &crate::lifecycle::Tasks,
        task_id: Uuid,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let tasks = tasks.clone();
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        crate::lifecycle::AFTER_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                tasks
                    .try_write()
                    .expect("the write has released the lock")
                    .remove(&task_id);
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        });
        ran
    }

    /// Whether the seam's delete ran, as the test must assert before it trusts
    /// the outcome it observed.
    fn assert_the_delete_landed(ran: &std::sync::atomic::AtomicBool) {
        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "the delete must land in the gap before the outcome is read"
        );
    }

    #[tokio::test]
    async fn a_link_that_fails_to_persist_is_reported_even_if_the_task_is_deleted_at_once() {
        let issue = parse_issue_url("https://github.com/o/r/issues/7").unwrap();
        let board = Board::new(create_test_task("linked then deleted")).await;
        let _fault = slashit_durable_fs::fault::fail_at(
            slashit_durable_fs::Stage::Replace,
            std::io::ErrorKind::Other,
        );
        let ran = delete_task_after_the_next_write(&board.tasks, board.task_id);

        let result = attach_github_issue_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            &issue,
            "OPEN",
        )
        .await;

        assert_the_delete_landed(&ran);
        assert!(
            result.is_err(),
            "a failed write must be reported, got {result:?}"
        );
        assert!(
            board.reloaded().external_refs.is_empty(),
            "the failed write left the record alone"
        );
    }

    #[tokio::test]
    async fn a_link_published_but_not_durable_is_reported_even_if_the_task_is_deleted_at_once() {
        let issue = parse_issue_url("https://github.com/o/r/issues/7").unwrap();
        let board = Board::new(create_test_task("linked then deleted")).await;
        let _fault = slashit_durable_fs::fault::fail_at(
            slashit_durable_fs::Stage::SyncDirectory,
            std::io::ErrorKind::Other,
        );
        let ran = delete_task_after_the_next_write(&board.tasks, board.task_id);

        let result = attach_github_issue_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            &issue,
            "OPEN",
        )
        .await;

        assert_the_delete_landed(&ran);
        assert!(
            result.is_err(),
            "an unconfirmed write must be reported, got {result:?}"
        );
    }

    #[tokio::test]
    async fn an_unlink_that_fails_to_persist_is_reported_even_if_the_task_is_deleted_at_once() {
        let mut task = create_test_task("unlinked then deleted");
        task.external_refs = vec![issue_ref("o/r", 7)];
        let board = Board::new(task).await;
        let _fault = slashit_durable_fs::fault::fail_at(
            slashit_durable_fs::Stage::Replace,
            std::io::ErrorKind::Other,
        );
        let ran = delete_task_after_the_next_write(&board.tasks, board.task_id);

        let result = remove_external_ref_chosen_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            0,
            &issue_ref("o/r", 7),
        )
        .await;

        assert_the_delete_landed(&ran);
        assert!(
            result.is_err(),
            "a failed write must be reported, got {result:?}"
        );
        assert_eq!(board.reloaded().external_refs, vec![issue_ref("o/r", 7)]);
    }

    /// A dependency write that the disk refuses is reported, even when a delete
    /// lands in the gap before the outcome is read. The lease already keeps a
    /// delete out of this gap in production; the test does not rely on it.
    #[tokio::test]
    async fn a_dependency_write_that_fails_is_reported_even_if_the_task_is_deleted_at_once() {
        let board = Board::new(create_test_task("dependent")).await;
        // A dependency absent from the Project is refused before any write, so
        // the named Task must be on the board for the write to be attempted.
        let mut dependency = create_test_task("dependency");
        dependency.project_id = board.project_id;
        let dependency_id = dependency.id;
        {
            let mut tasks = board.tasks.write().await;
            tasks.insert(dependency_id, dependency);
            let all: Vec<Task> = tasks.values().cloned().collect();
            board
                .storage
                .save_project_tasks(board.project_id, &all)
                .unwrap();
        }
        let _fault = slashit_durable_fs::fault::fail_at(
            slashit_durable_fs::Stage::Replace,
            std::io::ErrorKind::Other,
        );
        let ran = delete_task_after_the_next_write(&board.tasks, board.task_id);

        let result = set_task_dependencies_via(
            &board.tasks,
            &tokio::sync::RwLock::new(std::collections::HashMap::new()),
            &board.storage,
            &board.locks,
            board.task_id,
            vec![dependency_id.to_string()],
        )
        .await;

        assert_the_delete_landed(&ran);
        assert!(
            result.is_err(),
            "a failed write must be reported, got {result:?}"
        );
        assert!(board.reloaded().dependencies.is_empty());
    }

    #[tokio::test]
    async fn a_task_absent_before_the_link_begins_is_still_answered_as_absent() {
        let issue = parse_issue_url("https://github.com/o/r/issues/7").unwrap();
        let board = Board::new(create_test_task("gone")).await;
        board.tasks.write().await.remove(&board.task_id);

        let result = attach_github_issue_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            &issue,
            "OPEN",
        )
        .await;

        assert!(matches!(result, Ok(None)), "{result:?}");
    }

    #[tokio::test]
    async fn a_task_absent_before_the_unlink_begins_is_still_answered_as_absent() {
        let mut task = create_test_task("gone");
        task.external_refs = vec![issue_ref("o/r", 7)];
        let board = Board::new(task).await;
        board.tasks.write().await.remove(&board.task_id);

        let result = remove_external_ref_chosen_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            0,
            &issue_ref("o/r", 7),
        )
        .await;

        assert!(matches!(result, Ok(None)), "{result:?}");
    }

    /// The generic command is registered with the webview, and it must not
    /// store a second row for an Issue the Task already holds.
    #[tokio::test]
    async fn the_generic_reference_command_refuses_a_second_row_for_a_held_issue() {
        let board = Board::new(create_test_task("generic")).await;
        let held = issue_ref("o/r", 7);
        add_external_ref_serialized(&board.tasks, &board.storage, board.task_id, held.clone())
            .await
            .unwrap();

        let before = serde_json::to_value(board.reloaded()).unwrap();

        let second =
            add_external_ref_serialized(&board.tasks, &board.storage, board.task_id, held.clone())
                .await;

        assert!(
            second
                .as_ref()
                .is_err_and(|m| m.contains("already links issue #7")),
            "{second:?}"
        );
        assert_eq!(board.reloaded().external_refs, vec![held]);
        assert_eq!(
            serde_json::to_value(board.reloaded()).unwrap(),
            before,
            "a refused reference rewrites nothing, not even updated_at"
        );
    }

    /// A reference the disk refuses is reported, even when a delete lands in
    /// the gap before the outcome is read.
    #[tokio::test]
    async fn a_reference_that_fails_to_persist_is_reported_even_if_the_task_is_deleted_at_once() {
        let board = Board::new(create_test_task("generic")).await;
        let _fault = slashit_durable_fs::fault::fail_at(
            slashit_durable_fs::Stage::Replace,
            std::io::ErrorKind::Other,
        );
        let ran = delete_task_after_the_next_write(&board.tasks, board.task_id);

        let result = add_external_ref_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            issue_ref("o/r", 7),
        )
        .await;

        assert_the_delete_landed(&ran);
        assert!(
            result.is_err(),
            "a failed write must be reported, got {result:?}"
        );
        assert!(board.reloaded().external_refs.is_empty());
    }

    #[tokio::test]
    async fn a_reference_for_a_task_absent_before_the_add_is_still_answered_as_absent() {
        let board = Board::new(create_test_task("gone")).await;
        board.tasks.write().await.remove(&board.task_id);

        let result = add_external_ref_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            issue_ref("o/r", 7),
        )
        .await;

        assert!(matches!(result, Ok(None)), "{result:?}");
    }

    #[tokio::test]
    async fn the_generic_reference_command_refuses_the_same_issue_in_another_case() {
        let board = Board::new(create_test_task("generic")).await;
        add_external_ref_serialized(
            &board.tasks,
            &board.storage,
            board.task_id,
            issue_ref("o/r", 7),
        )
        .await
        .unwrap();
        let upper = ExternalRef::GithubIssue {
            url: "https://github.com/O/R/issues/7".to_string(),
            number: 7,
            repo: "O/R".to_string(),
            state: Some("OPEN".to_string()),
        };

        let result =
            add_external_ref_serialized(&board.tasks, &board.storage, board.task_id, upper).await;

        assert!(result.is_err(), "{result:?}");
        assert_eq!(board.reloaded().external_refs, vec![issue_ref("o/r", 7)]);
    }

    /// Genuinely distinct Issues, including the same number in another
    /// repository, are still stored.
    #[tokio::test]
    async fn the_generic_reference_command_keeps_distinct_issues() {
        let board = Board::new(create_test_task("generic")).await;
        let refs = vec![
            issue_ref("o/r", 7),
            issue_ref("o/r", 8),
            issue_ref("other/r", 7),
        ];
        for reference in &refs {
            add_external_ref_serialized(
                &board.tasks,
                &board.storage,
                board.task_id,
                reference.clone(),
            )
            .await
            .unwrap();
        }

        assert_eq!(board.reloaded().external_refs, refs);
    }

    /// Finding 2: unlinking the Issue also clears the legacy field that names
    /// it, so the next start does not migrate it back.
    #[tokio::test]
    async fn unlinking_the_last_issue_does_not_bring_it_back_from_the_legacy_field() {
        let mut task = create_test_task("legacy");
        task.github_issue_url = Some("https://github.com/o/r/issues/7".to_string());
        task.external_refs = vec![issue_ref("o/r", 7)];
        let board = Board::new(task).await;

        let updated = remove_external_ref_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            0,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(updated.external_refs.is_empty());
        assert_eq!(updated.github_issue_url, None);

        let reloaded = board.reloaded();
        assert!(reloaded.external_refs.is_empty(), "{:?}", reloaded.external_refs);
        assert_eq!(reloaded.github_issue_url, None);
    }

    /// The legacy field that names a different Issue is another link and stays.
    #[tokio::test]
    async fn unlinking_an_issue_keeps_a_legacy_field_that_names_another_issue() {
        let mut task = create_test_task("legacy other");
        task.github_issue_url = Some("https://github.com/o/r/issues/8".to_string());
        task.external_refs = vec![issue_ref("o/r", 7)];
        let board = Board::new(task).await;

        let updated = remove_external_ref_serialized(
            &board.tasks,
            &board.storage,
            &board.locks,
            board.task_id,
            0,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            updated.github_issue_url.as_deref(),
            Some("https://github.com/o/r/issues/8")
        );
    }
}
