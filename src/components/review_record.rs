// SPDX-License-Identifier: MPL-2.0
//! Attaching the async-safety review record to the commit the branch is at.
//! Evidence only: nothing here approves the Task.

use leptos::prelude::*;
use leptos::task::spawn_local;
use uuid::Uuid;

use crate::models::Task;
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
    let busy = RwSignal::new(false);
    let message = RwSignal::new(None::<String>);

    let load = move || {
        spawn_local(async move {
            match get_task_review_record(task_id.to_string()).await {
                Ok(answer) => {
                    if draft.try_with_untracked(|d| d.is_empty()) == Some(true) {
                        if let Some(record) = &answer.record {
                            draft.try_set(record.text.clone());
                        }
                    }
                    status.try_set(Some(answer));
                }
                Err(e) => {
                    message.try_set(Some(e));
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
        unsaved.set(held);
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

    // The commit sent is the one the button names.
    let attach = move |_| {
        let Some(commit) = tip() else { return };
        busy.set(true);
        let text = draft.get_untracked();
        spawn_local(async move {
            let answer = attach_task_review_record(task_id.to_string(), commit, text).await;
            message.try_set(answer.err());
            busy.try_set(false);
            load();
        });
    };
    view! {
        <details data-testid="review-record" class="rounded-lg border border-white/10 bg-white/[0.03] p-3">
            <summary class="text-xs font-semibold uppercase tracking-wide text-white/50">"Async-safety review record"</summary>
            <div class="space-y-2 pt-2">
                <p class="text-xs text-white/50">
                    "Paste the record in the format of docs/engineering/async-safety.md. A new pull request for that commit carries it. The description of an existing pull request is not changed, so add it there by hand. Attaching it approves nothing."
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
                    on:input=move |ev| draft.set(event_target_value(&ev))
                ></textarea>
                <Show when=unchanged>
                    <p data-testid="review-record-earlier" class="text-xs text-amber-200/80">
                        "This is the earlier commit's record. Review the new commit and update it before attaching."
                    </p>
                </Show>
                <div class="flex flex-wrap gap-2">
                    <button
                        data-testid="review-record-attach"
                        class="px-3 py-1.5 rounded-lg text-sm bg-white/5 text-white/80 hover:bg-white/10 disabled:opacity-50"
                        disabled=move || busy.get() || tip().is_none() || unchanged() || draft.with(|d| d.trim().is_empty())
                        on:click=attach
                    >
                        {move || match tip() {
                            Some(tip) => format!("Attach to {}", short(&tip)),
                            None => "No commit to attach to".to_string(),
                        }}
                    </button>
                </div>
                {move || message.get().map(|m| view! { <p role="status" class="text-xs text-amber-200/80">{m}</p> })}
            </div>
        </details>
    }
}

#[cfg(test)]
mod tests {
    use super::{is_earlier_record, is_unattached};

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
