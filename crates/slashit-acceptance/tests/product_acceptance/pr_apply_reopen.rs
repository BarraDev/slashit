// SPDX-License-Identifier: MPL-2.0
//! Closing PR Comment Review does not stop its Apply, and reopening follows the
//! same operation instead of starting another.
//!
//! A real task is approved and its pull request analyzed. Apply is pressed with
//! the fix agent held open. The journey closes and reopens the dialog while the
//! agent runs, asks for a second Apply through the command boundary, lets the
//! agent finish with the dialog closed, and reopens it to read the outcome.

use super::human_review::{approve_and_open_the_pull_request, click, install_fakes};
use super::pr_comment_analyze::{
    await_analysis, script_github, script_triage, triage_prompts, COLLABORATOR_INLINE,
};
use super::pr_comment_review::{
    await_gone, board_plan, disabled, open_dialog, APPLY, CLOSE, ERROR, MODAL,
};
use super::*;
use slashit_acceptance::fake_agent::FakeAgent;

#[tokio::test(flavor = "multi_thread")]
async fn closing_and_reopening_pr_review_follows_one_apply_to_its_outcome() {
    let context = TestContext::new("pr_apply_reopen").expect("harness setup");
    let outcome = journey(&context).await;
    context.finish(outcome);
}

async fn journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;
    repository.serve_github_from_origin()?;

    let session = context.start_session("opened").await?;
    let outcome = approve_and_open_the_pull_request(session.driver(), &agent, &gh, &repository).await;
    let (executed, pr_url) = context.close_session_with(session, "opened", outcome).await?;
    script_github(&gh, &pr_url)?;
    script_triage(&agent)?;

    let session = context.start_session("analyzed").await?;
    let outcome = async {
        open_dialog(session.driver(), &executed).await?;
        await_analysis(session.driver()).await
    }
    .await;
    context.close_session_with(session, "analyzed", outcome).await?;

    // From here every agent run is held, and leaves a change for Apply to commit.
    let release = agent.block_agent_runs()?;
    context.set_child_env(fake_agent::BLOCK_DIR_VAR, &release);
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let session = context.start_session("applied").await?;
    let outcome = applied(session.driver(), &agent, &executed, &root).await;
    if outcome.is_err() {
        let _ = agent.release_blocked_runs();
    }
    context.close_session_with(session, "applied", outcome).await
}

