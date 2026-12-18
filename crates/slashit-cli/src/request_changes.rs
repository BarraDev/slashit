// SPDX-License-Identifier: MPL-2.0
//! What `slashit request-changes` shows before it files a proposal, built from the review and delivery answers the instance gave.
//!
//! Nothing here decides anything: the instance re-checks the Task and candidate
//! when the request is filed and again when a person confirms it.

use serde_json::Value;

/// The longest feedback the instance accepts, in characters.
pub const MAX_FEEDBACK_CHARS: usize = 20_000;

/// What the person is shown, and the exact commit the request will name.
#[derive(Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub commit: String,
    pub feedback: String,
    pub summary: String,
}

/// Check the feedback and the Task as read, and describe the request. `Err`
/// is an actionable reason that nothing was sent.
pub fn confirmation(feedback: &str, review: &Value, delivery: &Value) -> Result<Confirmation, String> {
    let feedback = feedback.trim();
    if feedback.is_empty() {
        return Err("Give non-empty feedback with --feedback.".to_string());
    }
    if feedback.chars().count() > MAX_FEEDBACK_CHARS {
        return Err(format!("The feedback is longer than {MAX_FEEDBACK_CHARS} characters."));
    }
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let title = text(review, "title").unwrap_or_default();
    let status = text(review, "status").unwrap_or_default();
    if status != "human_review" {
        let hint = if text(delivery, "pull_request").is_some() {
            " A published Task must be reopened for review first (Review again in the Task Drawer)."
        } else {
            ""
        };
        return Err(format!(
            "\u{201c}{title}\u{201d} is in {status}, not human_review, so changes cannot be requested.{hint}"
        ));
    }
    let approval = review.get("approval").filter(|a| !a.is_null());
    let Some(commit) = approval.and_then(|a| text(a, "branch_tip")) else {
        let why = text(review, "approval_error")
            .unwrap_or_else(|| "The branch's commit could not be read.".to_string());
        return Err(format!("The candidate commit is unknown, so nothing was requested: {why}"));
    };
    if approval.and_then(|a| text(a, "approved_tip")).is_some()
        && review.get("decisions").and_then(Value::as_array).is_some_and(|d| {
            d.last().is_some_and(|e| e.get("decision").and_then(Value::as_str) == Some("approved"))
        })
        && approval.and_then(|a| a.get("coverage")).and_then(Value::as_str) == Some("current")
    {
        return Err("These changes are already approved, so changes cannot be requested.".to_string());
    }
    let pull_request = text(delivery, "pull_request").unwrap_or_else(|| "none".to_string());
    let head = delivery
        .get("published_head")
        .and_then(|h| h.get("head"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let summary = format!(
        "Task:         {title}\nState:        {status}\nCandidate:    {commit}\nPull request: {pull_request}\nPR head:      {head}\nFeedback:\n{feedback}\n\nThis is only a proposal. Nothing changes until a person confirms it in the Task Drawer; then the Task moves to Queue and runs again with the feedback they confirm. Nothing is approved, published, pushed or merged."
    );
    Ok(Confirmation { commit, feedback: feedback.to_string(), summary })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TIP: &str = "0123456789abcdef0123456789abcdef01234567";

    fn review(status: &str) -> Value {
        json!({"title": "T", "status": status, "decisions": [],
               "approval": {"coverage": "not_applicable", "branch_tip": TIP}})
    }

    #[test]
    fn feedback_and_the_shown_candidate_are_what_is_sent() {
        let c = confirmation("  fix it \n", &review("human_review"), &json!({})).unwrap();
        assert_eq!(c.commit, TIP);
        assert_eq!(c.feedback, "fix it");
        assert!(c.summary.contains(TIP) && c.summary.contains("only a proposal"));
    }

    #[test]
    fn empty_feedback_is_refused() {
        assert!(confirmation(" \n", &review("human_review"), &json!({})).is_err());
    }

    #[test]
    fn a_task_outside_human_review_is_refused_with_the_way_forward() {
        let err = confirmation("x", &review("pr_created"), &json!({"pull_request": "https://github.com/o/r/pull/1"}))
            .unwrap_err();
        assert!(err.contains("pr_created") && err.contains("Review again"), "{err}");
        assert!(confirmation("x", &review("in_progress"), &json!({})).unwrap_err().contains("in_progress"));
    }

    #[test]
    fn an_unreadable_candidate_is_refused() {
        let review = json!({"title": "T", "status": "human_review", "approval": null, "approval_error": "slow"});
        assert!(confirmation("x", &review, &json!({})).unwrap_err().contains("slow"));
    }

    #[test]
    fn a_current_approval_is_refused() {
        let review = json!({"title": "T", "status": "human_review",
            "decisions": [{"decision": "approved"}],
            "approval": {"coverage": "current", "branch_tip": TIP, "approved_tip": TIP}});
        assert!(confirmation("x", &review, &json!({})).unwrap_err().contains("already approved"));
    }
}
