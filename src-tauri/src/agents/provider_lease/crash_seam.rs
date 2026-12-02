//! Test-only pause points for the crash-window harness. Compiled only for tests,
//! so no production build contains them.
//!
//! The child pause runs inside `pre_exec`, between fork and exec. It uses only
//! an atomic load and `nanosleep`, which are async-signal-safe, and it allocates
//! nothing. It never returns: the harness ends the paused child with SIGKILL.
//! The parent pause publishes a readiness file and then sleeps, so the harness
//! can read the identity of a child it has started before it interrupts the
//! parent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// The child stage at which the next `pre_exec` pauses; 0 means none.
static CHILD_STAGE: AtomicU8 = AtomicU8::new(0);

/// Arms the child to pause at `stage` (1 before identity recording, 2 after the
/// record write and before its sync, 3 after the durable sync and before exec).
pub(crate) fn arm_child_stage(stage: u8) {
    CHILD_STAGE.store(stage, Ordering::SeqCst);
}

/// Called from `pre_exec`. Pauses forever when `stage` is the armed stage.
pub(crate) fn child_stage(stage: u8) {
    if CHILD_STAGE.load(Ordering::SeqCst) != stage {
        return;
    }
    loop {
        let interval = libc::timespec {
            tv_sec: 3600,
            tv_nsec: 0,
        };
        // Safety: nanosleep has no effect on memory the caller owns besides
        // the interval, which is on the stack.
        unsafe {
            libc::nanosleep(&interval, std::ptr::null_mut());
        }
    }
}

/// Publishes the readiness file: the harness reads the pid of the child that the
/// launch has created, or 0 when none exists yet.
pub(crate) fn publish_ready(ready: &std::path::Path, pid: u32) {
    let temporary = PathBuf::from(format!("{}.tmp", ready.display()));
    std::fs::write(&temporary, pid.to_string()).expect("write the readiness file");
    std::fs::rename(&temporary, ready).expect("publish the readiness file");
}

/// Pauses the parent at `name` when the harness asked for that point. The pause
/// publishes the child pid (if any) and then blocks until the harness kills it.
pub(crate) fn parent_point(name: &str, child: Option<u32>) {
    let Ok(wanted) = std::env::var("SLASHIT_CRASH_POINT") else {
        return;
    };
    if wanted != name {
        return;
    }
    let Ok(ready) = std::env::var("SLASHIT_CRASH_READY") else {
        return;
    };
    publish_ready(std::path::Path::new(&ready), child.unwrap_or(0));
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
