// SPDX-License-Identifier: MPL-2.0
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"], js_name = invoke)]
    fn raw_invoke(cmd: &str, args: JsValue) -> js_sys::Promise;

    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "event"], js_name = "listen")]
    fn tauri_event_listen(event: &str, handler: &Closure<dyn Fn(JsValue)>) -> js_sys::Promise;
}

/// Progress event emitted by the backend `address_pr_review` per item / phase.
/// Mirrors `commands::pr::PrReviewProgress` on the backend.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct PrReviewProgress {
    pub task_id: String,
    pub kind: String,
    #[serde(default)]
    pub current: Option<usize>,
    #[serde(default)]
    pub total: Option<usize>,
    #[serde(default)]
    pub comment_id: Option<u64>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Subscribe to backend `pr-review-progress` Tauri events. Returns an opaque
/// guard whose `Drop` is a no-op — the closure must be kept alive (it is
/// `.forget()`ed inside) for the lifetime of the page. Calling repeatedly
/// adds independent listeners; callers should subscribe once per modal open
/// and ignore events whose `task_id` does not match.
pub fn subscribe_pr_review_progress<F: Fn(PrReviewProgress) + 'static>(handler: F) {
    let cb = Closure::wrap(Box::new(move |event: JsValue| {
        // Tauri delivers `{ event, id, payload }` — pull `payload` and decode.
        let payload = js_sys::Reflect::get(&event, &JsValue::from_str("payload"))
            .unwrap_or(JsValue::NULL);
        match serde_wasm_bindgen::from_value::<PrReviewProgress>(payload) {
            Ok(ev) => handler(ev),
            Err(e) => leptos::logging::warn!("[pr-review] bad progress payload: {:?}", e),
        }
    }) as Box<dyn Fn(JsValue)>);
    let promise = tauri_event_listen("pr-review-progress", &cb);
    wasm_bindgen_futures::spawn_local(async move {
        let _ = JsFuture::from(promise).await;
    });
    cb.forget();
}

async fn invoke(cmd: &str, args: JsValue) -> Result<JsValue, String> {
    JsFuture::from(raw_invoke(cmd, args))
        .await
        .map_err(js_error_to_string)
}

fn js_error_to_string(value: JsValue) -> String {
    value.as_string().unwrap_or_else(|| {
        js_sys::JSON::stringify(&value)
            .ok()
            .and_then(|s| s.as_string())
            .unwrap_or_else(|| "Tauri command failed".to_string())
    })
}

