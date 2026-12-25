// SPDX-License-Identifier: MPL-2.0
//! The publishable record of a failed journey: what the harness did last, what
//! the page saw, what the driver answered, and what stays unknown.
//!
//! The CI failure artifact uploads what this module builds. Page text, titles,
//! URLs, input values, driver messages and log lines are never copied into it.
//! A string from the page or the driver is copied only if it is already public:
//! a literal in the frontend's source, a command the backend registers or one of
//! the fixed words here. Anything else is replaced by an alias, and every list is
//! bounded. Raw text goes to separate files that stay on the runner.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use thirtyfour::WebDriver;

/// Longest identifier copied from the page.
const MAX_WORD: usize = 64;
/// Longest list copied from the page, and the stage log's size.
const MAX_ITEMS: usize = 60;

/// Milliseconds since the Unix epoch, comparable with the page's `Date.now()`.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

// --- session records --------------------------------------------------------

/// Every session record this process tried to write, by final path, and whether
/// it is complete. The path holds the journey's own artifact directory, so
/// journeys never see each other's entries.
static SESSION_RECORDS: Mutex<BTreeMap<PathBuf, bool>> = Mutex::new(BTreeMap::new());

fn session_record_outcomes() -> MutexGuard<'static, BTreeMap<PathBuf, bool>> {
    SESSION_RECORDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the record of the session named `prefix` goes.
pub fn session_record_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!("{prefix}-failure-diagnostics.json"))
}

