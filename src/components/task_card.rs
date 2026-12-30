// SPDX-License-Identifier: MPL-2.0
use leptos::prelude::*;
use crate::components::attention::{AttentionChip, DeliveringChip};
use crate::components::pending_requests::RequestChips;
use crate::components::task_live::{project_run, RunBadge};
use crate::models::{AgentStatus, AttentionReason, Task, TaskStatus, TaskCategory, TaskPriority, TaskPhase, QaStatus, ExternalRef, HumanReviewDecision};

/// The eight-character form of a Task ID shown on cards and in the drawer.
/// The CLI accepts the same prefix.
pub fn short_task_id(id: &uuid::Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

/// A discreet short Task ID with a button that copies the full UUID.
///
/// The button lives inside the draggable, clickable card, so it stops its own
/// click and cancels a drag that starts on it.
#[component]
pub fn TaskIdCopy(task_id: uuid::Uuid) -> impl IntoView {
    let full = task_id.to_string();
    let short = short_task_id(&task_id);
    let on_click = {
        let full = full.clone();
        move |e: web_sys::MouseEvent| {
            e.stop_propagation();
            e.prevent_default();
            let full = full.clone();
            leptos::task::spawn_local(async move {
                match crate::services::clipboard_service::write_text(&full).await {
                    Ok(()) => crate::components::toast::success("Task ID copied".to_string()),
                    Err(error) => crate::components::toast::error(format!("Could not copy Task ID: {error}")),
                }
            });
        }
    };
    view! {
        <span class="inline-flex items-center gap-1 text-[10px] text-white/30 font-mono">
            <span data-testid="task-short-id">{short.clone()}</span>
            <button
                type="button"
                data-testid="task-copy-id"
                class="p-0.5 rounded hover:bg-white/10 hover:text-white/70"
                aria-label=format!("Copy full Task ID {full}")
                title="Copy full Task ID"
                draggable="false"
                on:click=on_click
                on:dragstart=move |e: web_sys::DragEvent| {
                    e.prevent_default();
                    e.stop_propagation();
                }
                on:mousedown=move |e: web_sys::MouseEvent| e.stop_propagation()
            >
                <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor" aria-hidden="true">
                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M8 16H6a2 2 0 01-2-2V6a2 2 0 012-2h8a2 2 0 012 2v2m-6 12h8a2 2 0 002-2v-8a2 2 0 00-2-2h-8a2 2 0 00-2 2v8a2 2 0 002 2z" />
                </svg>
            </button>
        </span>
    }
}

#[cfg(test)]
mod short_id_tests {
    use super::short_task_id;

    #[test]
    fn short_id_is_the_first_eight_hex_characters() {
        let id = uuid::Uuid::parse_str("6f96fefa-1234-4abc-8def-000000000003").unwrap();
        assert_eq!(short_task_id(&id), "6f96fefa");
    }
}

/// What a Board card's progress region shows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CardProgress {
    /// Nothing: the Task is not being worked on, so it has no progress to show.
    Hidden,
    /// The Task reports its own progress while it runs.
    Measured(u8),
    /// The Task is running but has reported no progress yet.
    Indeterminate,
}

/// Progress belongs to active execution only. An inactive Task shows no
/// percentage at all. A running one shows a percentage only when it is backed
/// by measurement: a Worker reports it while Planning or Coding. The QA Review
/// and QA Fixing phases carry a fixed phase estimate (80% at hand-off) rather
/// than measured progress, and an auxiliary run such as PR-comment analysis on
/// a Complete Task reports none of its own, so those show an indeterminate bar.
///
/// "Running" means any run the card's badge reports as working, so an
/// auxiliary run keeps its progress region visible. Only the lifecycle phase
/// phase indicator is gated separately (see `phase_indicator_visible`).
pub(crate) fn card_progress(run: Option<RunBadge>, phase: &TaskPhase, progress: u8) -> CardProgress {
    let measured = matches!(phase, TaskPhase::Planning | TaskPhase::Coding);
    match run {
        None => CardProgress::Hidden,
        Some(_) if measured && progress > 0 => CardProgress::Measured(progress),
        Some(_) => CardProgress::Indeterminate,
    }
}

/// The label of a Task's run badge. A working run on an active lifecycle phase
/// names that phase ("Planning", "Coding", "AI Review", "Fixing") in place of a
/// generic "Working", so one badge says both that the Task runs and what it is
/// doing. Without a useful phase it stays "Working"; Starting and Stopping keep
/// their own labels.
pub(crate) fn run_badge_text(badge: RunBadge, phase: &TaskPhase) -> &'static str {
    match (badge, phase) {
        (RunBadge::Working, TaskPhase::Planning) => "Planning",
        (RunBadge::Working, TaskPhase::Coding) => "Coding",
        (RunBadge::Working, TaskPhase::QaReview) => "AI Review",
        (RunBadge::Working, TaskPhase::QaFixing) => "Fixing",
        _ => badge.label(),
    }
}

/// Whether the lifecycle phase indicator is shown beside a run badge. Idle
/// says nothing the column does not, and an active phase is already named by
/// the Working badge (see `run_badge_text`).
pub(crate) fn phase_indicator_visible(phase: &TaskPhase, badge: Option<RunBadge>) -> bool {
    match phase {
        TaskPhase::Idle => false,
        p if phase_is_active(p) => badge != Some(RunBadge::Working),
        _ => true,
    }
}

