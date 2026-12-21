// SPDX-License-Identifier: MPL-2.0
//! Sorting Tasks by priority on the Board and the List, with a search.
//!
//! The sort, its direction and the query are one page state. Switching between
//! the Board and the List keeps all three, and each view renders the same
//! Tasks in the same order. Ordering rules are unit tested in the frontend;
//! this journey holds the rendered page to them through the real controls.

use super::task_search::project;
use super::*;

const SEARCH: &str = "[data-testid=\"task-search\"]";
const SEARCH_TOGGLE: &str = "[data-testid=\"task-search-toggle\"]";
const SORT_PRIORITY: &str = "[data-testid=\"tasks-sort-priority\"]";
const SORT_DIRECTION: &str = "[data-testid=\"tasks-sort-direction\"]";

/// The rendered Tasks, read in one pass: which layout is shown, the query, the
/// sort buttons pressed, the direction label, and the titles in DOM order.
/// On the Board the titles come from every column in column order, so a
/// card's place in the list is its place on the page.
const READ_VIEW: &str = r#"
const columns = document.querySelector('[data-testid="kanban-columns"]');
if (!columns) return null;
const layout = columns.getAttribute('data-layout');
const input = document.querySelector('[data-testid="task-search"]');
const pressed = ['tasks-sort-board-order', 'tasks-sort-status', 'tasks-sort-priority']
  .filter((id) => document.querySelector(`[data-testid="${id}"]`)?.getAttribute('aria-pressed') === 'true');
const titleSelector = layout === 'list' ? '[data-testid="task-row-title"]' : '[data-testid="task-title"]';
return {
  layout: layout,
  query: input ? input.value : null,
  pressed: pressed,
  direction: document.querySelector('[data-testid="tasks-sort-direction"]')?.textContent.trim() ?? null,
  titles: [...columns.querySelectorAll(titleSelector)].map((n) => n.textContent.trim()),
};
"#;

#[tokio::test(flavor = "multi_thread")]
async fn priority_sort_and_search_hold_across_board_and_list_switches() {
    let context = TestContext::new("task_sort").expect("harness setup");
    let outcome = async {
        let session = context.start_session("task-sort").await?;
        let outcome = sort_journey(session.driver()).await;
        context.close_session(session, "task-sort", &outcome).await?;
        outcome
    }
    .await;
    context.finish(outcome);
}

