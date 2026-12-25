// SPDX-License-Identifier: MPL-2.0
//! Assertions and bridges against a running SlashIt window.
//!
//! Everything here goes through the same surfaces a user or the frontend
//! itself would use: located elements, real clicks, and `window.__TAURI__`
//! for backend calls. Nothing reaches into the application's memory.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::time::Duration;
use thirtyfour::prelude::*;

use crate::{diagnostics, failure_record, DEV_URL_PREFIX, ROOT_ELEMENT};

/// How long to wait for an element a journey expects to appear.
pub const ELEMENT_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(150);
/// Short, so that reading it does not hold up a journey whose page has hung.
const ACTIVE_PROJECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Text WebKit puts on its own failure pages. A development-profile binary
/// with no Trunk server renders exactly one of these, and it has a `<body>`,
/// a title and a non-zero size — so "the window shows something" cannot
/// distinguish it from the application.
const ERROR_PAGE_MARKERS: [&str; 5] = [
    "could not connect",
    "unable to load",
    "err_connection_refused",
    "failed to open page",
    "problem loading",
];

/// Prove the window is really running the packaged SlashIt frontend.
///
/// Three independent things can produce a live Tauri process that is not the
/// application under test: a binary built without `custom-protocol` pointing
/// at `devUrl`, a WebKit error page, and a window whose WASM never mounted.
/// This rules out all three.
pub async fn assert_frontend_is_real(driver: &WebDriver) -> Result<()> {
    let url = driver
        .current_url()
        .await
        .context("could not read the current URL")?
        .to_string();

    if url.starts_with(DEV_URL_PREFIX) {
        bail!(
            "the application is loading the Trunk dev server ({url}). This is a plain \
             `cargo build` binary; acceptance needs `scripts/build-acceptance-app.sh`, \
             whose `cargo tauri build` enables `custom-protocol` and embeds the frontend."
        );
    }
    if !(url.starts_with("tauri://") || url.contains("tauri.localhost")) {
        bail!("the application is not served over Tauri's custom protocol: {url}");
    }

    let source = driver
        .source()
        .await
        .context("could not read the page source")?;
    let lowered = source.to_lowercase();
    if let Some(marker) = ERROR_PAGE_MARKERS
        .iter()
        .find(|marker| lowered.contains(**marker))
    {
        bail!("the window is showing a browser error page (matched {marker:?}), not SlashIt");
    }

    driver
        .query(By::Css(ROOT_ELEMENT))
        .wait(ELEMENT_TIMEOUT, POLL)
        .and_displayed()
        .first()
        .await
        .with_context(|| {
            format!(
                "the Leptos root {ROOT_ELEMENT} never became visible within {}s — it may not be \
                 present, or it mounted into a hidden tree",
                ELEMENT_TIMEOUT.as_secs()
            )
        })?;

    Ok(())
}

/// Locate a visible element, or fail saying which selector and how long.
pub async fn visible(driver: &WebDriver, selector: &str) -> Result<WebElement> {
    failure_record::ensure_probe(driver).await;
    let found = driver
        .query(By::Css(selector))
        .wait(ELEMENT_TIMEOUT, POLL)
        .and_displayed()
        .first()
        .await;
    failure_record::stage("visible", failure_record::selector(selector), found.is_ok());
    found
        .with_context(|| {
            format!(
                "{selector} did not become visible within {}s (it may never have appeared, or \
                 appeared but stayed hidden)",
                ELEMENT_TIMEOUT.as_secs()
            )
        })
}

/// Click `element`, found by `selector`, and put the result on the timeline.
pub async fn click(element: &WebElement, selector: &str) -> WebDriverResult<()> {
    let clicked = element.click().await;
    failure_record::stage("click", failure_record::selector(selector), clicked.is_ok());
    if let Err(error) = &clicked {
        let error = error.to_string();
        let mut answer = failure_record::error_words(&error).join(" ");
        if let Some(status) = failure_record::http_status(&error) {
            answer.push_str(&format!(" status_{status}"));
        }
        failure_record::stage("click_response", answer, false);
    }
    clicked
}

