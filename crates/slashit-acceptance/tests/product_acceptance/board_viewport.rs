// SPDX-License-Identifier: MPL-2.0
//! The Tasks Board is bounded by the window, and owns its scrolling.
//!
//! The board is a section of the application shell: it fits the height the
//! shell gives it, long columns scroll their card lists inside themselves, and
//! the board's own horizontal scrollbar sits at the bottom of the visible
//! board. Seeding Tasks must never grow the page itself, at any window height,
//! and the same must hold for both card densities and for the List
//! presentation. These are measured as geometry, not as the presence of the
//! right containers: a class can be right while the box it styles is not. The
//! scrolling itself is then exercised: the board's horizontal scroll and the
//! list's vertical scroll move their own boxes and never the page.

use super::*;

/// How many Tasks the journey seeds. That many detailed cards make one column
/// far taller than any window here, and the same count stays taller than a
/// constrained column even as compact one-line cards, so an unbounded board
/// has something to grow with and every scroll-ownership claim below is real.
/// The List needs the same substance: sixteen rows fill a measured list box
/// exactly (682px against 682px), leaving the scroll claims there empty, and
/// the TaskList's own `overflow-x-auto` wrapper absorbs the rows' overflow
/// before the list container ever sees it, so whatever clips the rows has to
/// overflow for real; twice as many rows guarantee that at every window this
/// journey visits.
const SEEDED_TASKS: usize = 32;

/// What the window reports about the boxes that carry the board. The page
/// here is the application content area (`main`), because the shell is
/// `h-screen` and that element is what a page-level vertical scrollbar
/// belongs to.
const BOARD_GEOMETRY: &str = r#"
  const rect = (node) => {
    if (!node) return null;
    const r = node.getBoundingClientRect();
    return { top: r.top, bottom: r.bottom, left: r.left, right: r.right };
  };
  const scroll = (node) => node ? {
    scrollWidth: node.scrollWidth, clientWidth: node.clientWidth,
    scrollHeight: node.scrollHeight, clientHeight: node.clientHeight,
  } : null;
  const columns = document.querySelector('[data-testid="kanban-columns"]');
  const backlog = document.querySelector('[data-testid="column-backlog"]');
  // The column's scrolling box is whichever direct child clips its overflow;
  // naming it by its computed style is what the scroll ownership is.
  const columnList = backlog
    ? [...backlog.children].find((n) => { const s = getComputedStyle(n); return s.overflowY === 'auto' || s.overflowY === 'scroll'; })
    : null;
  return {
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
    documentScrollHeight: document.documentElement.scrollHeight,
    main: { rect: rect(document.querySelector('main')), ...scroll(document.querySelector('main')) },
    board: { rect: rect(document.querySelector('[data-testid="kanban-board"]')) },
    columns: { rect: rect(columns), ...scroll(columns) },
    columnList: columnList
      ? { overflowY: getComputedStyle(columnList).overflowY, rect: rect(columnList), ...scroll(columnList) }
      : null,
  };
"#;