async fn await_enabled(driver: &WebDriver, selector: &str) -> Result<()> {
    let started = Instant::now();
    while disabled(driver, selector).await? {
        if started.elapsed() > RENDER_DEADLINE {
            bail!("{selector} was never enabled");
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// Agent runs other than triage: the coding run and every fix run.
fn work_runs(agent: &FakeAgent) -> Result<usize> {
    let prompted = agent.invocations()?.into_iter().filter(|i| i.prompt.is_some()).count();
    Ok(prompted - triage_prompts(agent)?.len())
}

async fn close_dialog(driver: &WebDriver) -> Result<()> {
    click(driver, CLOSE, "Close").await?;
    await_gone(driver, MODAL, "the dialog after Close").await
}

const UNVERIFIED: &str = "[data-testid='pr-review-apply-unverified']";
const RETRY: &str = "[data-testid='pr-review-apply-retry']";

/// Makes the frontend's reads of the Apply fail. The backend is not touched.
async fn cut_apply_lookup(driver: &WebDriver) -> Result<()> {
    driver
        .execute(
            "const core = window.__TAURI__.core; window.__uncut = core;
             window.__TAURI__.core = { ...core, invoke: (cmd, args) =>
               cmd === 'get_pr_apply_operation' ? Promise.reject('offline') : core.invoke(cmd, args) };",
            Vec::new(),
        )
        .await?;
    Ok(())
}

async fn retry_after_lost_lookup(driver: &WebDriver, said: &str) -> Result<()> {
    await_text(driver, UNVERIFIED, |t| t.contains(said), "the failed lookup").await?;
    if !disabled(driver, APPLY).await? || text_of(driver, APPLY).await?.is_some_and(|t| t.contains("Applying")) {
        bail!("an unread Apply is offered again or shown as running");
    }
    driver.execute("window.__TAURI__.core = window.__uncut;", Vec::new()).await?;
    click(driver, RETRY, "Retry").await?;
    await_gone(driver, UNVERIFIED, "the failed lookup after Retry").await
}

async fn operation(driver: &WebDriver, task: &str) -> Result<Value> {
    ui::invoke(driver, "get_pr_apply_operation", json!({ "taskId": task })).await
}

async fn applied(driver: &WebDriver, agent: &FakeAgent, executed: &ExecutedTask, root: &Path) -> Result<()> {
    let runs_before = work_runs(agent)?;
    open_dialog(driver, executed).await?;
    await_analysis(driver).await?;
    await_enabled(driver, APPLY).await?;
    click(driver, APPLY, "Apply").await?;
    let started = Instant::now();
    while agent.blocked_pids()?.is_empty() {
        if started.elapsed() > EXECUTION_DEADLINE {
            bail!("Apply started no fix agent: {:?}", text_of(driver, ERROR).await?);
        }
        tokio::time::sleep(POLL).await;
    }

    // A dialog that cannot read the Apply says so, and a retry reattaches. Once
    // for the first lookup, and once while it is being watched.
    close_dialog(driver).await?;
    cut_apply_lookup(driver).await?;
    open_dialog(driver, executed).await?;
    retry_after_lost_lookup(driver, "Apply status is unverified").await?;
    await_text(driver, APPLY, |t| t.contains("Applying"), "the reattached Apply").await?;
    cut_apply_lookup(driver).await?;
    retry_after_lost_lookup(driver, "Disconnected from the running Apply").await?;
    await_text(driver, APPLY, |t| t.contains("Applying"), "the reattached Apply").await?;
    if !disabled(driver, APPLY).await? {
        bail!("Apply can be pressed again while it runs");
    }
    let refused = ui::invoke_expecting_refusal(
        driver,
        "address_pr_review",
        json!({
            "taskId": executed.id,
            "plan": board_plan(root, &executed.id)?,
            "options": { "auto_push": false, "dry_run": false },
        }),
    )
    .await?;
    if !refused.contains("already running") {
        bail!("a second Apply was refused for another reason: {refused}");
    }
    if agent.blocked_pids()?.len() != 1 || work_runs(agent)? != runs_before + 1 {
        bail!("reopening the dialog ran another fix agent");
    }

    // It finishes with the dialog closed.
    close_dialog(driver).await?;
    agent.release_blocked_runs()?;
    let started = Instant::now();
    let finished = loop {
        let op = operation(driver, &executed.id).await?;
        if !op["outcome"].is_null() {
            break op;
        }
        if started.elapsed() > EXECUTION_DEADLINE {
            bail!("the Apply never finished: {op}");
        }
        tokio::time::sleep(POLL).await;
    };
    if finished["outcome"] != json!("completed") {
        bail!("the Apply did not complete: {finished}");
    }

    dismiss_toasts(driver).await?;
    open_dialog(driver, executed).await?;
    await_text(driver, APPLY, |t| t.contains("No fixes to apply"), "the finished Apply").await?;
    if count(driver, ERROR).await? != 0 {
        bail!("a completed Apply shows an error: {:?}", text_of(driver, ERROR).await?);
    }
    let plan = board_plan(root, &executed.id)?;
    let fixed = plan["items"].as_array().context("the stored plan has no items")?.iter().any(|i| {
        i["comment_id"].as_u64() == Some(COLLABORATOR_INLINE)
            && i["fix_done"] == json!(true)
            && i["fix_commit"].is_string()
    });
    if !fixed {
        bail!("the stored plan does not record the committed fix: {plan}");
    }
    // A request the button cannot make is refused by the backend as well.
    let refused = ui::invoke_expecting_refusal(
        driver,
        "address_pr_review",
        json!({
            "taskId": executed.id,
            "plan": plan,
            "options": { "auto_push": false, "dry_run": false },
        }),
    )
    .await?;
    if !refused.contains("nothing was run") {
        bail!("an Apply with nothing to do was refused for another reason: {refused}");
    }
    if work_runs(agent)? != runs_before + 1 {
        bail!("a finished Apply ran another fix agent");
    }
    Ok(())
}
