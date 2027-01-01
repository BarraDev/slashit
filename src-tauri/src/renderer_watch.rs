// SPDX-License-Identifier: MPL-2.0
//! Detects the loss of the main window's WebKit renderer process and recovers
//! from it once.
//!
//! When that process dies the window stays gray while the backend keeps
//! running, and nothing inside the WebView can say so. This module listens for
//! WebKitGTK's `web-process-terminated` signal and records one local structured
//! event per incident. The first loss in a run of the application reloads the
//! WebView; a later one, or a reload that brings no page back, shows a native
//! notice instead.
//!
//! Reloading the page is all it does: it does not recreate the WebView, restart
//! or quit the application, or touch running work. See
//! `docs/architecture/renderer-loss.md`.

use std::fs::{File, Metadata, OpenOptions, Permissions};
use std::future::Future;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use slashit_ipc::client::ClientOptions;
use slashit_ipc::{Endpoint, IpcRequest};
use tauri::{AppHandle, Listener, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

use crate::release_channel::{PlainVersion, ReleaseChannel};
use crate::source_provenance::{self, Provenance};
use crate::worktree::integration::shell_quote;
use crate::AppState;

const LOG_FILE: &str = "renderer.jsonl";
/// Size at which the current log file is rotated.
const LOG_MAX_BYTES: u64 = 64 * 1024;
/// Rotated files kept beside the current one.
const LOG_ROTATIONS: u32 = 2;
/// Bound on each backend probe, so a stuck lock or socket delays the event and
/// the notice instead of preventing them.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the automatic reload has to bring the frontend back before the
/// notice is shown instead.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Emitted by the frontend once it has mounted (`src/main.rs`).
const FRONTEND_READY: &str = "frontend-ready";

/// Why WebKit reported the renderer as gone. The signal carries no exit status,
/// signal number or process ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Crashed,
    ExceededMemoryLimit,
    TerminatedByApi,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum IpcState {
    Responsive,
    Unresponsive,
    /// No local endpoint was available to ask.
    Unknown,
}

/// What is done about a loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Recovery {
    /// The one automatic reload.
    Reload,
    /// The reload was already used, so the person is told instead.
    None,
}

/// What the backend looked like just after the loss. Counts only: no names,
/// identifiers or content. `None` means the count could not be read in time.
#[derive(Debug, Clone, Copy, Serialize)]
struct BackendState {
    pid: u32,
    ipc: IpcState,
    agent_runs: Option<usize>,
    terminal_sessions: Option<usize>,
}

/// One line of the log. Every string in it is fixed by this code or has been
/// validated as a whole; a value that fails validation is recorded as `null`.
#[derive(Debug, Serialize)]
struct Event {
    schema: u32,
    event: &'static str,
    at: String,
    reason: Reason,
    recovery: Recovery,
    version: Option<String>,
    channel: Option<&'static str>,
    commit: Option<String>,
    commit_state: &'static str,
    webkitgtk: Option<String>,
    tauri: Option<String>,
    backend: BackendState,
}

impl Event {
    /// `at` is when the loss was signalled, not when the event is written.
    fn new(
        at: DateTime<Utc>,
        reason: Reason,
        recovery: Recovery,
        webkitgtk: Option<&str>,
        backend: BackendState,
    ) -> Self {
        let provenance = option_env!("SLASHIT_SOURCE_PROVENANCE")
            .and_then(source_provenance::parse)
            .unwrap_or(Provenance::Unknown);
        let (commit, commit_state) = match provenance {
            Provenance::Modified { commit } => (Some(commit), "modified"),
            Provenance::Unverified { commit } => (Some(commit), "unverified"),
            Provenance::Unknown => (None, "unknown"),
        };
        Self {
            schema: 2,
            event: "renderer_terminated",
            at: at.to_rfc3339_opts(SecondsFormat::Millis, true),
            reason,
            recovery,
            version: version_token(env!("CARGO_PKG_VERSION")),
            channel: ReleaseChannel::parse(env!("SLASHIT_RELEASE_CHANNEL"))
                .map(ReleaseChannel::as_str),
            commit,
            commit_state,
            webkitgtk: webkitgtk.and_then(version_token),
            tauri: version_token(tauri::VERSION),
            backend,
        }
    }
}

/// `raw` if the whole of it is a plain `MAJOR.MINOR.PATCH` version, otherwise
/// nothing. A rejected string is never trimmed or filtered into a partial one.
fn version_token(raw: &str) -> Option<String> {
    PlainVersion::parse(raw).map(|version| version.to_string())
}

