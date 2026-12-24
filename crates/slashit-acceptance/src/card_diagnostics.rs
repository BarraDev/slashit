// SPDX-License-Identifier: MPL-2.0
//! Sanitized diagnostics for a journey that could not reach or open a Task's
//! drawer.
//!
//! The CI failure artifact uploads `card-open-diagnostics.json`. Every value
//! in it is a count, a duration, a boolean, or one of the fixed words this
//! module defines: no title, id, path, URL or driver message is copied.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use thirtyfour::error::{WebDriverError, WebDriverErrorInner};

/// The file a journey writes into its artifact directory.
pub const FILE_NAME: &str = "card-open-diagnostics.json";

/// How far the attempt got on the last try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Resolving the resource hold in Settings before returning to the board.
    RecoveryHold,
    /// Selecting the Project in the rail.
    SelectProject,
    /// Opening the Dashboard page from the sidebar.
    OpenNav,
    /// Confirming that the expected Project's board is on screen.
    ConfirmBoard,
    /// No card carries the Task's identity.
    LocateCard,
    /// The Task's card is there, but shows another title or cannot be read.
    ReadTitle,
    Scroll,
    Click,
    /// The click was delivered and no drawer for the Task appeared.
    AwaitDrawer,
}

impl Step {
    fn word(self) -> &'static str {
        match self {
            Self::RecoveryHold => "recovery_hold",
            Self::SelectProject => "select_project",
            Self::OpenNav => "open_nav",
            Self::ConfirmBoard => "confirm_board",
            Self::LocateCard => "locate_card",
            Self::ReadTitle => "read_title",
            Self::Scroll => "scroll",
            Self::Click => "click",
            Self::AwaitDrawer => "await_drawer",
        }
    }
}

/// Reduce a WebDriver error to a fixed word, so its text is never published.
pub fn driver_error_word(message: &str) -> &'static str {
    let message = message.to_lowercase();
    [
        ("click intercepted", "click_intercepted"),
        ("stale element", "stale_element"),
        ("not interactable", "not_interactable"),
        ("no such element", "no_such_element"),
        ("out of bounds", "out_of_bounds"),
        ("timeout", "timeout"),
        ("timed out", "timeout"),
    ]
    .into_iter()
    .find_map(|(marker, word)| message.contains(marker).then_some(word))
    .unwrap_or("other")
}

/// The word for the driver refusal in `error`'s chain, if there is one.
///
/// A `thirtyfour` element query that expires reports `NoSuchElement`, and it
/// treats the driver's own "no such element" as nothing found yet. That variant
/// therefore means the wait ran out, not that the driver refused a call.
pub fn driver_refusal_word(error: &anyhow::Error) -> Option<&'static str> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<WebDriverError>())
        .filter(|cause| !matches!(cause.as_inner(), WebDriverErrorInner::NoSuchElement(_)))
        .map(|cause| driver_error_word(&cause.to_string()))
}

/// What the page showed when the attempt was given up. `None` in
/// [`Trail::page`] means the page could not be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Page {
    pub board_present: bool,
    pub settings_present: bool,
    pub project_selected_in_rail: bool,
    pub rail_expanded: bool,
    pub cards: u64,
    pub target_card_present: bool,
    pub target_card_visible: bool,
    pub drawer_present: bool,
    /// The two below are `None` when the stage names no expected Project.
    pub expected_project_in_rail: Option<bool>,
    pub expected_project_selected: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trail {
    pub step: Step,
    pub elapsed_ms: u64,
    pub attempts: u64,
    /// A word from [`driver_error_word`], when the driver refused something.
    pub driver_error: Option<&'static str>,
    pub page: Option<Page>,
}

impl Trail {
    /// The JSON written to the artifact. The key set is fixed.
    pub fn to_json(&self) -> Value {
        let page = self.page.map(|page| {
            json!({
                "board_present": page.board_present,
                "settings_present": page.settings_present,
                "project_selected_in_rail": page.project_selected_in_rail,
                "rail_expanded": page.rail_expanded,
                "cards": page.cards,
                "target_card_present": page.target_card_present,
                "target_card_visible": page.target_card_visible,
                "drawer_present": page.drawer_present,
                "expected_project_in_rail": page.expected_project_in_rail,
                "expected_project_selected": page.expected_project_selected,
            })
        });
        json!({
            "schema_version": 1,
            "step": self.step.word(),
            "elapsed_ms": self.elapsed_ms,
            "attempts": self.attempts,
            "driver_error": self.driver_error,
            "page": page,
        })
    }
}

/// The error a drawer that would not open carries. `message` is for the local
/// failure report and may name the Task; only `trail` is written to the file.
#[derive(Debug)]
pub struct CardOpenFailure {
    pub message: String,
    pub trail: Trail,
}

impl std::fmt::Display for CardOpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\ndiagnostic trail: {}", self.message, self.trail.to_json())
    }
}

impl std::error::Error for CardOpenFailure {}

/// Write the trail beside the journey's other artifacts, if `error` has one.
pub fn write_if_present(artifacts: &Path, error: &anyhow::Error) -> Result<()> {
    let Some(failure) = error.downcast_ref::<CardOpenFailure>() else {
        return Ok(());
    };
    std::fs::create_dir_all(artifacts)
        .with_context(|| format!("could not create {}", artifacts.display()))?;
    let path = artifacts.join(FILE_NAME);
    std::fs::write(&path, serde_json::to_vec_pretty(&failure.trail.to_json())?)
        .with_context(|| format!("could not write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_holds_the_trail_and_nothing_from_the_message() {
        let dir = std::env::temp_dir().join(format!("card-diag-{}", std::process::id()));
        let error = anyhow::Error::new(CardOpenFailure {
            message: "secret title at /home/someone".into(),
            trail: Trail {
                step: Step::Click,
                elapsed_ms: 30_100,
                attempts: 7,
                driver_error: Some(driver_error_word("element click intercepted: <div>x</div>")),
                page: Some(Page {
                    settings_present: true,
                    ..Page::default()
                }),
            },
        })
        .context("the journey failed");

        write_if_present(&dir, &error).unwrap();
        let written = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(!written.contains("secret") && !written.contains("<div>"), "{written}");
        let value: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(value["step"], "click");
        assert_eq!(value["driver_error"], "click_intercepted");
        assert_eq!(value["page"]["settings_present"], true);
    }

    #[test]
    fn an_unknown_driver_message_is_not_echoed() {
        assert_eq!(driver_error_word("boom at /home/someone"), "other");
    }

    #[test]
    fn an_error_without_a_trail_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("card-diag-none-{}", std::process::id()));
        write_if_present(&dir, &anyhow::anyhow!("unrelated")).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn an_expired_wait_is_not_a_driver_refusal() {
        let refusal = |error: WebDriverError| {
            let failed: anyhow::Result<()> = Err(error).context("the drawer did not become visible");
            driver_refusal_word(&failed.unwrap_err())
        };
        assert_eq!(refusal(thirtyfour::error::no_such_element("drawer".into())), None);
        let refused = |state: &str| {
            let body = json!({ "value": { "error": state, "message": "", "stacktrace": "" } });
            refusal(WebDriverError::parse(404, body.to_string()))
        };
        assert_eq!(refused("invalid session id"), Some("other"));
        assert_eq!(refused("stale element reference"), Some("stale_element"));
        assert_eq!(driver_refusal_word(&anyhow::anyhow!("the board is not selected")), None);
    }
}