/// Put on the timeline whether the rail marks `project_id` active, never which
/// project it marks. A page that does not answer is recorded as such.
pub async fn record_active_project(driver: &WebDriver, project_id: &str) {
    const SCRIPT: &str = r#"
const active = document.querySelector('[data-testid^="rail-project-"].active');
if (!active) { return 'none'; }
return active.getAttribute('data-testid') === 'rail-project-' + arguments[0] ? 'expected' : 'other';
"#;
    let reply = driver.execute(SCRIPT, vec![project_id.into()]);
    let reply = diagnostics::bounded_within(ACTIVE_PROJECT_TIMEOUT, reply).await;
    let seen = match reply.as_ref().ok().and_then(|r| r.json().as_str()) {
        Some("expected") => "expected",
        Some("other") => "other",
        Some("none") => "none",
        _ => "no_answer",
    };
    failure_record::stage("active_project", seen, seen == "expected");
}

/// Send keys to `element` and record that they were sent, never which.
pub async fn send_keys(element: &WebElement, selector: &str, keys: &str) -> WebDriverResult<()> {
    let sent = element.send_keys(keys).await;
    failure_record::stage("send_keys", failure_record::selector(selector), sent.is_ok());
    sent
}

/// Reload the window and record it. The probe keeps what it saw through the
/// reload.
pub async fn refresh(driver: &WebDriver) -> WebDriverResult<()> {
    failure_record::ensure_probe(driver).await;
    let reloaded = driver.refresh().await;
    failure_record::stage("refresh", "window", reloaded.is_ok());
    reloaded
}

/// What an approval control showed at one reading.
#[derive(Debug, Clone)]
pub struct ControlReading {
    /// The control's text.
    pub label: String,
    /// Whether the control is on screen.
    pub shown: bool,
    /// Whether the control accepts a click. A label is not evidence of this:
    /// approval stays disabled until the commit to approve is read.
    pub enabled: bool,
    /// What the page says about the prerequisites, for a failure report.
    pub context: String,
}

/// Poll `read` until the control is shown and enabled, and return its label.
///
/// A failed read is returned at once. A control that is never ready fails at
/// `deadline`, naming what its last reading showed, so the caller never clicks
/// a disabled control and never waits out a timeout without a reason.
pub async fn await_enabled<F, Fut>(what: &str, deadline: Duration, poll: Duration, mut read: F) -> Result<String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<ControlReading>>,
{
    let started = std::time::Instant::now();
    loop {
        let reading = read().await?;
        if reading.shown && reading.enabled {
            return Ok(reading.label);
        }
        if started.elapsed() > deadline {
            bail!(
                "{what} never became enabled: label {:?}, shown: {}, enabled: {}. {}",
                reading.label,
                reading.shown,
                reading.enabled,
                reading.context
            );
        }
        tokio::time::sleep(poll).await;
    }
}

/// Assert an element is not in the document right now.
///
/// Used to establish the "before" half of an interaction, so the "after"
/// half cannot be satisfied by something that was already there.
pub async fn assert_absent(driver: &WebDriver, selector: &str) -> Result<()> {
    let found = driver
        .find_all(By::Css(selector))
        .await
        .with_context(|| format!("could not query for {selector}"))?;
    if !found.is_empty() {
        bail!("{selector} was already present before the interaction that should create it");
    }
    Ok(())
}

/// Call a Tauri command through the frontend's own IPC bridge.
///
/// This is the exact path `src/services/` uses, so a success here means the
/// webview, the IPC channel, the command registry and the backend state are
/// all working together — not that a Rust function is callable.
pub async fn invoke(driver: &WebDriver, command: &str, args: Value) -> Result<Value> {
    failure_record::ensure_probe(driver).await;
    let reply = dispatch(driver, command, args).await;
    let ok = matches!(reply, Ok(Ok(_)));
    failure_record::stage("invoke", failure_record::command(command), ok);
    match reply? {
        Ok(value) => Ok(value),
        Err(error) => bail!("invoke({command}) failed in the application: {error}"),
    }
}

/// Call a Tauri command that the journey expects the application to refuse,
/// and hand back the reason it gave.
///
/// A refusal is a product behaviour in its own right — the backend declines an
/// operation and says why, and the reason is what the user has to act on — so
/// asserting one needs the application's own words rather than the wrapper
/// [`invoke`] puts around them. Succeeding is the failure here: it means the
/// product did the thing the journey established it must not be able to do.
pub async fn invoke_expecting_refusal(
    driver: &WebDriver,
    command: &str,
    args: Value,
) -> Result<String> {
    match dispatch(driver, command, args).await? {
        Ok(value) => bail!(
            "invoke({command}) was expected to be refused by the application, but it succeeded \
             and answered {value}"
        ),
        Err(error) => Ok(error),
    }
}

