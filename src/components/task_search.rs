// SPDX-License-Identifier: MPL-2.0
//! The Tasks page's search, shared by the Board and the List. It narrows what
//! the loaded Tasks show and nothing else: counts in the header, selection,
//! ordering and drag positions still read every Task of the Project.

use leptos::prelude::*;

use crate::models::task::ExternalRef;
use crate::components::task_sort::{TaskSort, TaskSortControls};
use crate::models::Task;

/// The fewest characters of a Task ID that count as naming it. Shorter hex
/// fragments such as "a" or "42" would match IDs at random.
const MIN_ID_PREFIX: usize = 4;

/// Whether `task` matches what was typed. A blank query matches every Task.
/// Case is ignored. A query matches a title or description containing it, the
/// start of the Task ID, or one of the Task's pull requests.
pub fn matches(task: &Task, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || task.title.to_lowercase().contains(&query)
        || task
            .description
            .as_ref()
            .is_some_and(|d| d.to_lowercase().contains(&query))
        || matches_id(task, &query)
        || matches_pull_request(task, &query)
}

/// The one Task an Enter in the search box opens: the only match of an active
/// (non-blank) query. None for no match, several, or no query.
pub fn sole_match<'a>(shown: &'a [Task], query: &str) -> Option<&'a Task> {
    match shown {
        [only] if !query.trim().is_empty() => Some(only),
        _ => None,
    }
}

/// The ID with or without hyphens, whole or from its start, optionally written
/// as the Task's branch name (`task-<id>`).
fn matches_id(task: &Task, query: &str) -> bool {
    let id = query.strip_prefix("task-").unwrap_or(query);
    if id.len() < MIN_ID_PREFIX {
        return false;
    }
    task.id.hyphenated().to_string().starts_with(id) || task.id.simple().to_string().starts_with(id)
}

/// A pull request the Task is linked to.
struct LinkedPr {
    /// `owner/name`, lowercase, when it is known.
    repo: Option<String>,
    number: u32,
}

fn linked_prs(task: &Task) -> impl Iterator<Item = LinkedPr> + '_ {
    let from_url = task
        .pr_url
        .as_deref()
        .and_then(|url| parse_pr_url(&url.to_lowercase()));
    let from_refs = task.external_refs.iter().filter_map(|r| match r {
        ExternalRef::GithubPr { number, repo, .. } => Some(LinkedPr {
            repo: (!repo.is_empty()).then(|| repo.to_lowercase()),
            number: *number,
        }),
        _ => None,
    });
    from_url.into_iter().chain(from_refs)
}

/// `…/owner/name/pull/12`, with anything after the number ignored.
fn parse_pr_url(url: &str) -> Option<LinkedPr> {
    let (before, after) = url.split_once("/pull/")?;
    let number = after.split(['/', '?', '#']).next()?.parse().ok()?;
    let mut parts = before.rsplit('/');
    let (name, owner) = (parts.next()?, parts.next()?);
    Some(LinkedPr {
        repo: Some(format!("{owner}/{name}")),
        number,
    })
}

/// Reads a query as a pull request: `12`, `#12`, `PR #12`, `name#12`,
/// `owner/name#12` or its URL. The number must be exact, so `12` does not find
/// pull request 120.
fn parse_pr_query(query: &str) -> Option<LinkedPr> {
    if query.contains("/pull/") {
        return parse_pr_url(query);
    }
    // "pr" is a marker only before a bare number: `project#12` names a repository.
    let query = match query.strip_prefix("pr").map(str::trim_start) {
        Some(rest) if is_pr_number(rest.strip_prefix('#').unwrap_or(rest)) => rest,
        _ => query,
    };
    let (repo, number) = query.split_once('#').unwrap_or(("", query));
    let repo = repo.trim();
    Some(LinkedPr {
        repo: (!repo.is_empty()).then(|| repo.to_string()),
        number: number.parse().ok()?,
    })
}

fn is_pr_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn matches_pull_request(task: &Task, query: &str) -> bool {
    let Some(wanted) = parse_pr_query(query) else {
        return false;
    };
    linked_prs(task).any(|pr| {
        pr.number == wanted.number
            && wanted.repo.as_ref().is_none_or(|wanted| {
                pr.repo
                    .as_ref()
                    .is_some_and(|repo| repo == wanted || repo.ends_with(&format!("/{wanted}")))
            })
    })
}

