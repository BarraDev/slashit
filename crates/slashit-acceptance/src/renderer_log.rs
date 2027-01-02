// SPDX-License-Identifier: MPL-2.0
//! Reading the application's renderer-loss log, `logs/renderer.jsonl`.
//!
//! It is read while the application may be appending to it, and it is evidence
//! when a journey fails, so one bad line must not hide the good ones.

use std::io::ErrorKind;
use std::path::Path;

use serde_json::Value;

/// What the log holds, and whatever of it could not be read.
#[derive(Debug, Default, PartialEq)]
pub struct RendererLog {
    /// The lines that are JSON, in order.
    pub events: Vec<Value>,
    /// One entry for each line that is not, with its raw text, or for a log
    /// that could not be read at all.
    pub problems: Vec<String>,
}

/// Reads the log at `path`. A log that does not exist yet is an empty one.
pub fn read(path: &Path) -> RendererLog {
    match std::fs::read(path) {
        Ok(content) => parse(&content),
        Err(error) if error.kind() == ErrorKind::NotFound => RendererLog::default(),
        Err(error) => RendererLog {
            events: Vec::new(),
            problems: vec![format!("could not read {}: {error}", path.display())],
        },
    }
}

fn parse(content: &[u8]) -> RendererLog {
    let mut log = RendererLog::default();
    for (index, line) in String::from_utf8_lossy(content).lines().enumerate() {
        match serde_json::from_str(line) {
            Ok(event) => log.events.push(event),
            Err(error) => log
                .problems
                .push(format!("line {}: {error}: {line:?}", index + 1)),
        }
    }
    log
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_line_is_reported_and_the_others_are_kept() {
        let log = parse(b"{\"n\":1}\nnot json\n\xff\n{\"n\":2}\n{\"n\":");
        assert_eq!(
            log.events,
            [serde_json::json!({ "n": 1 }), serde_json::json!({ "n": 2 })]
        );
        assert_eq!(log.problems.len(), 3, "{:?}", log.problems);
        assert!(log.problems[0].starts_with("line 2: "), "{:?}", log.problems);
        assert!(log.problems[0].ends_with("\"not json\""), "{:?}", log.problems);
        assert!(log.problems[2].ends_with(r#""{\"n\":""#), "{:?}", log.problems);
    }

    #[test]
    fn a_missing_log_is_empty_and_an_unreadable_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(&dir.path().join("absent")), RendererLog::default());
        // A directory exists and cannot be read as a file.
        let unreadable = read(dir.path());
        assert!(unreadable.events.is_empty());
        assert_eq!(unreadable.problems.len(), 1, "{:?}", unreadable.problems);
    }
}
