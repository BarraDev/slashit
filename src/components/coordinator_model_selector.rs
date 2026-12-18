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

/// Starts the error of a save that was published but not confirmed durable.
/// The backend writes the same text (`COORDINATOR_MODEL_UNCONFIRMED_PREFIX` in
/// `commands/project.rs`, pinned by a test there).
pub const UNCONFIRMED_PREFIX: &str = "[coordinator-model-unconfirmed] ";

/// The model identifier stored for the "not set" row that clears the selection.
const UNSET_ID: &str = "";

/// The Coordinator model the selector shows, and the last value the backend
/// confirmed as the Project's saved model.
///
/// Every save and every load carries a ticket taken from `version`. A save
/// advances the version, so a load or readback that started before it is stale
/// and cannot overwrite the newer result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    /// The last persisted value the backend reported, or `None` when none was read.
    confirmed: Option<String>,
    /// What the composer shows: the confirmed value, or a choice awaiting its save.
    shown: String,
    version: u64,
    /// True from the start of a save until it is confirmed or refused. Retry
    /// and Send are blocked meanwhile; the flag changes in the same update as
    /// the selection, so there is no window between the two.
    pending: bool,
    /// True when a save was published but not confirmed durable. The effective
    /// model is unknown until a readback resolves it; `pending` stays set, so
    /// Send and every Retry stay blocked meanwhile.
    unresolved: bool,
}

impl ModelSelection {
    /// The ticket a load must present to apply its result.
    pub fn ticket(&self) -> u64 {
        self.version
    }

    /// Shows `chosen` while it is saved and returns the ticket the save must present.
    pub fn begin_save(&mut self, chosen: String) -> u64 {
        self.version += 1;
        self.shown = chosen;
        self.pending = true;
        self.unresolved = false;
        self.version
    }

    /// The save was published but not confirmed durable: the file may hold the
    /// chosen model or, after a crash, the previous one. Nothing is confirmed
    /// and the selection stays pending until a readback calls [`Self::confirm`].
    pub fn hold_unresolved(&mut self, ticket: u64) -> bool {
        if ticket != self.version {
            return false;
        }
        self.confirmed = None;
        self.unresolved = true;
        self.pending = true;
        true
    }

    /// Whether the effective model is unknown after a published, unconfirmed save.
    pub fn is_unresolved(&self) -> bool {
        self.unresolved
    }

    /// Records the Project's persisted model. Returns false, changing nothing,
    /// when a newer save has started since `ticket` was taken.
    pub fn confirm(&mut self, ticket: u64, model: String) -> bool {
        if ticket != self.version {
            return false;
        }
        self.confirmed = Some(model.clone());
        self.shown = model;
        self.pending = false;
        self.unresolved = false;
        true
    }

    /// A save was refused, so nothing changed: show the last confirmed value
    /// again, never the refused one. With no confirmed value, nothing is shown.
    pub fn refuse(&mut self, ticket: u64) -> bool {
        if ticket != self.version {
            return false;
        }
        self.shown = self.confirmed.clone().unwrap_or_default();
        self.pending = false;
        self.unresolved = false;
        true
    }

    /// Whether a save is awaiting its result.
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// The value the composer shows as selected.
    pub fn shown(&self) -> &str {
        &self.shown
    }

    /// Whether the Project's persisted model has been read from the backend.
    pub fn is_confirmed(&self) -> bool {
        self.confirmed.is_some()
    }

    /// The last persisted model the backend confirmed, or `None` when none was
    /// read. A pending or unresolved selection never changes this value.
    pub fn confirmed(&self) -> Option<&str> {
        self.confirmed.as_deref()
    }
}