/// Progress for places with no live run, such as the List: a percentage only
/// for an in-progress Task in a phase where the Worker reports one.
pub(crate) fn listed_progress(status: &TaskStatus, phase: &TaskPhase, progress: u8) -> Option<u8> {
    (*status == TaskStatus::InProgress && matches!(phase, TaskPhase::Planning | TaskPhase::Coding) && progress > 0)
        .then_some(progress)
}

/// A Task's progress as one shared presentation: nothing, a measured bar, or an
/// indeterminate bar. The bar moves only while the run is working.
#[component]
pub(crate) fn TaskProgress(
    progress: CardProgress,
    #[prop(default = false)] animate: bool,
) -> impl IntoView {
    match progress {
        CardProgress::Hidden => ().into_any(),
        CardProgress::Measured(progress) => view! {
            <div data-testid="task-progress"><CompactProgressBar progress=progress animate=animate /></div>
        }.into_any(),
        CardProgress::Indeterminate => view! { <IndeterminateProgressBar animate=animate /> }.into_any(),
    }
}

/// Compact task card designed to fit well within Kanban columns
/// Inspired by Auto Claude's clean, modern design
#[component]
pub fn TaskCard(
    task: Task,
    /// The agent's current one-line activity, for a task that is running.
    #[prop(default = None)]
    activity: Option<Signal<Option<String>>>,
    /// The run SlashIt owns for this task, if any. The card says a task is
    /// working only from this, never from the task's status.
    #[prop(default = None)]
    run: Option<Signal<Option<AgentStatus>>>,
    /// Show only the title, priority, and what needs the user and the run's
    /// state, on one line. Read live, so a density switch changes this card in
    /// place rather than rebuilding it.
    #[prop(into)]
    compact: Signal<bool>,
) -> impl IntoView {
    let is_stuck = task.stuck_since.is_some();
    let show_review = matches!(task.status, TaskStatus::AiReview | TaskStatus::HumanReview);

    // The record is fixed for this card; whether its pull request is being
    // opened right now is not, so both answers are kept and chosen live.
    let task_id = task.id;
    let attention_idle = task.needs_you(false);
    let attention_delivering = task.needs_you(true);
    let delivering = move || crate::components::attention::delivery_in_flight(task_id);
    // An approval whose pull request was not created must not read as a
    // success: the amber chip is the card's signal, not a green "Approved".
    let pr_not_created = attention_idle == Some(AttentionReason::PrNotCreated);
    let task_status_in_review = task.status == TaskStatus::HumanReview;
    // "Needs you" as the card shows it: the delivery state wins while a PR is opened.
    let attention = Signal::derive(move || if delivering() { attention_delivering } else { attention_idle });
    let badge = move || project_run(run.and_then(|run| run.get()).as_ref(), attention.get());

    // The run's label as a signal, so the detailed phase row and the progress
    // region follow a run starting or stopping without rebuilding the card.
    let run_badge = Signal::derive(badge);
    let overall_progress = task.overall_progress;

    let card_class = move || {
        if compact.get() {
            return "flex flex-col gap-1 rounded-lg px-2.5 py-1.5 pr-8 bg-[#12121a] border border-white/[0.06] cursor-pointer".to_string();
        }
        let mut classes = vec![
            "relative rounded-xl p-3.5 transition-all duration-200 cursor-pointer".to_string(),
            "bg-[#12121a] border border-white/[0.06]".to_string(),
        ];

        if badge().is_some() {
            classes.push("border-blue-500/30 shadow-[0_0_15px_rgba(59,130,246,0.1)]".to_string());
        } else if is_stuck {
            classes.push("border-amber-500/30 shadow-[0_0_15px_rgba(245,158,11,0.1)]".to_string());
        }

        classes.join(" ")
    };

    // The card's root is the same node in both densities; only its content switches.
    view! {
        <div
            data-testid="task-card"
            data-density=move || if compact.get() { "compact" } else { "detailed" }
            class=card_class
        >
        {move || if compact.get() {
            view! { <CompactTaskCardContent task=task.clone() badge=run_badge attention=attention /> }.into_any()
        } else {
            let progress_phase = task.phase.clone();
            let badge_phase = task.phase.clone();
            let indicator_phase = task.phase.clone();
            view! {
                <div class="contents">
            // Running indicator (subtle glow bar at top)
            {move || badge().map(|_| view! {
                <div class="absolute top-0 left-2 right-2 h-0.5 bg-gradient-to-r from-blue-500 via-blue-400 to-blue-500 rounded-full"></div>
            })}
            
            // Stuck indicator
            {is_stuck.then(|| view! {
                <div class="absolute top-0 left-2 right-2 h-0.5 bg-gradient-to-r from-amber-500 via-amber-400 to-amber-500 rounded-full"></div>
            })}

            // Title - clean and prominent
            <h4 data-testid="task-title" title=task.title.clone() class="font-medium text-white/90 text-[13px] leading-snug mb-1 pr-6 line-clamp-2">
                {task.title.clone()}
            </h4>
            <div class="mb-2.5"><TaskIdCopy task_id=task.id /></div>

            // Needs you: first thing after the title, so it reads even when
            // the column's own colour is off-screen.
            {move || {
                let reason = attention.get();
                let show_delivering = delivering() && task_status_in_review;
                (reason.is_some() || show_delivering).then(|| view! {
                    <div class="flex flex-wrap items-center gap-1.5 mb-2">
                        {reason.map(|reason| view! { <AttentionChip reason=reason /> })}
                        {show_delivering.then(|| view! { <DeliveringChip /> })}
                    </div>
                })
            }}

            // What an agent is asking a person, each opening its request.
            <div class="flex flex-wrap items-center gap-1.5 mb-2 empty:hidden">
                <RequestChips task_id=task_id />
            </div>

            // Badges row: Category + Priority (smaller, more subtle)
            <div class="flex items-center gap-1.5 mb-2.5">
                <CategoryBadge category=task.category.clone() />
                <PriorityBadge priority=task.priority.clone() />
                {move || badge().map(|badge| view! { <RunBadgeLabel badge=badge phase=badge_phase.clone() pulse=false /> })}
            </div>

            // What the agent is doing right now, in one line.
            {activity.map(|activity| move || activity.get().filter(|_| badge() == Some(RunBadge::Working)).map(|text| {
                let title = text.clone();
                view! {
                    <p data-testid="task-activity" class="mb-2 text-[11px] text-blue-300/80 truncate" title=title>
                        {text}
                    </p>
                }
            }))}

            // Progress only while the Task is being worked on; an idle Task has none.
            // This bar is the card's one animated indicator, and it moves only while working.
            {move || {
                let run = run_badge.get();
                view! { <TaskProgress progress=card_progress(run, &progress_phase, overall_progress) animate=run_pulses(run) /> }
            }}

            // Phase + subtasks inline. The phase is hidden when the run badge or the column already says it.
            <div class="flex items-center justify-between mt-2.5">
                {move || phase_indicator_visible(&indicator_phase, run_badge.get()).then(|| view! {
                    <CompactPhaseIndicator phase=indicator_phase.clone() pulse=false />
                })}
                <div class="flex items-center gap-2 text-[10px]">
                    {(!task.subtasks.is_empty()).then(|| {
                        let completed = task.subtasks.iter().filter(|s| s.completed).count();
                        let total = task.subtasks.len();
                        view! {
                            <span class="flex items-center gap-1 text-white/40">
                                <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M9 5H7a2 2 0 00-2 2v12a2 2 0 002 2h10a2 2 0 002-2V7a2 2 0 00-2-2h-2M9 5a2 2 0 002 2h2a2 2 0 002-2M9 5a2 2 0 012-2h2a2 2 0 012 2m-6 9l2 2 4-4" />
                                </svg>
                                {format!("{}/{}", completed, total)}
                            </span>
                        }
                    })}
                    {(!task.dependencies.is_empty()).then(|| view! {
                        <span class="flex items-center gap-1 text-white/40">
                            <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M13.828 10.172a4 4 0 00-5.656 0l-4 4a4 4 0 105.656 5.656l1.102-1.101m-.758-4.899a4 4 0 005.656 0l4-4a4 4 0 00-5.656-5.656l-1.1 1.1" />
                            </svg>
                            {task.dependencies.len()}
                        </span>
                    })}
                </div>
            </div>

            // External references (issues, PRs, tickets)
            {(!task.external_refs.is_empty()).then(|| {
                let refs = task.external_refs.clone();
                view! {
                    <div class="flex items-center gap-1.5 mt-2.5 pt-2.5 border-t border-white/[0.04] flex-wrap">
                        {refs.into_iter().map(|ext_ref| {
                            view! { <ExternalRefBadge ext_ref=ext_ref /> }
                        }).collect_view()}
                    </div>
                }
            })}

            // Fallback for old tasks without external_refs migrated
            {(task.external_refs.is_empty() && (task.github_issue_url.is_some() || task.pr_url.is_some())).then(|| {
                let issue_url = task.github_issue_url.clone();
                let pr_url = task.pr_url.clone();
                view! {
                    <div class="flex items-center gap-1.5 mt-2.5 pt-2.5 border-t border-white/[0.04]">
                        {issue_url.map(|url| view! {
                            <a
                                href=url
                                target="_blank"
                                class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-white/[0.04] text-white/50 hover:bg-white/10 hover:text-white/80 transition-colors"
                                on:click=move |e: web_sys::MouseEvent| e.stop_propagation()
                            >
                                <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 8v4m0 4h.01M21 12a9 9 0 11-18 0 9 9 0 0118 0z" />
                                </svg>
                                "Issue"
                            </a>
                        })}
                        {pr_url.map(|url| view! {
                            <a
                                href=url
                                target="_blank"
                                class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-green-500/10 text-green-400 hover:bg-green-500/20 transition-colors"
                                on:click=move |e: web_sys::MouseEvent| e.stop_propagation()
                            >
                                <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M8 9l3 3-3 3m5 0h3M5 20h14a2 2 0 002-2V6a2 2 0 00-2-2H5a2 2 0 00-2 2v12a2 2 0 002 2z" />
                                </svg>
                                "PR"
                            </a>
                        })}
                    </div>
                }
            })}

            // Review status - compact and clean
            {show_review.then(|| view! {
                <div class="mt-2.5 pt-2.5 border-t border-white/[0.04] space-y-1.5">
                    {crate::components::task_review::no_verdict_label(&task.activity)
                        .filter(|_| task_status_in_review && task.qa_signoff.is_none())
                        .map(|label| view! {
                            <div data-testid="task-card-no-verdict" class="flex items-center gap-1.5 text-[10px] px-2 py-1 rounded-md bg-white/[0.06] text-white/60">
                                <span>{label}</span>
                            </div>
                        })}
                    {task.qa_signoff.as_ref().map(|qa| view! {
                        <div class=format!(
                            "flex items-center gap-1.5 text-[10px] px-2 py-1 rounded-md {}",
                            if matches!(qa.status, QaStatus::Approved) {
                                "bg-green-500/10 text-green-400"
                            } else {
                                "bg-yellow-500/10 text-yellow-400"
                            }
                        )>
                            <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M9 5H7a2 2 0 00-2 2v12a2 2 0 002 2h10a2 2 0 002-2V7a2 2 0 00-2-2h-2M9 5a2 2 0 002 2h2a2 2 0 002-2M9 5a2 2 0 012-2h2a2 2 0 012 2m-6 9l2 2 4-4" />
                            </svg>
                            <span>{crate::components::task_review::ai_review_label(&qa.status)}</span>
                        </div>
                    })}
                    {task.human_review.current_decision().filter(|_| !pr_not_created).map(|decision| {
                        let approved = decision.decision == HumanReviewDecision::Approved;
                        view! {
                            <div
                                data-testid="task-card-human-decision"
                                class=format!(
                                    "flex items-center gap-1.5 text-[10px] px-2 py-1 rounded-md {}",
                                    if approved {
                                        "bg-green-500/10 text-green-400"
                                    } else {
                                        "bg-amber-500/10 text-amber-300"
                                    }
                                )
                            >
                                <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M16 7a4 4 0 11-8 0 4 4 0 018 0zM12 14a7 7 0 00-7 7h14a7 7 0 00-7-7z" />
                                </svg>
                                <span>{if approved { "Approved" } else { "Changes requested" }}</span>
                            </div>
                        }
                    })}
                </div>
            })}

            // Error message - show when task has error
            {task.error_message.as_ref().map(|msg| {
                let msg = msg.clone();
                view! {
                    <div class="mt-2.5 pt-2.5 border-t border-white/[0.04]">
                        <div class="flex items-start gap-1.5 px-2 py-1.5 rounded-md bg-red-500/10 text-[10px] text-red-400">
                            <svg class="w-3 h-3 mt-0.5 flex-shrink-0" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 9v2m0 4h.01m-6.938 4h13.856c1.54 0 2.502-1.667 1.732-2.5L13.732 4c-.77-.833-1.964-.833-2.732 0L4.082 16.5c-.77.833.192 2.5 1.732 2.5z" />
                            </svg>
                            <span class="line-clamp-3">{msg}</span>
                        </div>
                    </div>
                }
            })}

            // Model tag - cleaner bottom section
            <div class="flex items-center gap-1.5 mt-2.5 pt-2.5 border-t border-white/[0.04]">
                <span class="px-2 py-0.5 rounded-md bg-white/[0.04] text-[10px] text-white/40 font-mono truncate max-w-[90px]">
                    {if task.model == "default" || task.model.is_empty() { "auto".to_string() } else { task.model.clone() }}
                </span>
                {task.planning_mode.then(|| view! {
                    <span class="px-2 py-0.5 rounded-md bg-purple-500/10 text-[10px] text-purple-400">"Plan"</span>
                })}
                {task.branch_name.as_ref().map(|branch| {
                    view! {
                        <span class="px-2 py-0.5 rounded-md bg-cyan-500/10 text-[10px] text-cyan-400 font-mono truncate max-w-[100px]" title=branch.clone()>
                            {branch.clone()}
                        </span>
                    }
                })}
                {task.worktree_path.as_ref().map(|_| {
                    view! {
                        <span class="px-1.5 py-0.5 rounded-md bg-green-500/10 text-[10px] text-green-400">"WT"</span>
                    }
                })}
            </div>
                </div>
            }.into_any()
        }}
        </div>
    }
}

