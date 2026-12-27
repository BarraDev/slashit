// SPDX-License-Identifier: MPL-2.0
//! Agent requests waiting for a person, shown on Board cards and List rows.
//!
//! Which requests are pending is the backend's answer
//! (`list_pending_agent_requests`), read again on a timer because a request
//! arrives from outside the app and leaves it by expiry or a moved branch.
//! A chip only opens the Task drawer on its request; deciding stays there.

use std::collections::HashMap;

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::services::agent_request_service::{
    list_pending_agent_requests, AgentRequestView, RequestState, RequestedOperation,
};

const POLL_MS: u32 = 3_000;

/// The board's pending requests, and the request its drawer was opened for.
/// Provided by the board, above the Board/List switch, so both survive it.
#[derive(Clone, Copy)]
pub struct PendingRequests {
    by_task: RwSignal<HashMap<Uuid, Vec<AgentRequestView>>>,
    /// The request the drawer was opened to show, if it was opened by a chip.
    pub focused: RwSignal<Option<Uuid>>,
    /// Open the drawer on `(task, request)`.
    open: Callback<(Uuid, Uuid)>,
    /// Reads started, and the newest one applied: a slow older answer never
    /// replaces a newer one.
    reads: StoredValue<(u64, u64)>,
    /// Reads not yet answered.
    unanswered: StoredValue<u32>,
}

impl PendingRequests {
    pub fn new(focused: RwSignal<Option<Uuid>>, open: Callback<(Uuid, Uuid)>) -> Self {
        Self {
            by_task: RwSignal::new(HashMap::new()),
            focused,
            open,
            reads: StoredValue::new((0, 0)),
            unanswered: StoredValue::new(0),
        }
    }

    /// Keep reading for as long as the current owner lives.
    pub fn poll(self) {
        self.refresh();
        let timer = StoredValue::new_local(Some(gloo_timers::callback::Interval::new(
            POLL_MS,
            move || {
                // The backend reads Git to answer, so a slow repository must
                // not collect one more read every tick.
                if self.unanswered.try_get_value() == Some(0) {
                    self.refresh();
                }
            },
        )));
        on_cleanup(move || timer.dispose());
    }

    /// Read now. A failed read keeps what is shown: opening a request reads it
    /// again, and deciding one is checked by the backend.
    pub fn refresh(self) {
        let Some(ticket) = self.reads.try_update_value(|(started, _)| {
            *started += 1;
            *started
        }) else {
            return;
        };
        self.unanswered.try_update_value(|n| *n += 1);
        spawn_local(async move {
            let answer = list_pending_agent_requests().await;
            self.unanswered.try_update_value(|n| *n -= 1);
            let Ok(list) = answer else {
                return;
            };
            let newest = self.reads.try_update_value(|(_, applied)| {
                let newest = ticket > *applied;
                *applied = (*applied).max(ticket);
                newest
            });
            if newest == Some(true) {
                self.replace(list);
            }
        });
    }

    /// Take `list` as everything that is pending now.
    pub fn replace(self, list: Vec<AgentRequestView>) {
        let next = group(list);
        if self.by_task.try_with_untracked(|old| *old != next) == Some(true) {
            self.by_task.try_set(next);
        }
    }

    /// Whether `task_id` has a pending request. Tracked.
    pub fn has(self, task_id: Uuid) -> bool {
        self.by_task.with(|m| m.contains_key(&task_id))
    }

    /// The pending requests of `task_id`. Tracked.
    pub fn of(self, task_id: Uuid) -> Vec<AgentRequestView> {
        self.by_task.with(|m| m.get(&task_id).cloned().unwrap_or_default())
    }
}

fn group(list: Vec<AgentRequestView>) -> HashMap<Uuid, Vec<AgentRequestView>> {
    let mut grouped: HashMap<Uuid, Vec<AgentRequestView>> = HashMap::new();
    for request in list {
        if request.state == RequestState::Pending {
            grouped.entry(request.task_id).or_default().push(request);
        }
    }
    grouped
}

/// What the chip says: a pull request needs a person's authorization, the
/// other two ask for a decision about the changes.
pub fn chip_label(operation: RequestedOperation) -> &'static str {
    match operation {
        RequestedOperation::OpenPr => "Authorize PR?",
        RequestedOperation::Approve => "Agent asks to approve",
        RequestedOperation::RequestChanges => "Agent asks for changes",
    }
}

