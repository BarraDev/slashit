// SPDX-License-Identifier: MPL-2.0
use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::services::resource_recovery_service::{self, ResourceHold};

#[component]
pub fn ResourceRecovery() -> impl IntoView {
    let holds = RwSignal::new(None::<Vec<ResourceHold>>);
    let error = RwSignal::new(None::<String>);
    let loading = RwSignal::new(false);
    let refresh = move || {
        loading.set(true);
        spawn_local(async move {
            match resource_recovery_service::list().await {
                Ok(records) => {
                    holds.set(Some(records));
                    error.set(None);
                }
                Err(reason) => error.set(Some(reason)),
            }
            loading.set(false);
        });
    };
    refresh();

    view! {
        <section class="space-y-3 rounded-xl border border-amber-400/20 bg-amber-400/[0.04] p-4">
            <div class="flex items-start justify-between gap-4">
                <div>
                    <h3 class="font-medium text-white/90">"Unresolved execution resources"</h3>
                    <p class="mt-1 text-sm text-white/50">"These resources remain protected until managed cleanup is verified or you explicitly accept the recorded residual risk. Acceptance does not confirm process termination."</p>
                </div>
                <button class="shrink-0 rounded-md bg-white/10 px-3 py-2 text-sm text-white/80" disabled=move || loading.get() on:click=move |_| refresh()>"Refresh"</button>
            </div>
            {move || error.get().map(|reason| view! { <p role="alert" class="text-sm text-red-300">{reason}</p> })}
            {move || match holds.get() {
                None => view! { <p role="status" class="text-sm text-white/50">"Loading resource holds…"</p> }.into_any(),
                Some(records) if records.is_empty() => view! { <p class="text-sm text-white/50">"No unresolved resource holds."</p> }.into_any(),
                Some(records) => view! {
                    <ul class="space-y-3">
                        {records.into_iter().map(|hold| {
                            let accepted = RwSignal::new(false);
                            let decision_id = Uuid::new_v4();
                            let hold_for_accept = hold.clone();
                            let refresh = refresh.clone();
                            let hold_id = hold.id;
                            view! {
                                <li data-testid=format!("resource-recovery-hold-{hold_id}") class="space-y-2 rounded-lg border border-white/10 bg-black/10 p-3">
                                    <p class="break-all font-mono text-xs text-white/80">{hold.resource_path.clone()}</p>
                                    <p class="text-xs text-white/50">{format!("Operation {} · {:?} · output {:?} · managed termination {}", hold.operation_id, hold.reason, hold.output, if hold.termination_confirmed { "confirmed" } else { "unconfirmed" })}</p>
                                    <label class="flex items-start gap-2 text-xs text-amber-200/90">
                                        <input data-testid=format!("resource-recovery-acknowledge-{hold_id}") type="checkbox" class="mt-0.5" on:change=move |event| {
                                            let checked = event_target_checked(&event);
                                            accepted.set(checked);
                                        } />
                                        <span>"I accept the residual risk for this exact resource hold. This records my decision and does not verify that an external process has ended."</span>
                                    </label>
                                    <button data-testid=format!("resource-recovery-accept-{hold_id}") class="rounded-md bg-amber-500/20 px-3 py-2 text-sm text-amber-100 disabled:opacity-40" disabled=move || !accepted.get() on:click=move |_| {
                                        let hold = hold_for_accept.clone();
                                        let refresh = refresh.clone();
                                        spawn_local(async move {
                                            match resource_recovery_service::accept(&hold, decision_id).await {
                                                Ok(()) => refresh(),
                                                Err(reason) => error.set(Some(reason)),
                                            }
                                        });
                                    }>
                                        "Accept residual risk for this hold"
                                    </button>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                }.into_any(),
            }}
        </section>
    }
}

fn event_target_checked(event: &leptos::ev::Event) -> bool {
    use wasm_bindgen::JsCast;
    event
        .target()
        .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        .is_some_and(|input| input.checked())
}
