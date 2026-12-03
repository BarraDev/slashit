// SPDX-License-Identifier: MPL-2.0
//! Proof that no coding provider from an earlier run is still working in a
//! Task Checkout.
//!
//! A provider is ended on every path SlashIt controls, but a SlashIt that dies
//! hard leaves it running, and nothing on disk says so. A new attempt on that
//! checkout would then overlap a provider that still edits it. Process IDs and
//! working-directory scans cannot settle this (pids are reused, and a provider
//! can change directory), so the answer comes from a lock the provider holds.
//!
//! Unix: each Task has one lease file. A run takes an exclusive `flock` on it
//! and passes the descriptor to the provider, which keeps it for its whole
//! life. The kernel releases the lock only when every copy of the descriptor
//! is closed, so the lock stays held after SlashIt dies and is free only once
//! the provider has exited. The provider's process group is recorded beside it
//! as a second check, because a descendant that closed the inherited
//! descriptor would not hold the lock. A new attempt is admitted only when the
//! lock is free and that group is empty. A missing lease file is never read as
//! absence: see [`prove_absent_for_start`].
//!
//! The record is written in two steps, both under the lock. Before the spawn,
//! the launch writes an intent naming its attempt. The child then writes its own
//! group record before it executes, and the parent reads it back. Empty means no
//! provider was spawned. An intent with the lock free means no child that could
//! execute is alive, so it proves absence. A group record is absent only once
//! its group is empty. A record that does not decode, and the legacy spawn mark,
//! are never read as absence: the Task needs a person to inspect its checkout.
//!
//! Windows: no equivalent is implemented, and nothing here claims that a
//! surviving provider can be ruled out. [`acquire`] returns no lease, so
//! ordinary first attempts and retries (Direct and Pending, with or without a
//! checkout) are admitted and promoted exactly as before; their other guards
//! (lifecycle, checkout, concurrency, recovery) apply unchanged. Only
//! [`prove_absent`] refuses there, so the explicit new attempt stays
//! unsupported.
//!
//! Limits, stated rather than hidden:
//!
//! - A descendant that closes the descriptor and then leaves its process group
//!   (`setsid`) is not seen.
//! - On Unix, a Task whose record shows a checkout or a run but that has no
//!   lease file is refused until a person has checked its Task Checkout. That
//!   includes a checkout attached by hand before any run, which carries no mark
//!   that tells it from a legacy run.
//! - Legacy Tasks are not covered by the lease guarantees. An older build could
//!   lose its checkout or run record after a failed save and still have
//!   launched a provider, and a missing historical record cannot show that no
//!   provider ever existed. Such a Task is not claimed crash-safe. Only runs
//!   made with a lease get the guarantees above.
//! - A queued Task whose lease record shows a live group or a spawn mark is
//!   left queued (see `queue::start_lease_admits`). That check reads the
//!   record without a lock, so a provider that holds the lock but has not yet
//!   recorded its group can still be promoted. Its start is then refused, so
//!   the guarantee holds, but it can briefly occupy a slot.

#[cfg(unix)]
mod record;

/// The identity of one launch on a Task. `id` is the Task's run number, which
/// increases with every run the Task's activity log records. `nonce` is not
/// per-launch randomness: Worker launches use the Task's UUID, and launches with
/// no Task run log use a random value. A record from an earlier launch never
/// matches because its `id` differs, so the pair must not be read as a fresh
/// random identity for every launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    pub id: u64,
    pub nonce: u128,
}
#[cfg(all(test, unix))]
pub(crate) mod crash_seam;
// The harness reads the process tree through `/proc`, which only Linux has. The
// pause seams it drives (`crash_seam`) stay Unix-only and inert without it.
#[cfg(all(test, target_os = "linux"))]
mod crash_window;

/// An exclusive lock on a Task's lease file, held by the caller until the
/// provider has been spawned. `attempt` is the identity written before the spawn
/// and checked against the child's own group record afterwards.
#[derive(Debug)]
pub struct ProviderLease {
    #[cfg(unix)]
    file: std::fs::File,
    #[cfg(unix)]
    attempt: Attempt,
}

#[cfg(unix)]
mod imp {
    use super::record::{self, Record};
    use super::{Attempt, ExactAttemptEvidence, ProviderLease, NO_LEASE_REASON};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::Path;

    /// The identity of a launch that is not a recorded Task run. It is random, so
    /// no earlier record can match it. Its Task-side settlement is the ledger's.
    fn unbound_attempt() -> Attempt {
        Attempt {
            id: 0,
            nonce: uuid::Uuid::new_v4().as_u128(),
        }
    }

    /// The effective user. Every lease directory this process trusts must belong to it.
    fn effective_user() -> u32 {
        // Safety: `geteuid` has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// A relative lease directory (such as the current directory) is never trusted.
    fn require_absolute(parent: &Path) -> io::Result<()> {
        if parent.is_absolute() {
            return Ok(());
        }
        Err(io::Error::other(
            "the provider lease directory must be an absolute path, so it cannot be trusted",
        ))
    }

    /// The file name of a lease, which is opened relative to its directory.
    fn lease_name(path: &Path) -> io::Result<&std::ffi::OsStr> {
        path.file_name()
            .ok_or_else(|| io::Error::other("the provider lease path has no file name"))
    }

    /// Opens a lease directory and never creates it. `O_NOFOLLOW` refuses a symbolic
    /// link in the final component, and `O_DIRECTORY` refuses anything that is not a
    /// directory, so no separate type check is needed.
    pub(super) fn open_directory(parent: &Path) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(parent)
    }

    /// Checks an opened lease directory: its owner must be `effective_user`, and a
    /// group- or other-accessible directory is made owner-only. The checks and the
    /// chmod run on the descriptor, so a path swap cannot redirect them.
    pub(super) fn trust_directory(dir: &std::fs::File, effective_user: u32) -> io::Result<()> {
        let meta = dir.metadata()?;
        ensure_owned_by(meta.uid(), effective_user)?;
        if meta.mode() & 0o077 != 0 {
            // Safety: `dir` is an open descriptor for the call's duration.
            if unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Prepares the lease directory and returns it as a descriptor. The leaf is
    /// created owner-only. An existing leaf must be a real directory owned by this
    /// user, or the open fails closed, and a group- or other-accessible one is made
    /// owner-only. Parents are left as the application created them. The checks and
    /// the chmod run on the descriptor, so a path swap after the open cannot
    /// redirect them. The check and the open are still two steps, so the leaf's
    /// identity is re-checked against the lease itself (`check_identity`).
    fn open_trusted_directory(parent: &Path) -> io::Result<std::fs::File> {
        require_absolute(parent)?;
        if let Some(grandparent) = parent.parent() {
            std::fs::create_dir_all(grandparent)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let dir = open_directory(parent)?;
        trust_directory(&dir, effective_user())?;
        Ok(dir)
    }

    /// Opens an existing lease for a read or for its lock. The directory gets the
    /// same checks as on creation, but nothing is created. A missing directory or
    /// lease is `NotFound`, which a caller must never read as absence.
    fn open_existing(path: &Path) -> io::Result<std::fs::File> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        require_absolute(parent)?;
        let dir = open_directory(parent)?;
        trust_directory(&dir, effective_user())?;
        open_in(&dir, lease_name(path)?, false)
    }

    /// Refuses a lease directory that another user owns. It is a separate function
    /// so the refusal can be tested without a second account.
    pub(super) fn ensure_owned_by(owner: u32, effective_user: u32) -> io::Result<()> {
        if owner != effective_user {
            return Err(io::Error::other(
                "the provider lease directory is owned by another user, so it cannot be trusted",
            ));
        }
        Ok(())
    }

    /// Opens the lease, creating it when absent. A newly created lease is synced
    /// with its directory, so the name survives power loss. The directory sync
    /// runs on every open, not only after a create: a create whose sync failed
    /// leaves the file behind, and a later open must still make its name durable.
    /// Process-crash durability needs no sync.
    fn open_or_create(path: &Path) -> io::Result<std::fs::File> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let dir = open_trusted_directory(parent)?;
        let name = lease_name(path)?;
        let file = match open_in(&dir, name, true) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open_in(&dir, name, false)?,
            Err(error) => return Err(error),
        };
        dir.sync_all()?;
        Ok(file)
    }

