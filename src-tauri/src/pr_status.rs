// SPDX-License-Identifier: MPL-2.0
//! What GitHub last said about the pull requests linked to tasks.
//!
//! One owner asks: [`PrStatuses::refresh`] is the only code that runs
//! `gh pr view` for a status, and both the executor's background poll and the
//! explicit refresh commands go through it. Every answer lands in one
//! in-memory cache keyed by repository and number, which the board reads
//! without reaching GitHub or the disk.
//!
//! Nothing here is persisted. Checks, reviews and mergeability change on
//! GitHub's schedule, not SlashIt's, and a restart simply asks again. The only
//! part of a pull request's status that is durable is its open/merged/closed
//! state, which the callers record on the task themselves.
//!
//! Tauri-free, like the executor that polls through it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::time::Duration;

/// How long one `gh pr view` may take before it is killed and reported as a
/// timeout.
///
/// Measured against GitHub on the development machine, the status query
/// takes about 1.3 s warm and took 9.8 s once, cold. Twenty seconds is about
/// twice that worst case, so a single slow answer is not mistaken for a hang.
/// Several pull requests are asked about at a time (see [`CONCURRENCY`]), so
/// a pass with hung `gh` processes is held up for at most this long per
/// batch.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// How many pull requests [`PrStatuses::refresh_each`] asks about at once, for
/// the background poll and an explicit refresh alike.
pub const CONCURRENCY: usize = 4;

/// How often the background poll asks about each open linked pull request.
/// A pass of the executor runs every few seconds and asks only about the
/// pull requests whose poll is due ([`PrStatuses::poll_due`]).
pub const POLL_INTERVAL: Duration = Duration::from_secs(300);

/// The longest a rate-limited pull request waits before it is asked again.
/// The wait starts at [`POLL_INTERVAL`] and doubles with each consecutive
/// rate-limited answer until it reaches this bound.
pub const RATE_LIMIT_BACKOFF_CAP: Duration = Duration::from_secs(3600);

/// How many failing check names a status keeps. The drawer shows these and
/// summarizes the rest as a count.
pub const FAILING_NAMES_KEPT: usize = 3;

/// The fields one status query asks for.
const FIELDS: &str = "state,statusCheckRollup,reviewDecision,mergeable,mergeCommit,headRefOid,baseRefName";

/// A pull request, as GitHub identifies it.
///
/// GitHub owner and repository names are case-insensitive, so the repository
/// is stored lowercased: every spelling of the same pull request is one key,
/// one cache entry and one generation. Two repositories with the same pull
/// request number are different keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrKey {
    /// `owner/name`, lowercased.
    pub repo: String,
    pub number: u32,
}

impl PrKey {
    pub fn new(repo: impl Into<String>, number: u32) -> Self {
        Self {
            repo: repo.into().to_ascii_lowercase(),
            number,
        }
    }

    /// The pull request a GitHub pull request URL names, in any spelling of
    /// its case or with a trailing slash. `None` when it is not one.
    pub fn from_pr_url(pr_url: &str) -> Option<Self> {
        let rest = pr_url.trim().trim_end_matches('/');
        let rest = rest.strip_prefix("https://").or_else(|| rest.strip_prefix("http://")).unwrap_or(rest);
        // The host is the first segment, so a github.com elsewhere in the path is not a host.
        let (host, path) = rest.split_once('/')?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        let parts: Vec<&str> = path.split('/').collect();
        let [owner, name, "pull", number_text, ..] = parts.as_slice() else {
            return None;
        };
        if owner.is_empty() || name.is_empty() {
            return None;
        }
        if number_text.is_empty() || !number_text.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let number: u32 = number_text.parse().ok()?;
        Some(Self::new(format!("{owner}/{name}"), number))
    }

    /// Whether a reference naming `repo` (in any case) and `number` is this
    /// pull request.
    pub fn names(&self, repo: &str, number: u32) -> bool {
        self.number == number && self.repo.eq_ignore_ascii_case(repo)
    }
}