/// What the search says about its result, if there is anything to say.
/// `hidden_selected_search` counts selected Tasks the query does not match, so
/// the search hides them. `hidden_selected_window` counts selected Tasks the
/// query matches but the recent-Done window hides. Bulk actions still apply to
/// both. `hidden_done` counts older Done Tasks the query matches that the window
/// hides.
pub fn status_text(
    query: &str,
    shown: usize,
    total: usize,
    hidden_selected_search: usize,
    hidden_selected_window: usize,
    hidden_done: usize,
) -> Option<String> {
    if total == 0 {
        return None;
    }
    let searching = !query.trim().is_empty();
    if !searching && hidden_selected_window == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if searching {
        parts.push(match (shown, hidden_done) {
            (0, 0) => format!("No tasks match \u{201c}{}\u{201d}.", query.trim()),
            (0, _) => format!("No recent tasks match \u{201c}{}\u{201d}.", query.trim()),
            _ => format!("{shown} of {total} tasks match."),
        });
    }
    if hidden_selected_search > 0 {
        parts.push(format!("{hidden_selected_search} selected hidden by the search."));
    }
    if hidden_selected_window > 0 {
        parts.push(format!("{hidden_selected_window} selected hidden by the 24-hour window."));
    }
    if hidden_done > 0 {
        let (noun, verb) = if hidden_done == 1 { ("task", "matches") } else { ("tasks", "match") };
        parts.push(format!("{hidden_done} older done {noun} also {verb}, hidden by the 24-hour window."));
    }
    Some(parts.join(" "))
}

/// Whether a key press is the platform's Find shortcut: Ctrl+F, or Cmd+F on
/// macOS, with no other modifier.
pub fn is_find_shortcut(key: &str, ctrl: bool, meta: bool, alt: bool, shift: bool, macos: bool) -> bool {
    let primary = if macos { meta && !ctrl } else { ctrl && !meta };
    primary && !alt && !shift && key.eq_ignore_ascii_case("f")
}

const TOGGLE_ID: &str = "task-search-toggle";
const FOCUS_RING: &str = "outline-none focus-visible:ring-2 focus-visible:ring-amber-300/60";

/// Whether a modal dialog is on the page. Every modal marks itself with
/// `aria-modal="true"`, and while one is open it owns the keyboard: the find
/// shortcut must not open the search behind it.
fn modal_is_open() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector("[aria-modal=\"true\"]").ok().flatten())
        .is_some()
}

fn focus_by_id(id: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|el| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el).ok())
    {
        let _ = el.focus();
    }
}

/// The compact search button of the Tasks toolbar. The search starts closed.
#[component]
pub fn TaskSearchToggle(open: RwSignal<bool>, query: RwSignal<String>) -> impl IntoView {
    let keys = if crate::components::conversation_composer::is_macos() { "Meta+F" } else { "Control+F" };
    let title = if keys == "Meta+F" { "Search tasks (\u{2318}F)" } else { "Search tasks (Ctrl+F)" };
    view! {
        <button
            type="button"
            id=TOGGLE_ID
            data-testid="task-search-toggle"
            aria-label="Search tasks"
            aria-expanded=move || open.get().to_string()
            aria-controls="task-search-row"
            aria-keyshortcuts=keys
            title=title
            class=format!("w-9 h-9 p-0 flex items-center justify-center rounded-lg bg-white/5 border border-white/10 text-white/60 hover:text-white/90 {FOCUS_RING}")
            on:click=move |_| {
                if open.get_untracked() {
                    query.set(String::new());
                    open.set(false);
                } else {
                    open.set(true);
                }
            }
        >
            <svg class="w-4 h-4" fill="none" viewBox="0 0 24 24" stroke="currentColor" aria-hidden="true">
                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M21 21l-4.35-4.35M17 10.5a6.5 6.5 0 11-13 0 6.5 6.5 0 0113 0z" />
            </svg>
        </button>
    }
}

