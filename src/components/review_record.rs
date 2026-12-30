// SPDX-License-Identifier: MPL-2.0
//! Attaching the async-safety review record to the commit the branch is at.
//! Evidence only: nothing here approves the Task.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::models::Task;
use crate::services::clipboard_service::write_text;
use crate::services::pr_service::{
    attach_task_review_record, get_task_review_record, ReviewRecordStatus,
};

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// Whether `draft` is the stored record of another commit than `tip`,
/// unchanged. Attaching it would pass an old review off as this commit's.
fn is_earlier_record(draft: &str, record: Option<(&str, &str)>, tip: Option<&str>) -> bool {
    record.is_some_and(|(commit, text)| {
        tip.is_some_and(|tip| tip != commit) && draft.trim().replace("\r\n", "\n") == text
    })
}

/// What fills an untouched, empty box: the stored record's text, and the
/// commit that text was written for, which need not be where the branch is.
fn seed<'a>(
    typed: bool,
    draft: &str,
    record: Option<(&'a str, &'a str)>,
) -> Option<(&'a str, &'a str)> {
    record.filter(|_| !typed && draft.is_empty())
}

/// The commit the draft was written for: the stored record's for text filled
/// in from it, otherwise the tip shown when the text first appeared. An
/// emptied box starts over.
fn bind_draft(bound: Option<String>, draft: &str, tip: Option<&str>) -> Option<String> {
    if draft.trim().is_empty() {
        None
    } else {
        bound.or_else(|| tip.map(str::to_string))
    }
}

/// Whether the branch left the commit the draft was written for, so that
/// attaching it needs the person to say it was reviewed against the new one.
fn has_moved(bound: Option<&str>, tip: Option<&str>) -> bool {
    bound.zip(tip).is_some_and(|(bound, tip)| bound != tip)
}

/// Whether `draft` holds text that leaving the Task would lose.
fn is_unattached(draft: &str, stored: Option<&str>) -> bool {
    let draft = draft.trim().replace("\r\n", "\n");
    !draft.is_empty() && stored != Some(draft.as_str())
}

