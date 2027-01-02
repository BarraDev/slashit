// SPDX-License-Identifier: MPL-2.0
//! The journeys that prove the harness itself.
//!
//! They are deliberately few. Their job is not product coverage — it is to
//! establish that a Rust test can start the real SlashIt desktop application,
//! reach its frontend and its backend, restart it, and clean up after itself.
//! Product acceptance coverage belongs in later suites built on these
//! primitives.
//!
//! One more group, below the two application journeys, proves a narrower
//! thing: that [`Provider::spawn`] actually waits for the native WebDriver to
//! be ready rather than racing it. Those use a stand-in native driver
//! (`src/bin/fake-native-driver.rs`) instead of the real application, because
//! the race under test is between `tauri-driver` and its native driver, one
//! layer below anything the application can influence.
//!
//! Run with:
//!
//! ```text
//! cargo tauri build --debug --no-bundle
//! cargo test -p slashit-acceptance --features run-acceptance
//! ```
//!
//! Linux only. The harness has no macOS or Windows runtime yet, so on any
//! other target this file compiles to nothing rather than to a suite that
//! looks portable and then fails for reasons nobody can act on.

#![cfg(target_os = "linux")]

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use slashit_acceptance::driver::{Provider, Session};
use slashit_acceptance::{ui, TestContext};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use thirtyfour::prelude::*;

/// The button that opens the project wizard, and the wizard it opens.
const ADD_PROJECT: &str = "[data-testid=\"rail-add-project\"]";
const CREATE_PROJECT_MODAL: &str = "[data-testid=\"create-project-modal\"]";
const PROJECT_RAIL: &str = "[data-testid=\"project-rail\"]";

/// Prove the application under test is the real thing: the packaged frontend
/// rendering real Leptos components, reacting to a real click, and talking to
/// a real backend — not a surviving process, a dev-server error page, or an
/// empty window.
#[tokio::test(flavor = "multi_thread")]
async fn app_boots_and_frontend_is_real() {
    let context = TestContext::new("app_boots_and_frontend_is_real").expect("harness setup");
    let outcome = boot_journey(&context).await;
    context.finish(outcome);
}

async fn boot_journey(context: &TestContext) -> Result<()> {
    let session = context.start_session("boot").await?;
    let result = boot_assertions(session.driver()).await;
    context.close_session_with(session, "boot", result).await
}

async fn boot_assertions(driver: &WebDriver) -> Result<()> {
    // The packaged frontend, not `devUrl` and not an error page.
    ui::assert_frontend_is_real(driver).await?;

    // A second real component, so the proof does not rest on the single
    // element the harness already waits for as its readiness signal.
    ui::visible(driver, PROJECT_RAIL).await?;

    // A real interaction with a consequence that could not already be true:
    // the wizard is absent, the click creates it, and it is visible.
    ui::assert_absent(driver, CREATE_PROJECT_MODAL).await?;
    ui::visible(driver, ADD_PROJECT)
        .await?
        .click()
        .await
        .context("clicking the add-project button failed")?;
    ui::visible(driver, CREATE_PROJECT_MODAL)
        .await
        .context("clicking the add-project button did not open the project wizard")?;

    // A real backend round trip, while that rendered UI is alive. An empty
    // list is the correct answer for a fresh state root and is therefore also
    // the isolation proof: the developer's real projects are not visible here.
    let projects = ui::invoke(driver, "list_projects", json!({})).await?;
    let projects = projects
        .as_array()
        .with_context(|| format!("list_projects should return an array, got {projects}"))?;
    if !projects.is_empty() {
        bail!(
            "a fresh state root should contain no projects, found {} — state isolation is leaking",
            projects.len()
        );
    }

    Ok(())
}

// --- negative controls for the failure records ------------------------------
//
// Each provokes one kind of failure in the real application and reads what the
// harness kept, so a capture that silently records nothing fails here rather
// than on the day it is needed.

/// Text typed and stored during the controls that no publishable record may hold.
const PRIVATE: &str = "PrivateControlText";

fn records(context: &TestContext, suffix: &str) -> Result<Value> {
    let found = std::fs::read_dir(context.artifacts_dir())?
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
        .with_context(|| format!("no record ending in {suffix} was written"))?;
    let text = std::fs::read_to_string(found.path())?;
    if text.contains(PRIVATE) {
        bail!("{suffix} copied private text");
    }
    Ok(serde_json::from_str(&text)?)
}