/// Write a session record to `path`. It takes that name only once it is whole;
/// a failure is remembered for [`session_records`].
pub fn write_session_record(path: &Path, record: &Value) -> std::io::Result<()> {
    // Not a `.json` name, so an incomplete record is never uploaded.
    let mut staged = path.as_os_str().to_owned();
    staged.push(".next");
    let staged = PathBuf::from(staged);
    let written = std::fs::write(&staged, record.to_string())
        .and_then(|()| std::fs::rename(&staged, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    session_record_outcomes().insert(path.to_path_buf(), written.is_ok());
    written
}

/// The names of the session records written to `dir`, and of those whose write
/// failed.
pub fn session_records(dir: &Path) -> (Vec<String>, Vec<String>) {
    let (mut recorded, mut not_recorded) = (Vec::new(), Vec::new());
    for (path, complete) in session_record_outcomes().iter() {
        if path.parent() != Some(dir) {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let names = if *complete { &mut recorded } else { &mut not_recorded };
        names.push(name.into_owned());
    }
    (recorded, not_recorded)
}

// --- the harness's own stage timeline ---------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage {
    pub at_ms: u64,
    pub action: &'static str,
    pub target: String,
    pub ok: bool,
    /// How many times in a row this happened; polling would otherwise push
    /// everything else out of the log.
    pub times: u32,
}

/// The last [`MAX_ITEMS`] things the harness did.
#[derive(Debug, Default)]
pub struct StageLog(VecDeque<Stage>);

impl StageLog {
    pub const fn new() -> Self {
        Self(VecDeque::new())
    }

    pub fn push(&mut self, stage: Stage) {
        if let Some(last) = self.0.back_mut() {
            if (last.action, last.ok, &last.target) == (stage.action, stage.ok, &stage.target) {
                last.at_ms = stage.at_ms;
                last.times = last.times.saturating_add(stage.times);
                return;
            }
        }
        if self.0.len() == MAX_ITEMS {
            self.0.pop_front();
        }
        self.0.push_back(stage);
    }

    pub fn to_json(&self) -> Value {
        let stage = |s: &Stage| {
            json!({ "at_ms": s.at_ms, "action": s.action, "target": s.target, "ok": s.ok, "times": s.times })
        };
        json!({
            "last_successful": self.0.iter().rev().find(|s| s.ok).map(stage),
            "timeline": self.0.iter().map(stage).collect::<Vec<_>>(),
        })
    }
}

/// Journeys run one at a time, so one log serves the whole process.
static STAGES: Mutex<StageLog> = Mutex::new(StageLog::new());

fn stages() -> MutexGuard<'static, StageLog> {
    STAGES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Forget the previous journey's stages.
pub fn reset_stages() {
    *stages() = StageLog::new();
}

/// Record one harness action. `target` must already be publishable: a fixed
/// word, a command name or a [`selector`].
pub fn stage(action: &'static str, target: impl Into<String>, ok: bool) {
    stages().push(Stage {
        at_ms: now_ms(),
        action,
        target: target.into(),
        ok,
        times: 1,
    });
}

pub fn stage_log() -> Value {
    stages().to_json()
}

// --- sanitizers --------------------------------------------------------------

/// Test ids that end in a name or an id taken from product data.
const DYNAMIC_PREFIXES: [&str; 9] = [
    "terminal-",
    "rail-project-",
    "rail-workspace-toggle-",
    "rail-workspace-select-",
    "rail-workspace-",
    "disk-usage-",
    "resource-recovery-hold-",
    "resource-recovery-acknowledge-",
    "resource-recovery-accept-",
];

const UNRECOGNIZED: &str = "unrecognized";
/// Test ids the harness itself adds to the page.
const HARNESS_IDS: [&str; 1] = ["control-overlay"];
const TAGS: [&str; 18] = [
    "a", "aside", "body", "button", "div", "form", "h1", "html", "input", "label", "li", "main",
    "nav", "p", "select", "span", "svg", "textarea",
];
const EVENTS: [&str; 6] = ["pointerdown", "pointerup", "click", "keydown", "change", "submit"];
const KEYS: [&str; 6] = ["Enter", "Tab", "Escape", "Shift", "Control", "Backspace"];
const READY_STATES: [&str; 3] = ["loading", "interactive", "complete"];
const REASONS: [&str; 4] = ["crashed", "exceeded_memory_limit", "terminated_by_api", "unknown"];
const IPC_STATES: [&str; 3] = ["responsive", "unresponsive", "unknown"];

fn one_of(value: &str, known: &[&str]) -> String {
    let known = known.contains(&value);
    if known { value } else { UNRECOGNIZED }.to_string()
}

/// The short string literals of the frontend's source, and the fixed starts of
/// its format strings. If the source cannot be read both are empty, so nothing
/// from the page is copied.
#[derive(Default)]
struct Frontend {
    literals: HashSet<String>,
    prefixes: HashSet<String>,
}

impl Frontend {
    fn read(&mut self, dir: &Path) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                self.read(&path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                self.add(&std::fs::read_to_string(path).unwrap_or_default());
            }
        }
    }

    fn add(&mut self, source: &str) {
        let plain = |s: &str| {
            !s.is_empty()
                && s.len() <= MAX_WORD
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c))
        };
        for part in source.split('"') {
            if plain(part) {
                self.literals.insert(part.to_string());
            } else if let Some((start, _)) = part.split_once('{') {
                if plain(start) && start.ends_with('-') {
                    self.prefixes.insert(start.to_string());
                }
            }
        }
    }
}

fn frontend() -> &'static Frontend {
    static FRONTEND: OnceLock<Frontend> = OnceLock::new();
    FRONTEND.get_or_init(|| {
        let mut frontend = Frontend::default();
        frontend.read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src"));
        frontend
    })
}

/// `value` if the backend registers a command of that name.
pub fn command(value: &str) -> String {
    let registered = include_str!("../../../src-tauri/src/lib.rs")
        .split_once("generate_handler![")
        .and_then(|(_, rest)| rest.split_once("])"))
        .is_some_and(|(list, _)| {
            list.split(',')
                .any(|entry| entry.trim().rsplit("::").next() == Some(value))
        });
    if registered && !value.is_empty() {
        value.to_string()
    } else {
        UNRECOGNIZED.to_string()
    }
}

