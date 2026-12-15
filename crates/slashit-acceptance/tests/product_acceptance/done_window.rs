// SPDX-License-Identifier: MPL-2.0
//! The Done column's recent-window footer on the Board.
//!
//! Only Done Tasks that reached Done within the last day are shown by default.
//! Older ones are hidden and the footer after the last card says how many, with
//! a Show all action. With Show all on, the footer says how many completed Tasks
//! are shown and offers Show only recent. The footer scrolls with the cards, and
//! no control appears in the toolbar or the column header. The List shows the
//! same window with its own footer, and the Show all choice is shared with the
//! Board.
//!
//! Older Tasks are made by moving each to Done through the product, then giving
//! its Done Activity a fixed date in the past while the application is stopped.
//! The store is the one `tasks.toml` the application already reads back.

use super::task_search::project;
use super::*;

const RECENT: usize = 14;
const OLDER: usize = 6;
const STORE_MARKER: &str = "Done window recent 01";
const OLD_AT: &str = "2020-01-01T00:00:00Z";
const FOOTER: &str = "[data-testid=\"column-done\"] [data-testid=\"done-window-footer\"]";
const FOOTER_BUTTON: &str = "[data-testid=\"column-done\"] [data-testid=\"done-window-toggle\"]";
const LIST_FOOTER_BUTTON: &str = "[data-testid=\"done-window-footer\"] [data-testid=\"done-window-toggle\"]";

/// The Done column as the page renders it: its card titles, its footer, whether
/// the column's scrolling content overflows, whether the footer is its last
/// child (after the final card), whether the footer is in the visible part of the
/// scroller, and where the footer control appears (header or elsewhere).
const READ_DONE: &str = r#"
const column = document.querySelector('[data-testid="column-done"]');
if (!column) return null;
const scroller = column.querySelector('.overflow-y-auto');
const footer = column.querySelector('[data-testid="done-window-footer"]');
const titles = [...column.querySelectorAll('[data-testid="task-title"]')].map((n) => n.textContent.trim());
const box = scroller ? scroller.getBoundingClientRect() : null;
const fr = footer ? footer.getBoundingClientRect() : null;
// A pixel of rounding either side of the scroller's edges still counts as visible.
const footerInView = !!box && !!fr && fr.top >= box.top - 1 && fr.bottom <= box.bottom + 1;
return {
  titles: titles,
  footer: footer ? {
    count: footer.querySelector('[data-testid="done-window-count"]')?.textContent.trim() ?? null,
    label: footer.querySelector('[data-testid="done-window-toggle"]')?.textContent.trim() ?? null,
    expanded: footer.getAttribute('data-expanded'),
  } : null,
  overflows: scroller ? scroller.scrollHeight > scroller.clientHeight : null,
  footerIsLast: !!scroller && !!footer && scroller.lastElementChild === footer,
  footerInView: footerInView,
  controlsInHeader: column.querySelectorAll('.sticky [data-testid^="done-window"]').length,
  // The one toggle on the page, and it is the Done column's.
  controlsOnPage: document.querySelectorAll('[data-testid="done-window-toggle"]').length,
  controlsInColumn: column.querySelectorAll('[data-testid="done-window-toggle"]').length,
};
"#;

#[tokio::test(flavor = "multi_thread")]
async fn done_footer_reveals_and_hides_older_completed_tasks_in_the_done_column() {
    let context = TestContext::new("done_window").expect("harness setup");
    let outcome = journey(&context).await;
    context.finish(outcome);
}

async fn journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();

    // 1. Create the Tasks and move them to Done while nothing can start.
    let session = context.start_session("done-window-seed").await?;
    let seeded = seed(session.driver()).await;
    context.close_session(session, "done-window-seed", &seeded).await?;
    let project_id = seeded?;

    // 2. With the application stopped, age the older Done Tasks.
    age_older_done(&root)?;

    // 3. Start it again on the aged store and drive the footer.
    let session = context.start_session("done-window-view").await?;
    let shown = view(session.driver(), &project_id).await;
    context.close_session(session, "done-window-view", &shown).await?;
    shown
}