/// What a compact card shows: the title, and the priority as its metadata.
/// The column already names the status, so the card does not repeat it.
#[derive(Debug, PartialEq, Eq)]
struct CompactCardLine {
    title: String,
    priority: &'static str,
}

impl CompactCardLine {
    fn of(task: &Task) -> Self {
        Self {
            title: task.title.clone(),
            priority: priority_style(&task.priority).0,
        }
    }
}

/// The compact card's content: a title region on its own line, then one
/// metadata line with the essentials (priority, what needs the user, and the
/// run's state). The card's root, which carries the menu's right padding, is
/// the caller's.
#[component]
fn CompactTaskCardContent(
    task: Task,
    badge: Signal<Option<RunBadge>>,
    attention: Signal<Option<AttentionReason>>,
) -> impl IntoView {
    let line = CompactCardLine::of(&task);
    let phase = task.phase.clone();
    let full_title = line.title.clone();
    view! {
        <span data-testid="task-title" title=full_title class="block min-w-0 truncate text-[12px] font-medium text-white/90">
            {line.title}
        </span>
        <span class="flex items-center gap-1.5 min-w-0">
            <PriorityBadge priority=task.priority.clone() />
            {move || attention.get().map(|reason| view! { <AttentionChip reason=reason /> })}
            {move || badge.get().map(|badge| view! { <RunBadgeLabel badge=badge phase=phase.clone() pulse=run_pulses(Some(badge)) /> })}
        </span>
        <span class="flex flex-wrap items-center gap-1.5 empty:hidden">
            <RequestChips task_id=task.id />
        </span>
    }
}

