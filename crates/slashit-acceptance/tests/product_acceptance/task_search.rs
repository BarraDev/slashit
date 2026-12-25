// SPDX-License-Identifier: MPL-2.0
//! Searching Tasks from the Board and the List.
//!
//! One query narrows both views to the same Tasks, survives switching between
//! them, never reaches into another Project, and tells an empty Project apart
//! from a search that matches nothing. Matching itself is unit tested in the
//! frontend; this journey holds the page to it, at an ordinary and a narrow
//! window.

use super::*;

const SEARCH: &str = "[data-testid=\"task-search\"]";
const CLEAR: &str = "[data-testid=\"task-search-clear\"]";
const TOGGLE: &str = "[data-testid=\"task-search-toggle\"]";
const CLOSE: &str = "[data-testid=\"task-search-close\"]";
const CONTROL: &str = "\u{e009}";
const DRAWER: &str = "[data-testid=\"task-drawer\"]";
const ESCAPE: &str = "\u{e00c}";

/// What the Tasks page shows, read in one pass.
const READ_PAGE: &str = r#"
const text = (selector) => [...document.querySelectorAll(selector)].map((n) => n.textContent.trim());
const input = document.querySelector('[data-testid="task-search"]');
const status = document.querySelector('[data-testid="task-search-status"]');
const columns = document.querySelector('[data-testid="kanban-columns"]');
if (!columns) return null;
const list = columns.getAttribute('data-layout') === 'list';
return {
  layout: columns.getAttribute('data-layout'),
  open: !!input,
  query: input ? input.value : '',
  focused: !!input && document.activeElement === input,
  drawer: !!document.querySelector('[data-testid="task-drawer"]'),
  toggleFocused: document.activeElement === document.querySelector('[data-testid="task-search-toggle"]'),
  status: status ? status.textContent.trim() : '',
  titles: text(list ? '[data-testid="task-row-title"]' : '[data-testid="task-title"]').sort(),
  text: columns.textContent,
};
"#;

#[tokio::test(flavor = "multi_thread")]
async fn one_search_narrows_the_board_and_the_list_alike() {
    let context = TestContext::new("task_search").expect("harness setup");
    let outcome = async {
        let session = context.start_session("task-search").await?;
        let outcome = search_journey(session.driver()).await;
        context
            .close_session(session, "task-search", &outcome)
            .await?;
        outcome
    }
    .await;
    context.finish(outcome);
}

