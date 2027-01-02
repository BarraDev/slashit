// SPDX-License-Identifier: MPL-2.0
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos::callback::Callback;
use wasm_bindgen::JsCast;
use gloo_timers::callback::Timeout;
use crate::models::{Task, TaskStatus};
use crate::models::task::{
    FixTestEvidence, PrCommentKind, PrReviewApplyResult, PrReviewComment, PrReviewDecisionKind,
    FixState, PrPublication, PrReviewItem, PrReviewPlan, PublicationHistory, TestEvidenceSource, TestEvidenceStatus,
};
use crate::components::{TaskCard, TaskDrawer, TaskEditModal, TaskEditMode, toast, TaskContextMenu, DiffModal};
use crate::components::close_without_merge_dialog::{CloseWithoutMergeDialog, PendingClose};
use crate::components::new_work_pause::{provide_new_work_pause, NewWorkPauseNotice};
use crate::components::board_prefs::{
    load_search_query, load_task_sort, save_search_query, save_task_sort, BoardLayout, BoardPrefs, BoardPrefsToggle,
    CardDensity, LocalPrefStore,
};
use crate::components::done_window::{self, DoneWindowFooter};
use crate::components::task_list::TaskList;
use crate::components::task_sort::{compare_tasks, TaskSort};
use crate::components::task_search::{self, TaskSearch, TaskSearchToggle};
use crate::components::attention::{attention_order, next_after, reveal_card, BoardAttention, Deliveries};
use crate::components::task_live::{activity_from_event, changes_task_record, ActivityUpdate, LiveRuns};
use crate::models::AgentEvent;
use crate::services::task_run_service::{get_live_runs, listen_agent_events_with_ready};
use crate::components::markdown::render_safe_markdown;
use crate::services::clipboard_service::write_text;
use crate::components::pr_publication::PublishToPrPanel;
use crate::services::pr_service::{ReconciledPrReview, VerifiedFix};
use crate::services::{reorder_task, queue_service, promoted_message, run_queued_task, RunNowOutcome,get_task_diff, get_task_diff_stat, analyze_pr_comments, address_pr_review, sync_pr_review_replies, ApprovedPublicReply, discuss_pr_review_questions, save_pr_review_instructions, attest_pr_review_fix_tests, find_pr_candidates, link_existing_pr, get_pr_push_recovery, recover_private_email_and_create_pr, refresh_task_pr_state, AddressPrReviewOptions, PrCandidate, PrPushRecoveryPlan};
use crate::services::pr_service::{get_pr_apply_operation, PrApplyItemState, PrApplyOperation, PrApplyOutcome};
use uuid::Uuid;
use std::collections::{HashMap, HashSet};

/// Each running task's current one-line activity, fed by the board's
/// `agent-event` listener and read by the cards.
#[derive(Clone, Copy)]
struct LiveActivity(RwSignal<HashMap<Uuid, String>>);

/// The runs SlashIt owns, read by the cards. The one source of what the board
/// calls working; see [`LiveRuns`].
#[derive(Clone, Copy)]
struct LiveRunsContext(RwSignal<LiveRuns>);

/// The card the header's "Needs you" last pointed at, and a counter that
/// makes each press a new cue. Read by the cards.
#[derive(Clone, Copy)]
struct AttentionHighlight(RwSignal<Option<(Uuid, u32)>>);

/// A Task another page asks the board to open: its Project and its id. The
/// board of that Project opens the drawer and clears the request.
#[derive(Clone, Copy)]
pub struct OpenTaskRequest(pub RwSignal<Option<(String, Uuid)>>);

/// How long a card stays outlined after "Needs you" pointed at it.
const HIGHLIGHT_MS: u64 = 2_500;

/// Where a status's column sits on the board, left to right.
fn column_rank(status: &TaskStatus) -> usize {
    COLUMNS.iter().position(|c| c.status == *status).unwrap_or(COLUMNS.len())
}

/// The name of a status's column, as the board titles it.
pub(crate) fn column_title(status: &TaskStatus) -> &'static str {
    COLUMNS.iter().find(|c| c.status == *status).map_or("another column", |c| c.title)
}

/// A status's place from left to right on the board; the List keeps this order.
pub(crate) fn column_order(status: &TaskStatus) -> usize {
    COLUMNS.iter().position(|c| c.status == *status).unwrap_or(usize::MAX)
}

/// Per-item live status updated as `pr-review-progress` events arrive during
/// an apply or dry-run. Reset whenever the user starts a fresh run.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PrItemStatus {
    Running,
    Succeeded,
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
struct ColumnData {
    status: TaskStatus,
    title: &'static str,
    description: &'static str,
    color_class: &'static str,
    bg_class: &'static str,
    count_bg_class: &'static str,
    empty_icon: &'static str,
    empty_message: &'static str,
}

const COLUMNS: [ColumnData; 8] = [
    ColumnData {
        status: TaskStatus::Backlog,
        title: "Backlog",
        description: "Tasks waiting to be queued",
        color_class: "border-slate-500",
        bg_class: "bg-slate-500/5",
        count_bg_class: "bg-slate-500/20 text-slate-300",
        empty_icon: "",
        empty_message: "No tasks in backlog",
    },
    ColumnData {
        status: TaskStatus::Error,
        title: "Error",
        description: "Failed tasks",
        color_class: "border-red-500",
        bg_class: "bg-red-500/5",
        count_bg_class: "bg-red-500/20 text-red-300",
        empty_icon: "",
        empty_message: "No errors",
    },
    ColumnData {
        status: TaskStatus::Queue,
        title: "Queue",
        description: "Ready to start",
        color_class: "border-cyan-500",
        bg_class: "bg-cyan-500/5",
        count_bg_class: "bg-cyan-500/20 text-cyan-300",
        empty_icon: "",
        empty_message: "Queue is empty",
    },
    ColumnData {
        status: TaskStatus::InProgress,
        title: "In Progress",
        description: "Currently working",
        color_class: "border-blue-500",
        bg_class: "bg-blue-500/5",
        count_bg_class: "bg-blue-500/20 text-blue-300",
        empty_icon: "",
        empty_message: "Nothing running",
    },
    ColumnData {
        status: TaskStatus::AiReview,
        title: "AI Review",
        description: "Awaiting AI check",
        color_class: "border-amber-500",
        bg_class: "bg-amber-500/5",
        count_bg_class: "bg-amber-500/20 text-amber-300",
        empty_icon: "",
        empty_message: "No AI reviews pending",
    },
    ColumnData {
        status: TaskStatus::HumanReview,
        title: "Human Review",
        description: "Ready for approval",
        color_class: "border-purple-500",
        bg_class: "bg-purple-500/5",
        count_bg_class: "bg-purple-500/20 text-purple-300",
        empty_icon: "",
        empty_message: "Awaiting your review",
    },
    ColumnData {
        status: TaskStatus::PrCreated,
        title: "PR Open",
        description: "Awaiting merge",
        color_class: "border-cyan-400",
        bg_class: "bg-cyan-400/5",
        count_bg_class: "bg-cyan-400/20 text-cyan-200",
        empty_icon: "",
        empty_message: "No open PRs",
    },
    ColumnData {
        status: TaskStatus::Done,
        title: "Done",
        description: "Merged / completed",
        color_class: "border-emerald-500",
        bg_class: "bg-emerald-500/5",
        count_bg_class: "bg-emerald-500/20 text-emerald-300",
        empty_icon: "",
        empty_message: "No completed tasks",
    },
];

/// One Board column: the shell's own `ColumnData` (header, colour) and the
/// statuses it holds, primary first. In Progress also holds AI Review and Error
/// as stacked sections; every other shell holds just its own status.
struct BoardGroup {
    shell: usize,
    members: &'static [usize],
}

/// Indexes into `COLUMNS`, in the Board's left-to-right order.
const BOARD_GROUPS: [BoardGroup; 6] = [
    BoardGroup { shell: 0, members: &[0] },       // Backlog
    BoardGroup { shell: 2, members: &[2] },       // Queue
    BoardGroup { shell: 3, members: &[3, 4, 1] }, // In Progress, AI Review, Error
    BoardGroup { shell: 5, members: &[5] },       // Human Review
    BoardGroup { shell: 6, members: &[6] },       // PR Open
    BoardGroup { shell: 7, members: &[7] },       // Done
];

#[component]
pub fn Kanban(
    tasks: ReadSignal<Vec<Task>>,
    set_tasks: WriteSignal<Vec<Task>>,
    #[prop(default = String::new())] project_id: String,
    #[prop(into)] selected_tasks: Signal<Vec<Uuid>>,
    set_selected_tasks: WriteSignal<Vec<Uuid>>,
    /// Read the task list again (ordered against the board's poll).
    refresh_tasks: Callback<()>,
    /// Apply a task record a command returned, superseding older reads.
    apply_task: Callback<Task>,
) -> impl IntoView {
    // Use the provided selection state
    let selected_tasks_signal = selected_tasks;
    let set_selected_tasks_writer = set_selected_tasks;
    // Use parent-owned task signals so this component is not recreated when the
    // parent's task list updates (which would destroy modal/menu state).
    let tasks_signal = tasks;
    let set_tasks_signal = set_tasks;
    let (dragged_task, set_dragged_task) = signal(None::<(String, TaskStatus)>);
    let (drag_over_column, set_drag_over_column) = signal(None::<TaskStatus>);
    // Track which position within a column we're hovering over (task_id we're above, or None for end)
    let (drag_over_position, set_drag_over_position) = signal(None::<(TaskStatus, Option<String>)>);
    // Modal state
    let (show_modal, set_show_modal) = signal(false);
    let (modal_mode, set_modal_mode) = signal(TaskEditMode::Create);
    
    // Context menu state (shared across all task cards)
    let (show_context_menu, set_show_context_menu) = signal(false);
    let (context_menu_pos, set_context_menu_pos) = signal((0i32, 0i32));
    let (context_menu_task, set_context_menu_task) = signal(None::<Task>);

    // Diff modal state
    let show_diff_modal = RwSignal::new(false);
    let diff_content = RwSignal::new(String::new());
    let diff_stat_content = RwSignal::new(String::new());
    let diff_title = RwSignal::new(String::new());
    let show_pr_review_modal = RwSignal::new(false);
    let pr_review_task = RwSignal::new(None::<Task>);
    let pr_review_plan = RwSignal::new(None::<PrReviewPlan>);
    let pr_review_recorded = RwSignal::new(Vec::<u64>::new());
    let pr_review_loading = RwSignal::new(false);
    let pr_review_applying = RwSignal::new(false);
    let pr_review_error = RwSignal::new(None::<String>);
    let pr_review_auto_push = RwSignal::new(crate::services::PR_REVIEW_AUTO_PUSH_DEFAULT);
    let pr_review_auto_push_ready = RwSignal::new(false);
    // The Project's saved PR review defaults; refreshed at each dialog opening.
    let pr_review_defaults = RwSignal::new(crate::models::PrReviewDefaults::default());
    {
        let project_id = project_id.clone();
        spawn_local(async move {
            if let Ok(Some(project)) = crate::services::get_project(project_id).await {
                let _ = pr_review_defaults.try_set(project.pr_review_defaults);
            }
        });
    }
    let pr_review_selected_replies = RwSignal::new(Vec::<(u64, String, bool)>::new());
    let pr_review_dry_run = RwSignal::new(false);
    let pr_review_last_apply = RwSignal::new(None::<PrReviewApplyResult>);
    // Per-item live status fed by `pr-review-progress` Tauri events keyed by
    // `comment_id`. Reset on each apply/dry-run.
    let pr_review_item_status =
        RwSignal::new(std::collections::HashMap::<u64, PrItemStatus>::new());
    // (current, total) for the overall apply counter shown on the button.
    let pr_review_overall = RwSignal::new(None::<(usize, usize)>);

    // Subscribe once at this component's scope so a new listener isn't created
    // every time the modal opens (the modal is mounted via <Show> and would
    // accumulate listeners otherwise).
    {
        let item_status = pr_review_item_status;
        let overall = pr_review_overall;
        let task_signal = pr_review_task;
        crate::services::pr_service::subscribe_pr_review_progress(move |ev| {
            // Only react to events from the currently-open task. The backend
            // includes the task uuid so we can filter out stale events from
            // earlier runs.
            // `try_`: the board may be gone while an Apply still reports.
            let current_task_id = task_signal
                .try_with_untracked(|t| t.as_ref().map(|t| t.id.to_string()))
                .flatten();
            if current_task_id.as_deref() != Some(ev.task_id.as_str()) {
                return;
            }
            match ev.kind.as_str() {
                "item_started" => {
                    if let (Some(cur), Some(tot)) = (ev.current, ev.total) {
                        overall.set(Some((cur, tot)));
                    }
                    if let Some(id) = ev.comment_id {
                        item_status.update(|m| { m.insert(id, PrItemStatus::Running); });
                    }
                }
                "item_succeeded" => {
                    if let Some(id) = ev.comment_id {
                        item_status.update(|m| { m.insert(id, PrItemStatus::Succeeded); });
                    }
                }
                "item_failed" => {
                    if let Some(id) = ev.comment_id {
                        let err = ev.message.unwrap_or_else(|| "failed".to_string());
                        item_status.update(|m| { m.insert(id, PrItemStatus::Failed(err)); });
                    }
                }
                // Backend emits this for items already `fix_done && reply_posted`
                // at apply time. Drop the Running marker so the persisted lifecycle
                // badge (Fixed · Replied) takes over instead of getting frozen.
                "item_skipped" => {
                    if let Some(id) = ev.comment_id {
                        item_status.update(|m| { m.remove(&id); });
                    }
                }
                "all_done" => {
                    overall.set(None);
                    // Defensive cleanup: if any item is still marked Running here,
                    // a terminal event must have been missed. Clear so badges fall
                    // back to the persisted plan, which is authoritative post-run.
                    item_status.update(|m| {
                        m.retain(|_, v| !matches!(v, PrItemStatus::Running));
                    });
                }
                _ => {}
            }
        });
    }
    // The board's one `agent-event` listener, for as long as the board is
    // mounted: it keeps each running card's activity line current and reads
    // the task list again when an event says a task's state changed.
    let live_activity = RwSignal::new(HashMap::<Uuid, String>::new());
    provide_context(LiveActivity(live_activity));
    let live_runs = RwSignal::new(LiveRuns::default());
    provide_context(LiveRunsContext(live_runs));
    {
        // The snapshot is requested only once the listener is registered, so
        // no transition falls between the two; events that land while it is
        // on its way win over it for their own task.
        let hydrate = move || {
            live_runs.try_update(|runs| runs.begin_hydration());
            spawn_local(async move {
                let snapshot = match get_live_runs().await {
                    Ok(runs) => Some(runs),
                    Err(e) => {
                        leptos::logging::warn!("[board] could not read the live runs: {e}");
                        None
                    }
                };
                live_runs.try_update(|runs| runs.finish_hydration(snapshot));
            });
        };
        let listener = StoredValue::new_local(Some(listen_agent_events_with_ready(move |event| {
            let Ok(task_id) = Uuid::parse_str(event.task_id()) else {
                return;
            };
            if let AgentEvent::RunState { status, .. } = &event {
                live_runs.update(|runs| runs.apply_event(task_id, status.clone()));
            }
            match activity_from_event(&event) {
                Some(ActivityUpdate::Set(text)) => live_activity.update(|m| {
                    m.insert(task_id, text);
                }),
                Some(ActivityUpdate::Clear) => {
                    if live_activity.with_untracked(|m| m.contains_key(&task_id)) {
                        live_activity.update(|m| {
                            m.remove(&task_id);
                        });
                    }
                }
                None => {}
            }
            if changes_task_record(&event) {
                refresh_tasks.try_run(());
            }
        }, hydrate)));
        on_cleanup(move || listener.dispose());
    }

    // Whether queued work is waiting for disk space, for the Queue column
    // and the drawer.
    provide_new_work_pause();

    // The task whose drawer is open, if any.
    let drawer_task = RwSignal::new(None::<Uuid>);

    // Board or List, Detailed or Compact cards: kept across reloads.
    let board_prefs = BoardPrefs::load();
    provide_context(board_prefs);

    // What is typed in the search box, shared by the Board and the List. Kept
    // per Project, so a reload reopens the search with the same query.
    let search = RwSignal::new(load_search_query(&LocalPrefStore, &project_id));
    // The search is open when a query was saved; closing it clears the query.
    let search_open = RwSignal::new(!search.get_untracked().trim().is_empty());
    // How the Board and the List order their Tasks. Presentation only: kept per
    // Project, and survives a view switch and a reload.
    let task_sort = RwSignal::new(load_task_sort(&LocalPrefStore, &project_id));
    let saved_project = project_id.clone();
    Effect::new(move |_| {
        save_search_query(&LocalPrefStore, &saved_project, &search.get());
    });
    let saved_project = project_id.clone();
    Effect::new(move |_| {
        save_task_sort(&LocalPrefStore, &saved_project, task_sort.get());
    });
    // The clock the recent-Done window reads. It moves only when the next Done
    // Task leaves the window (the timer below), so visibility follows time alone.
    let clock = RwSignal::new(chrono::Utc::now());
    let window_now = done_window::window_now(clock, board_prefs.show_all_done.into());
    // The single timer that moves the clock to the next window close. Replacing
    // it drops the previous one, and unmounting the board drops the last one.
    // Nothing is armed under Show all.
    let window_timer = StoredValue::new_local(None::<Timeout>);
    Effect::new(move |_| {
        let now = clock.get();
        let show_all = board_prefs.show_all_done.get();
        let next = (!show_all)
            .then(|| tasks_signal.with(|all| done_window::next_expiry(all, now)))
            .flatten();
        window_timer.set_value(next.map(|at| {
            let wait = (at - chrono::Utc::now()).num_milliseconds().clamp(0, u32::MAX as i64);
            Timeout::new(wait as u32, move || clock.set(chrono::Utc::now()))
        }));
    });
    // The Tasks the Board and the List show: the search's matches, less older
    // Done Tasks unless Show all is on.
    let shown_tasks = Memo::new(move |_| {
        let show_all = board_prefs.show_all_done.get();
        let now = window_now.get().unwrap_or_else(chrono::Utc::now);
        search.with(|query| tasks_signal.with(|all| done_window::visible_tasks(all, query, show_all, now)))
    });
    // Older Done Tasks the search matches but the window hides. Zero when
    // Show all is on, since nothing is hidden then.
    let hidden_done = Memo::new(move |_| {
        let Some(now) = window_now.get() else {
            return 0;
        };
        search.with(|query| tasks_signal.with(|all| done_window::hidden_matches(all, query, now)))
    });
    // Done Tasks the window hides, searched or not: the Done toggle's count.
    let older_done = Memo::new(move |_| {
        let now = clock.get();
        tasks_signal.with(|all| done_window::older_done_count(all, now))
    });
    let show_all_done = board_prefs.show_all_done;
    let on_set_show_all_done = Callback::new(move |show: bool| board_prefs.set_show_all_done(show));
    let search_status = Signal::derive(move || {
        search.with(|query| {
            shown_tasks.with(|shown| {
                // A selected Task the view does not show is hidden by the search
                // when it does not match the query, and by the window otherwise.
                let (hidden_selected_search, hidden_selected_window) = selected_tasks_signal.with(|selected| {
                    tasks_signal.with(|all| {
                        selected
                            .iter()
                            .filter_map(|id| all.iter().find(|t| t.id == *id))
                            .filter(|t| !shown.iter().any(|s| s.id == t.id))
                            .fold((0, 0), |(search, window), t| {
                                if task_search::matches(t, query) {
                                    (search, window + 1)
                                } else {
                                    (search + 1, window)
                                }
                            })
                    })
                });
                task_search::status_text(
                    query,
                    shown.len(),
                    tasks_signal.with(Vec::len),
                    hidden_selected_search,
                    hidden_selected_window,
                    hidden_done.get(),
                )
            })
        })
    });

    // A Task the Issues page asked to open. Only the board of its Project takes it.
    if let Some(OpenTaskRequest(request)) = use_context::<OpenTaskRequest>() {
        let board_project = project_id.clone();
        Effect::new(move |_| {
            if let Some((project, id)) = request.get() {
                if project == board_project {
                    drawer_task.set(Some(id));
                    request.set(None);
                }
            }
        });
    }

    // The card the header just pointed at, briefly outlined. The counter
    // makes a second press on the same card a fresh cue.
    let highlight = RwSignal::new(None::<(Uuid, u32)>);
    provide_context(AttentionHighlight(highlight));

    // A move from Human Review to Done waiting for confirmation. Every
    // ordinary path there (a drop, the card menu) comes through here.
    let pending_close = RwSignal::new(None::<PendingClose>);
    let request_close = Callback::new(move |(task_id, position): (String, i32)| {
        let task = tasks_signal.with_untracked(|all| all.iter().find(|t| t.id.to_string() == task_id).cloned());
        if let Some(task) = task {
            pending_close.set(Some(PendingClose { task, position }));
        }
    });
    let on_context_request_close = Callback::new(move |task: Task| {
        pending_close.set(Some(PendingClose { task, position: 0 }));
    });

    let show_pr_candidates_modal = RwSignal::new(false);
    let pr_candidate_task = RwSignal::new(None::<Task>);
    let pr_candidates = RwSignal::new(Vec::<PrCandidate>::new());
    let show_pr_recovery_modal = RwSignal::new(false);
    let pr_recovery_task = RwSignal::new(None::<Task>);
    let pr_recovery_plan = RwSignal::new(None::<PrPushRecoveryPlan>);
    let pr_recovery_email = RwSignal::new(String::new());
    let pr_recovery_loading = RwSignal::new(false);

    let project_id_modal = project_id.clone();
    
    let on_create_click = move |_| {
        set_modal_mode.set(TaskEditMode::Create);
        set_show_modal.set(true);
    };

    let on_task_save = Callback::new({
        move |task: Task| {
            set_tasks_signal.update(|tasks| {
                if let Some(existing) = tasks.iter_mut().find(|t| t.id == task.id) {
                    *existing = task;
                } else {
                    tasks.push(task);
                }
            });
        }
    });

    let on_task_delete = Callback::new({
        move |task_id: Uuid| {
            set_tasks_signal.update(|tasks| {
                tasks.retain(|t| t.id != task_id);
            });
        }
    });

    // Every card opens the same drawer: the task's operational surface.
    // Editing, the diff and the PR tools stay reachable from the drawer and
    // the card's menu.
    let on_task_click = Callback::new(move |task: Task| drawer_task.set(Some(task.id)));

    let on_drawer_close = Callback::new(move |()| drawer_task.set(None));
    // Opening another Task from the drawer's dependency list: the drawer is keyed
    // by task, so the new id mounts a fresh drawer for that Task.
    let on_drawer_open = Callback::new(move |id: Uuid| drawer_task.set(Some(id)));
    let on_drawer_edit = Callback::new(move |task: Task| {
        drawer_task.set(None);
        set_modal_mode.set(TaskEditMode::Edit(Box::new(task)));
        set_show_modal.set(true);
    });

    // Context menu edit handler
    let on_context_edit = Callback::new({
        move |task: Task| {
            set_modal_mode.set(TaskEditMode::Edit(Box::new(task)));
            set_show_modal.set(true);
        }
    });

    // Context menu move handler - update local state. The payload is the
    // Task as the backend returned it, so its activity carries the move.
    let on_context_move = Callback::new({
        move |(task, new_status): (Task, TaskStatus)| {
            set_tasks_signal.update(|tasks| {
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task.id) {
                    t.status = new_status;
                    adopt_move_activity(t, &task);
                }
            });
        }
    });

    let on_pr_created = Callback::new({
        move |updated_task: Task| {
            set_tasks_signal.update(|tasks| {
                if let Some(task) = tasks.iter_mut().find(|t| t.id == updated_task.id) {
                    task.pr_url = updated_task.pr_url.clone();
                    task.status = updated_task.status.clone();
                    task.updated_at = updated_task.updated_at;
                }
            });
        }
    });

    // On mount, check any open pull request the background poll has no
    // fresh reading for, so a PR merged while SlashIt was not looking
    // finishes its task now rather than at the next poll. Pull requests with
    // a fresh reading are left to the poll, which owns asking GitHub.
    let pr_board = crate::components::pr_status::PrStatusBoard::get();
    if let Some(board) = pr_board {
        let project_id = project_id.clone();
        let candidates: Vec<(String, Vec<crate::models::PrKey>)> = tasks_signal
            .get_untracked()
            .iter()
            .map(|t| (t.id.to_string(), crate::components::pr_status::open_prs(t)))
            .filter(|(_, keys)| !keys.is_empty())
            .collect();
        let ticket = board.issue();
        spawn_local(async move {
            let cached = crate::services::list_pr_statuses(project_id).await;
            let now = chrono::Utc::now();
            if let (Ok(cached), Some(ticket)) = (&cached, ticket) {
                board.replace(ticket, cached.clone(), now);
            }
            let cached = cached.unwrap_or_default();
            let fresh: std::collections::HashSet<crate::models::PrKey> = cached
                .iter()
                .filter(|e| !crate::components::pr_status::is_stale(e, now))
                .map(|e| e.key())
                .collect();
            let mut asked = false;
            for (task_id, keys) in candidates {
                if keys.iter().all(|k| fresh.contains(k)) {
                    continue;
                }
                asked = true;
                let _ = crate::components::pr_status::refresh_task_prs(Some(board), task_id).await;
            }
            // A check may have finished a task whose pull request merged.
            if asked {
                refresh_tasks.try_run(());
            }
        });
    }

    let pr_review_dialog = PrReviewDialog {
        show: show_pr_review_modal,
        task: pr_review_task,
        plan: pr_review_plan,
        recorded: pr_review_recorded,
        loading: pr_review_loading,
        error: pr_review_error,
        last_apply: pr_review_last_apply,
        auto_push: pr_review_auto_push,
        auto_push_ready: pr_review_auto_push_ready,
        selected_replies: pr_review_selected_replies,
        applying: pr_review_applying,
        reattaching: RwSignal::new(false),
        unverified_apply: RwSignal::new(None),
        generation: RwSignal::new(0_u64),
        stage_refresh: RwSignal::new(0_u64),
        delivery_read: RwSignal::new(0_u64),
        delivery_check: RwSignal::new(DeliveryCheck::Reading),
        publication_history: RwSignal::new(None),
        auto_push_held: RwSignal::new(false),
    };
    let on_analyze_pr_comments = Callback::new({
        let project_id = project_id.clone();
        move |task: Task| {
            // The Project's saved default, read as of this opening so a change
            // made in the Project settings applies at once. A failed read
            // falls back to the safe default: off.
            let defaults = pr_review_defaults.get_untracked();
            let needs_analysis = pr_review_dialog.open(task.clone(), defaults);
            let Some(opening) = pr_review_dialog.opening() else {
                return;
            };
            // Reattach to the backend's Apply of this Task, if there is one.
            pr_review_item_status.update(|m| m.clear());
            pr_review_overall.set(None);
            follow_pr_apply(
                pr_review_dialog,
                opening,
                pr_review_dry_run,
                pr_review_item_status,
                pr_review_overall,
                None,
            );
            // Refresh the Project's defaults at every opening, including one
            // that reuses a cached plan, so a changed default applies at once.
            spawn_local({
                let project_id = project_id.clone();
                async move {
                    let read = crate::services::get_project(project_id).await;
                    let saved = match &read {
                        Ok(Some(project)) => Some(project.pr_review_defaults),
                        _ => None,
                    };
                    pr_review_dialog.adopt_saved_auto_push(opening, defaults, saved);
                    if let Some(saved) = saved {
                        let _ = pr_review_defaults.try_set(saved);
                    }
                }
            });
            if !needs_analysis {
                return;
            }
            spawn_local(async move {
                match analyze_pr_comments(task.id.to_string()).await {
                    Ok(plan) => {
                        if pr_review_dialog.shows(opening) {
                            pr_review_dialog.adopt_plan(opening, plan);
                            pr_review_error.set(None);
                        }
                    }
                    Err(e) => {
                        if pr_review_dialog.shows(opening) {
                            pr_review_plan.set(None);
                            pr_review_error.set(Some(format!("Failed to analyze PR comments: {}", e)));
                        }
                    }
                }
                if pr_review_dialog.shows(opening) {
                    pr_review_loading.set(false);
                }
            });
        }
    });

    let on_private_email_pr_error = Callback::new({
        move |task: Task| {
            request_pr_push_recovery(
                task,
                show_pr_recovery_modal,
                pr_recovery_task,
                pr_recovery_plan,
                pr_recovery_email,
                pr_recovery_loading,
            );
        }
    });

    // Calculate stats
    let task_stats = move || {
        let tasks = tasks_signal.get();
        let total = tasks.len();
        // A persisted status says where the task last was, not whether this
        // process still owns a provider run. Keep the header on the same
        // live-run registry as cards and drawers.
        let running = live_runs.with(|runs| tasks.iter().filter(|task| runs.status(&task.id).is_some()).count());
        let done = tasks.iter().filter(|t| t.status == TaskStatus::Done).count();
        (total, running, done)
    };

    // Needs you, for this project only, in the order the board shows it.
    let deliveries = Deliveries::get();
    let needs_you = Memo::new(move |_| {
        tasks_signal.with(|tasks| {
            attention_order(tasks, column_rank, |id| deliveries.is_some_and(|d| d.in_flight(id)))
        })
    });
    // The rail shows this project's count from here, so the two always agree.
    if let (Some(board), Ok(project)) = (BoardAttention::get(), Uuid::parse_str(&project_id)) {
        Effect::new(move |_| {
            let count = needs_you.with(|n| n.len());
            board.0.set(Some((project, count)));
        });
        on_cleanup(move || {
            if board.0.try_get_untracked().flatten().is_some_and(|(p, _)| p == project) {
                board.0.try_set(None);
            }
        });
    }
    let needs_you_count = move || needs_you.with(|n| n.len());
    let needs_you_label = move || match needs_you_count() {
        0 => "Needs you: 0. Nothing is waiting on you in this project.".to_string(),
        n => format!("Needs you: {n}. Show the next task that needs you."),
    };
    // Each press of the header shows the next task that needs you.
    let last_shown = StoredValue::new(None::<Uuid>);
    let on_needs_you = move |_| {
        // Only cards the search shows can be pointed at.
        let order: Vec<Uuid> = shown_tasks.with_untracked(|shown| {
            needs_you.with_untracked(|n| {
                n.iter().map(|(id, _)| *id).filter(|id| shown.iter().any(|t| t.id == *id)).collect()
            })
        });
        let Some(next) = next_after(&order, last_shown.get_value()) else {
            if needs_you.with_untracked(|n| !n.is_empty()) {
                toast::info("The search hides the tasks that need you.".to_string());
            }
            return;
        };
        last_shown.set_value(Some(next));
        if !reveal_card(next) {
            return;
        }
        let cue = highlight.get_untracked().map_or(0, |(_, n)| n.wrapping_add(1));
        highlight.set(Some((next, cue)));
        set_timeout(
            move || {
                if highlight.try_get_untracked().flatten() == Some((next, cue)) {
                    highlight.try_set(None);
                }
            },
            std::time::Duration::from_millis(HIGHLIGHT_MS),
        );
    };

    view! {
        <div data-testid="kanban-board" class="flex flex-col h-full min-w-0">
            // Header
            <div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-3 mb-6 flex-shrink-0 min-w-0">
                <div class="flex flex-wrap items-center gap-x-4 gap-y-2 min-w-0">
                    <div>
                        <h1 class="text-2xl font-bold text-white/90" style="text-align: left">"Tasks"</h1>
                        {move || (board_prefs.layout.get() == BoardLayout::Board).then(|| view! {
                            <p class="text-sm text-white/40 mt-0.5">"Drag and drop tasks to change status"</p>
                        })}
                    </div>
                    <div class="flex flex-wrap items-center gap-3 sm:ml-4">
                        // One button for the board's lifetime, so keyboard focus
                        // stays on it as the count changes.
                        <button
                            data-testid="header-needs-you"
                            data-count=move || needs_you_count().to_string()
                            aria-label=needs_you_label
                            aria-disabled=move || (needs_you_count() == 0).to_string()
                            title=needs_you_label
                            on:click=on_needs_you
                            class=move || if needs_you_count() == 0 {
                                "flex items-center gap-2 px-3 py-1.5 rounded-lg bg-white/5 cursor-default focus:outline-none focus-visible:ring-2 focus-visible:ring-white/30"
                            } else {
                                "flex items-center gap-2 px-3 py-1.5 rounded-lg bg-amber-500/15 border border-amber-400/40 hover:bg-amber-500/25 focus:outline-none focus-visible:ring-2 focus-visible:ring-amber-300 transition-colors"
                            }
                        >
                            <span class=move || if needs_you_count() == 0 { "text-xs text-white/40" } else { "text-xs font-medium text-amber-300" }>"Needs you:"</span>
                            <span class=move || if needs_you_count() == 0 { "text-sm font-medium text-white/50" } else { "text-sm font-semibold text-amber-200" }>{needs_you_count}</span>
                        </button>
                        {move || {
                            let (total, running, done) = task_stats();
                            view! {
                                <div class="flex items-center gap-2 px-3 py-1.5 rounded-lg bg-white/5">
                                    <span class="text-xs text-white/40">"Total:"</span>
                                    <span class="text-sm font-medium text-white/70">{total}</span>
                                </div>
                                <div data-testid="header-running" data-count=running.to_string() class="flex items-center gap-2 px-3 py-1.5 rounded-lg bg-blue-500/10">
                                    <span class="text-xs text-blue-400">"Running:"</span>
                                    <span class="text-sm font-medium text-blue-300">{running}</span>
                                </div>
                                <div class="flex items-center gap-2 px-3 py-1.5 rounded-lg bg-emerald-500/10">
                                    <span class="text-xs text-emerald-400">"Done:"</span>
                                    <span class="text-sm font-medium text-emerald-300">{done}</span>
                                </div>
                            }
                        }}
                    </div>
                </div>
                <div class="flex flex-wrap items-center gap-3">
                <TaskSearchToggle open=search_open query=search />
                <BoardPrefsToggle prefs=board_prefs />
                <button
                    data-testid="new-task-button"
                    on:click=on_create_click
                    class="flex items-center gap-2 px-5 py-2.5 rounded-lg bg-gradient-to-r from-blue-500 to-purple-500 hover:from-blue-600 hover:to-purple-600 text-white font-medium transition-all shadow-lg shadow-blue-500/20 hover:shadow-blue-500/30 hover:scale-[1.02] active:scale-[0.98]"
                >
                    <svg class="w-4 h-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 4v16m8-8H4" />
                    </svg>
                    "New Task"
                </button>
                </div>
            </div>

            <TaskSearch
                open=search_open
                query=search
                status=search_status
                shown=Signal::derive(move || shown_tasks.get())
                on_open=on_task_click
                sort=task_sort
            />

            // Kanban columns. On the board they fill the height left below the
            // header and each scrolls on its own; as a list they stack and the
            // list scrolls.
            <div
                data-testid="kanban-columns"
                data-layout=move || if board_prefs.layout.get() == BoardLayout::List { "list" } else { "board" }
                class=move || if board_prefs.layout.get() == BoardLayout::List {
                    "flex-1 min-h-0 flex flex-col gap-4 overflow-y-auto pb-4"
                } else {
                    "flex-1 min-h-0 flex gap-4 overflow-x-auto pb-4 snap-x snap-mandatory"
                }
            >
                {move || (board_prefs.layout.get() == BoardLayout::List).then(|| view! {
                    <TaskList
                        tasks=shown_tasks.into()
                        total=Signal::derive(move || tasks_signal.with(Vec::len))
                        older_done=older_done.into()
                        show_all_done=show_all_done.into()
                        on_set_show_all_done=on_set_show_all_done
                        sort=task_sort.into()
                        on_task_click=on_task_click
                        set_show_context_menu=set_show_context_menu
                        set_context_menu_pos=set_context_menu_pos
                        set_context_menu_task=set_context_menu_task
                    />
                })}
                {move || (board_prefs.layout.get() == BoardLayout::Board).then(|| BOARD_GROUPS.iter().map(|group| {
                    let column = &COLUMNS[group.shell];
                    let sections: Vec<ColumnData> = group.members.iter().map(|&i| COLUMNS[i].clone()).collect();
                    let status = column.status.clone();
                    let tasks = tasks_signal;
                    let drag_over = drag_over_column;

                    view! {
                        <KanbanColumn
                            status=status
                            column=column.clone()
                            sections=sections
                            tasks=tasks.into()
                            shown=shown_tasks.into()
                            query=search.into()
                            window_now=window_now.into()
                            older_done=older_done.into()
                            show_all_done=show_all_done.into()
                            on_set_show_all_done=on_set_show_all_done
                            sort=task_sort.into()
                            dragged_task=dragged_task.into()
                            set_dragged_task=set_dragged_task
                            drag_over_column=drag_over.into()
                            set_drag_over_column=set_drag_over_column
                            drag_over_position=drag_over_position.into()
                            set_drag_over_position=set_drag_over_position
                            set_tasks_signal=set_tasks_signal
                            on_task_click=on_task_click
                            show_context_menu=show_context_menu.into()
                            set_show_context_menu=set_show_context_menu
                            set_context_menu_pos=set_context_menu_pos
                            set_context_menu_task=set_context_menu_task
                            selected_tasks=selected_tasks_signal
                            set_selected_tasks=set_selected_tasks_writer
                            show_diff_modal=show_diff_modal
                            diff_content=diff_content
                            diff_stat_content=diff_stat_content
                            diff_title=diff_title
                            on_pr_created=on_pr_created
                            on_analyze_pr_comments=on_analyze_pr_comments
                            show_pr_candidates_modal=show_pr_candidates_modal
                            pr_candidate_task=pr_candidate_task
                            pr_candidates=pr_candidates
                            refresh_tasks=refresh_tasks
                            request_close=request_close
                        />
                    }
                }).collect::<Vec<_>>())}
            </div>

            // Task drawer, keyed by task: switching tasks mounts a new one.
            {move || drawer_task.get().map(|id| view! {
                <TaskDrawer
                    task_id=id
                    tasks=tasks_signal
                    activity=Signal::derive(move || live_activity.with(|m| m.get(&id).cloned()))
                    run_status=Signal::derive(move || live_runs.with(|r| r.status(&id)))
                    on_close=on_drawer_close
                    on_edit=on_drawer_edit
                    on_open=on_drawer_open
                    apply_task=apply_task
                    refresh_tasks=refresh_tasks
                />
            })}

            // Task edit modal
            <TaskEditModal
                show=Signal::from(show_modal)
                set_show=set_show_modal
                mode=Signal::from(modal_mode)
                tasks=Signal::from(tasks_signal)
                project_id=project_id_modal
                on_save=on_task_save
                on_delete=on_task_delete
            />
            
            // Context menu (rendered at Kanban level, shared by all cards)
            <TaskContextMenu
                show=Signal::from(show_context_menu)
                set_show=set_show_context_menu
                position=Signal::from(context_menu_pos)
                task=Signal::derive(move || context_menu_task.get())
                on_edit=on_context_edit
                on_delete=on_task_delete
                on_move=on_context_move
                apply_task=apply_task
                on_pr_created=on_pr_created
                on_analyze_pr_comments=on_analyze_pr_comments
                on_private_email_pr_error=on_private_email_pr_error
                on_request_close=on_context_request_close
            />

            <CloseWithoutMergeDialog
                pending=pending_close
                apply_task=apply_task
                refresh_tasks=refresh_tasks
            />

            // Diff modal (shared across all task cards)
            {move || {
                let title = diff_title.get();
                view! {
                    <DiffModal
                        show=show_diff_modal
                        diff=diff_content.into()
                        stat=diff_stat_content.into()
                        title=title
                    />
                }
            }}

            <PrReviewModal
                show=show_pr_review_modal
                task=pr_review_task
                plan=pr_review_plan
                loading=pr_review_loading
                applying=pr_review_applying
                error=pr_review_error
                auto_push=pr_review_auto_push
                dry_run=pr_review_dry_run
                last_apply=pr_review_last_apply
                item_status=pr_review_item_status
                overall_progress=pr_review_overall
                recorded=pr_review_recorded
                approved_replies=pr_review_selected_replies
                set_tasks=set_tasks_signal
                dialog=pr_review_dialog
                tasks=tasks_signal.into()
                refresh_tasks=refresh_tasks
            />

            <PrCandidatesModal
                show=show_pr_candidates_modal
                task=pr_candidate_task
                candidates=pr_candidates
                on_pr_created=on_pr_created
            />

            <PrPushRecoveryModal
                show=show_pr_recovery_modal
                task=pr_recovery_task
                plan=pr_recovery_plan
                email=pr_recovery_email
                loading=pr_recovery_loading
                on_pr_created=on_pr_created
            />
        </div>
    }
}

