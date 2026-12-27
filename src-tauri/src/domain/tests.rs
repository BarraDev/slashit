// SPDX-License-Identifier: MPL-2.0
//! Domain model tests
//! Run with: cargo test -p slashit-ui

use super::*;

#[cfg(test)]
mod task_tests {
    use super::*;

    #[test]
    fn test_task_category_default() {
        let category = TaskCategory::default();
        assert!(matches!(category, TaskCategory::Feature));
    }

    #[test]
    fn test_task_priority_default() {
        let priority = TaskPriority::default();
        assert!(matches!(priority, TaskPriority::Medium));
    }

    #[test]
    fn test_task_complexity_default() {
        let complexity = TaskComplexity::default();
        assert!(matches!(complexity, TaskComplexity::Moderate));
    }

    #[test]
    fn test_task_category_variants() {
        let feature = TaskCategory::Feature;
        let bugfix = TaskCategory::BugFix;
        let refactoring = TaskCategory::Refactoring;
        
        assert!(matches!(feature, TaskCategory::Feature));
        assert!(matches!(bugfix, TaskCategory::BugFix));
        assert!(matches!(refactoring, TaskCategory::Refactoring));
    }

    #[test]
    fn test_task_status_variants() {
        assert!(matches!(TaskStatus::Backlog, TaskStatus::Backlog));
        assert!(matches!(TaskStatus::Queue, TaskStatus::Queue));
        assert!(matches!(TaskStatus::InProgress, TaskStatus::InProgress));
        assert!(matches!(TaskStatus::Done, TaskStatus::Done));
    }

