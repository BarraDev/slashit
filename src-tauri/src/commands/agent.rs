// SPDX-License-Identifier: MPL-2.0
use crate::domain::{AgentExecution, AgentStatus, AgentLogEntry};
use uuid::Uuid;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

type AgentExecutions = Arc<RwLock<HashMap<Uuid, AgentExecution>>>;
type AgentLogs = Arc<RwLock<HashMap<Uuid, Vec<AgentLogEntry>>>>;

/// The execution and log records the executor owns. The executor and the IPC
/// server share these maps; nothing else writes to them.
#[derive(Clone)]
pub struct AgentState {
    pub executions: AgentExecutions,
    pub logs: AgentLogs,
}

impl AgentState {
    pub fn new() -> Self {
        Self {
            executions: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for AgentState {
    fn default() -> Self {
        Self::new()
    }
}

/// Count provider processes SlashIt is running, without counting an executor
/// coding record twice.
///
/// The executor returns execution ids for the records it inserted itself and
/// separate task ids for provider flows that have no `AgentExecution` record
/// (AI review/fix, PR helpers, and a pre-record coding start). An active record
/// the executor does not own is still counted as-is: it is a provider process
/// nothing else would wait for at quit. A shared helper keeps tray, quit, and
/// IPC status on the same safety rule.
pub(crate) async fn active_agent_count(
    executions: &AgentExecutions,
    executor: Option<&crate::queue::TaskExecutor>,
) -> usize {
    let (executor_execution_ids, executor_task_ids) = match executor {
        Some(executor) => executor.active_agent_owners().await,
        None => (std::collections::HashSet::new(), std::collections::HashSet::new()),
    };
    let unowned_count = executions
        .read()
        .await
        .values()
        .filter(|execution| {
            matches!(
                execution.status,
                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Stopping
            ) && !executor_execution_ids.contains(&execution.id)
        })
        .count();
    // Every executor-owned coding run has an execution id as soon as it is
    // registered, even during the short window before its record exists.
    // Those records are excluded above, so this counts each owned provider
    // exactly once while still covering that pre-record window.
    executor_execution_ids.len() + executor_task_ids.len() + unowned_count
        + executor.map_or(0, crate::queue::TaskExecutor::counted_project_run_count)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClaudeCliStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

/// A read-only status probe under the shared bounded runner. The process tree
/// belongs to the future: it ends on the timeout, and when the caller stops
/// waiting. A non-success result reads as absent.
async fn bounded_probe(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    let run = crate::acp::v1::process::run_bounded(
        &mut command,
        std::time::Duration::from_secs(15),
        64 * 1024,
        std::future::pending::<()>(),
    )
    .await
    .ok()?;
    run.status
        .success()
        .then(|| String::from_utf8_lossy(&run.stdout).trim().to_string())
}

#[tauri::command]
pub async fn check_claude_cli() -> Result<ClaudeCliStatus, String> {
    // Check if claude binary is found
    let path = bounded_probe("which", &["claude"]).await;

    if path.is_none() {
        return Ok(ClaudeCliStatus {
            installed: false,
            version: None,
            path: None,
        });
    }

    // Get version
    let version = bounded_probe("claude", &["--version"]).await;

    Ok(ClaudeCliStatus {
        installed: true,
        version,
        path,
    })
}

/// The models a runtime offers the picker, each labelled with where it came
/// from and how much is known about it. `refresh` runs discovery again.
#[tauri::command]
pub async fn list_runtime_models(
    provider: crate::domain::task::CodingProvider,
    refresh: bool,
) -> Result<crate::agents::model_catalog::ModelCatalog, String> {
    Ok(crate::agents::model_catalog::catalog(provider, refresh).await)
}