/// A value the harness or runner chose, if it is a short identifier. Not for
/// strings from the page: any short name would pass.
pub fn word(value: &str) -> String {
    let plain = !value.is_empty()
        && value.len() <= MAX_WORD
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:+".contains(c));
    if plain {
        value.to_string()
    } else {
        "unrecognized".to_string()
    }
}

/// A test id from the frontend's source. One that ends in data is shown as its
/// fixed start and `*`, and anything else is withheld.
pub fn testid(value: &str) -> String {
    if let Some(tag) = value.strip_prefix("tag:") {
        let tag = if TAGS.contains(&tag) { tag } else { "other" };
        return format!("tag:{tag}");
    }
    if let Some(prefix) = DYNAMIC_PREFIXES.iter().find(|p| value.starts_with(**p)) {
        return format!("{prefix}*");
    }
    let known = frontend();
    if known.literals.contains(value) || HARNESS_IDS.contains(&value) {
        return value.to_string();
    }
    let start = known
        .prefixes
        .iter()
        .filter(|p| value.starts_with(p.as_str()))
        .max_by_key(|p| p.len());
    match start {
        Some(start) if known.literals.contains(&value[start.len()..]) => value.to_string(),
        Some(start) => format!("{start}*"),
        None => UNRECOGNIZED.to_string(),
    }
}

/// The test ids a CSS selector names, sanitized.
pub fn selector(css: &str) -> String {
    let ids: Vec<String> = css
        .split("data-testid")
        .skip(1)
        .filter_map(|rest| rest.split('"').nth(1))
        .map(testid)
        .collect();
    if ids.is_empty() {
        "other_selector".to_string()
    } else {
        ids.join(" ")
    }
}

// --- the driver's answer -----------------------------------------------------

/// Fixed words for what a driver or harness error says. Its text is not kept.
pub fn error_words(message: &str) -> Vec<&'static str> {
    let message = message.to_lowercase();
    let mut words: Vec<&'static str> = [
        ("page crash", "page_crash_or_hang"),
        ("session deleted", "session_lost"),
        ("invalid session", "session_lost"),
        ("could not parse element", "unparseable_element"),
        ("stale element", "stale_element"),
        ("click intercepted", "click_intercepted"),
        ("not interactable", "not_interactable"),
        ("no such element", "no_such_element"),
        ("no such window", "no_such_window"),
        ("unknown error", "unknown_error"),
        ("javascript error", "javascript_error"),
        ("connection refused", "connection_failed"),
        ("connection closed", "connection_failed"),
        ("error sending request", "connection_failed"),
        ("no answer within", "timeout"),
        ("timed out", "timeout"),
        ("did not become visible", "not_visible"),
    ]
    .into_iter()
    .filter_map(|(marker, word)| message.contains(marker).then_some(word))
    .collect();
    words.dedup();
    if words.is_empty() {
        words.push("other");
    }
    words
}

/// The HTTP status a WebDriver error reports, if it names one.
pub fn http_status(message: &str) -> Option<u16> {
    ["Status: ", "status: ", "HTTP ", "status "]
        .iter()
        .flat_map(|marker| message.split(marker).skip(1))
        .find_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok().filter(|code| (100..600).contains(code))
        })
}

/// Counts of the lines in the provider and native-driver output that mention a
/// failure. The lines stay in the local provider log.
pub fn log_markers(log: &str) -> Value {
    let log = log.to_lowercase();
    let count = |marker: &str| log.lines().filter(|line| line.contains(marker)).count();
    json!({
        "lines": log.lines().count(),
        "crash": count("crash"),
        "segfault": count("segmentation fault") + count("segfault"),
        "signal": count("signal"),
        "panic": count("panicked"),
        "error": count("error"),
        "renderer_terminated": count("renderer terminated"),
    })
}

/// The application's renderer log, oldest file first. It rotates, so an event
/// can move to another file between two readings.
pub fn renderer_log(path: &Path) -> String {
    ["jsonl.2", "jsonl.1", "jsonl"]
        .iter()
        .filter_map(|extension| std::fs::read_to_string(path.with_extension(extension)).ok())
        .collect()
}

