// SPDX-License-Identifier: MPL-2.0
use tauri::State;
use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::{AppState, resource_recovery::ResourceHoldRecord};

#[tauri::command]
pub fn list_resource_recovery_holds(state: State<'_, AppState>) -> Vec<ResourceHoldRecord> {
    state.resource_recovery.unresolved()
}

#[tauri::command]
pub fn accept_resource_recovery_risk(
    _gui: GuiMutation,
    state: State<'_, AppState>,
    hold_id: Uuid,
    expected_resource_path: String,
    decision_id: Uuid,
) -> Result<ResourceHoldRecord, String> {
    state
        .resource_recovery
        .accept_residual_risk(hold_id, &expected_resource_path, decision_id)
        .map_err(|error| format!("Could not resolve resource hold: {error:#}"))
}