/// What the same boxes look like when the List presentation is showing, plus
/// every box between the rows and the list container that could clip them.
const LIST_GEOMETRY: &str = r#"
  const rect = (node) => {
    if (!node) return null;
    const r = node.getBoundingClientRect();
    return { top: r.top, bottom: r.bottom, left: r.left, right: r.right };
  };
  const scroll = (node) => node ? {
    scrollWidth: node.scrollWidth, clientWidth: node.clientWidth,
    scrollHeight: node.scrollHeight, clientHeight: node.clientHeight,
  } : null;
  const columns = document.querySelector('[data-testid="kanban-columns"]');
  const table = document.querySelector('[data-testid="task-list"]');
  // The rows' ancestor chain inside the list container, innermost first, as
  // computed style names them. Whichever of these boxes the rows really
  // overflow is the scroll owner, whatever the markup intended: the TaskList
  // wraps its table in an `overflow-x-auto` div, which computes to a vertical
  // clip too, and measured on this checkout that wrapper absorbs the rows'
  // overflow at any row count (32 rows left the container itself at 682px of
  // content in a 682px box).
  const chain = [];
  let node = table ? table.parentElement : null;
  while (node && columns.contains(node)) {
    const s = getComputedStyle(node);
    if (s.overflowY === 'auto' || s.overflowY === 'scroll') {
      chain.push({ tag: node.tagName, overflowY: s.overflowY, rect: rect(node), ...scroll(node) });
    }
    node = node.parentElement;
  }
  return {
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
    documentScrollHeight: document.documentElement.scrollHeight,
    main: { rect: rect(document.querySelector('main')), ...scroll(document.querySelector('main')) },
    layout: columns ? columns.getAttribute('data-layout') : null,
    columns: { rect: rect(columns), overflowY: columns ? getComputedStyle(columns).overflowY : null, ...scroll(columns) },
    chain: chain,
    rows: document.querySelectorAll('[data-testid="task-list"] tbody tr').length,
  };
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_populated_board_stays_inside_the_window_and_owns_its_scrolling() {
    let context = TestContext::new("board_viewport").expect("harness setup");
    let outcome = async {
        let repository = GitFixture::create(&context.state().path().join("fixture-repo"))?;
        let session = context.start_session("board-viewport").await?;
        let outcome = viewport_journey(session.driver(), &repository).await;
        context
            .close_session(session, "board-viewport", &outcome)
            .await?;
        outcome
    }
    .await;
    context.finish(outcome);
}

async fn viewport_journey(driver: &WebDriver, repository: &GitFixture) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let Prerequisites { project_id, .. } = create_prerequisites(
        driver,
        repository,
        "Viewport seed",
        "This task exists so the regression measures a populated board.",
    )
    .await?;
    for n in 1..SEEDED_TASKS {
        create_backlog_task(driver, &project_id, &format!("Viewport filler {n}")).await?;
    }
    open_board(driver, &project_id).await?;

    // The ordinary window first, then a constrained one, then back: every
    // measurement is responsive, not a height picked for one window size.
    assert_board_bounded(driver, "the ordinary window").await?;
    set_window(driver, 900, 600).await?;
    assert_board_bounded(driver, "the constrained window").await?;
    set_window(driver, 1280, 800).await?;
    assert_board_bounded(driver, "the window after resizing back").await?;

    // The densities share the geometry, not just the containers.
    for density in ["compact", "detailed"] {
        ui::visible(driver, &format!("[data-testid=\"tasks-density-{density}\"]"))
            .await?
            .click()
            .await
            .with_context(|| format!("could not press the {density} density"))?;
        await_density(driver, density).await?;
        assert_board_bounded(driver, &format!("the {density} board")).await?;
    }

    // The List keeps its own vertical scrolling, and the page stays bounded.
    ui::visible(driver, "[data-testid=\"tasks-view-list\"]")
        .await?
        .click()
        .await
        .context("could not press the List view")?;
    await_layout(driver, "list").await?;
    assert_list_bounded(driver, "the list").await?;

    // The choice persists, and the geometry survives the reload that would
    // restore it.
    open_board(driver, &project_id).await?;
    await_layout(driver, "list").await?;
    assert_list_bounded(driver, "the reloaded list").await?;

    ui::visible(driver, "[data-testid=\"tasks-view-board\"]")
        .await?
        .click()
        .await
        .context("could not press the Board view")?;
    await_layout(driver, "board").await?;
    assert_board_bounded(driver, "the board restored after a reload").await?;

    // Narrow windows: the toolbar wraps inside the Board region and the
    // columns row stays the only horizontal scroll owner, in both
    // presentations and both densities.
    for width in [960, 720] {
        set_window(driver, width, 800).await?;
        for density in ["compact", "detailed"] {
            ui::visible(driver, &format!("[data-testid=\"tasks-density-{density}\"]"))
                .await?
                .click()
                .await
                .with_context(|| format!("could not press the {density} density"))?;
            await_density(driver, density).await?;
            let when = format!("the {density} board at {width}px");
            assert_board_bounded(driver, &when).await?;
            assert_single_scroll_owner(driver, &when, true).await?;

            ui::visible(driver, "[data-testid=\"tasks-view-list\"]")
                .await?
                .click()
                .await
                .context("could not press the List view")?;
            await_layout(driver, "list").await?;
            let when = format!("the {density} list at {width}px");
            assert_list_bounded(driver, &when).await?;
            assert_single_scroll_owner(driver, &when, false).await?;

            ui::visible(driver, "[data-testid=\"tasks-view-board\"]")
                .await?
                .click()
                .await
                .context("could not press the Board view")?;
            await_layout(driver, "board").await?;
        }
    }
    set_window(driver, 1280, 800).await?;
    assert_board_bounded(driver, "the board after the narrow windows").await
}

