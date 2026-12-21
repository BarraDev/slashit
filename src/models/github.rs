// SPDX-License-Identifier: MPL-2.0
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Label {
    pub name: String,
    pub color: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Assignee {
    pub login: String,
    pub avatar_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GithubIssue {
    pub number: i32,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<Label>,
    pub assignees: Vec<Assignee>,
    pub comments: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Review {
    pub user: String,
    pub state: String,
    pub submitted_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PullRequest {
    pub number: i32,
    pub title: String,
    pub body: String,
    pub state: String,
    pub author: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub reviews: Vec<Review>,
    pub additions: i32,
    pub deletions: i32,
}

/// Which GitHub prerequisite is in what state. Mirrors the backend
/// `GithubPrerequisite`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GithubPrerequisite {
    Ready,
    GitMissing,
    GhMissing,
    GhUnauthenticated,
    NetworkUnavailable,
    NoRemote,
    NonGithubRemote,
    CommandFailed,
}

impl GithubPrerequisite {
    /// The short name of the state, shown above its explanation.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "GitHub is available",
            Self::GitMissing => "Git is not installed",
            Self::GhMissing => "GitHub CLI is not installed",
            Self::GhUnauthenticated => "GitHub CLI is not signed in",
            Self::NetworkUnavailable => "GitHub is unreachable",
            Self::NoRemote => "No remote repository",
            Self::NonGithubRemote => "Remote is not on GitHub",
            Self::CommandFailed => "GitHub CLI failed",
        }
    }
}

/// Mirrors the backend `GithubAvailability`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GithubAvailability {
    pub state: GithubPrerequisite,
    pub message: String,
    pub help_url: Option<String>,
}

#[cfg(test)]
mod availability_tests {
    use super::*;

    #[test]
    fn every_backend_state_name_is_understood() {
        for (name, state) in [
            ("ready", GithubPrerequisite::Ready),
            ("git_missing", GithubPrerequisite::GitMissing),
            ("gh_missing", GithubPrerequisite::GhMissing),
            ("gh_unauthenticated", GithubPrerequisite::GhUnauthenticated),
            ("network_unavailable", GithubPrerequisite::NetworkUnavailable),
            ("no_remote", GithubPrerequisite::NoRemote),
            ("non_github_remote", GithubPrerequisite::NonGithubRemote),
            ("command_failed", GithubPrerequisite::CommandFailed),
        ] {
            let a: GithubAvailability = serde_json::from_value(
                serde_json::json!({ "state": name, "message": "m", "help_url": null }),
            )
            .unwrap();
            assert_eq!(a.state, state);
        }
    }

    #[test]
    fn each_state_has_its_own_label() {
        let labels = [
            GithubPrerequisite::Ready,
            GithubPrerequisite::GitMissing,
            GithubPrerequisite::GhMissing,
            GithubPrerequisite::GhUnauthenticated,
            GithubPrerequisite::NetworkUnavailable,
            GithubPrerequisite::NoRemote,
            GithubPrerequisite::NonGithubRemote,
            GithubPrerequisite::CommandFailed,
        ]
        .map(GithubPrerequisite::label);
        let mut sorted = labels.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), labels.len());
    }
}