fn request_pr_push_recovery(
    task_value: Task,
    show: RwSignal<bool>,
    task: RwSignal<Option<Task>>,
    plan: RwSignal<Option<PrPushRecoveryPlan>>,
    email: RwSignal<String>,
    loading: RwSignal<bool>,
) {
    task.set(Some(task_value.clone()));
    plan.set(None);
    email.set(String::new());
    loading.set(true);
    show.set(true);

    spawn_local(async move {
        match get_pr_push_recovery(task_value.id.to_string()).await {
            Ok(recovery_plan) => {
                email.set(recovery_plan.suggested_email.clone().unwrap_or_default());
                plan.set(Some(recovery_plan));
            }
            Err(e) => {
                show.set(false);
                toast::error(format!("Could not prepare PR recovery: {}", e));
            }
        }
        loading.set(false);
    });
}

#[component]
fn PrCandidatesModal(
    show: RwSignal<bool>,
    task: RwSignal<Option<Task>>,
    candidates: RwSignal<Vec<PrCandidate>>,
    on_pr_created: Callback<Task>,
) -> impl IntoView {
    view! {
        <Show when=move || show.get()>
            <div
                class="fixed inset-0 z-[70] bg-black/60 flex items-center justify-center p-4"
                on:click=move |_| show.set(false)
            >
                <div
                    class="w-full max-w-2xl bg-[#0B0B0F] border border-white/10 rounded-xl shadow-2xl overflow-hidden"
                    on:click=move |e| e.stop_propagation()
                >
                    <div class="flex items-center justify-between px-5 py-4 border-b border-white/10">
                        <div>
                            <h2 class="text-lg font-semibold text-white/90">"Link Existing PR"</h2>
                            <p class="text-xs text-white/40">"Choose the PR that belongs to this task."</p>
                        </div>
                        <button
                            class="p-2 rounded-md hover:bg-white/10 text-white/60 transition-colors"
                            on:click=move |_| show.set(false)
                            aria-label="Close"
                        >
                            <svg class="w-5 h-5" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M6 18L18 6M6 6l12 12" />
                            </svg>
                        </button>
                    </div>

                    <div class="p-4 space-y-2 max-h-[60vh] overflow-y-auto">
                        {move || candidates.get().into_iter().map(|candidate| {
                            let candidate_for_click = candidate.clone();
                            view! {
                                <button
                                    class="w-full text-left p-3 rounded-lg bg-white/[0.04] border border-white/10 hover:border-yellow-500/50 hover:bg-yellow-500/10 transition-colors"
                                    on:click=move |_| {
                                        let Some(task_value) = task.get() else {
                                            return;
                                        };
                                        let pr_url = candidate_for_click.url.clone();
                                        show.set(false);
                                        spawn_local(async move {
                                            match link_existing_pr(task_value.id.to_string(), pr_url.clone()).await {
                                                Ok(Some(updated)) => {
                                                    on_pr_created.run(updated);
                                                    toast::success(format!("Linked PR: {}", pr_url));
                                                }
                                                Ok(None) => toast::error("Task not found while linking PR".to_string()),
                                                Err(e) => toast::error(format!("Failed to link PR: {}", e)),
                                            }
                                        });
                                    }
                                >
                                    <div class="flex items-center justify-between gap-3">
                                        <div class="min-w-0">
                                            <div class="text-sm font-medium text-white/90 truncate">
                                                {format!("#{} {}", candidate.number, candidate.title)}
                                            </div>
                                            <div class="text-xs text-white/45 truncate">
                                                {format!("{} - {} - {}", candidate.state, candidate.head_ref_name, candidate.reason)}
                                            </div>
                                        </div>
                                        <span class="text-xs text-yellow-300 flex-shrink-0">"Link"</span>
                                    </div>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn PrPushRecoveryModal(
    show: RwSignal<bool>,
    task: RwSignal<Option<Task>>,
    plan: RwSignal<Option<PrPushRecoveryPlan>>,
    email: RwSignal<String>,
    loading: RwSignal<bool>,
    on_pr_created: Callback<Task>,
) -> impl IntoView {
    let on_confirm = move |_| {
        let Some(task_value) = task.get() else {
            return;
        };
        let author_email = email.get();
        if author_email.trim().is_empty() || !author_email.contains('@') {
            toast::error("Enter a valid GitHub noreply email".to_string());
            return;
        }

        loading.set(true);
        spawn_local(async move {
            match recover_private_email_and_create_pr(task_value.id.to_string(), author_email).await {
                Ok(url) => {
                    let mut updated = task_value;
                    updated.pr_url = Some(url.clone());
                    updated.status = TaskStatus::PrCreated;
                    on_pr_created.run(updated);
                    show.set(false);
                    toast::success(format!("PR linked: {}", url));
                }
                Err(e) => toast::error(format!("Failed to recover PR push: {}", e)),
            }
            loading.set(false);
        });
    };

    view! {
        <Show when=move || show.get()>
            <div
                class="fixed inset-0 z-[75] bg-black/60 flex items-center justify-center p-4"
                on:click=move |_| {
                    if !loading.get() {
                        show.set(false);
                    }
                }
            >
                <div
                    class="w-full max-w-xl bg-[#0B0B0F] border border-white/10 rounded-xl shadow-2xl overflow-hidden"
                    on:click=move |e| e.stop_propagation()
                >
                    <div class="flex items-center justify-between px-5 py-4 border-b border-white/10">
                        <div class="min-w-0">
                            <h2 class="text-lg font-semibold text-white/90">"Fix PR Push"</h2>
                            <p class="text-xs text-white/40 truncate">
                                {move || task.get().map(|t| t.title).unwrap_or_else(|| "GitHub rejected the branch push".to_string())}
                            </p>
                        </div>
                        <button
                            class="p-2 rounded-md hover:bg-white/10 text-white/60 transition-colors"
                            on:click=move |_| show.set(false)
                            disabled=move || loading.get()
                            aria-label="Close"
                        >
                            <svg class="w-5 h-5" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M6 18L18 6M6 6l12 12" />
                            </svg>
                        </button>
                    </div>

                    <div class="p-5 space-y-4">
                        <Show
                            when=move || !loading.get() || plan.get().is_some()
                            fallback=|| view! {
                                <div class="py-10 text-center text-sm text-white/50">"Inspecting task branch..."</div>
                            }
                        >
                            {move || plan.get().map(|p| view! {
                                <div class="space-y-3">
                                    <div class="rounded-lg border border-yellow-500/25 bg-yellow-500/10 p-3 text-sm text-yellow-100">
                                        "GitHub rejected this push because the task commit author email is private. SlashIt can set the repo-local author email, rewrite only the task branch tip author, then retry without creating a duplicate PR."
                                    </div>

                                    <div class="grid grid-cols-[110px_1fr] gap-x-3 gap-y-2 text-xs">
                                        <span class="text-white/40">"Branch"</span>
                                        <span class="text-white/80 truncate">{p.branch_name.clone()}</span>
                                        <span class="text-white/40">"Commit"</span>
                                        <span class="text-white/80 truncate">{format!("{} {}", p.commit_sha.chars().take(12).collect::<String>(), p.commit_subject)}</span>
                                        <span class="text-white/40">"Current author"</span>
                                        <span class="text-white/80 truncate">{format!("{} <{}>", p.author_name, p.author_email)}</span>
                                    </div>

                                    <label class="block space-y-1">
                                        <span class="text-xs font-medium text-white/60">"GitHub noreply email"</span>
                                        <input
                                            class="w-full px-3 py-2 bg-white/[0.04] border border-white/10 rounded-lg text-sm text-white/90 focus:outline-none focus:border-yellow-500/50"
                                            prop:value=move || email.get()
                                            on:input=move |ev| email.set(event_target_value(&ev))
                                            placeholder="12345+user@users.noreply.github.com"
                                        />
                                    </label>
                                </div>
                            })}
                        </Show>
                    </div>

                    <div class="flex justify-end gap-2 px-5 py-4 border-t border-white/10">
                        <button
                            class="px-3 py-2 text-sm rounded-lg text-white/70 hover:bg-white/10 transition-colors"
                            on:click=move |_| show.set(false)
                            disabled=move || loading.get()
                        >
                            "Cancel"
                        </button>
                        <button
                            class="px-3 py-2 text-sm rounded-lg bg-yellow-500 text-black font-medium hover:bg-yellow-400 disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
                            on:click=on_confirm
                            disabled=move || loading.get() || plan.get().is_none()
                        >
                            {move || if loading.get() { "Fixing..." } else { "Fix and Create PR" }}
                        </button>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// The board-owned state of the PR-review dialog. Opening the dialog is
/// prepared here, so every way of opening it runs the same steps.
#[derive(Clone, Copy)]
struct PrReviewDialog {
    show: RwSignal<bool>,
    task: RwSignal<Option<Task>>,
    plan: RwSignal<Option<PrReviewPlan>>,
    /// The Fix comments the stored plan approves, as the backend last returned
    /// them. Replies are offered only for these, never for a checkbox ticked
    /// since (see `PrReviewPlan::approved_fix_ids`).
    recorded: RwSignal<Vec<u64>>,
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    last_apply: RwSignal<Option<PrReviewApplyResult>>,
    auto_push: RwSignal<bool>,
    auto_push_ready: RwSignal<bool>,
    /// The replies selected for posting, each with the text the person saw and
    /// whether a duplicate was accepted. A selection belongs to one opening, so
    /// `open` clears it; the backend still checks each text before posting.
    selected_replies: RwSignal<Vec<(u64, String, bool)>>,
    /// Whether the shown Task has an Apply or Sync in flight. The operation
    /// itself belongs to the backend; closing the dialog does not end it.
    applying: RwSignal<bool>,
    /// Set until the opening has read the backend's Apply, which may replace
    /// the plan, so no edit is made that it would discard.
    reattaching: RwSignal<bool>,
    /// Set while the backend's Apply could not be read. It says nothing about
    /// the Apply itself, and editing stays locked until a retry reads it.
    unverified_apply: RwSignal<Option<UnverifiedApply>>,
    /// Advanced by every `open`. An asynchronous operation records the opening
    /// it started from, and may change the dialog only while that one is shown.
    generation: RwSignal<u64>,
    /// Advanced when a change to the stored plan can alter a reply's stage
    /// (for example a test attestation), so the stage summary is read again.
    stage_refresh: RwSignal<u64>,
    /// Advanced when a read of the pull request starts, or when an operation makes
    /// an earlier one obsolete. Only the latest read's result is used.
    delivery_read: RwSignal<u64>,
    /// What the latest read established about the plan shown.
    delivery_check: RwSignal<DeliveryCheck>,
    /// Which fix commits are under the commit of the publication record last read. It names
    /// that commit, so it never speaks for another record.
    publication_history: RwSignal<Option<PublicationHistory>>,
    /// The latest finished read found that Auto-push would refuse the committed fixes, so
    /// applying again cannot push them. Kept while a new read runs.
    auto_push_held: RwSignal<bool>,
}

/// Whether the stored delivery records were confirmed on the pull request now.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DeliveryCheck {
    /// Not read yet.
    Reading,
    /// Read, and accepted for the analysis shown. Holds the fixes that read
    /// itself found on the pull request.
    Confirmed(Vec<VerifiedFix>),
    /// The read failed, for this reason: the records are from an earlier one.
    Failed(String),
}

impl DeliveryCheck {
    /// Whether this check found the item's fix, in the commit the item names now.
    fn verifies(&self, item: &PrReviewItem) -> bool {
        let DeliveryCheck::Confirmed(found) = self else { return false };
        item.fix_commit.as_ref().is_some_and(|commit| {
            found.iter().any(|f| f.comment_id == item.comment_id && &f.commit == commit)
        })
    }

    /// Why a fix this check does not verify gets no reply now.
    fn unverified_reason(&self) -> &'static str {
        match self {
            DeliveryCheck::Reading => "The pull request is being checked for this fix.",
            DeliveryCheck::Confirmed(_) => "The last check did not find this fix on the pull request.",
            DeliveryCheck::Failed(_) => "The pull request could not be checked for this fix now. Close this review and open it again to retry.",
        }
    }
}

/// A lookup of the backend's Apply that gave up.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnverifiedApply {
    /// The attempt that was seen running before the reads failed.
    watched: Option<Uuid>,
    error: String,
}

impl UnverifiedApply {
    fn message(&self) -> String {
        let (state, about) = match self.watched {
            Some(_) => ("Disconnected from the running Apply", "It may still be running or have finished."),
            None => ("Apply status is unverified", "An Apply of this Task may be running."),
        };
        format!(
            "{state}: SlashIt could not read it. {about} Editing stays locked until it is read. {}",
            self.error
        )
    }
}

/// The opening an asynchronous PR-review operation started from: the dialog's
/// generation at that time and the Task it showed then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReviewOpening {
    generation: u64,
    task_id: Uuid,
}

impl PrReviewDialog {
    /// The opening the dialog shows now, or `None` when it shows no Task.
    /// Uses the `try_` reads: a result can finish after the board that owns
    /// these signals was disposed (for example, on a project switch), and a
    /// plain read would panic there. A disposed dialog shows nothing.
    fn opening(self) -> Option<ReviewOpening> {
        let task_id = self
            .task
            .try_with_untracked(|t| t.as_ref().map(|t| t.id))??;
        Some(ReviewOpening {
            generation: self.generation.try_get_untracked()?,
            task_id,
        })
    }

    /// Whether an operation that began at `opening` may still change the
    /// dialog. Only the same opening of the same Task qualifies: a result from
    /// an earlier opening must not overwrite another Task's plan, approvals,
    /// selections or errors. The Task's board record is updated separately.
    fn shows(self, opening: ReviewOpening) -> bool {
        self.opening() == Some(opening)
    }

    /// Whether an Apply now would push the fixes that are already committed.
    fn pushes_committed_fixes(self) -> bool {
        self.auto_push.get() && !self.auto_push_held.get()
    }

    fn can_apply(self) -> bool {
        self.auto_push_ready.try_get_untracked().unwrap_or(false)
    }

    /// Adopts the plan an operation of `opening` returned, and reports whether
    /// it did. A plan from an earlier opening is dropped, nothing else changes.
    fn adopt_plan(self, opening: ReviewOpening, plan: PrReviewPlan) -> bool {
        if !self.shows(opening) {
            return false;
        }
        self.recorded.set(plan.approved_fix_ids());
        self.plan.set(Some(plan));
        true
    }

    /// Takes the delivery records of the stored plan a reconciliation returned,
    /// and keeps the Human's unsaved drafts. Dropped for an earlier opening and
    /// for a plan of another analysis.
    fn adopt_reconciled(self, opening: ReviewOpening, mut stored: PrReviewPlan) -> bool {
        if !self.shows(opening) {
            return false;
        }
        stored.backfill_lifecycle_from_last_apply();
        let Some(mut shown) = self.plan.get_untracked() else {
            return false;
        };
        let before = shown.clone();
        if !shown.adopt_delivery(&stored) {
            return false;
        }
        self.recorded.set(stored.approved_fix_ids());
        // Rows are redrawn from the plan, so an unchanged one is left alone.
        if shown != before {
            self.plan.set(Some(shown));
        }
        true
    }

    /// Starts a read of the pull request, which makes every earlier one obsolete.
    fn begin_delivery_read(self) -> u64 {
        self.delivery_check.set(DeliveryCheck::Reading);
        self.delivery_read.update(|n| *n += 1);
        self.delivery_read.get_untracked()
    }

    /// Records what `read` established, and reports whether its result may be
    /// used: a read that is no longer the latest changes nothing.
    fn settle_delivery_read(self, read: u64, check: DeliveryCheck) -> bool {
        if self.delivery_read.try_get_untracked() != Some(read) {
            return false;
        }
        self.delivery_check.set(check);
        true
    }

    /// Finishes `read`, started for `opening`, with the backend's `answer`. The
    /// records are confirmed only after the analysis shown took them: an answer
    /// about another analysis says nothing about the one shown. Returns whether
    /// the plan was adopted, or `None` when `read` is no longer the latest.
    fn finish_delivery_read(
        self,
        opening: ReviewOpening,
        read: u64,
        answer: &Result<Option<ReconciledPrReview>, String>,
    ) -> Option<bool> {
        if self.delivery_read.try_get_untracked() != Some(read) {
            return None;
        }
        let mut check = delivery_check_of(answer);
        let mut adopted = false;
        let mut held = false;
        if let Ok(Some(answer)) = answer {
            adopted = self.adopt_reconciled(opening, answer.plan.clone());
            if adopted {
                self.publication_history.set(answer.publication_history.clone());
                held = answer.auto_push_held;
            } else {
                check = DeliveryCheck::Failed(
                    "The review shown here is not the stored one that was checked. Close it and open it again.".to_string(),
                );
            }
        }
        self.auto_push_held.set(held);
        self.settle_delivery_read(read, check).then_some(adopted)
    }

    /// Reads the delivery records again after an operation of `opening` that may
    /// have changed the stored plan, whether or not it succeeded.
    fn refresh_delivery(self, opening: ReviewOpening) {
        if self.shows(opening) {
            self.stage_refresh.update(|n| *n += 1);
        }
    }

    /// Shows the error of a failed attestation of `opening`, and reads the reply
    /// stages again. A save that published but was not confirmed durable is in
    /// place, so the stage summary must not keep the state from before it. Only
    /// the same opening is changed.
    fn attestation_failed(self, opening: ReviewOpening, attest_error: RwSignal<Option<String>>, error: String) {
        if !self.shows(opening) {
            return;
        }
        attest_error.set(Some(error));
        self.stage_refresh.update(|n| *n += 1);
    }

    /// Reports a refused or failed operation of `opening`. The error is shown;
    /// the plan is left as it is, so the Human's drafts (decision, approval,
    /// note, instruction) are not replaced by the stored plan.
    fn report_failure(self, opening: ReviewOpening, message: String) -> bool {
        if !self.shows(opening) {
            return false;
        }
        self.error.set(Some(message));
        true
    }

    /// Applies the Project's saved Auto-push default read for `opening`, which
    /// started from the cached `started_with`. A failed read (`saved` is
    /// `None`) falls back to the safe default: off. A cached value cannot
    /// authorize Apply until this read settles.
    fn adopt_saved_auto_push(
        self,
        opening: ReviewOpening,
        started_with: crate::models::PrReviewDefaults,
        saved: Option<crate::models::PrReviewDefaults>,
    ) -> bool {
        if !self.shows(opening) {
            return false;
        }
        if self.auto_push.try_get_untracked() == Some(started_with.auto_push) {
            self.auto_push.set(saved.is_some_and(|d| d.auto_push));
        }
        self.auto_push_ready.set(true);
        true
    }

    /// Whether the shown plan is for another pull request than `op`, or from a
    /// later analysis, so how `op` ended no longer describes it.
    fn supersedes(self, op: &PrApplyOperation) -> bool {
        self.plan.with_untracked(|p| {
            p.as_ref()
                .is_some_and(|p| p.pr_url != op.pr_url || p.generated_at > op.generated_at)
        })
    }

    /// Gives up reading the backend's Apply: stops showing it as running, which
    /// can no longer be told, and keeps editing locked until a retry.
    fn lose_apply_lookup(self, opening: ReviewOpening, watched: Option<Uuid>, error: String) {
        if !self.shows(opening) {
            return;
        }
        self.applying.set(false);
        self.reattaching.set(true);
        self.unverified_apply.set(Some(UnverifiedApply { watched, error }));
    }

    /// Shows how an Apply ended, unless a later analysis supersedes it. The plan
    /// that comes with it is the stored one, read now, so it replaces the shown
    /// one (the board record may not have been refreshed yet).
    fn adopt_finished_apply(self, opening: ReviewOpening, watched: bool, op: PrApplyOperation) {
        if !self.shows(opening) || (!watched && self.supersedes(&op)) {
            return;
        }
        let failure = apply_failure_message(op.outcome, op.error.as_deref());
        let shown_at = self
            .last_apply
            .with_untracked(|a| a.as_ref().map(|a| a.applied_at));
        // The same timestamp is this Apply's stored record, which has no outcome.
        let not_older = op
            .result
            .as_ref()
            .is_some_and(|r| !r.dry_run && shown_at.is_none_or(|at| r.applied_at >= at));
        if let Some(mut plan) = op.plan {
            plan.backfill_lifecycle_from_last_apply();
            self.adopt_plan(opening, plan);
        }
        if let Some(mut result) = op.result.filter(|r| watched || not_older || r.dry_run) {
            result.outcome = op.outcome;
            result.outcome_error = op.error;
            self.last_apply.set(Some(result));
        }
        if let Some(message) = failure {
            self.error.set(Some(message));
        }
    }

    /// Clears the replies selected for posting after a Sync that began at
    /// `opening`, but only while that opening is shown.
    fn release_selected_replies(self, opening: ReviewOpening) -> bool {
        if !self.shows(opening) {
            return false;
        }
        self.selected_replies.set(Vec::new());
        true
    }
}

impl PrReviewDialog {
    /// Prepares and shows the dialog for `task`. Returns `true` when no usable
    /// plan is cached, so the caller must analyze the task's comments.
    fn open(self, task: Task, defaults: crate::models::PrReviewDefaults) -> bool {
        // Every operation started before this opening is now stale, and what was
        // verified for an earlier one is not verified for this one.
        self.generation.update(|g| *g += 1);
        self.begin_delivery_read();
        // Auto-push is a choice for one dialog opening. Every opening starts
        // from the Project's saved default (off unless the Project turned it
        // on), so enabling it for one Task never reaches another, or the same
        // Task on a later opening. Nothing else resets it while the dialog is
        // open.
        self.auto_push.set(defaults.auto_push);
        self.auto_push_ready.set(false);
        self.auto_push_held.set(false);
        // Reply selections follow the same rule: a Task A selection must not
        // leave Task B's Post button enabled.
        self.selected_replies.set(Vec::new());
        // Another Task's Apply must not lock this one.
        self.applying.set(false);
        self.reattaching.set(true);
        self.unverified_apply.set(None);
        self.task.set(Some(task.clone()));
        self.error.set(None);
        self.last_apply.set(task.pr_review_plan.as_ref().and_then(|p| p.last_apply.clone()));
        // Reuse cached plan only when it actually has content. An empty
        // cache (from a prior empty-fetch or older app version) would block
        // the backend call and the user could never refresh by reopening.
        let has_useful_cache = task
            .pr_review_plan
            .as_ref()
            .map(|p| !p.comments.is_empty() || !p.items.is_empty())
            .unwrap_or(false);
        if has_useful_cache {
            // Reconcile lifecycle flags from the persisted last_apply before
            // showing — older plans saved before per-item flags existed have
            // fix_done/reply_posted=false on items the prior apply actually
            // landed, so the badges would lie otherwise.
            let mut cached = task.pr_review_plan.clone().expect("checked above");
            cached.backfill_lifecycle_from_last_apply();
            self.recorded.set(cached.approved_fix_ids());
            self.plan.set(Some(cached));
            self.loading.set(false);
            self.show.set(true);
            return false;
        }
        self.plan.set(None);
        self.loading.set(true);
        self.show.set(true);
        true
    }
}

/// The error to show for an Apply that ended with `outcome`. Only
/// [`PrApplyOutcome::Completed`] is a success; no outcome at all is not one.
fn apply_failure_message(outcome: Option<PrApplyOutcome>, why: Option<&str>) -> Option<String> {
    let ended = match outcome {
        Some(PrApplyOutcome::Completed) => return None,
        Some(PrApplyOutcome::Cancelled) => "Apply was cancelled",
        Some(PrApplyOutcome::Failed) => "Failed to apply PR fixes",
        Some(PrApplyOutcome::Partial) => "Apply only partly completed",
        Some(PrApplyOutcome::Unknown) => "Apply outcome is unknown",
        None => return Some(APPLY_OUTCOME_UNVERIFIED.to_string()),
    };
    Some(format!("{ended}: {}", why.unwrap_or_default()))
}

const APPLY_OUTCOME_UNVERIFIED: &str = "Apply outcome is unverified. Check the Task Checkout and \
                                        the pull request before applying again.";

/// What to announce for the answer to an Apply: a success message, or the
/// error when this run did not complete.
fn apply_announcement(result: &PrReviewApplyResult) -> Result<String, String> {
    if let Some(failure) = apply_failure_message(result.outcome, result.outcome_error.as_deref()) {
        return Err(failure);
    }
    let mut msg = String::from(if result.dry_run { "Dry-run complete. " } else { "Applied. " });
    if result.pushed { msg.push_str("Pushed. "); }
    // A completed run says why it held the requested push.
    if let Some(held) = &result.outcome_error {
        msg.push_str(held);
        msg.push(' ');
    }
    if result.replies_posted > 0 {
        msg.push_str(&format!("Posted {} replies. ", result.replies_posted));
    }
    if !result.reply_errors.is_empty() {
        msg.push_str(&format!("{} reply errors.", result.reply_errors.len()));
    }
    Ok(msg)
}

/// Whether the attempt being followed is no longer the one reported.
fn lost_watched_attempt(watched: Option<Uuid>, reported: Option<Uuid>) -> bool {
    watched.is_some_and(|watched| reported != Some(watched))
}

/// Shown when the backend stops reporting an Apply it reported as running.
const APPLY_OUTCOME_LOST: &str = "Apply outcome is unverified: SlashIt no longer reports it. Check \
                                  the Task Checkout and the pull request before applying again.";

/// How many times in a row a read of an Apply may fail before the dialog stops
/// and says it cannot verify it.
const APPLY_READ_ATTEMPTS: u32 = 5;

/// Shows the backend's Apply of the opened Task: its progress while it runs,
/// and how it ended. Stops once it has ended, or the dialog is closed or shows
/// another opening; the Apply itself continues either way.
fn follow_pr_apply(
    dialog: PrReviewDialog,
    opening: ReviewOpening,
    dry_run: RwSignal<bool>,
    item_status: RwSignal<std::collections::HashMap<u64, PrItemStatus>>,
    overall: RwSignal<Option<(usize, usize)>>,
    seen: Option<Uuid>,
) {
    spawn_local(async move {
        // The attempt seen running, the only one whose end this may announce.
        let mut watched = seen;
        let mut failed_reads = 0;
        loop {
            let followed = watched.map(|id| id.to_string());
            let read = get_pr_apply_operation(opening.task_id.to_string(), followed).await;
            if !dialog.shows(opening) || !dialog.show.try_get_untracked().unwrap_or(false) {
                return;
            }
            // Cleared in the same step that applies the answer below.
            if read.is_ok() {
                failed_reads = 0;
                dialog.reattaching.set(false);
            }
            if let Ok(op) = &read {
                if lost_watched_attempt(watched, op.as_ref().map(|op| op.attempt_id)) {
                    watched = None;
                    overall.set(None);
                    dialog.applying.set(false);
                    dialog.report_failure(opening, APPLY_OUTCOME_LOST.to_string());
                    // A later attempt that is still running is followed.
                    if !op.as_ref().is_some_and(|op| op.outcome.is_none()) {
                        return;
                    }
                }
            }
            match read {
                Ok(Some(op)) => {
                    if watched.is_none() && op.outcome.is_some() && dialog.supersedes(&op) {
                        return;
                    }
                    item_status.set(
                        op.items
                            .iter()
                            .filter_map(|(id, state)| {
                                let state = match state {
                                    PrApplyItemState::Running => PrItemStatus::Running,
                                    PrApplyItemState::Succeeded => PrItemStatus::Succeeded,
                                    PrApplyItemState::Failed(e) => PrItemStatus::Failed(e.clone()),
                                };
                                Some((id.parse().ok()?, state))
                            })
                            .collect(),
                    );
                    if op.outcome.is_none() {
                        watched = Some(op.attempt_id);
                        dry_run.set(op.dry_run);
                        overall.set(op.current.zip(op.total));
                        dialog.applying.set(true);
                    } else {
                        overall.set(None);
                        if watched.is_some() {
                            dialog.applying.set(false);
                        }
                        dialog.adopt_finished_apply(opening, watched.is_some(), op);
                        // It wrote the plan itself, with or without a result.
                        if watched.is_some() {
                            dialog.refresh_delivery(opening);
                        }
                        return;
                    }
                }
                Ok(None) => return,
                // A failed read says nothing about the Apply.
                Err(error) => {
                    failed_reads += 1;
                    if failed_reads >= APPLY_READ_ATTEMPTS {
                        overall.set(None);
                        dialog.lose_apply_lookup(opening, watched, error);
                        return;
                    }
                }
            }
            gloo_timers::future::TimeoutFuture::new(1_000).await;
        }
    });
}

#[component]
fn PrReviewModal(
    show: RwSignal<bool>,
    task: RwSignal<Option<Task>>,
    plan: RwSignal<Option<PrReviewPlan>>,
    loading: RwSignal<bool>,
    applying: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    auto_push: RwSignal<bool>,
    dry_run: RwSignal<bool>,
    last_apply: RwSignal<Option<PrReviewApplyResult>>,
    item_status: RwSignal<std::collections::HashMap<u64, PrItemStatus>>,
    overall_progress: RwSignal<Option<(usize, usize)>>,
    recorded: RwSignal<Vec<u64>>,
    approved_replies: RwSignal<Vec<(u64, String, bool)>>,
    set_tasks: WriteSignal<Vec<Task>>,
    dialog: PrReviewDialog,
    /// The board's own records, for the Task's publication as it stands.
    tasks: Signal<Vec<Task>>,
    refresh_tasks: Callback<()>,
) -> impl IntoView {
    let show_raw_comments = RwSignal::new(false);
    // Default true once an apply has happened — focus on what's new since.
    let show_only_new = RwSignal::new(false);
    let discussing = RwSignal::new(false);

    // Asked for in this dialog opening: make unconfirmed fixes again.
    let remake_unproven = RwSignal::new(false);
    Effect::new(move |_| {
        dialog.generation.track();
        remake_unproven.set(false);
    });
    // The Task as the board holds it now; the dialog's own copy is from its opening.
    let live_task = Memo::new(move |_| {
        let id = task.with(|t| t.as_ref().map(|t| t.id))?;
        tasks.with(|all| all.iter().find(|t| t.id == id).cloned()).or_else(|| task.get())
    });
    let publication = Memo::new(move |_| live_task.with(|t| t.as_ref().and_then(|t| t.pr_publication.clone())));

    // Approved fixes Apply still has something to do for. A completed fix is not
    // among them.
    let pending_fix_count = move || {
        let (push, dry, remake) = (dialog.pushes_committed_fixes(), dry_run.get(), remake_unproven.get());
        plan.with(|p| p.as_ref().map_or(0, |p| {
            p.items.iter().filter(|i| i.needs_apply(push, dry, remake)).count()
        }))
    };
    // Approvals given or removed here that the stored plan does not hold yet.
    // Apply records both, also when no fix has work left.
    let unrecorded_approvals = move || {
        if dry_run.get() {
            return 0;
        }
        plan.with(|p| p.as_ref().map_or(0, |p| {
            recorded.with(|recorded| p.unrecorded_approval_changes(recorded))
        }))
    };
    let unconfirmed_count = move || plan.with(|p| p.as_ref().map_or(0, |p| {
        p.items.iter().filter(|i| i.needs_apply(false, true, true) && i.fix_done).count()
    }));
    // Publishing is offered here only while a fix's commit is not verified on the
    // pull request, and never beside another operation of this dialog.
    let publish_target = Memo::new(move |before: Option<&Option<Uuid>>| {
        if !show.get() || applying.get() || loading.get() || discussing.get() || dialog.reattaching.get() {
            return None;
        }
        let target = live_task.with(|t| t.as_ref().filter(|t| t.pr_url.is_some() && t.branch_name.is_some()).map(|t| t.id))?;
        let offered = before.copied().flatten() == Some(target);
        let owed = plan.with(|p| p.as_ref().is_some_and(|p| publication.with(|publication| {
            dialog.delivery_check.with(|check| p.items.iter().any(|i| publication_owed(i, publication.as_ref(), check, offered)))
        })));
        owed.then_some(target)
    });

    // Question items the user has annotated, ready to send back to the agent.
    let pending_discussion_count = move || plan.get()
        .map(|p| p.items.iter()
            .filter(|i| matches!(i.decision, PrReviewDecisionKind::Question)
                && !i.user_note.trim().is_empty())
            .count())
        .unwrap_or(0);

    // Filter: when "only new" is on and we have a previous apply, hide items
    // whose related comment hasn't been updated since the last apply.
    let item_visible = move |it: &PrReviewItem, p: &PrReviewPlan| -> bool {
        if !show_only_new.get() { return true; }
        let Some(la) = last_apply.get() else { return true; };
        let Some(cid) = it.comment_id else { return true; };
        let Some(comment) = p.comments.iter().find(|c| c.id == Some(cid)) else { return true; };
        let ts = comment.updated_at.or(comment.created_at);
        ts.map(|t| t > la.applied_at).unwrap_or(true)
    };

    // True whenever any async PR-review operation is in flight. Used to lock
    // the modal so the user can't mutate state mid-run. Memoized so per-item
    // children can subscribe without re-computing on every signal tick.
    // Reply Sync has no backend operation to reattach to, so the dialog stays
    // open until it ends.
    let syncing = RwSignal::new(false);
    let busy_memo = Memo::new(move |_| {
        loading.get() || applying.get() || discussing.get() || dialog.reattaching.get()
    });
    let busy = move || busy_memo.get();

    // The review list's shape and row keys. Each changes only when the list
    // itself changes, so a row is not rebuilt on every edit to another item.
    let list_shape = Memo::new(move |_| plan.with(|p| match p {
        None => ReviewListShape::Absent,
        Some(p) if p.comments.is_empty() => ReviewListShape::NoComments,
        Some(p) if p.items.is_empty() => ReviewListShape::NoItems,
        Some(_) => ReviewListShape::Items,
    }));
    // Each row finds its item by key. The key-to-position map is built once per
    // plan change here, not once per row: a row then looks up its position.
    let key_positions = Memo::new(move |_| plan.with(|p| {
        p.as_ref().map_or_else(std::collections::HashMap::new, |p| {
            review_item_keys(&p.items)
                .into_iter()
                .enumerate()
                .map(|(idx, key)| (key, idx))
                .collect::<std::collections::HashMap<String, usize>>()
        })
    }));
    let visible_item_keys = Memo::new(move |_| plan.with(|p| p.as_ref().map(|p| {
        review_item_keys(&p.items).into_iter().zip(&p.items)
            .filter(|(_, it)| item_visible(it, p))
            .map(|(key, _)| key)
            .collect::<Vec<String>>()
    }).unwrap_or_default()));
    let hidden_items = Memo::new(move |_| plan.with(|p| p.as_ref().map_or(0, |p| {
        p.items.iter().filter(|it| !item_visible(it, p)).count()
    })));

    // Auto-scroll the modal's scrollable body to the top whenever a fresh
    // apply/dry-run result lands, so the new result panel (rendered at the
    // top of the items list) is immediately visible without manual scrolling.
    let content_ref = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if last_apply.get().is_some() {
            if let Some(el) = content_ref.get() {
                el.set_scroll_top(0);
            }
        }
    });

    // The plan is reconciled with the task branch and the pull request whenever
    // the dialog opens (which sets `last_apply`), after each Apply and when the
    // publication record changes, so what it shows between Syncs is what was
    // read. Only the latest read is used: an older response could put back a plan
    // that was changed since. Apply and Sync write the plan themselves and ask for
    // a new read when they end, so none starts while one runs.
    let reply_stages = RwSignal::new(String::new());
    Effect::new(move |_| {
        let _ = last_apply.get();
        let _ = dialog.stage_refresh.get();
        publication.track();
        let Some(opening) = dialog.opening() else {
            return;
        };
        let this_read = dialog.begin_delivery_read();
        if applying.get_untracked() {
            return;
        }
        reply_stages.set(String::new());
        spawn_local(async move {
            let read = crate::services::pr_service::reconcile_pr_review_fixes(opening.task_id.to_string()).await;
            let Some(adopted) = dialog.finish_delivery_read(opening, this_read, &read) else { return };
            let Ok(Some(read)) = read else { return };
            if adopted {
                reply_stages.set(crate::services::pr_service::reply_stage_summary(&read.reply_stages).unwrap_or_default());
            }
            let _ = set_tasks.try_update(|tasks| {
                if let Some(t) = tasks.iter_mut().find(|t| t.id == opening.task_id) {
                    t.pr_review_plan = Some(read.plan);
                }
            });
        });
    });

    let trigger_analyze = move |force: bool| {
        let Some(task_value) = task.get() else { return; };
        if busy() { return; }
        let Some(opening) = dialog.opening() else { return; };
        if !force {
            let cached = task_value.pr_review_plan.clone()
                .filter(|p| !p.comments.is_empty() || !p.items.is_empty());
            if let Some(mut cached) = cached {
                // Surface badges immediately for items the previous run
                // already addressed — old plans on disk pre-date the
                // lifecycle fields and would otherwise look blank.
                cached.backfill_lifecycle_from_last_apply();
                last_apply.set(cached.last_apply.clone());
                show_only_new.set(cached.last_apply.is_some());
                recorded.set(cached.approved_fix_ids());
                plan.set(Some(cached));
                error.set(None);
                return;
            }
        }
        // Shown again if the analysis is refused, so the Human can still
        // correct (and save) what the refusal names.
        let shown = plan.get_untracked();
        plan.set(None);
        error.set(None);
        loading.set(true);
        spawn_local(async move {
            match analyze_pr_comments(task_value.id.to_string()).await {
                Ok(mut p) => {
                    if dialog.shows(opening) {
                        p.backfill_lifecycle_from_last_apply();
                        show_only_new.set(p.last_apply.is_some());
                        dialog.adopt_plan(opening, p);
                        error.set(None);
                        dialog.stage_refresh.update(|n| *n += 1);
                    }
                }
                Err(e) => {
                    if dialog.shows(opening) {
                        plan.set(shown);
                        error.set(Some(format!("Failed to analyze PR comments: {}", e)));
                    }
                }
            }
            if dialog.shows(opening) {
                loading.set(false);
            }
        });
    };

    let on_apply = move |_| {
        if !dialog.can_apply() {
            return;
        }
        let Some(task_value) = task.get() else { return; };
        let Some(opening) = dialog.opening() else { return; };
        let Some(current_plan) = plan.get() else {
            toast::error("No plan loaded".to_string());
            return;
        };
        if pending_fix_count() == 0 && unrecorded_approvals() == 0 {
            toast::error("No approved fix is waiting to be applied".to_string());
            return;
        }

        let opts = AddressPrReviewOptions {
            auto_push: auto_push.get(),
            dry_run: dry_run.get(),
            remake_unproven: remake_unproven.get(),
        };
        // Clear the prior preview/report and any stale error so the user
        // doesn't stare at the previous run's output while the new one runs.
        let previous_apply = last_apply.get_untracked();
        last_apply.set(None);
        error.set(None);
        // Reset per-item status + overall counter so the previous run's
        // checkmarks don't bleed into this one. Backend events will repopulate.
        item_status.update(|m| m.clear());
        overall_progress.set(None);
        applying.set(true);
        let task_id = task_value.id.to_string();
        spawn_local(async move {
            match address_pr_review(task_id.clone(), current_plan, opts).await {
                Ok(result) => {
                    let announcement = apply_announcement(&result);
                    let was_dry_run = result.dry_run;
                    if dialog.shows(opening) {
                        last_apply.set(Some(result));
                    }
                    match announcement {
                        Ok(msg) => toast::success(msg),
                        Err(failure) => {
                            dialog.report_failure(opening, failure.clone());
                            toast::error(failure);
                        }
                    }
                    // Refresh task PR state so the card moves if reviewer reacts.
                    // Also propagate the updated PR-review plan back into the modal so
                    // the new fix_done / reply_posted flags drive the per-item badges
                    // without needing the modal to be reopened.
                    let task_id_inner = task_id.clone();
                    spawn_local(async move {
                        if let Ok(Some(updated)) = refresh_task_pr_state(task_id_inner).await {
                            // A dry run stores nothing, so the stored plan would
                            // replace the Human's unsaved drafts.
                            if let Some(refreshed_plan) = updated.pr_review_plan.clone().filter(|_| !was_dry_run) {
                                dialog.adopt_plan(opening, refreshed_plan);
                            }
                            let _ = set_tasks.try_update(|tasks| {
                                if let Some(t) = tasks.iter_mut().find(|t| t.id == updated.id) {
                                    *t = updated;
                                }
                            });
                        }
                        // Also when that refresh failed: the fixes were made, and the
                        // dialog must not go on offering them as pending.
                        dialog.refresh_delivery(opening);
                    });
                }
                Err(e) => {
                    let msg = format!("Apply did not succeed: {}", e);
                    // There is no new result to show in place of the last one.
                    if dialog.shows(opening) {
                        last_apply.set(previous_apply);
                    }
                    dialog.report_failure(opening, msg.clone());
                    // Fixes are saved as they are made, so some may be on record.
                    dialog.refresh_delivery(opening);
                    toast::error(msg);
                }
            }
            if dialog.shows(opening) {
                applying.set(false);
            }
        });
    };

    let on_discuss = move |_| {
        let Some(task_value) = task.get() else { return; };
        let Some(opening) = dialog.opening() else { return; };
        let Some(current_plan) = plan.get() else { return; };
        if pending_discussion_count() == 0 {
            toast::error("Add a note to at least one Question item first".to_string());
            return;
        }
        error.set(None);
        discussing.set(true);
        let task_id = task_value.id.to_string();
        spawn_local(async move {
            match discuss_pr_review_questions(task_id, current_plan).await {
                Ok(updated) => {
                    if dialog.shows(opening) {
                        dialog.adopt_plan(opening, updated);
                        error.set(None);
                        dialog.refresh_delivery(opening);
                    }
                    toast::success("Agent re-evaluated the questions".to_string());
                }
                Err(e) => {
                    let msg = format!("Failed to discuss: {}", e);
                    dialog.report_failure(opening, msg.clone());
                    toast::error(msg);
                }
            }
            discussing.set(false);
        });
    };

    // Saves only the instructions, with no agent run and no PR-head check, so
    // the Human can clear an override that blocks re-analysis. The drafts
    // stay; the plan takes the saved revision.
    let on_save_instructions = move |_| {
        let Some(task_value) = task.get() else { return; };
        let Some(opening) = dialog.opening() else { return; };
        let Some(current_plan) = plan.get() else { return; };
        error.set(None);
        let task_id = task_value.id;
        spawn_local(async move {
            match save_pr_review_instructions(task_id.to_string(), current_plan).await {
                Ok(saved) => {
                    if dialog.shows(opening) {
                        plan.update(|p| if let Some(p) = p.as_mut() {
                            p.human_edit_revision = saved.human_edit_revision;
                        });
                    }
                    set_tasks.update(|tasks| {
                        if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id) {
                            t.pr_review_plan = Some(saved);
                        }
                    });
                    // A read that began before this save is obsolete.
                    dialog.refresh_delivery(opening);
                    toast::success("Instructions saved".to_string());
                }
                Err(e) => {
                    let msg = format!("Failed to save instructions: {}", e);
                    dialog.report_failure(opening, msg.clone());
                    toast::error(msg);
                }
            }
        });
    };

    // The replies Sync may post, each with the exact text it would post. A
    // reply is owed only for an approved fix with a public reply the fix agent
    // wrote, not yet posted, whose commit the current check found on the PR. The
    // triage reasoning is internal and is never offered as a reply. The backend
    // makes the final check on whatever is approved here.
    let owed_replies = move || plan.get()
        .map(|p| p.items.iter()
            .filter(|i| recorded.with(|r| dialog.delivery_check.with(|c| reply_offered(i, r, c))))
            .filter_map(|i| {
                let id = i.comment_id?;
                let body = slashit_review_content::public_reply(i.pr_reply_text.as_deref())?;
                // The same text the backend publishes: a PR-level reply names its comment.
                let mut same_id = p.comments.iter().filter(|c| c.id == Some(id));
                let text = match (same_id.next(), same_id.next()) {
                    (Some(c), None) if !matches!(c.kind, PrCommentKind::Inline) => {
                        slashit_review_content::pr_level_reply_text(c.url.as_deref(), &c.author, &body)
                    }
                    _ => body,
                };
                Some((id, i.summary.clone(), text, i.reply_uncertain))
            })
            .collect::<Vec<_>>())
        .unwrap_or_default();
    // Approved fixes that have no public reply. Nothing can be selected for
    // them: the reasoning is the person's internal assessment, not a reply.
    let fixes_without_reply = move || plan.get()
        .map(|p| p.items.iter()
            .filter(|i| i.approved
                && matches!(i.decision, PrReviewDecisionKind::Fix)
                && i.fix_done
                && !i.reply_posted
                && slashit_review_content::public_reply(i.pr_reply_text.as_deref()).is_none())
            .map(|i| i.summary.clone())
            .collect::<Vec<_>>())
        .unwrap_or_default();
    // Approved fixes whose reply is ready except for the approval record. The
    // checkbox alone does not record it, so no reply is offered for them yet.
    let replies_awaiting_record = move || plan.get()
        .map(|p| p.items.iter()
            .filter(|i| delivered_reply_fix(i)
                && i.comment_id.is_some_and(|id| recorded.with(|r| !r.contains(&id))))
            .map(|i| i.summary.clone())
            .collect::<Vec<_>>())
        .unwrap_or_default();
    // Fixes whose reply is written but cannot be posted yet, each with the reason.
    let refused_replies = move || plan.with(|p| p.as_ref().map(|p| p.items.iter()
        .filter(|i| i.approved
            && matches!(i.decision, PrReviewDecisionKind::Fix)
            && i.fix_done
            && !i.reply_posted
            && slashit_review_content::public_reply(i.pr_reply_text.as_deref()).is_some())
        .filter_map(|i| {
            let id = i.comment_id?;
            // An unrecorded approval is listed apart, with its own reason.
            let unverified = || dialog.delivery_check.with(|c| {
                (recorded.with(|r| r.contains(&id)) && !c.verifies(i)).then(|| c.unverified_reason())
            });
            Some((id, i.summary.clone(), i.reply_refusal().or_else(unverified)?))
        })
        .collect::<Vec<_>>())
        .unwrap_or_default());
    // Replies the person selected (`approved_replies`, owned by the dialog so a
    // new opening clears it). Nothing is selected by default, and approving a
    // fix never selects a reply.
    // Of the selected ones, those still offered with the text selected.
    let postable_count = move || {
        let offered = owed_replies();
        approved_replies.with(|v| v.iter().filter(|s| offered.iter().any(|r| r.0 == s.0 && r.2 == s.1)).count())
    };
    let on_sync_replies = move |_| {
        let Some(task_value) = task.get() else { return; };
        let Some(opening) = dialog.opening() else { return; };
        let selected = approved_replies.get();
        if selected.is_empty() {
            toast::error("Select at least one reply to post".to_string());
            return;
        }
        // A selection posts only the text the person saw. If the text changed
        // since, nothing is sent: the stale selection is dropped and the rest
        // stay selected.
        let current = owed_replies();
        let still_current = |s: &(u64, String, bool)| current.iter().any(|r| r.0 == s.0 && r.2 == s.1);
        if !selected.iter().all(|s| still_current(s)) {
            approved_replies.update(|v| v.retain(|s| still_current(s)));
            toast::error("A selected reply changed or can no longer be posted. Review it and select it again. Nothing was posted.".to_string());
            return;
        }
        let approved: Vec<ApprovedPublicReply> = selected
            .into_iter()
            .map(|(comment_id, body, accept_possible_duplicate)| ApprovedPublicReply {
                comment_id,
                body,
                accept_possible_duplicate,
            })
            .collect();
        // Reuse the `applying` lock for the modal-busy treatment; sync is a
        // short, gh-only catch-up but conceptually the same exclusive operation.
        error.set(None);
        applying.set(true);
        syncing.set(true);
        let task_id = task_value.id.to_string();
        spawn_local(async move {
            match sync_pr_review_replies(task_id.clone(), approved).await {
                Ok(result) => {
                    // Cleared only for the opening that made the selection: another
                    // Task's selections must survive this result.
                    dialog.release_selected_replies(opening);
                    let mut parts: Vec<String> = Vec::new();
                    if result.replied > 0 { parts.push(format!("Posted {} new", result.replied)); }
                    if result.discovered > 0 { parts.push(format!("Found {} existing", result.discovered)); }
                    if result.unmatched > 0 { parts.push(format!("{} could not be located on GitHub", result.unmatched)); }
                    if result.fix_pending > 0 { parts.push(format!("{} still need a fix", result.fix_pending)); }
                    if result.awaiting_approval > 0 { parts.push(format!("{} not selected, not posted", result.awaiting_approval)); }
                    if result.held_uncertain > 0 { parts.push(format!("{} held: may already be on GitHub", result.held_uncertain)); }
                    if !result.errors.is_empty() { parts.push(format!("{} errors", result.errors.len())); }
                    let msg = if parts.is_empty() { "Nothing to sync".to_string() } else { parts.join(", ") };
                    // Each approved fix's stage and evidence status, so a refusal names what is missing.
                    let msg = match crate::services::pr_service::reply_stage_summary(&result.reply_stages) {
                        Some(stages) => format!("{msg}. {stages}"),
                        None => msg,
                    };
                    if dialog.shows(opening) {
                        reply_stages.set(crate::services::pr_service::reply_stage_summary(&result.reply_stages).unwrap_or_default());
                    }
                    let did_work = result.replied > 0;
                    if result.errors.is_empty() && did_work {
                        toast::success(msg);
                    } else if !result.errors.is_empty() {
                        let detail = result.errors.iter().take(3).cloned().collect::<Vec<_>>().join("; ");
                        let final_msg = format!("{}: {}", msg, detail);
                        if dialog.shows(opening) {
                            error.set(Some(final_msg.clone()));
                        }
                        toast::error(final_msg);
                    } else {
                        toast::success(msg);
                    }
                    // Refresh the plan from the task so badges flip green for newly-replied items.
                    let task_id_inner = task_id.clone();
                    spawn_local(async move {
                        if let Ok(Some(updated)) = refresh_task_pr_state(task_id_inner).await {
                            if let Some(refreshed_plan) = updated.pr_review_plan.clone() {
                                dialog.adopt_plan(opening, refreshed_plan);
                            }
                            let _ = set_tasks.try_update(|tasks| {
                                if let Some(t) = tasks.iter_mut().find(|t| t.id == updated.id) {
                                    *t = updated;
                                }
                            });
                        }
                        dialog.refresh_delivery(opening);
                    });
                }
                Err(e) => {
                    let msg = format!("Failed to sync replies: {}", e);
                    if dialog.shows(opening) {
                        error.set(Some(msg.clone()));
                    }
                    dialog.refresh_delivery(opening);
                    toast::error(msg);
                }
            }
            let _ = syncing.try_set(false);
            if dialog.shows(opening) {
                applying.set(false);
            }
        });
    };

    view! {
        <Show when=move || show.get()>
            <div
                class="fixed inset-0 z-[70] bg-black/60 flex items-center justify-center p-4"
                on:click=move |_| {
                    if !loading.get() && !discussing.get() && !syncing.get() {
                        show.set(false);
                    }
                }
            >
                <div
                    class="w-full max-w-6xl max-h-[90vh] bg-[#0B0B0F] border border-white/10 rounded-xl shadow-2xl overflow-hidden flex flex-col"
                    data-testid="pr-review-modal"
                    on:click=move |e| e.stop_propagation()
                >
                    <div class="flex shrink-0 items-start justify-between px-5 py-4 border-b border-white/10 gap-4">
                        <div class="min-w-0 flex-1">
                            <div class="flex items-center gap-2 flex-wrap">
                                <h2 class="text-lg font-semibold text-white/90">"PR Comment Review"</h2>
                                {move || plan.get().and_then(|p| p.review_decision).map(|d| {
                                    let (bg, fg, label) = match d.as_str() {
                                        "APPROVED" => ("bg-emerald-500/15", "text-emerald-300", "Approved"),
                                        "CHANGES_REQUESTED" => ("bg-amber-500/15", "text-amber-300", "Changes requested"),
                                        "REVIEW_REQUIRED" => ("bg-blue-500/15", "text-blue-300", "Review required"),
                                        _ => ("bg-white/10", "text-white/60", "Commented"),
                                    };
                                    view! {
                                        <span class=format!("text-[10px] px-2 py-0.5 rounded-full font-medium {} {}", bg, fg)>
                                            {label}
                                        </span>
                                    }
                                })}
                            </div>
                            <p class="text-xs text-white/40 truncate mt-0.5" data-testid="pr-review-task">
                                {move || task.get().map(|t| t.title).unwrap_or_else(|| "Review comments before applying fixes".to_string())}
                            </p>
                            <p class="text-xs text-white/40 truncate mt-0.5 font-mono" data-testid="pr-review-pr-url">
                                {move || plan.get().map(|p| p.pr_url).unwrap_or_default()}
                            </p>
                        </div>
                        <button
                            class="p-2 rounded-md hover:bg-white/10 text-white/60 transition-colors flex-shrink-0 disabled:opacity-40 disabled:cursor-not-allowed"
                            on:click=move |_| show.set(false)
                            disabled=move || loading.get() || discussing.get() || syncing.get()
                            aria-label="Close"
                        >
                            <svg class="w-5 h-5" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M6 18L18 6M6 6l12 12" />
                            </svg>
                        </button>
                    </div>

                    // Indeterminate progress bar — visible whenever any async
                    // PR-review operation is in flight (analyze / discuss /
                    // apply / dry-run). The bar slides horizontally so the
                    // user sees activity even when the agent is silent.
                    <Show when=move || busy() && dialog.unverified_apply.with(Option::is_none)>
                        <div
                            class="h-0.5 w-full bg-white/5 overflow-hidden"
                            role="progressbar"
                            aria-label="Agent working"
                        >
                            <div class="h-full w-1/3 bg-yellow-500/70 animate-pr-busy"></div>
                        </div>
                    </Show>

                    <div node_ref=content_ref class="px-5 py-3 overflow-y-auto flex-1 min-h-0 space-y-4">
                        <Show
                            when=move || !loading.get()
                            fallback=|| view! {
                                <div class="py-12 text-center text-sm text-white/50">
                                    <div class="inline-flex items-center gap-2">
                                        <svg class="w-4 h-4 animate-spin" fill="none" viewBox="0 0 24 24">
                                            <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4"/>
                                            <path class="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4z"/>
                                        </svg>
                                        "Analyzing PR comments..."
                                    </div>
                                </div>
                            }
                        >
                            {move || dialog.unverified_apply.get().map(|lost| view! {
                                <div class="px-3 py-2 rounded-md border border-amber-500/30 bg-amber-500/10 text-xs text-amber-100 flex items-start gap-2" role="status" data-testid="pr-review-apply-unverified">
                                    <div class="flex-1 break-words">{lost.message()}</div>
                                    <button
                                        class="flex-shrink-0 px-2 py-1 rounded border border-amber-500/30 hover:bg-amber-500/15"
                                        type="button"
                                        data-testid="pr-review-apply-retry"
                                        on:click=move |_| {
                                            let Some(opening) = dialog.opening() else { return };
                                            dialog.unverified_apply.set(None);
                                            follow_pr_apply(dialog, opening, dry_run, item_status, overall_progress, lost.watched);
                                        }
                                    >
                                        "Retry"
                                    </button>
                                </div>
                            })}

                            {move || error.get().map(|msg| view! {
                                <div class="px-3 py-2 rounded-md border border-red-500/30 bg-red-500/10 text-xs text-red-200 flex items-start gap-2" data-testid="pr-review-error">
                                    <div class="flex-1 whitespace-pre-wrap break-words font-mono">{msg}</div>
                                    <button
                                        class="flex-shrink-0 -mr-1 p-1 rounded hover:bg-red-500/15 text-red-300/70 hover:text-red-200 transition-colors"
                                        on:click=move |_| error.set(None)
                                        aria-label="Dismiss error"
                                        type="button"
                                    >
                                        <svg class="w-3.5 h-3.5" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                            <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M6 18L18 6M6 6l12 12" />
                                        </svg>
                                    </button>
                                </div>
                            })}

                            {move || {
                                // Said only where there is a made fix it is about.
                                let made = plan.with(|p| p.as_ref().is_some_and(|p| p.items.iter().any(|i| i.fix_done)));
                                match dialog.delivery_check.get() {
                                    DeliveryCheck::Failed(why) if made => Some(view! {
                                        <div class="px-3 py-2 rounded-md border border-amber-500/30 bg-amber-500/10 text-xs text-amber-100 break-words" role="status" data-testid="pr-review-delivery-unconfirmed">
                                            {format!("The fixes could not be checked on the pull request now. What is shown about them is from an earlier check. {why}")}
                                        </div>
                                    }),
                                    _ => None,
                                }
                            }}

                            {move || {
                                let text = reply_stages.get();
                                (!text.is_empty()).then(|| view! {
                                    <div class="px-3 py-2 text-xs text-stone-300 break-words" data-testid="pr-reply-stages">{text}</div>
                                })
                            }}

                            {move || last_apply.get().map(|res| {
                                // A stopped or partial Apply is not shown as a success.
                                let any_failure = res.outcome.is_some_and(|o| o != PrApplyOutcome::Completed)
                                    || !res.fix_errors.is_empty()
                                    || !res.reply_errors.is_empty()
                                    || res.push_error.is_some();
                                // A completed run with a reason held its requested push.
                                let held = res
                                    .outcome_error
                                    .clone()
                                    .filter(|_| res.outcome == Some(PrApplyOutcome::Completed));
                                let summary_class = if res.dry_run {
                                    "border-sky-500/30 bg-sky-500/10 text-sky-100"
                                } else if !any_failure && held.is_none() {
                                    "border-emerald-500/30 bg-emerald-500/10 text-emerald-100"
                                } else {
                                    "border-amber-500/30 bg-amber-500/10 text-amber-100"
                                };
                                let header = if res.dry_run {
                                    format!(
                                        "Dry-run at {} — {} of {} item(s) previewed (no edits made)",
                                        res.applied_at.format("%Y-%m-%d %H:%M"),
                                        res.fixed_ids.len(),
                                        res.fixed_ids.len() + res.failed_ids.len(),
                                    )
                                } else {
                                    format!(
                                        "Last apply at {}: fixed {}{}, pushed {}, replies {}",
                                        res.applied_at.format("%Y-%m-%d %H:%M"),
                                        res.fixed_ids.len(),
                                        if res.failed_ids.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" ({} failed)", res.failed_ids.len())
                                        },
                                        if res.pushed {
                                            "yes"
                                        } else if res.push_error.is_some() {
                                            "FAILED"
                                        } else if held.is_some() {
                                            "held"
                                        } else {
                                            "skipped"
                                        },
                                        res.replies_posted,
                                    )
                                };
                                let summary_html = (!res.agent_summary.trim().is_empty())
                                    .then(|| render_safe_markdown(&res.agent_summary));
                                view! {
                                    <div class=format!("px-3 py-2 rounded-md border text-xs space-y-2 {}", summary_class)>
                                        <div class="font-medium">{header}</div>
                                        {held.map(|why| view! { <div class="opacity-80">{why}</div> })}
                                        {res.push_error.as_ref().map(|e| view! {
                                            <div class="opacity-80"><span class="font-medium">"Push error: "</span>{e.clone()}</div>
                                        })}
                                        {(!res.fix_errors.is_empty()).then(|| {
                                            let errs = res.fix_errors.clone();
                                            view! {
                                                <details>
                                                    <summary class="cursor-pointer opacity-80">{format!("{} fix failure(s)", errs.len())}</summary>
                                                    <ul class="list-disc list-inside opacity-80 mt-1">
                                                        {errs.iter().take(20).map(|e| view! { <li class="font-mono">{e.clone()}</li> }).collect_view()}
                                                    </ul>
                                                </details>
                                            }
                                        })}
                                        {(!res.reply_errors.is_empty()).then(|| {
                                            let errs = res.reply_errors.clone();
                                            view! {
                                                <details>
                                                    <summary class="cursor-pointer opacity-80">{format!("{} reply error(s)", errs.len())}</summary>
                                                    <ul class="list-disc list-inside opacity-80 mt-1">
                                                        {errs.iter().take(20).map(|e| view! { <li class="font-mono">{e.clone()}</li> }).collect_view()}
                                                    </ul>
                                                </details>
                                            }
                                        })}
                                        {summary_html.map(|html| view! {
                                            <details open=res.dry_run class="text-xs">
                                                <summary class="cursor-pointer opacity-80 hover:opacity-100">
                                                    {if res.dry_run { "Agent preview (what it would change)" } else { "Agent report" }}
                                                </summary>
                                                <div
                                                    class="mt-2 max-h-72 overflow-y-auto rounded border border-white/10 bg-black/30 px-3 py-2 prose prose-sm prose-invert max-w-none leading-relaxed prose-pre:my-2 prose-pre:bg-black/50 prose-pre:text-xs prose-code:text-xs prose-code:before:hidden prose-code:after:hidden prose-p:my-1 prose-ul:my-1 prose-li:my-0"
                                                    inner_html=html
                                                ></div>
                                            </details>
                                        })}
                                    </div>
                                }
                            })}

                            // Raw comments collapsible
                            {move || plan.get().map(|p| {
                                let count = p.comments.len();
                                let closed: Vec<_> = p.findings.iter()
                                    .filter(|f| f.resolved || f.outdated)
                                    .cloned()
                                    .collect();
                                let closed_count = closed.len();
                                let findings = p.findings.clone();
                                view! {
                                    <div class="rounded-md border border-white/10">
                                        <button
                                            class="w-full text-left px-3 py-2 text-xs text-white/70 hover:bg-white/5 flex items-center justify-between"
                                            on:click=move |_| show_raw_comments.update(|v| *v = !*v)
                                        >
                                            <span>{if closed_count == 0 {
                                                format!("PR comments ({count})")
                                            } else {
                                                format!("PR comments ({count}), {closed_count} more in resolved or outdated threads")
                                            }}</span>
                                            <span class="text-white/40">
                                                {move || if show_raw_comments.get() { "Hide" } else { "Show" }}
                                            </span>
                                        </button>
                                        <Show when=move || show_raw_comments.get()>
                                            <div class="border-t border-white/10 max-h-60 overflow-y-auto p-3 space-y-2 text-xs">
                                                {p.comments.iter().map(|c| {
                                                    let kind = match c.kind {
                                                        PrCommentKind::Inline => "inline",
                                                        PrCommentKind::Review => "review",
                                                        PrCommentKind::Conversation => "conversation",
                                                    };
                                                    let loc = comment_location(c);
                                                    let copy_text = comment_copy_text(c);
                                                    let status = findings.iter()
                                                        .find(|f| f.comment_id == c.id && f.kind == c.kind && f.url == c.url)
                                                        .map(|f| f.label());
                                                    view! {
                                                        <div class="rounded bg-white/[0.03] p-2">
                                                            <div class="flex items-start justify-between gap-2">
                                                                <div class="text-white/50 font-mono">
                                                                    {format!("[{}] {} - {}", kind, c.author, loc)}
                                                                </div>
                                                                <button
                                                                    type="button"
                                                                    class="flex-shrink-0 px-1.5 py-0.5 rounded text-[10px] text-white/55 hover:text-white hover:bg-white/10 transition-colors"
                                                                    data-testid="pr-review-copy-comment"
                                                                    title="Copy this reviewer comment: its identity, link and original text"
                                                                    on:click=move |_| {
                                                                        let text = copy_text.clone();
                                                                        spawn_local(async move {
                                                                            match write_text(&text).await {
                                                                                Ok(()) => toast::success("Comment copied".to_string()),
                                                                                Err(e) => toast::error(format!("Could not copy comment: {}", e)),
                                                                            }
                                                                        });
                                                                    }
                                                                >
                                                                    "Copy"
                                                                </button>
                                                            </div>
                                                            {status.map(|s| view! {
                                                                <div class="text-white/45 mt-1" data-testid="pr-review-finding-status">{s}</div>
                                                            })}
                                                            <div class="text-white/80 whitespace-pre-wrap mt-1">{c.body.clone()}</div>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                                {(!closed.is_empty()).then(|| view! {
                                                    <div class="text-white/50">
                                                        "Not analyzed. A resolved or outdated thread does not show that the finding was corrected."
                                                    </div>
                                                })}
                                                {closed.iter().map(|f| {
                                                    let loc = match (&f.path, f.line) {
                                                        (Some(p), Some(l)) => format!("{p}:{l}"),
                                                        (Some(p), None) => p.clone(),
                                                        _ => "PR-level".to_string(),
                                                    };
                                                    view! {
                                                        <div class="rounded bg-white/[0.03] p-2" data-testid="pr-review-closed-finding">
                                                            <div class="text-white/50 font-mono">{format!("{} - {loc}", f.author)}</div>
                                                            <div class="text-white/45 mt-1">{f.label()}</div>
                                                            {f.url.clone().map(|u| view! {
                                                                <div class="text-white/45 font-mono break-all">{u}</div>
                                                            })}
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        </Show>
                                    </div>
                                }
                            })}

                            // Items list. Only the list's shape is tracked here; each row is keyed by
                            // its review item, so filtering or reordering moves rows instead of
                            // rebinding their typed state to another comment.
                            {move || match list_shape.get() {
                                ReviewListShape::Absent => ().into_any(),
                                ReviewListShape::NoComments => view! {
                                    <div class="rounded-md border border-white/10 bg-white/[0.03] p-4 text-sm text-white/60">
                                        <div class="font-medium text-white/80 mb-1">"No reviewer comments to analyze"</div>
                                        <p>{move || plan.with(|p| p.as_ref().map(|p| format!(
                                            "{} has no review comment left to analyze{}. Click Re-analyze once a reviewer leaves feedback.",
                                            p.pr_url,
                                            if p.findings.is_empty() { "" } else { ": every inline comment is in a resolved or outdated thread" },
                                        )).unwrap_or_default())}</p>
                                    </div>
                                }.into_any(),
                                ReviewListShape::NoItems => view! {
                                    <div class="rounded-md border border-amber-500/20 bg-amber-500/[0.04] p-4 text-sm text-white/70">
                                        <div class="font-medium text-amber-200 mb-1">"Triage returned no structured items"</div>
                                        <p class="text-white/60">"The agent could not produce a JSON plan. Raw output below — Re-analyze, or paste a manual decision into the items list above."</p>
                                        <pre class="mt-2 text-xs whitespace-pre-wrap font-mono text-white/50 max-h-60 overflow-y-auto">{move || plan.with(|p| p.as_ref().map(|p| p.raw_plan.clone()).unwrap_or_default())}</pre>
                                    </div>
                                }.into_any(),
                                ReviewListShape::Items => {
                                    let task_id = task.get_untracked().map(|t| t.id.to_string()).unwrap_or_default();
                                    view! {
                                        <div class="space-y-2">
                                            {move || {
                                                let hidden = hidden_items.get();
                                                (hidden > 0).then(|| view! {
                                                    <div class="text-[11px] text-white/45 px-1">
                                                        {format!("{} hidden (already addressed before last apply)", hidden)}
                                                    </div>
                                                })
                                            }}
                                            <For
                                                each=move || visible_item_keys.get()
                                                key=|key| key.clone()
                                                children=move |key| render_review_item(key, task_id.clone(), plan, key_positions, busy_memo, item_status, publication, dialog)
                                            />
                                        </div>
                                    }.into_any()
                                }
                            }}
                        </Show>
                    </div>

                    // These panels share one bounded scroll area. Sized one by one, they
                    // could together push the footer's buttons out of the dialog.
                    <div class="max-h-[40vh] shrink-0 overflow-y-auto" data-testid="pr-review-panels">
                        <Show when=move || !owed_replies().is_empty()>
                            <section class="px-5 py-3 border-t border-white/10 space-y-3" aria-label="Replies waiting for approval">
                                <div class="text-xs text-white/70 space-y-1">
                                    <p class="font-semibold text-white/80">"Replies waiting for your approval"</p>
                                    <p>"A reply is posted on GitHub only if you select it and press Post. Approving a fix does not approve its reply."</p>
                                </div>
                                <For
                                    each=owed_replies
                                    key=|r| r.0
                                    children=move |(id, _, _, _): (u64, String, String, bool)| {
                                        let current = move || owed_replies().into_iter().find(|r| r.0 == id);
                                        view! {
                                            <div class="rounded-lg border border-white/10 p-2 space-y-2" data-testid="pr-review-reply" data-comment-id=id.to_string()>
                                                <label class="flex items-center gap-2 text-xs text-white/80 cursor-pointer">
                                                    <input
                                                        type="checkbox"
                                                        class="accent-yellow-500 disabled:cursor-not-allowed"
                                                        data-testid="pr-review-reply-select"
                                                        prop:checked=move || current().is_some_and(|r| approved_replies.with(|v| v.iter().any(|s| s.0 == id && s.1 == r.2)))
                                                        on:change=move |ev| {
                                                            let on = event_target_checked(&ev);
                                                            let Some(row) = current() else { return; };
                                                            approved_replies.update(|v| {
                                                                v.retain(|s| s.0 != id);
                                                                if on { v.push((id, row.2.clone(), row.3)); }
                                                            });
                                                        }
                                                        disabled=move || busy()
                                                    />
                                                    {move || current().map(|r| format!("Comment {}: {}", id, r.1)).unwrap_or_default()}
                                                </label>
                                                <pre class="whitespace-pre-wrap break-words text-xs text-white/80 bg-black/30 rounded p-2 m-0" data-testid="pr-review-reply-text">
                                                    {move || current().map(|r| r.2).unwrap_or_default()}
                                                </pre>
                                                <Show when=move || current().is_some_and(|r| r.3)>
                                                    <p class="text-xs text-amber-200" data-testid="pr-review-reply-duplicate">
                                                        "An earlier attempt may already have posted this PR-level reply. Selecting it accepts a possible duplicate."
                                                    </p>
                                                </Show>
                                            </div>
                                        }
                                    }
                                />
                            </section>
                        </Show>
                        <Show when=move || !fixes_without_reply().is_empty()>
                            <section class="px-5 py-3 border-t border-white/10 space-y-2" aria-label="Fixes without a public reply" data-testid="pr-review-no-reply">
                                <p class="text-xs font-semibold text-white/80">"No public reply is prepared for these fixes"</p>
                                <p class="text-xs text-white/70">"Their triage reasoning is internal and is not posted as a reply, so none of them can be selected."</p>
                                <ul class="text-xs text-white/70 list-disc pl-5">
                                    <For
                                        each=fixes_without_reply
                                        key=|s| s.clone()
                                        children=move |s: String| view! { <li data-testid="pr-review-no-reply-item">{s}</li> }
                                    />
                                </ul>
                            </section>
                        </Show>
                        <Show when=move || !refused_replies().is_empty()>
                            <section class="px-5 py-3 border-t border-white/10 space-y-2" aria-label="Replies that cannot be posted yet" data-testid="pr-review-refused-replies">
                                <p class="text-xs font-semibold text-white/80">"These replies cannot be posted yet"</p>
                                <ul class="text-xs text-white/70 list-disc pl-5">
                                    <For
                                        each=refused_replies
                                        key=|r| (r.0, r.2)
                                        children=move |(id, summary, reason): (u64, String, &'static str)| view! {
                                            <li data-testid="pr-review-refused-reply" data-comment-id=id.to_string()>
                                                {format!("Comment {id}: {summary}. ")}<span class="text-amber-200">{reason}</span>
                                            </li>
                                        }
                                    />
                                </ul>
                            </section>
                        </Show>
                        {move || publish_target.get().map(|id| view! {
                            <section class="px-5 pb-3 border-t border-white/10" aria-label="Publish the fixes" data-testid="pr-review-publish">
                                <PublishToPrPanel task_id=id task=live_task refresh_tasks=refresh_tasks />
                            </section>
                        })}
                        <Show when=move || !replies_awaiting_record().is_empty()>
                            <section class="px-5 py-3 border-t border-white/10 space-y-2" aria-label="Approved fixes not yet recorded" data-testid="pr-review-unrecorded">
                                <p class="text-xs font-semibold text-amber-200">"Approved here, but not recorded yet"</p>
                                <p class="text-xs text-white/70">"These replies cannot be selected until the stored review plan records your approval. Ticking Approve here does not record it. Apply records it, and for a fix already on the PR branch it does not make the fix again."</p>
                                <ul class="text-xs text-white/70 list-disc pl-5">
                                    <For
                                        each=replies_awaiting_record
                                        key=|s| s.clone()
                                        children=move |s: String| view! { <li data-testid="pr-review-unrecorded-item">{s}</li> }
                                    />
                                </ul>
                            </section>
                        </Show>
                    </div>
                    <div class=move || format!(
                        "flex shrink-0 items-center justify-between gap-3 px-5 py-3 border-t border-white/10 bg-white/[0.02] {}",
                        if busy() { "opacity-60" } else { "" },
                    )>
                        <div class="flex items-center gap-4 text-xs text-white/70">
                            <label class="flex items-center gap-1.5 cursor-pointer">
                                <input
                                    type="checkbox"
                                    class="accent-yellow-500 disabled:cursor-not-allowed"
                                    prop:checked=move || auto_push.get()
                                    on:change=move |ev| auto_push.set(event_target_checked(&ev))
                                    disabled=move || busy()
                                />
                                "Auto-push branch"
                            </label>
                            <label
                                class="flex items-center gap-1.5 cursor-pointer"
                                title="Hide items whose comment hasn't changed since the last apply"
                            >
                                <input
                                    type="checkbox"
                                    class="accent-yellow-500 disabled:cursor-not-allowed"
                                    prop:checked=move || show_only_new.get()
                                    on:change=move |ev| show_only_new.set(event_target_checked(&ev))
                                    disabled=move || busy() || last_apply.get().is_none()
                                />
                                "Only new since last apply"
                            </label>
                            <label
                                class="flex items-center gap-1.5 cursor-pointer"
                                title="Dry run: the agent only reads the code (Read, Glob, Grep) and reports what it would change. It makes no edits, pushes, or replies."
                            >
                                <input
                                    type="checkbox"
                                    class="accent-yellow-500 disabled:cursor-not-allowed"
                                    prop:checked=move || dry_run.get()
                                    on:change=move |ev| dry_run.set(event_target_checked(&ev))
                                    disabled=move || busy()
                                />
                                "Dry run (no edits)"
                            </label>
                            <Show when=move || { unconfirmed_count() > 0 }>
                                <label
                                    class="flex items-center gap-1.5 cursor-pointer"
                                    title="These fixes were made, but no commit can be shown to carry them, or their commit is on the pull request and the fix was not found there, or their commit was amended or rebased away. They may be in the branch: check the changes first. Tick to have Apply make them again."
                                >
                                    <input
                                        type="checkbox"
                                        class="accent-yellow-500 disabled:cursor-not-allowed"
                                        data-testid="pr-review-remake"
                                        prop:checked=move || remake_unproven.get()
                                        on:change=move |ev| remake_unproven.set(event_target_checked(&ev))
                                        disabled=move || busy()
                                    />
                                    {move || format!("Make unconfirmed fixes again ({})", unconfirmed_count())}
                                </label>
                            </Show>
                        </div>
                        <div class="flex items-center gap-2">
                            <button
                                class="px-3 py-1.5 rounded-lg text-xs text-white/70 hover:bg-white/10 transition-colors disabled:opacity-40"
                                on:click=on_discuss
                                disabled=move || busy() || pending_discussion_count() == 0
                                title="Send Question items that have a note back to the agent for a new answer. Changes no code and posts nothing to GitHub."
                            >
                                {move || if discussing.get() {
                                    "Re-discussing...".to_string()
                                } else {
                                    format!("Re-discuss {} questions", pending_discussion_count())
                                }}
                            </button>
                            <button
                                class="px-3 py-1.5 rounded-lg text-xs text-white/70 hover:bg-white/10 transition-colors disabled:opacity-40"
                                data-testid="pr-review-save-instructions"
                                on:click=on_save_instructions
                                disabled=move || busy() || plan.with(|p| p.is_none())
                                title="Save your fix instructions without running any agent"
                            >
                                "Save instructions"
                            </button>
                            <button
                                class=move || {
                                    if postable_count() == 0 {
                                        "px-3 py-1.5 rounded-lg text-xs text-white/40 border border-white/10 cursor-not-allowed"
                                    } else {
                                        "px-3 py-1.5 rounded-lg text-xs text-amber-200 bg-amber-500/10 hover:bg-amber-500/20 border border-amber-500/30 transition-colors disabled:opacity-40"
                                    }
                                }
                                data-testid="pr-review-post-replies"
                                on:click=on_sync_replies
                                disabled=move || busy() || postable_count() == 0
                                title="Post only the replies selected in the panel above, with the exact text shown there. No agent run, no push."
                            >
                                {move || {
                                    let n = postable_count();
                                    if n == 0 { "Post selected replies".to_string() }
                                    else { format!("Post {} selected", n) }
                                }}
                            </button>
                            <button
                                class="px-3 py-1.5 rounded-lg text-xs text-white/70 hover:bg-white/10 transition-colors disabled:opacity-40"
                                on:click=move |_| trigger_analyze(true)
                                disabled=move || busy()
                                title="Run the triage agent again, ignoring the cached plan"
                            >
                                "Re-analyze"
                            </button>
                            <button
                                class="px-3 py-1.5 rounded-lg text-xs text-white/60 hover:bg-white/10 transition-colors disabled:opacity-40"
                                on:click=move |_| show.set(false)
                                disabled=move || discussing.get() || syncing.get()
                                data-testid="pr-review-close"
                            >
                                "Close"
                            </button>
                            <button
                                class="px-4 py-1.5 rounded-lg text-sm bg-yellow-500 text-black font-medium hover:bg-yellow-400 transition-colors disabled:opacity-40 disabled:hover:bg-yellow-500"
                                data-testid="pr-review-apply"
                                title="Edits code for approved Fix items and commits it (pushes when Auto-push is on). Replies are not posted here; select them in the replies list. Closing this window does not stop it."
                                on:click=on_apply
                                disabled=move || {
                                    busy()
                                        || !dialog.auto_push_ready.get()
                                        || (pending_fix_count() == 0 && unrecorded_approvals() == 0)
                                }
                            >
                                {move || if applying.get() {
                                    let label = if dry_run.get() { "Previewing" } else { "Applying" };
                                    match overall_progress.get() {
                                        Some((cur, tot)) => format!("{} fix {} of {}", label, cur, tot),
                                        None => format!("{}...", label),
                                    }
                                } else {
                                    apply_label(pending_fix_count(), unrecorded_approvals(), dry_run.get())
                                }}
                            </button>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// The Apply button's label for `pending` fixes with work left and `unrecorded`
/// approval changes (given or removed), which Apply records without making a fix.
fn apply_label(pending: usize, unrecorded: usize, dry_run: bool) -> String {
    let fixes = if pending == 1 { "fix" } else { "fixes" };
    match (pending, unrecorded) {
        (0, 0) => "No fixes to apply".to_string(),
        (0, _) => "Record approvals".to_string(),
        _ if dry_run => format!("Dry-run {pending} {fixes}"),
        _ => format!("Apply {pending} {fixes}"),
    }
}

/// What the answer of a reconciliation says about the delivery records shown.
fn delivery_check_of(
    read: &Result<Option<ReconciledPrReview>, String>,
) -> DeliveryCheck {
    match read {
        Ok(Some(read)) => match &read.refusal {
            None => DeliveryCheck::Confirmed(read.verified.clone()),
            Some(why) => DeliveryCheck::Failed(why.clone()),
        },
        Ok(None) => DeliveryCheck::Failed("This review is not for the task's current pull request.".to_string()),
        Err(e) => DeliveryCheck::Failed(e.clone()),
    }
}

/// A commit as the badges name it: its first 7 characters.
fn short_commit(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The badge text of a made fix whose reply is posted. It names the recorded
/// commit; a fix saved before commits were recorded has none to name.
fn replied_fix_label(commit: Option<&str>) -> String {
    match commit {
        Some(commit) => format!("✓ Fixed in {} · ✓ Replied", short_commit(commit)),
        None => "✓ Fixed · ✓ Replied".to_string(),
    }
}

/// The badge of a made fix that has no reply yet: its text, its color classes
/// and what it means. Each state is worded apart, and only a remote read says
/// the fix is on the pull request: without one now (`confirmed`), a stored
/// `Verified` is shown as an earlier result.
fn fix_badge(state: FixState, commit: Option<&str>, auto_push: bool, confirmed: bool) -> (String, &'static str, &'static str) {
    let short = commit.map(short_commit).unwrap_or_default();
    let amber = "bg-amber-500/15 text-amber-300";
    let red = "bg-red-500/15 text-red-300";
    match state {
        FixState::Verified if !confirmed => (
            format!("Fixed in {short} · PR not confirmed now"),
            amber,
            "An earlier check found this fix on the pull request's branch. That is not confirmed now.",
        ),
        FixState::Verified => (
            format!("✓ Fixed in {short} · ⚠ Reply pending"),
            amber,
            "The pull request's branch holds this fix. No reply was posted yet: select it in the replies list and post it.",
        ),
        FixState::Local => ("⚠ Fixed locally, not committed".into(), amber, fix_not_delivered_hint(auto_push)),
        FixState::Publishing => (
            format!("Publishing {short}"),
            "bg-sky-500/15 text-sky-300",
            "The commit that carries this fix is being published. Nothing is confirmed on the pull request yet.",
        ),
        FixState::PublishRefused => (
            format!("✕ Publishing {short} refused"),
            red,
            "The commit that carries this fix was not published. The publish panel says why.",
        ),
        FixState::PublishUncertain => (
            format!("? Publishing {short} unconfirmed"),
            red,
            "The commit that carries this fix may or may not be on the pull request. Publish again: that checks GitHub first.",
        ),
        FixState::Unattributed => (
            "? Fixed, commit unknown".into(),
            amber,
            "The fix was made, but no commit can be shown to carry it, so it is not called delivered. It may be in the branch: check the changes. Apply does not make it again unless you ask for that.",
        ),
        FixState::Unproven => (
            format!("? {short} is on the PR, fix not confirmed"),
            amber,
            "The commit that carries this fix is on the pull request, but the fix could not be found there: it was changed or reverted, or an edit beside it makes that unclear. There is nothing left to push. Check the pull request, and ask for the fix to be made again only if it is missing.",
        ),
        FixState::OffBranch => (
            format!("? {short} is no longer on the branch"),
            amber,
            "The commit that carried this fix was amended or rebased away: neither the task branch nor the pull request has it, so publishing cannot deliver it. The fix may still be on the branch in another commit. Check the task's changes, and ask for the fix to be made again only if it is missing.",
        ),
        FixState::Committed | FixState::Pending | FixState::Failed => {
            (format!("⚠ Committed in {short}, not verified on the PR"), amber, fix_not_delivered_hint(auto_push))
        }
    }
}

/// Where a reviewer comment sits: its file and line, or PR-level.
fn comment_location(c: &PrReviewComment) -> String {
    match (&c.path, c.line) {
        (Some(p), Some(l)) => format!("{}:{}", p, l),
        (Some(p), None) => p.clone(),
        _ => "PR-level".to_string(),
    }
}

/// The text a reviewer comment is copied as: its identity (kind, author,
/// location, link) followed by the verbatim body. Agent text is never included.
fn comment_copy_text(c: &PrReviewComment) -> String {
    let kind = match c.kind {
        PrCommentKind::Inline => "inline",
        PrCommentKind::Review => "review",
        PrCommentKind::Conversation => "conversation",
    };
    let mut out = format!("[{}] {} - {}", kind, c.author, comment_location(c));
    if let Some(url) = &c.url {
        out.push('\n');
        out.push_str(url);
    }
    out.push_str("\n\n");
    out.push_str(&c.body);
    out
}

/// Whether a review item stays approved after its decision changes. Only a
/// Fix can be approved. A collaborator's Fix is approved automatically;
/// anyone else's keeps its approval only if it was already a Fix, so a box
/// ticked while the item was a Question or Skip does not carry over.
fn approved_after_decision_change(
    was_fix: bool,
    is_fix: bool,
    from_collaborator: bool,
    approved: bool,
) -> bool {
    is_fix && (from_collaborator || (was_fix && approved))
}

/// An approved Fix whose public reply is ready to offer: the fix is delivered
/// to the PR branch, its passing tests are on record, and the reply text is
/// prepared. The backend refuses to post without any of these. Whether the approval is
/// recorded in the stored plan is checked by the caller.
fn delivered_reply_fix(i: &PrReviewItem) -> bool {
    i.approved
        && matches!(i.decision, PrReviewDecisionKind::Fix)
        && i.fix_done
        && !i.reply_posted
        && i.reply_refusal().is_none()
        && slashit_review_content::public_reply(i.pr_reply_text.as_deref()).is_some()
}

/// Whether an approved Fix's reply may be selected: it is delivered, its
/// approval is in `recorded`, the stored plan's approvals as last loaded, and
/// `check`, the current read of the pull request, found this very fix there.
fn reply_offered(i: &PrReviewItem, recorded: &[u64], check: &DeliveryCheck) -> bool {
    delivered_reply_fix(i)
        && i.comment_id.is_some_and(|id| recorded.contains(&id))
        && check.verifies(i)
}

/// Whether publication is offered for this item's commit: it is not on record as
/// on the pull request, or it is and `check`, the current read of the pull request, does not
/// verify it. A read still running establishes nothing, so it leaves the offer as
/// it was (`offered`). Only an approved Fix is ever read, so no other can count
/// as unverified.
fn publication_owed(i: &PrReviewItem, publication: Option<&PrPublication>, check: &DeliveryCheck, offered: bool) -> bool {
    match i.fix_state(publication) {
        FixState::Committed | FixState::Publishing | FixState::PublishRefused | FixState::PublishUncertain => true,
        FixState::Verified if i.approved && matches!(i.decision, PrReviewDecisionKind::Fix) => match check {
            DeliveryCheck::Reading => offered,
            DeliveryCheck::Confirmed(_) | DeliveryCheck::Failed(_) => !check.verifies(i),
        },
        _ => false,
    }
}

/// Tooltip of the badge of a Fix whose change is not on the PR branch yet. What applying again does depends on Auto-push: with it
/// off, applying again commits but never pushes.
fn fix_not_delivered_hint(auto_push: bool) -> &'static str {
    if auto_push {
        "The fix is not yet proven to be on the PR branch, so no reply is posted. Applying again commits any change still waiting and tries to push it to the PR branch, unless the task is awaiting its Human Review decision. It does not make the fix again."
    } else {
        "The fix is not yet proven to be on the PR branch, so no reply is posted. Applying again commits any change still waiting, but does not push it. Publish the commit with Publish to PR to deliver it. It does not make the fix again."
    }
}

/// The evidence line for an item's test evidence, in words. A Human's
/// attestation is named as a claim, apart from an execution SlashIt observed.
fn test_evidence_text(status: TestEvidenceStatus<'_>) -> String {
    match status {
        TestEvidenceStatus::Absent => "No test evidence is recorded for this fix.".to_string(),
        TestEvidenceStatus::Current(e) => format!("{} · current for this fix", evidence_provenance(e)),
        TestEvidenceStatus::Invalidated(e) => format!(
            "{} · no longer applies to this fix, so a reply may not say it was tested. Record the tests again.",
            evidence_provenance(e)
        ),
    }
}

/// Who or what established the test result, the command and when.
fn evidence_provenance(e: &FixTestEvidence) -> String {
    let when = e.recorded_at.format("%Y-%m-%d %H:%M UTC");
    match (e.source, e.attested_by.as_deref()) {
        (TestEvidenceSource::HumanAttested, Some(login)) => {
            format!("Human attestation by {login} (a claim, not a run): `{}` at {when}", e.command)
        }
        (TestEvidenceSource::HumanAttested, None) => {
            format!("Human attestation (a claim, not a run): `{}` at {when}", e.command)
        }
        (TestEvidenceSource::Executed, _) => {
            let status = e.exit_code.map_or_else(|| "without a status".to_string(), |c| format!("exit {c}"));
            format!("Executed by SlashIt: `{}` {status} at {when}", e.command)
        }
    }
}

/// The test evidence of a made fix, and the explicit Human action that records
/// that the tests passed for it while no evidence applies. The attestation
/// names the command the person ran; the backend binds it to this fix's tree
/// and to the account that made it.
/// The key of every item in the plan, in plan order. An item is keyed by its
/// comment only while the plan holds exactly one item for that comment. An item
/// with no comment, or whose comment another item shares, has no stable
/// identity: its key is positional so the row is distinct, but a row with such a
/// key takes no stateful action (see [`is_stateful_key`]).
fn review_item_keys(items: &[PrReviewItem]) -> Vec<String> {
    // One pass counts each comment id, so a comment named by two items is
    // ambiguous and neither item gets a stable key.
    let mut counts: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for id in items.iter().filter_map(|it| it.comment_id) {
        *counts.entry(id).or_insert(0) += 1;
    }
    items
        .iter()
        .enumerate()
        .map(|(idx, it)| match it.comment_id {
            Some(id) if counts.get(&id) == Some(&1) => format!("comment-{id}"),
            Some(_) => format!("ambiguous-{idx}"),
            None => format!("unidentified-{idx}"),
        })
        .collect()
}

/// Whether a row key is a stable comment identity. Only such a row may change
/// the plan, record a decision, or attest tests; the others are read-only.
fn is_stateful_key(key: &str) -> bool {
    key.starts_with("comment-")
}

/// The position of the item a row key names, if the plan still holds it.
fn review_item_position(items: &[PrReviewItem], key: &str) -> Option<usize> {
    review_item_keys(items).iter().position(|k| k == key)
}

/// The item a row key names, if the plan still holds it.
fn review_item_at<'a>(items: &'a [PrReviewItem], key: &str) -> Option<&'a PrReviewItem> {
    review_item_position(items, key).and_then(|idx| items.get(idx))
}

/// Which body the review list shows; the list is rebuilt only when this changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewListShape {
    Absent,
    NoComments,
    NoItems,
    Items,
}

/// The state a review row owns. It is created with the row, so it stays with
/// the comment the row is keyed by, whatever else the list does.
#[derive(Clone, Copy)]
struct ReviewRow {
    key: StoredValue<String>,
    task_id: StoredValue<String>,
    plan: RwSignal<Option<PrReviewPlan>>,
    dialog: PrReviewDialog,
    busy: Memo<bool>,
    item_status: RwSignal<std::collections::HashMap<u64, PrItemStatus>>,
    /// The Task's publication record as the board holds it.
    publication: Memo<Option<PrPublication>>,
    command: RwSignal<String>,
    attest_error: RwSignal<Option<String>>,
}

/// Whether the evidence block is shown: while any record is stored, and for a
/// fix that may be attested, so the record stays visible when it stops applying.
fn shows_test_evidence(item: &PrReviewItem) -> bool {
    item.test_attestation_target().is_some()
        || !matches!(item.test_evidence_status(), TestEvidenceStatus::Absent)
}

/// The evidence block of an item. A read-only row shows the record but offers
/// no attestation, since it has no stable identity to attest for.
fn render_test_evidence(item: &PrReviewItem, row: ReviewRow, stateful: bool) -> AnyView {
    if !shows_test_evidence(item) {
        return view! { <span></span> }.into_any();
    }
    let target = if stateful { item.test_attestation_target() } else { None };
    // The tree this row was rendered for: the attestation names it, so a fix
    // that has since changed the tree cannot take the test run on the old one.
    let rendered_tree = item.fix_effect.as_ref().map(|effect| effect.after_tree.clone()).unwrap_or_default();
    let status = item.test_evidence_status();
    let current = matches!(status, TestEvidenceStatus::Current(_));
    let text = test_evidence_text(status);
    let (command, attest_error, plan, busy) = (row.command, row.attest_error, row.plan, row.busy);
    let expected_pr_url = plan
        .get_untracked()
        .map(|plan| plan.pr_url)
        .unwrap_or_default();
    let dialog = row.dialog;

    let on_attest = move |_: leptos::ev::MouseEvent| {
        let Some(comment_id) = target else { return };
        // The result belongs to the dialog opening that started it. A result that
        // arrives after another opening is shown is dropped.
        let Some(opening) = dialog.opening() else { return };
        let task_id = row.task_id.get_value();
        let text = command.get_untracked().trim().to_string();
        let tree = rendered_tree.clone();
        let expected_pr_url = expected_pr_url.clone();
        attest_error.set(None);
        spawn_local(async move {
            match attest_pr_review_fix_tests(task_id, comment_id, text, tree, expected_pr_url).await
            {
                Ok(saved) => {
                    if !dialog.shows(opening) {
                        return;
                    }
                    // Only this item's evidence is taken: the browser copy may
                    // hold edits that are not saved yet.
                    let evidence = saved
                        .items
                        .iter()
                        .find(|i| i.comment_id == Some(comment_id))
                        .and_then(|i| i.fix_test_evidence.clone());
                    plan.update(|opt| {
                        if let Some(it) = opt
                            .as_mut()
                            .and_then(|p| p.items.iter_mut().find(|i| i.comment_id == Some(comment_id)))
                        {
                            it.fix_test_evidence = evidence;
                        }
                    });
                    // The reply stage depends on this evidence, so the stage summary is read again.
                    dialog.stage_refresh.update(|n| *n += 1);
                    command.set(String::new());
                    toast::success("Test attestation recorded for this fix".to_string());
                }
                Err(e) => dialog.attestation_failed(opening, attest_error, e),
            }
        });
    };

    view! {
        <div class="text-[11px] space-y-1" data-testid="pr-review-item-test-evidence">
            <div class=if current { "text-emerald-300/80" } else { "text-amber-300/80" }>{text}</div>
            {target.map(|_| view! {
                <div class="flex items-center gap-2 flex-wrap">
                    <input
                        type="text"
                        class="flex-1 min-w-[12rem] text-xs bg-white/[0.05] border border-white/10 rounded px-2 py-1 text-white/80 disabled:opacity-60"
                        placeholder="Command you ran, e.g. cargo test -p slashit-ui"
                        prop:value=move || command.get()
                        on:input=move |ev| command.set(event_target_value(&ev))
                        disabled=move || busy.get()
                    />
                    <button
                        type="button"
                        data-testid="pr-review-item-attest-tests"
                        class="text-xs px-2 py-1 rounded border border-white/10 text-white/80 hover:bg-white/10 disabled:opacity-50 disabled:cursor-not-allowed"
                        title="Record that you ran these tests and they passed for this fix. Recorded as your claim, not as a run SlashIt observed."
                        disabled=move || busy.get() || command.get().trim().is_empty()
                        on:click=on_attest
                    >
                        "I confirm these tests passed"
                    </button>
                </div>
            })}
            {move || attest_error.get().map(|e| view! { <div class="text-red-300">{e}</div> })}
        </div>
    }
    .into_any()
}

/// One keyed row of the review list. The row's record is read from the plan by
/// its key, so an edit or a re-analysis shows in place; the row's typed state
/// (the test command and its error) is created here and never moves to another
/// comment.
fn render_review_item(
    key: String,
    task_id: String,
    plan: RwSignal<Option<PrReviewPlan>>,
    key_positions: Memo<std::collections::HashMap<String, usize>>,
    busy: Memo<bool>,
    item_status: RwSignal<std::collections::HashMap<u64, PrItemStatus>>,
    publication: Memo<Option<PrPublication>>,
    dialog: PrReviewDialog,
) -> impl IntoView {
    // A row keyed without a stable identity is read-only: it shows its record
    // and evidence, and offers no control that could reach another item.
    let stateful = is_stateful_key(&key);
    let key = StoredValue::new(key);
    let record = Memo::new(move |_| {
        let position = key_positions.with(|m| m.get(&key.get_value()).copied());
        plan.with(|p| {
            p.as_ref()
                .and_then(|p| position.and_then(|i| p.items.get(i)))
                .cloned()
        })
    });
    let row = ReviewRow {
        key,
        task_id: StoredValue::new(task_id),
        plan,
        dialog,
        busy,
        item_status,
        publication,
        command: RwSignal::new(String::new()),
        attest_error: RwSignal::new(None::<String>),
    };
    move || record.get().map(|item| {
        if stateful {
            review_item_body(item, row).into_any()
        } else {
            review_item_read_only(item, row).into_any()
        }
    })
}

/// The read-only row of an item with no stable identity: its summary, decision,
/// and any stored test evidence, with the reason its actions are unavailable.
fn review_item_read_only(item: PrReviewItem, row: ReviewRow) -> AnyView {
    let reason = match item.comment_id {
        Some(_) => "Another item has the same comment, so this item's actions are unavailable.",
        None => "This item has no comment identity, so its actions are unavailable.",
    };
    let decision = match item.decision {
        PrReviewDecisionKind::Fix => "Fix",
        PrReviewDecisionKind::Skip => "Skip",
        PrReviewDecisionKind::Question => "Question",
    };
    let summary = item.summary.clone();
    let test_evidence = render_test_evidence(&item, row, false);
    view! {
        <div class="rounded-lg border border-white/10 bg-white/[0.02] p-3 space-y-2" data-testid="pr-review-item-read-only">
            <div class="text-xs text-white/45">{format!("Decision: {decision}")}</div>
            <div class="text-sm text-white/90 font-medium">{summary}</div>
            {test_evidence}
            <div class="text-[11px] text-amber-300/80">{reason}</div>
        </div>
    }
    .into_any()
}

fn review_item_body(item: PrReviewItem, row: ReviewRow) -> impl IntoView {
    let ReviewRow { key, plan, busy, item_status, publication, dialog, .. } = row;
    let comment_id = item.comment_id;
    let related = plan.get_untracked()
        .and_then(|p| comment_id.and_then(|id| p.comments.into_iter().find(|c| c.id == Some(id))));
    // Only a collaborator's Fix is approved automatically; anyone else's
    // waits for the checkbox. The backend applies the same rule on triage.
    let from_collaborator = related.as_ref().is_some_and(|c| c.author_is_collaborator());
    let association = related.as_ref()
        .and_then(|c| c.author_association.clone())
        .unwrap_or_else(|| "UNKNOWN".to_string());

    // Apply a mutation to the item this row is keyed by, inside the (possibly absent) plan.
    let update_item = move |mutate: &dyn Fn(&mut PrReviewItem)| {
        let key = key.get_value();
        plan.update(|opt| {
            if let Some(p) = opt.as_mut() {
                if let Some(idx) = review_item_position(&p.items, &key) {
                    mutate(&mut p.items[idx]);
                }
            }
        });
    };

    let toggle_approved = move |ev: leptos::ev::Event| {
        let v = event_target_checked(&ev);
        update_item(&|it| it.approved = v);
    };
    let on_decision_change = move |ev: leptos::ev::Event| {
        let decision = match event_target_value(&ev).as_str() {
            "fix" => PrReviewDecisionKind::Fix,
            "skip" => PrReviewDecisionKind::Skip,
            _ => PrReviewDecisionKind::Question,
        };
        let is_fix = matches!(decision, PrReviewDecisionKind::Fix);
        update_item(&|it| {
            let was_fix = matches!(it.decision, PrReviewDecisionKind::Fix);
            it.decision = decision.clone();
            it.approved = approved_after_decision_change(was_fix, is_fix, from_collaborator, it.approved);
        });
    };
    let on_reasoning_input = move |ev: leptos::ev::Event| {
        let v = event_target_value(&ev);
        update_item(&|it| it.reasoning = v.clone());
    };
    let on_change_input = move |ev: leptos::ev::Event| {
        let v = event_target_value(&ev);
        update_item(&|it| it.set_proposed_change_override(&v));
    };
    let on_restore_original = move |_| {
        update_item(&|it| it.set_proposed_change_override(""));
    };
    let on_user_note_input = move |ev: leptos::ev::Event| {
        let v = event_target_value(&ev);
        update_item(&|it| it.user_note = v.clone());
    };

    let location = related.as_ref().map(comment_location).unwrap_or_else(|| "PR-level".to_string());
    let original_body = related.as_ref().map(|c| c.body.clone());
    let author = related.as_ref().map(|c| c.author.clone()).unwrap_or_default();
    let comment_url = related.as_ref().and_then(|c| c.url.clone());

    let decision_class = match item.decision {
        PrReviewDecisionKind::Fix => "border-emerald-500/30 bg-emerald-500/[0.04]",
        PrReviewDecisionKind::Skip => "border-white/10 bg-white/[0.02]",
        PrReviewDecisionKind::Question => "border-amber-500/30 bg-amber-500/[0.04]",
    };

    let summary = item.summary.clone();
    let reasoning = item.reasoning.clone();
    let proposed = item.proposed_change.clone();
    let override_text = item.proposed_change_override.clone().unwrap_or_default();
    let instruction_locked = item.instruction_is_locked();
    let user_note = item.user_note.clone();
    let approved_init = item.approved;
    let is_question = matches!(item.decision, PrReviewDecisionKind::Question);
    let decision_value = match item.decision {
        PrReviewDecisionKind::Fix => "fix",
        PrReviewDecisionKind::Skip => "skip",
        PrReviewDecisionKind::Question => "question",
    };

    let test_evidence = render_test_evidence(&item, row, true);

    view! {
        <div class=format!("rounded-lg border {} p-3 space-y-2", decision_class) data-testid="pr-review-item" data-comment-id=comment_id.map(|id| id.to_string())>
            <div class="flex items-start gap-3">
                <input
                    type="checkbox"
                    class="mt-1 accent-yellow-500 disabled:cursor-not-allowed"
                    data-testid="pr-review-item-approve"
                    prop:checked=approved_init
                    on:change=toggle_approved
                    disabled=move || busy.get()
                    title="Approve to include in apply"
                />
                <div class="flex-1 min-w-0 space-y-1">
                    <div class="flex items-center gap-2 flex-wrap text-xs text-white/45">
                        <span class="font-mono">{location}</span>
                        {(!author.is_empty()).then(|| view! { <span>"-"</span> <span>{author}</span> })}
                        {(related.is_some() && !from_collaborator).then(|| view! {
                            <span
                                class="px-1.5 py-0.5 rounded bg-sky-500/15 text-sky-300 font-medium text-[10px]"
                                title=format!("GitHub association: {association}. Comments from outside the repository's collaborators are never approved automatically; tick the box to include this item.")
                            >
                                "Not a collaborator: approve explicitly"
                            </span>
                        })}
                        {comment_id.map(|id| view! { <span class="opacity-60">{format!("(id {})", id)}</span> })}
                        {comment_url.map(|url| {
                            let url_for_click = url.clone();
                            view! {
                                <button
                                    type="button"
                                    on:click=move |_| {
                                        let u = url_for_click.clone();
                                        leptos::task::spawn_local(async move {
                                            if let Err(e) = crate::services::open_url_external(u).await {
                                                toast::error(format!("Could not open link: {}", e));
                                            }
                                        });
                                    }
                                    class="inline-flex items-center gap-1 px-1 py-0.5 rounded text-white/55 hover:text-white hover:bg-white/10 transition-colors cursor-pointer"
                                    title="Open comment on GitHub"
                                >
                                    <svg class="w-3 h-3" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24">
                                        <path stroke-linecap="round" stroke-linejoin="round" d="M14 3h7v7m0-7L10 14m-4-4H5a2 2 0 00-2 2v7a2 2 0 002 2h7a2 2 0 002-2v-1"/>
                                    </svg>
                                </button>
                            }
                        })}
                        {
                            // Live status from the in-flight run takes priority. Outside of a run,
                            // fall back to the persisted lifecycle: fix_done + reply_posted determine
                            // a composite badge so the user can see exactly which step is still
                            // outstanding without re-running.
                            let fix_done_init = item.fix_done;
                            let reply_posted_init = item.reply_posted;
                            let fix_item = item.clone();
                            let last_error_init = item.last_error.clone();
                            move || {
                                let live = comment_id.and_then(|id| item_status.get().get(&id).cloned());
                                match live {
                                    Some(PrItemStatus::Running) => view! {
                                        <span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-yellow-500/15 text-yellow-300 font-medium text-[10px]" title="Agent working on this item">
                                            <svg class="w-3 h-3 animate-spin" fill="none" viewBox="0 0 24 24">
                                                <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4"/>
                                                <path class="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4z"/>
                                            </svg>
                                            "Running"
                                        </span>
                                    }.into_any(),
                                    Some(PrItemStatus::Failed(err)) => view! {
                                        <span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-red-500/15 text-red-300 font-medium text-[10px]" title=err>
                                            "✕ Failed"
                                        </span>
                                    }.into_any(),
                                    // Live "Succeeded" means the agent just finished a fix this run.
                                    // Still show reply state alongside so the user knows whether the
                                    // GitHub round-trip happened.
                                    Some(PrItemStatus::Succeeded) | None => {
                                        if fix_done_init && reply_posted_init {
                                            view! {
                                                <span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-emerald-500/15 text-emerald-300 font-medium text-[10px]" title="Fix applied and reply posted on the PR">
                                                    {replied_fix_label(fix_item.fix_commit.as_deref())}
                                                </span>
                                            }.into_any()
                                        } else if fix_done_init {
                                            let state = dialog.publication_history.with(|history| {
                                                fix_item.fix_state_in(publication.get().as_ref(), history.as_ref())
                                            });
                                            let confirmed = dialog.delivery_check.with(|c| c.verifies(&fix_item));
                                            let (label, colors, hint) = fix_badge(
                                                state,
                                                fix_item.fix_commit.as_deref(),
                                                dialog.pushes_committed_fixes() && !fix_item.fix_commit_recovered,
                                                confirmed,
                                            );
                                            view! {
                                                <span
                                                    class=format!("inline-flex items-center gap-1 px-1.5 py-0.5 rounded {colors} font-medium text-[10px]")
                                                    data-testid="pr-review-item-fix-state"
                                                    data-state=format!("{state:?}")
                                                    title=hint
                                                >
                                                    {label}
                                                </span>
                                            }.into_any()
                                        } else if let Some(err) = last_error_init.clone() {
                                            view! {
                                                <span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-red-500/15 text-red-300 font-medium text-[10px]" title=err>
                                                    "✕ Failed (prior run)"
                                                </span>
                                            }.into_any()
                                        } else {
                                            view! { <span></span> }.into_any()
                                        }
                                    }
                                }
                            }
                        }
                    </div>
                    <div class="text-sm text-white/90 font-medium" data-testid="pr-review-agent-summary">
                        <span class="block text-[10px] uppercase tracking-wide text-white/40 font-normal">"Agent summary (not the reviewer's words)"</span>
                        {summary}
                    </div>
                    {test_evidence}
                </div>
                <select
                    class="text-xs bg-white/[0.05] border border-white/10 rounded px-2 py-1 text-white/80 flex-shrink-0 disabled:opacity-60 disabled:cursor-not-allowed"
                    on:change=on_decision_change
                    disabled=move || busy.get()
                    title="Fix: change the code and reply on the PR. Skip: no action. Question: ask the agent about it (Re-discuss), no code change."
                >
                    <option value="fix" selected=decision_value == "fix">"Fix"</option>
                    <option value="skip" selected=decision_value == "skip">"Skip"</option>
                    <option value="question" selected=decision_value == "question">"Question"</option>
                </select>
            </div>

            {original_body.map(|body| {
                let html = render_safe_markdown(&body);
                view! {
                    <details class="text-xs text-white/55">
                        <summary class="cursor-pointer hover:text-white/80">"Original comment"</summary>
                        <div
                            class="mt-1 max-h-48 overflow-y-auto rounded border border-white/5 bg-black/20 px-3 py-2 prose prose-sm prose-invert max-w-none leading-relaxed prose-pre:my-2 prose-pre:bg-black/40 prose-pre:text-xs prose-code:text-xs prose-code:before:hidden prose-code:after:hidden prose-p:my-1 prose-ul:my-1 prose-li:my-0"
                            inner_html=html
                        ></div>
                    </details>
                }
            })}

            <div class="grid grid-cols-1 lg:grid-cols-2 gap-3">
                <label class="block">
                    <span class="text-[10px] uppercase tracking-wide text-white/40">"Internal reasoning (never posted)"</span>
                    <textarea
                        class="w-full mt-1 bg-white/[0.04] border border-white/10 rounded p-2 text-xs text-white/85 font-mono resize-y focus:outline-none focus:border-yellow-500/50 disabled:opacity-60 disabled:cursor-not-allowed"
                        rows="2"
                        on:input=on_reasoning_input
                        prop:value=reasoning
                        disabled=move || busy.get()
                        placeholder="Your internal assessment. It is never posted to GitHub. Public replies are approved separately, in the replies list."
                    ></textarea>
                </label>

                <div class="block">
                    <span class="text-[10px] uppercase tracking-wide text-white/40">"Proposed change (original)"</span>
                    <div
                        class="mt-1 whitespace-pre-wrap bg-white/[0.02] border border-white/5 rounded p-2 text-xs text-white/60 font-mono"
                        data-testid="pr-review-item-original-change"
                    >{proposed}</div>
                    <label class="block mt-2">
                        <span class="text-[10px] uppercase tracking-wide text-white/40">"Your instruction (replaces the original; clear it to restore)"</span>
                        <textarea
                            class="w-full mt-1 bg-white/[0.04] border border-white/10 rounded p-2 text-xs text-white/85 font-mono resize-y focus:outline-none focus:border-yellow-500/50 disabled:opacity-60 disabled:cursor-not-allowed"
                            rows="2"
                            data-testid="pr-review-item-override"
                            on:input=on_change_input
                            prop:value=move || plan.with(|p| p.as_ref()
                                .and_then(|p| review_item_at(&p.items, &key.get_value()))
                                .and_then(|i| i.proposed_change_override.clone())
                                .unwrap_or_else(|| override_text.clone()))
                            disabled=move || busy.get() || instruction_locked
                            placeholder="Leave empty to use the original proposal. Changing it clears the approval."
                        ></textarea>
                    </label>
                    <button
                        type="button"
                        class="mt-1 text-[10px] text-white/50 hover:text-white/80 disabled:opacity-40"
                        data-testid="pr-review-item-restore-original"
                        on:click=on_restore_original
                        disabled=move || busy.get() || instruction_locked
                    >"Restore original"</button>
                </div>
            </div>

            {is_question.then(|| view! {
                <label class="block">
                    <span class="text-[10px] uppercase tracking-wide text-amber-300/80">
                        "Your note for the agent (re-discuss)"
                    </span>
                    <textarea
                        class="w-full mt-1 bg-amber-500/[0.04] border border-amber-500/30 rounded p-2 text-xs text-white/85 resize-y focus:outline-none focus:border-amber-400/60 disabled:opacity-60 disabled:cursor-not-allowed"
                        rows="2"
                        on:input=on_user_note_input
                        prop:value=user_note
                        disabled=move || busy.get()
                        placeholder="Tell the agent what to do (e.g. 'go ahead and fix it', or 'no, the issue is X — re-evaluate')."
                    ></textarea>
                    <p class="mt-1 text-[10px] text-amber-300/70">
                        "Notes on Question items are sent by the \"Re-discuss N questions\" button below — not by Apply or Dry-run."
                    </p>
                </label>
            })}
        </div>
    }
}

#[component]
fn KanbanColumn(
    status: TaskStatus,
    column: ColumnData,
    /// The statuses the column holds, primary first. More than one stacks them
    /// as sections under the one header.
    sections: Vec<ColumnData>,
    /// Every Task of the Project: drop positions are counted over these.
    tasks: Signal<Vec<Task>>,
    /// The Tasks the search shows: the cards, count and select-all use these.
    shown: Signal<Vec<Task>>,
    /// The search box's text, to tell an older Done Task it matches.
    query: Signal<String>,
    /// The clock the recent-Done window judges by; None under Show all.
    window_now: Signal<Option<chrono::DateTime<chrono::Utc>>>,
    /// Done Tasks older than the window, for the Done column's toggle.
    older_done: Signal<usize>,
    show_all_done: Signal<bool>,
    on_set_show_all_done: Callback<bool>,
    /// How the column orders its cards. Drops still land by saved position.
    sort: Signal<TaskSort>,
    dragged_task: Signal<Option<(String, TaskStatus)>>,
    set_dragged_task: WriteSignal<Option<(String, TaskStatus)>>,
    drag_over_column: Signal<Option<TaskStatus>>,
    set_drag_over_column: WriteSignal<Option<TaskStatus>>,
    drag_over_position: Signal<Option<(TaskStatus, Option<String>)>>,
    set_drag_over_position: WriteSignal<Option<(TaskStatus, Option<String>)>>,
    set_tasks_signal: WriteSignal<Vec<Task>>,
    on_task_click: Callback<Task>,
    show_context_menu: Signal<bool>,
    set_show_context_menu: WriteSignal<bool>,
    set_context_menu_pos: WriteSignal<(i32, i32)>,
    set_context_menu_task: WriteSignal<Option<Task>>,
    selected_tasks: Signal<Vec<Uuid>>,
    set_selected_tasks: WriteSignal<Vec<Uuid>>,
    show_diff_modal: RwSignal<bool>,
    diff_content: RwSignal<String>,
    diff_stat_content: RwSignal<String>,
    diff_title: RwSignal<String>,
    on_pr_created: Callback<Task>,
    on_analyze_pr_comments: Callback<Task>,
    show_pr_candidates_modal: RwSignal<bool>,
    pr_candidate_task: RwSignal<Option<Task>>,
    pr_candidates: RwSignal<Vec<PrCandidate>>,
    /// Read the task list again, after something may have changed a task.
    refresh_tasks: Callback<()>,
    /// Ask for confirmation before a card leaves Human Review for Done.
    request_close: Callback<(String, i32)>,
) -> impl IntoView {
    let column_clone = column.clone();
    let multi = sections.len() > 1;
    let shell_statuses: Vec<TaskStatus> = sections.iter().map(|c| c.status.clone()).collect();

    // A drop on a section lands in that section's status; the section stops the
    // event so the shell's own handler (its primary status) does not also fire.
    let make_on_drop = move |status_drop: TaskStatus| move |e: leptos::ev::DragEvent| {
        e.prevent_default();
        e.stop_propagation();
        
        // Get the drop position before clearing state
        let drop_position = drag_over_position.get();
        set_drag_over_column.set(None);
        set_drag_over_position.set(None);

        if let Some((task_id, current_status)) = dragged_task.get() {
            let task_id_clone = task_id.clone();
            let new_status = status_drop.clone();
            let set_tasks_signal = set_tasks_signal;
            let tasks_snapshot = tasks.get();
            
            // Calculate the target position based on drop location
            let before_task_id = drop_position.as_ref().and_then(|(_, before)| before.as_deref());
            let target_position = drop_target_position(&tasks_snapshot, &new_status, &task_id, before_task_id);
            
            // Determine if this is a same-column reorder or cross-column move
            let is_same_column = current_status == new_status;

            // Done from Human Review closes the task without merging it, so
            // it waits for the person to confirm that first.
            if current_status == TaskStatus::HumanReview && new_status == TaskStatus::Done {
                request_close.run((task_id_clone, target_position));
                return;
            }
                
            spawn_local(async move {
                // Use reorder_task for both within-column and cross-column moves
                let new_status_param = if is_same_column { None } else { Some(new_status.clone()) };
                
                // For drops into InProgress, check capacity first
                if !is_same_column && new_status == TaskStatus::InProgress {
                    if let Ok(0) = queue_service::get_queue_capacity().await {
                        toast::error("No run slot is free, so the task was not moved to In Progress. Move it to Queue instead.".to_string());
                        return;
                    }
                }

                match reorder_task(task_id_clone.clone(), new_status_param, target_position).await {
                    Ok(Some(updated_task)) => {
                        set_tasks_signal.update(|tasks| {
                            if let Ok(task_uuid) = Uuid::parse_str(&task_id_clone) {
                                if let Some(task) = tasks.iter_mut().find(|t| t.id == task_uuid) {
                                    let task_title = task.title.clone();
                                    task.status = updated_task.status.clone();
                                    task.position = updated_task.position;
                                    adopt_move_activity(task, &updated_task);
                                    if !is_same_column {
                                        toast::success(format!("Moved '{}' to {:?}", task_title, new_status));
                                    }
                                }
                            }
                            tasks.sort_by_key(|t| (t.status.clone() as i32, t.position));
                        });
                    }
                    Ok(None) => {
                        toast::error("Task not found".to_string());
                    }
                    Err(e) => {
                        leptos::logging::warn!("Failed to reorder task: {}", e);
                        toast::error(format!("Failed to move task: {}", e));
                    }
                }
            });
        }
    };

    let make_on_drag_over = move |status: TaskStatus| {
        move |e: leptos::ev::DragEvent| {
            e.prevent_default();
            e.stop_propagation();
            // Set drop effect to fix "denied" cursor
            if let Some(dt) = e.data_transfer() {
                dt.set_drop_effect("move");
            }
            set_drag_over_column.set(Some(status.clone()));
            // When hovering on column (not on a task card), set position to end (None)
            set_drag_over_position.set(Some((status.clone(), None)));
        }
    };

    let on_drag_leave = move |e: leptos::ev::DragEvent| {
        e.prevent_default();
        set_drag_over_column.set(None);
        set_drag_over_position.set(None);
    };

    // Each section's tasks in display order. The board renders from these, so a
    // change elsewhere on the list does not touch this column's cards.
    let section_tasks: Vec<(ColumnData, Memo<Vec<Task>>)> = sections
        .iter()
        .map(|section| {
            let section_status = section.status.clone();
            let memo = Memo::new(move |_| {
                let sort = sort.get();
                let mut tasks_list: Vec<Task> = shown.get();
                tasks_list.retain(|t| t.status == section_status);
                tasks_list.sort_by(|a, b| compare_tasks(a, b, sort, false));
                tasks_list
            });
            (section.clone(), memo)
        })
        .collect();
    let column_tasks = section_tasks[0].1;
    let all_memos: Vec<Memo<Vec<Task>>> = section_tasks.iter().map(|(_, m)| *m).collect();
    // Every card of the column, across its sections.
    let get_column_tasks = {
        let all_memos = all_memos.clone();
        move || -> Vec<Task> { all_memos.iter().flat_map(|m| m.get()).collect() }
    };
    let column_is_empty = Memo::new({
        let all_memos = all_memos.clone();
        move |_| all_memos.iter().all(|m| m.with(|tasks| tasks.is_empty()))
    });

    // Select all handler for this column
    let get_column_tasks_for_select = get_column_tasks.clone();
    let on_select_all = move |_| {
        let column_task_ids: Vec<Uuid> = get_column_tasks_for_select().iter().map(|t| t.id).collect();
        let current_selected: HashSet<Uuid> = selected_tasks.get().into_iter().collect();
        let column_ids_set: HashSet<Uuid> = column_task_ids.iter().cloned().collect();
        
        // Check if all column tasks are already selected
        let all_selected = column_task_ids.iter().all(|id| current_selected.contains(id));
        
        if all_selected {
            // Deselect all column tasks
            let new_selected: Vec<Uuid> = current_selected
                .into_iter()
                .filter(|id| !column_ids_set.contains(id))
                .collect();
            set_selected_tasks.set(new_selected);
        } else {
            // Select all column tasks
            let mut new_selected: Vec<Uuid> = current_selected.into_iter().collect();
            for id in column_task_ids {
                if !new_selected.contains(&id) {
                    new_selected.push(id);
                }
            }
            set_selected_tasks.set(new_selected);
        }
    };

    // Check if all tasks in column are selected - use Signal::derive for Copy semantics
    let get_column_tasks_for_all = get_column_tasks.clone();
    let all_column_selected = Signal::derive(move || {
        let column_task_ids: Vec<Uuid> = get_column_tasks_for_all().iter().map(|t| t.id).collect();
        if column_task_ids.is_empty() {
            return false;
        }
        let current_selected: HashSet<Uuid> = selected_tasks.get().into_iter().collect();
        column_task_ids.iter().all(|id| current_selected.contains(id))
    });

    let get_column_tasks_for_some = get_column_tasks.clone();
    let some_column_selected = Signal::derive(move || {
        let column_task_ids: Vec<Uuid> = get_column_tasks_for_some().iter().map(|t| t.id).collect();
        let current_selected: HashSet<Uuid> = selected_tasks.get().into_iter().collect();
        let selected_count = column_task_ids.iter().filter(|id| current_selected.contains(id)).count();
        selected_count > 0 && selected_count < column_task_ids.len()
    });

    let task_count = {
        let all_memos = all_memos.clone();
        move || all_memos.iter().map(|m| m.with(Vec::len)).sum::<usize>()
    };
    // Errors in the column, for the header's alert chip (In Progress only).
    let error_count = move || shown.with(|all| all.iter().filter(|t| t.status == TaskStatus::Error).count());
    // Empty because of the search, not because the column has no Tasks.
    let all_hidden_statuses = shell_statuses.clone();
    let all_hidden = Memo::new(move |_| {
        column_is_empty.get() && tasks.with(|all| all.iter().any(|t| all_hidden_statuses.contains(&t.status)))
    });
    // The column is empty only because the recent-Done window hides an older
    // Done Task the search matches. Show all clears it, since the column then has cards.
    let window_status = status.clone();
    let window_hidden = Memo::new(move |_| {
        column_is_empty.get()
            && window_now.get().is_some_and(|now| {
                query.with(|query| {
                    tasks.with(|all| {
                        all.iter().any(|t| {
                            t.status == window_status
                                && done_window::is_older_done(t, now)
                                && task_search::matches(t, query)
                        })
                    })
                })
            })
    });

    // The cards of one section, with its end-of-section drop indicator.
    let render_cards = move |column_status: TaskStatus, column_tasks: Memo<Vec<Task>>| -> AnyView {
        let set_drag = set_dragged_task;
        let on_click = on_task_click;
        let column_status_end = column_status.clone();
                            view! {
                                <>
                                    // Keyed by task id, so a card's DOM node follows its task
                                    // and lives as long as the task stays in this column.
                                    // Unkeyed, nodes are reused by position: a task leaving
                                    // the column re-binds every later node to the next task,
                                    // and a click lands on whichever task the node holds when
                                    // the button comes up.
                                    //
                                    // The key is the id alone. The task record reaches the card
                                    // as a signal and the card is rebuilt in place from it, so
                                    // an ordinary update (a title, a progress report) changes
                                    // what the node shows and never replaces the node.
                                    <For
                                        each=move || column_tasks.get()
                                        key=|task| task.id
                                        children=move |task| {
                                            let column_status = column_status.clone();
                                            let task_id = task.id;
                                            let current = Memo::new(move |previous: Option<&Task>| {
                                                column_tasks
                                                    .with(|tasks| tasks.iter().find(|t| t.id == task_id).cloned())
                                                    .or_else(|| previous.cloned())
                                                    .unwrap_or_else(|| task.clone())
                                            });
                                            // The next card of the whole column, so a drop
                                            // below a card lands right after it even when
                                            // the search hides what follows.
                                            let status = column_status.clone();
                                            let next_task_id = Signal::derive(move || {
                                                let sort = sort.get();
                                                tasks.with(|all| next_in_column(all, &status, task_id, sort))
                                            });
                                            // Drag state belongs to the row, not to the card built
                                            // from the current record.
                                            let is_dragging = RwSignal::new(false);
                                            let is_lower_half = RwSignal::new(false);
                                            move || {
                                                let task = current.get();
                                                let column_status = column_status.clone();
                                                view! {
                                                    <KanbanTaskCard
                                                        task=task
                                                        column_status=column_status
                                                        next_task_id=next_task_id
                                                        is_dragging=is_dragging
                                                        is_lower_half=is_lower_half
                                                        dragged_task=set_drag
                                                        drag_over_position=drag_over_position
                                                        set_drag_over_position=set_drag_over_position
                                                        on_click=on_click
                                                        set_show_context_menu=set_show_context_menu
                                                        set_context_menu_pos=set_context_menu_pos
                                                        set_context_menu_task=set_context_menu_task
                                                        selected_tasks=selected_tasks
                                                        set_selected_tasks=set_selected_tasks
                                                        show_diff_modal=show_diff_modal
                                                        diff_content=diff_content
                                                        diff_stat_content=diff_stat_content
                                                        diff_title=diff_title
                                                        on_pr_created=on_pr_created
                                                        on_analyze_pr_comments=on_analyze_pr_comments
                                                        show_pr_candidates_modal=show_pr_candidates_modal
                                                        pr_candidate_task=pr_candidate_task
                                                        pr_candidates=pr_candidates
                                                        refresh_tasks=refresh_tasks
                                                    />
                                                }
                                            }
                                        }
                                    />
                                    // End-of-column drop indicator
                                    <div
                                        class=move || {
                                            let show_end_indicator = if let Some((status, target)) = drag_over_position.get() {
                                                status == column_status_end && target.is_none()
                                            } else {
                                                false
                                            };
                                            format!(
                                                "h-1.5 rounded-full mt-2 transition-all duration-150 {}",
                                                if show_end_indicator {
                                                    "bg-gradient-to-r from-blue-500 via-purple-500 to-blue-500 opacity-100 scale-y-100 shadow-lg shadow-blue-500/50"
                                                } else {
                                                    "bg-transparent opacity-0 scale-y-0"
                                                }
                                            )
                                        }
                                    >
                                        <div class="w-full h-full rounded-full animate-pulse bg-white/30"></div>
                                    </div>
                                </>
        }.into_any()
    };

    let is_done_column = status == TaskStatus::Done;
    let status_for_class = shell_statuses.clone();
    let on_drop = make_on_drop(status.clone());
    let on_drag_over = make_on_drag_over(status.clone());
    let status_for_testid = format!("{:?}", status).to_lowercase();
    let column_bg = column_clone.bg_class;
    let list_layout = {
        let prefs = use_context::<BoardPrefs>();
        move || prefs.is_some_and(|p| p.layout.get() == BoardLayout::List)
    };
    let empty_icon = column_clone.empty_icon;
    let empty_msg = column_clone.empty_message;

    view! {
        <div
            data-testid=format!("column-{}", status_for_testid)
            class=move || {
                let is_drag_over = drag_over_column.get().is_some_and(|s| status_for_class.contains(&s));
                let size = if list_layout() {
                    "w-full flex-shrink-0"
                } else {
                    "min-w-[200px] w-[200px] min-[1000px]:min-w-[240px] min-[1000px]:w-[240px] h-full min-h-0 flex-shrink-0 snap-start"
                };
                format!(
                    "{size} rounded-xl border-2 transition-[border-color,box-shadow,transform] duration-300 flex flex-col {} {}",
                    if is_drag_over {
                        format!("border-white/30 {} scale-[1.01] shadow-xl", column_bg)
                    } else {
                        "border-white/5 bg-white/[0.01] hover:border-white/10".to_string()
                    },
                    column_clone.color_class
                )
            }
            on:dragover=on_drag_over
            on:drop=on_drop
            on:dragleave=on_drag_leave
        >
            // Column header
            <div class="sticky top-0 z-10 rounded-t-xl">
                <div class=format!(
                    "px-4 py-4 border-b border-white/5 rounded-t-xl {}",
                    column_clone.bg_class
                )>
                    <div class="flex items-center justify-between">
                        <div class="flex items-center gap-3">
                            // Select all checkbox
                            <label 
                                class="flex items-center cursor-pointer group/selectall"
                                data-testid="select-all-column"
                            >
                                <input
                                    type="checkbox"
                                    class="sr-only peer"
                                    prop:checked=move || all_column_selected.get()
                                    prop:indeterminate=move || some_column_selected.get()
                                    on:change=on_select_all.clone()
                                />
                                <div class=move || format!(
                                    "w-4 h-4 rounded border-2 transition-all flex items-center justify-center {}",
                                    if all_column_selected.get() {
                                        "bg-yellow-500 border-yellow-500"
                                    } else if some_column_selected.get() {
                                        "bg-yellow-500/50 border-yellow-500"
                                    } else {
                                        "border-white/20 group-hover/selectall:border-white/40"
                                    }
                                )>
                                    {move || (all_column_selected.get() || some_column_selected.get()).then(|| view! {
                                        <svg class="w-3 h-3 text-black" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                            <path stroke-linecap="round" stroke-linejoin="round" stroke-width="3" d="M5 13l4 4L19 7" />
                                        </svg>
                                    })}
                                </div>
                            </label>
                            <h3 class="font-semibold text-white/90">{column_clone.title}</h3>
                            <span class=format!(
                                "px-2.5 py-1 rounded-full text-sm font-bold min-w-[28px] text-center {}",
                                column_clone.count_bg_class
                            )>
                                {task_count}
                            </span>
                            {multi.then(|| view! {
                                <span
                                    data-testid="error-count-chip"
                                    class=move || if error_count() == 0 {
                                        "hidden"
                                    } else {
                                        "px-2 py-0.5 rounded-full text-xs font-bold bg-red-500/20 text-red-300"
                                    }
                                >
                                    {move || format!("{} failed", error_count())}
                                </span>
                            })}
                        </div>
                    </div>
                    <p class="text-xs text-white/40 mt-1">{column_clone.description}</p>
                    {(status == TaskStatus::Queue).then(|| view! { <NewWorkPauseNotice testid="new-work-paused"/> })}
                </div>
            </div>

            // Column content - compact spacing
            <div class=move || if list_layout() { "p-2" } else { "p-2 flex-1 min-h-0 overflow-y-auto" }>
                <div class="space-y-1">
                    {move || {
                        if column_is_empty.get() && !multi {
                            view! {
                                <div class="flex flex-col items-center justify-center h-32 rounded-xl border-2 border-dashed border-white/10 bg-white/[0.01]">
                                    <svg class="w-6 h-6 text-white/15 mb-2" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="1.5" d="M12 6v6m0 0v6m0-6h6m-6 0H6" />
                                    </svg>
                                    <p class="text-xs text-white/25 text-center px-4">
                                        {move || if window_hidden.get() { "Older tasks are hidden" } else if all_hidden.get() { "No matching tasks" } else { empty_msg }}
                                    </p>
                                </div>
                            }.into_any()
                        } else {
                            if multi {
                                section_tasks.iter().map(|(section, memo)| {
                                    let section_status = section.status.clone();
                                    let memo = *memo;
                                    let section_empty = Memo::new(move |_| memo.with(Vec::is_empty));
                                    let on_section_drop = make_on_drop(section_status.clone());
                                    let on_section_over = make_on_drag_over(section_status.clone());
                                    let testid_status = section_status.clone();
                                    view! {
                                        <div
                                            data-testid=format!("column-{}", format!("{:?}", testid_status).to_lowercase())
                                            class="space-y-1"
                                            on:dragover=on_section_over
                                            on:drop=on_section_drop
                                        >
                                            {(section_status != TaskStatus::InProgress).then(|| view! {
                                                <div class="flex items-center gap-2 pt-2 px-1">
                                                    <span class="text-xs font-semibold text-white/60">{section.title}</span>
                                                    <span class=format!("px-2 py-0.5 rounded-full text-xs font-bold {}", section.count_bg_class)>
                                                        {move || memo.with(Vec::len)}
                                                    </span>
                                                </div>
                                            })}
                                            // The whole group is empty: keep every section as a drop
                                            // target and show the shared placeholder in the primary one.
                                            {(section_status == TaskStatus::InProgress).then(|| view! {
                                                {move || column_is_empty.get().then(|| view! {
                                                    <div class="flex flex-col items-center justify-center h-24 rounded-xl border-2 border-dashed border-white/10 bg-white/[0.01]">
                                                        <p class="text-xs text-white/25 text-center px-4">
                                                            {move || if all_hidden.get() { "No matching tasks" } else { empty_msg }}
                                                        </p>
                                                    </div>
                                                })}
                                            })}
                                            {move || (!section_empty.get()).then(|| render_cards(section_status.clone(), memo))}
                                        </div>
                                    }
                                }).collect::<Vec<_>>().into_any()
                            } else {
                                render_cards(status.clone(), column_tasks)
                            }
                        }
                    }}
                </div>
                // Done's footer sits after the last card, inside the scrolling content.
                {is_done_column.then(|| view! {
                    <DoneWindowFooter
                        older=older_done
                        shown=Signal::derive(move || column_tasks.with(Vec::len))
                        show_all=show_all_done
                        on_set_show_all=on_set_show_all_done
                    />
                })}
            </div>
        </div>
    }
}

/// The saved position a drop lands at: before the card it was dropped on, or at
/// the end of the column. Counted in saved position order, the order the server
/// reorders by, whatever order the column shows.
fn drop_target_position(all: &[Task], status: &TaskStatus, dragged: &str, before: Option<&str>) -> i32 {
    let mut column: Vec<&Task> = all
        .iter()
        .filter(|t| t.status == *status && t.id.to_string() != dragged)
        .collect();
    column.sort_by_key(|t| t.position);
    before
        .and_then(|before_id| column.iter().position(|t| t.id.to_string() == before_id))
        .unwrap_or(column.len()) as i32
}

/// The task after `id` among all the tasks of a status, in the order the
/// column shows them under `sort`. Every task counts, shown or searched out.
fn next_in_column(all: &[Task], status: &TaskStatus, id: Uuid, sort: TaskSort) -> Option<String> {
    let mut column: Vec<&Task> = all.iter().filter(|t| t.status == *status).collect();
    column.sort_by(|a, b| compare_tasks(a, b, sort, false));
    let at = column.iter().position(|task| task.id == id)?;
    column.get(at + 1).map(|task| task.id.to_string())
}

/// Whether a pull request is linked to the task.
fn has_linked_pr(task: &Task) -> bool {
    task.pr_url.is_some() || task.external_refs.iter().any(|r| r.is_pr())
}

/// Approved changes in Human Review with no pull request yet: the state in
/// which the project's ability to take one decides what the card offers.
fn awaiting_delivery(task: &Task) -> bool {
    task.status == TaskStatus::HumanReview && task.human_review.is_approved() && !has_linked_pr(task)
}

/// Whether the card offers to find and link an existing pull request.
///
/// Only for changes someone approved (or a finished task), never for changes
/// still waiting on a decision; never where the project takes no pull request
/// (`pr_unavailable`), and never for a task completed locally, whose work is
/// on a branch that was deliberately not delivered.
fn offers_pr_sync(task: &Task, pr_unavailable: bool) -> bool {
    !has_linked_pr(task)
        && !pr_unavailable
        && !task.completed_locally()
        && match task.status {
            TaskStatus::HumanReview => task.human_review.is_approved(),
            TaskStatus::Done => true,
            _ => false,
        }
}

/// Where the card menu opens, as fixed-position viewport coordinates. A click
/// with `detail == 0` came from the keyboard (Enter or Space), so its pointer
/// coordinates are not a position: Chromium and Firefox report (0, 0) and
/// WebKitGTK reports synthetic values. Such a menu opens at the button's
/// bottom-left corner instead, as a pointer click on that corner would.
pub(crate) fn menu_anchor(detail: i32, pointer: (i32, i32), button_left_bottom: (f64, f64)) -> (i32, i32) {
    if detail == 0 {
        (button_left_bottom.0 as i32, button_left_bottom.1 as i32)
    } else {
        pointer
    }
}

/// The card menu button's classes. A compact card is one line high, and the
/// action tabs below it start 4px above its bottom edge (`-mt-1`), so the
/// compact button is smaller and sits higher to end above the tabs. Above
/// them it would take clicks meant for the rightmost tab.
fn card_menu_class(compact: bool) -> &'static str {
    if compact {
        "absolute top-1.5 right-2 p-1 rounded-md opacity-0 group-hover/card:opacity-100 focus-visible:opacity-100 hover:bg-white/10 z-10 transition-all"
    } else {
        "absolute top-2 right-2 p-1.5 rounded-md opacity-0 group-hover/card:opacity-100 focus-visible:opacity-100 hover:bg-white/10 z-10 transition-all"
    }
}

#[component]
fn KanbanTaskCard(
    task: Task,
    #[prop(default = 0)] _task_index: usize,
    column_status: TaskStatus,
    /// The task shown after this one in its column, kept current as the column changes.
    next_task_id: Signal<Option<String>>,
    /// Whether this card is being dragged. Owned by the card's keyed row, so an
    /// update to the task, which rebuilds the card, does not reset it.
    is_dragging: RwSignal<bool>,
    /// Whether the pointer is over the lower half of this card while dragging.
    is_lower_half: RwSignal<bool>,
    dragged_task: WriteSignal<Option<(String, TaskStatus)>>,
    drag_over_position: Signal<Option<(TaskStatus, Option<String>)>>,
    set_drag_over_position: WriteSignal<Option<(TaskStatus, Option<String>)>>,
    on_click: Callback<Task>,
    set_show_context_menu: WriteSignal<bool>,
    set_context_menu_pos: WriteSignal<(i32, i32)>,
    set_context_menu_task: WriteSignal<Option<Task>>,
    selected_tasks: Signal<Vec<Uuid>>,
    set_selected_tasks: WriteSignal<Vec<Uuid>>,
    show_diff_modal: RwSignal<bool>,
    diff_content: RwSignal<String>,
    diff_stat_content: RwSignal<String>,
    diff_title: RwSignal<String>,
    on_pr_created: Callback<Task>,
    on_analyze_pr_comments: Callback<Task>,
    show_pr_candidates_modal: RwSignal<bool>,
    pr_candidate_task: RwSignal<Option<Task>>,
    pr_candidates: RwSignal<Vec<PrCandidate>>,
    /// Read the task list again, after something may have changed a task.
    refresh_tasks: Callback<()>,
) -> impl IntoView {
    let task_for_click = task.clone();
    let task_for_context = task.clone();
    let task_for_menu_btn = task.clone();
    let task_for_pr_review = task.clone();
    let task_id = task.id.to_string();
    let task_id_for_indicator = task.id.to_string();
    let task_uuid = task.id;
    // The card itself shows this only while the task's run is working.
    let live_activity = use_context::<LiveActivity>()
        .map(|live| Signal::derive(move || live.0.with(|m| m.get(&task_uuid).cloned())));
    let live_run = use_context::<LiveRunsContext>()
        .map(|live| Signal::derive(move || live.0.with(|r| r.status(&task_uuid))));
    let compact = {
        let prefs = use_context::<BoardPrefs>();
        Signal::derive(move || prefs.is_some_and(|p| p.density.get() == CardDensity::Compact))
    };

    // Check if this task is selected
    let is_selected = move || selected_tasks.get().contains(&task_uuid);

    let task_status = task.status.clone();
    let is_in_progress = task_status == TaskStatus::InProgress;
    let (is_dragging, set_is_dragging) = is_dragging.split();
    // Track if mouse is in lower half (for showing indicator below instead of above)
    let (is_lower_half, set_is_lower_half) = is_lower_half.split();

    // Right-click context menu handler
    let on_context_menu = {
        let task = task_for_context.clone();
        move |e: web_sys::MouseEvent| {
            e.prevent_default();
            e.stop_propagation();
            set_context_menu_pos.set((e.client_x(), e.client_y()));
            set_context_menu_task.set(Some(task.clone()));
            set_show_context_menu.set(true);
        }
    };

    // 3-dot menu button click handler
    let on_menu_button_click = {
        let task = task_for_menu_btn.clone();
        move |e: web_sys::MouseEvent| {
            e.prevent_default();
            e.stop_propagation();
            // Position menu near the button, whether the click came from the mouse or the keyboard
            let button = e.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok());
            let rect = button.map(|b| b.get_bounding_client_rect());
            let button_left_bottom = rect.map_or((0.0, 0.0), |r| (r.left(), r.bottom()));
            set_context_menu_pos.set(menu_anchor(e.detail(), (e.client_x(), e.client_y()), button_left_bottom));
            set_context_menu_task.set(Some(task.clone()));
            set_show_context_menu.set(true);
        }
    };

    // The card itself, without the action tabs below it: the drag ghost is this element.
    let card_ref = NodeRef::<leptos::html::Div>::new();
    let on_drag_start = {
        let task_id = task_id.clone();
        let task_status = task_status.clone();
        move |e: web_sys::DragEvent| {
            if let Some(dt) = e.data_transfer() {
                dt.set_effect_allowed("move");
                let _ = dt.set_data("text/plain", &task_id);
                // The draggable element also holds the action tabs, so the browser's default
                // ghost would include them. Ghost only the card, keeping the pointer on the same spot.
                if let Some(card) = card_ref.get_untracked() {
                    let rect = card.get_bounding_client_rect();
                    let x = e.client_x() - rect.left() as i32;
                    let y = e.client_y() - rect.top() as i32;
                    let element: &web_sys::Element = card.as_ref();
                    dt.set_drag_image(element, x, y);
                }
            }
            dragged_task.set(Some((task_id.clone(), task_status.clone())));
            set_is_dragging.set(true);
        }
    };

    let on_drag_end = move |_e| {
        dragged_task.set(None);
        set_is_dragging.set(false);
        set_drag_over_position.set(None);
    };

    // Handle drag over this task card to determine drop position using getBoundingClientRect
    let on_task_drag_over = {
        let task_id = task_id.clone();
        let column_status = column_status.clone();
        move |e: web_sys::DragEvent| {
            e.prevent_default();
            e.stop_propagation();
            
            // Set drop effect to fix "denied" cursor
            if let Some(dt) = e.data_transfer() {
                dt.set_drop_effect("move");
            }
            
            // Get mouse Y position
            let mouse_y = e.client_y() as f64;

            // Get the target element and calculate position using getBoundingClientRect
            let target = e.current_target();
            if let Some(target) = target {
                if let Ok(element) = target.dyn_into::<web_sys::Element>() {
                    let rect = element.get_bounding_client_rect();
                    let element_top = rect.top();
                    let element_height = rect.height();

                    // Use a 30% dead zone around the midpoint to prevent flickering
                    let upper_threshold = element_top + (element_height * 0.35);
                    let lower_threshold = element_top + (element_height * 0.65);

                    // Only update if cursor is outside the dead zone
                    let in_lower_half = if mouse_y < upper_threshold {
                        false
                    } else if mouse_y > lower_threshold {
                        true
                    } else {
                        // Inside dead zone — keep current state
                        is_lower_half.get_untracked()
                    };
                    set_is_lower_half.set(in_lower_half);
                    
                    if in_lower_half {
                        // Drop after this task (before next task, or at end if no next task)
                        set_drag_over_position.set(Some((column_status.clone(), next_task_id.get_untracked())));
                    } else {
                        // Drop before this task
                        set_drag_over_position.set(Some((column_status.clone(), Some(task_id.clone()))));
                    }
                } else {
                    // Fallback: drop before this task
                    set_drag_over_position.set(Some((column_status.clone(), Some(task_id.clone()))));
                }
            }
        }
    };
    
    let on_task_drag_leave = {
        move |_e: web_sys::DragEvent| {
            set_is_lower_half.set(false);
        }
    };

    let handle_click = {
        let task = task_for_click.clone();
        move |e: web_sys::MouseEvent| {
            if !is_dragging.get() {
                e.stop_propagation();
                on_click.run(task.clone());
            }
        }
    };

    // Store task_id and next_task_id for use in reactive closures
    let task_id_for_above = task_id_for_indicator.clone();
    let task_id_above_2 = task_id_for_indicator.clone();
    let column_status_above = column_status.clone();
    let column_status_above_2 = column_status.clone();
    let column_status_below = column_status.clone();
    let column_status_below_2 = column_status.clone();

    // Helper function to check if indicator should show above
    let check_show_above = move || {
        if let Some((status, Some(before_id))) = drag_over_position.get() {
            status == column_status_above && before_id == task_id_for_above && !is_lower_half.get()
        } else {
            false
        }
    };
    
    // Helper function to check if indicator should show below  
    let check_show_below = move || {
        if let Some((status, target_id)) = drag_over_position.get() {
            if status != column_status_below {
                return false;
            }
            if is_lower_half.get() {
                target_id == next_task_id.get()
            } else {
                false
            }
        } else {
            false
        }
    };

    // Outlined for a moment when the header's "Needs you" points here.
    let highlight = use_context::<AttentionHighlight>();
    let highlighted = move || highlight.is_some_and(|h| h.0.with(|v| v.is_some_and(|(id, _)| id == task_uuid)));

    view! {
        <div
            data-card-task-id=task_uuid.to_string()
            data-attention-highlight=move || highlighted().to_string()
            tabindex="-1"
            class=move || if highlighted() {
                "relative group/card rounded-xl outline-none ring-2 ring-amber-300 ring-offset-2 ring-offset-[#08080C] transition-shadow"
            } else {
                "relative group/card rounded-xl outline-none focus-visible:ring-2 focus-visible:ring-amber-300/60"
            }
        >
            // Drop indicator above task (shows when hovering on upper half)
            <div
                class=move || {
                    let show = if let Some((status, Some(before_id))) = drag_over_position.get() {
                        status == column_status_above_2 && before_id == task_id_above_2 && !is_lower_half.get()
                    } else {
                        false
                    };
                    format!(
                        "h-1.5 rounded-full mb-1.5 transition-all duration-150 {}",
                        if show {
                            "bg-gradient-to-r from-blue-500 via-purple-500 to-blue-500 opacity-100 scale-y-100 shadow-lg shadow-blue-500/50"
                        } else {
                            "bg-transparent opacity-0 scale-y-0"
                        }
                    )
                }
            ></div>
            
            // Selection checkbox (appears on hover or when selected)
            <div 
                class=move || format!(
                    "absolute -left-1 top-3 z-20 cursor-pointer transition-all duration-200 {}",
                    if is_selected() {
                        "opacity-100"
                    } else {
                        "opacity-0 group-hover/card:opacity-100"
                    }
                )
                data-testid="task-checkbox"
                on:click=move |e: web_sys::MouseEvent| {
                    e.stop_propagation();
                    let mut current = selected_tasks.get();
                    if current.contains(&task_uuid) {
                        current.retain(|id| *id != task_uuid);
                    } else {
                        current.push(task_uuid);
                    }
                    set_selected_tasks.set(current);
                }
            >
                <div class=move || format!(
                    "w-5 h-5 rounded border-2 transition-all flex items-center justify-center shadow-lg {}",
                    if is_selected() {
                        "bg-yellow-500 border-yellow-500"
                    } else {
                        "bg-[#1a1a24] border-white/30 hover:border-yellow-500/50"
                    }
                )>
                    {move || is_selected().then(|| view! {
                        <svg class="w-3 h-3 text-black" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                            <path stroke-linecap="round" stroke-linejoin="round" stroke-width="3" d="M5 13l4 4L19 7" />
                        </svg>
                    })}
                </div>
            </div>
            
            <div
                class=move || {
                    let show_above = check_show_above();
                    let show_below = check_show_below();
                    let selected = is_selected();
                    format!(
                        "transition-all duration-150 {} relative {} {}",
                        if is_in_progress { "cursor-progress" } else { "cursor-grab active:cursor-grabbing" },
                        if is_dragging.get() {
                            "opacity-25 scale-[0.98] z-50".to_string()
                        } else if show_above || show_below {
                            "ring-2 ring-blue-500/50 rounded-lg".to_string()
                        } else {
                            "hover:translate-y-[-2px] hover:shadow-lg hover:shadow-black/30".to_string()
                        },
                        if selected {
                            "ring-2 ring-yellow-500/50 rounded-lg"
                        } else {
                            ""
                        }
                    )
                }
                draggable="true"
                on:dragstart=on_drag_start
                on:dragend=on_drag_end
                on:dragover=on_task_drag_over
                on:dragleave=on_task_drag_leave
                on:click=handle_click
                on:contextmenu=on_context_menu
            >
                <div node_ref=card_ref class="relative">
                // 3-dot menu button (appears on hover)
                <button
                    data-testid="task-card-menu"
                    class=move || card_menu_class(compact.get())
                    on:click=on_menu_button_click
                    title="Task options"
                    aria-label="Task options"
                >
                    <svg class="w-4 h-4 text-white/60" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 5v.01M12 12v.01M12 19v.01M12 6a1 1 0 110-2 1 1 0 010 2zm0 7a1 1 0 110-2 1 1 0 010 2zm0 7a1 1 0 110-2 1 1 0 010 2z" />
                    </svg>
                </button>
                <TaskCard task=task.clone() activity=live_activity run=live_run compact=compact />

                </div>
                // Action tabs below the card. They share the draggable element, so
                // hover and drag styling move with the card; the drag ghost excludes them.
                <div class="relative flex flex-wrap justify-end gap-1.5 px-2 pb-1.5 -mt-1 empty:hidden">
                // "Run now" for queued tasks: promote this exact card out of
                // the queue without dragging it or opening the card's menu.
                {
                    let run_now_pending = RwSignal::new(false);
                    // Copied out before the closure: `move` would otherwise take
                    // `task`, and the card's later uses of it would not compile.
                    let run_now_id = task.id.to_string();
                    let run_now_title = task.title.clone();
                    (column_status == TaskStatus::Queue).then(move || {
                        // One request at a time: a repeated click before the
                        // first promotion lands would be refused as stale by
                        // the backend anyway, but not sent here at all is
                        // cleaner.
                        let pending = run_now_pending;
                        let task_id = run_now_id;
                        let task_title = run_now_title;
                        view! {
                            <div class="contents">
                                <button
                                    data-testid="task-card-run-now"
                                    disabled=move || pending.get()
                                    aria-busy=move || if pending.get() { "true" } else { "false" }
                                    class="px-2 py-0.5 text-[10px] rounded bg-blue-500/10 text-blue-300 hover:bg-blue-500/20 transition-colors disabled:opacity-50"
                                    on:click=move |e: web_sys::MouseEvent| {
                                        e.stop_propagation();
                                        if pending.get_untracked() {
                                            return;
                                        }
                                        pending.set(true);
                                        let task_id = task_id.clone();
                                        let task_title = task_title.clone();
                                        spawn_local(async move {
                                            match run_queued_task(task_id, TaskStatus::Queue).await {
                                                Ok(RunNowOutcome::Promoted(task)) => {
                                                    toast::success(promoted_message(&task.title));
                                                }
                                                // Nothing was changed; the task is
                                                // wherever the fresh read puts it.
                                                Ok(RunNowOutcome::NotQueued(current)) => {
                                                    toast::info(format!(
                                                        "'{}' is not in the queue; it is in {}",
                                                        task_title,
                                                        column_title(&current.status)
                                                    ));
                                                }
                                                Ok(RunNowOutcome::Missing) => {
                                                    toast::error("This task no longer exists".to_string())
                                                }
                                                Err(e) => toast::error(format!("Could not run the task: {e}")),
                                            }
                                            refresh_tasks.try_run(());
                                            pending.try_set(false);
                                        });
                                    }
                                    title="Run this queued task now, instead of waiting for the queue's order"
                                >
                                    {move || if pending.get() { "Running…" } else { "Run now" }}
                                </button>
                            </div>
                        }
                    })
                }
                // "Diff" button for review/done statuses
                {
                    let show_diff = matches!(
                        column_status,
                        TaskStatus::AiReview | TaskStatus::HumanReview | TaskStatus::Done | TaskStatus::PrCreated
                    );
                    let in_review = column_status == TaskStatus::HumanReview;
                    show_diff.then(|| {
                        let task_id = task.id.to_string();
                        let task_title = task.title.clone();
                        view! {
                            <div class="contents">
                                <button
                                    class="px-2 py-0.5 text-[10px] rounded bg-white/[0.06] text-white/50 hover:bg-white/10 hover:text-white/80 transition-colors"
                                    on:click=move |e: web_sys::MouseEvent| {
                                        e.stop_propagation();
                                        let task_id = task_id.clone();
                                        let task_title = task_title.clone();
                                        spawn_local(async move {
                                            diff_title.set(format!("Diff: {}", task_title));
                                            // In Human Review the approval covers the branch commit, so show that commit and
                                            // say which edits in the checkout are not part of it.
                                            if in_review {
                                                match crate::services::human_review_service::get_task_review_changes(task_id.clone()).await {
                                                    Ok(Some(review)) => {
                                                        let short: String = review.tip.chars().take(12).collect();
                                                        let notice = crate::components::task_drawer::pending_summary(&review.pending_patch, &review.pending_stat)
                                                            .map(|n| format!(" \u{2014} {n}"))
                                                            .unwrap_or_default();
                                                        diff_title.set(format!("Diff: {} (commit {}){}", task_title, short, notice));
                                                        diff_content.set(review.patch);
                                                        diff_stat_content.set(review.stat);
                                                        show_diff_modal.set(true);
                                                        return;
                                                    }
                                                    Ok(None) => {}
                                                    Err(e) => {
                                                        toast::error(format!("Failed to load diff: {}", e));
                                                        return;
                                                    }
                                                }
                                            }
                                            // Fetch diff and stat in parallel
                                            let diff_fut = get_task_diff(task_id.clone());
                                            let stat_fut = get_task_diff_stat(task_id);
                                            let (diff_result, stat_result) = futures::join!(diff_fut, stat_fut);
                                            match diff_result {
                                                Ok(diff) => diff_content.set(diff),
                                                Err(e) => {
                                                    toast::error(format!("Failed to load diff: {}", e));
                                                    return;
                                                }
                                            }
                                            match stat_result {
                                                Ok(stat) => diff_stat_content.set(stat),
                                                Err(_) => diff_stat_content.set(String::new()),
                                            }
                                            show_diff_modal.set(true);
                                        });
                                    }
                                    title="View diff"
                                >
                                    "Diff"
                                </button>
                            </div>
                        }
                    })
                }
                // Visible PR review action for tasks that already have a PR.
                {
                    let card_task = task.clone();
                    let task_for_pr_review = task_for_pr_review.clone();
                    // Whether SlashIt can say this task's project takes no pull
                    // request at all, so there is none to find and link. Asked
                    // only for approved changes still waiting in Human Review.
                    let pr_unavailable = RwSignal::new(false);
                    if awaiting_delivery(&card_task) {
                        let id = card_task.id.to_string();
                        spawn_local(async move {
                            if let Ok(crate::services::human_review_service::PrAvailability::Unavailable { .. }) =
                                crate::services::human_review_service::get_pr_availability(id).await
                            {
                                pr_unavailable.try_set(true);
                            }
                        });
                    }
                    move || {
                    let task = card_task.clone();
                    let has_pr = has_linked_pr(&task);
                    let can_sync_pr = offers_pr_sync(&task, pr_unavailable.get());

                    (has_pr || can_sync_pr).then(|| {
                        let task_for_pr_review = task_for_pr_review.clone();
                        let task_for_sync_pr = task.clone();
                        view! {
                            <div class="contents">
                                {can_sync_pr.then(|| {
                                    let task_for_sync_pr = task_for_sync_pr.clone();
                                    view! {
                                        <button
                                            data-testid="task-card-sync-pr"
                                            class="px-2 py-0.5 text-[10px] rounded bg-green-500/10 text-green-300 hover:bg-green-500/20 transition-colors"
                                            on:click=move |e: web_sys::MouseEvent| {
                                                e.stop_propagation();
                                                let task_id = task_for_sync_pr.id.to_string();
                                                let branch_label = task_for_sync_pr.branch_name.clone()
                                                    .unwrap_or_else(|| "no branch".to_string());
                                                let issue_labels: Vec<String> = task_for_sync_pr.external_refs.iter()
                                                    .filter_map(|r| match r {
                                                        crate::models::ExternalRef::GithubIssue { number, .. } => Some(format!("#{}", number)),
                                                        _ => None,
                                                    })
                                                    .collect();
                                                let issue_label = if issue_labels.is_empty() {
                                                    "no linked issue".to_string()
                                                } else {
                                                    issue_labels.join(", ")
                                                };
                                                toast::info(format!("Checking PR for branch `{}` / issue {}", branch_label, issue_label));
                                                let task_for_modal = task_for_sync_pr.clone();
                                                spawn_local(async move {
                                                    match find_pr_candidates(task_id.clone()).await {
                                                        Ok(candidates) if candidates.is_empty() => {
                                                            toast::info(format!(
                                                                "No PR candidates found for branch `{}` / issue {}",
                                                                branch_label,
                                                                issue_label
                                                            ));
                                                        }
                                                        Ok(candidates) if candidates.len() == 1 => {
                                                            let candidate = candidates[0].clone();
                                                            match link_existing_pr(task_id, candidate.url.clone()).await {
                                                                Ok(Some(updated)) => {
                                                                    on_pr_created.run(updated);
                                                                    toast::success(format!("Linked PR: {}", candidate.url));
                                                                }
                                                                Ok(None) => toast::error("Task not found while linking PR".to_string()),
                                                                Err(e) => toast::error(format!("Failed to link PR: {}", e)),
                                                            }
                                                        }
                                                        Ok(candidates) => {
                                                            pr_candidate_task.set(Some(task_for_modal));
                                                            pr_candidates.set(candidates);
                                                            show_pr_candidates_modal.set(true);
                                                        }
                                                        Err(e) => toast::error(format!("Failed to find PR candidates: {}", e)),
                                                    }
                                                });
                                            }
                                            title="Find and link an existing pull request for this branch"
                                        >
                                            "Sync PR"
                                        </button>
                                    }
                                })}
                                {has_pr.then(|| {
                                    let task_for_refresh = task_for_pr_review.clone();
                                    let pr_board = crate::components::pr_status::PrStatusBoard::get();
                                    view! {
                                        <button
                                            class="px-2 py-0.5 text-[10px] rounded bg-cyan-500/10 text-cyan-300 hover:bg-cyan-500/20 transition-colors"
                                            on:click=move |e: web_sys::MouseEvent| {
                                                e.stop_propagation();
                                                let task_id = task_for_refresh.id.to_string();
                                                // Like the drawer's Refresh: the backend acts on the
                                                // answer as its poll would, and the task list is read
                                                // again for anything that did.
                                                spawn_local(async move {
                                                    let refreshed = crate::components::pr_status::refresh_task_prs(pr_board, task_id).await;
                                                    match refreshed.as_deref().map_err(String::clone).and_then(crate::components::pr_status::refresh_outcome) {
                                                        Ok(said) => toast::info(said.to_string()),
                                                        Err(e) => toast::error(format!("Failed to refresh PR: {}", e)),
                                                    }
                                                    refresh_tasks.try_run(());
                                                });
                                            }
                                            data-testid="task-card-pr-refresh"
                                            title="Refresh PR state from GitHub"
                                        >
                                            "Refresh"
                                        </button>
                                        <button
                                            class="px-2 py-0.5 text-[10px] rounded bg-yellow-500/10 text-yellow-300 hover:bg-yellow-500/20 transition-colors"
                                            on:click=move |e: web_sys::MouseEvent| {
                                                e.stop_propagation();
                                                on_analyze_pr_comments.run(task_for_pr_review.clone());
                                            }
                                            title="Analyze PR comments before applying fixes"
                                        >
                                            "Review PR"
                                        </button>
                                    }
                                })}
                            </div>
                        }
                    })
                    }
                }
                </div>
            </div>

            // Drop indicator below task (shows when hovering on lower half)
            <div
                class=move || {
                    let show = if let Some((status, target_id)) = drag_over_position.get() {
                        if status != column_status_below_2 {
                            false
                        } else if is_lower_half.get() {
                            target_id == next_task_id.get()
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    format!(
                        "h-1.5 rounded-full mt-1.5 transition-all duration-150 {}",
                        if show {
                            "bg-gradient-to-r from-blue-500 via-purple-500 to-blue-500 opacity-100 scale-y-100 shadow-lg shadow-blue-500/50"
                        } else {
                            "bg-transparent opacity-0 scale-y-0"
                        }
                    )
                }
            ></div>
        </div>
    }
}

/// Takes the activity the backend recorded for an accepted move. The Recent Done
/// window reads the latest move into Done from it, so a local copy that kept the
/// old activity would hide a Task just moved into Done.
fn adopt_move_activity(local: &mut Task, moved: &Task) {
    local.activity = moved.activity.clone();
}

#[cfg(test)]
mod tests {
    use super::approved_after_decision_change;
    use super::adopt_move_activity;
    use super::comment_copy_text;
    use crate::models::task::{PrCommentKind, PrReviewComment};
    use super::{delivered_reply_fix, reply_offered, test_evidence_text, DeliveryCheck, FixState};
    use super::{ReconciledPrReview, VerifiedFix};
    use super::{drop_target_position, is_stateful_key, review_item_at, review_item_keys, review_item_position, shows_test_evidence};
    use crate::components::done_window;
    use crate::components::task_sort::{compare_tasks, SortDirection, SortField, TaskSort};
    use super::{next_in_column, COLUMNS};
    use crate::models::task::{
        FixEffect, FixTestEvidence, PrReviewItem, PrReviewPlan, TestEvidenceSource, TestEvidenceStatus,
    };
    use super::{awaiting_delivery, offers_pr_sync};
    use super::PrReviewDialog;
    use crate::models::{HumanReviewDecision, HumanReviewEntry, Task, TaskStatus};
    use crate::services::PR_REVIEW_AUTO_PUSH_DEFAULT;
    use leptos::prelude::{GetUntracked, RwSignal, Set};
    use leptos::reactive::owner::Owner;
    use uuid::Uuid;

    /// The Board folds AI Review and Error into In Progress: six columns that
    /// together hold every status exactly once.
    #[test]
    fn the_board_groups_cover_every_status_once_in_six_columns() {
        use super::BOARD_GROUPS;
        assert_eq!(BOARD_GROUPS.len(), 6);
        let mut seen: Vec<TaskStatus> = BOARD_GROUPS
            .iter()
            .flat_map(|g| g.members.iter().map(|&i| COLUMNS[i].status.clone()))
            .collect();
        assert_eq!(seen.len(), COLUMNS.len());
        seen.sort_by_key(|s| s.clone() as i32);
        seen.dedup();
        assert_eq!(seen.len(), COLUMNS.len());
        let progress = BOARD_GROUPS.iter().find(|g| COLUMNS[g.shell].status == TaskStatus::InProgress).unwrap();
        let members: Vec<TaskStatus> = progress.members.iter().map(|&i| COLUMNS[i].status.clone()).collect();
        assert_eq!(members, vec![TaskStatus::InProgress, TaskStatus::AiReview, TaskStatus::Error]);
    }

    /// The List orders rows by board column, so a status sorts before every status
    /// to its right and the board's eight statuses all have distinct places.
    #[test]
    fn the_list_orders_statuses_as_the_board_lays_out_its_columns() {
        use super::column_order;
        assert!(column_order(&TaskStatus::Backlog) < column_order(&TaskStatus::Queue));
        assert!(column_order(&TaskStatus::HumanReview) < column_order(&TaskStatus::PrCreated));
        assert!(column_order(&TaskStatus::PrCreated) < column_order(&TaskStatus::Done));
        let places: std::collections::HashSet<usize> = [
            TaskStatus::Backlog, TaskStatus::Error, TaskStatus::Queue, TaskStatus::InProgress,
            TaskStatus::AiReview, TaskStatus::HumanReview, TaskStatus::PrCreated, TaskStatus::Done,
        ]
        .iter()
        .map(column_order)
        .collect();
        assert_eq!(places.len(), 8);
    }

    #[test]
    fn comment_copy_text_keeps_identity_and_original_body() {
        let comment = PrReviewComment {
            id: Some(7),
            kind: PrCommentKind::Inline,
            author: "reviewer".to_string(),
            author_association: Some("NONE".to_string()),
            body: "Please rename `foo`.\n\nThanks".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(42),
            url: Some("https://github.com/o/r/pull/1#discussion_r7".to_string()),
            created_at: None,
            updated_at: None,
        };
        assert_eq!(
            comment_copy_text(&comment),
            "[inline] reviewer - src/lib.rs:42\nhttps://github.com/o/r/pull/1#discussion_r7\n\nPlease rename `foo`.\n\nThanks"
        );
    }

    /// A keyboard activation of the card menu button reports no pointer
    /// position (Chromium and Firefox send (0, 0); WebKitGTK sends synthetic
    /// values). The menu must open at the button, not at the viewport corner.
    #[test]
    fn a_keyboard_opened_card_menu_sits_at_its_button_whatever_the_event_reports() {
        let button = (612.0, 88.5);
        assert_eq!(super::menu_anchor(0, (0, 0), button), (612, 88));
        assert_eq!(super::menu_anchor(0, (430, 215), button), (612, 88));
        // A mouse click keeps the pointer placement.
        assert_eq!(super::menu_anchor(1, (640, 301), button), (640, 301));
    }

    /// The compact card menu ends inside the card, clear of the action tabs.
    /// Rendered in Chromium on a 38px compact card: `top-2 p-1.5` gave a 30px
    /// button ending at the card's bottom edge, inside the tabs; `top-1.5 p-1`
    /// gives a 26px button ending above them. The detailed menu is unchanged.
    #[test]
    fn the_compact_card_menu_ends_above_the_action_tabs() {
        let compact: Vec<&str> = super::card_menu_class(true).split_whitespace().collect();
        assert!(compact.contains(&"top-1.5") && compact.contains(&"p-1"));
        assert!(!compact.contains(&"top-2") && !compact.contains(&"p-1.5"));
        assert!(super::card_menu_class(false).starts_with("absolute top-2 right-2 p-1.5 "));
    }

    /// The dialog's state, created the way the board creates it.
    fn dialog(owner: &Owner) -> PrReviewDialog {
        owner.with(|| PrReviewDialog {
            show: RwSignal::new(false),
            task: RwSignal::new(None),
            plan: RwSignal::new(None),
            recorded: RwSignal::new(Vec::new()),
            loading: RwSignal::new(false),
            error: RwSignal::new(None),
            last_apply: RwSignal::new(None),
            auto_push: RwSignal::new(PR_REVIEW_AUTO_PUSH_DEFAULT),
            auto_push_ready: RwSignal::new(false),
            selected_replies: RwSignal::new(Vec::new()),
            applying: RwSignal::new(false),
            reattaching: RwSignal::new(false),
            unverified_apply: RwSignal::new(None),
            generation: RwSignal::new(0),
            stage_refresh: RwSignal::new(0),
            delivery_read: RwSignal::new(0),
            delivery_check: RwSignal::new(DeliveryCheck::Reading),
            publication_history: RwSignal::new(None),
            auto_push_held: RwSignal::new(false),
        })
    }

    /// Closing does not end an Apply, so the next opening, of this Task or
    /// another, must not inherit its busy state.
    #[test]
    fn an_opening_does_not_inherit_another_openings_apply() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        dialog.open(task_with_plan_for_pr(1, 101), Default::default());
        dialog.applying.set(true);
        dialog.show.set(false);
        dialog.open(task_with_plan_for_pr(2, 202), Default::default());
        assert!(!dialog.applying.get_untracked());
    }

    /// A lookup that gave up is not shown as a running Apply, keeps editing
    /// locked and does not carry into another opening.
    #[test]
    fn a_lost_apply_lookup_is_said_and_locks_editing() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        dialog.open(task_with_plan_for_pr(1, 101), Default::default());
        dialog.applying.set(true);
        let watched = Some(Uuid::nil());

        dialog.lose_apply_lookup(dialog.opening().expect("shown"), watched, "offline".to_string());

        assert!(!dialog.applying.get_untracked());
        assert!(dialog.reattaching.get_untracked());
        let lost = dialog.unverified_apply.get_untracked().expect("said");
        assert_eq!(lost.watched, watched);
        assert!(lost.message().starts_with("Disconnected from the running Apply"));
        assert!(lost.message().ends_with("offline"));
        dialog.open(task_with_plan_for_pr(2, 202), Default::default());
        assert!(dialog.unverified_apply.get_untracked().is_none());
    }

    fn finished_apply(plan: &PrReviewPlan, outcome: &str) -> super::PrApplyOperation {
        let mut saved = plan.clone();
        saved.raw_plan = "saved by the Apply".to_string();
        serde_json::from_value(serde_json::json!({
            "attempt_id": "00000000-0000-0000-0000-000000000001",
            "dry_run": false,
            "pr_url": plan.pr_url,
            "generated_at": plan.generated_at,
            "current": null,
            "total": null,
            "items": {},
            "outcome": outcome,
            "error": "why",
            "result": {
                "applied_at": "2026-01-02T00:00:00Z",
                "agent_summary": "",
                "fixed_ids": [],
                "skipped_ids": []
            },
            "plan": saved
        }))
        .unwrap()
    }

    #[test]
    fn a_finished_apply_is_adopted_with_its_failure() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        dialog.open(task_with_cached_plan(1), Default::default());
        let plan = dialog.plan.get_untracked().expect("a plan");

        dialog.adopt_finished_apply(
            dialog.opening().expect("shown"),
            false,
            finished_apply(&plan, "cancelled"),
        );

        assert_eq!(dialog.plan.get_untracked().expect("a plan").raw_plan, "saved by the Apply");
        assert!(dialog.last_apply.get_untracked().is_some());
        assert_eq!(dialog.error.get_untracked().as_deref(), Some("Apply was cancelled: why"));
    }

    /// Reopening shows the stored record of the finished Apply, which gets its
    /// outcome from the operation. A later record is not replaced.
    #[test]
    fn a_reopened_apply_gives_its_outcome_to_its_own_stored_record() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        for (stored_at, adopted) in [("2026-01-02T00:00:00Z", true), ("2026-01-03T00:00:00Z", false)] {
            let mut task = task_with_cached_plan(1);
            let plan = task.pr_review_plan.as_mut().expect("a plan");
            let mut stored = answer(None);
            stored.applied_at = stored_at.parse().unwrap();
            stored.outcome_error = None;
            plan.last_apply = Some(stored.clone());
            let op = finished_apply(plan, "completed");
            dialog.open(task, Default::default());

            dialog.adopt_finished_apply(dialog.opening().expect("shown"), false, op);

            let shown = dialog.last_apply.get_untracked().expect("a record");
            if adopted {
                assert_eq!(shown.outcome, Some(super::PrApplyOutcome::Completed));
                assert_eq!(shown.outcome_error.as_deref(), Some("why"));
            } else {
                assert_eq!(shown, stored);
            }
        }
    }

    /// Neither a newer analysis nor another pull request's plan is replaced by
    /// an earlier Apply, and its old failure is not shown again.
    #[test]
    fn a_superseded_apply_changes_nothing() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task = task_with_cached_plan(1);
        let old = task.pr_review_plan.clone().expect("a plan");
        let mut reanalyzed = task.clone();
        reanalyzed.pr_review_plan.as_mut().unwrap().generated_at += chrono::Duration::seconds(1);

        for task in [reanalyzed, task_with_plan_for_pr(1, 202)] {
            dialog.open(task, Default::default());
            let shown = dialog.plan.get_untracked();
            dialog.adopt_finished_apply(
                dialog.opening().expect("shown"),
                false,
                finished_apply(&old, "failed"),
            );
            assert_eq!(dialog.plan.get_untracked(), shown);
            assert!(dialog.last_apply.get_untracked().is_none());
            assert!(dialog.error.get_untracked().is_none());
        }
    }

    fn answer(outcome: Option<&str>) -> crate::models::task::PrReviewApplyResult {
        serde_json::from_value(serde_json::json!({
            "applied_at": "2026-01-02T00:00:00Z",
            "agent_summary": "",
            "fixed_ids": [1],
            "skipped_ids": [],
            "outcome": outcome,
            "outcome_error": "why"
        }))
        .unwrap()
    }

    #[test]
    fn only_a_completed_apply_is_announced_as_applied() {
        // A completed run carries a reason only when its requested push was held.
        assert_eq!(
            super::apply_announcement(&answer(Some("completed"))),
            Ok("Applied. why ".to_string())
        );
        let mut clean = answer(Some("completed"));
        clean.outcome_error = None;
        assert_eq!(super::apply_announcement(&clean), Ok("Applied. ".to_string()));
        for (outcome, said) in [
            ("cancelled", "Apply was cancelled: why"),
            ("partial", "Apply only partly completed: why"),
            ("failed", "Failed to apply PR fixes: why"),
            ("unknown", "Apply outcome is unknown: why"),
        ] {
            assert_eq!(super::apply_announcement(&answer(Some(outcome))), Err(said.to_string()));
        }
        assert_eq!(
            super::apply_announcement(&answer(None)),
            Err(super::APPLY_OUTCOME_UNVERIFIED.to_string())
        );
    }

    #[test]
    fn only_the_followed_attempt_may_report_its_end() {
        let (mine, later) = (super::Uuid::from_u128(1), super::Uuid::from_u128(2));
        assert!(!super::lost_watched_attempt(None, Some(later)));
        assert!(!super::lost_watched_attempt(Some(mine), Some(mine)));
        assert!(super::lost_watched_attempt(Some(mine), Some(later)));
        assert!(super::lost_watched_attempt(Some(mine), None));
    }

    /// A failed attestation shows its error and reads the reply stages again
    /// when it is still the opening shown. This covers a save that published but
    /// was not confirmed durable, which the backend reports as an error. A
    /// failure of an earlier opening changes nothing.
    #[test]
    fn a_failed_attestation_refreshes_stages_only_for_the_opening_shown() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        dialog.open(task_with_plan_for_pr(1, 101), crate::models::PrReviewDefaults::default());
        let opening_a = dialog.opening().expect("A is shown");
        let attest_error = owner.with(|| RwSignal::new(None::<String>));

        dialog.attestation_failed(opening_a, attest_error, "not confirmed durable".to_string());
        assert_eq!(attest_error.get_untracked().as_deref(), Some("not confirmed durable"));
        assert_eq!(dialog.stage_refresh.get_untracked(), 1);

        dialog.open(task_with_plan_for_pr(2, 202), crate::models::PrReviewDefaults::default());
        attest_error.set(None);
        dialog.attestation_failed(opening_a, attest_error, "late failure".to_string());
        assert_eq!(attest_error.get_untracked(), None, "A's failure must not reach B");
        assert_eq!(dialog.stage_refresh.get_untracked(), 1, "B's stages are not refreshed by A");
    }

    /// A Task whose cached plan is for the pull request numbered `pr_number`.
    fn task_with_plan_for_pr(id: u128, pr_number: u32) -> Task {
        let mut task = task_with_cached_plan(id);
        if let Some(plan) = task.pr_review_plan.as_mut() {
            plan.pr_url = format!("https://github.com/BarraDev/slashit/pull/{pr_number}");
        }
        task
    }

    /// A Sync, apply or analysis of Task A is still in flight when Task B is
    /// opened. A's results arrive afterwards, in the order the test chooses.
    #[test]
    fn a_result_for_task_a_does_not_replace_task_b_after_b_is_opened() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = task_with_plan_for_pr(1, 101);
        let task_b = task_with_plan_for_pr(2, 202);
        assert!(!dialog.open(task_a.clone(), Default::default()), "A has a cached plan");
        let opening_a = dialog.opening().expect("A is shown");
        dialog.show.set(false);

        assert!(!dialog.open(task_b.clone(), Default::default()), "B has a cached plan");
        let opening_b = dialog.opening().expect("B is shown");
        dialog
            .selected_replies
            .set(vec![(7, "Fixed it.".to_string(), false)]);

        // A's refresh completes now.
        let a_plan = task_a.pr_review_plan.clone().expect("A has a plan");
        assert!(
            !dialog.adopt_plan(opening_a, a_plan),
            "A's result must not be adopted into B's modal"
        );
        assert!(
            !dialog.release_selected_replies(opening_a),
            "A's Sync must not clear B's selection"
        );

        let shown = dialog.plan.get_untracked().expect("B's plan is still shown");
        assert_eq!(shown.pr_url, "https://github.com/BarraDev/slashit/pull/202");
        assert_eq!(dialog.recorded.get_untracked(), shown.approved_fix_ids());
        assert_eq!(
            dialog.selected_replies.get_untracked(),
            vec![(7, "Fixed it.".to_string(), false)],
            "B keeps its own selection"
        );
        assert_eq!(dialog.opening(), Some(opening_b));
        assert!(dialog.shows(opening_b) && !dialog.shows(opening_a));
    }

    /// The same opening still shown: the result is adopted. Without this the
    /// refusal above could be a dialog that never adopts anything.
    #[test]
    fn a_result_for_the_task_still_shown_is_adopted() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = task_with_plan_for_pr(1, 101);
        assert!(!dialog.open(task_a.clone(), Default::default()));
        let opening_a = dialog.opening().expect("A is shown");

        let refreshed = task_with_plan_for_pr(1, 303).pr_review_plan.expect("a plan");
        assert!(dialog.adopt_plan(opening_a, refreshed));
        assert_eq!(
            dialog.plan.get_untracked().map(|p| p.pr_url),
            Some("https://github.com/BarraDev/slashit/pull/303".to_string())
        );
        assert!(dialog.release_selected_replies(opening_a));
    }

    /// Reopening the same Task is a new opening: a result that began at the
    /// earlier opening no longer lands, even though the Task is the same.
    #[test]
    fn a_result_from_an_earlier_opening_of_the_same_task_is_refused() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = task_with_plan_for_pr(1, 101);
        assert!(!dialog.open(task_a.clone(), Default::default()));
        let first = dialog.opening().expect("shown");
        dialog.show.set(false);
        assert!(!dialog.open(task_a.clone(), Default::default()));
        assert!(!dialog.shows(first));
        let stale = task_with_plan_for_pr(1, 999).pr_review_plan.expect("a plan");
        assert!(!dialog.adopt_plan(first, stale));
    }

    /// A result for a Task after the dialog was closed and nothing else opened is
    /// still that Task's: it is adopted, so a closed dialog reopens with it.
    #[test]
    fn a_result_while_the_dialog_is_closed_still_belongs_to_the_same_opening() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = task_with_plan_for_pr(1, 101);
        assert!(!dialog.open(task_a.clone(), Default::default()));
        let opening_a = dialog.opening().expect("shown");
        dialog.show.set(false);
        let refreshed = task_with_plan_for_pr(1, 404).pr_review_plan.expect("a plan");
        assert!(dialog.adopt_plan(opening_a, refreshed));
    }

    /// A Task with no opening shown has no operation to scope to.
    #[test]
    fn no_opening_exists_before_any_task_is_shown() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert_eq!(dialog.opening(), None);
    }

    /// A result that finishes after the board holding the dialog was disposed
    /// (a project switch) must neither panic nor change anything.
    #[test]
    fn a_disposed_dialog_shows_nothing_and_does_not_panic() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert!(!dialog.open(task_with_cached_plan(1), Default::default()));
        let opening = dialog.opening().expect("shown before disposal");
        drop(owner);
        assert_eq!(dialog.opening(), None);
        assert!(!dialog.shows(opening));
        assert!(!dialog.release_selected_replies(opening));
    }

    /// A Task whose PR-review plan is cached, so opening it does not analyze.
    fn task_with_cached_plan(id: u128) -> Task {
        let mut task = column_task(id, "cached");
        task.pr_review_plan = Some(
            serde_json::from_value(serde_json::json!({
                "generated_at": "2026-01-01T00:00:00Z",
                "pr_url": "https://github.com/BarraDev/slashit/pull/1",
                "review_decision": null,
                "comments": [],
                "items": [{
                    "comment_id": 7, "summary": "s", "decision": "fix",
                    "reasoning": "r", "proposed_change": "p"
                }],
                "raw_plan": ""
            }))
            .unwrap(),
        );
        task
    }

    #[test]
    fn auto_push_enabled_for_one_task_is_not_inherited_by_the_next_dialog_opening() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = column_task(1, "a");
        let task_b = column_task(2, "b");

        assert!(
            dialog.open(task_a.clone(), Default::default()),
            "no cached plan, so task A is analyzed"
        );
        assert!(
            !dialog.auto_push.get_untracked(),
            "task A opens with Auto-push off"
        );
        dialog.auto_push.set(true);
        dialog.show.set(false);

        assert!(dialog.open(task_b, Default::default()), "task B is analyzed");
        assert!(
            !dialog.auto_push.get_untracked(),
            "task B opens with Auto-push off"
        );

        dialog.auto_push.set(true);
        dialog.show.set(false);
        assert!(dialog.open(task_a, Default::default()), "reopening task A is analyzed");
        assert!(
            !dialog.auto_push.get_untracked(),
            "reopening task A opens with Auto-push off"
        );
    }

    /// The dialog's Auto-push toggle starts from the Project's saved default,
    /// and a later opening with the default off clears it again.
    #[test]
    fn the_dialog_initial_auto_push_reads_the_project_default() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let on = crate::models::PrReviewDefaults { auto_push: true };

        assert!(dialog.open(column_task(1, "a"), on));
        assert!(dialog.auto_push.get_untracked(), "the Project turned Auto-push on");
        assert!(
            !dialog.auto_push_ready.get_untracked(),
            "a cached default cannot authorize Apply before the fresh read"
        );
        let opening = dialog.opening().expect("the dialog shows task a");
        assert!(dialog.adopt_saved_auto_push(opening, on, Some(Default::default())));
        assert!(
            !dialog.auto_push.get_untracked(),
            "the fresh Project default replaces the stale cached value"
        );
        assert!(dialog.auto_push_ready.get_untracked());
        assert!(dialog.can_apply());
        dialog.show.set(false);

        assert!(dialog.open(column_task(2, "b"), Default::default()));
        assert!(!dialog.auto_push.get_untracked(), "a Project with the default off opens it off");
        assert!(
            !dialog.auto_push_ready.get_untracked(),
            "each opening waits for its own Project read"
        );
    }

    #[test]
    fn apply_waits_until_the_fresh_project_default_read_settles() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let cached_on = crate::models::PrReviewDefaults { auto_push: true };

        assert!(dialog.open(column_task(1, "a"), cached_on));
        let opening = dialog.opening().expect("the dialog shows task a");
        assert!(!dialog.can_apply(), "cached on cannot authorize Apply");

        assert!(dialog.adopt_saved_auto_push(opening, cached_on, Some(Default::default())));
        assert!(!dialog.auto_push.get_untracked());
        assert!(dialog.can_apply(), "the fresh off value has settled");
    }

    #[test]
    fn a_project_default_read_from_an_earlier_dialog_opening_is_ignored() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let on = crate::models::PrReviewDefaults { auto_push: true };
        let off = crate::models::PrReviewDefaults::default();

        assert!(dialog.open(column_task(1, "a"), on));
        let opening_a = dialog.opening().expect("the dialog shows task a");
        assert!(dialog.open(column_task(2, "b"), off));
        let opening_b = dialog.opening().expect("the dialog shows task b");

        assert!(!dialog.adopt_saved_auto_push(opening_a, on, Some(on)));
        assert!(!dialog.auto_push.get_untracked());
        assert!(!dialog.can_apply());
        assert!(dialog.adopt_saved_auto_push(opening_b, off, Some(off)));
        assert!(dialog.can_apply());
    }

    /// A failed Project read must not leave Auto-push on just because the
    /// cached default was on; a successful read still applies the saved value,
    /// and a toggle the person already changed is left alone.
    #[test]
    fn a_failed_project_read_turns_a_cached_auto_push_default_off() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let on = crate::models::PrReviewDefaults { auto_push: true };

        assert!(dialog.open(column_task(1, "a"), on));
        let opening = dialog.opening().expect("the dialog shows task a");
        assert!(dialog.adopt_saved_auto_push(opening, on, None));
        assert!(!dialog.auto_push.get_untracked(), "a failed read falls back to off");

        assert!(dialog.open(column_task(2, "b"), on));
        let opening = dialog.opening().expect("the dialog shows task b");
        assert!(dialog.adopt_saved_auto_push(opening, on, Some(on)));
        assert!(dialog.auto_push.get_untracked(), "a saved default of on still applies");

        assert!(dialog.open(column_task(3, "c"), Default::default()));
        let opening = dialog.opening().expect("the dialog shows task c");
        dialog.auto_push.set(true);
        assert!(dialog.adopt_saved_auto_push(opening, Default::default(), None));
        assert!(dialog.auto_push.get_untracked(), "the person's own choice is kept");
        assert!(dialog.auto_push_ready.get_untracked());
    }

    /// A reply selected for Task A must not stay selected, and keep Post enabled,
    /// once Task B's dialog opens.
    #[test]
    fn a_reply_selected_for_one_task_is_not_selected_when_another_task_opens() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let task_a = column_task(1, "a");
        let task_b = column_task(2, "b");

        assert!(dialog.open(task_a, Default::default()), "task A is analyzed");
        dialog
            .selected_replies
            .set(vec![(7, "Fixed it.".to_string(), false)]);
        dialog.show.set(false);

        assert!(dialog.open(task_b, Default::default()), "task B is analyzed");
        assert!(
            dialog.selected_replies.get_untracked().is_empty(),
            "task A's selection must not carry over to task B"
        );
    }

    #[test]
    fn reopening_a_task_with_a_cached_plan_also_starts_with_auto_push_off() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let cached = task_with_cached_plan(3);

        assert!(
            !dialog.open(cached.clone(), Default::default()),
            "a usable cached plan is shown without analysis"
        );
        assert!(dialog.show.get_untracked());
        dialog.auto_push.set(true);
        dialog.show.set(false);

        assert!(!dialog.open(cached, Default::default()));
        assert!(
            !dialog.auto_push.get_untracked(),
            "the cached-plan opening starts with Auto-push off"
        );
    }

    /// The evidence line names who established the result and says whether it
    /// still applies: an attestation is a claim, never presented as a run.
    #[test]
    fn test_evidence_names_its_provenance_and_whether_it_still_applies() {
        let recorded_at = chrono::DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let attested = FixTestEvidence {
            comment_id: 7,
            source: TestEvidenceSource::HumanAttested,
            command: "cargo test -p slashit-ui".into(),
            exit_code: None,
            tested_tree: "tree-a".into(),
            recorded_at,
            attested_by: Some("reviewer".into()),
        };
        let executed = FixTestEvidence {
            source: TestEvidenceSource::Executed,
            attested_by: None,
            exit_code: Some(0),
            ..attested.clone()
        };

        let current = test_evidence_text(TestEvidenceStatus::Current(&attested));
        assert!(current.contains("Human attestation by reviewer (a claim, not a run)"), "{current}");
        assert!(current.contains("`cargo test -p slashit-ui`"), "{current}");
        assert!(current.contains("2026-11-28 10:00 UTC"), "{current}");
        assert!(current.ends_with("current for this fix"), "{current}");

        let run = test_evidence_text(TestEvidenceStatus::Current(&executed));
        assert!(run.starts_with("Executed by SlashIt: `cargo test -p slashit-ui` exit 0"), "{run}");
        assert!(!run.contains("claim"), "{run}");

        let stale = test_evidence_text(TestEvidenceStatus::Invalidated(&attested));
        assert!(stale.contains("no longer applies to this fix"), "{stale}");
        assert!(!stale.contains("current for this fix"), "{stale}");

        assert_eq!(
            test_evidence_text(TestEvidenceStatus::Absent),
            "No test evidence is recorded for this fix."
        );
    }

    /// Stored evidence stays visible when its fix is undone or its item has no
    /// comment identity; only a made fix with a comment identity takes new
    /// attestation.
    #[test]
    fn stored_test_evidence_stays_visible_when_it_no_longer_applies() {
        let mut undone = review_item(7, "fix", true);
        undone.fix_test_evidence = Some(attested_evidence(7, "tree-a"));
        assert!(shows_test_evidence(&undone));
        assert!(undone.test_attestation_target().is_none());
        assert!(matches!(undone.test_evidence_status(), TestEvidenceStatus::Invalidated(_)));

        let mut no_comment: PrReviewItem = serde_json::from_value(serde_json::json!({
            "summary": "s", "decision": "fix", "reasoning": "r",
            "proposed_change": "p", "approved": true, "fix_done": true,
        }))
        .unwrap();
        no_comment.fix_test_evidence = Some(attested_evidence(7, "tree-a"));
        assert!(shows_test_evidence(&no_comment));
        assert!(no_comment.test_attestation_target().is_none());

        let mut fresh = review_item(7, "fix", true);
        fresh.fix_done = true;
        fresh.fix_effect = Some(effect("tree-a"));
        assert!(shows_test_evidence(&fresh), "a made fix offers an attestation");
        assert_eq!(fresh.test_attestation_target(), Some(7));

        let untouched = review_item(7, "fix", true);
        assert!(!shows_test_evidence(&untouched));
    }

    /// An attestation is offered only for a Fix that is made and has a recorded
    /// effect. A Skip or Question, or a made fix with no effect, offers none,
    /// though any evidence already stored stays visible.
    #[test]
    fn attestation_needs_a_fix_decision_a_made_fix_and_a_recorded_effect() {
        let mut skipped = review_item(7, "skip", false);
        skipped.fix_done = true;
        skipped.fix_effect = Some(effect("tree-a"));
        assert_eq!(skipped.test_attestation_target(), None);

        let mut question = review_item(7, "question", false);
        question.fix_done = true;
        question.fix_effect = Some(effect("tree-a"));
        assert_eq!(question.test_attestation_target(), None);

        let mut no_effect = review_item(7, "fix", true);
        no_effect.fix_done = true;
        assert_eq!(no_effect.test_attestation_target(), None);
        no_effect.fix_test_evidence = Some(attested_evidence(7, "tree-a"));
        assert!(shows_test_evidence(&no_effect), "stored evidence stays visible");
    }

    /// Items that share a comment, or have none, get no stateful key, so no
    /// row can act on or attest for another finding. A comment that is unique
    /// keeps its stateful key.
    #[test]
    fn duplicate_or_missing_identities_have_no_stateful_key() {
        let mut first = review_item(7, "fix", true);
        first.fix_done = true;
        first.fix_effect = Some(effect("tree-a"));
        let duplicate = review_item(7, "fix", true);
        let keys = review_item_keys(&[first.clone(), duplicate]);
        assert_eq!(keys, vec!["ambiguous-0", "ambiguous-1"]);
        assert!(keys.iter().all(|k| !is_stateful_key(k)), "{keys:?}");
        assert!(review_item_position(&[first.clone(), review_item(7, "fix", true)], "comment-7").is_none());

        // Alone, the same comment is stateful again.
        let alone = review_item_keys(&[first]);
        assert_eq!(alone, vec!["comment-7"]);
        assert!(is_stateful_key(&alone[0]));

        let positional: PrReviewItem = serde_json::from_value(serde_json::json!({
            "summary": "s", "decision": "fix", "reasoning": "r",
            "proposed_change": "p", "approved": true,
        }))
        .unwrap();
        let keys = review_item_keys(&[positional]);
        assert_eq!(keys, vec!["unidentified-0"]);
        assert!(!is_stateful_key(&keys[0]));
    }

    /// A row is keyed by its comment, so filtering or reordering the list
    /// never hands its record, or an attestation, to another comment.
    #[test]
    fn review_rows_follow_their_comment_through_filter_and_reorder() {
        let mut first = review_item(7, "fix", true);
        first.fix_done = true;
        let second = review_item(8, "skip", false);
        let positional: PrReviewItem = serde_json::from_value(serde_json::json!({
            "summary": "s", "decision": "question", "reasoning": "r",
            "proposed_change": "p", "approved": false,
        }))
        .unwrap();
        let items = vec![first, second, positional];
        let keys = review_item_keys(&items);
        assert_eq!(keys, vec!["comment-7", "comment-8", "unidentified-2"]);

        // Filtered (comment 7 hidden) and reordered: a comment's key still names
        // its own item at its new position, and a hidden comment has no record.
        let reordered = vec![items[1].clone()];
        assert_eq!(review_item_at(&reordered, "comment-8").and_then(|i| i.comment_id), Some(8));
        assert_eq!(review_item_position(&reordered, "comment-8"), Some(0));
        assert!(review_item_at(&reordered, "comment-7").is_none(), "a hidden item has no row record");
        let swapped = vec![items[1].clone(), items[0].clone()];
        assert_eq!(review_item_position(&swapped, "comment-7"), Some(1));
        assert_eq!(review_item_at(&swapped, "comment-7").map(|i| i.fix_done), Some(true));
    }

    /// A recorded fix effect whose change ends at `tree`.
    fn effect(tree: &str) -> FixEffect {
        FixEffect { before_tree: "tree-0".into(), after_tree: tree.into() }
    }

    /// Attested evidence for a comment, used to exercise the evidence gate.
    fn attested_evidence(comment_id: u64, tree: &str) -> FixTestEvidence {
        FixTestEvidence {
            comment_id,
            source: TestEvidenceSource::HumanAttested,
            command: "cargo test -p slashit-frontend".into(),
            exit_code: None,
            tested_tree: tree.into(),
            recorded_at: chrono::DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            attested_by: Some("reviewer".into()),
        }
    }

    /// A plan item as the backend returns it; lifecycle fields start unset.
    fn review_item(comment_id: u64, decision: &str, approved: bool) -> PrReviewItem {
        serde_json::from_value(serde_json::json!({
            "comment_id": comment_id, "summary": "s", "decision": decision,
            "reasoning": "r", "proposed_change": "p", "approved": approved,
        }))
        .unwrap()
    }

    #[test]
    fn a_reply_is_offered_only_for_an_approved_delivered_fix_with_text() {
        let mut item = review_item(7, "fix", true);
        item.fix_done = true;
        item.fix_commit = Some("a".repeat(40));
        item.fix_effect = Some(effect("tree-a"));
        item.fix_test_evidence = Some(attested_evidence(7, "tree-a"));
        item.pr_reply_text = Some("Renamed the helper.".to_string());
        assert!(delivered_reply_fix(&item));

        let unticked = PrReviewItem { approved: false, ..item.clone() };
        assert!(!delivered_reply_fix(&unticked), "an unticked fix offers no reply");
        let uncommitted = PrReviewItem { fix_uncommitted: true, ..item.clone() };
        assert!(!delivered_reply_fix(&uncommitted), "a fix not yet on the branch offers no reply");
        let undelivered = PrReviewItem { fix_commit: None, ..item.clone() };
        assert!(!delivered_reply_fix(&undelivered));
        let untested = PrReviewItem { fix_test_evidence: None, ..item.clone() };
        assert!(!delivered_reply_fix(&untested), "the backend refuses a reply without tests");
        assert!(untested.reply_refusal().is_some_and(|r| r.contains("No passing tests")));
        let no_text = PrReviewItem { pr_reply_text: None, ..item.clone() };
        assert!(!delivered_reply_fix(&no_text), "internal reasoning is never a reply");
        let posted = PrReviewItem { reply_posted: true, ..item.clone() };
        assert!(!delivered_reply_fix(&posted));
    }

    /// A reconciliation updates what the backend records and leaves the drafts.
    #[test]
    fn a_reconciliation_adopts_the_records_and_keeps_the_drafts() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert!(!dialog.open(task_with_cached_plan(1), Default::default()));
        let opening = dialog.opening().expect("shown");
        let stored = dialog.plan.get_untracked().expect("plan");
        let mut drafted = stored.clone();
        drafted.items[0].user_note = "draft note".to_string();
        dialog.plan.set(Some(drafted));

        let mut reconciled = stored.clone();
        reconciled.items[0].fix_done = true;
        reconciled.items[0].fix_effect = Some(effect("tree-a"));
        reconciled.items[0].fix_commit = Some("a".repeat(40));
        assert!(dialog.adopt_reconciled(opening, reconciled.clone()));
        let shown = dialog.plan.get_untracked().unwrap();
        assert_eq!(shown.items[0].user_note, "draft note");
        assert_eq!(shown.items[0].fix_commit, reconciled.items[0].fix_commit);

        let mut other = reconciled;
        other.generated_at += chrono::Duration::seconds(1);
        other.items[0].fix_commit = None;
        assert!(!dialog.adopt_reconciled(opening, other), "another analysis is not adopted");
        assert_eq!(dialog.plan.get_untracked().unwrap(), shown);
    }

    /// An Apply saved a fix and the new instruction, then failed. The dialog takes
    /// the revision with the records, so a retry is not refused as stale. A copy
    /// with other instructions keeps its own revision and is still refused.
    #[test]
    fn a_reconciliation_takes_the_revision_only_with_the_same_instructions() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert!(!dialog.open(task_with_cached_plan(1), Default::default()));
        let opening = dialog.opening().expect("shown");
        let mut stored = dialog.plan.get_untracked().expect("plan");
        stored.items[0].set_proposed_change_override("mine");
        dialog.plan.set(Some(stored.clone()));
        stored.items[0].fix_done = true;
        stored.human_edit_revision += 1;
        assert!(dialog.adopt_reconciled(opening, stored.clone()));
        assert_eq!(dialog.plan.get_untracked().unwrap().human_edit_revision, stored.human_edit_revision);

        let mut newer = stored.clone();
        newer.items[0].set_proposed_change_override("another save");
        newer.human_edit_revision += 1;
        assert!(dialog.adopt_reconciled(opening, newer));
        let shown = dialog.plan.get_untracked().unwrap();
        assert_eq!(shown.human_edit_revision, stored.human_edit_revision);
        assert_eq!(shown.items[0].effective_proposed_change(), "mine");
    }

    #[test]
    fn only_the_latest_delivery_read_is_used() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        let first = dialog.begin_delivery_read();
        let second = dialog.begin_delivery_read();
        assert!(dialog.settle_delivery_read(second, DeliveryCheck::Confirmed(Vec::new())));
        assert!(!dialog.settle_delivery_read(first, DeliveryCheck::Failed("late".to_string())));
        assert_eq!(dialog.delivery_check.get_untracked(), DeliveryCheck::Confirmed(Vec::new()));
        dialog.begin_delivery_read();
        assert_eq!(dialog.delivery_check.get_untracked(), DeliveryCheck::Reading, "an earlier result is not current");
    }

    #[test]
    fn a_failed_delivery_read_is_never_shown_as_verified() {
        let mut read = ReconciledPrReview {
            plan: task_with_cached_plan(1).pr_review_plan.expect("plan"),
            reply_stages: Vec::new(),
            verified: Vec::new(),
            refusal: None,
            publication_history: None,
            auto_push_held: false,
        };
        assert_eq!(super::delivery_check_of(&Ok(Some(read.clone()))), DeliveryCheck::Confirmed(Vec::new()));
        read.refusal = Some("no network".to_string());
        assert_eq!(super::delivery_check_of(&Ok(Some(read))), DeliveryCheck::Failed("no network".to_string()));
        assert_eq!(super::delivery_check_of(&Err("changed".to_string())), DeliveryCheck::Failed("changed".to_string()));
        assert!(matches!(super::delivery_check_of(&Ok(None)), DeliveryCheck::Failed(_)));

        let (label, _, hint) = super::fix_badge(FixState::Verified, Some("abcdef1234"), true, false);
        assert!(!label.contains('✓') && label.contains("not confirmed"), "{label}");
        assert!(hint.contains("not confirmed now"), "{hint}");
        let (label, _, _) = super::fix_badge(FixState::Verified, Some("abcdef1234"), true, true);
        assert!(label.contains("✓ Fixed in abcdef1"), "{label}");
    }

    #[test]
    fn a_replied_fix_names_its_recorded_commit() {
        assert_eq!(super::replied_fix_label(Some("abcdef1234")), "✓ Fixed in abcdef1 · ✓ Replied");
        assert_eq!(super::replied_fix_label(None), "✓ Fixed · ✓ Replied");
    }

    #[test]
    fn a_completed_batch_offers_nothing_to_apply() {
        assert_eq!(super::apply_label(0, 0, false), "No fixes to apply");
        assert_eq!(super::apply_label(0, 1, false), "Record approvals");
        assert_eq!(super::apply_label(1, 1, false), "Apply 1 fix");
        assert_eq!(super::apply_label(3, 0, true), "Dry-run 3 fixes");
    }

    #[test]
    fn a_refused_operation_keeps_the_drafts() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert!(!dialog.open(task_with_cached_plan(1), Default::default()));
        let opening = dialog.opening().expect("shown");
        let mut drafted = dialog.plan.get_untracked().expect("plan");
        let item = &mut drafted.items[0];
        item.user_note = "draft note".to_string();
        item.set_proposed_change_override("my instruction");
        item.approved = true;
        dialog.plan.set(Some(drafted));
        let before = dialog.plan.get_untracked();
        assert!(dialog.report_failure(opening, "refused".to_string()));
        assert_eq!(dialog.plan.get_untracked(), before, "the drafts stay as they were");
        assert_eq!(dialog.error.get_untracked().as_deref(), Some("refused"));
    }

    #[test]
    fn clearing_the_override_shows_the_original_and_clears_approval() {
        let mut item = review_item(7, "fix", true);
        item.set_proposed_change_override("mine");
        assert_eq!(item.effective_proposed_change(), "mine");
        assert_eq!(item.proposed_change, "p", "the original is untouched");
        assert!(!item.approved, "changing the instruction clears the approval");
        item.approved = true;
        item.set_proposed_change_override("");
        assert_eq!(item.effective_proposed_change(), "p");
        assert!(item.proposed_change_override.is_none());
        assert!(!item.approved);
    }

    #[test]
    fn a_delivered_reply_waits_for_its_approval_to_be_recorded() {
        let mut item = review_item(7, "fix", true);
        item.fix_done = true;
        item.fix_commit = Some("a".repeat(40));
        item.fix_effect = Some(effect("tree-a"));
        item.fix_test_evidence = Some(attested_evidence(7, "tree-a"));
        item.pr_reply_text = Some("Renamed the helper.".to_string());
        let check = verified_in(7, &"a".repeat(40));
        assert!(!reply_offered(&item, &[], &check), "a browser-only tick is not offered");
        assert!(reply_offered(&item, &[7], &check), "a recorded approval is offered");
        assert!(!reply_offered(&item, &[8], &check), "another comment's approval does not offer this reply");
        // A stored delivery record alone offers nothing: only the current check does.
        for unverified in [
            DeliveryCheck::Reading,
            DeliveryCheck::Failed("no network".to_string()),
            DeliveryCheck::Confirmed(Vec::new()),
            verified_in(8, &"a".repeat(40)),
            verified_in(7, &"b".repeat(40)),
        ] {
            assert!(!reply_offered(&item, &[7], &unverified), "{unverified:?}");
        }
    }

    #[test]
    fn a_recorded_delivery_the_current_check_does_not_verify_can_be_published() {
        use super::publication_owed;
        let mut item = review_item(7, "fix", true);
        item.fix_done = true;
        item.fix_commit = Some("a".repeat(40));
        item.fix_effect = Some(effect("tree-a"));
        assert_eq!(item.fix_state(None), FixState::Verified);
        let failed = DeliveryCheck::Failed("no network".to_string());
        for unverified in [failed.clone(), DeliveryCheck::Confirmed(Vec::new()), verified_in(7, &"b".repeat(40))] {
            assert!(publication_owed(&item, None, &unverified, false), "{unverified:?}");
        }
        assert!(!publication_owed(&item, None, &verified_in(7, &"a".repeat(40)), true));
        // A running read neither shows the panel nor takes it away.
        assert!(!publication_owed(&item, None, &DeliveryCheck::Reading, false));
        assert!(publication_owed(&item, None, &DeliveryCheck::Reading, true));

        let unapproved = PrReviewItem { approved: false, ..item.clone() };
        assert!(!publication_owed(&unapproved, None, &failed, false), "it is never read");
        let local = PrReviewItem { fix_commit: None, ..item.clone() };
        assert!(!publication_owed(&local, None, &failed, false), "there is no commit to publish");
        let committed = PrReviewItem { fix_uncommitted: true, ..item };
        assert!(publication_owed(&committed, None, &DeliveryCheck::Reading, false));
        // Ambiguous or reverted, its commit is already on the pull request.
        let unproven = PrReviewItem { fix_unproven_on_pr: true, ..committed };
        for check in [DeliveryCheck::Reading, DeliveryCheck::Confirmed(Vec::new()), failed] {
            assert!(!publication_owed(&unproven, None, &check, true), "{check:?}");
        }
        let (label, _, hint) = super::fix_badge(unproven.fix_state(None), unproven.fix_commit.as_deref(), true, false);
        assert!(label.contains("on the PR") && !hint.contains("Publish"), "{label}: {hint}");
        // Amended away, it is on no branch a publication could push.
        let lost = PrReviewItem { fix_unproven_on_pr: false, fix_commit_off_branch: true, ..unproven };
        assert!(!publication_owed(&lost, None, &DeliveryCheck::Confirmed(Vec::new()), true));
        let (label, _, _) = super::fix_badge(lost.fix_state(None), lost.fix_commit.as_deref(), false, false);
        assert!(label.contains("no longer on the branch"), "{label}");
    }

    fn verified_in(comment_id: u64, commit: &str) -> DeliveryCheck {
        DeliveryCheck::Confirmed(vec![VerifiedFix { comment_id: Some(comment_id), commit: commit.to_string() }])
    }

    /// The backend confirmed another analysis than the one shown. Its answer is
    /// not taken, and it does not confirm what is shown either.
    #[test]
    fn a_read_confirms_only_the_analysis_that_took_it() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        assert!(!dialog.open(task_with_cached_plan(1), Default::default()));
        let opening = dialog.opening().expect("shown");
        let shown = dialog.plan.get_untracked().expect("plan");
        let commit = "a".repeat(40);
        let mut answer = ReconciledPrReview {
            plan: shown.clone(),
            reply_stages: Vec::new(),
            verified: vec![VerifiedFix { comment_id: Some(7), commit: commit.clone() }],
            refusal: None,
            publication_history: None,
            auto_push_held: false,
        };
        answer.plan.items[0].fix_done = true;
        answer.plan.items[0].fix_commit = Some(commit.clone());

        let mut other = answer.clone();
        other.plan.generated_at += chrono::Duration::seconds(1);
        let read = dialog.begin_delivery_read();
        assert_eq!(dialog.finish_delivery_read(opening, read, &Ok(Some(other))), Some(false));
        assert!(matches!(dialog.delivery_check.get_untracked(), DeliveryCheck::Failed(_)));
        assert_eq!(dialog.plan.get_untracked().unwrap(), shown);

        let read = dialog.begin_delivery_read();
        assert_eq!(dialog.finish_delivery_read(opening, read, &Ok(Some(answer.clone()))), Some(true));
        assert_eq!(dialog.delivery_check.get_untracked(), verified_in(7, &commit));
        assert_eq!(dialog.finish_delivery_read(opening, read - 1, &Ok(Some(answer))), None, "an older read");

        // A later opening starts unverified, and the earlier read cannot confirm it.
        dialog.open(task_with_cached_plan(1), Default::default());
        assert_eq!(dialog.delivery_check.get_untracked(), DeliveryCheck::Reading);
        assert_eq!(dialog.finish_delivery_read(opening, read, &Err("late".to_string())), None);
    }

    /// Auto-push would refuse the committed fix, so Apply has nothing to do for it and
    /// Publish to PR is what is offered. The control: without that, a push is still owed.
    #[test]
    fn a_fix_auto_push_would_refuse_is_offered_only_for_publication() {
        let owner = Owner::new();
        let dialog = dialog(&owner);
        dialog.open(task_with_cached_plan(1), crate::models::PrReviewDefaults { auto_push: true });
        let opening = dialog.opening().expect("shown");
        let mut item = review_item(7, "fix", true);
        item.fix_done = true;
        item.fix_uncommitted = true;
        item.fix_commit = Some("a".repeat(40));
        item.fix_effect = Some(effect("tree-a"));
        let mut answer = ReconciledPrReview {
            plan: dialog.plan.get_untracked().expect("plan"),
            reply_stages: Vec::new(),
            verified: Vec::new(),
            refusal: None,
            publication_history: None,
            auto_push_held: false,
        };
        for held in [false, true] {
            answer.auto_push_held = held;
            let read = dialog.begin_delivery_read();
            assert_eq!(dialog.finish_delivery_read(opening, read, &Ok(Some(answer.clone()))), Some(true));
            assert_eq!(item.needs_apply(dialog.pushes_committed_fixes(), false, false), !held);
            assert!(super::publication_owed(&item, None, &dialog.delivery_check.get_untracked(), false));
        }
        dialog.begin_delivery_read();
        assert!(!dialog.pushes_committed_fixes(), "it is not offered again while a new read runs");
        dialog.open(task_with_cached_plan(1), crate::models::PrReviewDefaults { auto_push: true });
        assert!(dialog.pushes_committed_fixes(), "another opening starts without it");
    }

    #[test]
    fn the_recorded_approvals_are_the_approved_fixes_and_nothing_else() {
        let mut plan: PrReviewPlan = serde_json::from_value(serde_json::json!({
            "generated_at": "2026-01-01T00:00:00Z",
            "pr_url": "https://github.com/BarraDev/slashit/pull/1",
            "review_decision": null,
            "comments": [],
            "items": [],
            "raw_plan": ""
        }))
        .unwrap();
        plan.items = vec![
            review_item(7, "fix", true),
            review_item(8, "skip", true),
            review_item(9, "fix", false),
        ];
        assert_eq!(plan.approved_fix_ids(), vec![7]);
    }

    #[test]
    fn a_removed_approval_of_a_verified_fix_is_a_change_to_record() {
        let mut plan = task_with_cached_plan(1).pr_review_plan.unwrap();
        let mut item = review_item(7, "fix", true);
        item.fix_done = true;
        item.fix_commit = Some("a".repeat(40));
        item.fix_effect = Some(effect("tree-a"));
        assert_eq!(item.fix_state(None), FixState::Verified);
        plan.items = vec![item.clone()];
        let recorded = plan.approved_fix_ids();
        assert_eq!(plan.unrecorded_approval_changes(&recorded), 0);

        let unticked = PrReviewItem { approved: false, ..item.clone() };
        let skipped = PrReviewItem { decision: crate::models::PrReviewDecisionKind::Skip, ..item.clone() };
        for removed in [unticked, skipped] {
            assert!(!removed.needs_apply(true, false, true), "no fix has work left");
            plan.items = vec![removed.clone()];
            assert_eq!(plan.unrecorded_approval_changes(&recorded), 1, "{removed:?}");
            // One removed and one given are two changes, not none.
            plan.items.push(review_item(8, "fix", true));
            assert_eq!(plan.unrecorded_approval_changes(&recorded), 2);
        }
        plan.items = vec![item];
        assert_eq!(plan.unrecorded_approval_changes(&[]), 1, "a given approval still counts");
    }

    /// A backlog Task at a saved position, with a priority.
    fn ranked_task(id: u128, position: i32, priority: &str) -> Task {
        let mut task = column_task(id, "ranked");
        task.position = position;
        task.priority = serde_json::from_value(serde_json::json!(priority)).unwrap();
        task
    }

    /// Backlog Tasks: A is the most urgent and sits last by position; B is the
    /// lowest and sits first; C is high and sits in the middle.
    fn ranked_column() -> Vec<Task> {
        vec![ranked_task(1, 2, "urgent"), ranked_task(2, 0, "low"), ranked_task(3, 1, "high")]
    }

    fn by_priority() -> TaskSort {
        TaskSort { field: SortField::Priority, direction: SortDirection::Ascending }
    }

    #[test]
    fn a_drop_before_a_card_counts_saved_positions_whatever_the_column_shows() {
        let all = ranked_column();
        let urgent = Uuid::from_u128(1).to_string();
        let high = Uuid::from_u128(3).to_string();
        // The column shows urgent, high, low. High is second in saved order too
        // (position 1, after low at 0), so a drop before it lands at index 1.
        assert_eq!(drop_target_position(&all, &TaskStatus::Backlog, &urgent, Some(&high)), 1);
        // The end of the column is the count of the other Tasks.
        assert_eq!(drop_target_position(&all, &TaskStatus::Backlog, &urgent, None), 2);
    }

    #[test]
    fn a_drop_on_an_unknown_card_lands_at_the_end() {
        let all = ranked_column();
        let urgent = Uuid::from_u128(1).to_string();
        let gone = Uuid::from_u128(77).to_string();
        assert_eq!(drop_target_position(&all, &TaskStatus::Backlog, &urgent, Some(&gone)), 2);
    }

    #[test]
    fn the_card_after_follows_the_displayed_order_under_a_priority_sort() {
        let all = ranked_column();
        // Displayed by priority: urgent (1), high (3), low (2).
        assert_eq!(
            next_in_column(&all, &TaskStatus::Backlog, Uuid::from_u128(1), by_priority()),
            Some(Uuid::from_u128(3).to_string())
        );
        // In board order the card after urgent is the one at the next position.
        assert_eq!(
            next_in_column(&all, &TaskStatus::Backlog, Uuid::from_u128(1), TaskSort::default()),
            None
        );
        assert_eq!(
            next_in_column(&all, &TaskStatus::Backlog, Uuid::from_u128(2), TaskSort::default()),
            Some(Uuid::from_u128(3).to_string())
        );
    }

    #[test]
    fn the_card_after_the_last_displayed_card_is_none() {
        let all = ranked_column();
        let low = Uuid::from_u128(2);
        assert_eq!(next_in_column(&all, &TaskStatus::Backlog, low, by_priority()), None);
    }

    /// A Task with a status, priority, title and saved position, for the view
    /// switch tests below.
    fn view_task(id: u128, status: &str, priority: &str, position: i32, title: &str) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::from_u128(id), "project_id": Uuid::from_u128(99),
            "title": title, "description": null, "status": status, "model": "m",
            "planning_mode": false, "dependencies": [], "workspace_id": null, "jj_change_id": null,
            "category": "feature", "priority": priority, "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "position": position,
            "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 0, "entries": [] },
            "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    /// The List's rows under a search and a sort, as the List renders them: the
    /// search narrows the Tasks, then the List orders what is left.
    fn shown_rows(all: &[Task], query: &str, sort: TaskSort) -> Vec<u128> {
        let mut rows = done_window::visible_tasks(all, query, true, chrono::Utc::now());
        rows.sort_by(|a, b| compare_tasks(a, b, sort, true));
        rows.iter().map(|t| t.id.as_u128()).collect()
    }

    /// Each Board column's cards under a search and a sort, as the columns
    /// render them.
    fn shown_columns(all: &[Task], query: &str, sort: TaskSort) -> Vec<(TaskStatus, Vec<u128>)> {
        let shown = done_window::visible_tasks(all, query, true, chrono::Utc::now());
        COLUMNS
            .iter()
            .map(|column| {
                let mut cards: Vec<Task> = shown.iter().filter(|t| t.status == column.status).cloned().collect();
                cards.sort_by(|a, b| compare_tasks(a, b, sort, false));
                (column.status.clone(), cards.iter().map(|t| t.id.as_u128()).collect())
            })
            .collect()
    }

    #[test]
    fn a_search_and_a_sort_hold_across_a_board_and_list_switch() {
        let all = vec![
            view_task(1, "backlog", "high", 0, "fix login"),
            view_task(2, "queue", "urgent", 0, "fix logout"),
            view_task(3, "backlog", "urgent", 1, "add docs"),
            view_task(4, "done", "low", 0, "fix search"),
            view_task(5, "backlog", "high", 2, "fix tooltip"),
            view_task(6, "queue", "high", 0, "fix login page"),
        ];
        let saved: Vec<(u128, i32)> = all.iter().map(|t| (t.id.as_u128(), t.position)).collect();
        let sort = TaskSort { field: SortField::Priority, direction: SortDirection::Ascending };
        let query = "fix";

        // On the Board: the search hides "add docs" and each column is ordered by priority.
        let board = shown_columns(&all, query, sort);
        let column = |status: &TaskStatus| board.iter().find(|(s, _)| s == status).unwrap().1.clone();
        assert_eq!(column(&TaskStatus::Backlog), vec![1, 5]);
        assert_eq!(column(&TaskStatus::Queue), vec![2, 6]);
        assert_eq!(column(&TaskStatus::Done), vec![4]);

        // Switching to the List keeps the search and the sort: urgent first, then
        // high by column and position, then low.
        assert_eq!(shown_rows(&all, query, sort), vec![2, 1, 5, 6, 4]);

        // Switching back to the Board shows the same columns, and the switch
        // leaves the saved positions alone.
        assert_eq!(shown_columns(&all, query, sort), board);
        assert_eq!(shown_rows(&all, query, sort), vec![2, 1, 5, 6, 4]);
        let after: Vec<(u128, i32)> = all.iter().map(|t| (t.id.as_u128(), t.position)).collect();
        assert_eq!(after, saved);

        // A descending sort reverses priority and keeps the tie-breakers.
        let descending = TaskSort { field: SortField::Priority, direction: SortDirection::Descending };
        assert_eq!(shown_rows(&all, query, descending), vec![4, 1, 5, 6, 2]);
        assert_eq!(shown_columns(&all, query, descending)[0].1, vec![1, 5]);
    }

    fn column_task(id: u128, title: &str) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::from_u128(id), "project_id": Uuid::from_u128(99),
            "title": title, "description": null, "status": "backlog", "model": "m",
            "planning_mode": false, "dependencies": [], "workspace_id": null, "jj_change_id": null,
            "category": "feature", "priority": "medium", "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "position": 0,
            "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 1, "entries": [] },
            "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn the_next_card_is_the_task_after_it_in_the_column() {
        let column = [column_task(1, "a"), column_task(2, "b"), column_task(3, "c")];
        let status = column[0].status.clone();
        let next = |id| next_in_column(&column, &status, Uuid::from_u128(id), TaskSort::default());
        assert_eq!(next(1), Some(Uuid::from_u128(2).to_string()));
        assert_eq!(next(3), None);
        assert_eq!(next(9), None);
        assert_eq!(next_in_column(&column, &TaskStatus::Done, Uuid::from_u128(1), TaskSort::default()), None);
    }

    #[test]
    fn an_approval_ticked_before_an_item_became_a_fix_does_not_carry_over() {
        // A non-collaborator item ticked while a Question or Skip, then made a Fix.
        assert!(!approved_after_decision_change(false, true, false, true));
        // A non-collaborator Fix that was approved stays approved as a Fix...
        assert!(approved_after_decision_change(true, true, false, true));
        // ...and is never approved as anything else.
        assert!(!approved_after_decision_change(true, false, false, true));
        // A non-collaborator Fix nobody approved stays unapproved.
        assert!(!approved_after_decision_change(false, true, false, false));
        // A collaborator's Fix is approved automatically.
        assert!(approved_after_decision_change(false, true, true, false));
        assert!(!approved_after_decision_change(true, false, true, true));
    }

    #[test]
    fn with_auto_push_off_the_unpushed_fix_hint_says_applying_again_does_not_push() {
        let hint = super::fix_not_delivered_hint(false);
        assert!(!hint.contains("pushes a commit"), "{hint}");
        assert!(hint.contains("does not push"), "{hint}");
        assert!(hint.contains("Publish to PR"), "{hint}");
        assert!(!hint.contains("Sync"), "Sync publishes nothing: {hint}");
        assert!(hint.contains("does not make the fix again"), "{hint}");
    }

    #[test]
    fn with_auto_push_on_the_unpushed_fix_hint_says_a_push_is_only_attempted() {
        let hint = super::fix_not_delivered_hint(true);
        assert!(hint.contains("tries to push"), "{hint}");
        assert!(!hint.contains("does not push"), "{hint}");
        assert!(hint.contains("Human Review"), "{hint}");
        assert!(!hint.contains("Sync"), "Sync publishes nothing: {hint}");
        assert!(hint.contains("does not make the fix again"), "{hint}");
    }

    fn approved(status: TaskStatus) -> Task {
        let mut task = column_task(5, "approved");
        task.status = status;
        task.human_review.entries.push(HumanReviewEntry {
            sequence: 1,
            arrival: 1,
            decision: HumanReviewDecision::Approved,
            feedback: None,
            approved_tip: None,
            decided_at: chrono::Utc::now(),
        });
        task
    }

    #[test]
    fn sync_pr_is_offered_only_where_a_pull_request_could_exist() {
        let waiting = approved(TaskStatus::HumanReview);
        assert!(offers_pr_sync(&waiting, false));
        assert!(awaiting_delivery(&waiting));
        // No pull request can be linked in a project that takes none.
        assert!(!offers_pr_sync(&waiting, true));

        // Undecided changes are not offered.
        let mut undecided = waiting.clone();
        undecided.human_review.entries.clear();
        assert!(!offers_pr_sync(&undecided, false));
        assert!(!awaiting_delivery(&undecided));

        // Already linked.
        let mut linked = waiting.clone();
        linked.pr_url = Some("https://github.com/o/r/pull/1".into());
        assert!(!offers_pr_sync(&linked, false));
        assert!(!awaiting_delivery(&linked));
    }

    #[test]
    fn a_task_completed_locally_is_not_offered_a_pull_request_it_never_had() {
        let finished = approved(TaskStatus::Done);
        assert!(offers_pr_sync(&finished, false), "an ordinary finished task still can link one");

        let mut local = finished;
        slashit_activity::record(&mut local.activity, chrono::Utc::now(), slashit_activity::Kind::CompletedLocally {});
        assert!(local.completed_locally());
        assert!(!offers_pr_sync(&local, false));
    }

    /// The activity of a Task that reached Done at each of `done_at`.
    fn reached_done(done_at: &[&str]) -> Vec<slashit_activity::Entry> {
        let entries: Vec<_> = done_at
            .iter()
            .enumerate()
            .map(|(i, at)| {
                serde_json::json!({
                    "seq": i + 1, "at": at,
                    "kind": { "type": "moved", "from": "human_review", "to": "done" }
                })
            })
            .collect();
        serde_json::from_value(serde_json::Value::Array(entries)).unwrap()
    }

    #[test]
    fn a_task_moved_into_done_from_the_board_is_recent_at_once() {
        let now: chrono::DateTime<chrono::Utc> = "2026-06-10T12:00:00Z".parse().unwrap();
        // Done a week ago, so the window hides it.
        let mut local = column_task(7, "older");
        local.status = TaskStatus::Done;
        local.activity = reached_done(&["2026-06-03T12:00:00Z"]);
        assert!(done_window::is_older_done(&local, now));

        // The backend records the move into Done just now and returns the Task.
        let mut moved = local.clone();
        moved.activity = reached_done(&["2026-06-03T12:00:00Z", "2026-06-10T11:00:00Z"]);
        adopt_move_activity(&mut local, &moved);

        assert!(!done_window::is_older_done(&local, now), "the board shows it without a refresh");
        assert_eq!(done_window::visible_tasks(std::slice::from_ref(&local), "", false, now).len(), 1);
    }
}
