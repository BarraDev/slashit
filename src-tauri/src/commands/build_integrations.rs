// SPDX-License-Identifier: MPL-2.0
//! A project's build integrations, in its Repository settings.

use crate::build_integrations::{self, BuildIntegration};
use crate::commands::gui_admission::GuiMutation;
use crate::commands::repository_setup::project_and_path;
use std::path::Path;
use uuid::Uuid;

/// The build integrations offered to the project, and their state.
#[tauri::command]
pub async fn get_build_integrations(
    state: tauri::State<'_, crate::AppState>,
    project_id: String,
) -> Result<Vec<BuildIntegration>, String> {
    let project_id = Uuid::parse_str(&project_id).map_err(|e| e.to_string())?;
    let (_, path) = project_and_path(&state, project_id).await?;
    Ok(build_integrations::list(Path::new(&path)).await)
}

/// Turn one integration on or off, on explicit request. It edits the project's
/// own mise configuration and returns the state read back from it.
#[tauri::command]
pub async fn set_build_integration(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    project_id: String,
    integration_id: String,
    enabled: bool,
) -> Result<Vec<BuildIntegration>, String> {
    let project_id = Uuid::parse_str(&project_id).map_err(|e| e.to_string())?;
    // The project is not removed meanwhile. Saves of one file, which several
    // projects can share, are serialized by `set` itself.
    let _gate = state.task.project_gate.write(project_id).await;
    let (_, path) = project_and_path(&state, project_id).await?;
    build_integrations::set(Path::new(&path), &integration_id, enabled).await?;
    Ok(build_integrations::list(Path::new(&path)).await)
}
