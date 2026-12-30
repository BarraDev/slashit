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

    let load = move || async move {
        match get_build_integrations(pid.get_value()).await {
            Ok(list) => integrations.set(list),
            Err(e) => error.set(Some(e)),
        }
    };
    if !pid.get_value().is_empty() {
        spawn_local(load());
    }

    let toggle = move |id: String, enabled: bool| {
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match set_build_integration(pid.get_value(), id, enabled).await {
                Ok(list) => integrations.set(list),
                Err(e) => {
                    error.set(Some(e));
                    // Show what the file holds, never the value that was clicked.
                    integrations.set(Vec::new());
                    load().await;
                }
            }
            busy.set(false);
        });
    };

    view! {
        {move || error.get().map(|e| view! {
            <div class="p-3 mt-6 rounded-lg bg-red-500/10 border border-red-500/30 text-red-400 text-sm whitespace-pre-line" data-testid="build-integrations-error">{e}</div>
        })}
        {move || (!integrations.get().is_empty()).then(|| view! {
            <div class="mt-6 space-y-4" data-testid="build-integrations">
                <h2 class="text-lg font-semibold text-white/90">"Build integrations"</h2>
                {integrations.get().into_iter().map(|item| {
                    let id = item.id.clone();
                    let enabled = item.enabled;
                    let can_toggle = item.can_toggle();
                    // On in the file, but not in effect here: neither checked nor clear.
                    let inert = enabled && !item.supported;
                    view! {
                        <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-2" data-testid=format!("build-integration-{}", item.id)>
                            <label class="flex items-start gap-2 text-sm text-white/85">
                                <input type="checkbox" class="mt-0.5" data-testid=format!("build-integration-{}-toggle", item.id)
                                    prop:checked=enabled && !inert
                                    prop:indeterminate=inert
                                    disabled=move || busy.get() || !can_toggle
                                    on:change=move |_| toggle(id.clone(), !enabled) />
                                <span>
                                    <span class="block font-medium">{item.name}{(!item.supported).then_some(" (unsupported here)")}</span>
                                    <span class="block text-xs text-white/50">{item.description}</span>
                                </span>
                            </label>
                            {item.blockers.into_iter().chain(item.warnings).map(|text| view! {
                                <p class="text-xs text-amber-400" data-testid="build-integration-notice">{text}</p>
                            }).collect::<Vec<_>>()}
                        </div>
                    }
                }).collect::<Vec<_>>()}
            </div>
        })}
    }
}
