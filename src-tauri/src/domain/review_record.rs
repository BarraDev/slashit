// SPDX-License-Identifier: MPL-2.0
//! The async-safety review record attached to one exact commit of a Task
//! (`docs/engineering/async-safety.md`, "Review gate").
//!
//! It is evidence, kept apart from the Task's description and from its Human
//! Review record. Attaching it approves nothing, gates nothing and says nothing
//! about who reviewed: a record with any verdict may be attached.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The required fields, in the order the standard states them.
pub const FIELDS: [&str; 8] = [
    "Contract and invariants:",
    "Owner of each spawned operation, and its shutdown:",
    "Shared state and the adverse orderings considered:",
    "Approval or identity binding, and the restart case:",
    "Cancellation, timeout and unknown outcomes:",
    "Tests that force those cases, with the exact command and result:",
    "Not exercised, and residual risk:",
    "Verdict:",
];

const VERDICTS: [&str; 3] = ["APPROVE", "REQUEST CHANGES", "INCONCLUSIVE"];

/// In characters, as GitHub counts its limit, to leave room for the description
/// in the pull request body.
const TEXT_LIMIT: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRecord {
    /// The full object ID of the commit that was reviewed.
    pub commit: String,
    pub text: String,
    pub attached_at: DateTime<Utc>,
}

/// The trimmed text, or why it is not the record the standard asks for.
pub fn validate(text: &str) -> Result<String, String> {
    let text = text.trim().replace("\r\n", "\n");
    if text.chars().count() > TEXT_LIMIT {
        return Err(format!("The review record is longer than {TEXT_LIMIT} characters."));
    }
    if text.contains('\0') {
        return Err("The review record holds a NUL character.".to_string());
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut starts = Vec::with_capacity(FIELDS.len());
    let mut from = 0;
    for field in FIELDS {
        let found = lines[from..]
            .iter()
            .position(|line| line.starts_with(field))
            .ok_or_else(|| {
                format!(
                    "The review record needs the line \"{field}\", after the fields before it, as \
                     docs/engineering/async-safety.md orders them."
                )
            })?;
        starts.push(from + found);
        from += found + 1;
    }
    for (i, field) in FIELDS.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(lines.len());
        let mut value = lines[starts[i]][field.len()..].to_string();
        for line in &lines[starts[i] + 1..end] {
            value.push('\n');
            value.push_str(line);
        }
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("The review record's \"{field}\" field is empty."));
        }
        if *field == "Verdict:" && !VERDICTS.contains(&value) {
            return Err(format!("The verdict must be one of {}.", VERDICTS.join(" / ")));
        }
    }
    Ok(text)
}

impl ReviewRecord {
    /// The record as it appears in a pull request description. The text is
    /// fenced, so it closes no Issue and notifies nobody.
    pub fn section(&self) -> String {
        let longest = self
            .text
            .split(|c| c != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat((longest + 1).max(3));
        format!(
            "## Async-safety review record\n\nReviewed commit: {}\n\nThis record is \
             evidence. It is not an approval, and does not by itself show an independent \
             review.\n\n{fence}text\n{}\n{fence}",
            self.commit, self.text
        )
    }

    /// A new pull request's description with this record at the end.
    pub fn append_to(&self, body: &str) -> String {
        let body = body.trim_end();
        let section = self.section();
        if body.is_empty() { section } else { format!("{body}\n\n{section}") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn complete(verdict: &str) -> String {
        FIELDS
            .iter()
            .map(|f| {
                if *f == "Verdict:" {
                    format!("{f} {verdict}")
                } else {
                    format!("{f}\nstated")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn record(text: &str) -> ReviewRecord {
        ReviewRecord { commit: "a".repeat(40), text: text.to_string(), attached_at: Utc::now() }
    }

    #[test]
    fn every_verdict_of_a_complete_record_is_accepted() {
        for verdict in VERDICTS {
            validate(&complete(verdict)).expect("complete record");
        }
    }

    #[test]
    fn a_missing_reordered_empty_or_unknown_field_is_refused() {
        let good = complete("APPROVE");
        for bad in [
            good.replacen("Contract and invariants:\nstated\n", "", 1),
            format!("Verdict: APPROVE\n{}", good.trim_end_matches("Verdict: APPROVE")),
            good.replacen("Contract and invariants:\nstated", "Contract and invariants:", 1),
            complete("LGTM"),
            complete("APPROVE").replacen("stated", "a\0b", 1),
            complete("APPROVE").replacen("stated", &"a".repeat(TEXT_LIMIT), 1),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_limit_counts_characters_not_bytes() {
        let text = complete("APPROVE").replacen("stated", &"\u{1F512}".repeat(TEXT_LIMIT / 2), 1);
        assert!(text.len() > TEXT_LIMIT);
        validate(&text).expect("within the limit in characters");
    }

    #[test]
    fn the_fence_outlasts_backticks_in_the_record() {
        assert!(record("a ``` b").section().contains("````text"));
    }
}