/// The header stays inside the Board region and the page has no horizontal
/// scroll of its own: the only horizontal scroll boundary is the Board's
/// columns row (and none at all in the List).
async fn assert_single_scroll_owner(driver: &WebDriver, when: &str, board: bool) -> Result<()> {
    let g = page(
        driver,
        r#"
          const main = document.querySelector('main');
          const boardNode = document.querySelector('[data-testid="kanban-board"]');
          const columns = document.querySelector('[data-testid="kanban-columns"]');
          const mainRect = main.getBoundingClientRect();
          // Every direct child of the board region other than the columns: the
          // header rows. Their right edges must stay inside the region.
          const header = [...boardNode.children].filter((n) => n !== columns);
          let headerRight = 0;
          for (const row of header) {
            for (const n of [row, ...row.querySelectorAll('*')]) {
              const r = n.getBoundingClientRect();
              if (r.width > 0) headerRight = Math.max(headerRight, r.right);
            }
          }
          return {
            innerWidth: window.innerWidth,
            documentScrollWidth: document.documentElement.scrollWidth,
            mainScrollWidth: main.scrollWidth, mainClientWidth: main.clientWidth,
            mainRight: mainRect.right,
            boardRight: boardNode.getBoundingClientRect().right,
            columnsRight: columns.getBoundingClientRect().right,
            columnsScrollWidth: columns.scrollWidth, columnsClientWidth: columns.clientWidth,
            headerRight: headerRight,
          };
        "#,
        vec![],
    )
    .await?;
    let n = |key: &str| number(&g, key, when);
    if n("documentScrollWidth")? > n("innerWidth")? + 1.0 {
        bail!("{when}: the document is wider than the window; the page scrolls horizontally: {g}");
    }
    if n("mainScrollWidth")? > n("mainClientWidth")? + 1.0 {
        bail!("{when}: the content area scrolls horizontally alongside the board: {g}");
    }
    for edge in ["headerRight", "boardRight", "columnsRight"] {
        if n(edge)? > n("mainRight")? + 1.0 {
            bail!("{when}: {edge} reaches past the content area; the header widened the page: {g}");
        }
    }
    let overflow = n("columnsScrollWidth")? > n("columnsClientWidth")? + 1.0;
    if board && !overflow {
        bail!("{when}: the columns row does not own a horizontal scroll at this width: {g}");
    }
    if !board && overflow {
        bail!("{when}: the list overflows horizontally inside its container: {g}");
    }
    Ok(())
}

/// Seed one backlog Task through the product's own command surface.
async fn create_backlog_task(driver: &WebDriver, project_id: &str, title: &str) -> Result<String> {
    let task = ui::invoke(
        driver,
        "create_task",
        json!({"params": {
            "projectId": project_id, "title": title, "description": "Exercises the board's bounds.",
            "model": "default", "planningMode": false, "dependencies": [],
            "category": Value::Null, "priority": Value::Null, "complexity": Value::Null,
            "impact": Value::Null, "securitySeverity": Value::Null, "githubIssueUrl": Value::Null,
            "gitlabIssueUrl": Value::Null, "linearTicketId": Value::Null }}),
    )
    .await?;
    created_id(task, "create_task")
}

async fn set_window(driver: &WebDriver, width: u32, height: u32) -> Result<()> {
    driver
        .set_window_rect(0, 0, width, height)
        .await
        .context("could not resize the application window")
}

