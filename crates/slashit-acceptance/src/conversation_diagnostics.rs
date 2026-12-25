// SPDX-License-Identifier: MPL-2.0
//! Sanitized diagnostics for two Conversation journeys: a Coordinator turn that
//! left no recorded run, and a Project switch that showed no history.
//!
//! The CI failure artifact uploads `conversation-diagnostics.json`. As in
//! [`crate::coordinator_diagnostics`], every value is a count, a boolean, or a
//! fixed word from this module. No message, id, path or error text is copied.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// The file a failed journey writes into its artifact directory.
pub const FILE_NAME: &str = "conversation-diagnostics.json";

pub const SCHEMA_VERSION: u64 = 1;

/// How many of the view's reads the switch record keeps, newest last.
const MAX_VIEW_READS: usize = 40;

/// Whether a `get_project_conversation` snapshot shows `humans` Human messages,
/// no live run, and a Coordinator reply or recorded Coordinator failure after
/// the newest of them. Any other later entry does not answer the message.
///
/// All of it must come from one snapshot. Liveness from one read and the message
/// count from a later one can describe a send that landed between them, which
/// passes while the Coordinator is still running.
pub fn turn_settled(snapshot: &Value, humans: usize) -> bool {
    let Some(entries) = snapshot["conversation"]["entries"].as_array() else {
        return false;
    };
    let Some(sent) = entries.iter().rposition(|entry| entry["role"] == "human") else {
        return false;
    };
    snapshot["coordinator_live"] == false
        && snapshot["worker_live"] == false
        && entries.iter().filter(|entry| entry["role"] == "human").count() == humans
        && entries[sent + 1..].iter().any(is_coordinator_outcome)
}

fn is_coordinator_outcome(entry: &Value) -> bool {
    entry["role"] == "coordinator"
        && match entry["kind"]["kind"].as_str() {
            Some("coordinator_reply") => true,
            Some("run_failed") => entry["kind"]["role"] == "coordinator",
            _ => false,
        }
}

/// Marks the failure that `get_project_conversation` itself saves when it finds an
/// unanswered message and no live run. The original turn did not record it.
const RECONCILED_FAILURE: &str = "The previous Coordinator run ended before a reply was recorded";

/// What the Conversation recorded for the newest Human message: the first
/// Coordinator outcome after it, by the same rule as [`turn_settled`]. A failure
/// added by reconciliation is named apart from one the turn recorded.
fn turn_outcome(entries: &[Value]) -> (&'static str, &'static str) {
    let Some(sent) = entries.iter().rposition(|entry| entry["role"] == "human") else {
        return ("not_saved", "none");
    };
    let Some(answer) = entries[sent + 1..].iter().find(|entry| is_coordinator_outcome(entry)) else {
        return ("unanswered", "none");
    };
    if answer["kind"]["kind"] == "coordinator_reply" {
        return ("reply", "none");
    }
    let message = answer["kind"]["message"].as_str().unwrap_or("");
    if message.starts_with(RECONCILED_FAILURE) {
        return ("unanswered_after_reconciliation", "none");
    }
    ("run_failed", failure_word(message))
}

/// Names the stage a recorded failure stopped at, from the product's own texts.
fn failure_word(message: &str) -> &'static str {
    const KNOWN: [(&str, &str); 8] = [
        ("The Coordinator was not asked", "refused_context_budget"),
        ("Task executor is not ready", "refused_executor_not_ready"),
        ("No agent capacity is available", "refused_no_capacity"),
        ("A Run is already active", "refused_run_active"),
        ("New work paused", "refused_disk_space"),
        ("no longer accepts new work", "refused_shutting_down"),
        ("Failed to spawn claude", "spawn_failed"),
        ("error_max_turns", "provider_turn_limit"),
    ];
    KNOWN
        .iter()
        .find(|(marker, _)| message.contains(marker))
        .map_or("other_failure", |(_, word)| word)
}

/// How far the fake agent got, as counts of what it left in its marker
/// directory: processes started, prompts read from stdin, and records written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixtureCounts {
    pub starts: usize,
    pub prompts: usize,
    pub records: usize,
    pub coordinator_runs: usize,
}