/// The application's own renderer-loss events (`renderer.jsonl`) whose lines
/// are not among those already `seen`, rebuilt field by field. This is the only place the
/// termination reason is known.
pub fn renderer_terminations(log: &str, seen: &HashSet<String>) -> Vec<Value> {
    log.lines()
        .filter(|line| !seen.contains(*line))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "renderer_terminated")
        .take(MAX_ITEMS)
        .map(|event| {
            let timestamp = |at: &str| {
                let plain =
                    at.len() <= 40 && at.chars().all(|c| c.is_ascii_digit() || "-:.+TZ".contains(c));
                if plain { at } else { UNRECOGNIZED }.to_string()
            };
            json!({
                "at": event["at"].as_str().map(timestamp),
                "reason": event["reason"].as_str().map(|r| one_of(r, &REASONS)),
                "ipc": event["backend"]["ipc"].as_str().map(|i| one_of(i, &IPC_STATES)),
                "agent_runs": event["backend"]["agent_runs"].as_u64(),
                "terminal_sessions": event["backend"]["terminal_sessions"].as_u64(),
            })
        })
        .collect()
}

// --- the page probe ----------------------------------------------------------

/// Installed once per page load. Passive: capture-phase listeners, and a
/// wrapper around `invoke` whose promise settles as the call's own does, so a
/// rejection the product ignores is still unhandled. It records identities and
/// names, never text, values or typed characters. When the page is left, what
/// it holds is kept in `sessionStorage` for the pages that follow.
const INSTALL_PROBE: &str = r#"
if (window.__slashitProbe) { return true; }
const probe = { installed: Date.now(), events: [], calls: [], errors: { window: 0, rejection: 0, console: 0 } };
const keep = (list, item) => { list.push(item); if (list.length > 40) { list.shift(); } };
const identity = (node) => {
  if (!node || !node.closest) { return null; }
  const marked = node.closest('[data-testid]');
  return marked ? marked.getAttribute('data-testid') : 'tag:' + node.tagName.toLowerCase();
};
const named = ['Enter', 'Tab', 'Escape', 'Shift', 'Control', 'Backspace'];
const record = (event) => {
  if (event.type === 'keydown' && !named.includes(event.key)) { return; }
  const pointed = typeof event.clientX === 'number' ? document.elementFromPoint(event.clientX, event.clientY) : null;
  const target = event.target;
  keep(probe.events, {
    type: event.type, at_ms: Date.now(), target: identity(target), hit: identity(pointed),
    hit_inside_target: pointed && target && target.contains ? target.contains(pointed) : null,
    key: event.type === 'keydown' ? event.key : null, trusted: event.isTrusted,
  });
};
for (const type of ['pointerdown', 'pointerup', 'click', 'keydown', 'change', 'submit']) {
  window.addEventListener(type, record, { capture: true, passive: true });
}
window.addEventListener('error', () => { probe.errors.window += 1; });
window.addEventListener('unhandledrejection', () => { probe.errors.rejection += 1; });
const consoleError = console.error;
console.error = function () { probe.errors.console += 1; return consoleError.apply(this, arguments); };
const bridge = window.__TAURI__;
if (bridge && bridge.core && typeof bridge.core.invoke === 'function') {
  const original = bridge.core.invoke;
  const invoke = function (command) {
    const call = { command: String(command), start_ms: Date.now(), end_ms: null, ok: null };
    keep(probe.calls, call);
    const reply = original.apply(this, arguments);
    return reply.then(
      (value) => { call.end_ms = Date.now(); call.ok = true; return value; },
      (error) => { call.end_ms = Date.now(); call.ok = false; throw error; });
  };
  window.__TAURI__ = Object.assign({}, bridge, { core: Object.assign({}, bridge.core, { invoke }) });
}
window.addEventListener('pagehide', () => {
  try {
    const checked = [...document.querySelectorAll('input:checked[data-testid], [aria-checked="true"][data-testid], [aria-pressed="true"][data-testid]')].map(identity);
    const pages = JSON.parse(sessionStorage.getItem('__slashitProbePages') || '[]');
    keep(pages, { installed_ms: probe.installed, left_ms: Date.now(), route: document.querySelector('[data-page]')?.getAttribute('data-page') ?? null, checked, events: probe.events, calls: probe.calls, errors: probe.errors });
    sessionStorage.setItem('__slashitProbePages', JSON.stringify(pages.slice(-3)));
  } catch (_) {}
});
window.__slashitProbe = probe;
return true;
"#;