/// Held from the size check to the write, so overlapping reports cannot both
/// rotate, or both fit a line into room for one.
static LOG_WRITE: Mutex<()> = Mutex::new(());

/// Opens the log file at `path` and makes it accessible to the owner only. The
/// checks and the mode change go through the open descriptor, so they cannot be
/// redirected to another file. Anything but a regular file of this user with a
/// single name is refused unchanged.
fn open_private(path: &Path, options: &mut OpenOptions) -> io::Result<(File, Metadata)> {
    // Without O_NONBLOCK, opening a FIFO could wait for its other end.
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != user || metadata.nlink() != 1 {
        return Err(io::Error::other(format!(
            "{} is not a regular file owned only by this user",
            path.display()
        )));
    }
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok((file, metadata))
}

/// Restricts an existing log file to the owner and returns its size, or 0 when
/// there is no such file.
fn secure_existing(path: &Path) -> io::Result<u64> {
    match open_private(path, OpenOptions::new().read(true)) {
        Ok((_, metadata)) => Ok(metadata.len()),
        // Only the open can report this: the rest works on the descriptor.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Appends `event` to the log in `dir`, rotating first when it would grow past
/// [`LOG_MAX_BYTES`]. The files are accessible to the owner only, including
/// those that already existed with a wider mode.
fn append(dir: &Path, event: &Event) -> io::Result<PathBuf> {
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');

    std::fs::create_dir_all(dir)?;
    // A poisoned lock guards no data, so the event is still written.
    let writing = LOG_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join(LOG_FILE);
    let rotated = |n: u32| dir.join(format!("{LOG_FILE}.{n}"));
    let size = secure_existing(&path)?;
    for n in 1..=LOG_ROTATIONS {
        secure_existing(&rotated(n))?;
    }
    if size > 0 && size + line.len() as u64 > LOG_MAX_BYTES {
        for n in (1..LOG_ROTATIONS).rev() {
            match std::fs::rename(rotated(n), rotated(n + 1)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        std::fs::rename(&path, rotated(1))?;
    }

    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    let (mut file, _) = open_private(&path, &mut options)?;
    file.write_all(&line)?;
    drop(writing);
    file.sync_data()?;
    Ok(path)
}

/// One renderer's loss is one incident, however often it is signalled, and only
/// the first one in the life of this value is answered with a reload. So a
/// renderer that keeps dying cannot make the application loop.
#[derive(Default)]
struct Incidents {
    /// The current loss has been handled.
    lost: AtomicBool,
    reload_used: AtomicBool,
    /// The reload was requested and no frontend has mounted since.
    reloading: AtomicBool,
}

impl Incidents {
    /// What to do about a signalled loss; nothing for a repeated signal.
    fn begin(&self) -> Option<Recovery> {
        if self.lost.swap(true, Ordering::SeqCst) {
            return None;
        }
        // A renderer lost during the reload is a new loss, reported as one.
        self.reloading.store(false, Ordering::SeqCst);
        Some(if self.reload_used.swap(true, Ordering::SeqCst) {
            Recovery::None
        } else {
            Recovery::Reload
        })
    }

    /// Ends the incident before the replacement renderer commits, so that one
    /// dying earlier than that is not taken for a repeated signal.
    fn reload_started(&self) {
        self.reloading.store(true, Ordering::SeqCst);
        self.lost.store(false, Ordering::SeqCst);
    }

    /// A renderer lost from here on is a new loss. The page is not yet known
    /// to work: its frontend may still fail to start.
    fn page_committed(&self) {
        self.lost.store(false, Ordering::SeqCst);
    }

    fn frontend_ready(&self) {
        self.reloading.store(false, Ordering::SeqCst);
    }

    /// True once if the reload still has not brought a frontend back.
    fn reload_stalled(&self) -> bool {
        self.reloading.swap(false, Ordering::SeqCst)
    }
}

/// Records one event and, unless the view is about to be reloaded, raises one
/// notice. A log that cannot be written does not suppress the notice. Returns
/// the log the event was written to, or nothing if it was not recorded.
#[allow(clippy::too_many_arguments)]
async fn report(
    log_dir: &Path,
    at: DateTime<Utc>,
    reason: Reason,
    recovery: Recovery,
    webkitgtk: Option<&str>,
    endpoint: Option<&Endpoint>,
    probe: impl Future<Output = BackendState>,
    notify: impl FnOnce(String),
) -> Option<PathBuf> {
    let backend = probe.await;
    let log = append(
        log_dir,
        &Event::new(at, reason, recovery, webkitgtk, backend),
    );
    match &log {
        Ok(path) => eprintln!(
            "SlashIt: the frontend renderer terminated; recorded in {}",
            path.display()
        ),
        Err(error) => eprintln!(
            "SlashIt: the frontend renderer terminated, and it could not be recorded: {error}"
        ),
    }
    if recovery == Recovery::None {
        notify(notice(
            Failure::LostAgain,
            &backend,
            endpoint,
            log.as_deref().ok(),
        ));
    }
    log.ok()
}

/// Why the window is being left as it is.
#[derive(Debug, Clone, Copy)]
enum Failure {
    LostAgain,
    ReloadStalled,
}

/// The `slashit` invocation that reaches `endpoint` and no other instance, or
/// nothing when the CLI would not read the same endpoint back from any
/// directory, or when the text would not survive being shown and copied.
fn cli_for(endpoint: &Endpoint) -> Option<String> {
    let text = endpoint.to_string();
    let reads_back = slashit_ipc::config::parse_endpoint(&text).as_ref() == Ok(endpoint);
    let relative = matches!(endpoint, Endpoint::Unix { path } if !path.is_absolute());
    if !reads_back || relative || text.chars().any(char::is_control) {
        return None;
    }
    Some(format!("slashit --endpoint {}", shell_quote(&text)))
}

/// `endpoint` is the one this instance bound. Every command shown names it: a
/// bare `slashit` reaches the default endpoint, which may be another instance.
fn notice(
    failure: Failure,
    backend: &BackendState,
    endpoint: Option<&Endpoint>,
    log: Option<&Path>,
) -> String {
    let headline = match failure {
        Failure::LostAgain => {
            "SlashIt's frontend renderer terminated again after the one automatic reload, so the \
             window may stay gray."
        }
        Failure::ReloadStalled => {
            "SlashIt's frontend renderer terminated and the one automatic reload did not bring \
             the window back."
        }
    };
    let ipc = match backend.ipc {
        IpcState::Responsive => "The backend is still answering.",
        IpcState::Unresponsive | IpcState::Unknown => {
            "The backend could not be confirmed to be answering."
        }
    };
    let pid = backend.pid;
    let recovery = match endpoint.map(|endpoint| (endpoint, cli_for(endpoint))) {
        Some((endpoint, Some(cli))) => format!(
            "First check that you reach this instance:\n\
             {cli} ping\n\
             It must report PID {pid} and Endpoint {endpoint}. If either differs, stop: another \
             instance is answering.\n\n\
             Then look for work:\n\
             {cli} status\n\
             {cli} runs <task id>\n\n\
             Only when no work is active or queued, quit from this instance's tray or with:\n\
             {cli} quit"
        ),
        Some((_, None)) => format!(
            "This instance (PID {pid}) has an endpoint that cannot be written as a `slashit` \
             command, so none is shown. Only when no work is active or queued, quit from this \
             instance's tray."
        ),
        None => format!(
            "The endpoint of this instance (PID {pid}) is unknown, so no `slashit` command is \
             shown: it could reach another instance. Only when no work is active or queued, quit \
             from this instance's tray."
        ),
    };
    let count = |n: Option<usize>| n.map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let log = log.map_or_else(
        || "The event could not be written to the log.".to_string(),
        |path| format!("Details: {}", path.display()),
    );
    format!(
        "{headline} SlashIt will not reload it again, and has not restarted or stopped any \
         work.\n\n\
         {ipc}\n\
         Agent runs: {}. Terminal sessions: {}.\n\n\
         {recovery}\n\n\
         While agents or terminals are running, Quit asks for confirmation in the stopped window, \
         so it cannot be completed there.\n\n\
         {log}",
        count(backend.agent_runs),
        count(backend.terminal_sessions),
    )
}

/// Asks this instance over its own control channel whether it still answers.
async fn ping(endpoint: Option<Endpoint>) -> IpcState {
    let Some(endpoint) = endpoint else {
        return IpcState::Unknown;
    };
    let options = ClientOptions {
        endpoint,
        token: None,
        wait: Duration::ZERO,
    };
    let answer = tokio::time::timeout(
        PROBE_TIMEOUT,
        slashit_ipc::client::send(&IpcRequest::Ping, &options),
    )
    .await;
    match answer {
        Ok(Ok(response)) if response.ok => IpcState::Responsive,
        _ => IpcState::Unresponsive,
    }
}

/// Reads the backend without changing it.
async fn probe(app: &AppHandle, endpoint: Option<Endpoint>) -> BackendState {
    let state = app.state::<AppState>();
    let executor = state.executor.get().map(|executor| executor.as_ref());
    let (ipc, agent_runs, terminal_sessions) = tokio::join!(
        ping(endpoint),
        tokio::time::timeout(
            PROBE_TIMEOUT,
            crate::commands::agent::active_agent_count(&state.agent.executions, executor),
        ),
        tokio::time::timeout(PROBE_TIMEOUT, async {
            state.pty.sessions.lock().await.len()
        }),
    );
    BackendState {
        pid: std::process::id(),
        ipc,
        agent_runs: agent_runs.ok(),
        terminal_sessions: terminal_sessions.ok(),
    }
}

/// Connects `webview`'s signals to the recovery rules. `lost` hears each loss
/// once; after a [`Recovery::Reload`] the reload is made here. `stalled` is
/// called if that reload is not followed by [`Incidents::frontend_ready`] on
/// the returned value within `reload_timeout`.
fn watch(
    webview: &webkit2gtk::WebView,
    reload_timeout: Duration,
    lost: impl Fn(Reason, Recovery) + 'static,
    stalled: impl Fn() + 'static,
) -> Arc<Incidents> {
    use webkit2gtk::{glib, LoadEvent, WebProcessTerminationReason, WebViewExt};

    let incidents = Arc::new(Incidents::default());
    let stalled = Rc::new(stalled);

    let watched = incidents.clone();
    let committed = incidents.clone();
    webview.connect_load_changed(move |_, event| {
        if event == LoadEvent::Committed {
            committed.page_committed();
        }
    });

    webview.connect_web_process_terminated(move |webview, reason| {
        let Some(recovery) = incidents.begin() else {
            return;
        };
        let reason = match reason {
            WebProcessTerminationReason::Crashed => Reason::Crashed,
            WebProcessTerminationReason::ExceededMemoryLimit => Reason::ExceededMemoryLimit,
            WebProcessTerminationReason::TerminatedByApi => Reason::TerminatedByApi,
            _ => Reason::Unknown,
        };
        lost(reason, recovery);
        if recovery == Recovery::Reload {
            // Not from inside the signal that reports the old process gone.
            let webview = webview.clone();
            let incidents = incidents.clone();
            let stalled = stalled.clone();
            glib::idle_add_local_once(move || {
                incidents.reload_started();
                webview.reload();
                glib::timeout_add_local_once(reload_timeout, move || {
                    if incidents.reload_stalled() {
                        stalled();
                    }
                });
            });
        }
    });
    watched
}

fn show_notice(app: &AppHandle, message: String) {
    app.dialog()
        .message(message)
        .title("SlashIt: the desktop view stopped")
        .kind(MessageDialogKind::Warning)
        .show(|_| {});
}

/// Listens for the loss of `window`'s renderer. `endpoints` are the control
/// channel endpoints this instance bound.
pub(crate) fn install(
    window: &WebviewWindow,
    app: AppHandle,
    endpoints: Vec<Endpoint>,
) -> tauri::Result<()> {
    // Only an OS-authenticated endpoint can be asked without a token.
    let endpoint = endpoints.into_iter().find(Endpoint::is_os_authenticated);
    let app_for_ready = app.clone();
    window.with_webview(move |platform| {
        // Where the loss that was answered with the reload was recorded, for
        // the notice if that reload stalls. Only the loss handler writes it and
        // only the stall notice reads it. Nothing clears it: a run answers one
        // loss with a reload, which `Incidents::reload_used`, never reset,
        // enforces.
        //
        // Neither task spawned below keeps a handle, because nothing waits for
        // its result. One still running when the application shuts down is
        // abandoned. That is safe: it only reads backend state, writes at most
        // the bounded local log and may show a notice, repeating no effect.
        let reload_log = Arc::new(OnceLock::new());
        let lost = {
            let app = app.clone();
            let endpoint = endpoint.clone();
            let reload_log = reload_log.clone();
            move |reason, recovery| {
                // Read before the probes, which can take seconds.
                let at = Utc::now();
                // This runs on the GTK main thread, which must not wait.
                let app = app.clone();
                let endpoint = endpoint.clone();
                let reload_log = reload_log.clone();
                tauri::async_runtime::spawn(async move {
                    let log_dir = app.state::<AppState>().paths.logs_dir();
                    let webkitgtk = tauri::webview_version().ok();
                    let log = report(
                        &log_dir,
                        at,
                        reason,
                        recovery,
                        webkitgtk.as_deref(),
                        endpoint.as_ref(),
                        probe(&app, endpoint.clone()),
                        |message| show_notice(&app, message),
                    )
                    .await;
                    if let (Recovery::Reload, Some(log)) = (recovery, log) {
                        // Set once: only one loss is answered with a reload.
                        let _ = reload_log.set(log);
                    }
                });
            }
        };
        let stalled = move || {
            let app = app.clone();
            let endpoint = endpoint.clone();
            let reload_log = reload_log.clone();
            tauri::async_runtime::spawn(async move {
                let backend = probe(&app, endpoint.clone()).await;
                eprintln!("SlashIt: the automatic reload of the frontend did not complete");
                let message = notice(
                    Failure::ReloadStalled,
                    &backend,
                    endpoint.as_ref(),
                    reload_log.get().map(PathBuf::as_path),
                );
                show_notice(&app, message);
            });
        };
        let ready = app_for_ready.clone();
        let incidents = watch(&platform.inner(), RELOAD_TIMEOUT, lost, stalled);
        ready.listen_any(FRONTEND_READY, move |_| incidents.frontend_ready());
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(ipc: IpcState) -> BackendState {
        BackendState {
            pid: 42,
            ipc,
            agent_runs: Some(2),
            terminal_sessions: None,
        }
    }

    /// Fixed, so no test depends on the digits of the current time.
    fn signalled_at() -> DateTime<Utc> {
        DateTime::from_timestamp_millis(1_000_000_000_000).unwrap()
    }

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn the_first_loss_reloads_silently_and_a_later_one_raises_one_notice() {
        let dir = tempfile::tempdir().unwrap();
        let incidents = Incidents::default();
        let mut notices = Vec::new();

        for expected in [Recovery::Reload, Recovery::None, Recovery::None] {
            for signal in 0..3 {
                let recovery = incidents.begin();
                assert_eq!(recovery, (signal == 0).then_some(expected));
                if let Some(recovery) = recovery {
                    report(
                        dir.path(),
                        signalled_at(),
                        Reason::Crashed,
                        recovery,
                        Some("2.54.2"),
                        None,
                        async { backend(IpcState::Responsive) },
                        |message| notices.push(message),
                    )
                    .await;
                }
            }
            match expected {
                Recovery::Reload => {
                    assert!(notices.is_empty(), "{notices:?}");
                    incidents.reload_started();
                }
                Recovery::None => incidents.page_committed(),
            }
        }

        let log = lines(&dir.path().join(LOG_FILE));
        let recoveries: Vec<_> = log.iter().map(|event| event["recovery"].clone()).collect();
        assert_eq!(recoveries, ["reload", "none", "none"]);
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("terminated again after the one automatic reload"));
    }

    #[test]
    fn a_reload_stalls_until_the_frontend_is_ready() {
        let incidents = Incidents::default();
        assert_eq!(incidents.begin(), Some(Recovery::Reload));
        incidents.reload_started();
        assert!(incidents.reload_stalled());
        assert!(!incidents.reload_stalled(), "reported once");

        // A page that commits and never mounts is still a stalled reload.
        incidents.reload_started();
        incidents.page_committed();
        assert!(incidents.reload_stalled());

        incidents.reload_started();
        incidents.page_committed();
        incidents.frontend_ready();
        assert!(!incidents.reload_stalled());

        // Lost again before committing: the second loss is what gets reported.
        incidents.reload_started();
        assert_eq!(incidents.begin(), Some(Recovery::None));
        assert!(!incidents.reload_stalled());
    }

    /// Terminates the web process of a bare WebKit view made by this test,
    /// twice, and checks the reaction to each. It involves no SlashIt instance.
    /// Run it only where ending a renderer is acceptable, on a private display:
    ///
    /// `GDK_BACKEND=x11 xvfb-run -a dbus-run-session -- cargo test -p slashit-ui
    /// --lib renderer_watch::tests::a_terminated_renderer_is_reloaded_once --
    /// --ignored --exact`
    #[test]
    #[ignore = "terminates a WebKit web process and needs a display"]
    fn a_terminated_renderer_is_reloaded_once() {
        use std::cell::{Cell, RefCell};
        use std::time::Instant;
        use webkit2gtk::{glib, LoadEvent, WebViewExt};

        gtk::init().expect("a display");
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let webview = webkit2gtk::WebView::new();
        gtk::prelude::ContainerExt::add(&window, &webview);
        gtk::prelude::WidgetExt::show_all(&window);

        let finished = Rc::new(Cell::new(0));
        let counter = finished.clone();
        webview.connect_load_changed(move |_, event| {
            if event == LoadEvent::Finished {
                counter.set(counter.get() + 1);
            }
        });
        let losses = Rc::new(RefCell::new(Vec::new()));
        let seen = losses.clone();
        let incidents = watch(
            &webview,
            Duration::from_secs(10),
            move |reason, recovery| seen.borrow_mut().push((reason, recovery)),
            || panic!("the reload did not complete"),
        );

        let context = glib::MainContext::default();
        let pump = |until: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !until() {
                assert!(Instant::now() < deadline, "timed out");
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // There is no frontend here, so the test reports it ready itself.
        webview.load_html("<p>simulated</p>", None);
        pump(&|| finished.get() == 1);

        webview.terminate_web_process();
        pump(&|| finished.get() == 2);
        incidents.frontend_ready();

        webview.terminate_web_process();
        pump(&|| losses.borrow().len() == 2);
        let settled = Instant::now() + Duration::from_secs(2);
        pump(&|| Instant::now() >= settled);

        assert_eq!(finished.get(), 2, "the second loss must not reload");
        assert_eq!(
            *losses.borrow(),
            [
                (Reason::TerminatedByApi, Recovery::Reload),
                (Reason::TerminatedByApi, Recovery::None),
            ]
        );
    }

    #[test]
    fn the_event_has_a_fixed_shape_and_no_free_text() {
        let event = Event::new(
            signalled_at(),
            Reason::ExceededMemoryLimit,
            Recovery::None,
            Some("2.54.2"),
            backend(IpcState::Unresponsive),
        );
        let value = serde_json::to_value(&event).unwrap();

        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "at",
                "backend",
                "channel",
                "commit",
                "commit_state",
                "event",
                "reason",
                "recovery",
                "schema",
                "tauri",
                "version",
                "webkitgtk",
            ]
        );
        assert_eq!(value["event"], "renderer_terminated");
        assert_eq!(value["at"], "2001-09-09T01:46:40.000Z");
        assert_eq!(value["reason"], "exceeded_memory_limit");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["channel"], env!("SLASHIT_RELEASE_CHANNEL"));
        assert_eq!(value["tauri"], tauri::VERSION);
        assert_eq!(value["webkitgtk"], "2.54.2");
        assert_eq!(
            value["backend"],
            serde_json::json!({
                "pid": 42,
                "ipc": "unresponsive",
                "agent_runs": 2,
                "terminal_sessions": null,
            })
        );
    }

    #[test]
    fn an_invalid_version_leaves_no_fragment_in_the_log() {
        for invalid in [
            "2.54.2 https://user:secret@example.com/?q=prompt text",
            "sk-ant-secret123",
            "2.54.2-secret",
            "2.54.2+secret",
            "secret 2.54.2",
            "2.54.2\nsecret",
            "2.54.secret",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let event = Event::new(
                signalled_at(),
                Reason::Crashed,
                Recovery::None,
                Some(invalid),
                backend(IpcState::Unknown),
            );
            let path = append(dir.path(), &event).unwrap();

            assert_eq!(lines(&path)[0]["webkitgtk"], serde_json::Value::Null);
            let log = std::fs::read_to_string(&path).unwrap();
            for fragment in ["secret", "2.54", "example", "prompt", "sk-ant"] {
                assert!(
                    !log.contains(fragment),
                    "{invalid:?} left {fragment:?}: {log}"
                );
            }
        }
    }

    #[test]
    fn the_log_is_owner_only_and_stays_within_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let event = Event::new(
            signalled_at(),
            Reason::Crashed,
            Recovery::None,
            Some("2.54.2"),
            backend(IpcState::Unknown),
        );
        let one = serde_json::to_vec(&event).unwrap().len() as u64 + 1;

        for _ in 0..(LOG_MAX_BYTES / one) * 5 {
            append(dir.path(), &event).unwrap();
        }

        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["renderer.jsonl", "renderer.jsonl.1", "renderer.jsonl.2"]
        );
        for name in names {
            let path = dir.path().join(name);
            let metadata = std::fs::metadata(&path).unwrap();
            assert!(metadata.len() <= LOG_MAX_BYTES);
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            assert!(!lines(&path).is_empty());
        }
    }

    const LOG_FILES: [&str; 3] = ["renderer.jsonl", "renderer.jsonl.1", "renderer.jsonl.2"];

    fn write_with_mode(path: &Path, content: &str, mode: u32) {
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn existing_logs_become_owner_only_with_and_without_rotation() {
        let event = Event::new(
            signalled_at(),
            Reason::Crashed,
            Recovery::None,
            Some("2.54.2"),
            backend(IpcState::Unknown),
        );
        for rotates in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let [current, first, second] = LOG_FILES.map(|name| dir.path().join(name));
            let old = if rotates {
                "x".repeat(LOG_MAX_BYTES as usize)
            } else {
                "{}\n".to_string()
            };
            write_with_mode(&current, &old, 0o644);
            write_with_mode(&first, "first", 0o644);
            write_with_mode(&second, "second", 0o644);

            append(dir.path(), &event).unwrap();

            for path in [&current, &first, &second] {
                assert_eq!(mode(path), 0o600, "{} {rotates}", path.display());
            }
            let read = |path| std::fs::read_to_string(path).unwrap();
            if rotates {
                assert_eq!(lines(&current).len(), 1);
                assert_eq!(read(&first), old);
                assert_eq!(read(&second), "first");
            } else {
                assert_eq!(lines(&current).len(), 2);
                assert_eq!(read(&first), "first");
                assert_eq!(read(&second), "second");
            }
        }
    }

    #[tokio::test]
    async fn a_linked_log_is_refused_without_altering_its_target() {
        let symlink = |target: &Path, link: &Path| std::os::unix::fs::symlink(target, link);
        let hard_link = |target: &Path, link: &Path| std::fs::hard_link(target, link);
        let links: [&dyn Fn(&Path, &Path) -> io::Result<()>; 2] = [&symlink, &hard_link];

        for link in links {
            for name in LOG_FILES {
                let dir = tempfile::tempdir().unwrap();
                let target = dir.path().join("target");
                write_with_mode(&target, "untouched", 0o644);
                let logs = dir.path().join("logs");
                std::fs::create_dir(&logs).unwrap();
                link(&target, &logs.join(name)).unwrap();
                let mut notices = Vec::new();

                report(
                    &logs,
                    signalled_at(),
                    Reason::Crashed,
                    Recovery::None,
                    None,
                    None,
                    async { backend(IpcState::Responsive) },
                    |message| notices.push(message),
                )
                .await;

                assert_eq!(notices.len(), 1);
                assert!(notices[0].contains("could not be written"), "{name}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
                assert_eq!(mode(&target), 0o644);
            }
        }
    }

    #[test]
    fn concurrent_reports_at_the_rotation_limit_keep_both_events_within_the_cap() {
        let event = Event::new(
            signalled_at(),
            Reason::Crashed,
            Recovery::None,
            Some("2.54.2"),
            backend(IpcState::Unknown),
        );
        let one = serde_json::to_vec(&event).unwrap().len() + 1;
        // Room for exactly one more event, so the second report must rotate.
        let empty = "{\"filler\":\"\"}\n";
        let padding = "x".repeat(LOG_MAX_BYTES as usize - one - empty.len());
        let filler = format!("{{\"filler\":\"{padding}\"}}\n");

        // Repeated because one attempt may not overlap.
        for _ in 0..200 {
            let dir = tempfile::tempdir().unwrap();
            let current = dir.path().join(LOG_FILE);
            std::fs::write(&current, &filler).unwrap();
            let together = std::sync::Barrier::new(2);

            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .build()
                            .unwrap();
                        runtime.block_on(report(
                            dir.path(),
                            signalled_at(),
                            Reason::Crashed,
                            Recovery::None,
                            Some("2.54.2"),
                            None,
                            async {
                                together.wait();
                                backend(IpcState::Unknown)
                            },
                            |_| {},
                        ));
                    });
                }
            });

            let rotated = dir.path().join(format!("{LOG_FILE}.1"));
            assert_eq!(std::fs::metadata(&rotated).unwrap().len(), LOG_MAX_BYTES);
            assert_eq!(std::fs::metadata(&current).unwrap().len(), one as u64);
            assert_eq!(lines(&rotated)[1]["event"], "renderer_terminated");
            assert_eq!(lines(&current)[0]["event"], "renderer_terminated");
            assert!(!dir.path().join(format!("{LOG_FILE}.2")).exists());
        }
    }

    #[tokio::test]
    async fn an_unwritable_log_still_raises_the_notice() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, "").unwrap();
        let mut notices = Vec::new();

        report(
            &not_a_directory,
            signalled_at(),
            Reason::Crashed,
            Recovery::None,
            None,
            None,
            async { backend(IpcState::Unresponsive) },
            |message| notices.push(message),
        )
        .await;

        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("could not be written"));
        assert!(notices[0].contains("could not be confirmed"));
    }

    #[tokio::test]
    async fn a_stall_after_a_failed_write_does_not_point_at_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older");
        std::fs::write(&older, "{}\n").unwrap();
        // A refused log that still looks like a file to anyone who follows it.
        std::os::unix::fs::symlink(&older, dir.path().join(LOG_FILE)).unwrap();

        let recorded = report(
            dir.path(),
            signalled_at(),
            Reason::Crashed,
            Recovery::Reload,
            None,
            None,
            async { backend(IpcState::Responsive) },
            |message| panic!("the first loss raised a notice: {message}"),
        )
        .await;
        assert_eq!(recorded, None);

        let stalled = notice(
            Failure::ReloadStalled,
            &backend(IpcState::Responsive),
            None,
            recorded.as_deref(),
        );
        assert!(stalled.contains("could not be written"), "{stalled}");
        assert!(!stalled.contains("Details:"), "{stalled}");
    }

    #[test]
    fn every_command_in_the_notice_names_the_affected_endpoint() {
        let endpoint = Endpoint::Unix {
            path: "/run/it's a dir/slashit.sock".into(),
        };
        for ipc in [IpcState::Responsive, IpcState::Unresponsive] {
            let notice = notice(Failure::LostAgain, &backend(ipc), Some(&endpoint), None);
            let commands: Vec<_> = notice
                .lines()
                .filter(|line| line.starts_with("slashit "))
                .collect();
            let cli = r"slashit --endpoint 'unix:/run/it'\''s a dir/slashit.sock'";
            assert_eq!(
                commands,
                ["ping", "status", "runs <task id>", "quit"]
                    .map(|command| format!("{cli} {command}"))
            );
            assert!(notice.contains("PID 42 and Endpoint unix:/run/it's a dir/slashit.sock."));
            for bare in ["ping", "status", "runs", "quit"] {
                assert!(!notice.contains(&format!("slashit {bare}")), "{notice}");
            }
        }
    }

    #[test]
    fn a_notice_without_a_usable_endpoint_shows_no_command() {
        use std::os::unix::ffi::OsStringExt;

        let unknown = notice(
            Failure::ReloadStalled,
            &backend(IpcState::Unknown),
            None,
            None,
        );
        assert!(unknown.contains("endpoint of this instance (PID 42) is unknown"));

        let mut notices = vec![unknown];
        for path in [
            b"/run/\xff/slashit.sock".to_vec(),
            b"/run/slashit.sock ".to_vec(),
            b"/run/a\nb/slashit.sock".to_vec(),
            b"run/slashit.sock".to_vec(),
        ] {
            let endpoint = Endpoint::Unix {
                path: std::ffi::OsString::from_vec(path).into(),
            };
            let notice = notice(
                Failure::LostAgain,
                &backend(IpcState::Responsive),
                Some(&endpoint),
                None,
            );
            assert!(notice.contains("cannot be written as a `slashit` command"));
            notices.push(notice);
        }
        for notice in notices {
            for command in [
                "--endpoint",
                "slashit ping",
                "slashit status",
                "slashit runs",
                "slashit quit",
            ] {
                assert!(!notice.contains(command), "{command:?} in {notice}");
            }
        }
    }

    #[tokio::test]
    async fn an_endpoint_nobody_serves_is_unresponsive() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::Unix {
            path: dir.path().join("absent.sock"),
        };
        assert_eq!(ping(Some(endpoint)).await, IpcState::Unresponsive);
        assert_eq!(ping(None).await, IpcState::Unknown);
    }

    #[tokio::test]
    async fn an_endpoint_that_answers_the_ping_is_responsive() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("answering.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).await.unwrap();
            let response = slashit_ipc::IpcResponse::success(serde_json::Value::Null);
            let mut line = serde_json::to_vec(&response).unwrap();
            line.push(b'\n');
            stream.write_all(&line).await.unwrap();
        });

        let endpoint = Endpoint::Unix { path };
        assert_eq!(ping(Some(endpoint)).await, IpcState::Responsive);
        server.await.unwrap();
    }
}