#[component]
pub fn ReviewRecordPanel(
    task_id: Uuid,
    task: Memo<Option<Task>>,
    /// Set while the box holds text that is not attached.
    unsaved: RwSignal<bool>,
) -> impl IntoView {
    let status = RwSignal::new(None::<ReviewRecordStatus>);
    let draft = RwSignal::new(String::new());
    // Set once the person types: the box is theirs then, also when emptied.
    let typed = RwSignal::new(false);
    let draft_tip = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    // The attach result is kept apart from a failed read, so neither hides the other.
    let result = RwSignal::new(None::<String>);
    let read_error = RwSignal::new(None::<String>);
    // Only the answer to the latest read is applied.
    let latest = StoredValue::new(0u64);

    let load = move || {
        let Some(mine) = latest.try_update_value(|n| {
            *n += 1;
            *n
        }) else {
            return;
        };
        spawn_local(async move {
            let answer = get_task_review_record(task_id.to_string()).await;
            if latest.try_get_value() != Some(mine) {
                return;
            }
            match answer {
                Ok(answer) => {
                    let record = answer
                        .record
                        .as_ref()
                        .map(|r| (r.commit.as_str(), r.text.as_str()));
                    let seeded = typed
                        .try_get_untracked()
                        .zip(draft.try_get_untracked())
                        .and_then(|(typed, draft)| seed(typed, &draft, record));
                    if let Some((commit, text)) = seeded {
                        draft.try_set(text.to_string());
                        draft_tip.try_set(Some(commit.to_string()));
                    }
                    // Text typed before any tip was read.
                    if let Some(text) = draft.try_get_untracked() {
                        draft_tip.try_update(|bound| {
                            *bound = bind_draft(bound.take(), &text, answer.tip.as_deref());
                        });
                    }
                    status.try_set(Some(answer));
                    read_error.try_set(None);
                }
                Err(e) => {
                    read_error.try_set(Some(e));
                }
            }
        });
    };
    Effect::new(move |_| {
        // The branch may have moved whenever the task record changes.
        task.with(|_| ());
        load();
    });

    Effect::new(move |_| {
        let held = status.with(|s| {
            let stored = s.as_ref().and_then(|s| s.record.as_ref()).map(|r| r.text.as_str());
            draft.with(|d| is_unattached(d, stored))
        });
        // An attach in flight holds the drawer too, so its result is seen.
        unsaved.set(held || busy.get());
    });
    on_cleanup(move || {
        unsaved.try_set(false);
    });

    let tip = move || status.with(|s| s.as_ref().and_then(|s| s.tip.clone()));
    let recorded = move || status.with(|s| s.as_ref().and_then(|s| s.record.as_ref().map(|r| r.commit.clone())));
    let tip_error = move || status.with(|s| s.as_ref().and_then(|s| s.tip_error.clone()));

    let unchanged = move || {
        status.with(|s| {
            let s = s.as_ref();
            let record = s
                .and_then(|s| s.record.as_ref())
                .map(|r| (r.commit.as_str(), r.text.as_str()));
            draft.with(|d| is_earlier_record(d, record, s.and_then(|s| s.tip.as_deref())))
        })
    };

    let moved_from = move || {
        let now = tip();
        draft_tip.with(|bound| bound.clone().filter(|b| has_moved(Some(b), now.as_deref())))
    };
    let confirm_tip = move |_| draft_tip.set(tip());

    // The commit sent is the one the button names.
    let attach = move |_| {
        let Some(commit) = tip() else { return };
        busy.set(true);
        result.set(None);
        let text = draft.get_untracked();
        spawn_local(async move {
            match attach_task_review_record(task_id.to_string(), commit, text).await {
                Ok(record) => {
                    result.try_set(Some(format!("Attached to {}.", short(&record.commit))));
                    status.try_update(|s| {
                        if let Some(s) = s {
                            s.record = Some(record);
                            // The old record's, until the read below answers.
                            s.section = None;
                        }
                    });
                }
                Err(e) => {
                    result.try_set(Some(e));
                }
            }
            busy.try_set(false);
            load();
        });
    };
    let section = move || status.with(|s| s.as_ref().and_then(|s| s.section.clone()));
    let copy = move |_| {
        let (Some(text), Some(commit)) = (section(), recorded()) else { return };
        spawn_local(async move {
            let outcome = match write_text(&text).await {
                Ok(()) => format!("Copied the section for {}.", short(&commit)),
                Err(e) => format!("The section was not copied: {e}."),
            };
            result.try_set(Some(outcome));
        });
    };
    view! {
        <details data-testid="review-record" class="rounded-lg border border-white/10 bg-white/[0.03] p-3">
            <summary class="text-xs font-semibold uppercase tracking-wide text-white/50">"Async-safety review record"</summary>
            <div class="space-y-2 pt-2">
                <p class="text-xs text-white/50">
                    "Paste the record in the format of docs/engineering/async-safety.md. A new pull request for that commit carries it. The description of an existing pull request is not changed, so copy the section and add it there by hand. Attaching it approves nothing."
                </p>
                <p data-testid="review-record-state" class="text-xs text-white/70">
                    {move || match (recorded(), tip()) {
                        (None, _) => "No record is attached.".to_string(),
                        (Some(at), None) if tip_error().is_some() => format!("Attached for {}.", short(&at)),
                        (Some(at), Some(now)) if at == now => format!("Attached for {}, where the branch is now.", short(&at)),
                        (Some(at), _) => format!("Attached for {}, which is not where the branch is now.", short(&at)),
                    }}
                </p>
                {move || tip_error().map(|e| view! {
                    <p data-testid="review-record-tip-error" class="text-xs text-amber-200/80">
                        {format!("The branch could not be read: {e}")}
                    </p>
                })}
                <textarea
                    data-testid="review-record-text"
                    aria-label="Async-safety review record"
                    rows="10"
                    class="w-full rounded-lg bg-black/40 border border-white/10 p-2 text-sm font-mono text-white/85"
                    prop:value=move || draft.get()
                    on:input=move |ev| {
                        typed.set(true);
                        let text = event_target_value(&ev);
                        let now = status.with_untracked(|s| s.as_ref().and_then(|s| s.tip.clone()));
                        draft_tip.update(|bound| *bound = bind_draft(bound.take(), &text, now.as_deref()));
                        draft.set(text);
                    }
                ></textarea>
                <Show when=unchanged>
                    <p data-testid="review-record-earlier" class="text-xs text-amber-200/80">
                        "This is the earlier commit's record. Review the new commit and update it before attaching."
                    </p>
                </Show>
                // An unchanged earlier record is refused outright, above.
                {move || moved_from().filter(|_| !unchanged()).map(|from| {
                    let now = tip().unwrap_or_default();
                    view! {
                        <div data-testid="review-record-moved" class="space-y-1 text-xs text-amber-200/80">
                            <p>
                                {format!(
                                    "This text was written for {}, and the branch is now at {}. Review the new commit and update the record before attaching.",
                                    short(&from),
                                    short(&now),
                                )}
                            </p>
                            <button
                                data-testid="review-record-confirm-tip"
                                class="px-3 py-1.5 rounded-lg bg-white/5 text-white/80 hover:bg-white/10"
                                on:click=confirm_tip
                            >
                                {format!("I reviewed this text against {}", short(&now))}
                            </button>
                        </div>
                    }
                })}
                <div class="flex flex-wrap gap-2">
                    <button
                        data-testid="review-record-attach"
                        class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/80 hover:bg-white/10 disabled:opacity-50"
                        disabled=move || busy.get() || tip().is_none() || unchanged() || moved_from().is_some() || draft.with(|d| d.trim().is_empty())
                        on:click=attach
                    >
                        {move || match tip() {
                            Some(tip) => format!("Attach to {}", short(&tip)),
                            None => "No commit to attach to".to_string(),
                        }}
                    </button>
                    <Show when=move || section().is_some()>
                        <button
                            data-testid="review-record-copy"
                            class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/80 hover:bg-white/10"
                            on:click=copy
                        >
                            {move || format!("Copy section for {}", short(&recorded().unwrap_or_default()))}
                        </button>
                    </Show>
                </div>
                {move || result.get().map(|m| view! { <p data-testid="review-record-result" role="status" class="text-xs text-white/70">{m}</p> })}
                {move || read_error.get().map(|m| view! { <p role="alert" class="text-xs text-amber-200/80">{m}</p> })}
            </div>
        </details>
    }
}

