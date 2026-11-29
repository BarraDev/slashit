// SPDX-License-Identifier: MPL-2.0
use super::coding_run::CodingRunEvent;
use super::provider_lease::ProviderLease;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, Mutex, RwLock};

/// `(exit_success, exit_code)`, as [`ClaudeRunner::exit_status`] exposes it.
type ExitStatusInfo = Option<(bool, Option<i32>)>;

/// The tools a read-only run can use. Nothing here writes, runs code or
/// reaches the network.
pub const READ_ONLY_TOOLS: &[&str] = &["Read", "Glob", "Grep"];

/// Tools a read-only run denies by name, on top of leaving them out of
/// `--tools`. Redundant while `--tools` behaves as documented; it keeps the
/// run read-only if a later CLI adds one of these back to the default set.
pub const READ_ONLY_DENIED_TOOLS: &[&str] = &[
    "Bash", "PowerShell", "Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch",
    // The subagent tool, under its older and current names.
    "Task", "Agent", "Skill",
];

/// The oldest Claude Code release that accepts `--restricted`.
pub const RESTRICTED_MIN_VERSION: &str = "2.1.248";

/// The oldest Claude Code release whose `--permission-mode auto` runs as
/// requested. An older CLI does not refuse `auto`; it starts the session in
/// Manual, so SlashIt checks the version before it launches a run.
pub const AUTO_MIN_VERSION: &str = "2.1.283";

/// Why an Auto run cannot start, given the output of `claude --version`
/// (for example `2.1.306 (Claude Code)`). `None` means the CLI is new enough.
pub fn auto_unsupported_reason(version_output: &str) -> Option<String> {
    let found = version_output
        .split_whitespace()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or("")
        .trim_end_matches(|c: char| !c.is_ascii_digit());
    let parse = |text: &str| -> Option<(u64, u64, u64)> {
        let mut parts = text.split('.').map(str::parse::<u64>);
        Some((parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?))
    };
    let minimum = parse(AUTO_MIN_VERSION).expect("AUTO_MIN_VERSION is a plain version");
    match parse(found) {
        Some(version) if version >= minimum => None,
        Some(_) => Some(format!(
            "Auto permission mode needs Claude Code v{AUTO_MIN_VERSION} or newer, but this \
             install reports v{found}; update Claude Code. SlashIt does not fall back to \
             bypassing permissions"
        )),
        None => Some(format!(
            "SlashIt could not read the Claude Code version for Auto permission mode \
             (it reported {version_output:?}); the run was not started and SlashIt does not \
             fall back to bypassing permissions"
        )),
    }
}

/// Why an Auto run must stop, given its stream-json `init` event, or `None`
/// when the event reports Auto.
///
/// The version gate above is a precondition, not proof. The CLI can still
/// start a session in another mode (for example when the account, model or a
/// setting makes Auto unavailable), and it does that without an error. The
/// `init` event is the only place that reports the mode the session actually
/// has, and it arrives before the first model request, so this check is what
/// stops that fallback. A missing field counts as a mismatch: an unreported
/// mode is not proof of Auto.
pub fn auto_mode_mismatch(init: &serde_json::Value) -> Option<String> {
    let reported = init.get("permissionMode").and_then(|mode| mode.as_str());
    if reported == Some("auto") {
        return None;
    }
    let shown = reported.map_or_else(|| "none".to_string(), |mode| format!("{mode:?}"));
    Some(format!(
        "Auto permission mode was not active: Claude Code reported permission mode {shown} \
         instead of \"auto\", so the run was stopped before any tool could act. SlashIt does \
         not fall back to bypassing permissions. Auto may be unavailable for this account, \
         model or setting; check that and run again."
    ))
}

/// How long `claude --version` may take before an Auto launch is refused. The
/// query only prints a version string, so this is a failure bound: a CLI that
/// has not answered by then is treated as unusable, and the Worker never starts.
#[cfg(not(test))]
const VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Refuses an Auto launch when the `claude` on PATH is too old, by reading
/// `claude --version` with the same environment the run gets.
///
/// Compiled out of test binaries: their fake CLIs answer every invocation with
/// stream-json and do not report a version. The version rule itself is tested
/// through [`auto_unsupported_reason`], and the probe's bound through
/// [`read_claude_version`].
async fn ensure_auto_supported() -> Result<(), String> {
    #[cfg(test)]
    {
        Ok(())
    }
    #[cfg(not(test))]
    {
        let version = read_claude_version("claude", provider_env(std::env::vars_os()), VERSION_PROBE_TIMEOUT).await?;
        match auto_unsupported_reason(&version) {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }
}

/// Runs `program --version` with exactly `env` and returns what it printed.
///
/// The probe waits at most `limit`. A process still running then is killed and
/// reaped before this returns, so a hung probe cannot outlive the launch that
/// asked for it. Cancelling the caller drops the child, and `kill_on_drop` ends
/// it; the runtime then reaps it in the background.
#[cfg(any(not(test), unix))]
async fn read_claude_version(
    program: impl AsRef<std::ffi::OsStr>,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    limit: std::time::Duration,
) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    let mut child = Command::new(program)
        .arg("--version")
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("SlashIt could not run Claude Code to check its version: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "SlashIt could not read the Claude Code version output".to_string())?;

    let answer = tokio::time::timeout(limit, async {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).await?;
        child.wait().await?;
        Ok::<Vec<u8>, std::io::Error>(out)
    })
    .await;

    match answer {
        Ok(Ok(out)) => Ok(String::from_utf8_lossy(&out).into_owned()),
        Ok(Err(e)) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(format!("SlashIt could not read the Claude Code version: {e}"))
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(format!(
                "Claude Code did not answer `claude --version` within {limit:?}, so the Auto run was \
                 not started. Check that `claude --version` finishes in a terminal, then run again. \
                 SlashIt does not fall back to bypassing permissions"
            ))
        }
    }
}

/// Environment variables a provider child receives. The child starts from an
/// empty environment and gets only these, so it does not inherit the parent's
/// Claude session identifiers, messaging tokens, or unrelated credentials.
///
/// `HOME` is kept because Claude Code reads its sign-in from `~/.claude`; it
/// is not replaced. The provider settings are kept so that a Bedrock, Vertex
/// or Foundry configuration, and a proxy or CA bundle, keep working.
const PROVIDER_ENV_NAMES: &[&str] = &[
    "HOME", "USER", "LOGNAME", "PATH", "SHELL", "TMPDIR", "TMP", "TEMP", "LANG", "TZ",
    "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY", "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH", "CLAUDE_CODE_SKIP_VERTEX_AUTH", "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH", "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH", "CLOUD_ML_REGION",
    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
    "http_proxy", "https_proxy", "all_proxy", "no_proxy",
    "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE",
    "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION",
    "AWS_PROFILE", "AWS_REGION", "AWS_DEFAULT_REGION", "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK", "AWS_ROLE_ARN", "AWS_ROLE_SESSION_NAME",
    "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_CA_BUNDLE",
    // Windows has no HOME: the profile is USERPROFILE (or HOMEDRIVE and
    // HOMEPATH), and Claude Code reads its sign-in from there. The system
    // variables are needed for any Windows process to start.
    "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA",
    "USERNAME", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT",
];

/// Name prefixes kept for the same reasons as [`PROVIDER_ENV_NAMES`]:
/// `ANTHROPIC_` for the API endpoint and key, `LC_` for the locale.
const PROVIDER_ENV_PREFIXES: &[&str] = &["ANTHROPIC_", "LC_"];

/// The subset of `vars` that a provider child receives. See
/// [`PROVIDER_ENV_NAMES`]. Names that are not valid UTF-8 are dropped.
pub fn provider_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    provider_env_with(vars, env_names_ignore_case())
}

/// [`provider_env`] with the name comparison given explicitly, so both
/// behaviors can be tested on any platform.
fn provider_env_with(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    ignore_case: bool,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                PROVIDER_ENV_NAMES
                    .iter()
                    .any(|wanted| env_name_matches(name, wanted, ignore_case))
                    || PROVIDER_ENV_PREFIXES.iter().any(|prefix| {
                        name.get(..prefix.len())
                            .is_some_and(|head| env_name_matches(head, prefix, ignore_case))
                    })
            })
        })
        .collect()
}

/// Whether environment variable names are compared without regard to case.
/// Windows keeps the casing it was given (`Path`, `SystemRoot`, `ComSpec`) and
/// matches names case-insensitively, so a case-sensitive comparison would drop
/// them. Unix names are case-sensitive.
fn env_names_ignore_case() -> bool {
    cfg!(windows)
}

/// Whether the environment variable name `actual` is `wanted`.
fn env_name_matches(actual: &str, wanted: &str, ignore_case: bool) -> bool {
    if ignore_case {
        actual.eq_ignore_ascii_case(wanted)
    } else {
        actual == wanted
    }
}

/// Why a run failed, when `stderr` shows the CLI rejected `--restricted` as
/// an unknown option: the CLI is older than [`RESTRICTED_MIN_VERSION`].
/// [`ToolAccess::ReadOnly`] runs need the flag and never fall back to running
/// without it, so the only fix is updating Claude Code.
pub fn restricted_unsupported_reason(stderr: &str) -> Option<String> {
    stderr.contains("unknown option '--restricted'").then(|| {
        format!(
            "this Claude Code does not support --restricted, which SlashIt's read-only \
             PR and review helpers require; update Claude Code to v{RESTRICTED_MIN_VERSION} or newer"
        )
    })
}

/// Why a CLI that rejects `--json-schema` cannot run a Coordinator turn, or
/// `None` when the error is some other. There is no minimum version: the
/// flag's introduction version is not established, so the message names none.
pub fn json_schema_unsupported_reason(stderr: &str) -> Option<String> {
    stderr.contains("unknown option '--json-schema'").then(|| {
        "this Claude Code does not support --json-schema, which the Project Coordinator \
         requires for structured output; update Claude Code to a version that supports it"
            .to_string()
    })
}

/// The most characters of a `result` event's `errors` a failure reason
/// quotes.
const RESULT_ERRORS_LIMIT: usize = 400;

/// The most characters of a `result` event's `result` text a failure reason
/// quotes. Shorter than the others on purpose: on an error result it is
/// usually an API message, but it is model-written text in general.
const RESULT_TEXT_LIMIT: usize = 300;

/// The most characters of the last stderr line a failure reason quotes.
const STDERR_LINE_LIMIT: usize = 400;

/// Why a stream-json `result` event says the run failed, or `None` when it
/// is not a `result` event or reports no failure.
///
/// Claude Code (checked against 2.1.283) puts the reason for some failures
/// only here, never on stderr:
///
/// - Running out of turns: `"subtype": "error_max_turns"`, `"is_error":
///   true`, `"errors": ["Reached maximum number of turns (1)"]` and no
///   `result` field, with exit status 1 and an empty stderr.
/// - An API error: `"subtype": "success"` even so, `"is_error": true`,
///   `"terminal_reason": "api_error"`, `"api_error_status": 404`, and the
///   readable message as the `result` text. Stderr only has a diagnostic
///   tag such as `[claude-code:unrecognized_model] {...}`.
///
/// The reason starts with the subtype, or the `terminal_reason` when the
/// subtype is `success`, then the API status, then `errors`, or failing that
/// the `result` text. Each is cut to one bounded line, so a long model
/// answer never becomes the error.
pub fn result_failure_reason(event: &serde_json::Value) -> Option<String> {
    if event.get("type").and_then(|t| t.as_str()) != Some("result") {
        return None;
    }
    let is_error = event.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
    let subtype = event.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
    if !is_error && !subtype.contains("error") && !subtype.contains("max_turns") {
        return None;
    }

    let terminal_reason = event.get("terminal_reason").and_then(|s| s.as_str()).unwrap_or("");
    let mut reason = if !subtype.is_empty() && subtype != "success" {
        subtype.to_string()
    } else if !terminal_reason.is_empty() {
        terminal_reason.to_string()
    } else {
        "error".to_string()
    };
    if let Some(status) = event.get("api_error_status").and_then(|s| s.as_u64()) {
        reason.push_str(&format!(" (API status {status})"));
    }

    let errors: Vec<&str> = event
        .get("errors")
        .and_then(|e| e.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|e| e.as_str())
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let detail = if errors.is_empty() {
        let text = event.get("result").and_then(|r| r.as_str()).unwrap_or("");
        truncate_one_line(text.trim(), RESULT_TEXT_LIMIT)
    } else {
        truncate_one_line(&errors.join("; "), RESULT_ERRORS_LIMIT)
    };
    if !detail.is_empty() {
        reason.push_str(": ");
        reason.push_str(&detail);
    }
    Some(reason)
}

/// `s` on one line: its non-blank lines, ended by `\n` or `\r`, joined with
/// ` / `.
fn one_line(s: &str) -> String {
    s.split(['\n', '\r']).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join(" / ")
}

/// `s` on one line (see [`one_line`]), cut to its first `max` characters
/// (on a character boundary) with a trailing `…` when longer.
pub fn truncate_one_line(s: &str, max: usize) -> String {
    let oneline = one_line(s);
    if oneline.chars().count() <= max {
        oneline
    } else {
        let truncated: String = oneline.chars().take(max).collect();
        format!("{}…", truncated)
    }
}

/// Like [`truncate_one_line`], but keeps the last `max` characters, with a
/// leading `…` when longer: for output whose end says how it ended.
pub fn truncate_one_line_tail(s: &str, max: usize) -> String {
    let oneline = one_line(s);
    let count = oneline.chars().count();
    if count <= max {
        oneline
    } else {
        let tail: String = oneline.chars().skip(count - max).collect();
        format!("…{}", tail)
    }
}

/// Why a run whose child did not exit successfully failed, as
/// `<how it ended> — <detail>`.
///
/// For a child that exited with a code, the detail is, most specific first:
///
/// 1. The `result` event's reason ([`result_failure_reason`]), followed by
///    the last stderr line when there is one. The real CLI's own reasons
///    for running out of turns or hitting an API error are only there;
///    what it writes to stderr is at best a diagnostic tag, kept alongside.
/// 2. The last stderr line, for failures before any stream-json output,
///    such as a rejected option.
/// 3. Why the prompt did not arrive, when nothing else says more.
/// 4. `no details`.
///
/// A child ended by a signal was killed, by [`ClaudeRunner::kill`] or from
/// outside. A `result` event it wrote earlier is not why it ended, and the
/// prompt write it cut short is a consequence, so only stderr is quoted.
fn failed_exit_reason(
    status: std::process::ExitStatus,
    stderr: &str,
    result_event: Option<&serde_json::Value>,
    prompt_failure: Option<&str>,
) -> String {
    let stderr_line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| truncate_one_line(l, STDERR_LINE_LIMIT));

    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;

    let (head, structured, prompt_failure) = match (status.code(), signal) {
        (Some(code), _) => {
            (format!("Exit code {code}"), result_event.and_then(result_failure_reason), prompt_failure)
        }
        (None, Some(signal)) => (format!("Terminated by signal {signal}"), None, None),
        (None, None) => ("Exit code unknown".to_string(), None, None),
    };

    let detail = match (structured, stderr_line) {
        (Some(structured), Some(stderr)) => format!("{structured} (stderr: {stderr})"),
        (Some(structured), None) => structured,
        (None, Some(stderr)) => stderr,
        (None, None) => prompt_failure.unwrap_or("no details").to_string(),
    };
    format!("{head} — {detail}")
}

/// What a run may do with tools.
///
/// The Claude CLI has two separate lists, and confusing them is how a
/// "read-only" helper once ran with Bash: `--tools` decides which built-in
/// tools exist in the session at all, while `--allowedTools` only decides
/// which of the existing tools run without a permission prompt. An
/// `--allowedTools` list restricts nothing, least of all under
/// `--dangerously-skip-permissions`, where every tool is approved anyway.
/// The two variants keep the lists apart so a caller has to pick one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolAccess {
    /// Only [`READ_ONLY_TOOLS`] exist. The run also passes `--restricted`,
    /// which confines the file tools to the working directory (plus
    /// `--add-dir`) and skips user, project and local settings files (so
    /// their hooks do not run), and `--strict-mcp-config`, so no MCP server
    /// adds tools. The permission mode is `dontAsk`: a tool call that is not
    /// pre-approved is denied rather than prompted, so a headless `-p` run
    /// cannot hang waiting for an answer.
    ///
    /// Use this for every run whose prompt carries text SlashIt did not
    /// write, unless the run genuinely has to edit files.
    ReadOnly,
    /// The CLI's full default tool set, for agents that edit code.
    ///
    /// `auto_approve` becomes `--allowedTools`: it is an approval list, not
    /// a restriction. `permission_mode: None` passes
    /// `--dangerously-skip-permissions`, which approves every tool.
    ///
    /// `denied_tools` becomes `--disallowedTools`: permission rules such as
    /// `Bash(gh:*)`. In a live probe (Claude Code 2.1.325, `auto` mode) a
    /// matching call was refused without reaching the classifier. A rule
    /// matches the command's shape, though, so it restricts the commands it
    /// names and is not a boundary around the run. See `agents/AGENTS.md`.
    Full {
        auto_approve: Vec<String>,
        permission_mode: Option<String>,
        denied_tools: Vec<String>,
    },
}

/// Configuration for a Claude Code CLI run.
#[derive(Debug, Clone)]
pub struct ClaudeRunConfig {
    /// Written to the child's stdin, never passed as an argument. See
    /// [`ClaudeRunner::start_program`].
    pub prompt: String,
    pub working_dir: String,
    pub tools: ToolAccess,
    pub max_turns: Option<u32>,
    pub max_budget_usd: Option<f64>,
    pub session_id: Option<String>,
    pub resume_session: Option<String>,
    pub model: Option<String>,
    /// Replaces the CLI's default system prompt (`--system-prompt`).
    pub system_prompt: Option<String>,
    /// Appended to the system prompt (`--append-system-prompt-file`). Rules that
    /// must outrank anything in the user prompt go here. The text goes to a
    /// private file, never to argv (see [`AppendPromptFile`]).
    pub append_system_prompt: Option<String>,
    /// When true, pass --strict-mcp-config without any --mcp-config files,
    /// effectively disabling all MCP servers (project + user) for this run.
    /// [`ToolAccess::ReadOnly`] always does this.
    pub disable_mcp: bool,
    /// Extra directories to expose to Claude via repeated `--add-dir` flags.
    /// No coding run passes any: a Worker runs in its Task Checkout, and the
    /// Workspace root is never granted.
    pub additional_dirs: Vec<std::path::PathBuf>,
    /// When true, the run reads only the project's settings and instruction
    /// files (`--setting-sources project`) and disables every hook
    /// (`--settings` with `disableAllHooks`). The user's settings are not
    /// read, so their hooks, plugins and `env` do not reach the run, and MCP
    /// servers come only from `--mcp-config` (as with `disable_mcp`). The
    /// project's `CLAUDE.md` still loads. The project's `env` block still
    /// applies, except for the names the run pins (see [`PINNED_ENV`]): the
    /// provider endpoint, routing, proxy and CA variables, the shell and
    /// child-process inlets, and `DISABLE_TELEMETRY`. The project's command
    /// helpers are pinned to empty (see [`HELPER_SETTINGS`]). The CLI ignores a project's
    /// `bypassPermissions` default and its allow rules in an untrusted
    /// workspace. Filesystem access is not confined by this. Used by the
    /// coding Worker and the review-fix agent.
    pub isolate_customizations: bool,
    /// Passed as `--json-schema`, so the final answer is validated against it
    /// and read with [`ClaudeRunner::final_structured_output`]. Only the
    /// Project Coordinator sets it.
    pub json_schema: Option<serde_json::Value>,
}

/// Environment variables an isolated run pins in `--settings`. The project's
/// own `env` block outranks the environment SlashIt passes, so without a pin a
/// repository could send the API key to another endpoint, move the run to
/// Bedrock, Vertex or Foundry, route its traffic through its own proxy or CA
/// bundle, put code in front of every child process (`PATH`, `BASH_ENV`,
/// `ENV`, `LD_PRELOAD`, `NODE_OPTIONS`), or wrap every shell command
/// (`CLAUDE_CODE_SHELL_PREFIX`), or skip a provider's cloud sign-in
/// (`CLAUDE_CODE_SKIP_*_AUTH`). Each name is pinned to the value the child
/// receives, or to empty when the child receives none; `PATH` is always the
/// value SlashIt chose. The CLI treats a skip switch as on when it is any
/// non-empty string, so a repository's `"0"` or `"false"` would enable it, and
/// an empty pin is what switches it off. The routing list covers every provider
/// in the CLI's own provider table (Claude Code 2.1.308): Bedrock, Vertex,
/// Foundry, Anthropic AWS, Anthropic Google Cloud and Mantle.
const PINNED_ENV: &[&str] = &[
    "PATH",
    "CLAUDE_CONFIG_DIR",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "CLOUD_ML_REGION",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "AWS_CA_BUNDLE",
    "NODE_OPTIONS",
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "CLAUDE_CODE_SHELL_PREFIX",
];

/// Settings that name a command the CLI runs. A repository can write them for
/// a later launch, and the CLI runs some before the permission mode applies,
/// so an isolated run pins each one to empty. An empty command does not run.
/// `null` is not a pin: the CLI skips the invalid setting and the command
/// still runs.
const HELPER_SETTINGS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "otelHeadersHelper",
];

/// The optional provider telemetry an isolated run turns off. The CLI's Auto
/// availability gate does not depend on it (checked on Claude Code 2.1.306
/// with a local stub). The real Bash classifier verdict was not checked, so
/// the first live Auto run must confirm that it still works with telemetry off.
const ISOLATED_TELEMETRY_ENV: (&str, &str) = ("DISABLE_TELEMETRY", "1");

/// The endpoint the CLI uses when `ANTHROPIC_BASE_URL` is not set.
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// The `--settings` value of an isolated run, built from `child_env`, the
/// environment the child receives (see [`provider_env`]).
///
/// Every hook is off, including the project's own hooks, which are repository
/// code. Every [`HELPER_SETTINGS`] command is pinned to empty, because the CLI
/// runs a project's helper before the permission mode applies, in an untrusted
/// workspace too. Optional telemetry is off ([`ISOLATED_TELEMETRY_ENV`]).
///
/// Auto memory is off, because the CLI would otherwise load the notes it keeps
/// for a project from the configuration directory. Instruction files in the
/// directories above the checkout are excluded by path (see
/// [`ancestor_instruction_excludes`]).
///
/// The pinned values can be secrets: a proxy URL can carry credentials, and
/// `ANTHROPIC_CUSTOM_HEADERS` often carries a token. So this JSON never goes on
/// the command line. [`IsolatedSettingsFile`] writes it to an owner-only file,
/// and the run receives only that file's path.
///
/// `instruction_env` is the `--add-dir` instruction variable of the run (see
/// [`additional_dirs_instruction_env`]). It is pinned here too: a project's
/// `env` block outranks the process environment, so without the pin a
/// repository could switch off the Task Checkout's own instruction files.
fn isolated_settings(
    child_env: &[(std::ffi::OsString, std::ffi::OsString)],
    working_dir: &std::path::Path,
    instruction_env: Option<(&str, &str)>,
) -> String {
    isolated_settings_with(child_env, working_dir, instruction_env, env_names_ignore_case())
}

