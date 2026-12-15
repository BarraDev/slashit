// SPDX-License-Identifier: MPL-2.0
//! Which Done Tasks the Board and the List show. A Done Task whose latest move
//! into Done is more than a day old is hidden, so older work does not crowd the
//! active Tasks, until the Show all preference includes it. The time is the
//! latest timestamped Activity move into Done, not the Task's update time. A
//! Task with no such move on record is never hidden.

use chrono::{DateTime, Duration, Utc};
use leptos::prelude::*;
use slashit_activity::{Column, Kind};

use crate::components::task_search;
use crate::models::{Task, TaskStatus};

/// How long a Done Task stays in view after it reached Done, in seconds.
const RECENT_DONE_WINDOW_SECS: i64 = 24 * 60 * 60;

/// When the Task last moved into Done, from its timestamped Activity. None when
/// its history records no such move.
pub fn reached_done_at(task: &Task) -> Option<DateTime<Utc>> {
    task.activity
        .iter()
        .filter(|e| matches!(e.kind, Kind::Moved { to: Column::Done, .. }))
        .map(|e| e.at)
        .max()
}

/// Whether the Task is Done and reached Done at least a day before `now`.
pub fn is_older_done(task: &Task, now: DateTime<Utc>) -> bool {
    task.status == TaskStatus::Done
        && reached_done_at(task).is_some_and(|at| now - at >= Duration::seconds(RECENT_DONE_WINDOW_SECS))
}

/// The moment a Done Task's window closes, the earliest one after `now`. None
/// when no Done Task has a window still ahead of `now`.
pub fn next_expiry(tasks: &[Task], now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let window = Duration::seconds(RECENT_DONE_WINDOW_SECS);
    tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Done)
        .filter_map(reached_done_at)
        .map(|at| at + window)
        .filter(|expiry| *expiry > now)
        .min()
}

/// The moment the window judges Done Tasks against. It is None under Show all,
/// which hides nothing, so the Board does not recompute as the clock moves.
pub fn window_now(clock: RwSignal<DateTime<Utc>>, show_all: Signal<bool>) -> Memo<Option<DateTime<Utc>>> {
    Memo::new(move |_| (!show_all.get()).then(|| clock.get()))
}

/// The Tasks the Board and the List both show: the ones the search matches,
/// less older Done Tasks unless `show_all` is on.
pub fn visible_tasks(tasks: &[Task], query: &str, show_all: bool, now: DateTime<Utc>) -> Vec<Task> {
    tasks
        .iter()
        .filter(|t| task_search::matches(t, query) && (show_all || !is_older_done(t, now)))
        .cloned()
        .collect()
}

/// How many older Done Tasks an active search matches. The search discloses
/// these while they are hidden. A blank query is not a search, so it counts none.
pub fn hidden_matches(tasks: &[Task], query: &str, now: DateTime<Utc>) -> usize {
    if query.trim().is_empty() {
        return 0;
    }
    tasks
        .iter()
        .filter(|t| is_older_done(t, now) && task_search::matches(t, query))
        .count()
}

/// How many Done Tasks the window hides, whatever the search says.
pub fn older_done_count(tasks: &[Task], now: DateTime<Utc>) -> usize {
    tasks.iter().filter(|t| is_older_done(t, now)).count()
}

const FOCUS_RING: &str = "outline-none focus-visible:ring-2 focus-visible:ring-amber-300/60";

