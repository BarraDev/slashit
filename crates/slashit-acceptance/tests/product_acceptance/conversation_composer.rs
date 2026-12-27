// SPDX-License-Identifier: MPL-2.0
//! Desktop journeys for the Project Conversation composer: the send key, the
//! draft that survives a page change and a restart, and the send-key setting.
//!
//! The Coordinator is the fixture's fake Claude, so no paid agent runs.

use super::*;
use super::conversations::{await_text, open_conversations, open_nav};
use slashit_acceptance::conversation_diagnostics::{self, FixtureCounts};
use slashit_acceptance::fake_agent::{self, FakeAgent};

const PANEL: &str = "[data-testid=\"project-conversation\"]";
const INPUT: &str = "[data-testid=\"conversation-message-input\"]";
const HINT: &str = "[data-testid=\"conversation-send-hint\"]";
const ENTER_MODE: &str = "[data-testid=\"conversation-send-enter\"]";
const SETTINGS_SECTION: &str = "[data-testid=\"conversation-send-settings\"]";
/// WebDriver key codes for the keys the journeys press.
const ENTER: &str = "\u{E007}";
const SHIFT: &str = "\u{E008}";
const CONTROL: &str = "\u{E009}";

/// Start a Coordinator fixture that answers every turn with `reply`.
fn coordinator_fixture(context: &TestContext, reply: &str) -> Result<FakeAgent> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root).context("install fake Claude")?;
    context.set_child_env("PATH", agent.path_value().to_os_string());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir().as_os_str().to_os_string());
    context.set_child_env(fake_agent::COORDINATOR_OUTPUT_VAR, format!(r#"{{"type":"reply","text":"{reply}"}}"#));
    Ok(agent)
}

async fn create_zero_task_project(driver: &WebDriver, name: &str) -> Result<String> {
    created_id(ui::invoke(driver, "create_project", json!({
        "name": name, "repositoryId": Value::Null, "agentType": "claude_code"
    })).await?, "create_project")
}

/// The composer's current text, as the page holds it.
async fn composer_text(driver: &WebDriver) -> Result<String> {
    let value = page(driver, "const el = document.querySelector('[data-testid=\"conversation-message-input\"]'); return el ? el.value : null;", vec![]).await?;
    value.as_str().map(str::to_owned).context("the message box is not on the page")
}

async fn await_composer_text(driver: &WebDriver, expected: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        if composer_text(driver).await? == expected { return Ok(()); }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("the message box never held {expected:?}; it holds {:?}", composer_text(driver).await?);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The saved Human messages of a Project's Conversation, in order.
async fn human_messages(driver: &WebDriver, project_id: &str) -> Result<Vec<String>> {
    let snapshot = ui::invoke(driver, "get_project_conversation", json!({"projectId": project_id})).await?;
    Ok(snapshot["conversation"]["entries"].as_array().context("Conversation entries missing")?
        .iter()
        .filter(|entry| entry["role"] == "human")
        .filter_map(|entry| entry["kind"]["text"].as_str().map(str::to_owned))
        .collect())
}

/// Wait until one snapshot shows the Coordinator has answered and is idle again.
/// `last_poll` keeps the newest snapshot received, also when this fails.
async fn await_idle_with_human_count(driver: &WebDriver, project_id: &str, expected: usize, last_poll: &mut Option<Value>) -> Result<()> {
    let started = Instant::now();
    loop {
        let snapshot = &*last_poll.insert(ui::invoke(driver, "get_project_conversation", json!({"projectId": project_id})).await?);
        if conversation_diagnostics::turn_settled(snapshot, expected) { return Ok(()); }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("the Conversation never reached {expected} Human message(s) and idle: {snapshot}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn composer_sends_once_with_ctrl_enter_and_keeps_an_unsent_draft_across_pages_and_restart() {
    let context = TestContext::new("conversation_composer_keys_and_draft").expect("harness setup");
    let _agent = coordinator_fixture(&context, "Composer reply.").expect("fake Claude");

    let outcome = async {
        let session = context.start_session("composer-keys").await?;
        let project_id = create_zero_task_project(session.driver(), "Composer Keys").await?;
        open_conversations(session.driver(), &project_id).await?;
        let input = ui::visible(session.driver(), INPUT).await?;
        await_text(session.driver(), HINT, "Ctrl+Enter sends.").await?;

        // Default mode: Enter inserts a newline and does not send.
        input.click().await?;
        input.send_keys("First line").await?;
        input.send_keys(ENTER).await?;
        input.send_keys("Second line").await?;
        await_composer_text(session.driver(), "First line\nSecond line").await?;
        if !human_messages(session.driver(), &project_id).await?.is_empty() {
            bail!("Enter sent a message in the default mode");
        }

        // Ctrl+Enter sends once. The message keeps its newline, and the draft is cleared
        // only after the history shows the Human message.
        input.send_keys(&format!("{CONTROL}{ENTER}")).await?;
        await_idle_with_human_count(session.driver(), &project_id, 1, &mut None).await?;
        let sent = human_messages(session.driver(), &project_id).await?;
        if sent != ["First line\nSecond line"] { bail!("Ctrl+Enter saved the wrong message: {sent:?}"); }
        await_composer_text(session.driver(), "").await?;

        // An unsent draft survives a page change and returns with the Project.
        input.send_keys("Unsent draft").await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        open_nav(session.driver(), "dashboard", "[data-testid=\"kanban-board\"]").await?;
        open_nav(session.driver(), "conversations", PANEL).await?;
        await_composer_text(session.driver(), "Unsent draft").await?;

        // And it survives an application restart.
        context.close_session(session, "composer-keys", &Ok(())).await?;
        let restarted = context.start_session("composer-keys-restart").await?;
        open_conversations(restarted.driver(), &project_id).await?;
        await_composer_text(restarted.driver(), "Unsent draft").await?;
        if human_messages(restarted.driver(), &project_id).await?.len() != 1 {
            bail!("restart changed the saved messages");
        }
        context.close_session(restarted, "composer-keys-restart", &Ok(())).await?;
        Ok::<_, anyhow::Error>(())
    }.await;
    context.finish(outcome);
}

async fn open_settings(driver: &WebDriver) -> Result<()> {
    page(driver, "localStorage.setItem('slashit_current_page', 'settings'); return true;", vec![]).await?;
    ui::refresh(driver).await?;
    ui::assert_frontend_is_real(driver).await?;
    ui::visible(driver, SETTINGS_SECTION).await.map(|_| ())
}

/// Click a send-key choice once it accepts clicks. The choices are on screen but
/// disabled until the stored value is read, and WebDriver reports a click on a
/// disabled radio button as done although the page gets no `change` event.
async fn choose_send_key(driver: &WebDriver, selector: &str) -> Result<()> {
    let choice = ui::visible(driver, selector).await?;
    let choice = &choice;
    ui::await_enabled("the send key choice", ui::ELEMENT_TIMEOUT, Duration::from_millis(50), || async move {
        Ok(ui::ControlReading {
            label: String::new(),
            shown: choice.is_displayed().await?,
            enabled: choice.is_enabled().await?,
            context: "the stored send key was not read".to_string(),
        })
    }).await?;
    ui::click(choice, selector).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn enter_sends_when_chosen_in_settings_and_the_choice_survives_restart() {
    let context = TestContext::new("conversation_composer_enter_mode").expect("harness setup");
    let _agent = coordinator_fixture(&context, "Enter reply.").expect("fake Claude");

    let outcome = async {
        let session = context.start_session("enter-mode").await?;
        let project_id = create_zero_task_project(session.driver(), "Enter Mode").await?;
        // Choose Enter-sends in General settings. The Settings page is opened the way the
        // other Settings journeys open it, which does not depend on the Project rail.
        open_settings(session.driver()).await?;
        choose_send_key(session.driver(), ENTER_MODE).await?;

        open_conversations(session.driver(), &project_id).await?;
        await_text(session.driver(), HINT, "Enter sends. Shift+Enter adds a new line.").await?;
        let input = ui::visible(session.driver(), INPUT).await?;

        // Shift+Enter inserts a newline; Enter sends exactly one message.
        ui::click(&input, INPUT).await?;
        ui::send_keys(&input, INPUT, "Hello").await?;
        ui::send_keys(&input, INPUT, &format!("{SHIFT}{ENTER}")).await?;
        ui::send_keys(&input, INPUT, "world").await?;
        await_composer_text(session.driver(), "Hello\nworld").await?;
        if !human_messages(session.driver(), &project_id).await?.is_empty() {
            bail!("Shift+Enter sent a message in the Enter-sends mode");
        }
        ui::send_keys(&input, INPUT, ENTER).await?;
        await_idle_with_human_count(session.driver(), &project_id, 1, &mut None).await?;
        if human_messages(session.driver(), &project_id).await? != ["Hello\nworld"] {
            bail!("Enter saved the wrong message: {:?}", human_messages(session.driver(), &project_id).await?);
        }
        await_composer_text(session.driver(), "").await?;

        // The choice is part of the saved configuration, so a restart keeps it.
        context.close_session(session, "enter-mode", &Ok(())).await?;
        let restarted = context.start_session("enter-mode-restart").await?;
        open_conversations(restarted.driver(), &project_id).await?;
        await_text(restarted.driver(), HINT, "Enter sends. Shift+Enter adds a new line.").await?;
        context.close_session(restarted, "enter-mode-restart", &Ok(())).await?;
        Ok::<_, anyhow::Error>(())
    }.await;
    context.finish(outcome);
}

const CONFLICT_PANEL: &str = "[data-testid=\"conversation-draft-conflict\"]";
const CONFLICT_STORED: &str = "[data-testid=\"conversation-draft-conflict-stored\"]";
const KEEP_LOCAL: &str = "[data-testid=\"conversation-keep-local-draft\"]";
const SEND: &str = "[data-testid=\"conversation-send\"]";

/// Wait until `selector` is absent from the page, as a state change may take a moment to render.
async fn await_absent(driver: &WebDriver, selector: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let present = page(driver, "return document.querySelector(arguments[0]) !== null;", vec![Value::String(selector.to_string())]).await?;
        if present != Value::Bool(true) { return Ok(()); }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("{selector} is still on the page");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_saved_elsewhere_is_offered_for_choice_and_typed_text_is_never_overwritten() {
    let context = TestContext::new("conversation_draft_conflict").expect("harness setup");
    let _agent = coordinator_fixture(&context, "Unused.").expect("fake Claude");

    let outcome = async {
        let session = context.start_session("draft-conflict").await?;
        let project_id = create_zero_task_project(session.driver(), "Draft Conflict").await?;
        open_conversations(session.driver(), &project_id).await?;
        let input = ui::visible(session.driver(), INPUT).await?;

        // The first save of this session is sequence 1.
        input.click().await?;
        input.send_keys("Typed here").await?;
        await_composer_text(session.driver(), "Typed here").await?;
        tokio::time::sleep(Duration::from_millis(600)).await;

        // Another writer stores a newer draft for this Project.
        ui::invoke(session.driver(), "save_conversation_draft", json!({
            "projectId": project_id,
            "draft": { "seq": 5, "text": "Saved elsewhere" }
        })).await?;

        // The next save is refused, and the stored draft is offered next to the typed text.
        input.send_keys(" more").await?;
        ui::visible(session.driver(), CONFLICT_PANEL).await.context("the draft conflict was not shown")?;
        let stored = ui::visible(session.driver(), CONFLICT_STORED).await?.text().await?;
        if !stored.contains("Saved elsewhere") { bail!("the conflict shows the wrong stored draft: {stored:?}"); }
        await_composer_text(session.driver(), "Typed here more").await?;
        let send_disabled = page(session.driver(), "return document.querySelector(arguments[0]).disabled;", vec![Value::String(SEND.to_string())]).await?;
        if send_disabled != Value::Bool(true) { bail!("sending was not blocked during the conflict"); }

        // Keeping the typed text writes it at the shown sequence and clears the conflict.
        ui::visible(session.driver(), KEEP_LOCAL).await?.click().await?;
        await_absent(session.driver(), CONFLICT_PANEL).await?;
        await_composer_text(session.driver(), "Typed here more").await?;
        let saved = ui::invoke(session.driver(), "get_conversation_draft", json!({ "projectId": project_id })).await?;
        if saved["text"] != "Typed here more" { bail!("the typed text was not saved: {saved}"); }
        Ok::<_, anyhow::Error>(())
    }.await;
    context.finish(outcome);
}

const COORDINATOR_SELECTOR: &str = "[data-testid=\"coordinator-model-selector\"]";
const COORDINATOR_INPUT_ID: &str = "coordinator-model-input";
/// The DOM option id for the "haiku" alias row in the coordinator model picker.
const HAIKU_OPTION_ID: &str = "coordinator-model-input-option-haiku";

/// Wait until `get_project` reports the coordinator_model field equals `expected`.
async fn await_coordinator_model(
    driver: &WebDriver,
    project_id: &str,
    expected: Option<&str>,
) -> Result<()> {
    let started = Instant::now();
    loop {
        let project = ui::invoke(driver, "get_project", json!({ "id": project_id })).await?;
        let stored = project["coordinator_model"].as_str();
        if stored == expected {
            return Ok(());
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("coordinator_model never reached {expected:?}; it is {stored:?}: {project}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Open the coordinator model listbox and choose the row identified by `option_id`.
async fn pick_coordinator_model(driver: &WebDriver, option_id: &str) -> Result<()> {
    // Scroll the input into view and click to open the list.
    driver
        .execute(
            "document.getElementById(arguments[0])?.scrollIntoView({ block: 'center' });",
            vec![json!(COORDINATOR_INPUT_ID)],
        )
        .await
        .context("could not scroll the coordinator model input into view")?;
    driver
        .find(By::Id(COORDINATOR_INPUT_ID))
        .await
        .context("the coordinator model input is missing")?
        .click()
        .await
        .context("could not open the coordinator model list")?;
    // Wait for the row to appear, then click it.
    let started = Instant::now();
    loop {
        let row = driver.find(By::Id(option_id)).await;
        if let Ok(element) = row {
            element
                .click()
                .await
                .context("could not click the coordinator model row")?;
            return Ok(());
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("the coordinator model option {option_id:?} never appeared");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Keep first-attempt evidence of a turn that did not run as expected: the
/// counts-only stage record, and a screenshot and page source that stay local.
/// It uses the last snapshot the journey polled, because another
/// `get_project_conversation` could save a recovery outcome and report it.
/// A failure to write it is reported and does not change the journey's outcome.
async fn record_turn_failure(driver: &WebDriver, last_poll: Option<&Value>, agent: &FakeAgent, before: FixtureCounts, artifacts: &Path) {
    let now = FixtureCounts::read(agent.marker_dir()).ok();
    let record = conversation_diagnostics::turn_record(last_poll, before, now);
    if let Err(error) = conversation_diagnostics::write(artifacts, &record) {
        eprintln!("[acceptance] could not write the Conversation diagnostics: {error:#}");
    }
    eprintln!("[acceptance] turn failed: {record}");
    eprintln!("{}", slashit_acceptance::diagnostics::capture(driver, artifacts, "turn-failure").await);
}

/// The coordinator model selector is shown in the Project Conversation composer,
/// a selection persists across restart, and the saved model is passed to the next
/// Coordinator invocation.
#[tokio::test(flavor = "multi_thread")]
async fn coordinator_model_selector_selects_persists_and_drives_the_next_invocation() {
    let context = TestContext::new("coordinator_model_selector").expect("harness setup");
    let agent = coordinator_fixture(&context, "Coordinator model reply.").expect("fake Claude");

    let outcome = async {
        let session = context.start_session("coordinator-model-selector").await?;
        let project_id = create_zero_task_project(session.driver(), "Coordinator Model").await?;
        open_conversations(session.driver(), &project_id).await?;

        // The selector is visible in the composer.
        ui::visible(session.driver(), COORDINATOR_SELECTOR)
            .await
            .context("the coordinator model selector is not in the composer")?;

        // No coordinator model is configured on a fresh Project.
        await_coordinator_model(session.driver(), &project_id, None).await?;

        // Pick "haiku" from the selector. The save is automatic.
        pick_coordinator_model(session.driver(), HAIKU_OPTION_ID).await?;
        await_coordinator_model(session.driver(), &project_id, Some("haiku")).await?;

        // An identifier outside the Claude catalog is refused and nothing is substituted.
        let refusal = ui::invoke_expecting_refusal(
            session.driver(),
            "set_coordinator_model",
            json!({ "id": project_id, "model": "gpt-4" }),
        )
        .await?;
        if !refusal.contains("not a model Claude Code supports") {
            bail!("the refusal does not say the model is unsupported: {refusal}");
        }
        await_coordinator_model(session.driver(), &project_id, Some("haiku")).await?;

        // The same refusal through the composer: typing an identifier the catalog
        // does not list and leaving the field is refused, the error is shown, and
        // the persisted model stays on screen instead of the refused text.
        let input = ui::visible(session.driver(), &format!("#{COORDINATOR_INPUT_ID}")).await?;
        input.click().await?;
        input.send_keys("gpt-4").await?;
        input.send_keys("\u{E004}").await?; // Tab: blur commits the typed entry.
        let started = Instant::now();
        loop {
            let error = ui::visible(
                session.driver(),
                "[data-testid=\"coordinator-model-error\"]",
            )
            .await?
            .text()
            .await?;
            let shown = ui::visible(
                session.driver(),
                "[data-testid=\"coordinator-model-configured\"]",
            )
            .await?
            .text()
            .await?;
            if error.contains("not a model Claude Code supports")
                && shown.contains("haiku")
                && !shown.contains("gpt-4")
            {
                break;
            }
            if started.elapsed() > ui::ELEMENT_TIMEOUT {
                bail!("a refused save did not restore the persisted model: error {error:?}, configured {shown:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        await_coordinator_model(session.driver(), &project_id, Some("haiku")).await?;

        // The configured model is shown apart from the observed one, which is unknown until a run.
        let configured = ui::visible(
            session.driver(),
            "[data-testid=\"coordinator-model-configured\"]",
        )
        .await?
        .text()
        .await?;
        if !configured.contains("haiku") {
            bail!("the configured model is not shown: {configured:?}");
        }
        let unobserved = ui::visible(
            session.driver(),
            "[data-testid=\"coordinator-model-observed\"]",
        )
        .await?
        .text()
        .await?;
        if !unobserved.contains("not observed yet") {
            bail!("a model is claimed as observed before any run: {unobserved:?}");
        }

        // The selection is independent of Worker settings; agent_config.model stays unset.
        let project =
            ui::invoke(session.driver(), "get_project", json!({ "id": project_id })).await?;
        if project["agent_config"]["model"] != Value::Null
            && project["agent_config"]["model"] != json!("")
        {
            bail!("setting the Coordinator model changed agent_config.model: {project}");
        }

        // The selection survives an application restart.
        context
            .close_session(session, "coordinator-model-selector", &Ok(()))
            .await?;
        let restarted = context
            .start_session("coordinator-model-selector-restart")
            .await?;
        open_conversations(restarted.driver(), &project_id).await?;
        await_coordinator_model(restarted.driver(), &project_id, Some("haiku")).await?;

        // The next Coordinator invocation uses the saved model.
        let invocations_before = agent.invocation_count()?;
        let fixture_before = FixtureCounts::read(agent.marker_dir())?;
        let mut last_poll = None;
        let next_run = async {
        let input = ui::visible(restarted.driver(), INPUT).await?;
        input.click().await?;
        input.send_keys("Select model test").await?;
        ui::visible(restarted.driver(), SEND).await?.click().await?;
        await_idle_with_human_count(restarted.driver(), &project_id, 1, &mut last_poll).await?;

        let invocations = agent.invocations()?;
        let new_runs: Vec<_> = invocations
            .iter()
            .skip(invocations_before)
            .filter(|inv| inv.prompt.is_some())
            .collect();
        if new_runs.is_empty() {
            bail!("no Coordinator run was recorded after the model selection");
        }
        let run_model = new_runs[0]
            .flag("--model")
            .map(|m| m.to_string_lossy().into_owned());
        if run_model.as_deref() != Some("haiku") {
            bail!("the Coordinator was not invoked with --model haiku; got {run_model:?}");
        }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = next_run {
            record_turn_failure(restarted.driver(), last_poll.as_ref(), &agent, fixture_before, context.artifacts_dir()).await;
            return Err(error);
        }

        // The observed identity is what the provider reported, shown apart from the configured model.
        let started = Instant::now();
        loop {
            let observed = ui::invoke(
                restarted.driver(),
                "get_coordinator_observed_model",
                json!({ "projectId": project_id }),
            )
            .await?;
            if observed.as_str() == Some(fake_agent::REPORTED_MODEL) {
                break;
            }
            if started.elapsed() > ui::ELEMENT_TIMEOUT {
                bail!("the observed Coordinator model never appeared: {observed}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        await_coordinator_model(restarted.driver(), &project_id, Some("haiku")).await?;

        // The rendered observed line names the provider-reported model, apart from the configured one.
        let started = Instant::now();
        loop {
            let observed = ui::visible(
                restarted.driver(),
                "[data-testid=\"coordinator-model-observed\"]",
            )
            .await?
            .text()
            .await?;
            let configured = ui::visible(
                restarted.driver(),
                "[data-testid=\"coordinator-model-configured\"]",
            )
            .await?
            .text()
            .await?;
            if observed.contains(fake_agent::REPORTED_MODEL) && configured.contains("haiku") {
                break;
            }
            if started.elapsed() > ui::ELEMENT_TIMEOUT {
                bail!("the rendered observed model never appeared: observed {observed:?}, configured {configured:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        context
            .close_session(restarted, "coordinator-model-selector-restart", &Ok(()))
            .await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    context.finish(outcome);
}