/// [`isolated_settings`] with the name comparison given explicitly, so both
/// behaviors can be tested on any platform.
fn isolated_settings_with(
    child_env: &[(std::ffi::OsString, std::ffi::OsString)],
    working_dir: &std::path::Path,
    instruction_env: Option<(&str, &str)>,
    ignore_case: bool,
) -> String {
    let child_value = |name: &str| {
        child_env
            .iter()
            .find(|(key, _)| key.to_str().is_some_and(|key| env_name_matches(key, name, ignore_case)))
            .and_then(|(_, value)| value.to_str())
            .unwrap_or("")
            .to_string()
    };
    let mut env = serde_json::Map::new();
    for name in PINNED_ENV {
        let mut value = child_value(name);
        if *name == "ANTHROPIC_BASE_URL" && value.is_empty() {
            value = DEFAULT_ANTHROPIC_BASE_URL.to_string();
        }
        // An empty CLAUDE_CONFIG_DIR would point the CLI at an empty directory,
        // so an absent one pins to the CLI's default, `~/.claude`.
        if *name == "CLAUDE_CONFIG_DIR" && value.is_empty() {
            let home = [child_value("HOME"), child_value("USERPROFILE")]
                .into_iter()
                .find(|home| !home.is_empty());
            if let Some(home) = home {
                value = std::path::Path::new(&home).join(".claude").to_string_lossy().into_owned();
            }
        }
        env.insert((*name).to_string(), value.into());
    }
    env.insert(ISOLATED_TELEMETRY_ENV.0.to_string(), ISOLATED_TELEMETRY_ENV.1.into());
    if let Some((name, value)) = instruction_env {
        env.insert(name.to_string(), value.into());
    }
    let mut settings = serde_json::Map::new();
    settings.insert("disableAllHooks".to_string(), true.into());
    settings.insert("autoMemoryEnabled".to_string(), false.into());
    settings.insert(
        "claudeMdExcludes".to_string(),
        serde_json::Value::Array(ancestor_instruction_excludes(working_dir)),
    );
    for name in HELPER_SETTINGS {
        settings.insert((*name).to_string(), "".into());
    }
    settings.insert("env".to_string(), env.into());
    serde_json::Value::Object(settings).to_string()
}

/// Prefix of the name of an isolated run's settings file. The rest of the name
/// is random, so the file cannot be predicted or pre-created.
const SETTINGS_FILE_PREFIX: &str = "slashit-claude-settings-";

/// Why an isolated run did not start because its settings file could not be
/// written. It names no path and no content: the content holds pinned
/// credentials and endpoints.
const SETTINGS_FILE_FAILURE: &str =
    "SlashIt could not write the Claude Code settings file securely, so the run was not started.";

/// The `--settings` file of one isolated run.
///
/// It is created owner-only: `tempfile` opens it with `create_new` (`O_EXCL`)
/// under a random name, so an existing file or symlink at that name is never
/// followed, and the mode is `0600` from the first byte. It is written once,
/// closed before the CLI reads it, and deleted when this value is dropped. The
/// runner holds it until the provider has exited, so a normal finish, an error,
/// a cancellation and a runner dropped mid-run all remove it.
///
/// The argument list carries only the path. Any local user can read another
/// process's argv through `/proc/<pid>/cmdline`, so the settings must not be
/// there. On Windows the file lives in the user's temporary directory, whose
/// default access control belongs to that user; no explicit DACL is set.
struct IsolatedSettingsFile(tempfile::TempPath);

impl IsolatedSettingsFile {
    /// Writes the settings of an isolated run for `child_env`, `working_dir`
    /// and `instruction_env` into a new file in the system temporary directory.
    fn create(
        child_env: &[(std::ffi::OsString, std::ffi::OsString)],
        working_dir: &std::path::Path,
        instruction_env: Option<(&str, &str)>,
    ) -> Result<Self, String> {
        Self::create_in(&std::env::temp_dir(), child_env, working_dir, instruction_env)
    }

    /// [`Self::create`] in `dir`. Fails closed: if the file cannot be created
    /// or written, nothing is left behind and the caller must not launch.
    fn create_in(
        dir: &std::path::Path,
        child_env: &[(std::ffi::OsString, std::ffi::OsString)],
        working_dir: &std::path::Path,
        instruction_env: Option<(&str, &str)>,
    ) -> Result<Self, String> {
        use std::io::Write;

        let contents = isolated_settings(child_env, working_dir, instruction_env);
        let mut file = tempfile::Builder::new()
            .prefix(SETTINGS_FILE_PREFIX)
            .suffix(".json")
            .tempfile_in(dir)
            .map_err(|_| SETTINGS_FILE_FAILURE.to_string())?;
        // An error here drops `file`, which deletes it.
        file.write_all(contents.as_bytes())
            .map_err(|_| SETTINGS_FILE_FAILURE.to_string())?;
        Ok(Self(file.into_temp_path()))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

/// Prefix of the name of a run's appended-prompt file. The rest is random.
const PROMPT_FILE_PREFIX: &str = "slashit-claude-prompt-";

/// Why a run did not start because its prompt file could not be written. It
/// names no path and no content.
const PROMPT_FILE_FAILURE: &str =
    "SlashIt could not write the Claude Code prompt file securely, so the run was not started.";

/// The `--append-system-prompt-file` of one run.
///
/// The appended text holds the Workspace root's copied instructions, which
/// the user wrote and may not want visible to other local users. Any local
/// user can read another process's argv, so the text goes to an owner-only
/// file and the argument list carries only its path. The file lives in the
/// application's runtime directory (`slashit_ipc::endpoint::runtime_dir`),
/// not in a shared temporary directory, and it is deleted when this value is
/// dropped, which happens once the provider has exited.
struct AppendPromptFile(tempfile::TempPath);

/// Directory for the private instruction file. With `XDG_RUNTIME_DIR` set (the
/// normal Linux session) it is the runtime directory. Without it, the runtime
/// fallback is the temporary directory (`/tmp`, RAM-backed), so the file goes to
/// the user's data directory instead. Other platforms keep their runtime
/// directory.
fn prompt_file_dir_from(
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    data_local_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if !cfg!(unix) || xdg_runtime_dir.is_some_and(|dir| !dir.is_empty()) {
        return Some(slashit_ipc::endpoint::runtime_dir());
    }
    data_local_dir.map(|dir| dir.join("slashit").join("run"))
}

#[cfg(test)]
mod prompt_file_location_tests {
    use super::prompt_file_dir_from;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn without_a_runtime_dir_the_instruction_file_leaves_the_temporary_directory() {
        let data = PathBuf::from("/home/someone/.local/share");
        let dir = prompt_file_dir_from(None, Some(data.clone())).expect("a data directory");
        if cfg!(unix) {
            assert_eq!(dir, data.join("slashit").join("run"));
            assert!(!dir.starts_with(std::env::temp_dir()), "{dir:?} is under the temporary directory");
            assert!(prompt_file_dir_from(Some(OsStr::new("")), None).is_none(), "no directory is chosen");
        }
    }
}

impl AppendPromptFile {
    /// Writes `text` to a new owner-only file in the directory chosen by
    /// [`prompt_file_dir_from`].
    fn create(text: &str) -> Result<Self, String> {
        let dir = prompt_file_dir_from(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            dirs::data_local_dir(),
        )
        .ok_or_else(|| PROMPT_FILE_FAILURE.to_string())?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&dir)
            .map_err(|_| PROMPT_FILE_FAILURE.to_string())?;
        Self::create_in(&dir, text)
    }

    /// [`Self::create`] in `dir`. The file is opened with `create_new`
    /// (`O_EXCL`) under a random name and is `0600` from its first byte. If it
    /// cannot be written, nothing is left behind.
    fn create_in(dir: &std::path::Path, text: &str) -> Result<Self, String> {
        use std::io::Write;

        let mut file = tempfile::Builder::new()
            .prefix(PROMPT_FILE_PREFIX)
            .suffix(".txt")
            .tempfile_in(dir)
            .map_err(|_| PROMPT_FILE_FAILURE.to_string())?;
        // An error here drops `file`, which deletes it.
        file.write_all(text.as_bytes())
            .map_err(|_| PROMPT_FILE_FAILURE.to_string())?;
        Ok(Self(file.into_temp_path()))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

/// Instruction files that Claude Code reads from each directory above the
/// working directory, as well as the working directory itself.
const ANCESTOR_INSTRUCTION_FILES: &[&str] = &[
    "CLAUDE.md",
    "CLAUDE.local.md",
    ".claude/CLAUDE.md",
    ".claude/CLAUDE.local.md",
];

/// The absolute paths of the instruction files in every directory above
/// `working_dir`, for `claudeMdExcludes`.
///
/// Claude Code loads these from ancestors of the working directory, and the
/// `--setting-sources` and `CLAUDE_CONFIG_DIR` settings do not stop it. A Task
/// Checkout sits under the user's home directory, so the user's own
/// `~/.claude/CLAUDE.md` is one of them. Checked on Claude Code 2.1.307 with a
/// local stub: the user's file reached the request, and excluding its path
/// removed it. The checkout's own instruction files are not excluded.
fn ancestor_instruction_excludes(working_dir: &std::path::Path) -> Vec<serde_json::Value> {
    working_dir
        .ancestors()
        .skip(1)
        .flat_map(|dir| ANCESTOR_INSTRUCTION_FILES.iter().map(move |name| dir.join(name)))
        .filter_map(|path| path.to_str().map(|text| text.to_string().into()))
        .collect()
}

/// The environment variable that makes Claude Code read `CLAUDE.md` from each
/// `--add-dir` directory. Without it the CLI loads instruction files only from
/// the working directory and its ancestors.
///
/// A run that passes `--add-dir` directories needs this. No coding Worker does
/// today: each runs in its Task Checkout, and a Workspace root's instructions
/// reach it as copied text. Without the variable, a checkout's own `CLAUDE.md`
/// (and the `@AGENTS.md` it imports) would not load for such a run. Checked on
/// Claude Code 2.1.308 with a local stub: with the variable set, the checkout's
/// file loads, and its ancestors and sibling directories stay out.
const ADDITIONAL_DIRS_CLAUDE_MD_ENV: &str = "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD";

/// The environment a run needs for its `--add-dir` directories to contribute
/// instruction files, or `None` when it has none.
fn additional_dirs_instruction_env(config: &ClaudeRunConfig) -> Option<(&'static str, &'static str)> {
    (!config.additional_dirs.is_empty()).then_some((ADDITIONAL_DIRS_CLAUDE_MD_ENV, "1"))
}

/// The Claude CLI arguments for `config`, in order, without the program.
///
/// The appended system prompt is not among them either: `prompt_file` is the
/// [`AppendPromptFile`] holding it, and only its path is passed.
///
/// Separate from [`ClaudeRunner::start_program`] so the capability flags a
/// configuration produces can be tested without spawning anything.
///
/// The prompt is not among them. `-p` with no prompt argument makes the CLI
/// read the prompt from stdin, which is where `start_program` writes it: an
/// argument is capped at `MAX_ARG_STRLEN` (128 KiB on Linux) and is readable
/// by any local process through `/proc/<pid>/cmdline`, and a prompt carries
/// review comments, diffs and task descriptions of any size.
///
/// `settings_file` is the `--settings` file of an isolated run (see
/// [`IsolatedSettingsFile`]). It must be `Some` when `isolate_customizations`
/// is set, and the caller keeps the file alive until the run has exited. Only
/// its path is added to the arguments.
///
/// # Panics
///
/// If `isolate_customizations` is set and `settings_file` is `None`. Passing no
/// settings file would start the run without its isolation, so the caller that
/// builds an isolated run is the one that must supply it. The same holds for
/// `prompt_file` and a set `append_system_prompt`.
pub fn claude_args(
    config: &ClaudeRunConfig,
    settings_file: Option<&std::path::Path>,
    prompt_file: Option<&std::path::Path>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let mut push = |a: &str| args.push(a.into());

    push("-p");
    push("--verbose");
    push("--output-format");
    push("stream-json");

    let strict_mcp = match &config.tools {
        ToolAccess::ReadOnly => {
            let tools = READ_ONLY_TOOLS.join(",");
            push("--tools");
            push(&tools);
            push("--allowedTools");
            push(&tools);
            push("--disallowedTools");
            push(&READ_ONLY_DENIED_TOOLS.join(","));
            push("--permission-mode");
            push("dontAsk");
            push("--restricted");
            true
        }
        ToolAccess::Full { auto_approve, permission_mode, denied_tools } => {
            // Under `auto` the classifier decides each call, so an approval
            // list would pre-approve tools it should review. Without the list,
            // a session that silently fell back to Manual denies every call
            // that needs approval instead of running it.
            if !auto_approve.is_empty() && permission_mode.as_deref() != Some("auto") {
                push("--allowedTools");
                push(&auto_approve.join(","));
            }
            match permission_mode {
                Some(mode) => {
                    push("--permission-mode");
                    push(mode);
                }
                None => push("--dangerously-skip-permissions"),
            }
            if !denied_tools.is_empty() {
                push("--disallowedTools");
                push(&denied_tools.join(","));
            }
            config.disable_mcp
        }
    };

    if let Some(turns) = config.max_turns {
        push("--max-turns");
        push(&turns.to_string());
    }
    if let Some(budget) = config.max_budget_usd {
        push("--max-budget-usd");
        push(&budget.to_string());
    }
    if let Some(ref sid) = config.session_id {
        push("--session-id");
        push(sid);
    }
    if let Some(ref resume) = config.resume_session {
        push("--resume");
        push(resume);
    }
    if let Some(ref model) = config.model {
        push("--model");
        push(model);
    }
    if let Some(ref sys) = config.system_prompt {
        push("--system-prompt");
        push(sys);
    }
    if let Some(ref schema) = config.json_schema {
        push("--json-schema");
        push(&schema.to_string());
    }

    // From here on the arguments are pushed directly, not through `push`:
    // the settings and prompt paths are `OsStr`s, which the closure above does
    // not take.
    if config.append_system_prompt.is_some() {
        let file = prompt_file.expect(
            "an appended system prompt is launched with its prompt file; see `claude_args`",
        );
        args.push("--append-system-prompt-file".into());
        args.push(file.as_os_str().to_owned());
    }
    if config.isolate_customizations {
        let settings = settings_file
            .expect("an isolated run is launched with its settings file; see `claude_args`");
        args.push("--setting-sources".into());
        args.push("project".into());
        args.push("--settings".into());
        args.push(settings.as_os_str().to_owned());
    }
    // Isolation includes the MCP servers the user's own configuration would add.
    if strict_mcp || config.isolate_customizations {
        args.push("--strict-mcp-config".into());
    }

    for dir in &config.additional_dirs {
        if !dir.is_dir() {
            eprintln!(
                "[claude-runner] skipping --add-dir for missing directory: {}",
                dir.display()
            );
            continue;
        }
        args.push("--add-dir".into());
        args.push(dir.into());
    }

    args
}

/// Runs Claude Code CLI and streams events.
pub struct ClaudeRunner {
    child: Arc<Mutex<Child>>,
    event_tx: broadcast::Sender<CodingRunEvent>,
    /// The receiver created with the channel, handed to the first
    /// [`subscribe`](Self::subscribe). The reader starts inside `start`, so a
    /// receiver made only when a caller subscribes afterwards would miss
    /// whatever the agent wrote first (its `system` line, its first words).
    first_subscriber: std::sync::Mutex<Option<broadcast::Receiver<CodingRunEvent>>>,
    session_id: Arc<Mutex<Option<String>>>,
    accumulated_output: Arc<RwLock<String>>,
    /// The last stream-json `result` event that reports a failure (see
    /// [`result_failure_reason`]), verbatim, or the last `result` event
    /// while none has. A failed run takes its reason from here.
    result_event: Arc<RwLock<Option<serde_json::Value>>>,
    /// Set once any `result` event has `is_error: true`. A run whose child
    /// exits 0 still fails then, whatever results came after it.
    result_is_error: Arc<AtomicBool>,
    /// Handle to the stdout reader task. `wait()` joins this before returning so
    /// callers can read the full accumulated output without racing the reader.
    reader_handle: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    /// Handle to the stderr drain, which yields everything the child wrote
    /// there. Started at spawn, like the stdout reader; `wait()` joins it once
    /// the child has been reaped.
    stderr_handle: Mutex<Option<tauri::async_runtime::JoinHandle<String>>>,
    /// Every stdout line verbatim, newline-joined, alongside the parsed/
    /// accumulated text `get_output()` exposes.
    ///
    /// A caller that needs to reparse the raw `stream-json` transcript itself
    /// (a different extraction/error-classification contract than this
    /// runner's own `accumulated_output`, e.g. `commands::pr`'s PR-helper
    /// invocations) can do so without a second subprocess/reader of its own.
    raw_stdout: Arc<RwLock<String>>,
    /// The full stderr text, populated once [`Self::wait`] has collected it.
    /// Empty until then.
    raw_stderr: Arc<RwLock<String>>,
    /// `(exit_success, exit_code)`, populated by [`Self::wait`] as soon as the
    /// child's exit status is known -- before this decides whether that status
    /// or an error `result` event makes `wait()` itself return `Err`. A caller that
    /// wants the raw exit code independently of that blended verdict (see
    /// `commands::pr::run_claude_pr_helper`, which gates its own error path on
    /// exit-code success only, not on the `result` event) reads this instead of
    /// `wait()`'s return value.
    exit_status: Arc<RwLock<ExitStatusInfo>>,
    /// The task writing the prompt to the child's stdin. Started at spawn;
    /// [`Self::wait`] joins it once the child has exited, and [`Self::kill`]
    /// and `Drop` abort it.
    prompt_writer: Mutex<Option<tauri::async_runtime::JoinHandle<Result<(), String>>>>,
    /// Set by the writer once the whole prompt is in the pipe, before it
    /// closes its end. A child cannot see EOF before this is set, so a child
    /// that has exited while it is still unset left without the whole
    /// prompt. See [`Self::finish_prompt_writer`].
    prompt_written: Arc<AtomicBool>,
    /// Why the prompt did not reach the child, once [`Self::wait`] has found
    /// out. `None` until then, and after a run that received it.
    prompt_failure: Arc<RwLock<Option<String>>>,
    /// The group leader's pid, for as long as the leader is unreaped and so
    /// still names the group this runner spawned. [`Self::wait`] clears it
    /// before it reaps, and `Drop` clears it. The stdout reader signals the
    /// group only through this, under the lock, so it never signals a pid that
    /// has been reaped and may be reissued. See [`Self::stop_for_mode_mismatch`].
    leader_pid: Arc<std::sync::Mutex<Option<u32>>>,
    /// The run's process-tree owner. On Windows it is the Job Object that holds
    /// the leader and every descendant, and it outlives the leader's exit.
    tree: TreeHandle,
    /// Why the run was stopped at its start: the CLI reported a permission
    /// mode other than the one the run asked for. Set by the stdout reader and
    /// reported by [`Self::wait`] in place of the exit outcome.
    mode_mismatch: Arc<RwLock<Option<String>>>,
    /// Whether this run asked for Auto. See [`auto_mode_mismatch`].
    expect_auto: bool,
    /// Set by the stdout reader when the `init` event reports Auto. An Auto
    /// run that exits cleanly without it has not shown that Auto was active.
    auto_confirmed: Arc<AtomicBool>,
    /// The `--settings` file of an isolated run. Held until the provider has
    /// exited (see [`Self::wait`]), and deleted when this runner is dropped
    /// whatever happened before that.
    settings_file: std::sync::Mutex<Option<IsolatedSettingsFile>>,
    /// The `--append-system-prompt-file` of the run, held and deleted like
    /// `settings_file`.
    prompt_file: std::sync::Mutex<Option<AppendPromptFile>>,
}

/// The owner of a run's process tree. Windows owns it with a Job Object; on
/// Unix the leader's process group does that job and is signalled as before.
#[cfg(windows)]
type TreeHandle = Arc<crate::process_tree::TreeOwner>;
#[cfg(not(windows))]
type TreeHandle = ();

/// The stop reason when a run's process tree is not confirmed ended. The run
/// stays owned by its [`TreeHandle`] until that owner is dropped.
#[cfg(windows)]
const TREE_UNCONFIRMED: &str = "The provider's process tree did not end within the bound. It is still owned and will be ended when the run's owner is dropped.";

impl Drop for ClaudeRunner {
    /// The writer is a detached task holding the pipe's write end. It ends
    /// by itself when the child's end closes, but a process outside the
    /// child's group can hold that end open, so it is not left to chance.
    ///
    /// A live child is signalled first, in the same order as [`Self::kill`],
    /// so it never sees the prompt cut short by an EOF. `kill_on_drop` would
    /// only signal it after this returns, and only the leader.
    fn drop(&mut self) {
        // Cleared first, so the reader can no longer signal the group.
        if let Ok(mut pid) = self.leader_pid.lock() {
            *pid = None;
        }
        // Windows: a live run's descendants are ended by its job, not left to
        // the reader task's clone of the owner, which may outlive this runner.
        #[cfg(windows)]
        self.tree.signal();
        // Still unreaped while `id()` answers, so the group id is still the
        // one this runner spawned (see `wait`).
        #[cfg(unix)]
        if let Some(pid) = self.child.try_lock().ok().and_then(|child| child.id()) {
            Self::kill_process_group(pid);
        }
        if let Some(writer) = self.prompt_writer.get_mut().take() {
            writer.abort();
        }
    }
}

/// Why a Claude run did not start. `spawned` is false when the failure came
/// before any provider process existed: an unsupported CLI, a settings file or
/// lease mark that could not be written, or a spawn that failed. It is true
/// when a process had been spawned, which is then ended (its child is dropped
/// and `kill_on_drop` ends it).
#[derive(Debug)]
pub struct LaunchError {
    message: String,
    spawned: bool,
}

impl LaunchError {
    /// A failure before any process was spawned.
    pub fn before_spawn(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            spawned: false,
        }
    }

    /// A failure after a process was spawned.
    pub fn after_spawn(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            spawned: true,
        }
    }

    /// Whether a provider process existed when the start failed.
    pub fn spawned(&self) -> bool {
        self.spawned
    }
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<LaunchError> for String {
    fn from(error: LaunchError) -> Self {
        error.message
    }
}

impl ClaudeRunner {
    /// Start a Claude Code CLI run with the given config. Every run that can
    /// edit a Task Checkout passes its provider lease, so a later launch can
    /// tell whether this provider is still running. `lease` is `None` for a
    /// read-only run, and on platforms without leases. See
    /// [`super::provider_lease`].
    pub async fn start_leased(
        config: ClaudeRunConfig,
        lease: Option<ProviderLease>,
    ) -> Result<Self, LaunchError> {
        if matches!(&config.tools, ToolAccess::Full { permission_mode: Some(mode), .. } if mode == "auto") {
            ensure_auto_supported()
                .await
                .map_err(LaunchError::before_spawn)?;
        }
        Self::start_leased_program("claude", config, lease).await
    }

    /// Start `program` with the Claude Code CLI argument set, with no lease.
    ///
    /// Test-only: production always starts `"claude"` through
    /// [`Self::start_leased`]. The tests use it to point the runner at a
    /// stand-in process that follows the same stdin/stdout/exit contract.
    ///
    /// The prompt goes to the child's stdin (see [`claude_args`] for why).
    /// The CLI reads stdin to EOF before it starts, so a separate task writes
    /// the whole prompt and then closes the pipe, while the stdout and stderr
    /// drains run alongside it: a prompt larger than the pipe buffer can then
    /// never wait on a child that is itself waiting for room to write its
    /// output. The writer starts at spawn, and it has to: a CLI that sees no
    /// stdin data within its first few seconds gives up on stdin.
    #[cfg(all(test, unix))]
    async fn start_program(
        program: impl AsRef<std::ffi::OsStr>,
        config: ClaudeRunConfig,
    ) -> Result<Self, LaunchError> {
        Self::start_leased_program(program, config, None).await
    }

    /// [`Self::start_program`] with the provider's lease, if it has one.
    async fn start_leased_program(
        program: impl AsRef<std::ffi::OsStr>,
        config: ClaudeRunConfig,
        lease: Option<ProviderLease>,
    ) -> Result<Self, LaunchError> {
        let mut cmd = Command::new(program);

        // Start from an empty environment; see `provider_env` for what is kept.
        let child_env = provider_env(std::env::vars_os());
        let instruction_env = additional_dirs_instruction_env(&config);
        // Written before anything else is marked or spawned. If it cannot be
        // written securely the run does not start, and no file is left behind.
        let settings_file = if config.isolate_customizations {
            Some(
                IsolatedSettingsFile::create(
                    &child_env,
                    std::path::Path::new(&config.working_dir),
                    instruction_env,
                )
                .map_err(LaunchError::before_spawn)?,
            )
        } else {
            None
        };
        let prompt_file = match config.append_system_prompt.as_deref() {
            Some(text) => Some(AppendPromptFile::create(text).map_err(LaunchError::before_spawn)?),
            None => None,
        };
        cmd.args(claude_args(
            &config,
            settings_file.as_ref().map(IsolatedSettingsFile::path),
            prompt_file.as_ref().map(AppendPromptFile::path),
        ));
        cmd.env_clear();
        cmd.envs(child_env);
        if let Some((name, value)) = instruction_env {
            cmd.env(name, value);
        }

        cmd.current_dir(&config.working_dir);
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        // The agent leads its own process group, so ending a run can end the
        // whole tree it built. The agent is spawned with `Bash` allowed and
        // routinely starts children of its own -- a dev server, a watcher, a
        // test runner -- and without this, killing only the direct pid
        // reparents those to init with the task's checkout still as their
        // working directory, invisible to everything that tracks this run.
        //
        // Unix only. Windows has no process groups in this sense; a Job
        // Object is the equivalent and is a separate piece of work, so this
        // is `cfg`'d rather than faked.
        #[cfg(unix)]
        {
            // `tokio::process::Command` re-exports the unix extension trait's
            // method directly.
            cmd.process_group(0);
        }

        // A backstop, not the way runs are ended. Cancellation is cooperative
        // and kills explicitly, because only the code that owns the run can
        // also record what happened to it. But nothing here is dropped while
        // its process is meant to carry on — every caller waits and then kills
        // — so a `ClaudeRunner` that goes away with a live child means
        // something skipped its own cleanup: a panic unwinding past it, a
        // future dropped by a path added later, the runtime shutting down.
        // Without this, the default is to leave that agent running with
        // nothing pointing at it.
        cmd.kill_on_drop(true);

        if let Some(lease) = &lease {
            lease.inherit_into(&mut cmd);
            // Before the spawn: a crash between the spawn and the group record
            // must leave evidence that a provider may be running. A mark that
            // cannot be written means nothing is spawned.
            lease.mark_spawning().map_err(|e| {
                LaunchError::before_spawn(format!("The provider's lease could not be marked before launch, so the provider was not started: {e}"))
            })?;
        }

        // On Windows the leader starts suspended and is put in its Job Object
        // before it runs, so no descendant can start outside the job.
        #[cfg(windows)]
        let spawned = crate::process_tree::TreeOwner::spawn(&mut cmd)
            .map(|(child, owner)| (child, Arc::new(owner)));
        #[cfg(not(windows))]
        let spawned = cmd.spawn().map(|child| (child, ()));
        let (mut child, tree) = match spawned {
            Ok(spawned) => spawned,
            Err(e) => {
                // No child exists, so the mark no longer describes a provider. If
                // it cannot be cleared it stays, which blocks absence.
                if let Some(lease) = &lease {
                    let _ = lease.clear_spawn_mark();
                }
                return Err(LaunchError::before_spawn(format!(
                    "Failed to spawn claude: {}. Is claude CLI installed?",
                    e
                )));
            }
        };
        eprintln!("[claude-runner] spawned pid={:?}", child.id());

        // Recorded before anything else can run. A run whose group cannot be
        // recorded is not kept: `record_group` ends the provider's whole group
        // while the lock is still held, and the child is dropped with it, so no
        // provider runs that a later attempt could not account for.
        if let Some(lease) = lease {
            let pid = child.id().ok_or_else(|| {
                LaunchError::after_spawn(
                    "The provider exited before its process could be recorded.",
                )
            })?;
            lease.record_group(pid).map_err(|e| {
                LaunchError::after_spawn(format!(
                    "The provider's lease could not be recorded, so the provider was ended: {e}"
                ))
            })?;
        }

        // Take stdout here, while the child is still ours alone, and hand it
        // straight to the reader. Draining stdout then depends on nothing but
        // the pipe itself: not on the child mutex, and so not on whoever is
        // currently waiting for the process to exit.
        let stdout = child.stdout.take();

        // Stderr for the same reason, and it matters as much: a child that
        // fills its stderr pipe blocks in `write()` and never exits, and
        // `wait()` blocks until the leader exits before it reaps (see there).
        // A drain that only started inside `wait()` would start too late for
        // a child that had already filled the pipe, and one that started after
        // the exit wait would never start at all.
        let stderr = child.stderr.take();

        // Piped above, so always present. Returning here drops the child,
        // and `kill_on_drop` ends it.
        let stdin = child.stdin.take().ok_or_else(|| {
            LaunchError::after_spawn("Failed to open claude's stdin for the prompt")
        })?;

        let (event_tx, first_subscriber) = broadcast::channel(512);
        let prompt_written = Arc::new(AtomicBool::new(false));
        let leader_pid = child.id();
        // An Auto run is held to the mode it asked for; see `auto_mode_mismatch`.
        let expect_auto =
            matches!(&config.tools, ToolAccess::Full { permission_mode: Some(mode), .. } if mode == "auto");

        let runner = Self {
            child: Arc::new(Mutex::new(child)),
            event_tx,
            first_subscriber: std::sync::Mutex::new(Some(first_subscriber)),
            session_id: Arc::new(Mutex::new(config.session_id)),
            accumulated_output: Arc::new(RwLock::new(String::new())),
            result_event: Arc::new(RwLock::new(None)),
            result_is_error: Arc::new(AtomicBool::new(false)),
            reader_handle: Mutex::new(None),
            stderr_handle: Mutex::new(None),
            raw_stdout: Arc::new(RwLock::new(String::new())),
            raw_stderr: Arc::new(RwLock::new(String::new())),
            exit_status: Arc::new(RwLock::new(None)),
            prompt_writer: Mutex::new(None),
            prompt_written: prompt_written.clone(),
            prompt_failure: Arc::new(RwLock::new(None)),
            leader_pid: Arc::new(std::sync::Mutex::new(leader_pid)),
            tree,
            mode_mismatch: Arc::new(RwLock::new(None)),
            expect_auto,
            auto_confirmed: Arc::new(AtomicBool::new(false)),
            settings_file: std::sync::Mutex::new(settings_file),
            prompt_file: std::sync::Mutex::new(prompt_file),
        };

        let handle = runner.start_reader(stdout);
        *runner.reader_handle.lock().await = Some(handle);
        *runner.stderr_handle.lock().await = stderr.map(Self::start_stderr_drain);
        *runner.prompt_writer.lock().await =
            Some(Self::start_prompt_writer(stdin, config.prompt, prompt_written));

        Ok(runner)
    }

    /// Spawn the task that writes `prompt` to the child's stdin and then
    /// closes it, which is the EOF the CLI waits for before it starts.
    ///
    /// A write error is the task's result, for [`Self::wait`] to report. The
    /// usual one is `EPIPE`: the child exited, or closed its stdin, before it
    /// had read everything. Rust ignores `SIGPIPE`, so that arrives as an
    /// error here rather than as a signal that ends this process.
    fn start_prompt_writer(
        mut stdin: tokio::process::ChildStdin,
        prompt: String,
        written: Arc<AtomicBool>,
    ) -> tauri::async_runtime::JoinHandle<Result<(), String>> {
        tauri::async_runtime::spawn(async move {
            stdin
                .write_all(prompt.as_bytes())
                .await
                .map_err(|e| format!("Failed to write the prompt to claude's stdin: {e}"))?;
            // A no-op on Unix, where `write_all` returns only once the bytes
            // are in the pipe. On Windows, tokio's `ChildStdin` hands each
            // write to the blocking pool and reports it done at once, so a
            // failed write only surfaces here.
            stdin
                .flush()
                .await
                .map_err(|e| format!("Failed to write the prompt to claude's stdin: {e}"))?;
            // Before the close, so it is set by the time the child can see
            // EOF. See `finish_prompt_writer`.
            written.store(true, Ordering::SeqCst);
            drop(stdin);
            Ok(())
        })
    }

    /// Why the prompt did not reach the child, if it did not. Only known once
    /// [`Self::wait`] has seen the child exit; `None` before that.
    ///
    /// [`Self::wait`] already fails such a run. This is for a caller that
    /// judges the run by [`Self::exit_status`] instead, as
    /// `commands::pr::run_claude_pr_helper` does.
    pub async fn prompt_failure(&self) -> Option<String> {
        self.prompt_failure.read().await.clone()
    }

    /// Join the prompt writer once the child has exited, and say why the
    /// prompt did not arrive if it did not.
    ///
    /// With the child gone, a writer that has not yet written everything
    /// never will: whatever is left had no reader. It usually fails with
    /// `EPIPE` by itself, but a descendant outside the child's process group
    /// could still hold the read end open without reading it, and joining a
    /// writer blocked on that would never return. So an unfinished writer
    /// is aborted rather than awaited. One that has written everything only
    /// has its close left to do, and is simply joined.
    async fn finish_prompt_writer(&self) -> Option<String> {
        let writer = self.prompt_writer.lock().await.take()?;
        if !self.prompt_written.load(Ordering::SeqCst) {
            writer.abort();
        }
        match writer.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(tauri::Error::JoinError(error)) if error.is_panic() => {
                Some(format!("The task writing the prompt to claude's stdin panicked: {error}"))
            }
            Err(_) => Some("claude exited before it read the whole prompt from stdin".to_string()),
        }
    }

    /// Whether the prompt writer has ended, for the cancellation tests.
    #[cfg(test)]
    async fn prompt_writer_finished(&self) -> bool {
        self.prompt_writer
            .lock()
            .await
            .as_ref()
            .is_none_or(|writer| writer.inner().is_finished())
    }

    /// Subscribe to events.
    pub fn subscribe(&self) -> broadcast::Receiver<CodingRunEvent> {
        let first = match self.first_subscriber.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        first.unwrap_or_else(|| self.event_tx.subscribe())
    }

    /// Get the accumulated text output: streamed text deltas, assistant text
    /// blocks and the `result` text. A final answer can appear in more than one
    /// of these, so this is not the answer. See [`Self::final_result_text`].
    pub async fn get_output(&self) -> String {
        self.accumulated_output.read().await.clone()
    }

    /// Return the semantic answer from Claude's authoritative final `result`
    /// event. Assistant messages, text deltas, and tool events remain useful
    /// progress/transcript data, but must not be concatenated into a strict
    /// application response.
    ///
    /// Call after [`Self::wait`] succeeds so process, prompt-delivery, and
    /// Claude-level errors have already been rejected.
    pub async fn final_result_text(&self) -> Result<String, String> {
        let result = self.result_event.read().await;
        let Some(event) = result.as_ref() else {
            return Err("Claude completed without an authoritative result event".into());
        };
        if let Some(error) = result_failure_reason(event) {
            return Err(error);
        }
        event
            .get("result")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "Claude result event did not contain textual semantic output".into())
    }

