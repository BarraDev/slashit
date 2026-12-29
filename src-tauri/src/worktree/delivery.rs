// SPDX-License-Identifier: MPL-2.0
//! What a Task Checkout can prove about its work reaching the remote.
//!
//! Two questions, both answered from Git alone:
//!
//! - [`checkout_snapshot`]: what exactly is in the checkout right now, as a
//!   tree object. Two snapshots differ exactly when something changed in
//!   between, which is how an apply knows that one fix agent edited a file.
//! - [`RemoteBranch`]: where the pull request's branch is on `origin` after a
//!   refresh, and whether a given commit is contained in it.
//!
//! Neither one decides whether a review reply may be posted; that rule lives
//! with the PR review commands. Nothing here is called from rendering code:
//! [`RemoteBranch::refresh`] reaches the network, so only a user-started
//! command that already talks to the forge may call it.

use std::path::Path;

use super::remote_read::{self, Stop};
use super::restack;

/// The tree of everything in the checkout at `working_dir`: tracked changes,
/// untracked files and deletions, without touching the checkout's index, its
/// files or its branch.
///
/// The scratch index starts from HEAD, then is updated from the working tree and
/// written out as a tree. It is not a copy of the checkout's index: a copy gets
/// a new file time, so Git can trust a cached entry whose size and time match an
/// edit made in the same moment and report a stale blob. Files Git ignores are
/// not part of it, as they are not part of a commit.
pub async fn checkout_snapshot(working_dir: &str) -> Result<String, String> {
    let scratch = std::env::temp_dir().join(format!("slashit-snapshot-{}.index", uuid::Uuid::new_v4()));
    let result = snapshot_with_index(working_dir, &scratch).await;
    let _ = tokio::fs::remove_file(&scratch).await;
    result
}

