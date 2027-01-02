// SPDX-License-Identifier: MPL-2.0
//! The build integrations of one project, each with its toggle and what keeps
//! it from working. Nothing is shown for a project no integration applies to.

use crate::models::build_integrations::BuildIntegration;
use crate::services::repository_setup_service::{get_build_integrations, set_build_integration};
use leptos::prelude::*;
use leptos::task::spawn_local;

#[component]
pub fn BuildIntegrations(project_id: String) -> impl IntoView {
    let integrations = RwSignal::new(Vec::<BuildIntegration>::new());
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let pid = StoredValue::new(project_id);

    // The tab can be left while a call is pending, which disposes `pid`: it is
    // read only before an await.
    let load = move |project_id: String| async move {
        match get_build_integrations(project_id).await {
            Ok(list) => integrations.set(list),
            Err(e) => error.set(Some(e)),
        }
    };
    if !pid.get_value().is_empty() {
        spawn_local(load(pid.get_value()));
    }

    let toggle = move |id: String, enabled: bool| {
        busy.set(true);
        error.set(None);
        let project_id = pid.get_value();
        spawn_local(async move {
            match set_build_integration(project_id.clone(), id, enabled).await {
                Ok(list) => integrations.set(list),
                Err(e) => {
                    error.set(Some(e));
                    // Show what the file holds, never the value that was clicked.
                    integrations.set(Vec::new());
                    load(project_id).await;
                }
            }
            busy.set(false);
        });
    };

    let any = Memo::new(move |_| !integrations.with(Vec::is_empty));
    // The row outlives its record's changes, so it reads the current one. A
    // derived signal, not a memo: every answer resets the checkbox, also one
    // equal to what was there before the click.
    let row = move |first: BuildIntegration| {
        let id = first.id.clone();
        let item = Signal::derive(move || {
            integrations.with(|list| list.iter().find(|i| i.id == first.id).cloned()).unwrap_or_else(|| first.clone())
        });
        // On in the file, but not in effect here: neither checked nor clear.
        let inert = move || item.with(|i| i.enabled && !i.supported);
        let toggle_id = id.clone();
        view! {
            <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-2" data-testid=format!("build-integration-{id}")>
                <label class="flex items-start gap-2 text-sm text-white/85">
                    <input type="checkbox" class="mt-0.5" data-testid=format!("build-integration-{id}-toggle")
                        prop:checked=move || item.with(|i| i.enabled) && !inert()
                        prop:indeterminate=inert
                        disabled=move || busy.get() || !item.with(BuildIntegration::can_toggle)
                        on:change=move |_| toggle(toggle_id.clone(), !item.with_untracked(|i| i.enabled)) />
                    <span>
                        <span class="block font-medium">
                            {move || item.with(|i| i.name.clone())}
                            {move || item.with(|i| (!i.supported).then_some(" (unsupported here)"))}
                        </span>
                        <span class="block text-xs text-white/50">{move || item.with(|i| i.description.clone())}</span>
                    </span>
                </label>
                {move || item.with(|i| i.blockers.iter().chain(&i.warnings).map(|text| view! {
                    <p class="text-xs text-amber-400" data-testid="build-integration-notice">{text.clone()}</p>
                }).collect::<Vec<_>>())}
            </div>
        }
    };

    view! {
        {move || error.get().map(|e| view! {
            <div class="p-3 mt-6 rounded-lg bg-red-500/10 border border-red-500/30 text-red-400 text-sm whitespace-pre-line" data-testid="build-integrations-error">{e}</div>
        })}
        {move || any.get().then(|| view! {
            <div class="mt-6 space-y-4" data-testid="build-integrations">
                <h2 class="text-lg font-semibold text-white/90">"Build integrations"</h2>
                <For each=move || integrations.get() key=|item| item.id.clone() children=row />
            </div>
        })}
    }
}
