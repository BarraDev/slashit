// SPDX-License-Identifier: MPL-2.0
//! The PR Comment Review Apply operations of this process.
//!
//! An Apply is owned by the backend, not by the dialog that started it: the
//! dialog may close, reopen or reload, and reads the operation back from here.
//! Each Task keeps its latest operation, running or finished, until the Task
//! is deleted.
//!
//! The report is the summary of the result with the elapsed times appended.
//! It does not record validation commands or their results against the trees
//! they ran on, and it cannot be exported.
//!
//! Outcomes: [`PrApplyOutcome`] names every terminal state. Nothing here is
//! persisted, so after SlashIt restarts no operation is reported and none is
//! resumed. What an interrupted Apply left in the checkout stays governed by
//! the durable fix record (see [`crate::review_fix_residue`]), and what a
//! finished one delivered is in the Task's stored review plan.
//!
//! This is a view for the UI. It does not admit or exclude anything: the
//! Task's PR helper lease does.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::commands::pr::{ProgressSink, PrReviewProgress};
use crate::domain::task::{PrReviewApplyResult, PrReviewPlan};

/// Per comment id: when its agent run started, and how long it took.
type ItemRuns = BTreeMap<u64, (Instant, Option<Duration>)>;

/// How long one Apply and each of its fix agent runs took, for its report.
pub struct ApplyTimings {
    started: Instant,
    items: Arc<Mutex<ItemRuns>>,
}

impl ApplyTimings {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
            items: Arc::default(),
        }
    }

    /// `sink`, with each item's run timed from the events passing through.
    pub fn observe(&self, sink: ProgressSink) -> ProgressSink {
        let items = self.items.clone();
        Arc::new(move |event: PrReviewProgress| {
            if let Some(id) = event.comment_id {
                let mut items = items.lock().unwrap_or_else(|p| p.into_inner());
                match event.kind.as_str() {
                    "item_started" => {
                        items.insert(id, (Instant::now(), None));
                    }
                    // No agent ran for it.
                    "item_skipped" => {
                        items.remove(&id);
                    }
                    "item_succeeded" if event.message.as_deref() == Some(REUSED_FIX) => {
                        items.remove(&id);
                    }
                    "item_succeeded" | "item_failed" => {
                        if let Some((started, took)) = items.get_mut(&id) {
                            *took = Some(started.elapsed());
                        }
                    }
                    _ => {}
                }
            }
            sink(event)
        })
    }

    /// The section appended to the Apply's summary.
    pub fn report(&self) -> String {
        let mut report = format!(
            "\n\n---\n\n**Elapsed time:** {}\n",
            elapsed_text(self.started.elapsed())
        );
        let items = self.items.lock().unwrap_or_else(|p| p.into_inner());
        for (id, (_, took)) in items.iter() {
            if let Some(took) = took {
                report.push_str(&format!("\n- comment {id}: {}", elapsed_text(*took)));
            }
        }
        report
    }
}

/// The message of `item_succeeded` for a fix made by an earlier Apply.
pub const REUSED_FIX: &str = "reusing prior fix";

fn elapsed_text(took: Duration) -> String {
    let secs = took.as_secs();
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s}s"),
        (m, s) => format!("{m}m {s}s"),
    }
}

/// How a finished Apply ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrApplyOutcome {
    /// Every approved fix was handled and nothing was reported as failed.
    Completed,
    /// Some fixes were made, but another fix, the commit or the push failed.
    Partial,
    /// The Task was stopped or moved while it ran. Fixes made before that
    /// stay in the checkout.
    Cancelled,
    /// It was refused, failed without a result, or made no fix.
    Failed,
    /// It ended without reporting anything (a panic or a dropped run), so what
    /// it did is not known.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "error")]
