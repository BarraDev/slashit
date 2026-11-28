// SPDX-License-Identifier: MPL-2.0
//! The lifecycle of a PR review fix, and the test evidence a fix-related reply
//! needs before it may claim the fix was tested.
//!
//! The stages are derived from the durable facts an item already keeps
//! ([`PrReviewItem::fix_done`], [`PrReviewItem::fix_effect`],
//! [`PrReviewItem::fix_commit`]), from [`PrReviewItem::fix_test_evidence`], and
//! from one input that is never stored: whether the pull request's branch was
//! read back and holds the fix at that moment. `fix_uncommitted=false` is not
//! proof of publication, so `Published` is reached only with that read.
//!
//! Test evidence is either an independent execution or an explicit Human
//! attestation. The two are kept apart because an attestation is a person's
//! claim, not a run SlashIt observed. Evidence is bound to the exact item and
//! fix it was made for: the review comment, and the tree the fix produced. A
//! later change to that tree voids it. Unstructured agent output is never
//! evidence.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::task::PrReviewItem;

/// The stages of one PR review fix, in order. Each is reached only after the
/// previous one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStage {
    /// The Human approved a Fix item; no change was made yet.
    Suggested,
    /// The fix agent changed the checkout.
    AppliedLocally,
    /// Valid test evidence is recorded for exactly this fix.
    Tested,
    /// A commit carries the fix, and the remote has not been read back for it.
    Committed,
    /// The pull request's remote branch was read back at this moment and holds
    /// the fix. Only a fresh read reaches this stage.
    Published,
}

/// Where a test result came from. The two are never conflated: a reply may say
/// whether a fix was tested, and which kind of testing it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestEvidenceSource {
    /// SlashIt ran the tests and recorded the exit status itself.
    Executed,
    /// A person stated the tests passed. This is their claim, not a run.
    HumanAttested,
}

/// A passing test result bound to one review item and one fix. A failing or
/// unrecorded result is not represented: it is simply not evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixTestEvidence {
    /// The review comment the fix answers: the item's identity.
    pub comment_id: u64,
    pub source: TestEvidenceSource,
    /// The exact command that was run, or for an attestation the command the
    /// person says they ran.
    pub command: String,
    /// The exit status of an execution. `None` for an attestation, which
    /// records no run and so has no status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The tree the tested fix produced: [`crate::domain::task::FixEffect::after_tree`]
    /// at the time of testing. Evidence for any other tree does not apply.
    pub tested_tree: String,
    /// When the result was recorded.
    pub recorded_at: DateTime<Utc>,
    /// The GitHub login of the person who attested, for a Human attestation.
    /// `None` for an execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
}

impl FixTestEvidence {
    /// Whether the record is complete and states a passing result. A record
    /// with no command or tree, an execution that did not exit 0, or an
    /// attestation without its person's login is not evidence.
    pub fn is_passing_and_well_formed(&self) -> bool {
        if self.command.trim().is_empty() || self.tested_tree.trim().is_empty() {
            return false;
        }
        match self.source {
            TestEvidenceSource::Executed => self.exit_code == Some(0) && self.attested_by.is_none(),
            TestEvidenceSource::HumanAttested => {
                self.exit_code.is_none()
                    && self.attested_by.as_deref().is_some_and(|login| !login.trim().is_empty())
            }
        }
    }
}

/// Whether a fix has recorded test evidence that still applies to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestedState<'a> {
    /// Valid evidence for the fix as it stands.
    Recorded(&'a FixTestEvidence),
    /// No evidence, evidence for another item or tree, or malformed evidence.
    /// A reply may not say the fix was tested.
    NotRecorded,
}

