// SPDX-License-Identifier: MPL-2.0
//! What external agents asked a person to decide about a task, in the task
//! drawer. This is the only place such a request is decided: the control
//! channel can file one and read the answer, never give it.
//!
//! Each open request names the task, the full commit and the intended action,
//! and the decision sent back names that same commit.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::components::pending_requests::{stale_notice, PendingRequests};
use crate::models::Task;
use crate::services::agent_request_service::{
    decide_agent_request, list_agent_requests, AgentRequestView, RequestState, RequestedOperation,
};

/// How often the drawer asks again: a request arrives from outside the app, and
/// an open one expires or is left behind by the branch.
const POLL_MS: u32 = 3_000;

/// What the person is asked, in words.
pub fn intended_action(operation: RequestedOperation) -> &'static str {
    match operation {
        RequestedOperation::Approve => "approve the changes",
        RequestedOperation::OpenPr => "open a pull request",
        RequestedOperation::RequestChanges => "send the task back with feedback",
    }
}

/// Whether the person may say yes. Approving changes needs them to be shown:
/// the Changes tab must be on exactly the requested commit.
pub fn may_authorize(operation: RequestedOperation, commit: &str, viewed_tip: Option<&str>) -> bool {
    match operation {
        RequestedOperation::Approve => viewed_tip == Some(commit),
        RequestedOperation::OpenPr => true,
        // The feedback is about the changes, so they must be on screen.
        RequestedOperation::RequestChanges => viewed_tip == Some(commit),
    }
}

