// SPDX-License-Identifier: MPL-2.0
//! Desktop commands for portable Project export and import.
//!
//! The dialog commands only choose a path. Preview reads a file and writes
//! nothing. Only `apply_import`, called after the user confirms, changes state.

use serde::Deserialize;

use super::project_service::invoke_checked;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExportOutcome {
    pub path: String,
    pub project_id: String,
    pub tasks: usize,
    pub bytes: usize,
    pub durable: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewProject {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewRepository {
    pub remote_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewCounts {
    pub tasks: u32,
    pub dependencies: u32,
    pub activity_entries: u32,
    pub review_entries: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewConflict {
    pub kind: String,
    pub id: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewNormalization {
    pub task_id: String,
    pub reason: String,
}

/// What a valid bundle would do. Mirrors `portability::preview::Report`; only
/// the fields the interface shows are read.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PreviewReport {
    pub project: PreviewProject,
    pub repository: Option<PreviewRepository>,
    pub counts: PreviewCounts,
    pub checksum: String,
    pub conflicts: Vec<PreviewConflict>,
    pub normalization: Vec<PreviewNormalization>,
    pub excluded: Vec<String>,
    pub importable: bool,
}

/// The result of Apply. Mirrors `commands::portability::ImportOutcome`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ImportOutcome {
    Applied {
        project_id: String,
        project_name: String,
        tasks: u32,
        normalization: Vec<PreviewNormalization>,
        repository_remote: Option<String>,
        durable: bool,
    },
    Refused {
        conflicts: Vec<PreviewConflict>,
    },
    ChecksumMismatch {
        message: String,
    },
    Invalid {
        message: String,
    },
    Failed {
        message: String,
    },
    Incomplete {
        message: String,
    },
}

/// How a result should look to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Success,
    Warning,
    Error,
}

/// The headline and tone for an Apply result. Each outcome says exactly what
/// changed, so a refusal is never shown as a generic failure.
pub fn import_headline(outcome: &ImportOutcome) -> (Tone, String) {
    match outcome {
        ImportOutcome::Applied { durable: true, project_name, .. } => {
            (Tone::Success, format!("Imported \"{project_name}\"."))
        }
        ImportOutcome::Applied { project_name, .. } => (
            Tone::Warning,
            format!(
                "Imported \"{project_name}\", but this filesystem could not confirm the change. It may not survive a power loss. Restart SlashIt to confirm it."
            ),
        ),
        ImportOutcome::Refused { .. } => (
            Tone::Error,
            "The import was refused because this instance already has a Project or Task with the same identity. Nothing was changed.".to_string(),
        ),
        ImportOutcome::ChecksumMismatch { .. } => (
            Tone::Error,
            "The file changed after it was previewed. Nothing was changed. Preview the file again.".to_string(),
        ),
        ImportOutcome::Invalid { .. } => (
            Tone::Error,
            "The file could not be used as a SlashIt export. Nothing was changed.".to_string(),
        ),
        // The backend may have kept part of the import, so the headline does not claim otherwise.
        ImportOutcome::Failed { .. } => (
            Tone::Error,
            "The import did not complete. It could not be confirmed whether anything was kept, so check the Project list before importing this file again.".to_string(),
        ),
        ImportOutcome::Incomplete { .. } => (
            Tone::Warning,
            "The import is incomplete and could not be undone in this session. Restart SlashIt before importing this file again.".to_string(),
        ),
    }
}

/// The detail text for an outcome, when it is safe to show. The backend's text for
/// a failed or incomplete import can name local paths and internal state, so it is
/// logged by the dialog rather than shown.
pub fn import_detail(outcome: &ImportOutcome) -> Option<String> {
    match outcome {
        ImportOutcome::ChecksumMismatch { message } | ImportOutcome::Invalid { message } => {
            Some(message.clone())
        }
        ImportOutcome::Failed { .. } | ImportOutcome::Incomplete { .. } => None,
        ImportOutcome::Refused { conflicts } => Some(
            conflicts
                .iter()
                .map(|c| format!("{}: {}", c.kind, c.detail))
                .collect::<Vec<_>>()
                .join("; "),
        ),
        ImportOutcome::Applied { normalization, .. } => normalization
            .iter()
            .any(|change| change.reason == "leftover_review_record_set_aside")
            .then(|| {
                "An async-safety review record left on this computer by an earlier Task with the same identity was set aside, not attached to the imported Task. The file was kept."
                    .to_string()
            }),
    }
}

/// Whether the confirm control may be offered for a preview. Only a valid
/// bundle with no identity conflict may be applied.
pub fn can_confirm(preview: &PreviewReport) -> bool {
    preview.importable
}

/// One sentence per kind of change the import makes to a Task, in the order the
/// user should read them. A kind appears once, however many Tasks it touches.
pub fn normalization_summary(normalization: &[PreviewNormalization]) -> Vec<&'static str> {
    let has = |reasons: &[&str]| {
        normalization
            .iter()
            .any(|change| reasons.contains(&change.reason.as_str()))
    };
    let mut lines = Vec::new();
    if has(&["approval_current_in_bundle", "approval_withdrawn"]) {
        lines.push("Approvals are withdrawn, so nothing imported runs on an earlier approval.");
    }
    if has(&["human_review_without_checkout"]) {
        lines.push("Tasks waiting for review return to Backlog, because their checkouts are not in the file.");
    }
    if has(&["reviewer_model_trimmed", "reviewer_model_cleared"]) {
        lines.push("Reviewer models are stored as the Task editor stores them: a blank model means no reviewer, and surrounding spaces are removed.");
    }
    lines
}

pub async fn choose_export_destination(project_name: String) -> Result<Option<String>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "projectName": project_name }))
        .map_err(|e| e.to_string())?;
    let response = invoke_checked("choose_export_destination", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn export_project(project_id: String, path: String) -> Result<ExportOutcome, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "projectId": project_id,
        "path": path,
    }))
    .map_err(|e| e.to_string())?;
    let response = invoke_checked("export_project", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn choose_import_file() -> Result<Option<String>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({})).map_err(|e| e.to_string())?;
    let response = invoke_checked("choose_import_file", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn preview_import(path: String) -> Result<PreviewReport, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "path": path }))
        .map_err(|e| e.to_string())?;
    let response = invoke_checked("preview_import", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn apply_import(path: String, checksum: String) -> Result<ImportOutcome, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "path": path,
        "checksum": checksum,
    }))
    .map_err(|e| e.to_string())?;
    let response = invoke_checked("apply_import", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(importable: bool) -> PreviewReport {
        PreviewReport {
            project: PreviewProject { id: "p".into(), name: "Alpha".into() },
            repository: None,
            counts: PreviewCounts { tasks: 2, dependencies: 0, activity_entries: 5, review_entries: 1 },
            checksum: "abc".into(),
            conflicts: vec![],
            normalization: vec![],
            excluded: vec!["api_key".into()],
            importable,
        }
    }

    #[test]
    fn only_an_importable_preview_offers_the_confirm_control() {
        assert!(can_confirm(&preview(true)));
        assert!(!can_confirm(&preview(false)));
    }

    #[test]
    fn a_durable_apply_is_a_success_and_names_the_project() {
        let outcome = ImportOutcome::Applied {
            project_id: "p".into(),
            project_name: "Alpha".into(),
            tasks: 2,
            normalization: vec![],
            repository_remote: None,
            durable: true,
        };
        assert_eq!(import_headline(&outcome), (Tone::Success, "Imported \"Alpha\".".into()));
        assert_eq!(import_detail(&outcome), None);
    }

    #[test]
    fn a_non_durable_apply_is_shown_as_a_warning_not_a_success() {
        let outcome = ImportOutcome::Applied {
            project_id: "p".into(),
            project_name: "Alpha".into(),
            tasks: 2,
            normalization: vec![],
            repository_remote: None,
            durable: false,
        };
        let (tone, text) = import_headline(&outcome);
        assert_eq!(tone, Tone::Warning);
        assert!(text.contains("could not confirm"), "{text}");
    }

    #[test]
    fn each_refusal_says_what_it_did_not_change() {
        let refused = ImportOutcome::Refused {
            conflicts: vec![PreviewConflict { kind: "project_id".into(), id: "p".into(), detail: "exists".into() }],
        };
        let (tone, text) = import_headline(&refused);
        assert_eq!(tone, Tone::Error);
        assert!(text.contains("Nothing was changed"), "{text}");
        assert_eq!(import_detail(&refused).as_deref(), Some("project_id: exists"));

        let stale = ImportOutcome::ChecksumMismatch { message: "m".into() };
        assert_eq!(import_headline(&stale).0, Tone::Error);
        assert!(import_headline(&stale).1.contains("Preview the file again"));
    }

    #[test]
    fn an_unusable_file_and_a_failed_apply_each_say_nothing_changed() {
        let invalid = ImportOutcome::Invalid { message: "could not read x".into() };
        let (tone, text) = import_headline(&invalid);
        assert_eq!(tone, Tone::Error);
        assert!(text.contains("Nothing was changed"), "{text}");
        assert_eq!(import_detail(&invalid).as_deref(), Some("could not read x"));

        let failed = ImportOutcome::Failed { message: "board failed".into() };
        let (tone, text) = import_headline(&failed);
        assert_eq!(tone, Tone::Error);
        assert!(text.contains("could not be confirmed"), "{text}");
        assert!(!text.contains("nothing was kept"), "{text}");
        // The backend's own text can name paths and internal state, so it is logged, not shown.
        assert_eq!(import_detail(&failed), None);
    }

    #[test]
    fn an_incomplete_import_is_never_reported_as_reverted() {
        let incomplete = ImportOutcome::Incomplete { message: "revert failed".into() };
        let (tone, text) = import_headline(&incomplete);
        assert_eq!(tone, Tone::Warning);
        assert!(!text.to_lowercase().contains("reverted"), "{text}");
        assert!(text.contains("Restart SlashIt"), "{text}");
        assert_eq!(import_detail(&incomplete), None);
    }

    #[test]
    fn an_applied_outcome_deserializes_from_the_backend_tag() {
        let json = serde_json::json!({
            "outcome": "applied",
            "project_id": "p",
            "project_name": "Alpha",
            "tasks": 2,
            "normalization": [],
            "repository_remote": null,
            "durable": false,
        });
        let parsed: ImportOutcome = serde_json::from_value(json).unwrap();
        assert!(matches!(parsed, ImportOutcome::Applied { durable: false, .. }));
    }

    fn change(reason: &str) -> PreviewNormalization {
        PreviewNormalization { task_id: "t".into(), reason: reason.into() }
    }

    #[test]
    fn a_set_aside_review_record_is_said_after_the_import() {
        let applied = |normalization| ImportOutcome::Applied {
            project_id: "p".into(),
            project_name: "Alpha".into(),
            tasks: 1,
            normalization,
            repository_remote: None,
            durable: true,
        };
        assert_eq!(import_detail(&applied(vec![])), None);
        let said = import_detail(&applied(vec![change("leftover_review_record_set_aside")]));
        assert!(said.is_some_and(|s| s.contains("set aside")));
    }

    #[test]
    fn a_normalization_is_described_once_per_kind_and_only_when_present() {
        assert!(normalization_summary(&[]).is_empty());

        // A reviewer-only change says nothing about approvals or review waits.
        let reviewer = normalization_summary(&[change("reviewer_model_cleared"), change("reviewer_model_trimmed")]);
        assert_eq!(reviewer.len(), 1, "{reviewer:?}");
        assert!(reviewer[0].starts_with("Reviewer models"), "{reviewer:?}");

        // Several Tasks of one kind produce one sentence, in reading order.
        let mixed = normalization_summary(&[
            change("approval_current_in_bundle"),
            change("approval_current_in_bundle"),
            change("human_review_without_checkout"),
        ]);
        assert_eq!(mixed.len(), 2, "{mixed:?}");
        assert!(mixed[0].starts_with("Approvals"), "{mixed:?}");
        assert!(mixed[1].starts_with("Tasks waiting"), "{mixed:?}");
    }
}