/// One round trip through the bridge, keeping the application's own `Ok` and
/// `Err` apart from the failures of getting there at all.
///
/// The outer `Result` is the harness's — the bridge is missing, the script
/// could not be dispatched, the envelope came back unrecognisable. The inner
/// one is the command's own answer, which both callers above interpret for
/// themselves.
async fn dispatch(
    driver: &WebDriver,
    command: &str,
    args: Value,
) -> Result<Result<Value, String>> {
    const SCRIPT: &str = r#"
        const done = arguments[arguments.length - 1];
        const [command, args] = arguments;
        if (!window.__TAURI__ || !window.__TAURI__.core) {
            done({ bridge: "window.__TAURI__.core is missing; withGlobalTauri is off" });
        } else {
            window.__TAURI__.core.invoke(command, args)
                .then((value) => done({ ok: value === undefined ? null : value }))
                .catch((error) => done({ err: String(error) }));
        }
    "#;

    let returned = driver
        .execute_async(SCRIPT, vec![Value::String(command.to_string()), args])
        .await
        .map_err(|e| anyhow!("invoke({command}) could not be dispatched: {e}"))?;

    let value = returned.json();
    // Reported separately from the command's own `Err`, and never as one: a
    // journey that expects to be refused would otherwise read a window with no
    // IPC bridge at all as the application declining, and pass.
    if let Some(missing) = value.get("bridge").and_then(Value::as_str) {
        bail!("invoke({command}) never reached the application: {missing}");
    }
    if let Some(error) = value.get("err").and_then(Value::as_str) {
        return Ok(Err(error.to_string()));
    }
    value
        .get("ok")
        .cloned()
        .map(Ok)
        .ok_or_else(|| anyhow!("invoke({command}) returned an unrecognised envelope: {value}"))
}

/// What happens to the next matching `window.__TAURI__.core.invoke` call once a
/// [`InvokeFault`] is armed. The fault is single-shot: the first call of the
/// named command after arming is handled, and every later call reaches the
/// backend unchanged.
#[derive(Debug, Clone)]
pub enum InvokeFault {
    /// Let the backend run the command, but hold its reply until
    /// [`release_invoke_hold`] is called.
    Hold,
    /// Reject the call with this message and do not run the command.
    Reject(String),
    /// Resolve the call with this value and do not run the command. A value of
    /// the wrong shape reaches the frontend's deserialisation error path.
    BadPayload(Value),
}

/// Installs the invoke wrapper on first use, then arms `fault` for `command`.
/// The wrapper is page-scoped, so a reload clears it.
const ARM_FAULT: &str = r#"
    const [command, mode, payload] = arguments;
    // Tauri defines window.__TAURI_INTERNALS__.invoke and window.__TAURI__.core.invoke
    // as non-writable properties, so neither can be wrapped in place. The global
    // window.__TAURI__ is a plain assignment, and the product reads
    // window.__TAURI__.core.invoke at each call, so it receives a replacement
    // global whose core.invoke is the wrapper. The other members are copied across.
    const bridge = window.__TAURI__;
    if (!bridge || !bridge.core || typeof bridge.core.invoke !== "function") { return "the IPC bridge is missing"; }
    if (!window.__slashitInvokeWrapped) {
        const original = bridge.core.invoke;
        const wrapper = function (cmd, args, options) {
            const fault = window.__slashitInvokeFault;
            if (!fault || fault.spent || fault.command !== cmd) {
                return original.apply(this, arguments);
            }
            fault.spent = true;
            fault.issued = true;
            if (fault.mode === "hold") {
                const reply = original.apply(this, arguments);
                return new Promise((resolve, reject) => {
                    fault.release = () => {
                        reply.then(
                            (value) => { resolve(value); fault.delivered = true; },
                            (error) => { reject(error); fault.delivered = true; }
                        );
                    };
                });
            }
            fault.delivered = true;
            return fault.mode === "reject"
                ? Promise.reject(fault.payload)
                : Promise.resolve(fault.payload);
        };
        // Verify the replacement took effect: a silent failure here would leave the
        // fault unarmed and every journey waiting for an invoke that never reaches it.
        window.__TAURI__ = Object.assign({}, bridge, { core: Object.assign({}, bridge.core, { invoke: wrapper }) });
        if (window.__TAURI__.core.invoke !== wrapper) { return "window.__TAURI__ is not replaceable"; }
        window.__slashitInvokeWrapped = true;
    }
    window.__slashitInvokeFault = {
        command, mode, payload, spent: false, issued: false, delivered: false, release: null,
    };
    return "armed";
"#;

const RELEASE_HOLD: &str = r#"
    const fault = window.__slashitInvokeFault;
    if (!fault || typeof fault.release !== "function") { return false; }
    fault.release();
    return true;
