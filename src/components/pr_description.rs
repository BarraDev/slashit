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
    /// Mirrors whether the shown description was prepared for another commit:
    /// `None` until the backend has confirmed it (loading, or preview failed).
    #[prop(optional)]
    stale_out: Option<RwSignal<Option<bool>>>,
) -> impl IntoView {
    let shown = RwSignal::new(String::new());
    let draft = RwSignal::new(String::new());
    let loaded = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let stale = RwSignal::new(false);
    let confirmed = RwSignal::new(false);
    let generated = RwSignal::new(false);
    let preparing = RwSignal::new(false);
    if let Some(out) = stale_out {
        Effect::new(move |_| {
            out.try_set(confirmed.get().then(|| stale.get()));
        });
    }

    let show = move |p: PrDescriptionPreview| {
        shown.try_set(p.text.clone());
        draft.try_set(p.text);
        stale.try_set(p.stale);
        confirmed.try_set(true);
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
                    // The backend clears the stale binding on a person's edit;
                    // reload so its answer, not the old preview, drives the UI.
                    stale.try_set(false);
                    generated.try_set(false);
                    confirmed.try_set(true);
                    load();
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

/// Rendered tests: run in a browser (`wasm-pack test --headless --chrome`).
/// `window.__TAURI__` is replaced by an in-page fake backend that follows the
/// real contracts (edit and reset clear the binding; prepare rebinds to the
/// approved commit). Nothing reaches GitHub: no command here publishes.
#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) mod rendered {
    use super::*;
    use crate::components::task_review::{description_known_stale, persisted_description_stale};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    wasm_bindgen_test_configure!(run_in_browser);

    const APPROVED: &str = "48bb2171";

    /// `mode`: "stale" (bound to an older commit) or "preview_error".
    fn install_fake_backend(mode: &str) {
        let js = format!(
            r#"(function(mode) {{
              var st = {{ bound: mode === 'stale' ? '7e63906d' : null, text: 'Old text', approved: '{APPROVED}', calls: [] }};
              var prev = function() {{ return {{ text: st.text, generated: !!st.bound, stale: !!st.bound && st.bound !== st.approved }}; }};
              window.__fake = st;
              window.__TAURI__ = {{ event: {{ listen: function() {{ return Promise.resolve(); }} }}, core: {{ invoke: function(cmd, args) {{
                st.calls.push(cmd);
                if (cmd === 'preview_pr_description') {{
                  return mode === 'preview_error' ? Promise.reject('preview failed') : Promise.resolve(prev());
                }}
                if (cmd === 'generate_pr_description') {{ st.bound = st.approved; st.text = 'Fresh text'; return Promise.resolve(prev()); }}
                if (cmd === 'set_task_pr_description') {{ st.bound = null; st.text = args.text == null ? 'Default text' : args.text; return Promise.resolve(null); }}
                return Promise.reject('unexpected command ' + cmd);
              }} }} }};
            }})('{mode}')"#
        );
        js_sys::eval(&js).unwrap();
    }

    pub(crate) fn q(sel: &str) -> Option<web_sys::HtmlElement> {
        web_sys::window().unwrap().document().unwrap().query_selector(sel).unwrap().map(|e| e.unchecked_into())
    }
    fn calls() -> String {
        js_sys::eval("window.__fake.calls.join(',')").unwrap().as_string().unwrap()
    }
    /// Polls until `ready` holds, for at most 2 s, then fails with `what`.
    pub(crate) async fn wait_for(what: &str, ready: impl Fn() -> bool) {
        for _ in 0..200 {
            if ready() {
                return;
            }
            gloo_timers::future::TimeoutFuture::new(10).await;
        }
        panic!("timed out waiting for {what}");
    }
    fn present(sel: &str) -> bool {
        q(sel).is_some()
    }
    fn absent(sel: &str) -> bool {
        q(sel).is_none()
    }

    /// Mounts the editor beside the parent's retry gate, as the Failed branch does.
    fn mount(persisted_for: Option<&'static str>) -> RwSignal<Option<bool>> {
        let host = web_sys::window().unwrap().document().unwrap().create_element("div").unwrap();
        host.set_attribute("data-test-host", "").unwrap();
        web_sys::window().unwrap().document().unwrap().body().unwrap().append_child(&host).unwrap();
        let out = RwSignal::new(None::<bool>);
        let persisted = RwSignal::new(persisted_description_stale(persisted_for, Some(APPROVED)));
        std::mem::forget(leptos::mount::mount_to(host.unchecked_into(), move || {
            view! {
                <PrDescriptionEditor task_id=Uuid::nil() apply_task=Callback::new(|_| ()) stale_out=out />
                <Show when=move || !description_known_stale(out.get(), persisted.get())>
                    <button data-testid="human-review-retry-pr">"Retry Create PR"</button>
                </Show>
            }
        }));
        out
    }
    pub(crate) fn click(sel: &str) {
        q(sel).unwrap().click();
    }
    pub(crate) fn cleanup() {
        // Remove only our hosts: the test runner keeps its output in <body>.
        let hosts = web_sys::window().unwrap().document().unwrap().query_selector_all("[data-test-host]").unwrap();
        for i in 0..hosts.length() {
            hosts.item(i).unwrap().unchecked_into::<web_sys::Element>().remove();
        }
    }

    const RETRY: &str = "[data-testid=human-review-retry-pr]";
    const STALE: &str = "[data-testid=pr-description-stale]";

    #[wasm_bindgen_test]
    async fn stale_description_is_explained_and_retry_is_hidden() {
        install_fake_backend("stale");
        mount(Some("7e63906d"));
        // Loading: the persisted binding already withholds the futile retry.
        assert!(absent(RETRY));
        wait_for("the stale notice", || present(STALE)).await;
        assert!(present("[data-testid=pr-description-editor]"));
        assert!(absent(RETRY));
        cleanup();
    }

    #[wasm_bindgen_test]
    async fn a_failed_preview_does_not_make_a_stale_description_look_fresh() {
        install_fake_backend("preview_error");
        mount(Some("7e63906d"));
        wait_for("the preview error", || present("[data-testid=pr-description-error]")).await;
        assert!(absent(RETRY));
        cleanup();
    }

    #[wasm_bindgen_test]
    async fn saving_an_edit_clears_the_warning_and_restores_retry_without_remount() {
        install_fake_backend("stale");
        mount(Some("7e63906d"));
        wait_for("the stale notice", || present(STALE)).await;
        let area: web_sys::HtmlTextAreaElement = q("[data-testid=pr-description]").unwrap().unchecked_into();
        area.set_value("Mine");
        area.dispatch_event(&web_sys::Event::new("input").unwrap()).unwrap();
        wait_for("an enabled save", || q("[data-testid=pr-description-save]").is_some_and(|b| !b.has_attribute("disabled"))).await;
        click("[data-testid=pr-description-save]");
        wait_for("retry restored", || present(RETRY)).await;
        assert!(absent(STALE));
        assert!(calls().ends_with("set_task_pr_description,preview_pr_description"), "{}", calls());
        assert_eq!(js_sys::eval("window.__fake.approved").unwrap().as_string().unwrap(), APPROVED);
        cleanup();
    }

    #[wasm_bindgen_test]
    async fn prepare_again_rebinds_to_the_approved_commit_and_clears_stale() {
        install_fake_backend("stale");
        mount(Some("7e63906d"));
        wait_for("the stale notice", || present(STALE)).await;
        click("[data-testid=pr-description-prepare]");
        wait_for("retry restored", || present(RETRY)).await;
        assert!(absent(STALE));
        assert_eq!(js_sys::eval("window.__fake.bound").unwrap().as_string().unwrap(), APPROVED);
        cleanup();
    }

    #[wasm_bindgen_test]
    async fn use_default_clears_the_binding_and_stale() {
        install_fake_backend("stale");
        mount(Some("7e63906d"));
        wait_for("the stale notice", || present(STALE)).await;
        click("[data-testid=pr-description-reset]");
        wait_for("retry restored", || present(RETRY)).await;
        assert!(absent(STALE));
        assert!(js_sys::eval("window.__fake.bound").unwrap().is_null());
        cleanup();
    }
}
