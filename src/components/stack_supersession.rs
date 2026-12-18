// SPDX-License-Identifier: MPL-2.0
//! The drawer section for a stacked Task in Human Review whose work a merged
//! pull request already delivered: it previews, then records, that the
//! candidate is superseded, so the parent's existing restack (at pull request
//! creation) is no longer blocked by it.
//!
//! The backend (`commands::stack_supersession`) decides everything. This asks
//! for the merged pull request's number, shows the identities and the reasons
//! it would refuse, and applies only what the person confirmed. It publishes,
//! approves and moves nothing.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::components::toast;
use crate::models::Task;
use crate::services::pr_service::{apply_stack_supersession, preview_stack_supersession, StackSupersessionPreview};

/// Whether the section applies to `task` at all.
pub fn relevant(task: &Task) -> bool {
    task.status == crate::models::TaskStatus::HumanReview
        && task.pr_url.is_none()
        && (task.is_stacked() || task.stack_supersession.is_some())
}

#[component]
pub fn StackSupersessionPanel(
    task_id: Uuid,
    #[prop(into)] task: Signal<Option<Task>>,
    /// Read the task list again after the record changed.
    refresh: Callback<()>,
) -> impl IntoView {
    let number = RwSignal::new(String::new());
    let preview = RwSignal::new(None::<StackSupersessionPreview>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);

    // A record names its pull request, so closing and reopening the Drawer
    // leaves the retry (including confirming durability of a recorded
    // supersession) reachable: the number is read back from it.
    Effect::new(move |_| {
        let unfinished = task.with(|t| {
            t.as_ref()
                .and_then(|t| t.stack_supersession.clone())
        });
        if let Some(rec) = unfinished {
            if number.get_untracked().is_empty() {
                number.set(rec.pr_number.to_string());
            }
        }
    });

    let look = move |_| {
        if busy.get_untracked() {
            return;
        }
        let Ok(n) = number.get_untracked().trim().trim_start_matches('#').parse::<u64>() else {
            error.set(Some("Enter the merged pull request's number.".into()));
            return;
        };
        busy.set(true);
        error.set(None);
        preview.set(None);
        spawn_local(async move {
            match preview_stack_supersession(task_id.to_string(), n).await {
                Ok(p) => {
                    preview.try_set(Some(p));
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let apply = move |_| {
        let Some(shown) = preview.get_untracked() else { return };
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match apply_stack_supersession(task_id.to_string(), &shown).await {
                Ok(()) => {
                    preview.try_set(None);
                    toast::success(format!("Recorded as superseded by pull request #{}", shown.pr_number));
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            refresh.try_run(());
            busy.try_set(false);
        });
    };

    let number_row = move || {
        view! {
            <div class="flex gap-2 items-center">
                <input
                    data-testid="task-drawer-supersession-number"
                    class="w-28 px-2 py-1 rounded-md text-xs bg-white/5 text-white/90"
                    placeholder="PR number"
                    prop:value=move || number.get()
                    on:input=move |ev| number.set(event_target_value(&ev))
                />
                <button
                    data-testid="task-drawer-supersession-preview"
                    class="px-2 py-1 rounded-md text-xs bg-white/10 text-white/80 hover:bg-white/15 disabled:opacity-50"
                    disabled=move || busy.get()
                    on:click=look
                >
                    "Check"
                </button>
            </div>
        }
    };

    view! {
        <Show when=move || task.with(|t| t.as_ref().is_some_and(relevant))>
            <section data-testid="task-drawer-supersession" class="rounded-lg border border-white/10 bg-white/[0.03] p-3 space-y-2">
                <h3 class="text-xs font-semibold uppercase tracking-wide text-white/50">"Stacked candidate"</h3>
                {move || match task.with(|t| t.as_ref().and_then(|t| t.stack_supersession.clone())) {
                    Some(rec) if rec.phase == "superseded" => view! {
                        <div data-testid="task-drawer-supersession-recorded" class="space-y-1 text-xs text-white/70 break-words">
                            <p>{format!("Superseded by merged pull request #{} into {}. This Task's own pull request was not delivered, and its approvals are unchanged.", rec.pr_number, rec.target_branch)}</p>
                            <p>{format!("Archived tips: {} and {}", rec.parent_ref, rec.child_ref)}</p>
                            <p>"If saving it could not be confirmed, check it again to confirm."</p>
                        </div>
                        {number_row()}
                    }.into_any(),
                    recorded => view! {
                        <p class="text-xs text-white/70">
                            {if recorded.is_some() {
                                "A supersession was started and not finished. Check it again to resume."
                            } else {
                                "This Task is stacked on a parent whose restack it blocks. If a merged pull request already delivers its work, record that here."
                            }}
                        </p>
                        {number_row()}
                    }.into_any(),
                }}
                {move || error.get().map(|e| view! {
                    <p data-testid="task-drawer-supersession-error" role="alert" class="text-xs text-red-300 whitespace-pre-wrap break-words">{e}</p>
                })}
                {move || preview.get().map(|p| {
                    let ready = p.can_apply;
                    view! {
                        <div data-testid="task-drawer-supersession-preview-result" class="space-y-2 text-xs text-white/80 break-words">
                            {if ready {
                                view! {
                                    <ul class="list-disc pl-5 space-y-1">
                                        <li>{format!("Pull request #{} is merged into {} at {}.", p.pr_number, p.target_branch.clone().unwrap_or_default(), p.merge_commit.clone().unwrap_or_default())}</li>
                                        <li>{format!("It holds every path this Task changed ({}), exactly as its tip does.", p.covered_paths.join(", "))}</li>
                                        <li>{format!("Both tips are saved in create-only references: the parent's {} and this Task's {}.", p.parent_tip.clone().unwrap_or_default(), p.child_tip.clone().unwrap_or_default())}</li>
                                        <li>"Both Tasks, Checkouts, branches and approvals stay as they are. Nothing is published, approved or moved to Done. The parent's pull request creation may then restack."</li>
                                    </ul>
                                    <button
                                        data-testid="task-drawer-supersession-apply"
                                        class="px-2 py-1 rounded-md text-xs font-medium bg-amber-400/20 text-amber-100 hover:bg-amber-400/30 disabled:opacity-50"
                                        disabled=move || busy.get()
                                        on:click=apply
                                    >
                                        "Confirm: record as superseded"
                                    </button>
                                }.into_any()
                            } else {
                                view! {
                                    <ul data-testid="task-drawer-supersession-refusals" class="list-disc pl-5 space-y-1 text-amber-200">
                                        {p.refusals.iter().map(|r| view! { <li>{r.clone()}</li> }).collect_view()}
                                    </ul>
                                    <p>"Nothing was changed."</p>
                                }.into_any()
                            }}
                        </div>
                    }
                })}
            </section>
        </Show>
    }
}