impl FixtureCounts {
    /// Reads the counts. A directory the fixture has not created counts zero.
    pub fn read(marker_dir: &Path) -> Result<Self> {
        let count = |dir: &Path, keep: &dyn Fn(&str) -> bool| -> Result<usize> {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
            };
            Ok(entries.flatten().filter(|entry| keep(&entry.file_name().to_string_lossy())).count())
        };
        Ok(Self {
            starts: count(&marker_dir.join(".sequence"), &|_| true)?,
            prompts: count(&marker_dir.join(".prompts"), &|_| true)?,
            records: count(marker_dir, &|name| name.starts_with("invocation-"))?,
            coordinator_runs: crate::coordinator_diagnostics::count_claims(marker_dir)?,
        })
    }

    fn since(self, before: Self) -> Value {
        json!({
            "starts": self.starts.saturating_sub(before.starts),
            "prompts": self.prompts.saturating_sub(before.prompts),
            "records": self.records.saturating_sub(before.records),
            "coordinator_runs": self.coordinator_runs.saturating_sub(before.coordinator_runs),
        })
    }
}

/// The record of a Coordinator turn: message, admission or refusal, spawn,
/// prompt capture and recording. `last_poll` is the last snapshot the journey
/// received while it waited, not a new read: `get_project_conversation` can save a
/// recovery outcome. It is `None` when the journey failed before any poll
/// answered, and `now` is `None` when the counts could not be read.
pub fn turn_record(last_poll: Option<&Value>, before: FixtureCounts, now: Option<FixtureCounts>) -> Value {
    let entries = last_poll.and_then(|value| value["conversation"]["entries"].as_array());
    let outcome = entries.map(|entries| turn_outcome(entries));
    json!({
        "schema_version": SCHEMA_VERSION,
        "journey": "turn",
        "observation": if last_poll.is_some() { "last_poll" } else { "none" },
        "human_messages_saved": entries.map(|entries| entries.iter().filter(|entry| entry["role"] == "human").count()),
        "coordinator_live": last_poll.and_then(|value| value["coordinator_live"].as_bool()),
        "turn_outcome": outcome.map(|(outcome, _)| outcome),
        "failure": outcome.map(|(_, failure)| failure),
        "fixture_since_send": now.map(|now| now.since(before)),
    })
}

/// Wraps the page's `invoke` to note each read the Conversation view makes: the
/// command, the Project it asked for, whether it answered, and how many entries
/// came back. Every call still reaches the backend unchanged. The notes stay in
/// the page; [`switch_record`] turns them into fixed words.
pub const INSTALL_VIEW_PROBE: &str = r#"
    const bridge = window.__TAURI__;
    if (!bridge || !bridge.core || typeof bridge.core.invoke !== "function") { return false; }
    const watched = ["get_conversation_draft", "get_conversations_config", "get_project_conversation", "open_project_conversation"];
    const original = bridge.core.invoke;
    window.__slashitViewReads = [];
    const wrapper = function (command, args, options) {
        const reply = original.apply(this, arguments);
        if (!watched.includes(command)) { return reply; }
        const read = { command, project: (args && args.projectId) || null, outcome: "pending", entries: null };
        window.__slashitViewReads.push(read);
        reply.then(
            (value) => {
                read.outcome = "ok";
                const entries = value && value.conversation && value.conversation.entries;
                read.entries = entries ? entries.length : null;
            },
            () => { read.outcome = "error"; }
        );
        return reply;
    };
    window.__TAURI__ = Object.assign({}, bridge, { core: Object.assign({}, bridge.core, { invoke: wrapper }) });
    return window.__TAURI__.core.invoke === wrapper;
"#;

/// Whether the probe noted a successful history read for the Project whose id is
/// the argument.
pub const VIEW_PROBE_SAW_HISTORY: &str = r#"
    return (window.__slashitViewReads || []).some((read) =>
        read.command === "get_project_conversation" && read.project === arguments[0] && read.outcome === "ok");
"#;