async fn search_journey(driver: &WebDriver) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let alpha = project(driver, "Search Alpha").await?;
    let beta = project(driver, "Search Beta").await?;
    let empty = project(driver, "Search Empty").await?;
    let needle = task(driver, &alpha, "Alpha needle", "Plain description").await?;
    task(driver, &alpha, "Alpha other", "Mentions a haystack").await?;
    task(driver, &beta, "Beta needle", "Belongs elsewhere").await?;
    open_board(driver, &alpha).await?;

    let everything = ["Alpha needle", "Alpha other"];
    // The search starts collapsed behind its toolbar button.
    await_page(driver, "every task with the search collapsed", |p| {
        p.titles == everything && !p.open
    })
    .await?;

    // Ctrl+F opens it and focuses the box; Escape closes it and returns to the button.
    shortcut_find(driver).await?;
    await_page(driver, "the search opened and focused by Ctrl+F", |p| {
        p.open && p.focused && p.query.is_empty()
    })
    .await?;
    ui::send_keys(&ui::visible(driver, SEARCH).await?, SEARCH, ESCAPE).await?;
    await_page(driver, "the search closed by Escape", |p| {
        !p.open && p.toggle_focused && p.titles == everything
    })
    .await?;

    // Title, description and short ID each find the same Tasks in both views.
    for (query, expected) in [
        ("needle", vec!["Alpha needle"]),
        ("HAYSTACK", vec!["Alpha other"]),
        (&needle[..8], vec!["Alpha needle"]),
    ] {
        type_query(driver, query).await?;
        for layout in ["list", "board"] {
            switch_to(driver, layout).await?;
            await_page(
                driver,
                &format!("{expected:?} for {query:?} in the {layout}"),
                |p| {
                    p.layout == layout
                        && p.query == query
                        && p.titles == expected
                        && p.status == "1 of 2 tasks match."
                },
            )
            .await?;
        }
        press(driver, CLEAR).await?;
        await_page(driver, "every task after clearing", |p| {
            p.query.is_empty() && p.focused && p.titles == everything
        })
        .await?;
    }

    // A result opens its own Task, from either view.
    type_query(driver, "needle").await?;
    for (layout, result) in [
        ("board", "[data-testid=\"task-card\"]"),
        ("list", "[data-testid=\"task-row-status\"]"),
    ] {
        switch_to(driver, layout).await?;
        press(driver, result).await?;
        let drawer = ui::visible(driver, DRAWER).await?;
        let shown = drawer.attr("data-task-id").await?;
        if shown.as_deref() != Some(needle.as_str()) {
            bail!("the {layout} result opened {shown:?}, not {needle}");
        }
        // The open drawer owns the keyboard: Ctrl+F leaves the search alone,
        // so the next Escape closes the drawer, not the search behind it.
        shortcut_find(driver).await?;
        press_key(driver, ESCAPE).await?;
        await_page(
            driver,
            "the drawer closed and the query kept behind it",
            |p| !p.drawer && p.open && p.query == "needle",
        )
        .await?;
        // With the drawer gone, Ctrl+F reaches the search again.
        shortcut_find(driver).await?;
        await_page(
            driver,
            "the search focused by Ctrl+F after the drawer",
            |p| p.focused && p.query == "needle",
        )
        .await?;
    }

    // Closing the search clears the query, so no Task stays hidden, and the
    // button reopens an empty box.
    type_query(driver, "needle").await?;
    press(driver, CLOSE).await?;
    await_page(driver, "every task after closing", |p| {
        !p.open && p.toggle_focused && p.titles == everything
    })
    .await?;
    press(driver, TOGGLE).await?;
    await_page(driver, "an empty box after reopening", |p| {
        p.open && p.query.is_empty() && p.focused
    })
    .await?;

    // No match is said as such, in both views, and Escape clears it.
    type_query(driver, "zzz-nothing").await?;
    for layout in ["board", "list"] {
        switch_to(driver, layout).await?;
        await_page(driver, &format!("no match in the {layout}"), |p| {
            p.titles.is_empty()
                && p.status == "No tasks match \u{201c}zzz-nothing\u{201d}."
                && !p.text.contains("No tasks yet.")
                && (layout == "list" || p.text.contains("No matching tasks"))
        })
        .await?;
    }
    ui::send_keys(&ui::visible(driver, SEARCH).await?, SEARCH, ESCAPE).await?;
    await_page(driver, "every task after Escape", |p| {
        !p.open && p.query.is_empty() && p.titles == everything
    })
    .await?;

    // A narrow window keeps the whole search on screen and the page unwidened.
    driver
        .set_window_rect(0, 0, 700, 560)
        .await
        .context("could not narrow the window")?;
    type_query(driver, "a query long enough to need wrapping at this width").await?;
    for layout in ["board", "list"] {
        switch_to(driver, layout).await?;
        assert_fits(driver, layout).await?;
    }
    driver
        .set_window_rect(0, 0, 1280, 800)
        .await
        .context("could not restore the window")?;

    // Another Project starts with no query and searches only its own Tasks.
    select(driver, &beta).await?;
    await_page(driver, "the other project unsearched", |p| {
        !p.open && p.query.is_empty() && p.titles == ["Beta needle"]
    })
    .await?;
    type_query(driver, "alpha").await?;
    await_page(driver, "nothing of the first project", |p| {
        p.titles.is_empty() && p.status == "No tasks match \u{201c}alpha\u{201d}."
    })
    .await?;

    // A Project with no Tasks is empty, with or without a query.
    select(driver, &empty).await?;
    switch_to(driver, "list").await?;
    await_page(driver, "an empty list", |p| {
        p.query.is_empty() && p.text.contains("No tasks yet.")
    })
    .await?;
    type_query(driver, "needle").await?;
    await_page(driver, "an empty list under a search", |p| {
        p.text.contains("No tasks yet.") && p.status.is_empty()
    })
    .await?;
    switch_to(driver, "board").await?;
    await_page(driver, "an empty board under a search", |p| {
        p.text.contains("No tasks in backlog")
            && !p.text.contains("No matching tasks")
            && p.status.is_empty()
    })
    .await
}

#[derive(Debug, Default)]
struct Page {
    layout: String,
    open: bool,
    query: String,
    focused: bool,
    drawer: bool,
    toggle_focused: bool,
    status: String,
    titles: Vec<String>,
    text: String,
}