async fn snapshot_with_index(working_dir: &str, index: &Path) -> Result<String, String> {
    let run = |args: Vec<String>| {
        let index = index.to_path_buf();
        async move {
            let output = crate::host_process::tokio_command("git")
                .args(&args)
                .env("GIT_INDEX_FILE", &index)
                .env("LC_ALL", "C")
                .env("LANGUAGE", "C")
                .current_dir(working_dir)
                .output()
                .await
                .map_err(|e| format!("could not run git: {e}"))?;
            if output.status.success() {
                Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
            } else {
                Err(format!(
                    "git {} failed: {}",
                    args.first().map_or("", String::as_str),
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
        }
    };
    // A repository without a commit yet has no HEAD to read: start empty.
    let _ = run(vec!["read-tree".into(), "HEAD".into()]).await;
    // A file staged with `git add -f` despite an ignore rule is part of the commit,
    // but `add -A` skips it in this scratch index, so its additions are added here.
    // The real index is read, not the scratch one. A path deleted since staging is
    // left out, as `add -A` would drop it.
    let staged = crate::host_process::tokio_command("git")
        .args(["diff", "--cached", "--no-renames", "--name-only", "--diff-filter=A", "-z"])
        .current_dir(working_dir)
        .output()
        .await
        .map_err(|e| format!("could not run git: {e}"))?;
    if !staged.status.success() {
        return Err(format!(
            "git diff --cached failed: {}",
            String::from_utf8_lossy(&staged.stderr).trim()
        ));
    }
    let forced: Vec<String> = String::from_utf8_lossy(&staged.stdout)
        .split('\0')
        .filter(|p| !p.is_empty() && Path::new(working_dir).join(p).symlink_metadata().is_ok())
        .map(str::to_string)
        .collect();
    if !forced.is_empty() {
        // `:(literal)`: a name with glob characters must not match other, unstaged files.
        let mut args = vec!["add".to_string(), "-f".to_string(), "--".to_string()];
        args.extend(forced.into_iter().map(|p| format!(":(literal){p}")));
        run(args).await?;
    }
    run(vec!["add".into(), "-A".into()]).await?;
    run(vec!["write-tree".into()]).await
}

/// What [`effect_survives_in`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survival {
    /// The change is in the commit, where it was made.
    Present,
    /// The change is not in the commit, or can never be shown to be: an edit
    /// removed or overwrote it, a path cannot be named, or the trees that record
    /// the change no longer exist. The evidence is of no further use.
    Absent,
    /// Git could not be asked (it would not start, or failed on objects that
    /// exist), or the change's own lines were left alone but where they belong
    /// cannot be told. Nothing may be claimed; the evidence must be kept.
    Unknown,
}

/// Whether the change between the trees `before` and `after` (what one fix
/// agent did) is still in `commit`, path by path.
///
/// Every path the change touched must be in the commit exactly as the agent
/// left it: absent if it deleted it, otherwise with the same file mode, and
/// either the very same content (blob) or, where another edit has since
/// changed the same file, with the agent's hunks still in place. That last
/// check needs three things of the path's own patch: it no longer applies
/// forwards to the commit; it reverse-applies to the commit; and the change
/// that reverse-applying leaves to be redone, diffed against the commit, has
/// the hunk positions the agent's change had, or those positions moved by
/// exactly the lines other edits added or removed above them. A move counts
/// only when the diff from the agent's tree to the commit leaves every line of
/// the hunk, its context included, untouched, and carries no block from one side
/// of the hunk to the other ([`shifted_markers`]). A hunk that only fits
/// somewhere else in the file therefore does not count. A hunk at the start or
/// end of the file, which Git reverse-applies only there, counts by that same
/// diff once another edit extends the file past it. The
/// positions are compared from the diffs themselves, never from what Git
/// prints in words, so the user's language cannot loosen the rule. Fixes that
/// share a file but not its hunks are both present, also when one of them moves
/// the other's lines.
///
/// A change that fails these checks is [`Survival::Absent`] only when the diff
/// shows its own lines removed, overwritten or put back
/// ([`own_change_is_gone`]). Otherwise, as when another fix edits its context, it
/// is [`Survival::Unknown`]: not claimed, and not forgotten either.
///
/// Content that Git does not diff as text has no lines to compare. Such a path, on
/// either side, is proven only by the exact blob: the one the agent left is there, the
/// one it started from is gone, and any other content is [`Survival::Unknown`].
///
/// Git runs with the C locale, with the user's diff, rename and whitespace
/// settings turned off, and reads the objects themselves, not what a replace ref
/// shows in their place. A path that is not valid UTF-8, or trees that are gone,
/// are [`Survival::Absent`]; a Git that cannot be run is [`Survival::Unknown`].
pub async fn effect_survives_in(working_dir: &str, before: &str, after: &str, commit: &str) -> Survival {
    let git = |args: Vec<String>, index: Option<std::path::PathBuf>| async move {
        let mut cmd = crate::host_process::tokio_command("git");
        cmd.args(["--no-replace-objects", "--literal-pathspecs", "-c", "apply.ignoreWhitespace=false", "-c", "apply.whitespace=nowarn"])
            .args(&args)
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .current_dir(working_dir);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.output().await.ok()
    };
    let strings = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let succeeded = |o: &Option<std::process::Output>| o.as_ref().is_some_and(|o| o.status.success());
    // Hunk positions of a patch: its `@@ -a,b +c,d @@` markers.
    let hunk_markers = |patch: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(patch)
            .lines()
            .filter(|l| l.starts_with("@@ -"))
            .map(|l| l.split(" @@").next().unwrap_or(l).to_string())
            .collect()
    };

    // Objects that exist but could not be read are unknown; objects that are
    // gone are not coming back.
    for (object, kind) in [(before, "tree"), (after, "tree"), (commit, "commit")] {
        let probe = git(strings(&["cat-file", "-e", &format!("{object}^{{{kind}}}")]), None).await;
        match probe {
            None => return Survival::Unknown,
            Some(o) if !o.status.success() => return Survival::Absent,
            Some(_) => {}
        }
    }

    let raw = git(
        strings(&["diff-tree", "-r", "-z", "--raw", "--no-renames", "--no-ext-diff", "--no-color", "--full-index", before, after]),
        None,
    )
    .await;
    let Some(raw) = raw.filter(|o| o.status.success()) else { return Survival::Unknown };
    // A path that is not valid UTF-8 cannot be handed back to Git by name, so
    // nothing about it can be checked: never proven, never a lossy guess.
    let Ok(text) = String::from_utf8(raw.stdout) else { return Survival::Absent };
    // ":<old mode> <new mode> <old blob> <new blob> <status>\0<path>\0" ...
    let mut parts = text.split('\0').filter(|p| !p.is_empty());
    let mut changes: Vec<(String, String, String, String, String)> = Vec::new(); // status, mode, blob, path, blob before
    while let (Some(meta), Some(path)) = (parts.next(), parts.next()) {
        let fields: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if fields.len() != 5 {
            return Survival::Unknown;
        }
        changes.push((fields[4].to_string(), fields[1].to_string(), fields[3].to_string(), path.to_string(), fields[2].to_string()));
    }
    if changes.is_empty() {
        return Survival::Absent;
    }

    let mut listing = strings(&["ls-tree", "-r", "-z", "--full-tree", commit, "--"]);
    listing.extend(changes.iter().map(|c| c.3.clone()));
    let listed = git(listing, None).await;
    let Some(listed) = listed.filter(|o| o.status.success()) else { return Survival::Unknown };
    let Ok(listed) = String::from_utf8(listed.stdout) else { return Survival::Absent };
    let mut in_commit: std::collections::HashMap<&str, (&str, &str)> = Default::default();
    for entry in listed.split('\0').filter(|e| !e.is_empty()) {
        let Some((meta, path)) = entry.split_once('\t') else { return Survival::Unknown };
        let mut f = meta.split(' ');
        let (Some(mode), Some(_kind), Some(blob)) = (f.next(), f.next(), f.next()) else { return Survival::Unknown };
        in_commit.insert(path, (mode, blob));
    }

    // Each with whether the commit holds exactly what the agent started from.
    let mut needs_patch: Vec<(&str, bool)> = Vec::new();
    for (status, mode, blob, path, blob_before) in &changes {
        match (status.as_str(), in_commit.get(path.as_str())) {
            ("D", None) => {}
            ("D", Some(_)) => return Survival::Absent,
            (_, None) => return Survival::Absent,
            (_, Some((commit_mode, commit_blob))) => {
                if commit_mode != mode {
                    return Survival::Absent;
                }
                // A change of mode alone is there with its mode, whatever the content became.
                if commit_blob != blob && blob_before != blob {
                    needs_patch.push((path, commit_blob == blob_before));
                }
            }
        }
    }
    if needs_patch.is_empty() {
        return Survival::Present;
    }

    let id = uuid::Uuid::new_v4();
    let index = std::env::temp_dir().join(format!("slashit-effect-{id}.index"));
    let patch_file = std::env::temp_dir().join(format!("slashit-effect-{id}.patch"));
    let verdict = async {
        let path_diff = |context: &'static str, from: String, to: String, path: String| {
            let mut args = strings(&["diff-tree", "-p", context, "--binary", "--full-index", "--no-renames", "--no-ext-diff", "--no-color"]);
            args.extend([from, to, "--".to_string(), path]);
            async move { git(args, None).await.filter(|o| o.status.success()) }
        };
        let mut unplaced = false;
        for (path, put_back) in needs_patch {
            // Each path starts from the commit.
            if !succeeded(&git(strings(&["read-tree", commit]), Some(index.clone())).await) {
                return Survival::Unknown;
            }
            let Some(diff) = path_diff("-U3", before.into(), after.into(), path.into()).await else {
                return Survival::Unknown;
            };
            // The agent's own lines, and what other edits did after it.
            let own = path_diff("-U0", before.into(), after.into(), path.into()).await;
            let since = path_diff("-U0", after.into(), commit.into(), path.into()).await;
            let (Some(own), Some(since)) = (own, since) else { return Survival::Unknown };
            let (Some(own), Some(since)) = (edits_of(&own.stdout), edits_of(&since.stdout)) else {
                // No lines to compare, and the commit's content is not the agent's.
                if put_back {
                    return Survival::Absent;
                }
                unplaced = true;
                continue;
            };
            if diff.stdout.is_empty() || tokio::fs::write(&patch_file, &diff.stdout).await.is_err() {
                return Survival::Unknown;
            }
            let p = patch_file.display().to_string();
            let apply = |reverse: bool, check: bool| {
                let mut a = vec!["apply".to_string(), "--cached".to_string()];
                if reverse {
                    a.push("--reverse".into());
                }
                if check {
                    a.push("--check".into());
                }
                a.push(p.clone());
                git(a, Some(index.clone()))
            };
            // Still applicable forwards: the change is not there, or a place like
            // the one it was made at exists elsewhere in the file.
            let forward = apply(false, true).await;
            if forward.is_none() {
                return Survival::Unknown;
            }
            if succeeded(&forward) {
                if own_change_is_gone(&own, &since, true) {
                    return Survival::Absent;
                }
                unplaced = true;
                continue;
            }
            let made = hunk_markers(&diff.stdout);
            let moved = shifted_markers(&made, &since);
            // Take the change out of a scratch copy of the commit's tree.
            // Git exits non-zero when it does not fit.
            let reversed = apply(true, false).await;
            if reversed.is_none() {
                return Survival::Unknown;
            }
            let in_place = if succeeded(&reversed) {
                let Some(tree) = git(strings(&["write-tree"]), Some(index.clone())).await.filter(|o| o.status.success()) else {
                    return Survival::Unknown;
                };
                let reverted = String::from_utf8_lossy(&tree.stdout).trim().to_string();
                // Putting it back must be a change at the same places the agent
                // made it: a hunk that only fit elsewhere moves them. Other edits
                // to the same file, such as another fix in the same commit, may
                // have moved it whole.
                let Some(redo) = path_diff("-U3", reverted, commit.into(), path.into()).await else {
                    return Survival::Unknown;
                };
                // Being at the same line numbers is not enough: lines of the same
                // length may have been put where the hunk was moved from.
                moved.as_ref() == Some(&hunk_markers(&redo.stdout))
            } else {
                // A hunk with less context on one side was made at that end of the
                // file, and Git takes it out only there. Lines added past it leave
                // it whole, unless they are the very lines it took out.
                !made.is_empty() && moved.is_some() && !puts_back(&own, &since)
            };
            if !in_place {
                if own_change_is_gone(&own, &since, false) {
                    return Survival::Absent;
                }
                unplaced = true;
            }
        }
        // Only now: a later path may still show that the change is gone.
        if unplaced { Survival::Unknown } else { Survival::Present }
    }
    .await;
    let _ = tokio::fs::remove_file(&index).await;
    let _ = tokio::fs::remove_file(&patch_file).await;
    verdict
}

