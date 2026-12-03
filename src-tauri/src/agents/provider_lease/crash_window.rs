//! Crash-window harness for the provider-lease launch protocol.
//!
//! A launcher process, which is this test binary re-executed, runs the
//! production launch sequence (lease acquire, intent, spawn, record
//! verification) and pauses at one boundary. The harness then:
//!
//! 1. captures the identity of the child that exists at that boundary, while the
//!   launcher is still its parent;
//! 2. SIGKILLs the launcher;
//! 3. judges the lease and the child's group while the child lives;
//! 4. SIGKILLs the child, after checking its pid, command line and group;
//! 5. judges the lease again.
//!
//! Every signal goes to a pid the harness captured and verified, never to a pid
//! read from the lease record. Waits are bounded.
//!
//! This is process-crash evidence only. It says nothing about physical power-loss
//! durability, because a killed process leaves the page cache intact.

use super::crash_seam::{arm_child_stage, publish_ready};
use super::{acquire, exact_attempt_evidence, prove_absent, recorded_group, Attempt, ExactAttemptEvidence};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The test path of the launcher. The harness re-executes the test binary with it.
const LAUNCHER: &str = "agents::provider_lease::crash_window::launcher_fixture";
/// The launch identity used by every scenario.
const ATTEMPT: Attempt = Attempt {
    id: 7,
    nonce: 0x5107,
};
const BOUND: Duration = Duration::from_secs(20);

/// The launcher. Run only by the harness, through the environment; in a normal run
/// it returns at once.
#[test]
fn launcher_fixture() {
    let Ok(point) = std::env::var("SLASHIT_CRASH_POINT") else {
        return;
    };
    let lease_path = PathBuf::from(std::env::var("SLASHIT_CRASH_LEASE").expect("lease path"));
    let ready = PathBuf::from(std::env::var("SLASHIT_CRASH_READY").expect("ready path"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut lease = acquire(&lease_path)
            .expect("acquire")
            .expect("the lease is free");
        lease.bind_attempt(ATTEMPT);
        super::crash_seam::parent_point("after_acquire", None);
        if let Some(stage) = point.strip_prefix("child:") {
            arm_child_stage(stage.parse().expect("child stage"));
            publish_ready(&ready, 0);
        }
        let mut command = tokio::process::Command::new("sleep");
        command.arg("600");
        let launched = crate::acp::v1::process::launch_supervised(
            &mut command,
            Some(&lease),
            Box::new(()),
            |command| crate::process_tree::start(command),
            // The authority must outlive this function, or dropping it ends the child.
            std::mem::forget,
        );
        // Only reached when no pause point stopped the launcher.
        panic!("the launcher returned without pausing: launched = {}", launched.is_ok());
    });
}

/// A launcher and the processes the harness has captured and may signal.
struct Run {
    _dir: tempfile::TempDir,
    lease: PathBuf,
    ready: PathBuf,
    launcher: Child,
    /// Captured children with the command-line fragment that identifies them.
    owned: Vec<(u32, &'static str)>,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.launcher.kill();
        let _ = self.launcher.try_wait();
        for &(pid, needle) in &self.owned {
            if matches_identity(pid, needle, None) {
                kill(pid);
            }
        }
    }
}