async fn await_page(driver: &WebDriver, what: &str, accept: impl Fn(&Page) -> bool) -> Result<()> {
    let started = Instant::now();
    loop {
        let found = page(driver, READ_PAGE, vec![]).await?;
        let text = |key: &str| {
            found
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let flag = |key: &str| found.get(key).and_then(Value::as_bool).unwrap_or(false);
        let shown = Page {
            layout: text("layout"),
            open: flag("open"),
            drawer: flag("drawer"),
            toggle_focused: flag("toggleFocused"),
            query: text("query"),
            focused: found
                .get("focused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            status: text("status"),
            titles: found
                .get("titles")
                .and_then(Value::as_array)
                .map(|t| {
                    t.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            text: text("text"),
        };
        if !found.is_null() && accept(&shown) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the Tasks page never showed {what}; it last showed {shown:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Press Ctrl+F, as a person would.
async fn shortcut_find(driver: &WebDriver) -> Result<()> {
    driver
        .action_chain()
        .key_down(CONTROL.chars().next().expect("a key"))
        .key_down('f')
        .key_up('f')
        .key_up(CONTROL.chars().next().expect("a key"))
        .perform()
        .await
        .context("could not press Ctrl+F")
}

/// Press one key wherever the focus is, as a person would.
async fn press_key(driver: &WebDriver, key: &str) -> Result<()> {
    let key = key.chars().next().expect("a key");
    driver
        .action_chain()
        .key_down(key)
        .key_up(key)
        .perform()
        .await
        .with_context(|| format!("could not press {key:?}"))
}

/// Replace the query by typing, as a person would, opening the search first.
async fn type_query(driver: &WebDriver, query: &str) -> Result<()> {
    if driver.find(By::Css(SEARCH)).await.is_err() {
        press(driver, TOGGLE).await?;
    }
    let input = ui::visible(driver, SEARCH).await?;
    input
        .clear()
        .await
        .context("could not empty the search box")?;
    ui::send_keys(&input, SEARCH, query)
        .await
        .context("could not type into the search box")?;
    await_page(driver, &format!("the query {query:?}"), |p| {
        p.query == query
    })
    .await
}

async fn press(driver: &WebDriver, selector: &str) -> Result<()> {
    let element = ui::visible(driver, selector).await?;
    ui::click(&element, selector)
        .await
        .with_context(|| format!("could not press {selector}"))
}

async fn switch_to(driver: &WebDriver, layout: &str) -> Result<()> {
    press(driver, &format!("[data-testid=\"tasks-view-{layout}\"]")).await?;
    await_page(driver, &format!("the {layout}"), |p| p.layout == layout).await
}

/// Switch Project without reloading, so state could carry over if it were kept.
async fn select(driver: &WebDriver, project_id: &str) -> Result<()> {
    press(
        driver,
        &format!("[data-testid=\"rail-project-{project_id}\"]"),
    )
    .await
}

async fn assert_fits(driver: &WebDriver, layout: &str) -> Result<()> {
    let measured = page(
        driver,
        r#"
          const board = document.querySelector('[data-testid="kanban-board"]').getBoundingClientRect();
          const inside = ['task-search-toggle', 'task-search', 'task-search-clear', 'task-search-close', 'task-search-status'].map((id) => {
            const r = document.querySelector(`[data-testid="${id}"]`).getBoundingClientRect();
            return r.width > 0 && r.left >= board.left - 1 && r.right <= board.right + 1
              && r.right <= innerWidth + 1 && r.bottom <= innerHeight + 1;
          });
          return {
            inside: inside,
            width: innerWidth,
            pageWidth: document.documentElement.scrollWidth,
          };
        "#,
        vec![],
    )
    .await?;
    let fits = measured["inside"] == json!([true, true, true, true, true])
        && measured["pageWidth"].as_f64() <= measured["width"].as_f64();
    if !fits {
        bail!("the search does not fit the narrow {layout}: {measured}");
    }
    Ok(())
}

pub(super) async fn project(driver: &WebDriver, name: &str) -> Result<String> {
    let created = ui::invoke(
        driver,
        "create_project",
        json!({"name": name, "repositoryId": Value::Null, "agentType": "claude_code"}),
    )
    .await?;
    created_id(created, "create_project")
}

async fn task(
    driver: &WebDriver,
    project_id: &str,
    title: &str,
    description: &str,
) -> Result<String> {
    let created = ui::invoke(
        driver,
        "create_task",
        json!({"params": {
            "projectId": project_id, "title": title, "description": description,
            "model": "default", "planningMode": false, "dependencies": [],
            "category": Value::Null, "priority": Value::Null, "complexity": Value::Null,
            "impact": Value::Null, "securitySeverity": Value::Null, "githubIssueUrl": Value::Null,
            "gitlabIssueUrl": Value::Null, "linearTicketId": Value::Null }}),
    )
    .await?;
    created_id(created, "create_task")
}
