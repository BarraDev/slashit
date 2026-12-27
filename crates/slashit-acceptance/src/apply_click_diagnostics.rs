// SPDX-License-Identifier: MPL-2.0
//! Sanitized diagnostics for one press: Apply in PR Comment Review when an
//! approval is all there is to record.
//!
//! The page is watched from before the fix is ticked and read only after the
//! press has been answered. Nothing is asked of the page in between, so the
//! watch adds no delay that could let a short-lived state pass unseen. It only
//! listens and measures; it changes nothing the product or the driver reads.
//!
//! The CI failure artifact uploads `apply-click-diagnostics.json`. Every value
//! in it is a number, a boolean, a fixed word, or an identity that
//! [`crate::failure_record`] already publishes. No page text is copied: the
//! button's label is reduced to a word by [`label_word`].

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use thirtyfour::WebDriver;

use crate::{diagnostics, failure_record};

/// The file a journey writes into its artifact directory.
pub const FILE_NAME: &str = "apply-click-diagnostics.json";

const PAGE_TIMEOUT: Duration = Duration::from_secs(2);
/// Most samples, presses and list entries kept from the page.
const MAX_SAMPLES: usize = 40;
const MAX_PRESSES: usize = 20;
const MAX_LIST: usize = 8;
/// The dialog stacks at most this many parts.
const MAX_SECTIONS: usize = 12;

/// Samples the Apply button every 16 ms and keeps a sample only when something
/// in it changed. The first is always kept; after that the oldest go first.
/// It stops by itself after about a minute.
const WATCH: &str = r#"
const [applySelector, itemSelector] = arguments;
if (window.__slashitApplyWatch) { window.__slashitApplyWatch.stop(); }
const identity = (node) => {
  const marked = node && node.closest ? node.closest('[data-testid]') : null;
  return marked ? marked.getAttribute('data-testid') : node ? 'tag:' + node.tagName.toLowerCase() : null;
};
const box = (node) => {
  const r = node.getBoundingClientRect();
  return [r.left, r.top, r.right, r.bottom].map(Math.round);
};
const element = (node) => node ? { id: identity(node), tag: 'tag:' + node.tagName.toLowerCase(), box: box(node) } : null;
const disabled = (selector) => { const node = document.querySelector(selector); return node ? node.disabled : null; };
// Where a press on `target` would land: the driver aims for the middle of the
// part of it that is inside the window.
const measure = (target) => {
  if (!target) { return null; }
  const found = { box: box(target), point: null, hit: null, hit_target: null, clipped_by: null, clipping: [] };
  const r = target.getBoundingClientRect();
  const left = Math.max(0, r.left), right = Math.min(window.innerWidth, r.right);
  const top = Math.max(0, r.top), bottom = Math.min(window.innerHeight, r.bottom);
  const inView = right > left && bottom > top;
  const x = (left + right) / 2, y = (top + bottom) / 2;
  if (inView) {
    const hit = document.elementFromPoint(x, y);
    found.point = [Math.round(x), Math.round(y)];
    found.hit = element(hit);
    found.hit_target = !!hit && target.contains(hit);
  }
  for (let node = target.parentElement; node && node !== document.body; node = node.parentElement) {
    const style = getComputedStyle(node);
    if (style.overflowX !== 'visible' || style.overflowY !== 'visible') {
      const c = node.getBoundingClientRect();
      if (inView && !found.clipped_by && (x < c.left || x >= c.right || y < c.top || y >= c.bottom)) {
        found.clipped_by = element(node);
      }
      found.clipping.push(Object.assign(element(node), {
        scroll: [node.scrollLeft, node.scrollTop].map(Math.round),
        client: [node.clientWidth, node.clientHeight],
        content: [node.scrollWidth, node.scrollHeight],
      }));
    }
    if (style.position === 'fixed') { break; }
  }
  return found;
};
const read = () => {
  const apply = document.querySelector(applySelector);
  const item = document.querySelector(itemSelector);
  const tick = item && item.querySelector('[data-testid="pr-review-item-approve"]');
  const decision = item && item.querySelector('select');
  const modal = document.querySelector('[data-testid="pr-review-modal"]');
  const probe = window.__slashitProbe;
  return {
    label: apply ? apply.textContent.trim().slice(0, 64) : null,
    enabled: apply ? !apply.disabled : null,
    apply: measure(apply),
    checkbox: tick ? Object.assign({ checked: tick.checked, enabled: !tick.disabled }, measure(tick)) : null,
    decision: decision ? decision.value : null,
    busy: {
      progress_bar: !!(modal && modal.querySelector('[role="progressbar"]')),
      save_disabled: disabled('[data-testid="pr-review-save-instructions"]'),
      close_disabled: disabled('[data-testid="pr-review-close"]'),
      calls_in_flight: probe ? probe.calls.filter((c) => c.end_ms === null).map((c) => c.command) : null,
    },
    sections: modal ? [...modal.children].map(element) : [],
    viewport: [window.innerWidth, window.innerHeight],
  };
};
const watch = { samples: [], presses: [], dropped: 0, failed: 0 };
let last = null;
let ticks = 0;
const take = () => {
  try {
    const sample = read();
    const key = JSON.stringify(sample);
    if (key === last) { return; }
    last = key;
    watch.samples.push(Object.assign({ at_ms: Date.now() }, sample));
    if (watch.samples.length > 40) { watch.samples.splice(1, 1); watch.dropped += 1; }
  } catch (_) { watch.failed += 1; }
};
const press = (event) => {
  const apply = document.querySelector(applySelector);
  if (watch.presses.length >= 20) { watch.presses.shift(); }
  watch.presses.push({
    type: event.type, at_ms: Date.now(), trusted: event.isTrusted,
    on_apply: !!apply && apply.contains(event.target), target: identity(event.target),
    point: [event.clientX, event.clientY].map(Math.round),
    apply_enabled: apply ? !apply.disabled : null,
  });
};
const types = ['pointerdown', 'pointerup', 'click'];
for (const type of types) { window.addEventListener(type, press, { capture: true, passive: true }); }
const timer = setInterval(() => { ticks += 1; if (ticks > 4000) { watch.stop(); } else { take(); } }, 16);
watch.stop = () => {
  clearInterval(timer);
  for (const type of types) { window.removeEventListener(type, press, { capture: true }); }
};
watch.finish = () => {
  take();
  watch.stop();
  return { samples: watch.samples, presses: watch.presses, dropped: watch.dropped, failed: watch.failed };
};
window.__slashitApplyWatch = watch;
take();
return true;
"#;

