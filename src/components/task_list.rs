// SPDX-License-Identifier: MPL-2.0
//! The Tasks page's List: one Task per row of a table, in the chosen sort order
//! (board order by default), with its Status and Priority in columns of their
//! own. Detailed adds the category,
//! phase and progress; Compact keeps the title, status and priority. A row's
//! menu is the board card's menu, opened the same way.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use crate::components::attention::{delivery_in_flight, AttentionChip};
use crate::components::board_prefs::{BoardPrefs, CardDensity};
use crate::components::done_window::DoneWindowFooter;
use crate::components::pending_requests::RequestChips;
use crate::components::kanban::{column_title, menu_anchor};
use crate::components::task_sort::{compare_tasks, TaskSort};
use crate::components::task_card::{CategoryBadge, CompactPhaseIndicator, CompactProgressBar, PriorityBadge, listed_progress};
use crate::components::task_context_menu::MoreVerticalIcon;
use crate::models::{Task, TaskStatus};

const HEAD: &str = "px-3 py-2 text-left text-xs font-medium text-white/60 border-b border-white/10";
const CELL: &str = "px-3 py-2 align-middle border-b border-white/[0.06]";

/// The Tasks as one table. Its density is the board's Detailed/Compact choice,
/// read live, so a switch changes the columns in place.
#[component]
pub fn TaskList(
    /// The Tasks to show: those the search matches.
    tasks: Signal<Vec<Task>>,
    /// How many Tasks the Project has, searched or not.
    total: Signal<usize>,
    /// Done Tasks older than the recent window, for the footer under the table.
    older_done: Signal<usize>,
    show_all_done: Signal<bool>,
    on_set_show_all_done: Callback<bool>,
    /// How the rows are ordered.
    sort: Signal<TaskSort>,
    on_task_click: Callback<Task>,
    set_show_context_menu: WriteSignal<bool>,
    set_context_menu_pos: WriteSignal<(i32, i32)>,
    set_context_menu_task: WriteSignal<Option<Task>>,
) -> impl IntoView {
    let compact = {
        let prefs = use_context::<BoardPrefs>();
        Signal::derive(move || prefs.is_some_and(|p| p.density.get() == CardDensity::Compact))
    };
    let shown_done = Signal::derive(move || tasks.with(|all| all.iter().filter(|t| t.status == TaskStatus::Done).count()));
    let rows = Memo::new(move |_| {
        let sort = sort.get();
        let mut rows = tasks.get();
        rows.sort_by(|a, b| compare_tasks(a, b, sort, true));
        rows
    });
    view! {
        <div class="overflow-x-auto">
            <table aria-label="Tasks" data-testid="task-list" class="w-full border-separate border-spacing-0 text-sm">
                <thead class="sticky top-0 z-10 bg-[#08080C]">
                    <tr>
                        <th scope="col" class=HEAD>"Title"</th>
                        {move || (!compact.get()).then(|| view! { <th scope="col" class=HEAD>"Category"</th> })}
                        <th scope="col" class=HEAD>"Status"</th>
                        <th scope="col" class=HEAD>"Priority"</th>
                        {move || (!compact.get()).then(|| view! {
                            <>
                                <th scope="col" class=HEAD>"Phase"</th>
                                <th scope="col" class=HEAD>"Progress"</th>
                            </>
                        })}
                        <th scope="col" class=HEAD><span class="sr-only">"Actions"</span></th>
                    </tr>
                </thead>
                <tbody>
                    // Keyed by task id, as the board's cards are, so a row's node
                    // lives as long as its task and follows a changed record in place.
                    <For
                        each=move || rows.get()
                        key=|task| task.id
                        children=move |task| {
                            let id = task.id;
                            let current = Memo::new(move |previous: Option<&Task>| {
                                rows.with(|rows| rows.iter().find(|t| t.id == id).cloned())
                                    .or_else(|| previous.cloned())
                                    .unwrap_or_else(|| task.clone())
                            });
                            view! {
                                <TaskRow
                                    task=current
                                    compact=compact
                                    on_task_click=on_task_click
                                    set_show_context_menu=set_show_context_menu
                                    set_context_menu_pos=set_context_menu_pos
                                    set_context_menu_task=set_context_menu_task
                                />
                            }
                        }
                    />
                </tbody>
            </table>
        </div>
        <DoneWindowFooter older=older_done shown=shown_done show_all=show_all_done on_set_show_all=on_set_show_all_done />
        // A search that matches nothing is reported by the search itself.
        {move || (total.get() == 0).then(|| view! {
            <p class="px-3 py-6 text-sm text-white/60">"No tasks yet."</p>
        })}
    }
}

