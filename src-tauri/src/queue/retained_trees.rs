// SPDX-License-Identifier: MPL-2.0
//! The registry of process trees whose termination is not confirmed.
//!
//! A review registers its tree here as soon as the tree is spawned, and holds
//! the attempt's lock for the whole run; such an attempt is live. If the
//! review's future is dropped, the registration stays: the tree is unlocked and
//! still live, so a later check ends it and confirms it, and the task reads as
//! owned until then. A confirmed check removes exactly its own attempt. A task
//! with any registered attempt reads as owned, so no replacement run starts
//! beside a tree that may still run.
//!
//! Limits: the registry is in memory. Nothing here recovers a tree after the
//! application process itself dies, and this module makes no claim about that.

use crate::process_tree::{Exit, ProcessAuthority, TreeEnd};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

/// Whether the shared supervisor has reported a confirmed empty process tree.
pub(crate) fn confirmed(authority: &ProcessAuthority) -> bool {
    matches!(
        &*authority.exit_receiver().borrow(),
        Some(Ok(Exit {
            group: TreeEnd::Confirmed,
            ..
        }))
    )
}

/// One registered tree. Its process-local identity is assigned once when the
/// attempt is created; two attempts never share it, even for the same Task.
pub(crate) struct Attempt {
    identity: Uuid,
    live: AtomicBool,
    reported: AtomicBool,
    /// Whether a Stop was refused because of this tree, so the task settles once
    /// the tree is confirmed gone.
    stop_requested: AtomicBool,
    pub(crate) tree: Arc<Mutex<ProcessAuthority>>,
}

impl Attempt {
    /// Stable identity for this process-local registration.
    pub(crate) fn identity(&self) -> Uuid {
        self.identity
    }

    /// Whether a review future still owns this tree's termination. A live
    /// attempt is never waited on by a Stop: the Stop cancels and joins the review.
    pub(crate) fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    /// Records that a Stop was refused because of this tree.
    pub(crate) fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    /// Whether a Stop was refused because of this tree.
    pub(crate) fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    /// Whether this is the first call, so an unconfirmed attempt is reported once.
    pub(crate) fn first_report(&self) -> bool {
        !self.reported.swap(true, Ordering::SeqCst)
    }

    /// Hands the tree to the registry: no review owns its termination any more.
    pub(crate) fn settle(&self) {
        self.live.store(false, Ordering::SeqCst);
    }
}

/// The attempts of each task, in registration order.
pub(crate) type Map = HashMap<Uuid, Vec<Arc<Attempt>>>;

/// The executor's registry, shared with the review futures that register into it.
pub(crate) type RetainedTrees = Arc<StdMutex<Map>>;

/// Keeps a Task-keyed reference to the shared process authority live while its
/// caller is running. Dropping the caller hands an unconfirmed authority to the
/// registry; only a supervisor-confirmed end removes it.
pub(crate) struct LiveRegistration {
    trees: RetainedTrees,
    task_id: Uuid,
    attempt: Arc<Attempt>,
    _authority: OwnedMutexGuard<ProcessAuthority>,
}

impl LiveRegistration {
    #[cfg(test)]
    pub(crate) fn attempt(&self) -> &Arc<Attempt> {
        &self.attempt
    }

    pub(crate) fn authority(&self) -> ProcessAuthority {
        self._authority.clone()
    }
}

impl Drop for LiveRegistration {
    fn drop(&mut self) {
        self.attempt.settle();
        if confirmed(&self._authority) {
            remove(&self.trees, self.task_id, &self.attempt);
        }
    }
}

fn locked(trees: &RetainedTrees) -> MutexGuard<'_, Map> {
    trees.lock().unwrap_or_else(|p| p.into_inner())
}

/// Registers `tree` as the live attempt of a running review. The returned guard
/// holds the tree for the caller; it is taken before the attempt is visible, so
/// no check can take the tree first.
pub(crate) fn register_live(
    trees: &RetainedTrees,
    task_id: Uuid,
    authority: ProcessAuthority,
) -> LiveRegistration {
    let tree = Arc::new(Mutex::new(authority));
    let guard = tree
        .clone()
        .try_lock_owned()
        .expect("a tree that is not yet visible is unlocked");
    let attempt = Arc::new(Attempt {
        identity: Uuid::new_v4(),
        live: AtomicBool::new(true),
        reported: AtomicBool::new(false),
        stop_requested: AtomicBool::new(false),
        tree,
    });
    locked(trees)
        .entry(task_id)
        .or_default()
        .push(attempt.clone());
    LiveRegistration {
        trees: trees.clone(),
        task_id,
        attempt,
        _authority: guard,
    }
}

/// Registers `tree` as an attempt that no review owns any more.
#[cfg(test)]
pub(crate) fn retain(
    trees: &RetainedTrees,
    task_id: Uuid,
    authority: ProcessAuthority,
) -> Arc<Attempt> {
    let attempt = Arc::new(Attempt {
        identity: Uuid::new_v4(),
        live: AtomicBool::new(false),
        reported: AtomicBool::new(false),
        stop_requested: AtomicBool::new(false),
        tree: Arc::new(Mutex::new(authority)),
    });
    locked(trees)
        .entry(task_id)
        .or_default()
        .push(attempt.clone());
    attempt
}

/// The attempts registered for `task_id`, cloned out so no lock is held.
pub(crate) fn attempts(trees: &RetainedTrees, task_id: Uuid) -> Vec<Arc<Attempt>> {
    locked(trees).get(&task_id).cloned().unwrap_or_default()
}

/// Whether `attempt` is still registered for `task_id`.
pub(crate) fn holds(trees: &RetainedTrees, task_id: Uuid, attempt: &Arc<Attempt>) -> bool {
    locked(trees)
        .get(&task_id)
        .is_some_and(|all| all.iter().any(|a| Arc::ptr_eq(a, attempt)))
}

/// Whether `task_id` has any registered attempt.
pub(crate) fn has_task(trees: &RetainedTrees, task_id: Uuid) -> bool {
    locked(trees).contains_key(&task_id)
}

/// Every task with a registered attempt.
pub(crate) fn task_ids(trees: &RetainedTrees) -> Vec<Uuid> {
    locked(trees).keys().copied().collect()
}

/// Removes exactly `attempt` from `map`, keeping the task's other attempts, and
/// drops the task's key when none remains. Returns whether it was present.
pub(crate) fn remove_from(map: &mut Map, task_id: Uuid, attempt: &Arc<Attempt>) -> bool {
    let Some(all) = map.get_mut(&task_id) else {
        return false;
    };
    let before = all.len();
    all.retain(|a| !Arc::ptr_eq(a, attempt));
    let removed = all.len() != before;
    if all.is_empty() {
        map.remove(&task_id);
    }
    removed
}

/// Removes exactly `attempt` for `task_id`; see [`remove_from`].
pub(crate) fn remove(trees: &RetainedTrees, task_id: Uuid, attempt: &Arc<Attempt>) -> bool {
    remove_from(&mut locked(trees), task_id, attempt)
}
