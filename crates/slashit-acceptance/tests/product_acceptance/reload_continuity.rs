// SPDX-License-Identifier: MPL-2.0
//! A reload of the window, which is what SlashIt does to recover from a lost
//! renderer, leaves running work alone. An agent run and a terminal's shell are
//! live across the reload: the page reads both back from the backend, and
//! nothing is started a second time. No renderer is terminated here.

use super::*;

const NAV_AGENT: &str = "[data-testid=\"nav-agent\"]";
const NEW_TERMINAL: &str = "[data-testid=\"new-terminal-button\"]";
const CLOSE_TERMINAL: &str = "[data-testid=\"terminal-close\"]";

/// Records each shell that starts, so a second one would be counted.
const COUNTING_SHELL: &str =
    "#!/bin/sh\necho $$ >> \"$SHELL_STARTS\"\nwhile :; do sleep 1; done\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_keeps_the_agent_run_and_the_terminal_and_repeats_nothing() {
    let context = TestContext::new("reload_continuity").expect("harness setup");
    let outcome = journey(&context).await;
    context.finish(outcome);
}

async fn journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    let release = agent.block_agent_runs()?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::BLOCK_DIR_VAR, &release);
    let shell = root.join("counting-shell.sh");
    slashit_acceptance::fixture::write_executable(&shell, COUNTING_SHELL)?;
    let starts = root.join("shell-starts");
    context.set_child_env("SHELL", shell.as_os_str().to_os_string());
    context.set_child_env("SHELL_STARTS", starts.as_os_str().to_os_string());
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("reload-continuity").await?;
    let outcome = reload_over_live_work(session.driver(), &agent, &repository, &starts).await;
    // A blocked run outlives the application; let it end either way.
    let _ = agent.release_blocked_runs();
    context.close_session_with(session, "reload-continuity", outcome).await?;
    Ok(())
}

async fn reload_over_live_work(
    driver: &WebDriver,
    agent: &FakeAgent,
    repository: &GitFixture,
    starts: &Path,
) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let Prerequisites { project_id, task_id, title } = create_prerequisites(
        driver,
        repository,
        "Reload continuity",
        "Keeps running while the window reloads.",
    )
    .await?;
    ui::invoke(
        driver,
        "reorder_task",
        json!({ "taskId": task_id, "newStatus": "queue", "newPosition": 0, "expectedStatus": "backlog" }),
    )
    .await?;
    ui::invoke(driver, "run_queued_task", json!({ "taskId": task_id, "expectedStatus": "queue" })).await?;
    let agent_pid = await_one_blocked_agent(agent).await?;

    // Select the Project, as a person has before opening a terminal in it.
    ui::refresh(driver).await.context("could not reload the application window")?;
    ui::assert_frontend_is_real(driver).await?;

    ui::visible(driver, NAV_AGENT).await?
        .click().await.context("could not open the Agent Terminals page")?;
    ui::visible(driver, NEW_TERMINAL).await?
        .click().await.context("could not create a terminal")?;
    let started = Instant::now();
    while shell_starts(starts).is_empty() {
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("the terminal's shell did not start");
        }
        tokio::time::sleep(POLL).await;
    }
    let shells = shell_starts(starts);
    let sessions = session_ids(driver).await?;

    ui::refresh(driver).await.context("could not reload the application window")?;
    ui::assert_frontend_is_real(driver).await?;
    ui::assert_absent(driver, "#boot-screen").await?;
    // The page is restored, and its terminal comes from the backend's session.
    ui::visible(driver, CLOSE_TERMINAL).await
        .context("the reloaded page does not show the running terminal")?;
    // A moment for a duplicate start to reach the backend, if one were sent.
    tokio::time::sleep(RESTART_WINDOW).await;

    if session_ids(driver).await? != sessions || sessions.len() != 1 {
        bail!("the reload changed the terminal sessions from {sessions:?}");
    }
    if shell_starts(starts) != shells || shells.len() != 1 {
        bail!("the reload started another shell: {:?}", shell_starts(starts));
    }
    if !agent.is_running(agent_pid) {
        bail!("the agent run did not survive the reload");
    }
    if agent_runs(agent)?.len() != 1 {
        bail!("the reload started another agent run");
    }
    await_status(driver, &project_id, &task_id, &["in_progress"]).await?;

    // The restored page is the terminals; the board reloads from there too.
    ui::visible(driver, "[data-testid=\"nav-dashboard\"]").await?
        .click().await.context("could not open the board")?;
    open_board(driver, &project_id).await?;
    assert_card_in_column(driver, "[data-testid=\"column-inprogress\"]", &title).await?;
    Ok(())
}

fn shell_starts(starts: &Path) -> Vec<String> {
    std::fs::read_to_string(starts)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

async fn session_ids(driver: &WebDriver) -> Result<Vec<String>> {
    let listed = ui::invoke(driver, "list_pty_sessions", json!({})).await?;
    Ok(listed
        .as_array()
        .context("list_pty_sessions should return an array")?
        .iter()
        .filter_map(|session| session["id"].as_str().map(str::to_string))
        .collect())
}