/// The control that switches the Done window, shown with the Done Tasks it
/// affects: "Show all" while older ones are hidden, "Show recent" once Show all
/// is on. It is omitted when it would change nothing, and disabled when no
/// older Done Task exists to show or hide.
#[component]
pub fn DoneWindowToggle(
    /// Done Tasks older than the window, shown or not.
    older: Signal<usize>,
    show_all: Signal<bool>,
    on_set_show_all: Callback<bool>,
) -> impl IntoView {
    move || {
        (show_all.get() || older.get() > 0).then(|| {
            let count = older.get();
            let label = if show_all.get() { "Show recent" } else { "Show all" };
            view! {
                <div class="flex items-center gap-2">
                    <span class="text-xs text-white/40" data-testid="done-window-count">
                        {format!("{count} older done")}
                    </span>
                    <button
                        type="button"
                        data-testid="done-window-toggle"
                        disabled={count == 0}
                        class=format!("flex-shrink-0 px-2 py-1 rounded-lg bg-white/5 border border-white/10 text-xs text-white/70 hover:text-white/90 disabled:opacity-40 disabled:hover:text-white/70 {FOCUS_RING}")
                        on:click=move |_| on_set_show_all.run(!show_all.get_untracked())
                    >
                        {label}
                    </button>
                </div>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use leptos::prelude::*;
    use leptos::reactive::owner::Owner;
    use uuid::Uuid;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 10, 12, 0, 0).unwrap()
    }

    /// A Task in `status` whose activity holds a move into Done at each of `done_at`.
    fn task(id: u128, status: &str, done_at: &[&str], updated_at: &str) -> Task {
        let activity: Vec<_> = done_at
            .iter()
            .enumerate()
            .map(|(i, at)| {
                serde_json::json!({
                    "seq": i + 1, "at": at,
                    "kind": { "type": "moved", "from": "human_review", "to": "done" }
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": Uuid::from_u128(id), "project_id": Uuid::from_u128(99),
            "title": format!("Task {id}"), "description": null, "status": status,
            "model": "m", "planning_mode": false, "dependencies": [], "workspace_id": null,
            "jj_change_id": null, "category": "feature", "priority": "medium", "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "position": 0, "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 0, "entries": [] },
            "stuck_since": null, "activity": activity,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": updated_at,
        }))
        .expect("a task")
    }

    #[test]
    fn a_done_task_is_shown_until_a_full_day_has_passed_since_it_reached_done() {
        let just_inside = task(1, "done", &["2026-06-09T12:00:01Z"], "2026-01-01T00:00:00Z");
        let exactly_a_day = task(2, "done", &["2026-06-09T12:00:00Z"], "2026-01-01T00:00:00Z");
        assert!(!is_older_done(&just_inside, now()));
        assert!(is_older_done(&exactly_a_day, now()));
    }

    #[test]
    fn only_done_tasks_are_ever_hidden_by_the_window() {
        let backlog = task(1, "backlog", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        assert!(!is_older_done(&backlog, now()));
    }

    #[test]
    fn the_window_follows_the_latest_move_into_done_not_the_update_time() {
        // Done a week ago, moved back into Done an hour ago: shown.
        let reentered = task(
            1,
            "done",
            &["2026-06-03T12:00:00Z", "2026-06-10T11:00:00Z"],
            "2026-01-01T00:00:00Z",
        );
        assert!(!is_older_done(&reentered, now()));
        // Done an hour ago, but edited long after: the update time does not count.
        let edited = task(2, "done", &["2026-06-10T11:00:00Z"], "2026-06-01T00:00:00Z");
        assert!(!is_older_done(&edited, now()));
        // Updated just now, but last reached Done a week ago: hidden.
        let touched = task(3, "done", &["2026-06-03T12:00:00Z"], "2026-06-10T11:59:00Z");
        assert!(is_older_done(&touched, now()));
    }

    #[test]
    fn a_done_task_without_a_timestamped_move_into_done_is_never_hidden() {
        let no_history = task(1, "done", &[], "2026-01-01T00:00:00Z");
        assert!(!is_older_done(&no_history, now()));
    }

    #[test]
    fn hidden_matches_counts_only_older_done_tasks_the_query_matches() {
        let mut old = task(1, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        old.title = "login fix".into();
        let mut recent = task(2, "done", &["2026-06-10T11:00:00Z"], "2026-01-01T00:00:00Z");
        recent.title = "login recent".into();
        let mut other = task(3, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        other.title = "docs".into();
        let all = vec![old, recent, other];
        assert_eq!(hidden_matches(&all, "login", now()), 1);
        assert_eq!(hidden_matches(&all, "nothing", now()), 0);
    }

    #[test]
    fn visible_tasks_keeps_the_order_and_a_cleared_query_restores_every_task() {
        let mut first = task(1, "backlog", &[], "2026-01-01T00:00:00Z");
        first.title = "alpha one".into();
        let mut second = task(2, "backlog", &[], "2026-01-01T00:00:00Z");
        second.title = "beta".into();
        second.description = None;
        let mut third = task(3, "backlog", &[], "2026-01-01T00:00:00Z");
        third.title = "alpha two".into();
        let all = vec![first.clone(), second, third.clone()];
        assert_eq!(visible_tasks(&all, "alpha", true, now()), vec![first.clone(), third]);
        assert!(visible_tasks(&all, "nothing like this", true, now()).is_empty());
        assert_eq!(visible_tasks(&all, "", true, now()), all);
    }

    #[test]
    fn a_blank_query_is_not_a_search_and_discloses_no_hidden_matches() {
        let old = task(1, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        assert_eq!(hidden_matches(std::slice::from_ref(&old), "", now()), 0);
        assert_eq!(hidden_matches(std::slice::from_ref(&old), "  ", now()), 0);
        // The window still hides the older Done Task when nothing is searched.
        assert_eq!(visible_tasks(&[old], "", false, now()).len(), 0);
    }

    #[test]
    fn visible_tasks_hides_only_older_done_tasks_and_keeps_the_rest() {
        let recent_done = task(1, "done", &["2026-06-10T11:00:00Z"], "2026-01-01T00:00:00Z");
        let older_done = task(2, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        let no_timestamp = task(3, "done", &[], "2026-01-01T00:00:00Z");
        let active = task(4, "in_progress", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        let all = vec![recent_done, older_done, no_timestamp, active];
        let ids = |tasks: Vec<Task>| tasks.iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(
            ids(visible_tasks(&all, "", false, now())),
            vec![Uuid::from_u128(1), Uuid::from_u128(3), Uuid::from_u128(4)]
        );
        assert_eq!(visible_tasks(&all, "", true, now()).len(), 4);
    }

    #[test]
    fn next_expiry_is_the_earliest_window_close_still_ahead_of_now() {
        let later = task(1, "done", &["2026-06-10T06:00:00Z"], "2026-01-01T00:00:00Z");
        let sooner = task(2, "done", &["2026-06-09T13:00:00Z"], "2026-01-01T00:00:00Z");
        let all = vec![later, sooner];
        assert_eq!(
            next_expiry(&all, now()),
            Some(Utc.with_ymd_and_hms(2026, 6, 10, 13, 0, 0).unwrap())
        );
        // At the moment a window closes, that Task is already hidden: the next one is due.
        assert_eq!(
            next_expiry(&all, Utc.with_ymd_and_hms(2026, 6, 10, 13, 0, 0).unwrap()),
            Some(Utc.with_ymd_and_hms(2026, 6, 11, 6, 0, 0).unwrap())
        );
    }

    #[test]
    fn next_expiry_ignores_tasks_with_no_window_to_close() {
        let active = task(1, "in_progress", &["2026-06-10T06:00:00Z"], "2026-01-01T00:00:00Z");
        let no_timestamp = task(2, "done", &[], "2026-01-01T00:00:00Z");
        assert_eq!(next_expiry(&[active, no_timestamp], now()), None);
        assert_eq!(next_expiry(&[], now()), None);
    }

    #[test]
    fn next_expiry_follows_the_latest_move_into_done() {
        let reentered = task(
            1,
            "done",
            &["2026-06-01T00:00:00Z", "2026-06-10T11:00:00Z"],
            "2026-01-01T00:00:00Z",
        );
        assert_eq!(
            next_expiry(&[reentered], now()),
            Some(Utc.with_ymd_and_hms(2026, 6, 11, 11, 0, 0).unwrap())
        );
    }

    #[test]
    fn a_task_leaves_the_window_as_the_clock_passes_with_no_task_or_preference_change() {
        let owner = Owner::new();
        owner.with(|| {
            let clock = RwSignal::new(now());
            let show_all = RwSignal::new(false);
            let mut done = task(1, "done", &["2026-06-09T13:00:00Z"], "2026-01-01T00:00:00Z");
            done.title = "login fix".into();
            let tasks = RwSignal::new(vec![done]);
            let window = window_now(clock, show_all.into());
            let shown = Memo::new(move |_| {
                let now = window.get().unwrap_or_else(Utc::now);
                tasks.with(|all| visible_tasks(all, "", show_all.get(), now)).len()
            });
            assert_eq!(shown.get_untracked(), 1, "23 hours after reaching Done it is still shown");

            // Only the clock moves: the Task and the preference are untouched.
            clock.set(now() + Duration::hours(1));
            assert_eq!(shown.get_untracked(), 0, "a full day has passed since it reached Done");
        });
    }

    #[test]
    fn show_all_ignores_the_clock_so_moving_it_changes_nothing() {
        let owner = Owner::new();
        owner.with(|| {
            let clock = RwSignal::new(now());
            let show_all = RwSignal::new(true);
            let window = window_now(clock, show_all.into());
            assert_eq!(window.get_untracked(), None);
            clock.set(now() + Duration::days(3));
            assert_eq!(window.get_untracked(), None, "Show all does not track the clock");
            show_all.set(false);
            assert_eq!(window.get_untracked(), Some(now() + Duration::days(3)));
        });
    }

    #[test]
    fn show_all_reveals_a_matching_older_done_task_and_keeps_the_query() {
        let mut older = task(1, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
        older.title = "login fix".into();
        let mut other = task(2, "backlog", &[], "2026-01-01T00:00:00Z");
        other.title = "docs".into();
        let all = vec![older, other];
        assert!(visible_tasks(&all, "login", false, now()).is_empty());
        assert_eq!(hidden_matches(&all, "login", now()), 1);
        let revealed = visible_tasks(&all, "login", true, now());
        assert_eq!(revealed.len(), 1);
        assert_eq!(revealed[0].title, "login fix");
        assert_eq!(hidden_matches(&all, "login", now()), 1, "the hidden count is for the window only");
    }

    #[test]
    fn toggling_show_all_keeps_the_query_and_recomputes_the_shown_tasks() {
        let owner = Owner::new();
        owner.with(|| {
            let mut older = task(1, "done", &["2026-06-01T00:00:00Z"], "2026-01-01T00:00:00Z");
            older.title = "login fix".into();
            let tasks = RwSignal::new(vec![older, task(2, "backlog", &[], "2026-01-01T00:00:00Z")]);
            let query = RwSignal::new("login".to_string());
            let show_all = RwSignal::new(false);
            let shown = Memo::new(move |_| {
                query.with(|q| tasks.with(|all| visible_tasks(all, q, show_all.get(), now())))
            });
            assert!(shown.get_untracked().is_empty());

            show_all.set(true);
            assert_eq!(shown.get_untracked().len(), 1);
            assert_eq!(query.get_untracked(), "login", "switching the preference keeps the query");

            show_all.set(false);
            assert!(shown.get_untracked().is_empty());
            assert_eq!(query.get_untracked(), "login");

            // Clearing the query shows the recent Tasks again, without Show all.
            query.set(String::new());
            assert_eq!(shown.get_untracked().len(), 1, "only the backlog Task is recent");
        });
    }

    /// The toggle as the Done column and the List render it.
    fn toggle_html(older: usize, show_all: bool) -> String {
        let owner = Owner::new();
        owner.with(|| {
            let on_set = Callback::new(|_: bool| {});
            view! {
                <DoneWindowToggle
                    older=Signal::stored(older)
                    show_all=Signal::stored(show_all)
                    on_set_show_all=on_set
                />
            }
            .to_html()
        })
    }

    #[test]
    fn the_toggle_offers_show_all_while_older_done_tasks_are_hidden() {
        let html = toggle_html(2, false);
        assert!(html.contains("data-testid=\"done-window-toggle\""));
        assert!(html.contains(">Show all<"));
        assert!(html.contains("2 older done"));
        assert!(!html.contains(" disabled "));
    }

    #[test]
    fn the_toggle_offers_show_recent_once_show_all_is_on() {
        let html = toggle_html(2, true);
        assert!(html.contains(">Show recent<"));
        assert!(!html.contains(" disabled "));
    }

    #[test]
    fn the_toggle_is_omitted_when_showing_all_would_change_nothing() {
        assert!(!toggle_html(0, false).contains("done-window-toggle"));
    }

    #[test]
    fn the_toggle_stays_disabled_under_show_all_when_no_older_done_task_exists() {
        let html = toggle_html(0, true);
        assert!(html.contains(">Show recent<"));
        assert!(html.contains(" disabled "));
    }
}
