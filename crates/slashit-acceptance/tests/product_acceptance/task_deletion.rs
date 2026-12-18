// SPDX-License-Identifier: MPL-2.0
//! Deleting a Task from the desktop: every entry point (card menu, Edit Task,
//! bulk Delete) asks first, cancelling changes nothing, a confirmed delete of
//! a never-run Task removes it from the Board and from disk, and a refusal is
//! shown as a refusal and leaves the Task and its unsaved work in place. The
//! List's row menu asks the same questions, and a delete from it survives a
//! restart of the application on the same state root.

use super::human_review::click;
use super::*;

const CARD: &str = "[data-card-task-id]";
const CARD_MENU: &str = "[data-testid=\"task-card-menu\"]";
const TOAST: &str = "[data-testid=\"toast\"]";
const LIST_TAB: &str = "[data-testid=\"tasks-view-list\"]";
const BOARD_TAB: &str = "[data-testid=\"tasks-view-board\"]";
const ROW: &str = "[data-testid=\"task-row\"]";
const ROW_TITLE: &str = "[data-testid=\"task-row-title\"]";
const ROW_MENU: &str = "[data-testid=\"task-row-menu\"]";

#[tokio::test(flavor = "multi_thread")]
async fn every_delete_entry_point_confirms_first_and_a_confirmed_delete_removes_the_task() {
    let context = TestContext::new("task_deletion_entry_points").expect("harness setup");
    let outcome = entry_points_journey(&context).await;
    context.finish(outcome);
}

async fn entry_points_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("task-deletion").await?;
    let outcome = entry_point_checks(session.driver(), &repository).await;
    context.close_session(session, "task-deletion", &outcome).await?;
    let ids = outcome?;
    for id in ids {
        if find_persisted(&root, &id)? {
            bail!("task {id} was deleted but a persisted record of it remains");
        }
    }
    Ok(())
}

