// SPDX-License-Identifier: MPL-2.0
//! Configuration and storage module
//!
//! This module handles persistent storage of application configuration,
//! projects, repositories, and tasks.

pub mod conversations;
pub mod features;
mod fix_attribution;
pub mod migration;
pub mod paths;
pub mod queue;
pub mod storage;
pub mod updates;
pub mod workspace_registry;

#[cfg(test)]
pub(crate) mod fix_attribution_tests;
#[cfg(test)]
mod task_board_schema_tests;

pub use conversations::*;
pub use queue::*;
pub use storage::*;
pub use workspace_registry::WorkspaceRegistry;