/// The constraints a populated Board must satisfy, whatever the window does:
/// the page never scrolls vertically, the board and its columns fit the
/// window, the board scrolls horizontally at the bottom of the visible
/// window, and the backlog column's card list scrolls inside itself.
async fn assert_board_bounded(driver: &WebDriver, when: &str) -> Result<()> {
    let g = page(driver, BOARD_GEOMETRY, vec![]).await?;
    let inner = number(&g, "innerHeight", when)?;
    let document = number(&g, "documentScrollHeight", when)?;

    if document > inner + 1.0 {
        bail!(
            "{when}: the document grew to {document}px against a {inner}px window; \
             the board expanded the page vertically: {g}"
        );
    }
    let main_height = size(&g, "main", "clientHeight", when)?;
    let main_scrolls = size(&g, "main", "scrollHeight", when)?;
    if main_scrolls > main_height + 1.0 {
        bail!(
            "{when}: the application content area holds {main_scrolls}px of content in a \
             {main_height}px box; the board overflowed the page: {g}"
        );
    }
    let board_bottom = point(&g, "board", "bottom", when)?;
    let main_bottom = point(&g, "main", "bottom", when)?;
    if board_bottom > main_bottom + 1.0 {
        bail!(
            "{when}: the board reaches y={board_bottom} but the content area ends at \
             y={main_bottom}; the board extends past the visible application: {g}"
        );
    }

    // Horizontal scrolling is real (the columns cannot all fit) and its
    // scrollbar is where the user can reach it: at the bottom of the visible
    // board, with no page scrolling between.
    let (columns_scroll_width, columns_client_width) = (
        size(&g, "columns", "scrollWidth", when)?,
        size(&g, "columns", "clientWidth", when)?,
    );
    if columns_scroll_width <= columns_client_width {
        bail!(
            "{when}: the columns need no horizontal scrolling ({columns_scroll_width}px of \
             columns in a {columns_client_width}px box); the window is wider than this journey \
             can hold: {g}"
        );
    }
    let columns_bottom = point(&g, "columns", "bottom", when)?;
    if columns_bottom > inner + 1.0 {
        bail!(
            "{when}: the columns end at y={columns_bottom} in a {inner}px window; the board's \
             horizontal scrollbar is below the visible application: {g}"
        );
    }
    // The measured overflow is not just a number: the columns' own box takes
    // the scroll and really moves, while the page above it stays still.
    let horizontal = page(
        driver,
        r#"
          const columns = document.querySelector('[data-testid="kanban-columns"]');
          const main = document.querySelector('main');
          const mainBefore = main.scrollTop;
          const before = columns.scrollLeft;
          columns.scrollLeft = columns.scrollWidth;
          const reached = columns.scrollLeft;
          const moved = reached > before;
          const pageStill = main.scrollTop === mainBefore;
          columns.scrollLeft = 0;
          return { moved: moved, pageStill: pageStill, from: before, reached: reached };
        "#,
        vec![],
    )
    .await?;
    if horizontal["moved"] != json!(true) || horizontal["pageStill"] != json!(true) {
        bail!(
            "{when}: the board's horizontal scrolling did not move its own box or it moved \
             the page (measured {horizontal:?}): {g}"
        );
    }

    // The card list of the seeded column scrolls inside the column: it
    // overflows, it clips (it is the scroll owner), and it really moves when
    // scrolled, while the page stays still.
    let list = g
        .get("columnList")
        .and_then(Value::as_object)
        .with_context(|| format!("{when}: no scrolling box was found inside the backlog column: {g}"))?;
    let overflow_y = list
        .get("overflowY")
        .and_then(Value::as_str)
        .with_context(|| format!("{when}: the backlog column's list reported no overflow style"))?;
    if overflow_y != "auto" && overflow_y != "scroll" {
        bail!("{when}: the backlog column's list does not clip its overflow (overflow-y is {overflow_y}); the cards would push the column taller: {g}");
    }
    let list_scroll_height = list
        .get("scrollHeight")
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the backlog column's list reported no scrollHeight"))?;
    let list_client_height = list
        .get("clientHeight")
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the backlog column's list reported no clientHeight"))?;
    if list_scroll_height <= list_client_height {
        bail!(
            "{when}: the seeded cards do not exceed the column list ({list_scroll_height}px of \
             cards in a {list_client_height}px box), so this measurement cannot prove where \
             scrolling happens; the window is taller than this journey can hold: {g}"
        );
    }
    let list_bottom = list
        .get("rect")
        .and_then(|r| r.get("bottom"))
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the backlog column's list reported no bottom edge"))?;
    if list_bottom > inner + 1.0 {
        bail!(
            "{when}: the backlog column's list ends at y={list_bottom} in a {inner}px window; \
             the column's own scrollbar is below the visible application: {g}"
        );
    }
    let moved = page(
        driver,
        r#"
          const backlog = document.querySelector('[data-testid="column-backlog"]');
          const list = [...backlog.children].find((n) => { const s = getComputedStyle(n); return s.overflowY === 'auto' || s.overflowY === 'scroll'; });
          const main = document.querySelector('main');
          const mainBefore = main.scrollTop;
          list.scrollTop = list.scrollHeight;
          const moved = list.scrollTop > 0;
          const pageStill = main.scrollTop === mainBefore;
          list.scrollTop = 0;
          return { moved: moved, pageStill: pageStill };
        "#,
        vec![],
    )
    .await?;
    if moved["moved"] != json!(true) || moved["pageStill"] != json!(true) {
        bail!(
            "{when}: scrolling the backlog column's list moved the list or the page wrongly \
             (moved {moved:?}): {g}"
        );
    }
    Ok(())
}