/// Reads what the page shows and what the probe noted. Takes the closing reply
/// the history should hold as its argument and returns only whether it is there.
pub const READ_VIEW: &str = r#"
    const panel = document.querySelector('[data-testid="project-conversation"]');
    const history = document.querySelector('[data-testid="conversation-history"]');
    const rail = document.querySelector('[data-testid="project-rail"] .rail-item.active[data-testid^="rail-project-"]');
    const count = (selector) => document.querySelectorAll(selector).length;
    return {
        selected: localStorage.getItem("slashit_selected_project"),
        rail: rail ? rail.getAttribute("data-testid").slice("rail-project-".length) : null,
        panel: panel ? panel.getAttribute("data-project-id") : null,
        panel_present: !!panel,
        rendered_messages: count('[data-testid="conversation-message"]'),
        rendered_events: count('[data-testid="conversation-action-event"]'),
        empty_placeholder: count('[data-testid="conversation-empty"]') > 0,
        error_shown: count('[data-testid="conversation-error"]') > 0,
        expected_reply_rendered: !!history && history.textContent.includes(arguments[0]),
        console_errors: (window.__conversationErrors || []).length,
        reads: window.__slashitViewReads || null,
    };
"#;

/// The record of a Project switch. `view` is the answer of [`READ_VIEW`],
/// `projects` pairs each known Project id with its fixed word, and `returned`
/// is how many entries a follow-up backend read returned for the expected
/// Project. That read runs restart reconciliation, which can add entries, so its
/// field says so. It happens after the view is read, so the two are not one
/// atomic snapshot and may disagree if the Conversation changed in between.
pub fn switch_record(view: &Value, projects: &[(&str, &'static str)], expected: &str, returned: Option<usize>) -> Value {
    let project = |id: &Value| -> &'static str {
        match id.as_str() {
            None | Some("") => "none",
            Some(id) => projects.iter().find(|(known, _)| *known == id).map_or("other", |(_, word)| word),
        }
    };
    let reads = view["reads"].as_array().map(|reads| {
        reads
            .iter()
            .skip(reads.len().saturating_sub(MAX_VIEW_READS))
            .map(|read| {
                json!({
                    "command": match read["command"].as_str() {
                        Some("get_conversation_draft") => "draft",
                        Some("get_conversations_config") => "config",
                        Some("get_project_conversation") => "get",
                        Some("open_project_conversation") => "open",
                        _ => "other",
                    },
                    "project": project(&read["project"]),
                    "outcome": match read["outcome"].as_str() {
                        Some("ok") => "ok",
                        Some("error") => "error",
                        _ => "pending",
                    },
                    "entries": read["entries"].as_u64(),
                })
            })
            .collect::<Vec<_>>()
    });
    // A view that could not be read is null, not "none": nothing was observed.
    let shown = |key: &str| view.is_object().then(|| project(&view[key]));
    json!({
        "schema_version": SCHEMA_VERSION,
        "journey": "switch",
        "expected_project": project(&Value::from(expected)),
        "selected_project": shown("selected"),
        "rail_project": shown("rail"),
        "panel_project": shown("panel"),
        "panel_present": view["panel_present"].as_bool(),
        "followup_read_entries_after_reconciliation": returned,
        "rendered_messages": view["rendered_messages"].as_u64(),
        "rendered_events": view["rendered_events"].as_u64(),
        "empty_placeholder": view["empty_placeholder"].as_bool(),
        "error_shown": view["error_shown"].as_bool(),
        "expected_reply_rendered": view["expected_reply_rendered"].as_bool(),
        "console_errors": view["console_errors"].as_u64(),
        "view_reads": reads,
    })
}

/// Writes a record into the journey's artifact directory.
pub fn write(artifacts: &Path, record: &Value) -> Result<()> {
    let path = artifacts.join(FILE_NAME);
    std::fs::write(&path, serde_json::to_vec_pretty(record)?).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(role: &str, kind: &str, message: &str) -> Value {
        json!({ "role": role, "kind": { "kind": kind, "text": message, "message": message } })
    }

    fn snapshot(live: bool, entries: Vec<Value>) -> Value {
        json!({ "coordinator_live": live, "worker_live": false, "conversation": { "entries": entries } })
    }

    #[test]
    fn a_turn_is_settled_only_when_one_snapshot_shows_it_answered_and_idle() {
        let human = entry("human", "human_message", "hi");
        let reply = entry("coordinator", "coordinator_reply", "yes");
        // Saved but not yet answered: the state a send passes through.
        assert!(!turn_settled(&snapshot(false, vec![human.clone()]), 1));
        assert!(!turn_settled(&snapshot(true, vec![human.clone()]), 1));
        assert!(!turn_settled(&snapshot(true, vec![human.clone(), reply.clone()]), 1));
        // Idle before the message was saved.
        assert!(!turn_settled(&snapshot(false, vec![]), 1));
        assert!(!turn_settled(&json!({}), 0));
        assert!(turn_settled(&snapshot(false, vec![human.clone(), reply]), 1));
        let mut failed = entry("coordinator", "run_failed", "x");
        failed["kind"]["role"] = json!("coordinator");
        assert!(turn_settled(&snapshot(false, vec![human, failed]), 1));
    }

    #[test]
    fn an_unrelated_later_entry_does_not_settle_a_turn() {
        let human = entry("human", "human_message", "hi");
        let mut worker_failure = entry("worker", "run_failed", "x");
        worker_failure["kind"]["role"] = json!("worker");
        for unrelated in [
            entry("worker", "worker_result", "done"),
            worker_failure,
            entry("coordinator", "action_proposed", "x"),
        ] {
            let seen = snapshot(false, vec![human.clone(), unrelated.clone()]);
            assert!(!turn_settled(&seen, 1), "{unrelated}");
        }
        // A reply to an earlier message does not answer the newest one.
        let reply = entry("coordinator", "coordinator_reply", "yes");
        let unrelated = entry("worker", "worker_result", "done");
        let seen = snapshot(false, vec![human.clone(), reply, human, unrelated]);
        assert!(!turn_settled(&seen, 2));
    }

    #[test]
    fn the_turn_outcome_is_the_coordinators_even_after_an_unrelated_entry() {
        let human = entry("human", "human_message", "hi");
        let result = entry("worker", "worker_result", "done");
        let reply = entry("coordinator", "coordinator_reply", "yes");
        assert_eq!(turn_outcome(&[human.clone(), result.clone(), reply]), ("reply", "none"));

        let mut worker_failure = entry("worker", "run_failed", "error_max_turns");
        worker_failure["kind"]["role"] = json!("worker");
        let mut failed = entry("coordinator", "run_failed", "Failed to spawn claude");
        failed["kind"]["role"] = json!("coordinator");
        assert_eq!(turn_outcome(&[human.clone(), worker_failure.clone(), failed]), ("run_failed", "spawn_failed"));

        assert_eq!(turn_outcome(&[human, result, worker_failure]), ("unanswered", "none"));
    }

    #[test]
    fn the_turn_record_names_each_stage_without_copying_text() {
        let mut failure = entry("coordinator", "run_failed", "Failed to spawn claude: /home/someone/SECRET");
        failure["kind"]["role"] = json!("coordinator");
        let failed = snapshot(false, vec![entry("human", "human_message", "SECRET-QUESTION"), failure]);
        let before = FixtureCounts { starts: 1, prompts: 0, records: 1, coordinator_runs: 0 };
        let now = FixtureCounts { starts: 2, prompts: 1, records: 1, coordinator_runs: 0 };
        let record = turn_record(Some(&failed), before, Some(now));
        assert_eq!(record["turn_outcome"], "run_failed");
        assert_eq!(record["failure"], "spawn_failed");
        assert_eq!(record["fixture_since_send"], json!({"starts": 1, "prompts": 1, "records": 0, "coordinator_runs": 0}));
        assert!(!record.to_string().contains("SECRET"), "{record}");
        assert_eq!(record["observation"], "last_poll");
        let unread = turn_record(None, before, None);
        assert_eq!(unread["observation"], "none");
        assert!(unread["turn_outcome"].is_null(), "an unread value is null");
    }

    #[test]
    fn a_failure_added_by_reconciliation_is_not_reported_as_the_turns_own() {
        // The product's text, from `unanswered_turn_failure` in `commands/conversation.rs`.
        let mut recovered = entry(
            "coordinator",
            "run_failed",
            "The previous Coordinator run ended before a reply was recorded. Retry asks the Coordinator again for the saved message, until you send a newer message. A newer message is answered on its own.",
        );
        recovered["kind"]["role"] = json!("coordinator");
        let seen = snapshot(false, vec![entry("human", "human_message", "hi"), recovered]);
        let record = turn_record(Some(&seen), FixtureCounts::default(), None);
        assert_eq!(record["turn_outcome"], "unanswered_after_reconciliation");
        assert_eq!(record["failure"], "none");
    }

    #[test]
    fn each_recorded_failure_text_maps_to_its_fixed_word() {
        // The product's texts, wrapped as `commands/conversation.rs` records them.
        let wrapped = |reason: &str| format!("The Coordinator did not return a reply: {reason}. Your message is saved.");
        let cases = [
            ("The Coordinator was not asked: too long. Your message is saved and unchanged.".to_string(), "refused_context_budget"),
            (wrapped("Task executor is not ready"), "refused_executor_not_ready"),
            (wrapped("No agent capacity is available right now"), "refused_no_capacity"),
            (wrapped("A Run is already active for this Conversation"), "refused_run_active"),
            (wrapped("New work paused: critically low disk space (1.0 GiB free)"), "refused_disk_space"),
            (wrapped("New work paused: SlashIt couldn't verify free disk space (denied)."), "refused_disk_space"),
            (wrapped("this SlashIt instance is shutting down and no longer accepts new work"), "refused_shutting_down"),
            (wrapped("Failed to spawn claude: not found. Is claude CLI installed?"), "spawn_failed"),
            (wrapped("error_max_turns: Reached maximum number of turns (4)"), "provider_turn_limit"),
            (wrapped("something nobody has worded yet"), "other_failure"),
        ];
        for (message, word) in cases {
            assert_eq!(failure_word(&message), word, "{message}");
        }
    }

    #[test]
    fn an_unread_view_records_no_project_rather_than_none_selected() {
        let record = switch_record(&Value::Null, &[("id-beta", "beta")], "id-beta", None);
        assert_eq!(record["expected_project"], "beta");
        for key in ["selected_project", "rail_project", "panel_project"] {
            assert!(record[key].is_null(), "{key}: {record}");
        }
    }

    #[test]
    fn the_switch_record_replaces_ids_and_unknown_values_with_fixed_words() {
        let view = json!({
            "selected": "id-beta", "rail": null, "panel": "SECRET-ID", "panel_present": true,
            "rendered_messages": 0,
            "reads": [{ "command": "get_project_conversation", "project": "id-beta", "outcome": "ok", "entries": 7 },
                      { "command": "SECRET", "project": "SECRET", "outcome": "SECRET", "entries": "SECRET" }],
        });
        let record = switch_record(&view, &[("id-alpha", "alpha"), ("id-beta", "beta")], "id-beta", Some(7));
        assert_eq!((record["expected_project"].as_str(), record["selected_project"].as_str()), (Some("beta"), Some("beta")));
        assert_eq!((record["rail_project"].as_str(), record["panel_project"].as_str()), (Some("none"), Some("other")));
        assert_eq!(record["view_reads"][0], json!({"command": "get", "project": "beta", "outcome": "ok", "entries": 7}));
        assert_eq!(record["followup_read_entries_after_reconciliation"], 7);
        let text = record.to_string();
        assert!(!text.contains("SECRET") && !text.contains("id-"), "{text}");
    }

    #[test]
    fn fixture_counts_separate_a_start_a_captured_prompt_and_a_record() {
        let dir = std::env::temp_dir().join(format!("slashit-conversation-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".sequence/1")).expect("start");
        std::fs::create_dir_all(dir.join(".prompts")).expect("prompts");
        std::fs::write(dir.join(".prompts/1"), "p").expect("prompt");
        let counts = FixtureCounts::read(&dir).expect("counts");
        assert_eq!(counts, FixtureCounts { starts: 1, prompts: 1, records: 0, coordinator_runs: 0 });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