fn start_launcher(point: &str) -> Run {
    let dir = tempfile::tempdir().expect("tempdir");
    let lease = dir.path().join("lease");
    let ready = dir.path().join("ready");
    let launcher = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", LAUNCHER, "--nocapture", "--test-threads=1"])
        .env("SLASHIT_CRASH_POINT", point)
        .env("SLASHIT_CRASH_LEASE", &lease)
        .env("SLASHIT_CRASH_READY", &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the launcher");
    Run {
        _dir: dir,
        lease,
        ready,
        launcher,
        owned: Vec::new(),
    }
}

/// Waits, bounded, for the readiness file and returns its content.
fn wait_for_ready(path: &Path) -> String {
    let deadline = Instant::now() + BOUND;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            return text;
        }
        assert!(Instant::now() < deadline, "no readiness file at {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `(ppid, state, command line)` of a process, or `None` when it cannot be read.
fn proc_stat(pid: u32) -> Option<(u32, char, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.rfind(')')? + 2..];
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()?
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    Some((ppid, state, cmdline))
}

/// Whether the process exists and has not exited (a zombie has already closed its
/// descriptors, so it no longer holds the lease).
fn alive(pid: u32) -> bool {
    matches!(proc_stat(pid), Some((_, state, _)) if state != 'Z' && state != 'X')
}

/// Whether `pid` still has the identity the harness captured: its command line
/// contains `needle`, and, when given, its parent is `parent`. A process that is
/// its own group leader is also required, so a reused pid is not mistaken for ours.
fn matches_identity(pid: u32, needle: &str, parent: Option<u32>) -> bool {
    let Some((ppid, state, cmdline)) = proc_stat(pid) else {
        return false;
    };
    if state == 'Z' || state == 'X' {
        return false;
    }
    if parent.is_some_and(|expected| ppid != expected) {
        return false;
    }
    cmdline.contains(needle) && unsafe { libc::getpgid(pid as i32) } == pid as i32
}

/// Finds the one child of `parent` whose command line contains `needle`, bounded.
/// Call it while the parent is still alive, before the parent is interrupted.
fn capture_child(parent: u32, needle: &str) -> u32 {
    let deadline = Instant::now() + BOUND;
    loop {
        let found: Vec<u32> = std::fs::read_dir("/proc")
            .expect("read /proc")
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| matches_identity(*pid, needle, Some(parent)))
            .collect();
        assert!(found.len() <= 1, "more than one child of {parent}: {found:?}");
        if let Some(&child) = found.first() {
            return child;
        }
        assert!(Instant::now() < deadline, "no child of {parent} matched {needle}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends SIGKILL to `pid`. Callers verify the identity first.
fn kill(pid: u32) {
    // Safety: `pid` was captured and verified by the harness, not read from a record.
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

/// Waits, bounded, until `pid` has exited or become a zombie.
fn wait_until_dead(pid: u32) {
    let deadline = Instant::now() + BOUND;
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} did not exit after SIGKILL");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// SIGKILLs the launcher and waits, bounded, for it to exit.
fn kill_launcher(run: &mut Run) {
    run.launcher.kill().expect("kill the launcher");
    let deadline = Instant::now() + BOUND;
    while run.launcher.try_wait().expect("poll the launcher").is_none() {
        assert!(Instant::now() < deadline, "the launcher did not exit after SIGKILL");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Ends a captured child, after checking its identity. Returns once it is gone.
fn end_child(run: &mut Run, pid: u32, needle: &'static str, parent: Option<u32>) {
    assert!(
        matches_identity(pid, needle, parent),
        "pid {pid} no longer has the captured identity; refusing to signal it"
    );
    kill(pid);
    wait_until_dead(pid);
    run.owned.push((pid, needle));
}

/// The lease judgement while the lock may be held, and after the child is gone.
struct Judgement {
    evidence: ExactAttemptEvidence,
    absent: Result<(), String>,
}

fn judge(lease: &Path) -> Judgement {
    Judgement {
        evidence: exact_attempt_evidence(lease, ATTEMPT),
        absent: prove_absent(lease),
    }
}

/// Processes in process group `group`, as `pid state ppid command` lines.
fn group_members(group: u32) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut members = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 2..].split_whitespace();
        let state = fields.next().unwrap_or("?");
        let _ppid = fields.next();
        if fields.next().and_then(|pgrp| pgrp.parse::<u32>().ok()) == Some(group) {
            let (ppid, _, cmdline) = proc_stat(pid).unwrap_or((0, '?', String::new()));
            members.push(format!("pid {pid} state {state} ppid {ppid} command {cmdline:?}"));
        }
    }
    members
}

/// Processes holding `lease` open, which is where a copied lock descriptor would show.
fn lease_holders(lease: &Path) -> Vec<u32> {
    let Ok(target) = std::fs::canonicalize(lease) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                fds.flatten()
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|link| link == target))
            })
        })
        .collect()
}