fn expect(record: &Value, what: &str, holds: bool) -> Result<()> {
    if !holds {
        bail!("the failure record does not show {what}: {record}");
    }
    Ok(())
}

fn all_alive(record: &Value) -> bool {
    record["processes"].as_array().is_some_and(|all| {
        all.iter().any(|p| p["role"] == "renderer")
            && all.iter().all(|p| p["state"] != "gone" && p["state"] != "zombie")
    })
}

fn has_stage(record: &Value, action: &str, target: &str, ok: bool) -> bool {
    record["stages"]["timeline"].as_array().is_some_and(|stages| {
        stages
            .iter()
            .any(|s| s["action"] == action && s["target"] == target && s["ok"] == ok)
    })
}

fn has_word(record: &Value, word: &str) -> bool {
    record["error_words"]
        .as_array()
        .is_some_and(|words| words.iter().any(|w| w == word))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_element_is_recorded_apart_from_session_loss() {
    let context = TestContext::new("control_stale_element").expect("harness setup");
    let outcome = async {
        let session = context.start_session("stale").await?;
        let driver = session.driver();
        ui::invoke(driver, "create_project", json!({
            "name": PRIVATE, "repositoryId": Value::Null, "agentType": "claude_code"
        }))
        .await?;
        let button = ui::visible(driver, ADD_PROJECT).await?;
        driver
            .execute("document.querySelector(arguments[0]).remove(); return true;", vec![json!(ADD_PROJECT)])
            .await?;
        let provoked: Result<()> = button.click().await.map_err(Into::into);
        if provoked.is_ok() {
            bail!("clicking a removed element succeeded");
        }
        context.close_session(session, "stale", &provoked).await?;

        let record = records(&context, "-failure-diagnostics.json")?;
        expect(&record, "a stale element", has_word(&record, "stale_element"))?;
        expect(&record, "no lost session", !has_word(&record, "session_lost"))?;
        expect(&record, "an answering session", record["session_answer"]["answering"] == true)?;
        expect(&record, "live processes", all_alive(&record))?;
        expect(&record, "a mounted page", record["page"]["mounted"]["root"] == true)?;
        let called = record["page"]["probe"]["calls"].as_array().is_some_and(|calls| {
            calls.iter().any(|c| c["command"] == "create_project" && c["ok"] == true)
        });
        expect(&record, "the finished backend call", called)
    }
    .await;
    context.finish(outcome);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ineffective_click_records_what_the_pointer_hit() {
    let context = TestContext::new("control_ineffective_click").expect("harness setup");
    let outcome = async {
        let session = context.start_session("overlay").await?;
        let driver = session.driver();
        let button = ui::visible(driver, ADD_PROJECT).await?;
        driver
            .execute(
                "const cover = document.createElement('div'); \
                 cover.dataset.testid = 'control-overlay'; \
                 cover.style.cssText = 'position:fixed;inset:0;z-index:2147483647'; \
                 document.body.appendChild(cover); return true;",
                vec![],
            )
            .await?;
        driver
            .action_chain()
            .move_to_element_center(&button)
            .click()
            .perform()
            .await?;
        if ui::click(&button, ADD_PROJECT).await.is_ok() {
            bail!("a direct click on a covered button succeeded");
        }
        // Checked on its own: a modal that did open must fail this control, not
        // pass as the failure it provokes.
        ui::assert_absent(driver, CREATE_PROJECT_MODAL)
            .await
            .context("the covered button still opened the wizard")?;
        let provoked: Result<()> = Err(anyhow::anyhow!(
            "clicking the add-project button did not open the wizard"
        ));
        context.close_session(session, "overlay", &provoked).await?;

        let record = records(&context, "-failure-diagnostics.json")?;
        let clicked_cover = record["page"]["probe"]["events"].as_array().is_some_and(|events| {
            events.iter().any(|e| e["type"] == "click" && e["hit"] == "control-overlay")
        });
        expect(&record, "a click that landed on the overlay", clicked_cover)?;
        let failed_click = has_stage(&record, "click", "rail-add-project", false);
        expect(&record, "the failed direct click", failed_click)?;
        expect(&record, "the overlay", record["page"]["overlays"][0] == "control-overlay")?;
        expect(&record, "an answering session", record["session_answer"]["answering"] == true)
    }
    .await;
    context.finish(outcome);
}

/// The session is dropped rather than closed, as a journey's `?` drops it.
/// Waits for the harness to be tracing `pid`, which is when it can say how the
/// process ended.
async fn await_traced(pid: i32) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        if status
            .lines()
            .any(|line| line.starts_with("TracerPid:") && !line.ends_with("\t0"))
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("the web process {pid} is not traced");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_renderer_is_recorded_when_the_session_is_dropped() {
    let context = TestContext::new("control_renderer_loss").expect("harness setup");
    let outcome = async {
        let session = context.start_session("renderer").await?;
        let renderer = session
            .processes()
            .into_iter()
            .find(|p| p.role == "renderer")
            .context("the session has no renderer process")?;
        await_traced(renderer.pid).await?;
        // SAFETY: the pid was just read from this session's own process group.
        if unsafe { libc::kill(renderer.pid, libc::SIGKILL) } != 0 {
            bail!("could not kill the session's renderer");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while session.processes().iter().any(|p| p.pid == renderer.pid && p.state != 'Z') {
            if Instant::now() >= deadline {
                bail!("the killed renderer is still running");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(session);

        let record = records(&context, "-failure-diagnostics.json")?;
        let lost = record["processes"].as_array().is_some_and(|all| {
            all.iter().any(|p| {
                p["pid"] == renderer.pid && (p["state"] == "gone" || p["state"] == "zombie")
            })
        });
        expect(&record, "the lost renderer", lost)?;
        let killed = record["web_process_deaths"].as_array().is_some_and(|all| {
            all.iter()
                .any(|d| d["pid"] == renderer.pid && d["end"]["signal"] == "SIGKILL")
        });
        expect(&record, "the signal that killed it", killed)?;
        let others_live = record["processes"].as_array().is_some_and(|all| {
            all.iter().any(|p| p["role"] == "application" && p["state"] == "alive")
        });
        expect(&record, "a live application", others_live)?;
        expect(
            &record,
            "what the session answered",
            record["session_answer"]["answering"].is_boolean(),
        )?;
        expect(
            &record,
            "the termination reason",
            record["renderer_terminations"][0]["reason"] == "crashed",
        )?;
        let unknown = |name: &str| {
            record["unknowns"]
                .as_array()
                .is_some_and(|all| all.iter().any(|u| u == name))
        };
        expect(
            &record,
            "unreadable page state as unknown",
            !record["page"].is_null() || unknown("page_state"),
        )?;
        expect(&record, "a reason that is not also unknown", !unknown("renderer_termination_reason"))
    }
    .await;
    context.finish(outcome);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_click_before_a_reload_is_still_recorded() {
    let context = TestContext::new("control_reload").expect("harness setup");
    let outcome = async {
        let session = context.start_session("reload").await?;
        let driver = session.driver();
        let button = ui::visible(driver, ADD_PROJECT).await?;
        ui::click(&button, ADD_PROJECT).await?;
        ui::visible(driver, CREATE_PROJECT_MODAL).await?;
        // The stored page now differs from the rendered one until the reload.
        driver
            .execute("localStorage.setItem('slashit_current_page', 'settings');", vec![])
            .await?;
        ui::refresh(driver).await?;
        ui::visible(driver, ADD_PROJECT).await?;
        let provoked: Result<()> = Err(anyhow::anyhow!("the choice was not kept"));
        context.close_session(session, "reload", &provoked).await?;

        let record = records(&context, "-failure-diagnostics.json")?;
        let kept = record["page"]["earlier_pages"][0]["events"]
            .as_array()
            .is_some_and(|events| {
                events.iter().any(|e| e["type"] == "click" && e["target"] == "rail-add-project")
            });
        expect(&record, "the click made before the reload", kept)?;
        expect(
            &record,
            "the page rendered before the reload",
            record["page"]["earlier_pages"][0]["route"] == "dashboard",
        )?;
        expect(
            &record,
            "the page rendered after the reload",
            record["page"]["route"] == "settings",
        )?;
        expect(&record, "the reload", has_stage(&record, "refresh", "window", true))
    }
    .await;
    context.finish(outcome);
}

/// Start a session and kill its WebDriver provider, so that closing it fails.
async fn session_that_cannot_close(context: &TestContext, label: &str) -> Result<Session> {
    let session = context.start_session(label).await?;
    let provider = session
        .processes()
        .into_iter()
        .find(|p| p.role == "provider")
        .context("the session has no provider process")?;
    // SAFETY: the pid was just read from this session's own process group.
    if unsafe { libc::kill(provider.pid, libc::SIGKILL) } != 0 {
        bail!("could not kill the session's provider");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while session.processes().iter().any(|p| p.pid == provider.pid && p.state != 'Z') {
        if Instant::now() >= deadline {
            bail!("the killed provider is still running");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(session)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_teardown_after_a_failed_journey_is_returned() {
    const JOURNEY: &str = "the journey failed first";
    const TEARDOWN: &str = "closing the WebDriver session failed";
    let context = TestContext::new("control_failed_teardown").expect("harness setup");
    let outcome = async {
        let session = session_that_cannot_close(&context, "strict").await?;
        let provoked: Result<()> = Err(anyhow::anyhow!(JOURNEY));
        let Err(teardown) = context.close_session(session, "strict", &provoked).await else {
            bail!("close_session hid the failed teardown behind the journey's failure");
        };
        if !format!("{teardown:#}").contains(TEARDOWN) {
            bail!("close_session returned another error than the teardown's: {teardown:#}");
        }

        let session = session_that_cannot_close(&context, "primary").await?;
        let Err(primary) = context.close_session_with(session, "primary", provoked).await else {
            bail!("closing the session lost the journey's failure");
        };
        if primary.to_string() != JOURNEY {
            bail!("the failed teardown replaced the journey's failure: {primary:#}");
        }
        Ok(())
    }
    .await;
    context.finish(outcome);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_assertion_keeps_its_error_and_a_healthy_session() {
    let context = TestContext::new("control_assertion").expect("harness setup");
    let outcome = async {
        let session = context.start_session("assertion").await?;
        ui::visible(session.driver(), PROJECT_RAIL).await?;
        let provoked: Result<()> = Err(anyhow::anyhow!("expected 1 project, found 0: {PRIVATE}"));
        let provoked = context.close_session_with(session, "assertion", provoked).await;
        let Err(error) = provoked else {
            bail!("closing the session lost the failure");
        };
        context.write_failure_summary(Some(&format!("{error:?}")));

        let record = records(&context, "-failure-diagnostics.json")?;
        expect(&record, "an answering session", record["session_answer"]["answering"] == true)?;
        expect(&record, "live processes", all_alive(&record))?;
        let summary = records(&context, "failure-summary.json")?;
        expect(&summary, "an assertion", summary["failure_class"] == "assertion_or_product")?;
        expect(
            &summary,
            "the last successful stage",
            summary["stages"]["last_successful"]["target"] == "project-rail",
        )?;
        let original = std::fs::read_to_string(context.artifacts_dir().join("failure-error.txt"))?;
        expect(&summary, "the original error", original.contains(PRIVATE))
    }
    .await;
    context.finish(outcome);
}

/// Prove state written by one application process is still there for the
/// next one: a full restart, not a page reload and not a re-read of a value
/// that never left memory.
#[tokio::test(flavor = "multi_thread")]
async fn state_survives_restart() {
    let context = TestContext::new("state_survives_restart").expect("harness setup");
    let outcome = restart_journey(&context).await;
    context.finish(outcome);
}

/// The smallest domain object SlashIt persists on its own: a project needs
/// only a name, is written straight into `config.toml`, is reloaded at
/// startup, and renders in the rail with an identifying `data-testid`.
struct CreatedProject {
    id: String,
    name: String,
}

async fn restart_journey(context: &TestContext) -> Result<()> {
    // Process A: create the state.
    let session = context.start_session("before-restart").await?;
    let created = create_project(session.driver()).await;
    let created = context
        .close_session_with(session, "before-restart", created)
        .await?;

    // Corroborate against the file the application actually wrote, so a
    // restart that somehow served the value from elsewhere would still fail.
    let config_file = context.state().config_file();
    let config = std::fs::read_to_string(&config_file).with_context(|| {
        format!(
            "the application wrote no config at {} — nothing could have been persisted",
            config_file.display()
        )
    })?;
    if !config.contains(&created.id) || !config.contains(&created.name) {
        bail!(
            "{} does not contain the created project ({} / {})",
            config_file.display(),
            created.id,
            created.name
        );
    }

    // Process B: a brand new application process and a brand new WebDriver
    // session, pointed at the same state root.
    let session = context.start_session("after-restart").await?;
    let verified = verify_persisted(session.driver(), &created).await;
    context
        .close_session_with(session, "after-restart", verified)
        .await
}

async fn create_project(driver: &WebDriver) -> Result<CreatedProject> {
    ui::assert_frontend_is_real(driver).await?;

    // Unique per run, so a leaked state root could never make this pass.
    let name = format!(
        "Acceptance {}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    );

    // The same command, with the same argument shape, that
    // `src/services/project_service.rs` sends when the wizard is submitted.
    let project = ui::invoke(
        driver,
        "create_project",
        json!({ "name": name, "repositoryId": Value::Null, "agentType": "claude_code" }),
    )
    .await?;

    let id = project
        .get("id")
        .and_then(Value::as_str)
        .with_context(|| format!("create_project returned no id: {project}"))?
        .to_string();

    // Present before the restart, so the restart is what is under test rather
    // than creation itself.
    let listed = ui::invoke(driver, "list_projects", json!({})).await?;
    if !mentions_project(&listed, &id) {
        bail!("the project was created but list_projects does not return it: {listed}");
    }

    Ok(CreatedProject { id, name })
}

async fn verify_persisted(driver: &WebDriver, created: &CreatedProject) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;

    // The strongest available evidence: the rail renders one button per
    // project, keyed by id, from a list the freshly started frontend fetched
    // from a freshly started backend that read it off disk. Nothing in this
    // process saw the value before.
    let selector = format!("[data-testid=\"rail-project-{}\"]", created.id);
    let button = ui::visible(driver, &selector).await.with_context(|| {
        format!(
            "the restarted application does not render the project created before the restart \
             ({})",
            created.id
        )
    })?;

    // The rail puts the project name in the button's title, so this confirms
    // the same object came back rather than merely some project.
    let title = button
        .attr("title")
        .await
        .context("could not read the rail button's title")?
        .unwrap_or_default();
    if title != created.name {
        bail!(
            "the restored project has the wrong name: expected {:?}, found {:?}",
            created.name,
            title
        );
    }

    // And the backend agrees, with exactly the one project this test made.
    let listed = ui::invoke(driver, "list_projects", json!({})).await?;
    let projects = listed
        .as_array()
        .with_context(|| format!("list_projects should return an array, got {listed}"))?;
    if projects.len() != 1 {
        bail!(
            "expected exactly the one persisted project after restart, found {}",
            projects.len()
        );
    }
    if !mentions_project(&listed, &created.id) {
        bail!("list_projects after restart does not contain {}", created.id);
    }

    Ok(())
}

fn mentions_project(listed: &Value, id: &str) -> bool {
    listed
        .as_array()
        .is_some_and(|projects| {
            projects
                .iter()
                .any(|project| project.get("id").and_then(Value::as_str) == Some(id))
        })
}

// Below here: the native-driver readiness regression.
//
// A hosted run of PR #93 hit this for real once: `tauri-driver`'s own port
// was open, `New Session` was sent, and `WebKitWebDriver` had not started
// listening yet, so `tauri-driver`'s forward was refused. These tests use
// `fake-native-driver` (`src/bin/fake-native-driver.rs`) — a stand-in that
// can be told to delay listening, or to answer `POST /session` with a real
// error — through the same `--native-driver` override the harness already
// gives `tauri-driver` (`Provider::spawn`). Nothing here touches the real
// application.

/// Where this test's provider log goes. A directory under the system temp
/// root, named for the test and unique enough that two runs of the whole
/// suite never collide, kept only on failure.
fn scratch_log(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "slashit-acc-driver-startup-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir).expect("create a scratch directory for the provider log");
    dir.join("provider.log")
}

/// Capabilities `fake-native-driver` accepts. It never launches anything —
/// `application` only needs the shape `tauri-driver`'s capability rewrite
/// expects, never a real, existing path.
fn fake_capabilities() -> Capabilities {
    let mut capabilities = Capabilities::new();
    capabilities
        .set(
            "tauri:options",
            json!({ "application": "/nonexistent/fake-app", "args": [] }),
        )
        .expect("set tauri:options");
    capabilities
}

/// A native driver that starts late must still be waited for.
///
/// RED against the code before this test was added: `Provider::spawn` waited
/// only for `tauri-driver`'s own client port, so it returned as soon as that
/// was open — while `fake-native-driver` was still three seconds from
/// listening — and the `New Session` call that followed hit exactly the
/// connection-refused forward the hosted run did.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_driver_that_starts_late_is_still_waited_for() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-native-driver"));
    let log_path = scratch_log("starts-late");
    let deadline = Instant::now() + Duration::from_secs(20);

    let mut provider = Provider::spawn(Some(&fake), &log_path, deadline, |command| {
        command.env("FAKE_NATIVE_DRIVER_DELAY_MS", "3000");
        Ok(())
    })
    .await
    .expect("a native driver that starts 3s late must still be waited for, not raced");

    let driver = provider
        .create_session(
            fake_capabilities(),
            deadline.saturating_duration_since(Instant::now()),
        )
        .await
        .expect("session creation must succeed once the native driver becomes ready");

    let _ = driver.quit().await;
    provider
        .shutdown()
        .expect("the provider tree must tear down cleanly");
    let _ = std::fs::remove_dir_all(log_path.parent().expect("log has a parent directory"));
}

/// The corrected half of the readiness contract: a native driver that is
/// listening and answering 2xx, but has not yet reported `ready:true`, must
/// still be waited for -- not raced the moment its first response arrives.
///
/// RED against the code before this fix: `wait_until_http_ready` treated any
/// 2xx as readiness, so it returned on the very first `ready:false` poll, and
/// `New Session` followed immediately -- before `fake-native-driver` ever
/// reported itself actually ready. Against that code, the assertions below
/// fail: no `ready=true` line ever appears in the log, because the harness
/// stops polling after its first (still-`ready:false`) response.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_driver_reporting_not_ready_is_waited_for_rather_than_raced() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-native-driver"));
    let log_path = scratch_log("not-ready-polls");
    let deadline = Instant::now() + Duration::from_secs(20);

    let mut provider = Provider::spawn(Some(&fake), &log_path, deadline, |command| {
        // A handful of not-ready polls at the wait's 100ms poll interval:
        // enough to prove the wait actually polled more than once, small
        // enough to keep the test fast.
        command.env("FAKE_NATIVE_DRIVER_NOT_READY_POLLS", "5");
        Ok(())
    })
    .await
    .expect("a native driver that reports ready:false at first must still be waited for");

    let driver = provider
        .create_session(
            fake_capabilities(),
            deadline.saturating_duration_since(Instant::now()),
        )
        .await
        .expect("session creation must succeed once the native driver reports ready:true");

    let _ = driver.quit().await;
    provider
        .shutdown()
        .expect("the provider tree must tear down cleanly");

    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log.matches("ready=false").count() >= 1,
        "the wait must have observed at least one not-ready poll: log was:\n{log}"
    );
    assert!(
        log.contains("ready=true"),
        "the wait must have observed an explicit ready=true poll before creating a session: log was:\n{log}"
    );
    let ready_true_pos = log.find("ready=true").expect("checked above");
    let session_pos = log
        .find("POST /session")
        .unwrap_or_else(|| panic!("a session must have been created: log was:\n{log}"));
    assert!(
        ready_true_pos < session_pos,
        "New Session must not be sent until the native driver reports ready=true: log was:\n{log}"
    );
    assert_eq!(
        log.matches("POST /session").count(),
        1,
        "session creation must be attempted exactly once: log was:\n{log}"
    );

    let _ = std::fs::remove_dir_all(log_path.parent().expect("log has a parent directory"));
}

/// A native driver that never starts must still fail inside its own bound,
/// not hang, and not be retried against SESSION_TIMEOUT's full length.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_driver_that_never_starts_fails_within_the_deadline() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-native-driver"));
    let log_path = scratch_log("never-starts");
    let budget = Duration::from_secs(3);
    let deadline = Instant::now() + budget;

    let started = Instant::now();
    let result = Provider::spawn(Some(&fake), &log_path, deadline, |command| {
        // Comfortably longer than any deadline this test uses.
        command.env("FAKE_NATIVE_DRIVER_DELAY_MS", "600000");
        Ok(())
    })
    .await;
    let elapsed = started.elapsed();

    let error = result.expect_err("a native driver that never listens must not wait forever");
    assert!(
        elapsed < budget + Duration::from_secs(2),
        "the deadline ({budget:?}) was not honoured: spawn took {elapsed:?}"
    );
    let message = format!("{error:#}");
    assert!(
        message.contains("native"),
        "the failure should name the native driver, not just time out silently: {message}"
    );
    let _ = std::fs::remove_dir_all(log_path.parent().expect("log has a parent directory"));
}

/// A native driver that accepts the `GET /status` connection and then
/// withholds the response must not be able to stall a single attempt past
/// the provider's own deadline.
///
/// RED against the code before the per-attempt timeout was added:
/// `http_get_webdriver_ready` had no I/O timeout of its own, so the read
/// against a peer that accepted the connection and then wrote nothing back
/// blocked forever, and the deadline check between attempts was never
/// reached. The outer `tokio::time::timeout` below exists only to bound that
/// regression itself -- it is not the mechanism under test.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_driver_that_stalls_its_status_response_fails_within_the_deadline() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-native-driver"));
    let log_path = scratch_log("stalls-status");
    // Short and test-only: long enough for tauri-driver's own port to come
    // up, short enough to keep the regression fast.
    let budget = Duration::from_secs(2);
    let deadline = Instant::now() + budget;

    let started = Instant::now();
    let result = tokio::time::timeout(budget + Duration::from_secs(10), async {
        Provider::spawn(Some(&fake), &log_path, deadline, |command| {
            // Comfortably longer than `budget`, so a single stalled attempt
            // that ignored the deadline would still be "in flight" long
            // after the outer watchdog below gives up.
            command.env("FAKE_NATIVE_DRIVER_STALL_STATUS_MS", "60000");
            Ok(())
        })
        .await
    })
    .await
    .expect("the provider must fail on its own deadline, not rely on an outer watchdog");
    let elapsed = started.elapsed();

    let error = result.expect_err("a native driver that never answers /status must not be ready");
    assert!(
        elapsed < budget + Duration::from_secs(2),
        "a stalled status attempt must not outlive the provider's own deadline ({budget:?}): took {elapsed:?}"
    );
    let message = format!("{error:#}");
    assert!(
        message.contains("native") && message.contains("status"),
        "the failure should name the native driver's status readiness: {message}"
    );

    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        !log.contains("POST /session"),
        "no session must be attempted against a native driver that never reported ready: log was:\n{log}"
    );

    let _ = std::fs::remove_dir_all(log_path.parent().expect("log has a parent directory"));
}

/// A real WebDriver protocol error from `POST /session` must fail promptly
/// and must not be retried by anything this crate added: this is a readiness
/// wait, not a session-creation retry, and the two must not be confused.
///
/// `fake-native-driver` answers with HTTP 400 rather than 500 so this stays
/// true to that scope: `thirtyfour`'s own `start_session` retries a bare 500
/// once, on the theory that some WebDriver servers report a real, momentary
/// startup failure that way (`session/create.rs`). This test is not a claim
/// about that; it is a claim that nothing *this crate* added retries a
/// genuine 4xx protocol error.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_session_creation_error_is_not_retried() {
    let fake = PathBuf::from(env!("CARGO_BIN_EXE_fake-native-driver"));
    let log_path = scratch_log("session-rejected");
    // Generous: proves the failure is fast on its own merits, not merely
    // faster than some arbitrary short budget.
    let deadline = Instant::now() + Duration::from_secs(30);

    let mut provider = Provider::spawn(Some(&fake), &log_path, deadline, |command| {
        command.env("FAKE_NATIVE_DRIVER_REJECT_SESSION", "1");
        Ok(())
    })
    .await
    .expect("a native driver with no artificial delay must be ready almost immediately");

    let started = Instant::now();
    let result = provider
        .create_session(
            fake_capabilities(),
            deadline.saturating_duration_since(Instant::now()),
        )
        .await;
    let elapsed = started.elapsed();

    result.expect_err("fake-native-driver was told to reject every session");
    assert!(
        elapsed < Duration::from_secs(5),
        "a real protocol error must fail promptly, not after a retry/backoff loop: took {elapsed:?}"
    );

    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    let session_attempts = log.matches("POST /session").count();
    assert_eq!(
        session_attempts, 1,
        "session creation must be attempted exactly once, never retried: log was:\n{log}"
    );

    provider
        .shutdown()
        .expect("the provider tree must tear down cleanly even after a rejected session");
    let _ = std::fs::remove_dir_all(log_path.parent().expect("log has a parent directory"));
}
