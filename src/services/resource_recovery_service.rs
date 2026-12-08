// SPDX-License-Identifier: MPL-2.0
use serde::Deserialize;
use uuid::Uuid;

use crate::services::worker_recovery_service::invoke;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResourceHold {
    pub id: Uuid,
    pub operation_id: Uuid,
    pub task_id: Option<Uuid>,
    pub resource_path: String,
    pub reason: String,
    pub output: String,
    pub termination_confirmed: bool,
}

pub async fn list() -> Result<Vec<ResourceHold>, String> {
    invoke("list_resource_recovery_holds", serde_json::json!({})).await
}

pub async fn accept(hold: &ResourceHold, decision_id: Uuid) -> Result<(), String> {
    let _: serde_json::Value = invoke(
        "accept_resource_recovery_risk",
        serde_json::json!({
            "holdId": hold.id,
            "expectedResourcePath": hold.resource_path,
            "decisionId": decision_id,
        }),
    )
    .await?;
    Ok(())
}