/// Diagnostic only, run when absence is not confirmed after the child is gone. It
/// records the recorded group, every member of that group, every holder of the
/// lease, and `prove_absent` again after a short and a longer pause. It changes
/// no assertion and no timeout. A transient reading and a persistent one point to
/// different causes, which is why both are printed.
fn report_unconfirmed_absence(lease: &Path, reason: &str) {
    let group = recorded_group(lease);
    eprintln!("crash_window: absence not confirmed: {reason}");
    eprintln!("crash_window: recorded group {group:?}, members {:?}", group.map(group_members));
    eprintln!("crash_window: lease holders {:?}", lease_holders(lease));
    for pause in [Duration::from_millis(50), Duration::from_secs(2)] {
        std::thread::sleep(pause);
        eprintln!("crash_window: prove_absent after {pause:?}: {:?}", prove_absent(lease));
        eprintln!("crash_window: members after {pause:?}: {:?}", group.map(group_members));
    }
}

/// Whether a new launch would be admitted, that is, whether the lock is free.
/// The lease it returns is dropped at once.
fn admitted(lease: &Path) -> bool {
    matches!(acquire(lease), Ok(Some(_)))
}

/// Whether a launch is refused because the lock is held.
fn refused(lease: &Path) -> bool {
    match acquire(lease) {
        Ok(None) => true,
        Err(error) => error.kind() == std::io::ErrorKind::WouldBlock,
        Ok(Some(_)) => false,
    }
}

/// Ordered marks of one interruption, printed only when its admission is refused.
/// Each mark records the elapsed time and the captured child's state then, which
/// gives the order of spawn, exit, zombie and reap as the harness saw it.
struct Timeline {
    start: Instant,
    marks: Vec<String>,
}

impl Timeline {
    fn start() -> Self {
        Self {
            start: Instant::now(),
            marks: Vec::new(),
        }
    }

    fn mark(&mut self, label: &str, child: u32) {
        let state = proc_stat(child).map_or_else(
            || "gone".to_string(),
            |(ppid, state, _)| format!("state {state} ppid {ppid}"),
        );
        self.marks
            .push(format!("{:>10.3?} {label}: child {child} {state}", self.start.elapsed()));
    }
}

/// What one acquire attempt on the lease returns, for the diagnostic. A successful
/// attempt drops its lease at once, as `admitted` does.
fn acquire_outcome(lease: &Path) -> String {
    match acquire(lease) {
        Ok(Some(_)) => "succeeded".to_string(),
        Ok(None) => "returned no lease".to_string(),
        Err(error) => format!("failed with {:?}: {error}", error.kind()),
    }
}

/// One process holding a descriptor to the lease. A fork that has not yet exec'd
/// shares its parent's command line, so `pre_exec_copy` is true for a process
/// whose image is still the harness's and whose parent is the harness.
fn describe_holder(pid: u32, lease: &Path, harness: u32, harness_image: Option<&str>) -> String {
    let target = std::fs::canonicalize(lease).ok();
    let fds: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|fd| std::fs::read_link(fd.path()).ok() == target)
        .map(|fd| fd.file_name().to_string_lossy().into_owned())
        .collect();
    let (ppid, state, cmdline) = proc_stat(pid).unwrap_or((0, '?', String::new()));
    let pgid = unsafe { libc::getpgid(pid as i32) };
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let pre_exec_copy = ppid == harness && harness_image == Some(cmdline.as_str());
    format!(
        "pid {pid} ppid {ppid} pgid {pgid} state {state} comm {:?} fds {fds:?} pre_exec_copy {pre_exec_copy} command {cmdline:?}",
        comm.trim()
    )
}

