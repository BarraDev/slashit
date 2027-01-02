// SPDX-License-Identifier: MPL-2.0
//! A project's build integrations, as the backend reports them.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildIntegration {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// Whether this platform and shell can be covered at all.
    pub supported: bool,
    /// What keeps it from being turned on, or from doing its job while it is on.
    pub blockers: Vec<String>,
    /// What limits it although it is on.
    pub warnings: Vec<String>,
}

impl BuildIntegration {
    /// Whether the toggle can be used. An integration that is on can always be
    /// turned off, even after its tools were removed.
    pub fn can_toggle(&self) -> bool {
        self.enabled || self.blockers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integration(enabled: bool, blockers: &[&str]) -> BuildIntegration {
        BuildIntegration {
            id: "mbx".into(),
            name: "mbx".into(),
            description: String::new(),
            enabled,
            supported: true,
            blockers: blockers.iter().map(|m| m.to_string()).collect(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn a_blocker_stops_turning_on_but_never_turning_off() {
        assert!(integration(false, &[]).can_toggle());
        assert!(!integration(false, &["mise is not installed"]).can_toggle());
        assert!(integration(true, &["mise is not installed"]).can_toggle());
    }
}