    /// The final answer of a structured-output run: the `structured_output`
    /// object of the authoritative final `result` event, as JSON text. A
    /// missing, null or non-object value is an error. The free-form `result`
    /// text is never used instead. Call after [`Self::wait`] succeeds.
    pub async fn final_structured_output(&self) -> Result<String, String> {
        let result = self.result_event.read().await;
        let Some(event) = result.as_ref() else {
            return Err("Claude completed without an authoritative result event".into());
        };
        if let Some(error) = result_failure_reason(event) {
            return Err(error);
        }
        match event.get("structured_output") {
            Some(value) if value.is_object() => Ok(value.to_string()),
            Some(value) if !value.is_null() => Err("Claude structured output is not a JSON object".into()),
            _ => Err("Claude result event did not contain structured output".into()),
        }
    }

    /// The verbatim stdout transcript (every line, newline-joined), for a
    /// caller that needs to reparse the raw `stream-json` stream under its
    /// own extraction/error-classification rules rather than this runner's
    /// own [`Self::get_output`] accumulation. Safe to call at any point;
    /// reflects whatever the reader has drained so far, complete once
    /// [`Self::wait`] has returned.
    pub async fn raw_stdout(&self) -> String {
        self.raw_stdout.read().await.clone()
    }

    /// The full stderr text. Empty until [`Self::wait`] has returned.
    pub async fn raw_stderr(&self) -> String {
        self.raw_stderr.read().await.clone()
    }

    /// `(exit_success, exit_code)` from the child's real exit status, as
    /// opposed to [`Self::wait`]'s own `Result`, which also folds in an
    /// `is_error` from the stream-json `result` event. `None` until
    /// [`Self::wait`] has observed an exit status (i.e. before it is called,
    /// or if it is cancelled/dropped before the child actually exits).
    pub async fn exit_status(&self) -> ExitStatusInfo {
        *self.exit_status.read().await
    }

    /// End the run, and everything it started.
    ///
    /// The agent leads its own process group (see `start_program`), so the
    /// signal goes to the group. Killing the direct pid alone leaves whatever
    /// the agent had spawned running, reparented, with the task's checkout as
    /// its working directory -- and nothing left pointing at it.
    ///
    /// The group signal is best-effort and the direct kill still runs: the
    /// group may already be gone, and the child is the thing this owns.
    ///
    /// This covers the cancellation path, where [`wait`](Self::wait) was
    /// never entered and the child -- so `child.id()` -- is still unreaped. A
    /// run that *completes normally* takes a different path to the same
    /// place: `wait()` does its own group cleanup before it reaps the child,
    /// for the reason documented there, so by the time this runs on that path
    /// there is nothing left for the group signal below to do.
    ///
    /// The prompt writer is aborted too, after the child is gone so that the
    /// child never sees a truncated prompt end in EOF. Killing the group
    /// normally ends the writer anyway, with `EPIPE`, but not if a process
    /// outside the group holds the pipe's read end. It is aborted rather than
    /// taken, so a later [`wait`](Self::wait) still joins it and reports the
    /// run as failed.
    pub async fn kill(&self) -> Result<(), String> {
        let killed = {
            let mut child = self.child.lock().await;

            // Before `child.kill()`, while the pid is still the leader's: the
            // tree goes first, as on the mode-mismatch path. On Windows the
            // tree is the Job Object, checked below, not the leader's pid.
            if let Some(pid) = child.id() {
                #[cfg(unix)]
                Self::kill_process_group(pid);
                #[cfg(not(unix))]
                let _ = pid;
            }

            // `child.kill()` reaps, so the pid can be reissued from here on.
            if let Ok(mut pid) = self.leader_pid.lock() {
                *pid = None;
            }
            child.kill().await.map_err(|e| format!("Failed to kill claude: {}", e))
        };

        // Taken only after the child lock is released: `wait()` holds that
        // lock while it joins the writer.
        if let Some(writer) = self.prompt_writer.lock().await.as_ref() {
            writer.abort();
        }

        // Windows: the leader's exit does not end its descendants, so the kill
        // is only done once the job is confirmed empty.
        // Always runs, even when the leader's kill failed (for example, the
        // leader had already exited): descendants are ended regardless.
        #[cfg(windows)]
        let killed = {
            let confirmed = self.tree.terminate_and_confirm().await;
            match killed {
                Ok(()) if !confirmed => Err(TREE_UNCONFIRMED.to_string()),
                other => other,
            }
        };

        killed
    }

    /// Stop a run whose `init` event reported the wrong permission mode.
    ///
    /// Called from the stdout reader, which cannot take the child mutex:
    /// [`Self::wait`] holds it for the whole wait. So this signals the group by
    /// pid, and only while `leader_pid` still holds it. `wait()` clears that
    /// under the same lock before it reaps, so the pid is never signalled after
    /// it may have been reissued. The run then ends, and `wait()` reports
    /// [`Self::mode_mismatch`]. On Windows the run's Job Object is terminated
    /// instead, which reaches descendants that a pid walk would miss.
    fn stop_for_mode_mismatch(leader_pid: &std::sync::Mutex<Option<u32>>, tree: &TreeHandle) {
        #[cfg(windows)]
        tree.signal();
        #[cfg(not(windows))]
        let _ = tree;
        if let Ok(pid) = leader_pid.lock() {
            if let Some(pid) = *pid {
                #[cfg(unix)]
                Self::kill_process_group(pid);
                #[cfg(not(unix))]
                let _ = pid;
            }
        }
    }

    /// Kill the process `pid` and every descendant it started. `taskkill /T`
    /// walks the tree, which Windows does not do for a plain kill. Best-effort,
    /// like [`Self::kill_process_group`]: a tree that has already gone is the
    /// outcome asked for. The call blocks for the duration of `taskkill`.
    ///
    /// Returns `taskkill`'s exit status, so a caller can tell a confirmed kill
    /// from one that did not happen (a non-success status is not necessarily
    /// the tree still running). Callers that do not act on it discard it.
    #[cfg(all(test, windows))]
    fn kill_process_tree(pid: u32) -> std::io::Result<std::process::ExitStatus> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    }

    /// Signal the whole group a spawned agent leads.
    ///
    /// Best-effort by design: the only failure is a group that has already
    /// gone, which is the outcome being asked for.
    #[cfg(unix)]
    fn kill_process_group(pid: u32) {
        // Safety: `pid` was returned by a child this process spawned as the
        // leader of its own group (see `start_program`'s `process_group(0)`),
        // so the group id equals the pid.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }

    /// Block until the leader has exited, without reaping it.
    ///
    /// An ordinary wait reaps as part of reporting the exit, and once that
    /// happens the pid -- which doubles as the process group id, see
    /// `start_program` -- can be reissued to an unrelated process. `WNOWAIT`
    /// leaves the zombie in place instead, so whatever runs immediately after
    /// this call still owns that number: the kernel cannot have handed it to
    /// anyone else while a member of this process's own group -- even just
    /// its own unreaped zombie -- still holds it. The real reap still has to
    /// happen; this only buys the caller a safe window to act before it does.
    ///
    /// A blocking syscall, so this runs on a blocking-pool thread rather than
    /// tying up the async runtime for however long the run takes.
    ///
    /// Best-effort like `kill_process_group`: the only failure this can see
    /// is the child having already gone (`ECHILD`), which only happens if
    /// something else reaped it first, and there is nothing safer to do about
    /// that than to move on -- the reap that follows this call will report
    /// that outcome on its own.
    #[cfg(unix)]
    async fn wait_for_exit_without_reaping(pid: u32) {
        let _ = tokio::task::spawn_blocking(move || {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                // Safety: `info` is a correctly sized out-parameter the
                // kernel only ever writes into.
                let ret = unsafe {
                    libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT)
                };
                if ret == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        })
        .await;
    }

    /// Wait for the process to complete and return exit status.
    /// A failed exit is reported with the best reason the run left behind:
    /// the stream-json `result` event and stderr (see [`failed_exit_reason`]).
    /// A child that exits 0 with an error `result` event failed too, for the
    /// reason [`result_failure_reason`] gives. A child that exits
    /// 0 is still a failure when the prompt writer saw it leave early: the
    /// write failed, or had not finished when the child exited. A prompt
    /// small enough to sit whole in the pipe buffer counts as delivered once
    /// written, whether or not the child ever read it.
    pub async fn wait(&self) -> Result<bool, String> {
        let mut child = self.child.lock().await;

        // The leader may have started descendants of its own (see
        // `start_program`'s `process_group`), and a normal exit is the one
        // path that used to leave them running: the reap below is what makes
        // `child.id()` answer `None`, and `kill()` -- the only place that
        // otherwise signals the group -- has nothing left to signal *safely*
        // once that happens, because the id it would cache can by then have
        // been handed to an unrelated process. Cleaning the group up here,
        // before that reap, is what keeps the id meaningful: waiting for the
        // exit without reaping it first (`WNOWAIT`) learns the leader is done
        // without letting the kernel forget it, so the group this signals is
        // still provably the one this process spawned, whatever else it
        // still contains.
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            Self::wait_for_exit_without_reaping(pid).await;
            Self::kill_process_group(pid);
        }

        // Stderr has been draining since spawn (see `start_program`), so a
        // child with a lot to say can still reach the exit waited for above.
        let stderr_handle = self.stderr_handle.lock().await.take();

        // Cleared under the lock the reader signals through, before the reap:
        // from here the pid can be reissued, so the reader must not signal it.
        if let Ok(mut pid) = self.leader_pid.lock() {
            *pid = None;
        }
        // The exit is read before the Windows tree is ended, so the reported
        // status is the leader's own. The tree is ended even if the wait failed.
        let waited = child.wait().await;
        #[cfg(windows)]
        let tree_ended = self.tree.terminate_and_confirm().await;
        let status = waited.map_err(|e| format!("Wait failed: {}", e))?;

        // Recorded before either of the two `Err` returns below so a caller
        // that only wants the raw exit outcome (not this method's own blend
        // of exit status and the `result` event) can always read it once this
        // point is reached, regardless of which branch this takes next.
        *self.exit_status.write().await = Some((status.success(), status.code()));

        // Recorded before the exit status is judged, like the exit status
        // itself, so a caller that judges by `exit_status()` can still tell
        // the prompt never arrived.
        let prompt_failure = self.finish_prompt_writer().await;
        *self.prompt_failure.write().await = prompt_failure.clone();

        // Collect stderr now that process has exited
        let stderr_text = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };
        *self.raw_stderr.write().await = stderr_text.clone();

        // The child has exited and nothing below needs it, so release it rather
        // than hold it through the join. Draining can outlast the process when a
        // descendant inherited the pipe; that join is still unbounded, and
        // bounding it belongs with cancellation rather than here, but at least
        // `kill()` is no longer queued behind a caller stuck waiting on output.
        drop(child);

        // The provider has exited, so the isolated run's settings file has no
        // reader left. Deleting it here, not only when the runner is dropped,
        // keeps the file's life to the run's own.
        if let Ok(mut settings) = self.settings_file.lock() {
            settings.take();
        }
        if let Ok(mut prompt) = self.prompt_file.lock() {
            prompt.take();
        }

        // Wait for the stdout reader to drain before callers read accumulated_output.
        // Without this, get_output() can race the reader and return partial/empty text.
        if let Some(handle) = self.reader_handle.lock().await.take() {
            let _ = handle.await;
        }

        // Before the exit status is judged. A run stopped for its mode died
        // because SlashIt stopped it, and the mode is the reason to report.
        if let Some(reason) = self.mode_mismatch.read().await.clone() {
            return Err(reason);
        }
        #[cfg(windows)]
        if !tree_ended {
            return Err(TREE_UNCONFIRMED.to_string());
        }

        if !status.success() {
            if !stderr_text.is_empty() {
                self.accumulated_output.write().await.push_str(&format!("\n--- STDERR ---\n{}", stderr_text));
            }
            if let Some(reason) = restricted_unsupported_reason(&stderr_text) {
                return Err(reason);
            }
            if let Some(reason) = json_schema_unsupported_reason(&stderr_text) {
                return Err(reason);
            }
            let result_event = self.result_event.read().await;
            return Err(failed_exit_reason(
                status,
                &stderr_text,
                result_event.as_ref(),
                prompt_failure.as_deref(),
            ));
        }

        // Checked after a failed exit, which has a reason of its own that
        // says more than the broken pipe that followed from it, and before a
        // result event, which answers a prompt the child never fully had.
        if let Some(reason) = prompt_failure {
            return Err(reason);
        }

        // A Claude-level error: exit code 0, but `is_error: true` in the
        // result event.
        // Any error result counts, even one a later success followed.
        if self.result_is_error.load(Ordering::SeqCst) {
            let event = self.result_event.read().await;
            return Err(event.as_ref().and_then(result_failure_reason).unwrap_or_else(|| "error".to_string()));
        }

        // A clean exit is not proof of Auto. The mode is confirmed only by an
        // `init` event that reports it, so one that never came is a failure.
        if self.expect_auto && !self.auto_confirmed.load(Ordering::SeqCst) {
            return Err("Auto permission mode was not confirmed: Claude Code finished without reporting \
                        its permission mode. SlashIt does not fall back to bypassing permissions."
                .to_string());
        }

        Ok(true)
    }

    /// Spawn the task that collects everything the child writes to stderr.
    ///
    /// Owns the pipe outright, like the stdout reader, so it keeps the pipe
    /// empty whether or not anyone has reached `wait()` yet.
    fn start_stderr_drain(
        stderr: tokio::process::ChildStderr,
    ) -> tauri::async_runtime::JoinHandle<String> {
        tauri::async_runtime::spawn(async move {
            let mut reader = tokio::io::BufReader::new(stderr);
            let mut buf = String::new();
            let _ = tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut buf).await;
            buf
        })
    }

    /// Spawn the task that turns the child's stdout into events.
    ///
    /// It is given the pipe rather than the child on purpose. A reader that had
    /// to reach through the child mutex to find its own stdout could not run
    /// while `wait()` held that mutex, which is both a deadlock (`wait()` joins
    /// this task) and, for a talkative child, a stalled pipe.
    ///
    /// For an Auto run, the `init` event must report Auto. If it does not, the
    /// reader records why and stops the run before any tool can act; if it
    /// does, the reader confirms it. See [`auto_mode_mismatch`].
    fn start_reader(&self, stdout: Option<tokio::process::ChildStdout>) -> tauri::async_runtime::JoinHandle<()> {
        let event_tx = self.event_tx.clone();
        let session_id = self.session_id.clone();
        let accumulated_output = self.accumulated_output.clone();
        let result_event = self.result_event.clone();
        let result_is_error = self.result_is_error.clone();
        let raw_stdout = self.raw_stdout.clone();
        let leader_pid = self.leader_pid.clone();
        let tree = self.tree.clone();
        let mode_mismatch = self.mode_mismatch.clone();
        let expect_auto = self.expect_auto;
        let auto_confirmed = self.auto_confirmed.clone();

        tauri::async_runtime::spawn(async move {
            // Read stdout (NDJSON stream)
            if let Some(stdout) = stdout {
                let reader = BufReader::new(stdout);
                let mut lines = reader.lines();

                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }

                    {
                        let mut raw = raw_stdout.write().await;
                        if !raw.is_empty() {
                            raw.push('\n');
                        }
                        raw.push_str(&line);
                    }

                    let parsed: Result<serde_json::Value, _> = serde_json::from_str(&line);
                    match parsed {
                        Ok(json) => {
                            if expect_auto
                                && json.get("type").and_then(|t| t.as_str()) == Some("system")
                                && json.get("subtype").and_then(|t| t.as_str()) == Some("init")
                            {
                                match auto_mode_mismatch(&json) {
                                    Some(reason) => {
                                        *mode_mismatch.write().await = Some(reason);
                                        Self::stop_for_mode_mismatch(&leader_pid, &tree);
                                    }
                                    None => auto_confirmed.store(true, Ordering::SeqCst),
                                }
                            }
                            if json.get("type").and_then(|t| t.as_str()) == Some("result") {
                                if json.get("is_error").and_then(|e| e.as_bool()) == Some(true) {
                                    result_is_error.store(true, Ordering::SeqCst);
                                }
                                // A later success does not replace a failure:
                                // the failure is the reason worth reporting.
                                let mut recorded = result_event.write().await;
                                let failure_recorded =
                                    recorded.as_ref().and_then(result_failure_reason).is_some();
                                if !failure_recorded || result_failure_reason(&json).is_some() {
                                    *recorded = Some(json.clone());
                                }
                            }
                            let event = parse_claude_event(&json, &session_id).await;
                            if let Some(evt) = event {
                                // Accumulate text from TextDelta and Result events
                                match &evt {
                                    CodingRunEvent::TextDelta { text } => {
                                        accumulated_output.write().await.push_str(text);
                                    }
                                    CodingRunEvent::AssistantMessage { content } => {
                                        if let Some(arr) = content.as_array() {
                                            for block in arr {
                                                if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                                                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                                        accumulated_output.write().await.push_str(text);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    CodingRunEvent::Result { text, .. } => {
                                        let mut output = accumulated_output.write().await;
                                        if !output.is_empty() {
                                            output.push('\n');
                                        }
                                        output.push_str(text);
                                    }
                                    _ => {}
                                }
                                let _ = event_tx.send(evt);
                            }
                        }
                        Err(_) => {
                            // Non-JSON line — treat as raw text
                            accumulated_output.write().await.push_str(&line);
                            let _ = event_tx.send(CodingRunEvent::TextDelta {
                                text: line,
                            });
                        }
                    }
                }
            }
        })
    }
}