/// The two ranges of a hunk marker `@@ -a,b +c,d`: `((a, b), (c, d))`.
fn marker_ranges(marker: &str) -> Option<((i64, i64), (i64, i64))> {
    let range = |text: &str| -> Option<(i64, i64)> {
        match text.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    };
    let (old, new) = marker.strip_prefix("@@ -")?.split_once(" +")?;
    Some((range(old)?, range(new)?))
}

/// One hunk of a diff without context: where its removed and added lines are, and
/// the text of both. Blank lines are left out of the text and the rest is trimmed,
/// since it only serves to recognize a line put elsewhere.
struct Edit {
    removed_at: (i64, i64),
    added_at: (i64, i64),
    removed: Vec<String>,
    added: Vec<String>,
}

/// The hunks of `patch`, a diff of one path without context. `None` when it has none:
/// a binary patch, or a change of mode alone. The contents still differ, so that must
/// never be read as "no edits".
fn edits_of(patch: &[u8]) -> Option<Vec<Edit>> {
    let mut edits: Vec<Edit> = Vec::new();
    for line in String::from_utf8_lossy(patch).lines() {
        if line.starts_with("@@ -") {
            let (removed_at, added_at) = marker_ranges(line.split(" @@").next().unwrap_or(line))?;
            edits.push(Edit { removed_at, added_at, removed: Vec::new(), added: Vec::new() });
        } else if let Some(edit) = edits.last_mut() {
            let (side, text) = match line.as_bytes().first() {
                Some(b'-') => (&mut edit.removed, line[1..].trim()),
                Some(b'+') => (&mut edit.added, line[1..].trim()),
                _ => continue,
            };
            if !text.is_empty() {
                side.push(text.to_string());
            }
        }
    }
    (!edits.is_empty()).then_some(edits)
}

/// Whether `put` holds a block of `taken`, so that the block may have been carried
/// from one to the other: any one line with a letter or digit, or a run of
/// consecutive lines that is more than half of the shorter one. One such line is
/// enough, because the rest of what was moved past may have been rewritten. Only a
/// few lines without words, such as a closing brace, say nothing: independent
/// edits share them. Blank lines are not in either.
fn carries_block(taken: &[String], put: &[String]) -> bool {
    let shorter = taken.len().min(put.len());
    if shorter == 0 {
        return false;
    }
    let has_words = |line: &&String| line.chars().any(char::is_alphanumeric);
    let worded: std::collections::HashSet<&String> = taken.iter().filter(has_words).collect();
    if put.iter().any(|line| worded.contains(line)) {
        return true;
    }
    // Too much to compare: the careful answer.
    if taken.len().saturating_mul(put.len()) > 25_000_000 {
        return true;
    }
    // For each line of `put`, the length of the run ending there.
    let mut runs = vec![0usize; put.len() + 1];
    for line in taken {
        for i in (0..put.len()).rev() {
            runs[i + 1] = if put[i] == *line { runs[i] + 1 } else { 0 };
            if runs[i + 1] * 2 > shorter {
                return true;
            }
        }
    }
    false
}

/// Whether the edits `since` add back a block that the agent's edits `own` removed.
fn puts_back(own: &[Edit], since: &[Edit]) -> bool {
    own.iter().any(|o| since.iter().any(|e| carries_block(&o.removed, &e.added)))
}

/// Whether the edits `since`, from the agent's tree to a commit, undid or
/// overwrote any of the agent's edits `own`: they remove a line it added without
/// adding it again there, or put back exactly what it only deleted, at that place
/// or, with `fits_forward` (the agent's patch applies to the commit), anywhere.
///
/// Edits next to those lines, or between two of them, do not count.
fn own_change_is_gone(own: &[Edit], since: &[Edit], fits_forward: bool) -> bool {
    own.iter().any(|o| {
        let (start, len) = o.added_at;
        since.iter().any(|e| {
            let (at, removed) = e.removed_at;
            if len > 0 {
                let overlaps = removed > 0 && at < start + len && start < at + removed;
                let kept = e.removed.is_empty() || e.added.windows(e.removed.len()).any(|w| w == e.removed);
                overlaps && !kept
            } else {
                // A range of no lines names the line it follows.
                let here = at <= start + 1 && start <= at + removed;
                !o.removed.is_empty() && e.added == o.removed && (here || fits_forward)
            }
        })
    })
}

