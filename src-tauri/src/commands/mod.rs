// SPDX-License-Identifier: MPL-2.0
pub mod repository;
pub mod repository_setup;
pub mod build_integrations;
pub mod project;
pub mod conversation;
pub mod workspace;
pub mod task;
pub mod agent;
pub mod session;
pub mod jj;
pub mod queue;
pub mod qa;
pub mod human_review;
pub mod agent_requests;
pub mod worker_recovery;
pub mod integration;
pub mod candidate_recovery;
pub mod stack_supersession;
pub mod delivery_reconciliation;
#[cfg(test)]
mod complete_and_integrate_tests;
pub mod attention;
pub mod storage_usage;
pub mod orphans;
pub mod task_boards;
pub mod worktree;
pub mod pr;
pub mod review_fix;
pub mod roadmap;
pub mod file;
pub mod portability;
pub mod github;
pub mod changelog;
pub mod mcp;
pub mod memory;
pub mod appearance;
pub mod executor;
pub mod tray;
pub mod workflow;
pub mod jira;
pub mod features;
pub mod state_location;
pub mod updater;
pub mod gui_admission;
pub mod resource_recovery;

pub use repository::*;
pub use repository_setup::*;
pub use build_integrations::*;
pub use project::*;
pub use conversation::{
    act_on_project_conversation, get_conversation_draft, get_conversations_config,
    get_project_conversation, get_project_conversation_executions, open_project_conversation,
    save_conversation_draft, update_conversations_config,
    retry_project_conversation_continuation, retry_project_message, send_project_message,
    stop_project_conversation, get_coordinator_observed_model,
};
pub use workspace::*;
pub use task::*;
pub use agent::*;
pub use session::*;
pub use jj::*;
pub use queue::*;
pub use qa::*;
pub use human_review::*;
pub use agent_requests::*;
pub use worker_recovery::{accept_worker_result, get_worker_recovery_evidence};
pub use resource_recovery::{accept_resource_recovery_risk, list_resource_recovery_holds};
pub mod worker_new_attempt;
pub use worker_new_attempt::{authorize_new_attempt, get_new_attempt_evidence, start_new_attempt};
pub use integration::*;
pub use delivery_reconciliation::{
    close_task_without_delivery, preview_merged_acknowledgment, reconcile_merged_delivery,
};
pub use attention::get_attention_summary;
pub use storage_usage::{get_new_work_pause, get_storage_usage, refresh_storage_usage};
pub use orphans::{reclaim_orphan_branch, reclaim_orphan_checkout, scan_orphans};
pub use task_boards::list_task_board_diagnostics;
pub use worktree::*;
pub use pr::*;
pub use roadmap::*;
pub use file::{list_files, read_file, pick_folder, check_is_git_repo};
pub use github::*;
pub use changelog::*;
pub use mcp::*;
pub use memory::*;
pub use appearance::*;
pub use executor::*;
pub use tray::*;
pub use features::*;
pub use state_location::*;
// Only the commands: the module's types are reached through
// `commands::updater::` so that `UpdaterState` cannot be confused with the
// plugin type of the same name.
pub use updater::{
    app_about, updater_check, updater_download_and_install, updater_restart, updater_set_channel,
    updater_status,
};
// workflow commands not yet wired up
