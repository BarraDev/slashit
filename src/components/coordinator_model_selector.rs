// SPDX-License-Identifier: MPL-2.0
//! A compact selector for the Project Coordinator's model, shown in the
//! Project Conversation composer.
//!
//! The selector loads Claude models once on mount, reads the Project's saved
//! coordinator_model, and writes changes via `set_coordinator_model`. A live
//! Coordinator run disables the selector: selection applies only to the next
//! invocation, never to a run already in progress.
//!
//! The configured selection is shown separately from the observed provider
//! identity. An unsupported or unavailable model identifier fails truthfully
//! rather than silently substituting another.

use crate::components::model_combobox::{ModelCombobox, PickerOption, PickerState};
use crate::services::{get_coordinator_observed_model, get_project, set_coordinator_model};
use leptos::prelude::*;
use leptos::task::spawn_local;

/// The effective model label shown when no Coordinator model is explicitly
/// configured. The fallback chain in the backend: `coordinator_model` →
/// `agent_config.model` → `"sonnet"`.
const UNSET_LABEL: &str = "Not set — using project fallback";

/// The model identifier stored for the "not set" row that clears the selection.
const UNSET_ID: &str = "";

/// A compact model picker for the Project Coordinator. `project_id` names the
/// Project; `coordinator_live` disables editing while a run is active.
#[component]
pub fn CoordinatorModelSelector(
    #[prop(into)] project_id: String,
    /// True while a Coordinator or Worker run is in progress.
    #[prop(into)]
    coordinator_live: Signal<bool>,
) -> impl IntoView {
    let (selected, set_selected) = signal(UNSET_ID.to_string());
    let (save_error, set_save_error) = signal(None::<String>);
    let (saving, set_saving) = signal(false);

    let (observed, set_observed) = signal(None::<String>);
    let picker = PickerState::new();
    picker.load("claude", false);

    let load_project_id = project_id.clone();
    Effect::new(move |_| {
        let pid = load_project_id.clone();
        spawn_local(async move {
            match get_project(pid).await {
                Ok(Some(project)) => {
                    let _ = set_selected.try_set(project.coordinator_model.unwrap_or_default());
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = set_save_error
                        .try_set(Some(format!("Could not read the Project: {error}")));
                }
            }
        });
    });

    // The observed model is what the provider reported for the last run, so it
    // is read again whenever a run ends.
    let observed_project_id = project_id.clone();
    Effect::new(move |_| {
        let _ = coordinator_live.get();
        let pid = observed_project_id.clone();
        spawn_local(async move {
            if let Ok(model) = get_coordinator_observed_model(pid).await {
                let _ = set_observed.try_set(model);
            }
        });
    });

    let save_project_id = project_id.clone();
    let on_model_change = Callback::new(move |chosen: String| {
        if saving.get_untracked() {
            return;
        }
        set_selected.set(chosen.clone());
        set_saving.set(true);
        set_save_error.set(None);
        let pid = save_project_id.clone();
        spawn_local(async move {
            match set_coordinator_model(pid.clone(), chosen).await {
                Ok(project) => {
                    let _ = set_selected.try_set(project.coordinator_model.unwrap_or_default());
                }
                Err(error) => {
                    // A refused save changed nothing, so show the persisted
                    // selection again rather than the value that was refused.
                    if let Ok(Some(project)) = get_project(pid).await {
                        let _ = set_selected.try_set(project.coordinator_model.unwrap_or_default());
                    }
                    let _ = set_save_error.try_set(Some(error));
                }
            }
            let _ = set_saving.try_set(false);
        });
    });

    view! {
        <div data-testid="coordinator-model-selector" class="mb-2 shrink-0">
            <label for="coordinator-model-input" class="mb-1 block text-xs font-medium text-white/50">
                "Coordinator model"
            </label>
            <ModelCombobox
                id="coordinator-model-input"
                options=Signal::derive(move || {
                    let mut rows = vec![PickerOption::new(UNSET_ID, UNSET_LABEL, "")];
                    rows.extend(picker.options.get());
                    rows
                })
                selected=Signal::derive(move || selected.get())
                on_change=on_model_change
                on_refresh=Callback::new(move |_: ()| picker.load("claude", true))
                refreshable=false
                loading=Signal::derive(move || picker.loading.get())
                error=Signal::derive(move || picker.error.get())
                disabled=Signal::derive(move || coordinator_live.get() || saving.get() || !picker.installed.get())
            />
            {move || (!picker.installed.get()).then(|| view! {
                <p data-testid="coordinator-model-unavailable" class="mt-1 text-xs text-amber-200">
                    "Claude Code is not installed on this machine, so no Coordinator model can be chosen."
                </p>
            })}
            <p data-testid="coordinator-model-identity" class="mt-1 text-xs text-white/50">
                <span data-testid="coordinator-model-configured">{move || {
                    let chosen = selected.get();
                    if chosen.is_empty() { "Configured: not set (project fallback)".to_string() } else { format!("Configured: {chosen}") }
                }}</span>
                " · "
                <span data-testid="coordinator-model-observed">{move || match observed.get() {
                    Some(model) => format!("Last run used: {model}"),
                    None => "Last run used: not observed yet".to_string(),
                }}</span>
            </p>
            {move || save_error.get().map(|message| view! {
                <p data-testid="coordinator-model-error" class="mt-1 text-xs text-red-300">{message}</p>
            })}
        </div>
    }
}