/// Where the hunks `made` (in the agent's tree) are after the edits `since`,
/// from that tree to a commit. `None` when any of those edits touches a line of
/// a hunk or its context, or falls between two of its lines, so the hunk was not
/// merely moved.
///
/// `None` as well when a block is removed on one side of a hunk and added on the
/// other ([`carries_block`]). A diff shows a block that was moved past other lines
/// as those lines moved past the block whenever the block is the larger of the two,
/// so the untouched hunk may be the very thing that was relocated. Which of them
/// moved cannot be told, so `None` is not proof that the change is gone.
fn shifted_markers(made: &[String], since: &[Edit]) -> Option<Vec<String>> {
    let text = |start: i64, len: i64| if len == 1 { start.to_string() } else { format!("{start},{len}") };
    made.iter()
        .map(|marker| {
            let ((old_start, old_len), (start, len)) = marker_ranges(marker)?;
            // A hunk that left no line behind has nothing to follow.
            if len == 0 {
                return None;
            }
            let last = start + len - 1;
            let mut shift = 0;
            let (mut above, mut below) = (Vec::new(), Vec::new());
            for edit in since {
                let ((at, removed), added) = (edit.removed_at, edit.added_at.1);
                // A range of no lines names the line it follows.
                let (first, end) = if removed == 0 { (at + 1, at) } else { (at, at + removed - 1) };
                if end < start && first <= start {
                    shift += added - removed;
                    above.push(edit);
                } else if first <= last {
                    return None;
                } else {
                    below.push(edit);
                }
            }
            let crossed = |from: &[&Edit], to: &[&Edit]| {
                from.iter().any(|e| to.iter().any(|other| carries_block(&e.removed, &other.added)))
            };
            if crossed(&above, &below) || crossed(&below, &above) {
                return None;
            }
            Some(format!("@@ -{} +{}", text(old_start + shift, old_len), text(start + shift, len)))
        })
        .collect()
}

/// Whether `origin` has exactly this branch now. An empty successful answer is a
/// definite absence; a query that failed, timed out or was stopped is an error.
async fn origin_has_branch(dir: &str, branch: &str, stop: Stop<'_>) -> Result<bool, String> {
    let refname = format!("refs/heads/{branch}");
    let listed = remote_read::query("git".into(), dir, &["ls-remote", "--heads", "origin", &refname], stop)
        .await
        .map_err(|e| format!("git ls-remote failed: {e}"))?;
    Ok(listed.lines().any(|line| line.ends_with(&format!("\t{refname}"))))
}

/// [`restack::fetch_remote_branch`], bounded and stoppable.
async fn fetch_tracking(dir: &str, branch: &str, stop: Stop<'_>) -> Result<String, String> {
    let tracking = format!("refs/remotes/origin/{branch}");
    let refspec = format!("+refs/heads/{branch}:{tracking}");
    remote_read::query("git".into(), dir, &["fetch", "--no-tags", "--no-write-fetch-head", "--quiet", "origin", &refspec], stop)
        .await
        .map_err(|e| format!("Could not fetch {branch} from origin: {e}"))?;
    restack::exact_ref(Path::new(dir), &tracking)
        .await?
        .ok_or_else(|| format!("{tracking} does not exist after fetching {branch} from origin"))
}

/// Where `origin` held a pull request's branch when it was last refreshed.
pub struct RemoteBranch {
    dir: std::path::PathBuf,
    tip: Result<String, String>,
    absent: bool,
}

impl RemoteBranch {
    /// Ask `origin` for `branch` now and record where it is. A branch that
    /// cannot be fetched (no network, no such branch, a refused name) leaves
    /// nothing proven: [`RemoteBranch::contains`] is then `false` for every
    /// commit, and [`RemoteBranch::unavailable`] says why. There is no
    /// fallback to a remote-tracking ref from an earlier run, which a
    /// force-push may have made stale.
    ///
    /// Each query is bounded (see [`super::remote_read`]).
    pub async fn refresh(working_dir: &str, branch: Option<&str>) -> Self {
        Self::refresh_until(working_dir, branch, None).await
    }

    /// [`RemoteBranch::refresh`], ended early once `stop` is set. Nothing is proven then.
    pub(crate) async fn refresh_until(
        working_dir: &str,
        branch: Option<&str>,
        stop: Stop<'_>,
    ) -> Self {
        let dir = std::path::PathBuf::from(working_dir);
        let (tip, absent) = match branch {
            None => (Err("this task records no branch".to_string()), false),
            Some(branch) => match super::checked_task_branch(branch) {
                Ok(branch) => match origin_has_branch(working_dir, branch, stop).await {
                    Ok(false) => (Err(format!("origin has no branch {branch}")), true),
                    Ok(true) => (fetch_tracking(working_dir, branch, stop).await, false),
                    Err(e) => (Err(e), false),
                },
                Err(e) => (Err(e.to_string()), false),
            },
        };
        Self { dir, tip, absent }
    }

    /// Hold a branch head already read from a specific remote, such as the
    /// push URL when it differs from `origin`'s fetch URL.
    pub(crate) fn from_observed_tip(working_dir: &str, tip: Option<String>) -> Self {
        let absent = tip.is_none();
        Self {
            dir: std::path::PathBuf::from(working_dir),
            tip: tip.ok_or_else(|| "the observed remote branch is absent".to_string()),
            absent,
        }
    }

    /// The directory whose Git repository the branch was read into.
    pub(crate) fn dir(&self) -> &str {
        self.dir.to_str().unwrap_or_default()
    }

    /// The commit the branch was at when refreshed, if it could be.
    pub fn tip(&self) -> Option<&str> {
        self.tip.as_deref().ok()
    }

    /// Why the branch could not be refreshed, if it could not.
    pub fn unavailable(&self) -> Option<&str> {
        self.tip.as_ref().err().map(String::as_str)
    }

    /// Whether the remote was successfully queried and definitely has no
    /// branch of this name. A failed query is not absence.
    pub fn is_absent(&self) -> bool {
        self.absent
    }

