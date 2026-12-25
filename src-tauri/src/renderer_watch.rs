// SPDX-License-Identifier: MPL-2.0
//! Detects the loss of the main window's WebKit renderer process.
//!
//! When that process dies the window stays gray while the backend keeps
//! running, and nothing inside the WebView can say so. This module listens for
//! WebKitGTK's `web-process-terminated` signal, records one local structured
//! event per incident, and shows a native notice.
//!
//! It observes only: it does not reload or recreate the WebView, restart or
//! quit the application, or touch running work. See
//! `docs/architecture/renderer-loss.md`.

use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use slashit_ipc::client::ClientOptions;
use slashit_ipc::{Endpoint, IpcRequest};
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

use crate::release_channel::{PlainVersion, ReleaseChannel};
use crate::source_provenance::{self, Provenance};
use crate::AppState;

const LOG_FILE: &str = "renderer.jsonl";
/// Size at which the current log file is rotated.
const LOG_MAX_BYTES: u64 = 64 * 1024;
/// Rotated files kept beside the current one.
const LOG_ROTATIONS: u32 = 2;
/// Bound on each backend probe, so a stuck lock or socket delays the event and
/// the notice instead of preventing them.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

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
            schema: 1,
            event: "renderer_terminated",
            at: at.to_rfc3339_opts(SecondsFormat::Millis, true),
            reason,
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

/// Appends `event` to the log in `dir`, rotating first when it would grow past
/// [`LOG_MAX_BYTES`]. The files are readable by the owner only.
fn append(dir: &Path, event: &Event) -> io::Result<PathBuf> {
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');

    std::fs::create_dir_all(dir)?;
    // A poisoned lock guards no data, so the event is still written.
    let writing = LOG_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join(LOG_FILE);
    let size = match std::fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    if size > 0 && size + line.len() as u64 > LOG_MAX_BYTES {
        let rotated = |n: u32| dir.join(format!("{LOG_FILE}.{n}"));
        for n in (1..LOG_ROTATIONS).rev() {
            match std::fs::rename(rotated(n), rotated(n + 1)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        std::fs::rename(&path, rotated(1))?;
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path)?;
    file.write_all(&line)?;
    drop(writing);
    file.sync_data()?;
    Ok(path)
}

/// One renderer's loss is one incident, however often it is signalled. It ends
/// when a renderer commits a page again.
#[derive(Default)]
struct Incident(AtomicBool);

impl Incident {
    /// True only for the first signal of an incident.
    fn begin(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    fn end(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Records one event and then raises one notice. A log that cannot be written
/// does not suppress the notice.
async fn report(
    log_dir: &Path,
    at: DateTime<Utc>,
    reason: Reason,
    webkitgtk: Option<&str>,
    probe: impl Future<Output = BackendState>,
    notify: impl FnOnce(String),
) {
    let backend = probe.await;
    let log = append(log_dir, &Event::new(at, reason, webkitgtk, backend));
    match &log {
        Ok(path) => eprintln!(
            "SlashIt: the frontend renderer terminated; recorded in {}",
            path.display()
        ),
        Err(error) => eprintln!(
            "SlashIt: the frontend renderer terminated, and it could not be recorded: {error}"
        ),
    }
    notify(notice(&backend, log.as_deref().ok()));
}

fn notice(backend: &BackendState, log: Option<&Path>) -> String {
    let ipc = match backend.ipc {
        IpcState::Responsive => {
            "The backend is still answering, so its state can be checked with \
             `slashit status` and `slashit runs <task id>`."
        }
        IpcState::Unresponsive | IpcState::Unknown => {
            "The backend could not be confirmed to be answering. Try `slashit status`."
        }
    };
    let count = |n: Option<usize>| n.map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let log = log.map_or_else(
        || "The event could not be written to the log.".to_string(),
        |path| format!("Details: {}", path.display()),
    );
    format!(
        "SlashIt's frontend renderer terminated, so the window may stay gray. SlashIt has not \
         reloaded the window, restarted, or stopped any work.\n\n\
         {ipc}\n\
         Agent runs: {}. Terminal sessions: {}.\n\n\
         Restart SlashIt only when no work is running (tray Quit or `slashit quit`). While agents \
         or terminals are running, Quit asks for confirmation in the stopped window, so it cannot \
         be completed there.\n\n\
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

/// Listens for the loss of `window`'s renderer. `endpoints` are the control
/// channel endpoints this instance bound.
pub(crate) fn install(
    window: &WebviewWindow,
    app: AppHandle,
    endpoints: Vec<Endpoint>,
) -> tauri::Result<()> {
    use webkit2gtk::{LoadEvent, WebProcessTerminationReason, WebViewExt};

    // Only an OS-authenticated endpoint can be asked without a token.
    let endpoint = endpoints.into_iter().find(Endpoint::is_os_authenticated);
    window.with_webview(move |platform| {
        let webview = platform.inner();
        let incident = Arc::new(Incident::default());

        let loaded = incident.clone();
        webview.connect_load_changed(move |_, event| {
            if event == LoadEvent::Committed {
                loaded.end();
            }
        });

        webview.connect_web_process_terminated(move |_, reason| {
            if !incident.begin() {
                return;
            }
            // Read before the probes, which can take seconds.
            let at = Utc::now();
            let reason = match reason {
                WebProcessTerminationReason::Crashed => Reason::Crashed,
                WebProcessTerminationReason::ExceededMemoryLimit => Reason::ExceededMemoryLimit,
                WebProcessTerminationReason::TerminatedByApi => Reason::TerminatedByApi,
                _ => Reason::Unknown,
            };
            // This runs on the GTK main thread, which must not wait.
            let app = app.clone();
            let endpoint = endpoint.clone();
            tauri::async_runtime::spawn(async move {
                let log_dir = app.state::<AppState>().paths.logs_dir();
                let webkitgtk = tauri::webview_version().ok();
                report(
                    &log_dir,
                    at,
                    reason,
                    webkitgtk.as_deref(),
                    probe(&app, endpoint),
                    |message| {
                        app.dialog()
                            .message(message)
                            .title("SlashIt: the desktop view stopped")
                            .kind(MessageDialogKind::Warning)
                            .show(|_| {});
                    },
                )
                .await;
            });
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
    async fn repeated_signals_give_one_event_and_one_notice_per_incident() {
        let dir = tempfile::tempdir().unwrap();
        let incident = Incident::default();
        let mut notices = Vec::new();

        for _ in 0..3 {
            if incident.begin() {
                report(
                    dir.path(),
                    signalled_at(),
                    Reason::Crashed,
                    Some("2.54.2"),
                    async { backend(IpcState::Responsive) },
                    |message| notices.push(message),
                )
                .await;
            }
        }
        assert_eq!(notices.len(), 1);
        assert_eq!(lines(&dir.path().join(LOG_FILE)).len(), 1);

        incident.end();
        assert!(incident.begin(), "a replaced renderer can be lost again");
    }

    #[test]
    fn the_event_has_a_fixed_shape_and_no_free_text() {
        let event = Event::new(
            signalled_at(),
            Reason::ExceededMemoryLimit,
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

    #[test]
    fn concurrent_reports_at_the_rotation_limit_keep_both_events_within_the_cap() {
        let event = Event::new(
            signalled_at(),
            Reason::Crashed,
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
                            Some("2.54.2"),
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