/// Whether a Board card's run indicators pulse. Only a working run pulses; a
/// starting or stopping one is shown still.
pub(crate) fn run_pulses(badge: Option<RunBadge>) -> bool {
    badge == Some(RunBadge::Working)
}

/// Whether a lifecycle phase is one the Task is actively moving through.
pub(crate) fn phase_is_active(phase: &TaskPhase) -> bool {
    matches!(
        phase,
        TaskPhase::Planning | TaskPhase::Coding | TaskPhase::QaReview | TaskPhase::QaFixing
    )
}

/// A run's state as a label. Only a working run pulses; a stopping or
/// starting one is shown still.
#[component]
fn RunBadgeLabel(badge: RunBadge, phase: TaskPhase, pulse: bool) -> impl IntoView {
    let pulse = if pulse && run_pulses(Some(badge)) { " animate-pulse" } else { "" };
    view! {
        <span
            data-testid="task-run-badge"
            data-run=badge.label().to_lowercase()
            class=format!("px-1.5 py-0.5 text-[10px] font-medium rounded-md bg-blue-500/20 text-blue-300{pulse}")
        >
            {run_badge_text(badge, &phase)}
        </span>
    }
}

/// Activity with no measured progress yet: a bar that moves, with no percentage.
#[component]
fn IndeterminateProgressBar(#[prop(default = false)] animate: bool) -> impl IntoView {
    let motion = if animate { " animate-pulse" } else { "" };
    view! {
        <div
            data-testid="task-progress"
            data-progress="indeterminate"
            role="progressbar"
            aria-label="Task in progress"
            class="relative h-1.5 bg-white/[0.06] rounded-full overflow-hidden"
        >
            <div class=format!("absolute top-0 left-0 h-full w-1/3 rounded-full bg-gradient-to-r from-blue-600 to-blue-500{motion}")></div>
        </div>
    }
}

