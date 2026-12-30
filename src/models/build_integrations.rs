// SPDX-License-Identifier: MPL-2.0
//! A project's build integrations, as the backend reports them.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildIntegration {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// What has to be installed before it can be turned on.
    pub missing: Vec<String>,
    /// Why it does not, or not fully, take effect although it is on.
    pub warnings: Vec<String>,
}

impl BuildIntegration {
    /// Whether the toggle can be used. An integration that is on can always be
    /// turned off, even after its tools were removed.
    pub fn can_toggle(&self) -> bool {
        self.enabled || self.missing.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integration(enabled: bool, missing: &[&str]) -> BuildIntegration {
        BuildIntegration {
            id: "mbx".into(),
            name: "mbx".into(),
            description: String::new(),
            enabled,
            missing: missing.iter().map(|m| m.to_string()).collect(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn a_missing_tool_blocks_turning_on_but_never_turning_off() {
        assert!(integration(false, &[]).can_toggle());
        assert!(!integration(false, &["mise is not installed"]).can_toggle());
        assert!(integration(true, &["mise is not installed"]).can_toggle());
    }
}
