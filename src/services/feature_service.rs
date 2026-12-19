// SPDX-License-Identifier: MPL-2.0
//! Runtime feature flags, as the backend resolved them.
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"], js_name = invoke)]
    fn raw_invoke(cmd: &str, args: JsValue) -> js_sys::Promise;
}

/// The flag id of experimental Jujutsu support.
pub const EXPERIMENTAL_JJ: &str = "experimental_jj";

/// Whether experimental Jujutsu support is on in the resolved flags.
pub fn experimental_jj_from(flags: &serde_json::Value) -> bool {
    flags.get(EXPERIMENTAL_JJ).and_then(|v| v.as_bool()).unwrap_or(false)
}

async fn call(cmd: &str, args: JsValue) -> Result<serde_json::Value, String> {
    let response = JsFuture::from(raw_invoke(cmd, args)).await.map_err(|e| {
        e.as_string().unwrap_or_else(|| format!("{cmd} failed"))
    })?;
    serde_wasm_bindgen::from_value(response).map_err(|e| e.to_string())
}

pub async fn get_feature_flags() -> Result<serde_json::Value, String> {
    call("get_feature_flags", JsValue::NULL).await
}

pub async fn set_feature_flag(name: &str, enabled: bool) -> Result<serde_json::Value, String> {
    let args = serde_wasm_bindgen::to_value(&serde_json::json!({ "name": name, "enabled": enabled }))
        .map_err(|e| e.to_string())?;
    call("set_feature_flag", args).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experimental_jj_is_off_unless_the_flags_say_on() {
        assert!(!experimental_jj_from(&serde_json::json!({})));
        assert!(!experimental_jj_from(&serde_json::json!({"experimental_jj": false})));
        assert!(experimental_jj_from(&serde_json::json!({"experimental_jj": true})));
    }
}