const READ_PROBE: &str = r#"
const probe = window.__slashitProbe;
const identity = (node) => {
  if (!node || !node.closest) { return null; }
  const marked = node.closest('[data-testid]');
  return marked ? marked.getAttribute('data-testid') : 'tag:' + node.tagName.toLowerCase();
};
const all = (selector) => [...document.querySelectorAll(selector)];
const shown = (node) => { const r = node.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
const columns = document.querySelector('.snap-x.snap-mandatory');
const selected = document.querySelector('[data-testid^="rail-project-"].active');
return {
  probe: probe ? { installed_ms: probe.installed, events: probe.events, calls: probe.calls, errors: probe.errors } : null,
  earlier_pages: JSON.parse(sessionStorage.getItem('__slashitProbePages') || '[]'),
  route: document.querySelector('[data-page]')?.getAttribute('data-page') ?? null,
  ready_state: document.readyState,
  document_visible: document.visibilityState === 'visible',
  has_focus: document.hasFocus(),
  focused: identity(document.activeElement),
  scroll_y: Math.round(window.scrollY),
  columns_scroll_x: columns ? Math.round(columns.scrollLeft) : null,
  overlays: all('[role="dialog"], [data-testid*="modal"], [data-testid*="drawer"], [data-testid*="overlay"]').filter(shown).map(identity),
  checked: all('input:checked[data-testid], [aria-checked="true"][data-testid], [aria-pressed="true"][data-testid]').map(identity),
  selected_project: selected ? identity(selected) : null,
  mounted: {
    root: !!document.querySelector('[data-testid="sidebar"]'),
    board: !!document.querySelector('[data-testid="kanban-board"]'),
    cards: all('[data-testid="task-card"]').length,
  },
};
"#;

const PROBE_INSTALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Install the probe in the current page if it is not there. A page that cannot
/// take it is left alone: the record then says the probe was absent.
pub async fn ensure_probe(driver: &WebDriver) {
    // Short: it runs before real operations, and a hung renderer must not add a
    // whole client timeout in front of them.
    let install = driver.execute(INSTALL_PROBE, vec![]);
    let _ = crate::diagnostics::bounded_within(PROBE_INSTALL_TIMEOUT, install).await;
}

/// Read what the page and its probe hold, unsanitized. Pass it to
/// [`sanitize_page`] before it is written anywhere.
pub async fn read_page(driver: &WebDriver) -> Result<Value, String> {
    crate::diagnostics::bounded(driver.execute(READ_PROBE, vec![]))
        .await
        .map(|returned| returned.json().clone())
}

/// Rebuild a page reading field by field, so nothing the page added is copied.
pub fn sanitize_page(raw: &Value) -> Value {
    let id = |v: &Value| v.as_str().map(testid);
    let route = |v: &Value| {
        v.as_str().map(|r| {
            let known = frontend().literals.contains(r);
            if known { r } else { UNRECOGNIZED }.to_string()
        })
    };
    let number = |v: &Value| v.as_i64();
    let flag = |v: &Value| v.as_bool();
    let list = |v: &Value, item: &dyn Fn(&Value) -> Value| {
        let items = v.as_array().map(Vec::as_slice).unwrap_or_default();
        Value::Array(
            items
                .iter()
                .skip(items.len().saturating_sub(MAX_ITEMS))
                .map(item)
                .collect(),
        )
    };
    let reading = |probe: &Value| {
        json!({
            "installed_ms": number(&probe["installed_ms"]),
            "events": list(&probe["events"], &|e| json!({
                "type": e["type"].as_str().map(|t| one_of(t, &EVENTS)), "at_ms": number(&e["at_ms"]),
                "target": id(&e["target"]), "hit": id(&e["hit"]),
                "hit_inside_target": flag(&e["hit_inside_target"]),
                "key": e["key"].as_str().map(|k| one_of(k, &KEYS)), "trusted": flag(&e["trusted"]),
            })),
            "calls": list(&probe["calls"], &|c| json!({
                "command": c["command"].as_str().map(command), "start_ms": number(&c["start_ms"]),
                "end_ms": number(&c["end_ms"]), "ok": flag(&c["ok"]),
            })),
            "errors": {
                "window": number(&probe["errors"]["window"]),
                "rejection": number(&probe["errors"]["rejection"]),
                "console": number(&probe["errors"]["console"]),
            },
        })
    };
    let probe = if raw["probe"].is_object() { reading(&raw["probe"]) } else { Value::Null };
    let earlier = list(&raw["earlier_pages"], &|left| {
        let mut page = reading(left);
        page["left_ms"] = number(&left["left_ms"]).into();
        page["route"] = route(&left["route"]).into();
        page["checked"] = list(&left["checked"], &|v| id(v).into());
        page
    });
    let mut page = Map::new();
    page.insert("probe".into(), probe);
    page.insert("earlier_pages".into(), earlier);
    page.insert("route".into(), route(&raw["route"]).into());
    let ready = raw["ready_state"]
        .as_str()
        .map(|state| one_of(state, &READY_STATES));
    page.insert("ready_state".into(), ready.into());
    for key in ["focused", "selected_project"] {
        page.insert(key.into(), id(&raw[key]).into());
    }
    for key in ["document_visible", "has_focus"] {
        page.insert(key.into(), flag(&raw[key]).into());
    }
    for key in ["scroll_y", "columns_scroll_x"] {
        page.insert(key.into(), number(&raw[key]).into());
    }
    for key in ["overlays", "checked"] {
        page.insert(key.into(), list(&raw[key], &|v| id(v).into()));
    }
    page.insert(
        "mounted".into(),
        json!({
            "root": flag(&raw["mounted"]["root"]),
            "board": flag(&raw["mounted"]["board"]),
            "cards": number(&raw["mounted"]["cards"]),
        }),
    );
    Value::Object(page)
}

// --- where it ran ------------------------------------------------------------

/// The first dotted number in a version answer.
fn version_number(output: &str) -> Option<String> {
    output
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|part| part.trim_matches('.'))
        .find(|part| part.contains('.'))
        .map(word)
}