const FINISH: &str = "return window.__slashitApplyWatch ? window.__slashitApplyWatch.finish() : null;";

/// How far the step got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Tick,
    AwaitLabel,
    Press,
    AwaitRefusal,
    Done,
}

impl Step {
    fn word(self) -> &'static str {
        match self {
            Self::Tick => "tick",
            Self::AwaitLabel => "await_label",
            Self::Press => "press",
            Self::AwaitRefusal => "await_refusal",
            Self::Done => "done",
        }
    }
}

/// Start watching `apply` and the review item at `item`. A page that cannot
/// take the watch is left alone, and the record then says so.
pub async fn watch(driver: &WebDriver, apply: &str, item: &str) {
    let install = driver.execute(WATCH, vec![json!(apply), json!(item)]);
    let _ = diagnostics::bounded_within(PAGE_TIMEOUT, install).await;
}

/// Stop the watch and write what it saw. `error` is what ended the step. Never
/// fails the journey: a problem here is printed and the step's own outcome stands.
pub async fn finish(driver: &WebDriver, artifacts: &Path, step: Step, error: Option<&anyhow::Error>) {
    let ended_ms = failure_record::now_ms();
    let read = diagnostics::bounded_within(PAGE_TIMEOUT, driver.execute(FINISH, vec![])).await;
    let raw = read.map(|reply| reply.json().clone()).unwrap_or(Value::Null);
    let error = error.map(|error| format!("{error:?}"));
    let record = record(&raw, step, ended_ms, error.as_deref());
    if let Err(error) = write(artifacts, &record) {
        eprintln!("[acceptance] could not write the Apply click diagnostics: {error:#}");
    }
}

fn write(artifacts: &Path, record: &Value) -> Result<()> {
    let path = artifacts.join(FILE_NAME);
    std::fs::write(&path, serde_json::to_vec_pretty(record)?)
        .with_context(|| format!("could not write {}", path.display()))
}

/// The button's label as a fixed word. A number of fixes is not kept.
fn label_word(label: &str) -> &'static str {
    match label {
        "No fixes to apply" => "no_fixes",
        "Record approvals" => "record_approvals",
        _ if label.starts_with("Applying") => "applying",
        _ if label.starts_with("Previewing") => "previewing",
        _ if label.starts_with("Apply ") => "apply_fixes",
        _ if label.starts_with("Dry-run ") => "dry_run_fixes",
        _ => "other",
    }
}