/// A compact model picker for the Project Coordinator. `project_id` names the
/// Project; `coordinator_live` disables editing while a run is active.
#[component]
pub fn CoordinatorModelSelector(
    #[prop(into)] project_id: String,
    /// True while a Coordinator or Worker run is in progress.
    #[prop(into)]
    coordinator_live: Signal<bool>,
    /// Set while a selection is saved and not yet confirmed. The composer must not
    /// send meanwhile: the turn would start on the model being replaced.
    pending: WriteSignal<bool>,
) -> impl IntoView {
    let state = RwSignal::new(ModelSelection::default());
    let (save_error, set_save_error) = signal(None::<String>);
    // Mirrors the selection's pending flag into the composer's guard right after
    // every change to it, never later.
    let sync_pending = move || {
        let _ = pending.try_set(
            state
                .try_with_untracked(ModelSelection::is_pending)
                .unwrap_or(false),
        );
    };
    on_cleanup(move || {
        let _ = pending.try_set(false);
    });

    let (observed, set_observed) = signal(None::<String>);
    let picker = PickerState::new();
    picker.load("claude", false);

    let load_project_id = project_id.clone();
    Effect::new(move |_| {
        let pid = load_project_id.clone();
        let ticket = state.with_untracked(ModelSelection::ticket);
        spawn_local(async move {
            match get_project(pid).await {
                Ok(Some(project)) => {
                    let model = project.coordinator_model.unwrap_or_default();
                    let _ = state.try_update(|s| s.confirm(ticket, model));
                    sync_pending();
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

    // Reads the Project back to resolve a save that was published but not
    // confirmed durable. Only a successful read releases Send and Retry.
    let read_back = {
        let pid = project_id.clone();
        Callback::new(move |ticket: u64| {
            let pid = pid.clone();
            spawn_local(async move {
                match get_project(pid).await {
                    Ok(Some(project)) => {
                        let model = project.coordinator_model.unwrap_or_default();
                        if state
                            .try_update(|s| s.confirm(ticket, model))
                            .unwrap_or(false)
                        {
                            let _ = set_save_error.try_set(None);
                        }
                    }
                    Ok(None) => {
                        let _ = set_save_error.try_set(Some("The saved Coordinator model could not be read: the Project was not found. Sending stays blocked.".to_string()));
                    }
                    Err(error) => {
                        let _ = set_save_error.try_set(Some(format!("The saved Coordinator model could not be read: {error} Sending stays blocked.")));
                    }
                }
                sync_pending();
            });
        })
    };

    let save_project_id = project_id.clone();
    let on_model_change = Callback::new(move |chosen: String| {
        if state.with_untracked(ModelSelection::is_pending) {
            return;
        }
        let ticket = state
            .try_update(|s| s.begin_save(chosen.clone()))
            .unwrap_or_default();
        sync_pending();
        set_save_error.set(None);
        let pid = save_project_id.clone();
        spawn_local(async move {
            match set_coordinator_model(pid.clone(), chosen).await {
                Ok(project) => {
                    let model = project.coordinator_model.unwrap_or_default();
                    let _ = state.try_update(|s| s.confirm(ticket, model));
                    sync_pending();
                }
                Err(error) if error.starts_with(UNCONFIRMED_PREFIX) => {
                    // Published, not durable: keep the model unconfirmed and
                    // blocked, and let the readback decide what is effective.
                    let _ = state.try_update(|s| s.hold_unresolved(ticket));
                    sync_pending();
                    let message = error.trim_start_matches(UNCONFIRMED_PREFIX).to_string();
                    let _ = set_save_error.try_set(Some(message));
                    // try_run: the selector may have been disposed while the save was in flight.
                    let _ = read_back.try_run(ticket);
                }
                Err(error) => {
                    // Not published: nothing changed. Show the last confirmed value
                    // at once, then read the Project back as a separate best-effort step.
                    let _ = state.try_update(|s| s.refuse(ticket));
                    sync_pending();
                    let message = match get_project(pid).await {
                        Ok(Some(project)) => {
                            let model = project.coordinator_model.unwrap_or_default();
                            let _ = state.try_update(|s| s.confirm(ticket, model));
                            error
                        }
                        Ok(None) => format!("{error} The saved Coordinator model could not be read: the Project was not found."),
                        Err(read_error) => format!("{error} The saved Coordinator model could not be read: {read_error}"),
                    };
                    let _ = set_save_error.try_set(Some(message));
                }
            }
        });
    });

    let options = Signal::derive(move || {
        let mut rows = vec![PickerOption::new(UNSET_ID, UNSET_LABEL, "")];
        // Without Claude Code no model can be chosen, but an override can still be cleared.
        if !picker.installed.get() {
            return rows;
        }
        // `default` is the unset choice, which the row above already offers; the
        // backend refuses it as a Coordinator model.
        rows.extend(
            picker
                .options
                .get()
                .into_iter()
                .filter(|option| option.id != "default"),
        );
        rows
    });

    view! {
        <div data-testid="coordinator-model-selector" class="mb-2 shrink-0">
            <label for="coordinator-model-input" class="mb-1 block text-xs font-medium text-white/50">
                "Coordinator model"
            </label>
            <ModelCombobox
                id="coordinator-model-input"
                options=options
                selected=Signal::derive(move || state.with(|s| s.shown().to_string()))
                on_change=on_model_change
                on_refresh=Callback::new(move |_: ()| picker.load("claude", true))
                refreshable=false
                loading=Signal::derive(move || picker.loading.get())
                error=Signal::derive(move || picker.error.get())
                disabled=Signal::derive(move || coordinator_live.get() || state.with(ModelSelection::is_pending))
            />
            {move || (!picker.installed.get()).then(|| view! {
                <p data-testid="coordinator-model-unavailable" class="mt-1 text-xs text-amber-200">
                    "Claude Code is not installed on this machine, so no Coordinator model can be chosen. An existing choice can still be cleared."
                </p>
            })}
            <p data-testid="coordinator-model-identity" class="mt-1 text-xs text-white/50">
                <span data-testid="coordinator-model-configured">{move || state.with(|s| {
                    if s.is_unresolved() {
                        "Configured: unconfirmed (the save is not confirmed durable)".to_string()
                    } else {
                        match s.confirmed() {
                            None => "Configured: not read from the Project".to_string(),
                            Some("") => "Configured: not set (project fallback)".to_string(),
                            Some(model) => format!("Configured: {model}"),
                        }
                    }
                })}</span>
                {move || state.with(|s| s.is_pending().then(|| {
                    let chosen = if s.shown().is_empty() { "not set (project fallback)" } else { s.shown() }.to_string();
                    view! {
                        " · "
                        <span data-testid="coordinator-model-pending" class="text-amber-200">
                            {format!("Pending selection: {chosen} (not confirmed yet)")}
                        </span>
                    }
                }))}
                " · "
                <span data-testid="coordinator-model-observed">{move || match observed.get() {
                    Some(model) => format!("Last run used: {model}"),
                    None => "Last run used: not observed yet".to_string(),
                }}</span>
            </p>
            {move || save_error.get().map(|message| view! {
                <p data-testid="coordinator-model-error" class="mt-1 text-xs text-red-300">{message}</p>
            })}
            {move || state.with(ModelSelection::is_unresolved).then(|| view! {
                <button
                    type="button"
                    data-testid="coordinator-model-recheck"
                    class="mt-1 text-xs text-white/70 underline"
                    on:click=move |_| {
                        let _ = read_back.try_run(state.with_untracked(ModelSelection::ticket));
                    }
                >
                    "Check the saved Coordinator model"
                </button>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A selection whose persisted model `model` was read at load.
    fn loaded(model: &str) -> ModelSelection {
        let mut selection = ModelSelection::default();
        let ticket = selection.ticket();
        assert!(selection.confirm(ticket, model.to_string()));
        selection
    }

    #[test]
    fn a_successful_save_shows_and_confirms_the_saved_model() {
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert_eq!(selection.shown(), "haiku");
        assert!(selection.confirm(ticket, "haiku".to_string()));
        assert_eq!(selection.shown(), "haiku");
    }

    /// The refused-save regression: the refused value is replaced at once by the last confirmed one.
    #[test]
    fn a_refused_save_restores_the_last_confirmed_selection() {
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("gpt-4".to_string());
        assert!(selection.refuse(ticket));
        assert_eq!(selection.shown(), "sonnet");
    }

    /// A refused save whose readback fails shows the confirmed value and never the refused one.
    #[test]
    fn a_refused_save_with_failed_readback_keeps_the_confirmed_selection() {
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("gpt-4".to_string());
        assert!(selection.refuse(ticket));
        // The readback returned an error, so nothing is confirmed.
        assert_eq!(selection.shown(), "sonnet");
        assert!(selection.is_confirmed());
    }

    /// A refused save whose readback finds no Project keeps the confirmed selection.
    #[test]
    fn a_refused_save_with_missing_project_keeps_the_confirmed_selection() {
        let mut selection = loaded("opus");
        let ticket = selection.begin_save("gpt-4".to_string());
        assert!(selection.refuse(ticket));
        assert_eq!(selection.shown(), "opus");
    }

    /// Without any confirmed value a refusal must not invent one, and the
    /// configured model is reported as not read.
    #[test]
    fn a_refused_save_before_any_load_shows_no_model_and_is_unconfirmed() {
        let mut selection = ModelSelection::default();
        let ticket = selection.begin_save("gpt-4".to_string());
        assert!(selection.refuse(ticket));
        assert_eq!(selection.shown(), "");
        assert!(!selection.is_confirmed());
    }

    /// While a save is pending, the confirmed value stays the last one saved;
    /// the pending choice is only what the composer shows.
    #[test]
    fn a_pending_selection_does_not_replace_the_confirmed_configuration() {
        let mut selection = loaded("sonnet");
        let _ticket = selection.begin_save("haiku".to_string());
        assert!(selection.is_pending());
        assert_eq!(selection.confirmed(), Some("sonnet"));
        assert_eq!(selection.shown(), "haiku");
    }

    /// An unresolved save has no confirmed configuration to show, and the
    /// unconfirmed choice is not promoted to one.
    #[test]
    fn an_unresolved_save_leaves_no_confirmed_configuration() {
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert!(selection.hold_unresolved(ticket));
        assert_eq!(selection.confirmed(), None);
        assert_eq!(selection.shown(), "haiku");
    }

    /// A load that started before a save must not overwrite the newer selection.
    #[test]
    fn a_stale_load_does_not_overwrite_a_newer_selection() {
        let mut selection = ModelSelection::default();
        let load_ticket = selection.ticket();
        let save_ticket = selection.begin_save("haiku".to_string());
        assert!(!selection.confirm(load_ticket, "sonnet".to_string()));
        assert_eq!(selection.shown(), "haiku");
        assert!(selection.confirm(save_ticket, "haiku".to_string()));
    }

    /// Retry is blocked from the moment a save starts until it succeeds.
    #[test]
    fn retry_is_blocked_while_a_save_is_pending_and_allowed_after_success() {
        use crate::components::conversation_composer::can_retry;
        let mut selection = loaded("sonnet");
        assert!(can_retry(false, selection.is_pending()));
        let ticket = selection.begin_save("haiku".to_string());
        assert!(!can_retry(false, selection.is_pending()));
        assert!(selection.confirm(ticket, "haiku".to_string()));
        assert!(can_retry(false, selection.is_pending()));
    }

    /// Retry is blocked while a save is pending and allowed after it is refused,
    /// on the last confirmed model.
    #[test]
    fn retry_is_blocked_while_a_save_is_pending_and_allowed_after_refusal() {
        use crate::components::conversation_composer::can_retry;
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("gpt-4".to_string());
        assert!(!can_retry(false, selection.is_pending()));
        assert!(selection.refuse(ticket));
        assert!(can_retry(false, selection.is_pending()));
        assert_eq!(selection.shown(), "sonnet");
    }

    /// A stale result neither releases nor blocks a newer pending save.
    #[test]
    fn a_stale_result_leaves_the_newer_pending_save_pending() {
        let mut selection = loaded("sonnet");
        let first = selection.begin_save("opus".to_string());
        let _second = selection.begin_save("haiku".to_string());
        assert!(!selection.refuse(first));
        assert!(selection.is_pending());
    }

    /// A refusal from an earlier save must not undo a later save's selection.
    #[test]
    fn a_stale_refusal_does_not_undo_a_newer_save() {
        let mut selection = loaded("sonnet");
        let first = selection.begin_save("gpt-4".to_string());
        let second = selection.begin_save("opus".to_string());
        assert!(!selection.refuse(first));
        assert_eq!(selection.shown(), "opus");
        assert!(selection.confirm(second, "opus".to_string()));
    }

    /// A published but unconfirmed save keeps the model unconfirmed and blocks
    /// Send and Retry; the refused-save restore must not happen.
    #[test]
    fn a_published_unconfirmed_save_stays_unconfirmed_and_blocks_retry_and_send() {
        use crate::components::conversation_composer::can_retry;
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert!(selection.hold_unresolved(ticket));
        assert!(selection.is_unresolved());
        assert!(!selection.is_confirmed());
        assert!(selection.is_pending(), "the pending flag is the Send guard");
        assert!(!can_retry(false, selection.is_pending()));
        assert_eq!(
            selection.shown(),
            "haiku",
            "the prior selection is not restored"
        );
    }

    /// A successful readback resolves the effective configuration and releases the guards.
    #[test]
    fn a_successful_readback_resolves_an_unconfirmed_save() {
        use crate::components::conversation_composer::can_retry;
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert!(selection.hold_unresolved(ticket));
        assert!(selection.confirm(ticket, "haiku".to_string()));
        assert!(!selection.is_unresolved());
        assert!(selection.is_confirmed());
        assert_eq!(selection.shown(), "haiku");
        assert!(can_retry(false, selection.is_pending()));
    }

    /// A failed readback changes nothing, so no Send or Retry is admitted on stale configuration.
    #[test]
    fn a_failed_readback_cannot_admit_send_or_retry() {
        use crate::components::conversation_composer::can_retry;
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert!(selection.hold_unresolved(ticket));
        // The readback failed: neither confirm nor refuse is called.
        assert!(selection.is_pending());
        assert!(selection.is_unresolved());
        assert!(!can_retry(false, selection.is_pending()));
        assert_ne!(selection.shown(), "sonnet");
    }

    /// A refusal (NotPublished) restores the prior selection and is not unresolved.
    #[test]
    fn a_not_published_refusal_restores_the_prior_selection() {
        let mut selection = loaded("sonnet");
        let ticket = selection.begin_save("haiku".to_string());
        assert!(selection.refuse(ticket));
        assert!(!selection.is_unresolved());
        assert_eq!(selection.shown(), "sonnet");
    }

    /// A stale unresolved result cannot hold a newer save.
    #[test]
    fn a_stale_unresolved_result_is_ignored() {
        let mut selection = loaded("sonnet");
        let first = selection.begin_save("opus".to_string());
        let _second = selection.begin_save("haiku".to_string());
        assert!(!selection.hold_unresolved(first));
        assert!(!selection.is_unresolved());
    }
}
