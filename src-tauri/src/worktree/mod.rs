// SPDX-License-Identifier: MPL-2.0
mod branch;
pub mod checkout_fingerprint;
mod commit;
mod default_base;
pub mod delivery;
mod diff;
pub mod new_attempt;
pub mod integration;
mod manager;
mod orphans;
mod ownership;
pub mod project_base;
pub mod readiness;
pub mod remote_head;
pub(crate) mod remote_read;
mod registry_lock;
pub mod restack;
pub mod vcs;
pub mod vcs_init;

pub use branch::{checked_base_branch, checked_task_branch, looks_like_task_branch};
pub use default_base::{check_latest_remote_base, resolve_base_as_fetched, resolve_default_base};
pub use commit::{
    checkout_has_work, checkout_head_commit, checkout_snapshot, commit_checkout,
    commit_checkout_verified, CheckoutCommit,
};
pub use diff::{
    commit_parents, committed_task_diff, pending_task_diff, task_diff, TaskDiff, TaskDiffError,
};
pub use manager::{
    carries_locked_registration_notice, locked_registration_notice, CheckoutRegistration,
    CheckoutState, HeldStartRefusal, WorktreeInfo, WorktreeManager, WorktreeRecovery,
};
pub use orphans::{owners_in_repository, OrphanScan, Owners};
pub(crate) use manager::same_path;
pub use ownership::{refuse_shared_task_branch, tasks_sharing_a_recorded_branch};