/// The search row: a box with its clear and close buttons, and the result
/// line. It exists only while the search is open, on a row of its own so a
/// narrow window cannot crowd the toolbar. Closing, by button or Escape, also
/// clears the query so no Task stays hidden. Ctrl+F (Cmd+F on macOS) opens it
/// and focuses the box, unless a modal dialog such as the Task drawer is open.
#[component]
pub fn TaskSearch(
    open: RwSignal<bool>,
    query: RwSignal<String>,
    status: Signal<Option<String>>,
    /// The Tasks the query shows, as the Board and the List show them.
    shown: Signal<Vec<Task>>,
    /// Opens a Task's drawer.
    on_open: Callback<Task>,
    /// The sort choices, shown beside the search only while it is open.
    sort: RwSignal<TaskSort>,
) -> impl IntoView {
    let input = NodeRef::<leptos::html::Input>::new();
    let focus_input = move || {
        if let Some(input) = input.get_untracked() {
            let _ = input.focus();
            input.select();
        }
    };
    let clear = move || {
        query.set(String::new());
        if let Some(input) = input.get_untracked() {
            let _ = input.focus();
        }
    };
    let close = move || {
        query.set(String::new());
        open.set(false);
        focus_by_id(TOGGLE_ID);
    };
    Effect::new(move |_| {
        if open.get() {
            if let Some(input) = input.get() {
                let _ = input.focus();
            }
        }
    });
    let keys = StoredValue::new_local(Some(window_event_listener(leptos::ev::keydown, move |e| {
        if e.default_prevented()
            || !is_find_shortcut(
                &e.key(),
                e.ctrl_key(),
                e.meta_key(),
                e.alt_key(),
                e.shift_key(),
                crate::components::conversation_composer::is_macos(),
            )
            || modal_is_open()
        {
            return;
        }
        e.prevent_default();
        if open.get_untracked() {
            focus_input();
        } else {
            open.set(true);
        }
    })));
    on_cleanup(move || {
        if let Some(handle) = keys.try_update_value(|h| h.take()).flatten() {
            handle.remove();
        }
    });
    let on_keydown = move |e: web_sys::KeyboardEvent| {
        if e.is_composing() {
            return;
        }
        match e.key().as_str() {
            "Escape" => {
                e.prevent_default();
                close();
            }
            "Enter" => {
                e.prevent_default();
                if e.repeat() {
                    return;
                }
                let opened = query.with_untracked(|q| {
                    shown.with_untracked(|shown| sole_match(shown, q).cloned())
                });
                if let Some(task) = opened {
                    on_open.run(task);
                }
            }
            _ => {}
        }
    };
    view! {
        <Show when=move || open.get()>
            <div id="task-search-row" class="flex flex-wrap items-center gap-x-3 gap-y-1 mb-3 flex-shrink-0">
                <div class="flex items-center gap-2 w-full max-w-sm min-w-0">
                    <div class="relative flex-1 min-w-0">
                        <input
                            node_ref=input
                            type="text"
                            role="searchbox"
                            data-testid="task-search"
                            aria-label="Search tasks"
                            placeholder="Search title, description, ID or PR"
                            autocomplete="off"
                            spellcheck="false"
                            class=format!("w-full pl-3 pr-8 py-1.5 rounded-lg bg-white/5 border border-white/10 text-sm text-white/90 placeholder:text-white/30 {FOCUS_RING}")
                            prop:value=move || query.get()
                            on:input=move |e| query.set(event_target_value(&e))
                            on:keydown=on_keydown
                        />
                        {move || (!query.with(String::is_empty)).then(|| view! {
                            <button
                                type="button"
                                data-testid="task-search-clear"
                                class=format!("absolute right-1.5 top-1/2 -translate-y-1/2 w-6 h-6 p-0 flex items-center justify-center leading-none rounded bg-transparent border-0 shadow-none text-white/50 hover:text-white/90 {FOCUS_RING}")
                                aria-label="Clear search"
                                title="Clear search"
                                on:click=move |_| clear()
                            >
                                "\u{00d7}"
                            </button>
                        })}
                    </div>
                    <button
                        type="button"
                        data-testid="task-search-close"
                        aria-label="Close search"
                        title="Close search (Esc)"
                        class=format!("flex-shrink-0 px-2 py-1.5 rounded-lg bg-white/5 border border-white/10 text-xs text-white/60 hover:text-white/90 {FOCUS_RING}")
                        on:click=move |_| close()
                    >
                        "Close"
                    </button>
                </div>
                <TaskSortControls sort=sort />
                // Present while open, so a screen reader hears its text change.
                <p role="status" data-testid="task-search-status" class="text-xs text-white/60 min-w-0 break-words">
                    {move || status.get()}
                </p>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    const ID: &str = "c7cfc6dc-dda7-4cba-acdc-c4781556b7a5";

    fn task(extra: serde_json::Value) -> Task {
        let mut value = serde_json::json!({
            "id": ID, "project_id": Uuid::from_u128(99),
            "title": "Fix the Login Form", "description": "Users see a BLANK screen", "status": "backlog",
            "model": "m", "planning_mode": false, "dependencies": [], "workspace_id": null,
            "jj_change_id": null, "category": "feature", "priority": "medium", "complexity": "moderate",
            "impact": "medium", "security_severity": "none", "phase": "idle",
            "phase_progress": 0, "overall_progress": 0, "subtasks": [], "sequence_number": 1,
            "position": 0, "github_issue_url": null, "gitlab_issue_url": null, "linear_ticket_id": null,
            "pr_url": null, "qa_signoff": null, "human_review": { "arrivals": 0, "entries": [] },
            "stuck_since": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        });
        for (key, field) in extra.as_object().expect("an object") {
            value[key] = field.clone();
        }
        serde_json::from_value(value).expect("a task")
    }

    fn plain() -> Task {
        task(serde_json::json!({}))
    }

    #[test]
    fn a_blank_query_matches_every_task() {
        for query in ["", "   "] {
            assert!(matches(&plain(), query));
        }
    }

    #[test]
    fn titles_and_descriptions_match_ignoring_case() {
        assert!(matches(&plain(), "login form"));
        assert!(matches(&plain(), " FIX THE "));
        assert!(matches(&plain(), "blank SCREEN"));
        assert!(!matches(&plain(), "logout"));
        assert!(!matches(
            &task(serde_json::json!({ "description": null })),
            "blank"
        ));
    }

    #[test]
    fn a_task_id_matches_whole_or_from_its_start() {
        for query in [
            ID,
            "c7cfc6dc",
            "C7CF",
            "c7cfc6dc-dda7",
            "c7cfc6dcdda74cba",
            "task-c7cfc6dc",
        ] {
            assert!(matches(&plain(), query), "{query}");
        }
        for query in ["c7c", "dda7", "ffffffff", "task-"] {
            assert!(!matches(&plain(), query), "{query}");
        }
    }

    #[test]
    fn a_linked_pull_request_matches_by_number_repository_or_url() {
        let by_url =
            task(serde_json::json!({ "pr_url": "https://github.com/Octo/Widgets/pull/128" }));
        let by_ref = task(serde_json::json!({ "external_refs": [{
            "ref_type": "github_pr", "url": "https://github.com/Octo/Widgets/pull/128",
            "number": 128, "repo": "Octo/Widgets", "state": "open"
        }] }));
        for linked in [by_url, by_ref] {
            for query in [
                "128",
                "#128",
                "PR #128",
                "pr128",
                "widgets#128",
                "octo/widgets#128",
                "https://github.com/octo/widgets/pull/128",
                "https://github.com/Octo/Widgets/pull/128/files",
                "github.com/octo/widgets/pull/128",
            ] {
                assert!(matches(&linked, query), "{query}");
            }
            for query in [
                "12",
                "#1280",
                "gadgets#128",
                "gets#128",
                "https://github.com/other/widgets/pull/128",
            ] {
                assert!(!matches(&linked, query), "{query}");
            }
        }
    }

    #[test]
    fn a_repository_starting_with_pr_keeps_its_name() {
        let linked = task(serde_json::json!({ "external_refs": [{
            "ref_type": "github_pr", "url": "https://github.com/prod/project/pull/12",
            "number": 12, "repo": "prod/project", "state": "open"
        }] }));
        for query in ["project#12", "prod/project#12", "pr12", "PR #12", "pr#12"] {
            assert!(matches(&linked, query), "{query}");
        }
        for query in ["oject#12", "d/project#12", "prod/widgets#12"] {
            assert!(!matches(&linked, query), "{query}");
        }
    }

    #[test]
    fn an_issue_number_is_not_a_pull_request() {
        let issue = task(serde_json::json!({ "external_refs": [{
            "ref_type": "github_issue", "url": "https://github.com/o/r/issues/179",
            "number": 179, "repo": "o/r", "state": "open"
        }] }));
        assert!(!matches(&issue, "#179"));
    }

    #[test]
    fn the_status_line_tells_an_empty_project_from_a_search_with_no_match() {
        assert_eq!(status_text("", 0, 0, 0, 0, 0), None);
        assert_eq!(status_text("  ", 3, 3, 0, 0, 0), None);
        // A Project with no Tasks is empty, not unmatched.
        assert_eq!(status_text("x", 0, 0, 0, 0, 0), None);
        assert_eq!(
            status_text("x", 0, 3, 0, 0, 0).as_deref(),
            Some("No tasks match \u{201c}x\u{201d}.")
        );
        assert_eq!(
            status_text("x", 2, 3, 0, 0, 0).as_deref(),
            Some("2 of 3 tasks match.")
        );
        assert_eq!(
            status_text("x", 2, 3, 1, 0, 0).as_deref(),
            Some("2 of 3 tasks match. 1 selected hidden by the search.")
        );
    }

    #[test]
    fn the_status_line_discloses_older_done_matches_the_window_hides() {
        assert_eq!(
            status_text("x", 2, 5, 0, 0, 1).as_deref(),
            Some("2 of 5 tasks match. 1 older done task also matches, hidden by the 24-hour window.")
        );
        assert_eq!(
            status_text("x", 2, 5, 0, 0, 2).as_deref(),
            Some("2 of 5 tasks match. 2 older done tasks also match, hidden by the 24-hour window.")
        );
        // Only hidden matches: the line says the recent Tasks match nothing, not that none match.
        assert_eq!(
            status_text("x", 0, 5, 0, 0, 1).as_deref(),
            Some("No recent tasks match \u{201c}x\u{201d}. 1 older done task also matches, hidden by the 24-hour window.")
        );
    }

    #[test]
    fn a_selected_task_the_window_hides_is_not_attributed_to_the_search() {
        // The query matches it, so only the window can be hiding it.
        assert_eq!(
            status_text("x", 2, 3, 0, 1, 0).as_deref(),
            Some("2 of 3 tasks match. 1 selected hidden by the 24-hour window.")
        );
        // A selected Task the query does not match is hidden by the search.
        assert_eq!(
            status_text("x", 2, 3, 1, 0, 0).as_deref(),
            Some("2 of 3 tasks match. 1 selected hidden by the search.")
        );
        // With no query, the window can still hide a selected Task: say so.
        assert_eq!(
            status_text("", 3, 3, 0, 1, 0).as_deref(),
            Some("1 selected hidden by the 24-hour window.")
        );
    }

    #[test]
    fn enter_opens_only_the_single_match_of_an_active_query() {
        let one = plain();
        let two = task(serde_json::json!({ "id": Uuid::from_u128(2) }));
        assert_eq!(sole_match(&[], "x"), None);
        assert_eq!(sole_match(std::slice::from_ref(&one), "login"), Some(&one));
        assert_eq!(sole_match(&[one.clone(), two], "login"), None);
        assert_eq!(sole_match(std::slice::from_ref(&one), "  "), None);
    }

    #[test]
    fn find_is_ctrl_f_or_cmd_f_on_macos_alone() {
        assert!(is_find_shortcut("f", true, false, false, false, false));
        assert!(is_find_shortcut("F", true, false, false, false, false));
        assert!(is_find_shortcut("f", false, true, false, false, true));
        assert!(!is_find_shortcut("f", false, true, false, false, false));
        assert!(!is_find_shortcut("f", true, false, false, false, true));
        assert!(!is_find_shortcut("f", true, false, true, false, false));
        assert!(!is_find_shortcut("f", true, false, false, true, false));
        assert!(!is_find_shortcut("g", true, false, false, false, false));
        assert!(!is_find_shortcut("f", false, false, false, false, false));
    }
}