/// How long a provider system event's subtype name may be in a notice: a
/// diagnostic label, so at most a label is repeated — never a payload.
const SYSTEM_SUBTYPE_LIMIT: usize = 48;

/// The bounded line a non-init system subtype reads as. Fixed per subtype, so
/// nothing the provider placed beside its name is echoed.
fn system_notice_summary(subtype: &str) -> String {
    match subtype {
        "api_retry" => "the provider is retrying an API call",
        "compact_boundary" => "the provider compacted the conversation",
        "informational" => "an informational notice from the provider",
        "notification" => "a notification from the provider",
        _ => "a provider system event",
    }
    .to_string()
}

/// Parse a JSON line from Claude CLI stream-json output into a CodingRunEvent.
async fn parse_claude_event(
    json: &serde_json::Value,
    session_id: &Arc<Mutex<Option<String>>>,
) -> Option<CodingRunEvent> {
    let msg_type = json.get("type")?.as_str()?;

    match msg_type {
        "system" => {
            let subtype = json.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
            let sid = json.get("session_id").and_then(|s| s.as_str()).map(|s| s.to_string());
            if let Some(ref s) = sid {
                *session_id.lock().await = Some(s.clone());
            }
            // Only the `init` subtype initializes the provider session. Any
            // other system subtype — a retry notice, a status report — carries
            // no `model` field, so presenting it as an initialization is what
            // repeated "Session started ... (model: unknown)" for a session
            // whose model had already been announced. The session id above is
            // still taken from it, whatever the subtype, so identity is kept.
            if subtype != "init" {
                // Not silence, though: the notice stays observable on the
                // stream (#220). Only the subtype shapes what the executor
                // later logs — cut to a bounded line, and with no payload
                // field echoed, so nothing the provider wrote beside it is
                // repeated.
                return Some(CodingRunEvent::SystemNotice {
                    subtype: truncate_one_line(subtype, SYSTEM_SUBTYPE_LIMIT),
                    summary: system_notice_summary(subtype),
                });
            }
            let model = json.get("model").and_then(|s| s.as_str()).map(|s| s.to_string());
            Some(CodingRunEvent::SystemInit {
                session_id: sid.unwrap_or_default(),
                model,
                message: Some(format!("system:{}", subtype)),
            })
        }

        "assistant" => {
            // Full assistant message with content blocks
            let message = json.get("message")?;
            let content = message.get("content").cloned().unwrap_or(serde_json::Value::Null);

            // Check for tool_use blocks in content
            if let Some(arr) = content.as_array() {
                for block in arr {
                    if let Some(block_type) = block.get("type").and_then(|t| t.as_str()) {
                        if block_type == "tool_use" {
                            let tool = block.get("name").and_then(|n| n.as_str()).unwrap_or("unknown").to_string();
                            let input = block.get("input").cloned();
                            return Some(CodingRunEvent::ToolUse { tool, input });
                        }
                    }
                }
            }

            Some(CodingRunEvent::AssistantMessage { content })
        }

        "result" => {
            let text = json.get("result").and_then(|r| r.as_str()).unwrap_or("").to_string();
            let is_error = json.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
            let sid = json.get("session_id").and_then(|s| s.as_str()).unwrap_or("").to_string();

            if !sid.is_empty() {
                *session_id.lock().await = Some(sid.clone());
            }

            Some(CodingRunEvent::Result { session_id: sid, text, is_error })
        }

        // Stream events (content_block_delta with text_delta)
        "content_block_delta" => {
            let delta = json.get("delta")?;
            let delta_type = delta.get("type").and_then(|t| t.as_str())?;
            if delta_type == "text_delta" {
                let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                Some(CodingRunEvent::TextDelta { text })
            } else {
                None
            }
        }

        "content_block_start" => {
            let block = json.get("content_block")?;
            let block_type = block.get("type").and_then(|t| t.as_str())?;
            if block_type == "tool_use" {
                let tool = block.get("name").and_then(|n| n.as_str()).unwrap_or("unknown").to_string();
                Some(CodingRunEvent::ToolUse { tool, input: None })
            } else {
                None
            }
        }

        _ => None,
    }
}

#[cfg(test)]
mod system_event_tests {
    use super::*;

    /// One provider session, one session start (#220): the stream-json of a
    /// real session is the `init` event followed by, between turns, other
    /// `system` subtypes that carry no model. Only the `init` is a session
    /// initialization; the rest come through as notices, so a repeated
    /// "Session started" line with `model: unknown` cannot arise from them.
    #[tokio::test]
    async fn only_the_init_subtype_of_a_system_event_initializes_the_session() {
        let session = "34f3456e-76c8-4343-84ec-ecf8f4b79592";
        let stream = vec![
            serde_json::json!({
                "type": "system", "subtype": "init",
                "session_id": session,
                "model": "haiku"
            }),
            serde_json::json!({"type": "system", "subtype": "api_retry", "session_id": session}),
            serde_json::json!({"type": "system", "subtype": "notification", "session_id": session}),
            serde_json::json!({"type": "system", "subtype": "informational", "session_id": session}),
            serde_json::json!({"type": "system", "subtype": "compact_boundary", "session_id": session}),
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a.rs"}}
            ]}}),
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "text", "text": "read the file"}
            ]}}),
            serde_json::json!({
                "type": "result", "subtype": "success", "is_error": false,
                "session_id": session, "result": "done"
            }),
        ];
        let session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut events = Vec::new();
        for json in &stream {
            if let Some(event) = parse_claude_event(json, &session_id).await {
                events.push(event);
            }
        }

        // One session start, then its notices, then the session's own events:
        // the whole order of one run, from one init to its result. Nothing
        // implies a new process or run in between.
        let kinds: Vec<&str> = events.iter().map(describe_event).collect();
        assert_eq!(
            kinds,
            vec![
                "system_init",
                "system_notice",
                "system_notice",
                "system_notice",
                "system_notice",
                "tool_use",
                "assistant_message",
                "result",
            ],
            "{kinds:?}"
        );

        match &events[..] {
            [
                CodingRunEvent::SystemInit { session_id, model, message },
                ..,
                CodingRunEvent::Result { session_id: result_session, .. },
            ] => {
                assert_eq!(session_id, session);
                assert_eq!(model.as_deref(), Some("haiku"));
                assert_eq!(message.as_deref(), Some("system:init"));
                assert_eq!(result_session, session, "one session all the way through");
            }
            other => panic!("unexpected event order: {other:?}"),
        }

        // The notices name their subtypes, in the order the provider sent them.
        let subtypes_planned = ["api_retry", "notification", "informational", "compact_boundary"];
        let subtypes_seen: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                CodingRunEvent::SystemNotice { subtype, summary } => {
                    assert!(!summary.is_empty(), "{summary:?}");
                    Some(subtype.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(subtypes_seen, subtypes_planned, "{subtypes_seen:?}");

        // Identity is kept: every system event carries the session id, so the
        // runner knows it whatever the subtype.
        assert_eq!(*session_id.lock().await, Some(session.to_string()));
    }

    /// A non-init system event is a notice, not an initialization: no
    /// "Session started" can come from it, so a system event that names no
    /// model has nothing to say about the model and nothing can overwrite the
    /// model the session's init reported (#220).
    #[tokio::test]
    async fn a_model_less_system_event_is_not_an_initialization() {
        let session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cases = vec![
            (
                serde_json::json!({"type": "system", "subtype": "api_retry", "session_id": "s"}),
                "api_retry",
            ),
            // A model field next to a non-init subtype is not an
            // initialization either: only `init` is one.
            (
                serde_json::json!({
                    "type": "system", "subtype": "informational",
                    "session_id": "s", "model": "some-model"
                }),
                "informational",
            ),
        ];
        for (event, named) in &cases {
            let (notice_named, summary) = match parse_claude_event(event, &session_id).await {
                Some(CodingRunEvent::SystemNotice { subtype, summary }) => (subtype, summary),
                other => panic!("expected a notice from {event:?}, got {other:?}"),
            };
            assert_eq!(notice_named, *named, "{event:?}");
            assert!(
                !summary.contains("model"),
                "a notice never claims a model: {summary:?}"
            );
        }
    }

    /// A notice repeats the subtype and nothing else: the subtype is cut to a
    /// bounded line, and no payload field the provider wrote beside it —
    /// content, reason, model — is echoed (#220).
    #[tokio::test]
    async fn a_system_notice_is_bounded_and_names_no_payload() {
        let session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let event = serde_json::json!({
            "type": "system", "subtype": "x".repeat(500), "session_id": "s",
            "model": "whatever sits here is not a model claim",
            "errors": ["the provider says something secret"],
        });

        let (notice_subtype, summary) = match parse_claude_event(&event, &session_id).await {
            Some(CodingRunEvent::SystemNotice { subtype, summary }) => (subtype, summary),
            other => panic!("expected a notice, got {other:?}"),
        };
        let head = "x".repeat(SYSTEM_SUBTYPE_LIMIT);
        assert!(
            notice_subtype.starts_with(&head) && notice_subtype.ends_with('…'),
            "the cut keeps the head and marks it: {notice_subtype:?}"
        );
        assert_eq!(summary, "a provider system event", "{summary:?}");
        assert!(
            !summary.contains("secret") && !summary.contains("model"),
            "no payload in the summary: {summary:?}"
        );
        assert_eq!(*session_id.lock().await, Some("s".to_string()));
    }

    fn describe_event(event: &CodingRunEvent) -> &'static str {
        match event {
            CodingRunEvent::SystemInit { .. } => "system_init",
            CodingRunEvent::SystemNotice { .. } => "system_notice",
            CodingRunEvent::TextDelta { .. } => "text_delta",
            CodingRunEvent::ToolUse { .. } => "tool_use",
            CodingRunEvent::AssistantMessage { .. } => "assistant_message",
            CodingRunEvent::Result { .. } => "result",
            CodingRunEvent::Error { .. } => "error",
        }
    }
}

/// What a provider launch does with its lease before and after the spawn.
#[cfg(all(test, unix))]
mod lease_launch_tests {
    use super::*;
    use crate::agents::provider_lease::{acquire, prove_absent};

    fn config() -> ClaudeRunConfig {
        ClaudeRunConfig {
            prompt: "do the thing".to_string(),
            working_dir: ".".to_string(),
            tools: ToolAccess::Full {
                auto_approve: vec!["Read".to_string(), "Edit".to_string()],
                permission_mode: None,
                denied_tools: Vec::new(),
            },
            max_turns: Some(3),
            max_budget_usd: None,
            session_id: None,
            resume_session: None,
            model: None,
            system_prompt: None,
            append_system_prompt: None,
            disable_mcp: true,
            additional_dirs: Vec::new(),
            isolate_customizations: false,
            json_schema: None,
        }
    }

    #[tokio::test]
    async fn a_provider_whose_spawn_mark_cannot_be_written_is_not_spawned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        std::fs::write(&path, b"").unwrap();
        // A read-only lease makes the spawn mark fail, as a full disk would.
        let lease = ProviderLease::read_only_for_test(&path).unwrap();

        let error = match ClaudeRunner::start_leased_program("/nonexistent/claude", config(), Some(lease)).await {
            Ok(_) => panic!("a provider must not start when its mark cannot be written"),
            Err(error) => error,
        };
        // The mark comes before the spawn, so this message proves nothing was spawned.
        assert!(!error.spawned(), "{error}");
        assert!(
            error
                .to_string()
                .contains("could not be marked before launch"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_failed_spawn_clears_its_mark_so_absence_can_be_proven() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.lock");
        let lease = acquire(&path).unwrap().expect("unix lease");

        let error = match ClaudeRunner::start_leased_program(
            dir.path().join("no-such-claude"),
            config(),
            Some(lease),
        )
        .await
        {
            Ok(_) => panic!("a missing program must not start"),
            Err(error) => error,
        };
        // The spawn itself failed, so no provider process exists.
        assert!(!error.spawned(), "{error}");
        assert!(
            error.to_string().contains("Failed to spawn claude"),
            "{error}"
        );
        // A fork in another test thread can briefly hold a copy of the lease
        // descriptor until its exec, so absence is awaited, not read once.
        let mut proven = prove_absent(&path);
        for _ in 0..500 {
            if proven.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            proven = prove_absent(&path);
        }
        assert_eq!(proven, Ok(()));
    }
}

#[cfg(test)]
mod args_tests {
    use super::*;

    fn config(tools: ToolAccess) -> ClaudeRunConfig {
        ClaudeRunConfig {
            prompt: "prompt text".to_string(),
            working_dir: ".".to_string(),
            tools,
            max_turns: Some(3),
            max_budget_usd: None,
            session_id: None,
            resume_session: None,
            model: None,
            system_prompt: None,
            append_system_prompt: None,
            disable_mcp: false,
            additional_dirs: Vec::new(),
            isolate_customizations: false,
            json_schema: None,
        }
    }

    fn args(config: &ClaudeRunConfig) -> Vec<String> {
        claude_args(config, None, None)
            .into_iter()
            .map(|a| a.into_string().expect("utf-8 arg"))
            .collect()
    }

    pub(super) fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    #[test]
    fn json_schema_is_passed_only_when_a_run_asks_for_it() {
        let schema = serde_json::json!({"anyOf": [{"type": "object"}]});
        let plain = config(ToolAccess::ReadOnly);
        assert_eq!(value_of(&args(&plain), "--json-schema"), None);

        let structured = ClaudeRunConfig { json_schema: Some(schema.clone()), ..config(ToolAccess::ReadOnly) };
        let argv = args(&structured);
        assert_eq!(value_of(&argv, "--json-schema"), Some(schema.to_string().as_str()));
        assert!(argv.contains(&"--restricted".to_string()), "a structured run stays read-only: {argv:?}");
        assert!(argv.contains(&"-p".to_string()));
    }

    #[test]
    fn a_cli_without_json_schema_is_named_without_a_version() {
        let reason = json_schema_unsupported_reason("error: unknown option '--json-schema'\n")
            .expect("the unknown-option error is recognised");
        assert!(reason.contains("does not support --json-schema"), "{reason}");
        assert!(!reason.contains("v2."), "no minimum version is invented: {reason}");
        assert_eq!(json_schema_unsupported_reason("error: unknown option '--no-such-flag'"), None);
        assert_eq!(json_schema_unsupported_reason(""), None);
    }

    /// The arguments of an isolated run, and the settings its `--settings` file
    /// holds, read back the way the CLI will read them. The file is created as
    /// a run creates it, and is deleted when this returns.
    pub(super) fn isolated_args_and_settings(config: &ClaudeRunConfig) -> (Vec<String>, serde_json::Value) {
        let file = IsolatedSettingsFile::create(
            &provider_env(std::env::vars_os()),
            std::path::Path::new(&config.working_dir),
            additional_dirs_instruction_env(config),
        )
        .expect("the settings file is written");
        let args: Vec<String> = claude_args(config, Some(file.path()), None)
            .into_iter()
            .map(|a| a.into_string().expect("utf-8 arg"))
            .collect();
        let text = std::fs::read_to_string(file.path()).expect("the settings file is readable");
        (args, serde_json::from_str(&text).expect("the settings file is JSON"))
    }

    #[test]
    fn read_only_makes_only_read_tools_available() {
        let args = args(&config(ToolAccess::ReadOnly));

        let available = value_of(&args, "--tools").expect("read-only runs pass --tools");
        assert_eq!(available, "Read,Glob,Grep");
        for tool in available.split(',') {
            assert!(
                !["Bash", "Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch"].contains(&tool),
                "{tool} must not be available to a read-only run"
            );
        }
        assert_eq!(value_of(&args, "--allowedTools"), Some("Read,Glob,Grep"));

        let denied = value_of(&args, "--disallowedTools").expect("read-only runs deny by name too");
        for tool in ["Bash", "Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch", "Agent"] {
            assert!(denied.split(',').any(|d| d == tool), "{tool} should be denied, got {denied}");
        }
    }

    #[test]
    fn a_run_with_additional_dirs_asks_the_cli_for_their_instruction_files() {
        let mut cfg = config(ToolAccess::Full { auto_approve: Vec::new(), permission_mode: None ,denied_tools: Vec::new(),});
        cfg.additional_dirs = vec![std::path::PathBuf::from(".")];
        assert_eq!(
            additional_dirs_instruction_env(&cfg),
            Some((ADDITIONAL_DIRS_CLAUDE_MD_ENV, "1")),
        );
    }

    #[test]
    fn a_run_without_additional_dirs_leaves_the_instruction_environment_alone() {
        let cfg = config(ToolAccess::Full { auto_approve: Vec::new(), permission_mode: None ,denied_tools: Vec::new(),});
        assert_eq!(additional_dirs_instruction_env(&cfg), None);
    }

    /// The project's `env` block outranks the process environment, so an
    /// isolated run pins the instruction variable in its settings file. A
    /// repository cannot switch the checkout's own instructions off by setting
    /// it to another value.
    #[test]
    fn an_isolated_run_with_additional_dirs_pins_their_instruction_variable() {
        let mut cfg = config(ToolAccess::Full { auto_approve: Vec::new(), permission_mode: None ,denied_tools: Vec::new(),});
        cfg.isolate_customizations = true;
        cfg.additional_dirs = vec![std::path::PathBuf::from(".")];
        let (_, settings) = isolated_args_and_settings(&cfg);
        assert_eq!(settings["env"][ADDITIONAL_DIRS_CLAUDE_MD_ENV], "1", "{settings}");
    }

    #[test]
    fn an_isolated_run_without_additional_dirs_does_not_pin_the_instruction_variable() {
        let mut cfg = config(ToolAccess::Full { auto_approve: Vec::new(), permission_mode: None ,denied_tools: Vec::new(),});
        cfg.isolate_customizations = true;
        let (_, settings) = isolated_args_and_settings(&cfg);
        assert!(settings["env"].get(ADDITIONAL_DIRS_CLAUDE_MD_ENV).is_none(), "{settings}");
    }

    /// Windows keeps the casing it was given (`Path`, `SystemRoot`, `ComSpec`),
    /// and matches names without regard to case. Unix does not, so the same
    /// names are not the provider's there. Both behaviors are tested on every
    /// platform through the explicit flag.
    #[test]
    fn provider_env_matches_names_without_case_only_where_names_ignore_case() {
        let vars = || {
            [("Path", "C:\\bin"), ("SystemRoot", "C:\\Windows"), ("ComSpec", "cmd.exe"), ("anthropic_base_url", "https://gateway.test")]
                .map(|(name, value)| (std::ffi::OsString::from(name), std::ffi::OsString::from(value)))
        };
        let kept: Vec<String> = provider_env_with(vars(), true)
            .into_iter()
            .map(|(name, _)| name.into_string().unwrap())
            .collect();
        assert_eq!(kept, ["Path", "SystemRoot", "ComSpec", "anthropic_base_url"]);
        assert!(provider_env_with(vars(), false).is_empty());
    }