pub enum PrApplyItemState {
    Running,
    Succeeded,
    Failed(String),
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PrApplyOperation {
    /// Tells this run apart from an earlier or later one of the same Task.
    pub attempt_id: Uuid,
    pub dry_run: bool,
    /// The pull request and analysis of the plan it was started from.
    pub pr_url: String,
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub current: Option<usize>,
    pub total: Option<usize>,
    /// Per comment id.
    pub items: BTreeMap<u64, PrApplyItemState>,
    /// `None` while it runs.
    pub outcome: Option<PrApplyOutcome>,
    /// Why it did not complete cleanly.
    pub error: Option<String>,
    pub result: Option<PrReviewApplyResult>,
    /// The Task's stored review plan, filled in for a reader. The operation
    /// keeps no copy of its own.
    pub plan: Option<PrReviewPlan>,
    /// Whether this Apply saved the plan, so a reader is given the stored one.
    #[serde(skip)]
    pub saved_plan: bool,
}

#[derive(Default)]
struct Operations {
    latest: HashMap<Uuid, PrApplyOperation>,
    /// The last attempt of each Task that was withdrawn, kept for a dialog
    /// that was already following it.
    withdrawn: HashMap<Uuid, PrApplyOperation>,
}

/// The latest Apply of each Task.
#[derive(Clone, Default)]
pub struct PrApplyOperations(Arc<Mutex<Operations>>);

impl PrApplyOperations {
    fn lock(&self) -> MutexGuard<'_, Operations> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn get(&self, task_id: Uuid) -> Option<PrApplyOperation> {
        self.lock().latest.get(&task_id).cloned()
    }

    /// [`Self::get`] for a dialog following the attempt `watched`, which is
    /// answered with that attempt if it was withdrawn.
    pub fn get_followed(&self, task_id: Uuid, watched: Option<Uuid>) -> Option<PrApplyOperation> {
        let operations = self.lock();
        operations
            .withdrawn
            .get(&task_id)
            .filter(|op| watched == Some(op.attempt_id))
            .or_else(|| operations.latest.get(&task_id))
            .cloned()
    }

    /// Drops the operations of every Task `keep` does not name.
    pub fn retain(&self, keep: impl Fn(Uuid) -> bool) {
        let mut operations = self.lock();
        operations.latest.retain(|id, _| keep(*id));
        operations.withdrawn.retain(|id, _| keep(*id));
    }

    pub fn is_running(&self, task_id: Uuid) -> bool {
        self.lock()
            .latest
            .get(&task_id)
            .is_some_and(|op| op.outcome.is_none())
    }

    /// Records a new running operation, refused while one is running for the
    /// Task. Dropping the returned run without finishing it records it as
    /// interrupted.
    pub fn begin(
        &self,
        task_id: Uuid,
        dry_run: bool,
        plan: &PrReviewPlan,
    ) -> Result<PrApplyRun, String> {
        let mut operations = self.lock();
        if operations
            .latest
            .get(&task_id)
            .is_some_and(|op| op.outcome.is_none())
        {
            return Err(ALREADY_RUNNING.to_string());
        }
        let previous = operations.latest.insert(
            task_id,
            PrApplyOperation {
                attempt_id: Uuid::new_v4(),
                dry_run,
                pr_url: plan.pr_url.clone(),
                generated_at: plan.generated_at,
                current: None,
                total: None,
                items: BTreeMap::new(),
                outcome: None,
                error: None,
                result: None,
                plan: None,
                saved_plan: false,
            },
        );
        Ok(PrApplyRun {
            operations: self.clone(),
            task_id,
            previous,
            finished: false,
        })
    }

    fn record(&self, task_id: Uuid, event: &PrReviewProgress) {
        let mut operations = self.lock();
        let Some(op) = operations.latest.get_mut(&task_id) else {
            return;
        };
        let item = match event.kind.as_str() {
            "item_started" => {
                op.current = event.current;
                op.total = event.total;
                Some(PrApplyItemState::Running)
            }
            // Already fixed and replied to: nothing ran for it.
            "item_skipped" => {
                if let Some(id) = event.comment_id {
                    op.items.remove(&id);
                }
                None
            }
            "item_succeeded" => Some(PrApplyItemState::Succeeded),
            "item_failed" => Some(PrApplyItemState::Failed(
                event.message.clone().unwrap_or_else(|| "failed".to_string()),
            )),
            _ => None,
        };
        if let (Some(id), Some(state)) = (event.comment_id, item) {
            op.items.insert(id, state);
        }
    }
}

