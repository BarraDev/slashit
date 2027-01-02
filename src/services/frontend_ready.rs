// SPDX-License-Identifier: MPL-2.0
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "event"])]
    fn emit(event: &str) -> js_sys::Promise;
}

/// Tells the backend that the application has mounted. After a lost renderer,
/// this is what shows that the automatic reload brought the window back.
pub fn announce_frontend_ready() {
    let _ = emit("frontend-ready");
}