/// The output of a version query, giving up after a few seconds. The answers
/// read here are far smaller than a pipe's buffer.
fn output_of(program: &str, args: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while child.try_wait().ok()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Versions and runner identity. A value that cannot be read is null. Neither
/// driver reports its own version, so the WebKitGTK library's and Cargo's
/// installation record stand in.
pub fn environment() -> Value {
    let var = |name: &str| std::env::var(name).ok().map(|v| word(&v));
    let webkit = output_of("pkg-config", &["--modversion", "webkit2gtk-4.1"])
        .and_then(|out| version_number(&out));
    let driver = output_of("cargo", &["install", "--list"]).and_then(|out| {
        out.lines()
            .find(|line| line.starts_with("tauri-driver "))
            .and_then(version_number)
    });
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|v| word(v.trim()));
    json!({
        "harness": env!("CARGO_PKG_VERSION"),
        "webkit2gtk": webkit,
        "tauri_driver": driver,
        "kernel": kernel,
        "commit": var("GITHUB_SHA"),
        "run_id": var("GITHUB_RUN_ID"),
        "run_attempt": var("GITHUB_RUN_ATTEMPT"),
        "runner_os": var("RUNNER_OS"),
        "image_os": var("ImageOS"),
        "image_version": var("ImageVersion"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_record_that_could_not_be_written_is_reported_and_not_listed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let whole = session_record_path(dir.path(), "0-whole");
        write_session_record(&whole, &json!({ "session": "0-whole" })).expect("write");
        // A directory in the way makes the staged write fail for any user.
        let lost = session_record_path(dir.path(), "1-lost");
        std::fs::create_dir(dir.path().join("1-lost-failure-diagnostics.json.next"))
            .expect("block the staged name");
        write_session_record(&lost, &json!({})).expect_err("the write is blocked");

        assert!(!lost.exists(), "a failed write must leave no record");
        assert_eq!(
            std::fs::read_to_string(&whole).expect("record"),
            r#"{"session":"0-whole"}"#
        );
        assert!(!dir.path().join("0-whole-failure-diagnostics.json.next").exists());
        assert_eq!(
            session_records(dir.path()),
            (
                vec!["0-whole-failure-diagnostics.json".to_string()],
                vec!["1-lost-failure-diagnostics.json".to_string()],
            )
        );
    }

    #[test]
    fn data_in_a_test_id_is_not_copied() {
        assert_eq!(testid("task-card"), "task-card");
        assert_eq!(testid("rail-project-my-secret"), "rail-project-*");
        assert_eq!(testid("terminal-client name"), "terminal-*");
        assert_eq!(testid("row-3f2a9c11-aaaa"), "unrecognized");
        assert_eq!(testid("column-backlog"), "column-backlog");
        assert_eq!(testid("column-acme"), "column-*");
        assert_eq!(testid("acme"), "unrecognized");
        assert_eq!(testid("tag:button"), "tag:button");
        assert_eq!(testid("tag:acme-widget"), "tag:other");
        assert_eq!(testid("workspace-toggle"), "workspace-toggle");
        assert_eq!(testid("workspace-517afda8-a069-4e1f-98b5-da13cbdd813a"), "workspace-*");
        assert_eq!(testid("Fix the billing bug"), "unrecognized");
        assert_eq!(
            selector("[data-card-task-id=\"abc\"] [data-testid=\"task-card\"]"),
            "task-card"
        );
        assert_eq!(selector("#private-name"), "other_selector");
    }

    #[test]
    fn page_text_and_unknown_fields_never_reach_the_record() {
        let raw = json!({
            "route": "conversations",
            "title": "PRIVATE title",
            "focused": "PRIVATE prompt text",
            "checked": ["conversation-send-enter"],
            "probe": {
                "events": [{ "type": "keydown", "key": "Enter", "value": "PRIVATE" }],
                "calls": [{ "command": "send_message", "args": "PRIVATE", "start_ms": 5 }],
            },
            "earlier_pages": [{ "checked": ["conversation-send-enter"], "title": "PRIVATE" }],
        });
        let page = sanitize_page(&raw);
        assert!(!page.to_string().contains("PRIVATE"), "{page}");
        assert_eq!(page["checked"][0], "conversation-send-enter");
        assert_eq!(page["probe"]["events"][0]["key"], "Enter");
        assert_eq!(page["probe"]["calls"][0]["command"], "send_message");
        assert_eq!(page["probe"]["calls"][0]["end_ms"], Value::Null);
        assert_eq!(page["earlier_pages"][0]["checked"][0], "conversation-send-enter");
        assert_eq!(sanitize_page(&json!({}))["probe"], Value::Null);
    }

    #[test]
    fn an_unknown_short_name_is_withheld_wherever_the_page_offers_one() {
        let raw = json!({
            "route": "acme", "ready_state": "acme", "focused": "acme",
            "selected_project": "rail-project-acme", "checked": ["acme"], "overlays": ["tag:acme"],
            "mounted": { "root": "acme", "cards": "acme" },
            "probe": {
                "events": [{ "type": "acme", "key": "acme", "target": "acme", "hit": "acme" }],
                "calls": [{ "command": "acme" }],
            },
            "earlier_pages": [{ "route": "acme" }],
        });
        let page = sanitize_page(&raw).to_string();
        assert!(!page.contains("acme"), "{page}");
        assert_eq!(command("list_tasks"), "list_tasks");
        assert_eq!(command("preview_stack_supersession"), "preview_stack_supersession");
        let log = json!({ "event": "renderer_terminated", "at": "acme", "reason": "acme",
                          "backend": { "ipc": "acme" } });
        let events = renderer_terminations(&log.to_string(), &HashSet::new());
        assert!(!events[0].to_string().contains("acme"), "{events:?}");
    }

    #[test]
    fn page_lists_and_the_stage_log_are_bounded() {
        let many = vec![json!("task-card"); 500];
        let page = sanitize_page(&json!({ "overlays": many }));
        assert_eq!(page["overlays"].as_array().map(Vec::len), Some(MAX_ITEMS));

        let mut log = StageLog::new();
        for at_ms in 0..500 {
            let target = format!("row-{}", at_ms % 2);
            log.push(Stage { at_ms, action: "visible", target, ok: at_ms < 498, times: 1 });
        }
        let log = log.to_json();
        assert_eq!(log["timeline"].as_array().map(Vec::len), Some(MAX_ITEMS));
        assert_eq!(log["last_successful"]["at_ms"], 497);

        let mut polled = StageLog::new();
        for at_ms in 0..500 {
            polled.push(Stage { at_ms, action: "script", target: "window".into(), ok: true, times: 1 });
        }
        assert_eq!(polled.to_json()["timeline"][0]["times"], 500);
    }

    #[test]
    fn only_new_renderer_events_are_read_and_nothing_else_is_copied() {
        let event = |reason: &str| {
            json!({ "event": "renderer_terminated", "reason": reason, "note": "PRIVATE",
                    "backend": { "ipc": "responsive", "agent_runs": 1 } })
        };
        let log = format!("{}\n{}\nnot json\n", event("unknown"), event("crashed"));
        let seen = HashSet::from([event("unknown").to_string()]);
        let found = renderer_terminations(&log, &seen);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["reason"], "crashed");
        assert_eq!(found[0]["ipc"], "responsive");
        assert!(!found[0].to_string().contains("PRIVATE"));
    }

    #[test]
    fn a_rotated_renderer_log_does_not_hide_a_new_event() {
        let event = |reason: &str| {
            format!("{}\n", json!({ "event": "renderer_terminated", "reason": reason }))
        };
        let dir = std::env::temp_dir().join(format!("slashit-rotation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let path = dir.join("renderer.jsonl");
        std::fs::write(&path, event("unknown").repeat(3)).expect("log");
        let seen = renderer_log(&path).lines().map(str::to_string).collect();

        std::fs::rename(&path, dir.join("renderer.jsonl.1")).expect("rotate");
        std::fs::write(&path, event("crashed")).expect("new log");
        let found = renderer_terminations(&renderer_log(&path), &seen);
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["reason"], "crashed");
    }

    #[test]
    fn a_driver_error_becomes_words_and_a_status() {
        let lost = "Status: 500\nCould not parse element info: session deleted because of page \
                    crash or hang at /home/someone";
        assert_eq!(
            error_words(lost),
            ["page_crash_or_hang", "session_lost", "unparseable_element"]
        );
        assert_eq!(http_status(lost), Some(500));
        assert_eq!(error_words("stale element reference"), ["stale_element"]);
        assert_eq!(error_words("boom /home/someone"), ["other"]);
        assert_eq!(http_status("no status here"), None);
    }

    #[test]
    fn versions_and_log_lines_are_reduced_to_numbers() {
        assert_eq!(version_number("WebKitGTK 2.48.1 (x)"), Some("2.48.1".into()));
        assert_eq!(version_number("no version"), None);
        let markers = log_markers("web process crashed: /home/a\nall fine\n");
        assert_eq!(markers["crash"], 1);
        assert_eq!(markers["lines"], 2);
    }
}