#[component]
fn ExternalRefBadge(ext_ref: ExternalRef) -> impl IntoView {
    match ext_ref {
        ExternalRef::GithubIssue { url, number, state, .. } => {
            let state_color = match state.as_deref() {
                Some("open") => "text-green-400",
                Some("closed") => "text-purple-400",
                _ => "text-white/50",
            };
            view! {
                <a
                    href=url
                    target="_blank"
                    class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-white/[0.04] text-white/50 hover:bg-white/10 hover:text-white/80 transition-colors"
                    on:click=move |e: web_sys::MouseEvent| e.stop_propagation()
                >
                    <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 8v4m0 4h.01M21 12a9 9 0 11-18 0 9 9 0 0118 0z" />
                    </svg>
                    {format!("#{}", number)}
                    <span class=state_color>{"\u{00B7}"}</span>
                </a>
            }.into_any()
        }
        ExternalRef::GithubPr { url, number, repo, state } => {
            view! { <crate::components::pr_status::PrBadge url=url number=number repo=repo state=state /> }.into_any()
        }
        ExternalRef::JiraTicket { key, .. } => {
            view! {
                <span class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-blue-500/10 text-blue-400">
                    <svg class="w-3 h-3" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M9 5H7a2 2 0 00-2 2v12a2 2 0 002 2h10a2 2 0 002-2V7a2 2 0 00-2-2h-2M9 5a2 2 0 002 2h2a2 2 0 002-2M9 5a2 2 0 012-2h2a2 2 0 012 2" />
                    </svg>
                    {key}
                </span>
            }.into_any()
        }
        ExternalRef::LinearTicket { id } => {
            view! {
                <span class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-violet-500/10 text-violet-400">
                    {id}
                </span>
            }.into_any()
        }
        ExternalRef::GitlabIssue { url } => {
            let number = url.rsplit('/').next().unwrap_or("?").to_string();
            view! {
                <a
                    href=url
                    target="_blank"
                    class="flex items-center gap-1 px-2 py-1 text-[10px] rounded-md bg-orange-500/10 text-orange-400 hover:bg-orange-500/20 transition-colors"
                    on:click=move |e: web_sys::MouseEvent| e.stop_propagation()
                >
                    {format!("GL #{}", number)}
                </a>
            }.into_any()
        }
    }
}

#[component]
pub(crate) fn CategoryBadge(category: TaskCategory) -> impl IntoView {
    let (label, color_class) = match category {
        TaskCategory::Feature => ("Feature", "bg-blue-500/10 text-blue-400"),
        TaskCategory::BugFix => ("Bug", "bg-red-500/10 text-red-400"),
        TaskCategory::Refactoring => ("Refactor", "bg-orange-500/10 text-orange-400"),
        TaskCategory::Documentation => ("Docs", "bg-slate-500/10 text-slate-400"),
        TaskCategory::Security => ("Security", "bg-red-500/10 text-red-400"),
        TaskCategory::Performance => ("Perf", "bg-green-500/10 text-green-400"),
        TaskCategory::UiUx => ("UI/UX", "bg-pink-500/10 text-pink-400"),
        TaskCategory::Infrastructure => ("Infra", "bg-cyan-500/10 text-cyan-400"),
        TaskCategory::Testing => ("Test", "bg-yellow-500/10 text-yellow-400"),
    };

    view! {
        <span class=format!("px-1.5 py-0.5 text-[10px] font-medium rounded-md {}", color_class)>
            {label}
        </span>
    }
}

/// A priority's label, text colour and dot colour.
pub(crate) fn priority_style(priority: &TaskPriority) -> (&'static str, &'static str, &'static str) {
    match priority {
        TaskPriority::Urgent => ("Urgent", "text-red-400", "bg-red-500"),
        TaskPriority::High => ("High", "text-orange-400", "bg-orange-500"),
        TaskPriority::Medium => ("Med", "text-yellow-400", "bg-yellow-500"),
        TaskPriority::Low => ("Low", "text-green-400", "bg-green-500"),
    }
}