#[component]
fn TaskRow(
    task: Memo<Task>,
    compact: Signal<bool>,
    on_task_click: Callback<Task>,
    set_show_context_menu: WriteSignal<bool>,
    set_context_menu_pos: WriteSignal<(i32, i32)>,
    set_context_menu_task: WriteSignal<Option<Task>>,
) -> impl IntoView {
    // Opens the menu the board's card opens, for this row's task.
    let show_menu = move |pos: (i32, i32)| {
        set_context_menu_pos.set(pos);
        set_context_menu_task.set(Some(task.get_untracked()));
        set_show_context_menu.set(true);
    };
    let on_context = move |e: web_sys::MouseEvent| {
        e.prevent_default();
        e.stop_propagation();
        show_menu((e.client_x(), e.client_y()));
    };
    let on_menu_button = move |e: web_sys::MouseEvent| {
        e.prevent_default();
        e.stop_propagation();
        let button = e.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok());
        let button_left_bottom = button.map_or((0.0, 0.0), |b| {
            let rect = b.get_bounding_client_rect();
            (rect.left(), rect.bottom())
        });
        show_menu(menu_anchor(e.detail(), (e.client_x(), e.client_y()), button_left_bottom));
    };
    // The title is a button, so Enter or Space on it clicks the row too.
    let open = move |_: web_sys::MouseEvent| on_task_click.run(task.get_untracked());

    view! {
        <tr
            data-testid="task-row"
            class="cursor-pointer hover:bg-white/[0.03] transition-colors"
            on:click=open
            on:contextmenu=on_context
        >
            <td class=CELL>
                <button
                    type="button"
                    data-testid="task-row-title"
                    class="block max-w-[28rem] truncate bg-transparent border-0 p-0 text-left text-[13px] font-medium text-white/90 rounded outline-none focus-visible:ring-2 focus-visible:ring-amber-300/60"
                    title=move || task.with(|t| t.title.clone())
                >
                    {move || task.with(|t| t.title.clone())}
                </button>
            </td>
            {move || (!compact.get()).then(|| view! {
                <td class=CELL>{task.with(|t| view! { <CategoryBadge category=t.category.clone() /> })}</td>
            })}
            <td class=CELL data-testid="task-row-status">
                <div class="flex flex-wrap items-center gap-1.5">
                    <span class="text-xs text-white/70">{move || task.with(|t| column_title(&t.status))}</span>
                    {move || task.with(|t| t.needs_you(delivery_in_flight(t.id))).map(|reason| view! { <AttentionChip reason=reason /> })}
                    <RequestChips task_id=task.with_untracked(|t| t.id) />
                </div>
            </td>
            <td class=CELL data-testid="task-row-priority">
                {move || task.with(|t| view! { <PriorityBadge priority=t.priority.clone() /> })}
            </td>
            {move || (!compact.get()).then(|| view! {
                <>
                    <td class=CELL>{task.with(|t| view! { <CompactPhaseIndicator phase=t.phase.clone() /> })}</td>
                    <td class="px-3 py-2 align-middle border-b border-white/[0.06] min-w-[140px]">
                        {task.with(|t| match listed_progress(&t.status, &t.phase, t.overall_progress) {
                            Some(progress) => view! { <CompactProgressBar progress=progress /> }.into_any(),
                            None => view! { <span class="text-xs text-white/40" aria-label="No measured progress">"\u{2014}"</span> }.into_any(),
                        })}
                    </td>
                </>
            })}
            <td class=CELL>
                <button
                    type="button"
                    data-testid="task-row-menu"
                    class="p-1.5 rounded-md bg-transparent border-0 text-white/60 hover:bg-white/10 hover:text-white/90 outline-none focus-visible:ring-2 focus-visible:ring-amber-300/60"
                    aria-label=move || task.with(|t| format!("Task options for {}", t.title))
                    title="Task options"
                    on:click=on_menu_button
                >
                    <MoreVerticalIcon class="w-4 h-4" />
                </button>
            </td>
        </tr>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::pending_requests::{tests::request, PendingRequests};
    use leptos::tachys::view::RenderHtml;
    use uuid::Uuid;

    fn task(id: u128) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::from_u128(id), "project_id": Uuid::from_u128(99),
            "title": "t", "description": null, "status": "human_review", "model": "m",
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
    fn a_rendered_row_shows_only_its_own_pending_request() {
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let pending = PendingRequests::new(RwSignal::new(None), Callback::new(|_| {}));
            provide_context(pending);
            let list = || {
                let (_, set_show) = signal(false);
                let (_, set_pos) = signal((0, 0));
                let (_, set_task) = signal(None::<Task>);
                view! {
                    <TaskList
                        tasks=Signal::stored(vec![task(1), task(2)])
                        total=Signal::stored(2)
                        older_done=Signal::stored(0)
                        show_all_done=Signal::stored(false)
                        on_set_show_all_done=Callback::new(|_| {})
                        sort=Signal::stored(TaskSort::default())
                        on_task_click=Callback::new(|_| {})
                        set_show_context_menu=set_show
                        set_context_menu_pos=set_pos
                        set_context_menu_task=set_task
                    />
                }
                .to_html()
            };

            pending.replace(vec![request(2, 5, "request_changes", "pending")]);
            let html = list();
            let rows: Vec<&str> = html.split("data-testid=\"task-row\"").skip(1).collect();
            assert_eq!(rows.len(), 2, "{html}");
            let with_chip: Vec<bool> = rows.iter().map(|r| r.contains("task-request-chip")).collect();
            assert_eq!(with_chip.iter().filter(|c| **c).count(), 1, "{html}");
            assert!(html.contains(&Uuid::from_u128(5).to_string()), "{html}");
            assert!(html.contains("Agent asks for changes"), "{html}");

            pending.replace(Vec::new());
            assert!(!list().contains("task-request-chip"));
        });
    }
}
