// SPDX-License-Identifier: MPL-2.0
//! The provider-neutral boundary between `TaskExecutor` and a coding agent run.
//!
//! The executor starts a run, subscribes to its events, waits for it, reads
//! its result and kills it through [`CodingRunner`]. It never names a provider
//! type. Claude Code is the only provider in this module; another provider
//! becomes another variant here, with the same events and the same run
//! operations.
//!
//! Building the run's configuration is still provider-specific
//! ([`ClaudeRunConfig`]). Moving that behind this boundary belongs to the next
//! provider integration, once a second provider states what it needs.

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::opencode_run::{OpenCodeRunConfig, OpenCodeRunner};
use super::provider_lease::ProviderLease;
use super::runner::{ClaudeRunConfig, ClaudeRunner, LaunchError};

/// Events a coding run emits while it executes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CodingRunEvent {
    /// Session initialized
    #[serde(rename = "system_init")]
    SystemInit { session_id: String, model: Option<String>, message: Option<String> },
    /// A provider system event that is not a session start (a status report, a
    /// notice between turns): it stays observable on the stream, but it is not
    /// an initialization and it claims no model — there is no model field to
    /// read one from. `summary` is a bounded one-line description the runner
    /// derives from `subtype` alone, never a provider payload.
    #[serde(rename = "system_notice")]
    SystemNotice { subtype: String, summary: String },
    /// Partial text output (streaming)
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    /// Agent is using a tool
    #[serde(rename = "tool_use")]
    ToolUse { tool: String, input: Option<serde_json::Value> },
    /// Full assistant message received
    #[serde(rename = "assistant_message")]
    AssistantMessage { content: serde_json::Value },
    /// Final result
    #[serde(rename = "result")]
    Result { session_id: String, text: String, is_error: bool },
    /// Error during execution
    #[serde(rename = "error")]
    Error { message: String },
}

/// A running coding agent, whichever provider runs it.
///
/// Each method forwards to the provider's run with the same meaning. See
/// [`ClaudeRunner`] for what each one guarantees.
pub enum CodingRunner {
    Claude(ClaudeRunner),
    OpenCode(OpenCodeRunner),
}

