// SPDX-License-Identifier: MPL-2.0
//! The public pull request description, shown and editable before a pull
//! request is created. The text is read from the backend's preview, which
//! never draws on the Task's internal instructions; saving stores the
//! person's text apart from them.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::models::Task;
use crate::services::pr_service::{
    generate_pr_description, preview_pr_description, set_task_pr_description, PrDescriptionPreview,
};

/// Whether the draft differs from what the backend last showed or saved.
pub fn is_dirty(shown: &str, draft: &str) -> bool {
    shown.trim() != draft.trim()
}

#[component]
pub fn PrDescriptionEditor(
    task_id: Uuid,
    apply_task: Callback<Task>,
    /// Mirrors whether the shown description was prepared for another commit.
    #[prop(optional)]
    stale_out: Option<RwSignal<bool>>,
) -> impl IntoView {
    let shown = RwSignal::new(String::new());
    let draft = RwSignal::new(String::new());
    let loaded = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let stale = RwSignal::new(false);
    let generated = RwSignal::new(false);
    let preparing = RwSignal::new(false);
    if let Some(out) = stale_out {
        Effect::new(move |_| {
            out.try_set(stale.get());
        });
    }

    let show = move |p: PrDescriptionPreview| {
        shown.try_set(p.text.clone());
        draft.try_set(p.text);
        stale.try_set(p.stale);
        generated.try_set(p.generated);
        error.try_set(None);
    };

    let load = move || {
        spawn_local(async move {
            match preview_pr_description(task_id.to_string()).await {
                Ok(p) => show(p),
                Err(e) => {
                    // Manual authoring stays possible with an empty draft.
                    error.try_set(Some(format!("The description preview is unavailable: {e}")));
                }
            }
            loaded.try_set(true);
        });
    };
    load();

    // Only a click starts the agent. Failure leaves the editable fallback.
    let prepare = move |_| {
        if busy.get_untracked() || preparing.get_untracked() {
            return;
        }
        preparing.set(true);
        spawn_local(async move {
            match generate_pr_description(task_id.to_string(), true).await {
                Ok(p) => show(p),
                Err(e) => {
                    error.try_set(Some(format!(
                        "No description was prepared: {e} You can write the description below."
                    )));
                }
            }
            preparing.try_set(false);
        });
    };

    let save = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let text = draft.get_untracked();
        spawn_local(async move {
            match set_task_pr_description(task_id.to_string(), Some(text)).await {
                Ok(task) => {
                    if let Some(t) = task {
                        apply_task.run(t);
                    }
                    shown.try_set(draft.get_untracked());
                    error.try_set(None);
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    let reset = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        spawn_local(async move {
            match set_task_pr_description(task_id.to_string(), None).await {
                Ok(task) => {
                    if let Some(t) = task {
                        apply_task.run(t);
                    }
                    load();
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };

    view! {
        <div data-testid="pr-description-editor" class="space-y-2">
            <label class="block text-xs text-white/50" for="pr-description">
                "Public pull request description. This is exactly what is published; the Task's own instructions are not."
            </label>
            <textarea
                id="pr-description"
                data-testid="pr-description"
                rows="6"
                class="w-full rounded-lg bg-black/40 border border-white/10 p-2 text-sm text-white/85 focus:outline-none focus:border-emerald-400/50"
                prop:value=move || draft.get()
                disabled=move || !loaded.get()
                on:input=move |ev| draft.set(event_target_value(&ev))
            ></textarea>
            <div class="flex gap-2">
                <button
                    data-testid="pr-description-save"
                    class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/80 hover:bg-white/10 disabled:opacity-50"
                    disabled=move || busy.get() || !loaded.get() || !is_dirty(&shown.get(), &draft.get())
                    on:click=save
                >
                    "Save description"
                </button>
                <button
                    data-testid="pr-description-prepare"
                    class="px-3 py-1.5 rounded-lg text-sm bg-emerald-500/20 text-emerald-100 hover:bg-emerald-500/30 disabled:opacity-50"
                    disabled=move || busy.get() || preparing.get() || !loaded.get()
                    on:click=prepare
                >
                    {move || if preparing.get() { "Preparing…" } else if is_dirty("", &shown.get()) { "Prepare again (replaces this text)" } else { "Prepare description" }}
                </button>
                <button
                    data-testid="pr-description-reset"
                    class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/60 hover:bg-white/10 disabled:opacity-50"
                    disabled=move || busy.get() || !loaded.get()
                    on:click=reset
                >
                    "Use default"
                </button>
            </div>
            {move || stale.get().then(|| view! {
                <p data-testid="pr-description-stale" class="text-xs text-amber-200/80">
                    "This description was prepared for an earlier commit. A pull request will not be opened with it: use \"Prepare again\" to replace it, edit and save it, or use the default. Your code approval is not affected."
                </p>
            })}
            {move || (generated.get() && !stale.get()).then(|| view! {
                <p class="text-xs text-white/50">"Prepared from the current changes. Edit it if you wish; it is published as shown."</p>
            })}
            {move || (is_dirty(&shown.get(), &draft.get())).then(|| view! {
                <p data-testid="pr-description-unsaved" class="text-xs text-amber-200/80">
                    "Unsaved edits are not published. Save the description before you create the pull request."
                </p>
            })}
            {move || error.get().map(|e| view! {
                <p data-testid="pr-description-error" class="text-xs text-red-300 break-words">{e}</p>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::is_dirty;

    #[test]
    fn dirty_ignores_surrounding_whitespace_only() {
        assert!(!is_dirty("Fixes #2", "  Fixes #2\n"));
        assert!(is_dirty("Fixes #2", "Mine\n\nFixes #2"));
        assert!(is_dirty("", "Mine"));
    }
}