/// The text a person may confirm: their edit, never an empty one.
pub fn confirmed_feedback(edited: &str) -> Option<String> {
    let text = edited.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[component]
pub fn AgentRequestsPanel(
    task_id: Uuid,
    /// Apply a task record a command returned.
    apply_task: Callback<Task>,
    /// The commit the Changes tab is showing, when it shows one.
    viewed_tip: RwSignal<Option<String>>,
) -> impl IntoView {
    let requests = RwSignal::new(Vec::<AgentRequestView>::new());
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    // The person's edits of proposed feedback, by request.
    let edits = RwSignal::new(std::collections::HashMap::<Uuid, String>::new());

    // Whether `requests` holds an answer yet: a request cannot be called stale
    // before the backend has been asked.
    let loaded = RwSignal::new(false);
    let board = use_context::<PendingRequests>();
    let focused = move || board.and_then(|b| b.focused.get());

    let refresh = move || {
        spawn_local(async move {
            // A failed read keeps the last list: deciding is checked again by
            // the backend, which refuses a request that is no longer pending.
            if let Ok(list) = list_agent_requests(task_id.to_string()).await {
                if requests.try_get_untracked().is_some_and(|old| old != list) {
                    requests.try_set(list);
                }
                if loaded.try_get_untracked() == Some(false) {
                    loaded.try_set(true);
                }
            }
        });
    };
    refresh();
    let poll = StoredValue::new_local(Some(gloo_timers::callback::Interval::new(POLL_MS, refresh)));
    on_cleanup(move || poll.dispose());

    let decide = move |request: AgentRequestView, authorize: bool| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let feedback = (request.operation == RequestedOperation::RequestChanges && authorize)
            .then(|| {
                let edited = edits.with_untracked(|e| e.get(&request.id).cloned());
                confirmed_feedback(
                    &edited.or_else(|| request.feedback.clone()).unwrap_or_default(),
                )
            })
            .flatten();
        if request.operation == RequestedOperation::RequestChanges && authorize && feedback.is_none() {
            error.set(Some("Write the feedback to send before confirming.".to_string()));
            busy.set(false);
            return;
        }
        // The person has now acted on it, so what becomes of it is not news:
        // without this, their own answer reads as a stale request. Cleared
        // before the call, since a poll may see the decision before the reply
        // arrives. A decision that fails says why in the error line.
        if let Some(board) = board {
            if board.focused.get_untracked() == Some(request.id) {
                board.focused.set(None);
            }
        }
        spawn_local(async move {
            let answer = decide_agent_request(
                task_id.to_string(),
                request.id.to_string(),
                request.commit,
                authorize,
                feedback,
            )
            .await;
            busy.try_set(false);
            match answer {
                Ok(task) => apply_task.run(task),
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            refresh();
            // The card and row drop the request without waiting for a poll.
            if let Some(board) = board {
                board.refresh();
            }
        });
    };

    // Keyed by request, so a click never lands on another request's button.
    let open = move || {
        requests
            .get()
            .into_iter()
            .filter(|r| matches!(r.state, RequestState::Pending | RequestState::Authorized))
            .collect::<Vec<_>>()
    };

    // Why the request this drawer was opened for is not waiting any more.
    let stale = Memo::new(move |_| {
        let id = focused()?;
        if !loaded.get() {
            return None;
        }
        stale_notice(requests.with(|all| all.iter().find(|r| r.id == id).map(|r| r.state)))
    });
    // Bring the request this drawer was opened for into view, once.
    let revealed = StoredValue::new(None::<Uuid>);
    Effect::new(move |_| {
        let Some(id) = focused() else {
            revealed.set_value(None);
            return;
        };
        if revealed.get_value() == Some(id) || !requests.with(|all| all.iter().any(|r| r.id == id)) {
            return;
        }
        revealed.set_value(Some(id));
        request_animation_frame(move || reveal_request(id));
    });

    view! {
        <Show when=move || !open().is_empty() || error.with(Option::is_some) || stale.get().is_some()>
            <section data-testid="task-drawer-agent-requests" class="rounded-lg border border-amber-500/25 bg-amber-500/[0.06] p-3 space-y-3">
                <h3 class="text-xs font-semibold uppercase tracking-wide text-amber-300">"Agent requests"</h3>
                {move || stale.get().map(|notice| view! {
                    <p role="status" data-testid="agent-request-stale" class="text-sm text-white/70">{notice}</p>
                })}
                <For
                    each=open
                    key=|r| (r.id, r.state)
                    children=move |request| {
                        let id = request.id;
                        let operation = request.operation;
                        let commit = request.commit.clone();
                        let pending = request.state == RequestState::Pending;
                        let authorizable = Signal::derive({
                            let commit = commit.clone();
                            move || may_authorize(operation, &commit, viewed_tip.get().as_deref())
                        });
                        let (yes, no) = (request.clone(), request.clone());
                        view! {
                            <div
                                data-testid="agent-request"
                                data-agent-request-id=id.to_string()
                                tabindex="-1"
                                class=move || if focused() == Some(id) {
                                    "space-y-1 rounded-md outline-none ring-2 ring-teal-300 ring-offset-4 ring-offset-[#12121a]"
                                } else {
                                    "space-y-1"
                                }
                            >
                                <p class="text-sm text-white/80 break-words">
                                    {format!(
                                        "An agent calling itself \u{201c}{}\u{201d} asks to {} for \u{201c}{}\u{201d}.",
                                        request.requested_by,
                                        intended_action(operation),
                                        request.task_title,
                                    )}
                                </p>
                                <p class="text-xs text-white/50">"Commit " <code data-testid="agent-request-commit" class="break-all">{commit}</code></p>
                                {(operation == RequestedOperation::RequestChanges).then(|| {
                                    let proposed = request.feedback.clone().unwrap_or_default();
                                    let initial = proposed.clone();
                                    view! {
                                        <div class="space-y-1">
                                            <p class="text-xs text-white/50">{format!("Review arrival {}. Proposed feedback, which you can edit:", request.arrival)}</p>
                                            <textarea
                                                data-testid="agent-request-feedback"
                                                class="w-full rounded-lg bg-black/30 border border-white/10 p-2 text-sm text-white/80"
                                                rows="4"
                                                prop:value=initial
                                                prop:disabled=!pending
                                                on:input=move |ev| {
                                                    let text = event_target_value(&ev);
                                                    edits.update(|e| { e.insert(id, text); });
                                                }
                                            ></textarea>
                                        </div>
                                    }
                                })}
                                {if pending {
                                    view! {
                                        <div class="flex flex-wrap items-center gap-2">
                                            <button
                                                data-testid="agent-request-authorize"
                                                class="px-3 py-1.5 rounded-lg text-sm bg-green-500/15 text-green-300 hover:bg-green-500/25 disabled:opacity-50"
                                                disabled=move || busy.get() || !authorizable.get()
                                                on:click=move |_| decide(yes.clone(), true)
                                            >
                                                {match operation {
                                                    RequestedOperation::Approve => "Approve changes",
                                                    RequestedOperation::OpenPr => "Authorize once",
                                                    RequestedOperation::RequestChanges => "Send back with feedback",
                                                }}
                                            </button>
                                            <button
                                                data-testid="agent-request-refuse"
                                                class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/70 hover:bg-white/10 disabled:opacity-50"
                                                disabled=move || busy.get()
                                                on:click=move |_| decide(no.clone(), false)
                                            >
                                                "Refuse"
                                            </button>
                                            <Show when=move || !authorizable.get()>
                                                <span class="text-xs text-white/40">"Open the Changes tab on this commit to decide on it."</span>
                                            </Show>
                                        </div>
                                    }.into_any()
                                } else {
                                    view! {
                                        <p class="text-xs text-white/50">"Authorized. The agent can open the pull request once, until the authorization expires."</p>
                                    }.into_any()
                                }}
                            </div>
                        }
                    }
                />
                {move || error.get().map(|message| view! {
                    <p role="alert" data-testid="agent-request-error" class="text-sm text-red-300 break-words">{message}</p>
                })}
            </section>
        </Show>
    }
}

/// Scroll the request into view and give it keyboard focus.
fn reveal_request(id: Uuid) {
    use wasm_bindgen::JsCast;
    let selector = format!("[data-agent-request-id=\"{id}\"]");
    let element = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(&selector).ok().flatten())
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
    if let Some(element) = element {
        element.scroll_into_view();
        let _ = element.focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approving_needs_the_changes_of_that_commit_on_screen() {
        let op = RequestedOperation::Approve;
        assert!(may_authorize(op, "abc", Some("abc")));
        assert!(!may_authorize(op, "abc", Some("def")));
        assert!(!may_authorize(op, "abc", None));
        assert!(may_authorize(RequestedOperation::OpenPr, "abc", None));
        assert!(may_authorize(RequestedOperation::RequestChanges, "abc", Some("abc")));
        assert!(!may_authorize(RequestedOperation::RequestChanges, "abc", Some("def")));
    }

    #[test]
    fn edited_feedback_is_trimmed_and_never_empty() {
        assert_eq!(confirmed_feedback("  fix it \n").as_deref(), Some("fix it"));
        assert_eq!(confirmed_feedback(" \n"), None);
    }

    /// The backend sends the request flattened beside its derived state.
    #[test]
    fn a_backend_request_view_deserializes() {
        let view: AgentRequestView = serde_json::from_value(serde_json::json!({
            "task_id": Uuid::nil(), "task_title": "T", "state": "pending",
            "id": Uuid::nil(), "operation": "open_pr", "commit": "abc", "arrival": 1,
            "requested_by": "agent", "requested_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-01-01T00:30:00Z"
        }))
        .expect("the view deserializes");
        assert_eq!(view.state, RequestState::Pending);
        assert_eq!(view.operation, RequestedOperation::OpenPr);
    }
}