pub async fn create_pr(task_id: String) -> Result<String, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("create_pr", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// What one task came to in a bulk pull request run. Mirrors
/// `commands::pr::BulkPrOutcome` on the backend.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct BulkPrOutcome {
    pub task_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pr_url: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

pub async fn bulk_create_prs(task_ids: Vec<String>) -> Result<Vec<BulkPrOutcome>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskIds": task_ids })).unwrap();
    let response = invoke("bulk_create_prs", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// What a bulk pull request run tells the person when any task did not get one,
/// or `None` when every task did. A refused task is named with its reason, so a
/// mixed selection never reads as an overall success.
pub fn bulk_pr_failure_message(outcomes: &[BulkPrOutcome]) -> Option<String> {
    let failed: Vec<&BulkPrOutcome> = outcomes.iter().filter(|o| o.error.is_some()).collect();
    if failed.is_empty() {
        return None;
    }
    let created = outcomes.len() - failed.len();
    let reasons: Vec<String> = failed
        .iter()
        .map(|o| {
            let name = if o.title.trim().is_empty() { o.task_id.as_str() } else { o.title.as_str() };
            format!("\"{}\": {}", name, o.error.as_deref().unwrap_or_default())
        })
        .collect();
    Some(format!("{} completed, {} did not finish. {}", created, failed.len(), reasons.join(" ")))
}

#[cfg(test)]
mod bulk_pr_tests {
    use super::*;

    fn outcome(task_id: &str, title: &str, pr_url: Option<&str>, error: Option<&str>) -> BulkPrOutcome {
        BulkPrOutcome {
            task_id: task_id.to_string(),
            title: title.to_string(),
            pr_url: pr_url.map(str::to_string),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn an_all_successful_run_has_no_failure_message() {
        let outcomes = [outcome("a", "Add export", Some("https://github.com/o/r/pull/1"), None)];
        assert_eq!(bulk_pr_failure_message(&outcomes), None);
    }

    #[test]
    fn a_mixed_run_names_each_refused_task_with_its_reason() {
        let outcomes = [
            outcome("a", "Unreviewed change", None, Some("awaiting a Human Review decision")),
            outcome("b", "Done change", Some("https://github.com/o/r/pull/2"), None),
        ];
        assert_eq!(
            bulk_pr_failure_message(&outcomes).as_deref(),
            Some("1 completed, 1 did not finish. \"Unreviewed change\": awaiting a Human Review decision")
        );
    }

    #[test]
    fn a_refused_task_without_a_title_is_named_by_its_id() {
        let outcomes = [outcome("task-7", "", None, Some("no branch"))];
        assert_eq!(
            bulk_pr_failure_message(&outcomes).as_deref(),
            Some("0 completed, 1 did not finish. \"task-7\": no branch")
        );
    }
}

pub async fn sync_existing_pr(task_id: String) -> Result<Option<crate::models::Task>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("sync_existing_pr", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PrCandidate {
    pub url: String,
    pub number: u32,
    pub title: String,
    pub state: String,
    pub head_ref_name: String,
    pub reason: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PrPushRecoveryPlan {
    pub branch_name: String,
    pub commit_sha: String,
    pub commit_subject: String,
    pub author_name: String,
    pub author_email: String,
    pub suggested_email: Option<String>,
}

pub async fn find_pr_candidates(task_id: String) -> Result<Vec<PrCandidate>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("find_pr_candidates", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn get_pr_push_recovery(task_id: String) -> Result<PrPushRecoveryPlan, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("get_pr_push_recovery", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn recover_private_email_and_create_pr(task_id: String, author_email: String) -> Result<String, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "authorEmail": author_email,
    })).unwrap();
    let response = invoke("recover_private_email_and_create_pr", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn link_existing_pr(task_id: String, pr_url: String) -> Result<Option<crate::models::Task>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "prUrl": pr_url,
    })).unwrap();
    let response = invoke("link_pr", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn analyze_pr_comments(task_id: String) -> Result<crate::models::task::PrReviewPlan, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("analyze_pr_comments", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Whether the PR review dialog starts with "Auto-push branch" checked. Off:
/// applying review fixes commits them locally, and publishing the branch is a
/// choice made for that apply.
pub const PR_REVIEW_AUTO_PUSH_DEFAULT: bool = false;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AddressPrReviewOptions {
    /// Absent means off, the same as the backend reads it.
    #[serde(default)]
    pub auto_push: bool,
    #[serde(default)]
    pub dry_run: bool,
    /// Make completed fixes that no commit can be shown to carry again. Only
    /// the person asks for it; Apply never repeats them by itself.
    #[serde(default)]
    pub remake_unproven: bool,
}

pub async fn address_pr_review(
    task_id: String,
    plan: crate::models::task::PrReviewPlan,
    options: AddressPrReviewOptions,
) -> Result<crate::models::task::PrReviewApplyResult, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "plan": plan,
        "options": options,
    })).unwrap();
    let response = invoke("address_pr_review", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Mirrors `pr_apply::PrApplyOutcome` on the backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrApplyOutcome {
    Completed,
    Partial,
    Cancelled,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "error")]
pub enum PrApplyItemState {
    Running,
    Succeeded,
    Failed(String),
}

/// The backend's latest Apply of a task. `outcome` is `None` while it runs.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct PrApplyOperation {
    pub attempt_id: uuid::Uuid,
    pub dry_run: bool,
    /// The pull request and analysis of the plan it was started from.
    pub pr_url: String,
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub current: Option<usize>,
    pub total: Option<usize>,
    /// Keyed by comment id, as a string: a JSON object key.
    pub items: std::collections::BTreeMap<String, PrApplyItemState>,
    pub outcome: Option<PrApplyOutcome>,
    pub error: Option<String>,
    pub result: Option<crate::models::task::PrReviewApplyResult>,
    pub plan: Option<crate::models::task::PrReviewPlan>,
}

/// `watched` is the attempt being followed, so that it is still answered if it
/// was withdrawn for having nothing to do.
pub async fn get_pr_apply_operation(
    task_id: String,
    watched: Option<String>,
) -> Result<Option<PrApplyOperation>, String> {
    let args = serde_json::json!({ "taskId": task_id, "watched": watched });
    let args = serde_wasm_bindgen::to_value(&args).unwrap();
    let response = invoke("get_pr_apply_operation", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn discuss_pr_review_questions(
    task_id: String,
    plan: crate::models::task::PrReviewPlan,
) -> Result<crate::models::task::PrReviewPlan, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "plan": plan,
    })).unwrap();
    let response = invoke("discuss_pr_review_questions", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Saves only the Human's fix-instruction overrides; no agent runs.
pub async fn save_pr_review_instructions(
    task_id: String,
    plan: crate::models::task::PrReviewPlan,
) -> Result<crate::models::task::PrReviewPlan, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "plan": plan,
    })).unwrap();
    let response = invoke("save_pr_review_instructions", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Records the Human's attestation that the tests passed for one review item's
/// fix. A fix-related reply is posted only while this record applies.
pub async fn attest_pr_review_fix_tests(
    task_id: String,
    comment_id: u64,
    command: String,
    tested_tree: String,
    expected_pr_url: String,
) -> Result<crate::models::task::PrReviewPlan, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "commentId": comment_id,
        "command": command,
        "testedTree": tested_tree,
        "expectedPrUrl": expected_pr_url,
    })).unwrap();
    let response = invoke("attest_pr_review_fix_tests", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Result of `sync_pr_review_replies` — mirrors `commands::pr::SyncPrRepliesResult`.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct SyncPrRepliesResult {
    pub replied: u32,
    #[serde(default)]
    pub discovered: u32,
    #[serde(default)]
    pub unmatched: u32,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub fix_pending: u32,
    #[serde(default)]
    pub awaiting_approval: u32,
    #[serde(default)]
    pub held_uncertain: u32,
    #[serde(default)]
    pub reply_stages: Vec<FixReplyStage>,
}

/// The lifecycle stage of a fix. Mirrors `domain::pr_reply_stage::ReplyStage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStage {
    Suggested,
    AppliedLocally,
    Tested,
    Committed,
    Published,
    VerifiedRemotely,
}

