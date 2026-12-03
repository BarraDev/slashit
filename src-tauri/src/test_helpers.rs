// SPDX-License-Identifier: MPL-2.0
//! Test helper utilities
//! Common test fixtures and utilities for backend testing

use crate::domain::{
    SecuritySeverity, Task, TaskCategory, TaskComplexity, TaskImpact, TaskPhase, TaskPriority,
    TaskStatus,
};
use chrono::Utc;
pub use uuid::Uuid;

/// The one process-global lock for every `--lib` unit test that mutates
/// process-wide `PATH` to install a fake command shim (a fixture `claude` or
/// `gh` binary at the front of `PATH`).
///
/// `PATH` belongs to the whole test *process*, not to any one module. Before
/// this lock existed, `queue::executor`'s review-lifecycle tests and
/// `commands::pr`'s repo-level PR-creation tests each guarded their own PATH
/// mutation with a private, module-local `static PATH_LOCK` of the same
/// name. Two distinct `Mutex`es do not serialize against each other, so
/// under default `cargo test` thread parallelism a thread running one
/// module's fixture install/restore could interleave with the other
/// module's, corrupting whichever one restored `PATH` last.
///
/// Concretely reproduced (see the Unit 5C2 corrective report): with both
/// suites running in the same default-parallel `cargo test -p slashit-ui
/// --lib` process,
/// `commands::pr::tests::repo_level_pr_creation::bulk_create_prs_applies_the_same_contract_as_create_pr`
/// escaped its own `MockGh` and reached the developer's real `gh` binary
/// (observed failure: `gh failed: none of the git remotes configured for
/// this repository point to a known GitHub host`), and
/// `queue::executor::tests::review_lifecycle::a_running_fix_agent_can_be_stopped_safely`
/// spawned something other than its own fixture script and never observed
/// its pidfile being written (`fixture never wrote its pid file; the
/// blocking role was never reached`).
///
/// Every test in this crate that mutates process-global `PATH` (or removes
/// it) to install a fake command must acquire this lock -- not a private
/// one -- before saving/mutating `PATH`, and must not release it until
/// `PATH` has been fully restored to what it was before the mutation
/// (typically by holding the guard for the test's whole body, so an owning
/// fixture's `Drop` impl runs and restores `PATH` before the lock itself is
/// released).
///
/// `#[cfg(test)]`: this is compiled only when building the crate's own unit
/// test binary (`cargo test -p slashit-ui --lib`), never into the release
/// artifact -- unlike the rest of this module, which stays uncfg'd so the
/// separate integration-test binaries under `tests/` can link it too.
#[cfg(test)]
pub static PATH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// `PATH` replaced for as long as this value lives, with every
/// invocation of the fake programs it installs recorded in `log`.
///
/// Holds [`crate::test_helpers::PATH_LOCK`] itself, so `PATH` is restored
/// before the lock is released no matter how the test ends.
#[cfg(all(test, unix))]
pub struct FakeProgram {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
    log: std::path::PathBuf,
    saved_path: Option<std::ffi::OsString>,
}

/// Where [`FakeProgram::without`] puts the directories standing in for
/// `PATH` entries. A shadow is never removed while this process runs: a
/// program a test that does not take [`PATH_LOCK`] started while `PATH` named
/// it (a `git` shell script looking up `sed`, say) may still be resolving
/// programs there after the test that made it has finished. Deleting it then
/// made such runs fail with "command not found" on machines where a hidden
/// program shares a directory with everything else (`wt` in `/usr/bin`).
///
/// The root is reclaimed when the process is gone, not before: at normal exit
/// by an `atexit` handler (a static is never dropped), and after a crash by
/// the next process to claim a root. See [`ShadowRoot`].
#[cfg(all(test, unix))]
static SHADOW_ROOT: std::sync::LazyLock<ShadowRoot> = std::sync::LazyLock::new(|| {
    let root =
        ShadowRoot::claim(&shadow_parent(&std::env::temp_dir())).expect("claim the shadow root");
    let _ = EXIT_ROOT.set(root.path().to_path_buf());
    // Safety: `reclaim_at_exit` is a plain `extern "C"` function that
    // touches no state but `EXIT_ROOT`, set above.
    unsafe {
        libc::atexit(reclaim_at_exit);
    }
    root
});

#[cfg(all(test, unix))]
static EXIT_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