/// The evidence for `item` if it still applies. It applies only while the fix
/// is made, the evidence names this item's comment, is well formed, and its
/// tree is the one the fix produced.
pub fn applicable_evidence<'a>(
    item: &PrReviewItem,
    evidence: Option<&'a FixTestEvidence>,
) -> TestedState<'a> {
    let (Some(evidence), Some(effect)) = (evidence, item.fix_effect.as_ref()) else {
        return TestedState::NotRecorded;
    };
    if item.fix_done
        && item.comment_id == Some(evidence.comment_id)
        && evidence.is_passing_and_well_formed()
        && evidence.tested_tree == effect.after_tree
    {
        TestedState::Recorded(evidence)
    } else {
        TestedState::NotRecorded
    }
}

/// The furthest stage the durable facts reach for `item`. `remote_verified` is
/// the result of reading the pull request's branch now; nothing stored can
/// stand in for it.
pub fn derive_stage(
    item: &PrReviewItem,
    evidence: Option<&FixTestEvidence>,
    remote_verified: bool,
) -> ReplyStage {
    if !item.fix_done {
        return ReplyStage::Suggested;
    }
    if !matches!(applicable_evidence(item, evidence), TestedState::Recorded(_)) {
        return ReplyStage::AppliedLocally;
    }
    if item.fix_commit.is_none() {
        return ReplyStage::Tested;
    }
    if !remote_verified {
        return ReplyStage::Committed;
    }
    ReplyStage::Published
}

