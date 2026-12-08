// SPDX-License-Identifier: MPL-2.0
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceHoldAccess {
    Shared,
    Exclusive,
}

impl ResourceHoldAccess {
    fn conflicts(self, other: Self) -> bool {
        self == Self::Exclusive || other == Self::Exclusive
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceHoldState {
    Unresolved,
    Resolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceHoldReason {
    ManagedExecutionPending,
    OutputDrainTimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOutputState {
    Pending,
    Complete,
    ReadFailed,
    TimedOut,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResourceHoldResolution {
    VerifiedCleanup {
        resolved_at: DateTime<Utc>,
    },
    HumanAcceptedResidualRisk {
        decision_id: Uuid,
        resolved_at: DateTime<Utc>,
        provenance: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceHoldRecord {
    pub version: u32,
    pub id: Uuid,
    pub operation_id: Uuid,
    /// Stable identity keeps a Task Checkout hold bound across supported relocation.
    pub task_id: Option<Uuid>,
    pub resource_path: String,
    pub access: ResourceHoldAccess,
    pub reason: ResourceHoldReason,
    pub output: ResourceOutputState,
    pub termination_confirmed: bool,
    pub state: ResourceHoldState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub resolution: Option<ResourceHoldResolution>,
}

impl ResourceHoldRecord {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.version == 1,
            "unsupported resource recovery record version {}",
            self.version
        );
        anyhow::ensure!(
            !self.id.is_nil()
                && !self.operation_id.is_nil()
                && self.task_id.is_none_or(|id| !id.is_nil()),
            "resource recovery identities must be non-nil"
        );
        anyhow::ensure!(
            !self.resource_path.is_empty(),
            "resource recovery path is empty"
        );
        anyhow::ensure!(
            (self.state == ResourceHoldState::Resolved) == self.resolution.is_some(),
            "resource recovery state and resolution provenance disagree"
        );
        match &self.resolution {
            Some(ResourceHoldResolution::VerifiedCleanup { .. }) => anyhow::ensure!(
                self.termination_confirmed
                    && matches!(
                        self.output,
                        ResourceOutputState::Complete | ResourceOutputState::ReadFailed
                    )
                    && self.reason != ResourceHoldReason::OutputDrainTimedOut,
                "verified cleanup lacks confirmed termination or completed output"
            ),
            Some(ResourceHoldResolution::HumanAcceptedResidualRisk {
                decision_id,
                provenance,
                ..
            }) => anyhow::ensure!(
                !decision_id.is_nil() && !provenance.trim().is_empty(),
                "human resolution lacks decision provenance"
            ),
            None => {}
        }
        Ok(())
    }
}

/// Durable recovery for bounded executions that protect a checkout resource.
/// The persisted intent is written before the child is created.
pub struct ResourceRecovery {
    storage: crate::config::Storage,
    records: Mutex<HashMap<Uuid, ResourceHoldRecord>>,
    active: Mutex<HashSet<Uuid>>,
}

impl ResourceRecovery {
    pub fn open(storage: crate::config::Storage) -> Result<Self> {
        let mut records = HashMap::new();
        for record in storage.resource_recovery_records()? {
            record.validate()?;
            if record.state == ResourceHoldState::Resolved {
                // A prior process may have observed PublishedNotDurable; confirm before omitting the hold.
                storage
                    .save_resource_recovery_record(&record)
                    .context("Could not confirm durable resource recovery resolution at startup")?;
            }
            anyhow::ensure!(
                records.insert(record.id, record).is_none(),
                "duplicate resource recovery hold identity"
            );
        }
        Ok(Self {
            storage,
            records: Mutex::new(records),
            active: Mutex::new(HashSet::new()),
        })
    }

    pub fn unresolved(&self) -> Vec<ResourceHoldRecord> {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut records: Vec<_> = self
            .lock()
            .values()
            .filter(|record| {
                record.state == ResourceHoldState::Unresolved && !active.contains(&record.id)
            })
            .cloned()
            .collect();
        records.sort_by_key(|record| record.created_at);
        records
    }

    pub fn blocks(
        &self,
        task_id: Uuid,
        resource_path: &Path,
        access: ResourceHoldAccess,
    ) -> Result<bool> {
        let resource_path = stable_resource_path(resource_path)?;
        Ok(self.lock().values().any(|record| {
            record.state == ResourceHoldState::Unresolved
                && record.access.conflicts(access)
                && (record.resource_path == resource_path || record.task_id == Some(task_id))
        }))
    }

    pub fn blocks_resource(&self, resource_path: &str, access: ResourceHoldAccess) -> Result<bool> {
        self.blocks_resource_for_task(resource_path, access, None)
    }

    pub(crate) fn blocks_resource_for_task(
        &self,
        resource_path: &str,
        access: ResourceHoldAccess,
        task_id: Option<Uuid>,
    ) -> Result<bool> {
        let resource_path = stable_resource_path(Path::new(resource_path))?;
        Ok(self.lock().values().any(|record| {
            record.state == ResourceHoldState::Unresolved
                && record.access.conflicts(access)
                && (record.resource_path == resource_path
                    || task_id.is_some_and(|task_id| record.task_id == Some(task_id)))
        }))
    }

    pub(crate) fn blocks_resource_except_for_task(
        &self,
        resource_path: &str,
        access: ResourceHoldAccess,
        task_id: Option<Uuid>,
        recoverable_holds: &[Uuid],
    ) -> Result<bool> {
        let resource_path = stable_resource_path(Path::new(resource_path))?;
        Ok(self.lock().values().any(|record| {
            record.state == ResourceHoldState::Unresolved
                && record.access.conflicts(access)
                && (record.resource_path == resource_path
                    || task_id.is_some_and(|task_id| record.task_id == Some(task_id)))
                && !recoverable_holds.contains(&record.id)
        }))
    }

    pub(crate) fn mark_operation_started(
        self: &std::sync::Arc<Self>,
        task_id: Option<Uuid>,
        resource_path: &str,
        access: ResourceHoldAccess,
    ) -> Result<(ResourceHoldTicket, ResourceHoldExecution)> {
        self.begin(
            task_id.filter(|id| !id.is_nil()),
            Path::new(resource_path),
            access,
        )
    }

    pub(crate) fn begin(
        self: &std::sync::Arc<Self>,
        task_id: Option<Uuid>,
        resource_path: &Path,
        access: ResourceHoldAccess,
    ) -> Result<(ResourceHoldTicket, ResourceHoldExecution)> {
        let resource_path = stable_resource_path(resource_path)?;
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut records = self.lock();
        if records.values().any(|record| {
            record.state == ResourceHoldState::Unresolved
                && record.access.conflicts(access)
                && (record.resource_path == resource_path
                    || (task_id.is_some() && record.task_id == task_id))
        }) {
            anyhow::bail!("an unresolved execution hold protects this Task Checkout");
        }
        let now = Utc::now();
        let record = ResourceHoldRecord {
            version: 1,
            id: Uuid::new_v4(),
            operation_id: Uuid::new_v4(),
            task_id,
            resource_path,
            access,
            reason: ResourceHoldReason::ManagedExecutionPending,
            output: ResourceOutputState::Pending,
            termination_confirmed: false,
            state: ResourceHoldState::Unresolved,
            created_at: now,
            updated_at: now,
            resolution: None,
        };
        record.validate()?;
        self.storage.save_resource_recovery_record(&record)?;
        records.insert(record.id, record.clone());
        active.insert(record.id);
        Ok((
            ResourceHoldTicket {
                recovery: self.clone(),
                hold_id: record.id,
            },
            ResourceHoldExecution {
                recovery: self.clone(),
                hold_id: record.id,
            },
        ))
    }

    pub fn accept_residual_risk(
        &self,
        hold_id: Uuid,
        expected_resource_path: &str,
        decision_id: Uuid,
    ) -> Result<ResourceHoldRecord> {
        anyhow::ensure!(!decision_id.is_nil(), "decision identity must be non-nil");
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut records = self.lock();
        let current = records.get(&hold_id).context("resource hold not found")?;
        anyhow::ensure!(
            !active.contains(&hold_id),
            "managed execution is still active"
        );
        anyhow::ensure!(
            current.resource_path == expected_resource_path,
            "resource hold changed since it was shown"
        );
        if let Some(ResourceHoldResolution::HumanAcceptedResidualRisk {
            decision_id: prior, ..
        }) = &current.resolution
        {
            if *prior == decision_id {
                return Ok(current.clone());
            }
        }
        anyhow::ensure!(
            current.state == ResourceHoldState::Unresolved,
            "resource hold is no longer unresolved"
        );
        let mut updated = current.clone();
        updated.state = ResourceHoldState::Resolved;
        updated.updated_at = Utc::now();
        updated.resolution = Some(ResourceHoldResolution::HumanAcceptedResidualRisk {
            decision_id,
            resolved_at: updated.updated_at,
            provenance: "desktop_gui_explicit_acceptance".into(),
        });
        self.storage.save_resource_recovery_record(&updated)?;
        records.insert(hold_id, updated.clone());
        Ok(updated)
    }

    fn update_ticket(
        &self,
        hold_id: Uuid,
        update: impl FnOnce(&mut ResourceHoldRecord),
    ) -> Result<ResourceHoldRecord> {
        let mut records = self.lock();
        let current = records.get(&hold_id).context("resource hold not found")?;
        if current.state == ResourceHoldState::Resolved {
            return Ok(current.clone());
        }
        let mut updated = current.clone();
        update(&mut updated);
        updated.updated_at = Utc::now();
        if updated.termination_confirmed
            && matches!(
                updated.output,
                ResourceOutputState::Complete | ResourceOutputState::ReadFailed
            )
            && updated.reason != ResourceHoldReason::OutputDrainTimedOut
        {
            updated.state = ResourceHoldState::Resolved;
            updated.resolution = Some(ResourceHoldResolution::VerifiedCleanup {
                resolved_at: updated.updated_at,
            });
        }
        updated.validate()?;
        self.storage.save_resource_recovery_record(&updated)?;
        records.insert(hold_id, updated.clone());
        Ok(updated)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, ResourceHoldRecord>> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Clone)]
pub struct ResourceHoldTicket {
    recovery: std::sync::Arc<ResourceRecovery>,
    pub hold_id: Uuid,
}

impl ResourceHoldTicket {
    pub fn output_complete(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| {
                if record.output == ResourceOutputState::Pending {
                    record.output = ResourceOutputState::Complete;
                }
            })
            .map(|_| ())
    }

    pub fn output_read_failed(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| {
                if matches!(
                    record.output,
                    ResourceOutputState::Pending | ResourceOutputState::Abandoned
                ) {
                    record.output = ResourceOutputState::ReadFailed;
                }
            })
            .map(|_| ())
    }

    pub fn output_abandoned(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| {
                if record.output == ResourceOutputState::Pending {
                    record.output = ResourceOutputState::Abandoned;
                }
            })
            .map(|_| ())
    }

    pub fn output_drain_timed_out(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| {
                if matches!(record.output, ResourceOutputState::Pending | ResourceOutputState::Abandoned) {
                    record.reason = ResourceHoldReason::OutputDrainTimedOut;
                    record.output = ResourceOutputState::TimedOut;
                }
            })
            .map(|_| ())
    }

    pub fn termination_confirmed(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| record.termination_confirmed = true)
            .map(|_| ())
    }