/// The List's constraints, whatever box along the rows ends up owning the
/// scroll: the page never scrolls, the list fits the window, its rows exceed
/// the box that clips them (so the claim is real), and scrolling that box
/// moves the rows without moving the page.
async fn assert_list_bounded(driver: &WebDriver, when: &str) -> Result<()> {
    let g = page(driver, LIST_GEOMETRY, vec![]).await?;
    let inner = number(&g, "innerHeight", when)?;
    let document = number(&g, "documentScrollHeight", when)?;
    if document > inner + 1.0 {
        bail!(
            "{when}: the document grew to {document}px against a {inner}px window; the list \
             expanded the page vertically: {g}"
        );
    }
    let main_height = size(&g, "main", "clientHeight", when)?;
    let main_scrolls = size(&g, "main", "scrollHeight", when)?;
    if main_scrolls > main_height + 1.0 {
        bail!(
            "{when}: the application content area holds {main_scrolls}px of content in a \
             {main_height}px box; the list overflowed the page: {g}"
        );
    }
    let layout = g
        .get("layout")
        .and_then(Value::as_str)
        .with_context(|| format!("{when}: the columns container reported no layout"))?;
    if layout != "list" {
        bail!("{when}: the columns container is in {layout:?} layout, not list");
    }
    let overflow_y = g
        .get("columns")
        .and_then(|c| c.get("overflowY"))
        .and_then(Value::as_str)
        .with_context(|| format!("{when}: the list container reported no overflow style"))?;
    if overflow_y != "auto" && overflow_y != "scroll" {
        bail!("{when}: the list container does not clip its overflow (overflow-y is {overflow_y}); the rows would push the page taller: {g}");
    }
    let columns_bottom = point(&g, "columns", "bottom", when)?;
    if columns_bottom > inner + 1.0 {
        bail!(
            "{when}: the list ends at y={columns_bottom} in a {inner}px window; the list's \
             scrollbar is below the visible application: {g}"
        );
    }
    // The rows are not just clipped: some box between them and the container
    // clips them AND the rows overflow it — the scroll owner. The TaskList's
    // own `overflow-x-auto` wrapper absorbs that overflow before the container
    // sees it, so the owner is named by measurement along the rows' ancestor
    // chain, as the board's column list is.
    let chain = g
        .get("chain")
        .and_then(Value::as_array)
        .with_context(|| format!("{when}: no ancestor chain was reported for the list's rows: {g}"))?
        .clone();
    let owner = chain.iter().find(|box_node| {
        let scroll_height = box_node.get("scrollHeight").and_then(Value::as_f64).unwrap_or(0.0);
        let client_height = box_node.get("clientHeight").and_then(Value::as_f64).unwrap_or(0.0);
        scroll_height > client_height
    });
    let owner = owner.with_context(|| {
        format!(
            "{when}: none of the boxes that clip the list's rows ({chain:?}) overflows them, \
             so this measurement cannot prove where scrolling happens; the window is taller \
             than this journey can hold: {g}"
        )
    })?;
    let owner_bottom = owner
        .get("rect")
        .and_then(|r| r.get("bottom"))
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the list's scrolling box reported no bottom edge: {g}"))?;
    if owner_bottom > inner + 1.0 {
        bail!(
            "{when}: the list's scrolling box ends at y={owner_bottom} in a {inner}px window; \
             its scrollbar is below the visible application: {g}"
        );
    }
    // The rows are not just clipped: the box that clips them scrolls them,
    // and the page above it stays still.
    let scrolled = page(
        driver,
        r#"
          const columns = document.querySelector('[data-testid="kanban-columns"]');
          const table = document.querySelector('[data-testid="task-list"]');
          let node = table ? table.parentElement : null;
          let owner = null;
          while (node && columns.contains(node)) {
            const s = getComputedStyle(node);
            if ((s.overflowY === 'auto' || s.overflowY === 'scroll') && node.scrollHeight > node.clientHeight) {
              owner = node;
              break;
            }
            node = node.parentElement;
          }
          if (!owner) return { moved: false, pageStill: true, missing: true };
          const main = document.querySelector('main');
          const mainBefore = main.scrollTop;
          const before = owner.scrollTop;
          owner.scrollTop = owner.scrollHeight;
          const reached = owner.scrollTop;
          const moved = reached > before;
          const pageStill = main.scrollTop === mainBefore;
          owner.scrollTop = 0;
          return { moved: moved, pageStill: pageStill, from: before, reached: reached };
        "#,
        vec![],
    )
    .await?;
    if scrolled["moved"] != json!(true) || scrolled["pageStill"] != json!(true) {
        bail!(
            "{when}: the list's rows did not scroll inside their own box or they moved the \
             page (measured {scrolled:?}): {g}"
        );
    }
    Ok(())
}