pub const ALREADY_RUNNING: &str = "An Apply is already running for this Task, so another was not \
                                   started. Reopen PR Comment Review to follow it.";

/// The running side of one operation.
pub struct PrApplyRun {
    operations: PrApplyOperations,
    task_id: Uuid,
    /// The operation this one replaced.
    previous: Option<PrApplyOperation>,
    finished: bool,
}

impl PrApplyRun {
    pub fn record(&self) -> impl Fn(&PrReviewProgress) + Send + Sync + 'static {
        let operations = self.operations.clone();
        let task_id = self.task_id;
        move |event| operations.record(task_id, event)
    }

    pub fn finish(
        mut self,
        outcome: PrApplyOutcome,
        error: Option<String>,
        result: Option<PrReviewApplyResult>,
        saved_plan: bool,
    ) {
        self.close(outcome, error, result, saved_plan);
        self.finished = true;
    }

    /// Ends an attempt that was refused with nothing to do: the operation it
    /// replaced is the Task's latest again.
    pub fn withdraw(mut self, why: String) {
        self.close(PrApplyOutcome::Failed, Some(why), None, false);
        self.finished = true;
        let mut operations = self.operations.lock();
        let attempt = match self.previous.take() {
            Some(previous) => operations.latest.insert(self.task_id, previous),
            None => operations.latest.remove(&self.task_id),
        };
        if let Some(attempt) = attempt {
            operations.withdrawn.insert(self.task_id, attempt);
        }
    }

    fn close(
        &self,
        outcome: PrApplyOutcome,
        error: Option<String>,
        result: Option<PrReviewApplyResult>,
        saved_plan: bool,
    ) {
        if let Some(op) = self.operations.lock().latest.get_mut(&self.task_id) {
            op.outcome = Some(outcome);
            op.error = error;
            op.result = result;
            op.saved_plan = saved_plan;
            op.items
                .retain(|_, state| *state != PrApplyItemState::Running);
        }
    }
}

