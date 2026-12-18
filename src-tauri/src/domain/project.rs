// SPDX-License-Identifier: MPL-2.0
use crate::config::paths::StateLocation;
use crate::domain::Repository;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// Whether a project is standalone or attached to a workspace.
///
/// Stored projects from before the workspace concept existed deserialize as
/// `Standalone` via the `Default` impl + `#[serde(default)]` on the field.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectScope {
    #[default]
    Standalone,
    InWorkspace { workspace_id: Uuid },
}

impl ProjectScope {
    pub fn workspace_id(&self) -> Option<Uuid> {
        match self {
            Self::Standalone => None,
            Self::InWorkspace { workspace_id } => Some(*workspace_id),
        }
    }
}

/// Where a project's new task branches start, and whether a remote may
/// override it.
///
/// Both variants name a local branch, `refs/heads/<branch>`, read afresh
/// when each task branch is created. In a Jujutsu repository colocated with
/// Git this is the bookmark of that name, which JJ exports to that ref. They
/// differ only in what happens when the repository also names a remote
/// default branch (`worktree::default_base::resolve_default_base`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectBase {
    /// The branch to start from when no remote says so. When the repository
    /// names origin's default branch, that wins. This is what every project
    /// stored before the choice existed has, and what a project gets
    /// unless a person chooses otherwise.
    LocalBranch { branch: String },
    /// A person chose this local branch as where tasks start, whatever a
    /// remote says. Adding, fetching or changing a remote never replaces it;
    /// only choosing origin's default branch in the project's repository
    /// settings does.
    PreferredLocalBranch { branch: String },
}

impl ProjectBase {
    pub fn branch(&self) -> &str {
        match self {
            Self::LocalBranch { branch } | Self::PreferredLocalBranch { branch } => branch,
        }
    }

    /// Whether a person chose the local branch over any remote default.
    pub fn prefers_local(&self) -> bool {
        matches!(self, Self::PreferredLocalBranch { .. })
    }

    /// The same branch, with the choice between it and a remote default
    /// made as `prefer_local` says.
    pub fn choosing(&self, prefer_local: bool) -> Self {
        let branch = self.branch().to_string();
        if prefer_local {
            Self::PreferredLocalBranch { branch }
        } else {
            Self::LocalBranch { branch }
        }
    }
}

/// Whether a new Task Checkout's base is read from the refs already in the
/// repository, or from origin's default branch fetched just before.
///
/// Only a new Task Checkout is affected: an existing one is never moved,
/// and a Task stacked on a dependency starts from that dependency's branch
/// whatever this says (see `worktree::default_base::resolve_new_task_base`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BaseSync {
    /// The local base revision: the base is resolved from the refs as they
    /// are, by the order [`ProjectBase`] sets, and nothing is fetched. What
    /// every project stored before the choice existed has.
    #[default]
    Local,
    /// The latest remote base: origin's default branch is fetched
    /// explicitly, and the Task Checkout starts at exactly the commit that
    /// fetch brought. A failed fetch refuses the Task; no other base is used
    /// in its place.
    FetchRemote,
}

impl BaseSync {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }
}

