// SPDX-License-Identifier: MPL-2.0
//! Reading one Task's PR Comment Review for the control channel
//! (`IpcRequest::GetPrCommentReview`).
//!
//! [`check_head`] reads the pull request's head from GitHub, and nothing else.
//! [`pr_comment_review`] is a pure function of a Task record and that
//! observation: it takes the record by shared reference and has no access to the analyzer, the agent
//! runner, the approval writers or storage, so a read cannot analyze, start
//! an agent, change an approval or edit the plan. It shows the same derived
//! delivery state the review dialog does: the lifecycle backfill from the
//! last Apply and the Task's PR-level reply records are applied to a copy of
//! the stored plan, never to the plan itself.

use slashit_ipc::pr_comment_review::{
    PrCommentReview, PrCommentReviewApply, PrCommentReviewComment, PrCommentReviewExecution,
    PrCommentReviewFinding, PrCommentReviewHeadCheck, PrCommentReviewHeadState,
    PrCommentReviewPlan, PrCommentReviewPublication,
};

use crate::domain::task::{
    ExternalRef, PrCommentKind, PrReviewDecision, PrReviewPlan, TaskStatus,
};
use crate::domain::Task;

/// A question the PR review agent left for a person: an item of the stored plan
/// it could not decide. Re-discussing it with a note, or deciding it otherwise,
/// is the answer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingReviewQuestion {
    pub task_id: uuid::Uuid,
    pub comment_id: u64,
    pub summary: String,
    pub question: String,
}

/// The questions of `task` that are waiting for a person. None once the Task is
/// Done, or the plan's pull request is no longer the one the Task links, or
/// that pull request is recorded merged or closed. An item without a comment of
/// its own cannot be answered, so it is not listed.
pub(crate) fn pending_questions(task: &Task) -> Vec<PendingReviewQuestion> {
    let (Some(plan), Some(pr_url)) = (&task.pr_review_plan, task.authoritative_pr_url()) else {
        return Vec::new();
    };
    let ended = task.external_refs.iter().any(|r| {
        matches!(
            r,
            ExternalRef::GithubPr { url, state: Some(state), .. }
                if (state.eq_ignore_ascii_case("MERGED") || state.eq_ignore_ascii_case("CLOSED"))
                    && crate::pr_status::same_pr_url(url, pr_url)
        )
    });
    if task.status == TaskStatus::Done || ended || !super::same_pull_request(&plan.pr_url, pr_url) {
        return Vec::new();
    }
    plan.items
        .iter()
        .filter(|item| item.decision == PrReviewDecision::Question)
        .filter_map(|item| {
            let comment_id = item.comment_id?;
            let unique = plan.items.iter().filter(|i| i.comment_id == Some(comment_id)).count() == 1;
            unique.then(|| PendingReviewQuestion {
                task_id: task.id,
                comment_id,
                summary: item.summary.clone(),
                question: item.reasoning.clone(),
            })
        })
        .collect()
}

#[tauri::command]
pub async fn list_pending_review_questions(
    state: tauri::State<'_, crate::AppState>,
) -> Result<Vec<PendingReviewQuestion>, String> {
    let tasks = state.task.tasks.read().await;
    Ok(tasks.values().flat_map(pending_questions).collect())
}