/// Whether two GitHub pull request URLs name one pull request, in any case or
/// trailing-slash spelling. A URL that is not a pull request URL names none,
/// so two such URLs are never the same.
pub fn same_pr_url(a: &str, b: &str) -> bool {
    match (PrKey::from_pr_url(a), PrKey::from_pr_url(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// A pull request's status at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatus {
    pub state: PrState,
    pub checks: ChecksState,
    /// Names of failing checks, at most [`FAILING_NAMES_KEPT`], in the order
    /// GitHub listed them.
    pub failing_checks: Vec<String>,
    /// How many distinct checks are failing, including those not named.
    pub failing_check_count: u32,
    /// `None` when the repository requires no review.
    pub review_decision: Option<ReviewDecision>,
    /// `None` when GitHub reported nothing SlashIt recognizes.
    pub mergeable: Option<Mergeability>,
    /// The full commit GitHub reports as the merge commit, for a merged pull
    /// request only. It is what a dependent Task's start checks is in its
    /// base, so it is recorded with the merged state and nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    /// The full commit GitHub reports as the pull request's head when it was
    /// read. A Task's approval is checked against it; a branch another clone
    /// pushed to is visible here and nowhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    /// The name of the branch the pull request targets, as GitHub reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
    Unknown,
}

impl PrState {
    fn from_gh(s: &str) -> Self {
        match s {
            "OPEN" => Self::Open,
            "CLOSED" => Self::Closed,
            "MERGED" => Self::Merged,
            _ => Self::Unknown,
        }
    }

    /// The spelling a task's pull request reference records, or `None` for a
    /// state that is not worth recording.
    pub fn as_recorded(self) -> Option<&'static str> {
        match self {
            Self::Open => Some("OPEN"),
            Self::Closed => Some("CLOSED"),
            Self::Merged => Some("MERGED"),
            Self::Unknown => None,
        }
    }
}

/// What a pull request's checks add up to.
///
/// Only [`ChecksState::Passing`] is good news. No checks at all, and checks
/// SlashIt cannot read, are reported as such and never as passing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    /// Every reported check succeeded, or was neutral or skipped.
    Passing,
    /// At least one check finished and failed.
    Failing,
    /// None has failed and at least one has not finished.
    Pending,
    /// GitHub reported an empty list: nothing runs on this pull request.
    NoChecks,
    /// GitHub reported no list, or a value SlashIt does not recognize.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

impl ReviewDecision {
    fn from_gh(s: &str) -> Option<Self> {
        match s {
            "APPROVED" => Some(Self::Approved),
            "CHANGES_REQUESTED" => Some(Self::ChangesRequested),
            "REVIEW_REQUIRED" => Some(Self::ReviewRequired),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mergeability {
    Mergeable,
    Conflicting,
    /// GitHub has not finished computing it.
    Unknown,
}

impl Mergeability {
    fn from_gh(s: &str) -> Option<Self> {
        match s {
            "MERGEABLE" => Some(Self::Mergeable),
            "CONFLICTING" => Some(Self::Conflicting),
            "UNKNOWN" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// What one entry of `statusCheckRollup` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckOutcome {
    Passed,
    Failed,
    Running,
    Unrecognized,
}

/// Read one rollup entry. GitHub mixes two kinds: a `CheckRun` (Actions and
/// most apps) with a `status` and, once completed, a `conclusion`; and a
/// legacy commit `StatusContext` with a single `state`.
fn classify_check(check: &Value) -> CheckOutcome {
    let text = |key: &str| check.get(key).and_then(Value::as_str);
    let is_status_context = match text("__typename") {
        Some("StatusContext") => true,
        Some("CheckRun") => false,
        Some(_) => return CheckOutcome::Unrecognized,
        None => check.get("state").is_some() && check.get("status").is_none(),
    };

    if is_status_context {
        return match text("state") {
            Some("SUCCESS") => CheckOutcome::Passed,
            Some("FAILURE" | "ERROR") => CheckOutcome::Failed,
            Some("PENDING" | "EXPECTED") => CheckOutcome::Running,
            _ => CheckOutcome::Unrecognized,
        };
    }

    match text("status") {
        Some("COMPLETED") => match text("conclusion") {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => CheckOutcome::Passed,
            Some("FAILURE" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE") => {
                CheckOutcome::Failed
            }
            _ => CheckOutcome::Unrecognized,
        },
        Some("QUEUED" | "IN_PROGRESS" | "WAITING" | "PENDING" | "REQUESTED") => CheckOutcome::Running,
        _ => CheckOutcome::Unrecognized,
    }
}

/// The name a person knows a check by.
fn check_name(check: &Value) -> Option<String> {
    ["name", "context"]
        .iter()
        .find_map(|key| check.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// What a whole rollup adds up to, and the failing checks' names.
///
/// A failure outranks everything: it is finished and it is bad news. An
/// entry SlashIt cannot read outranks one still running, because it may be a
/// failure spelled in a way SlashIt does not know yet, and "running" would
/// hide that. Passing needs every entry to have passed.
fn summarize_checks(rollup: Option<&Value>) -> (ChecksState, Vec<String>, u32) {
    let Some(checks) = rollup.and_then(Value::as_array) else {
        return (ChecksState::Unknown, Vec::new(), 0);
    };
    if checks.is_empty() {
        return (ChecksState::NoChecks, Vec::new(), 0);
    }

    let mut failing: Vec<String> = Vec::new();
    let mut unnamed_failures = 0u32;
    let (mut running, mut unrecognized) = (false, false);
    for check in checks {
        match classify_check(check) {
            CheckOutcome::Passed => {}
            CheckOutcome::Failed => match check_name(check) {
                Some(name) if !failing.contains(&name) => failing.push(name),
                Some(_) => {}
                None => unnamed_failures += 1,
            },
            CheckOutcome::Running => running = true,
            CheckOutcome::Unrecognized => unrecognized = true,
        }
    }

    let count = failing.len() as u32 + unnamed_failures;
    let state = if count > 0 {
        ChecksState::Failing
    } else if unrecognized {
        ChecksState::Unknown
    } else if running {
        ChecksState::Pending
    } else {
        ChecksState::Passing
    };
    failing.truncate(FAILING_NAMES_KEPT);
    (state, failing, count)
}

/// Read what `gh pr view --json state,statusCheckRollup,reviewDecision,mergeable,mergeCommit,headRefOid`
/// printed.
pub fn parse_pr_status(json: &Value) -> PrStatus {
    let (checks, failing_checks, failing_check_count) = summarize_checks(json.get("statusCheckRollup"));
    let state = PrState::from_gh(json.get("state").and_then(Value::as_str).unwrap_or(""));
    // Only a full object ID is kept: anything else cannot be checked against
    // a repository, so it is not evidence of anything.
    let merge_commit = json
        .get("mergeCommit")
        .and_then(|c| c.get("oid"))
        .and_then(Value::as_str)
        .filter(|oid| state == PrState::Merged && crate::worktree::restack::is_full_object_id(oid))
        .map(str::to_string);
    let head_oid = json
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|oid| crate::worktree::restack::is_full_object_id(oid))
        .map(str::to_string);
    let base_ref_name = json
        .get("baseRefName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    PrStatus {
        state,
        checks,
        failing_checks,
        failing_check_count,
        review_decision: json.get("reviewDecision").and_then(Value::as_str).and_then(ReviewDecision::from_gh),
        mergeable: json.get("mergeable").and_then(Value::as_str).and_then(Mergeability::from_gh),
        merge_commit,
        head_oid,
        base_ref_name,
    }
}

/// Why a status could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFetchError {
    pub kind: PrFetchErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFetchErrorKind {
    /// `gh` did not answer within [`FETCH_TIMEOUT`] and was stopped.
    Timeout,
    /// `gh` is not signed in to GitHub.
    Auth,
    /// GitHub refused the query because of its rate limit. The background
    /// poll waits before asking again (see [`rate_limit_backoff`]).
    RateLimited,
    /// There is no `gh` to run.
    NotInstalled,
    /// The answer arrived, but a reading that started later was published
    /// first, so this one was not recorded and must not be acted on. Not an
    /// absence of status: the cache holds a newer reading than this one.
    Superseded,
    /// Anything else: GitHub refused, the network failed, the answer was
    /// unreadable.
    Failed,
}

impl std::fmt::Display for PrFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl PrFetchError {
    fn new(kind: PrFetchErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    fn rate_limited() -> Self {
        Self::new(
            PrFetchErrorKind::RateLimited,
            "GitHub is rate limiting requests. SlashIt will ask again after a pause.",
        )
    }

    /// The answer to a refresh refused because a rate-limit backoff holds
    /// its pull request for `wait` more.
    fn refresh_held(wait: chrono::TimeDelta) -> Self {
        let minutes = (wait.num_seconds().max(0) + 59) / 60;
        let when = if minutes <= 1 {
            "about a minute".to_string()
        } else {
            format!("about {minutes} minutes")
        };
        Self::new(
            PrFetchErrorKind::RateLimited,
            format!(
                "GitHub is rate limiting requests, so this refresh did not ask it. \
                 Try again in {when}."
            ),
        )
    }

    /// Classify a `gh` that exited unsuccessfully. `gh` exits with 4 when it
    /// needs a sign-in.
    ///
    /// `gh pr view --json` exposes no HTTP headers, so a rate limit is told
    /// only by its text. The patterns, by how well they are known:
    ///
    /// - Verified: "GitHub API rate limit exceeded. Please wait a minute and
    ///   try again." is `gh`'s own message, and `gh` prints an HTTP failure as
    ///   "HTTP %d: %s (%s)", so "HTTP 429" is matched as a status. Both strings
    ///   are in the `gh` 2.102.0 binary; recheck after a `gh` upgrade with
    ///   `strings "$(command -v gh)" | grep -e 'API rate limit exceeded' -e 'HTTP %d: %s'`.
    /// - Documented: GitHub's REST error text for the primary limit,
    ///   "API rate limit exceeded for user ID …", and for the secondary limit,
    ///   "You have exceeded a secondary rate limit …". Both are matched by
    ///   text, not by status, so an arbitrary HTTP 403 is never a rate limit.
    /// - Best-effort: "API rate limit already exceeded …", GitHub's GraphQL
    ///   wording. Not checked against a live response, so a changed wording
    ///   falls back to `Failed`, which is retried on the normal schedule.
    fn from_exit(code: Option<i32>, stderr: &str) -> Self {
        let said = stderr.trim();
        let lower = said.to_lowercase();
        let auth = code == Some(4)
            || lower.contains("gh auth login")
            || lower.contains("not logged in")
            || lower.contains("http 401")
            || lower.contains("bad credentials");
        if auth {
            return Self::new(
                PrFetchErrorKind::Auth,
                "GitHub CLI is not signed in. Run `gh auth login`, then refresh.",
            );
        }
        let rate_limited = lower.contains("api rate limit exceeded")
            || lower.contains("api rate limit already exceeded")
            || lower.contains("secondary rate limit")
            || says_status(&lower, "http 429");
        if rate_limited {
            return Self::rate_limited();
        }
        let first_line = said.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let message = if first_line.is_empty() {
            "GitHub CLI failed without saying why".to_string()
        } else {
            let mut line: String = first_line.chars().take(300).collect();
            if first_line.chars().count() > 300 {
                line.push('…');
            }
            format!("GitHub CLI failed: {line}")
        };
        Self::new(PrFetchErrorKind::Failed, message)
    }
}

/// Whether `text` holds `status` (say "http 429") as a whole status code,
/// not as the start of a longer number such as "http 4290".
fn says_status(text: &str, status: &str) -> bool {
    text.match_indices(status).any(|(at, _)| {
        !text[at + status.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    })
}

/// One pull request's cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatusEntry {
    pub repo: String,
    pub number: u32,
    /// The last status read successfully. A later failure never clears it.
    pub status: Option<PrStatus>,
    /// When `status` was read.
    pub fetched_at: Option<DateTime<Utc>>,
    /// When the latest recorded attempt, successful or not, started.
    pub attempted_at: DateTime<Utc>,
    /// Why the latest attempt failed; `None` when it succeeded.
    pub error: Option<PrFetchError>,
    /// The generation of the reading in `status`; zero before any reading.
    /// Not part of the board's shape, so it is never serialized.
    #[serde(skip)]
    pub generation: u64,
}

/// One successfully published reading of a pull request: the answer, and the
/// generation that identifies it. Two readings with the same state and head
/// are still two observations, because each publication gets its own
/// generation; a coalesced caller that joined an attempt shares its
/// generation. Application paths decide on the generation, not on the state
/// and head alone (see [`PrStatuses::admit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrObservation {
    pub key: PrKey,
    pub generation: u64,
    pub status: PrStatus,
}

impl std::ops::Deref for PrObservation {
    type Target = PrStatus;

    fn deref(&self) -> &PrStatus {
        &self.status
    }
}

/// The wait a rate-limited pull request has earned: [`POLL_INTERVAL`] after
/// its first rate-limited answer, doubling with each one in a row, and never
/// more than [`RATE_LIMIT_BACKOFF_CAP`]. `failures` is how many rate-limited
/// answers came in a row; zero is treated as one.
pub fn rate_limit_backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    POLL_INTERVAL
        .saturating_mul(1 << doublings)
        .min(RATE_LIMIT_BACKOFF_CAP)
}

/// A pull request's rate-limit streak: how many rate-limited answers came in
/// a row, and when it may be asked again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateLimitBackoff {
    failures: u32,
    not_before: DateTime<Utc>,
}

/// The single owner of pull request status: the program it runs, and the
/// cache every answer lands in.
pub struct PrStatuses {
    program: OsString,
    timeout: Duration,
    entries: std::sync::RwLock<HashMap<PrKey, PrStatusEntry>>,
    /// One sender per pull request with an attempt running. It carries the
    /// attempt's own answer once it has settled; dropping it (see
    /// [`InFlight`]) wakes every caller that joined the attempt, and one that
    /// finds no answer then means the attempt was cancelled.
    in_flight: std::sync::Mutex<HashMap<PrKey, tokio::sync::watch::Sender<SettledAnswer>>>,
    /// Rate-limit streaks, kept beside the cache because a rate limit is
    /// about GitHub's quota, not about any reading.
    backoff: std::sync::Mutex<HashMap<PrKey, RateLimitBackoff>>,
    /// The last generation handed to a published reading. Global, so it is
    /// also monotonic for every pull request.
    readings: std::sync::atomic::AtomicU64,
    /// One admission gate per pull request. A publication and an admission
    /// for the same pull request take it, so an admitted observation was the
    /// latest at one instant. Held only across a synchronous cache write or
    /// comparison, never across a network call and never while waiting for a
    /// Task lifecycle lease.
    gates: std::sync::Mutex<HashMap<PrKey, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// Set once the background poll stops. Each poll's `gh` run watches it: a
    /// run in flight is killed and a new poll run is never started. Admitted
    /// refreshes do not watch it, so an orderly shutdown lets them finish.
    polls_stopping: tokio::sync::watch::Sender<bool>,
    /// Never set. An admitted refresh watches it, so its `gh` runs to completion
    /// or to its timeout, and is ended with the process if the process ends first.
    admitted: tokio::sync::watch::Sender<bool>,
    /// Signalled when a caller joins an attempt already in flight, so a test
    /// can wait for the join itself rather than for a fixed time.
    #[cfg(test)]
    joined: tokio::sync::Notify,
}

/// What an attempt settled with, once it has: the answer its own caller got.
/// Joined callers receive this, not whatever the cache holds by the time they
/// resume, since a newer attempt may have replaced the entry by then.
type SettledAnswer = Option<Result<PrObservation, PrFetchError>>;

/// The claim on one pull request's attempt in flight. Dropping it ends the
/// attempt for everyone waiting on it, including when the caller is cancelled.
struct InFlight<'a> {
    owner: &'a PrStatuses,
    key: PrKey,
}

impl InFlight<'_> {
    /// Hand the callers that joined this attempt the answer it settled with.
    fn settled(self, answer: &Result<PrObservation, PrFetchError>) {
        if let Some(sender) = self
            .owner
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.key)
        {
            sender.send_replace(Some(answer.clone()));
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.owner
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl PrStatuses {
    /// Ask GitHub through the `gh` on `PATH`.
    pub fn github() -> Self {
        Self::with_program("gh", FETCH_TIMEOUT)
    }

    /// Ask through `program` instead, which answers like `gh`.
    pub fn with_program(program: impl Into<OsString>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout,
            entries: std::sync::RwLock::new(HashMap::new()),
            in_flight: std::sync::Mutex::new(HashMap::new()),
            backoff: std::sync::Mutex::new(HashMap::new()),
            readings: std::sync::atomic::AtomicU64::new(0),
            gates: std::sync::Mutex::new(HashMap::new()),
            polls_stopping: tokio::sync::watch::channel(false).0,
            admitted: tokio::sync::watch::channel(false).0,
            #[cfg(test)]
            joined: tokio::sync::Notify::new(),
        }
    }

    /// Stop the background poll's GitHub requests. Requests the poll has in
    /// flight are killed now, and it starts no new one, so shutdown never waits
    /// on a slow poll. Admitted refreshes keep running, so an orderly shutdown
    /// lets them finish. A stopped request is recorded as a failure like any other.
    pub fn stop_polls(&self) {
        self.polls_stopping.send_replace(true);
    }

    /// Whether the background poll has been stopped. A poll's answer that was
    /// joined from an admitted refresh is still a poll answer, so the poll checks
    /// this before it writes any Task state from it.
    pub fn polls_stopped(&self) -> bool {
        *self.polls_stopping.borrow()
    }

    /// Ask GitHub for `key`'s status now and record the answer.
    ///
    /// A failure is recorded beside the last good status rather than in place
    /// of it, and returned. This ignores the poll's schedule, but not a
    /// rate-limit backoff: while one holds the pull request, a refresh answers
    /// [`PrFetchErrorKind::RateLimited`] without asking GitHub, saying when
    /// to try again, so repeated clicks do not spend a quota that is already
    /// exhausted.
    ///
    /// Only one request per pull request is in flight. A call made while one
    /// is under way waits for it to settle and answers with what it recorded,
    /// so a refresh and the background poll never both ask for the same pull
    /// request at once. If that attempt is cancelled before it records
    /// anything, or it recorded only a stop of the background poll while this
    /// call is still live, the waiting call asks itself.
    pub async fn refresh(&self, key: &PrKey) -> Result<PrObservation, PrFetchError> {
        self.refresh_within(key, self.admitted.subscribe()).await
    }

    /// [`Self::refresh`], with the `gh` runs it starts watching `stop`.
    async fn refresh_within(
        &self,
        key: &PrKey,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> Result<PrObservation, PrFetchError> {
        loop {
            let now = Utc::now();
            if let Some(until) = self.held_until(key, now) {
                return Err(PrFetchError::refresh_held(until - now));
            }
            let claim = match self.claim(key) {
                Ok(claim) => claim,
                Err(mut attempt) => {
                    // Wait for the request under way, or for this caller's own
                    // stop. A stop of this scope ends the wait with its error.
                    let mut own_stop = stop.clone();
                    tokio::select! {
                        settled = attempt.wait_for(|settled| settled.is_some()) => {
                            if let Ok(settled) = settled {
                                // The attempt's own answer, not the cache's: a newer attempt may
                                // have replaced the entry before this caller resumed.
                                if let Some(answer) = (*settled).clone() {
                                    // A poll's stop settled the request. A caller whose
                                    // scope is still open asks again rather than inherit it.
                                    let inherited_stop = matches!(
                                        &answer,
                                        Err(error) if error.message == STOPPED_MESSAGE
                                    );
                                    if !inherited_stop || *stop.borrow() {
                                        return answer;
                                    }
                                }
                            }
                            continue;
                        }
                        _ = own_stop.wait_for(|stopped| *stopped) => return Err(stopped()),
                    }
                }
            };
            // An attempt that settled between the check above and the claim
            // may have started a backoff; dropping the claim wakes anyone
            // waiting on it, and they find the same hold.
            let now = Utc::now();
            if let Some(until) = self.held_until(key, now) {
                return Err(PrFetchError::refresh_held(until - now));
            }
            let started = Utc::now();
            let result = self.fetch(key, stop.clone()).await;
            let answer = self.settle(key, started, Utc::now(), result).await;
            claim.settled(&answer);
            return answer;
        }
    }

    /// When the rate-limit backoff holding `key` at `now` ends, if one does.
    fn held_until(&self, key: &PrKey, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|b| b.not_before)
            .filter(|&until| now < until)
    }

    /// Claim `key`'s request in flight, or get a receiver for the one already
    /// under way. Its `changed` resolves once that request has settled.
    fn claim(&self, key: &PrKey) -> Result<InFlight<'_>, tokio::sync::watch::Receiver<SettledAnswer>> {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = in_flight.get(key) {
            let joined = sender.subscribe();
            #[cfg(test)]
            self.joined.notify_one();
            return Err(joined);
        }
        let (sender, _) = tokio::sync::watch::channel(None);
        in_flight.insert(key.clone(), sender);
        Ok(InFlight {
            owner: self,
            key: key.clone(),
        })
    }

    /// Whether the background poll should ask about `key` at `now`.
    ///
    /// Yes when it has never been asked, or its latest attempt started at
    /// least [`POLL_INTERVAL`] ago, and it is neither rate-limited past `now`
    /// nor being asked about already. A refresh counts as an attempt, so it
    /// moves the schedule for that pull request.
    pub fn poll_due(&self, key: &PrKey, now: DateTime<Utc>) -> bool {
        if self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(key)
        {
            return false;
        }
        if self.held_until(key, now).is_some() {
            return false;
        }
        self.get(key).is_none_or(|e| {
            // An attempt that started after `now` (the clock stepped back)
            // is not old enough; it would otherwise be due on every pass.
            (now - e.attempted_at)
                .to_std()
                .is_ok_and(|age| age >= POLL_INTERVAL)
        })
    }

    /// Record an attempt, and answer with what its caller may act on.
    ///
    /// An attempt a newer one has already answered is not recorded, and its
    /// answer is not handed back either: a caller would otherwise write an
    /// older state onto the task, say a closure after the pull request was
    /// reopened, which the cache itself refused.
    async fn settle(
        &self,
        key: &PrKey,
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
        result: Result<PrStatus, PrFetchError>,
    ) -> Result<PrObservation, PrFetchError> {
        // Publication is ordered by the per-pull-request gate: an admission
        // (`admit`) sees either this reading or none of it, never half.
        let gate = self.gate(key);
        let _publishing = gate.lock().await;
        if self.record(key, started, finished, &result) {
            let generation = self.get(key).map_or(0, |e| e.generation);
            result.map(|status| PrObservation {
                key: key.clone(),
                generation,
                status,
            })
        } else {
            Err(PrFetchError::new(
                PrFetchErrorKind::Superseded,
                "a newer reading of this pull request arrived first",
            ))
        }
    }

    /// [`Self::refresh`] each of `keys`, [`CONCURRENCY`] at a time, answering
    /// in `keys`' order.
    ///
    /// Each is its own attempt, with its own timeout and its own cache entry,
    /// so one that hangs or fails holds up a single slot and never takes a
    /// sibling's answer with it.
    pub async fn refresh_each(&self, keys: Vec<PrKey>) -> Vec<(PrKey, Result<PrObservation, PrFetchError>)> {
        in_order_bounded(keys, CONCURRENCY, |key| async move {
            let answer = self.refresh(&key).await;
            (key, answer)
        })
        .await
    }

    /// [`Self::refresh_each`] for the background poll: its `gh` runs stop with
    /// [`Self::stop_polls`] and not otherwise.
    pub async fn poll_each(&self, keys: Vec<PrKey>) -> Vec<(PrKey, Result<PrObservation, PrFetchError>)> {
        in_order_bounded(keys, CONCURRENCY, |key| async move {
            let answer = self.refresh_within(&key, self.polls_stopping.subscribe()).await;
            (key, answer)
        })
        .await
    }

    /// The cached entry for `key`, without asking anyone.
    pub fn get(&self, key: &PrKey) -> Option<PrStatusEntry> {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
    }

    /// Whether `observation` is still the cache's latest successful reading of
    /// its pull request. Compared by generation, so a newer reading with the
    /// same state and full head supersedes it too. A failed attempt leaves the
    /// last good reading in place and is not a newer reading.
    pub fn is_latest(&self, observation: &PrObservation) -> bool {
        self.get(&observation.key)
            .is_some_and(|e| e.status.is_some() && e.generation == observation.generation)
    }

    /// The admission boundary for an application of `observation`: whether it
    /// is still the latest reading, decided while no publication for the same
    /// pull request can land. The caller holds the Task lifecycle lease first
    /// (the gate is never waited for while a lease is awaited), reads the
    /// Task's evidence, calls this, and releases the gate at once. An admitted
    /// decision is not revoked by a later publication.
    pub async fn admit(&self, observation: &PrObservation) -> bool {
        let gate = self.gate(&observation.key);
        let _admitting = gate.lock().await;
        self.is_latest(observation)
    }

    /// The admission and publication gate for `key`, created on first use.
    fn gate(&self, key: &PrKey) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_default()
            .clone()
    }

    /// The cached entries among `keys`, without asking anyone.
    pub fn entries_for<'a>(&self, keys: impl IntoIterator<Item = &'a PrKey>) -> Vec<PrStatusEntry> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut found: Vec<PrStatusEntry> = keys.into_iter().filter_map(|k| entries.get(k).cloned()).collect();
        found.sort_by(|a, b| (&a.repo, a.number).cmp(&(&b.repo, b.number)));
        found.dedup_by(|a, b| a.repo == b.repo && a.number == b.number);
        found
    }

    /// Store `status` as just read, for tests elsewhere in the crate.
    #[cfg(test)]
    pub fn remember(&self, key: &PrKey, status: PrStatus) {
        self.remember_at(key, status, Utc::now());
    }

    /// Store `status` as read at `at`, so a test can place the next poll.
    #[cfg(test)]
    pub fn remember_at(&self, key: &PrKey, status: PrStatus, at: DateTime<Utc>) {
        self.record(key, at, at, &Ok(status));
    }

    /// Publish `status` as read now and return the observation it became, for
    /// a test of an application path.
    #[cfg(test)]
    pub fn observe(&self, key: &PrKey, status: PrStatus) -> PrObservation {
        self.remember(key, status);
        let entry = self.get(key).expect("a published reading has an entry");
        PrObservation {
            key: key.clone(),
            generation: entry.generation,
            status: entry.status.expect("a published reading has a status"),
        }
    }

    /// Store an attempt that started at `started` and ended at `finished`.
    ///
    /// An answer to an attempt older than the one already recorded is
    /// dropped: a slow poll finishing after a quick manual refresh must not
    /// put the older reading back.
    fn record(
        &self,
        key: &PrKey,
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
        result: &Result<PrStatus, PrFetchError>,
    ) -> bool {
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let entry = entries.entry(key.clone()).or_insert_with(|| PrStatusEntry {
            repo: key.repo.clone(),
            number: key.number,
            status: None,
            fetched_at: None,
            attempted_at: started,
            error: None,
            generation: 0,
        });
        if started < entry.attempted_at {
            return false;
        }
        entry.attempted_at = started;
        match result {
            Ok(status) => {
                entry.status = Some(status.clone());
                entry.generation = self.readings.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                entry.fetched_at = Some(finished);
                entry.error = None;
            }
            Err(e) => entry.error = Some(e.clone()),
        }
        self.note_backoff(key, finished, result);
        true
    }

    /// Forget the rate-limit streak of every pull request not in `linked`,
    /// the pull requests tasks still link, so the map never outgrows them. A
    /// linked pull request keeps its hold even when the poll skips it (say
    /// it is recorded merged), so a refresh of it still waits. A refresh of a
    /// forgotten one asks at once.
    pub fn retain_backoff(&self, linked: &[PrKey]) {
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| linked.contains(key));
    }

    /// Extend `key`'s rate-limit streak when this answer is a rate limit, and
    /// end it on any other answer.
    fn note_backoff(
        &self,
        key: &PrKey,
        finished: DateTime<Utc>,
        result: &Result<PrStatus, PrFetchError>,
    ) {
        let mut backoff = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Err(e) if e.kind == PrFetchErrorKind::RateLimited => {
                let failures = backoff.get(key).map_or(0, |b| b.failures).saturating_add(1);
                let wait = chrono::Duration::seconds(rate_limit_backoff(failures).as_secs() as i64);
                backoff.insert(
                    key.clone(),
                    RateLimitBackoff {
                        failures,
                        not_before: finished + wait,
                    },
                );
            }
            _ => {
                backoff.remove(key);
            }
        }
    }

    async fn fetch(
        &self,
        key: &PrKey,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> Result<PrStatus, PrFetchError> {
        let number = key.number.to_string();
        let args = ["pr", "view", number.as_str(), "--repo", key.repo.as_str(), "--json", FIELDS];
        let stdout = run_bounded(&self.program, &args, self.timeout, stop).await?;
        let json: Value = serde_json::from_slice(&stdout).map_err(|e| {
            PrFetchError::new(PrFetchErrorKind::Failed, format!("GitHub's answer could not be read: {e}"))
        })?;
        Ok(parse_pr_status(&json))
    }
}