/// Why the recorded test evidence does or does not apply to a fix. Mirrors
/// `domain::pr_reply_stage::EvidenceStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Missing,
    Recorded,
    Failed,
    Malformed,
    Stale,
    Mismatched,
}

/// One approved fix's stage and evidence status. Mirrors `FixReplyStage`.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct FixReplyStage {
    pub comment_id: Option<u64>,
    pub stage: ReplyStage,
    pub evidence: EvidenceStatus,
}

/// A short, person-readable summary of the fix stages, or `None` when there are
/// no approved fixes. Each evidence problem is named, not folded into "untested".
pub fn reply_stage_summary(stages: &[FixReplyStage]) -> Option<String> {
    if stages.is_empty() {
        return None;
    }
    let parts: Vec<String> = stages
        .iter()
        .map(|s| {
            let stage = match s.stage {
                ReplyStage::Suggested => "suggested",
                ReplyStage::AppliedLocally => "applied locally",
                ReplyStage::Tested => "tested",
                ReplyStage::Committed => "committed",
                ReplyStage::Published => "published (not re-read)",
                ReplyStage::VerifiedRemotely => "verified on GitHub",
            };
            let evidence = match s.evidence {
                EvidenceStatus::Missing => "no test evidence",
                EvidenceStatus::Recorded => "tested",
                EvidenceStatus::Failed => "test run failed",
                EvidenceStatus::Malformed => "test evidence incomplete",
                EvidenceStatus::Stale => "test evidence stale",
                EvidenceStatus::Mismatched => "test evidence for another comment",
            };
            match s.comment_id {
                Some(id) => format!("comment {id}: {stage}, {evidence}"),
                None => format!("{stage}, {evidence}"),
            }
        })
        .collect();
    Some(format!("Fix status: {}", parts.join("; ")))
}

/// A reply the person approved, with the exact text they were shown.
/// Mirrors `commands::pr::ApprovedPublicReply`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ApprovedPublicReply {
    pub comment_id: u64,
    pub body: String,
    pub accept_possible_duplicate: bool,
}