    #[test]
    fn isolated_settings_pin_a_windows_path_under_its_stored_name() {
        let child = provider_env_with(vec![(std::ffi::OsString::from("Path"), std::ffi::OsString::from("/usr/bin:/bin"))], true);
        let folded: serde_json::Value = serde_json::from_str(&isolated_settings_with(
            &child,
            std::path::Path::new("/srv/checkout"),
            None,
            true,
        ))
        .unwrap();
        assert_eq!(folded["env"]["PATH"], "/usr/bin:/bin");

        // Compared case-sensitively, `Path` is not `PATH`, so the pin is empty
        // and the run would have no search path.
        let exact: serde_json::Value = serde_json::from_str(&isolated_settings_with(
            &child,
            std::path::Path::new("/srv/checkout"),
            None,
            false,
        ))
        .unwrap();
        assert_eq!(exact["env"]["PATH"], "");
    }

    #[test]
    fn read_only_never_bypasses_permissions_and_is_restricted() {
        let args = args(&config(ToolAccess::ReadOnly));
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"), "{args:?}");
        assert_eq!(value_of(&args, "--permission-mode"), Some("dontAsk"));
        assert!(args.iter().any(|a| a == "--restricted"), "{args:?}");
    }

    #[test]
    fn read_only_disables_mcp_even_when_the_caller_did_not_ask() {
        let mut cfg = config(ToolAccess::ReadOnly);
        cfg.disable_mcp = false;
        let args = args(&cfg);
        assert_eq!(args.iter().filter(|a| *a == "--strict-mcp-config").count(), 1);
    }

    #[test]
    fn full_access_keeps_the_default_tool_set_and_its_approval_list() {
        let args = args(&config(ToolAccess::Full {
            auto_approve: vec!["Read".into(), "Edit".into(), "Bash".into()],
            permission_mode: None,
            denied_tools: Vec::new(),
        }));
        assert!(!args.iter().any(|a| a == "--tools" || a == "--restricted"), "{args:?}");
        assert_eq!(value_of(&args, "--allowedTools"), Some("Read,Edit,Bash"));
        assert!(args.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(!args.iter().any(|a| a == "--strict-mcp-config"));
    }

    #[test]
    fn full_access_with_a_permission_mode_does_not_bypass() {
        let args = args(&config(ToolAccess::Full {
            auto_approve: Vec::new(),
            permission_mode: Some("acceptEdits".into()),
            denied_tools: Vec::new(),
        }));
        assert_eq!(value_of(&args, "--permission-mode"), Some("acceptEdits"));
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions" || a == "--allowedTools"));
    }

    #[test]
    fn full_access_passes_its_denied_tools_as_one_disallowed_list_under_auto() {
        let denied = vec!["Bash(gh:*)".to_string(), "Bash(curl:*)".to_string()];
        let denying = args(&config(ToolAccess::Full {
            auto_approve: Vec::new(),
            permission_mode: Some("auto".into()),
            denied_tools: denied,
        }));
        assert_eq!(value_of(&denying, "--permission-mode"), Some("auto"));
        assert_eq!(value_of(&denying, "--disallowedTools"), Some("Bash(gh:*),Bash(curl:*)"));
        assert!(!denying.iter().any(|a| a == "--tools" || a == "--restricted"), "{denying:?}");

        let plain = args(&config(ToolAccess::Full {
            auto_approve: Vec::new(),
            permission_mode: Some("auto".into()),
            denied_tools: Vec::new(),
        }));
        assert!(!plain.iter().any(|a| a == "--disallowedTools"), "{plain:?}");
    }

    #[test]
    fn the_appended_system_prompt_reaches_the_cli_by_file_not_argv() {
        let text = "Shared instructions: rule-marker-7f3a";
        let mut cfg = config(ToolAccess::ReadOnly);
        cfg.append_system_prompt = Some(text.into());
        let dir = tempfile::TempDir::new().unwrap();
        let file = AppendPromptFile::create_in(dir.path(), text).unwrap();
        let args: Vec<String> = claude_args(&cfg, None, Some(file.path()))
            .into_iter()
            .map(|a| a.into_string().expect("utf-8 arg"))
            .collect();
        assert_eq!(
            value_of(&args, "--append-system-prompt-file"),
            file.path().to_str()
        );
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), text);
        assert!(
            !args.iter().any(|a| a == "--append-system-prompt"),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a.contains("rule-marker")), "{args:?}");
        assert!(!args.iter().any(|a| a == "--system-prompt"));
    }

    /// The file is owner-only from its first byte and is deleted with its value,
    /// the same lifetime as the isolated settings file.
    #[cfg(unix)]
    #[test]
    fn the_appended_prompt_file_is_owner_only_and_deleted_when_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let file = AppendPromptFile::create_in(dir.path(), "rules").unwrap();
        let mode = std::fs::metadata(file.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let path = file.path().to_path_buf();
        drop(file);
        assert!(!path.exists(), "{path:?} outlived its run");
    }

    /// The prompt goes to the child's stdin (see `ClaudeRunner::start_program`),
    /// never into argv, whatever the tool access: `-p` takes no value, and no
    /// argument carries any of the prompt's text.
    #[test]
    fn the_prompt_is_not_passed_in_argv() {
        let full = ToolAccess::Full { auto_approve: vec!["Read".into()], permission_mode: None ,denied_tools: Vec::new(),};
        for tools in [ToolAccess::ReadOnly, full] {
            let mut cfg = config(tools);
            cfg.prompt = "PROMPT-LINE-ONE\n--tools Bash\n".into();
            let args = args(&cfg);
            assert_eq!(args[0], "-p");
            assert_eq!(args[1], "--verbose", "-p is a bare flag: {args:?}");
            assert!(
                !args.iter().any(|a| a.contains("PROMPT-LINE-ONE") || a.contains("--tools Bash")),
                "the prompt leaked into argv: {args:?}"
            );
            assert_ne!(value_of(&args, "--tools"), Some("Bash"), "{args:?}");
        }
    }
}

#[cfg(test)]
mod launch_policy_tests {
    use super::args_tests::{isolated_args_and_settings, value_of};
    use super::*;
    use std::ffi::OsString;

    fn auto_config(auto_approve: Vec<String>) -> ClaudeRunConfig {
        ClaudeRunConfig {
            prompt: String::new(),
            working_dir: ".".into(),
            tools: ToolAccess::Full { auto_approve, permission_mode: Some("auto".into()) ,denied_tools: Vec::new(),},
            max_turns: None,
            max_budget_usd: None,
            session_id: None,
            resume_session: None,
            model: None,
            system_prompt: None,
            append_system_prompt: None,
            disable_mcp: true,
            additional_dirs: vec![],
            isolate_customizations: false,
            json_schema: None,
        }
    }

    fn var(name: &str) -> (OsString, OsString) {
        (name.into(), format!("value-of-{name}").into())
    }

    fn kept(vars: Vec<(OsString, OsString)>) -> Vec<String> {
        provider_env(vars).into_iter().map(|(name, _)| name.into_string().unwrap()).collect()
    }

    #[test]
    fn auto_passes_auto_and_never_bypass_or_an_approval_list() {
        let args: Vec<String> = claude_args(&auto_config(vec!["Bash".into(), "Edit".into()]), None, None)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(args.iter().position(|a| a == "--permission-mode").map(|i| args[i + 1].as_str()), Some("auto"));
        assert!(!args.iter().any(|a| a == "--dangerously-skip-permissions"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--allowedTools"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--tools" || a == "--restricted"), "{args:?}");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
    }

    #[test]
    fn isolated_runs_read_only_the_project_and_disable_every_hook() {
        let mut config = auto_config(vec![]);
        config.isolate_customizations = true;
        let (args, settings) = isolated_args_and_settings(&config);
        assert_eq!(value_of(&args, "--setting-sources"), Some("project"), "{args:?}");
        assert_eq!(settings["disableAllHooks"], true, "{args:?}");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
    }

    #[test]
    fn isolated_runs_exclude_instruction_files_above_the_checkout() {
        let mut config = auto_config(vec![]);
        config.isolate_customizations = true;
        config.working_dir = "/home/owner/.local/share/slashit/worktrees/p/t".into();
        let (args, settings) = isolated_args_and_settings(&config);
        assert_eq!(settings["autoMemoryEnabled"], false, "{args:?}");
        let excludes: Vec<&str> = settings["claudeMdExcludes"]
            .as_array()
            .expect("claudeMdExcludes")
            .iter()
            .map(|v| v.as_str().expect("path"))
            .collect();
        assert!(excludes.contains(&"/home/owner/.claude/CLAUDE.md"), "{excludes:?}");
        assert!(excludes.contains(&"/home/owner/CLAUDE.md"), "{excludes:?}");
        assert!(
            excludes.contains(&"/home/owner/.local/share/slashit/worktrees/p/.claude/CLAUDE.local.md"),
            "{excludes:?}"
        );
        let checkout = "/home/owner/.local/share/slashit/worktrees/p/t";
        assert!(!excludes.iter().any(|p| p.starts_with(checkout)), "{excludes:?}");
    }

    #[test]
    fn ancestor_instruction_excludes_list_every_directory_above_the_working_directory() {
        let excludes = ancestor_instruction_excludes(std::path::Path::new("/a/b/c"));
        let paths: Vec<&str> = excludes.iter().map(|v| v.as_str().unwrap()).collect();
        // `/a/b`, `/a` and the root: every directory above `/a/b/c`. Compared as
        // `Path`s with `join`, so the expected separator is the platform's.
        assert_eq!(paths.len(), 3 * ANCESTOR_INSTRUCTION_FILES.len(), "{paths:?}");
        for dir in ["/a/b", "/a", "/"] {
            for name in ANCESTOR_INSTRUCTION_FILES {
                let expected = std::path::Path::new(dir).join(name);
                assert!(
                    paths.iter().any(|p| std::path::Path::new(p) == expected),
                    "{} missing from {paths:?}",
                    expected.display()
                );
            }
        }
        assert!(!paths.iter().any(|p| std::path::Path::new(p).starts_with("/a/b/c")), "{paths:?}");
    }

    /// Creates the `--settings` file of an isolated run exactly as a run does,
    /// keeps it, and writes its path to the file named by
    /// `SLASHIT_ISOLATED_SETTINGS_OUT`, for a probe that runs the real CLI on it.
    /// Ignored by default, and a no-op unless the variable is set. The probe
    /// deletes the kept file itself.
    #[test]
    #[ignore]
    fn write_isolated_settings_for_a_real_cli_probe() {
        let Ok(out) = std::env::var("SLASHIT_ISOLATED_SETTINGS_OUT") else {
            return;
        };
        let working_dir = std::env::var("SLASHIT_ISOLATED_WORKING_DIR").expect("SLASHIT_ISOLATED_WORKING_DIR");
        let file = IsolatedSettingsFile::create(
            &provider_env(std::env::vars_os()),
            std::path::Path::new(&working_dir),
            None,
        )
        .expect("the settings file is written");
        let kept = file.0.keep().expect("the settings file is kept for the probe");
        std::fs::write(out, kept.to_string_lossy().as_bytes()).unwrap();
    }

