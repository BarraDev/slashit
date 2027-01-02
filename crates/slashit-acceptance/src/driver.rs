// SPDX-License-Identifier: MPL-2.0
//! The Linux WebDriver provider and one live application session.
//!
//! The chain is `thirtyfour -> tauri-driver -> WebKitWebDriver -> SlashIt`.
//! Only the first hop is ours: `tauri-driver` starts the native driver, which
//! starts the application, so the harness owns exactly one process — and,
//! through its process group, everything below it.
//!
//! Readiness is never a sleep. Each stage waits on the condition that stage
//! actually establishes: the provider accepting connections, the native
//! driver reporting itself ready, the W3C session existing, and the Leptos
//! root having mounted.
//!
//! The second of those exists because `tauri-driver` does not wait for its
//! own point: it spawns `WebKitWebDriver` and immediately starts forwarding
//! requests to it (`crates/tauri-driver/src/main.rs` upstream, both in the
//! pinned `^2` line and at `2.1.0`, unchanged in that respect since `2.0.0`).
//! A request that arrives before the native driver is listening gets
//! forwarded into a refused connection, which `tauri-driver` turns into a
//! broken connection back to us -- this is exactly the failure a hosted run
//! hit once, session creation itself, before this wait existed. Waiting on
//! [`ports::wait_until_webdriver_ready`] against `WebKitWebDriver`'s own
//! `/status` -- specifically its `value.ready` field, not merely an HTTP 2xx
//! -- turns that race into an ordinary, bounded wait.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::os::unix::process::ExitStatusExt;
use thirtyfour::prelude::*;

use crate::context::Environment;
use crate::developer_tools;
use crate::diagnostics;
use crate::failure_record;
use crate::ports::{self, ReservedPort};
use crate::process::{self, OwnedProcess, ProcessHistory, ProcessInfo};
use crate::state::StateRoot;
use crate::web_process::{Capture, Deaths};
use crate::{DEV_URL_PREFIX, ROOT_ELEMENT};

// The three constants below are not independent per-stage caps: they only
// name how much each stage would get in the ordinary case where the ones
// before it were fast. [`Session::create`] adds them into one deadline,
// computed once, and every stage gets whatever of it the earlier stages
// left -- so the worst case this crate will ever wait for a session, in any
// order of slowness, is bounded by their sum (150s today), never by one of
// them multiplied by a retry count. A slow first stage can leave a later one
// far less than its own constant would suggest; that is intentional, not a
// bug to fix by giving a stage its own fresh timer.

/// How long `tauri-driver` gets to bind its client port, in the ordinary
/// case.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `WebKitWebDriver` gets to report itself ready over `/status`,
/// once `tauri-driver`'s own client port is already open, in the ordinary
/// case.
const NATIVE_DRIVER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the actual W3C `New Session` call gets, once the native driver
/// is ready, in the ordinary case.
const SESSION_TIMEOUT: Duration = Duration::from_secs(90);
/// How long the Leptos application gets to mount its root element.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a capture waits for the application to log a renderer loss.
const RENDERER_EVENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a running session is sampled for new renderers.
const SAMPLE: Duration = Duration::from_millis(500);
/// Polling interval for element readiness.
const POLL: Duration = Duration::from_millis(200);

fn lock(history: &Mutex<ProcessHistory>) -> MutexGuard<'_, ProcessHistory> {
    history.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Note what `read` finds every [`SAMPLE`], until aborted. The history is locked
/// across the reading, so an older reading is never noted after a newer one.
fn sample(
    history: Arc<Mutex<ProcessHistory>>,
    pgid: i32,
    read: fn(i32) -> Vec<ProcessInfo>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SAMPLE).await;
            let mut history = lock(&history);
            history.observe(&read(pgid), failure_record::now_ms());
        }
    })
}

/// What became of the session's processes, judged from a reading taken now.
fn reading(history: &Mutex<ProcessHistory>, read: impl Fn() -> Vec<ProcessInfo>) -> Value {
    let mut history = lock(history);
    let now = read();
    history.observe(&now, failure_record::now_ms());
    history.liveness(&now)
}

/// Process liveness on both sides of `slow`: as it was before, as it was after,
/// and the entries that differ.
struct Around {
    before: Value,
    after: Value,
    changes: Vec<Value>,
}

async fn around<T>(
    history: &Mutex<ProcessHistory>,
    read: impl Fn() -> Vec<ProcessInfo>,
    slow: impl Future<Output = T>,
) -> (Around, T) {
    let before = reading(history, &read);
    let output = slow.await;
    let after = reading(history, &read);
    let known = before.as_array().map(Vec::as_slice).unwrap_or_default();
    let changes = after
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| !known.contains(entry))
        .cloned()
        .collect();
    let around = Around {
        before,
        after,
        changes,
    };
    (around, output)
}

fn any_process(liveness: &Value, matches: impl Fn(&Value) -> bool) -> bool {
    liveness.as_array().is_some_and(|all| all.iter().any(matches))
}

fn renderer_was_lost(liveness: &Value) -> bool {
    any_process(liveness, |p| {
        p["role"] == "renderer" && (p["state"] == "gone" || p["state"] == "zombie")
    })
}