pub async fn sync_pr_review_replies(
    task_id: String,
    approved: Vec<ApprovedPublicReply>,
) -> Result<SyncPrRepliesResult, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "approved": approved,
    }))
    .unwrap();
    let response = invoke("sync_pr_review_replies", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// A fix a read found on the pull request, and the commit it was found in.
/// Mirrors `commands::pr::VerifiedFix`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct VerifiedFix {
    pub comment_id: Option<u64>,
    pub commit: String,
}

/// The stored plan after a reconciliation, and each approved Fix's stage as the
/// same read showed it. Mirrors `commands::pr::ReconciledPrReview`.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ReconciledPrReview {
    pub plan: crate::models::task::PrReviewPlan,
    pub reply_stages: Vec<FixReplyStage>,
    /// The fixes this read itself found on the pull request.
    pub verified: Vec<VerifiedFix>,
    /// Why the pull request could not be checked. `plan` then holds what an
    /// earlier check recorded.
    pub refusal: Option<String>,
    /// Which fix commits the Task's publication record is also about.
    #[serde(default)]
    pub publication_history: Option<crate::models::task::PublicationHistory>,
    /// Auto-push would push none of the committed fixes, and applying again does not
    /// change that: the Task awaits its Human Review decision, or the commit it would
    /// push is one only a person may publish.
    #[serde(default)]
    pub auto_push_held: bool,
}

/// Makes the stored plan agree with the task branch and the pull request as they
/// are now. It runs no agent and commits, pushes and posts nothing. `None` when
/// the Task has no plan for its pull request.
pub async fn reconcile_pr_review_fixes(task_id: String) -> Result<Option<ReconciledPrReview>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("reconcile_pr_review_fixes", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn refresh_task_pr_state(task_id: String) -> Result<Option<crate::models::Task>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("refresh_task_pr_state", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// What GitHub last said about the pull requests linked to `project_id`'s
/// tasks. Answered from the backend's memory: it never reaches GitHub, so the
/// board may ask on every refresh.
pub async fn list_pr_statuses(project_id: String) -> Result<Vec<crate::models::PrStatusEntry>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "projectId": project_id })).unwrap();
    let response = invoke("list_pr_statuses", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Ask GitHub about a task's open pull requests now. What follows is what
/// the background poll would do: an open pull request never moves the task
/// or ends its work, and a merge or closure acts only on a task in a delivery
/// column. Answers with the refreshed entries, a failure inside each.
pub async fn refresh_pr_status(task_id: String) -> Result<Vec<crate::models::PrStatusEntry>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("refresh_pr_status", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// The identities a person acknowledges when a merged pull request's head
/// evolved past the approved work. Sent back exactly as previewed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EvolvedAcknowledgment {
    pub pr_url: String,
    pub base_branch: String,
    pub task_base: String,
    #[serde(default)]
    pub common_base: Option<String>,
    #[serde(default)]
    pub real_parent: Option<String>,
    pub approved_commit: String,
    #[serde(default)]
    pub published_commit: Option<String>,
    pub merged_head: String,
    pub merge_commit: String,
    #[serde(default)]
    pub task_branch_tip: Option<String>,
    pub review_arrival: u32,
    #[serde(default)]
    pub checkout_head: Option<String>,
    #[serde(default)]
    pub checkout_ref: Option<String>,
    pub assessment_version: String,
    pub approved_paths_version: String,
}

/// The Git evidence that controls the gate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct DeliveryProof {
    /// `identical_tree` or `composed_content`.
    pub mode: String,
    pub merged_head_tree: String,
    pub integrated_tree: String,
    pub common_base: Option<String>,
    pub real_parent: Option<String>,
    pub composed_tree: Option<String>,
    #[serde(default)]
    pub approved_paths: Vec<PathEvolution>,
}

/// A commit that changed an approved path after the approval.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct LaterChange {
    pub commit: String,
    /// `base_branch`, `integration`, `task_branch` or `undetermined`.
    pub origin: String,
}

/// What the merge holds of an approved path that later commits changed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct PathEvolution {
    pub path: String,
    pub back_to_task_base: bool,
    /// The approved file mode, when the merge has another.
    #[serde(default)]
    pub lost_mode: Option<String>,
    pub added_lines: u32,
    pub added_lines_present: u32,
    pub removed_lines: u32,
    pub removed_lines_present: u32,
    pub changes: Vec<LaterChange>,
    /// Why the reviewer says a follow-up deleted this added file on purpose.
    #[serde(default)]
    pub intentional_removal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct AssessedItem {
    pub requirement: String,
    pub classification: String,
    #[serde(default)]
    pub explanation: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub effective: String,
}