/// Run `program` with `args` and return its standard output, or stop it once
/// `timeout` has passed or `stop` is set.
///
/// The child leads its own process group, and a timeout or a stop kills the
/// whole group before reaping the leader, so nothing it started is left
/// behind. Linux also signals the child if this process dies without running
/// any cleanup (see [`die_with_parent`]).
pub(crate) async fn run_bounded(
    program: &OsString,
    args: &[&str],
    timeout: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<Vec<u8>, PrFetchError> {
    use tokio::io::AsyncReadExt;

    if *stop.borrow() {
        return Err(stopped());
    }
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Never wait on a person: no prompts, no update check.
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(target_os = "linux")]
    die_with_parent(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            PrFetchError::new(
                PrFetchErrorKind::NotInstalled,
                "GitHub CLI (gh) is not installed or not on PATH",
            )
        } else {
            PrFetchError::new(PrFetchErrorKind::Failed, format!("GitHub CLI could not be started: {e}"))
        }
    })?;
    let pid = child.id();
    // Armed until the call finishes: if it is cancelled first, the group goes.
    let mut group = GroupGuard(pid);
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let finished = tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => None,
        done = tokio::time::timeout(timeout, async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let read_out = async {
                if let Some(pipe) = stdout_pipe.as_mut() {
                    let _ = pipe.read_to_end(&mut stdout).await;
                }
            };
            let read_err = async {
                if let Some(pipe) = stderr_pipe.as_mut() {
                    let _ = pipe.read_to_end(&mut stderr).await;
                }
            };
            tokio::join!(read_out, read_err);
            let status = child.wait().await;
            (status, stdout, stderr)
        }) => Some(done),
    };
    group.0 = None;

    match finished {
        None => {
            kill_group(pid, &mut child).await;
            Err(stopped())
        }
        Some(Ok((Ok(status), stdout, _))) if status.success() => Ok(stdout),
        Some(Ok((Ok(status), _, stderr))) => {
            Err(PrFetchError::from_exit(status.code(), &String::from_utf8_lossy(&stderr)))
        }
        Some(Ok((Err(e), _, _))) => Err(PrFetchError::new(
            PrFetchErrorKind::Failed,
            format!("GitHub CLI could not be waited for: {e}"),
        )),
        Some(Err(_)) => {
            kill_group(pid, &mut child).await;
            Err(PrFetchError::new(
                PrFetchErrorKind::Timeout,
                format!("GitHub did not answer within {} seconds", timeout.as_secs()),
            ))
        }
    }
}