fn decision_word(decision: &str) -> &'static str {
    match decision {
        "fix" => "fix",
        "skip" => "skip",
        "question" => "question",
        _ => "other",
    }
}

/// Whether a press at the point the driver aims for would reach the control.
fn reach(control: &Value) -> &'static str {
    let Some(sides) = numbers(&control["box"], 4) else { return "absent" };
    if sides[2] <= sides[0] || sides[3] <= sides[1] {
        "no_box"
    } else if control["point"].is_null() {
        "outside_viewport"
    } else if control["hit_target"] == true {
        "hittable"
    } else if control["clipped_by"].is_object() {
        "clipped"
    } else {
        "covered"
    }
}

/// `value` as exactly `count` integers.
fn numbers(value: &Value, count: usize) -> Option<Vec<i64>> {
    let list = value.as_array().filter(|list| list.len() == count)?;
    list.iter().map(Value::as_i64).collect()
}

/// The last `max` entries of `value`, each rebuilt by `item`.
fn list(value: &Value, max: usize, item: impl Fn(&Value) -> Value) -> Vec<Value> {
    let items = value.as_array().map(Vec::as_slice).unwrap_or_default();
    items[items.len().saturating_sub(max)..].iter().map(item).collect()
}

fn identity(value: &Value) -> Option<String> {
    value.as_str().map(failure_record::testid)
}

fn element(value: &Value) -> Value {
    if !value.is_object() {
        return Value::Null;
    }
    json!({ "id": identity(&value["id"]), "tag": identity(&value["tag"]), "box": numbers(&value["box"], 4) })
}

/// Where a control was and what a press on it would have hit.
fn control(raw: &Value) -> Value {
    json!({
        "reach": reach(raw),
        "box": numbers(&raw["box"], 4),
        "point": numbers(&raw["point"], 2),
        "hit": element(&raw["hit"]),
        "clipped_by": element(&raw["clipped_by"]),
        "clipping": list(&raw["clipping"], MAX_LIST, |node| {
            let mut shown = element(node);
            if shown.is_object() {
                for key in ["scroll", "client", "content"] {
                    shown[key] = json!(numbers(&node[key], 2));
                }
            }
            shown
        }),
    })
}

fn sample(raw: &Value) -> Value {
    let busy = &raw["busy"];
    let mut checkbox = control(&raw["checkbox"]);
    checkbox["checked"] = json!(raw["checkbox"]["checked"].as_bool());
    checkbox["enabled"] = json!(raw["checkbox"]["enabled"].as_bool());
    json!({
        "at_ms": raw["at_ms"].as_u64(),
        "label": raw["label"].as_str().map(label_word),
        "enabled": raw["enabled"].as_bool(),
        "apply": control(&raw["apply"]),
        "checkbox": checkbox,
        "decision": raw["decision"].as_str().map(decision_word),
        "busy": {
            "progress_bar": busy["progress_bar"].as_bool(),
            "save_disabled": busy["save_disabled"].as_bool(),
            "close_disabled": busy["close_disabled"].as_bool(),
            "calls_in_flight": list(&busy["calls_in_flight"], MAX_LIST, |c| c.as_str().map(failure_record::command).into()),
        },
        "sections": list(&raw["sections"], MAX_SECTIONS, element),
        "viewport": numbers(&raw["viewport"], 2),
    })
}

