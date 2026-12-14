// SPDX-License-Identifier: MPL-2.0
//! How the Tasks page orders its Tasks: by saved board position, by status or
//! by priority, in either direction. Sorting is presentation only. It never
//! changes a Task's status or saved position, and it leaves drag ordering
//! alone. Every order ends in the saved position and then the Task id, so ties
//! come out the same on every render.

use std::cmp::Ordering;

use leptos::prelude::*;

use crate::components::kanban::column_order;
use crate::models::{Task, TaskPriority};

/// What the Tasks are ordered by. Board order is the saved position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortField {
    #[default]
    BoardOrder,
    Status,
    Priority,
}

/// Ascending is each field's natural order: the board's columns left to right
/// for Status, and Urgent to Low for Priority. Descending reverses it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

impl SortDirection {
    fn flipped(self) -> Self {
        match self {
            SortDirection::Ascending => SortDirection::Descending,
            SortDirection::Descending => SortDirection::Ascending,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskSort {
    pub field: SortField,
    pub direction: SortDirection,
}

/// Urgent first, Low last. Lower ranks sort first in ascending order.
fn priority_rank(priority: &TaskPriority) -> u8 {
    match priority {
        TaskPriority::Urgent => 0,
        TaskPriority::High => 1,
        TaskPriority::Medium => 2,
        TaskPriority::Low => 3,
    }
}

/// Orders two Tasks under `sort`. `list` is true for the List, which lays out
/// every status in one table, so status can order rows and ties group by
/// column. On the Board each column holds one status, so status never applies
/// there and the columns keep their layout.
pub fn compare_tasks(a: &Task, b: &Task, sort: TaskSort, list: bool) -> Ordering {
    let by_field = match sort.field {
        SortField::BoardOrder => Ordering::Equal,
        SortField::Status if list => column_order(&a.status).cmp(&column_order(&b.status)),
        SortField::Status => Ordering::Equal,
        SortField::Priority => priority_rank(&a.priority).cmp(&priority_rank(&b.priority)),
    };
    let by_field = match sort.direction {
        SortDirection::Ascending => by_field,
        SortDirection::Descending => by_field.reverse(),
    };
    by_field
        .then_with(|| if list { column_order(&a.status).cmp(&column_order(&b.status)) } else { Ordering::Equal })
        .then_with(|| a.position.cmp(&b.position))
        .then_with(|| a.id.cmp(&b.id))
}

fn segment(active: bool) -> &'static str {
    if active {
        "px-2.5 py-1 text-xs font-medium rounded-md bg-white/10 text-white/90"
    } else {
        "px-2.5 py-1 text-xs font-medium rounded-md text-white/40 hover:text-white/70"
    }
}

/// The sort choices in the Tasks header, shared by the Board and the List. The
/// direction is disabled while the order is the saved board order, which has
/// no direction of its own.
#[component]
pub fn TaskSortControls(sort: RwSignal<TaskSort>) -> impl IntoView {
    let field_button = move |value: SortField, label: &'static str, testid: &'static str| {
        view! {
            <button
                type="button"
                data-testid=testid
                aria-pressed=move || (sort.get().field == value).to_string()
                class=move || segment(sort.get().field == value)
                on:click=move |_| sort.update(|s| s.field = value)
            >
                {label}
            </button>
        }
    };
    let direction_label = move || match sort.get().direction {
        SortDirection::Ascending => "Ascending",
        SortDirection::Descending => "Descending",
    };
    view! {
        <div class="flex items-center gap-2">
            <div role="group" aria-label="Sort tasks" class="flex items-center gap-0.5 p-0.5 rounded-lg bg-white/5">
                {field_button(SortField::BoardOrder, "Board order", "tasks-sort-board-order")}
                {field_button(SortField::Status, "Status", "tasks-sort-status")}
                {field_button(SortField::Priority, "Priority", "tasks-sort-priority")}
            </div>
            <button
                type="button"
                data-testid="tasks-sort-direction"
                disabled=move || sort.get().field == SortField::BoardOrder
                aria-label=move || format!("Sort direction: {}", direction_label())
                title=move || format!("Sort direction: {}", direction_label())
                class="px-2.5 py-1 text-xs font-medium rounded-lg bg-white/5 text-white/70 hover:text-white/90 disabled:opacity-40 disabled:cursor-default"
                on:click=move |_| sort.update(|s| s.direction = s.direction.flipped())
            >
                {move || direction_label()}
            </button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TaskStatus;
    use uuid::Uuid;

    fn task(id: u128, status: &str, priority: &str, position: i32) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::from_u128(id), "project_id": Uuid::from_u128(99),
            "title": format!("Task {id}"), "description": null, "status": status,
            "model": "m", "planning_mode": false, "dependencies": [], "workspace_id": null,
            "jj_change_id": null, "category": "feature", "priority": priority, "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "position": position, "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 0, "entries": [] },
            "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("a task")
    }

    fn sort(field: SortField, direction: SortDirection) -> TaskSort {
        TaskSort { field, direction }
    }

    fn ids(tasks: &[Task]) -> Vec<u128> {
        tasks.iter().map(|t| t.id.as_u128()).collect()
    }

    fn ordered(mut tasks: Vec<Task>, sort: TaskSort, list: bool) -> Vec<u128> {
        tasks.sort_by(|a, b| compare_tasks(a, b, sort, list));
        ids(&tasks)
    }

    fn mixed() -> Vec<Task> {
        vec![
            task(1, "queue", "low", 0),
            task(2, "backlog", "urgent", 1),
            task(3, "queue", "urgent", 2),
            task(4, "backlog", "medium", 0),
            task(5, "done", "high", 0),
        ]
    }

    #[test]
    fn the_default_is_board_order_in_both_views() {
        let sort = TaskSort::default();
        // The List groups by status column, then saved position.
        assert_eq!(ordered(mixed(), sort, true), vec![4, 2, 1, 3, 5]);
        // The Board sorts each column by saved position alone.
        let queue: Vec<Task> = mixed().into_iter().filter(|t| t.status.clone() == TaskStatus::Queue).collect();
        let backlog: Vec<Task> = mixed().into_iter().filter(|t| t.status.clone() == TaskStatus::Backlog).collect();
        assert_eq!(ordered(queue, sort, false), vec![1, 3]);
        assert_eq!(ordered(backlog, sort, false), vec![4, 2]);
    }

    #[test]
    fn list_status_sorts_by_board_column_in_both_directions() {
        // Backlog (4, 2), Queue (1, 3), Done (5) in column order.
        assert_eq!(ordered(mixed(), sort(SortField::Status, SortDirection::Ascending), true), vec![4, 2, 1, 3, 5]);
        assert_eq!(ordered(mixed(), sort(SortField::Status, SortDirection::Descending), true), vec![5, 1, 3, 4, 2]);
    }

    #[test]
    fn list_priority_sorts_urgent_first_and_low_last() {
        assert_eq!(ordered(mixed(), sort(SortField::Priority, SortDirection::Ascending), true), vec![2, 3, 5, 4, 1]);
        assert_eq!(ordered(mixed(), sort(SortField::Priority, SortDirection::Descending), true), vec![1, 4, 5, 2, 3]);
    }

    #[test]
    fn priority_ties_fall_to_status_then_position_then_id() {
        let tasks = vec![
            task(10, "queue", "high", 0),
            task(11, "backlog", "high", 3),
            task(12, "backlog", "high", 1),
            task(13, "backlog", "high", 1),
        ];
        assert_eq!(ordered(tasks.clone(), sort(SortField::Priority, SortDirection::Ascending), true), vec![12, 13, 11, 10]);
        // Descending flips the priority, not the tie-breakers.
        assert_eq!(ordered(tasks, sort(SortField::Priority, SortDirection::Descending), true), vec![12, 13, 11, 10]);
    }

    #[test]
    fn board_priority_ties_fall_to_saved_position_then_id() {
        let tasks = vec![
            task(20, "backlog", "medium", 2),
            task(21, "backlog", "urgent", 5),
            task(22, "backlog", "medium", 0),
            task(23, "backlog", "medium", 0),
        ];
        assert_eq!(ordered(tasks.clone(), sort(SortField::Priority, SortDirection::Ascending), false), vec![21, 22, 23, 20]);
        assert_eq!(ordered(tasks, sort(SortField::Priority, SortDirection::Descending), false), vec![22, 23, 20, 21]);
    }

    #[test]
    fn board_status_never_reorders_columns_or_cards() {
        let by_status = sort(SortField::Status, SortDirection::Descending);
        assert_eq!(ordered(mixed(), by_status, false), ordered(mixed(), TaskSort::default(), false));
    }

    #[test]
    fn a_search_keeps_the_order_of_the_matches() {
        let full = ordered(mixed(), sort(SortField::Priority, SortDirection::Ascending), true);
        let shown: Vec<Task> = mixed().into_iter().filter(|t| t.id.as_u128() != 2).collect();
        let searched = ordered(shown, sort(SortField::Priority, SortDirection::Ascending), true);
        let expected: Vec<u128> = full.into_iter().filter(|id| *id != 2).collect();
        assert_eq!(searched, expected);
    }
}