#[cfg(test)]
mod tests {
    use super::{bind_draft, has_moved, is_earlier_record, is_unattached, seed};

    #[test]
    fn a_draft_stays_bound_to_the_tip_it_was_written_for() {
        let bound = bind_draft(None, "Verdict: APPROVE", Some("a"));
        // The branch moves and the draft is edited: still written for `a`.
        let bound = bind_draft(bound, "Verdict: APPROVE.", Some("b"));
        assert_eq!(bound.as_deref(), Some("a"));
        assert!(has_moved(bound.as_deref(), Some("b")));
        assert!(!has_moved(bound.as_deref(), Some("a")));
        assert!(!has_moved(bound.as_deref(), None));
        // An emptied box is a new draft.
        assert_eq!(bind_draft(bound, " ", Some("b")), None);
        // Text typed before any tip was read takes the first one read.
        let early = bind_draft(None, "text", None);
        assert_eq!(bind_draft(early, "text", Some("b")).as_deref(), Some("b"));
    }

    #[test]
    fn an_edited_earlier_record_still_needs_the_new_commit_confirmed() {
        let record = Some(("old", "Verdict: APPROVE"));
        let (commit, text) = seed(false, "", record).unwrap();
        let bound = bind_draft(Some(commit.to_string()), text, Some("new"));
        let bound = bind_draft(bound, "Verdict: APPROVE.", Some("new"));
        assert!(has_moved(bound.as_deref(), Some("new")));
        // Text the person typed or emptied is not replaced.
        assert_eq!(seed(true, "", record), None);
        assert_eq!(seed(false, "typed", record), None);
    }

    #[test]
    fn typed_text_that_is_not_attached_is_unsaved() {
        assert!(is_unattached("Verdict: APPROVE", None));
        assert!(is_unattached("edited", Some("stored")));
        assert!(!is_unattached("stored\n", Some("stored")));
        assert!(!is_unattached("  ", Some("stored")));
    }

    #[test]
    fn only_an_unchanged_record_of_another_commit_is_held_back() {
        let record = Some(("old", "Verdict: APPROVE"));
        assert!(is_earlier_record("Verdict: APPROVE\n", record, Some("new")));
        assert!(!is_earlier_record("Verdict: INCONCLUSIVE", record, Some("new")));
        assert!(!is_earlier_record("Verdict: APPROVE", record, Some("old")));
        assert!(!is_earlier_record("Verdict: APPROVE", None, Some("new")));
    }
}
