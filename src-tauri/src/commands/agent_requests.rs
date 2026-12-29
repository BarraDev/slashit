// SPDX-License-Identifier: MPL-2.0
//! Review and delivery for an external agent, with every decision kept for a
//! person. See `docs/architecture/agent-review-delivery.md`.
//!
//! The control channel can read review and delivery state, file a request
//! ([`create_request`]) and spend an authorization a person gave
//! ([`open_authorized_pr`]). It cannot decide a request: [`decide`] is
//! reached only through the desktop command [`decide_agent_request`].

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{Duration, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::commands::gui_admission::GuiMutation;
use crate::commands::human_review::{self, PrDelivery};
use crate::commands::pr::{
    task_branch_tip, task_branch_tip_read_only, AuthorizedDelivery, PublicationReach,
    COVERAGE_READ_BOUND,
};
use crate::domain::agent_request::{
    check_actor, AgentRequest, HumanDecision, RequestState, RequestUse, RequestedOperation,
    UseOutcome, AUTHORIZATION_LIFETIME_MINUTES, MAX_REQUESTS_PER_TASK,
};
use crate::domain::Task;
use crate::lifecycle::RecordWriteError;

const MOVED: &str = "The branch is no longer at the commit this request names, so nothing was done \
                     and the request is no longer valid. Review the branch and ask again.";
const NOT_READ: &str = "The branch's commit could not be read, so nothing was done.";

/// A request as it is shown to a person or an agent.
#[derive(Debug, Clone, Serialize)]
pub struct AgentRequestView {
    pub task_id: Uuid,
    pub task_title: String,
    pub state: RequestState,
    #[serde(flatten)]
    pub request: AgentRequest,
}

/// What a person's decision left behind.
#[derive(Debug, Clone, Serialize)]
pub struct DecisionOutcome {
    pub task: Task,
    pub request: AgentRequestView,
}

/// What a board write that returned `error` is told to have done: `unchanged`
/// when nothing was written, `in_place` when the change is there but could not
/// be confirmed durable.
fn write_refusal(error: &str, unchanged: &str, in_place: &str) -> String {
    let what = if crate::config::says_in_place_but_unconfirmed(error) {
        in_place
    } else {
        unchanged
    };
    format!("{what}: {error}")
}

fn view(task: &Task, request: &AgentRequest, tip: Option<&str>) -> AgentRequestView {
    AgentRequestView {
        task_id: task.id,
        task_title: task.title.clone(),
        state: request.state(task, tip, Utc::now()),
        request: request.clone(),
    }
}

async fn current(state: &crate::AppState, task_id: Uuid) -> Result<Task, String> {
    state
        .task
        .tasks
        .read()
        .await
        .get(&task_id)
        .cloned()
        .ok_or_else(|| "Task not found".to_string())
}

fn find(task: &Task, request_id: Uuid) -> Result<&AgentRequest, String> {
    task.agent_requests
        .iter()
        .find(|r| r.id == request_id)
        .ok_or_else(|| "This task has no such request.".to_string())
}

/// The branch tip for a read, which must not change the repository. A branch
/// that does not exist (`Ok(None)`) is kept apart from one that could not be
/// read in time (`Err`).
async fn read_tip(state: &crate::AppState, task_id: Uuid) -> Result<Option<String>, String> {
    tokio::time::timeout(COVERAGE_READ_BOUND, task_branch_tip_read_only(state, task_id))
        .await
        .map_err(|_| "Reading the branch took too long.".to_string())?
}

/// One durable change of one request, with its precondition checked in the same
/// write.
async fn amend_request(
    state: &crate::AppState,
    task_id: Uuid,
    request_id: Uuid,
    change: &(dyn Fn(&mut Task, usize) -> Result<(), String> + Send + Sync),
) -> Result<Task, String> {
    let revise = |staged: &mut HashMap<Uuid, Task>| {
        let task = staged.get_mut(&task_id).ok_or("Task not found")?;
        let index = task
            .agent_requests
            .iter()
            .position(|r| r.id == request_id)
            .ok_or("This task has no such request.")?;
        change(task, index)
    };
    crate::lifecycle::commit_task_checked(&state.task.tasks, &state.storage, task_id, &revise)
        .await?
        .ok_or_else(|| "Task not found".to_string())
}

pub(crate) async fn invalidate(state: &crate::AppState, task_id: Uuid, request_id: Uuid) -> String {
    let saved = amend_request(state, task_id, request_id, &|task, index| {
        task.agent_requests[index].invalidated_at.get_or_insert_with(Utc::now);
        Ok(())
    })
    .await;
    match saved {
        Ok(_) => MOVED.to_string(),
        Err(e) => {
            let what = write_refusal(
                &e,
                "That could not be recorded",
                "The request is recorded as invalid, but that is not confirmed durable",
            );
            format!("{MOVED} {what}")
        }
    }
}

/// File an agent's request for a person to decide. Nothing is approved,
/// authorized or published by it.
///
/// Asking again for the same operation and commit under the same name answers
/// with the open request, so a lost reply can be retried.
pub(crate) async fn create_request(
    state: &crate::AppState,
    task_id: Uuid,
    operation: RequestedOperation,
    commit: &str,
    actor: &str,
    feedback: Option<&str>,
) -> Result<AgentRequestView, String> {
    check_actor(actor)?;
    let feedback = match (operation, feedback.map(str::trim)) {
        (RequestedOperation::RequestChanges, Some(text)) if !text.is_empty() => {
            if text.chars().count() > human_review::MAX_FEEDBACK_CHARS {
                return Err(format!(
                    "The feedback is longer than {} characters.",
                    human_review::MAX_FEEDBACK_CHARS
                ));
            }
            Some(text.to_string())
        }
        (RequestedOperation::RequestChanges, _) => {
            return Err("A request for changes needs non-empty feedback.".to_string())
        }
        (_, Some(_)) => return Err("Only a request for changes carries feedback.".to_string()),
        (_, None) => None,
    };
    if !crate::worktree::restack::is_full_object_id(commit) {
        return Err("Name the commit by its full object ID.".to_string());
    }
    let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
    let tip = task_branch_tip_read_only(state, task_id).await?;
    if tip.as_deref() != Some(commit) {
        return Err("The task's branch is not at that commit, so no request was filed.".to_string());
    }
    if operation == RequestedOperation::OpenPr && state.task.deliveries.contains(task_id) {
        return Err("A pull request for this task is already being opened.".to_string());
    }

    let chosen = Mutex::new(None::<Uuid>);
    let revise = |staged: &mut HashMap<Uuid, Task>| {
        let task = staged.get_mut(&task_id).ok_or("Task not found")?;
        let now = Utc::now();
        let seen = task.clone();
        // The branch was just read at `commit`: an open request for any other
        // commit has been left behind.
        for request in &mut task.agent_requests {
            if request.commit != commit && request.state(&seen, None, now).is_open() {
                request.invalidated_at = Some(now);
            }
        }
        let open = task.agent_requests.iter().find(|r| {
            r.operation == operation && r.state(&seen, Some(commit), now).is_open()
        });
        let id = if let Some(open) = open {
            if open.requested_by != actor {
                return Err("Another agent's request for this operation is still open.".to_string());
            }
            if open.feedback != feedback {
                return Err(
                    "A request for changes with different feedback is still open. Wait for it to \
                     be decided or to expire."
                        .to_string(),
                );
            }
            open.id
        } else {
            let mut request = AgentRequest::new(
                operation,
                commit.to_string(),
                task.human_review.arrivals,
                actor.to_string(),
                now,
            );
            request.feedback = feedback.clone();
            if let Some(refusal) = request.binding_refusal(task) {
                return Err(refusal.to_string());
            }
            if operation == RequestedOperation::RequestChanges {
                if let Some(refusal) =
                    crate::lifecycle::queue_move_refusal(task, &crate::domain::TaskStatus::Queue)
                {
                    return Err(refusal);
                }
            }
            let refused = task.agent_requests.iter().any(|r| {
                r.operation == operation
                    && r.commit == commit
                    && r.arrival == request.arrival
                    && r.decision.as_ref().is_some_and(|d| !d.authorized)
            });
            if refused {
                return Err("A person refused this operation for this commit.".to_string());
            }
            if task.agent_requests.len() >= MAX_REQUESTS_PER_TASK {
                // Only a request that never authorized anything is dropped.
                let spare = task.agent_requests.iter().position(|r| {
                    r.used.is_none() && !r.decision.as_ref().is_some_and(|d| d.authorized)
                });
                match spare {
                    Some(index) => task.agent_requests.remove(index),
                    None => return Err("This task cannot hold any more requests.".to_string()),
                };
            }
            let id = request.id;
            task.agent_requests.push(request);
            id
        };
        *chosen.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        Ok(())
    };
    let task =
        crate::lifecycle::commit_task_checked(&state.task.tasks, &state.storage, task_id, &revise)
            .await
            .map_err(|e| {
                write_refusal(
                    &e,
                    "The request was not filed",
                    "The request is filed, but not confirmed durable. Ask again to get its ID",
                )
            })?
            .ok_or("Task not found")?;
    let id = chosen
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ok_or("The request was not filed.")?;
    Ok(view(&task, find(&task, id)?, Some(commit)))
}

/// A person's decision on a pending request. `commit` is the commit the person
/// was shown.
///
/// Approving a request to approve records the Human Review approval of that
/// commit in the same write. Authorizing a pull request publishes nothing: it
/// lets the agent start it once, for a limited time. Repeating the same
/// decision changes nothing and does not extend that time.
pub(crate) async fn decide(
    state: &crate::AppState,
    task_id: Uuid,
    request_id: Uuid,
    commit: &str,
    authorize: bool,
    feedback: Option<&str>,
) -> Result<DecisionOutcome, String> {
    // Confirming a request for changes runs the Request Changes workflow, which
    // takes the Task's lease itself.
    let confirms_changes = authorize
        && current(state, task_id)
            .await
            .ok()
            .and_then(|t| find(&t, request_id).ok().map(|r| r.operation))
            == Some(RequestedOperation::RequestChanges);
    let _lease = if confirms_changes {
        None
    } else {
        Some(crate::commands::project::lease_active_task(state, task_id).await?)
    };
    let task = current(state, task_id).await?;
    let request = find(&task, request_id)?;
    if request.commit != commit {
        return Err("This request is for another commit than the one shown.".to_string());
    }
    if let Some(decision) = &request.decision {
        if decision.authorized != authorize {
            return Err("This request was already decided.".to_string());
        }
        // The original decision stands. A replay carrying other edited
        // feedback is refused instead of being answered as if it had won.
        if authorize && request.operation == RequestedOperation::RequestChanges {
            let recorded = decision.feedback.as_deref().map(str::trim);
            if feedback.map(str::trim) != recorded {
                return Err("This request was already confirmed with different feedback. The \
                            original decision stands."
                    .to_string());
            }
        }
        let request = view(&task, request, None);
        return Ok(DecisionOutcome { task, request });
    }
    if request.state(&task, None, Utc::now()) != RequestState::Pending {
        return Err("This request is no longer waiting for a decision.".to_string());
    }
    if confirms_changes {
        let text = feedback.ok_or("Confirm a request for changes with its feedback.")?;
        match crate::commands::integration::tip_to_approve(state, &task).await.as_deref() {
            None => return Err(NOT_READ.to_string()),
            Some(tip) if tip != commit => return Err(invalidate(state, task_id, request_id).await),
            Some(_) => {}
        }
        let task =
            human_review::request_changes_bound(state, task_id, text, Some(commit), Some(request_id))
                .await?;
        let request = view(&task, find(&task, request_id)?, None);
        return Ok(DecisionOutcome { task, request });
    }
    let operation = request.operation;
    if authorize {
        let tip = match operation {
            // The read an approval made in the Human Review panel uses.
            RequestedOperation::Approve | RequestedOperation::RequestChanges => {
                crate::commands::integration::tip_to_approve(state, &task).await
            }
            RequestedOperation::OpenPr => task_branch_tip(state, task_id).await?,
        };
        match tip.as_deref() {
            None => return Err(NOT_READ.to_string()),
            Some(tip) if tip != commit => return Err(invalidate(state, task_id, request_id).await),
            Some(_) => {}
        }
    }
    let task = amend_request(state, task_id, request_id, &|task, index| {
        let now = Utc::now();
        if task.agent_requests[index].state(task, None, now) != RequestState::Pending {
            return Err("The task changed while this was being decided.".to_string());
        }
        task.agent_requests[index].decision = Some(HumanDecision {
            authorized: authorize,
            decided_at: now,
            feedback: None,
            expires_at: (authorize && operation == RequestedOperation::OpenPr)
                .then(|| now + Duration::minutes(AUTHORIZATION_LIFETIME_MINUTES)),
        });
        if authorize && operation == RequestedOperation::Approve {
            task.human_review.approve(Some(commit.to_string()), now);
            task.human_review.pr_error = None;
        }
        Ok(())
    })
    .await
    .map_err(|e| {
        write_refusal(
            &e,
            "The decision was not saved",
            "The decision is recorded and in effect, but not confirmed durable",
        )
    })?;
    let request = view(&task, find(&task, request_id)?, None);
    Ok(DecisionOutcome { task, request })
}

/// What spending an authorization did.
#[derive(Debug)]
pub(crate) struct Spent {
    pub outcome: UseOutcome,
    /// Why the outcome above is not durably on the request, when it is not.
    pub unrecorded: Option<String>,
    /// The request afterwards. Absent when the Task could no longer be read.
    pub request: Option<AgentRequestView>,
}

/// Spend a person's authorization on opening the pull request it names.
///
/// The authorization is consumed durably before anything is pushed, so it is
/// used at most once whatever happens next: a failure, a lost reply or a crash
/// needs a new request and a new decision. A request left used with no outcome
/// means the outcome is unknown; the delivery state says what is on record.
///
/// `Err` means nothing was published by this call. A delivery that was started
/// is `Ok`, whatever became of it and of the record of it.
pub(crate) async fn open_authorized_pr(
    state: &crate::AppState,
    task_id: Uuid,
    request_id: Uuid,
    actor: &str,
) -> Result<Spent, String> {
    check_actor(actor)?;
    // Taken before the checks, as a desktop delivery does: an approval is not
    // renewed, and the Project is not deleted, under a delivery.
    let _in_flight = state.task.deliveries.start(task_id);
    let commit = {
        let _lease = crate::commands::project::lease_active_task(state, task_id).await?;
        let task = current(state, task_id).await?;
        let request = find(&task, request_id)?;
        if request.operation != RequestedOperation::OpenPr {
            return Err("This request does not authorize opening a pull request.".to_string());
        }
        check_usable(request, &task)?;
        let commit = request.commit.clone();
        match task_branch_tip(state, task_id).await?.as_deref() {
            None => return Err(NOT_READ.to_string()),
            Some(tip) if tip != commit => return Err(invalidate(state, task_id, request_id).await),
            Some(_) => {}
        }
        amend_request(state, task_id, request_id, &|task, index| {
            check_usable(&task.agent_requests[index], task)?;
            task.agent_requests[index].used = Some(RequestUse {
                executed_by: actor.to_string(),
                started_at: Utc::now(),
                outcome: None,
            });
            Ok(())
        })
        .await
        .map_err(|e| {
            write_refusal(
                &e,
                "Nothing was published",
                "Nothing was published. The authorization is marked used, but that is not \
                 confirmed durable, so it was not acted on; ask for a new one",
            )
        })?;
        commit
    };

    let authorized = AuthorizedDelivery::new(commit);
    let outcome = match human_review::deliver(state, task_id, Some(&authorized)).await {
        PrDelivery::Created { url } => UseOutcome::PrOpened { url },
        PrDelivery::Failed { reason } | PrDelivery::Unavailable { reason } => {
            match authorized.reach() {
                PublicationReach::Nothing => UseOutcome::Failed { reason },
                PublicationReach::PushStarted => UseOutcome::Unconfirmed { reason },
                PublicationReach::PullRequest(url) => UseOutcome::PrUnsettled { url, reason },
            }
        }
    };
    let amend = |staged: &mut HashMap<Uuid, Task>| {
        let used = staged
            .get_mut(&task_id)
            .and_then(|t| t.agent_requests.iter_mut().find(|r| r.id == request_id))
            .and_then(|r| r.used.as_mut());
        if let Some(used) = used {
            used.outcome = Some(outcome.clone());
        }
    };
    let unrecorded =
        crate::lifecycle::record_typed(&state.task.tasks, &state.storage, task_id, &amend)
            .await
            .err()
            .map(|error| match error {
                RecordWriteError::NotPublished(e) => {
                    format!("SlashIt could not save this outcome on the request: {e}")
                }
                RecordWriteError::PublishedNotDurable(e) => format!(
                    "The outcome is saved on the request, but not confirmed durable: {e}"
                ),
            });
    let request = current(state, task_id)
        .await
        .ok()
        .and_then(|task| find(&task, request_id).ok().map(|r| view(&task, r, None)));
    Ok(Spent { outcome, unrecorded, request })
}

/// Refuses an authorization that cannot be spent, saying why.
fn check_usable(request: &AgentRequest, task: &Task) -> Result<(), String> {
    let why = match request.state(task, None, Utc::now()) {
        RequestState::Authorized => return Ok(()),
        RequestState::Pending => "A person has not authorized this request yet.",
        RequestState::Refused => "A person refused this request.",
        RequestState::Expired => "This request has expired.",
        RequestState::Used => {
            "This authorization was already used and cannot be used again. Read the delivery state \
             for what it did."
        }
        RequestState::Invalidated => {
            "The task or its branch changed, so this request is no longer valid."
        }
        RequestState::Approved | RequestState::Confirmed => {
            "This request does not authorize opening a pull request."
        }
    };
    Err(why.to_string())
}

/// The requests filed for a task, oldest first. Reads only. A request that is
/// still open when its branch no longer exists is reported as invalidated, as
/// it cannot be authorized or used.
pub(crate) async fn requests(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<Vec<AgentRequestView>, String> {
    let task = current(state, task_id).await?;
    if task.agent_requests.is_empty() {
        return Ok(Vec::new());
    }
    let read = read_tip(state, task_id).await;
    let gone = matches!(read, Ok(None));
    let tip = read.ok().flatten();
    Ok(task
        .agent_requests
        .iter()
        .map(|r| {
            let mut shown = view(&task, r, tip.as_deref());
            if gone && shown.state.is_open() {
                shown.state = RequestState::Invalidated;
            }
            shown
        })
        .collect())
}

/// Serialized bytes one review answer carries for retained feedback: the
/// Human's requests and, separately, the recorded decisions. They are measured
/// as the JSON the frame carries, so quotes and escapes count, not the raw UTF-8
/// length: a control character alone takes six bytes. Fifty retained proposals
/// of [`human_review::MAX_FEEDBACK_CHARS`] escaping characters, each also copied
/// into its decision, would otherwise pass the transport's frame limit and make
/// the answer, and with it the review preflight, unreadable.
const REQUEST_FEEDBACK_REPLY_BUDGET: usize = 256 * 1024;
const DECISION_FEEDBACK_REPLY_BUDGET: usize = 128 * 1024;
/// Frame room left for the response envelope and everything else in the answer:
/// the approval, the Task's own fields and the non-feedback parts of each record.
const REPLY_FRAME_ROOM: usize = 256 * 1024;
const _: () = assert!(
    REQUEST_FEEDBACK_REPLY_BUDGET + DECISION_FEEDBACK_REPLY_BUDGET + REPLY_FRAME_ROOM
        <= slashit_ipc::protocol::MAX_REQUEST_BYTES as usize
);

/// Bytes a feedback text takes as a JSON string, quotes and escapes included.
fn serialized_bytes(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len(), |json| json.len())
}

/// Replace the feedback text of the oldest retained entries with its length once
/// `budget` serialized bytes of text have been kept, newest first. The records
/// stay whole on disk and in the desktop; pending requests are never reduced.
/// An entry that was reduced says so with `feedback_omitted_chars`.
pub(crate) fn bound_retained_feedback(entries: &mut serde_json::Value, budget: usize) {
    use serde_json::Value;
    let Some(list) = entries.as_array_mut() else { return };
    let mut kept = 0usize;
    for entry in list.iter_mut().rev() {
        let pending = entry.get("state").and_then(Value::as_str) == Some("pending");
        let cost: usize = [entry.get("feedback"), entry.pointer("/decision/feedback")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(serialized_bytes)
            .sum();
        if pending || kept + cost <= budget {
            kept += cost;
            continue;
        }
        let mut chars = 0;
        for path in ["/feedback", "/decision/feedback"] {
            if let Some(slot) = entry.pointer_mut(path) {
                chars = chars.max(slot.as_str().map_or(0, |t| t.chars().count()));
                *slot = Value::Null;
            }
        }
        entry["feedback_omitted_chars"] = Value::from(chars);
    }
}

/// What an agent can know about a task's review. Reads only.
pub(crate) async fn review_state(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<serde_json::Value, String> {
    let approval = tokio::time::timeout(
        COVERAGE_READ_BOUND,
        human_review::approval_status(state, task_id),
    )
    .await
    .unwrap_or_else(|_| Err("Reading the branch took too long.".to_string()));
    // Read after the Git reads, so the record is not older than the answer.
    let task = current(state, task_id).await?;
    let (approval, approval_error) = match approval {
        Ok(approval) => (Some(approval), None),
        Err(e) => (None, Some(e)),
    };
    let tip = approval.as_ref().and_then(|a| a.branch_tip.as_deref());
    let mut requests = serde_json::to_value(
        task.agent_requests.iter().map(|r| view(&task, r, tip)).collect::<Vec<_>>(),
    )
    .map_err(|e| e.to_string())?;
    let mut decisions = serde_json::to_value(&task.human_review.entries).map_err(|e| e.to_string())?;
    bound_retained_feedback(&mut requests, REQUEST_FEEDBACK_REPLY_BUDGET);
    bound_retained_feedback(&mut decisions, DECISION_FEEDBACK_REPLY_BUDGET);
    Ok(serde_json::json!({
        "task_id": task.id,
        "title": task.title,
        "status": task.status,
        "branch": task.branch_name,
        "ai_review": task.qa_signoff,
        "approval": approval,
        "approval_error": approval_error,
        "decisions": decisions,
        "requests": requests,
    }))
}

/// What an agent can know about a task's delivery, from what SlashIt holds.
/// Reads only, and asks nothing of Git or GitHub beyond the branch tip used to
/// judge open requests.
pub(crate) async fn delivery_state(
    state: &crate::AppState,
    task_id: Uuid,
) -> Result<serde_json::Value, String> {
    let requests: Vec<_> = requests(state, task_id)
        .await?
        .into_iter()
        .filter(|r| r.request.operation == RequestedOperation::OpenPr)
        .collect();
    let task = current(state, task_id).await?;
    let published = human_review::published_key(&task).and_then(Result::ok).map(|key| {
        human_review::published_head(state.pr_statuses.get(&key).as_ref(), Utc::now())
    });
    Ok(serde_json::json!({
        "task_id": task.id,
        "title": task.title,
        "status": task.status,
        "branch": task.branch_name,
        "approved_commit": task.human_review.approved_tip(),
        "pull_request": task.authoritative_pr_url(),
        "delivery_in_progress": state.task.deliveries.contains(task_id),
        "last_delivery_error": task.human_review.pr_error,
        "unconfirmed_pr_creation": task.pr_create_unconfirmed,
        "publication": task.pr_publication,
        "published_head": published,
        "local_integration": task.local_integration,
        "completed_locally": task.completed_locally(),
        "requests": requests,
    }))
}

/// Every request, on any task, that is waiting for a person right now.
///
/// Answered, refused, expired and invalidated requests are left out, and so is
/// an authorization that waits only for the agent to use it, as is every request
/// of a task whose branch no longer exists, since none of those can be
/// authorized. A branch that cannot be read keeps its requests listed. The
/// branch is read only for tasks whose record says a request is still pending,
/// and those reads run together, so one slow repository costs one read bound.
pub(crate) async fn pending_requests(state: &crate::AppState) -> Vec<AgentRequestView> {
    let now = Utc::now();
    let waiting: Vec<Task> = state
        .task
        .tasks
        .read()
        .await
        .values()
        .filter(|task| {
            task.agent_requests
                .iter()
                .any(|r| r.state(task, None, now) == RequestState::Pending)
        })
        .cloned()
        .collect();
    let tips = futures::future::join_all(waiting.iter().map(|task| read_tip(state, task.id))).await;
    let mut pending = Vec::new();
    for (task, tip) in waiting.iter().zip(tips) {
        let tip = match tip {
            Ok(Some(tip)) => Some(tip),
            Ok(None) => continue,
            Err(_) => None,
        };
        pending.extend(
            task.agent_requests
                .iter()
                .map(|request| view(task, request, tip.as_deref()))
                .filter(|view| view.state == RequestState::Pending),
        );
    }
    pending.sort_by_key(|v| (v.request.requested_at, v.request.id));
    pending
}

#[tauri::command]
pub async fn list_pending_agent_requests(
    state: tauri::State<'_, crate::AppState>,
) -> Result<Vec<AgentRequestView>, String> {
    Ok(pending_requests(&state).await)
}

#[tauri::command]
pub async fn list_agent_requests(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<Vec<AgentRequestView>, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    requests(&state, task_id).await
}

/// The only way a request is decided: a person, in the desktop app.
#[tauri::command]
pub async fn decide_agent_request(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    request_id: String,
    commit: String,
    authorize: bool,
    feedback: Option<String>,
) -> Result<DecisionOutcome, String> {
    let task_id = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let request_id = Uuid::parse_str(&request_id).map_err(|e| e.to_string())?;
    crate::commands::project::refuse_if_task_project_removed(&state, task_id).await?;
    decide(&state, task_id, request_id, &commit, authorize, feedback.as_deref()).await
}
