// SPDX-License-Identifier: MPL-2.0
use crate::commands::gui_admission::{GuiMutation, GuiSettlement};
use crate::domain::AgentLogEntry;
use uuid::Uuid;

#[tauri::command]
pub async fn execute_task(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<(), String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let executor = state.executor.get()
        .ok_or("Executor not initialized")?;
    executor.execute_task(task_id).await
}

#[tauri::command]
pub async fn stop_task_execution(
    _gui: GuiSettlement,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<(), String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let executor = state.executor.get()
        .ok_or("Executor not initialized")?;
    executor.stop_task(task_id).await
}

#[tauri::command]
pub async fn get_execution_status(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Option<String>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let tasks = state.task.tasks.read().await;
    Ok(tasks.get(&task_id).map(|t| format!("{:?}", t.phase)))
}

#[tauri::command]
pub async fn get_task_run(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<crate::queue::executor::TaskRunSnapshot, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let executor = state.executor.get()
        .ok_or("Executor not initialized")?;
    Ok(executor.task_run(task_id).await)
}

#[tauri::command]
pub async fn get_task_output(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Vec<AgentLogEntry>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let executor = state.executor.get()
        .ok_or("Executor not initialized")?;
    Ok(executor.get_task_output(task_id).await)
}

/// The runs SlashIt owns right now. Read when the board opens; the
/// `run_state` agent events keep it current after that.
#[tauri::command]
pub async fn get_live_runs(
    state: tauri::State<'_, crate::AppState>,
) -> Result<Vec<crate::queue::executor::LiveRun>, String> {
    let executor = state.executor.get()
        .ok_or("Executor not initialized")?;
    Ok(executor.live_runs().await)
}