/// Diagnostic only, run when a launch is refused after the child is gone and its
/// group judged empty. It records the acquire result and reason, the lease inode,
/// the `/proc/locks` entries for that inode, and every process holding a
/// descriptor to the lease, at once and after two pauses. A reading that clears
/// points to a transient holder; one that persists points to a holder that stays.
/// It changes no assertion and no timeout.
fn report_refused_admission(lease: &Path, context: &str, timeline: &Timeline) {
    let harness = std::process::id();
    let harness_image = proc_stat(harness).map(|(_, _, cmdline)| cmdline);
    eprintln!("crash_window: {context}: admission refused; harness pid {harness}");
    for mark in &timeline.marks {
        eprintln!("crash_window: {context}: timeline {mark}");
    }
    let inode = std::fs::metadata(lease).ok();
    eprintln!(
        "crash_window: {context}: lease (device, inode, links) {:?}",
        inode.as_ref().map(|meta| (meta.dev(), meta.ino(), meta.nlink()))
    );
    eprintln!("crash_window: {context}: first acquire {}", acquire_outcome(lease));
    // A holder can be gone within microseconds, so the scan runs continuously for a
    // bounded window and records each holder and lock owner at its first and last
    // sighting. It never calls `acquire`, so it adds no lock of its own.
    let ino = inode.as_ref().map(|meta| meta.ino().to_string());
    let started = Instant::now();
    let mut holders: Vec<(u32, Duration, Duration, String)> = Vec::new();
    let mut locks: Vec<(String, Duration, Duration)> = Vec::new();
    while started.elapsed() < Duration::from_secs(2) {
        let now = started.elapsed();
        for pid in lease_holders(lease) {
            match holders.iter_mut().find(|(seen, ..)| *seen == pid) {
                Some(entry) => entry.2 = now,
                None => {
                    let text = describe_holder(pid, lease, harness, harness_image.as_deref());
                    eprintln!("crash_window: {context}: {now:>10.3?} holder first seen {text}");
                    holders.push((pid, now, now, text));
                }
            }
        }
        if let Some(ino) = &ino {
            for line in std::fs::read_to_string("/proc/locks").unwrap_or_default().lines() {
                let matches = line.split_whitespace().nth(5).and_then(|field| field.rsplit(':').next());
                if matches != Some(ino.as_str()) {
                    continue;
                }
                match locks.iter_mut().find(|(text, ..)| text == line) {
                    Some(entry) => entry.2 = now,
                    None => {
                        eprintln!("crash_window: {context}: {now:>10.3?} /proc/locks first seen {line}");
                        locks.push((line.to_string(), now, now));
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    for (pid, first, last, text) in &holders {
        eprintln!("crash_window: {context}: holder pid {pid} first {first:?} last {last:?}: {text}");
    }
    eprintln!("crash_window: {context}: final acquire {}", acquire_outcome(lease));
}

// ---- Parent interruptions -----------------------------------------------------

/// Interrupted after the lease was acquired and before any intent was written.
/// No provider can have started, and the lease holds no intent.
#[test]
fn crash_window_parent_after_acquire() {
    let mut run = start_launcher("after_acquire");
    wait_for_ready(&run.ready);
    kill_launcher(&mut run);
    let judged = judge(&run.lease);
    assert!(
        matches!(judged.evidence, ExactAttemptEvidence::Unproven(_)),
        "an empty lease must not be NeverExecuted: {:?}",
        judged.evidence
    );
    judged.absent.expect("an empty lease with the lock free is absent");
    assert!(admitted(&run.lease), "the lock is free after the launcher died");
}

/// Interrupted after the intent was durably written, before the spawn. The launch
/// never executed, and the exact-attempt evidence says so.
#[test]
fn crash_window_parent_after_intent_before_spawn() {
    let mut run = start_launcher("after_intent");
    assert_eq!(wait_for_ready(&run.ready), "0", "no child exists before the spawn");
    kill_launcher(&mut run);
    let judged = judge(&run.lease);
    assert_eq!(judged.evidence, ExactAttemptEvidence::NeverExecuted);
    judged.absent.expect("an intent with no child is absent");
    assert!(admitted(&run.lease));
}

/// Interrupted after the spawn returned and the child executed, before the
/// parent verified the child's group record. The child is captured first, then the
/// launcher is killed, so the child is orphaned and still runs.
#[test]
fn crash_window_parent_after_spawn_before_verify() {
    let mut timeline = Timeline::start();
    let mut run = start_launcher("after_spawn");
    let child: u32 = wait_for_ready(&run.ready).trim().parse().expect("child pid");
    assert!(child > 0, "the child exists after the spawn");
    timeline.mark("child published by the launcher", child);
    let launcher = run.launcher.id();
    assert!(matches_identity(child, "sleep 600", Some(launcher)), "captured the expected child");
    run.owned.push((child, "sleep 600"));

    kill_launcher(&mut run);
    timeline.mark("launcher killed and reaped", child);
    assert!(alive(child), "the orphaned child survives its parent");

    let live = judge(&run.lease);
    assert!(
        matches!(live.evidence, ExactAttemptEvidence::Unproven(_)),
        "a live group record must not read as NeverExecuted: {:?}",
        live.evidence
    );
    assert!(live.absent.is_err(), "the group is live, so absence must not be proven");
    assert!(refused(&run.lease), "the live child keeps the lease, so a new launch is refused");

    end_child(&mut run, child, "sleep 600", None);
    timeline.mark("child killed and no longer alive", child);
    let dead = judge(&run.lease);
    timeline.mark("absence judged", child);
    assert!(matches!(dead.evidence, ExactAttemptEvidence::Unproven(_)));
    dead.absent.expect("the group is empty once the child is killed");
    let admitted_now = admitted(&run.lease);
    if !admitted_now {
        timeline.mark("admission refused", child);
        report_refused_admission(&run.lease, "parent_after_spawn_before_verify", &timeline);
    }
    assert!(admitted_now, "the lock is free once the child is gone and its group is empty");
}

// ---- Child interruptions ------------------------------------------------------

/// Runs a child interruption. The child pauses at `stage` inside `pre_exec`, the
/// harness captures it while the launcher is alive, kills the launcher first, and
/// then kills the child. Returns the judgements while alive and after death.
fn child_interruption(stage: u8) -> (Run, Judgement, Judgement, bool) {
    let point = format!("child:{stage}");
    let mut run = start_launcher(&point);
    wait_for_ready(&run.ready);
    let child = capture_child(run.launcher.id(), "launcher_fixture");
    assert!(
        matches_identity(child, "launcher_fixture", Some(run.launcher.id())),
        "captured the paused child"
    );
    let launcher = run.launcher.id();
    kill_launcher(&mut run);
    assert!(alive(child), "the paused child survives its parent");
    assert!(matches_identity(child, "launcher_fixture", None), "the captured child is still ours");

    let live = judge(&run.lease);
    assert!(live.absent.is_err(), "stage {stage}: a live child holds the lock, so absence is refused");
    assert!(refused(&run.lease), "stage {stage}: a live child keeps the lease");

    end_child(&mut run, child, "launcher_fixture", None);
    let dead = judge(&run.lease);
    if let Err(reason) = &dead.absent {
        report_unconfirmed_absence(&run.lease, reason);
    }
    let admitted_after = admitted(&run.lease);
    if !admitted_after {
        report_refused_admission(&run.lease, &format!("child_stage_{stage}"), &Timeline::start());
    }
    let _ = launcher;
    (run, live, dead, admitted_after)
}

/// Killed in `pre_exec` before it records its identity. The launcher wrote the
/// intent before the spawn, so the record still says the launch never executed.
#[test]
fn crash_window_child_before_identity_recording() {
    let (_run, live, dead, admitted_after) = child_interruption(1);
    assert!(matches!(live.evidence, ExactAttemptEvidence::Unproven(_)));
    assert_eq!(dead.evidence, ExactAttemptEvidence::NeverExecuted);
    dead.absent.expect("no group was recorded and the child is gone");
    assert!(admitted_after);
}

/// Killed after the record was written, before its fdatasync. The process crash
/// leaves the written bytes in the page cache, so the group is recorded.
#[test]
fn crash_window_child_during_recording_and_sync() {
    let (run, live, dead, admitted_after) = child_interruption(2);
    assert!(matches!(live.evidence, ExactAttemptEvidence::Unproven(_)));
    assert!(matches!(dead.evidence, ExactAttemptEvidence::Unproven(_)));
    assert!(recorded_group(&run.lease).is_some(), "the group record is on disk");
    dead.absent.expect("the recorded group is empty once the child is gone");
    assert!(admitted_after);
}

/// Killed after the record was durably synchronized and before exec. The record
/// names the child's group, which is now empty.
#[test]
fn crash_window_child_after_durable_record_before_exec() {
    let (run, live, dead, admitted_after) = child_interruption(3);
    assert!(matches!(live.evidence, ExactAttemptEvidence::Unproven(_)));
    assert!(matches!(dead.evidence, ExactAttemptEvidence::Unproven(_)));
    assert!(recorded_group(&run.lease).is_some(), "the group record is durable");
    dead.absent.expect("the recorded group is empty once the child is gone");
    assert!(admitted_after);
}