#[cfg(all(test, unix))]
extern "C" fn reclaim_at_exit() {
    if let Some(root) = EXIT_ROOT.get() {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The directory under `base` holding every process's [`ShadowRoot`],
/// private to the current user.
#[cfg(all(test, unix))]
fn shadow_parent(base: &std::path::Path) -> std::path::PathBuf {
    // Safety: `geteuid` has no preconditions.
    base.join(format!("slashit-test-shadows-{}", unsafe {
        libc::geteuid()
    }))
}

/// A directory of `PATH` shadows owned by one test process.
///
/// Liveness is an exclusive `flock` on `.alive` inside the root, held for as
/// long as the process lives. The kernel drops it when the process ends, for
/// any reason, so a lock that can be taken proves the owner is gone; unlike a
/// recorded PID it cannot be confused by PID reuse. The descriptor is
/// close-on-exec, so children never keep a dead owner's root looking alive.
///
/// [`ShadowRoot::claim`] first removes every root under `parent` whose owner
/// is gone. Claiming and reaping run under one lock on `parent/.registry`,
/// so a root that is still being created is never mistaken for a stale one.
/// Only direct children named `root-*`, that are real directories owned by
/// the current user, are removed, and `remove_dir_all` unlinks symlinks
/// without following them, so nothing outside the root is touched.
#[cfg(all(test, unix))]
struct ShadowRoot {
    path: std::path::PathBuf,
    _alive: std::fs::File,
}

#[cfg(all(test, unix))]
impl ShadowRoot {
    fn claim(parent: &std::path::Path) -> std::io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        // Safety: `geteuid` has no preconditions.
        let me = unsafe { libc::geteuid() };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let meta = std::fs::symlink_metadata(parent)?;
        if !meta.is_dir() || meta.uid() != me {
            return Err(std::io::Error::other(format!(
                "{} is not a directory owned by the current user",
                parent.display()
            )));
        }
        let registry = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(parent.join(".registry"))?;
        registry.lock()?;
        for entry in std::fs::read_dir(parent)?.flatten() {
            let owned = entry.file_name().to_string_lossy().starts_with("root-")
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && entry.metadata().is_ok_and(|m| m.uid() == me);
            if !owned {
                continue;
            }
            let owner_gone = match std::fs::File::open(entry.path().join(".alive")) {
                Ok(alive) => alive.try_lock().is_ok(),
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            };
            if owner_gone {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let path = parent.join(format!(
            "root-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&path)?;
        let alive = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path.join(".alive"))?;
        alive.lock()?;
        Ok(ShadowRoot {
            path,
            _alive: alive,
        })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(all(test, unix))]
impl FakeProgram {
    /// Take `PATH` over, with `entries` after the fake programs' own
    /// directory.
    async fn take_path(
        entries: impl FnOnce(&Option<std::ffi::OsString>) -> Vec<std::path::PathBuf>,
    ) -> Self {
        let lock = crate::test_helpers::PATH_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("invocations.log");
        let saved_path = std::env::var_os("PATH");
        let mut path = vec![dir.path().to_path_buf()];
        path.extend(entries(&saved_path));
        let new_path = std::env::join_paths(path).expect("join PATH");
        // Safety: serialized via PATH_LOCK, held by this value and
        // released only after `Drop` has restored PATH.
        unsafe {
            std::env::set_var("PATH", new_path);
        }
        FakeProgram {
            _lock: lock,
            dir,
            log,
            saved_path,
        }
    }

    /// An executable `name` at the front of `PATH`. `body` runs after
    /// the invocation has been logged, in whatever directory the caller
    /// spawned it from.
    pub async fn install(name: &str, body: &str) -> Self {
        let fake = Self::take_path(|saved| {
            saved
                .as_ref()
                .map(|p| std::env::split_paths(p).collect())
                .unwrap_or_default()
        })
        .await;
        fake.add(name, body);
        fake
    }

    /// The current `PATH` with the programs in `hidden` taken off it, so
    /// that they are absent whether or not this machine has them installed.
    ///
    /// Everything else stays reachable, because tests that do not take
    /// [`PATH_LOCK`] still run meanwhile and spawn whatever they need: a
    /// directory holding a hidden program is replaced by one that links
    /// every other entry in it.
    pub async fn without(hidden: &[&str]) -> Self {
        let shadows = SHADOW_ROOT.path().join(uuid::Uuid::new_v4().to_string());
        Self::take_path(|saved| {
            let Some(saved) = saved else {
                return Vec::new();
            };
            path_entries_without(saved, hidden, &shadows)
        })
        .await
    }

    /// Where `name` is on the `PATH` this value replaced, which no other
    /// test could have been changing while it was read: the program a fake
    /// can hand the calls it does not intercept to.
    pub fn original(&self, name: &str) -> Option<std::path::PathBuf> {
        let saved = self.saved_path.as_ref()?;
        std::env::split_paths(saved)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    }

    /// Install one more fake program `name` beside the others.
    pub fn add(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let program = self.dir.path().join(name);
        let script = format!(
            "#!/bin/sh\nprintf '%s %s\\n' {name:?} \"$*\" >> {:?}\n{body}\n",
            self.log
        );
        // The script is written by a short-lived child, not by this process.
        // A descriptor this process holds open for writing is inherited by
        // any thread's fork until that child execs, and executing the script
        // then fails with ETXTBSY.
        let written = std::process::Command::new("/bin/sh")
            .env_clear()
            .arg("-c")
            .arg(r#"printf '%s' "$1" > "$2""#)
            .arg("sh")
            .arg(&script)
            .arg(&program)
            .status()
            .expect("run sh to write fake program");
        assert!(written.success(), "writing fake program failed: {written}");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake program");
    }

    pub fn invocations(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// How many times `name` was launched. Each launch logs one line that
    /// starts with the program name, followed by its arguments. A substring
    /// count would also match the arguments, such as a `--settings` value that
    /// contains `claudeMdExcludes`.
    pub fn launches(&self, name: &str) -> usize {
        let prefix = format!("{name} ");
        self.invocations().lines().filter(|line| line.starts_with(&prefix)).count()
    }
}

/// A name no other publication in this process is using, in the
/// destination's own directory -- where the finished publication has to be
/// built, because `std::fs::rename` is atomic only within one filesystem.
/// The destination's own file name, distinguished by this process's id and a
/// per-process counter, also keeps two publications to the same directory
/// from colliding. A process that died before cleaning up leaves its
/// temporaries behind -- invisible clutter under names only publications
/// use -- and cannot be mistaken for another's.
#[cfg(unix)]
fn publication_scratch(path: &std::path::Path, tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "script".into());
    name.push(format!(
        ".{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    path.with_file_name(name)
}

/// A temporary file removed when this value drops, however the guarded
/// function ends -- error return or panic alike. The removal's own failure
/// is not reported: the caller learns of the step that failed, and a
/// leftover is at worst clutter under a name only publications use.
#[cfg(unix)]
struct RemoveOnDrop(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write `body` to `path` as an executable script that another process can run.
///
/// The bytes are copied in by a short-lived `/bin/cp` child, not written by
/// this process. A descriptor this process holds open for writing is copied
/// into any child another test thread forks before that child execs, and
/// `execve` of the file then fails with `ETXTBSY` (errno 26). The copy's
/// writer lives only in `cp`, which has exited before this returns. The source
/// file is never executed, so writing it in-process is safe. Tests that need a
/// fake program call this instead of writing and running one themselves.
///
/// The publication itself is prepared out of the way and moved into place
/// atomically: the copy lands in a uniquely named temporary file beside the
/// destination, receives its final mode, and only the finished copy is
/// renamed onto `path`. Until that rename, whatever stands at `path` -- a
/// plain script, a symbolic link to a script elsewhere, or a hard link
/// sharing an entry's inode -- is untouched, so a failed copy, mode change
/// or rename cannot truncate, remove or corrupt the previous script, and the
/// temporaries of the failed attempt are removed. The rename replaces the
/// entry itself, so the publication follows no destination symlink and
/// rewrites no file another link shares: both keep saying what they said
/// before, and the published entry has an inode of its own.
/// Diagnostic for the intermittent `NotFound` when a test re-executes its own
/// binary. Runs only on the failure path, so passing runs keep their timing.
/// Returns the panic message: the executable's path and state, the working
/// directory, `/proc/self/exe`, and the spawn error.
pub fn reexec_failure(site: &str, error: &std::io::Error) -> String {
    let exe = std::env::current_exe();
    let exe_state = match &exe {
        Ok(path) => format!("path={} metadata={:?}", path.display(), std::fs::metadata(path).map(|m| (m.len(), m.is_file()))),
        Err(e) => format!("current_exe error={e}"),
    };
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|e| format!("error={e}"));
    let proc_exe = std::fs::read_link("/proc/self/exe").map(|p| p.display().to_string()).unwrap_or_else(|e| format!("error={e}"));
    format!("re-execution failed at {site}: {error} (kind={:?}, raw_os_error={:?}); {exe_state}; cwd={cwd}; /proc/self/exe={proc_exe}", error.kind(), error.raw_os_error())
}

#[cfg(unix)]
pub fn write_executable(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let source = RemoveOnDrop(publication_scratch(path, "source"));
    let staged = RemoveOnDrop(publication_scratch(path, "staged"));
    std::fs::write(&source.0, body)
        .unwrap_or_else(|error| panic!("could not write {}: {error}", source.0.display()));
    // A failed step must leave no temporary of its own behind for the next
    // fixture using the same directory, must not touch what stands at the
    // destination, and must report the failing step's own error, not the
    // cleanup's.
    let copied = std::process::Command::new("/bin/cp")
        .arg(&source.0)
        .arg(&staged.0)
        .status();
    match copied {
        Ok(status) if status.success() => {}
        Ok(status) => panic!("could not create {}: {status}", staged.0.display()),
        // `/bin/cp` not being runnable is also a failed publication.
        Err(error) => panic!("could not create {}: {error}", staged.0.display()),
    }
    std::fs::set_permissions(&staged.0, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("could not make {} executable: {error}", staged.0.display()));
    std::fs::rename(&staged.0, path)
        .unwrap_or_else(|error| panic!("could not rename {} into place: {error}", path.display()));
}

#[cfg(all(test, unix))]
mod executable_fixture_tests {
    use super::{write_executable, UnwritableDir};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    const SCRIPT: &str = "#!/bin/sh\nexit 0\n";

    /// A child forked now and parked in `pre_exec` until released. Until it
    /// execs it holds a copy of every descriptor this process had open at the
    /// fork, which is how a write descriptor reaches a forked child.
    struct PendingFork {
        release: UnixStream,
        spawner: std::thread::JoinHandle<std::io::Result<Child>>,
    }

    impl PendingFork {
        /// Returns once the child has forked and reached `pre_exec`.
        fn start() -> Self {
            let (mut ready_rx, ready_tx) = UnixStream::pair().unwrap();
            let (release, gate) = UnixStream::pair().unwrap();
            let mut command = Command::new("/bin/true");
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            // Runs in the forked child, before exec. It only reads and writes
            // sockets that are already open.
            unsafe {
                command.pre_exec(move || {
                    let _ = (&ready_tx).write(&[1]);
                    let mut byte = [0u8; 1];
                    let _ = (&gate).read(&mut byte);
                    Ok(())
                });
            }
            let spawner = std::thread::spawn(move || command.spawn());
            ready_rx.read_exact(&mut [0u8; 1]).unwrap();
            Self { release, spawner }
        }

        fn finish(mut self) {
            self.release.write_all(&[1]).unwrap();
            let mut child = self.spawner.join().unwrap().expect("spawn the pending child");
            assert!(child.wait().unwrap().success());
        }
    }

    /// The in-process write that `write_executable` replaced. The write
    /// descriptor is still open when the fork happens, so the forked child
    /// holds it, and executing the file fails with ETXTBSY.
    #[test]
    fn a_script_written_in_process_is_busy_while_a_fork_holds_it_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gh");
        let mut open = File::create(&path).unwrap();
        open.write_all(SCRIPT.as_bytes()).unwrap();
        open.set_permissions(std::fs::Permissions::from_mode(0o755)).unwrap();
        let pending = PendingFork::start();
        let err = Command::new(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(26), "expected ETXTBSY, got {err}");
        drop(open);
        pending.finish();
    }

    #[test]
    fn write_executable_publishes_a_script_that_runs_while_a_fork_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gh");
        let pending = PendingFork::start();
        write_executable(&path, SCRIPT);
        let status = Command::new(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .expect("the published script must be executable");
        assert!(status.success());
        assert_eq!(
            entries(dir.path()),
            vec!["gh".to_string()],
            "no temporary survives the publication"
        );
        pending.finish();
    }

    /// What a directory holds, sorted, for assertions that are about the
    /// absence or presence of entries rather than their order.
    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("list the directory")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A publication over an existing script replaces it with the complete
    /// new content: the rename moves a fully written file, so `path` never
    /// shows a partial publication, and the previous content is not
    /// truncated in place on the way there.
    #[test]
    fn a_replacement_publishes_the_complete_new_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture");
        write_executable(&path, "#!/bin/sh\necho first\n");
        write_executable(&path, SCRIPT);

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            SCRIPT,
            "the replacement published all of its content"
        );
        let status = Command::new(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .expect("the replaced script must be executable");
        assert!(status.success());
    }

    /// A publication whose preparation fails leaves the previous script
    /// exactly as it stood: every step before the rename works on uniquely
    /// named temporaries, so a directory without write permission defeats
    /// the publication before anything at `path` is touched.
    #[test]
    fn a_failed_publication_leaves_the_previous_script_intact() {
        // Root ignores the write bit this test relies on, so it has no
        // reproduction for a publication defeated by permissions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("argued-away");
        write_executable(&path, "#!/bin/sh\necho previous\n");
        // Restores write access on drop, including when an assertion below
        // unwinds, so `tempdir`'s cleanup never meets a read-only directory.
        let _unwritable = UnwritableDir::new(dir.path()).expect("the directory still accepts writes");

        let message = std::panic::catch_unwind(|| write_executable(&path, SCRIPT))
            .expect_err("a directory without write permission defeats the publication")
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            message.contains("could not write"),
            "the failing step's own error is reported, not the cleanup: {message}"
        );
        assert_eq!(
            entries(dir.path()),
            vec!["argued-away".to_string()],
            "the failed publication leaves no temporary behind"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\necho previous\n",
            "the failed publication never touched what stands there"
        );
        assert!(
            std::fs::metadata(&path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0),
            "what stands there is still executable"
        );
    }

    /// A publication can prepare for a destination it cannot replace -- here
    /// a directory -- and fails at the rename with the temporaries cleaned
    /// up and what stands at the destination untouched.
    #[test]
    fn a_publication_that_cannot_rename_leaves_no_temporaries_behind() {
        let dir = tempfile::tempdir().unwrap();
        let occupied = dir.path().join("occupied");
        std::fs::create_dir(&occupied).expect("occupy the destination with a directory");

        let message = std::panic::catch_unwind(|| write_executable(&occupied, SCRIPT))
            .expect_err("a directory cannot be replaced by the rename")
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            message.contains("could not rename"),
            "the rename's own error is reported, not the cleanup: {message}"
        );
        assert_eq!(
            entries(dir.path()),
            vec!["occupied".to_string()],
            "no temporary survives the failed publication"
        );
        assert!(
            std::fs::metadata(&occupied).is_ok_and(|meta| meta.is_dir()),
            "what stands at the destination is untouched"
        );
    }

    /// A publication replaces a hard link at its destination rather than
    /// writing through it: the rename gives the entry a fresh inode, so the
    /// file another link shares keeps what it said.
    #[test]
    fn a_published_entry_replaces_a_hard_link_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = dir.path().join("sibling");
        std::fs::write(&sibling, "stale\n").unwrap();
        let occupied = dir.path().join("occupied");
        std::fs::hard_link(&sibling, &occupied).unwrap();

        write_executable(&occupied, SCRIPT);

        assert_eq!(
            std::fs::metadata(&occupied).unwrap().nlink(),
            1,
            "the published entry shares its inode with nothing"
        );
        assert_eq!(std::fs::read_to_string(&occupied).unwrap(), SCRIPT);
        assert_eq!(
            std::fs::read_to_string(&sibling).unwrap(),
            "stale\n",
            "the other hard link's file is untouched"
        );
    }

    /// A publication replaces a symlink at its destination rather than
    /// rewriting the file it points at: the rename moves the entry itself,
    /// so nothing follows the link.
    #[test]
    fn a_published_entry_replaces_a_symlink_instead_of_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("checked-in");
        std::fs::write(&target, "stale\n").unwrap();
        let occupied = dir.path().join("occupied");
        std::os::unix::fs::symlink(&target, &occupied).unwrap();

        write_executable(&occupied, SCRIPT);

        assert!(
            std::fs::symlink_metadata(&occupied)
                .is_ok_and(|meta| !meta.file_type().is_symlink()),
            "the entry is a file of its own now"
        );
        assert_eq!(std::fs::read_to_string(&occupied).unwrap(), SCRIPT);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "stale\n",
            "the symlink's target is untouched"
        );
    }
}

/// The entries of `path` with the programs in `hidden` taken off them: a
/// directory holding a hidden program is replaced by one under `shadows`
/// that links every other entry in it, so everything else stays reachable,
/// for this test and for tests that do not take [`PATH_LOCK`] and run
/// meanwhile.
#[cfg(all(test, unix))]
pub fn path_entries_without(
    path: &std::ffi::OsStr,
    hidden: &[&str],
    shadows: &std::path::Path,
) -> Vec<std::path::PathBuf> {
    std::env::split_paths(path)
        .enumerate()
        .map(|(i, dir)| {
            if !hidden.iter().any(|name| dir.join(name).exists()) {
                return dir;
            }
            let shadow = shadows.join(i.to_string());
            std::fs::create_dir_all(&shadow).expect("shadow dir");
            for entry in std::fs::read_dir(&dir).expect("read PATH dir").flatten() {
                let name = entry.file_name();
                if !hidden.iter().any(|h| name == std::ffi::OsStr::new(h)) {
                    let _ = std::os::unix::fs::symlink(entry.path(), shadow.join(&name));
                }
            }
            shadow
        })
        .collect()
}

#[cfg(all(test, unix))]
impl Drop for FakeProgram {
    fn drop(&mut self) {
        // Safety: PATH_LOCK is still held; `_lock` drops after this.
        unsafe {
            match &self.saved_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// A directory that refuses new files for as long as this value lives, with
/// what is already in it left readable.
///
/// Makes a durable write fail for real, through the ordinary code path,
/// while the last good file stays on disk to compare against. The atomic
/// write creates its temporary file beside the target, which a directory
/// without write permission refuses.
#[cfg(all(test, unix))]
pub struct UnwritableDir(std::path::PathBuf);

#[cfg(all(test, unix))]
impl UnwritableDir {
    /// Take write permission away from `dir`. `None`, with the permission
    /// given back, when the directory still accepts a file anyway -- as it
    /// does for root, who ignores permission bits -- so a caller can skip a
    /// test that could not prove anything.
    pub fn new(dir: &std::path::Path) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))
            .expect("take write permission away");
        let guard = Self(dir.to_path_buf());
        let probe = dir.join(".write-probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(probe);
            return None;
        }
        Some(guard)
    }
}

#[cfg(all(test, unix))]
impl Drop for UnwritableDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// The IPC server, reachable from the integration tests.
///
/// `tests/ipc_integration.rs` is a separate crate, so it can only name items
/// that are public *and* reachable from the crate root. Re-exporting here means
/// the tests keep working whatever `lib.rs` decides about the visibility of the
/// `ipc` module itself.
pub use crate::ipc::{serve, IpcContext, IpcServer};

/// `root`'s whole subtree as (path, bytes), sorted — the shape a "this read
/// wrote nothing" test needs to compare a directory tree before and after.
pub fn files_under(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

/// An [`IpcContext`] with empty state, rooted at explicit directories.
///
/// Everything the IPC server does — framing, protocol versioning,
/// authentication, authorization — is worth testing without a window, a webview
/// or the developer's real configuration. So the event sink discards, the
/// instance control is inert, and every path lands in whatever tempdir the
/// caller passed.
pub fn ipc_test_context(paths: std::sync::Arc<crate::config::paths::AppPaths>) -> IpcContext {
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::{Mutex, RwLock};

    let tasks = Arc::new(RwLock::new(HashMap::new()));

    // Built field by field rather than through `PtyState::new`, which resolves
    // the real OS directories and rewrites the developer's live terminal
    // session file as a side effect.
    let pty = crate::pty::PtyState {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        scrollback: crate::pty::store::ScrollbackManager::new(),
        store: Arc::new(
            crate::pty::store::SessionStore::with_paths(&paths)
                .expect("a session store under a tempdir should always be creatable"),
        ),
    };

    IpcContext {
        project_gate: Default::default(),
        tasks: tasks.clone(),
        projects: Arc::new(RwLock::new(HashMap::new())),
        executions: Arc::new(RwLock::new(HashMap::new())),
        pty,
        queue_manager: Arc::new(RwLock::new(crate::queue::QueueManager::with_config(tasks))),
        storage: crate::config::Storage::with_paths((*paths).clone()),
        events: crate::events::null_sink(),
        control: Arc::new(crate::instance::InertControl),
        features: Arc::new(RwLock::new(crate::config::features::FeatureFlags::default())),
        repositories: Arc::new(RwLock::new(HashMap::new())),
        worktree_manager: Arc::new(crate::worktree::WorktreeManager::new(paths.clone())),
        task_lifecycle_locks: Arc::new(crate::lifecycle::TaskLifecycleLocks::new()),
        executor: Arc::new(tokio::sync::OnceCell::new()),
        feature_diagnostics: None,
        paths,
        start_guard: plenty_of_disk(),
        app: None,
    }
}

/// A filesystem a test controls, for tests about disk pressure. 500 GiB in
/// total, so the default policy's thresholds are its floors: Warning below
/// 120 GiB free and Critical below 40 GiB.
#[derive(Clone)]
pub struct FakeDisk {
    available: std::sync::Arc<std::sync::atomic::AtomicU64>,
    failing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeDisk {
    pub const TOTAL: u64 = 500 * crate::domain::storage_usage::GIB;

    pub fn with_available(bytes: u64) -> Self {
        Self {
            available: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(bytes)),
            failing: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reads: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// What the next reading reports as available.
    pub fn available(&self) -> u64 {
        self.available.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_available(&self, bytes: u64) {
        self.available
            .store(bytes, std::sync::atomic::Ordering::SeqCst);
        self.failing
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make every reading fail, as a `statvfs` error would.
    pub fn fail(&self) {
        self.failing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many times the filesystem has been read.
    pub fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn guard(&self) -> std::sync::Arc<crate::queue::start_guard::StartGuard> {
        let disk = self.clone();
        std::sync::Arc::new(crate::queue::start_guard::StartGuard::new(
            std::sync::Arc::new(move || {
                use std::sync::atomic::Ordering;
                disk.reads.fetch_add(1, Ordering::SeqCst);
                if disk.failing.load(Ordering::SeqCst) {
                    return Err(std::io::Error::other("statvfs failed"));
                }
                Ok(crate::domain::storage_usage::FilesystemSpace {
                    total_bytes: Self::TOTAL,
                    available_bytes: disk.available.load(Ordering::SeqCst),
                })
            }),
        ))
    }
}

/// Pull request status that can never reach GitHub: the program it would run
/// does not exist, so every refresh fails at once as "not installed".
pub fn no_github() -> std::sync::Arc<crate::pr_status::PrStatuses> {
    std::sync::Arc::new(crate::pr_status::PrStatuses::with_program(
        "/nonexistent/slashit-test-gh",
        std::time::Duration::from_secs(1),
    ))
}

/// A start guard that always finds plenty of free space.
///
/// Tests build state on whatever disk the machine has, and a CI runner's is
/// below the critical floor, so a test that is not about disk pressure must
/// not depend on it. Tests that are about it build their own
/// [`crate::queue::start_guard::StartGuard`].
pub fn plenty_of_disk() -> std::sync::Arc<crate::queue::start_guard::StartGuard> {
    use crate::domain::storage_usage::{FilesystemSpace, GIB};
    std::sync::Arc::new(crate::queue::start_guard::StartGuard::new(
        std::sync::Arc::new(|| {
            Ok(FilesystemSpace {
                total_bytes: 1000 * GIB,
                available_bytes: 900 * GIB,
            })
        }),
    ))
}

/// A real [`crate::queue::TaskExecutor`], wired to an already-built
/// [`crate::AppState`]'s own handles the same way `lib.rs`'s `setup()` wires
/// the production one -- sharing its `tasks`, `storage`, `task_lifecycle_locks`
/// and friends rather than building fresh ones -- and installed into
/// `state.executor`.
///
/// For a lifecycle-front-door test that needs a live execution/review owner
/// registered (see `TaskExecutor::register_fake_running_execution_for_test`
/// and its `reviewing_handles` sibling) to prove a command like
/// `update_task_status` or `reorder_task` ends that owner before committing
/// its own status write. A command reached through `tauri::State` sees
/// exactly this executor via `state.executor.get()`, the same as it would in
/// the running app.
pub fn attach_test_executor(state: &crate::AppState) -> std::sync::Arc<crate::queue::TaskExecutor> {
    let executor = build_test_executor(state);
    let _ = state.executor.set(executor.clone());
    executor
}

/// An executor over `state` that is not installed in it. A second one models
/// the process that starts after a restart: it has no memory of the runs the
/// first one started.
pub fn build_test_executor(state: &crate::AppState) -> std::sync::Arc<crate::queue::TaskExecutor> {
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    Arc::new(crate::queue::TaskExecutor::new(
        crate::queue::executor::TaskExecutorConfig {
            tasks: state.task.tasks.clone(),
            queue_manager: state.queue.manager.clone(),
            executions: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(RwLock::new(HashMap::new())),
            projects: state.project.projects.clone(),
            repositories: state.repository.repositories.clone(),
            workspace_registry: state.workspace.registry.clone(),
            storage: state.storage.clone(),
            worktree_manager: state.worktree_manager.clone(),
            events: state.events(),
            lifecycle: state.task_lifecycle_locks.clone(),
            start_guard: state.start_guard.clone(),
            pr_statuses: state.pr_statuses.clone(),
        },
    ))
}

/// Same as [`attach_test_executor`], for an [`IpcContext`] rather than an
/// [`crate::AppState`] -- the daemon's own handles, so an IPC handler test
/// can prove the same thing through `ctx.executor` that the desktop test
/// proves through `state.executor`.
pub async fn attach_test_executor_ipc(
    ctx: &IpcContext,
) -> std::sync::Arc<crate::queue::TaskExecutor> {
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    let executor = Arc::new(crate::queue::TaskExecutor::new(
        crate::queue::executor::TaskExecutorConfig {
            tasks: ctx.tasks.clone(),
            queue_manager: ctx.queue_manager.clone(),
            executions: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(RwLock::new(HashMap::new())),
            projects: ctx.projects.clone(),
            repositories: ctx.repositories.clone(),
            workspace_registry: Arc::new(RwLock::new(
                crate::config::WorkspaceRegistry::load_from(
                    ctx.paths.config_dir().join("workspaces.toml"),
                )
                .expect("a nonexistent workspaces file loads as an empty registry"),
            )),
            storage: ctx.storage.clone(),
            worktree_manager: ctx.worktree_manager.clone(),
            events: ctx.events.clone(),
            lifecycle: ctx.task_lifecycle_locks.clone(),
            start_guard: ctx.start_guard.clone(),
            pr_statuses: no_github(),
        },
    ));
    let _ = ctx.executor.set(executor.clone());
    executor
}

/// Create a test task with default values
pub fn create_test_task(title: &str) -> Task {
    Task {
        review_mode: Default::default(),
        id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        title: title.to_string(),
        description: None,
        status: TaskStatus::Backlog,
        model: "test-model".to_string(),
        planning_mode: false,
        provider: Default::default(),
        dependencies: Vec::new(),
        worktree_id: None,
        jj_change_id: None,
        category: TaskCategory::Feature,
        priority: TaskPriority::Medium,
        complexity: TaskComplexity::Moderate,
        impact: TaskImpact::Medium,
        security_severity: SecuritySeverity::None,
        phase: TaskPhase::Planning,
        phase_progress: 0,
        overall_progress: 0,
        subtasks: Vec::new(),
        sequence_number: 0,
        github_issue_url: None,
        gitlab_issue_url: None,
        linear_ticket_id: None,
        jira_issue_key: None,
        pr_url: None,
        external_refs: Vec::new(),
        qa_signoff: None,
        human_review: Default::default(),
        stuck_since: None,
        error_message: None,
        worktree_path: None,
        branch_name: None,
        checkout_admission: None,
        base_commit: None,
        branch_origin: None,
        pending_republish: None,
        pr_create_unconfirmed: None,
        pr_publication: None,
        pr_reply_records: Vec::new(),
        local_integration: None,
        cleanup_in_flight: false,
        position: 0,
        pr_review_plan: None,
        activity: Vec::new(),
        worker_handoff: None,
        worker_handoff_confirmed: false,
        review_fix_residue: None,
        last_observed_model: None,
        reviewer_model: None,
        new_attempt: None,
        new_attempt_confirmed: false,
        continuation_instructions: Vec::new(),
        approved_execution: None,
        executed_approvals: Vec::new(),
        agent_requests: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// Create a test task with specific status
pub fn create_test_task_with_status(title: &str, status: TaskStatus) -> Task {
    let mut task = create_test_task(title);
    task.status = status;
    task
}

/// Create a test task with specific project_id, status, and position
pub fn create_test_task_full(
    title: &str,
    project_id: Uuid,
    status: TaskStatus,
    position: i32,
) -> Task {
    let mut task = create_test_task(title);
    task.project_id = project_id;
    task.status = status;
    task.position = position;
    task
}

/// Build a Task + PrReviewPlan pair suitable for exercising
/// `address_pr_review_inner`. Default plan has 2 items: one Fix (approved,
/// inline comment) and one Skip.
pub fn create_test_pr_review_setup() -> (Task, crate::domain::task::PrReviewPlan) {
    use crate::domain::task::{
        PrCommentKind, PrReviewComment, PrReviewDecision, PrReviewItem, PrReviewPlan,
    };

    let mut task = create_test_task("Fix login bug");
    task.pr_url = Some("https://github.com/test-org/test-repo/pull/42".to_string());
    task.branch_name = Some("test-branch".to_string());

    let comments = vec![
        PrReviewComment {
            id: Some(101),
            kind: PrCommentKind::Inline,
            author: "reviewer".to_string(),
            author_association: Some("MEMBER".to_string()),
            body: "This variable is unused.".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(42),
            url: None,
            created_at: None,
            updated_at: None,
        },
        PrReviewComment {
            id: Some(102),
            kind: PrCommentKind::Inline,
            author: "reviewer".to_string(),
            author_association: Some("MEMBER".to_string()),
            body: "Nit: rename for clarity.".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(60),
            url: None,
            created_at: None,
            updated_at: None,
        },
    ];

    let items = vec![
        PrReviewItem {
            comment_id: Some(101),
            summary: "Remove unused variable".to_string(),
            decision: PrReviewDecision::Fix,
            reasoning: "Confirmed unused.".to_string(),
            proposed_change: "Delete the variable.".to_string(),
            approved: true,
            user_note: String::new(),
            fix_done: false,
            fix_uncommitted: false,
            reply_posted: false,
            reply_uncertain: false,
            last_agent_summary: None,
            last_error: None,
            pr_reply_text: None,
            reply_comment_id: None,
            fix_test_evidence: None,
            fix_commit: None,
            fix_effect: None,
            proposed_change_override: None,
        },
        PrReviewItem {
            comment_id: Some(102),
            summary: "Rename suggestion (skipped)".to_string(),
            decision: PrReviewDecision::Skip,
            reasoning: "Out of scope for this PR.".to_string(),
            proposed_change: String::new(),
            approved: false,
            user_note: String::new(),
            fix_done: false,
            fix_uncommitted: false,
            reply_posted: false,
            reply_uncertain: false,
            last_agent_summary: None,
            last_error: None,
            pr_reply_text: None,
            reply_comment_id: None,
            fix_test_evidence: None,
            fix_commit: None,
            fix_effect: None,
            proposed_change_override: None,
        },
    ];

    let plan = PrReviewPlan {
        generated_at: Utc::now(),
        pr_url: task.pr_url.clone().unwrap(),
        review_decision: None,
        comments,
        items,
        raw_plan: String::new(),
        last_apply: None,
        fixed_content: Vec::new(),
        analyzed_head_oid: None,
        analyzed_worktree_oid: None,
        analyzed_worktree_fingerprint: None,
        analyzed_at: None,
        human_edit_revision: 0,
    };

    (task, plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_test_task() {
        let task = create_test_task("Test Task");
        assert_eq!(task.title, "Test Task");
        assert!(matches!(task.status, TaskStatus::Backlog));
    }

    #[test]
    fn test_create_test_task_with_status() {
        let task = create_test_task_with_status("In Progress Task", TaskStatus::InProgress);
        assert!(matches!(task.status, TaskStatus::InProgress));
    }
}

/// Installing a fake program must not race other threads' `fork`: a fork
/// that happens while the script is still open for writing hands the child
/// that writable descriptor until its `exec`, and executing the script then
/// fails with `ETXTBSY`.
#[cfg(all(test, unix))]
mod fake_install_race_tests {
    use super::*;
    use std::process::Command;

    /// Eight threads that run `/bin/true` until dropped, each joined: the
    /// spawner pressure the fake-program install must survive, stopped
    /// deterministically even when the test body panics (the guard's `Drop`
    /// runs during unwinding).
    struct SpawnerThreads {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl SpawnerThreads {
        fn start(count: usize) -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            let stop = Arc::new(AtomicBool::new(false));
            let handles: Vec<_> = (0..count)
                .map(|_| {
                    let stop = Arc::clone(&stop);
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            let _ = Command::new("/bin/true").status();
                        }
                    })
                })
                .collect();
            Self { stop, handles }
        }
    }

    impl Drop for SpawnerThreads {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            self.stop.store(true, Ordering::Relaxed);
            for handle in self.handles.drain(..) {
                let _ = handle.join();
            }
        }
    }

    #[tokio::test]
    async fn every_installed_program_executes_while_other_threads_spawn() {
        let fake = FakeProgram::install("seed", "exit 0").await;
        let spawners = SpawnerThreads::start(8);
        for i in 0..200 {
            let name = format!("fake-{i}");
            fake.add(&name, "exit 0");
            let program = fake.dir.path().join(&name);
            let status = Command::new(&program)
                .status()
                .unwrap_or_else(|error| panic!("{} did not execute: {error}", program.display()));
            assert!(
                status.success(),
                "{} exited with {status}",
                program.display()
            );
        }
        drop(spawners);
    }
}

/// What keeps `FakeProgram::without`'s `PATH` shadows alive for exactly as
/// long as a process that may still use them, and no longer.
#[cfg(all(test, unix))]
mod shadow_tests {
    use super::*;
    use std::process::{Command, Stdio};

    const PROBE: &str = "test_helpers::shadow_tests::process_probe";

    /// A directory holding a program to hide and one to keep.
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("fixture dir");
        std::fs::write(dir.path().join("hide-me"), b"").expect("hidden program");
        let real = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
            .map(|d| d.join("true"))
            .find(|p| p.is_file())
            .expect("a `true` on PATH");
        std::os::unix::fs::symlink(real, dir.path().join("tool")).expect("link kept program");
        dir
    }

    fn roots_in(tmp: &std::path::Path) -> Vec<String> {
        let Ok(read) = std::fs::read_dir(shadow_parent(tmp)) else {
            return Vec::new();
        };
        read.flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("root-"))
            .collect()
    }

    /// Run [`process_probe`] in a fresh process of this same test binary,
    /// with its temporary directory, and so its shadow root, under `tmp`.
    fn run_probe(
        mode: &str,
        tmp: &std::path::Path,
        fixture: &std::path::Path,
    ) -> std::process::Output {
        let mut path = vec![fixture.to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").expect("PATH"),
        ));
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args([PROBE, "--exact", "--test-threads=1"])
            .env("TMPDIR", tmp)
            .env("PATH", std::env::join_paths(path).expect("join PATH"))
            .env("SLASHIT_SHADOW_PROBE", mode)
            .output()
            .unwrap_or_else(|e| panic!("{}", reexec_failure("run_probe", &e)));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed") || mode == "abort",
            "the probe did not run: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        output
    }

    /// Only does anything when [`run_probe`] launched it: takes a shadow the
    /// way a test does, then ends the process the requested way.
    #[tokio::test]
    async fn process_probe() {
        let Some(mode) = std::env::var_os("SLASHIT_SHADOW_PROBE") else {
            return;
        };
        let fake = FakeProgram::without(&["hide-me"]).await;
        assert!(!roots_in(&std::env::temp_dir()).is_empty());
        drop(fake);
        if mode == "abort" {
            std::process::abort();
        }
    }

    #[test]
    fn a_shadow_outlives_the_fake_program_for_a_child_that_inherited_it() {
        let fixture = fixture();
        let shadows = SHADOW_ROOT.path().join(uuid::Uuid::new_v4().to_string());
        let entries = path_entries_without(fixture.path().as_os_str(), &["hide-me"], &shadows);
        let path = std::env::join_paths(&entries).expect("join PATH");
        let shadow = shadows.join("0");
        assert_eq!(entries, vec![shadow.clone()]);

        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _; tool && ! command -v hide-me"])
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn child");

        // A `FakeProgram` coming and going while the child holds the shadow.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        rt.block_on(async { drop(FakeProgram::install("unused", "").await) });
        assert!(
            shadow.join("tool").exists(),
            "the shadow went with the fake program"
        );

        drop(child.stdin.take()); // lets `read` return
        assert!(
            child.wait().expect("wait").success(),
            "the child lost its tools"
        );
    }

    #[test]
    fn a_claim_reaps_only_roots_whose_owner_is_gone() {
        let tmp = tempfile::tempdir().expect("tmp");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("precious"), b"x").expect("outside file");
        let parent = shadow_parent(tmp.path());

        let live = ShadowRoot::claim(&parent).expect("live");
        // A root whose owner died: an unlocked `.alive` and a symlink out.
        let stale = parent.join("root-1-stale");
        std::fs::create_dir_all(stale.join("0")).expect("stale tree");
        std::fs::write(stale.join(".alive"), b"").expect("stale lock file");
        std::os::unix::fs::symlink(outside.path(), stale.join("0/out")).expect("link out");
        // One that never got as far as a lock file.
        std::fs::create_dir(parent.join("root-2-unfinished")).expect("unfinished");
        // Neither a root nor a directory: left alone.
        std::fs::write(parent.join("keep-me"), b"").expect("bystander");

        let second = ShadowRoot::claim(&parent).expect("second");
        let mut names = roots_in(tmp.path());
        names.sort();
        let mut want = vec![
            live.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            second
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ];
        want.sort();
        assert_eq!(names, want, "only live roots remain");
        assert!(parent.join("keep-me").exists());
        assert!(
            outside.path().join("precious").exists(),
            "cleanup followed a symlink out"
        );
    }

    #[test]
    fn a_normal_exit_reclaims_the_root_and_processes_do_not_accumulate() {
        let tmp = tempfile::tempdir().expect("tmp");
        let fixture = fixture();
        for _ in 0..3 {
            assert!(run_probe("exit", tmp.path(), fixture.path())
                .status
                .success());
            assert_eq!(roots_in(tmp.path()), Vec::<String>::new());
        }
    }

    #[test]
    fn a_crashed_process_leaves_a_root_that_the_next_process_reaps() {
        let tmp = tempfile::tempdir().expect("tmp");
        let fixture = fixture();
        assert!(!run_probe("abort", tmp.path(), fixture.path())
            .status
            .success());
        assert_eq!(
            roots_in(tmp.path()).len(),
            1,
            "an abort cannot run exit handlers"
        );
        assert!(run_probe("exit", tmp.path(), fixture.path())
            .status
            .success());
        assert_eq!(roots_in(tmp.path()), Vec::<String>::new());
    }
}

/// `path` as one POSIX shell word, for a fake command script that must name
/// a fixture's own path: the script then needs no inherited variable.
#[cfg(test)]
pub(crate) fn shell_single_quote(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}