impl Drop for PrApplyRun {
    fn drop(&mut self) {
        if !self.finished {
            self.close(
                PrApplyOutcome::Unknown,
                Some(
                    "The Apply stopped without reporting a result. Check the Task Checkout \
                     before applying again."
                        .to_string(),
                ),
                None,
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, comment_id: u64) -> PrReviewProgress {
        PrReviewProgress {
            task_id: String::new(),
            kind: kind.to_string(),
            current: Some(1),
            total: Some(2),
            comment_id: Some(comment_id),
            message: None,
        }
    }

    fn plan() -> PrReviewPlan {
        serde_json::from_value(serde_json::json!({
            "generated_at": "2026-01-01T00:00:00Z",
            "pr_url": "https://github.com/o/r/pull/1",
            "review_decision": null,
            "comments": [],
            "items": [],
            "raw_plan": ""
        }))
        .unwrap()
    }

    #[test]
    fn the_report_times_only_the_items_an_agent_ran() {
        let timings = ApplyTimings::start();
        let sink = timings.observe(Arc::new(|_| {}));
        let send = |kind: &str, id: u64, message: Option<&str>| {
            sink(PrReviewProgress {
                task_id: String::new(),
                kind: kind.to_string(),
                current: None,
                total: None,
                comment_id: Some(id),
                message: message.map(str::to_string),
            })
        };
        send("item_started", 1, None);
        send("item_failed", 1, None);
        send("item_started", 2, None);
        send("item_succeeded", 2, Some(REUSED_FIX));
        let report = timings.report();
        assert!(report.contains("**Elapsed time:**"), "{report}");
        assert!(report.contains("comment 1: 0s"), "{report}");
        assert!(!report.contains("comment 2"), "{report}");
        assert_eq!(elapsed_text(Duration::from_secs(125)), "2m 5s");
    }

    #[test]
    fn a_running_operation_is_not_duplicated_and_other_tasks_are_free() {
        let operations = PrApplyOperations::default();
        let (task, other) = (Uuid::new_v4(), Uuid::new_v4());
        let run = operations.begin(task, false, &plan()).expect("first");
        assert_eq!(operations.begin(task, false, &plan()).err().as_deref(), Some(ALREADY_RUNNING));
        assert!(operations.begin(other, false, &plan()).is_ok());

        run.record()(&event("item_started", 7));
        let shown = operations.get(task).expect("reattachable");
        assert_eq!(shown.items.get(&7), Some(&PrApplyItemState::Running));
        assert_eq!((shown.current, shown.total), (Some(1), Some(2)));

        run.finish(PrApplyOutcome::Cancelled, None, None, false);
        assert!(!operations.is_running(task));
        let done = operations.get(task).expect("the outcome stays readable");
        assert_eq!(done.outcome, Some(PrApplyOutcome::Cancelled));
        assert!(done.items.is_empty(), "no item is left shown as running");
        let next = operations.begin(task, false, &plan()).expect("next");
        let attempt = operations.get(task).expect("running").attempt_id;
        assert_ne!(attempt, done.attempt_id);
        drop(next);
    }

    #[test]
    fn a_withdrawn_attempt_leaves_the_earlier_one_and_answers_its_follower() {
        let operations = PrApplyOperations::default();
        let task = Uuid::new_v4();
        let first = operations.begin(task, false, &plan()).expect("first");
        first.finish(PrApplyOutcome::Completed, None, None, false);
        let earlier = operations.get(task).expect("kept").attempt_id;

        let run = operations.begin(task, false, &plan()).expect("second");
        let attempt = operations.get(task).expect("running").attempt_id;
        run.withdraw("nothing to do".to_string());

        assert_eq!(operations.get(task).expect("kept").attempt_id, earlier);
        let followed = operations.get_followed(task, Some(attempt)).expect("told");
        assert_eq!(followed.attempt_id, attempt);
        assert_eq!(followed.outcome, Some(PrApplyOutcome::Failed));
        let other = operations.get_followed(task, None).expect("kept");
        assert_eq!(other.attempt_id, earlier);
    }

    #[test]
    fn a_skipped_item_is_not_left_shown_as_running() {
        let operations = PrApplyOperations::default();
        let task = Uuid::new_v4();
        let run = operations.begin(task, false, &plan()).expect("begin");
        run.record()(&event("item_started", 7));
        run.record()(&event("item_skipped", 7));
        let shown = operations.get(task).expect("running");
        assert_eq!(shown.outcome, None);
        assert!(!shown.items.contains_key(&7));
    }

    #[test]
    fn a_deleted_tasks_operations_are_dropped() {
        let operations = PrApplyOperations::default();
        let (gone, kept) = (Uuid::new_v4(), Uuid::new_v4());
        for task in [gone, kept] {
            let run = operations.begin(task, false, &plan()).expect("begin");
            run.finish(PrApplyOutcome::Completed, None, None, true);
        }
        operations.retain(|id| id != gone);
        assert!(operations.get(gone).is_none());
        assert!(operations.get(kept).is_some());
    }

    #[test]
    fn a_dropped_run_has_an_unknown_outcome() {
        let operations = PrApplyOperations::default();
        let task = Uuid::new_v4();
        drop(operations.begin(task, false, &plan()).expect("begin"));
        let shown = operations.get(task).expect("kept");
        assert_eq!(shown.outcome, Some(PrApplyOutcome::Unknown));
        assert!(shown.error.is_some());
    }
}
