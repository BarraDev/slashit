// SPDX-License-Identifier: MPL-2.0
//! A Git query of a remote that cannot hold its caller forever.
//!
//! A pull request operation owns its Task while it asks where the pull request's
//! branch is. A remote that accepts the connection and never answers must not keep
//! that ownership, and a move of the Task must be able to end the operation. So the
//! query has a deadline and can be stopped, and either ends the whole process tree
//! (Git starts `ssh` or a remote helper of its own) before this returns. A query
//! that ended that way answered nothing: it is an error, never an absent branch.
//!
//! A query does not claim the Task Checkout it runs in. It touches neither the working
//! tree nor the index, and the review dialog asks without owning the Task: a claim
//! would refuse an editing agent started meanwhile, and make the query wait for one
//! that runs. So a query must not write `FETCH_HEAD` either, which that agent may use.

use std::ffi::OsString;
use std::time::Duration;

use crate::acp::v1::process::{run_bounded, BoundedError};

/// How long one query of a remote may take.
const DEADLINE: Duration = Duration::from_secs(60);
/// These queries print at most a few refs.
const MAX_OUTPUT: u64 = 64 * 1024;

/// The flag that stops a query once it is set. `None` for a caller nothing asks to
/// end: the deadline alone bounds it.
pub(crate) type Stop<'a> = Option<&'a tokio::sync::watch::Receiver<bool>>;

/// Whether `stop` is set.
pub(crate) fn is_stopped(stop: Stop<'_>) -> bool {
    stop.is_some_and(|flag| *flag.borrow())
}

/// What a read says that was stopped.
pub(crate) const STOPPED: &str =
    "the task was changed while the remote was being read, so the read was stopped";

#[cfg(test)]
tokio::task_local! {
    /// Replaces [`DEADLINE`] for the code awaited in its scope.
    pub(crate) static TEST_DEADLINE: Duration;
}

fn deadline() -> Duration {
    #[cfg(test)]
    if let Ok(set) = TEST_DEADLINE.try_with(|d| *d) {
        return set;
    }
    DEADLINE
}

/// Run the read-only query `git <args>` in `dir` and return its trimmed stdout.
/// Never for a push: one that is stopped may have reached the remote. A `fetch` passes
/// `--no-write-fetch-head` unless its caller owns the Task.
pub(crate) async fn query(
    git: OsString,
    dir: &str,
    args: &[&str],
    stop: Stop<'_>,
) -> Result<String, String> {
    let mut command = crate::host_process::tokio_command(git);
    command
        .args(args)
        .current_dir(dir)
        // Never wait on a terminal nobody can see.
        .env("GIT_TERMINAL_PROMPT", "0");
    let flag = stop.cloned();
    let stopped = async move {
        if let Some(mut flag) = flag {
            if flag.wait_for(|set| *set).await.is_ok() {
                return;
            }
        }
        // No flag, or its owner is gone: nothing will ask any more.
        std::future::pending().await
    };
    let limit = deadline();
    let run = run_bounded(&mut command, limit, MAX_OUTPUT, stopped)
        .await
        .map_err(|error| match error {
            BoundedError::Cancelled => STOPPED.to_string(),
            BoundedError::TimedOutWithOutput { .. } => {
                format!("the remote did not answer within {} seconds", limit.as_secs())
            }
            BoundedError::NotStarted(reason) => format!("Failed to run git: {reason}"),
            BoundedError::Ended(reason) | BoundedError::Read(reason) => {
                format!("git could not be read: {reason}")
            }
            BoundedError::ExitStatusUnavailable { reason, .. } => {
                format!("git ended without an available exit status: {reason}")
            }
            BoundedError::OutputTooLarge(limit) => {
                format!("git's answer exceeded the {limit}-byte limit")
            }
            BoundedError::OutputDrainTimedOut { .. } => {
                "git ended, but its output remained open".to_string()
            }
            BoundedError::Unconfirmed(reason) | BoundedError::UnconfirmedWithOutput { reason, .. } => {
                format!("git's end could not be confirmed: {reason}")
            }
            BoundedError::RecoveryRequired { hold_id, reason } => {
                format!("git requires resource recovery for hold {hold_id}: {reason}")
            }
        })?;
    if !run.status.success() {
        return Err(format!("git failed: {}", String::from_utf8_lossy(&run.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&run.stdout).trim().to_string())
}