#[component]
pub(crate) fn PriorityBadge(priority: TaskPriority) -> impl IntoView {
    let (label, color_class, dot_color) = priority_style(&priority);

    view! {
        <span class=format!("flex items-center gap-1 text-[10px] {}", color_class)>
            <span class=format!("w-1.5 h-1.5 rounded-full {}", dot_color)></span>
            <span>{label}</span>
        </span>
    }
}

/// Compact progress bar for task cards - cleaner design
#[component]
pub(crate) fn CompactProgressBar(progress: u8, #[prop(default = false)] animate: bool) -> impl IntoView {
    let percentage = progress as f32;
    let is_complete = progress >= 100;

    view! {
        <div class="flex items-center gap-2">
            <div
                class="flex-1 relative h-1.5 bg-white/[0.06] rounded-full overflow-hidden"
                role="progressbar"
                aria-label="Task progress"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow=progress.min(100).to_string()
            >
                <div
                    class=move || format!(
                        "absolute top-0 left-0 h-full rounded-full transition-all duration-500 {}",
                        if is_complete { 
                            "bg-gradient-to-r from-green-500 to-emerald-500" 
                        } else if progress > 50 {
                            "bg-gradient-to-r from-blue-500 to-cyan-500"
                        } else {
                            "bg-gradient-to-r from-blue-600 to-blue-500"
                        }
                    )
                    style=format!("width: {}%", percentage)
                >
                    // Shimmer only while the run is working.
                    {animate.then(|| view! {
                        <div class="absolute inset-0 bg-gradient-to-r from-transparent via-white/20 to-transparent -translate-x-full animate-shimmer"></div>
                    })}
                </div>
            </div>
            <span class=move || format!(
                "text-[10px] w-7 text-right font-medium {}",
                if is_complete { "text-green-400" } else { "text-white/50" }
            )>
                {format!("{}%", progress)}
            </span>
        </div>
    }
}

/// Full progress bar (kept for compatibility)
#[component]
pub fn ProgressBar(progress: u8) -> impl IntoView {
    let percentage = progress as f32;
    let is_complete = progress >= 100;

    view! {
        <div class="relative h-1.5 bg-white/10 rounded-full overflow-hidden">
            <div
                class=format!(
                    "absolute top-0 left-0 h-full rounded-full transition-all duration-500 {}",
                    if is_complete {
                        "bg-green-500"
                    } else {
                        "bg-blue-500"
                    }
                )
                style=format!("width: {}%", percentage)
            >
                <div class="absolute inset-0 bg-gradient-to-r from-transparent via-white/20 to-transparent animate-shimmer"></div>
            </div>
        </div>
        <div class="flex justify-between mt-1">
            <span class="text-xs text-white/40">"Progress"</span>
            <span class="text-xs text-white/60">{format!("{}%", progress)}</span>
        </div>
    }
}

/// Compact phase indicator for task cards - cleaner design
#[component]
pub(crate) fn CompactPhaseIndicator(
    phase: TaskPhase,
    /// Whether the dot pulses. The List keeps the pulse; a Board card pulses only while working.
    #[prop(default = Signal::stored(true), into)]
    pulse: Signal<bool>,
) -> impl IntoView {
    let (label, color_class, bg_class) = match phase {
        TaskPhase::Idle => ("Idle", "text-white/40", "bg-white/[0.04]"),
        TaskPhase::Planning => ("Planning", "text-yellow-400", "bg-yellow-500/10"),
        TaskPhase::Coding => ("Coding", "text-blue-400", "bg-blue-500/10"),
        TaskPhase::QaReview => ("QA Review", "text-purple-400", "bg-purple-500/10"),
        TaskPhase::QaFixing => ("Fixing", "text-orange-400", "bg-orange-500/10"),
        TaskPhase::Complete => ("Complete", "text-green-400", "bg-green-500/10"),
        TaskPhase::Failed => ("Failed", "text-red-400", "bg-red-500/10"),
    };

    view! {
        <div class=format!("flex items-center gap-1.5 px-2 py-0.5 rounded-md {} {}", bg_class, color_class)>
            <span aria-hidden="true" class=move || if pulse.get() { "w-1.5 h-1.5 rounded-full bg-current animate-pulse" } else { "w-1.5 h-1.5 rounded-full bg-current" }></span>
            <span class="text-[10px] font-medium">{label}</span>
        </div>
    }
}

#[cfg(test)]
mod compact_card_tests {
    use super::*;

