// SPDX-License-Identifier: MPL-2.0
use leptos::prelude::*;
use leptos::callback::Callback;
use leptos::task::spawn_local;
use wasm_bindgen::JsCast;
use crate::models::{Task, TaskStatus};
use crate::services::{delete_task, enqueue_task, promoted_message, run_queued_task, reorder_task, create_pr, EnqueueOutcome, RunNowOutcome};
use crate::components::kanban::column_title;
use crate::components::toast;
use uuid::Uuid;

/// Props for the context menu
#[component]
pub fn TaskContextMenu(
    #[prop(into)] show: Signal<bool>,
    set_show: WriteSignal<bool>,
    #[prop(into)] position: Signal<(i32, i32)>,
    #[prop(into)] task: Signal<Option<Task>>,
    on_edit: Callback<Task>,
    on_delete: Callback<Uuid>,
    on_move: Callback<(Task, TaskStatus)>,
    /// Apply a task record a command returned, superseding older reads.
    apply_task: Callback<Task>,
    on_pr_created: Callback<Task>,
    on_analyze_pr_comments: Callback<Task>,
    on_private_email_pr_error: Callback<Task>,
    /// Ask for confirmation before a task leaves Human Review for Done.
    on_request_close: Callback<Task>,
) -> impl IntoView {
    let (show_move_submenu, set_show_move_submenu) = signal(false);
    // Deleting asks first: the first click only opens the confirmation.
    let (confirm_delete, set_confirm_delete) = signal(false);
    Effect::new(move |_| {
        if !show.get() {
            set_confirm_delete.set(false);
        }
    });
    
    // Close menu when clicking outside
    let menu_ref = NodeRef::<leptos::html::Div>::new();
    
    // Handle escape key to close
    Effect::new(move |_| {
        if show.get() {
            let handler = wasm_bindgen::closure::Closure::wrap(Box::new(move |e: web_sys::KeyboardEvent| {
                if e.key() == "Escape" {
                    set_show.set(false);
                }
            }) as Box<dyn Fn(_)>);
            
            if let Some(window) = web_sys::window() {
                let _ = window.add_event_listener_with_callback("keydown", handler.as_ref().unchecked_ref());
                handler.forget();
            }
        }
    });

    let on_edit_click = {
        move |_: web_sys::MouseEvent| {
            if let Some(t) = task.get() {
                on_edit.run(t);
                set_show.set(false);
            }
        }
    };

    let on_delete_request = move |_: web_sys::MouseEvent| set_confirm_delete.set(true);
    let on_delete_cancel = move |_: web_sys::MouseEvent| set_confirm_delete.set(false);

    let on_delete_click = {
        move |_: web_sys::MouseEvent| {
            if let Some(t) = task.get() {
                let task_id = t.id;
                let task_title = t.title.clone();

                spawn_local(async move {
                    match delete_task(task_id.to_string()).await {
                        Ok(true) => {
                            toast::success(format!("Task '{}' deleted", task_title));
                            on_delete.run(task_id);
                        }
                        Ok(false) => {
                            toast::error("Task not found: nothing was deleted".to_string());
                        }
                        Err(e) => {
                            toast::error(format!("Failed to delete: {}", e));
                        }
                    }
                    set_show.set(false);
                });
            }
        }
    };

    let on_add_to_queue_click = {
        move |_: web_sys::MouseEvent| {
            if let Some(t) = task.get() {
                let task_clone = t.clone();

                spawn_local(async move {
                    // The same enqueue the drawer's Start and Retry make,
                    // expecting the task where this card showed it.
                    let seen_in = task_clone.status.clone();
                    match enqueue_task(task_clone.id.to_string(), seen_in).await {
                        Ok(EnqueueOutcome::Queued(queued)) => {
                            toast::success(format!("'{}' added to queue", task_clone.title));
                            on_move.run((queued, TaskStatus::Queue));
                        }
                        // The card was behind: nothing was changed. Show the
                        // task where it really is.
                        Ok(EnqueueOutcome::AlreadyMoved(current)) => {
                            toast::info(format!(
                                "'{}' was not queued: it is already in {}",
                                task_clone.title,
                                column_title(&current.status)
                            ));
                            apply_task.run(current);
                        }
                        Ok(EnqueueOutcome::Missing) => toast::error("This task no longer exists".to_string()),
                        Err(e) => toast::error(format!("Failed to add to queue: {e}")),
                    }
                    set_show.set(false);
                });
            }
        }
    };

    // Run now, for the task this menu was opened for, when it is queued. A
    // direct click, not a move-to, so running a queued task does not need
    // drag-and-drop or the nested submenu.
    // Set while a Run now request is in flight, so a second click on the same
    // open menu does not send a second request.
    let run_now_pending = RwSignal::new(false);
    let on_run_now_click = {
        move |_: web_sys::MouseEvent| {
            if run_now_pending.get_untracked() {
                return;
            }
            if let Some(t) = task.get() {
                let task_clone = t.clone();
                run_now_pending.set(true);

                spawn_local(async move {
                    // The queue column is the column this menu showed the
                    // task in; a stale view is answered with the task as it
                    // is now, not with a second promotion.
                    match run_queued_task(task_clone.id.to_string(), task_clone.status.clone()).await {
                        Ok(RunNowOutcome::Promoted(task)) => {
                            toast::success(promoted_message(&task.title));
                            // The backend's record is the promotion: it is
                            // already In Progress, so no second move is sent,
                            // and the pre-click record is not applied over it.
                            apply_task.run(task);
                        }
                        // Nothing was changed: show the task where it really is.
                        Ok(RunNowOutcome::NotQueued(current)) => {
                            toast::info(format!(
                                "'{}' is not in the queue; it is in {}",
                                task_clone.title,
                                column_title(&current.status)
                            ));
                            apply_task.run(current);
                        }
                        Ok(RunNowOutcome::Missing) => toast::error("This task no longer exists".to_string()),
                        Err(e) => toast::error(format!("Could not run the task: {e}")),
                    }
                    run_now_pending.set(false);
                    set_show.set(false);
                });
            }
        }
    };

    let create_move_handler = move |status: TaskStatus| {
        let set_show = set_show;
        let on_move = on_move;
        move |_: web_sys::MouseEvent| {
            if let Some(t) = task.get() {
                // Done from Human Review closes the task without merging it;
                // the board asks first.
                if t.status == TaskStatus::HumanReview && status == TaskStatus::Done {
                    set_show.set(false);
                    on_request_close.run(t);
                    return;
                }
                let task_clone = t.clone();
                let status = status.clone();
                let on_move = on_move;
                let set_show = set_show;
                
                spawn_local(async move {
                    match reorder_task(task_clone.id.to_string(), Some(status.clone()), 0).await {
                        Ok(Some(updated)) => {
                            toast::success(format!("Moved to {}", column_title(&status)));
                            on_move.run((updated, status));
                        }
                        _ => {
                            toast::error("Failed to move task".to_string());
                        }
                    }
                    set_show.set(false);
                });
            }
        }
    };

    // Use static array instead of Vec to avoid move issues
    const STATUSES: [(TaskStatus, &str, &str); 6] = [
        (TaskStatus::Backlog, "Backlog", "📋"),
        (TaskStatus::Queue, "Queue", "⏳"),
        (TaskStatus::InProgress, "In Progress", "🔨"),
        (TaskStatus::AiReview, "AI Review", "🤖"),
        (TaskStatus::HumanReview, "Human Review", "👀"),
        (TaskStatus::Done, "Done", "✅"),
    ];

    view! {
        <Show when=move || show.get()>
            // Backdrop to close menu
            <div 
                class="fixed inset-0 z-40"
                on:click=move |_| set_show.set(false)
                on:contextmenu=move |e| {
                    e.prevent_default();
                    set_show.set(false);
                }
            ></div>
            
            // Menu
            <div
                node_ref=menu_ref
                class="fixed z-50 min-w-[180px] py-1.5 bg-[#1a1a24] border border-white/10 rounded-lg shadow-2xl animate-fade-in"
                style=move || {
                    let (x, y) = position.get();
                    // Clamp to viewport bounds
                    let max_x = web_sys::window()
                        .and_then(|w| w.inner_width().ok())
                        .and_then(|w| w.as_f64())
                        .unwrap_or(1920.0) as i32 - 200;
                    let max_y = web_sys::window()
                        .and_then(|w| w.inner_height().ok())
                        .and_then(|h| h.as_f64())
                        .unwrap_or(1080.0) as i32 - 300;
                    let clamped_x = x.min(max_x).max(0);
                    let clamped_y = y.min(max_y).max(0);
                    format!("left: {}px; top: {}px;", clamped_x, clamped_y)
                }
            >
                // Edit
                <button
                    data-testid="task-menu-edit"
                    class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center gap-2 transition-colors"
                    on:click=on_edit_click
                >
                    <svg class="w-4 h-4 text-white/50" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M11 5H6a2 2 0 00-2 2v11a2 2 0 002 2h11a2 2 0 002-2v-5m-1.414-9.414a2 2 0 112.828 2.828L11.828 15H9v-2.828l8.586-8.586z" />
                    </svg>
                    "Edit Task"
                </button>

                // Add to Queue
                <button
                    class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center gap-2 transition-colors"
                    on:click=on_add_to_queue_click
                >
                    <svg class="w-4 h-4 text-white/50" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                        <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 6v6m0 0v6m0-6h6m-6 0H6" />
                    </svg>
                    "Add to Queue"
                </button>

                // Run now: only when the task this menu is about is queued.
                {
                    let on_run_now_click = on_run_now_click;
                    move || {
                        let is_queued = task.get().as_ref().is_some_and(|t| t.status == TaskStatus::Queue);
                        is_queued.then(|| view! {
                            <button
                                data-testid="task-menu-run-now"
                                class="w-full px-3 py-2 text-left text-sm text-blue-300 hover:bg-white/10 flex items-center gap-2 transition-colors"
                                disabled=move || run_now_pending.get()
                                on:click=on_run_now_click
                            >
                                <svg class="w-4 h-4 text-blue-400/70" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M5 3l14 9-14 9V3z" />
                                </svg>
                                "Run now"
                            </button>
                        })
                    }
                }

                // Move to submenu
                <div 
                    data-testid="task-menu-move-to"
                    class="relative"
                    on:mouseenter=move |_| set_show_move_submenu.set(true)
                    on:mouseleave=move |_| set_show_move_submenu.set(false)
                >
                    <button
                        class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center justify-between transition-colors"
                    >
                        <span class="flex items-center gap-2">
                            <svg class="w-4 h-4 text-white/50" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M17 8l4 4m0 0l-4 4m4-4H3" />
                            </svg>
                            "Move to"
                        </span>
                        <svg class="w-3 h-3 text-white/40" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                            <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M9 5l7 7-7 7" />
                        </svg>
                    </button>
                    
                    // Submenu
                    <Show when=move || show_move_submenu.get()>
                        <div class="absolute left-full top-0 ml-1 min-w-[160px] py-1.5 bg-[#1a1a24] border border-white/10 rounded-lg shadow-2xl">
                            {STATUSES.iter().map(|(status, label, icon)| {
                                let status = status.clone();
                                let handler = create_move_handler(status.clone());
                                let testid = format!("task-menu-move-{}", format!("{status:?}").to_lowercase());
                                view! {
                                    <button
                                        data-testid=testid
                                        class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center gap-2 transition-colors"
                                        on:click=handler
                                    >
                                        <span class="text-xs">{*icon}</span>
                                        {*label}
                                    </button>
                                }
                            }).collect::<Vec<_>>()}
                        </div>
                    </Show>
                </div>

                // Create PR (only for Done or approved Human Review tasks without a PR)
                {
                    let set_show = set_show;
                    let on_create_pr = move |_: leptos::ev::MouseEvent| {
                        if let Some(t) = task.get() {
                            let mut task_after_create = t.clone();
                            let task_id = t.id.to_string();
                            set_show.set(false);
                            spawn_local(async move {
                                match create_pr(task_id).await {
                                    Ok(url) => {
                                        task_after_create.pr_url = Some(url.clone());
                                        task_after_create.status = TaskStatus::PrCreated;
                                        on_pr_created.run(task_after_create);
                                        toast::success(format!("PR linked: {}", url));
                                    }
                                    Err(e) => {
                                        if e.contains("GH007") || e.contains("private email address") {
                                            on_private_email_pr_error.run(task_after_create);
                                        } else {
                                            toast::error(format!("Failed to find or create PR: {}", e));
                                        }
                                    }
                                }
                            });
                        }
                    };
                    move || {
                        let can_create_pr = task.get().map(|t| {
                            // In Human Review a pull request follows an
                            // approval, which the drawer records.
                            (t.status == TaskStatus::Done
                                || (t.status == TaskStatus::HumanReview && t.human_review.is_approved()))
                                && t.pr_url.is_none()
                                && !t.external_refs.iter().any(|r| r.is_pr())
                        }).unwrap_or(false);

                        can_create_pr.then(|| view! {
                            <button
                                class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center gap-2 transition-colors"
                                on:click=on_create_pr
                            >
                                <svg class="w-4 h-4 text-white/50" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M10 6H6a2 2 0 00-2 2v10a2 2 0 002 2h10a2 2 0 002-2v-4M14 4h6m0 0v6m0-6L10 14" />
                                </svg>
                                "Find/Create PR"
                            </button>
                        })
                    }
                }

                // Analyze PR comments before applying fixes
                {
                    let set_show = set_show;
                    let on_analyze = move |_: leptos::ev::MouseEvent| {
                        if let Some(t) = task.get() {
                            set_show.set(false);
                            on_analyze_pr_comments.run(t);
                        }
                    };
                    move || {
                        let has_pr = task.get().map(|t| {
                            t.pr_url.is_some() || t.external_refs.iter().any(|r| r.is_pr())
                        }).unwrap_or(false);

                        has_pr.then(|| view! {
                            <button
                                class="w-full px-3 py-2 text-left text-sm text-white/80 hover:bg-white/10 flex items-center gap-2 transition-colors"
                                data-testid="task-menu-analyze-pr"
                                on:click=on_analyze
                            >
                                <svg class="w-4 h-4 text-white/50" fill="none" viewBox="0 0 24 24" stroke="currentColor">
                                    <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M9 5h6m-6 4h6m-6 4h4m5 8H6a2 2 0 01-2-2V5a2 2 0 012-2h7l5 5v11a2 2 0 01-2 2z" />
                                </svg>
                                "Review PR comments"
                            </button>
                        })
                    }
                }

                // Divider
                <div class="my-1.5 border-t border-white/5"></div>

                // Delete, after an explicit confirmation naming the Task.
                <Show
                    when=move || confirm_delete.get()
                    fallback=move || view! {
                        <button
                            data-testid="task-menu-delete"
                            class="w-full px-3 py-2 text-left text-sm text-red-400 hover:bg-red-500/10 flex items-center gap-2 transition-colors"
                            on:click=on_delete_request
                        >
                            "Delete Task"
                        </button>
                    }
                >
                    <div class="px-3 py-2 space-y-2" data-testid="task-menu-delete-prompt">
                        <p class="text-xs text-red-300 max-w-[220px] whitespace-normal">
                            {move || format!(
                                "Delete '{}' and its checkout? A running or unsafe-to-remove Task is refused. This cannot be undone.",
                                task.get().map(|t| t.title).unwrap_or_default()
                            )}
                        </p>
                        <div class="flex gap-2">
                            <button
                                data-testid="task-menu-delete-confirm"
                                class="px-2 py-0.5 rounded bg-red-500 hover:bg-red-600 text-white text-xs font-medium"
                                on:click=on_delete_click
                            >
                                "Confirm Delete"
                            </button>
                            <button
                                data-testid="task-menu-delete-cancel"
                                class="px-2 py-0.5 rounded bg-white/10 hover:bg-white/20 text-white/70 text-xs"
                                on:click=on_delete_cancel
                            >
                                "Cancel"
                            </button>
                        </div>
                    </div>
                </Show>
            </div>
        </Show>
    }
}

/// 3-dot menu button icon
#[component]
pub fn MoreVerticalIcon(#[prop(into, optional)] class: String) -> impl IntoView {
    view! {
        <svg class=format!("w-4 h-4 {}", class) fill="none" viewBox="0 0 24 24" stroke="currentColor">
            <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 5v.01M12 12v.01M12 19v.01M12 6a1 1 0 110-2 1 1 0 010 2zm0 7a1 1 0 110-2 1 1 0 010 2zm0 7a1 1 0 110-2 1 1 0 010 2z" />
        </svg>
    }
}
