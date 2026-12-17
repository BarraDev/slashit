// SPDX-License-Identifier: MPL-2.0
//! Deleting a Task from the desktop: every entry point (card menu, Edit Task,
//! bulk Delete) asks first, cancelling changes nothing, a confirmed delete of
//! a never-run Task removes it from the Board and from disk, and a refusal is
//! shown as a refusal and leaves the Task and its unsaved work in place.

use super::human_review::click;
use super::*;

const CARD: &str = "[data-card-task-id]";
const CARD_MENU: &str = "[data-testid=\"task-card-menu\"]";
const TOAST: &str = "[data-testid=\"toast\"]";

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
            break;
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("no refusal was shown for a checkout git will not remove: {texts:?}");
        }
        tokio::time::sleep(POLL).await;
    }
    assert_listed(driver, &executed.project_id, &executed.id, true).await?;
    Ok(executed)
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