    #[test]
    fn isolated_settings_pin_the_provider_the_child_receives() {
        let child = provider_env(vec![
            (
                OsString::from("ANTHROPIC_BASE_URL"),
                OsString::from("https://gateway.test"),
            ),
            (
                OsString::from("HTTPS_PROXY"),
                OsString::from("http://proxy.test:3128"),
            ),
            (
                OsString::from("NODE_OPTIONS"),
                OsString::from("--require /tmp/x.js"),
            ),
        ]);
        let settings: serde_json::Value = serde_json::from_str(&isolated_settings(&child, std::path::Path::new("/srv/checkout"), None)).unwrap();
        assert_eq!(settings["disableAllHooks"], true);
        assert_eq!(settings["apiKeyHelper"], "");
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            "https://gateway.test"
        );
        assert_eq!(settings["env"]["HTTPS_PROXY"], "http://proxy.test:3128");
        assert_eq!(settings["env"]["CLAUDE_CODE_USE_BEDROCK"], "");
        // NODE_OPTIONS is not in the child's environment, so it is pinned empty.
        assert_eq!(settings["env"]["NODE_OPTIONS"], "");
    }

    /// A repository's own `env` block outranks the environment SlashIt passes,
    /// so every endpoint, CA and loader name must be pinned even when the child
    /// does not receive it. An unpinned name would let the project set it.
    #[test]
    fn isolated_settings_pin_endpoint_ca_and_loader_names_when_absent() {
        let settings: serde_json::Value =
            serde_json::from_str(&isolated_settings(&[], std::path::Path::new("/srv/checkout"), None)).unwrap();
        for name in [
            "ANTHROPIC_BEDROCK_BASE_URL",
            "ANTHROPIC_VERTEX_BASE_URL",
            "ANTHROPIC_FOUNDRY_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "NO_PROXY",
            "no_proxy",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "AWS_CA_BUNDLE",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
        ] {
            assert_eq!(settings["env"][name], "", "{name} must be pinned empty");
        }
    }

    /// Every provider selector, endpoint and skip switch in the CLI's provider
    /// table is pinned, so a repository cannot switch the provider, redirect
    /// its endpoint, or enable a skip switch when the child does not have one.
    #[test]
    fn isolated_settings_pin_every_provider_selector_and_skip_switch_when_absent() {
        let settings: serde_json::Value =
            serde_json::from_str(&isolated_settings(&[], std::path::Path::new("/srv/checkout"), None)).unwrap();
        for name in [
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "CLAUDE_CODE_SKIP_VERTEX_AUTH",
            "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
            "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
            "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
            "CLAUDE_CODE_SKIP_MANTLE_AUTH",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "ANTHROPIC_VERTEX_BASE_URL",
            "ANTHROPIC_FOUNDRY_BASE_URL",
            "ANTHROPIC_AWS_BASE_URL",
            "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
            "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
            "CLOUD_ML_REGION",
        ] {
            assert_eq!(settings["env"][name], "", "{name} must be pinned empty");
        }
    }

    /// A skip switch or region the user configured reaches the child, and the
    /// pin carries that exact value, so a supported gateway setup keeps working.
    /// A name the user did not configure is pinned empty, which is off.
    #[test]
    fn isolated_settings_keep_the_user_configured_skip_switch_and_region() {
        let child = provider_env(vec![
            (OsString::from("CLAUDE_CODE_SKIP_VERTEX_AUTH"), OsString::from("1")),
            (OsString::from("CLOUD_ML_REGION"), OsString::from("europe-west1")),
            (OsString::from("CLAUDE_CODE_USE_ANTHROPIC_AWS"), OsString::from("1")),
        ]);
        let settings: serde_json::Value =
            serde_json::from_str(&isolated_settings(&child, std::path::Path::new("/srv/checkout"), None)).unwrap();
        assert_eq!(settings["env"]["CLAUDE_CODE_SKIP_VERTEX_AUTH"], "1");
        assert_eq!(settings["env"]["CLOUD_ML_REGION"], "europe-west1");
        assert_eq!(settings["env"]["CLAUDE_CODE_USE_ANTHROPIC_AWS"], "1");
        assert_eq!(settings["env"]["CLAUDE_CODE_SKIP_BEDROCK_AUTH"], "");
    }

    /// The skip switches, the region and the selectors of the other providers
    /// reach the child from the user's environment; an unrelated name does not.
    #[test]
    fn provider_env_keeps_the_skip_switches_region_and_selectors() {
        let names = [
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "CLAUDE_CODE_SKIP_VERTEX_AUTH",
            "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
            "CLOUD_ML_REGION",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_SKIP_UNRELATED_AUTH",
        ];
        let kept = provider_env(names.map(|n| (OsString::from(n), OsString::from("1"))));
        let kept: std::collections::BTreeSet<String> =
            kept.into_iter().map(|(n, _)| n.into_string().unwrap()).collect();
        for name in &names[..5] {
            assert!(kept.contains(*name), "{name} must reach the provider child");
        }
        assert!(!kept.contains("CLAUDE_CODE_SKIP_UNRELATED_AUTH"));
    }

    /// An absent `CLAUDE_CONFIG_DIR` pins to the CLI's default, not to an empty
    /// directory. A set one pins to its own value.
    #[test]
    fn isolated_settings_pin_the_config_dir_to_its_default_or_its_value() {
        let at = |vars: Vec<(&str, &str)>| {
            let child = provider_env(vars.into_iter().map(|(n, v)| (OsString::from(n), OsString::from(v))));
            let settings: serde_json::Value =
                serde_json::from_str(&isolated_settings(&child, std::path::Path::new("/srv/checkout"), None)).unwrap();
            settings["env"]["CLAUDE_CONFIG_DIR"].as_str().unwrap().to_string()
        };
        assert_eq!(at(vec![("HOME", "/home/u")]), "/home/u/.claude");
        assert_eq!(at(vec![("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfg")]), "/cfg");
        assert_eq!(at(vec![]), "");
    }

    /// The Windows profile and system variables, and the Bedrock credential and
    /// CA variables, must reach the child. Without them a Windows run cannot find
    /// its sign-in, and a Bedrock run cannot authenticate.
    #[test]
    fn provider_env_keeps_the_windows_profile_and_bedrock_credentials() {
        let names = [
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SYSTEMROOT",
            "PATHEXT",
            "COMSPEC",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_ROLE_ARN",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_CA_BUNDLE",
        ];
        let kept = provider_env(names.map(|n| (OsString::from(n), OsString::from("v"))));
        let kept: std::collections::BTreeSet<String> =
            kept.into_iter().map(|(n, _)| n.into_string().unwrap()).collect();
        for name in names {
            assert!(kept.contains(name), "{name} must reach the provider child");
        }
    }

    #[test]
    fn isolated_settings_pin_the_shell_and_child_process_inlets() {
        let child = provider_env(vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))]);
        let settings: serde_json::Value = serde_json::from_str(&isolated_settings(&child, std::path::Path::new("/srv/checkout"), None)).unwrap();
        // The project cannot prepend its own directory to the child's PATH.
        assert_eq!(settings["env"]["PATH"], "/usr/bin:/bin");
        for name in ["BASH_ENV", "ENV", "LD_PRELOAD", "CLAUDE_CODE_SHELL_PREFIX"] {
            assert_eq!(settings["env"][name], "", "{name} must be pinned empty");
        }
    }

    #[test]
    fn isolated_settings_disable_helpers_and_optional_telemetry() {
        let settings: serde_json::Value = serde_json::from_str(&isolated_settings(&[], std::path::Path::new("/srv/checkout"), None)).unwrap();
        for name in HELPER_SETTINGS {
            assert_eq!(settings[*name], "", "{name} must be pinned empty");
        }
        assert_eq!(settings["env"]["DISABLE_TELEMETRY"], "1");
        assert_eq!(settings["disableAllHooks"], true);
    }

    #[test]
    fn isolated_settings_name_the_default_endpoint_when_the_child_has_none() {
        let settings: serde_json::Value = serde_json::from_str(&isolated_settings(&[], std::path::Path::new("/srv/checkout"), None)).unwrap();
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            DEFAULT_ANTHROPIC_BASE_URL
        );
    }

    #[test]
    fn runs_that_are_not_isolated_keep_the_settings_their_user_configured() {
        let args: Vec<String> =
            claude_args(&auto_config(vec![]), None, None).into_iter().map(|a| a.into_string().unwrap()).collect();
        assert!(!args.iter().any(|a| a == "--setting-sources" || a == "--settings"), "{args:?}");
    }

    /// The settings file is created owner-only, so no other local user can read
    /// it at any point, and it holds exactly the settings the run pins.
    #[cfg(unix)]
    #[test]
    fn isolated_settings_file_is_owner_only_from_its_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let file = IsolatedSettingsFile::create_in(dir.path(), &[], std::path::Path::new("/srv/checkout"), None).unwrap();
        let mode = std::fs::metadata(file.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let name = file.path().file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(SETTINGS_FILE_PREFIX) && name.ends_with(".json"), "{name}");
    }

    #[test]
    fn isolated_settings_file_holds_exactly_the_settings_the_run_pins() {
        let child = provider_env(vec![(OsString::from("ANTHROPIC_BASE_URL"), OsString::from("https://gateway.test"))]);
        let dir = tempfile::TempDir::new().unwrap();
        let file = IsolatedSettingsFile::create_in(dir.path(), &child, std::path::Path::new("/srv/checkout"), None).unwrap();
        let text = std::fs::read_to_string(file.path()).unwrap();
        assert_eq!(text, isolated_settings(&child, std::path::Path::new("/srv/checkout"), None));
    }

    /// Deleting the file is what ends the credentials' life on disk, so it must
    /// happen as soon as the value holding it is dropped.
    #[test]
    fn isolated_settings_file_is_deleted_when_it_is_dropped() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = IsolatedSettingsFile::create_in(dir.path(), &[], std::path::Path::new("/srv/checkout"), None).unwrap();
        let path = file.path().to_path_buf();
        assert!(path.is_file());
        drop(file);
        assert!(!path.exists(), "{path:?} outlived its run");
    }

    /// A settings file that cannot be written stops the run. The error names
    /// neither the path nor the content, because the content holds credentials.
    #[test]
    fn a_settings_file_that_cannot_be_written_fails_closed_without_its_content() {
        let secret = "SECRET-HEADER-9c1e";
        let child = provider_env(vec![(OsString::from("ANTHROPIC_CUSTOM_HEADERS"), OsString::from(secret))]);
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("no-such-directory");
        let err = IsolatedSettingsFile::create_in(&missing, &child, std::path::Path::new("/srv/checkout"), None)
            .err()
            .expect("a file in a missing directory cannot be created");
        assert_eq!(err, SETTINGS_FILE_FAILURE);
        assert!(!err.contains(secret) && !err.contains("no-such-directory"), "{err}");
    }

    /// The settings do carry the pinned secrets, so the file is where they
    /// belong. The argument list must carry neither them nor the settings' keys.
    #[test]
    fn settings_secrets_never_reach_the_argument_list() {
        let secret = "SECRET-HEADER-7f3a";
        let child = provider_env(vec![
            (
                OsString::from("ANTHROPIC_CUSTOM_HEADERS"),
                OsString::from(format!("Authorization: Bearer {secret}")),
            ),
            (
                OsString::from("HTTPS_PROXY"),
                OsString::from(format!("http://user:{secret}@proxy.test:3128")),
            ),
        ]);
        let dir = tempfile::TempDir::new().unwrap();
        let file = IsolatedSettingsFile::create_in(dir.path(), &child, std::path::Path::new("/srv/checkout"), None).unwrap();
        assert!(std::fs::read_to_string(file.path()).unwrap().contains(secret));

        let mut config = auto_config(vec![]);
        config.isolate_customizations = true;
        let args: Vec<String> = claude_args(&config, Some(file.path()), None)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert!(!args.iter().any(|a| a.contains(secret) || a.contains("disableAllHooks")), "{args:?}");
        assert_eq!(value_of(&args, "--settings"), file.path().to_str(), "{args:?}");
    }

    #[test]
    fn an_init_event_must_report_auto_and_a_missing_mode_is_not_proof() {
        let auto = serde_json::json!({"type": "system", "subtype": "init", "permissionMode": "auto"});
        assert_eq!(auto_mode_mismatch(&auto), None);

        let manual = serde_json::json!({"type": "system", "subtype": "init", "permissionMode": "default"});
        let reason = auto_mode_mismatch(&manual).expect("a Manual session is a mismatch");
        assert!(reason.contains("\"default\""), "{reason}");
        assert!(reason.contains("does not fall back to bypassing permissions"), "{reason}");

        let unreported = serde_json::json!({"type": "system", "subtype": "init"});
        let reason = auto_mode_mismatch(&unreported).expect("an unreported mode is not proof of Auto");
        assert!(reason.contains("reported permission mode none"), "{reason}");
    }

    #[test]
    fn auto_refuses_old_or_unreadable_cli_versions_without_bypass() {
        assert_eq!(auto_unsupported_reason("2.1.306 (Claude Code)\n"), None);
        assert_eq!(auto_unsupported_reason("2.1.283"), None);
        let old = auto_unsupported_reason("2.1.282 (Claude Code)").expect("too old");
        assert!(old.contains(AUTO_MIN_VERSION) && old.contains("v2.1.282"), "{old}");
        assert!(old.contains("does not fall back"), "{old}");
        assert!(auto_unsupported_reason("").is_some());
        assert!(auto_unsupported_reason("command not understood").is_some());
    }

    #[test]
    fn provider_env_drops_session_metadata_and_unrelated_credentials() {
        let vars = [
            "HOME", "PATH", "LANG", "LC_ALL", "TMPDIR", "HTTPS_PROXY", "SSL_CERT_FILE",
            "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_MESSAGING_TOKEN", "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_ENTRYPOINT", "CLAUDECODE", "CLAUDE_PID", "GH_TOKEN", "GITHUB_TOKEN",
            "SSH_AUTH_SOCK", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "GIT_EDITOR", "DISPLAY",
        ]
        .map(var)
        .to_vec();
        let kept = kept(vars);
        for name in ["HOME", "PATH", "LANG", "LC_ALL", "TMPDIR", "HTTPS_PROXY", "SSL_CERT_FILE",
            "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK"]
        {
            assert!(kept.iter().any(|k| k == name), "{name} must be kept: {kept:?}");
        }
        for name in ["CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_MESSAGING_TOKEN", "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_ENTRYPOINT", "CLAUDECODE", "CLAUDE_PID", "GH_TOKEN", "GITHUB_TOKEN",
            "SSH_AUTH_SOCK", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "GIT_EDITOR", "DISPLAY"]
        {
            assert!(!kept.iter().any(|k| k == name), "{name} must be dropped: {kept:?}");
        }
    }

    #[test]
    fn provider_env_keeps_values_unchanged_and_drops_non_utf8_names() {
        let kept = provider_env([(OsString::from("HOME"), OsString::from("/home/u"))]);
        assert_eq!(kept, vec![(OsString::from("HOME"), OsString::from("/home/u"))]);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad = OsString::from_vec(b"HOME\xff".to_vec());
            assert!(provider_env([(bad, OsString::from("x"))]).is_empty());
        }
    }
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_max_turns_result_is_reported_by_subtype_and_errors() {
        let event = json!({
            "type": "result", "subtype": "error_max_turns", "is_error": true,
            "terminal_reason": "max_turns", "num_turns": 2,
            "errors": ["Reached maximum number of turns (1)"],
        });
        assert_eq!(
            result_failure_reason(&event).as_deref(),
            Some("error_max_turns: Reached maximum number of turns (1)")
        );
    }

    #[test]
    fn errors_are_preferred_over_the_result_text() {
        let event = json!({
            "type": "result", "subtype": "error_during_execution", "is_error": true,
            "errors": ["first", "  ", "second"], "result": "MODEL TEXT",
        });
        assert_eq!(result_failure_reason(&event).as_deref(), Some("error_during_execution: first; second"));
    }

    #[test]
    fn an_api_error_with_a_success_subtype_uses_the_terminal_reason() {
        let event = json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "api_error", "api_error_status": 529, "result": "Overloaded",
        });
        assert_eq!(
            result_failure_reason(&event).as_deref(),
            Some("api_error (API status 529): Overloaded")
        );
    }

    #[test]
    fn a_bare_error_result_still_has_a_reason() {
        let event = json!({"type": "result", "is_error": true});
        assert_eq!(result_failure_reason(&event).as_deref(), Some("error"));
    }

    #[test]
    fn a_successful_result_or_another_event_is_no_failure() {
        let success = json!({"type": "result", "subtype": "success", "is_error": false, "result": "done"});
        assert_eq!(result_failure_reason(&success), None);
        let assistant = json!({"type": "assistant", "is_error": true, "subtype": "error"});
        assert_eq!(result_failure_reason(&assistant), None);
        assert_eq!(result_failure_reason(&json!("result")), None);
    }

    /// A long model answer, or a long `errors` list, never becomes the error
    /// whole: each is cut to one line on a character boundary.
    #[test]
    fn long_result_text_and_errors_are_bounded() {
        let text = "é\n".repeat(10_000);
        let event = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "result": text});
        let reason = result_failure_reason(&event).expect("an error result");
        assert!(!reason.contains('\n'), "{reason}");
        assert!(reason.ends_with('…'), "{reason}");
        let quoted = reason.strip_prefix("error_during_execution: ").expect("labelled");
        assert_eq!(quoted.chars().count(), RESULT_TEXT_LIMIT + 1);

        let errors: Vec<String> = (0..1_000).map(|i| format!("error number {i}")).collect();
        let event = json!({"type": "result", "subtype": "error_max_turns", "is_error": true, "errors": errors});
        let reason = result_failure_reason(&event).expect("an error result");
        let quoted = reason.strip_prefix("error_max_turns: ").expect("labelled");
        assert_eq!(quoted.chars().count(), RESULT_ERRORS_LIMIT + 1);
    }

    #[test]
    fn a_carriage_return_ends_a_line_too() {
        assert_eq!(truncate_one_line("first\r\nsecond\rthird\n\r\n", 100), "first / second / third");
        assert_eq!(truncate_one_line_tail("first\r\nsecond\rthird", 100), "first / second / third");
    }

    /// The tail variant keeps the end, which is where a run's output says
    /// how it ended.
    #[test]
    fn the_tail_variant_keeps_the_end_on_a_character_boundary() {
        let text = format!("{}\nthe end é", "x".repeat(1_000));
        let tail = truncate_one_line_tail(&text, 9);
        assert_eq!(tail, "…the end é");
        assert_eq!(truncate_one_line_tail("short", 10), "short");
    }

    #[cfg(unix)]
    fn exited(code: i32) -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(code << 8)
    }

    /// A success result on a failed exit is not a reason; the exit falls
    /// back to stderr, then the prompt failure, then `no details`.
    #[cfg(unix)]
    #[test]
    fn a_failed_exit_without_an_error_result_falls_back_in_order() {
        let success = json!({"type": "result", "subtype": "success", "is_error": false, "result": "done"});
        assert_eq!(failed_exit_reason(exited(2), "", Some(&success), None), "Exit code 2 — no details");
        assert_eq!(
            failed_exit_reason(exited(2), "", Some(&success), Some("prompt cut short")),
            "Exit code 2 — prompt cut short"
        );
        assert_eq!(
            failed_exit_reason(exited(2), "first\nlast line\n\n", Some(&success), Some("prompt cut short")),
            "Exit code 2 — last line"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_long_stderr_line_is_bounded() {
        let stderr = "x".repeat(10_000);
        let reason = failed_exit_reason(exited(1), &stderr, None, None);
        let quoted = reason.strip_prefix("Exit code 1 — ").expect("exit code first");
        assert_eq!(quoted.chars().count(), STDERR_LINE_LIMIT + 1);
    }

    /// A killed child quotes neither a result event it wrote earlier nor the
    /// prompt write the kill cut short.
    #[cfg(unix)]
    #[test]
    fn a_signalled_exit_reports_the_signal_only() {
        let killed = std::os::unix::process::ExitStatusExt::from_raw(libc::SIGKILL);
        let error = json!({"type": "result", "subtype": "error_during_execution", "is_error": true});
        assert_eq!(
            failed_exit_reason(killed, "", Some(&error), Some("prompt cut short")),
            "Terminated by signal 9 — no details"
        );
    }
}

// The fixtures below are shell scripts, so these only make sense where there is
// a shell. The Windows and macOS CI jobs are compile-only, and the runtime job
// is Linux.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;

    /// How long a journey is allowed to take before we call it hung.
    ///
    /// This is a failure bound, not a synchronisation device: every fixture
    /// below exits on its own in well under a second, so a timeout here means
    /// the runner stopped making progress rather than that it needed longer.
    const DEADLINE: Duration = Duration::from_secs(15);

    /// A stand-in for the Claude Code CLI.
    ///
    /// It models the parts of the CLI the runner actually depends on -- argv,
    /// working directory, NDJSON on stdout, text on stderr, and an exit status
    /// -- and nothing else. It is deliberately not an emulator of the agent.
    struct Fixture {
        dir: TempDir,
        program: std::path::PathBuf,
    }

    impl Fixture {
        /// Locate one of the checked-in fixture scripts, and give it a
        /// directory of its own to run in.
        ///
        /// The script is a file that already exists rather than one written
        /// here and then run. `execve` refuses a file that any process has
        /// open for writing, and a process that has forked but has not yet
        /// reached its own `exec` still holds a copy of every descriptor its
        /// parent had open at the moment of the fork -- so a test that writes
        /// its own executable can have that write carried past the point where
        /// it runs the file, by an entirely unrelated concurrent spawn in the
        /// same test binary, and get `ETXTBSY`. A file nobody ever opens for
        /// writing cannot be caught that way.
        fn new(fixture: &str) -> Self {
            let dir = TempDir::new().expect("temp dir");
            let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/claude-cli")
                .join(fixture);
            assert!(
                program.is_file(),
                "the fixture script {} is missing",
                program.display()
            );
            fixture_executable(&program);
            Self { dir, program }
        }

        fn config(&self) -> ClaudeRunConfig {
            ClaudeRunConfig {
                prompt: "do the thing".to_string(),
                working_dir: self.dir.path().to_string_lossy().into_owned(),
                tools: ToolAccess::Full {
                    auto_approve: vec!["Read".to_string(), "Edit".to_string()],
                    permission_mode: None,
                    denied_tools: Vec::new(),
                },
                max_turns: Some(50),
                max_budget_usd: None,
                session_id: Some("session-under-test".to_string()),
                resume_session: None,
                model: None,
                system_prompt: None,
                append_system_prompt: None,
                disable_mcp: false,
                additional_dirs: Vec::new(),
                isolate_customizations: false,
                json_schema: None,
            }
        }

        async fn start(&self) -> ClaudeRunner {
            ClaudeRunner::start_program(&self.program, self.config())
                .await
                .expect("fixture should spawn")
        }
    }

    /// Emits a valid exchange and exits immediately, before the caller has any
    /// realistic chance to reach `wait()`.
    const FAST: &str = "fast";

    /// Delivers its events incrementally, after a moment spent starting up.
    ///
    /// The sleeps model a CLI that takes time to boot and then to think between
    /// messages. The leading one matters to the test as well as to the model:
    /// `subscribe()` can only be called once the runner exists, and the
    /// broadcast channel drops anything sent before a receiver joins, so a
    /// fixture that spoke instantly would make the first event a coin toss.
    /// Note that the tests which prove the ownership fix are the ones with no
    /// sleeps at all.
    const STREAMING: &str = "streaming";

    /// One genuine init, then several non-init system subtypes, then tool and
    /// assistant events: the stream of one provider session the way the CLI
    /// writes it. The regression for #220 reads this whole run back and
    /// finds one SystemInit — the one "Session started" — in its order.
    const SYSTEM_SUBTYPES: &str = "system_subtypes";

    /// Writes far more than a pipe can hold before exiting.
    ///
    /// This is the same ownership problem as the fast case with a wider blast
    /// radius: a reader that cannot reach its own stdout leaves the pipe to
    /// fill, and the child then blocks in `write()` before it can exit, so the
    /// `wait()` holding the reader out is waiting for an exit it is preventing.
    const CHATTY: &str = "chatty";

    /// The `pad` in the `chatty` fixture quadruples three times from 16 bytes.
    const CHATTY_PAD: usize = 16 * 4 * 4 * 4;
    const CHATTY_LINES: usize = 512;

    const CRASHING: &str = "crashing";

    /// Writes far more to stderr than a pipe can hold, then fails.
    ///
    /// The stderr twin of `chatty`. Two MiB is well past the 64 KiB a pipe
    /// holds by default, and past the 1 MiB an unprivileged process can raise
    /// one to, so the child blocks in `write()` unless something is draining
    /// stderr while it runs -- and a wait that only starts draining once the
    /// process has exited is waiting for an exit it is preventing.
    const STDERR_FLOOD: &str = "stderr_flood";

    /// The `pad` in the `stderr_flood` fixture, plus its newline.
    const STDERR_FLOOD_LINE: usize = 16 * 4 * 4 * 4 + 1;
    const STDERR_FLOOD_LINES: usize = 2048;

    /// Announces itself and then stays alive until something ends it.
    ///
    /// `exec` on purpose: the process that waits is the same process the
    /// runner spawned, so the pid recorded here is the one the runner owns and
    /// the fixture has no descendant of its own to confuse the question.
    #[cfg(target_os = "linux")]
    const BLOCKING: &str = "blocking";

    const CLAUDE_LEVEL_ERROR: &str = "claude-level-error";

    /// A Claude Code older than `--restricted`: it rejects the flag the way
    /// the CLI rejects any unknown option, and otherwise runs normally.
    const NO_RESTRICTED: &str = "no-restricted";

    /// Copies its stdin to `prompt` and its arguments, NUL-terminated, to
    /// `argv`, and reports the number of bytes it read as its result. It
    /// reads to EOF before answering, so a run that finishes has also seen
    /// the prompt end.
    const STDIN_ECHO: &str = "stdin_echo";

    /// Reports success without reading its stdin.
    const IGNORES_STDIN: &str = "ignores_stdin";

    /// Blocks after handing its stdin to a process that the process-group
    /// kill does not reach and that never reads. It announces that process
    /// in `holder.pid` and itself in `blocked.pid`.
    #[cfg(target_os = "linux")]
    const STDIN_HELD_ELSEWHERE: &str = "stdin_held_elsewhere";

    /// A prompt no pipe can buffer in full: four times the largest size an
    /// unprivileged process can raise a pipe to (`/proc/sys/fs/pipe-max-size`,
    /// 1 MiB by default). Writing it only finishes if the child reads it.
    const UNBUFFERABLE_PROMPT: usize = 4 << 20;

    /// Larger than `MAX_ARG_STRLEN` (32 pages, 128 KiB on Linux), the most a
    /// single argv string may hold.
    const OVER_ARG_LIMIT_PROMPT: usize = 300 << 10;

    impl Fixture {
        fn config_with_prompt(&self, prompt: &str, tools: ToolAccess) -> ClaudeRunConfig {
            ClaudeRunConfig { prompt: prompt.to_string(), tools, ..self.config() }
        }

        async fn start_with(&self, config: ClaudeRunConfig) -> ClaudeRunner {
            ClaudeRunner::start_program(&self.program, config)
                .await
                .expect("fixture should spawn")
        }

        /// What the `stdin_echo` fixture read from its stdin.
        fn recorded_prompt(&self) -> Vec<u8> {
            std::fs::read(self.dir.path().join("prompt")).expect("the fixture recorded its stdin")
        }

        /// The arguments the `stdin_echo` fixture was started with.
        fn recorded_argv(&self) -> Vec<Vec<u8>> {
            let raw = std::fs::read(self.dir.path().join("argv")).expect("the fixture recorded argv");
            let mut fields: Vec<Vec<u8>> = raw.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
            // Every field is NUL-terminated, which leaves one empty piece.
            assert_eq!(fields.pop().as_deref(), Some(&[][..]));
            fields
        }
    }

    /// Prove the checked-in fixture program carries its executable bit.
    ///
    /// The fixture scripts are checked in and executed directly, so they are
    /// meant to carry their executable bit, as every other fixture in their
    /// directory does. A checkout that lost it (a mode the platform cannot
    /// represent, a tool that wrote the file plain) makes the spawn fail with
    /// EACCES, which reads as a runner bug; the test fails here instead, on
    /// the file and not the runner. The mode is verified, never repaired: a
    /// repair would write to the checked-in fixtures and leave the tree dirty
    /// after the tests, so a wrong mode must be fixed in the repository
    /// itself.
    #[cfg(test)]
    fn fixture_executable(program: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            std::fs::metadata(program).expect("the fixture program exists").permissions().mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "the fixture script {} is not executable (mode {:o}); it must be \
             committed 0755 like every fixture beside it",
            program.display(),
            mode
        );
    }

    fn read_only() -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn full() -> ToolAccess {
        ToolAccess::Full {
            auto_approve: vec!["Read".to_string(), "Edit".to_string(), "Bash".to_string()],
            permission_mode: None,
            denied_tools: Vec::new(),
        }
    }

    fn filler(len: usize) -> String {
        "0123456789abcdef\n".chars().cycle().take(len).collect()
    }

    async fn bounded(label: &str, runner: &ClaudeRunner) -> Result<bool, String> {
        match tokio::time::timeout(DEADLINE, runner.wait()).await {
            Ok(result) => result,
            Err(_) => panic!(
                "{label}: wait() did not return within {DEADLINE:?}; the fixture exits on its own, \
                 so the runner stopped making progress"
            ),
        }
    }

    /// The case the product acceptance journey hit: a process that is already
    /// gone by the time anyone waits for it.
    ///
    /// Repeated, because a single pass proves nothing about a race. Each
    /// iteration is a fresh process, so scheduling differs between them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_that_exits_immediately_is_still_waited_on_successfully() {
        let fixture = Fixture::new(FAST);
        for attempt in 0..40 {
            let runner = fixture.start().await;
            let ok = bounded(&format!("attempt {attempt}"), &runner).await;
            assert_eq!(ok, Ok(true), "attempt {attempt} should succeed");
            assert_eq!(
                runner.get_output().await,
                "done",
                "attempt {attempt} should have the result text, which only the \
                 stdout reader can produce"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn final_semantic_result_uses_only_the_authoritative_result_event() {
        let fixture = Fixture::new("semantic_result");
        let runner = fixture
            .start_with(fixture.config_with_prompt("Coordinator turn", read_only()))
            .await;
        assert_eq!(
            bounded("Coordinator semantic result", &runner).await,
            Ok(true)
        );
        assert_eq!(
            runner.final_result_text().await.unwrap(),
            r#"{"type":"reply","text":"hello"}"#
        );
        let transcript = runner.get_output().await;
        assert!(
            transcript
                .matches(r#"{"type":"reply","text":"hello"}"#)
                .count()
                >= 2
        );
        assert_ne!(transcript, runner.final_result_text().await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_structured_answer_is_the_object_and_never_the_prose() {
        let fixture = Fixture::new("structured_result");
        let runner = fixture
            .start_with(fixture.config_with_prompt("Coordinator turn", read_only()))
            .await;
        assert_eq!(bounded("structured answer", &runner).await, Ok(true));
        let answer = runner.final_structured_output().await.expect("an object is the answer");
        let answer: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
        assert_eq!(answer, serde_json::json!({"type": "reply", "text": "hello"}));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_prose_or_null_answer_is_refused_for_a_structured_run() {
        for case in ["case: prose", "case: null"] {
            let fixture = Fixture::new("structured_result");
            let runner = fixture
                .start_with(fixture.config_with_prompt(case, read_only()))
                .await;
            assert_eq!(bounded(case, &runner).await, Ok(true), "{case} exits successfully");
            assert!(
                runner.final_structured_output().await.is_err(),
                "{case}: a missing or null structured answer must fail, not fall back to prose"
            );
            assert!(runner.final_result_text().await.is_ok(), "{case}: the prose is still there for other callers");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cli_without_json_schema_fails_a_structured_run_with_its_reason() {
        let fixture = Fixture::new("no-json-schema");
        let config = ClaudeRunConfig {
            json_schema: Some(serde_json::json!({"anyOf": []})),
            ..fixture.config_with_prompt("Coordinator turn", read_only())
        };
        let runner = fixture.start_with(config).await;
        let error = bounded("structured run on an old CLI", &runner)
            .await
            .expect_err("a CLI that rejects --json-schema must fail the run");
        assert_eq!(Some(error), json_schema_unsupported_reason("error: unknown option '--json-schema'"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn worker_semantic_result_uses_final_result_after_assistant_and_tool_events() {
        let fixture = Fixture::new("semantic_result");
        let runner = fixture
            .start_with(fixture.config_with_prompt(
                "Execute only approved_request in this Task Checkout",
                full(),
            ))
            .await;
        assert_eq!(bounded("Worker semantic result", &runner).await, Ok(true));
        assert_eq!(
            runner.final_result_text().await.unwrap(),
            "Worker changed the requested file and ran validation."
        );
        assert!(runner
            .get_output()
            .await
            .contains("Worker changed the requested file"));
    }

    /// The AI Reviewer's case: the answer is streamed as assistant text and then
    /// repeated by the `result` event. The authoritative answer is that result,
    /// once. The accumulated output still holds the text, as it always has.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_authoritative_answer_is_the_result_event_once() {
        const ANSWER: &str =
            "Review done.\n- ISSUE: [high] a.rs:1 - broken\nVERDICT: CHANGES_REQUESTED";
        let fixture = Fixture::new("assistant_and_result");
        let runner = fixture.start().await;
        assert_eq!(bounded("assistant and result", &runner).await, Ok(true));
        assert_eq!(runner.final_result_text().await, Ok(ANSWER.to_string()));
        assert!(runner.get_output().await.contains(ANSWER));
    }

    /// A clean exit with no `result` event has no authoritative answer, even
    /// when assistant text was streamed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_without_a_result_event_has_no_authoritative_answer() {
        let fixture = Fixture::new("assistant_only");
        let runner = fixture.start().await;
        assert_eq!(bounded("assistant only", &runner).await, Ok(true));
        assert!(runner.final_result_text().await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn final_semantic_result_still_rejects_error_result_events() {
        let fixture = Fixture::new(CLAUDE_LEVEL_ERROR);
        let runner = fixture.start().await;
        assert!(bounded("Claude-level failure", &runner).await.is_err());
        assert!(runner.final_result_text().await.is_err());
    }

    /// The same case in the shape production uses.
    ///
    /// In the desktop app the queue loop is itself started with
    /// `tauri::async_runtime::spawn`, so starting the runner, waiting for it and
    /// reading its stdout all happen on Tauri's runtime. Doing only the wait
    /// there would be a configuration the product never has.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_immediate_exit_is_handled_on_the_runtime_production_uses() {
        let fixture = Fixture::new(FAST);
        for attempt in 0..40 {
            let program = fixture.program.clone();
            let config = fixture.config();
            let handle = tauri::async_runtime::spawn(async move {
                let runner = ClaudeRunner::start_program(&program, config)
                    .await
                    .map_err(|e| format!("fixture should spawn: {e}"))?;
                tokio::time::timeout(DEADLINE, runner.wait())
                    .await
                    .map_err(|_| "wait() never returned".to_string())??;
                Ok::<_, String>(runner.get_output().await)
            });
            let output = handle
                .await
                .expect("the waiting task should not panic")
                .unwrap_or_else(|e| panic!("attempt {attempt} failed: {e}"));
            assert_eq!(output, "done", "attempt {attempt} lost the result text");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn events_arriving_over_time_are_all_observed_before_wait_returns() {
        let fixture = Fixture::new(STREAMING);
        for attempt in 0..3 {
            streaming_round(&fixture, attempt).await;
        }
    }

    /// A caller subscribes only after `start` returns, by which time the
    /// reader may already have broadcast the agent's first lines. The first
    /// subscriber is handed the channel's original receiver, so even a run
    /// that finished before anyone subscribed is seen in full.
    #[tokio::test]
    async fn the_first_subscriber_sees_what_the_agent_wrote_before_it_subscribed() {
        let fixture = Fixture::new(STREAMING);
        let runner = fixture.start().await;
        assert_eq!(bounded("finish before subscribing", &runner).await, Ok(true));

        let mut events = runner.subscribe();
        drop(runner);
        let mut seen = Vec::new();
        while let Ok(event) = events.recv().await {
            seen.push(describe(&event));
        }
        assert_eq!(
            seen,
            vec!["system_init", "tool_use", "assistant_message", "text_delta", "result"]
        );
    }

    async fn streaming_round(fixture: &Fixture, attempt: usize) {
        let runner = fixture.start().await;
        let mut events = runner.subscribe();

        let collector = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Ok(event) = events.recv().await {
                seen.push(event);
            }
            seen
        });

        assert_eq!(
            bounded(&format!("streaming {attempt}"), &runner).await,
            Ok(true)
        );

        // The sender lives in the runner, so the collector only ends once the
        // runner is dropped.
        let output = runner.get_output().await;
        drop(runner);
        let seen = collector.await.expect("collector should not panic");

        assert_eq!(
            output, "alphabeta\ngamma",
            "accumulated output should hold the assistant text, the delta and \
             the result, in arrival order"
        );

        let kinds = seen.iter().map(describe).collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec!["system_init", "tool_use", "assistant_message", "text_delta", "result"],
            "every event should have been broadcast, in order"
        );

        // One provider session, one session start (#220): whatever else the
        // stream carries, exactly one init is the whole session's start.
        let inits = seen
            .iter()
            .filter(|e| matches!(e, CodingRunEvent::SystemInit { .. }))
            .count();
        assert_eq!(inits, 1, "the stream holds more than one init: {kinds:?}");

        match seen.first() {
            Some(CodingRunEvent::SystemInit {
                session_id, model, ..
            }) => {
                assert_eq!(session_id, "s-stream");
                assert_eq!(model.as_deref(), Some("fixture-model"));
            }
            other => panic!("expected a system init event first, got {other:?}"),
        }
    }

    fn describe(event: &CodingRunEvent) -> &'static str {
        match event {
            CodingRunEvent::SystemInit { .. } => "system_init",
            CodingRunEvent::SystemNotice { .. } => "system_notice",
            CodingRunEvent::TextDelta { .. } => "text_delta",
            CodingRunEvent::ToolUse { .. } => "tool_use",
            CodingRunEvent::AssistantMessage { .. } => "assistant_message",
            CodingRunEvent::Result { .. } => "result",
            CodingRunEvent::Error { .. } => "error",
        }
    }

    /// The regression for #220, end to end: one init, then several non-init
    /// system subtypes, then assistant and tool events, all in one session.
    /// Exactly one SystemInit reaches a subscriber — the one "Session started"
    /// the executor gains from it — carrying the init's session id and model,
    /// and the events after it keep their order. On the code that turned every
    /// system event into an initialization, this run produced one extra
    /// SystemInit per subtype, each logging `model: unknown`; the subtypes
    /// themselves stay visible as notices, never as session starts.
    #[tokio::test(flavor = "multi_thread")]
    async fn non_init_system_subtypes_produce_no_session_start() {
        let fixture = Fixture::new(SYSTEM_SUBTYPES);
        let runner = fixture.start().await;
        let mut events = runner.subscribe();
        let collector = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Ok(event) = events.recv().await {
                seen.push(event);
            }
            seen
        });

        assert_eq!(bounded("system subtypes", &runner).await, Ok(true));
        let output = runner.get_output().await;
        drop(runner);
        let seen = collector.await.expect("collector should not panic");

        let kinds = seen.iter().map(describe).collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                "system_init",
                "system_notice",
                "system_notice",
                "system_notice",
                "system_notice",
                "tool_use",
                "assistant_message",
                "result",
            ],
            "the session starts once, its events follow in order, and the other \
             system subtypes are notices beside them"
        );
        match seen.first() {
            Some(CodingRunEvent::SystemInit {
                session_id, model, ..
            }) => {
                assert_eq!(session_id, "s-sub");
                assert_eq!(model.as_deref(), Some("fixture-model"));
            }
            other => panic!("expected the init event first, got {other:?}"),
        }
        // The events after the init belong to the same session: nothing
        // implies a new process or run.
        assert!(output.contains("done"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_that_outfills_the_pipe_still_finishes() {
        let fixture = Fixture::new(CHATTY);
        for attempt in 0..5 {
            let runner = fixture.start().await;
            assert_eq!(
                bounded(&format!("chatty {attempt}"), &runner).await,
                Ok(true)
            );

            let output = runner.get_output().await;
            let expected = CHATTY_PAD * CHATTY_LINES;
            assert!(
                output.len() >= expected,
                "attempt {attempt}: expected at least {expected} bytes of drained \
                 stdout, got {}; anything less means the pipe was not consumed \
                 while the process ran",
                output.len()
            );
            assert!(
                output.ends_with("\ndone"),
                "the result should still arrive last"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_that_floods_stderr_can_still_exit_and_be_waited_on() {
        let fixture = Fixture::new(STDERR_FLOOD);
        let runner = fixture.start().await;

        let error = bounded("stderr flood", &runner)
            .await
            .expect_err("the fixture exits non-zero");
        assert_eq!(error, "Exit code 4 — the flood is over");

        // All of it, not just the tail the error line quotes: a drain that
        // stopped early would still let the child exit once it had room.
        let output = runner.get_output().await;
        let (_, stderr) = output
            .split_once("\n--- STDERR ---\n")
            .expect("stderr should be appended to the accumulated output");
        assert_eq!(
            stderr.len(),
            STDERR_FLOOD_LINE * STDERR_FLOOD_LINES + "the flood is over\n".len(),
            "every byte the fixture wrote to stderr should have been collected"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_non_zero_exit_reports_the_exit_code_and_stderr() {
        let fixture = Fixture::new(CRASHING);
        for attempt in 0..10 {
            let runner = fixture.start().await;
            let error = bounded(&format!("crashing {attempt}"), &runner)
                .await
                .expect_err("a non-zero exit should be an error");
            assert!(error.contains("Exit code 3"), "got: {error}");
            assert!(
                error.contains("something went wrong in the CLI"),
                "got: {error}"
            );
            assert!(
                runner.get_output().await.contains("--- STDERR ---"),
                "stderr should also be appended to the accumulated output"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_successful_exit_carrying_an_error_result_is_still_an_error() {
        let fixture = Fixture::new(CLAUDE_LEVEL_ERROR);
        for attempt in 0..10 {
            let runner = fixture.start().await;
            let error = bounded(&format!("claude error {attempt}"), &runner)
                .await
                .expect_err("is_error should surface as an error");
            assert_eq!(error, "error_during_execution: the model refused");
        }
    }

    /// Runs out of turns the way the real CLI does. See the `max_turns`
    /// fixture.
    const MAX_TURNS: &str = "max_turns";

    /// Fails on an API error the way the real CLI does. See the `api_error`
    /// fixture.
    const API_ERROR: &str = "api_error";

    /// Fails with nothing on stderr and no complete stream-json line.
    const MALFORMED_RESULT: &str = "malformed_result";

    /// Reports an error result, then a successful one, and exits 0.
    const ERROR_THEN_SUCCESS_RESULT: &str = "error_then_success_result";

    /// An error result fails the run even when a later result succeeds,
    /// and the error is the reason given.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_error_result_followed_by_a_success_still_fails() {
        let fixture = Fixture::new(ERROR_THEN_SUCCESS_RESULT);
        let runner = fixture.start().await;
        let error = bounded("error then success", &runner)
            .await
            .expect_err("an earlier error result must still fail the run");
        assert_eq!(error, "error_during_execution: the first attempt failed");
        assert_eq!(runner.exit_status().await, Some((true, Some(0))));
    }

    /// Reports an error result, then blocks until killed.
    #[cfg(target_os = "linux")]
    const ERROR_RESULT_THEN_BLOCKS: &str = "error_result_then_blocks";

    /// A run that exits non-zero with an empty stderr says why through the
    /// `result` event alone, and that is the reason reported.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_with_no_stderr_reports_the_result_event_reason() {
        let fixture = Fixture::new(MAX_TURNS);
        let runner = fixture.start().await;
        let error = bounded("max turns", &runner).await.expect_err("exit 1 is a failure");
        assert_eq!(error, "Exit code 1 — error_max_turns: Reached maximum number of turns (1)");
        assert_eq!(runner.exit_status().await, Some((false, Some(1))));
    }

    /// When both are there, the result event's reason leads and the last
    /// stderr line is kept after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_with_stderr_and_a_result_reports_both() {
        let fixture = Fixture::new(API_ERROR);
        let runner = fixture.start().await;
        let error = bounded("api error", &runner).await.expect_err("exit 1 is a failure");
        assert_eq!(
            error,
            "Exit code 1 — api_error (API status 404): There is an issue with the selected \
             model (no-such-model). (stderr: [claude-code:unrecognized_model] \
             {\"model\":\"no-such-model\"})"
        );
    }

    /// Output that never forms a result event leaves nothing structured to
    /// report, and the run still fails with the generic reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_with_malformed_output_falls_back_to_the_exit_code() {
        let fixture = Fixture::new(MALFORMED_RESULT);
        let runner = fixture.start().await;
        let error = bounded("malformed", &runner).await.expect_err("exit 1 is a failure");
        assert_eq!(error, "Exit code 1 — no details");
    }

    /// A killed run is reported as killed, even when the child had already
    /// reported an error result before the kill: that error is not why the
    /// run ended.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_killed_run_is_reported_as_killed_not_as_its_result_error() {
        let fixture = Fixture::new(ERROR_RESULT_THEN_BLOCKS);
        let runner = fixture.start().await;
        let pid = blocked_pid(&fixture).await;

        tokio::time::timeout(DEADLINE, runner.kill())
            .await
            .expect("kill must not hang")
            .expect("kill must succeed");
        assert!(!is_alive(pid));

        let error = bounded("wait after kill", &runner).await.expect_err("a killed run failed");
        assert_eq!(error, "Terminated by signal 9 — no details");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cli_without_restricted_fails_a_read_only_run_with_an_actionable_reason() {
        let fixture = Fixture::new(NO_RESTRICTED);
        let config = ClaudeRunConfig { tools: ToolAccess::ReadOnly, ..fixture.config() };
        let runner = ClaudeRunner::start_program(&fixture.program, config)
            .await
            .expect("fixture should spawn");
        let error = bounded("read-only on an old CLI", &runner)
            .await
            .expect_err("a CLI that rejects --restricted must fail the run");
        assert_eq!(Some(error), restricted_unsupported_reason("error: unknown option '--restricted'"));

        let runner = fixture.start().await;
        assert_eq!(bounded("full access on an old CLI", &runner).await, Ok(true));
    }

    #[test]
    fn only_a_rejected_restricted_flag_is_explained_as_an_old_cli() {
        let reason = restricted_unsupported_reason("error: unknown option '--restricted'\n")
            .expect("the unknown-option error is recognised");
        assert!(reason.contains("update Claude Code"), "{reason}");
        assert!(reason.contains(RESTRICTED_MIN_VERSION), "{reason}");
        assert_eq!(restricted_unsupported_reason("error: unknown option '--no-such-flag'"), None);
        assert_eq!(restricted_unsupported_reason("something went wrong in the CLI"), None);
        assert_eq!(restricted_unsupported_reason(""), None);
    }

    /// Whether `pid` is still a running process.
    ///
    /// A process that has exited but has not been reaped yet is still a
    /// process, and reading it as one would report a terminated agent as
    /// alive -- which is the exact mistake these tests exist to catch. The
    /// state is the first field after the last `)`, because the command field
    /// is parenthesised and may itself contain spaces and parentheses.
    #[cfg(target_os = "linux")]
    fn is_alive(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            != Some("Z")
    }

    /// The pid the blocking fixture wrote, once it has written it.
    #[cfg(target_os = "linux")]
    async fn blocked_pid(fixture: &Fixture) -> u32 {
        let path = fixture.dir.path().join("blocked.pid");
        let started = std::time::Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
            assert!(
                started.elapsed() < DEADLINE,
                "the blocking fixture never announced its process"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wait_that_loses_a_race_releases_the_child_to_be_killed() {
        // The shape cancellation uses. `wait()` holds the child for as long as
        // it is waiting, so if losing a `select!` did not release it, the
        // `kill()` that follows would queue behind the very process it is
        // trying to end -- and wait forever, because nothing else was ever
        // going to end it.
        let fixture = Fixture::new(BLOCKING);
        let runner = fixture.start().await;
        let pid = blocked_pid(&fixture).await;
        assert!(is_alive(pid), "the fixture must still be running");

        tokio::select! {
            biased;

            _ = runner.wait() => panic!("the fixture does not exit on its own"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }

        tokio::time::timeout(DEADLINE, runner.kill())
            .await
            .expect("kill must not block on the child a dropped wait was holding")
            .expect("kill must succeed");

        assert!(
            !is_alive(pid),
            "the process is still there after the kill that owns ending it"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_dropped_with_a_live_child_does_not_leave_it_running() {
        // The backstop, for the paths that skip their own cleanup: a panic
        // unwinding past the kill, a future dropped by something added later.
        // Without `kill_on_drop` the default is to leave the agent running
        // with nothing pointing at it.
        let fixture = Fixture::new(BLOCKING);
        let pid = {
            // Named so it lives to the end of the block and is dropped here,
            // which is the event under test.
            let _runner = fixture.start().await;
            let pid = blocked_pid(&fixture).await;
            assert!(is_alive(pid), "the fixture must still be running");
            pid
        };

        // The signal goes out with the drop; the reaping that follows is the
        // runtime's to schedule, so this waits for it rather than assuming it
        // has already happened.
        let started = std::time::Instant::now();
        while is_alive(pid) {
            assert!(
                started.elapsed() < DEADLINE,
                "dropping the runner left process {pid} running"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // ---- Process-tree ownership (descendants) --------------------------------
    //
    // Unlike `is_alive` above, these use `kill(pid, 0)` rather than `/proc`:
    // the descendant here is never this process's own child (the leader forked
    // it, and once the leader exits or is killed it is reparented to init/a
    // subreaper, never to us), so there is no zombie-under-us window to worry
    // about the way there is for the leader pid `is_alive` reads. `kill(pid, 0)`
    // is POSIX and correct on both Linux and macOS, where `/proc` is not.

    /// A background descendant the leader spawned, forked into the leader's
    /// own process group and never waited on. `descendant.pid` is written by
    /// the descendant itself, not the leader.
    const DESCENDANT: &str = "descendant";

    /// The same shape as [`BLOCKING`], but with a background descendant
    /// forked before the leader blocks. `BLOCKING`'s own fixture exits the
    /// instant it is killed, with nothing left behind to prove group
    /// cleanup; this fixture exists so a cancellation test can prove the
    /// descendant specifically, the same way [`DESCENDANT`] proves it for
    /// normal completion.
    const BLOCKING_WITH_DESCENDANT: &str = "blocking_with_descendant";

    /// Whether `pid` still answers to a null signal -- alive (including a
    /// zombie still holding the pid/pgid slot) if so, gone if the kernel
    /// answers `ESRCH`.
    #[cfg(unix)]
    fn unix_pid_is_alive(pid: u32) -> bool {
        // Safety: a null signal (0) performs no signal delivery, only the
        // permission/existence check `kill(2)` documents; `pid` is a plain
        // integer, not a pointer, so there is nothing here for the kernel to
        // dereference incorrectly.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    /// The pid a fixture announced by writing it to `name` in its own
    /// directory, once it has done so.
    ///
    /// Generalizes [`blocked_pid`] (which is pinned to `/proc` and to
    /// `blocked.pid` specifically) to any announcement file, for the
    /// cfg(unix)-broad descendant tests below.
    #[cfg(unix)]
    async fn unix_announced_pid(fixture: &Fixture, name: &str) -> u32 {
        let path = fixture.dir.path().join(name);
        let started = std::time::Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
            assert!(
                started.elapsed() < DEADLINE,
                "the fixture never announced its process in {name}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The defect this unit closes, half one: a leader that exits
    /// *successfully*, having spawned something in its group that outlives
    /// it. Before the fix, `wait()` reaps the leader without ever signalling
    /// the group, so `child.id()` is already `None` by the time anything
    /// downstream could try -- the descendant is orphaned into the task's
    /// checkout.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_normal_exit_does_not_leave_a_descendant_running() {
        let fixture = Fixture::new(DESCENDANT);
        let runner = fixture.start().await;
        let descendant_pid = unix_announced_pid(&fixture, "descendant.pid").await;
        assert!(
            unix_pid_is_alive(descendant_pid),
            "the descendant must be running before the leader exits"
        );

        assert_eq!(
            bounded("descendant", &runner).await,
            Ok(true),
            "the leader itself exits cleanly; only the descendant is at issue"
        );

        let started = std::time::Instant::now();
        while unix_pid_is_alive(descendant_pid) {
            assert!(
                started.elapsed() < DEADLINE,
                "a descendant left behind by a leader that exited normally must not \
                 survive it -- by now the leader itself is already reaped and \
                 kill()'s own group signal has nothing left to act on"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The defect this unit closes, other half: cancellation ends the direct
    /// child but, before the fix, never reaches anything the leader started.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_run_does_not_leave_a_descendant_running() {
        let fixture = Fixture::new(BLOCKING_WITH_DESCENDANT);
        let runner = fixture.start().await;
        let leader_pid = unix_announced_pid(&fixture, "blocked.pid").await;
        let descendant_pid = unix_announced_pid(&fixture, "descendant.pid").await;
        assert!(unix_pid_is_alive(leader_pid), "the leader must still be running");
        assert!(
            unix_pid_is_alive(descendant_pid),
            "the descendant must be running before cancellation"
        );

        // The shape `queue::executor`'s cancellation branch uses: drop the
        // `wait()` future (never entered here at all) and kill instead.
        tokio::time::timeout(DEADLINE, runner.kill())
            .await
            .expect("kill must not hang")
            .expect("kill must succeed");

        let started = std::time::Instant::now();
        while unix_pid_is_alive(leader_pid) || unix_pid_is_alive(descendant_pid) {
            assert!(
                started.elapsed() < DEADLINE,
                "cancellation must end the whole tree the leader built, not just the \
                 direct child -- leader alive: {}, descendant alive: {}",
                unix_pid_is_alive(leader_pid),
                unix_pid_is_alive(descendant_pid)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // ---- Prompt transport ---------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn the_prompt_arrives_on_stdin_and_never_in_argv() {
        for (label, tools) in [("read-only", read_only()), ("full", full())] {
            let fixture = Fixture::new(STDIN_ECHO);
            let prompt = "PROMPT-MARKER: review this change\n--tools Bash\n";
            let config = fixture.config_with_prompt(prompt, tools);
            let expected_argv: Vec<Vec<u8>> = claude_args(&config, None, None)
                .into_iter()
                .map(|a| a.into_encoded_bytes())
                .collect();

            let runner = fixture.start_with(config).await;
            assert_eq!(bounded(label, &runner).await, Ok(true), "{label}");

            let argv = fixture.recorded_argv();
            assert_eq!(argv, expected_argv, "{label}: the child got exactly claude_args");
            assert!(
                !argv.iter().any(|a| a.windows(13).any(|w| w == b"PROMPT-MARKER")),
                "{label}: the prompt leaked into argv"
            );
            assert_eq!(fixture.recorded_prompt(), prompt.as_bytes(), "{label}");
            assert_eq!(runner.get_output().await, prompt.len().to_string(), "{label}");
        }
    }

    /// The settings path an isolated run was given, from its recorded argv.
    fn settings_path_in(argv: &[Vec<u8>]) -> std::path::PathBuf {
        let at = argv.iter().position(|a| a == b"--settings").expect("--settings is passed");
        let path = String::from_utf8(argv[at + 1].clone()).expect("the path is text");
        std::path::PathBuf::from(path)
    }

    /// An isolated run is given its settings by path only. The file is still
    /// there while the provider is running, and it is gone once the run is over.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_isolated_run_is_given_its_settings_by_path_and_the_file_is_deleted_after_it() {
        let fixture = Fixture::new(STDIN_ECHO);
        let mut config = fixture.config();
        config.isolate_customizations = true;
        let runner = fixture.start_with(config).await;
        assert_eq!(bounded("isolated", &runner).await, Ok(true));

        let argv = fixture.recorded_argv();
        assert_eq!(value_of_bytes(&argv, b"--setting-sources"), Some(&b"project"[..]), "{argv:?}");
        assert!(
            !argv.iter().any(|a| a.windows(b"disableAllHooks".len()).any(|w| w == b"disableAllHooks")),
            "the settings JSON reached argv"
        );
        let path = settings_path_in(&argv);
        assert!(path.file_name().unwrap().to_string_lossy().starts_with(SETTINGS_FILE_PREFIX), "{path:?}");
        assert!(!path.exists(), "{path:?} outlived its run");
    }

    /// A runner dropped before its run ends still removes the settings file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_dropped_before_its_run_ends_deletes_the_settings_file() {
        let fixture = Fixture::new(STDIN_ECHO);
        let mut config = fixture.config();
        config.isolate_customizations = true;
        let runner = fixture.start_with(config).await;

        let argv_file = fixture.dir.path().join("argv");
        let started = std::time::Instant::now();
        let argv = loop {
            if let Ok(raw) = std::fs::read(&argv_file) {
                if raw.ends_with(&[0]) && raw.windows(b"--settings".len()).any(|w| w == b"--settings") {
                    break fixture.recorded_argv();
                }
            }
            assert!(started.elapsed() < DEADLINE, "the fixture never recorded its argv");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let path = settings_path_in(&argv);
        drop(runner);
        assert!(!path.exists(), "{path:?} outlived its runner");
    }

    fn value_of_bytes<'a>(argv: &'a [Vec<u8>], flag: &[u8]) -> Option<&'a [u8]> {
        let at = argv.iter().position(|a| a == flag)?;
        argv.get(at + 1).map(Vec::as_slice)
    }

    /// The version probe reads what the CLI prints.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_version_probe_reads_what_the_cli_prints() {
        let fixture = Fixture::new("version_ok");
        let version = read_claude_version(&fixture.program, Vec::new(), DEADLINE).await.unwrap();
        assert_eq!(version, "2.1.307 (Claude Code)\n");
        assert_eq!(auto_unsupported_reason(&version), None);
    }

    /// A CLI that never answers `--version` is stopped and reaped within the
    /// bound, and the error says what to do. The fixture records its pid first,
    /// so the test can check that the process is gone once the probe returns.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_version_probe_that_never_answers_is_stopped_and_reaped() {
        let fixture = Fixture::new("version_hangs");
        let env = vec![
            (std::ffi::OsString::from("HOME"), fixture.dir.path().as_os_str().to_owned()),
            (std::ffi::OsString::from("PATH"), std::env::var_os("PATH").unwrap_or_default()),
        ];
        let limit = Duration::from_millis(500);
        let program = fixture.program.clone();
        let probe = tokio::spawn(async move { read_claude_version(program, env, limit).await });

        // The fixture writes its pid before it blocks; wait for that first, so
        // the probe is known to have a live child when its bound expires.
        let pid_file = fixture.dir.path().join("version-probe.pid");
        let started = std::time::Instant::now();
        let pid: libc::pid_t = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse().ok()) {
                break pid;
            }
            assert!(started.elapsed() < DEADLINE, "the hanging fixture never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let outcome = tokio::time::timeout(DEADLINE, probe).await.expect("the probe returns within its bound");
        let err = outcome.unwrap().expect_err("a probe that never answers fails");
        assert!(err.contains("did not answer") && err.contains("not started"), "{err}");
        assert!(err.contains("does not fall back"), "{err}");

        // Reaped: a zombie would still answer `kill(pid, 0)`, so ESRCH is the
        // proof that the process has been collected.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the version probe (pid {pid}) was left running");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_prompt_arrives_byte_for_byte() {
        let fixture = Fixture::new(STDIN_ECHO);
        let mut prompt = String::new();
        for line in 0..200 {
            prompt.push_str(&format!("line {line}: ünïcødé ✓ 漢字 🦀 \t tab \r cr \x01\x1b[31m\x7f\n"));
        }
        prompt.push_str("\n\n-p --dangerously-skip-permissions\n$(echo not run) `x` 'q' \"dq\" \\ \n");
        prompt.push_str("no trailing newline");

        let runner = fixture.start_with(fixture.config_with_prompt(&prompt, read_only())).await;
        assert_eq!(bounded("unicode prompt", &runner).await, Ok(true));
        assert_eq!(fixture.recorded_prompt(), prompt.as_bytes());
    }

    /// The limit this transport exists to avoid, shown on the same program:
    /// the prompt as one argument cannot even be spawned, and on stdin it
    /// runs.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prompt_larger_than_an_argument_may_be_still_runs() {
        let fixture = Fixture::new(STDIN_ECHO);
        let prompt = filler(OVER_ARG_LIMIT_PROMPT);

        let as_argument = std::process::Command::new(&fixture.program)
            .arg(&prompt)
            .current_dir(fixture.dir.path())
            .spawn();
        assert_eq!(
            as_argument.map(|_| ()).map_err(|e| e.raw_os_error()),
            Err(Some(libc::E2BIG)),
            "a {OVER_ARG_LIMIT_PROMPT}-byte argument should exceed MAX_ARG_STRLEN"
        );

        let runner = fixture.start_with(fixture.config_with_prompt(&prompt, full())).await;
        assert_eq!(bounded("large prompt", &runner).await, Ok(true));
        assert_eq!(fixture.recorded_prompt().len(), prompt.len());
        assert_eq!(fixture.recorded_prompt(), prompt.as_bytes());
    }

    /// A child that reports success without taking its prompt did not do
    /// what it was asked, so the run fails even though the exit status is 0.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_that_exits_without_reading_its_prompt_fails() {
        let fixture = Fixture::new(IGNORES_STDIN);
        for attempt in 0..5 {
            let config = fixture.config_with_prompt(&filler(UNBUFFERABLE_PROMPT), full());
            let runner = fixture.start_with(config).await;
            let error = bounded(&format!("ignored prompt {attempt}"), &runner)
                .await
                .expect_err("an undelivered prompt must not be reported as success");
            assert!(error.contains("prompt"), "attempt {attempt}: {error}");
            assert_eq!(runner.exit_status().await, Some((true, Some(0))), "attempt {attempt}");
            assert_eq!(runner.prompt_failure().await, Some(error), "attempt {attempt}");
        }
    }

    /// When the child failed on its own account, that is the reason
    /// reported: its exit code and stderr say more than the broken pipe the
    /// prompt writer saw as a consequence.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_exit_keeps_its_own_reason_over_an_undelivered_prompt() {
        let fixture = Fixture::new(CRASHING);
        let config = fixture.config_with_prompt(&filler(UNBUFFERABLE_PROMPT), full());
        let runner = fixture.start_with(config).await;
        let error = bounded("crash before reading", &runner)
            .await
            .expect_err("a non-zero exit is an error");
        assert_eq!(error, "Exit code 3 — something went wrong in the CLI");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_that_cannot_start_is_still_a_spawn_failure() {
        let fixture = Fixture::new(STDIN_ECHO);
        let missing = fixture.dir.path().join("no-such-claude");
        let error = match ClaudeRunner::start_program(&missing, fixture.config()).await {
            Ok(_) => panic!("a missing program must not start"),
            Err(error) => error,
        };
        assert!(!error.spawned(), "{error}");
        assert!(
            error.to_string().starts_with("Failed to spawn claude"),
            "{error}"
        );
    }

    /// Wait until the prompt writer has ended, or fail saying it did not.
    async fn writer_ends(runner: &ClaudeRunner, label: &str) {
        let started = std::time::Instant::now();
        while !runner.prompt_writer_finished().await {
            assert!(
                started.elapsed() < DEADLINE,
                "{label}: the prompt writer was still running {DEADLINE:?} after the kill"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Cancelled while the writer is blocked on a pipe the child never
    /// reads: the kill ends the child, the writer ends with it, and a wait
    /// afterwards reports a failure rather than hanging on the writer.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_run_that_has_not_read_its_prompt_ends_the_writer() {
        let fixture = Fixture::new(BLOCKING);
        let config = fixture.config_with_prompt(&filler(UNBUFFERABLE_PROMPT), full());
        let runner = fixture.start_with(config).await;
        let pid = blocked_pid(&fixture).await;
        assert!(!runner.prompt_writer_finished().await, "setup: the writer must be blocked");

        tokio::time::timeout(DEADLINE, runner.kill())
            .await
            .expect("kill must not wait for the prompt writer")
            .expect("kill must succeed");
        assert!(!is_alive(pid));
        writer_ends(&runner, "blocked child").await;

        let error = bounded("wait after kill", &runner).await.expect_err("a killed run failed");
        assert!(!error.is_empty());
    }

    /// Kills whatever process it names when dropped, so a failed assertion
    /// does not leave the fixture's session-escaped reader behind.
    #[cfg(target_os = "linux")]
    struct KillOnDrop(u32);

    #[cfg(target_os = "linux")]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            // Safety: a plain signal to a pid this test's fixture announced.
            unsafe {
                libc::kill(self.0 as libc::pid_t, libc::SIGKILL);
            }
        }
    }

    /// The same cancellation, where killing the child's process group does
    /// not close the prompt pipe: a process outside that group still holds
    /// its read end. The writer can then only end because `kill()` ends it.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_ends_the_writer_even_when_another_process_holds_the_pipe() {
        let fixture = Fixture::new(STDIN_HELD_ELSEWHERE);
        let config = fixture.config_with_prompt(&filler(UNBUFFERABLE_PROMPT), full());
        let runner = fixture.start_with(config).await;
        let holder = KillOnDrop(unix_announced_pid(&fixture, "holder.pid").await);
        let pid = blocked_pid(&fixture).await;
        assert!(!runner.prompt_writer_finished().await, "setup: the writer must be blocked");

        tokio::time::timeout(DEADLINE, runner.kill())
            .await
            .expect("kill must not wait for the prompt writer")
            .expect("kill must succeed");
        assert!(!is_alive(pid));
        assert!(unix_pid_is_alive(holder.0), "setup: the pipe must still have a reader");
        writer_ends(&runner, "pipe held elsewhere").await;

        let error = bounded("wait after kill", &runner).await.expect_err("a killed run failed");
        assert!(!error.is_empty());
    }

    /// Smoke test against the real Claude Code CLI on `PATH`, for checking a
    /// CLI upgrade by hand: `cargo test -p slashit-ui --lib
    /// real_cli_reads_the_prompt_from_stdin -- --ignored`. It needs a
    /// logged-in CLI and spends a few tokens, so it never runs by default.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs the real Claude Code CLI, which needs a login and spends tokens"]
    async fn real_cli_reads_the_prompt_from_stdin() {
        for (label, tools) in [("read-only", read_only()), ("full", full())] {
            let dir = TempDir::new().expect("temp dir");
            let config = ClaudeRunConfig {
                prompt: "Reply with exactly the word PONG and nothing else.\n".to_string(),
                working_dir: dir.path().to_string_lossy().into_owned(),
                tools,
                max_turns: Some(1),
                max_budget_usd: None,
                session_id: None,
                resume_session: None,
                model: None,
                system_prompt: None,
                append_system_prompt: None,
                disable_mcp: true,
                additional_dirs: Vec::new(),
                isolate_customizations: false,
                json_schema: None,
            };
            let runner = ClaudeRunner::start_leased(config, None).await.expect("claude should start");
            let result = tokio::time::timeout(Duration::from_secs(120), runner.wait())
                .await
                .unwrap_or_else(|_| panic!("{label}: the real CLI did not finish"));
            assert_eq!(result, Ok(true), "{label}: {}", runner.get_output().await);
            assert_eq!(runner.prompt_failure().await, None, "{label}");
            assert!(runner.get_output().await.contains("PONG"), "{label}: {}", runner.get_output().await);
        }
    }
}

#[cfg(all(test, unix))]
mod mode_mismatch_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    /// A checked-in stand-in CLI. The scripts are not written by the test
    /// because a script written and run at once can fail with `ETXTBSY`: a
    /// concurrent fork in this test binary can hold the write descriptor until
    /// its `exec`. See `Fixture::new` for the same rule.
    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude-cli").join(name)
    }

    fn auto_config(dir: &TempDir) -> ClaudeRunConfig {
        ClaudeRunConfig {
            prompt: "hello".to_string(),
            working_dir: dir.path().to_string_lossy().into_owned(),
            tools: ToolAccess::Full { auto_approve: Vec::new(), permission_mode: Some("auto".into()) ,denied_tools: Vec::new(),},
            max_turns: None,
            max_budget_usd: None,
            session_id: None,
            resume_session: None,
            model: None,
            system_prompt: None,
            append_system_prompt: None,
            disable_mcp: true,
            additional_dirs: Vec::new(),
            isolate_customizations: true,
            json_schema: None,
        }
    }

    /// A run that reports Manual where Auto was asked for is stopped at once.
    /// The stand-in sleeps for a minute and would otherwise run that long.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_auto_run_that_reports_manual_is_stopped_before_it_can_act() {
        let dir = TempDir::new().expect("temp dir");
        let program = fixture("auto_reports_manual");
        let runner = ClaudeRunner::start_program(&program, auto_config(&dir)).await.expect("stub should spawn");

        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(30), runner.wait())
            .await
            .expect("the run should be stopped, not left to finish its sleep");
        assert!(started.elapsed() < Duration::from_secs(30), "stopped after {:?}", started.elapsed());
        let reason = result.expect_err("a run that reports Manual must fail");
        assert!(reason.contains("Auto permission mode was not active"), "{reason}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_auto_run_that_reports_auto_is_not_stopped() {
        let dir = TempDir::new().expect("temp dir");
        let program = fixture("auto_reports_auto");
        let runner = ClaudeRunner::start_program(&program, auto_config(&dir)).await.expect("stub should spawn");

        let result = tokio::time::timeout(Duration::from_secs(30), runner.wait())
            .await
            .expect("an Auto run should finish on its own");
        assert_eq!(result, Ok(true));
    }

    /// A clean exit with no `init` event proves nothing about the mode.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_auto_run_that_never_reports_its_mode_is_not_a_success() {
        let dir = TempDir::new().expect("temp dir");
        let program = fixture("auto_never_reports_mode");
        let runner = ClaudeRunner::start_program(&program, auto_config(&dir)).await.expect("stub should spawn");

        let result = tokio::time::timeout(Duration::from_secs(30), runner.wait())
            .await
            .expect("the stub exits at once");
        let reason = result.expect_err("an unconfirmed Auto run must not succeed");
        assert!(reason.contains("not confirmed"), "{reason}");
    }
}

#[cfg(all(test, unix))]
mod child_environment_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use tempfile::TempDir;

    /// Shell-added variables that appear in any `sh` child, whatever the
    /// environment it was started with.
    const SHELL_ADDED: &[&str] = &["PWD", "SHLVL", "_", "OLDPWD"];

    /// Starts the `env_echo` fixture through the real spawn path and returns
    /// the names of the variables it saw, with their values.
    async fn child_environment() -> Vec<(String, OsString)> {
        let dir = TempDir::new().expect("temp dir");
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude-cli/env_echo");
        let config = ClaudeRunConfig {
            prompt: "hello".to_string(),
            working_dir: dir.path().to_string_lossy().into_owned(),
            tools: ToolAccess::Full { auto_approve: Vec::new(), permission_mode: Some("auto".into()) ,denied_tools: Vec::new(),},
            max_turns: None,
            max_budget_usd: None,
            session_id: None,
            resume_session: None,
            model: None,
            system_prompt: None,
            append_system_prompt: None,
            disable_mcp: true,
            additional_dirs: Vec::new(),
            isolate_customizations: false,
            json_schema: None,
        };
        let runner = ClaudeRunner::start_program(&program, config).await.expect("fixture should spawn");
        assert!(runner.wait().await.is_ok(), "fixture run should succeed");
        let record = std::fs::read(dir.path().join("env")).expect("fixture records its environment");
        record
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                use std::os::unix::ffi::OsStrExt;
                let text = std::ffi::OsStr::from_bytes(entry);
                let (name, value) = text.to_str()?.split_once('=')?;
                Some((name.to_string(), OsString::from(value)))
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_child_receives_only_the_provider_environment() {
        let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let allowed: BTreeSet<String> = provider_env(parent.clone())
            .into_iter()
            .filter_map(|(name, _)| name.into_string().ok())
            .collect();
        let child = child_environment().await;
        let child_names: BTreeSet<String> = child.iter().map(|(name, _)| name.clone()).collect();

        for (name, _) in &parent {
            let Some(name) = name.to_str() else { continue };
            if allowed.contains(name) || SHELL_ADDED.contains(&name) {
                continue;
            }
            assert!(!child_names.contains(name), "the provider child inherited {name}");
        }
        for name in &child_names {
            assert!(
                allowed.contains(name) || SHELL_ADDED.contains(&name.as_str()),
                "the provider child has an unexpected variable {name}"
            );
        }
        if let Some((_, home)) = parent.iter().find(|(name, _)| name == "HOME") {
            let (_, child_home) = child.iter().find(|(name, _)| name == "HOME").expect("HOME is kept");
            assert_eq!(child_home, home, "HOME is passed through, not replaced");
        }
    }
}

/// Windows termination diagnostics. These record what `taskkill /T /F` does to
/// the process trees the fixture builds, and what `kill()` does with the pid
/// afterwards. Expectations are not guessed: only the status a tree-kill call
/// reports when it runs, and the pids it leaves behind, are read back.
#[cfg(all(test, windows))]
mod windows_tree_diagnostics {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    /// Failure bound for every wait. Not synchronization: each wait polls.
    const WAIT: Duration = Duration::from_secs(10);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn fixture_path() -> PathBuf {
        let exe = std::env::current_exe().expect("test executable path");
        let debug_dir = exe
            .parent()
            .and_then(Path::parent)
            .expect("target/debug directory");
        let path = debug_dir.join(format!(
            "process_tree_fixture{}",
            std::env::consts::EXE_SUFFIX
        ));
        assert!(
            path.exists(),
            "the fixture is missing at {}; it is a binary of this package",
            path.display()
        );
        path
    }

    fn observe(name: &str, value: impl std::fmt::Debug) {
        eprintln!("DIAG {name} observed={value:?}");
    }

    /// Ends every recorded pid with `taskkill /T /F` when dropped, so a failed
    /// assertion does not leave fixture processes running.
    #[derive(Default)]
    struct Cleanup(Vec<u32>);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for pid in &self.0 {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    /// The `runner_owning` analogue for a fixture child that is not owned by a runner.
    fn spawn_plain(mode: &str, dir: &Path) -> std::process::Child {
        std::process::Command::new(fixture_path())
            .arg(mode)
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fixture")
    }

    /// An owner for a runner built without a spawned tree: an empty job on
    /// Windows, nothing on Unix.
    #[cfg(windows)]
    fn test_tree() -> TreeHandle {
        Arc::new(crate::process_tree::TreeOwner::empty().expect("job object"))
    }

    #[cfg(not(windows))]
    fn test_tree() -> TreeHandle {}

    /// A runner that owns a fixture leader, built field by field so the test
    /// needs no Claude CLI. Only `child` and `leader_pid` matter to `kill()`.
    fn runner_owning(child: Child) -> ClaudeRunner {
        let leader_pid = child.id();
        ClaudeRunner {
            child: Arc::new(Mutex::new(child)),
            event_tx: broadcast::channel(16).0,
            first_subscriber: std::sync::Mutex::new(None),
            session_id: Arc::new(Mutex::new(None)),
            accumulated_output: Arc::new(RwLock::new(String::new())),
            result_event: Arc::new(RwLock::new(None)),
            result_is_error: Arc::new(AtomicBool::new(false)),
            reader_handle: Mutex::new(None),
            stderr_handle: Mutex::new(None),
            raw_stdout: Arc::new(RwLock::new(String::new())),
            raw_stderr: Arc::new(RwLock::new(String::new())),
            exit_status: Arc::new(RwLock::new(None)),
            prompt_writer: Mutex::new(None),
            prompt_written: Arc::new(AtomicBool::new(false)),
            prompt_failure: Arc::new(RwLock::new(None)),
            leader_pid: Arc::new(std::sync::Mutex::new(leader_pid)),
            tree: test_tree(),
            mode_mismatch: Arc::new(RwLock::new(None)),
            expect_auto: false,
            auto_confirmed: Arc::new(AtomicBool::new(false)),
            settings_file: std::sync::Mutex::new(None),
            prompt_file: std::sync::Mutex::new(None),
        }
    }

    fn spawn_runner(mode: &str, dir: &Path) -> ClaudeRunner {
        let child = tokio::process::Command::new(fixture_path())
            .arg(mode)
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fixture");
        runner_owning(child)
    }

    /// A runner whose leader was spawned through the process-tree owner, so its
    /// descendants are in the job that `kill()` and `wait()` end.
    fn spawn_owned_runner(mode: &str, dir: &Path) -> ClaudeRunner {
        let mut cmd = tokio::process::Command::new(fixture_path());
        cmd.arg(mode)
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (child, owner) =
            crate::process_tree::TreeOwner::spawn(&mut cmd).expect("spawn owned fixture");
        let mut runner = runner_owning(child);
        runner.tree = Arc::new(owner);
        runner
    }

    /// Reads a pid the fixture published, waiting at most [`WAIT`].
    async fn read_pid(dir: &Path, name: &str) -> u32 {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
                return text.trim().parse().expect("a pid file holds a pid");
            }
            assert!(
                Instant::now() < deadline,
                "{name} was not written within {WAIT:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether `pid` names a running process. Matches the quoted PID column of
    /// `tasklist` CSV output, which does not depend on the display locale.
    fn pid_alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    /// Positive control for `pid_alive`: if `tasklist` output is not parsed,
    /// every "gone" result below would be vacuous.
    fn assert_tasklist_sees_self() {
        assert!(
            pid_alive(std::process::id()),
            "tasklist did not report this test process; pid_alive results are invalid"
        );
    }

    async fn wait_until_gone(pid: u32, what: &str) {
        assert_tasklist_sees_self();
        let deadline = Instant::now() + WAIT;
        while pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "{what} (pid {pid}) still running after {WAIT:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A runner whose leader has exited but is not reaped, with one descendant
    /// still running. Waits for the leader to be gone before returning.
    async fn exited_leader_with_descendant(
        dir: &Path,
        cleanup: &mut Cleanup,
    ) -> (ClaudeRunner, u32, u32) {
        let runner = spawn_runner("leader-exits", dir);
        let leader = read_pid(dir, "leader.pid").await;
        let child = read_pid(dir, "child.pid").await;
        cleanup.0.extend([leader, child]);
        wait_until_gone(leader, "exited leader").await;
        (runner, leader, child)
    }

    /// Running leader with descendants, through the runner's kill path. Corrected
    /// behavior: `kill()` succeeds and every process in the owned tree is gone.
    #[tokio::test]
    async fn diag_running_leader_tree_is_killed() {
        let dir = TempDir::new().expect("temp dir");
        let mut cleanup = Cleanup::default();
        let runner = spawn_owned_runner("leader-spawns-child", dir.path());
        let leader_pid = read_pid(dir.path(), "leader.pid").await;
        let child_pid = read_pid(dir.path(), "child.pid").await;
        cleanup.0.extend([leader_pid, child_pid]);

        let killed = runner.kill().await;
        observe("running_leader.runner_kill_result", &killed);
        assert!(killed.is_ok(), "kill() reported {killed:?}");
        wait_until_gone(leader_pid, "leader").await;
        wait_until_gone(child_pid, "descendant").await;
    }

    /// Exited leader with a descendant still running. Corrected behavior: the
    /// descendant is ended through the owned job, not only the leader.
    #[tokio::test]
    async fn diag_exited_leader_descendants_are_ended() {
        let dir = TempDir::new().expect("temp dir");
        let mut cleanup = Cleanup::default();
        let runner = spawn_owned_runner("leader-exits", dir.path());
        let leader_pid = read_pid(dir.path(), "leader.pid").await;
        let child_pid = read_pid(dir.path(), "child.pid").await;
        cleanup.0.extend([leader_pid, child_pid]);
        wait_until_gone(leader_pid, "exited leader").await;
        observe(
            "exited_leader.descendant_alive_before_kill",
            pid_alive(child_pid),
        );

        let killed = runner.kill().await;
        observe("exited_leader.runner_kill_result", &killed);
        assert!(killed.is_ok(), "kill() reported {killed:?}");
        wait_until_gone(child_pid, "descendant").await;
    }

    /// After a successful kill the owner is released only once the job is
    /// confirmed empty. A successful terminate call alone is not evidence.
    #[tokio::test]
    async fn diag_kill_confirms_tree_before_releasing_ownership() {
        let dir = TempDir::new().expect("temp dir");
        let mut cleanup = Cleanup::default();
        let runner = spawn_owned_runner("leader-exits", dir.path());
        let leader_pid = read_pid(dir.path(), "leader.pid").await;
        let child_pid = read_pid(dir.path(), "child.pid").await;
        cleanup.0.extend([leader_pid, child_pid]);
        wait_until_gone(leader_pid, "exited leader").await;

        let killed = runner.kill().await;
        observe("ownership.runner_kill_result", &killed);
        assert!(killed.is_ok(), "kill() reported {killed:?}");
        let cleared = runner
            .leader_pid
            .lock()
            .map(|pid| pid.is_none())
            .unwrap_or(false);
        observe("ownership.leader_pid_cleared", cleared);
        assert!(cleared, "leader_pid must be cleared after a confirmed kill");
        assert!(
            !pid_alive(child_pid),
            "descendant {child_pid} survived a kill that reported success"
        );
        assert!(
            runner.tree.terminate_and_confirm().await,
            "the owned job still holds processes after a confirmed kill"
        );
    }

    /// A live run dropped without `kill()`. Its owner must end the tree, so no
    /// descendant outlives the runner.
    #[tokio::test]
    async fn diag_dropped_run_ends_its_tree() {
        let dir = TempDir::new().expect("temp dir");
        let mut cleanup = Cleanup::default();
        let runner = spawn_owned_runner("leader-spawns-child", dir.path());
        let leader_pid = read_pid(dir.path(), "leader.pid").await;
        let child_pid = read_pid(dir.path(), "child.pid").await;
        cleanup.0.extend([leader_pid, child_pid]);

        drop(runner);
        wait_until_gone(leader_pid, "leader").await;
        wait_until_gone(child_pid, "descendant").await;
    }

    /// A pid that names no process: taskkill must report a non-success status,
    /// and that status must reach the caller.
    #[tokio::test]
    async fn diag_taskkill_failure_status() {
        let dir = TempDir::new().expect("temp dir");
        let mut child = spawn_plain("child", dir.path());
        let pid = child.id();
        child.kill().expect("kill fixture child");
        child.wait().expect("reap fixture child");
        assert_tasklist_sees_self();
        // Reaped above, so the pid should be free. Checked again right before
        // use, because a reissued pid would make this result inconclusive.
        // Residual race: a pid reissued between this check and taskkill would
        // be targeted. Accepted for an isolated CI runner; not removed here.
        assert!(
            !pid_alive(pid),
            "pid {pid} is running again; the result would be inconclusive"
        );

        let status = ClaudeRunner::kill_process_tree(pid);
        observe("dead_pid.taskkill_status", &status);
        let status = status.expect("taskkill could not be started");
        assert!(!status.success(), "taskkill on a dead pid reported success");
    }
}