/// A Project's defaults for the PR Comment Review options. Auto-push is off
/// unless a person turns it on; a review can still override it per operation.
/// Records stored before this existed load with it off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewDefaults {
    /// Push the task branch after review fixes are committed.
    #[serde(default)]
    pub auto_push: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub repository_id: Option<Uuid>,
    #[serde(default)]
    pub scope: ProjectScope,
    /// Where this project's shareable state (its board) is kept.
    ///
    /// Projects stored before this field existed deserialize as
    /// [`StateLocation::Auto`] rather than the type's own `External` default:
    /// an existing install may already have a populated `.slashit/`, and
    /// silently switching it to external storage would look like data loss.
    /// `Auto` keeps such a project reading from where its state actually is,
    /// while a project with no `.slashit/` resolves to external.
    #[serde(default = "StateLocation::auto")]
    pub state_location: StateLocation,
    /// The local branch a new task's branch starts from when the repository
    /// has no usable remote default branch (see
    /// `worktree::default_base::resolve_default_base` for the order).
    ///
    /// Captured once, when the project is registered or its version control
    /// is initialized, and only when that is unambiguous; otherwise set by an
    /// explicit choice in the project's repository settings. Never re-derived
    /// from wherever the primary checkout happens to be when a task starts,
    /// so switching that checkout to another branch does not move where new
    /// tasks start. Projects stored before this field existed, and projects
    /// whose base could not be told, load as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ProjectBase>,
    /// Whether a new Task Checkout fetches origin's default branch and
    /// starts there, or starts from the refs as they are. Projects stored
    /// before this field existed load as [`BaseSync::Local`], which is how
    /// they behaved; the default is not written, so a build that predates
    /// the field still reads the file.
    #[serde(default, skip_serializing_if = "BaseSync::is_local")]
    pub base_sync: BaseSync,
    pub agent_type: AgentType,
    pub agent_config: AgentConfig,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// When the Project was removed from SlashIt's active Projects, if it was.
    ///
    /// A removed Project keeps its id, repository, Tasks, Conversation and
    /// history. It is inactive: every admission boundary refuses new work for
    /// it, and it is listed nowhere. Opening its folder again clears this and
    /// returns the same Project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Defaults for the PR Comment Review options. See [`PrReviewDefaults`].
    #[serde(default)]
    pub pr_review_defaults: PrReviewDefaults,
    /// The model the Project Coordinator runs on. When absent the Coordinator
    /// falls back to `agent_config.model`, then `"sonnet"`. Projects stored
    /// before this field existed load as `None` and keep the same effective
    /// model they always used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_model: Option<String>,
}

impl Project {
    /// The model the next Coordinator invocation requests: `coordinator_model`,
    /// then `agent_config.model`, then `"sonnet"`. Worker and reviewer
    /// configuration are only read here, never written.
    pub fn coordinator_effective_model(&self) -> String {
        self.coordinator_model
            .clone()
            .or_else(|| self.agent_config.model.clone())
            .unwrap_or_else(|| "sonnet".into())
    }
}

/// The refusal every admission boundary gives for a removed Project.
pub const PROJECT_REMOVED_REFUSAL: &str =
    "This Project was removed from SlashIt. Open its folder again to use it.";

impl Project {
    /// Whether this Project is inactive. Admission boundaries check this, not
    /// a UI filter, so a removed Project starts no work from any front door.
    pub fn is_removed(&self) -> bool {
        self.removed_at.is_some()
    }