/// What the drawer says when it was opened for a request that is not waiting
/// for a person any more. `None` while it still is.
pub fn stale_notice(state: Option<RequestState>) -> Option<&'static str> {
    match state {
        Some(RequestState::Pending) => None,
        Some(RequestState::Refused) => Some("The request you opened was already refused."),
        Some(RequestState::Expired) => Some("The request you opened has expired."),
        Some(RequestState::Invalidated) => Some(
            "The request you opened was cancelled: the task or its branch is no longer what it names.",
        ),
        Some(
            RequestState::Approved
            | RequestState::Confirmed
            | RequestState::Authorized
            | RequestState::Used,
        ) => Some("The request you opened was already answered."),
        None => Some("The request you opened no longer exists."),
    }
}

/// One button per pending request of a task, on its card or row.
#[component]
pub fn RequestChips(task_id: Uuid) -> impl IntoView {
    use_context::<PendingRequests>().map(|pending| {
        view! {
            // Keyed by request, so a click never lands on another request.
            <For
                each=move || pending.of(task_id)
                key=|r| r.id
                children=move |request| {
                    let id = request.id;
                    let label = chip_label(request.operation);
                    let title = format!("{label} \u{2014} open this request");
                    view! {
                        <button
                            type="button"
                            data-testid="task-request-chip"
                            data-request-id=id.to_string()
                            class="inline-flex items-center px-1.5 py-0.5 rounded-md border border-teal-400/40 bg-teal-500/15 text-[10px] font-semibold text-teal-200 hover:bg-teal-500/25 outline-none focus-visible:ring-2 focus-visible:ring-teal-300"
                            title=title
                            on:click=move |e: web_sys::MouseEvent| {
                                e.stop_propagation();
                                pending.open.run((task_id, id));
                            }
                        >
                            {label}
                        </button>
                    }
                }
            />
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn request(task: u128, id: u128, operation: &str, state: &str) -> AgentRequestView {
        serde_json::from_value(serde_json::json!({
            "task_id": Uuid::from_u128(task), "task_title": "T", "state": state,
            "id": Uuid::from_u128(id), "operation": operation, "commit": "abc",
            "requested_by": "agent",
        }))
        .unwrap()
    }

    #[test]
    fn only_pending_requests_are_kept_and_each_under_its_own_task() {
        let grouped = group(vec![
            request(1, 10, "open_pr", "pending"),
            request(1, 11, "approve", "pending"),
            request(2, 20, "request_changes", "pending"),
            request(3, 30, "open_pr", "authorized"),
            request(3, 31, "approve", "refused"),
            request(3, 32, "approve", "expired"),
            request(3, 33, "approve", "invalidated"),
        ]);
        let ids = |task: u128| {
            grouped[&Uuid::from_u128(task)].iter().map(|r| r.id.as_u128()).collect::<Vec<_>>()
        };
        assert_eq!(grouped.len(), 2);
        assert_eq!(ids(1), [10, 11]);
        assert_eq!(ids(2), [20]);
    }

    #[test]
    fn only_a_pending_request_opens_without_a_stale_notice() {
        assert_eq!(stale_notice(Some(RequestState::Pending)), None);
        for (state, words) in [
            (Some(RequestState::Refused), "refused"),
            (Some(RequestState::Expired), "expired"),
            (Some(RequestState::Invalidated), "cancelled"),
            (Some(RequestState::Approved), "answered"),
            (Some(RequestState::Used), "answered"),
            (None, "no longer exists"),
        ] {
            assert!(stale_notice(state).unwrap().contains(words), "{state:?}");
        }
    }

    /// Renders the chips of one task as a card or row would.
    fn render(list: Vec<AgentRequestView>, task: u128) -> String {
        use leptos::tachys::view::RenderHtml;
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let pending = PendingRequests::new(RwSignal::new(None), Callback::new(|_| {}));
            pending.replace(list);
            provide_context(pending);
            view! { <RequestChips task_id=Uuid::from_u128(task) /> }.to_html()
        })
    }

    #[test]
    fn a_rendered_chip_names_its_own_request_and_clears_when_it_leaves() {
        let list = vec![request(1, 10, "open_pr", "pending"), request(2, 20, "approve", "pending")];
        let html = render(list, 1);
        assert!(html.contains(&Uuid::from_u128(10).to_string()), "{html}");
        assert!(!html.contains(&Uuid::from_u128(20).to_string()), "{html}");
        assert!(html.contains("Authorize PR?"), "{html}");
        for state in ["refused", "expired", "invalidated", "authorized"] {
            let html = render(vec![request(1, 10, "open_pr", state)], 1);
            assert!(!html.contains("task-request-chip"), "{state}: {html}");
        }
        assert!(!render(Vec::new(), 1).contains("task-request-chip"));
    }
}