/// The message of the error a stopped check records. A waiter recognises it by
/// this text, so a stop never reaches a caller whose own scope is still open.
const STOPPED_MESSAGE: &str = "the application is shutting down, so the status check was stopped";

fn stopped() -> PrFetchError {
    PrFetchError::new(PrFetchErrorKind::Failed, STOPPED_MESSAGE)
}

/// Kills the process group that `pid` leads when dropped. `kill_on_drop`
/// reaches only the leader, so a `gh` whose call is cancelled would otherwise
/// leave what it started behind. Disarmed once the call finishes on its own.
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            // Safety: as in `kill_group`. While the guard is armed the call has
            // not reaped its leader, so `pid` still names this group.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

/// Kill the process group that `pid` leads, then reap the leader. The leader
/// has not been reaped yet, so its pid still names this group.
async fn kill_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Safety: `pid` leads a process group this function created with
        // `process_group(0)`, and it is not yet reaped.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
}

/// Ask the kernel to SIGKILL the child when this process dies, however it
/// dies. An orderly stop already kills the group; a process that is killed or
/// aborts runs no cleanup, and without this its `gh` would outlive it, still
/// carrying the application's environment. The signal follows the thread that
/// forked the child, and the runtime's worker threads last as long as the
/// process does.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut tokio::process::Command) {
    let parent = std::process::id() as libc::pid_t;
    // Safety: the closure runs between fork and exec, so it makes only
    // async-signal-safe calls and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may have died before the request above took effect.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
}

