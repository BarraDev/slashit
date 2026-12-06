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