/// How the session's web processes ended. Reading a core dump blocks.
async fn deaths(capture: Option<Arc<Capture>>, dir: &Path, prefix: &str) -> Deaths {
    let (dir, prefix) = (dir.to_path_buf(), prefix.to_string());
    let read = tokio::task::spawn_blocking(move || {
        capture.map(|capture| capture.deaths(&dir, &prefix))
    })
    .await;
    match read {
        Ok(Some(deaths)) => deaths,
        other => Deaths {
            records: Vec::new(),
            summary: match other {
                Err(error) => format!("\n  web process capture failed: {error}"),
                _ => String::new(),
            },
            pids: HashSet::new(),
        },
    }
}

/// Whether a process is gone and nothing observed how it ended.
fn unexplained_exit(liveness: &Value, deaths: &Deaths) -> bool {
    any_process(liveness, |p| {
        p["state"] == "gone"
            && !p["pid"]
                .as_i64()
                .and_then(|pid| i32::try_from(pid).ok())
                .is_some_and(|pid| deaths.pids.contains(&pid))
    })
}

/// The renderer losses the application logged since the `seen` lines. It asks
/// its backend for counts before writing one, so a known loss is waited for.
async fn renderer_terminations(log: &Path, seen: &HashSet<String>, expected: bool) -> Vec<Value> {
    let deadline = Instant::now() + RENDERER_EVENT_TIMEOUT;
    loop {
        let text = failure_record::renderer_log(log);
        let found = failure_record::renderer_terminations(&text, seen);
        if !found.is_empty() || !expected || Instant::now() >= deadline {
            return found;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// One running application plus the WebDriver session driving it.
///
/// A session dropped without [`Session::shutdown`] belongs to a journey that
/// returned early, so dropping it captures the failure evidence first.
pub struct Session {
    /// `None` only once [`Session::shutdown`] has taken them. The driver is
    /// declared first so it is dropped first.
    driver: Option<WebDriver>,
    provider: Option<Provider>,
    log_path: PathBuf,
    config_home: PathBuf,
    /// The session's processes since the application mounted.
    history: Arc<Mutex<ProcessHistory>>,
    /// Looks for renderers that start later, while the session runs.
    sampler: Option<tokio::task::JoinHandle<()>>,
    /// Where the application logs a renderer loss, and the lines the log
    /// already held when this session started.
    renderer_log: PathBuf,
    renderer_events_seen: HashSet<String>,
    captured: bool,
    /// Traces the web processes, to say how one died.
    web_processes: Option<Arc<Capture>>,
}

impl Session {
    /// Start the provider, launch the application against `state`, and return
    /// only once the frontend has mounted.
    ///
    /// A failed start is diagnosed while the provider and driver it got
    /// through are still alive; see [`fail_start`].
    pub async fn start(
        env: &Environment,
        state: &StateRoot,
        log_path: PathBuf,
        child_env: &[(OsString, OsString)],
    ) -> Result<Self> {
        let mut trace = StartTrace::new();
        let renderer_log = state.data_home().join("slashit-app/logs/renderer.jsonl");
        let renderer_events_seen: HashSet<String> = failure_record::renderer_log(&renderer_log)
            .lines()
            .map(str::to_string)
            .collect();
        trace.config_home = state.config_home();
        trace.renderer_log = renderer_log.clone();
        trace.renderer_events_seen = renderer_events_seen.clone();
        match Self::start_traced(env, state, &log_path, child_env, &mut trace).await {
            Ok(()) => {
                let mut session = trace.into_session(log_path);
                session.watch_processes();
                session.renderer_log = renderer_log;
                session.renderer_events_seen = renderer_events_seen;
                failure_record::ensure_probe(session.driver()).await;
                failure_record::stage("session_start", "application_mounted", true);
                Ok(session)
            }
            Err(error) => Err(fail_start(trace, &log_path, env.app_binary(), error).await),
        }
    }

    async fn start_traced(
        env: &Environment,
        state: &StateRoot,
        log_path: &Path,
        child_env: &[(OsString, OsString)],
        trace: &mut StartTrace,
    ) -> Result<()> {
        // One deadline for the whole "get a session" step, shared across the
        // three waits inside it. See the constants above for why: without a
        // shared deadline, a retry or an extra wait multiplies the total
        // instead of bounding it.
        let deadline = Instant::now() + PROVIDER_TIMEOUT + NATIVE_DRIVER_TIMEOUT + SESSION_TIMEOUT;

        // The application's agent runs start with a cleared environment, so
        // the fake agent's controls are published into its entry instead of
        // being inherited. See `fake_agent::publish_controls`.
        crate::fake_agent::publish_controls(child_env)?;

        let provider = Provider::spawn(env.native_driver(), log_path, deadline, |command| {
            // The journey's own variables go on first so the state root's go
            // on last and win. Isolation is not something a test should be
            // able to switch off by asking for one more variable.
            for (key, value) in child_env {
                command.env(key, value);
            }
            // The application is spawned by the native driver, which inherits
            // this environment. Setting it here is what keeps the run off the
            // developer's real SlashIt state.
            state.apply_to(command);
            // Last, for the same reason: whatever PATH the journey asked for,
            // the application must not find a review tool the developer
            // installed.
            let path = developer_tools::requested_path(child_env, std::env::var_os("PATH"));
            command.env(
                "PATH",
                developer_tools::isolate(&path, &state.path().join("isolated-path"))?,
            );
            Ok(())
        })
        .await?;
        trace.milestones.push("provider and native driver ready");
        let pgid = provider.process.pgid();
        trace.sampler = Some(sample(Arc::clone(&trace.history), pgid, process::group));
        trace.web_processes = Some(Arc::new(Capture::start(pgid, log_path.to_path_buf())));
        let provider = trace.provider.insert(provider);
        let driver = provider
            .create_session(
                application_capabilities(env.app_binary())?,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await?;
        trace.milestones.push("session created");
        let driver = trace.driver.insert(driver);

        Self::assert_custom_protocol_build(driver).await?;
        trace.milestones.push("embedded frontend loaded");
        Self::wait_until_mounted(driver).await?;
        trace.milestones.push("frontend mounted");
        Ok(())
    }

    /// Fail immediately if the binary under test is a development build.
    ///
    /// The two builds are indistinguishable on disk — same name, same
    /// strings — and a development build still produces a window, a session
    /// and a URL. It simply never mounts, so without this the run spends the
    /// whole mount timeout discovering nothing useful.
    ///
    /// The usual cause is mundane: `cargo build`, `cargo test` or `cargo
    /// clippy` for `slashit-ui` rebuilds `target/debug/slashit-ui` without
    /// `custom-protocol` and silently replaces the acceptance binary.
    async fn assert_custom_protocol_build(driver: &WebDriver) -> Result<()> {
        let url = driver
            .current_url()
            .await
            .context("could not read the application's URL")?
            .to_string();
        if url.starts_with(DEV_URL_PREFIX) {
            bail!(
                "the application under test is a development build: it is loading {url} \
                 instead of the embedded frontend. Rebuild it with\n    \
                 scripts/build-acceptance-app.sh\n\
                 An ordinary cargo build, test or clippy for `slashit-ui` overwrites the \
                 same path with a binary that has no frontend embedded."
            );
        }
        Ok(())
    }

    /// Wait for the Leptos root to exist.
    ///
    /// A Tauri window appears long before WASM has mounted anything, so
    /// "the process is alive" is not readiness. This is.
    ///
    /// thirtyfour's own wait retries only a missing element; any other
    /// WebDriver error ends it at once. A freshly restarted session answered
    /// its first query with a transient status 500, so the query is retried
    /// here until the same deadline. The deadline and the query are unchanged.
    async fn wait_until_mounted(driver: &WebDriver) -> Result<()> {
        let started = Instant::now();
        let mut last_error = None;
        loop {
            // Each query is cut at the mount deadline. Otherwise a query that
            // hangs would run to the client's own, much longer, request timeout.
            let remaining = MOUNT_TIMEOUT.saturating_sub(started.elapsed());
            match tokio::time::timeout(remaining, driver.query(By::Css(ROOT_ELEMENT)).nowait().exists()).await {
                Ok(Ok(true)) => return Ok(()),
                Ok(Ok(false)) => {}
                Ok(Err(error)) => last_error = Some(error.to_string()),
                Err(_) => {
                    last_error = Some("the WebDriver query did not answer before the mount deadline".into());
                    break;
                }
            }
            if started.elapsed() >= MOUNT_TIMEOUT {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        bail!(
            "the Leptos application never mounted: {ROOT_ELEMENT} did not appear within {:.1}s \
             (last error: {})",
            started.elapsed().as_secs_f64(),
            last_error.as_deref().unwrap_or("none; the element was absent")
        );
    }

    pub fn driver(&self) -> &WebDriver {
        self.driver.as_ref().expect("a session holds its driver until shutdown")
    }

    /// Take the processes running now as the session's start, and keep sampling
    /// for renderers. One that lives for less than a sample can be missed.
    fn watch_processes(&mut self) {
        let start = ProcessHistory::starting(&self.processes(), failure_record::now_ms());
        self.history = Arc::new(Mutex::new(start));
        let Some(pgid) = self.provider.as_ref().map(|p| p.process.pgid()) else {
            return;
        };
        self.sampler = Some(sample(Arc::clone(&self.history), pgid, process::renderers));
    }

    fn stop_sampling(&mut self) {
        if let Some(sampler) = self.sampler.take() {
            sampler.abort();
        }
    }

    /// The session's processes now, read from `/proc`.
    pub fn processes(&self) -> Vec<ProcessInfo> {
        match &self.provider {
            Some(provider) => process::snapshot(provider.process.pgid(), &self.config_home),
            None => Vec::new(),
        }
    }

    /// The log's name without its suffix, which names this session's files.
    fn prefix(&self) -> String {
        let name = self.log_path.file_name().unwrap_or_default().to_string_lossy();
        name.strip_suffix("-provider.log").unwrap_or(&name).to_string()
    }

    /// Record a failed journey's evidence while the application is still up:
    /// `<session>-failure-diagnostics.json` (publishable), plus the URL, title,
    /// screenshot, page source and driver answers, which stay local. Returns a
    /// summary for the log. Nothing here fails: a part that cannot be read is
    /// listed as unknown.
    pub async fn capture_failure(&mut self, label: &str, error: Option<&str>) -> String {
        self.captured = true;
        let dir = self.log_path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let prefix = self.prefix();
        let mut unknowns = Vec::new();
        let mut raw_answers = Vec::new();

        let provider_exit = self
            .provider
            .as_mut()
            .and_then(|provider| provider.process.exit_status())
            .map(|status| json!({ "code": status.code(), "signal": status.signal() }));

        // Processes are read outside WebDriver, before it, so a lost session is
        // still recorded, and again after it, since its calls can be slow.
        let driver_calls = async {
            let (mut page, mut session_answer) = (Value::Null, Value::Null);
            let mut notes = String::new();
            if let Some(driver) = self.driver.as_ref() {
                let answer = diagnostics::bounded(driver.current_url()).await;
                session_answer = match &answer {
                    Ok(_) => json!({ "answering": true }),
                    Err(e) => json!({
                        "answering": false,
                        "error_words": failure_record::error_words(e),
                        "http_status": failure_record::http_status(e),
                    }),
                };
                if let Err(e) = &answer {
                    raw_answers.push(format!("current_url: {e}"));
                }
                // A driver that does not answer at all would only cost the other
                // calls their whole time limit each.
                let silent = matches!(&answer, Err(e) if e.starts_with("no answer within"));
                if !silent {
                    match failure_record::read_page(driver).await {
                        Ok(raw) => page = failure_record::sanitize_page(&raw),
                        Err(e) => raw_answers.push(format!("page state: {e}")),
                    }
                    notes = diagnostics::capture(driver, &dir, label).await;
                }
            }
            (page, session_answer, notes)
        };
        let (liveness, (page, session_answer, notes)) =
            around(&self.history, || self.processes(), driver_calls).await;
        if page["earlier_pages"].as_array().is_none_or(Vec::is_empty) {
            unknowns.push("events_before_last_page_load");
        }
        if page.is_null() {
            unknowns.push("page_state");
        } else if page["probe"].is_null() {
            unknowns.push("events_and_backend_calls");
        }

        let deaths = deaths(self.web_processes.clone(), &dir, &prefix).await;
        if unexplained_exit(&liveness.after, &deaths) {
            unknowns.extend(["exit_status_of_gone_processes", "core_dump_and_kernel_log"]);
        }
        let renderer_lost = renderer_was_lost(&liveness.after);
        let terminations = renderer_terminations(
            &self.renderer_log,
            &self.renderer_events_seen,
            renderer_lost,
        )
        .await;
        if terminations.is_empty() && (renderer_lost || page.is_null()) {
            unknowns.push("renderer_termination_reason");
        }
        let log = std::fs::read(&self.log_path)
            .map(|bytes| String::from_utf8_lossy(tail(&bytes, START_LOG_TAIL)).into_owned());
        if log.is_err() {
            unknowns.push("driver_output");
        }

        let record = json!({
            "schema_version": 1,
            "captured_at_ms": failure_record::now_ms(),
            "session": prefix,
            "session_answer": session_answer,
            "error_words": error.map(failure_record::error_words),
            "http_status": error.and_then(failure_record::http_status),
            "stages": failure_record::stage_log(),
            "page": page,
            "processes": liveness.before,
            "processes_changed_during_capture": liveness.changes,
            "renderer_terminations": terminations,
            "web_process_deaths": deaths.records,
            "provider_exit": provider_exit,
            "driver_output_tail": log.ok().map(|log| failure_record::log_markers(&log)),
            "environment": failure_record::environment(),
            "unknowns": unknowns,
        });
        let path = failure_record::session_record_path(&dir, &prefix);
        let record_note = match failure_record::write_session_record(&path, &record) {
            Ok(()) => path.display().to_string(),
            Err(write) => format!("could not write {} ({write})", path.display()),
        };
        if !raw_answers.is_empty() {
            let raw = raw_answers.join("\n\n");
            let raw = diagnostics::head_within(&raw, diagnostics::MAX_SOURCE_BYTES);
            if let Err(write) = std::fs::write(dir.join(format!("{prefix}-driver-responses.txt")), raw) {
                eprintln!("[acceptance] could not write the driver responses: {write}");
            }
        }
        format!("{notes}\n  diagnostics: {record_note}{}", deaths.summary)
    }

    /// Where this session's provider and native-driver output went.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// End the session, terminate the provider tree, and verify both.
    ///
    /// Closing the WebDriver session is what asks the application to exit;
    /// terminating the process group is what guarantees it. Neither is
    /// trusted on its own.
    pub async fn shutdown(mut self) -> Result<()> {
        let (Some(driver), Some(provider)) = (self.driver.take(), self.provider.take()) else {
            bail!("the session was already shut down");
        };
        self.stop_sampling();

        // A session that already died takes its own error path; the process
        // group teardown below is the part that must still happen.
        let quit = driver.quit().await;

        provider.shutdown()?;

        quit.map_err(|e| anyhow!("closing the WebDriver session failed: {e}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop_sampling();
        if self.captured || self.driver.is_none() {
            return;
        }
        // The capture is asynchronous. Only a multi-threaded runtime, which the
        // journeys use, can wait for it from here.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return;
        }
        let prefix = self.prefix();
        let notes = tokio::task::block_in_place(|| {
            runtime.block_on(self.capture_failure(&prefix, None))
        });
        eprintln!("[acceptance] a session was dropped without being closed; captured:\n  {notes}");
    }
}

/// What a start got through. Holds the provider and the driver until a
/// [`Session`] takes them over, so a failed start can still ask them about the
/// failure before releasing them. Nothing here is dropped on the way out.
struct StartTrace {
    started: Instant,
    milestones: Vec<&'static str>,
    provider: Option<Provider>,
    driver: Option<WebDriver>,
    /// The processes seen while starting, so that one which died before the
    /// application mounted is still known.
    history: Arc<Mutex<ProcessHistory>>,
    sampler: Option<tokio::task::JoinHandle<()>>,
    web_processes: Option<Arc<Capture>>,
    config_home: PathBuf,
    renderer_log: PathBuf,
    renderer_events_seen: HashSet<String>,
}

impl StartTrace {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            milestones: Vec::new(),
            provider: None,
            driver: None,
            history: Arc::default(),
            sampler: None,
            web_processes: None,
            config_home: PathBuf::new(),
            renderer_log: PathBuf::new(),
            renderer_events_seen: HashSet::new(),
        }
    }

    fn stop_sampling(&mut self) {
        if let Some(sampler) = self.sampler.take() {
            sampler.abort();
        }
    }

    fn into_session(mut self, log_path: PathBuf) -> Session {
        self.stop_sampling();
        Session {
            driver: Some(self.driver.expect("a started session stores its driver")),
            provider: Some(
                self.provider
                    .expect("a started session stores its provider"),
            ),
            log_path,
            config_home: self.config_home,
            history: Arc::default(),
            sampler: None,
            renderer_log: PathBuf::new(),
            renderer_events_seen: HashSet::new(),
            captured: false,
            web_processes: self.web_processes,
        }
    }

    /// Quit the WebDriver session, then terminate the provider tree. The quit
    /// future is wrapped in a timeout, but dropping it still runs thirtyfour's
    /// session-handle drop, so this does not bound the whole release. Both
    /// steps are attempted even when the first fails.
    async fn release(&mut self) -> Result<()> {
        self.stop_sampling();
        let quit = match self.driver.take() {
            Some(driver) => diagnostics::bounded(driver.quit())
                .await
                .map_err(|e| anyhow!("closing the WebDriver session failed: {e}")),
            None => Ok(()),
        };
        let stop = match self.provider.take() {
            Some(provider) => provider.shutdown(),
            None => Ok(()),
        };
        quit.and(stop)
    }

    /// Write `<session>-start-failure.txt` (raw, local only),
    /// `<session>-failure-diagnostics.json` (publishable: processes and renderer
    /// losses) and `<session>-start-summary.json` (milestones) beside the
    /// provider log, plus a screenshot and page source when a session exists.
    /// Must run before [`StartTrace::release`]. Returns where they went.
    async fn record(&mut self, log_path: &Path, error: &str) -> String {
        let dir = log_path.parent().unwrap_or(Path::new("."));
        let stem = log_path.file_name().unwrap_or_default().to_string_lossy();
        let prefix = stem
            .strip_suffix("-provider.log")
            .unwrap_or(&stem)
            .to_string();

        // First, because what follows takes time.
        let processes = self.provider.as_ref().map(|provider| {
            let (pgid, config_home) = (provider.process.pgid(), &self.config_home);
            reading(&self.history, || process::snapshot(pgid, config_home))
        });

        let (provider_state, exit_status, status) = match self.provider.as_mut() {
            Some(provider) => {
                let exit_status = provider.process.exit_status();
                let status = ports::http_get_raw(provider.native_port, "/status").await;
                let state = if exit_status.is_some() {
                    "exited"
                } else {
                    "running"
                };
                (state, Some(exit_status), Some(status))
            }
            None => ("not started", None, None),
        };
        let provider_exit = exit_status.map(|exit| match exit {
            Some(status) => status.to_string(),
            None => "still running".to_string(),
        });
        let native_status = status.as_ref().map(|raw| match raw {
            Ok(raw) => raw.clone(),
            Err(e) => format!("unavailable ({e:#})"),
        });
        let native_ready = status
            .as_ref()
            .and_then(|raw| raw.as_ref().ok())
            .and_then(|raw| native_ready(raw));

        // `capture` reads the URL itself, so it is not asked for twice.
        let captured = match self.driver.as_ref() {
            Some(driver) => Some(diagnostics::capture(driver, dir, &prefix).await),
            None => None,
        };
        let log_tail = std::fs::read(log_path)
            .map(|bytes| String::from_utf8_lossy(tail(&bytes, START_LOG_TAIL)).into_owned())
            .unwrap_or_else(|e| format!("unreadable ({e})"));

        let report = format_start_failure(&StartFailure {
            error,
            milestones: &self.milestones,
            native_status: native_status.as_deref(),
            provider_exit: provider_exit.as_deref(),
            captured: captured.as_deref(),
            log_tail: &log_tail,
        });
        let summary = json!({
            "schema_version": 1,
            "last_milestone": self.milestones.last(),
            "milestones": self.milestones,
            "elapsed_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "error_class": diagnostics::classify_failure(error).as_str(),
            "provider_log_class": diagnostics::classify_failure(&log_tail).as_str(),
            "provider_state": provider_state,
            "provider_exit_code": exit_status.flatten().and_then(|status| status.code()),
            "native_ready": native_ready,
            "artifacts": {
                "provider_log": format!("{prefix}-provider.log"),
                "start_failure_report": format!("{prefix}-start-failure.txt"),
            },
        });

        let liveness = processes.unwrap_or_else(|| json!([]));
        let mut unknowns = vec!["page_state", "events_and_backend_calls"];
        let deaths = deaths(self.web_processes.clone(), dir, &prefix).await;
        if unexplained_exit(&liveness, &deaths) {
            unknowns.extend(["exit_status_of_gone_processes", "core_dump_and_kernel_log"]);
        }
        let terminations = renderer_terminations(
            &self.renderer_log,
            &self.renderer_events_seen,
            renderer_was_lost(&liveness),
        )
        .await;
        if terminations.is_empty() {
            unknowns.push("renderer_termination_reason");
        }
        let record = json!({
            "schema_version": 1,
            "captured_at_ms": failure_record::now_ms(),
            "session": prefix,
            "error_words": failure_record::error_words(error),
            "http_status": failure_record::http_status(error),
            "stages": failure_record::stage_log(),
            "processes": liveness,
            "renderer_terminations": terminations,
            "web_process_deaths": deaths.records,
            "provider_exit": exit_status.flatten()
                .map(|status| json!({ "code": status.code(), "signal": status.signal() })),
            "driver_output_tail": failure_record::log_markers(&log_tail),
            "environment": failure_record::environment(),
            "unknowns": unknowns,
        });
        let record_path = failure_record::session_record_path(dir, &prefix);

        let report_path = dir.join(format!("{prefix}-start-failure.txt"));
        let summary_path = dir.join(format!("{prefix}-start-summary.json"));
        let written = |path: &Path, result: std::io::Result<()>| match result {
            Ok(()) => path.display().to_string(),
            Err(e) => format!("could not write {} ({e})", path.display()),
        };
        let report_note = written(&report_path, std::fs::write(&report_path, report));
        let summary_note = written(
            &summary_path,
            std::fs::write(&summary_path, summary.to_string()),
        );
        let record_note = written(
            &record_path,
            failure_record::write_session_record(&record_path, &record),
        );
        format!(
            "{report_note}, {summary_note}, {record_note}{}",
            deaths.summary
        )
    }
}

/// Diagnose a start that failed, release what it owns, and return the original
/// error with the evidence location added. Diagnostics run first, while the
/// provider and driver are alive, and they never replace the error.
async fn fail_start(
    mut trace: StartTrace,
    log_path: &Path,
    app_binary: &Path,
    error: anyhow::Error,
) -> anyhow::Error {
    // The provider log is the only place the native driver's own complaint
    // appears, so name it in the failure.
    failure_record::stage("session_start", "application_mounted", false);
    let note = trace.record(log_path, &format!("{error:#}")).await;
    let released = trace.release().await;
    let error = error.context(format!(
        "provider log: {} (application: {}); startup diagnostics: {note}",
        log_path.display(),
        app_binary.display()
    ));
    match released {
        Ok(()) => error,
        Err(cleanup) => error.context(format!(
            "cleaning up the failed start also failed: {cleanup:#}"
        )),
    }
}

/// Whether a raw `GET /status` response reports `value.ready == true`.
/// `None` when the response is not a WebDriver status report.
fn native_ready(raw: &str) -> Option<bool> {
    let body = raw.split_once("\r\n\r\n")?.1;
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value["value"]["ready"].as_bool()
}

/// How much of the provider log a start-failure report repeats.
const START_LOG_TAIL: usize = 16 * 1024;

fn tail(bytes: &[u8], limit: usize) -> &[u8] {
    &bytes[bytes.len().saturating_sub(limit)..]
}

struct StartFailure<'a> {
    error: &'a str,
    milestones: &'a [&'static str],
    native_status: Option<&'a str>,
    provider_exit: Option<&'a str>,
    captured: Option<&'a str>,
    log_tail: &'a str,
}

fn format_start_failure(f: &StartFailure) -> String {
    let absent = "not reached";
    let milestones = if f.milestones.is_empty() {
        "none".to_string()
    } else {
        f.milestones.join(" -> ")
    };
    format!(
        "error: {}\nmilestones reached: {milestones}\ntauri-driver exit: {}\n\
         native driver GET /status:\n{}\n\nsession capture (includes the URL):\n  {}\n\n\
         provider log (last {START_LOG_TAIL} bytes):\n{}\n",
        f.error,
        f.provider_exit.unwrap_or(absent),
        f.native_status.unwrap_or(absent),
        f.captured.unwrap_or("no session existed"),
        f.log_tail,
    )
}

/// The capabilities that ask the provider to launch `app_binary`.
fn application_capabilities(app_binary: &Path) -> Result<Capabilities> {
    let mut capabilities = Capabilities::new();
    // `tauri-driver` reads `tauri:options` out of `capabilities.alwaysMatch`
    // and rewrites it into the native driver's own vendor namespace
    // (`webkitgtk:browserOptions` here). thirtyfour already serialises
    // exactly that envelope, so no protocol glue is needed.
    capabilities
        .set(
            "tauri:options",
            json!({ "application": app_binary, "args": [] }),
        )
        .map_err(|e| anyhow!("could not set tauri:options: {e}"))?;
    Ok(capabilities)
}

/// A running `tauri-driver`, the native WebDriver it started, and their ports.
#[derive(Debug)]
pub struct Provider {
    process: OwnedProcess,
    client_port: u16,
    native_port: u16,
}

impl Provider {
    /// Start `tauri-driver` on two fresh ports, wait until it accepts
    /// connections, and wait until the native driver it started reports
    /// itself ready. `configure` sets the environment the native driver, and
    /// through it the application, inherits.
    ///
    /// `deadline` bounds both waits together: whatever either one does not
    /// use is what the other gets. It is the caller's job to make sure it
    /// leaves something for the session-creation call that follows.
    pub async fn spawn(
        native_driver: Option<&Path>,
        log_path: &Path,
        deadline: Instant,
        configure: impl FnOnce(&mut Command) -> Result<()>,
    ) -> Result<Self> {
        let mut client = ReservedPort::reserve()?;
        let mut native = ReservedPort::reserve()?;
        let (client_port, native_port) = (client.port(), native.port());

        let log = std::fs::File::create(log_path)
            .with_context(|| format!("could not create the provider log {}", log_path.display()))?;

        let mut command = Command::new("tauri-driver");
        command
            .arg("--port")
            .arg(client_port.to_string())
            .arg("--native-port")
            .arg(native_port.to_string());
        if let Some(native_driver) = native_driver {
            command.arg("--native-driver").arg(native_driver);
        }
        configure(&mut command)?;
        command
            .stdout(Stdio::from(
                log.try_clone().context("clone the log handle")?,
            ))
            .stderr(Stdio::from(log));

        // Hand both ports over only now, and refuse to start if anything
        // grabbed one in the meantime.
        client.release();
        native.release();
        ports::assert_free(client_port, "the provider's client port")?;
        ports::assert_free(native_port, "the provider's native-driver port")?;

        let process = OwnedProcess::spawn("tauri-driver", &mut command)
            .context("could not start tauri-driver — is it installed and on PATH?")?;
        let provider = Self {
            process,
            client_port,
            native_port,
        };

        ports::wait_until_listening(
            client_port,
            deadline.saturating_duration_since(Instant::now()),
            "tauri-driver",
        )
        .await?;

        // `tauri-driver` forwards to `native_port` the moment it accepts a
        // connection on `client_port` -- it does not itself wait for the
        // native driver to be ready (see the module doc). Doing that wait
        // here, against the native driver directly, is what keeps the first
        // real request (`New Session`) from racing a driver that only just
        // started.
        ports::wait_until_webdriver_ready(
            native_port,
            "/status",
            deadline.saturating_duration_since(Instant::now()),
            "the native WebDriver",
        )
        .await
        .with_context(|| {
            format!(
                "tauri-driver's own port opened, but its native driver on port {native_port} \
                 never did; see {} for its startup output",
                log_path.display()
            )
        })?;

        Ok(provider)
    }

    /// Where a WebDriver client reaches this provider.
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.client_port)
    }

    /// Create the W3C session, launching whatever `capabilities` name.
    pub async fn create_session(
        &mut self,
        capabilities: Capabilities,
        budget: Duration,
    ) -> Result<WebDriver> {
        tokio::time::timeout(budget, WebDriver::new(self.endpoint(), capabilities))
            .await
            .map_err(|_| {
                anyhow!(
                    "creating a WebDriver session timed out after {}s — the application never \
                     came up",
                    budget.as_secs()
                )
            })?
            .map_err(|e| anyhow!("the provider refused to create a session: {e}"))
    }

    /// Terminate the provider tree and verify both ports were let go.
    pub fn shutdown(mut self) -> Result<()> {
        self.process.terminate()?;
        ports::assert_free(
            self.client_port,
            "the provider's client port after shutdown",
        )?;
        ports::assert_free(self.native_port, "the native driver's port after shutdown")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_failure_report_names_what_was_and_was_not_reached() {
        let report = format_start_failure(&StartFailure {
            error: "the provider refused to create a session: HTTP 500",
            milestones: &["provider and native driver ready"],
            native_status: Some("HTTP/1.1 200 OK\r\n\r\n{\"value\":{\"ready\":true}}"),
            provider_exit: Some("still running"),
            captured: None,
            log_tail: "invalid session id",
        });
        assert!(report.contains("error: the provider refused to create a session: HTTP 500"));
        assert!(report.contains("milestones reached: provider and native driver ready\n"));
        assert!(report.contains("tauri-driver exit: still running"));
        assert!(report.contains("\"ready\":true"));
        assert!(report.contains("no session existed"));
        assert!(report.ends_with("invalid session id\n"));
    }

    #[test]
    fn the_report_repeats_only_the_end_of_the_provider_log() {
        assert_eq!(tail(b"abcdef", 4), b"cdef");
        assert_eq!(tail(b"ab", 4), b"ab");
    }

    /// A failed start must still own its provider while diagnostics read it.
    /// Before the fix the provider went away with a dropped session, so the
    /// report had no native status and no provider state.
    #[tokio::test]
    async fn a_failed_start_reads_the_live_provider_before_releasing_it() {
        let dir =
            std::env::temp_dir().join(format!("slashit-start-failure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let log_path = dir.join("0-test-provider.log");
        std::fs::write(&log_path, "tauri-driver output\n").expect("provider log");

        // A stand-in native driver: it answers one /status request, and drops
        // its listener before replying so the port is free at release time.
        // It gives up after a few seconds rather than blocking forever, so a
        // regression that never asks it anything fails the test instead of
        // hanging it.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("native port");
        let native_port = listener.local_addr().expect("address").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let native = std::thread::spawn(move || {
            use std::io::{ErrorKind, Read, Write};
            let give_up = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < give_up => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return false,
                }
            };
            stream.set_nonblocking(false).expect("blocking stream");
            let mut request = [0u8; 512];
            let _ = stream.read(&mut request);
            drop(listener);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"value\":{\"ready\":true}}")
                .is_ok()
        });
        let client_port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .expect("client port")
            .local_addr()
            .expect("address")
            .port();

        let mut command = Command::new("sleep");
        command.arg("60");
        let process =
            OwnedProcess::spawn("test provider", &mut command).expect("stand-in provider");
        let mut trace = StartTrace::new();
        trace.milestones.push("provider and native driver ready");
        trace.provider = Some(Provider {
            process,
            client_port,
            native_port,
        });

        // A renderer seen while starting that has since died.
        let lost = ProcessInfo {
            pid: i32::MAX,
            parent: 1,
            role: "renderer",
            state: 'S',
            started: 1,
            exit_status: None,
        };
        lock(&trace.history).observe(&[lost], 1);

        let error = fail_start(
            trace,
            &log_path,
            Path::new("/unused/slashit-ui"),
            anyhow!("the provider refused to create a session: HTTP 500"),
        )
        .await;
        assert!(
            native.join().expect("stand-in native driver"),
            "the native driver was never asked for /status"
        );

        let chain = format!("{error:#}");
        assert!(
            chain.contains("the provider refused to create a session: HTTP 500"),
            "{chain}"
        );
        assert!(
            !chain.contains("cleaning up the failed start also failed"),
            "{chain}"
        );

        let report = std::fs::read_to_string(dir.join("0-test-start-failure.txt")).expect("report");
        assert!(report.contains("\"ready\":true"), "{report}");
        assert!(
            report.contains("tauri-driver exit: still running"),
            "{report}"
        );

        let summary: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("0-test-start-summary.json")).expect("summary"),
        )
        .expect("summary is JSON");
        assert_eq!(summary["provider_state"], "running");
        assert_eq!(summary["native_ready"], true);
        assert_eq!(
            summary["last_milestone"],
            "provider and native driver ready"
        );
        assert_eq!(summary["error_class"], "assertion_or_product");

        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("0-test-failure-diagnostics.json")).expect("record"),
        )
        .expect("record is JSON");
        assert!(
            any_process(&record["processes"], |p| {
                p["pid"] == i32::MAX && p["state"] == "gone"
            }),
            "{record}"
        );
        assert!(
            record["stages"]["timeline"]
                .as_array()
                .is_some_and(|all| all
                    .iter()
                    .any(|s| s["action"] == "session_start" && s["ok"] == false)),
            "{record}"
        );

        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[tokio::test]
    async fn a_renderer_that_changes_during_a_slow_capture_is_judged_from_a_fresh_reading() {
        let renderer = |pid| ProcessInfo {
            pid,
            parent: 1,
            role: "renderer",
            state: 'S',
            started: 1,
            exit_status: None,
        };
        let history = Mutex::new(ProcessHistory::starting(&[renderer(1)], 0));
        let running = Mutex::new(vec![renderer(1)]);
        let read = || running.lock().expect("processes").clone();

        // While the driver is being asked, one renderer replaces another and
        // the sampler notices.
        let (liveness, ()) = around(&history, read, async {
            *running.lock().expect("processes") = vec![renderer(2)];
            lock(&history).observe(&[renderer(2)], 1);
        })
        .await;

        assert_eq!(liveness.before.as_array().map(Vec::len), Some(1));
        assert_eq!(liveness.before[0]["state"], "alive");
        assert_eq!(liveness.after[0]["state"], "gone");
        assert_eq!(liveness.after[1]["state"], "alive");
        assert_eq!(liveness.changes.len(), 2);
    }
}