/// Run `work` on each of `items`, at most `limit` at once, and answer in
/// `items`' order however they finish.
async fn in_order_bounded<I, F, Fut>(items: Vec<I>, limit: usize, work: F) -> Vec<Fut::Output>
where
    F: FnMut(I) -> Fut,
    Fut: std::future::Future,
{
    use futures::StreamExt;
    futures::stream::iter(items).map(work).buffered(limit).collect().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(status: &str, conclusion: Option<&str>) -> Value {
        json!({ "__typename": "CheckRun", "name": format!("{status}-{conclusion:?}"), "status": status, "conclusion": conclusion })
    }

    fn context(state: &str) -> Value {
        json!({ "__typename": "StatusContext", "context": format!("ctx-{state}"), "state": state })
    }

    fn state_of(checks: Vec<Value>) -> ChecksState {
        summarize_checks(Some(&Value::Array(checks))).0
    }


    #[test]
    fn pr_state_from_gh_known_values() {
        assert_eq!(PrState::from_gh("OPEN"), PrState::Open);
        assert_eq!(PrState::from_gh("CLOSED"), PrState::Closed);
        assert_eq!(PrState::from_gh("MERGED"), PrState::Merged);
        assert_eq!(PrState::from_gh("garbage"), PrState::Unknown);
    }

    #[test]
    fn review_decision_from_gh_known_values() {
        assert_eq!(ReviewDecision::from_gh("APPROVED"), Some(ReviewDecision::Approved));
        assert_eq!(ReviewDecision::from_gh("CHANGES_REQUESTED"), Some(ReviewDecision::ChangesRequested));
        assert_eq!(ReviewDecision::from_gh("REVIEW_REQUIRED"), Some(ReviewDecision::ReviewRequired));
        assert_eq!(ReviewDecision::from_gh("OTHER"), None);
    }

    #[test]
    fn mergeability_from_gh_known_values() {
        assert_eq!(Mergeability::from_gh("MERGEABLE"), Some(Mergeability::Mergeable));
        assert_eq!(Mergeability::from_gh("CONFLICTING"), Some(Mergeability::Conflicting));
        assert_eq!(Mergeability::from_gh("UNKNOWN"), Some(Mergeability::Unknown));
        assert_eq!(Mergeability::from_gh("other"), None);
    }

    #[test]
    fn each_check_run_result_maps_to_one_outcome() {
        let table = [
            ("COMPLETED", Some("SUCCESS"), CheckOutcome::Passed),
            ("COMPLETED", Some("NEUTRAL"), CheckOutcome::Passed),
            ("COMPLETED", Some("SKIPPED"), CheckOutcome::Passed),
            ("COMPLETED", Some("FAILURE"), CheckOutcome::Failed),
            ("COMPLETED", Some("CANCELLED"), CheckOutcome::Failed),
            ("COMPLETED", Some("TIMED_OUT"), CheckOutcome::Failed),
            ("COMPLETED", Some("ACTION_REQUIRED"), CheckOutcome::Failed),
            ("COMPLETED", Some("STARTUP_FAILURE"), CheckOutcome::Failed),
            ("COMPLETED", Some("STALE"), CheckOutcome::Unrecognized),
            ("COMPLETED", None, CheckOutcome::Unrecognized),
            ("QUEUED", None, CheckOutcome::Running),
            ("IN_PROGRESS", None, CheckOutcome::Running),
            ("WAITING", None, CheckOutcome::Running),
            ("PENDING", None, CheckOutcome::Running),
            ("REQUESTED", None, CheckOutcome::Running),
            ("SOMETHING_NEW", None, CheckOutcome::Unrecognized),
        ];
        for (status, conclusion, expected) in table {
            assert_eq!(classify_check(&run(status, conclusion)), expected, "{status} {conclusion:?}");
        }
    }

    #[test]
    fn each_legacy_status_maps_to_one_outcome() {
        let table = [
            ("SUCCESS", CheckOutcome::Passed),
            ("FAILURE", CheckOutcome::Failed),
            ("ERROR", CheckOutcome::Failed),
            ("PENDING", CheckOutcome::Running),
            ("EXPECTED", CheckOutcome::Running),
            ("WHATEVER", CheckOutcome::Unrecognized),
        ];
        for (state, expected) in table {
            assert_eq!(classify_check(&context(state)), expected, "{state}");
        }
        // Without a type name, a lone `state` is a legacy status.
        assert_eq!(classify_check(&json!({ "context": "ci", "state": "SUCCESS" })), CheckOutcome::Passed);
        assert_eq!(classify_check(&json!({ "__typename": "Mystery", "state": "SUCCESS" })), CheckOutcome::Unrecognized);
    }

    #[test]
    fn a_rollup_adds_up_with_failure_first() {
        let passed = || run("COMPLETED", Some("SUCCESS"));
        let failed = || run("COMPLETED", Some("FAILURE"));
        let running = || run("IN_PROGRESS", None);
        let odd = || run("COMPLETED", Some("STALE"));

        assert_eq!(summarize_checks(None).0, ChecksState::Unknown);
        assert_eq!(summarize_checks(Some(&Value::Null)).0, ChecksState::Unknown);
        assert_eq!(summarize_checks(Some(&json!("nope"))).0, ChecksState::Unknown);
        assert_eq!(state_of(vec![]), ChecksState::NoChecks);
        assert_eq!(state_of(vec![passed(), passed()]), ChecksState::Passing);
        assert_eq!(state_of(vec![passed(), context("SUCCESS")]), ChecksState::Passing);
        assert_eq!(state_of(vec![run("COMPLETED", Some("SKIPPED")), run("COMPLETED", Some("NEUTRAL"))]), ChecksState::Passing);
        assert_eq!(state_of(vec![passed(), running()]), ChecksState::Pending);
        assert_eq!(state_of(vec![passed(), context("PENDING")]), ChecksState::Pending);
        assert_eq!(state_of(vec![passed(), context("EXPECTED")]), ChecksState::Pending);
        assert_eq!(state_of(vec![running(), failed()]), ChecksState::Failing);
        assert_eq!(state_of(vec![failed(), odd()]), ChecksState::Failing);
        assert_eq!(state_of(vec![context("ERROR"), running()]), ChecksState::Failing);
        assert_eq!(state_of(vec![passed(), odd()]), ChecksState::Unknown);
        assert_eq!(state_of(vec![running(), odd()]), ChecksState::Unknown);
    }

    #[test]
    fn failing_names_are_kept_distinct_and_capped_but_all_counted() {
        let fail = |name: &str| json!({ "__typename": "CheckRun", "name": name, "status": "COMPLETED", "conclusion": "FAILURE" });
        let (state, names, count) = summarize_checks(Some(&json!([
            fail("lint"),
            { "__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS" },
            fail("test"),
            fail("lint"),
            { "__typename": "StatusContext", "context": "coverage", "state": "ERROR" },
            fail("docs"),
            fail(""),
        ])));
        assert_eq!(state, ChecksState::Failing);
        assert_eq!(names, vec!["lint", "test", "coverage"]);
        assert_eq!(count, 5, "lint, test, coverage, docs and one unnamed");
    }

    #[test]
    fn a_whole_answer_parses_into_one_status() {
        let status = parse_pr_status(&json!({
            "state": "OPEN",
            "reviewDecision": "CHANGES_REQUESTED",
            "mergeable": "CONFLICTING",
            "statusCheckRollup": [
                { "__typename": "CheckRun", "name": "check", "status": "COMPLETED", "conclusion": "TIMED_OUT" }
            ],
        }));
        assert_eq!(
            status,
            PrStatus {
                state: PrState::Open,
                checks: ChecksState::Failing,
                failing_checks: vec!["check".to_string()],
                failing_check_count: 1,
                review_decision: Some(ReviewDecision::ChangesRequested),
                mergeable: Some(Mergeability::Conflicting),
                merge_commit: None,
                head_oid: None,
                base_ref_name: None,
            }
        );

        let bare = parse_pr_status(&json!({ "state": "MERGED", "reviewDecision": "", "mergeable": "UNKNOWN" }));
        assert_eq!(bare.state, PrState::Merged);
        assert_eq!(bare.checks, ChecksState::Unknown, "no rollup at all is not 'no checks'");
        assert_eq!(bare.review_decision, None);
        assert_eq!(bare.mergeable, Some(Mergeability::Unknown));

        let odd = parse_pr_status(&json!({ "state": "DRAFTISH", "reviewDecision": "MAYBE", "mergeable": "SOMETIMES", "statusCheckRollup": null }));
        assert_eq!(odd.state, PrState::Unknown);
        assert_eq!(odd.checks, ChecksState::Unknown);
        assert_eq!(odd.review_decision, None);
        assert_eq!(odd.mergeable, None);
    }

    /// The head is read from every answer, and only when it is a full object ID.
    /// An answer without one leaves the head unknown rather than guessed.
    #[test]
    fn a_head_is_read_from_any_answer_and_only_when_it_is_a_full_id() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let open = parse_pr_status(&json!({ "state": "OPEN", "headRefOid": head }));
        assert_eq!(open.head_oid.as_deref(), Some(head));

        let short = parse_pr_status(&json!({ "state": "OPEN", "headRefOid": "0123456" }));
        assert_eq!(short.head_oid, None, "an abbreviated head cannot be checked");

        let missing = parse_pr_status(&json!({ "state": "OPEN" }));
        assert_eq!(missing.head_oid, None, "an answer without a head reads no head");
    }

    #[test]
    fn base_ref_name_is_read_from_any_answer_and_absent_when_missing_or_empty() {
        let with_base = parse_pr_status(&json!({ "state": "MERGED", "baseRefName": "main" }));
        assert_eq!(with_base.base_ref_name.as_deref(), Some("main"));

        let empty = parse_pr_status(&json!({ "state": "OPEN", "baseRefName": "" }));
        assert_eq!(empty.base_ref_name, None, "an empty baseRefName is treated as absent");

        let absent = parse_pr_status(&json!({ "state": "OPEN" }));
        assert_eq!(absent.base_ref_name, None);
    }

    /// The merge commit is read only from a merged answer, and only when it is
    /// a full object ID. Anything else is not evidence of a merge.
    #[test]
    fn a_merge_commit_is_read_only_from_a_merged_answer_with_a_full_id() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let merged = parse_pr_status(&json!({
            "state": "MERGED",
            "mergeCommit": { "oid": commit },
        }));
        assert_eq!(merged.merge_commit.as_deref(), Some(commit));

        let open = parse_pr_status(&json!({
            "state": "OPEN",
            "mergeCommit": { "oid": commit },
        }));
        assert_eq!(open.merge_commit, None, "an open pull request has no merge commit");

        let short = parse_pr_status(&json!({
            "state": "MERGED",
            "mergeCommit": { "oid": "0123456" },
        }));
        assert_eq!(short.merge_commit, None, "an abbreviated ID cannot be checked");

        let absent = parse_pr_status(&json!({ "state": "MERGED", "mergeCommit": null }));
        assert_eq!(absent.merge_commit, None);
    }

    /// The wire shape the frontend's mirror in `src/models/task.rs` reads.
    /// Both sides test against this same literal.
    #[test]
    fn an_entry_serializes_to_the_shape_the_frontend_reads() {
        let at = DateTime::parse_from_rfc3339("2026-09-30T12:00:00Z").unwrap().with_timezone(&Utc);
        let entry = PrStatusEntry {
            repo: "o/r".to_string(),
            number: 7,
            generation: 0,
            status: Some(PrStatus {
                state: PrState::Open,
                checks: ChecksState::NoChecks,
                failing_checks: vec![],
                failing_check_count: 0,
                review_decision: Some(ReviewDecision::ReviewRequired),
                mergeable: Some(Mergeability::Mergeable),
                merge_commit: None,
                head_oid: None,
                base_ref_name: None,
            }),
            fetched_at: Some(at),
            attempted_at: at,
            error: Some(PrFetchError::new(PrFetchErrorKind::Timeout, "slow")),
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({
                "repo": "o/r",
                "number": 7,
                "status": {
                    "state": "open",
                    "checks": "no_checks",
                    "failing_checks": [],
                    "failing_check_count": 0,
                    "review_decision": "review_required",
                    "mergeable": "mergeable"
                },
                "fetched_at": "2026-09-30T12:00:00Z",
                "attempted_at": "2026-09-30T12:00:00Z",
                "error": { "kind": "timeout", "message": "slow" }
            })
        );
    }

    #[test]
    fn a_failed_exit_is_classified() {
        assert_eq!(PrFetchError::from_exit(Some(4), "").kind, PrFetchErrorKind::Auth);
        let auth = PrFetchError::from_exit(Some(1), "To get started with GitHub CLI, please run:  gh auth login");
        assert_eq!(auth.kind, PrFetchErrorKind::Auth);
        assert!(auth.message.contains("gh auth login"));
        let other = PrFetchError::from_exit(Some(1), "\nGraphQL: Could not resolve to a PullRequest\nmore");
        assert_eq!(other.kind, PrFetchErrorKind::Failed);
        assert_eq!(other.message, "GitHub CLI failed: GraphQL: Could not resolve to a PullRequest");
        assert_eq!(PrFetchError::from_exit(Some(1), "  ").message, "GitHub CLI failed without saying why");
    }

    #[test]
    fn a_rate_limit_is_its_own_kind_and_a_query_refusal_is_not() {
        let gh = "GitHub API rate limit exceeded. Please wait a minute and try again.";
        assert_eq!(
            PrFetchError::from_exit(Some(1), gh).kind,
            PrFetchErrorKind::RateLimited
        );
        let too_many = PrFetchError::from_exit(Some(1), "HTTP 429: Too Many Requests");
        assert_eq!(too_many.kind, PrFetchErrorKind::RateLimited);
        assert_eq!(
            PrFetchError::from_exit(Some(1), "HTTP 4290: not a status").kind,
            PrFetchErrorKind::Failed,
            "a longer number is not a 429"
        );
        let refused =
            PrFetchError::from_exit(Some(1), "GraphQL: Could not resolve to a PullRequest");
        assert_eq!(refused.kind, PrFetchErrorKind::Failed);
    }

    #[test]
    fn documented_and_verified_rate_limit_texts_are_recognized_and_a_plain_403_is_not() {
        // Verified: gh's own message and its "HTTP %d" line (gh 2.102.0).
        // Documented: REST primary and secondary limit texts. Best-effort:
        // the GraphQL "already exceeded" wording.
        for said in [
            "GitHub API rate limit exceeded. Please wait a minute and try again.",
            "HTTP 429: Too Many Requests",
            "HTTP 403: API rate limit exceeded for user ID 123.",
            "GraphQL: API rate limit already exceeded for user ID 123.",
            "HTTP 403: You have exceeded a secondary rate limit. Please wait a few minutes before you try again.",
        ] {
            assert_eq!(
                PrFetchError::from_exit(Some(1), said).kind,
                PrFetchErrorKind::RateLimited,
                "{said}"
            );
        }
        for said in [
            "HTTP 403: Resource not accessible by integration",
            "HTTP 403: Must have push access to repository",
        ] {
            assert_eq!(
                PrFetchError::from_exit(Some(1), said).kind,
                PrFetchErrorKind::Failed,
                "{said}"
            );
        }
    }

    #[test]
    fn the_board_stale_threshold_is_two_poll_intervals() {
        // The frontend cannot depend on this crate, so its threshold is a copy;
        // this keeps the copy in step with the poll it is measured against.
        // It matches the declaration's text, so reformatting that line (a type
        // change, a computed value) fails this test until it is updated too.
        let board = include_str!("../../src/components/pr_status.rs");
        let expected = format!(
            "pub const STALE_AFTER_SECONDS: i64 = {};",
            2 * POLL_INTERVAL.as_secs()
        );
        assert!(
            board.contains(&expected),
            "expected `{expected}` in the board"
        );
    }

    #[test]
    fn rate_limit_backoff_doubles_from_the_poll_interval_up_to_a_fixed_bound() {
        let secs = |failures: u32| rate_limit_backoff(failures).as_secs();
        assert_eq!(secs(0), 300);
        assert_eq!(secs(1), 300);
        assert_eq!(secs(2), 600);
        assert_eq!(secs(3), 1200);
        assert_eq!(secs(4), 2400);
        assert_eq!(secs(5), 3600, "capped");
        assert_eq!(secs(6), 3600);
        assert_eq!(secs(u32::MAX), 3600);
    }

    #[test]
    fn the_poll_is_due_five_minutes_after_an_attempt_and_waits_out_flight_and_backoff() {
        let statuses = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 3);
        let t = |s: i64| DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap();
        let open = || status(PrState::Open, ChecksState::Passing);
        assert!(statuses.poll_due(&key, t(0)), "never asked");

        statuses.record(&key, t(0), t(1), &Ok(open()));
        assert!(!statuses.poll_due(&key, t(299)));
        assert!(
            statuses.poll_due(&key, t(300)),
            "due five minutes after the attempt started"
        );

        // A refresh is an attempt too, so it moves that pull request's schedule.
        statuses.record(&key, t(400), t(401), &Ok(open()));
        assert!(!statuses.poll_due(&key, t(699)));
        assert!(statuses.poll_due(&key, t(700)));
        assert!(
            !statuses.poll_due(&key, t(100)),
            "a clock stepped back is not a due poll"
        );

        // A request already in flight is not asked again by the poll.
        let Ok(claim) = statuses.claim(&key) else {
            panic!("nothing in flight")
        };
        assert!(!statuses.poll_due(&key, t(10_000)));
        drop(claim);
        assert!(statuses.poll_due(&key, t(10_000)));

        // A rate limit holds the pull request until its wait ends, measured
        // from when the answer came back. A second one in a row waits twice as
        // long, and any other answer ends the streak.
        let limited = || {
            Err(PrFetchError::new(
                PrFetchErrorKind::RateLimited,
                "slow down",
            ))
        };
        statuses.record(&key, t(20_000), t(20_001), &limited());
        assert!(!statuses.poll_due(&key, t(20_300)));
        assert!(statuses.poll_due(&key, t(20_301)));

        statuses.record(&key, t(20_400), t(20_401), &limited());
        assert!(!statuses.poll_due(&key, t(21_000)));
        assert!(statuses.poll_due(&key, t(21_001)));

        statuses.record(&key, t(21_100), t(21_101), &Ok(open()));
        statuses.record(&key, t(30_000), t(30_001), &limited());
        assert!(
            !statuses.poll_due(&key, t(30_300)),
            "the streak restarted at the poll interval"
        );
        assert!(statuses.poll_due(&key, t(30_301)));

        // A pull request the poll no longer asks about loses its streak.
        statuses.record(&key, t(40_000), t(40_001), &limited());
        statuses.retain_backoff(std::slice::from_ref(&key));
        assert!(
            !statuses.poll_due(&key, t(40_300)),
            "still polled, still held"
        );
        statuses.retain_backoff(&[]);
        assert!(
            statuses.poll_due(&key, t(40_300)),
            "forgotten once no task polls it"
        );
    }

    #[tokio::test]
    async fn a_refresh_joins_the_request_already_in_flight() {
        let statuses = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 4);
        // Claimed by a background attempt that has not settled yet.
        let Ok(claim) = statuses.claim(&key) else {
            panic!("nothing in flight")
        };
        let waiting = statuses.refresh(&key);
        let settle = async {
            let started = Utc::now();
            let settled = statuses
                .settle(&key, started, started, Ok(status(PrState::Merged, ChecksState::Passing)))
                .await;
            claim.settled(&settled);
        };
        let (answer, ()) = tokio::join!(waiting, settle);
        assert_eq!(
            answer.map(|s| s.state),
            Ok(PrState::Merged),
            "answered from the attempt it joined, without asking gh"
        );
    }

    #[tokio::test]
    async fn a_joined_refresh_gets_the_answer_of_the_attempt_it_joined_not_a_newer_one() {
        let statuses = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 5);
        let Ok(claim) = statuses.claim(&key) else {
            panic!("nothing in flight")
        };
        let waiting = statuses.refresh(&key);
        let settle = async {
            let started = Utc::now();
            let joined = statuses
                .settle(&key, started, started, Ok(status(PrState::Merged, ChecksState::Passing)))
                .await;
            // A newer attempt records a different state before the waiter resumes.
            let later = started + chrono::Duration::seconds(1);
            statuses.record(&key, later, later, &Ok(status(PrState::Closed, ChecksState::Passing)));
            claim.settled(&joined);
        };
        let (answer, ()) = tokio::join!(waiting, settle);
        assert_eq!(
            answer.map(|s| s.state),
            Ok(PrState::Merged),
            "the waiter receives the attempt it joined, not the newer cache entry"
        );
    }

    #[tokio::test]
    async fn a_refresh_that_joined_a_cancelled_attempt_asks_itself() {
        // No `gh` to run, so asking is told apart from joining by its error.
        let statuses = PrStatuses::with_program("slashit-no-such-gh", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 7);
        let Ok(claim) = statuses.claim(&key) else {
            panic!("nothing in flight")
        };
        let waiting = statuses.refresh(&key);
        let cancel = async { drop(claim) };
        let (answer, ()) = tokio::join!(waiting, cancel);
        assert_eq!(
            answer.map_err(|e| e.kind),
            Err(PrFetchErrorKind::NotInstalled),
            "nothing was recorded, so the refresh asked rather than reporting a failure"
        );
    }

    #[test]
    fn same_pr_url_compares_pull_requests_not_spellings() {
        // Positive: case and a trailing slash are spellings of one pull request.
        assert!(same_pr_url("https://github.com/Owner/Repo/pull/7/", "https://github.com/owner/repo/pull/7"));
        // Negative controls: another number, another repository, and a URL that
        // is not a pull request at all.
        assert!(!same_pr_url("https://github.com/owner/repo/pull/7", "https://github.com/owner/repo/pull/8"));
        assert!(!same_pr_url("https://github.com/owner/repo/pull/7", "https://github.com/owner/other/pull/7"));
        assert!(!same_pr_url("https://example.com/not-github", "https://example.com/not-github"));
    }

    #[test]
    fn from_pr_url_accepts_only_a_github_host_with_the_pull_request_at_its_position() {
        let key = Some(PrKey::new("owner/repo", 7));
        assert_eq!(PrKey::from_pr_url("https://github.com/owner/repo/pull/7"), key);
        assert_eq!(PrKey::from_pr_url("http://GitHub.com/Owner/Repo/pull/7/"), key);
        assert_eq!(PrKey::from_pr_url("github.com/owner/repo/pull/7"), key);
        // A repository named pull is the repository, and the keyword is the third segment.
        assert_eq!(PrKey::from_pr_url("https://github.com/owner/pull/pull/7"), Some(PrKey::new("owner/pull", 7)));
        assert_eq!(PrKey::from_pr_url("https://github.com/owner/repo/pull/"), None);
        // Negative controls: another host with github.com in its path, and an empty owner or repository.
        assert_eq!(PrKey::from_pr_url("https://example.com/github.com/owner/repo/pull/7"), None);
        assert_eq!(PrKey::from_pr_url("https://github.com.evil.example/owner/repo/pull/7"), None);
        assert_eq!(PrKey::from_pr_url("https://github.com//repo/pull/7"), None);
        assert_eq!(PrKey::from_pr_url("https://github.com/owner/repo/issues/7"), None);
    }

    #[test]
    fn spellings_of_one_pull_request_share_one_identity_and_different_repositories_do_not() {
        // Positive: case variants of owner and repository, and URLs with a
        // trailing slash or another case, name the same pull request.
        let canonical = PrKey::new("BarraDev/SlashIt", 420);
        assert_eq!(canonical, PrKey::new("barradev/slashit", 420));
        assert_eq!(PrKey::from_pr_url("https://github.com/BarraDev/SlashIt/pull/420/"), Some(canonical.clone()));
        assert_eq!(PrKey::from_pr_url("https://github.com/barradev/slashit/pull/420"), Some(canonical.clone()));
        assert!(canonical.names("BARRADEV/slashit", 420));
        assert_eq!(PrKey::from_pr_url("https://github.com/o/r/pull/x"), None, "a non-numeric number is not a pull request");
        // Negative control: the same number in another repository is distinct.
        assert_ne!(PrKey::new("o/r", 7), PrKey::new("o/other", 7));
        assert!(!PrKey::new("o/r", 7).names("o/other", 7));
        assert!(!PrKey::new("o/r", 7).names("o/r", 8));
    }

    #[tokio::test]
    async fn a_case_variant_of_one_pull_request_shares_its_generation_and_supersession() {
        let cache = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let upper = PrKey::new("Owner/Repo", 9);
        let lower = PrKey::new("owner/repo", 9);
        let other_repo = PrKey::new("owner/other", 9);

        let first = cache.observe(&upper, status(PrState::Open, ChecksState::Passing));
        // The same pull request asked under the other spelling is the one entry.
        assert!(cache.is_latest(&PrObservation { key: lower.clone(), ..first.clone() }));
        let second = cache.observe(&lower, status(PrState::Open, ChecksState::Failing));
        assert!(!cache.is_latest(&first), "a newer reading under another spelling supersedes the older one");
        assert!(cache.admit(&second).await);
        assert_eq!(cache.entries_for([&upper, &lower]).len(), 1);

        // Negative control: the same number in another repository is not
        // superseded by this reading and keeps its own generation.
        let elsewhere = cache.observe(&other_repo, status(PrState::Open, ChecksState::Passing));
        assert!(cache.is_latest(&elsewhere));
        assert!(cache.is_latest(&second));
    }

    fn status(state: PrState, checks: ChecksState) -> PrStatus {
        PrStatus { state, checks, failing_checks: vec![], failing_check_count: 0, review_decision: None, mergeable: None, merge_commit: None, head_oid: None, base_ref_name: None }
    }

    #[tokio::test]
    async fn a_reading_is_superseded_by_any_newer_publication_even_with_the_same_state_and_head() {
        let cache = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 1);
        let at_b = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
        let at_h = "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3";
        let open_at = |head: Option<&str>| PrStatus {
            head_oid: head.map(str::to_string),
            ..status(PrState::Open, ChecksState::Passing)
        };

        let first = cache.observe(&key, open_at(Some(at_b)));
        assert!(cache.is_latest(&first));
        assert!(cache.admit(&first).await);

        // An equal state and full head published again is a new observation.
        let same = cache.observe(&key, open_at(Some(at_b)));
        assert_ne!(first.generation, same.generation);
        assert!(!cache.is_latest(&first));
        assert!(!cache.admit(&first).await);
        assert!(cache.admit(&same).await);

        // A different head, an absent head and another state all supersede it.
        let other_head = cache.observe(&key, open_at(Some(at_h)));
        assert!(!cache.admit(&same).await);
        assert!(cache.admit(&other_head).await);
        let absent = cache.observe(&key, open_at(None));
        assert!(!cache.admit(&other_head).await);
        let closed = cache.observe(&key, status(PrState::Closed, ChecksState::Passing));
        assert!(!cache.admit(&absent).await);
        assert!(cache.admit(&closed).await);

        // A failed attempt after the good reading keeps it as the latest one.
        let later = Utc::now() + chrono::Duration::seconds(1);
        cache.record(&key, later, later, &Err(PrFetchError::new(PrFetchErrorKind::Failed, "down")));
        assert!(cache.admit(&closed).await);
    }

    #[tokio::test]
    async fn a_failure_keeps_the_last_good_status_and_a_success_clears_the_error() {
        let cache = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 1);
        let t = |s: i64| DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap();
        let good = status(PrState::Open, ChecksState::Passing);

        cache.record(&key, t(0), t(1), &Ok(good.clone()));
        let fail = PrFetchError::new(PrFetchErrorKind::Failed, "down");
        cache.record(&key, t(30), t(31), &Err(fail.clone()));
        let entry = cache.get(&key).unwrap();
        assert_eq!(entry.status, Some(good), "a failed refresh never forgets what was known");
        assert_eq!(entry.fetched_at, Some(t(1)));
        assert_eq!(entry.attempted_at, t(30));
        assert_eq!(entry.error, Some(fail));

        let newer = status(PrState::Open, ChecksState::Failing);
        cache.record(&key, t(60), t(61), &Ok(newer.clone()));
        let entry = cache.get(&key).unwrap();
        assert_eq!((entry.status, entry.fetched_at, entry.error), (Some(newer.clone()), Some(t(61)), None));

        // An older attempt answering late does not put its reading back, and
        // its caller is not handed it to act on.
        let late = cache.settle(&key, t(45), t(90), Ok(good_again())).await;
        assert_eq!(late.map_err(|e| e.kind), Err(PrFetchErrorKind::Superseded));
        assert_eq!(cache.get(&key).unwrap().status, Some(newer.clone()));
        assert_eq!(cache.settle(&key, t(70), t(71), Ok(newer.clone())).await.map(|o| o.status), Ok(newer));

        fn good_again() -> PrStatus {
            status(PrState::Open, ChecksState::Passing)
        }
    }

    #[test]
    fn a_first_failure_has_an_entry_with_no_status() {
        let cache = PrStatuses::with_program("unused", FETCH_TIMEOUT);
        let key = PrKey::new("o/r", 2);
        let now = Utc::now();
        cache.record(&key, now, now, &Err(PrFetchError::new(PrFetchErrorKind::Auth, "sign in")));
        let entry = cache.get(&key).unwrap();
        assert_eq!(entry.status, None);
        assert_eq!(entry.fetched_at, None);
        assert_eq!(entry.error.map(|e| e.kind), Some(PrFetchErrorKind::Auth));
        assert!(cache.get(&PrKey::new("o/r", 3)).is_none());
        assert_eq!(cache.entries_for([&key, &key, &PrKey::new("o/r", 3)]).len(), 1);
    }

    #[tokio::test]
    async fn refreshes_overlap_up_to_the_limit_and_answer_in_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let running = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let answers = in_order_bounded((0..10).collect(), CONCURRENCY, |i: usize| {
            let (running, most) = (&running, &most);
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                // Later items finish first, so finishing order is not input
                // order.
                for _ in 0..(10 - i) {
                    tokio::task::yield_now().await;
                }
                running.fetch_sub(1, Ordering::SeqCst);
                i
            }
        })
        .await;
        assert_eq!(answers, (0..10).collect::<Vec<_>>());
        assert_eq!(most.load(Ordering::SeqCst), CONCURRENCY, "overlapping, and never more than the limit");
    }

    #[cfg(unix)]
    mod process {
        use super::super::*;
        use std::os::unix::fs::PermissionsExt;

        /// A stand-in `gh` written into `dir`.
        ///
        /// The executable is created by a child process, never by this one.
        /// A file this process holds open for writing can be inherited by a
        /// child that another test thread forks at that moment, and `execve`
        /// of the file fails with `ETXTBSY` until that child execs. The
        /// descriptor that writes the executable lives only in `cp`, which has
        /// exited by the time this returns, so no sibling can hold it. The
        /// script text itself goes through a file that is never executed, so
        /// it can be written here safely.
        pub fn script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
            let source = dir.join("gh.source");
            std::fs::write(&source, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = dir.join("gh");
            // An absolute path: tests that shadow `PATH` must not decide
            // which `cp` this is.
            let copied = std::process::Command::new("/bin/cp").arg(&source).arg(&path).status().unwrap();
            assert!(copied.success(), "could not create the fake gh: {copied}");
            std::fs::remove_file(&source).unwrap();
            path
        }

        /// Linux-only: the zombie check reads `/proc`, which other Unix
        /// systems do not have.
        #[cfg(target_os = "linux")]
        fn alive(pid: i32) -> bool {
            // Signal 0 checks existence. A zombie still exists, so also read
            // its state: an unreaped zombie of ours is not "left running".
            // Nor is a process in the instant its parent reaps it ('X'): it
            // is gone but not yet removed from `/proc`.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => !stat.rsplit(')').next().unwrap_or("").trim_start().starts_with(['Z', 'X', 'x']),
                Err(_) => false,
            }
        }

        #[tokio::test]
        async fn a_successful_answer_is_parsed_and_cached() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(
                dir.path(),
                r#"echo "$@" > "$(dirname "$0")/args"; printf '{"state":"OPEN","statusCheckRollup":[],"reviewDecision":"APPROVED","mergeable":"MERGEABLE"}'"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            let key = PrKey::new("owner/repo", 42);
            let status = statuses.refresh(&key).await.unwrap();
            assert_eq!(status.checks, ChecksState::NoChecks);
            assert_eq!(status.review_decision, Some(ReviewDecision::Approved));
            assert_eq!(statuses.get(&key).unwrap().status, Some(status.status.clone()));
            let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
            assert_eq!(args.trim(), format!("pr view 42 --repo owner/repo --json {FIELDS}"));
        }

        #[tokio::test]
        async fn refreshing_several_asks_at_once_and_keeps_every_answer() {
            let dir = tempfile::tempdir().unwrap();
            // #1 and #2 each answer only once the other has been asked, so
            // asking one after the other would time both out. #3 hangs.
            let gh = script(
                dir.path(),
                r#"d="$(dirname "$0")"; touch "$d/asked-$3"
case "$3" in
1) while [ ! -e "$d/asked-2" ]; do sleep 0.05; done; echo 'HTTP 404: Not Found' >&2; exit 1 ;;
2) while [ ! -e "$d/asked-1" ]; do sleep 0.05; done; printf '{"state":"OPEN","statusCheckRollup":[],"reviewDecision":"","mergeable":"MERGEABLE"}' ;;
*) sleep 300 ;;
esac"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(3));
            let keys: Vec<PrKey> = (1..=3).map(|n| PrKey::new("o/r", n)).collect();

            let answers = statuses.refresh_each(keys.clone()).await;

            assert_eq!(answers.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(), keys, "answered in order");
            assert!(answers[0].1.is_err());
            assert_eq!(answers[1].1.as_ref().map(|s| s.state), Ok(PrState::Open));
            assert_eq!(answers[2].1.as_ref().map_err(|e| e.kind), Err(PrFetchErrorKind::Timeout));
            assert!(statuses.get(&keys[0]).unwrap().error.is_some());
            assert!(statuses.get(&keys[1]).unwrap().status.is_some(), "a sibling's failure keeps this answer");
            assert_eq!(statuses.get(&keys[2]).unwrap().error.map(|e| e.kind), Some(PrFetchErrorKind::Timeout));
        }

        #[tokio::test]
        async fn an_auth_failure_is_recorded_as_one() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(dir.path(), "echo 'You are not logged into any GitHub hosts. Run gh auth login' >&2; exit 4");
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            let key = PrKey::new("o/r", 1);
            let err = statuses.refresh(&key).await.unwrap_err();
            assert_eq!(err.kind, PrFetchErrorKind::Auth, "{err:?}");
            assert_eq!(statuses.get(&key).unwrap().error, Some(err));
        }

        #[tokio::test]
        async fn a_missing_gh_is_reported_as_not_installed() {
            let statuses = PrStatuses::with_program("/nonexistent/slashit-no-gh", Duration::from_secs(1));
            let err = statuses.refresh(&PrKey::new("o/r", 1)).await.unwrap_err();
            assert_eq!(err.kind, PrFetchErrorKind::NotInstalled, "{err:?}");
        }

        /// The pid the stand-in `gh` in `dir` wrote, once it has started.
        fn pid_of(dir: &std::path::Path) -> Option<i32> {
            std::fs::read_to_string(dir.join("pid")).ok()?.trim().parse().ok()
        }

        /// Waits until `holds` is true, failing the test after a long deadline.
        async fn until(what: &str, mut holds: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !holds() {
                assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// The stand-in writes its pid, then `exec`s a sleep that keeps it:
        /// the process the poll started is the one that blocks.
        const BLOCKING_GH: &str = r#"echo $$ > "$(dirname "$0")/pid"; exec sleep 600"#;

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn stopping_the_polls_ends_a_poll_in_flight_and_the_gh_it_started() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(dir.path(), BLOCKING_GH);
            let statuses = std::sync::Arc::new(PrStatuses::with_program(gh, Duration::from_secs(600)));
            let key = PrKey::new("o/r", 1);
            let poll = tokio::spawn({
                let statuses = std::sync::Arc::clone(&statuses);
                async move { statuses.poll_each(vec![key]).await.remove(0).1 }
            });
            until("the gh process to start", || pid_of(dir.path()).is_some()).await;
            let pid = pid_of(dir.path()).unwrap();
            assert!(alive(pid));

            // Shutdown starts with the poll still waiting on GitHub: it must
            // not have to wait for that answer.
            statuses.stop_polls();
            let answer = tokio::time::timeout(Duration::from_secs(10), poll)
                .await
                .expect("the poll ends once stopped")
                .unwrap();
            assert_eq!(answer.unwrap_err().kind, PrFetchErrorKind::Failed);
            assert!(!alive(pid), "the gh of a stopped poll is still running");
        }

        #[tokio::test]
        async fn a_poll_asked_after_stopping_starts_no_gh() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(dir.path(), r#"touch "$(dirname "$0")/started""#);
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            statuses.stop_polls();
            let answer = statuses.poll_each(vec![PrKey::new("o/r", 1)]).await.remove(0).1;
            assert!(answer.is_err());
            assert!(!dir.path().join("started").exists(), "a stopped poll started gh");
        }

        /// Stopping the polls must not refuse an admitted refresh (a publication
        /// or merge read): it still asks GitHub during an orderly shutdown.
        #[tokio::test]
        async fn an_admitted_refresh_still_asks_github_after_the_polls_stop() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(dir.path(), r#"touch "$(dirname "$0")/started"; echo '{"state":"OPEN"}'"#);
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            statuses.stop_polls();
            let answer = statuses.refresh(&PrKey::new("o/r", 1)).await;
            assert!(answer.is_ok(), "an admitted refresh was refused: {answer:?}");
            assert!(dir.path().join("started").exists(), "the admitted refresh did not ask GitHub");
        }

        /// An admitted refresh that joined the poll's request in flight must not
        /// inherit the poll's stop: once the poll stops, it asks GitHub itself.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn an_admitted_refresh_that_joined_a_poll_asks_github_itself_once_the_poll_stops() {
            let dir = tempfile::tempdir().unwrap();
            // The first call blocks until it is stopped; later calls answer.
            let body = r#"if [ -e "$(dirname "$0")/asked" ]; then echo '{"state":"OPEN"}'; else touch "$(dirname "$0")/asked"; echo $$ > "$(dirname "$0")/pid"; exec sleep 600; fi"#;
            let gh = script(dir.path(), body);
            let statuses = std::sync::Arc::new(PrStatuses::with_program(gh, Duration::from_secs(600)));
            let key = PrKey::new("o/r", 1);
            let poll = tokio::spawn({
                let statuses = std::sync::Arc::clone(&statuses);
                let key = key.clone();
                async move { statuses.poll_each(vec![key]).await.remove(0).1 }
            });
            until("the poll's gh to start", || dir.path().join("asked").exists()).await;
            let admitted = tokio::spawn({
                let statuses = std::sync::Arc::clone(&statuses);
                let key = key.clone();
                async move { statuses.refresh(&key).await }
            });
            // Stop only once the admitted refresh has joined the request the poll
            // has under way: the join is signalled at the subscription itself.
            tokio::time::timeout(Duration::from_secs(10), statuses.joined.notified())
                .await
                .expect("the admitted refresh joined the poll's request");

            statuses.stop_polls();
            let polled = tokio::time::timeout(Duration::from_secs(10), poll)
                .await
                .expect("the poll ends once stopped")
                .unwrap();
            assert!(polled.is_err(), "the stopped poll records its stop");
            let answer = tokio::time::timeout(Duration::from_secs(10), admitted)
                .await
                .expect("the admitted refresh ends")
                .unwrap();
            assert!(answer.is_ok(), "the admitted refresh inherited the poll's stop: {answer:?}");
        }

        /// Set in the child that the abrupt-death test starts. Its value is the
        /// directory holding the stand-in `gh`.
        const DYING_CHILD: &str = "SLASHIT_TEST_POLL_DYING_CHILD";

        /// Sends SIGKILL to the application while a poll's `gh` is running,
        /// then checks that the `gh` dies too. No cleanup runs in the killed
        /// process, so only the kernel's parent-death signal can reach it.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_gh_started_by_a_poll_dies_with_an_application_killed_mid_poll() {
            if let Some(dir) = std::env::var_os(DYING_CHILD) {
                let dir = std::path::PathBuf::from(dir);
                let statuses = std::sync::Arc::new(PrStatuses::with_program(dir.join("gh"), Duration::from_secs(600)));
                let _poll = tokio::spawn({
                    let statuses = std::sync::Arc::clone(&statuses);
                    async move { statuses.refresh(&PrKey::new("o/r", 1)).await }
                });
                until("the gh process to start", || pid_of(&dir).is_some()).await;
                // SAFETY: raising SIGKILL on this process; it does not return.
                unsafe {
                    libc::raise(libc::SIGKILL);
                }
                unreachable!("SIGKILL ends this process");
            }

            use std::os::unix::process::ExitStatusExt;
            let dir = tempfile::tempdir().unwrap();
            script(dir.path(), BLOCKING_GH);
            // Run only this test, in a child process that is then killed.
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "pr_status::tests::process::a_gh_started_by_a_poll_dies_with_an_application_killed_mid_poll",
                    "--test-threads=1",
                ])
                .env(DYING_CHILD, dir.path())
                .status()
                .unwrap();
            assert_eq!(status.signal(), Some(libc::SIGKILL), "the child should die by SIGKILL: {status}");
            let pid = pid_of(dir.path()).expect("the gh process started before the kill");
            until("the gh process to die with its parent", || !alive(pid)).await;
        }

        /// Cancelling the call that started a `gh` ends the `gh` and what it
        /// started. The stand-in's child stays in the group without leading it,
        /// so only the group kill can reach it.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn cancelling_a_poll_ends_the_gh_group_it_started() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(dir.path(), r#"sleep 600 & echo $! > "$(dirname "$0")/pid"; wait"#);
            let statuses = std::sync::Arc::new(PrStatuses::with_program(gh, Duration::from_secs(600)));
            let poll = tokio::spawn({
                let statuses = std::sync::Arc::clone(&statuses);
                async move { statuses.refresh(&PrKey::new("o/r", 1)).await }
            });
            until("the gh child to start", || pid_of(dir.path()).is_some()).await;
            let child = pid_of(dir.path()).unwrap();
            assert!(alive(child));

            poll.abort();
            assert!(poll.await.is_err_and(|e| e.is_cancelled()), "the poll was cancelled");
            until("the gh child to end with its group", || !alive(child)).await;
        }

        #[tokio::test]
        async fn overlapping_refreshes_of_one_pull_request_ask_gh_once() {
            let dir = tempfile::tempdir().unwrap();
            // Every ask is logged, then answered only after a pause, so a second
            // ask made meanwhile would overlap the first.
            let gh = script(
                dir.path(),
                r#"echo x >> "$(dirname "$0")/asks"; sleep 1; printf '{"state":"OPEN","statusCheckRollup":[],"reviewDecision":"","mergeable":"MERGEABLE"}'"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            let key = PrKey::new("o/r", 5);
            let asks = || {
                std::fs::read_to_string(dir.path().join("asks"))
                    .unwrap()
                    .lines()
                    .count()
            };

            let (first, second) = tokio::join!(statuses.refresh(&key), statuses.refresh(&key));
            assert_eq!(asks(), 1, "one request serves both callers");
            assert_eq!(first.unwrap().state, PrState::Open);
            assert_eq!(second.unwrap().state, PrState::Open);

            statuses.refresh(&key).await.unwrap();
            assert_eq!(asks(), 2, "once settled, the next refresh asks again");
        }

        #[tokio::test]
        async fn a_rate_limited_answer_is_its_own_kind_and_waits_before_the_next_poll() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(
                dir.path(),
                r#"echo x >> "$(dirname "$0")/asks"; echo 'GitHub API rate limit exceeded. Please wait a minute and try again.' >&2; exit 1"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            let key = PrKey::new("o/r", 6);
            let err = statuses.refresh(&key).await.unwrap_err();
            assert_eq!(err.kind, PrFetchErrorKind::RateLimited, "{err:?}");
            assert!(
                !statuses.poll_due(&key, Utc::now()),
                "held back for the backoff"
            );
            assert_eq!(statuses.get(&key).unwrap().error, Some(err));
            let hold = statuses
                .backoff
                .lock()
                .unwrap()
                .get(&key)
                .map(|b| b.not_before);

            let again = statuses.refresh(&key).await.unwrap_err();
            assert_eq!(again.kind, PrFetchErrorKind::RateLimited);
            assert!(
                again
                    .message
                    .contains("this refresh did not ask it. Try again in about"),
                "a held refresh says it did not ask, and when to try: {again:?}"
            );
            let asks = std::fs::read_to_string(dir.path().join("asks")).unwrap();
            assert_eq!(
                asks.lines().count(),
                1,
                "a refresh during the backoff does not ask GitHub"
            );
            assert_eq!(
                statuses
                    .backoff
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map(|b| b.not_before),
                hold,
                "a refresh during the backoff does not extend it"
            );
        }

        #[tokio::test]
        async fn a_refresh_asks_at_once_once_the_backoff_has_ended() {
            let dir = tempfile::tempdir().unwrap();
            let gh = script(
                dir.path(),
                r#"echo x >> "$(dirname "$0")/asks"; printf '{"state":"OPEN","statusCheckRollup":[],"reviewDecision":"","mergeable":"MERGEABLE"}'"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_secs(10));
            let key = PrKey::new("o/r", 8);
            // A rate limit answered two hours ago: its first wait is long over.
            let past = Utc::now() - chrono::Duration::hours(2);
            statuses.record(&key, past, past, &Err(PrFetchError::rate_limited()));

            assert!(
                statuses.refresh(&key).await.is_ok(),
                "the hold ended, so the refresh asks GitHub"
            );
            let asks = std::fs::read_to_string(dir.path().join("asks")).unwrap();
            assert_eq!(
                asks.lines().count(),
                1,
                "asked once, without waiting for the poll schedule"
            );
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_hung_gh_is_stopped_with_everything_it_started() {
            let dir = tempfile::tempdir().unwrap();
            // The script starts a grandchild that would outlive it, records
            // both pids, and then hangs.
            let gh = script(
                dir.path(),
                r#"d="$(dirname "$0")"; sleep 300 & echo $! > "$d/grandchild"; echo $$ > "$d/leader"; wait"#,
            );
            let statuses = PrStatuses::with_program(gh, Duration::from_millis(700));
            let key = PrKey::new("o/r", 9);
            let good = super::status(PrState::Open, ChecksState::Passing);
            let t0 = Utc::now() - chrono::Duration::seconds(60);
            statuses.record(&key, t0, t0, &Ok(good.clone()));

            let began = std::time::Instant::now();
            let err = statuses.refresh(&key).await.unwrap_err();
            assert_eq!(err.kind, PrFetchErrorKind::Timeout, "{err:?}");
            assert!(began.elapsed() < Duration::from_secs(5), "took {:?}", began.elapsed());

            let entry = statuses.get(&key).unwrap();
            assert_eq!(entry.status, Some(good), "a timeout keeps the last good status");
            assert_eq!(entry.error.map(|e| e.kind), Some(PrFetchErrorKind::Timeout));

            // Whether the group kill reached every process is checked only
            // where `alive` can tell a zombie from a running process.
            #[cfg(target_os = "linux")]
            {
                let read =
                    |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap().trim().parse::<i32>().unwrap();
                let (leader, grandchild) = (read("leader"), read("grandchild"));
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while (alive(leader) || alive(grandchild)) && std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(!alive(leader), "the timed-out gh is still running");
                assert!(!alive(grandchild), "a process the timed-out gh started is still running");
            }
        }
    }
}