    pub fn no_process_created(&self) -> Result<()> {
        self.recovery
            .update_ticket(self.hold_id, |record| {
                record.termination_confirmed = true;
                record.output = ResourceOutputState::Complete;
            })
            .map(|_| ())
    }
}

/// Keeps explicit Human resolution unavailable while the managed operation owns
/// this intent. A restart clears only this in-memory activity marker; the durable
/// unresolved record remains available for recovery.
pub(crate) struct ResourceHoldExecution {
    recovery: std::sync::Arc<ResourceRecovery>,
    hold_id: Uuid,
}

impl Drop for ResourceHoldExecution {
    fn drop(&mut self) {
        self.recovery
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.hold_id);
    }
}

pub(crate) fn stable_resource_path(path: &Path) -> Result<String> {
    let canonical = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut ancestor = path;
            let mut missing = Vec::new();
            let canonical_ancestor = loop {
                match std::fs::canonicalize(ancestor) {
                    Ok(canonical) => break canonical,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if std::fs::symlink_metadata(ancestor)
                            .is_ok_and(|metadata| metadata.file_type().is_symlink())
                        {
                            anyhow::bail!("Could not resolve protected resource {path:?}");
                        }
                        let component = ancestor
                            .components()
                            .next_back()
                            .context("Protected resource path has no existing ancestor")?;
                        missing.push(component.as_os_str().to_os_string());
                        ancestor = ancestor
                            .parent()
                            .context("Protected resource path has no existing ancestor")?;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("Could not resolve protected resource {path:?}")
                        });
                    }
                }
            };
            let mut result = canonical_ancestor;
            for component in missing.iter().rev() {
                if component == ".." {
                    result.pop();
                } else if component != "." {
                    result.push(component);
                }
            }
            result
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not resolve protected resource {path:?}"));
        }
    };
    canonical
        .to_str()
        .map(str::to_owned)
        .context("Protected resource path is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Storage, paths::AppPaths};
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn fixture() -> (std::sync::Arc<ResourceRecovery>, TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for name in [
            "config",
            "data",
            "cache",
            "runtime",
            "checkout-a",
            "checkout-b",
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let storage = Storage::with_paths(AppPaths::with_roots(
            root.join("config"),
            root.join("data"),
            root.join("cache"),
            root.join("runtime"),
        ));
        let root = root.to_path_buf();
        (
            std::sync::Arc::new(ResourceRecovery::open(storage).unwrap()),
            dir,
            root,
        )
    }

    #[test]
    fn missing_resource_keeps_its_canonical_identity_and_persisted_hold() {
        let (recovery, _dir, root) = fixture();
        let checkout = root.join("checkout-a");
        let identity = stable_resource_path(&checkout).unwrap();
        let (ticket, execution) = recovery
            .begin(None, &checkout, ResourceHoldAccess::Exclusive)
            .unwrap();
        ticket.output_abandoned().unwrap();
        drop(execution);

        std::fs::remove_dir_all(&checkout).unwrap();
        let restarted = ResourceRecovery::open(recovery.storage.clone()).unwrap();
        assert_eq!(stable_resource_path(&checkout).unwrap(), identity);
        assert!(
            restarted
                .blocks_resource(checkout.to_str().unwrap(), ResourceHoldAccess::Exclusive)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unresolvable_symlink_is_not_given_a_new_resource_identity() {
        let (_recovery, _dir, root) = fixture();
        let target = root.join("checkout-a");
        std::fs::remove_dir_all(&target).unwrap();
        let alias = root.join("checkout-alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert!(stable_resource_path(&alias).is_err());
    }

    #[test]
    fn unresolved_records_survive_restart_and_only_block_conflicting_resource_access() {
        let (recovery, dir, root) = fixture();
        let task = Uuid::new_v4();
        let checkout_a = root.join("checkout-a");
        let checkout_b = root.join("checkout-b");
        let (ticket, _active) = recovery
            .begin(Some(task), &checkout_a, ResourceHoldAccess::Exclusive)
            .unwrap();
        ticket.output_abandoned().unwrap();

        let restarted = std::sync::Arc::new(
            ResourceRecovery::open(Storage::with_paths(AppPaths::with_roots(
                dir.path().join("config"),
                dir.path().join("data"),
                dir.path().join("cache"),
                dir.path().join("runtime"),
            )))
            .unwrap(),
        );
        assert!(
            restarted
                .blocks_resource(checkout_a.to_str().unwrap(), ResourceHoldAccess::Exclusive)
                .unwrap()
        );
        assert!(
            restarted
                .blocks_resource(checkout_a.to_str().unwrap(), ResourceHoldAccess::Shared)
                .unwrap()
        );
        assert!(
            !restarted
                .blocks_resource(checkout_b.to_str().unwrap(), ResourceHoldAccess::Exclusive)
                .unwrap()
        );

        assert!(
            restarted
                .begin(
                    Some(Uuid::new_v4()),
                    &checkout_b,
                    ResourceHoldAccess::Exclusive
                )
                .is_ok()
        );
        assert!(
            restarted
                .begin(Some(task), &checkout_a, ResourceHoldAccess::Shared)
                .is_err()
        );
    }

    #[test]
    fn human_resolution_is_exact_idempotent_and_never_claims_termination() {
        let (recovery, _dir, root) = fixture();
        let path = root.join("checkout-a");
        let (ticket, active) = recovery
            .begin(None, &path, ResourceHoldAccess::Exclusive)
            .unwrap();
        ticket.output_drain_timed_out().unwrap();
        drop(active);
        let original = recovery.unresolved().pop().unwrap();
        assert!(!original.termination_confirmed);
        let decision = Uuid::new_v4();
        let resolved = recovery
            .accept_residual_risk(ticket.hold_id, &original.resource_path, decision)
            .unwrap();
        assert_eq!(resolved.state, ResourceHoldState::Resolved);
        assert!(
            !resolved.termination_confirmed,
            "Human acceptance is not managed termination evidence"
        );
        assert!(
            matches!(resolved.resolution, Some(ResourceHoldResolution::HumanAcceptedResidualRisk { decision_id, .. }) if decision_id == decision)
        );
        assert!(
            recovery
                .accept_residual_risk(ticket.hold_id, &original.resource_path, decision)
                .is_ok()
        );
        assert!(
            recovery
                .accept_residual_risk(ticket.hold_id, "stale-resource", decision)
                .is_err()
        );

        let reloaded = ResourceRecovery::open(recovery.storage.clone()).unwrap();
        assert!(reloaded.unresolved().is_empty());
        let persisted = reloaded.lock().get(&ticket.hold_id).unwrap().clone();
        assert!(!persisted.termination_confirmed);
        assert!(matches!(
            persisted.resolution,
            Some(ResourceHoldResolution::HumanAcceptedResidualRisk { .. })
        ));
    }

    #[test]
    fn persisted_verified_cleanup_requires_the_creation_evidence() {
        let (recovery, _dir, root) = fixture();
        let (ticket, active) = recovery
            .begin(None, &root.join("checkout-a"), ResourceHoldAccess::Exclusive)
            .unwrap();
        ticket.output_complete().unwrap();
        ticket.termination_confirmed().unwrap();
        drop(active);
        let valid = recovery.lock().get(&ticket.hold_id).unwrap().clone();
        assert!(valid.validate().is_ok());

        let mut invalid = valid.clone();
        invalid.termination_confirmed = false;
        assert!(invalid.validate().is_err());
        let mut invalid = valid.clone();
        invalid.output = ResourceOutputState::Pending;
        assert!(invalid.validate().is_err());
        let mut invalid = valid;
        invalid.reason = ResourceHoldReason::OutputDrainTimedOut;
        assert!(invalid.validate().is_err());
        let storage = recovery.storage.clone();
        let mut invalid = recovery.lock().get(&ticket.hold_id).unwrap().clone();
        invalid.termination_confirmed = false;
        storage.save_resource_recovery_record(&invalid).unwrap();
        assert!(
            ResourceRecovery::open(storage).is_err(),
            "startup must retain protection by refusing inconsistent persisted resolution evidence"
        );
    }

    #[test]
    fn abandoned_output_stays_held_after_managed_termination_and_restart() {
        let (recovery, _dir, root) = fixture();
        let (ticket, active) = recovery
            .begin(
                None,
                &root.join("checkout-a"),
                ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_abandoned().unwrap();
        ticket.termination_confirmed().unwrap();
        drop(active);
        let hold = recovery.unresolved().pop().unwrap();
        assert_eq!(hold.output, ResourceOutputState::Abandoned);
        assert!(hold.termination_confirmed);

        let restarted = ResourceRecovery::open(recovery.storage.clone()).unwrap();
        let recovered = restarted.unresolved().pop().unwrap();
        assert_eq!(recovered.id, hold.id);
        assert_eq!(recovered.state, ResourceHoldState::Unresolved);
        assert!(restarted
            .blocks_resource(
                &recovered.resource_path,
                ResourceHoldAccess::Exclusive
            )
            .unwrap());
    }

    #[test]
    fn ordinary_output_read_failure_does_not_prevent_verified_managed_cleanup() {
        let (recovery, _dir, root) = fixture();
        let (ticket, active) = recovery
            .begin(
                None,
                &root.join("checkout-a"),
                ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_read_failed().unwrap();
        ticket.termination_confirmed().unwrap();
        drop(active);
        assert!(recovery.unresolved().is_empty());
    }

    #[test]
    fn read_failure_refines_abandoned_output_and_survives_restart() {
        let (recovery, _dir, root) = fixture();
        let (ticket, active) = recovery
            .begin(
                None,
                &root.join("checkout-a"),
                ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_abandoned().unwrap();
        ticket.output_read_failed().unwrap();
        drop(active);

        let hold = recovery.unresolved().pop().unwrap();
        assert_eq!(hold.output, ResourceOutputState::ReadFailed);
        assert_eq!(hold.state, ResourceHoldState::Unresolved);
        assert!(!hold.termination_confirmed);

        let restarted = ResourceRecovery::open(recovery.storage.clone()).unwrap();
        let recovered = restarted.unresolved().pop().unwrap();
        assert_eq!(recovered.id, hold.id);
        assert_eq!(recovered.output, ResourceOutputState::ReadFailed);
        assert_eq!(recovered.state, ResourceHoldState::Unresolved);
    }

    #[test]
    fn startup_reconfirms_resolution_after_a_published_but_unconfirmed_write() {
        let (recovery, _dir, root) = fixture();
        let (ticket, active) = recovery
            .begin(
                None,
                &root.join("checkout-a"),
                ResourceHoldAccess::Exclusive,
            )
            .unwrap();
        ticket.output_complete().unwrap();
        drop(active);
        let filename = format!("resource-hold-{}.json", ticket.hold_id);
        let fault = slashit_durable_fs::fault::fail_at_file(
            slashit_durable_fs::Stage::SyncDirectory,
            std::io::ErrorKind::Other,
            &filename,
        );
        assert!(
            ticket.termination_confirmed().is_err(),
            "the replacement is visible but not confirmed durable"
        );
        drop(fault);

        let storage = recovery.storage.clone();
        let fault = slashit_durable_fs::fault::fail_at_file(
            slashit_durable_fs::Stage::SyncDirectory,
            std::io::ErrorKind::Other,
            &filename,
        );
        assert!(
            ResourceRecovery::open(storage.clone()).is_err(),
            "startup fails closed until it reconfirms the visible resolution"
        );
        drop(fault);

        let restarted = ResourceRecovery::open(storage).unwrap();
        assert!(restarted.unresolved().is_empty());
        assert!(
            restarted
                .blocks_resource(
                    root.join("checkout-a").to_str().unwrap(),
                    ResourceHoldAccess::Exclusive
                )
                .is_ok_and(|blocked| !blocked)
        );
    }

    #[test]
    fn active_operation_cannot_be_resolved_until_its_owner_releases_the_hold() {
        let (recovery, _dir, root) = fixture();
        let path = root.join("checkout-a");
        let (ticket, active) = recovery
            .begin(None, &path, ResourceHoldAccess::Exclusive)
            .unwrap();
        let resource = stable_resource_path(&path).unwrap();
        assert!(
            recovery.unresolved().is_empty(),
            "active work is not presented as an abandoned hold"
        );
        assert!(
            recovery
                .accept_residual_risk(ticket.hold_id, &resource, Uuid::new_v4())
                .is_err()
        );
        drop(active);
        assert_eq!(recovery.unresolved().len(), 1);
        assert!(
            recovery
                .accept_residual_risk(ticket.hold_id, &resource, Uuid::new_v4())
                .is_ok()
        );
    }

    #[test]
    fn durable_intent_failure_prevents_a_hold_from_being_created() {
        let (recovery, dir, root) = fixture();
        std::fs::remove_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config"), b"not a directory").unwrap();
        assert!(
            recovery
                .begin(
                    None,
                    &root.join("checkout-a"),
                    ResourceHoldAccess::Exclusive
                )
                .is_err()
        );
        assert!(recovery.unresolved().is_empty());
    }

    #[test]
    fn shared_holds_are_compatible_but_exclusive_holds_conflict() {
        let (recovery, _dir, root) = fixture();
        let path = root.join("checkout-a");
        let (_first, _first_active) = recovery
            .begin(None, &path, ResourceHoldAccess::Shared)
            .unwrap();
        let (_second, _second_active) = recovery
            .begin(None, &path, ResourceHoldAccess::Shared)
            .unwrap();
        assert!(
            recovery
                .begin(None, &path, ResourceHoldAccess::Exclusive)
                .is_err()
        );
    }
}