async fn sort_journey(driver: &WebDriver) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let sorted = project(driver, "Sort Project").await?;
    // Created in this order, so the saved board position of each Task is its
    // place here. Two Medium Tasks test that a tie keeps its position order.
    task(driver, &sorted, "Sort urgent", "Plain description", "urgent").await?;
    task(driver, &sorted, "Sort medium first", "Plain description", "medium").await?;
    task(driver, &sorted, "Sort low", "Plain description", "low").await?;
    task(driver, &sorted, "Sort medium second", "Plain description", "medium").await?;
    task(driver, &sorted, "Sort high", "Plain description", "high").await?;
    task(driver, &sorted, "Unrelated urgent", "Plain description", "urgent").await?;
    open_board(driver, &sorted).await?;

    // Priority ascending: Urgent first, Low last. The two Urgent Tasks keep
    // their position order, and so do the two Medium Tasks.
    // The sort controls sit beside the search and exist only while it is open.
    press(driver, SEARCH_TOGGLE).await?;
    press(driver, SORT_PRIORITY).await?;
    await_view(
        driver,
        "the Board by priority, ascending",
        Expect {
            layout: "board",
            query: json!(""),
            pressed: &["tasks-sort-priority"],
            direction: "Ascending",
            titles: &[
                "Sort urgent",
                "Unrelated urgent",
                "Sort high",
                "Sort medium first",
                "Sort medium second",
                "Sort low",
            ],
        },
    )
    .await?;

    // Descending reverses the priority order. Ties still keep position order.
    press(driver, SORT_DIRECTION).await?;
    await_view(
        driver,
        "the Board by priority, descending",
        Expect {
            layout: "board",
            query: json!(""),
            pressed: &["tasks-sort-priority"],
            direction: "Descending",
            titles: &[
                "Sort low",
                "Sort medium first",
                "Sort medium second",
                "Sort high",
                "Sort urgent",
                "Unrelated urgent",
            ],
        },
    )
    .await?;

    // A search narrows the Board under the chosen sort.
    type_query(driver, "sort").await?;
    let matching = [
        "Sort low",
        "Sort medium first",
        "Sort medium second",
        "Sort high",
        "Sort urgent",
    ];
    await_view(
        driver,
        "the matching Tasks on the Board, descending by priority",
        Expect {
            layout: "board",
            query: json!("sort"),
            pressed: &["tasks-sort-priority"],
            direction: "Descending",
            titles: &matching,
        },
    )
    .await?;

    // The List keeps the query, the sort and its direction, and orders the
    // same rows the same way.
    press(driver, "[data-testid=\"tasks-view-list\"]").await?;
    await_view(
        driver,
        "the List with the query and sort kept",
        Expect {
            layout: "list",
            query: json!("sort"),
            pressed: &["tasks-sort-priority"],
            direction: "Descending",
            titles: &matching,
        },
    )
    .await?;

    // Back to the Board: the same state is still in effect.
    press(driver, "[data-testid=\"tasks-view-board\"]").await?;
    await_view(
        driver,
        "the Board with the query and sort kept after returning",
        Expect {
            layout: "board",
            query: json!("sort"),
            pressed: &["tasks-sort-priority"],
            direction: "Descending",
            titles: &matching,
        },
    )
    .await
}

/// The view a step must show, compared whole against what the page renders.
struct Expect<'a> {
    layout: &'a str,
    query: Value,
    pressed: &'a [&'a str],
    direction: &'a str,
    titles: &'a [&'a str],
}

async fn await_view(driver: &WebDriver, what: &str, expect: Expect<'_>) -> Result<()> {
    let want = json!({
        "layout": expect.layout,
        "query": expect.query,
        "pressed": expect.pressed,
        "direction": expect.direction,
        "titles": expect.titles,
    });
    let started = Instant::now();
    loop {
        let shown = page(driver, READ_VIEW, vec![]).await?;
        if shown == want {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the Tasks page never showed {what}; expected {want}, it showed {shown}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Create a Backlog Task with a priority, through the same command the task
/// dialog uses.
async fn task(driver: &WebDriver, project_id: &str, title: &str, description: &str, priority: &str) -> Result<String> {
    let created = ui::invoke(
        driver,
        "create_task",
        json!({"params": {
            "projectId": project_id, "title": title, "description": description,
            "model": "default", "planningMode": false, "dependencies": [],
            "category": Value::Null, "priority": priority, "complexity": Value::Null,
            "impact": Value::Null, "securitySeverity": Value::Null, "githubIssueUrl": Value::Null,
            "gitlabIssueUrl": Value::Null, "linearTicketId": Value::Null }}),
    )
    .await?;
    created_id(created, "create_task")
}

/// Click a control, as a person would.
async fn press(driver: &WebDriver, selector: &str) -> Result<()> {
    ui::visible(driver, selector)
        .await?
        .click()
        .await
        .with_context(|| format!("could not press {selector}"))
}

/// Open the search if it is closed, then replace its query by typing.
async fn type_query(driver: &WebDriver, query: &str) -> Result<()> {
    if driver.find(By::Css(SEARCH)).await.is_err() {
        press(driver, SEARCH_TOGGLE).await?;
    }
    let input = ui::visible(driver, SEARCH).await?;
    input
        .clear()
        .await
        .context("could not empty the search box")?;
    input
        .send_keys(query)
        .await
        .context("could not type into the search box")
}
