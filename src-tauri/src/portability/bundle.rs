// SPDX-License-Identifier: MPL-2.0
//! The on-disk shape of a portable Project export, version 1.
//!
//! A bundle is one JSON object. The checksum covers exactly one thing: the
//! bytes of its `payload` member as the exporter wrote them (SHA-256, lowercase
//! hex). `manifest` must describe the payload and is checked against it.
//! `build` and `created_at` are informational.
//!
//! The checksum detects accidental damage and edits that did not also rewrite
//! the checksum. It does not authenticate the bundle: anyone who can write a
//! file can write a valid checksum over it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::domain::{
    AgentType, BaseSync, CodingProvider, ExternalRef, HumanReviewDecision, HumanReviewEntry, ProjectBase,
    QaSignoff, RemoteType, ReviewMode, SecuritySeverity, Subtask, TaskCategory, TaskComplexity,
    TaskImpact, TaskPriority, TaskStatus,
};

pub const FORMAT: &str = "slashit.project-export";
pub const FORMAT_VERSION: u32 = 1;

/// Largest bundle the reader will open. One Project's record is far below
/// this; the bound stops a hostile or accidental multi-gigabyte file from
/// being read whole into memory.
pub const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;

/// What a v1 export never contains. The manifest repeats this list so a reader
/// can see the gaps without the code. A bundle whose manifest differs is
/// refused, so a future writer cannot silently widen v1.
pub const OMITTED: &[&str] = &[
    "conversations",
    "agent_config.command",
    "agent_config.args",
    "agent_config.env",
    "agent_config.api_key",
    "project.scope",
    "project.state_location",
    "repository.local_path",
    "task.worktree_path",
    "task.branch_name",
    "task.checkout_admission",
    "task.approved_execution",
    "task.executed_approvals",
    "task.new_attempt",
    "task.worker_handoff",
    "task.pending_republish",
    "task.pr_create_unconfirmed",
    "task.pr_publication",
    "task.local_integration",
    "task.cleanup_in_flight",
    "task.pr_review_plan",
    "task.human_review.pr_error",
    "activity.run_results",
    "activity.tool_calls",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleError {
    /// Not a SlashIt Project export at all.
    NotAnExport,
    /// A format version this build does not read.
    UnsupportedVersion(u32),
    TooLarge,
    /// Syntactically or structurally invalid, or the manifest disagrees.
    Malformed(String),
    /// Well-formed, but it names state an export never writes.
    Unsafe(String),
    ChecksumMismatch,
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnExport => f.write_str("the file is not a SlashIt Project export"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "the export has format_version {v}, and this build reads format_version {FORMAT_VERSION} only"
            ),
            Self::TooLarge => write!(f, "the export is larger than {MAX_BUNDLE_BYTES} bytes"),
            Self::Malformed(why) => write!(f, "the export is malformed: {why}"),
            Self::Unsafe(why) => write!(f, "the export contains state an export never writes: {why}"),
            Self::ChecksumMismatch => {
                f.write_str("the checksum does not match the payload; the export was damaged or edited")
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    format_version: u32,
    build: String,
    created_at: DateTime<Utc>,
    manifest: Manifest,
    checksum: String,
    payload: Box<RawValue>,
}

/// Counts and gaps, derived from the payload. Checked on read, so it cannot
/// disagree with what was actually written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub repositories: u32,
    pub tasks: u32,
    pub dependencies: u32,
    pub activity_entries: u32,
    pub review_entries: u32,
    pub omitted: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    pub project: PortableProject,
    pub repository: Option<PortableRepository>,
    pub tasks: Vec<PortableTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableProject {
    pub id: Uuid,
    pub name: String,
    pub agent_type: AgentType,
    pub model: Option<String>,
    /// The local branch new Tasks start from, as a name. Not a commit and not
    /// a path: the importing repository must have a branch of this name.
    pub base: Option<ProjectBase>,
    /// Whether new Tasks start from origin's default branch fetched just
    /// before, or from the local base revision. Written only when it is not
    /// the local base revision, so a bundle of a Project that never chose it
    /// is the same bytes as before the field existed, and a bundle written
    /// before it imports as the local base revision, as such a Project
    /// behaved.
    #[serde(default, skip_serializing_if = "BaseSync::is_local")]
    pub base_sync: BaseSync,
    /// The Project Coordinator's model. Written only when a person chose one,
    /// so a bundle of a Project without it is the same bytes as before the field
    /// existed, and a bundle written before it imports with no choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_model: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableRepository {
    pub id: Uuid,
    pub remote_url: Option<String>,
    pub remote_type: Option<RemoteType>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableTask {
    pub id: Uuid,
    pub title: String,
    pub description: Option<String>,
    pub status: TaskStatus,
    pub model: String,
    pub provider: CodingProvider,
    pub review_mode: ReviewMode,
    pub reviewer_model: Option<String>,
    pub planning_mode: bool,
    pub dependencies: Vec<Uuid>,
    pub category: TaskCategory,
    pub priority: TaskPriority,
    pub complexity: TaskComplexity,
    pub impact: TaskImpact,
    pub security_severity: SecuritySeverity,
    pub subtasks: Vec<Subtask>,
    pub sequence_number: u32,
    pub position: i32,
    pub external_refs: Vec<ExternalRef>,
    pub github_issue_url: Option<String>,
    pub gitlab_issue_url: Option<String>,
    pub linear_ticket_id: Option<String>,
    pub jira_issue_key: Option<String>,
    pub pr_url: Option<String>,
    pub qa_signoff: Option<QaSignoff>,
    pub human_review: PortableHumanReview,
    /// The commit the Task branch started from, as text. Historical only: it
    /// names an object in the exporting repository and is never an input.
    pub base_commit: Option<String>,
    /// The Task timeline, minus raw run output and tool calls. Each value must
    /// parse as a `slashit_activity::Entry`.
    pub activity: Vec<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableHumanReview {
    pub arrivals: u32,
    pub entries: Vec<HumanReviewEntry>,
}

impl PortableHumanReview {
    /// Whether the decision made in the record's own arrival is an approval.
    /// True means the bundle, read as it stands, would present an approval as
    /// current. Import must withdraw it before anything can act on it.
    pub fn has_current_approval(&self) -> bool {
        self.entries.last().is_some_and(|e| {
            e.arrival == self.arrivals && e.decision == HumanReviewDecision::Approved
        })
    }
}

impl Payload {
    pub fn manifest(&self) -> Manifest {
        Manifest {
            repositories: u32::from(self.repository.is_some()),
            tasks: self.tasks.len() as u32,
            dependencies: self.tasks.iter().map(|t| t.dependencies.len() as u32).sum(),
            activity_entries: self.tasks.iter().map(|t| t.activity.len() as u32).sum(),
            review_entries: self
                .tasks
                .iter()
                .map(|t| t.human_review.entries.len() as u32)
                .sum(),
            omitted: OMITTED.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// A bundle that passed every check in [`decode`].
#[derive(Debug, Clone)]
pub struct Decoded {
    pub build: String,
    pub created_at: DateTime<Utc>,
    /// The verified checksum of the payload bytes. An apply names it back, so
    /// it applies exactly the payload that was previewed.
    pub checksum: String,
    pub payload: Payload,
}

/// Serialize a payload into a complete bundle. Deterministic: the same payload,
/// `created_at` and `build` always give the same bytes.
pub fn encode(
    payload: &Payload,
    created_at: DateTime<Utc>,
    build: &str,
) -> Result<Vec<u8>, String> {
    // The same rules decode applies, so a written bundle always previews.
    validate(payload).map_err(|e| format!("this Project cannot be exported: {e}"))?;
    // Activity values are free-form JSON, whose key order serde_json decides by
    // feature (preserve_order), so their keys are sorted before the bytes are fixed.
    let mut canonical = payload.clone();
    for task in &mut canonical.tasks {
        task.activity.iter_mut().for_each(sort_object_keys);
    }
    let raw = serde_json::value::to_raw_value(&canonical).map_err(|e| e.to_string())?;
    let envelope = Envelope {
        format: FORMAT.to_string(),
        format_version: FORMAT_VERSION,
        build: build.to_string(),
        created_at,
        manifest: payload.manifest(),
        checksum: sha256_hex(raw.get().as_bytes()),
        payload: raw,
    };
    let mut bytes = serde_json::to_vec_pretty(&envelope).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Read and fully validate a bundle. Nothing is returned unless every check
/// passes; the checks run in the order that gives the most specific refusal.
pub fn decode(bytes: &[u8]) -> Result<Decoded, BundleError> {
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(BundleError::TooLarge);
    }
    // The header is read before anything strict, so a newer version is named
    // as such rather than failing on a field this build does not know.
    #[derive(Deserialize)]
    struct Header {
        format: Option<String>,
        format_version: Option<u32>,
    }
    let header: Header =
        serde_json::from_slice(bytes).map_err(|e| BundleError::Malformed(e.to_string()))?;
    if header.format.as_deref() != Some(FORMAT) {
        return Err(BundleError::NotAnExport);
    }
    match header.format_version {
        Some(FORMAT_VERSION) => {}
        Some(other) => return Err(BundleError::UnsupportedVersion(other)),
        None => return Err(BundleError::Malformed("format_version is missing".into())),
    }

    let envelope: Envelope =
        serde_json::from_slice(bytes).map_err(|e| BundleError::Malformed(e.to_string()))?;
    if sha256_hex(envelope.payload.get().as_bytes()) != envelope.checksum {
        return Err(BundleError::ChecksumMismatch);
    }
    let payload: Payload = serde_json::from_str(envelope.payload.get())
        .map_err(|e| BundleError::Malformed(e.to_string()))?;
    if payload.manifest() != envelope.manifest {
        return Err(BundleError::Malformed(
            "the manifest does not describe the payload".into(),
        ));
    }
    validate(&payload)?;
    check_import_fields(&payload)?;
    Ok(Decoded {
        checksum: envelope.checksum,
        build: envelope.build,
        created_at: envelope.created_at,
        payload,
    })
}

/// Field rules that a Task created through SlashIt always meets, but that an
/// older Task may not. Checked on read only, so an export of such a Task still
/// succeeds and its import is refused with the reason.
fn check_import_fields(payload: &Payload) -> Result<(), BundleError> {
    for task in &payload.tasks {
        let reviewer = task.reviewer_model.as_deref().unwrap_or_default();
        if let Err(why) = crate::domain::task::parse_reviewer_model(reviewer) {
            return Err(BundleError::Malformed(format!(
                "task {} has a reviewer model that cannot be used: {why}",
                task.id
            )));
        }
    }
    Ok(())
}

/// Structural rules a valid export satisfies by construction. A bundle that
/// breaks one was edited or produced by something else.
fn validate(payload: &Payload) -> Result<(), BundleError> {
    let malformed = |why: String| Err(BundleError::Malformed(why));
    // Repository identity, and the branch new Tasks start from, which the
    // importing side will name to Git: each is checked by shape, never looked
    // up in the importing repository.
    if let Some(url) = payload.repository.as_ref().and_then(|r| r.remote_url.as_deref()) {
        check_remote_identity(url)?;
    }
    if let Some(base) = &payload.project.base {
        if !is_branch_name(base.branch()) {
            return malformed(format!("the project base {:?} is not a branch name", base.branch()));
        }
    }
    let mut ids: HashSet<Uuid> = HashSet::new();
    for task in &payload.tasks {
        if !ids.insert(task.id) {
            return malformed(format!("task {} appears twice", task.id));
        }
    }
    for task in &payload.tasks {
        if matches!(
            task.status,
            TaskStatus::Queue | TaskStatus::InProgress | TaskStatus::AiReview
        ) {
            return Err(BundleError::Unsafe(format!(
                "task {} is in {:?}, a state an export refuses to write",
                task.id, task.status
            )));
        }
        for dependency in &task.dependencies {
            if *dependency == task.id {
                return malformed(format!("task {} depends on itself", task.id));
            }
            if !ids.contains(dependency) {
                return malformed(format!(
                    "task {} depends on {dependency}, which is not in the export",
                    task.id
                ));
            }
        }
        if has_duplicate(&task.dependencies) {
            return malformed(format!("task {} lists a dependency twice", task.id));
        }
        for value in &task.activity {
            let entry: slashit_activity::Entry = serde_json::from_value(value.clone())
                .map_err(|e| BundleError::Malformed(format!("task {} activity: {e}", task.id)))?;
            use slashit_activity::Kind;
            if matches!(
                entry.kind,
                Kind::RunResult { .. } | Kind::ToolUsed { .. } | Kind::ToolsOmitted { .. }
            ) {
                return Err(BundleError::Unsafe(format!(
                    "task {} carries run output",
                    task.id
                )));
            }
        }
        let web_addresses = [
            task.github_issue_url.as_deref(),
            task.gitlab_issue_url.as_deref(),
            task.pr_url.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(task.external_refs.iter().filter_map(|r| match r {
            ExternalRef::GithubIssue { url, .. }
            | ExternalRef::GithubPr { url, .. }
            | ExternalRef::GitlabIssue { url } => Some(url.as_str()),
            _ => None,
        }));
        for url in web_addresses {
            check_web_address(task.id, url)?;
        }
        // Historical evidence: checked as an identifier, never required to exist.
        let commits = task
            .base_commit
            .iter()
            .map(|c| ("base_commit", c))
            .chain(task.human_review.entries.iter().filter_map(|e| e.approved_tip.as_ref().map(|c| ("approved_tip", c))))
            .chain(task.external_refs.iter().filter_map(|r| match r {
                ExternalRef::GithubPr { merge_commit: Some(c), .. } => Some(("merge_commit", c)),
                _ => None,
            }));
        for (field, commit) in commits {
            if !is_commit_id(commit) {
                return malformed(format!("task {} has a {field} that is not a commit identifier", task.id));
            }
        }
        let review = &task.human_review;
        let mut previous = 0;
        for entry in &review.entries {
            if entry.sequence <= previous || entry.arrival > review.arrivals {
                return malformed(format!("task {} has a review entry out of order", task.id));
            }
            previous = entry.sequence;
        }
    }
    if let Err(cycle) = check_acyclic(&payload.tasks) {
        return malformed(cycle);
    }
    Ok(())
}

/// A Task's web address (an issue or pull request link) must not contain `@`:
/// that is where user information, and so a credential, would sit. The export
/// sanitizer strips user information only from the authority of a `://` address,
/// so every other spelling that carries an `@` is refused, on export as well as
/// on decode (`encode` validates the payload before it writes it).
///
/// A `://` address's host part must then be a host with an optional numeric
/// port.
///
/// shortcut: an address with a bracketed IPv6 host is not port-checked; a Task
/// web address does not use that form in practice. An address whose path
/// legitimately contains `@` is refused; no issue or pull request link does.
fn check_web_address(task_id: Uuid, url: &str) -> Result<(), BundleError> {
    if url.contains('@') {
        return Err(BundleError::Unsafe(format!(
            "task {task_id} has a web address with user information, which may hold a credential"
        )));
    }
    let Some((_, rest)) = url.split_once("://") else {
        return Ok(());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !authority.starts_with('[') {
        if let Some((_, port)) = authority.rsplit_once(':') {
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(BundleError::Malformed(format!(
                    "task {task_id} has a web address whose host part is not a host and port"
                )));
            }
        }
    }
    Ok(())
}

/// A repository remote is one plain token, and carries no user information:
/// that is where a credential would sit, so its presence is `Unsafe`.
///
/// An scp-style remote (`user@host:path`) keeps its user part, as SSH needs it.
/// A colon inside that user part (`user:secret@host:path`) is a password, so it
/// is refused the same way. A local path is not an scp-style remote.
fn check_remote_identity(url: &str) -> Result<(), BundleError> {
    if url.is_empty() || url.len() > 2048 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(BundleError::Malformed("the repository remote is not one plain token".into()));
    }
    // A colon before the first `@` is inside the user part; one after it is in the host or path.
    let carries_user_information = |head: &str| match (head.find(':'), head.find('@')) {
        (Some(colon), Some(at)) => colon < at,
        _ => false,
    };
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or_default();
        if authority.contains('@') {
            return Err(BundleError::Unsafe(
                "the repository remote carries user information, which may hold a credential".into(),
            ));
        }
        if url.contains(['?', '#']) {
            return Err(BundleError::Malformed("the repository remote has a query or fragment".into()));
        }
    } else {
        if carries_user_information(url.split('/').next().unwrap_or_default()) {
            return Err(BundleError::Unsafe(
                "the repository remote carries user information, which may hold a credential".into(),
            ));
        }
        if url.contains(['?', '#']) {
            return Err(BundleError::Malformed("the repository remote has a query or fragment".into()));
        }
    }
    Ok(())
}

/// Git's branch-name rules for the cases that matter here, including a leading
/// dash, so the name can never be read as an option.
fn is_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name.chars().any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
}

/// A SHA-1 or SHA-256 object identifier, by shape only.
fn is_commit_id(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The bytes of a bundle file for Preview: a regular file, read to at most the
/// bound plus one byte. The file is opened without blocking, so a named pipe or
/// device is refused by its type rather than waited on, and a file that grows
/// is cut off at the bound.
pub fn read_bundle_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Without this, opening a named pipe waits for a writer.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let regular = file
        .metadata()
        .map_err(|e| format!("could not read {}: {e}", path.display()))?
        .is_file();
    if !regular {
        return Err(format!("{} is not a regular file", path.display()));
    }
    read_bounded(file)
}

/// Read `source` to at most [`MAX_BUNDLE_BYTES`] plus one byte. One byte past the
/// bound is enough to refuse, so nothing beyond it is ever held in memory.
pub fn read_bounded(source: impl std::io::Read) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    source
        .take(MAX_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("could not read the export: {e}"))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(BundleError::TooLarge.to_string());
    }
    Ok(bytes)
}

fn has_duplicate(values: &[Uuid]) -> bool {
    let mut seen = HashSet::new();
    values.iter().any(|v| !seen.insert(*v))
}

fn check_acyclic(tasks: &[PortableTask]) -> Result<(), String> {
    let edges: HashMap<Uuid, &[Uuid]> = tasks
        .iter()
        .map(|t| (t.id, t.dependencies.as_slice()))
        .collect();
    // Iterative depth-first search with an explicit colour map; a back edge is a cycle.
    let mut colour: HashMap<Uuid, u8> = HashMap::new();
    for start in tasks.iter().map(|t| t.id) {
        if colour.contains_key(&start) {
            continue;
        }
        let mut stack = vec![(start, 0usize)];
        colour.insert(start, 1);
        while let Some((node, next)) = stack.pop() {
            let deps = edges.get(&node).copied().unwrap_or(&[]);
            if next < deps.len() {
                stack.push((node, next + 1));
                let dep = deps[next];
                match colour.get(&dep).copied() {
                    Some(1) => return Err(format!("dependencies form a cycle through {dep}")),
                    Some(_) => {}
                    None => {
                        colour.insert(dep, 1);
                        stack.push((dep, 0));
                    }
                }
            } else {
                colour.insert(node, 2);
            }
        }
    }
    Ok(())
}

/// Sort the keys of every object in `value`, at every depth. A `BTreeMap`-backed
/// `Value` is already sorted, so this changes nothing there.
fn sort_object_keys(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            let mut sorted: Vec<(String, serde_json::Value)> =
                std::mem::take(fields).into_iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, field) in &mut sorted {
                sort_object_keys(field);
            }
            *fields = sorted.into_iter().collect();
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(sort_object_keys),
        _ => {}
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