/// The reviewer's statement that deleting approved files was intentional.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct IntentionalRemoval {
    pub paths: Vec<String>,
    pub explanation: String,
    pub evidence: Vec<String>,
}

/// The reviewer's functional assessment. It informs; the backend lets it gate
/// only the deletion of a file the approval added.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct FunctionalAssessment {
    /// `nothing_reported_left_out`, `do_not_close_silently` or `not_verified`.
    pub recommendation: String,
    pub unavailable: Option<String>,
    pub author: Option<String>,
    pub items: Vec<AssessedItem>,
    #[serde(default)]
    pub intentional_removals: Vec<IntentionalRemoval>,
}

/// What the backend verified about an evolved merge, shown before the person
/// acknowledges it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct EvolvedAcknowledgmentPreview {
    pub acknowledgment: EvolvedAcknowledgment,
    #[serde(default)]
    pub differing_paths: Vec<String>,
    pub proof: DeliveryProof,
    pub assessment: FunctionalAssessment,
    pub assessment_path: String,
}

/// Ask SlashIt to reverify a merged delivery before finishing its Task. The
/// backend reads current GitHub state and rechecks the approved content and
/// Task ownership; the drawer displays this as a separate Human action.
/// `acknowledgment` is the person's explicit confirmation of an evolved merge.
pub async fn reconcile_merged_delivery(
    task_id: String,
    pr_url: Option<String>,
    acknowledgment: Option<EvolvedAcknowledgment>,
) -> Result<crate::models::Task, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "prUrl": pr_url,
        "acknowledgment": acknowledgment,
    }))
    .unwrap();
    let response = invoke("reconcile_merged_delivery", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Verify against fresh GitHub evidence that a merged Task's approved work
/// evolved and was integrated. Writes nothing.
pub async fn preview_merged_acknowledgment(
    task_id: String,
    pr_url: Option<String>,
) -> Result<EvolvedAcknowledgmentPreview, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "prUrl": pr_url,
    }))
    .unwrap();
    let response = invoke("preview_merged_acknowledgment", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Close a Task without delivery: its pull request closed unmerged
/// (`confirmed_head` is the head the person was shown), or it links none and
/// is cancelled, or superseded when `superseded_by` names the replacement.
pub async fn close_task_without_delivery(
    task_id: String,
    pr_url: Option<String>,
    confirmed_head: Option<String>,
    reason: String,
    superseded_by: Option<String>,
) -> Result<crate::models::Task, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "prUrl": pr_url,
        "confirmedHead": confirmed_head,
        "reason": reason,
        "supersededBy": superseded_by,
    }))
    .unwrap();
    let response = invoke("close_task_without_delivery", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// What the pull request section offers for the task's published stacked
/// branch. Reads only.
pub async fn get_published_restack_status(
    task_id: String,
) -> Result<Option<crate::models::RepublishStatus>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("get_published_restack_status", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Restack the task's published branch onto the branch its parent landed on,
/// update its remote branch with a guarded force push, and retarget its pull
/// request; or finish that after an interruption. Only after confirmation.
pub async fn restack_published_task(task_id: String) -> Result<crate::models::RepublishOutcome, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("restack_published_task", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Go back to the tip an unfinished restack started from. Never touches origin.
pub async fn discard_published_restack(task_id: String) -> Result<(), String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    invoke("discard_published_restack", args).await?;
    Ok(())
}

/// What publishing the task's branch would deliver, with its diffs. Pushes
/// nothing.
pub async fn inspect_task_publication(
    task_id: String,
) -> Result<crate::models::PublicationInspection, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("inspect_task_publication", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Publish exactly `commit` to the task's existing pull request. The backend
/// revalidates the commit, the branch, the pull request and the inspected
/// `remote_head` before it pushes.
/// Publication never approves the task.
pub async fn publish_task_to_pr(
    task_id: String,
    branch: String,
    commit: String,
    pr_url: String,
    remote_head: String,
) -> Result<crate::models::PrPublication, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "branch": branch,
        "commit": commit,
        "prUrl": pr_url,
        "remoteHead": remote_head,
    }))
    .unwrap();
    let response = invoke("publish_task_to_pr", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Settle the request to open a pull request whose outcome was never learned
/// (`token` is the record the person was shown): link the pull request they
/// found, after the backend checks it is this branch's own, or record their
/// confirmation that none exists. Neither pushes or creates anything.
pub async fn resolve_unconfirmed_pr_create(
    task_id: String,
    token: crate::models::UnconfirmedPrCreate,
    resolution: crate::models::UnconfirmedResolution,
) -> Result<crate::models::ResolveUnconfirmedOutcome, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "token": token,
        "resolution": resolution,
    }))
    .unwrap();
    let response = invoke("resolve_unconfirmed_pr_create", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// The `owner/repository` `gh` works in for the task's project, to show beside
/// an unanswered request. `None` when `gh` cannot say.
pub async fn get_unconfirmed_pr_repository(task_id: String) -> Result<Option<String>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("get_unconfirmed_pr_repository", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_review_dialog_starts_with_auto_push_off() {
        const { assert!(!PR_REVIEW_AUTO_PUSH_DEFAULT) };
    }

    #[test]
    fn options_without_auto_push_deserialize_as_off() {
        let options: AddressPrReviewOptions = serde_json::from_str("{}").unwrap();
        assert!(!options.auto_push);
        assert!(!options.dry_run);
        assert!(!options.remake_unproven);
    }

    #[test]
    fn an_explicit_auto_push_is_kept() {
        let options: AddressPrReviewOptions =
            serde_json::from_str(r#"{"auto_push":true}"#).unwrap();
        assert!(options.auto_push);
    }
}

/// What the backend's `commands::stack_supersession::Preview` reports.
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
pub struct StackSupersessionPreview {
    pub state: String,
    pub parent_branch: Option<String>,
    pub parent_tip: Option<String>,
    pub child_branch: Option<String>,
    pub child_tip: Option<String>,
    pub pr_number: u64,
    pub merge_commit: Option<String>,
    pub target_branch: Option<String>,
    #[serde(default)]
    pub covered_paths: Vec<String>,
    #[serde(default)]
    pub refusals: Vec<String>,
    pub can_apply: bool,
}

/// What recording the stacked Task as superseded by merged pull request
/// `pr_number` would do. Reads only.
pub async fn preview_stack_supersession(
    task_id: String,
    pr_number: u64,
) -> Result<StackSupersessionPreview, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id, "prNumber": pr_number })).unwrap();
    let response = invoke("preview_stack_supersession", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Record the supersession, giving back the identities the preview showed.
pub async fn apply_stack_supersession(task_id: String, preview: &StackSupersessionPreview) -> Result<(), String> {
    let need = |v: &Option<String>| v.clone().ok_or_else(|| "The preview is incomplete.".to_string());
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({
        "taskId": task_id,
        "prNumber": preview.pr_number,
        "shown": {
            "parentTip": need(&preview.parent_tip)?,
            "childTip": need(&preview.child_tip)?,
            "mergeCommit": need(&preview.merge_commit)?,
            "targetBranch": need(&preview.target_branch)?,
        },
    }))
    .unwrap();
    invoke("apply_stack_supersession", args).await?;
    Ok(())
}

/// What a pull request opened now would publish, and whether it can.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct PrDescriptionPreview {
    pub text: String,
    /// An unedited agent proposal.
    pub generated: bool,
    /// Written for another commit than the branch is at now.
    pub stale: bool,
}

/// Exactly the description a pull request opened now would get. Reads only.
pub async fn preview_pr_description(task_id: String) -> Result<PrDescriptionPreview, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id })).unwrap();
    let response = invoke("preview_pr_description", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Ask for a description to be prepared for the branch as it is now. One short
/// read-only agent run; `replace` allows it to replace text the person saved.
pub async fn generate_pr_description(task_id: String, replace: bool) -> Result<PrDescriptionPreview, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id, "replace": replace })).unwrap();
    let response = invoke("generate_pr_description", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

/// Save (or clear, with `None`) the person's public pull request description.
/// Refused by the backend once a pull request is linked.
pub async fn set_task_pr_description(
    task_id: String,
    text: Option<String>,
) -> Result<Option<crate::models::Task>, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "taskId": task_id, "text": text })).unwrap();
    let response = invoke("set_task_pr_description", args).await?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}