    fn task(title: &str, status: &str, priority: &str) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::from_u128(7), "project_id": uuid::Uuid::from_u128(99),
            "title": title, "description": null, "status": status, "model": "claude-x",
            "planning_mode": true, "dependencies": [], "workspace_id": null, "jj_change_id": null,
            "category": "feature", "priority": priority, "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "coding",
            "phase_progress": 0, "overall_progress": 40, "subtasks": [], "sequence_number": 1,
            "position": 0, "branch_name": "feature/compact",
            "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 0, "entries": [] },
            "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn a_rendered_card_shows_its_own_pending_request_in_both_densities() {
        use crate::components::pending_requests::{tests::request, PendingRequests};
        use leptos::tachys::view::RenderHtml;
        for compact in [false, true] {
            let owner = leptos::reactive::owner::Owner::new();
            owner.with(|| {
                let pending = PendingRequests::new(RwSignal::new(None), Callback::new(|_| {}));
                provide_context(pending);
                let card = || view! { <TaskCard task=task("Asked", "human_review", "high") compact=compact /> }.to_html();
                let chip = format!("data-request-id=\"{}\"", uuid::Uuid::from_u128(5));

                pending.replace(vec![request(7, 5, "open_pr", "pending"), request(8, 6, "approve", "pending")]);
                let html = card();
                assert!(html.contains(&chip), "{html}");
                assert_eq!(html.matches("task-request-chip").count(), 1, "{html}");

                pending.replace(Vec::new());
                assert!(!card().contains("task-request-chip"));
            });
        }
    }

    #[test]
    fn a_compact_card_shows_the_title_and_the_priority_and_not_the_column_status() {
        let line = CompactCardLine::of(&task("Tidy the board", "in_progress", "high"));
        assert_eq!(line, CompactCardLine { title: "Tidy the board".into(), priority: "High" });
    }

    #[test]
    fn an_idle_task_shows_no_progress_even_with_a_recorded_percentage() {
        for phase in [TaskPhase::Idle, TaskPhase::Coding, TaskPhase::QaReview, TaskPhase::Complete] {
            for progress in [0, 40, 100] {
                assert_eq!(card_progress(None, &phase, progress), CardProgress::Hidden);
            }
        }
    }

    #[test]
    fn a_worker_reported_percentage_is_shown_while_planning_or_coding() {
        for phase in [TaskPhase::Planning, TaskPhase::Coding] {
            assert_eq!(card_progress(Some(RunBadge::Working), &phase, 40), CardProgress::Measured(40));
            assert_eq!(card_progress(Some(RunBadge::Starting), &phase, 5), CardProgress::Measured(5));
        }
    }

    #[test]
    fn a_running_task_without_measured_progress_is_indeterminate() {
        assert_eq!(card_progress(Some(RunBadge::Working), &TaskPhase::Coding, 0), CardProgress::Indeterminate);
        assert_eq!(card_progress(Some(RunBadge::Stopping), &TaskPhase::Coding, 0), CardProgress::Indeterminate);
    }

    #[test]
    fn the_fixed_qa_review_estimate_is_not_shown_as_measured_progress() {
        for phase in [TaskPhase::QaReview, TaskPhase::QaFixing] {
            assert_eq!(card_progress(Some(RunBadge::Working), &phase, 80), CardProgress::Indeterminate);
        }
    }

    #[test]
    fn a_complete_task_with_an_auxiliary_run_stays_working_with_indeterminate_progress() {
        assert!(run_pulses(Some(RunBadge::Working)));
        assert_eq!(card_progress(Some(RunBadge::Working), &TaskPhase::Complete, 100), CardProgress::Indeterminate);
        assert_eq!(run_badge_text(RunBadge::Working, &TaskPhase::Complete), "Working");
    }

    #[test]
    fn a_working_badge_names_an_active_phase_and_the_phase_indicator_is_then_hidden() {
        for (phase, text) in [
            (TaskPhase::Planning, "Planning"),
            (TaskPhase::Coding, "Coding"),
            (TaskPhase::QaReview, "AI Review"),
            (TaskPhase::QaFixing, "Fixing"),
        ] {
            assert_eq!(run_badge_text(RunBadge::Working, &phase), text);
            assert!(!phase_indicator_visible(&phase, Some(RunBadge::Working)));
            // Starting and stopping keep their labels and the phase stays visible.
            assert_eq!(run_badge_text(RunBadge::Starting, &phase), RunBadge::Starting.label());
            assert_eq!(run_badge_text(RunBadge::Stopping, &phase), RunBadge::Stopping.label());
            assert!(phase_indicator_visible(&phase, Some(RunBadge::Stopping)));
            assert!(phase_indicator_visible(&phase, None));
        }
    }

    #[test]
    fn idle_is_never_a_badge_and_complete_and_failed_stay_visible() {
        assert!(!phase_indicator_visible(&TaskPhase::Idle, None));
        for phase in [TaskPhase::Complete, TaskPhase::Failed] {
            assert!(phase_indicator_visible(&phase, None));
            assert!(phase_indicator_visible(&phase, Some(RunBadge::Working)));
        }
    }

    #[test]
    fn the_list_shows_only_worker_measured_progress() {
        assert_eq!(listed_progress(&TaskStatus::InProgress, &TaskPhase::Coding, 40), Some(40));
        assert_eq!(listed_progress(&TaskStatus::InProgress, &TaskPhase::Coding, 0), None);
        assert_eq!(listed_progress(&TaskStatus::InProgress, &TaskPhase::QaReview, 80), None);
        assert_eq!(listed_progress(&TaskStatus::Done, &TaskPhase::Complete, 100), None);
        assert_eq!(listed_progress(&TaskStatus::Backlog, &TaskPhase::Coding, 40), None);
    }

    #[test]
    fn only_a_working_run_pulses() {
        assert!(run_pulses(Some(RunBadge::Working)));
        assert!(!run_pulses(Some(RunBadge::Starting)));
        assert!(!run_pulses(Some(RunBadge::Stopping)));
        assert!(!run_pulses(None));
    }

    #[test]
    fn a_compact_card_uses_the_same_priority_label_as_the_detailed_badge() {
        for (priority, label) in [("urgent", "Urgent"), ("high", "High"), ("medium", "Med"), ("low", "Low")] {
            let task = task("t", "backlog", priority);
            assert_eq!(CompactCardLine::of(&task).priority, label);
            assert_eq!(priority_style(&task.priority).0, label);
        }
    }

    /// Renders the real `TaskCard` to HTML on the host.
    fn render_card(phase: &str, run: Option<AgentStatus>) -> String {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let mut task = task("Reply to review", "done", "high");
            task.phase = serde_json::from_value(serde_json::json!(phase)).unwrap();
            task.overall_progress = 100;
            let run = Signal::stored(run);
            view! { <TaskCard task=task run=Some(run) compact=false /> }.to_html()
        })
    }

    #[test]
    fn a_rendered_complete_card_with_an_auxiliary_run_shows_working_and_no_percentage() {
        let html = render_card("complete", Some(AgentStatus::Running));
        assert!(html.contains("data-testid=\"task-run-badge\""), "{html}");
        assert!(html.contains("data-run=\"working\""), "{html}");
        assert!(html.contains(">Working<"), "{html}");
        assert!(html.contains("Complete"), "{html}");
        assert!(!html.contains("100%"), "{html}");
        // The progress bar is the one animated indicator.
        assert_eq!(html.matches("animate-pulse").count(), 1, "{html}");
    }

    #[test]
    fn a_rendered_active_card_has_one_animation_and_names_the_phase_once() {
        for (phase, text) in [("planning", "Planning"), ("coding", "Coding"), ("qa_review", "AI Review"), ("qa_fixing", "Fixing")] {
            let html = render_card(phase, Some(AgentStatus::Running));
            assert_eq!(html.matches("animate-").count(), 1, "{phase}: {html}");
            assert!(html.contains(&format!(">{text}<")), "{phase}: {html}");
            assert_eq!(html.matches(&format!(">{text}<")).count(), 1, "{phase}: {html}");
            assert!(!html.contains("bg-current"), "{phase}: {html}");
            assert!(html.contains("role=\"progressbar\""), "{phase}: {html}");
        }
    }

    #[test]
    fn a_rendered_stopping_card_is_still_and_keeps_its_phase() {
        let html = render_card("coding", Some(AgentStatus::Stopping));
        assert!(html.contains("data-run=\"stopping\""), "{html}");
        assert!(!html.contains("animate-pulse"), "{html}");
        assert!(!html.contains("animate-shimmer"), "{html}");
        assert!(html.contains("bg-current"), "{html}");
    }

    #[test]
    fn a_rendered_starting_card_is_still() {
        let html = render_card("idle", Some(AgentStatus::Starting));
        assert!(html.contains("data-run=\"starting\""), "{html}");
        assert!(!html.contains("animate-pulse"), "{html}");
        assert!(!html.contains(">Idle<"), "{html}");
    }

    #[test]
    fn a_rendered_idle_card_has_no_idle_badge_and_no_motion() {
        let html = render_card("idle", None);
        assert!(!html.contains(">Idle<"), "{html}");
        assert!(!html.contains("animate-"), "{html}");
    }

    #[test]
    fn a_rendered_failed_card_keeps_its_failed_phase_and_error() {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        let html = owner.with(|| {
            let mut task = task("Broken", "error", "high");
            task.phase = TaskPhase::Failed;
            task.error_message = Some("build failed".into());
            view! { <TaskCard task=task compact=false /> }.to_html()
        });
        assert!(html.contains(">Failed<"), "{html}");
        assert!(html.contains("build failed"), "{html}");
        assert!(!html.contains("animate-"), "{html}");
    }

    #[test]
    fn a_rendered_blocked_card_keeps_its_stuck_indicator_without_motion() {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        let html = owner.with(|| {
            let mut task = task("Stuck", "in_progress", "high");
            task.stuck_since = Some(chrono::Utc::now());
            view! { <TaskCard task=task compact=false /> }.to_html()
        });
        assert!(html.contains("via-amber-400"), "{html}");
        assert!(!html.contains("animate-"), "{html}");
    }

    #[test]
    fn a_rendered_compact_working_card_has_one_pulsing_badge_naming_the_phase() {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        let html = owner.with(|| {
            let run = Signal::stored(Some(AgentStatus::Running));
            view! { <TaskCard task=task("Compact", "in_progress", "high") run=Some(run) compact=true /> }.to_html()
        });
        assert_eq!(html.matches("animate-pulse").count(), 1, "{html}");
        assert!(html.contains(">Coding<"), "{html}");
    }

    #[test]
    fn the_shared_progress_never_invents_a_percentage() {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let hidden = view! { <TaskProgress progress=card_progress(None, &TaskPhase::Complete, 100) /> }.to_html();
            assert!(!hidden.contains("progressbar") && !hidden.contains("100%"), "{hidden}");
            let estimate = view! { <TaskProgress progress=card_progress(Some(RunBadge::Working), &TaskPhase::QaReview, 80) animate=true /> }.to_html();
            assert!(estimate.contains("data-progress=\"indeterminate\"") && !estimate.contains("80%"), "{estimate}");
            let measured = view! { <TaskProgress progress=card_progress(Some(RunBadge::Working), &TaskPhase::Coding, 40) /> }.to_html();
            assert!(measured.contains("40%") && measured.contains("aria-valuenow=\"40\""), "{measured}");
        });
    }

    #[test]
    fn a_rendered_complete_card_with_no_run_shows_no_run_badge_or_progress() {
        let html = render_card("complete", None);
        assert!(!html.contains("task-run-badge"), "{html}");
        assert!(!html.contains("task-progress"), "{html}");
        assert!(!html.contains("animate-pulse"), "{html}");
    }

    #[test]
    fn a_rendered_qa_review_card_shows_no_fixed_estimate_percentage() {
        let html = render_card("qa_review", Some(AgentStatus::Running));
        assert!(!html.contains("100%"), "{html}");
        assert!(html.contains("data-progress=\"indeterminate\""), "{html}");
    }
}