async fn seed(driver: &WebDriver) -> Result<String> {
    let project_id = project(driver, "Done Window Project").await?;
    // Nothing may start while the Tasks are moved: the queue takes one at a time
    // and promotes none on its own.
    ui::invoke(
        driver,
        "update_queue_config",
        json!({ "parallelTaskLimit": 1, "autoPromote": false, "useCoderabbit": false }),
    )
    .await?;
    let titles = (1..=RECENT)
        .map(|n| format!("Done window recent {n:02}"))
        .chain((1..=OLDER).map(|n| format!("Done window older {n:02}")));
    for title in titles {
        let created = ui::invoke(
            driver,
            "create_task",
            json!({"params": {
                "projectId": project_id, "title": title, "description": "Plain description",
                "model": "default", "planningMode": false, "dependencies": [],
                "category": Value::Null, "priority": "medium", "complexity": Value::Null,
                "impact": Value::Null, "securitySeverity": Value::Null, "githubIssueUrl": Value::Null,
                "gitlabIssueUrl": Value::Null, "linearTicketId": Value::Null }}),
        )
        .await?;
        let id = created_id(created, "create_task")?;
        ui::invoke(
            driver,
            "update_task_status",
            json!({ "taskId": id, "status": "done", "closeWithoutMerge": Value::Null }),
        )
        .await
        .with_context(|| format!("could not move {title:?} to done"))?;
    }
    Ok(project_id)
}

/// Gives each older Task's move into Done a fixed date long before the window.
fn age_older_done(root: &Path) -> Result<()> {
    let store = find_task_store(root)?;
    let text = std::fs::read_to_string(&store).with_context(|| format!("could not read {}", store.display()))?;
    let mut document: toml::Table = text
        .parse()
        .with_context(|| format!("{} is not valid TOML", store.display()))?;
    let tasks = document
        .get_mut("tasks")
        .and_then(toml::Value::as_array_mut)
        .context("the task store has no [[tasks]]")?;
    let mut aged = 0;
    for task in tasks.iter_mut().filter_map(toml::Value::as_table_mut) {
        let title = task.get("title").and_then(toml::Value::as_str).unwrap_or_default().to_string();
        if !title.starts_with("Done window older") {
            continue;
        }
        let activity = task
            .get_mut("activity")
            .and_then(toml::Value::as_array_mut)
            .with_context(|| format!("{title:?} has no activity"))?;
        let mut moved = 0;
        for entry in activity.iter_mut().filter_map(toml::Value::as_table_mut) {
            let kind = entry.get("kind").and_then(toml::Value::as_table);
            let to_done = kind.is_some_and(|k| {
                k.get("type").and_then(toml::Value::as_str) == Some("moved")
                    && k.get("to").and_then(toml::Value::as_str) == Some("done")
            });
            if to_done {
                entry.insert("at".into(), OLD_AT.into());
                moved += 1;
            }
        }
        if moved == 0 {
            bail!("{title:?} has no timestamped move into done to age");
        }
        aged += 1;
    }
    if aged != OLDER {
        bail!("aged {aged} older Done Tasks, expected {OLDER}");
    }
    std::fs::write(&store, toml::to_string_pretty(&document)?)
        .with_context(|| format!("could not write {}", store.display()))
}

/// The List as the page renders it: its row titles and its footer. The List has
/// no Done column, so the footer is the page's only one.
const READ_LIST: &str = r#"
const titles = [...document.querySelectorAll('[data-testid="task-row-title"]')].map((n) => n.textContent.trim());
const footer = document.querySelector('[data-testid="done-window-footer"]');
return {
  titles: titles,
  footer: footer ? {
    count: footer.querySelector('[data-testid="done-window-count"]')?.textContent.trim() ?? null,
    label: footer.querySelector('[data-testid="done-window-toggle"]')?.textContent.trim() ?? null,
    expanded: footer.getAttribute('data-expanded'),
  } : null,
};
"#;

/// The one `tasks.toml` that holds the Tasks this journey made.
fn find_task_store(root: &Path) -> Result<PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut found = Vec::new();
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "toml")
                && std::fs::read_to_string(&path).is_ok_and(|t| t.contains(STORE_MARKER))
            {
                found.push(path);
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(one.clone()),
        other => bail!("expected one task store naming {STORE_MARKER:?}, found {other:?}"),
    }
}

