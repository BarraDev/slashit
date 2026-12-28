// SPDX-License-Identifier: MPL-2.0
//! Which tasks need the user, across every project.
//!
//! A read, and only of attention: the board of the project being looked at
//! already has its tasks, so this exists for everything else that wants to
//! say "this project needs you" -- the project rail, today -- without
//! loading whole boards to find out.

use crate::commands::gui_admission::GuiMutation;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use uuid::Uuid;

use crate::domain::task::AttentionReason;
use crate::domain::Task;

/// The tasks in one project that need the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectAttention {
    pub project_id: Uuid,
    /// Never empty: a project nothing is needed from is left out.
    pub tasks: Vec<TaskAttention>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskAttention {
    pub task_id: Uuid,
    pub reason: AttentionReason,
}

/// Every project that has a task needing the user, in a stable order:
/// projects by id, and their tasks by column position, then id.
pub fn summarize(
    tasks: &HashMap<Uuid, Task>,
    delivery_in_flight: impl Fn(Uuid) -> bool,
    request_pending: impl Fn(Uuid) -> bool,
) -> Vec<ProjectAttention> {
    let mut by_project: BTreeMap<Uuid, Vec<(i32, Uuid, AttentionReason)>> = BTreeMap::new();
    for task in tasks.values() {
        let reason = task
            .needs_you(delivery_in_flight(task.id))
            .or_else(|| request_pending(task.id).then_some(AttentionReason::AgentRequest));
        if let Some(reason) = reason {
            by_project.entry(task.project_id).or_default().push((task.position, task.id, reason));
        }
    }
    by_project
        .into_iter()
        .map(|(project_id, mut found)| {
            found.sort_by_key(|(position, id, _)| (*position, *id));
            ProjectAttention {
                project_id,
                tasks: found
                    .into_iter()
                    .map(|(_, task_id, reason)| TaskAttention { task_id, reason })
                    .collect(),
            }
        })
        .collect()
}

#[tauri::command]
pub async fn get_attention_summary(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
) -> Result<Vec<ProjectAttention>, String> {
    // Read first: it takes the task lock itself.
    let mut requested: HashSet<Uuid> = crate::commands::agent_requests::pending_requests(&state)
        .await
        .into_iter()
        .map(|r| r.task_id)
        .collect();
    let tasks = state.task.tasks.read().await;
    let deliveries = &state.task.deliveries;
    // A PR review question waits for a person as an agent request does.
    requested.extend(
        tasks
            .values()
            .filter(|task| !crate::commands::pr::pending_questions(task).is_empty())
            .map(|task| task.id),
    );
    let mut summary = summarize(&tasks, |id| deliveries.contains(id), |id| requested.contains(&id));
    let projects = state.project.projects.read().await;
    summary.retain(|p| projects.get(&p.project_id).is_some_and(|project| !project.is_removed()));
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::task::HumanReviewDecision;
    use crate::domain::TaskStatus;
    use crate::test_helpers::create_test_task_full;

    fn task(project_id: Uuid, status: TaskStatus, position: i32) -> Task {
        let mut task = create_test_task_full("t", project_id, status, position);
        task.human_review.record_arrival();
        task
    }

    #[test]
    fn only_projects_and_tasks_that_need_the_user_are_listed() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let quiet = Uuid::from_u128(3);

        let failed = task(a, TaskStatus::Error, 1);
        let review = task(a, TaskStatus::HumanReview, 0);
        let mut approved = task(b, TaskStatus::HumanReview, 0);
        approved.human_review.push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        let mut pr_failed = task(b, TaskStatus::HumanReview, 1);
        pr_failed.human_review.push(HumanReviewDecision::Approved, None, chrono::Utc::now());
        pr_failed.human_review.pr_error = Some("gh failed".into());
        let running = task(quiet, TaskStatus::InProgress, 0);

        let all: HashMap<Uuid, Task> = [&failed, &review, &approved, &pr_failed, &running]
            .into_iter()
            .map(|t| (t.id, t.clone()))
            .collect();

        assert_eq!(
            summarize(&all, |_| false, |_| false),
            vec![
                ProjectAttention {
                    project_id: a,
                    tasks: vec![
                        TaskAttention { task_id: review.id, reason: AttentionReason::Review },
                        TaskAttention { task_id: failed.id, reason: AttentionReason::Failed },
                    ],
                },
                ProjectAttention {
                    project_id: b,
                    tasks: vec![TaskAttention { task_id: pr_failed.id, reason: AttentionReason::PrNotCreated }],
                },
            ]
        );

        // An unfinished integration lists its project like any other reason,
        // for a task still in review and for one completed earlier.
        let mut unfinished = task(quiet, TaskStatus::Done, 0);
        unfinished.record_activity(crate::domain::task::ActivityKind::CompletedLocally {});
        unfinished.local_integration = Some(crate::domain::LocalIntegration {
            state: crate::domain::IntegrationState::Pending,
            target_branch: "main".into(),
            target_old_oid: "a".repeat(40),
            approved_tip: "b".repeat(40),
            result_oid: "c".repeat(40),
            strategy: crate::domain::IntegrationStrategy::FastForward,
            checkout_path: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            completes_task: false,
        });
        let mut with_it = all.clone();
        with_it.insert(unfinished.id, unfinished.clone());
        assert_eq!(
            summarize(&with_it, |_| false, |_| false).last(),
            Some(&ProjectAttention {
                project_id: quiet,
                tasks: vec![TaskAttention { task_id: unfinished.id, reason: AttentionReason::IntegrationUnfinished }],
            })
        );

        // While its pull request is being opened again, the task in `b`
        // waits on SlashIt, and `b` drops out.
        let summary = summarize(&all, |id| id == pr_failed.id, |_| false);
        assert_eq!(summary.iter().map(|p| p.project_id).collect::<Vec<_>>(), vec![a]);

        // A pending agent request lists an approved task that nothing else
        // asks about, and never replaces another reason.
        let summary = summarize(&all, |_| false, |id| id == approved.id || id == failed.id);
        let reasons: Vec<_> = summary.iter().flat_map(|p| &p.tasks).map(|t| (t.task_id, t.reason)).collect();
        assert!(reasons.contains(&(approved.id, AttentionReason::AgentRequest)));
        assert!(reasons.contains(&(failed.id, AttentionReason::Failed)));
    }
}