    /// This project's repository's local checkout path, if it has a
    /// repository and that repository is still known.
    ///
    /// Shared by every front door that reports project facts, so a caller
    /// asking through the CLI sees the same path the desktop app would --
    /// and, for a project with no repository or a dangling `repository_id`,
    /// the same honest absence rather than one front door inventing a value
    /// the other correctly leaves unset.
    pub fn repository_path(&self, repositories: &HashMap<Uuid, Repository>) -> Option<String> {
        let repository_id = self.repository_id?;
        repositories.get(&repository_id).map(|r| r.local_path.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentType {
    ClaudeCode,
    Cursor,
    Cody,
    Continue,
    Other(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub agent_type: AgentType,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

const MAX_COORDINATOR_MODEL_LEN: usize = 200;

/// Validates and normalises a Coordinator model string from user input.
///
/// An empty or whitespace-only string clears the setting (`Ok(None)`). Any
/// other value is kept if it passes the syntax checks; the provider resolves
/// aliases and unknown identifiers at run time, so SlashIt does not substitute.
///
/// Refused: a `provider/model` identifier (the Coordinator always runs on
/// Claude), a leading dash (the CLI would read it as a flag), and anything
/// containing whitespace or control characters.
pub fn parse_coordinator_model(requested: &str) -> Result<Option<String>, String> {
    let model = requested.trim();
    if model.is_empty() {
        return Ok(None);
    }
    if model.contains('/') {
        return Err(format!(
            "{model} is a provider/model identifier. The Coordinator runs on Claude, so it needs a Claude model identifier."
        ));
    }
    if model.starts_with('-')
        || model.len() > MAX_COORDINATOR_MODEL_LEN
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("The Coordinator model must be a single model identifier.".to_string());
    }
    Ok(Some(model.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_whitespace_input_clears_the_coordinator_model() {
        assert_eq!(parse_coordinator_model(""), Ok(None));
        assert_eq!(parse_coordinator_model("   "), Ok(None));
        assert_eq!(parse_coordinator_model("\t"), Ok(None));
    }

    #[test]
    fn valid_claude_aliases_and_identifiers_are_accepted() {
        assert_eq!(parse_coordinator_model("sonnet"), Ok(Some("sonnet".to_string())));
        assert_eq!(parse_coordinator_model("  claude-sonnet-4-5  "), Ok(Some("claude-sonnet-4-5".to_string())));
        assert_eq!(parse_coordinator_model("haiku"), Ok(Some("haiku".to_string())));
        assert_eq!(parse_coordinator_model("opus"), Ok(Some("opus".to_string())));
    }

    #[test]
    fn provider_slash_model_identifiers_are_refused() {
        let error = parse_coordinator_model("anthropic/claude-3-5-sonnet").unwrap_err();
        assert!(error.contains("provider/model"), "{error}");
        assert!(error.contains("Claude"), "{error}");
        let error2 = parse_coordinator_model("openai/gpt-4").unwrap_err();
        assert!(error2.contains("provider/model"), "{error2}");
    }

    #[test]
    fn a_leading_dash_is_refused_to_prevent_cli_flag_injection() {
        let error = parse_coordinator_model("-dangerously-skip-permissions").unwrap_err();
        assert!(error.contains("single model identifier"), "{error}");
    }

    #[test]
    fn whitespace_within_the_identifier_is_refused() {
        let error = parse_coordinator_model("sonnet haiku").unwrap_err();
        assert!(error.contains("single model identifier"), "{error}");
        let error2 = parse_coordinator_model("sonnet\thaiku").unwrap_err();
        assert!(error2.contains("single model identifier"), "{error2}");
    }

    #[test]
    fn an_identifier_exceeding_the_maximum_length_is_refused() {
        let long = "a".repeat(MAX_COORDINATOR_MODEL_LEN + 1);
        let error = parse_coordinator_model(&long).unwrap_err();
        assert!(error.contains("single model identifier"), "{error}");
        let at_limit = "a".repeat(MAX_COORDINATOR_MODEL_LEN);
        assert!(parse_coordinator_model(&at_limit).is_ok());
    }

    /// A Project stored before coordinator_model existed (TOML without the field)
    /// deserializes with coordinator_model == None. The serde(default) attribute
    /// covers this; this test is the regression guard.
    #[test]
    fn coordinator_model_defaults_to_none_when_absent_from_stored_toml() {
        let legacy = r#"
id = "7b0d6b0e-6d1c-4b3c-9f6e-0a1b2c3d4e5f"
name = "legacy"
agent_type = "claude_code"
created_at = "2026-01-01T00:00:00Z"
updated_at = "2026-01-01T00:00:00Z"

[agent_config]
agent_type = "claude_code"
command = "claude"
args = []
env = {}
"#;
        let project: Project = toml::from_str(legacy).expect("legacy project parses");
        assert_eq!(project.coordinator_model, None, "absent field must deserialize as None");
    }

    /// The Coordinator model fallback chain, through the one function both
    /// Coordinator invocation sites call.
    #[test]
    fn coordinator_effective_model_fallback_chain() {
        let project = |coordinator: Option<&str>, agent: Option<&str>| {
            let legacy = r#"
id = "7b0d6b0e-6d1c-4b3c-9f6e-0a1b2c3d4e5f"
name = "p"
agent_type = "claude_code"
created_at = "2026-01-01T00:00:00Z"
updated_at = "2026-01-01T00:00:00Z"

[agent_config]
agent_type = "claude_code"
command = "claude"
args = []
env = {}
"#;
            let mut p: Project = toml::from_str(legacy).unwrap();
            p.coordinator_model = coordinator.map(str::to_string);
            p.agent_config.model = agent.map(str::to_string);
            p
        };
        assert_eq!(project(Some("haiku"), Some("opus")).coordinator_effective_model(), "haiku");
        assert_eq!(project(Some("opus"), None).coordinator_effective_model(), "opus");
        assert_eq!(project(None, Some("opus")).coordinator_effective_model(), "opus");
        assert_eq!(project(None, None).coordinator_effective_model(), "sonnet");
    }
}
