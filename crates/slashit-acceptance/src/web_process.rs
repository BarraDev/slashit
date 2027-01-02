// SPDX-License-Identifier: MPL-2.0
//! How a web process died: the signal, the stack and what it wrote to stderr.
//!
//! The application is the web process's parent, so only it is told the wait
//! status, and WebKit passes on no more than "crashed". The harness is an
//! ancestor of both, which lets it trace the web process without privileges
//! (also under Yama's default `ptrace_scope = 1`). A tracer is told how its
//! tracee ended before the parent is, `SIGKILL` included.
//!
//! The stack comes from the core dump, when the system leaves one: a file named
//! by an absolute `core_pattern` (what CI sets) or `systemd-coredump`.
//!
//! Tracing stops the process briefly at each signal it receives, which the
//! tracer passes straight on. It can shift the timing of a race.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::diagnostics;
use crate::process;

/// How often the group is searched for a web process not yet traced. One that
/// dies sooner than this after starting can be missed.
const FIND: Duration = Duration::from_millis(50);
/// How long a process that is gone has to be reported by its tracer.
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `systemd-coredump` has to store a core.
const CORE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the debugger has to read a core.
const DEBUGGER_TIMEOUT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(200);

const MAX_SIGNALS: usize = 5;
const MAX_FRAMES: usize = 40;
const MAX_STDERR_LINES: usize = 20;
const MAX_STDERR_BYTES: u64 = 64 * 1024;

/// Signals a crash arrives as. Some are also handled and survived (JavaScript
/// uses `SIGSEGV`), so only the wait status says which one ended the process.
const FAULTS: [i32; 7] = [
    libc::SIGSEGV,
    libc::SIGABRT,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGTRAP,
    libc::SIGSYS,
];

/// Lines of stderr that say something about a process ending.
const STDERR_MARKERS: [&str; 14] = [
    "WebProcess",
    "WebKit",
    "CRASH",
    "ASSERTION",
    "SHOULD NEVER",
    "FATAL",
    "CRITICAL",
    "ERROR",
    "Segmentation",
    "terminate called",
    "double free",
    "corrupted",
    "stack smashing",
    "GBM",
];

fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        other => return format!("signal {other}"),
    };
    name.to_string()
}

#[derive(Debug, Clone, PartialEq)]
enum End {
    Signal { number: i32, core_dumped: bool },
    Exit(i32),
}

/// One executable mapping of the process.
#[derive(Debug, Clone)]
struct Mapping {
    start: u64,
    end: u64,
    offset: u64,
    module: String,
}

#[derive(Debug, Default, Clone)]
struct Watched {
    pid: i32,
    started: u64,
    attached: bool,
    attach_error: Option<String>,
    executable: PathBuf,
    stderr_is_provider_log: bool,
    log_from: u64,
    log_to: u64,
    signals: VecDeque<Value>,
    mappings: Vec<Mapping>,
    end: Option<End>,
    lived_ms: u64,
    /// The tracer has nothing more to add.
    done: bool,
}