impl CodingRunner {
    pub async fn start_claude_for_task(
        config: ClaudeRunConfig,
        lease: Option<ProviderLease>,
        task_id: uuid::Uuid,
        recovery: std::sync::Arc<crate::resource_recovery::ResourceRecovery>,
        register: impl FnOnce(crate::process_tree::ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        ClaudeRunner::start_leased_registered_for_task(config, lease, task_id, recovery, register)
            .await
            .map(Self::Claude)
    }

    pub async fn start_claude_for_task_with_admission(
        config: ClaudeRunConfig,
        lease: Option<ProviderLease>,
        task_id: uuid::Uuid,
        admission: crate::acp::v1::process::TaskResourceAdmission,
        register: impl FnOnce(crate::process_tree::ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        ClaudeRunner::start_leased_registered_for_task_with_admission(
            config, lease, task_id, admission, register,
        )
        .await
        .map(Self::Claude)
    }

    /// Start an OpenCode run over ACP. `register`
    /// receives the process owner as soon as the process exists.
    pub async fn start_opencode(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        register: impl FnOnce(crate::process_tree::ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        OpenCodeRunner::start_registered(config, lease, register)
            .await
            .map(Self::OpenCode)
    }

    pub async fn start_opencode_for_task(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: uuid::Uuid,
        register: impl FnOnce(crate::process_tree::ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        OpenCodeRunner::start_registered_for_task(config, lease, task_id, register)
            .await
            .map(Self::OpenCode)
    }

    pub async fn start_opencode_for_task_with_admission(
        config: OpenCodeRunConfig,
        lease: Option<ProviderLease>,
        task_id: uuid::Uuid,
        admission: crate::acp::v1::process::TaskResourceAdmission,
        register: impl FnOnce(crate::process_tree::ProcessAuthority),
    ) -> Result<Self, LaunchError> {
        OpenCodeRunner::start_registered_for_task_with_admission(
            config, lease, task_id, admission, register,
        )
        .await
        .map(Self::OpenCode)
    }

    /// Subscribe to the run's events. See [`ClaudeRunner::subscribe`].
    pub fn subscribe(&self) -> broadcast::Receiver<CodingRunEvent> {
        match self {
            Self::Claude(runner) => runner.subscribe(),
            Self::OpenCode(runner) => runner.subscribe(),
        }
    }

    /// Wait for the run to finish. See [`ClaudeRunner::wait`].
    pub async fn wait(&self) -> Result<bool, String> {
        match self {
            Self::Claude(runner) => runner.wait().await,
            Self::OpenCode(runner) => runner.wait().await,
        }
    }

    /// Whether the managed process tree is positively confirmed ended.
    pub async fn termination_confirmed(&self) -> bool {
        match self {
            Self::Claude(runner) => runner.termination_confirmed().await,
            Self::OpenCode(runner) => runner.termination_confirmed(),
        }
    }

    /// The run's output so far. See [`ClaudeRunner::get_output`].
    pub async fn get_output(&self) -> String {
        match self {
            Self::Claude(runner) => runner.get_output().await,
            Self::OpenCode(runner) => runner.get_output().await,
        }
    }

    /// The permission requests this run refused. See
    /// [`OpenCodeRunner::refused_permissions`]. A Claude run decides its own
    /// permissions in `auto` mode and reports no refusals here.
    pub fn refused_permissions(&self) -> Vec<String> {
        match self {
            Self::Claude(_) => Vec::new(),
            Self::OpenCode(runner) => runner.refused_permissions(),
        }
    }

    /// The run's final result text. See [`ClaudeRunner::final_result_text`].
    pub async fn final_result_text(&self) -> Result<String, String> {
        match self {
            Self::Claude(runner) => runner.final_result_text().await,
            Self::OpenCode(runner) => runner.final_result_text().await,
        }
    }

    /// Stop the run and reap it. See [`ClaudeRunner::kill`].
    pub async fn kill(&self) -> Result<(), String> {
        match self {
            Self::Claude(runner) => runner.kill().await,
            Self::OpenCode(runner) => runner.kill().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every variant keeps the JSON shape it had as `ClaudeEvent`. These are
    /// serialized by anything that persists or forwards a run's events, so a
    /// provider integration must not change them.
    #[test]
    fn events_keep_their_wire_shape() {
        let cases = [
            (
                CodingRunEvent::SystemInit {
                    session_id: "s".into(),
                    model: Some("m".into()),
                    message: None,
                },
                serde_json::json!({
                    "type": "system_init", "session_id": "s", "model": "m", "message": null
                }),
            ),
            (
                CodingRunEvent::SystemNotice {
                    subtype: "api_retry".into(),
                    summary: "the provider is retrying an API call".into(),
                },
                serde_json::json!({
                    "type": "system_notice",
                    "subtype": "api_retry",
                    "summary": "the provider is retrying an API call"
                }),
            ),
            (
                CodingRunEvent::TextDelta { text: "hi".into() },
                serde_json::json!({ "type": "text_delta", "text": "hi" }),
            ),
            (
                CodingRunEvent::ToolUse { tool: "Bash".into(), input: None },
                serde_json::json!({ "type": "tool_use", "tool": "Bash", "input": null }),
            ),
            (
                CodingRunEvent::AssistantMessage { content: serde_json::json!([]) },
                serde_json::json!({ "type": "assistant_message", "content": [] }),
            ),
            (
                CodingRunEvent::Result { session_id: "s".into(), text: "t".into(), is_error: false },
                serde_json::json!({
                    "type": "result", "session_id": "s", "text": "t", "is_error": false
                }),
            ),
            (
                CodingRunEvent::Error { message: "boom".into() },
                serde_json::json!({ "type": "error", "message": "boom" }),
            ),
        ];
        for (event, expected) in cases {
            assert_eq!(serde_json::to_value(&event).unwrap(), expected);
        }
    }
}