async fn entry_point_checks(driver: &WebDriver, repository: &GitFixture) -> Result<Vec<String>> {
    ui::assert_frontend_is_real(driver).await?;
    let Prerequisites { project_id, task_id, title } =
        create_prerequisites(driver, repository, "Delete via menu", "Never runs.").await?;
    let (second_id, second_title) = create_task_in(driver, &project_id, "Delete via edit").await?;
    let (third_id, third_title) = create_task_in(driver, &project_id, "Delete via bulk").await?;
    open_board(driver, &project_id).await?;

    // --- Card menu: cancel leaves everything, confirm deletes ---------------
    open_card_menu(driver, &title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the menu's Delete Task").await?;
    let prompt = ui::visible(driver, "[data-testid=\"task-menu-delete-prompt\"]").await?;
    let prompt_text = prompt.text().await?;
    if !prompt_text.contains(&title) {
        bail!("the confirmation does not name the Task {title:?}: {prompt_text:?}");
    }
    click(driver, "[data-testid=\"task-menu-delete-cancel\"]", "Cancel").await?;
    assert_listed(driver, &project_id, &task_id, true).await?;
    assert_card_shown(driver, &title, true).await?;

    open_card_menu(driver, &title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the menu's Delete Task").await?;
    click(driver, "[data-testid=\"task-menu-delete-confirm\"]", "Confirm Delete").await?;
    assert_card_shown(driver, &title, false).await?;
    assert_listed(driver, &project_id, &task_id, false).await?;

    // --- Edit Task: the first press only asks -------------------------------
    open_card_menu(driver, &second_title).await?;
    click(driver, "[data-testid=\"task-menu-edit\"]", "Edit Task").await?;
    click(driver, "[data-testid=\"task-edit-delete\"]", "Edit Task's Delete Task").await?;
    assert_listed(driver, &project_id, &second_id, true).await?;
    click(driver, "[data-testid=\"task-edit-delete\"]", "Confirm Delete").await?;
    assert_card_shown(driver, &second_title, false).await?;
    assert_listed(driver, &project_id, &second_id, false).await?;

    // A success toast sits over the bulk bar; it must be gone before it is used.
    dismiss_toasts(driver).await?;

    // --- Bulk: the prompt names the count; No changes nothing ---------------
    select_card(driver, &third_title).await?;
    click(driver, "[data-testid=\"bulk-delete\"]", "bulk Delete").await?;
    let prompt = ui::visible(driver, "[data-testid=\"bulk-delete-prompt\"]").await?.text().await?;
    if !prompt.contains('1') {
        bail!("the bulk confirmation does not state how many Tasks: {prompt:?}");
    }
    dismiss_toasts(driver).await?;
    click(driver, "[data-testid=\"bulk-delete-cancel\"]", "No").await?;
    assert_listed(driver, &project_id, &third_id, true).await?;
    click(driver, "[data-testid=\"bulk-delete\"]", "bulk Delete").await?;
    click(driver, "[data-testid=\"bulk-delete-confirm\"]", "Yes").await?;
    assert_card_shown(driver, &third_title, false).await?;
    assert_listed(driver, &project_id, &third_id, false).await?;

    // A reload reads the persisted board: the Tasks stay gone.
    open_board(driver, &project_id).await?;
    for gone in [&title, &second_title, &third_title] {
        assert_card_shown(driver, gone, false).await?;
    }
    Ok(vec![task_id, second_id, third_id])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_delete_is_reported_as_a_refusal_and_keeps_the_task_and_its_unsaved_work() {
    let context = TestContext::new("task_deletion_refusal").expect("harness setup");
    let outcome = refusal_journey(&context).await;
    context.finish(outcome);
}

async fn refusal_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("task-deletion-refusal").await?;
    let outcome = refusal_checks(session.driver(), &agent, &repository).await;
    context.close_session(session, "task-deletion-refusal", &outcome).await?;
    let executed = outcome?;
    if !find_persisted(&root, &executed.id)? {
        bail!("a refused delete removed the persisted record of {}", executed.id);
    }
    if !executed.worktree_path.join("unsaved.txt").exists() {
        bail!("a refused delete destroyed the unsaved work in the checkout");
    }
    Ok(())
}

async fn refusal_checks(driver: &WebDriver, agent: &FakeAgent, repository: &GitFixture) -> Result<ExecutedTask> {
    let executed = execute_one_task(driver, agent, repository).await?;
    // Uncommitted, not ignored: git refuses to remove this checkout.
    std::fs::write(executed.worktree_path.join("unsaved.txt"), "not committed\n")?;
    open_board(driver, &executed.project_id).await?;

    open_card_menu(driver, &executed.title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the menu's Delete Task").await?;
    click(driver, "[data-testid=\"task-menu-delete-confirm\"]", "Confirm Delete").await?;

    // The refusal is an error toast, never "deleted".
    await_refusal_toast(driver, "a checkout git will not remove").await?;
    assert_listed(driver, &executed.project_id, &executed.id, true).await?;

    // The same refusal from the List: the row stays and the refusal is shown.
    // Toasts are cleared first, so the one awaited below is this attempt's.
    dismiss_toasts(driver).await?;
    click(driver, LIST_TAB, "the List tab").await?;
    open_row_menu(driver, &executed.title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the row menu's Delete Task").await?;
    click(driver, "[data-testid=\"task-menu-delete-confirm\"]", "Confirm Delete").await?;
    await_refusal_toast(driver, "a checkout git will not remove, from the List").await?;
    assert_row_shown(driver, &executed.title, true).await?;
    assert_listed(driver, &executed.project_id, &executed.id, true).await?;
    Ok(executed)
}

/// Wait for the error toast a refused delete shows. A toast that says the Task
/// was deleted, alongside it, is a failure of its own.
async fn await_refusal_toast(driver: &WebDriver, why: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let mut texts = Vec::new();
        for toast in driver.find_all(By::Css(TOAST)).await? {
            if let Ok(text) = toast.text().await {
                texts.push(text);
            }
        }
        if texts.iter().any(|t| t.contains("Failed to delete")) {
            if texts.iter().any(|t| t.contains("deleted") && !t.contains("Failed")) {
                bail!("a refusal was also reported as a deletion: {texts:?}");
            }
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("no refusal was shown for {why}: {texts:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_view_confirms_cancels_and_refreshes_a_delete_and_it_stays_deleted_after_a_restart() {
    let context = TestContext::new("task_deletion_list_restart").expect("harness setup");
    let outcome = list_restart_journey(&context).await;
    context.finish(outcome);
}

/// The List's delete path, through a full application restart on the same
/// state root. Process A deletes one Task from its row (after a cancel), and
/// leaves a second Task untouched. Process B reads the same profile back.
async fn list_restart_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("task-deletion-list").await?;
    let outcome = list_checks(session.driver(), &repository).await;
    context.close_session(session, "task-deletion-list", &outcome).await?;
    let (project_id, deleted, kept) = outcome?;
    if find_persisted(&root, &deleted.0)? {
        bail!("task {} was deleted from the List but a persisted record remains", deleted.0);
    }
    if !find_persisted(&root, &kept.0)? {
        bail!("task {} was not deleted, but its persisted record is gone", kept.0);
    }

    // Process B: a new application process and WebDriver session on the same
    // state root. Nothing from process A is held in memory here.
    let session = context.start_session("task-deletion-list-after-restart").await?;
    let outcome = list_after_restart_checks(session.driver(), &project_id, &deleted, &kept).await;
    context
        .close_session(session, "task-deletion-list-after-restart", &outcome)
        .await?;
    outcome
}

async fn list_checks(
    driver: &WebDriver,
    repository: &GitFixture,
) -> Result<(String, (String, String), (String, String))> {
    ui::assert_frontend_is_real(driver).await?;
    let Prerequisites { project_id, task_id, title } =
        create_prerequisites(driver, repository, "List delete", "Never runs.").await?;
    let (kept_id, kept_title) = create_task_in(driver, &project_id, "List keep").await?;
    open_board(driver, &project_id).await?;
    click(driver, LIST_TAB, "the List tab").await?;
    assert_row_shown(driver, &title, true).await?;
    assert_row_shown(driver, &kept_title, true).await?;

    // Cancel: the row stays and the Task is still listed.
    open_row_menu(driver, &title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the row menu's Delete Task").await?;
    let prompt = ui::visible(driver, "[data-testid=\"task-menu-delete-prompt\"]").await?.text().await?;
    if !prompt.contains(&title) {
        bail!("the List's confirmation does not name the Task {title:?}: {prompt:?}");
    }
    click(driver, "[data-testid=\"task-menu-delete-cancel\"]", "Cancel").await?;
    assert_row_shown(driver, &title, true).await?;
    assert_listed(driver, &project_id, &task_id, true).await?;

    // Confirm: the row leaves the List and the Task leaves the store.
    open_row_menu(driver, &title).await?;
    click(driver, "[data-testid=\"task-menu-delete\"]", "the row menu's Delete Task").await?;
    click(driver, "[data-testid=\"task-menu-delete-confirm\"]", "Confirm Delete").await?;
    assert_row_shown(driver, &title, false).await?;
    assert_listed(driver, &project_id, &task_id, false).await?;

    // The unrelated Task is untouched in the List and in the store.
    assert_row_shown(driver, &kept_title, true).await?;
    assert_listed(driver, &project_id, &kept_id, true).await?;
    dismiss_toasts(driver).await?;
    Ok((project_id, (task_id, title), (kept_id, kept_title)))
}

async fn list_after_restart_checks(
    driver: &WebDriver,
    project_id: &str,
    deleted: &(String, String),
    kept: &(String, String),
) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    // The application reopens in the view it was last left in (the List, here),
    // so each view is selected explicitly before it is read.
    open_board(driver, project_id).await?;
    click(driver, LIST_TAB, "the List tab").await?;
    assert_row_shown(driver, &deleted.1, false).await?;
    assert_row_shown(driver, &kept.1, true).await?;
    assert_listed(driver, project_id, &deleted.0, false).await?;
    assert_listed(driver, project_id, &kept.0, true).await?;
    click(driver, BOARD_TAB, "the Board tab").await?;
    assert_card_shown(driver, &deleted.1, false).await?;
    assert_card_shown(driver, &kept.1, true).await
}

/// Find the List row with this title. Looked up again on every attempt, since
/// the List replaces its rows as the Tasks change.
async fn find_row(driver: &WebDriver, title: &str) -> Result<Option<WebElement>> {
    for row in driver.find_all(By::Css(ROW)).await? {
        let Ok(shown) = row.find(By::Css(ROW_TITLE)).await else { continue };
        if shown.prop("textContent").await.ok().flatten().unwrap_or_default().trim() == title {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

async fn assert_row_shown(driver: &WebDriver, title: &str, shown: bool) -> Result<()> {
    let started = Instant::now();
    loop {
        if find_row(driver, title).await?.is_some() == shown {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the List {} the row {title:?}", if shown { "never showed" } else { "still shows" });
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Open the menu of the List row with this title and wait until it shows. The
/// row and its button are found again on each attempt. A menu left open by
/// Cancel stays over the row's button, so an open menu is used as it is: this
/// journey only ever has one menu open, for the row it asked about.
async fn open_row_menu(driver: &WebDriver, title: &str) -> Result<()> {
    let started = Instant::now();
    let mut last = String::from("the row was never found");
    loop {
        if !driver.find_all(By::Css("[data-testid=\"task-menu-edit\"]")).await?.is_empty() {
            return Ok(());
        }
        if let Some(row) = find_row(driver, title).await? {
            match row.find(By::Css(ROW_MENU)).await {
                Ok(button) => match button.click().await {
                    Ok(()) => {
                        let menu_deadline = Instant::now() + Duration::from_secs(3);
                        while Instant::now() < menu_deadline {
                            if !driver.find_all(By::Css("[data-testid=\"task-menu-edit\"]")).await?.is_empty() {
                                return Ok(());
                            }
                            tokio::time::sleep(POLL).await;
                        }
                        last = "the click was delivered but no menu appeared".to_string();
                    }
                    Err(error) => last = format!("{error:#}"),
                },
                Err(error) => last = format!("{error:#}"),
            }
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("could not open the List menu of the row {title:?}: {last}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Find the card with this title, hover it and open its menu. The card is
/// looked up again on every attempt: the Board replaces its nodes.
async fn open_card_menu(driver: &WebDriver, title: &str) -> Result<()> {
    let started = Instant::now();
    let mut last = String::from("the card was never found");
    loop {
        if let Some(card) = find_card(driver, title).await? {
            match pointer_click(driver, &card, CARD_MENU).await {
                Ok(()) => {
                    // Opened is what the menu shows, not that a click was sent.
                    let menu_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < menu_deadline {
                        let shown = driver.find_all(By::Css("[data-testid=\"task-menu-edit\"]")).await?;
                        if !shown.is_empty() {
                            return Ok(());
                        }
                        tokio::time::sleep(POLL).await;
                    }
                    last = "the click was delivered but no menu appeared".to_string();
                }
                Err(error) => last = format!("{error:#}"),
            }
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("could not open the menu of the card {title:?}: {last}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn select_card(driver: &WebDriver, title: &str) -> Result<()> {
    let started = Instant::now();
    let mut last = String::from("the card was never found");
    loop {
        if let Some(card) = find_card(driver, title).await? {
            match pointer_click(driver, &card, "[data-testid=\"task-checkbox\"]").await {
                Ok(()) => return Ok(()),
                Err(error) => last = format!("{error:#}"),
            }
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("could not select the card {title:?}: {last}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn find_card(driver: &WebDriver, title: &str) -> Result<Option<WebElement>> {
    for card in driver.find_all(By::Css(CARD)).await? {
        let Ok(shown) = card.find(By::Css(TASK_TITLE)).await else { continue };
        if shown.prop("textContent").await.ok().flatten().unwrap_or_default().trim() == title {
            return Ok(Some(card));
        }
    }
    Ok(None)
}

async fn assert_card_shown(driver: &WebDriver, title: &str, shown: bool) -> Result<()> {
    let started = Instant::now();
    loop {
        if find_card(driver, title).await?.is_some() == shown {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the board {} the card {title:?}", if shown { "never showed" } else { "still shows" });
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn assert_listed(driver: &WebDriver, project_id: &str, task_id: &str, listed: bool) -> Result<()> {
    let started = Instant::now();
    loop {
        let tasks = ui::invoke(driver, "list_tasks", json!({ "projectId": project_id })).await?;
        if find_task(&tasks, task_id).is_some() == listed {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("list_tasks {} task {task_id}", if listed { "no longer lists" } else { "still lists" });
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Hover the card, then press a control inside it with a real pointer. The
/// controls are transparent until the card is hovered, so a plain element
/// click is not what a person does.
async fn pointer_click(driver: &WebDriver, card: &WebElement, control: &str) -> Result<()> {
    // Columns scroll horizontally; a pointer action cannot scroll to a card.
    driver
        .execute("arguments[0].scrollIntoView({ block: 'center', inline: 'center' });", vec![card.to_json()?])
        .await?;
    driver.action_chain().move_to_element_center(card).perform().await?;
    let target = card.find(By::Css(control)).await?;
    driver.action_chain().move_to_element_center(&target).click().perform().await?;
    Ok(())
}
