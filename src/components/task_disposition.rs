// SPDX-License-Identifier: MPL-2.0
//! Closing a Task without delivery: a pull request closed unmerged, a
//! cancellation, or a supersession by another pull request.
//!
//! The backend (`close_task_without_delivery`) decides every refusal: a live
//! run, unsettled publication, uncommitted work, a branch that moved. This
//! asks for the reason, shows what the action does and does not do, and
//! applies only what the person confirmed. The Task's branch is preserved and
//! nothing is recorded as delivered, so no dependency on its implementation is
//! satisfied.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::components::toast;
use crate::models::{Task, TaskStatus};

/// Whether `task` links no pull request, so closing it needs no GitHub answer.
pub fn links_no_pr(task: &Task) -> bool {
    task.pr_url.is_none() && !task.external_refs.iter().any(|r| r.is_pr())
}

/// Whether the panel offers anything for `task` when no pull request is
/// involved. Done Tasks are finished and are not closed again.
pub fn offers_unlinked_close(task: &Task) -> bool {
    task.status != TaskStatus::Done && links_no_pr(task)
}

/// What the confirmation tells the person the action does.
pub fn outcome_text(superseded: bool, linked_closed_pr: bool) -> &'static str {
    match (superseded, linked_closed_pr) {
        (true, _) => "The Task is closed as superseded. Nothing is recorded as delivered, its branch is preserved, and approvals are not transferred to the replacement. Tasks that depend on its implementation stay blocked.",
        (false, true) => "The Task is closed because its pull request closed without a merge. Nothing is recorded as delivered and its branch is preserved. Tasks that depend on its implementation stay blocked.",
        (false, false) => "The Task is cancelled. Nothing is recorded as delivered and its branch is preserved. Tasks that depend on its implementation stay blocked.",
    }
}

#[component]
pub fn TaskDispositionPanel(
    task_id: Uuid,
    /// The authoritative pull request closed unmerged, with the head shown;
    /// `None` for a Task that links no pull request.
    pr: Option<(String, Signal<Option<String>>)>,
    apply_task: Callback<Task>,
    refresh_tasks: Callback<()>,
) -> impl IntoView {
    let open = RwSignal::new(false);
    let reason = RwSignal::new(String::new());
    let superseded_by = RwSignal::new(String::new());
    let confirm = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let linked = pr.is_some();
    let (pr_url, head) = pr.unzip();
    let blocked_without_head = move || linked && head.is_some_and(|h| h.with(|h| h.is_none()));

    let submit = Callback::new(move |_| {
        if busy.get_untracked() {
            return;
        }
        confirm.set(false);
        busy.set(true);
        error.set(None);
        let by = superseded_by.get_untracked().trim().to_string();
        let (pr_url, head, reason) = (pr_url.clone(), head.and_then(|h| h.get_untracked()), reason.get_untracked());
        spawn_local(async move {
            match crate::services::pr_service::close_task_without_delivery(
                task_id.to_string(),
                pr_url,
                head,
                reason,
                (!by.is_empty()).then_some(by),
            )
            .await
            {
                Ok(updated) => {
                    apply_task.try_run(updated);
                    refresh_tasks.try_run(());
                    open.try_set(false);
                    toast::success("Task closed without delivery. Its branch is preserved.".to_string());
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    });

    view! {
        <div data-testid="task-drawer-disposition" class="space-y-2 pt-1">
            <Show
                when=move || open.get()
                fallback=move || view! {
                    <button
                        data-testid="task-drawer-disposition-open"
                        class="px-3 py-1.5 rounded-lg text-sm bg-amber-500/15 text-amber-200 hover:bg-amber-500/25"
                        on:click=move |_| open.set(true)
                    >
                        {if linked { "Close without delivery…" } else { "Cancel or supersede…" }}
                    </button>
                }
            >
                <div class="space-y-2">
                    <p class="text-xs text-white/60">
                        {if linked {
                            "The pull request closed without a merge. Closing records that nothing was delivered; the branch and any unique work stay in place."
                        } else {
                            "This Task links no pull request. Cancel it, or name the pull request that replaced it to record it as superseded."
                        }}
                    </p>
                    <textarea
                        data-testid="task-drawer-disposition-reason"
                        class="w-full px-2 py-1 rounded-md text-xs bg-white/5 text-white/90"
                        rows="2"
                        placeholder="Why is this Task closed? (required)"
                        prop:value=move || reason.get()
                        on:input=move |ev| reason.set(event_target_value(&ev))
                    ></textarea>
                    <input
                        data-testid="task-drawer-disposition-superseded-by"
                        class="w-full px-2 py-1 rounded-md text-xs bg-white/5 text-white/90"
                        placeholder="Replacement pull request URL (optional; supersedes)"
                        prop:value=move || superseded_by.get()
                        on:input=move |ev| superseded_by.set(event_target_value(&ev))
                    />
                    <Show when=blocked_without_head>
                        <p class="text-xs text-amber-300">"Refresh the pull request first: GitHub's head commit has not been read yet."</p>
                    </Show>
                    {move || error.get().map(|e| view! {
                        <p data-testid="task-drawer-disposition-error" role="alert" class="text-xs text-red-300 break-words">{e}</p>
                    })}
                    <div class="flex gap-2">
                        <button
                            data-testid="task-drawer-disposition-confirm"
                            class="px-3 py-1.5 rounded-lg text-sm bg-amber-500/15 text-amber-200 hover:bg-amber-500/25 disabled:opacity-50"
                            disabled=move || busy.get() || blocked_without_head() || reason.with(|r| r.trim().is_empty())
                            on:click=move |_| confirm.set(true)
                        >
                            "Review and close…"
                        </button>
                        <button
                            class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/70 hover:bg-white/10"
                            on:click=move |_| open.set(false)
                        >
                            "Back"
                        </button>
                    </div>
                </div>
            </Show>
            {move || {
                let message = outcome_text(!superseded_by.with(|s| s.trim().is_empty()), linked).to_string();
                view! {
                    <crate::components::modals::ConfirmDialog
                        show=Signal::derive(move || confirm.get())
                        set_show=confirm.write_only()
                        title="Close Task without delivery".to_string()
                        message=message
                        confirm_text="Close without delivery".to_string()
                        cancel_text="Cancel".to_string()
                        is_destructive=true
                        confirm_testid="task-drawer-disposition-dialog-confirm".to_string()
                        on_confirm=submit
                        loading=Signal::derive(move || busy.get())
                    />
                }
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_text_never_claims_delivery() {
        for (s, l) in [(true, false), (false, true), (false, false)] {
            let t = outcome_text(s, l);
            assert!(t.contains("Nothing is recorded as delivered"));
            assert!(t.contains("depend"));
        }
    }
}