/// Compare the head the stored plan was analyzed at with the head of the
/// Task's pull request on GitHub now. GitHub is read only when there is a
/// stored head and the plan is about the pull request the Task links.
pub(crate) async fn check_head(task: &Task) -> PrCommentReviewHeadCheck {
    use PrCommentReviewHeadState::{Current, Stale, Unavailable, Unknown};
    let not_compared = |state, reason: &str| PrCommentReviewHeadCheck {
        state,
        observed_head_oid: None,
        reason: Some(reason.to_string()),
    };
    let Some(plan) = &task.pr_review_plan else {
        return not_compared(Unknown, "no review plan is stored");
    };
    let Some(analyzed) = &plan.analyzed_head_oid else {
        return not_compared(Unknown, "the stored plan records no analyzed head");
    };
    let Some(pr_url) = task.authoritative_pr_url() else {
        return not_compared(Unavailable, "the Task links no pull request");
    };
    if !super::same_pull_request(&plan.pr_url, pr_url) {
        return not_compared(
            Unavailable,
            "the stored plan is for another pull request than the Task links",
        );
    }
    // Bounded by the status check's timeout, which also ends gh's process group.
    match super::current_pr_head_oid(pr_url).await {
        Ok(head) => PrCommentReviewHeadCheck {
            state: if head == *analyzed { Current } else { Stale },
            observed_head_oid: Some(head),
            reason: None,
        },
        Err(error) => not_compared(Unavailable, error.trim()),
    }
}

/// One Task's PR Comment Review, as SlashIt holds it, with the head
/// observation [`check_head`] made for it.
pub(crate) fn pr_comment_review(
    task: &Task,
    head_check: PrCommentReviewHeadCheck,
) -> PrCommentReview {
    PrCommentReview {
        task_id: task.id.to_string(),
        task_title: task.title.clone(),
        task_pr_url: task.authoritative_pr_url().map(str::to_string),
        head_check,
        plan: task.pr_review_plan.as_ref().map(|stored| {
            let mut plan = stored.clone();
            plan.backfill_lifecycle_from_last_apply();
            super::apply_pr_reply_records(&mut plan, &task.pr_reply_records);
            plan_view(&plan)
        }),
    }
}

fn plan_view(plan: &PrReviewPlan) -> PrCommentReviewPlan {
    let identity = super::pull_request_identity(&plan.pr_url);
    let ids = finding_ids(plan);
    PrCommentReviewPlan {
        pr_url: plan.pr_url.clone(),
        repository: identity.as_ref().map(|(repo, _)| repo.clone()),
        pr_number: identity.map(|(_, number)| number),
        analyzed_head_oid: plan.analyzed_head_oid.clone(),
        analyzed_worktree_oid: plan.analyzed_worktree_oid.clone(),
        generated_at: plan.generated_at.to_rfc3339(),
        analyzed_at: plan.analyzed_at.map(|t| t.to_rfc3339()),
        review_decision: plan.review_decision.clone(),
        human_edit_revision: plan.human_edit_revision,
        findings: plan
            .items
            .iter()
            .zip(ids)
            .map(|(item, finding_id)| {
                let comment = item.comment_id.and_then(|id| plan.comment_for(id));
                let human_override = item
                    .proposed_change_override
                    .clone()
                    .filter(|text| !text.trim().is_empty());
                PrCommentReviewFinding {
                    finding_id,
                    comment_id: item.comment_id,
                    comment: comment.map(|c| PrCommentReviewComment {
                        kind: kind_name(&c.kind).to_string(),
                        author: c.author.clone(),
                        author_association: c.author_association.clone(),
                        body: c.body.clone(),
                        path: c.path.clone(),
                        line: c.line,
                        url: c.url.clone(),
                        created_at: c.created_at.map(|t| t.to_rfc3339()),
                        updated_at: c.updated_at.map(|t| t.to_rfc3339()),
                    }),
                    summary: item.summary.clone(),
                    reasoning: item.reasoning.clone(),
                    decision: decision_name(&item.decision).to_string(),
                    original_proposal: item.proposed_change.clone(),
                    human_override,
                    effective_instruction: item.effective_proposed_change().to_string(),
                    approved: item.approved,
                    selected_for_fix: item.approved && item.decision == PrReviewDecision::Fix,
                    user_note: Some(item.user_note.clone()).filter(|n| !n.trim().is_empty()),
                    execution: PrCommentReviewExecution {
                        fix_done: item.fix_done,
                        fix_uncommitted: item.fix_uncommitted,
                        fix_commit: item.fix_commit.clone(),
                        fix_before_tree: item.fix_effect.as_ref().map(|e| e.before_tree.clone()),
                        fix_after_tree: item.fix_effect.as_ref().map(|e| e.after_tree.clone()),
                        last_agent_summary: item.last_agent_summary.clone(),
                        last_error: item.last_error.clone(),
                    },
                    publication: PrCommentReviewPublication {
                        reply_posted: item.reply_posted,
                        reply_uncertain: item.reply_uncertain,
                        reply_comment_id: item.reply_comment_id,
                        reply_text: item.pr_reply_text.clone(),
                    },
                }
            })
            .collect(),
        last_apply: plan.last_apply.as_ref().map(|a| PrCommentReviewApply {
            applied_at: a.applied_at.to_rfc3339(),
            dry_run: a.dry_run,
            agent_summary: a.agent_summary.clone(),
            fixed_ids: a.fixed_ids.clone(),
            skipped_ids: a.skipped_ids.clone(),
            failed_ids: a.failed_ids.clone(),
            fix_errors: a.fix_errors.clone(),
            pushed: a.pushed,
            push_branch: a.push_branch.clone(),
            push_error: a.push_error.clone(),
            replies_posted: a.replies_posted,
            reply_errors: a.reply_errors.clone(),
        }),
    }
}