fn number(geometry: &Value, key: &str, when: &str) -> Result<f64> {
    geometry
        .get(key)
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the geometry reported no {key}: {geometry}"))
}

fn size(geometry: &Value, box_name: &str, key: &str, when: &str) -> Result<f64> {
    geometry
        .get(box_name)
        .and_then(|b| b.get(key))
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the {box_name} box reported no {key}: {geometry}"))
}

fn point(geometry: &Value, box_name: &str, key: &str, when: &str) -> Result<f64> {
    geometry
        .get(box_name)
        .and_then(|b| b.get("rect"))
        .and_then(|r| r.get(key))
        .and_then(Value::as_f64)
        .with_context(|| format!("{when}: the {box_name} box reported no {key} edge: {geometry}"))
}

/// Wait until every card shows this density.
async fn await_density(driver: &WebDriver, density: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let densities = page(
            driver,
            "return [...document.querySelectorAll('[data-testid=\"task-card\"]')].map((c) => c.getAttribute('data-density'));",
            vec![],
        )
        .await?;
        let shown = densities.as_array().cloned().unwrap_or_default();
        if !shown.is_empty() && shown.iter().all(|d| d == density) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!(
                "the board never showed every card as {density:?} (shows {shown:?})"
            );
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Wait until the columns container reports this layout.
async fn await_layout(driver: &WebDriver, layout: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let shown = page(
            driver,
            "const c = document.querySelector('[data-testid=\"kanban-columns\"]'); return c ? c.getAttribute('data-layout') : null;",
            vec![],
        )
        .await?;
        if shown == json!(layout) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the board never reached the {layout:?} layout (shows {shown:?})");
        }
        tokio::time::sleep(POLL).await;
    }
}