/// Whether a reply may say this fix is done and tested: the fix is made, its
/// evidence applies, and the pull request's branch was read back holding it.
/// The reason it may not is the error.
pub fn reply_claim_allowed(
    item: &PrReviewItem,
    evidence: Option<&FixTestEvidence>,
    remote_verified: bool,
) -> Result<(), &'static str> {
    if !item.fix_done {
        return Err("the fix is not made");
    }
    if !matches!(applicable_evidence(item, evidence), TestedState::Recorded(_)) {
        return Err("no passing test evidence for this fix is recorded");
    }
    if derive_stage(item, evidence, remote_verified) != ReplyStage::Published {
        return Err("the fix is not confirmed on the pull request's branch");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::task::{FixEffect, PrReviewDecision};

    fn fixed_item(after: &str) -> PrReviewItem {
        PrReviewItem {
            comment_id: Some(1),
            summary: String::new(),
            decision: PrReviewDecision::Fix,
            reasoning: String::new(),
            proposed_change: String::new(),
            proposed_change_override: None,
            approved: true,
            user_note: String::new(),
            fix_done: true,
            fix_uncommitted: false,
            fix_commit: Some("abc".into()),
            fix_effect: Some(FixEffect {
                before_tree: "before".into(),
                after_tree: after.into(),
            }),
            fix_test_evidence: None,
            reply_posted: false,
            reply_uncertain: false,
            last_agent_summary: None,
            last_error: None,
            pr_reply_text: None,
            reply_comment_id: None,
        }
    }

    fn evidence(comment_id: u64, tree: &str) -> FixTestEvidence {
        FixTestEvidence {
            comment_id,
            source: TestEvidenceSource::HumanAttested,
            command: "cargo test -p slashit-ui".into(),
            exit_code: None,
            tested_tree: tree.into(),
            recorded_at: DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            attested_by: Some("reviewer".into()),
        }
    }

    #[test]
    fn evidence_applies_only_to_its_item_and_tree() {
        let item = fixed_item("tree-a");
        assert!(matches!(
            applicable_evidence(&item, Some(&evidence(1, "tree-a"))),
            TestedState::Recorded(_)
        ));
        assert_eq!(
            applicable_evidence(&item, Some(&evidence(1, "tree-b"))),
            TestedState::NotRecorded
        );
        assert_eq!(
            applicable_evidence(&item, Some(&evidence(2, "tree-a"))),
            TestedState::NotRecorded,
            "evidence for another review comment is not this item's"
        );
        assert_eq!(applicable_evidence(&item, None), TestedState::NotRecorded);
    }

    #[test]
    fn a_failing_or_malformed_record_is_not_evidence() {
        let item = fixed_item("tree-a");
        let mut failed = FixTestEvidence {
            source: TestEvidenceSource::Executed,
            attested_by: None,
            exit_code: Some(1),
            ..evidence(1, "tree-a")
        };
        assert_eq!(applicable_evidence(&item, Some(&failed)), TestedState::NotRecorded);
        failed.exit_code = Some(0);
        assert!(matches!(
            applicable_evidence(&item, Some(&failed)),
            TestedState::Recorded(_)
        ));
        let mut no_command = evidence(1, "tree-a");
        no_command.command = "  ".into();
        assert_eq!(applicable_evidence(&item, Some(&no_command)), TestedState::NotRecorded);
        let mut no_login = evidence(1, "tree-a");
        no_login.attested_by = None;
        assert_eq!(applicable_evidence(&item, Some(&no_login)), TestedState::NotRecorded);
    }

    #[test]
    fn evidence_without_a_fix_or_its_effect_is_not_applicable() {
        let mut unfixed = fixed_item("tree-a");
        unfixed.fix_done = false;
        assert_eq!(
            applicable_evidence(&unfixed, Some(&evidence(1, "tree-a"))),
            TestedState::NotRecorded
        );
        let mut no_effect = fixed_item("tree-a");
        no_effect.fix_effect = None;
        assert_eq!(
            applicable_evidence(&no_effect, Some(&evidence(1, "tree-a"))),
            TestedState::NotRecorded
        );
    }

    #[test]
    fn changing_the_fix_tree_invalidates_the_evidence_and_drops_the_stage() {
        let tested_tree = evidence(1, "tree-a");
        let mut item = fixed_item("tree-a");
        assert_eq!(derive_stage(&item, Some(&tested_tree), false), ReplyStage::Committed);

        item.fix_effect = Some(FixEffect {
            before_tree: "before".into(),
            after_tree: "tree-b".into(),
        });
        assert_eq!(derive_stage(&item, Some(&tested_tree), true), ReplyStage::AppliedLocally);
    }

    #[test]
    fn a_stored_publication_flag_is_not_proof_of_publication() {
        let ev = evidence(1, "tree-a");
        let mut item = fixed_item("tree-a");
        item.fix_uncommitted = false;
        assert_eq!(
            derive_stage(&item, Some(&ev), false),
            ReplyStage::Committed,
            "without a fresh remote read a commit is not published"
        );
        assert_eq!(derive_stage(&item, Some(&ev), true), ReplyStage::Published);
    }

    #[test]
    fn stages_advance_in_order_with_valid_evidence() {
        let ev = evidence(1, "tree-a");
        let mut item = fixed_item("tree-a");
        item.fix_commit = None;
        assert_eq!(derive_stage(&item, Some(&ev), false), ReplyStage::Tested);
        item.fix_commit = Some("abc".into());
        assert_eq!(derive_stage(&item, Some(&ev), false), ReplyStage::Committed);
        assert_eq!(derive_stage(&item, Some(&ev), true), ReplyStage::Published);
        assert!(ReplyStage::Suggested < ReplyStage::Published);
    }

    #[test]
    fn a_reply_claim_needs_evidence_and_a_remote_read_together() {
        let ev = evidence(1, "tree-a");
        let item = fixed_item("tree-a");
        assert_eq!(reply_claim_allowed(&item, Some(&ev), true), Ok(()));
        assert_eq!(
            reply_claim_allowed(&item, None, true),
            Err("no passing test evidence for this fix is recorded")
        );
        assert_eq!(
            reply_claim_allowed(&item, Some(&ev), false),
            Err("the fix is not confirmed on the pull request's branch")
        );
        let mut unfixed = fixed_item("tree-a");
        unfixed.fix_done = false;
        assert_eq!(reply_claim_allowed(&unfixed, Some(&ev), true), Err("the fix is not made"));
    }

    #[test]
    fn evidence_survives_a_restart_as_the_same_record() {
        let ev = evidence(1, "tree-a");
        let json = serde_json::to_string(&ev).unwrap();
        let back: FixTestEvidence = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
        assert!(json.contains("\"source\":\"human_attested\""), "{json}");
        assert!(json.contains("\"comment_id\":1"), "{json}");
    }
}