    /// Whether `commit` is the remote branch's tip or one of its ancestors.
    /// Contains exactly this commit: an equal change under another commit ID
    /// is not it. A commit this repository does not have is not contained.
    /// Replace refs and grafts of this repository say nothing about the remote.
    pub async fn contains(&self, commit: &str) -> bool {
        let Ok(tip) = &self.tip else { return false };
        matches!(restack::is_real_ancestor(&self.dir, commit, tip).await, Ok(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A checkout of branch `task` with one commit that `origin` (a bare
    /// repository beside it) already holds.
    fn checkout_with_origin() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(&work, &["init", "-q", "-b", "task"]);
        git(&work, &["config", "user.email", "t@example.com"]);
        git(&work, &["config", "user.name", "T"]);
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base"]);
        git(&work, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git(&work, &["push", "-q", "-u", "origin", "task"]);
        (tmp, work)
    }

    #[tokio::test]
    async fn a_snapshot_changes_exactly_when_the_checkout_does() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let clean = checkout_snapshot(dir).await.unwrap();
        assert_eq!(checkout_snapshot(dir).await.unwrap(), clean, "a snapshot is repeatable");

        std::fs::write(work.join("b.txt"), "new\n").unwrap();
        let with_new = checkout_snapshot(dir).await.unwrap();
        assert_ne!(with_new, clean, "an untracked file counts");
        std::fs::write(work.join("a.txt"), "edited\n").unwrap();
        assert_ne!(checkout_snapshot(dir).await.unwrap(), with_new, "an edit counts");
        std::fs::remove_file(work.join("b.txt")).unwrap();
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        assert_eq!(checkout_snapshot(dir).await.unwrap(), clean, "putting everything back is no change");

        assert_eq!(git(&work, &["status", "--porcelain"]), "", "the checkout's own index is untouched");
        assert_eq!(git(&work, &["diff", "--cached", "--name-only"]), "");
    }

    #[tokio::test]
    async fn the_remote_branch_contains_a_commit_it_was_pushed_but_not_one_it_never_saw() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let pushed = git(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("fix.txt"), "fix\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "fix"]);
        let local_only = git(&work, &["rev-parse", "HEAD"]);

        let remote = RemoteBranch::refresh(dir, Some("task")).await;
        assert_eq!(remote.unavailable(), None);
        assert!(remote.contains(&pushed).await);
        assert!(!remote.contains(&local_only).await, "committed locally is not delivered");
        assert!(!remote.contains(&"0".repeat(40)).await, "an unknown commit is not contained");
        assert!(!remote.contains("not-an-object-id").await);

        git(&work, &["push", "-q", "origin", "task"]);
        assert!(RemoteBranch::refresh(dir, Some("task")).await.contains(&local_only).await);
    }

    #[tokio::test]
    async fn an_identical_change_under_another_commit_id_is_not_contained() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let base = git(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("fix.txt"), "fix\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "fix"]);
        let fix = git(&work, &["rev-parse", "HEAD"]);
        let twin = git(&work, &["commit-tree", &format!("{fix}^{{tree}}"), "-p", &base, "-m", "twin"]);
        git(&work, &["push", "-q", "origin", &format!("{twin}:refs/heads/task")]);

        let remote = RemoteBranch::refresh(dir, Some("task")).await;
        assert!(remote.contains(&twin).await);
        assert!(!remote.contains(&fix).await, "the same tree and parent under another ID is another commit");
    }

    #[tokio::test]
    async fn a_force_push_that_drops_a_commit_is_seen_at_the_next_refresh() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let base = git(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("fix.txt"), "fix\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "fix"]);
        let fix = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["push", "-q", "origin", "task"]);
        assert!(RemoteBranch::refresh(dir, Some("task")).await.contains(&fix).await);

        // Someone else rewrites the branch on the server.
        let origin = git(&work, &["remote", "get-url", "origin"]);
        git(&work, &["--git-dir", &origin, "update-ref", "refs/heads/task", &base]);
        // The tracking ref still says the fix is there until it is refreshed.
        assert_eq!(git(&work, &["rev-parse", "origin/task"]), fix);
        assert!(!RemoteBranch::refresh(dir, Some("task")).await.contains(&fix).await);
    }

    #[tokio::test]
    async fn a_remote_that_cannot_be_asked_proves_nothing_even_with_a_cached_tracking_ref() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let pushed = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["remote", "set-url", "origin", "/nonexistent/remote.git"]);

        let remote = RemoteBranch::refresh(dir, Some("task")).await;
        assert!(remote.unavailable().is_some());
        assert!(!remote.contains(&pushed).await);
        assert!(RemoteBranch::refresh(dir, None).await.unavailable().is_some(), "no branch, no proof");
    }

    /// Snapshot trees before and after `change` runs in `work`, then put the
    /// checkout back as it was.
    async fn effect_of(work: &Path, change: impl FnOnce(&Path)) -> (String, String) {
        let dir = work.to_str().unwrap();
        let before = checkout_snapshot(dir).await.unwrap();
        change(work);
        let after = checkout_snapshot(dir).await.unwrap();
        git(work, &["reset", "-q", "--hard"]);
        git(work, &["clean", "-fdq"]);
        (before, after)
    }

    async fn survives(work: &Path, effect: &(String, String), commit: &str) -> bool {
        effect_survives_in(work.to_str().unwrap(), &effect.0, &effect.1, commit).await == Survival::Present
    }

    /// A reverted change whose lines also exist, with identical context,
    /// elsewhere in the file is not "still there": the reverse patch fits only
    /// at an offset.
    #[tokio::test]
    async fn a_match_found_only_at_an_offset_elsewhere_is_not_survival() {
        let (_tmp, work) = checkout_with_origin();
        let pad = "pad\npad\npad\n";
        std::fs::write(work.join("f"), format!("{pad}q\nlog\nr\n{pad}mid\n{pad}q\nr\n{pad}")).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "two blocks"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        let effect = effect_of(&work, |w| {
            std::fs::write(w.join("f"), format!("{pad}q\nlog\nr\n{pad}mid\n{pad}q\nlog\nr\n{pad}")).unwrap();
        })
        .await;
        assert!(!survives(&work, &effect, &head).await, "the change was reverted");
    }

    fn numbered(lines: std::ops::RangeInclusive<u32>) -> String {
        lines.map(|n| format!("line {n}\n")).collect()
    }