async fn view(driver: &WebDriver, project_id: &str) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    open_board(driver, project_id).await?;

    // Collapsed: the recent Tasks, a footer after the last card offering Show all.
    let recent: Vec<String> = (1..=RECENT).map(|n| format!("Done window recent {n:02}")).collect();
    let collapsed = await_done(driver, "the Done column collapsed", |v| {
        titles_are(v, &recent)
            && footer_is(v, &format!("{OLDER} older completed hidden"), "Show all", "false")
    })
    .await?;
    ensure_overflow_and_placement(&collapsed)?;

    // Expand from the footer after scrolling to it.
    scroll_to_footer(driver).await?;
    press(driver, FOOTER_BUTTON).await?;
    let all: Vec<String> = (1..=RECENT)
        .map(|n| format!("Done window recent {n:02}"))
        .chain((1..=OLDER).map(|n| format!("Done window older {n:02}")))
        .collect();
    let expanded = await_done(driver, "the Done column expanded", |v| {
        titles_are(v, &all) && footer_is(v, &format!("{} completed shown", RECENT + OLDER), "Show only recent", "true")
    })
    .await?;
    ensure_overflow_and_placement(&expanded)?;

    // The footer scrolls with the cards: scrolled to, it is in the visible column.
    // The cards animate as the column re-renders, so this waits for the layout.
    let started = Instant::now();
    loop {
        scroll_to_footer(driver).await?;
        let scrolled = page(driver, READ_DONE, vec![]).await?;
        if scrolled["footerInView"] == json!(true) {
            break;
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("after scrolling to the footer it is not in the visible column: {scrolled}");
        }
        tokio::time::sleep(POLL).await;
    }

    // Collapse from the footer again: the older cards are hidden once more.
    press(driver, FOOTER_BUTTON).await?;
    await_done(driver, "the Done column collapsed again", |v| {
        titles_are(v, &recent)
            && footer_is(v, &format!("{OLDER} older completed hidden"), "Show all", "false")
    })
    .await?;

    // The List renders the same window with its own footer.
    press(driver, "[data-testid=\"tasks-view-list\"]").await?;
    await_shown(driver, READ_LIST, "the List collapsed", |v| {
        titles_are(v, &recent)
            && footer_is(v, &format!("{OLDER} older completed hidden"), "Show all", "false")
    })
    .await?;

    // Show all from the List's footer; the Board then shows the same choice.
    press(driver, LIST_FOOTER_BUTTON).await?;
    await_shown(driver, READ_LIST, "the List expanded", |v| {
        titles_are(v, &all) && footer_is(v, &format!("{} completed shown", RECENT + OLDER), "Show only recent", "true")
    })
    .await?;
    press(driver, "[data-testid=\"tasks-view-board\"]").await?;
    await_done(driver, "the Board expanded after the List's Show all", |v| {
        titles_are(v, &all) && footer_is(v, &format!("{} completed shown", RECENT + OLDER), "Show only recent", "true")
    })
    .await
    .map(|_| ())
}

/// Every control the window adds sits in the Done column's scrolling content:
/// none in the column header, none elsewhere on the page.
fn ensure_overflow_and_placement(shown: &Value) -> Result<()> {
    if shown["overflows"] != json!(true) {
        bail!("the Done column does not overflow, so the footer is not reached by scrolling: {shown}");
    }
    if shown["footerIsLast"] != json!(true) {
        bail!("the footer is not the last child of the Done column's scrolling content: {shown}");
    }
    if shown["controlsInHeader"] != json!(0) || shown["controlsOnPage"] != json!(1) || shown["controlsInColumn"] != json!(1) {
        bail!("a Done window control is in the toolbar or column header: {shown}");
    }
    Ok(())
}

/// The cards shown, as a set: their order is the saved board position, which
/// this journey does not set.
fn titles_are(shown: &Value, want: &[String]) -> bool {
    let mut got: Vec<&str> = shown["titles"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut want: Vec<&str> = want.iter().map(String::as_str).collect();
    got.sort_unstable();
    want.sort_unstable();
    got == want
}

fn footer_is(shown: &Value, count: &str, label: &str, expanded: &str) -> bool {
    shown["footer"]["count"] == json!(count)
        && shown["footer"]["label"] == json!(label)
        && shown["footer"]["expanded"] == json!(expanded)
}

/// Poll the Done column until `ok` holds, naming what it showed when it never did.
async fn await_done(driver: &WebDriver, what: &str, ok: impl Fn(&Value) -> bool) -> Result<Value> {
    await_shown(driver, READ_DONE, what, ok).await
}

/// Poll the page with `script` until `ok` holds, naming what it showed when it never did.
async fn await_shown(driver: &WebDriver, script: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Result<Value> {
    let started = Instant::now();
    loop {
        let shown = page(driver, script, vec![]).await?;
        if ok(&shown) {
            return Ok(shown);
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the view never showed {what}; it showed {shown}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn scroll_to_footer(driver: &WebDriver) -> Result<()> {
    page(
        driver,
        &format!("document.querySelector('{FOOTER}').scrollIntoView({{ block: 'end' }}); return true;"),
        vec![],
    )
    .await
    .map(|_| ())
}

/// Click a control, as a person would.
async fn press(driver: &WebDriver, selector: &str) -> Result<()> {
    ui::visible(driver, selector)
        .await?
        .click()
        .await
        .with_context(|| format!("could not press {selector}"))
}