    /// `openat` relative to the trusted directory descriptor. The leaf is never a
    /// symbolic link (`O_NOFOLLOW`), and a created lease is owner-only.
    pub(super) fn open_in(dir: &std::fs::File, name: &std::ffi::OsStr, create: bool) -> io::Result<std::fs::File> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::other("the provider lease name contains a NUL byte"))?;
        let mut flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        if create {
            flags |= libc::O_CREAT | libc::O_EXCL;
        }
        // Safety: `dir` is an open descriptor and `name` is a NUL-terminated name.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::mode_t) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Safety: `fd` was just returned by the kernel and nothing else owns it.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Moves the descriptor above the standard streams, so a lease can never be
    /// closed by code that closes stdio. The lock belongs to the open file
    /// description, which a duplicate shares.
    fn above_standard_streams(file: std::fs::File) -> io::Result<std::fs::File> {
        if file.as_raw_fd() > 2 {
            return Ok(file);
        }
        // Safety: duplicates a descriptor this process owns into a new close-on-exec one.
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Safety: `fd` was just returned by the kernel and nothing else owns it.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// After the lock is held, the descriptor must still be the file the path
    /// names, and that file must have exactly one link. A replaced or linked lease
    /// can not be trusted to be the Task's only lease.
    fn check_identity(file: &std::fs::File, path: &Path) -> io::Result<()> {
        let held = file.metadata()?;
        let named = std::fs::symlink_metadata(path)?;
        if !held.is_file()
            || held.nlink() != 1
            || held.dev() != named.dev()
            || held.ino() != named.ino()
        {
            return Err(io::Error::other(
                "the provider lease file was replaced or linked, so it cannot be trusted",
            ));
        }
        Ok(())
    }

    /// Creates the lease file if needed and takes its lock without waiting.
    pub fn acquire(path: &Path) -> io::Result<Option<ProviderLease>> {
        let file = above_standard_streams(open_or_create(path)?)?;
        flock(&file, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "a coding provider still holds this Task Checkout",
                )
            } else {
                error
            }
        })?;
        check_identity(&file, path)?;
        Ok(Some(ProviderLease {
            file,
            attempt: unbound_attempt(),
        }))
    }

    impl ProviderLease {
        /// Binds the identity of the launch this lease is for. Called once, after
        /// the run number is recorded and before the spawn.
        pub fn bind_attempt(&mut self, attempt: Attempt) {
            self.attempt = attempt;
        }

        /// Gives the child the lease and the record it must write. The child
        /// records its own process group before it executes, and it keeps the
        /// lease only if that record succeeded. Call before spawning.
        pub fn inherit_into(&self, command: &mut tokio::process::Command) {
            let fd = self.file.as_raw_fd();
            let attempt = self.attempt;
            // Safety: between fork and exec this calls only the functions that
            // `record_own_group_in_child` and `fcntl` document as async-signal-safe,
            // on a descriptor the child inherited and does not allocate.
            unsafe {
                command.pre_exec(move || {
                    record_own_group_in_child(fd, attempt)?;
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        /// A lease whose record writes fail, as on a full disk. Test-only.
        #[cfg(test)]
        pub fn read_only_for_test(path: &Path) -> io::Result<ProviderLease> {
            Ok(ProviderLease {
                file: std::fs::File::open(path)?,
                attempt: unbound_attempt(),
            })
        }

        /// Writes the intent of this launch before the spawn. The record must
        /// already prove absence under the lock, so an intent never overwrites a
        /// record that still protects a running provider. An error here means
        /// nothing is spawned.
        pub fn mark_spawning(&self) -> io::Result<()> {
            judge_record(&read_record(&self.file).map_err(io::Error::other)?, true)
                .map_err(io::Error::other)?;
            write_record(&self.file, &record::encode(&Record::Intent(self.attempt)))
        }

        /// Judges the record while this lease holds the lock. Holding the lock
        /// means no provider that holds it can be running, so only the record can
        /// show a group that survived its leader. Used before a new lease is
        /// handed out, so that a mark or a live group is never overwritten.
        pub fn prove_record_absent(&self) -> Result<(), String> {
            judge_record(&read_record(&self.file)?, true)
        }

        /// Clears the record after the spawn itself failed. No provider ran in that
        /// case, so the record is empty again. If the clear cannot be written, the
        /// record keeps its contents and still protects the Task, which is the
        /// fail-closed outcome.
        pub fn clear_spawn_mark(&self) -> io::Result<()> {
            write_record(&self.file, "")
        }

        /// Checks, after the spawn, that the child recorded exactly this launch's
        /// group. The pid is the one `spawn` returned, not a pid read from the
        /// record, and the record is only read. A mismatch is an error, and the
        /// caller ends the child it already owns.
        pub fn verify_child(&self, pid: u32) -> Result<(), String> {
            #[cfg(test)]
            {
                if test_record_failure::take_for_record().is_some() {
                    return Err("injected record failure".into());
                }
            }
            let expected = Record::Group {
                attempt: self.attempt,
                pid,
            };
            match record::decode(&read_record(&self.file)?) {
                Ok(found) if found == expected => Ok(()),
                Ok(_) => Err("the provider's lease does not record this launch's process group".into()),
                Err(reason) => Err(format!("the provider's lease is unreadable: {reason}")),
            }
        }

        /// Replaces a record that does not name this launch's group. The group it
        /// names is not the one SlashIt ended, so it must not prove absence. The
        /// text matches no pid and no v2 record, so every judgement protects the
        /// Task until a person inspects it. shortcut: a permanent hold, not a
        /// recovery; the mismatch is not reachable through the child's own
        /// `getpgid`, so upgrade to a recorded-group settlement when one exists.
        pub fn mark_unverified(&self) -> io::Result<()> {
            // A transient write failure is retried a few times. If every attempt
            // fails, the record still names the group that did not verify, so the
            // caller must treat the Task as unresolved; see the launch path.
            const ATTEMPTS: u32 = 3;
            let mut last = io::Error::other("the unverified mark was never attempted");
            for _ in 0..ATTEMPTS {
                let written = if injected_mark_failure() {
                    Err(io::Error::other("injected mark failure"))
                } else {
                    write_record(&self.file, "unverified\n")
                };
                match written {
                    Ok(()) => return Ok(()),
                    Err(error) => last = error,
                }
            }
            Err(last)
        }

        /// Writes the legacy pid record. Test-only: the launch path does not write
        /// records after the child, so a second writer can never disagree with the
        /// child's own record.
        #[cfg(test)]
        pub fn record_group(&self, pid: u32) -> io::Result<()> {
            let injected = test_record_failure::take_for_record();
            let written = match injected {
                Some(()) => Err(io::Error::other("injected record failure")),
                None => write_record(&self.file, &format!("{pid}\n")),
            };
            if written.is_err() {
                // Safety: the group is the provider's own, made by `process_group(0)`
                // at spawn, so its id is the pid. SIGKILL reaches every member.
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            }
            written
        }
    }

    /// Records the calling child's own process group as a v2 group record, from
    /// inside `pre_exec`, before the child executes. Any failure makes the spawn
    /// fail, so the provider never runs unrecorded.
    ///
    /// Only these calls are made: `getpgid`, `pwrite` and `fdatasync`. No heap
    /// memory is allocated, and no lock is taken. The record is encoded into a
    /// stack buffer, and its FNV-1a check is pure integer arithmetic on that
    /// buffer. Errors come from `errno` and are not formatted here.
    pub(crate) fn record_own_group_in_child(
        fd: libc::c_int,
        attempt: Attempt,
    ) -> io::Result<()> {
        #[cfg(all(test, unix))]
        crate::agents::provider_lease::crash_seam::child_stage(1);
        // Safety: `getpgid(0)` reads the calling process's group and has no other effect.
        let group = unsafe { libc::getpgid(0) };
        if group <= 0 {
            return Err(io::Error::last_os_error());
        }
        let record = Record::Group {
            attempt,
            pid: group as u32,
        };
        let mut bytes = [0u8; record::LEN];
        record::encode_into(&record, &mut bytes);
        write_all_at(fd, &bytes, 0)?;
        #[cfg(all(test, unix))]
        crate::agents::provider_lease::crash_seam::child_stage(2);
        loop {
            // Safety: `fdatasync` on a descriptor the child inherited has no other effect.
            if unsafe { libc::fdatasync(fd) } == 0 {
                #[cfg(all(test, unix))]
                crate::agents::provider_lease::crash_seam::child_stage(3);
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Writes all of `bytes` at `offset` with `pwrite`, retrying partial writes
    /// and interrupted calls. A zero-byte write is an error, so the loop ends.
    fn write_all_at(fd: libc::c_int, bytes: &[u8], offset: libc::off_t) -> io::Result<()> {
        write_all_with(bytes, offset, |chunk, at| {
            // Safety: `chunk` is valid for `chunk.len()` reads for the duration of the call.
            let written = unsafe { libc::pwrite(fd, chunk.as_ptr().cast(), chunk.len(), at) };
            if written < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(written as usize)
            }
        })
    }

    /// The positional write loop, with the write injected. Retries an interrupted
    /// write and continues after a short one; a write that makes no progress is
    /// an error. Used by `write_all_at` in production, and driven by tests with
    /// short and interrupted writes.
    pub(super) fn write_all_with(
        mut bytes: &[u8],
        mut offset: libc::off_t,
        mut write: impl FnMut(&[u8], libc::off_t) -> io::Result<usize>,
    ) -> io::Result<()> {
        while !bytes.is_empty() {
            match write(bytes, offset) {
                Ok(0) => return Err(io::Error::from_raw_os_error(libc::EIO)),
                Ok(written) => {
                    bytes = &bytes[written..];
                    offset += written as libc::off_t;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Whether this unverified-mark write is an injected failure. Always false
    /// outside tests.
    fn injected_mark_failure() -> bool {
        #[cfg(test)]
        {
            test_record_failure::take_mark_failure()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Replaces the record in place and never truncates it first. A failed write
    /// can then leave the old record or a partial one, and neither reads as absence.
    fn write_record(file: &std::fs::File, contents: &str) -> io::Result<()> {
        write_all_at(file.as_raw_fd(), contents.as_bytes(), 0)?;
        file.set_len(contents.len() as u64)?;
        #[cfg(test)]
        if test_record_failure::take_sync_failure() {
            return Err(io::Error::other("injected sync failure"));
        }
        file.sync_all()
    }

    /// The whole record, read at offset zero through `file` itself, so the lock
    /// and the record always belong to the same file and the shared file offset
    /// is not used.
    fn read_record(file: &std::fs::File) -> Result<Vec<u8>, String> {
        let mut recorded = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let read = file
                .read_at(&mut chunk, recorded.len() as u64)
                .map_err(|error| format!("The provider lease cannot be read: {error}"))?;
            if read == 0 {
                return Ok(recorded);
            }
            recorded.extend_from_slice(&chunk[..read]);
        }
    }

    /// Test-only failure injection for the record write. Armed per thread, so a
    /// test never fails another test's record. Compiled out of production builds.
    #[cfg(test)]
    pub(crate) mod test_record_failure {
        use std::cell::RefCell;
        use std::path::{Path, PathBuf};
        use std::time::{Duration, Instant};

        thread_local! {
            static ARMED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
        }

        /// The next record write on this thread fails once `ready` exists. The
        /// wait is bounded; past the bound the failure still happens, so a test
        /// fails on its own assertions rather than hanging.
        pub(crate) fn arm(ready: &Path) {
            ARMED.with(|armed| *armed.borrow_mut() = Some(ready.to_path_buf()));
        }

        thread_local! {
            static MARK_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }

        /// The next `count` unverified-mark writes on this thread fail.
        pub(crate) fn fail_next_marks(count: u32) {
            MARK_FAILURES.with(|pending| pending.set(count));
        }

        thread_local! {
            static SYNC_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }

        /// The next `count` record writes on this thread are published, then fail
        /// their durability sync. The content is visible, but not confirmed.
        pub(crate) fn fail_next_syncs(count: u32) {
            SYNC_FAILURES.with(|pending| pending.set(count));
        }

        /// Consumes one injected sync failure, if any remains.
        pub(super) fn take_sync_failure() -> bool {
            SYNC_FAILURES.with(|pending| {
                let left = pending.get();
                pending.set(left.saturating_sub(1));
                left > 0
            })
        }

        /// Consumes one injected mark failure, if any remains.
        pub(super) fn take_mark_failure() -> bool {
            MARK_FAILURES.with(|pending| {
                let left = pending.get();
                pending.set(left.saturating_sub(1));
                left > 0
            })
        }

        /// Consumes the armed failure, waiting for its readiness file first.
        pub(super) fn take_for_record() -> Option<()> {
            let ready = ARMED.with(|armed| armed.borrow_mut().take())?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            Some(())
        }
    }

    /// `Ok` when no provider of the Task can still be running. `Err` gives the
    /// reason, for the person, when absence cannot be shown.
    pub fn prove_absent(path: &Path) -> Result<(), String> {
        let file = match open_existing(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(NO_LEASE_REASON.to_string());
            }
            Err(error) => return Err(format!("The provider lease cannot be read: {error}")),
        };
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(
                    "A coding provider from an earlier attempt still holds this Task Checkout. It may still be changing it."
                        .to_string(),
                );
            }
            Err(error) => return Err(format!("The provider lease cannot be checked: {error}")),
        }
        let _release = ProbeLock(&file);
        probe_copy_seam(&file);
        check_identity(&file, path).map_err(|error| error.to_string())?;
        // Read through the descriptor that holds the lock, not through the path,
        // which could name a different file by now.
        judge_record(&read_record(&file)?, true)
    }

    /// Reads what the lease shows about one exact launch, under the lock. Only a
    /// record that is exactly that launch's intent, with the lock free, shows the
    /// launch never executed. Anything else, including a missing lease, a group
    /// record and another launch's intent, is unproven. This is lease-level
    /// evidence. It authorizes no new launch; the Task decides that.
    pub fn exact_attempt_evidence(path: &Path, attempt: Attempt) -> ExactAttemptEvidence {
        let file = match open_existing(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return ExactAttemptEvidence::Unproven(
                    "no provider lease exists for this Task".to_string(),
                );
            }
            Err(error) => return ExactAttemptEvidence::Unproven(format!("the lease cannot be read: {error}")),
        };
        match flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return ExactAttemptEvidence::Unproven("a provider still holds the lease".to_string());
            }
            Err(error) => return ExactAttemptEvidence::Unproven(format!("the lease cannot be checked: {error}")),
        }
        let _release = ProbeLock(&file);
        probe_copy_seam(&file);
        if let Err(error) = check_identity(&file, path) {
            return ExactAttemptEvidence::Unproven(error.to_string());
        }
        match read_record(&file) {
            Ok(recorded) if record::is_exact_intent(&recorded, attempt) => ExactAttemptEvidence::NeverExecuted,
            Ok(_) => ExactAttemptEvidence::Unproven(
                "the lease does not hold exactly this launch's intent".to_string(),
            ),
            Err(reason) => ExactAttemptEvidence::Unproven(reason),
        }
    }

    /// Whether the record already on disk forbids a start. It is for deciding
    /// whether to promote a queued Task, never for admitting a launch: the start
    /// itself still proves absence under the lock. An intent is forbidding only
    /// while a live launch holds the lock. With the lock free, no child that could
    /// execute exists, so a crash between the intent and the spawn would otherwise
    /// leave the Task queued for good. The lock is only probed, never waited for.
    pub fn record_forbids_start(path: &Path) -> bool {
        let Ok(file) = open_existing(path) else {
            return true;
        };
        let Ok(recorded) = read_record(&file) else {
            return true;
        };
        if judge_record(&recorded, false).is_ok() {
            return false;
        }
        match record::decode(&recorded) {
            Ok(Record::Intent(_)) => !lock_is_free(&file),
            _ => true,
        }
    }

    /// Whether no descriptor holds the lease lock. Takes it without waiting and
    /// drops it at once. A busy lock, or any failure to test it, is not free.
    fn lock_is_free(file: &std::fs::File) -> bool {
        let free = flock(file, libc::LOCK_EX | libc::LOCK_NB).is_ok();
        if free {
            let _ = flock(file, libc::LOCK_UN);
        }
        free
    }

    /// Judges a record. `locked` says the caller holds the lease lock, which is
    /// the only condition under which a written intent can prove absence.
    ///
    /// - An empty record: no provider was spawned.
    /// - A v2 intent, with the lock held: the child writes its group record
    ///   before it executes, and it holds the lock from fork until it exits. With
    ///   the lock free, no child that holds the descriptor is running, and none of
    ///   them executed. Without the lock, the intent is protected.
    /// - A v2 group: absent only once that group is empty.
    /// - A v2 record that does not decode: protected, never absent.
    /// - A legacy pid record: absent only once its group is empty.
    /// - Any other content, including the legacy spawn mark: protected.
    fn judge_record(recorded: &[u8], locked: bool) -> Result<(), String> {
        if recorded.iter().all(u8::is_ascii_whitespace) {
            // Nothing was recorded: no provider was spawned.
            return Ok(());
        }
        if record::is_v2(recorded) {
            return match record::decode(recorded) {
                Ok(Record::Intent(_)) if locked => Ok(()),
                Ok(Record::Intent(_)) => Err(
                    "A coding provider launch was prepared in this Task Checkout. It can be judged only under the Task's lease lock, so inspect the Task Checkout before any new attempt."
                        .to_string(),
                ),
                Ok(Record::Group { pid, .. }) => group_gone(pid as i32),
                Err(reason) => Err(format!(
                    "A provider launch record in this Task Checkout is damaged or unrecognized ({reason}). Inspect the Task Checkout before any new attempt."
                )),
            };
        }
        let Some(pid) = std::str::from_utf8(recorded)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        else {
            // A spawn mark, or a record that a failed write left partly written. A
            // provider may have been started and its group never recorded, so this is
            // not evidence of absence.
            return Err(
                "A coding provider launch in this Task Checkout was not recorded, so it may have started. Inspect the Task Checkout before any new attempt."
                    .to_string(),
            );
        };
        group_gone(pid)
    }

    /// `Ok` when the process group `pid` no longer exists.
    fn group_gone(pid: i32) -> Result<(), String> {
        // Safety: signal 0 only tests whether the group exists.
        if unsafe { libc::killpg(pid, 0) } == 0 {
            return Err(
                "Processes from an earlier provider's process group are still running in this Task Checkout."
                    .to_string(),
            );
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            _ => Err("The earlier provider's process group cannot be checked.".to_string()),
        }
    }

    /// Releases a read-only probe's lock when the probe ends. The lock belongs to
    /// the open file description, and a copy of that description (a descriptor a
    /// concurrent fork inherited before its exec) keeps the lock after this
    /// descriptor closes. Closing alone therefore does not free the lock for the
    /// next reader, so the probe unlocks explicitly. The launch lease is not
    /// released this way: a child that inherited it keeps the lock by design.
    struct ProbeLock<'a>(&'a std::fs::File);

    impl Drop for ProbeLock<'_> {
        fn drop(&mut self) {
            let _ = flock(self.0, libc::LOCK_UN);
        }
    }

    // Test seam: keeps a duplicate of a probe's descriptor, which shares its lock,
    // as a fork copy does. Armed only by the regression test.
    #[cfg(test)]
    thread_local! {
        static COPY_NEXT_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static PROBE_COPY: std::cell::RefCell<Option<std::fs::File>> = const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    fn probe_copy_seam(file: &std::fs::File) {
        if COPY_NEXT_PROBE.with(|armed| armed.replace(false)) {
            let copy = file.try_clone().expect("duplicate the probe descriptor");
            PROBE_COPY.with(|slot| *slot.borrow_mut() = Some(copy));
        }
    }

    #[cfg(test)]
    pub(super) fn arm_probe_copy() {
        COPY_NEXT_PROBE.with(|armed| armed.set(true));
    }

    #[cfg(test)]
    pub(super) fn take_probe_copy() -> Option<std::fs::File> {
        PROBE_COPY.with(|slot| slot.borrow_mut().take())
    }

    #[cfg(not(test))]
    fn probe_copy_seam(_file: &std::fs::File) {}

    fn flock(file: &std::fs::File, operation: libc::c_int) -> io::Result<()> {
        loop {
            // Safety: the descriptor is valid for the lifetime of `file`.
            if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::ProviderLease;
    use std::io;
    use std::path::Path;

    /// No lease on this platform: the first attempt runs unchanged.
    pub fn acquire(_path: &Path) -> io::Result<Option<ProviderLease>> {
        Ok(None)
    }

    impl ProviderLease {
        pub fn bind_attempt(&mut self, _attempt: super::Attempt) {}

        pub fn inherit_into(&self, _command: &mut tokio::process::Command) {}

        pub fn verify_child(&self, _pid: u32) -> Result<(), String> {
            Ok(())
        }

        pub fn mark_unverified(&self) -> io::Result<()> {
            Ok(())
        }

        pub fn mark_spawning(&self) -> io::Result<()> {
            Ok(())
        }

        pub fn clear_spawn_mark(&self) -> io::Result<()> {
            Ok(())
        }

        pub fn prove_record_absent(&self) -> Result<(), String> {
            Ok(())
        }
    }

    /// No lease exists here, so no record can forbid a start.
    pub fn record_forbids_start(_path: &Path) -> bool {
        false
    }

    /// No lease exists here, so no launch can be shown to have never executed.
    pub fn exact_attempt_evidence(_path: &Path, _attempt: super::Attempt) -> super::ExactAttemptEvidence {
        super::ExactAttemptEvidence::Unproven("this platform has no provider lease".to_string())
    }

    /// Absence cannot be shown on this platform, so a new attempt is refused.
    pub fn prove_absent(_path: &Path) -> Result<(), String> {
        Err(
            "This platform cannot show that no earlier coding provider is still running, so a new attempt is not available here."
                .to_string(),
        )
    }
}

pub use imp::{acquire, exact_attempt_evidence, prove_absent, record_forbids_start};

/// What the lease shows about one exact launch. Lease-level evidence only: it
/// says whether that launch can have executed. It never authorizes a new launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExactAttemptEvidence {
    /// The lease holds exactly this launch's intent and the lock is free, so no
    /// provider of this launch executed.
    #[cfg(any(unix, test))]
    NeverExecuted,
    /// The lease does not prove that. The reason is for a person.
    Unproven(String),
}

/// The process group named by a v2 group record, for tests that check which
/// group a launch recorded. Reads only.
#[cfg(all(test, unix))]
pub fn recorded_group(path: &std::path::Path) -> Option<u32> {
    match record::decode(&std::fs::read(path).ok()?) {
        Ok(record::Record::Group { pid, .. }) => Some(pid),
        _ => None,
    }
}

/// [`record_forbids_start`] read past the transient busy lock that a fork in
/// another test thread can cause. Such a fork only refuses, so the answer
/// settles once that fork execs. A lock that stays busy keeps forbidding.
#[cfg(all(test, unix))]
fn forbids_start_once_settled(path: &std::path::Path) -> bool {
    for _ in 0..500 {
        if !record_forbids_start(path) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    true
}

/// [`prove_absent`] read past the transient "still holds" from a fork in
/// another test thread, which only refuses.
#[cfg(all(test, unix))]
fn prove_absent_once_settled(path: &std::path::Path) -> Result<(), String> {
    for _ in 0..500 {
        match prove_absent(path) {
            Err(reason) if reason.contains("still holds") => {}
            other => return other,
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    prove_absent(path)
}
#[cfg(all(test, unix))]
pub(crate) use imp::test_record_failure;

/// Whether this platform creates provider leases at all.
pub const PLATFORM_HAS_LEASES: bool = cfg!(unix);

/// Whether a Task with no lease file may start or be promoted. A Task that has
/// never checked out has no provider behind it. Where leases exist, any other
/// Task is refused, because a missing lease proves nothing. Where they do not
/// (Windows), no lease file can ever be missing for a reason, so the Task's
/// ordinary guards decide and this one does not: absence cannot be proven there,
/// and nothing is claimed.
pub const fn missing_lease_admits(never_checked_out: bool, platform_has_leases: bool) -> bool {
    never_checked_out || !platform_has_leases
}

/// Takes the lease for a launch that may write the checkout, and only when the
/// record shows no provider left running. The record is judged under the lock
/// just taken, so no mark or live group is overwritten by the new launch.
/// `Ok(None)` only on a platform without leases.
pub fn acquire_proven(path: &std::path::Path) -> Result<Option<ProviderLease>, String> {
    let lease = acquire(path).map_err(|error| error.to_string())?;
    if let Some(lease) = &lease {
        lease.prove_record_absent()?;
    }
    Ok(lease)
}

/// [`acquire_proven`], except that a missing lease file is not replaced by an
/// empty one while the Task's record shows unresolved execution evidence
/// (`Task::unresolved_execution_evidence`). Without that evidence the call is
/// [`acquire_proven`] unchanged.
pub fn acquire_proven_unless_unresolved(
    path: &std::path::Path,
    unresolved: bool,
) -> Result<Option<ProviderLease>, String> {
    let missing = matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    if unresolved && PLATFORM_HAS_LEASES && missing {
        return Err(UNRESOLVED_LEASE_REFUSAL.to_string());
    }
    acquire_proven(path)
}

/// Refusal for a launch whose lease file is missing while the Task's record
/// shows an unresolved run or review fix.
const UNRESOLVED_LEASE_REFUSAL: &str = "This Task has an unresolved provider run or review fix, and its provider lease file is missing, so SlashIt cannot show that no provider is still running. Nothing was launched; inspect the Task Checkout before any new attempt.";

/// The refusal for a Task with a recorded checkout or run and no lease file.
/// Nothing shows whether a provider from that run is still active, and a
/// missing lease never shows it.
pub const UNLEASED_CHECKOUT_REFUSAL: &str =
    "This Task has a recorded checkout or run, but no provider lease exists for it, so SlashIt cannot show that no provider from an earlier run is still active.";

/// The reason [`prove_absent`] gives when no lease file exists. Callers compare
/// it to tell a missing lease from an unreadable one.
const NO_LEASE_REASON: &str = "No provider lease exists for this Task, so it cannot be shown that no provider is still running. It was started before this build, or was never started.";

/// [`prove_absent`] for a start that is not a new attempt. Where leases exist, a
/// missing lease file is not evidence of absence. It is admitted only when
/// `never_checked_out` says the Task's own record shows no checkout and no run
/// (see [`crate::domain::Task::never_checked_out`]), so no provider can have been
/// launched for it. Any other Task without a lease is refused. A lease file that
/// exists must prove absence, including on a crash that left a spawn mark.
/// Without leases (Windows) the start is not gated here; see
/// [`missing_lease_admits`].
pub fn prove_absent_for_start(
    path: &std::path::Path,
    never_checked_out: bool,
) -> Result<(), String> {
    if !PLATFORM_HAS_LEASES {
        return Ok(());
    }
    match prove_absent(path) {
        Err(reason) if reason == NO_LEASE_REASON => {
            if missing_lease_admits(never_checked_out, PLATFORM_HAS_LEASES) {
                Ok(())
            } else {
                Err(UNLEASED_CHECKOUT_REFUSAL.to_string())
            }
        }
        other => other,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn lease_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("task.lock")
    }

    fn directory_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The lease directory is created owner-only, so no other local account can
    /// list or replace the lease names in it.
    #[test]
    fn a_new_lease_directory_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        assert!(acquire(&leases.join("task.lock")).unwrap().is_some());
        assert_eq!(directory_mode(&leases), 0o700);
    }

    /// An existing directory this user owns, with group or other access, is made
    /// owner-only before a lease is opened in it.
    #[test]
    fn a_group_accessible_lease_directory_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::create_dir(&leases).unwrap();
        std::fs::set_permissions(&leases, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(acquire(&leases.join("task.lock")).unwrap().is_some());
        assert_eq!(directory_mode(&leases), 0o700);
    }

    /// A symbolic link where the lease directory should be is refused, and the
    /// directory it names is neither used nor changed.
    #[test]
    fn a_symlinked_lease_directory_is_refused_and_its_target_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let before = directory_mode(&target);
        let leases = dir.path().join("provider-leases");
        std::os::unix::fs::symlink(&target, &leases).unwrap();
        assert!(acquire(&leases.join("task.lock")).is_err());
        assert!(!target.join("task.lock").exists(), "no lease is created through the link");
        assert_eq!(directory_mode(&target), before, "the link's target is not re-permissioned");
    }

    /// A regular file where the lease directory should be fails closed.
    #[test]
    fn a_lease_directory_that_is_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::write(&leases, b"not a directory").unwrap();
        assert!(acquire(&leases.join("task.lock")).is_err());
    }

    /// Injected evidence: a second account is not available here, so the owner is
    /// a different number from the effective user. Multi-user execution is not tested.
    #[cfg(unix)]
    #[test]
    fn a_lease_directory_owned_by_another_user_is_refused() {
        // Safety: `geteuid` has no preconditions and cannot fail.
        let effective = unsafe { libc::geteuid() };
        assert!(imp::ensure_owned_by(effective.wrapping_add(1), effective).is_err());
        assert!(imp::ensure_owned_by(effective, effective).is_ok());
    }

    /// A read runs the same owner check as creation. Injected: the directory is
    /// owned by the effective user, and the check is given another number.
    #[test]
    fn a_read_refuses_a_lease_directory_owned_by_another_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::create_dir(&leases).unwrap();
        std::fs::set_permissions(&leases, std::fs::Permissions::from_mode(0o770)).unwrap();
        let opened = imp::open_directory(&leases).unwrap();
        // Safety: `geteuid` has no preconditions and cannot fail.
        let effective = unsafe { libc::geteuid() };
        assert!(imp::trust_directory(&opened, effective.wrapping_add(1)).is_err());
        assert_eq!(directory_mode(&leases), 0o770, "a refused directory is not re-permissioned");
    }

    /// A read of a group-accessible lease directory tightens it, as creation does.
    /// The lease is absent, so the read still reports no proof of absence.
    #[test]
    fn a_group_writable_lease_directory_is_tightened_by_a_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::create_dir(&leases).unwrap();
        std::fs::set_permissions(&leases, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(prove_absent(&leases.join("task.lock")).is_err());
        assert_eq!(directory_mode(&leases), 0o700);
    }

    /// A read never creates the lease directory. A missing directory is not
    /// absence, so the read reports it and leaves nothing behind.
    #[test]
    fn a_read_never_creates_a_missing_lease_directory() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        assert!(prove_absent(&leases.join("task.lock")).is_err());
        assert!(!leases.exists());
    }

    /// A symbolic link where the lease directory should be is refused by a read,
    /// even when its target holds an empty record and a free lock. The target is
    /// not used to prove absence.
    #[test]
    fn a_symlinked_lease_directory_is_never_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("task.lock"), b"").unwrap();
        let leases = dir.path().join("provider-leases");
        std::os::unix::fs::symlink(&target, &leases).unwrap();
        let path = leases.join("task.lock");
        assert!(prove_absent(&path).is_err());
        assert!(record_forbids_start(&path));
    }

    /// A symbolic link as the lease file is never read as absence, even when its
    /// target holds an empty record. A read does not follow the link.
    #[test]
    fn a_symlinked_lease_file_is_never_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::create_dir(&leases).unwrap();
        let target = dir.path().join("empty");
        std::fs::write(&target, b"").unwrap();
        let path = leases.join("task.lock");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(prove_absent(&path).is_err());
        assert!(record_forbids_start(&path), "the link's target must not decide a start");
    }

    /// A lease opened through the directory descriptor stays the file that was in
    /// that directory. The directory is moved away and a different one takes its
    /// name, and the open still returns the original lease.
    #[test]
    fn a_lease_opened_through_the_directory_descriptor_ignores_a_swapped_path() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let leases = dir.path().join("provider-leases");
        std::fs::create_dir(&leases).unwrap();
        std::fs::write(leases.join("task.lock"), b"").unwrap();
        let original = std::fs::metadata(leases.join("task.lock")).unwrap().ino();
        let pinned = imp::open_directory(&leases).unwrap();
        std::fs::rename(&leases, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&leases).unwrap();
        std::fs::write(leases.join("task.lock"), b"unverified\n").unwrap();
        let opened = imp::open_in(&pinned, std::ffi::OsStr::new("task.lock"), false).unwrap();
        assert_eq!(opened.metadata().unwrap().ino(), original);
    }

    /// Waits until absence is proven. A killed descendant can hold the descriptor
    /// for a moment after its leader is reaped, and its group can still hold a
    /// zombie until init reaps it, so a single reading right after the kill is
    /// not a fair test of the rule.
    async fn wait_until_proven_absent(path: &std::path::Path) {
        for _ in 0..500 {
            if prove_absent(path).is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("absence was never proven: {:?}", prove_absent(path));
    }

    /// Waits until no process is left in `group`. A killed member stays a zombie
    /// until its parent or init reaps it, and a group with a zombie in it still
    /// exists, so one reading right after the kill is not a fair test.
    async fn wait_until_group_gone(group: i32) {
        for _ in 0..500 {
            if unsafe { libc::killpg(group, 0) } == -1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the process group {group} was never emptied");
    }

    /// Waits until the lock is free, whatever the record says. A fork in another
    /// test thread can briefly hold a copy of the lease descriptor until its
    /// exec, so a single reading right after an exit is not a fair test of the
    /// rule about the record.
    async fn wait_until_lock_free(path: &std::path::Path) {
        for _ in 0..500 {
            match prove_absent(path) {
                Err(reason) if reason.contains("still holds") => {}
                _ => return,
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the lock was never released: {:?}", prove_absent(path));
    }

    /// [`acquire_proven`], retried past the transient "still holds" that a fork in
    /// another test thread can cause. Any other answer is the test's answer.
    async fn acquire_proven_when_lock_free(
        path: &std::path::Path,
    ) -> Result<Option<ProviderLease>, String> {
        for _ in 0..500 {
            match acquire_proven(path) {
                Err(reason) if reason.contains("still holds") => {}
                other => return other,
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the lock was never released: {:?}", acquire_proven(path));
    }

    /// Repeats a reading past the transient "still holds". A fork in another test
    /// thread can hold a copy of the lease descriptor, and so its lock, until its
    /// exec. That is a refusal, never an admission, so a test about the rule for
    /// a free lock settles the reading before judging it. Any other answer is
    /// returned as it is.
    async fn settled<T>(mut read: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        for _ in 0..500 {
            match read() {
                Err(reason) if reason.contains("still holds") => {}
                other => return other,
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        read()
    }

    #[cfg(target_os = "linux")]
    /// What the leader of a provider's group does in the survivor tests: close its
    /// copy of the lease, leave a sleeping descendant in the group, and exit.
    ///
    /// It runs under `bash`, not `sh`: a descriptor numbered 10 or above can only
    /// be closed by name there (`exec {fd}>&-`), while dash, which is `sh` on
    /// Debian and Ubuntu, reads `exec 15>&-` as a command called `15` and exits
    /// with status 127. The lease is found by what it points at, so no other
    /// descriptor is touched. The leader exits 4 if it found no lease to close and
    /// 3 if one is still open after closing, so a setup that did not happen cannot
    /// look like one that did.
    const LEADER_LEAVING_A_SURVIVOR: &str = r#"
lease=$1; pidfile=$2; closed=0
for f in /proc/$$/fd/*; do
  [ "$(readlink "$f")" = "$lease" ] || continue
  fd=${f##*/}
  exec {fd}>&-
  closed=1
done
[ "$closed" = 1 ] || exit 4
for f in /proc/$$/fd/*; do
  [ "$(readlink "$f")" = "$lease" ] && exit 3
done
sleep 30 &
echo $! > "$pidfile"
exit 0
"#;

    #[cfg(target_os = "linux")]
    /// A descendant left behind in its leader's process group, ended on drop so a
    /// failed assertion cannot leave a sleeper running.
    struct Survivor {
        group: i32,
    }

    #[cfg(target_os = "linux")]
    impl Survivor {
        fn end(&self) {
            unsafe { libc::killpg(self.group, libc::SIGKILL) };
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Survivor {
        fn drop(&mut self) {
            self.end();
        }
    }

    #[cfg(target_os = "linux")]
    /// Spawns the leader of [`LEADER_LEAVING_A_SURVIVOR`] with the lease inherited,
    /// in a process group of its own. The caller records the group if the test
    /// needs it, and drops its own copy of the lease.
    fn spawn_leader_leaving_a_survivor(
        lease: &ProviderLease,
        path: &std::path::Path,
        pidfile: &std::path::Path,
    ) -> tokio::process::Child {
        let mut command = tokio::process::Command::new("bash");
        command
            .arg("-c")
            .arg(LEADER_LEAVING_A_SURVIVOR)
            .arg("bash")
            .arg(std::fs::canonicalize(path).expect("lease path"))
            .arg(pidfile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        lease.inherit_into(&mut command);
        command.spawn().expect("spawn bash for the leader")
    }

    #[cfg(target_os = "linux")]
    /// Waits for the leader and proves the setup the survivor tests rely on: the
    /// leader succeeded, its sleeping descendant is alive in the leader's group,
    /// the group exists, and the descendant holds no descriptor on the lease.
    async fn await_survivor(
        mut child: tokio::process::Child,
        path: &std::path::Path,
        pidfile: &std::path::Path,
    ) -> Survivor {
        let group = child.id().expect("leader pid") as i32;
        let status = child.wait().await.expect("wait for the leader");
        assert_eq!(
            status.code(),
            Some(0),
            "the leader did not set up its survivor (3: lease still open, 4: no lease found, 127: command missing)"
        );
        let descendant: i32 = std::fs::read_to_string(pidfile)
            .expect("the leader records its descendant")
            .trim()
            .parse()
            .expect("descendant pid");
        let survivor = Survivor { group };

        let status_file = std::fs::read_to_string(format!("/proc/{descendant}/status"))
            .expect("the descendant is running");
        assert!(
            !status_file.lines().any(|line| line.starts_with("State:\tZ")),
            "the descendant is already a zombie: {status_file}"
        );
        assert_eq!(
            unsafe { libc::getpgid(descendant) },
            group,
            "the descendant is in the leader's group"
        );
        assert_eq!(unsafe { libc::killpg(group, 0) }, 0, "the group exists");

        let lease = std::fs::canonicalize(path).expect("lease path");
        for entry in std::fs::read_dir(format!("/proc/{descendant}/fd")).expect("descendant fds") {
            let target = std::fs::read_link(entry.expect("fd entry").path());
            assert_ne!(
                target.ok().as_deref(),
                Some(lease.as_path()),
                "the descendant still holds the lease"
            );
        }
        survivor
    }

    /// Spawns a shell that holds the lease, as a provider does.
    fn spawn_holder(lease: ProviderLease, script: &str) -> tokio::process::Child {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        lease.inherit_into(&mut command);
        let child = command.spawn().expect("spawn");
        let pid = child.id().expect("pid");
        lease.record_group(pid).expect("record group");
        child
    }

    #[tokio::test]
    async fn a_missing_lease_file_is_never_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(prove_absent(&lease_path(&dir)).is_err());
    }

    #[tokio::test]
    async fn a_lease_survives_its_creator_and_is_free_only_after_the_provider_exits() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        let mut child = spawn_holder(lease, "sleep 30");

        // The provider's lock outlives SlashIt's own hold, which is released once
        // the lease is consumed by spawning.
        assert!(matches!(prove_absent(&path), Err(reason) if reason.contains("still holds")));

        let pid = child.id().unwrap() as i32;
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        let _ = child.wait().await;
        wait_until_proven_absent(&path).await;
    }

    /// Linux only: the leader finds its descriptors through `/proc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_descendant_that_closes_the_lease_is_still_seen_through_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let pidfile = dir.path().join("descendant.pid");
        let lease = acquire(&path).unwrap().expect("unix lease");
        let child = spawn_leader_leaving_a_survivor(&lease, &path, &pidfile);
        lease.record_group(child.id().unwrap()).expect("record group");
        drop(lease);
        let survivor = await_survivor(child, &path, &pidfile).await;

        // The lock is free, since nothing holds the lease, but the group still has
        // a live member: the provider is seen only through its group.
        wait_until_lock_free(&path).await;
        let result = settled(|| prove_absent(&path)).await;
        assert!(
            matches!(&result, Err(reason) if reason.contains("process group")),
            "{result:?}"
        );

        // Once the group is empty, the same record admits.
        survivor.end();
        wait_until_proven_absent(&path).await;
    }

    #[tokio::test]
    async fn a_free_lock_with_an_empty_group_is_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        let mut child = spawn_holder(lease, "exit 0");
        let _ = child.wait().await;
        assert_eq!(settled(|| prove_absent(&path)).await, Ok(()));
    }

    #[tokio::test]
    async fn a_second_acquire_while_the_lease_is_held_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        let mut child = spawn_holder(lease, "sleep 30");
        assert!(acquire(&path).is_err());
        let pid = child.id().unwrap() as i32;
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        let _ = child.wait().await;
        wait_until_proven_absent(&path).await;
        assert!(settled(|| acquire(&path).map_err(|error| error.to_string())).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_group_whose_record_cannot_be_written_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        std::fs::write(&path, "spawning\n").unwrap(); // the legacy spawn mark
        drop(lease);
        // A read-only descriptor makes the record write fail, as a full disk would.
        let read_only = ProviderLease::read_only_for_test(&path).unwrap();
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().expect("spawn");
        let pid = child.id().expect("pid");

        assert!(read_only.record_group(pid).is_err());

        let _ = child.wait().await;
        // The group was ended by the failed record, so nothing is left to account for.
        wait_until_group_gone(pid as i32).await;
        // The mark was not replaced, so the failed record does not read as absence.
        wait_until_lock_free(&path).await;
        assert!(matches!(settled(|| prove_absent(&path)).await, Err(reason) if reason.contains("may have started")));
    }

    #[tokio::test]
    async fn a_spawn_mark_without_a_recorded_group_is_never_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        // SlashIt died after the mark and before any spawn, so the lock is free
        // and no group exists. The mark still refuses absence.
        std::fs::write(&path, "spawning\n").unwrap(); // the legacy spawn mark
        drop(lease);
        wait_until_lock_free(&path).await;
        assert!(matches!(settled(|| prove_absent(&path)).await, Err(reason) if reason.contains("may have started")));
    }

    #[tokio::test]
    async fn a_spawn_mark_cleared_after_a_failed_spawn_is_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        lease.mark_spawning().unwrap();
        // The spawn itself failed, so no child exists and the record is empty again.
        lease.clear_spawn_mark().unwrap();
        drop(lease);
        wait_until_proven_absent(&path).await;
    }

    #[tokio::test]
    async fn a_partly_written_record_is_never_proven_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        std::fs::write(&path, b"12x\n").unwrap();
        assert!(matches!(settled(|| prove_absent(&path)).await, Err(reason) if reason.contains("may have started")));
    }

    /// The legacy reader cannot judge a v2 record, so both forms stay protected,
    /// and it still reads an empty record as absence.
    #[tokio::test]
    async fn a_v2_record_is_never_a_legacy_pid_so_an_older_build_protects_it() {
        use super::record::{encode, Record};
        use super::Attempt;
        let attempt = Attempt { id: 1, nonce: 2 };
        for record in [Record::Intent(attempt), Record::Group { attempt, pid: 4242 }] {
            // A build before v2 judges only a bare pid as absence. Any v2 text is
            // not one, so that build keeps the Task protected.
            let text = encode(&record);
            assert!(text.trim().parse::<i32>().is_err(), "{record:?} parses as a pid");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        std::fs::write(&path, encode(&Record::Intent(attempt))).unwrap();
        assert!(
            !forbids_start_once_settled(&path),
            "a crashed intent with the lock free forbids nothing"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        std::fs::write(&path, b"").unwrap();
        assert!(prove_absent(&path).is_ok());
    }

    /// Linux only: the leader finds its descriptors through `/proc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_recorded_group_protects_the_task_while_a_member_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let pidfile = dir.path().join("descendant.pid");
        let lease = acquire(&path).unwrap().expect("unix lease");
        // The provider is spawned with the lease, and SlashIt "dies" before the
        // group is recorded. The leader closes the lease, leaves a sleeping
        // descendant in its group, and exits, so the lock is free while that
        // descendant is still running.
        let child = spawn_leader_leaving_a_survivor(&lease, &path, &pidfile);
        drop(lease);
        let survivor = await_survivor(child, &path, &pidfile).await;

        wait_until_lock_free(&path).await;
        let result = settled(|| prove_absent(&path)).await;
        // The leader recorded its own group before it executed, so the record
        // protects the Task while any member of that group runs.
        assert!(
            matches!(&result, Err(reason) if reason.contains("still running")),
            "{result:?}"
        );
        assert!(
            record::decode(&std::fs::read(&path).unwrap()).is_ok(),
            "the child's group record is intact"
        );

        // Once the group is empty, the recorded group proves absence.
        survivor.end();
        wait_until_group_gone(survivor.group).await;
        let result = settled(|| prove_absent(&path)).await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn the_record_is_judged_through_the_locked_descriptor_not_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        std::fs::write(&path, "spawning\n").unwrap(); // the legacy spawn mark

        // The path now names a different, empty file. Reading it by path would
        // find no mark and report absence; the locked descriptor still has it.
        let other = dir.path().join("other.lock");
        std::fs::write(&other, b"").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        assert!(
            matches!(lease.prove_record_absent(), Err(reason) if reason.contains("may have started")),
            "the mark in the locked file must refuse"
        );
    }

    #[tokio::test]
    async fn a_launch_is_admitted_when_nothing_is_recorded_or_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        assert!(acquire_proven_when_lock_free(&path).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_launch_is_refused_while_a_spawn_mark_remains_and_keeps_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        std::fs::write(&path, "spawning\n").unwrap(); // the legacy spawn mark
        drop(lease);
        wait_until_lock_free(&path).await;

        let refused = acquire_proven_when_lock_free(&path).await;
        assert!(matches!(&refused, Err(reason) if reason.contains("may have started")), "{refused:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "spawning\n");
    }

    /// Linux only: the leader finds its descriptors through `/proc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_launch_is_refused_when_its_record_shows_a_group_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let pidfile = dir.path().join("descendant.pid");
        let lease = acquire(&path).unwrap().expect("unix lease");
        // The leader closes its lease, leaves a sleeping descendant in its group,
        // and exits. The lock is free, and the group was recorded.
        let child = spawn_leader_leaving_a_survivor(&lease, &path, &pidfile);
        let pid = child.id().unwrap() as i32;
        lease.record_group(pid as u32).expect("record group");
        drop(lease);
        let survivor = await_survivor(child, &path, &pidfile).await;
        wait_until_lock_free(&path).await;

        let refused = acquire_proven_when_lock_free(&path).await;
        let recorded = std::fs::read_to_string(&path).unwrap();
        assert!(
            matches!(&refused, Err(reason) if reason.contains("process group")),
            "{refused:?}"
        );
        assert_eq!(recorded, format!("{pid}\n"), "the recorded group is not overwritten");

        // The group is what refused: once it is empty, the same record admits.
        survivor.end();
        wait_until_proven_absent(&path).await;
        let admitted = acquire_proven_when_lock_free(&path).await;
        assert!(matches!(&admitted, Ok(Some(_))), "{admitted:?}");
    }

    #[tokio::test]
    async fn a_completed_provider_with_a_marked_and_recorded_group_releases_eligibility() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        let lease = acquire(&path).unwrap().expect("unix lease");
        lease.mark_spawning().unwrap();
        let mut child = spawn_holder(lease, "exit 0");
        let _ = child.wait().await;
        wait_until_proven_absent(&path).await;
    }

    #[tokio::test]
    async fn a_missing_lease_is_admitted_only_for_a_task_that_never_checked_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        assert_eq!(prove_absent_for_start(&path, true), Ok(()));
        assert_eq!(
            prove_absent_for_start(&path, false),
            Err(UNLEASED_CHECKOUT_REFUSAL.to_string()),
            "a missing lease is not evidence that an earlier provider is absent"
        );

        let lease = acquire(&path).unwrap().expect("unix lease");
        std::fs::write(&path, "spawning\n").unwrap(); // the legacy spawn mark
        drop(lease);
        assert!(
            prove_absent_for_start(&path, true).is_err(),
            "a lease file that exists is judged by its record, whatever the Task says"
        );
    }

    #[tokio::test]
    async fn a_lease_with_an_empty_record_and_a_free_lock_proves_absence_for_a_checked_out_task() {
        let dir = tempfile::tempdir().unwrap();
        let path = lease_path(&dir);
        drop(acquire(&path).unwrap().expect("unix lease"));
        assert_eq!(settled(|| prove_absent_for_start(&path, false)).await, Ok(()));
    }
}

/// Platform-neutral. The Windows branch is exercised through the pure rule,
/// because no lease file is ever created there.
#[cfg(test)]
mod admission_on_every_platform {
    use super::*;

    #[test]
    fn a_task_that_never_checked_out_starts_its_first_attempt_without_a_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        assert_eq!(prove_absent_for_start(&path, true), Ok(()));
        assert!(missing_lease_admits(true, true));
        assert!(missing_lease_admits(true, false));
    }

    #[test]
    fn where_leases_exist_a_checked_out_task_without_a_lease_is_refused() {
        assert!(!missing_lease_admits(false, true));
    }

    #[test]
    fn where_no_lease_can_exist_a_checked_out_task_is_not_gated_by_the_missing_lease() {
        assert!(missing_lease_admits(false, false));
    }

    #[cfg(unix)]
    #[test]
    fn this_platform_refuses_a_checked_out_task_without_a_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        assert_eq!(
            prove_absent_for_start(&path, false),
            Err(UNLEASED_CHECKOUT_REFUSAL.to_string())
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn this_platform_starts_a_checked_out_task_without_a_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        assert_eq!(prove_absent_for_start(&path, false), Ok(()));
        assert!(!record_forbids_start(&path));
    }

    #[cfg(not(unix))]
    #[test]
    fn a_new_attempt_is_never_provable_on_this_platform() {
        let dir = tempfile::tempdir().unwrap();
        assert!(prove_absent(&dir.path().join("task.lock")).is_err());
    }
}

#[cfg(all(test, unix))]
mod child_record_tests {
    use super::imp::record_own_group_in_child;
    use super::record::{self, Record};
    use super::Attempt;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::path::Path;

    const ATTEMPT: Attempt = Attempt {
        id: 9,
        nonce: 0xfeed_face_0bad_f00d_0123_4567_89ab_cdef,
    };

    /// A lease file holding the parent's intent, opened read and write as a lease is.
    fn intent_file(dir: &Path) -> (std::fs::File, std::path::PathBuf) {
        let path = dir.join("task.lock");
        std::fs::write(&path, record::encode(&Record::Intent(ATTEMPT))).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (file, path)
    }

    /// A command that leaves `marker` behind if, and only if, it executes.
    fn marking_command(marker: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("touch '{}'", marker.display()));
        command.process_group(0);
        command
    }

    #[test]
    fn a_child_records_its_own_group_before_it_executes() {
        let dir = tempfile::tempdir().unwrap();
        let (file, path) = intent_file(dir.path());
        let marker = dir.path().join("executed");
        let fd = file.as_raw_fd();
        let mut command = marking_command(&marker);
        // Safety: the hook calls only the functions `record_own_group_in_child` documents.
        unsafe {
            command.pre_exec(move || record_own_group_in_child(fd, ATTEMPT));
        }
        let mut child = command.spawn().expect("the record succeeds, so the spawn succeeds");
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        assert!(marker.exists(), "the provider executed");
        let recorded = std::fs::read(&path).unwrap();
        assert_eq!(
            record::decode(&recorded),
            Ok(Record::Group { attempt: ATTEMPT, pid }),
            "the group recorded by the child is its own pid"
        );
    }

    #[test]
    fn a_failed_child_record_stops_the_provider_before_it_executes() {
        let dir = tempfile::tempdir().unwrap();
        let (_file, path) = intent_file(dir.path());
        let marker = dir.path().join("executed");
        let mut command = marking_command(&marker);
        // A descriptor that is not open, so the record write fails.
        unsafe {
            command.pre_exec(move || record_own_group_in_child(-1, ATTEMPT));
        }
        assert!(command.spawn().is_err(), "a failed record fails the spawn");
        assert!(!marker.exists(), "the provider never executed");
        assert_eq!(
            record::decode(&std::fs::read(&path).unwrap()),
            Ok(Record::Intent(ATTEMPT)),
            "the parent's intent is untouched"
        );
    }
}

#[cfg(all(test, unix))]
mod v2_judgement_tests {
    use super::record::Record;
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    fn attempt() -> Attempt {
        Attempt { id: 3, nonce: 0x0a0b_0c0d_0e0f_1011_1213_1415_1617_1819 }
    }

    /// A group that is running, and a pid whose group is gone.
    fn running_group() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    #[test]
    fn an_intent_with_the_lock_free_proves_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut lease = acquire(&path).unwrap().unwrap();
        lease.bind_attempt(attempt());
        lease.mark_spawning().unwrap();
        drop(lease);
        assert_eq!(std::fs::read(&path).unwrap(), record::encode(&Record::Intent(attempt())).into_bytes());
        assert!(
            prove_absent_once_settled(&path).is_ok(),
            "an intent with no group was never executed"
        );
    }

    /// A finished probe must not keep the lock through a copy of its descriptor. A
    /// fork that inherits the probe's descriptor shares its lock until it execs, so
    /// closing the probe's own descriptor is not enough; the probe unlocks itself.
    #[test]
    fn a_finished_probe_does_not_keep_the_lock_through_a_copy_of_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        drop(acquire(&path).unwrap().unwrap());
        super::imp::arm_probe_copy();
        assert!(
            prove_absent_once_settled(&path).is_ok(),
            "an empty lease with the lock free is absent"
        );
        let copy = super::imp::take_probe_copy().expect("the probe kept a copy of its descriptor");
        assert!(
            acquire_once_free(&path),
            "a copy of a finished probe's descriptor must not hold the lock"
        );
        drop(copy);
    }

    /// Acquires the lease within a bounded time. A busy lock from a fork in another
    /// test thread clears once that fork execs; a copy this test keeps alive never
    /// clears, so the regression still fails.
    fn acquire_once_free(path: &std::path::Path) -> bool {
        for _ in 0..200 {
            if matches!(acquire(path), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    /// The exact-attempt probe releases its lock the same way, so a copy of its
    /// descriptor cannot keep a later launch refused.
    #[test]
    fn an_exact_attempt_probe_does_not_keep_the_lock_through_a_copy_of_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        drop(acquire(&path).unwrap().unwrap());
        super::imp::arm_probe_copy();
        // Retried past a transient busy lock, which stops the probe before its copy.
        let mut copy = None;
        for _ in 0..200 {
            let _ = exact_attempt_evidence(&path, attempt());
            if let Some(taken) = super::imp::take_probe_copy() {
                copy = Some(taken);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let copy = copy.expect("the probe kept a copy of its descriptor");
        assert!(
            acquire_once_free(&path),
            "a copy of a finished probe's descriptor must not hold the lock"
        );
        drop(copy);
    }

    /// The old premise was that a lock-free reader cannot tell a crash from a live
    /// launch. With the lock free, no child that could execute exists, so the
    /// intent must not hold the Task in the queue forever. The locked launch
    /// judgement still decides admission.
    #[test]
    fn an_intent_forbids_a_start_only_while_a_launch_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        std::fs::write(&path, record::encode(&Record::Intent(attempt()))).unwrap();
        assert!(
            !forbids_start_once_settled(&path),
            "a crashed intent with the lock free must not block promotion"
        );
        // A live launch holds the lock through its lease, so take it that way.
        // A held lock is a stable refusal, so this reading needs no settling.
        let live = acquire(&path).unwrap().unwrap();
        assert!(record_forbids_start(&path), "an intent under a live launch's lock forbids a start");
        drop(live);
        assert!(
            !forbids_start_once_settled(&path),
            "once the launch ends, the crashed intent no longer forbids"
        );
    }

    #[test]
    fn a_group_record_forbids_a_start_only_while_its_group_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut sleeper = running_group();
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid: sleeper.id() })).unwrap();
        assert!(record_forbids_start(&path), "a running group forbids a start");
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        assert!(!record_forbids_start(&path), "a group that is gone does not forbid a start");
    }

    #[test]
    fn a_group_that_still_runs_blocks_the_intent_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut sleeper = running_group();
        let pid = sleeper.id();
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid })).unwrap();
        let lease = acquire(&path);
        // The lock is free because the sleeper holds no descriptor, so the
        // judgement under the lock is the only thing that refuses the write.
        let lease = lease.unwrap().unwrap();
        assert!(lease.mark_spawning().is_err(), "a running group must not be overwritten");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            record::encode(&Record::Group { attempt: attempt(), pid }).into_bytes(),
            "the group record is unchanged"
        );
        let _ = sleeper.kill();
        let _ = sleeper.wait();
    }

    #[test]
    fn a_damaged_v2_record_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut damaged = record::encode(&Record::Intent(attempt())).into_bytes();
        damaged[30] ^= 0x01;
        std::fs::write(&path, damaged).unwrap();
        assert!(prove_absent(&path).is_err(), "a record that does not decode is never absence");
    }

    /// A child record that names another pid, another attempt, or no group is a
    /// failed verification. Once the launch marks that record unverified, no
    /// judgement may prove absence from it, even when the group it named is gone.
    #[test]
    fn a_child_record_for_another_group_fails_and_is_never_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut lease = acquire(&path).unwrap().unwrap();
        lease.bind_attempt(attempt());
        let other_attempt = Attempt { id: 9, nonce: 1 };
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid: 4242 })).unwrap();
        assert!(lease.verify_child(4242).is_ok(), "the child's own group verifies");
        assert!(lease.verify_child(4243).is_err(), "a pid other than the one spawn returned fails");
        std::fs::write(&path, record::encode(&Record::Group { attempt: other_attempt, pid: 4242 })).unwrap();
        assert!(lease.verify_child(4242).is_err(), "another attempt's group fails");
        std::fs::write(&path, record::encode(&Record::Intent(attempt()))).unwrap();
        assert!(lease.verify_child(4242).is_err(), "an intent is not the child's group");

        // The named group is a finished one, so the record would prove absence if
        // it were left as it is. Checked through the record, which needs no lock.
        let mut finished = std::process::Command::new("true").process_group(0).spawn().unwrap();
        let gone = finished.id();
        finished.wait().unwrap();
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid: gone })).unwrap();
        assert!(!record_forbids_start(&path), "precondition: the named group is gone");
        lease.mark_unverified().unwrap();
        drop(lease);
        assert!(
            prove_absent_once_settled(&path).is_err(),
            "an unverified record never proves absence"
        );
        assert!(record_forbids_start(&path), "and it forbids a start");
    }

    /// Exact-launch evidence, read past the transient busy lock a concurrent fork
    /// can cause. A fork only refuses, so the answer settles once that fork execs.
    fn exact_evidence_once_settled(path: &std::path::Path, attempt: Attempt) -> ExactAttemptEvidence {
        for _ in 0..500 {
            match exact_attempt_evidence(path, attempt) {
                ExactAttemptEvidence::Unproven(reason) if reason.contains("still holds") => {}
                other => return other,
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        exact_attempt_evidence(path, attempt)
    }

    /// Exact settlement is only ever the exact intent of the exact launch with
    /// the lock free. A newer or older run, a group record, a held lock and a
    /// missing lease are all unproven, so a restart cannot settle another launch.
    #[test]
    fn exact_evidence_settles_only_the_exact_intent_with_the_lock_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let launch = attempt();
        let newer = Attempt { id: launch.id + 1, nonce: launch.nonce };
        assert!(
            matches!(exact_attempt_evidence(&path, launch), ExactAttemptEvidence::Unproven(_)),
            "a missing lease is unproven"
        );
        std::fs::write(&path, record::encode(&Record::Intent(launch))).unwrap();
        assert_eq!(exact_evidence_once_settled(&path, launch), ExactAttemptEvidence::NeverExecuted);
        let other_task = Attempt { id: launch.id, nonce: launch.nonce ^ 1 };
        for (who, other) in [("a newer launch", newer), ("another Task's launch", other_task)] {
            match exact_evidence_once_settled(&path, other) {
                ExactAttemptEvidence::Unproven(reason) => {
                    assert!(reason.contains("exactly this launch"), "{who}: {reason}");
                }
                evidence => panic!("{who} is not the recorded intent: {evidence:?}"),
            }
        }
        std::fs::write(&path, record::encode(&Record::Group { attempt: launch, pid: 4242 })).unwrap();
        assert!(
            matches!(exact_evidence_once_settled(&path, launch), ExactAttemptEvidence::Unproven(_)),
            "a group record is never never-executed"
        );
        std::fs::write(&path, record::encode(&Record::Intent(launch))).unwrap();
        let live = acquire(&path).unwrap().unwrap();
        assert!(
            matches!(exact_attempt_evidence(&path, launch), ExactAttemptEvidence::Unproven(_)),
            "a live launch holds the lock, so its intent is not evidence"
        );
        drop(live);
    }

    /// Short positional writes are continued from where they stopped, so the
    /// record lands whole, one byte per call here.
    #[test]
    fn a_short_write_is_continued_until_the_whole_record_is_written() {
        let encoded = record::encode(&Record::Intent(attempt()));
        let mut sink = vec![0u8; encoded.len()];
        imp::write_all_with(encoded.as_bytes(), 0, |chunk, at| {
            let n = chunk.len().min(1);
            sink[at as usize..at as usize + n].copy_from_slice(&chunk[..n]);
            Ok(n)
        })
        .unwrap();
        assert_eq!(sink, encoded.as_bytes());
    }

    /// An interrupted write is retried, and a write that makes no progress is an
    /// error rather than a silent success. A fatal errno is returned unchanged.
    #[test]
    fn an_interrupted_write_is_retried_and_no_progress_or_a_fatal_error_is_reported() {
        let mut interrupts = 3;
        let mut calls = 0;
        imp::write_all_with(b"abc", 0, |chunk, _| {
            calls += 1;
            if interrupts > 0 {
                interrupts -= 1;
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            Ok(chunk.len())
        })
        .unwrap();
        assert_eq!(calls, 4, "three interrupted calls, then one full write");
        let stalled = imp::write_all_with(b"abc", 0, |_, _| Ok(0));
        assert_eq!(stalled.unwrap_err().raw_os_error(), Some(libc::EIO));
        let full = imp::write_all_with(b"abc", 0, |_, _| Err(std::io::Error::from_raw_os_error(libc::ENOSPC)));
        assert_eq!(full.unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    }

    /// An intent that is published but whose sync fails refuses the spawn. No
    /// child is created, so the lock-free intent is correctly absence.
    #[test]
    fn a_failed_intent_sync_refuses_the_spawn_and_creates_no_child() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut lease = acquire(&path).unwrap().unwrap();
        lease.bind_attempt(attempt());
        imp::test_record_failure::fail_next_syncs(1);
        assert!(lease.mark_spawning().is_err(), "an intent that is not durable refuses the spawn");
        drop(lease);
        // The intent was published before its sync failed, so the bytes are there.
        assert_eq!(
            std::fs::read(&path).unwrap(),
            record::encode(&Record::Intent(attempt())).into_bytes(),
            "the intent is published but not confirmed"
        );
        assert!(
            prove_absent_once_settled(&path).is_ok(),
            "no child was created after the failed intent, so the lock-free intent is absence"
        );
    }

    /// A lease that a second name also reaches is not the Task's only lease, so
    /// the lock is not trusted and the launch is refused.
    #[test]
    fn a_lease_with_a_second_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        std::fs::write(&path, b"").unwrap();
        std::fs::hard_link(&path, dir.path().join("alias.lock")).unwrap();
        assert!(acquire(&path).is_err(), "two names for one lease are refused");
        assert!(prove_absent(&path).is_err(), "and absence cannot be shown from it");
    }

    /// A transient write failure is retried, and the unverified mark still lands.
    #[test]
    fn an_unverified_mark_retried_past_transient_failures_lands_and_forbids_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut lease = acquire(&path).unwrap().unwrap();
        lease.bind_attempt(attempt());
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid: 4242 })).unwrap();
        imp::test_record_failure::fail_next_marks(2);
        lease.mark_unverified().expect("the third attempt lands");
        drop(lease);
        assert_eq!(std::fs::read(&path).unwrap(), b"unverified\n");
        assert!(prove_absent_once_settled(&path).is_err(), "an unverified record never proves absence");
    }

    /// When every attempt fails, the error reaches the caller. The record is left
    /// as it was, which is the residual the launch must report, not hide.
    #[test]
    fn an_unverified_mark_that_never_lands_is_an_error_and_leaves_the_record_for_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut lease = acquire(&path).unwrap().unwrap();
        lease.bind_attempt(attempt());
        let group = record::encode(&Record::Group { attempt: attempt(), pid: 4242 });
        std::fs::write(&path, &group).unwrap();
        imp::test_record_failure::fail_next_marks(3);
        let error = lease.mark_unverified().expect_err("all three attempts fail");
        assert!(error.to_string().contains("injected mark failure"), "{error}");
        drop(lease);
        assert_eq!(std::fs::read(&path).unwrap(), group.into_bytes(), "the record is unchanged");
    }

    #[test]
    fn a_group_that_is_gone_proves_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let mut finished = std::process::Command::new("true").process_group(0).spawn().unwrap();
        let pid = finished.id();
        finished.wait().unwrap();
        std::fs::write(&path, record::encode(&Record::Group { attempt: attempt(), pid })).unwrap();
        assert!(prove_absent(&path).is_ok(), "a group that no longer exists is absent");
    }
}