/// One id per item, in item order, derived only from the stored plan: the
/// comment's kind and GitHub id when the plan holds that comment once (kinds
/// number their comments separately, so the id alone is not an identity), the
/// bare id when it holds it ambiguously or not at all, and the item's 1-based
/// position when it names no comment. A repeat gets `#<n>` appended, so every
/// id is unique within the answer.
fn finding_ids(plan: &PrReviewPlan) -> Vec<String> {
    let mut seen = std::collections::HashMap::<String, usize>::new();
    plan.items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let base = match item.comment_id {
                Some(id) => match plan.comment_for(id) {
                    Some(comment) => format!("{}:{id}", kind_name(&comment.kind)),
                    None => format!("comment:{id}"),
                },
                None => format!("item:{}", idx + 1),
            };
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                base
            } else {
                format!("{base}#{count}")
            }
        })
        .collect()
}

fn kind_name(kind: &PrCommentKind) -> &'static str {
    match kind {
        PrCommentKind::Inline => "inline",
        PrCommentKind::Review => "review",
        PrCommentKind::Conversation => "conversation",
    }
}

fn decision_name(decision: &PrReviewDecision) -> &'static str {
    match decision {
        PrReviewDecision::Fix => "fix",
        PrReviewDecision::Skip => "skip",
        PrReviewDecision::Question => "question",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::task::{FixEffect, PrReviewComment};
    use crate::test_helpers::create_test_pr_review_setup;

    #[test]
    fn a_question_is_pending_until_it_is_answered_or_its_pull_request_ends() {
        let (mut task, plan) = create_test_pr_review_setup();
        task.pr_url = Some(plan.pr_url.clone());
        task.status = TaskStatus::PrCreated;
        let mut plan = plan;
        plan.items[0].decision = PrReviewDecision::Question;
        plan.items[0].comment_id = Some(7);
        for item in plan.items.iter_mut().skip(1) {
            item.decision = PrReviewDecision::Skip;
        }
        let asked = |task: &Task| {
            pending_questions(task).iter().map(|q| q.comment_id).collect::<Vec<_>>()
        };
        task.pr_review_plan = Some(plan.clone());
        assert_eq!(asked(&task), [7]);

        // Answered, rejected, or re-analyzed away.
        for decision in [PrReviewDecision::Fix, PrReviewDecision::Skip] {
            task.pr_review_plan.as_mut().unwrap().items[0].decision = decision;
            assert!(asked(&task).is_empty());
        }
        task.pr_review_plan = Some(plan.clone());
        task.pr_review_plan.as_mut().unwrap().items[0].comment_id = None;
        assert!(asked(&task).is_empty(), "nothing can answer it");
        task.pr_review_plan = Some(plan.clone());

        // Cancelled: the Task finished, or links another pull request.
        task.status = TaskStatus::Done;
        assert!(asked(&task).is_empty());
        task.status = TaskStatus::PrCreated;
        task.pr_url = Some("https://github.com/o/other/pull/9".to_string());
        assert!(asked(&task).is_empty());

        // Expired: GitHub ended the pull request.
        task.pr_url = Some(plan.pr_url.clone());
        for state in ["CLOSED", "MERGED"] {
            task.external_refs = vec![serde_json::from_value(serde_json::json!({
                "ref_type": "github_pr", "url": plan.pr_url, "number": 1, "repo": "o/r", "state": state,
            }))
            .unwrap()];
            assert!(asked(&task).is_empty(), "{state}");
        }
    }

    fn view_of(task: &Task) -> PrCommentReview {
        let unread = PrCommentReviewHeadCheck {
            state: PrCommentReviewHeadState::Unknown,
            observed_head_oid: None,
            reason: None,
        };
        pr_comment_review(task, unread)
    }

    fn fixture() -> Task {
        let (mut task, mut plan) = create_test_pr_review_setup();
        plan.analyzed_head_oid = Some("a".repeat(40));
        plan.items[0].proposed_change_override = Some("Delete it and its import.".into());
        plan.items[0].fix_done = true;
        plan.items[0].fix_commit = Some("c".repeat(40));
        plan.items[0].fix_effect = Some(FixEffect {
            before_tree: "1".repeat(40),
            after_tree: "2".repeat(40),
        });
        plan.items[0].reply_posted = true;
        plan.items[0].reply_comment_id = Some(9001);
        // A review comment that shares inline comment 101's number, and an
        // item with no comment, to pin the identity rules.
        plan.comments.push(PrReviewComment {
            id: Some(7),
            kind: PrCommentKind::Review,
            ..plan.comments[0].clone()
        });
        let mut review_item = plan.items[1].clone();
        review_item.comment_id = Some(7);
        plan.items.push(review_item);
        let mut loose = plan.items[1].clone();
        loose.comment_id = None;
        plan.items.push(loose.clone());
        plan.items.push(loose);
        task.pr_review_plan = Some(plan);
        task
    }

    /// Two reads of the same stored review name every finding alike, and the
    /// ids are unique and derived from the comment's identity.
    #[test]
    fn finding_ids_are_stable_across_reads() {
        let task = fixture();
        let first = view_of(&task);
        let second = view_of(&task);
        assert_eq!(first, second);
        let ids: Vec<_> = first
            .plan
            .as_ref()
            .unwrap()
            .findings
            .iter()
            .map(|f| f.finding_id.as_str())
            .collect();
        assert_eq!(ids, ["inline:101", "inline:102", "review:7", "item:4", "item:5"]);
        // A JSON round trip, which is what the CLI reads, keeps them.
        let wire = serde_json::to_value(&first).unwrap();
        let back: PrCommentReview = serde_json::from_value(wire).unwrap();
        assert_eq!(back, first);
    }

    #[test]
    fn ids_repeat_only_with_a_suffix() {
        let mut task = fixture();
        let plan = task.pr_review_plan.as_mut().unwrap();
        let again = plan.items[0].clone();
        plan.items.push(again);
        let view = view_of(&task);
        let last = view.plan.unwrap().findings.pop().unwrap();
        assert_eq!(last.finding_id, "inline:101#2");
    }

    #[test]
    fn a_finding_shows_proposal_override_and_evidence() {
        let task = fixture();
        let view = view_of(&task);
        assert_eq!(view.task_pr_url.as_deref(), Some("https://github.com/test-org/test-repo/pull/42"));
        let plan = view.plan.unwrap();
        assert_eq!(plan.pr_number, Some(42));
        assert_eq!(plan.repository.as_deref(), Some("test-org/test-repo"));
        assert_eq!(plan.analyzed_head_oid, Some("a".repeat(40)));
        let fix = &plan.findings[0];
        assert_eq!(fix.comment.as_ref().unwrap().body, "This variable is unused.");
        assert_eq!(fix.original_proposal, "Delete the variable.");
        assert_eq!(fix.human_override.as_deref(), Some("Delete it and its import."));
        assert_eq!(fix.effective_instruction, "Delete it and its import.");
        assert_eq!(fix.decision, "fix");
        assert!(fix.approved && fix.selected_for_fix);
        assert_eq!(fix.execution.fix_commit, Some("c".repeat(40)));
        assert_eq!(fix.execution.fix_after_tree, Some("2".repeat(40)));
        assert!(fix.publication.reply_posted);
        assert_eq!(fix.publication.reply_comment_id, Some(9001));
        let skip = &plan.findings[1];
        assert_eq!(skip.decision, "skip");
        assert!(!skip.approved && !skip.selected_for_fix);
        assert_eq!(skip.human_override, None);
    }

    #[test]
    fn a_task_never_analyzed_has_no_plan() {
        let (task, _) = create_test_pr_review_setup();
        assert!(view_of(&task).plan.is_none());
    }

    #[cfg(unix)]
    mod head_check {
        use super::*;
        use crate::test_helpers::FakeProgram;
        use PrCommentReviewHeadState::{Current, Stale, Unavailable, Unknown};

        async fn gh_answering(head: &str) -> FakeProgram {
            FakeProgram::install("gh", &format!("printf '%s' '{{\"headRefOid\":\"{head}\",\"state\":\"OPEN\"}}'"))
                .await
        }

        #[tokio::test]
        async fn the_analyzed_head_on_the_remote_is_current() {
            let gh = gh_answering(&"a".repeat(40)).await;
            let check = check_head(&fixture()).await;
            assert_eq!(check.state, Current);
            assert_eq!(check.observed_head_oid, Some("a".repeat(40)));
            assert_eq!(gh.launches("gh"), 1);
        }

        #[tokio::test]
        async fn another_head_on_the_remote_is_stale() {
            let _gh = gh_answering(&"b".repeat(40)).await;
            let task = fixture();
            let before = serde_json::to_value(&task).unwrap();
            let check = check_head(&task).await;
            assert_eq!(check.state, Stale);
            assert_eq!(check.observed_head_oid, Some("b".repeat(40)));
            assert_eq!(serde_json::to_value(&task).unwrap(), before);
        }

        #[tokio::test]
        async fn a_failed_remote_read_is_unavailable() {
            let _gh = FakeProgram::install("gh", "echo 'no network' >&2; exit 1").await;
            let check = check_head(&fixture()).await;
            assert_eq!(check.state, Unavailable);
            assert_eq!(check.observed_head_oid, None);
            assert!(check.reason.unwrap().contains("no network"));
        }

        #[tokio::test]
        async fn an_answer_without_a_head_is_unavailable() {
            let _gh = FakeProgram::install("gh", "printf '{}'").await;
            assert_eq!(check_head(&fixture()).await.state, Unavailable);
        }

        #[tokio::test]
        async fn no_linked_or_another_pull_request_is_unavailable_without_a_read() {
            let gh = gh_answering(&"a".repeat(40)).await;
            let mut unlinked = fixture();
            unlinked.pr_url = None;
            unlinked.external_refs.clear();
            assert_eq!(check_head(&unlinked).await.state, Unavailable);
            let mut relinked = fixture();
            relinked.pr_url = Some("https://github.com/test-org/test-repo/pull/43".into());
            assert_eq!(check_head(&relinked).await.state, Unavailable);
            assert_eq!(gh.launches("gh"), 0);
        }

        #[tokio::test]
        async fn no_stored_plan_or_head_is_unknown_without_a_read() {
            let gh = gh_answering(&"a".repeat(40)).await;
            let mut task = fixture();
            task.pr_review_plan.as_mut().unwrap().analyzed_head_oid = None;
            assert_eq!(check_head(&task).await.state, Unknown);
            task.pr_review_plan = None;
            assert_eq!(check_head(&task).await.state, Unknown);
            assert_eq!(gh.launches("gh"), 0);
        }
    }
}
