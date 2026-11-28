// SPDX-License-Identifier: MPL-2.0
//! The lifecycle of a PR review fix, and the test evidence a fix-related reply
//! needs before it may claim the fix was tested.
//!
//! The stages are derived from the durable facts an item already keeps
//! ([`PrReviewItem::fix_done`], [`PrReviewItem::fix_effect`],
//! [`PrReviewItem::fix_commit`], [`PrReviewItem::fix_uncommitted`]) and from
//! [`FixTestEvidence`]. Nothing here is a separate stored state that could drift
//! from them. `Verified remotely` is not derived: it is a read-back of the pull
//! request's branch at one moment, so it exists only while that read is made.
//!
//! Test evidence is either an independent execution or an explicit Human
//! attestation. The two are kept apart because an attestation is a person's
//! claim, not a run SlashIt observed. Evidence is bound to the exact fix it was
//! made for, by the tree the fix produced. A later change to that tree voids it.
//! Unstructured agent output is never evidence.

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
    /// A commit carries the fix.
    Committed,
    /// The commit was pushed: no push is owed for this fix.
    Published,
}

/// Where a test result came from. The two are never conflated: a reply may say
/// whether a fix was tested, and which kind of testing it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestEvidenceSource {
    /// SlashIt ran the tests and recorded the outcome itself.
    Executed,
    /// A person stated the tests passed. This is their claim, not a run.
    HumanAttested,
}

/// A passing test result bound to one fix. A failing or unrecorded result is
/// not represented: it is simply not evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixTestEvidence {
    pub source: TestEvidenceSource,
    /// The tree the tested fix produced: [`crate::domain::task::FixEffect::after_tree`]
    /// at the time of testing. Evidence for any other tree does not apply.
    pub tested_tree: String,
    /// The login of the person who attested, for a Human attestation. `None`
    /// for an execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_by: Option<String>,
}

/// Whether a fix has recorded test evidence that still applies to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestedState<'a> {
    /// Valid evidence for the fix as it stands.
    Recorded(&'a FixTestEvidence),
    /// No evidence, or evidence for another tree. A reply may not say the fix
    /// was tested.
    NotRecorded,
}

/// The evidence for `item` if it still applies. It applies only while the fix
/// is made and its tree is the one the evidence was recorded for.
pub fn applicable_evidence<'a>(
    item: &PrReviewItem,
    evidence: Option<&'a FixTestEvidence>,
) -> TestedState<'a> {
    let (Some(evidence), Some(effect)) = (evidence, item.fix_effect.as_ref()) else {
        return TestedState::NotRecorded;
    };
    if item.fix_done && evidence.tested_tree == effect.after_tree {
        TestedState::Recorded(evidence)
    } else {
        TestedState::NotRecorded
    }
}

/// The furthest stage the durable facts reach for `item`.
pub fn derive_stage(item: &PrReviewItem, evidence: Option<&FixTestEvidence>) -> ReplyStage {
    if !item.fix_done {
        return ReplyStage::Suggested;
    }
    let tested = matches!(applicable_evidence(item, evidence), TestedState::Recorded(_));
    if !tested {
        return ReplyStage::AppliedLocally;
    }
    if item.fix_commit.is_none() {
        return ReplyStage::Tested;
    }
    if item.fix_uncommitted {
        return ReplyStage::Committed;
    }
    ReplyStage::Published
}

/// A key that names one reply on one resource and stays the same on every
/// retry. Two posts with the same key are one reply.
///
/// `host`, `repository` and `pull_request` are the caller's canonical identity
/// (lowercased repository). `kind` tells review and conversation comments apart.
pub fn reply_idempotency_key(
    host: &str,
    repository: &str,
    pull_request: u64,
    kind: &str,
    comment_id: u64,
) -> String {
    format!("{host}/{repository}/pull/{pull_request}/{kind}/{comment_id}")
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
            fix_commit: None,
            fix_effect: Some(FixEffect {
                before_tree: "before".into(),
                after_tree: after.into(),
            }),
            reply_posted: false,
            reply_uncertain: false,
            last_agent_summary: None,
            last_error: None,
            pr_reply_text: None,
            reply_comment_id: None,
        }
    }

    fn evidence(tree: &str) -> FixTestEvidence {
        FixTestEvidence {
            source: TestEvidenceSource::HumanAttested,
            tested_tree: tree.into(),
            attested_by: Some("reviewer".into()),
        }
    }

    #[test]
    fn evidence_applies_only_to_the_tree_it_was_recorded_for() {
        let item = fixed_item("tree-a");
        let good = evidence("tree-a");
        let other = evidence("tree-b");

        assert!(matches!(applicable_evidence(&item, Some(&good)), TestedState::Recorded(_)));
        assert_eq!(applicable_evidence(&item, Some(&other)), TestedState::NotRecorded);
        assert_eq!(applicable_evidence(&item, None), TestedState::NotRecorded);
    }

    #[test]
    fn evidence_without_a_fix_or_its_effect_is_not_applicable() {
        let mut unfixed = fixed_item("tree-a");
        unfixed.fix_done = false;
        assert_eq!(
            applicable_evidence(&unfixed, Some(&evidence("tree-a"))),
            TestedState::NotRecorded
        );
        let mut no_effect = fixed_item("tree-a");
        no_effect.fix_effect = None;
        assert_eq!(
            applicable_evidence(&no_effect, Some(&evidence("tree-a"))),
            TestedState::NotRecorded
        );
    }

    #[test]
    fn changing_the_fix_tree_invalidates_the_evidence_and_drops_the_stage() {
        let tested_tree = evidence("tree-a");
        let mut item = fixed_item("tree-a");
        assert_eq!(derive_stage(&item, Some(&tested_tree)), ReplyStage::Tested);

        item.fix_effect = Some(FixEffect {
            before_tree: "before".into(),
            after_tree: "tree-b".into(),
        });
        assert_eq!(derive_stage(&item, Some(&tested_tree)), ReplyStage::AppliedLocally);
    }

    #[test]
    fn stages_advance_in_order_with_valid_evidence() {
        let ev = evidence("tree-a");
        let mut item = fixed_item("tree-a");
        assert_eq!(derive_stage(&item, Some(&ev)), ReplyStage::Tested);

        item.fix_commit = Some("abc".into());
        item.fix_uncommitted = true;
        assert_eq!(derive_stage(&item, Some(&ev)), ReplyStage::Committed);

        item.fix_uncommitted = false;
        assert_eq!(derive_stage(&item, Some(&ev)), ReplyStage::Published);
    }

    #[test]
    fn an_unapproved_or_unfixed_item_is_only_suggested() {
        let mut item = fixed_item("tree-a");
        item.fix_done = false;
        assert_eq!(derive_stage(&item, None), ReplyStage::Suggested);
        assert!(ReplyStage::Suggested < ReplyStage::Published);
    }

    #[test]
    fn evidence_survives_a_restart_as_the_same_record() {
        let ev = evidence("tree-a");
        let json = serde_json::to_string(&ev).unwrap();
        let back: FixTestEvidence = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
        assert!(json.contains("\"source\":\"human_attested\""), "{json}");
    }

    #[test]
    fn the_idempotency_key_is_stable_per_reply_identity() {
        let first = reply_idempotency_key("github.com", "o/r", 7, "review", 42);
        let retry = reply_idempotency_key("github.com", "o/r", 7, "review", 42);
        let other_kind = reply_idempotency_key("github.com", "o/r", 7, "conversation", 42);
        assert_eq!(first, retry);
        assert_ne!(first, other_kind);
    }
}
