// SPDX-License-Identifier: MPL-2.0
#![allow(unused_variables)]
// Host tests render the whole Board card to HTML; its view type is deeply nested.
#![recursion_limit = "512"]

mod app;

#[path = "models/mod.rs"]
mod models;

#[path = "services/mod.rs"]
mod services;

#[path = "components/mod.rs"]
mod components;

#[path = "pages/mod.rs"]
mod pages;

use app::*;
use leptos::prelude::*;

fn main() {
    console_error_panic_hook::set_once();
    services::route_external_links();
    mount_to_body(App);
    // The static loading screen of index.html.
    if let Some(screen) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("boot-screen"))
    {
        screen.remove();
    }
    services::announce_frontend_ready();
}