    #[test]
    fn test_task_priority_variants() {
        assert!(matches!(TaskPriority::Urgent, TaskPriority::Urgent));
        assert!(matches!(TaskPriority::High, TaskPriority::High));
        assert!(matches!(TaskPriority::Medium, TaskPriority::Medium));
        assert!(matches!(TaskPriority::Low, TaskPriority::Low));
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;
    use uuid::Uuid;
    use std::collections::HashMap;

    #[test]
    fn test_project_creation() {
        let project = Project {
            id: Uuid::new_v4(),
            name: "Test Project".to_string(),
            repository_id: None,
            scope: crate::domain::ProjectScope::Standalone,
            state_location: crate::config::paths::StateLocation::External,
            base: None,
            base_sync: Default::default(),
            lifecycle_commands: Default::default(),
            agent_type: AgentType::ClaudeCode,
            agent_config: AgentConfig {
                agent_type: AgentType::ClaudeCode,
                command: "claude".to_string(),
                args: vec![],
                env: HashMap::new(),
                model: None,
                api_key: None,
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            removed_at: None,
            pr_review_defaults: Default::default(),
            coordinator_model: None,
        };

        assert_eq!(project.name, "Test Project");
        assert!(matches!(project.agent_type, AgentType::ClaudeCode));
    }

    /// A project stored before projects had a local base loads with none,
    /// and writes back without one; a recorded base survives TOML and JSON.
    #[test]
    fn a_project_base_is_optional_and_round_trips() {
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
        let mut project: Project = toml::from_str(legacy).expect("a legacy project loads");
        assert_eq!(project.base, None);
        assert!(!toml::to_string(&project).unwrap().contains("base"));

        project.base = Some(ProjectBase::LocalBranch { branch: "trunk-xyz".to_string() });
        let written = toml::to_string(&project).unwrap();
        assert!(written.contains("[base]\nkind = \"local_branch\"\nbranch = \"trunk-xyz\""), "{written}");
        let read: Project = toml::from_str(&written).unwrap();
        assert_eq!(read.base, project.base);
        let read: Project = serde_json::from_str(&serde_json::to_string(&project).unwrap()).unwrap();
        assert_eq!(read.base, project.base);
    }

    /// A Project stored before the PR review defaults existed loads with
    /// auto-push off; a saved default survives a round trip.
    #[test]
    fn pr_review_defaults_load_off_for_legacy_records_and_round_trip() {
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
        let mut project: Project = toml::from_str(legacy).expect("a legacy project loads");
        assert!(!project.pr_review_defaults.auto_push);

        project.pr_review_defaults = crate::domain::PrReviewDefaults { auto_push: true };
        let read: Project = toml::from_str(&toml::to_string(&project).unwrap()).unwrap();
        assert_eq!(read.pr_review_defaults, project.pr_review_defaults);
        let read: Project = serde_json::from_str(&serde_json::to_string(&project).unwrap()).unwrap();
        assert_eq!(read.pr_review_defaults, project.pr_review_defaults);
    }

    #[test]
    fn test_agent_type_variants() {
        assert!(matches!(AgentType::ClaudeCode, AgentType::ClaudeCode));
        assert!(matches!(AgentType::Cursor, AgentType::Cursor));
        assert!(matches!(AgentType::Cody, AgentType::Cody));
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn test_workspace_creation() {
        let root = WorkspaceRoot::from_trusted(PathBuf::from("/home/u/Repo/ps"));
        let workspace = Workspace::new("ps".to_string(), Some(root));
        assert_eq!(workspace.name, "ps");
        assert_eq!(workspace.root_path.as_ref().expect("a root").as_path(), Path::new("/home/u/Repo/ps"));
    }

    /// A grouping-only Workspace writes no root key, and an older record that
    /// has one still loads with it, so existing `workspaces.toml` keeps its meaning.
    #[test]
    fn a_workspace_without_a_root_round_trips_and_an_older_root_still_loads() {
        let grouping = Workspace::new("Clients".to_string(), None);
        let text = toml::to_string(&grouping).expect("serializes");
        assert!(!text.contains("root_path"), "{text}");
        let back: Workspace = toml::from_str(&text).expect("loads");
        assert!(back.root_path.is_none());

        let older = format!(
            "id = \"{}\"\nname = \"ps\"\nroot_path = \"/home/u/Repo/ps\"\ncreated_at = \"2026-01-01T00:00:00Z\"\nupdated_at = \"2026-01-01T00:00:00Z\"\n",
            uuid::Uuid::new_v4()
        );
        let loaded: Workspace = toml::from_str(&older).expect("an older record loads");
        assert_eq!(loaded.root_path.expect("kept").as_path(), Path::new("/home/u/Repo/ps"));
    }
}

#[cfg(test)]
mod external_ref_tests {
    use super::*;
    use serde_json;

    // --- label() tests ---

    #[test]
    fn test_github_issue_label() {
        let r = ExternalRef::GithubIssue {
            url: "https://github.com/org/repo/issues/123".to_string(),
            number: 123,
            repo: "org/repo".to_string(),
            state: Some("open".to_string()),
        };
        assert_eq!(r.label(), "#123");
    }

    #[test]
    fn test_github_pr_label() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/456".to_string(),
            number: 456,
            repo: "org/repo".to_string(),
            state: Some("open".to_string()),
            merge_commit: None,
        };
        assert_eq!(r.label(), "PR #456");
    }

    #[test]
    fn test_gitlab_issue_label_extracts_number() {
        let r = ExternalRef::GitlabIssue {
            url: "https://gitlab.com/org/repo/-/issues/789".to_string(),
        };
        assert_eq!(r.label(), "#789");
    }

    #[test]
    fn test_jira_ticket_label() {
        let r = ExternalRef::JiraTicket {
            key: "PLAT-42".to_string(),
            project: "PLAT".to_string(),
        };
        assert_eq!(r.label(), "PLAT-42");
    }

    #[test]
    fn test_linear_ticket_label() {
        let r = ExternalRef::LinearTicket {
            id: "ENG-100".to_string(),
        };
        assert_eq!(r.label(), "ENG-100");
    }

    // --- url() tests ---

    #[test]
    fn test_github_issue_url() {
        let r = ExternalRef::GithubIssue {
            url: "https://github.com/org/repo/issues/1".to_string(),
            number: 1,
            repo: "org/repo".to_string(),
            state: None,
        };
        assert_eq!(r.url(), Some("https://github.com/org/repo/issues/1"));
    }

    #[test]
    fn test_github_pr_url() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/2".to_string(),
            number: 2,
            repo: "org/repo".to_string(),
            state: None,
            merge_commit: None,
        };
        assert_eq!(r.url(), Some("https://github.com/org/repo/pull/2"));
    }

    #[test]
    fn test_gitlab_issue_url() {
        let r = ExternalRef::GitlabIssue {
            url: "https://gitlab.com/org/repo/-/issues/3".to_string(),
        };
        assert_eq!(r.url(), Some("https://gitlab.com/org/repo/-/issues/3"));
    }

    #[test]
    fn test_jira_ticket_url_is_none() {
        let r = ExternalRef::JiraTicket {
            key: "PROJ-1".to_string(),
            project: "PROJ".to_string(),
        };
        assert_eq!(r.url(), None);
    }

    #[test]
    fn test_linear_ticket_url_is_none() {
        let r = ExternalRef::LinearTicket {
            id: "LIN-1".to_string(),
        };
        assert_eq!(r.url(), None);
    }

    // --- is_pr() / is_issue() tests ---

    #[test]
    fn test_github_pr_is_pr() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/10".to_string(),
            number: 10,
            repo: "org/repo".to_string(),
            state: None,
            merge_commit: None,
        };
        assert!(r.is_pr());
        assert!(!r.is_issue());
    }

    #[test]
    fn test_github_issue_is_issue() {
        let r = ExternalRef::GithubIssue {
            url: "https://github.com/org/repo/issues/10".to_string(),
            number: 10,
            repo: "org/repo".to_string(),
            state: None,
        };
        assert!(r.is_issue());
        assert!(!r.is_pr());
    }

    #[test]
    fn test_gitlab_issue_is_issue() {
        let r = ExternalRef::GitlabIssue {
            url: "https://gitlab.com/org/repo/-/issues/5".to_string(),
        };
        assert!(r.is_issue());
        assert!(!r.is_pr());
    }

    #[test]
    fn test_jira_ticket_is_issue() {
        let r = ExternalRef::JiraTicket {
            key: "X-1".to_string(),
            project: "X".to_string(),
        };
        assert!(r.is_issue());
        assert!(!r.is_pr());
    }

    #[test]
    fn test_linear_ticket_is_issue() {
        let r = ExternalRef::LinearTicket {
            id: "L-1".to_string(),
        };
        assert!(r.is_issue());
        assert!(!r.is_pr());
    }

    // --- Serde round-trip tests ---

    #[test]
    fn test_serde_github_issue_roundtrip() {
        let original = ExternalRef::GithubIssue {
            url: "https://github.com/org/repo/issues/42".to_string(),
            number: 42,
            repo: "org/repo".to_string(),
            state: Some("open".to_string()),
        };
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExternalRef = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_serde_github_pr_roundtrip() {
        let original = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/99".to_string(),
            number: 99,
            repo: "org/repo".to_string(),
            state: Some("merged".to_string()),
            merge_commit: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExternalRef = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_serde_gitlab_issue_roundtrip() {
        let original = ExternalRef::GitlabIssue {
            url: "https://gitlab.com/group/project/-/issues/7".to_string(),
        };
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExternalRef = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_serde_jira_ticket_roundtrip() {
        let original = ExternalRef::JiraTicket {
            key: "PLAT-100".to_string(),
            project: "PLAT".to_string(),
        };
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExternalRef = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_serde_linear_ticket_roundtrip() {
        let original = ExternalRef::LinearTicket {
            id: "ENG-55".to_string(),
        };
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExternalRef = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_serde_tagged_format() {
        let r = ExternalRef::GithubIssue {
            url: "https://github.com/a/b/issues/1".to_string(),
            number: 1,
            repo: "a/b".to_string(),
            state: None,
        };
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(json["ref_type"], "github_issue");
        assert_eq!(json["number"], 1);
    }

    #[test]
    fn test_serde_pr_tagged_format() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/a/b/pull/5".to_string(),
            number: 5,
            repo: "a/b".to_string(),
            state: Some("closed".to_string()),
            merge_commit: None,
        };
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(json["ref_type"], "github_pr");
    }

    // --- Edge case tests ---

    #[test]
    fn test_gitlab_issue_url_no_trailing_number() {
        let r = ExternalRef::GitlabIssue {
            url: "https://gitlab.com/org/repo/-/issues".to_string(),
        };
        // rsplit('/').next() gives "issues", so label is "#issues"
        assert_eq!(r.label(), "#issues");
    }

    #[test]
    fn test_gitlab_issue_empty_url() {
        let r = ExternalRef::GitlabIssue {
            url: "".to_string(),
        };
        // rsplit('/').next() on empty string gives Some(""), so "#"
        assert_eq!(r.label(), "#");
    }

    #[test]
    fn test_jira_ticket_empty_key() {
        let r = ExternalRef::JiraTicket {
            key: "".to_string(),
            project: "PROJ".to_string(),
        };
        assert_eq!(r.label(), "");
    }

    #[test]
    fn test_linear_ticket_empty_id() {
        let r = ExternalRef::LinearTicket {
            id: "".to_string(),
        };
        assert_eq!(r.label(), "");
    }

    #[test]
    fn test_github_issue_number_zero() {
        let r = ExternalRef::GithubIssue {
            url: "https://github.com/org/repo/issues/0".to_string(),
            number: 0,
            repo: "org/repo".to_string(),
            state: None,
        };
        assert_eq!(r.label(), "#0");
    }

    #[test]
    fn test_github_pr_state_merged() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/77".to_string(),
            number: 77,
            repo: "org/repo".to_string(),
            state: Some("merged".to_string()),
            merge_commit: None,
        };
        assert_eq!(r.label(), "PR #77");
        assert!(r.is_pr());
        // Verify state serializes correctly
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(json["state"], "merged");
    }

    #[test]
    fn test_github_pr_state_none() {
        let r = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/88".to_string(),
            number: 88,
            repo: "org/repo".to_string(),
            state: None,
            merge_commit: None,
        };
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert!(json["state"].is_null());
    }

    /// A pull request reference written before its merge commit was kept
    /// still loads, with no commit, and a reference without one writes no key
    /// for it, so existing task files stay as they were.
    #[test]
    fn test_github_pr_merge_commit_is_optional_on_disk() {
        let legacy = r#"{"ref_type": "github_pr", "url": "https://github.com/org/repo/pull/5", "number": 5, "repo": "org/repo", "state": "MERGED"}"#;
        let loaded: ExternalRef = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            loaded,
            ExternalRef::GithubPr {
                url: "https://github.com/org/repo/pull/5".to_string(),
                number: 5,
                repo: "org/repo".to_string(),
                state: Some("MERGED".to_string()),
                merge_commit: None,
            }
        );
        let written = serde_json::to_value(&loaded).unwrap();
        assert!(written.get("merge_commit").is_none());

        let commit = "0123456789abcdef0123456789abcdef01234567";
        let with_commit = ExternalRef::GithubPr {
            url: "https://github.com/org/repo/pull/5".to_string(),
            number: 5,
            repo: "org/repo".to_string(),
            state: Some("MERGED".to_string()),
            merge_commit: Some(commit.to_string()),
        };
        let round_trip: ExternalRef =
            serde_json::from_str(&serde_json::to_string(&with_commit).unwrap()).unwrap();
        assert_eq!(round_trip, with_commit);
    }

    #[test]
    fn test_serde_unknown_ref_type_fails() {
        let json = r#"{"ref_type": "bitbucket_issue", "url": "https://example.com"}"#;
        let result = serde_json::from_str::<ExternalRef>(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_serde_missing_ref_type_fails() {
        let json = r#"{"url": "https://example.com", "number": 1}"#;
        let result = serde_json::from_str::<ExternalRef>(json);
        assert!(result.is_err());
    }
}