    /// Lines another fix adds or removes above a change move it without
    /// touching it. Both fixes are in the commit that holds both.
    #[tokio::test]
    async fn a_change_moved_whole_by_another_edit_above_it_is_still_present() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        std::fs::write(work.join("f"), numbered(1..=40)).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base file"]);
        let edited = numbered(1..=40).replace("line 30\n", "fixed 30\n");
        for (label, above) in [
            ("lines added", edited.replace("line 5\n", "line 5\nnew a\nnew b\n")),
            ("lines removed", edited.replace("line 5\nline 6\n", "")),
            ("added first", format!("new first\n{edited}")),
        ] {
            let before = checkout_snapshot(dir).await.unwrap();
            std::fs::write(work.join("f"), &edited).unwrap();
            let after = checkout_snapshot(dir).await.unwrap();
            std::fs::write(work.join("f"), &above).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", label]);
            let commit = git(&work, &["rev-parse", "HEAD"]);
            assert!(survives(&work, &(before.clone(), after.clone()), &commit).await, "{label}");

            // The same move without the change is not the change.
            std::fs::write(work.join("f"), above.replace("fixed 30\n", "line 30\n")).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", "reverted"]);
            let reverted = git(&work, &["rev-parse", "HEAD"]);
            assert!(!survives(&work, &(before, after), &reverted).await, "{label}, reverted");
            std::fs::write(work.join("f"), numbered(1..=40)).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", "reset"]);
        }
    }

    /// A change taken out of its place and put elsewhere was not moved by the
    /// edits above it.
    #[tokio::test]
    async fn a_change_relocated_within_the_file_is_not_present() {
        let (_tmp, work) = checkout_with_origin();
        std::fs::write(work.join("f"), numbered(1..=40)).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base file"]);
        let fixed = numbered(1..=40).replace("line 30\n", "fixed 30\n");
        let effect = effect_of(&work, |w| std::fs::write(w.join("f"), &fixed).unwrap()).await;
        let block = numbered(25..=35).replace("line 30\n", "fixed 30\n");
        std::fs::write(work.join("f"), format!("{block}{}", fixed.replace(&block, ""))).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "relocated"]);
        let commit = git(&work, &["rev-parse", "HEAD"]);
        assert!(!survives(&work, &effect, &commit).await);
    }

    /// The relocated block is larger than what it was moved past, so Git keeps
    /// the block in place and shows the smaller part removed on one side of it
    /// and added on the other. That is not an edit that merely moved the change.
    #[tokio::test]
    async fn a_large_block_relocated_past_a_smaller_part_is_not_present() {
        let (_tmp, work) = checkout_with_origin();
        let base = numbered(1..=40);
        let fixed = base.replace("line 30\n", "fixed 30\n");
        let block = numbered(11..=35).replace("line 30\n", "fixed 30\n");
        for (label, relocated) in [
            ("up", format!("{block}{}{}", numbered(1..=10), numbered(36..=40))),
            ("down", format!("{}{}{block}", numbered(1..=10), numbered(36..=40))),
        ] {
            std::fs::write(work.join("f"), &base).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", "base file"]);
            let effect = effect_of(&work, |w| std::fs::write(w.join("f"), &fixed).unwrap()).await;
            std::fs::write(work.join("f"), &relocated).unwrap();
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-q", "-m", label]);
            let commit = git(&work, &["rev-parse", "HEAD"]);
            let since = git(&work, &["diff-tree", "-p", "-U0", &effect.1, &commit, "--", "f"]);
            assert!(!since.contains("fixed 30"), "Git leaves the block alone, {label}: {since}");
            assert!(!survives(&work, &effect, &commit).await, "{label}");
        }
    }

    #[test]
    fn a_line_carried_past_the_hunk_makes_its_location_ambiguous() {
        let made = vec!["@@ -10,7 +10,8".to_string()];
        let since = |patch: &str| shifted_markers(&made, &edits_of(patch.as_bytes()).unwrap());
        assert_eq!(since("@@ -2,2 +1,0 @@\n-a\n-b\n@@ -20,0 +19,2 @@\n+a\n+b\n"), None, "moved below");
        assert_eq!(since("@@ -1,0 +2 @@\n+  a\n@@ -20 +20,0 @@\n-a\n"), None, "moved above, indented");
        let shifted = Some(vec!["@@ -8,7 +8,8".to_string()]);
        assert_eq!(since("@@ -2,2 +1,0 @@\n-a\n-b\n@@ -20,0 +19,2 @@\n+c\n+d\n"), shifted, "unrelated edits");
        assert_eq!(since("@@ -2,2 +1,0 @@\n-a\n-\n@@ -20,0 +19,2 @@\n+\n+d\n"), shifted, "a blank line says nothing");
    }

    #[test]
    fn markers_shift_only_past_edits_that_leave_the_hunk_alone() {
        let made = vec!["@@ -10,7 +10,8".to_string()];
        let since = |m: &[&str]| shifted_markers(&made, &edits_of(m.join("\n").as_bytes()).unwrap());
        assert_eq!(since(&["@@ -3,0 +4,2"]), Some(vec!["@@ -12,7 +12,8".to_string()]));
        assert_eq!(since(&["@@ -9,0 +10"]), Some(vec!["@@ -11,7 +11,8".to_string()]), "just above");
        assert_eq!(since(&["@@ -8,2 +7,0"]), Some(vec!["@@ -8,7 +8,8".to_string()]));
        assert_eq!(since(&["@@ -17,0 +18,3"]), Some(made.clone()), "just below");
        assert_eq!(since(&["@@ -10,0 +11"]), None, "inside, after its first line");
        assert_eq!(since(&["@@ -17 +17"]), None, "its last context line");
        assert_eq!(since(&["@@ -8,3 +8"]), None, "reaches its first context line");
    }

    /// The verdict on a fix that turned a file from `base` into `fixed`, against a
    /// commit where the file is `committed`.
    async fn verdict_of(base: &str, fixed: &str, committed: &str) -> Survival {
        let (_tmp, work) = checkout_with_origin();
        std::fs::write(work.join("f"), base).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base file"]);
        let effect = effect_of(&work, |w| std::fs::write(w.join("f"), fixed).unwrap()).await;
        std::fs::write(work.join("f"), committed).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "--allow-empty", "-m", "both"]);
        let commit = git(&work, &["rev-parse", "HEAD"]);
        effect_survives_in(work.to_str().unwrap(), &effect.0, &effect.1, &commit).await
    }

    /// One fix removes a block above, another adds one below, and the two share
    /// only common lines such as a closing brace. The change between them moved.
    #[tokio::test]
    async fn common_lines_removed_above_and_added_below_do_not_hide_a_moved_change() {
        let old = "if stale {\n    drop_it();\n}\n";
        let base = format!("{}{old}{}", numbered(1..=10), numbered(11..=40));
        let fixed = base.replace("line 25\n", "fixed 25\n");
        let both = format!("{}fn added() {{\n    work();\n}}\n", fixed.replace(old, ""));
        assert_eq!(verdict_of(&base, &fixed, &both).await, Survival::Present);
        assert_eq!(
            verdict_of(&base, &fixed, &both.replace("fixed 25\n", "line 25\n")).await,
            Survival::Absent,
            "reverted"
        );
    }

    /// The fix was moved past ten lines, of which nine were rewritten. The one line
    /// left of them is on the other side of the hunk, so the hunk may have been
    /// relocated and is never delivered, also when it ends up at the line numbers
    /// it was made at. Two independent fixes with no such line are both delivered.
    #[tokio::test]
    async fn a_hunk_relocated_past_one_shared_line_is_never_present() {
        let base = numbered(1..=40);
        let fixed = base.replace("line 30\n", "fixed 30\n");
        let block = numbered(11..=40).replace("line 30\n", "fixed 30\n");
        let rewritten = |kept: &str| -> String {
            (1..=10).map(|n| if n == 5 { format!("{kept}\n") } else { format!("other {n}\n") }).collect()
        };
        let put_there: String = (1..=10).map(|n| format!("inserted {n}\n")).collect();
        for (label, above) in [("moved up", ""), ("same line numbers", put_there.as_str())] {
            let shared = format!("{above}{block}{}", rewritten("line 5"));
            assert_eq!(verdict_of(&base, &fixed, &shared).await, Survival::Unknown, "{label}");
            let independent = format!("{above}{block}{}", rewritten("other 5"));
            assert_eq!(verdict_of(&base, &fixed, &independent).await, Survival::Present, "{label}");
        }
    }

    /// Whether the change was moved or everything around it was cannot be told.
    /// It is not claimed, and its evidence is not given up.
    #[tokio::test]
    async fn an_ambiguous_position_is_unknown_not_absent() {
        let base = numbered(1..=40);
        let fixed = base.replace("line 30\n", "fixed 30\n");
        let block = numbered(11..=35).replace("line 30\n", "fixed 30\n");
        let relocated = format!("{block}{}{}", numbered(1..=10), numbered(36..=40));
        assert_eq!(verdict_of(&base, &fixed, &relocated).await, Survival::Unknown);
        let beside = fixed.replace("line 31\n", "other 31\n");
        assert_eq!(verdict_of(&base, &fixed, &beside).await, Survival::Unknown, "only its context was edited");
    }

    /// Git takes a hunk at an end of the file out only there. Another fix that
    /// extends the file past it does not remove it.
    #[tokio::test]
    async fn a_change_at_an_end_of_the_file_survives_another_fix_extending_it() {
        let base = numbered(1..=20);
        let test = |name: &str| format!("\nfn {name}() {{\n    check_{name}();\n}}\n");
        let fixed = format!("{base}{}", test("a"));
        assert_eq!(verdict_of(&base, &fixed, &format!("{fixed}{}", test("b"))).await, Survival::Present, "appended");
        assert_eq!(
            verdict_of(&base, &fixed, &format!("{base}{}", test("b"))).await,
            Survival::Absent,
            "replaced by the other fix"
        );
        let first = format!("use a;\n{base}");
        assert_eq!(verdict_of(&base, &first, &format!("use b;\n{first}")).await, Survival::Present, "prepended");
        assert_eq!(verdict_of(&base, &first, &format!("use b;\n{base}")).await, Survival::Absent);

        // Lines taken off the end and put back with more after them.
        let shorter = numbered(1..=18);
        assert_ne!(verdict_of(&base, &shorter, &format!("{base}more\n")).await, Survival::Present, "put back");
        assert_eq!(verdict_of(&base, &shorter, &format!("{shorter}more\n")).await, Survival::Present);
    }

    /// Two fixes each add a test before the brace that closes the module. The
    /// second one edits the first one's context, so the first is not proven, but
    /// its lines are all there and its evidence is kept.
    #[tokio::test]
    async fn a_change_whose_context_another_fix_extended_keeps_its_evidence() {
        let head = format!("mod tests {{\n{}", numbered(1..=10));
        let test = |name: &str| format!("\n    fn {name}() {{\n        check_{name}();\n    }}\n");
        let base = format!("{head}}}\n");
        let fixed = format!("{head}{}}}\n", test("a"));
        let both = format!("{head}{}{}}}\n", test("a"), test("b"));
        assert_ne!(verdict_of(&base, &fixed, &both).await, Survival::Absent);
    }

    /// A later path that shows the change is gone counts, also after an ambiguous one.
    #[tokio::test]
    async fn an_ambiguous_path_does_not_hide_one_that_is_gone() {
        let (_tmp, work) = checkout_with_origin();
        let put = |f: &str, g: &str| {
            std::fs::write(work.join("f"), f).unwrap();
            std::fs::write(work.join("g"), g).unwrap();
        };
        let base = numbered(1..=20);
        let fixed = base.replace("line 10\n", "fixed 10\n");
        put(&base, &base);
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "base files"]);
        let effect = effect_of(&work, |_| put(&fixed, &fixed)).await;
        put(&fixed.replace("line 11\n", "other 11\n"), &base.replace("line 10\n", "rewritten\n"));
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "mixed"]);
        let commit = git(&work, &["rev-parse", "HEAD"]);
        let verdict = effect_survives_in(work.to_str().unwrap(), &effect.0, &effect.1, &commit).await;
        assert_eq!(verdict, Survival::Absent);
    }

    /// A change that only toggles a file's executable bit survives only if
    /// the commit has the mode.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_mode_only_change_survives_only_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, work) = checkout_with_origin();
        let head = git(&work, &["rev-parse", "HEAD"]);
        let effect = effect_of(&work, |w| {
            std::fs::set_permissions(w.join("a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        })
        .await;
        assert!(!survives(&work, &effect, &head).await, "the mode was never committed");

        std::fs::set_permissions(work.join("a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "mode"]);
        assert!(survives(&work, &effect, &git(&work, &["rev-parse", "HEAD"])).await);

        // Another fix edits the file's content.
        std::fs::write(work.join("a.txt"), "other\n").unwrap();
        git(&work, &["commit", "-qam", "content"]);
        assert!(survives(&work, &effect, &git(&work, &["rev-parse", "HEAD"])).await);
    }

    /// A content change that also changes the mode is credited only if both
    /// are in the commit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_content_change_carrying_a_mode_change_needs_both() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, work) = checkout_with_origin();
        let effect = effect_of(&work, |w| {
            std::fs::write(w.join("a.txt"), "a\nmore\n").unwrap();
            std::fs::set_permissions(w.join("a.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        })
        .await;
        std::fs::write(work.join("a.txt"), "a\nmore\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "content only"]);
        assert!(!survives(&work, &effect, &git(&work, &["rev-parse", "HEAD"])).await);
    }

    /// The user's own Git configuration cannot loosen the check: a change that
    /// only collapsed whitespace is not found by ignoring whitespace.
    #[tokio::test]
    async fn user_whitespace_settings_do_not_loosen_the_proof() {
        let (_tmp, work) = checkout_with_origin();
        std::fs::write(work.join("w.txt"), "a  b\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "spaced"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        let effect = effect_of(&work, |w| std::fs::write(w.join("w.txt"), "a b\n").unwrap()).await;
        git(&work, &["config", "apply.ignoreWhitespace", "change"]);
        git(&work, &["config", "apply.whitespace", "fix"]);
        assert!(!survives(&work, &effect, &head).await, "the collapsed spacing was never committed");
    }

    /// A path that is not valid UTF-8 cannot be matched by name, so a change to
    /// it is never proven: a reverted deletion of such a file is not survival.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_path_that_is_not_utf8_is_never_proven() {
        use std::os::unix::ffi::OsStrExt;
        let (_tmp, work) = checkout_with_origin();
        let odd = work.join(std::ffi::OsStr::from_bytes(b"bad\xffname"));
        std::fs::write(&odd, "x\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "odd name"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        let effect = effect_of(&work, |w| {
            std::fs::remove_file(w.join(std::ffi::OsStr::from_bytes(b"bad\xffname"))).unwrap();
        })
        .await;
        assert!(!survives(&work, &effect, &head).await, "the file is still in the commit");
    }

    /// Two identical blocks, the second already holding a `log` line. The agent
    /// adds `log` to block 1, and a later commit rewrites block 1. The reverse
    /// patch then fits only at block 2, at an offset, and the forward patch
    /// does not apply either, so only the in-place rule rejects it. It must
    /// do so whatever language the user's Git speaks: the environment here asks
    /// for German, which changes the words Git prints (the proof must not
    /// depend on them).
    #[tokio::test]
    async fn the_in_place_rule_holds_under_a_translated_git() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let pad = "pad\npad\npad\n";
        let file = |first: &str| format!("{pad}{first}{pad}mid\n{pad}q\nlog\nr\n{pad}");
        std::fs::write(work.join("f"), file("q\nr\n")).unwrap();
        let before = checkout_snapshot(dir).await.unwrap();
        std::fs::write(work.join("f"), file("q\nlog\nr\n")).unwrap();
        let after = checkout_snapshot(dir).await.unwrap();
        // A later commit rewrites block 1.
        std::fs::write(work.join("f"), file("q\nX\nr\n")).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "block one rewritten"]);
        let head = git(&work, &["rev-parse", "HEAD"]);

        let saved: Vec<_> = ["LC_ALL", "LANGUAGE"].iter().map(|k| (*k, std::env::var(k).ok())).collect();
        // Safety: only this test touches these two variables.
        unsafe {
            std::env::set_var("LC_ALL", "de_DE.UTF-8");
            std::env::set_var("LANGUAGE", "de");
        }
        let verdict = effect_survives_in(dir, &before, &after, &head).await;
        for (k, v) in saved {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(verdict, Survival::Absent, "the change only fits at block 2, not where it was made");
    }

    /// Reverse and forward both fit at the recorded place only for a patch
    /// that is ambiguous about where it applies: the forward check is what
    /// refuses it. (Found by search: the effect appends `b` to `a b b b b b`;
    /// the commit has a different `b b a b b b b`.)
    #[tokio::test]
    async fn a_change_the_commit_could_still_take_is_not_present() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        let lines = |l: &str| l.split(' ').map(|c| format!("{c}\n")).collect::<String>();
        std::fs::write(work.join("f"), lines("a b b b b b")).unwrap();
        let before = checkout_snapshot(dir).await.unwrap();
        std::fs::write(work.join("f"), lines("a b b b b b b")).unwrap();
        let after = checkout_snapshot(dir).await.unwrap();
        std::fs::write(work.join("f"), lines("b b a b b b b")).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "other"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        assert_ne!(effect_survives_in(dir, &before, &after, &head).await, Survival::Present);
    }

    /// A file the agent deleted that the commit still has is not a deletion
    /// that survived.
    #[tokio::test]
    async fn a_deletion_the_commit_does_not_have_is_not_present() {
        let (_tmp, work) = checkout_with_origin();
        let head = git(&work, &["rev-parse", "HEAD"]);
        let effect = effect_of(&work, |w| std::fs::remove_file(w.join("a.txt")).unwrap()).await;
        assert!(!survives(&work, &effect, &head).await, "a.txt is still in the commit");
        git(&work, &["rm", "-q", "a.txt"]);
        git(&work, &["commit", "-q", "-m", "deleted"]);
        assert!(survives(&work, &effect, &git(&work, &["rev-parse", "HEAD"])).await);
    }

    /// Git that cannot be run says nothing: the verdict is Unknown, which
    /// callers must treat as no proof and no loss of evidence. Trees that no
    /// longer exist, by contrast, are Absent.
    #[tokio::test]
    async fn a_git_that_cannot_run_is_unknown_and_missing_trees_are_absent() {
        let (_tmp, work) = checkout_with_origin();
        let head = git(&work, &["rev-parse", "HEAD"]);
        let tree = git(&work, &["rev-parse", "HEAD^{tree}"]);
        let nowhere = work.join("no-such-directory");
        assert_eq!(
            effect_survives_in(nowhere.to_str().unwrap(), &tree, &tree, &head).await,
            Survival::Unknown
        );
        let gone = "1".repeat(40);
        assert_eq!(
            effect_survives_in(work.to_str().unwrap(), &gone, &tree, &head).await,
            Survival::Absent
        );
    }

    /// The file a fix added text to at its end is replaced by binary content. Git shows
    /// no hunks for that, which must not read as "nothing changed since". The control:
    /// the same fix, with text added after it, is still there.
    #[tokio::test]
    async fn a_binary_replacement_is_not_an_empty_diff() {
        let base = numbered(1..=20);
        let fixed = format!("{base}approved text\n");
        assert_eq!(verdict_of(&base, &fixed, "\0\u{1}\0binary\0").await, Survival::Unknown, "fix at the end");
        assert_eq!(verdict_of(&base, &fixed, &format!("{fixed}more\n")).await, Survival::Present, "control");
        assert_eq!(verdict_of(&base, &fixed, &base).await, Survival::Absent, "put back");

        let middle = base.replace("line 10\n", "approved text\n");
        assert_eq!(verdict_of(&base, &middle, "\0\u{1}\0binary\0").await, Survival::Unknown, "fix in the middle");
        // The text is still in the file, but Git no longer compares it as text.
        assert_eq!(verdict_of(&base, &fixed, &format!("{fixed}\0")).await, Survival::Unknown, "text kept");
    }

    /// A binary fix is proven by its exact content, and gone only when the content it
    /// started from is back.
    #[tokio::test]
    async fn a_binary_fix_is_proven_only_by_its_exact_content() {
        let (base, fixed) = ("A\0A\0", "B\0B\0");
        assert_eq!(verdict_of(base, fixed, fixed).await, Survival::Present);
        assert_eq!(verdict_of(base, fixed, base).await, Survival::Absent);
        assert_eq!(verdict_of(base, fixed, "C\0C\0").await, Survival::Unknown);
        assert_eq!(verdict_of(base, fixed, "text\n").await, Survival::Unknown);
        assert_eq!(verdict_of("text\n", fixed, "text\nmore\n").await, Survival::Unknown);
    }

    /// A binary file has no hunks to compare, so only its exact content can
    /// tell that the commit's bytes are neither the agent's nor the original.
    #[tokio::test]
    async fn a_binary_file_changed_again_is_not_present() {
        let (_tmp, work) = checkout_with_origin();
        let dir = work.to_str().unwrap();
        std::fs::write(work.join("b.bin"), b"A\0A\0A\0").unwrap();
        let before = checkout_snapshot(dir).await.unwrap();
        std::fs::write(work.join("b.bin"), b"B\0B\0B\0").unwrap();
        let after = checkout_snapshot(dir).await.unwrap();
        std::fs::write(work.join("b.bin"), b"C\0C\0C\0").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "binary, but another one"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        assert_ne!(effect_survives_in(dir, &before, &after, &head).await, Survival::Present);
    }
}