"#;

const FAULT_STATE: &str = r#"
    const fault = window.__slashitInvokeFault;
    return {
        issued: !!fault && fault.issued === true,
        delivered: !!fault && fault.delivered === true,
    };
"#;

/// Arms `fault` for the next call of `command` the product issues. Call this
/// before the action that makes the product issue it. Then wait with
/// [`invoke_fault_state`] for `issued`, which is the observed call, not a sleep.
pub async fn arm_invoke_fault(driver: &WebDriver, command: &str, fault: InvokeFault) -> Result<()> {
    let (mode, payload) = match fault {
        InvokeFault::Hold => ("hold", Value::Null),
        InvokeFault::Reject(message) => ("reject", Value::String(message)),
        InvokeFault::BadPayload(value) => ("bad", value),
    };
    let armed = driver
        .execute(
            ARM_FAULT,
            vec![Value::String(command.to_string()), Value::String(mode.to_string()), payload],
        )
        .await
        .with_context(|| format!("could not arm a fault for {command}"))?
        .json()
        .clone();
    if armed != Value::String("armed".to_string()) {
        bail!("could not arm a fault for {command}: {armed}");
    }
    Ok(())
}

/// Returns `(issued, delivered)` for the armed fault: whether the product has
/// made the matched call, and whether its reply has reached the product.
pub async fn invoke_fault_state(driver: &WebDriver) -> Result<(bool, bool)> {
    let state = driver
        .execute(FAULT_STATE, vec![])
        .await
        .context("could not read the armed fault")?
        .json()
        .clone();
    Ok((
        state["issued"] == Value::Bool(true),
        state["delivered"] == Value::Bool(true),
    ))
}

/// Delivers the held reply of an armed [`InvokeFault::Hold`] to the product.
/// Fails if nothing is held, which means the product never issued the call.
pub async fn release_invoke_hold(driver: &WebDriver) -> Result<()> {
    let released = driver
        .execute(RELEASE_HOLD, vec![])
        .await
        .context("could not release the held reply")?
        .json()
        .clone();
    if released != Value::Bool(true) {
        bail!("there is no held reply to release");
    }
    Ok(())
}

#[cfg(test)]
mod await_enabled_tests {
    use super::*;
    use std::cell::Cell;

    fn reading(label: &str, shown: bool, enabled: bool) -> ControlReading {
        ControlReading { label: label.into(), shown, enabled, context: "commit error: none".into() }
    }

    #[tokio::test]
    async fn a_resolved_label_alone_does_not_end_the_wait() {
        let reads = Cell::new(0usize);
        let script = [reading("Approve", true, false), reading("Approve", true, false), reading("Approve", true, true)];
        let label = await_enabled("the approve button", Duration::from_secs(5), Duration::from_millis(1), || {
            let r = script[reads.get().min(script.len() - 1)].clone();
            reads.set(reads.get() + 1);
            async move { Ok::<_, anyhow::Error>(r) }
        })
        .await
        .unwrap();
        assert_eq!(label, "Approve");
        assert_eq!(reads.get(), 3, "returned while the control was still disabled");
    }

    #[tokio::test]
    async fn a_control_that_is_never_enabled_fails_and_says_what_it_showed() {
        let err = await_enabled("the approve button", Duration::from_millis(20), Duration::from_millis(1), || async {
            Ok::<_, anyhow::Error>(reading("Approve", true, false))
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("never became enabled"), "{err}");
        assert!(err.contains("enabled: false"), "{err}");
        assert!(err.contains("commit error: none"), "{err}");
    }

    #[tokio::test]
    async fn a_failed_read_is_returned_at_once() {
        let reads = Cell::new(0usize);
        let err = await_enabled("the approve button", Duration::from_secs(5), Duration::from_millis(1), || {
            reads.set(reads.get() + 1);
            async { Err::<ControlReading, _>(anyhow!("driver went away")) }
        })
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(err, "driver went away");
        assert_eq!(reads.get(), 1);
    }

    #[tokio::test]
    async fn a_control_that_is_not_yet_shown_is_waited_for() {
        let reads = Cell::new(0usize);
        let label = await_enabled("the approve button", Duration::from_secs(5), Duration::from_millis(1), || {
            reads.set(reads.get() + 1);
            let r = if reads.get() < 2 { reading("", false, false) } else { reading("Approve", true, true) };
            async move { Ok::<_, anyhow::Error>(r) }
        })
        .await
        .unwrap();
        assert_eq!(label, "Approve");
    }
}