#[derive(Debug, Default)]
struct Shared {
    watched: Mutex<Vec<Watched>>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Vec<Watched>> {
        self.watched.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update(&self, index: usize, change: impl FnOnce(&mut Watched)) {
        change(&mut self.lock()[index]);
        self.changed.notify_all();
    }
}

/// Watches every web process of one session's process group.
#[derive(Debug)]
pub struct Capture {
    shared: Arc<Shared>,
    provider_log: PathBuf,
}

/// What a session's failure record says about its web processes.
pub struct Deaths {
    /// Publishable: signals, function and module names, sanitized stderr.
    pub records: Vec<Value>,
    /// The same, for the test output.
    pub summary: String,
    /// The processes that are accounted for.
    pub pids: HashSet<i32>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // The tracers end with their processes.
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl Capture {
    /// Watch the web processes of group `pgid`, now and later. `provider_log`
    /// is where the group's stderr goes.
    pub fn start(pgid: i32, provider_log: PathBuf) -> Self {
        let shared = Arc::new(Shared::default());
        let capture = Self {
            shared: Arc::clone(&shared),
            provider_log: provider_log.clone(),
        };
        std::thread::spawn(move || {
            let mut seen = HashSet::new();
            while !shared.stop.load(Ordering::Relaxed) {
                for found in process::renderers(pgid) {
                    if found.state != 'Z' && seen.insert((found.pid, found.started)) {
                        watch(&shared, found.pid, found.started, &provider_log);
                    }
                }
                std::thread::sleep(FIND);
            }
        });
        capture
    }

    /// The web processes that have ended, with everything that can still be
    /// learned about each. Blocks while a core dump is stored and read; the
    /// full stack, stderr and core are left in `dir` under `prefix`.
    pub fn deaths(&self, dir: &Path, prefix: &str) -> Deaths {
        let watched = {
            let deadline = Instant::now() + REPORT_TIMEOUT;
            let mut watched = self.shared.lock();
            // A process that is gone but not yet reported is about to be.
            while watched.iter().any(|w| !w.done && !running(w.pid, w.started)) {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                watched = self
                    .shared
                    .changed
                    .wait_timeout(watched, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            watched.clone()
        };
        let mut deaths = Deaths {
            records: Vec::new(),
            summary: String::new(),
            pids: HashSet::new(),
        };
        for process in watched {
            let gone = !running(process.pid, process.started);
            if !process.done && !gone {
                continue;
            }
            let record = self.record(&process, dir, prefix);
            deaths.summary.push_str(&summarize(&record));
            if process.end.is_some() {
                deaths.pids.insert(process.pid);
            }
            deaths.records.push(record);
        }
        deaths
    }

    fn record(&self, process: &Watched, dir: &Path, prefix: &str) -> Value {
        let base = format!("{prefix}-web-process-{}", process.pid);
        let end = match &process.end {
            Some(End::Signal { number, core_dumped }) => json!({
                "signal": signal_name(*number),
                "number": number,
                "core_dumped": core_dumped,
            }),
            Some(End::Exit(code)) => json!({ "exit_code": code }),
            None => Value::Null,
        };
        let (core, stack) = match process.end {
            Some(End::Signal {
                core_dumped: true, ..
            }) => read_core(process, dir, &base),
            Some(End::Signal { number, .. }) if number == libc::SIGKILL => {
                ("none: SIGKILL leaves no core".to_string(), Vec::new())
            }
            Some(_) => (
                "none: the kernel dumped no core (see RLIMIT_CORE and core_pattern)".to_string(),
                Vec::new(),
            ),
            None => ("unknown".to_string(), Vec::new()),
        };

        let to = if process.end.is_some() {
            process.log_to
        } else {
            u64::MAX
        };
        let stderr = slice(&self.provider_log, process.log_from, to);
        if let Err(error) = std::fs::write(dir.join(format!("{base}-stderr.txt")), &stderr) {
            eprintln!("[acceptance] could not write the web process's stderr: {error}");
        }

        json!({
            "pid": process.pid,
            "traced": process.attached,
            "attach_error": process.attach_error,
            "lived_ms": process.lived_ms,
            "end": end,
            "fault_signals": process.signals,
            "core": core,
            "stack": stack,
            // The provider log holds the whole process tree's output, so this
            // keeps only the lines that name this process or look like a crash.
            "stderr": telling_lines(&stderr, process.pid),
            "stderr_goes_to_provider_log": process.stderr_is_provider_log,
        })
    }
}

fn summarize(record: &Value) -> String {
    let end = &record["end"];
    let how = if let Some(signal) = end["signal"].as_str() {
        format!("was killed by {signal}")
    } else if let Some(code) = end["exit_code"].as_i64() {
        format!("exited with code {code}")
    } else {
        format!(
            "is gone and its end was not observed ({})",
            record["attach_error"].as_str().unwrap_or("no report")
        )
    };
    let mut text = format!(
        "\n  web process {} {how} after {} ms; core: {}",
        record["pid"],
        record["lived_ms"],
        record["core"].as_str().unwrap_or("unknown"),
    );
    for signal in record["fault_signals"].as_array().into_iter().flatten() {
        text.push_str(&format!("\n    received {signal}"));
    }
    for frame in record["stack"].as_array().into_iter().flatten() {
        text.push_str(&format!("\n    {}", frame.as_str().unwrap_or_default()));
    }
    for line in record["stderr"].as_array().into_iter().flatten() {
        text.push_str(&format!("\n    stderr: {}", line.as_str().unwrap_or_default()));
    }
    text
}

fn running(pid: i32, started: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let (_, tail) = stat.rsplit_once(')')?;
            let mut fields = tail.split_whitespace();
            let state = fields.next()?;
            let start: u64 = fields.nth(18)?.parse().ok()?;
            Some(start == started && state != "Z")
        })
        .unwrap_or(false)
}

fn length(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// Bytes `from..to` of the log, the last [`MAX_STDERR_BYTES`] of them.
fn slice(path: &Path, from: u64, to: u64) -> String {
    let to = to.min(length(path));
    let from = from.max(to.saturating_sub(MAX_STDERR_BYTES)).min(to);
    let mut bytes = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        if file.seek(SeekFrom::Start(from)).is_ok() {
            let _ = file.take(to - from).read_to_end(&mut bytes);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn telling_lines(stderr: &str, pid: i32) -> Vec<String> {
    let own = format!(":{pid})");
    let mut lines: Vec<String> = stderr
        .lines()
        .filter(|line| line.contains(&own) || STDERR_MARKERS.iter().any(|m| line.contains(m)))
        .map(diagnostics::shown)
        .collect();
    lines.split_off(lines.len().saturating_sub(MAX_STDERR_LINES))
}

// --- Tracing ----------------------------------------------------------------

/// Trace `pid` from a thread of its own. The kernel takes trace requests only
/// from the thread that attached, and `__WNOTHREAD` keeps that thread's waits
/// away from every other child of the harness.
fn watch(shared: &Arc<Shared>, pid: i32, started: u64, provider_log: &Path) {
    let index = {
        let mut watched = shared.lock();
        watched.push(Watched {
            pid,
            started,
            executable: std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default(),
            stderr_is_provider_log: std::fs::read_link(format!("/proc/{pid}/fd/2"))
                .is_ok_and(|target| {
                    std::fs::canonicalize(provider_log).is_ok_and(|log| log == target)
                }),
            log_from: length(provider_log),
            ..Watched::default()
        });
        watched.len() - 1
    };
    let shared = Arc::clone(shared);
    let provider_log = provider_log.to_path_buf();
    std::thread::spawn(move || {
        let since = Instant::now();
        match attach(pid) {
            Ok(()) => {
                shared.update(index, |w| w.attached = true);
                follow(&shared, index, pid, since, &provider_log);
            }
            Err(error) => shared.update(index, |w| {
                w.attach_error = Some(format!("could not trace it: {error}"));
            }),
        }
        shared.update(index, |w| w.done = true);
    });
}

fn trace_request(request: libc::c_uint, tid: i32, data: usize) -> std::io::Result<()> {
    // SAFETY: none of the requests made here writes to this process's memory;
    // `data` is a signal number or an option mask.
    let result = unsafe {
        libc::ptrace(
            request,
            tid,
            std::ptr::null_mut::<c_void>(),
            data as *mut c_void,
        )
    };
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Seize every thread of `pid`. Threads started from then on are traced too.
fn attach(pid: i32) -> std::io::Result<()> {
    let options = libc::PTRACE_O_TRACECLONE as usize;
    trace_request(libc::PTRACE_SEIZE, pid, options)?;
    let mut seized = HashSet::from([pid]);
    loop {
        let mut new = false;
        for entry in std::fs::read_dir(format!("/proc/{pid}/task"))?.flatten() {
            let Some(tid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if seized.insert(tid) {
                new = true;
                // It may have ended, or already be traced as a new clone.
                let _ = trace_request(libc::PTRACE_SEIZE, tid, options);
            }
        }
        if !new {
            return Ok(());
        }
    }
}

/// Pass every signal on until the process is gone.
fn follow(shared: &Shared, index: usize, pid: i32, since: Instant, provider_log: &Path) {
    loop {
        let mut status = 0;
        // SAFETY: `status` is a valid out-pointer.
        let tid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL | libc::__WNOTHREAD) };
        if tid == -1 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
            // The leader is reported once every other thread has been.
            if tid == pid {
                let end = if libc::WIFSIGNALED(status) {
                    End::Signal {
                        number: libc::WTERMSIG(status),
                        core_dumped: libc::WCOREDUMP(status),
                    }
                } else {
                    End::Exit(libc::WEXITSTATUS(status))
                };
                let log_to = length(provider_log);
                shared.update(index, |w| {
                    w.end = Some(end);
                    w.log_to = log_to;
                    w.lived_ms = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
                });
            }
            continue;
        }
        if !libc::WIFSTOPPED(status) {
            continue;
        }
        let signal = libc::WSTOPSIG(status);
        let event = status >> 16;
        // Fails only for a thread that has died meanwhile, which the next wait
        // reports.
        let _ = if event == libc::PTRACE_EVENT_STOP {
            let stopping = [libc::SIGSTOP, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU];
            if stopping.contains(&signal) {
                trace_request(libc::PTRACE_LISTEN, tid, 0)
            } else {
                trace_request(libc::PTRACE_CONT, tid, 0)
            }
        } else if event != 0 {
            trace_request(libc::PTRACE_CONT, tid, 0)
        } else {
            if FAULTS.contains(&signal) {
                note_fault(shared, index, pid, tid, signal);
            }
            trace_request(libc::PTRACE_CONT, tid, signal as usize)
        };
    }
}

/// Keep what can only be read while the process is still there.
fn note_fault(shared: &Shared, index: usize, pid: i32, tid: i32, signal: i32) {
    // SAFETY: an all-zero `siginfo_t` is a valid value for the kernel to fill.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is the out-pointer this request writes one `siginfo_t` to.
    let read = unsafe {
        libc::ptrace(
            libc::PTRACE_GETSIGINFO,
            tid,
            std::ptr::null_mut::<c_void>(),
            &mut info as *mut libc::siginfo_t,
        )
    } != -1;
    let mappings = mappings(pid);
    let mut fault = json!({ "signal": signal_name(signal) });
    if read {
        fault["si_code"] = info.si_code.into();
        // A positive code is the kernel's, for a fault at an address;
        // otherwise a process sent it.
        if info.si_code > 0 {
            // SAFETY: a kernel-raised fault signal carries an address.
            let address = unsafe { info.si_addr() } as u64;
            fault["fault_address"] = format!("{address:#x}").into();
            fault["address_in"] = module_offset(&mappings, address).into();
        } else {
            // SAFETY: a signal sent by a process carries its pid.
            fault["sender_pid"] = unsafe { info.si_pid() }.into();
        }
    }
    shared.update(index, |w| {
        if w.signals.len() == MAX_SIGNALS {
            w.signals.pop_front();
        }
        w.signals.push_back(fault);
        w.mappings = mappings;
    });
}

fn mappings(pid: i32) -> Vec<Mapping> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default();
    maps.lines().filter_map(parse_mapping).collect()
}

fn parse_mapping(line: &str) -> Option<Mapping> {
    let mut fields = line.split_whitespace();
    let (start, end) = fields.next()?.split_once('-')?;
    if !fields.next()?.contains('x') {
        return None;
    }
    let offset = u64::from_str_radix(fields.next()?, 16).ok()?;
    let module = fields.nth(2)?.rsplit('/').next()?.to_string();
    Some(Mapping {
        start: u64::from_str_radix(start, 16).ok()?,
        end: u64::from_str_radix(end, 16).ok()?,
        offset,
        module,
    })
}

/// `module+0xoffset`, which `addr2line` resolves on a machine with symbols.
fn module_offset(mappings: &[Mapping], address: u64) -> Option<String> {
    let found = mappings
        .iter()
        .find(|m| (m.start..m.end).contains(&address))?;
    Some(format!(
        "{}+{:#x}",
        found.module,
        address - found.start + found.offset
    ))
}

// --- Core dumps -------------------------------------------------------------

/// Where the core of `process` is, waiting for it to be stored.
fn locate_core(process: &Watched, dir: &Path, base: &str) -> Result<PathBuf, String> {
    let pattern = std::fs::read_to_string("/proc/sys/kernel/core_pattern")
        .map_err(|e| format!("core_pattern is unreadable ({e})"))?;
    let pattern = pattern.trim();
    if pattern.starts_with('|') {
        if !pattern.contains("systemd-coredump") {
            return Err("piped to a handler this harness cannot read".into());
        }
        let core = dir.join(format!("{base}.core"));
        let deadline = Instant::now() + CORE_TIMEOUT;
        loop {
            let dumped = Command::new("coredumpctl")
                .arg(format!("--output={}", core.display()))
                .args(["dump", &process.pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("could not run coredumpctl ({e})"))?;
            if dumped.success() {
                return Ok(core);
            }
            if Instant::now() >= deadline {
                return Err("systemd-coredump stored none in time".into());
            }
            std::thread::sleep(POLL);
        }
    }
    // A core file is complete by the time the process is reported dead.
    let uses_pid = std::fs::read_to_string("/proc/sys/kernel/core_uses_pid")
        .is_ok_and(|value| value.trim() != "0");
    let path = core_file(pattern, uses_pid, process.pid)
        .ok_or("core_pattern is not a path this harness can resolve")?;
    if path.is_file() {
        Ok(path)
    } else {
        Err("no file where core_pattern puts it".into())
    }
}

/// The file a `core_pattern` names for `pid`, if it is an absolute path with no
/// other specifier. Unless the pattern has `%p`, `core_uses_pid` adds the pid.
fn core_file(pattern: &str, uses_pid: bool, pid: i32) -> Option<PathBuf> {
    let pid = pid.to_string();
    let mut path = pattern.replace("%p", &pid).replace("%P", &pid);
    if uses_pid && !pattern.contains("%p") {
        path.push('.');
        path.push_str(&pid);
    }
    (path.starts_with('/') && !path.contains('%')).then(|| PathBuf::from(path))
}

/// A word on the core's fate, and the crashing thread's frames.
fn read_core(process: &Watched, dir: &Path, base: &str) -> (String, Vec<String>) {
    let core = match locate_core(process, dir, base) {
        Ok(core) => core,
        Err(why) => return (format!("dumped, but {why}"), Vec::new()),
    };
    let output_path = dir.join(format!("{base}-stack.txt"));
    match debugger(&process.executable, &core, &output_path) {
        Ok(output) => {
            let frames = frames(&output, &process.mappings);
            if frames.is_empty() {
                ("dumped; gdb read no frames from it".into(), frames)
            } else {
                ("dumped and read".into(), frames)
            }
        }
        Err(why) => (format!("dumped, but {why}"), Vec::new()),
    }
}

fn debugger(executable: &Path, core: &Path, output_path: &Path) -> Result<String, String> {
    let output = std::fs::File::create(output_path)
        .map_err(|e| format!("its stack could not be written ({e})"))?;
    let errors = output
        .try_clone()
        .map_err(|e| format!("its stack could not be written ({e})"))?;
    let mut child = Command::new("gdb")
        .args(["--batch", "-nx", "-iex", "set debuginfod enabled off"])
        // Loading a core prints a frame of its own, ahead of the backtrace.
        .args(["-ex", &format!("echo {BACKTRACE}\\n"), "-ex", "bt"])
        .args(["-ex", "thread apply all bt 12"])
        .arg(executable)
        .arg(core)
        .env_remove("DEBUGINFOD_URLS")
        .stdin(Stdio::null())
        .stdout(Stdio::from(output))
        .stderr(Stdio::from(errors))
        .spawn()
        .map_err(|e| format!("gdb could not be run ({e})"))?;
    let deadline = Instant::now() + DEBUGGER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("gdb did not finish in time".into());
            }
        }
    }
    std::fs::read(output_path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .map_err(|e| format!("its stack could not be read ({e})"))
}

/// Printed before the backtraces.
const BACKTRACE: &str = "=== backtrace ===";

/// The first backtrace in gdb's output, as function and module names only:
/// arguments can hold the process's data, and paths name the machine.
fn frames(output: &str, mappings: &[Mapping]) -> Vec<String> {
    let mut frames = Vec::new();
    let after_marker = output.lines().skip_while(|line| *line != BACKTRACE);
    for line in after_marker.skip_while(|line| !line.starts_with("#0 ")) {
        let Some(rest) = line.strip_prefix('#') else {
            if line.starts_with("Thread ") {
                break;
            }
            continue;
        };
        let Some((number, mut rest)) = rest.split_once(' ') else {
            continue;
        };
        // `thread apply` starts over at frame 0.
        if number == "0" && !frames.is_empty() {
            break;
        }
        rest = rest.trim_start();
        let mut address = None;
        if let Some((hex, after)) = rest.split_once(" in ") {
            if let Some(hex) = hex.strip_prefix("0x") {
                address = u64::from_str_radix(hex, 16).ok();
                rest = after;
            }
        }
        let function = rest.split(" (").next().unwrap_or(rest);
        let module = address
            .and_then(|address| module_offset(mappings, address))
            .or_else(|| {
                // A frame with no symbol file names its library either way.
                let (_, path) = rest
                    .rsplit_once(" from ")
                    .or_else(|| rest.rsplit_once(" at "))?;
                let name = path.rsplit('/').next()?;
                name.contains(".so").then(|| name.to_string())
            });
        frames.push(match module {
            Some(module) => format!("#{number} {function} ({module})"),
            None => format!("#{number} {function}"),
        });
        if frames.len() == MAX_FRAMES {
            break;
        }
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_traced_process_reports_the_signal_that_ended_it_and_its_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("provider.log");
        std::fs::write(&log, "before it was watched\n").unwrap();
        let file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        // It writes its stderr when told to, so that happens after the watch.
        let mut child = Command::new("sh")
            .args(["-c", "read go; echo 'ERROR: /home/x/y broke' >&2; kill -TERM $$"])
            .stdin(Stdio::piped())
            .stderr(Stdio::from(file))
            .spawn()
            .expect("start a shell");
        let pid = child.id() as i32;
        let started = process::snapshot_of(pid).expect("the shell's start time");
        let capture = Capture {
            shared: Arc::default(),
            provider_log: log.clone(),
        };
        watch(&capture.shared, pid, started, &log);
        {
            let mut watched = capture.shared.lock();
            while !watched[0].attached && !watched[0].done {
                watched = capture.shared.changed.wait(watched).unwrap();
            }
            assert!(watched[0].attached, "{:?}", watched[0].attach_error);
        }
        drop(child.stdin.take());
        let mut watched = capture.shared.lock();
        while !watched[0].done {
            watched = capture.shared.changed.wait(watched).unwrap();
        }
        drop(watched);
        // The tracer has reaped it, being in the same process as its parent.
        let _ = child.wait();

        let deaths = capture.deaths(dir.path(), "0-unit");
        let record = &deaths.records[0];
        assert_eq!(record["end"]["signal"], "SIGTERM", "{record}");
        assert_eq!(record["stderr"], json!(["ERROR: <path> broke"]), "{record}");
        assert_eq!(record["stderr_goes_to_provider_log"], true);
        assert!(deaths.pids.contains(&pid));
        assert!(deaths.summary.contains("was killed by SIGTERM"), "{}", deaths.summary);
    }

    #[test]
    fn a_core_file_is_named_as_the_kernel_names_it() {
        let named = |pattern, uses_pid| core_file(pattern, uses_pid, 7);
        assert_eq!(named("/c/core.%p", true), Some("/c/core.7".into()));
        assert_eq!(named("/c/core.%P", true), Some("/c/core.7.7".into()));
        assert_eq!(named("/c/core", false), Some("/c/core".into()));
        assert_eq!(named("core", true), None);
        assert_eq!(named("/c/core.%e", false), None);
    }

    #[test]
    fn frames_keep_names_and_offsets_but_no_arguments_or_paths() {
        let mappings = [parse_mapping(
            "7f0000000000-7f0000100000 r-xp 00001000 fd:00 1 /usr/lib/libweb.so.0",
        )
        .expect("an executable mapping")];
        let output = "Core was generated by `x'.\n\
            #0  0x00007f0000000010 in ?? () from /usr/lib/libc.so.6\n\
            === backtrace ===\n\
            #0  0x00007f0000000010 in raise () from /usr/lib/libc.so.6\n\
            #1  WebKit::fail (secret=\"token\") at /build/x.cpp:1\n\
            #2  0x00007f1000000000 in ?? () at /home/u/lib/other.so\n\
            \nThread 2 (LWP 3):\n#0  0x0000000000000001 in idle ()\n";
        assert_eq!(
            frames(output, &mappings),
            [
                "#0 raise (libweb.so.0+0x1010)",
                "#1 WebKit::fail",
                "#2 ?? (other.so)",
            ]
        );
    }
}
