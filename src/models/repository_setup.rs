// SPDX-License-Identifier: MPL-2.0
//! Mirrors of the backend's repository readiness types
//! (`worktree::readiness`, `worktree::vcs_init`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Vcs {
    Missing,
    None,
    InsideRepository { root: String },
    Git,
    JjColocated,
    JjNotColocated,
}

impl Vcs {
    pub fn label(&self) -> &'static str {
        match self {
            Vcs::Missing => "Folder not found",
            Vcs::None => "No version control",
            Vcs::InsideRepository { .. } => "Inside another repository",
            Vcs::Git => "Git",
            Vcs::JjColocated => "Jujutsu (colocated with Git)",
            Vcs::JjNotColocated => "Jujutsu (not colocated with Git)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Head {
    Branch { branch: String },
    Unborn { branch: String },
    Detached,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteState {
    NoOrigin,
    DefaultBranch { branch: String },
    DefaultBranchUnknown,
    DefaultBranchUnusable { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSource {
    Remote,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResolvedBase {
    pub branch: String,
    pub commit: String,
    pub source: BaseSource,
}

/// Mirrors the backend `BaseComparison`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BaseComparison {
    Same,
    LocalAhead { commits: u32 },
    RemoteAhead { commits: u32 },
    Diverged { local_only: u32, remote_only: u32 },
}

/// Mirrors the backend `BaseStanding`: the local base branch against
/// origin's, as the repository last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BaseStanding {
    pub local_branch: String,
    pub remote_branch: String,
    pub comparison: BaseComparison,
}

impl BaseStanding {
    /// Where the two stand, in a sentence, without suggesting which to use.
    pub fn describe(&self) -> String {
        let (local, remote) = (&self.local_branch, &self.remote_branch);
        let plural = |n: u32| if n == 1 { "commit" } else { "commits" };
        match self.comparison {
            BaseComparison::Same => format!("{local} and {remote} are at the same commit."),
            BaseComparison::LocalAhead { commits } => {
                format!("{local} is {commits} {} ahead of {remote}.", plural(commits))
            }
            BaseComparison::RemoteAhead { commits } => {
                format!("{remote} is {commits} {} ahead of {local}.", plural(commits))
            }
            BaseComparison::Diverged { local_only, remote_only } => format!(
                "{local} and {remote} have diverged: {local} has {local_only} {} {remote} lacks, and {remote} has {remote_only} {} {local} lacks.",
                plural(local_only),
                plural(remote_only)
            ),
        }
    }
}

/// Mirrors the backend's `domain::BaseSync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSync {
    /// The local base revision: the refs as they are; nothing is fetched.
    #[default]
    Local,
    /// The latest remote base: origin's default branch, fetched when each new
    /// Task Checkout is created.
    FetchRemote,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Readiness {
    pub path: String,
    pub vcs: Vcs,
    pub has_commits: bool,
    pub head: Head,
    pub remote: RemoteState,
    pub project_base: Option<String>,
    #[serde(default)]
    pub prefers_local: bool,
    /// Whether new Task Checkouts start from origin's default branch fetched
    /// just before, or from the refs as they are.
    #[serde(default)]
    pub base_sync: BaseSync,
    /// Under the latest remote base: origin's default branch, not fetched
    /// yet. Pending synchronization, not blocked: the next task fetches it.
    #[serde(default)]
    pub pending_fetch: Option<String>,
    #[serde(default)]
    pub standing: Option<BaseStanding>,
    pub base: Option<ResolvedBase>,
    pub blocked: Option<String>,
    pub proposal: Option<String>,
    pub proposal_reason: Option<String>,
    pub local_branches: Vec<String>,
    pub jj_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VcsInitKind {
    Git,
    Jujutsu,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InitPreview {
    /// The folder this preview describes.
    pub path: String,
    pub vcs: Vcs,
    pub action: Option<String>,
    pub blocked: Option<String>,
    pub files: usize,
    pub sample: Vec<String>,
    pub git_identity_missing: Option<String>,
    pub jj_available: bool,
    pub jj_blocked: Option<String>,
}

impl InitPreview {
    /// Why initializing with `kind` cannot work here, if it cannot.
    pub fn refusal(&self, kind: VcsInitKind) -> Option<String> {
        if let Some(blocked) = &self.blocked {
            return Some(blocked.clone());
        }
        match kind {
            VcsInitKind::Git => self.git_identity_missing.clone(),
            VcsInitKind::Jujutsu if !self.jj_available => {
                Some("Jujutsu (jj) is not installed.".to_string())
            }
            VcsInitKind::Jujutsu if self.vcs != Vcs::None => {
                Some("This folder is already a Git repository; initialize it with Git.".to_string())
            }
            VcsInitKind::Jujutsu => self.jj_blocked.clone(),
        }
    }
}

/// What Create Project asks the backend to initialize for the folder
/// `submitted`: `(kind, number of files shown)`, or nothing.
///
/// Initializing is only ever what the person was shown: a preview of a
/// different folder than the one submitted (the location changed after it
/// was taken, or before a new one came back) is not consent for this one,
/// and is refused rather than quietly dropped.
pub fn initialization_for(
    preview: Option<&InitPreview>,
    submitted: &str,
    chosen: bool,
    kind: VcsInitKind,
) -> Result<Option<(VcsInitKind, usize)>, String> {
    if !chosen {
        return Ok(None);
    }
    match preview {
        Some(p) if p.path == submitted && p.action.is_some() && p.refusal(kind).is_none() => {
            Ok(Some((kind, p.files)))
        }
        Some(p) if p.path == submitted => Ok(None),
        _ => Err(
            "The folder changed since SlashIt showed what initializing would do. Check the \
             folder again (press Browse, or leave the Location field) before creating the project."
                .to_string(),
        ),
    }
}

/// What the Repository panel says after a base-sync change came back as an
/// error. The refusal is kept verbatim, durability warning included. What is
/// saved is read back from the project and shown as authoritative: a refusal
/// can come before the save, after it, or after a save that could not be
/// confirmed durable. If the read-back fails too, the state is unknown.
pub fn sync_refusal_message(refusal: &str, read_back: Result<&Readiness, &str>) -> String {
    match read_back {
        Ok(report) => {
            let saved = match report.base_sync {
                BaseSync::FetchRemote => "New tasks fetch origin's default branch first.",
                BaseSync::Local => "New Task Checkouts are created without fetching origin first.",
            };
            format!("{refusal}\n\nSaved setting now: {saved}")
        }
        Err(why) => format!(
            "{refusal}\n\nThe saved setting is unknown: it could not be read back ({why}). \
             Read it again before changing it."
        ),
    }
}

/// Mirrors `domain::project::LifecycleCommand`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct LifecycleCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub timeout_secs: u32,
}

impl LifecycleCommand {
    /// The command typed one argument per line, the program first. Blank
    /// text is no command. Nothing is split on spaces, trimmed or read by a
    /// shell. One final newline ends the last line and adds no argument.
    pub fn from_form(lines: &str, timeout_secs: &str) -> Result<Option<Self>, String> {
        if lines.trim().is_empty() {
            return Ok(None);
        }
        let mut words = lines.strip_suffix('\n').unwrap_or(lines).split('\n').map(str::to_string);
        let program = words.next().unwrap_or_default();
        let timeout_secs = timeout_secs
            .trim()
            .parse()
            .map_err(|_| "The timeout must be a whole number of seconds.".to_string())?;
        Ok(Some(Self { program, args: words.collect(), timeout_secs }))
    }

    pub fn as_lines(&self) -> String {
        let mut lines = std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        // An empty last argument needs its own line ended to be read back.
        if self.args.last().is_some_and(String::is_empty) {
            lines.push('\n');
        }
        lines
    }

    /// Whether the form can hold this command: a line break inside the
    /// program or an argument would be read back as another argument.
    fn fits_form(&self) -> bool {
        !std::iter::once(&self.program).chain(&self.args).any(|a| a.contains(['\n', '\r']))
    }
}

/// Mirrors `domain::project::LifecycleCommands`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct LifecycleCommands {
    #[serde(default)]
    pub post_run: Option<LifecycleCommand>,
    #[serde(default)]
    pub pre_commit: Option<LifecycleCommand>,
}

impl LifecycleCommands {
    /// Why the form must not edit these stored commands, if it must not:
    /// saving them from it would change a command nobody edited.
    pub fn form_refusal(&self) -> Option<String> {
        [("post-run", &self.post_run), ("pre-commit", &self.pre_commit)]
            .into_iter()
            .find(|(_, command)| command.as_ref().is_some_and(|c| !c.fits_form()))
            .map(|(label, _)| {
                format!(
                    "The stored {label} command has a line break inside its program or an argument, \
                     which this form cannot show without changing the command. Editing is off; \
                     correct the command where it is stored, in SlashIt's configuration."
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readiness(base_sync: BaseSync) -> Readiness {
        Readiness {
            path: "/work/a".to_string(),
            vcs: Vcs::Git,
            has_commits: true,
            head: Head::Detached,
            remote: RemoteState::NoOrigin,
            project_base: Some("main".to_string()),
            prefers_local: false,
            base_sync,
            pending_fetch: None,
            standing: None,
            base: None,
            blocked: None,
            proposal: None,
            proposal_reason: None,
            local_branches: vec!["main".to_string()],
            jj_available: false,
        }
    }

    #[test]
    fn refused_sync_change_shows_the_saved_state_and_keeps_the_refusal() {
        // Refused before anything was saved: the old setting is shown, and the refusal is kept.
        let refusal = "The choice was not saved: origin names no default branch";
        let message = sync_refusal_message(refusal, Ok(&readiness(BaseSync::Local)));
        assert!(message.starts_with(refusal));
        assert!(message.ends_with("New Task Checkouts are created without fetching origin first."));

        // Saved, but not confirmed durable: the warning is kept verbatim and the saved state is the new one.
        let warning = "The change was applied, but SlashIt could not confirm that it reached stable storage";
        let message = sync_refusal_message(warning, Ok(&readiness(BaseSync::FetchRemote)));
        assert!(message.starts_with(warning));
        assert!(message.ends_with("New tasks fetch origin's default branch first."));
    }

    #[test]
    fn refused_sync_change_whose_state_cannot_be_read_back_is_unknown() {
        let refusal = "Failed to save where the project's tasks start: disk full";
        let message = sync_refusal_message(refusal, Err("project not found"));
        assert!(message.starts_with(refusal));
        assert!(message.contains("The saved setting is unknown"));
        assert!(message.contains("project not found"));
        // No saved state is presented as authoritative.
        assert!(!message.contains("Saved setting now"));
    }

    fn preview(path: &str) -> InitPreview {
        InitPreview {
            path: path.to_string(),
            vcs: Vcs::None,
            action: Some("Create a repository".to_string()),
            blocked: None,
            files: 3,
            sample: vec![],
            git_identity_missing: None,
            jj_available: true,
            jj_blocked: Some("big.bin is too large".to_string()),
        }
    }

    #[test]
    fn initialization_is_bound_to_the_previewed_folder() {
        let shown = preview("/work/a");
        assert_eq!(
            initialization_for(Some(&shown), "/work/a", true, VcsInitKind::Git),
            Ok(Some((VcsInitKind::Git, 3)))
        );
        // Another folder submitted, or no preview back yet: refused.
        assert!(initialization_for(Some(&shown), "/work/b", true, VcsInitKind::Git).is_err());
        assert!(initialization_for(None, "/work/a", true, VcsInitKind::Git).is_err());
        // Not chosen: nothing, whatever the preview.
        assert_eq!(
            initialization_for(None, "/work/b", false, VcsInitKind::Git),
            Ok(None)
        );
        // A kind the preview refuses is not initialized.
        assert_eq!(
            initialization_for(Some(&shown), "/work/a", true, VcsInitKind::Jujutsu),
            Ok(None)
        );
    }
}

#[cfg(test)]
mod lifecycle_command_tests {
    use super::{LifecycleCommand, LifecycleCommands};

    #[test]
    fn each_line_is_one_argument_and_blank_text_is_no_command() {
        let command = LifecycleCommand::from_form("sh\n-c\ncargo test --all\n", "60")
            .unwrap()
            .unwrap();
        assert_eq!(command.args, ["-c", "cargo test --all"]);
        assert_eq!(command.as_lines(), "sh\n-c\ncargo test --all");
        assert_eq!(LifecycleCommand::from_form("  \n", "x"), Ok(None));
        assert!(LifecycleCommand::from_form("make", "soon").is_err());
    }

    #[test]
    fn spaces_and_empty_arguments_survive_the_form() {
        for args in [vec!["a  "], vec!["a\t", ""], vec!["", ""], vec![" "], vec![""]] {
            let command = LifecycleCommand {
                program: "printf".into(),
                args: args.into_iter().map(String::from).collect(),
                timeout_secs: 5,
            };
            let read = LifecycleCommand::from_form(&command.as_lines(), "5");
            assert_eq!(read, Ok(Some(command)));
        }
    }

    #[test]
    fn a_stored_command_with_a_line_break_is_not_editable() {
        let command = |program: &str, arg: &str| {
            Some(LifecycleCommand { program: program.into(), args: vec![arg.into()], timeout_secs: 5 })
        };
        for bad in [command("sh", "a\nb"), command("sh", "a\rb"), command("s\nh", "a")] {
            let post_run = LifecycleCommands { post_run: bad.clone(), pre_commit: command("make", "check") };
            assert!(post_run.form_refusal().unwrap().contains("post-run"));
            let pre_commit = LifecycleCommands { post_run: None, pre_commit: bad };
            assert!(pre_commit.form_refusal().unwrap().contains("pre-commit"));
        }
        let fine = LifecycleCommands { post_run: command("make", "check all"), pre_commit: command("make", "") };
        assert_eq!(fine.form_refusal(), None);
        assert_eq!(LifecycleCommands::default().form_refusal(), None);
    }
}