/// Rebuild the page's answer field by field, so nothing it added is copied.
fn record(raw: &Value, step: Step, ended_ms: u64, error: Option<&str>) -> Value {
    let presses = list(&raw["presses"], MAX_PRESSES, |press| {
        let kind = press["type"].as_str();
        let kind = ["pointerdown", "pointerup", "click"].into_iter().find(|known| kind == Some(*known));
        json!({
            "type": kind,
            "at_ms": press["at_ms"].as_u64(),
            "trusted": press["trusted"].as_bool(),
            "on_apply": press["on_apply"].as_bool(),
            "target": identity(&press["target"]),
            "point": numbers(&press["point"], 2),
            "apply_enabled": press["apply_enabled"].as_bool(),
        })
    });
    let trusted_click = raw.is_object().then(|| {
        presses.iter().any(|p| p["type"] == "click" && p["on_apply"] == true && p["trusted"] == true)
    });
    json!({
        "schema_version": 1,
        "watched": raw.is_object(),
        "step": step.word(),
        "ended_ms": ended_ms,
        "error_words": error.map(failure_record::error_words),
        "http_status": error.and_then(failure_record::http_status),
        "trusted_click_on_apply": trusted_click,
        "samples": list(&raw["samples"], MAX_SAMPLES, sample),
        "samples_dropped": raw["dropped"].as_u64(),
        "samples_failed": raw["failed"].as_u64(),
        "presses": presses,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_control() -> Value {
        json!({
            "box": [900, 980, 1000, 1010], "point": [950, 995],
            "hit": { "id": "pr-review-modal", "tag": "tag:div", "box": [0, 0, 1280, 1024] },
            "hit_target": false, "clipped_by": null, "clipping": [],
        })
    }

    fn raw_sample() -> Value {
        json!({
            "at_ms": 5, "label": "Record approvals", "enabled": true, "decision": "fix",
            "apply": raw_control(), "checkbox": raw_control(),
            "busy": { "progress_bar": false, "calls_in_flight": ["get_approval_status"] },
            "sections": [{ "id": "pr-review-unrecorded", "tag": "tag:section", "box": [0, 0, 10, 10] }],
            "viewport": [1280, 1024],
        })
    }

    #[test]
    fn nothing_the_page_says_is_copied() {
        let mut leaking = raw_sample();
        leaking["label"] = json!("secret /home/someone");
        leaking["decision"] = json!("secret");
        leaking["extra"] = json!("secret");
        leaking["apply"]["hit"]["id"] = json!("secret Title");
        leaking["apply"]["hit"]["box"] = json!(["secret", 0, 0, 0]);
        leaking["checkbox"]["checked"] = json!("secret");
        leaking["sections"] = json!([{ "id": "secret Title" }, "secret"]);
        leaking["busy"]["calls_in_flight"] = json!(["secret"]);
        leaking["apply"]["clipping"] = json!([{ "id": "secret Title", "tag": "tag:secret", "scroll": "secret" }]);
        let raw = json!({
            "samples": [leaking], "dropped": "secret",
            "presses": [{ "type": "secret", "target": "secret Title", "trusted": "secret" }],
        });
        let written = record(&raw, Step::Press, 9, Some("secret element not interactable")).to_string();
        assert!(!written.contains("secret"), "{written}");
        assert!(written.contains("not_interactable"), "{written}");
    }

    #[test]
    fn reach_tells_clipped_covered_and_hittable_apart() {
        let mut sample = raw_control();
        assert_eq!(reach(&sample), "covered");
        sample["clipped_by"] = json!({ "id": "pr-review-modal" });
        assert_eq!(reach(&sample), "clipped");
        sample["clipped_by"] = Value::Null;
        sample["hit_target"] = json!(true);
        assert_eq!(reach(&sample), "hittable");
        sample["point"] = Value::Null;
        assert_eq!(reach(&sample), "outside_viewport");
        sample["box"] = json!([0, 0, 0, 0]);
        assert_eq!(reach(&sample), "no_box");
        sample["box"] = Value::Null;
        assert_eq!(reach(&sample), "absent");
    }

    #[test]
    fn only_a_trusted_click_on_apply_counts() {
        let clicked = |kind: &str, trusted: bool, on_apply: bool| {
            let raw = json!({ "presses": [{ "type": kind, "trusted": trusted, "on_apply": on_apply }] });
            record(&raw, Step::Done, 0, None)["trusted_click_on_apply"].clone()
        };
        assert_eq!(clicked("click", true, true), true);
        assert_eq!(clicked("click", false, true), false);
        assert_eq!(clicked("click", true, false), false);
        assert_eq!(clicked("pointerdown", true, true), false);
        let unread = record(&Value::Null, Step::Press, 0, None);
        assert_eq!(unread["watched"], false);
        assert!(unread["trusted_click_on_apply"].is_null());
    }

    #[test]
    fn the_record_is_bounded() {
        let raw = json!({ "samples": vec![raw_sample(); 500], "presses": vec![json!({}); 500] });
        let written = record(&raw, Step::Press, 0, None);
        assert_eq!(written["samples"].as_array().unwrap().len(), MAX_SAMPLES);
        assert_eq!(written["presses"].as_array().unwrap().len(), MAX_PRESSES);
    }
}
