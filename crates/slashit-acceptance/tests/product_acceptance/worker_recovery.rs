// SPDX-License-Identifier: MPL-2.0
//! S1 Worker handoff recovery through the real desktop application.
//!
//! The committed case seeds the exact Task-owned crash record after a real
//! Worker commit, then lets the real startup poller validate Git and finish
//! the lifecycle handoff. The uncertain case stops a real fake provider while
//! it is blocked after writing into its registered checkout, then restarts.

use super::conversations::open_nav;
use super::task_runs::{branch_name_of, create_task, register_project, run_to_review};
use super::*;
use anyhow::{Context, bail};
use slashit_acceptance::card_diagnostics;

#[tokio::test(flavor = "multi_thread")]
async fn a_committed_handoff_recovers_on_restart_without_a_second_coding_worker() {
    let context = TestContext::new("worker_recovery_committed").expect("harness setup");
    let result = committed_handoff_journey(&context).await;
    context.finish(result);
}

async fn committed_handoff_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "recovery-proof.txt");
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("worker-commit").await?;
    let (project_id, task_id, branch, commit) = async {
        let project_id = register_project(session.driver(), &repository).await?;
        let (task_id, title) =
            create_task(session.driver(), &project_id, "Committed handoff", &[]).await?;
        let task = run_to_review(session.driver(), &project_id, &task_id, &title).await?;
        let listed = ui::invoke(
            session.driver(),
            "list_tasks",
            json!({ "projectId": project_id }),
        )
        .await?;
        let found = find_task(&listed, &task_id).context("task disappeared")?;
        let branch = branch_name_of(&found)?;
        let commit = repository
            .branch_tip(&branch)?
            .context("the Worker branch has no tip")?;
        if repository
            .file_at(&branch, "recovery-proof.txt")?
            .as_deref()
            != Some(fake_agent::WORK_CONTENT)
        {
            bail!("the recorded branch tip does not contain the fake Worker's output");
        }
        if !repository.registers_worktree(&task.worktree_path)? {
            bail!("the reported Task Checkout is not registered with Git");
        }
        Ok::<_, anyhow::Error>((project_id, task_id, branch, commit))
    }
    .await?;
    // The provider is still live here. Use the product's ownership path so it
    // is joined and killed before harness shutdown; its edits remain
    // uncommitted and the durable handoff becomes RecoveryRequired.
    ui::invoke(
        session.driver(),
        "stop_task_execution",
        json!({ "taskId": task_id }),
    )
    .await?;
    if !agent.blocked_pids()?.is_empty() {
        bail!("the product returned from Stop while the provider was still alive");
    }
    let closed = Ok(());
    context
        .close_session(session, "worker-commit", &closed)
        .await?;

    // Model the persisted point after exact commit evidence but before the
    // AI Review lifecycle write. This is the real production schema; the
    // executor/storage test covers the commit/evidence crash boundary itself.
    mutate_task_record(&root, &task_id, |record| {
        record.insert("status".into(), toml::Value::String("in_progress".into()));
        record.insert("phase".into(), toml::Value::String("coding".into()));
        record.remove("error_message");
        let handoff = record
            .get_mut("worker_handoff")
            .and_then(toml::Value::as_table_mut)
            .context("real Worker run did not persist handoff evidence")?;
        let mut stage = toml::map::Map::new();
        stage.insert(
            "state".into(),
            toml::Value::String("committed_awaiting_review".into()),
        );
        stage.insert("commit".into(), toml::Value::String(commit.clone()));
        handoff.insert("stage".into(), toml::Value::Table(stage));
        Ok(())
    })?;

    let session = context.start_session("committed-recovery").await?;
    let task = await_status(
        session.driver(),
        &project_id,
        &task_id,
        &["human_review", "error"],
    )
    .await?;
    if status_of(&task) != Some("human_review") {
        bail!("exact committed handoff did not complete review after restart: {task}");
    }
    assert_recovered_record(&root, &task_id, &commit)?;
    context
        .close_session(session, "committed-recovery", &closed)
        .await?;

    // A second process restart is the idempotency check: it must preserve the
    // downstream lifecycle state and must not append another RunCompleted or
    // implementation invocation.
    let session = context.start_session("committed-recovery-again").await?;
    let task = await_status(
        session.driver(),
        &project_id,
        &task_id,
        &["human_review", "error"],
    )
    .await?;
    if status_of(&task) != Some("human_review") {
        bail!("repeated restart regressed the recovered task: {task}");
    }
    assert_recovered_record(&root, &task_id, &commit)?;
    let runs = agent_runs(&agent)?;
    let coding = runs
        .iter()
        .filter(|run| {
            run.is_coding_run()
        })
        .count();
    if coding != 1 {
        bail!("recovery launched {coding} coding Workers; expected exactly the original one");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(commit.as_str()) {
        bail!("recovery changed the exact committed branch tip");
    }
    context
        .close_session(session, "committed-recovery-again", &closed)
        .await
}

fn assert_recovered_record(root: &Path, task_id: &str, commit: &str) -> Result<()> {
    let record = read_task_record(root, task_id)?;
    if record.get("status").and_then(toml::Value::as_str) != Some("human_review") {
        bail!("the durable Task record is not in Human Review");
    }
    let activity = record
        .get("activity")
        .and_then(toml::Value::as_array)
        .context("activity timeline is missing")?;
    let completions = activity
        .iter()
        .filter(|entry| {
            entry
                .get("kind")
                .and_then(|kind| kind.get("type"))
                .and_then(toml::Value::as_str)
                == Some("run_completed")
        })
        .count();
    if completions != 1 {
        bail!("expected one RunCompleted activity for this task, found {completions}");
    }
    let stage = record
        .get("worker_handoff")
        .and_then(|handoff| handoff.get("stage"))
        .context("the durable handoff evidence disappeared")?;
    if stage.get("state").and_then(toml::Value::as_str) != Some("resolved_to_ai_review")
        || stage.get("commit").and_then(toml::Value::as_str) != Some(commit)
    {
        bail!("the durable resolved handoff does not retain exact commit {commit}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_worker_is_visible_and_cannot_be_restarted_or_moved() {
    let context = TestContext::new("worker_recovery_ambiguous").expect("harness setup");
    let result = ambiguous_handoff_journey(&context).await;
    context.finish(result);
}

async fn ambiguous_handoff_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    let block_dir = agent.block_agent_runs()?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "preserved-uncommitted.txt");
    context.set_child_env(fake_agent::BLOCK_DIR_VAR, block_dir.as_os_str());
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("interrupted-worker").await?;
    let (project_id, task_id, title, worktree, branch, provider_pid) = async {
        let project_id = register_project(session.driver(), &repository).await?;
        let (task_id, title) =
            create_task(session.driver(), &project_id, "Ambiguous worker", &[]).await?;
        ui::invoke(
            session.driver(),
            "update_task_status",
            json!({ "taskId": task_id, "status": "in_progress" }),
        )
        .await?;
        let _ = await_status(session.driver(), &project_id, &task_id, &["in_progress"]).await?;
        for _ in 0..EXECUTION_DEADLINE.as_secs() {
            if !agent.blocked_pids()?.is_empty() {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        if agent.blocked_pids()?.is_empty() {
            bail!("the fake Worker never reached its deterministic blocked point");
        }
        let provider_pid = agent.blocked_pids()?[0];
        let task = ui::invoke(
            session.driver(),
            "list_tasks",
            json!({ "projectId": project_id }),
        )
        .await?;
        let task = find_task(&task, &task_id).context("interrupted Task disappeared")?;
        let worktree = task
            .get("worktree_path")
            .and_then(Value::as_str)
            .context("Task Checkout was not recorded")?
            .to_string();
        let branch = branch_name_of(&task)?;
        if std::fs::read_to_string(Path::new(&worktree).join("preserved-uncommitted.txt"))
            .ok()
            .as_deref()
            != Some(fake_agent::WORK_CONTENT)
        {
            bail!("the fake Worker did not leave its expected uncommitted output");
        }
        Ok::<_, anyhow::Error>((project_id, task_id, title, worktree, branch, provider_pid))
    }
    .await?;
    ui::invoke(
        session.driver(),
        "stop_task_execution",
        json!({ "taskId": task_id }),
    )
    .await?;
    let stopped_at = Instant::now();
    while agent.is_running(provider_pid) && stopped_at.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(POLL).await;
    }
    if agent.is_running(provider_pid) {
        bail!("the product's Stop returned but fake provider {provider_pid} remained alive");
    }
    let closed = Ok(());
    context
        .close_session(session, "interrupted-worker", &closed)
        .await?;

    let before_tip = repository
        .branch_tip(&branch)?
        .context("Task branch disappeared on shutdown")?;
    if repository
        .file_at(&branch, "preserved-uncommitted.txt")?
        .is_some()
    {
        bail!("the interrupted Worker's output was unexpectedly committed");
    }
    if !repository.registers_worktree(Path::new(&worktree))?
        || std::fs::read_to_string(Path::new(&worktree).join("preserved-uncommitted.txt"))
            .ok()
            .as_deref()
            != Some(fake_agent::WORK_CONTENT)
    {
        bail!("shutdown removed or changed the ambiguous Task Checkout");
    }

    let session = context.start_session("recovery-required").await?;
    let task = await_status(
        session.driver(),
        &project_id,
        &task_id,
        &["backlog", "error", "in_progress"],
    )
    .await?;
    let handoff = task
        .get("worker_handoff")
        .context("startup did not retain Worker recovery evidence")?;
    let stage = handoff
        .get("stage")
        .context("Worker handoff has no stage")?;
    if stage.get("state").and_then(Value::as_str) != Some("recovery_required") {
        bail!("ambiguous prior effects were not classified RecoveryRequired: {handoff}");
    }
    let needs_you = ui::visible(session.driver(), "[data-testid=\"header-needs-you\"]").await?;
    if needs_you
        .attr("data-count")
        .await?
        .as_deref()
        .is_none_or(|count| count.parse::<u32>().unwrap_or(0) < 1)
    {
        bail!("Needs You does not count the ambiguous recovery Task");
    }
    super::open_drawer(session.driver(), &task_id, &title).await?;
    let guidance = ui::visible(
        session.driver(),
        "[data-testid=\"task-drawer-recovery-guidance\"]",
    )
    .await?;
    let guidance = guidance.prop("textContent").await?.unwrap_or_default();
    for fact in ["preserved", "No new Worker can start", &branch, &worktree] {
        if !guidance.contains(fact) {
            bail!("recovery guidance omits {fact:?}: {guidance}");
        }
    }
    ui::assert_absent(session.driver(), "[data-testid=\"task-drawer-retry\"]").await?;
    ui::assert_absent(session.driver(), "[data-testid=\"task-drawer-start\"]").await?;
    driver_click(
        session.driver(),
        "[data-testid=\"task-drawer-tab-changes\"]",
    )
    .await?;
    // The pane is visible while its diff is still loading; wait for the file.
    let started = Instant::now();
    loop {
        let changes =
            ui::visible(session.driver(), "[data-testid=\"task-drawer-changes\"]").await?;
        let changes_text = changes.prop("textContent").await?.unwrap_or_default();
        if changes_text.contains("preserved-uncommitted.txt") {
            break;
        }
        if started.elapsed() > Duration::from_secs(15) {
            bail!("the preserved checkout is not inspectable in Changes: {changes_text}");
        }
        tokio::time::sleep(POLL).await;
    }

    if ui::invoke(
        session.driver(),
        "execute_task",
        json!({ "taskId": task_id }),
    )
    .await
    .is_ok()
    {
        bail!("direct execute_task bypassed the recovery gate");
    }
    if ui::invoke(
        session.driver(),
        "update_task_status",
        json!({ "taskId": task_id, "status": "queue" }),
    )
    .await
    .is_ok()
    {
        bail!("ordinary status movement bypassed the recovery gate");
    }
    let runs = agent_runs(&agent)?
        .iter()
        .filter(|run| {
            run.is_coding_run()
        })
        .count();
    if runs != 1 {
        bail!("recovery attempted to launch another coding Worker; observed {runs} invocations");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(before_tip.as_str())
        || !repository.registers_worktree(Path::new(&worktree))?
        || std::fs::read_to_string(Path::new(&worktree).join("preserved-uncommitted.txt"))
            .ok()
            .as_deref()
            != Some(fake_agent::WORK_CONTENT)
    {
        bail!("recovery changed the branch or preserved checkout");
    }
    let final_task = ui::invoke(
        session.driver(),
        "list_tasks",
        json!({ "projectId": project_id }),
    )
    .await?;
    let final_task = find_task(&final_task, &task_id).context("Task disappeared after refusals")?;
    if final_task
        .get("worker_handoff")
        .and_then(|e| e.get("stage"))
        .and_then(|e| e.get("state"))
        .and_then(Value::as_str)
        != Some("recovery_required")
    {
        bail!("refused commands changed the durable recovery state");
    }
    context
        .close_session(session, "recovery-required", &closed)
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_workers_exact_commit_can_be_accepted_into_ai_review() {
    let context = TestContext::new("worker_recovery_accept").expect("harness setup");
    let result = accept_result_journey(&context).await;
    context.finish(result);
}

/// A real Worker commits, the durable record is rewound to the exact state
/// an interrupted run leaves, and the person accepts that commit
/// through the real drawer. No coding Worker is launched by the decision.
async fn accept_result_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "accepted-proof.txt");
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("accept-worker").await?;
    let (project_id, task_id, title, branch, commit) = async {
        let project_id = register_project(session.driver(), &repository).await?;
        let (task_id, title) =
            create_task(session.driver(), &project_id, "Accept the result", &[]).await?;
        run_to_review(session.driver(), &project_id, &task_id, &title).await?;
        let listed = ui::invoke(
            session.driver(),
            "list_tasks",
            json!({ "projectId": project_id }),
        )
        .await?;
        let found = find_task(&listed, &task_id).context("task disappeared")?;
        let branch = branch_name_of(&found)?;
        let commit = repository
            .branch_tip(&branch)?
            .context("the Worker branch has no tip")?;
        Ok::<_, anyhow::Error>((project_id, task_id, title, branch, commit))
    }
    .await?;
    ui::invoke(
        session.driver(),
        "stop_task_execution",
        json!({ "taskId": task_id }),
    )
    .await?;
    let closed = Ok(());
    context
        .close_session(session, "accept-worker", &closed)
        .await?;

    // Rewind to the state an interrupted run leaves: Error, RecoveryRequired
    // with the run's start HEAD, and no completion on the timeline.
    mutate_task_record(&root, &task_id, |record| {
        record.insert("status".into(), toml::Value::String("error".into()));
        record.insert("phase".into(), toml::Value::String("idle".into()));
        record.insert(
            "error_message".into(),
            toml::Value::String("The Worker was interrupted.".into()),
        );
        let handoff = record
            .get_mut("worker_handoff")
            .and_then(toml::Value::as_table_mut)
            .context("real Worker run did not persist handoff evidence")?;
        let mut stage = toml::map::Map::new();
        stage.insert(
            "state".into(),
            toml::Value::String("recovery_required".into()),
        );
        stage.insert(
            "reason".into(),
            toml::Value::String("The Worker was interrupted.".into()),
        );
        handoff.insert("stage".into(), toml::Value::Table(stage));
        if let Some(activity) = record
            .get_mut("activity")
            .and_then(toml::Value::as_array_mut)
        {
            activity.retain(|entry| {
                let kind = entry
                    .get("kind")
                    .and_then(|kind| kind.get("type"))
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                !(kind == "run_completed"
                    || kind == "ready_for_review"
                    || kind.starts_with("ai_review")
                    || kind.starts_with("ai_fix")
                    || kind == "recovery_required")
            });
        }
        Ok(())
    })?;

    let session = context.start_session("accept-decision").await?;
    let task = await_status(session.driver(), &project_id, &task_id, &["error"]).await?;
    if task
        .get("worker_handoff")
        .and_then(|h| h.get("stage"))
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        != Some("recovery_required")
    {
        bail!("startup did not keep the Task in recovery: {task}");
    }
    super::open_drawer(session.driver(), &task_id, &title).await?;
    let uncertain = ui::visible(
        session.driver(),
        "[data-testid=\"worker-recovery-uncertain\"]",
    )
    .await?
    .prop("textContent")
    .await?
    .unwrap_or_default();
    if !uncertain.contains("may have survived the application crash") {
        bail!("the possibly orphaned provider is not disclosed: {uncertain}");
    }
    let confirmed = ui::visible(
        session.driver(),
        "[data-testid=\"worker-recovery-confirmed\"]",
    )
    .await?
    .prop("textContent")
    .await?
    .unwrap_or_default();
    if !confirmed.contains(&commit) {
        bail!("the exact tip {commit} is not shown as confirmed: {confirmed}");
    }
    ui::assert_absent(session.driver(), "[data-testid=\"task-drawer-retry\"]").await?;
    ui::assert_absent(session.driver(), "[data-testid=\"task-drawer-start\"]").await?;
    driver_click(session.driver(), "[data-testid=\"worker-recovery-review\"]").await?;
    let shown = ui::visible(
        session.driver(),
        "[data-testid=\"worker-recovery-confirm-commit\"]",
    )
    .await?
    .prop("textContent")
    .await?
    .unwrap_or_default();
    if shown.trim() != commit {
        bail!("the confirmation names {shown:?}, not the inspected tip {commit}");
    }
    driver_click(session.driver(), "[data-testid=\"worker-recovery-accept\"]").await?;

    // The Task starts in `error`, so only the destination can be awaited.
    let task = await_status(session.driver(), &project_id, &task_id, &["human_review"]).await?;
    if status_of(&task) != Some("human_review") {
        bail!("the accepted commit did not reach AI Review and Human Review: {task}");
    }
    assert_accepted_record(&root, &task_id, &commit)?;
    context
        .close_session(session, "accept-decision", &closed)
        .await?;

    let session = context.start_session("accept-restart").await?;
    let task = await_status(
        session.driver(),
        &project_id,
        &task_id,
        &["human_review", "error"],
    )
    .await?;
    if status_of(&task) != Some("human_review") {
        bail!("restart regressed the accepted Task: {task}");
    }
    assert_accepted_record(&root, &task_id, &commit)?;
    let coding = agent_runs(&agent)?
        .iter()
        .filter(|run| {
            run.is_coding_run()
        })
        .count();
    if coding != 1 {
        bail!("accepting launched {coding} coding Workers; expected only the original one");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(commit.as_str()) {
        bail!("accepting moved the Task branch");
    }
    context
        .close_session(session, "accept-restart", &closed)
        .await
}

fn assert_accepted_record(root: &Path, task_id: &str, commit: &str) -> Result<()> {
    assert_recovered_record(root, task_id, commit)?;
    let record = read_task_record(root, task_id)?;
    let acceptance = record
        .get("worker_handoff")
        .and_then(|handoff| handoff.get("acceptance"))
        .context("the human decision was not recorded")?;
    if acceptance.get("commit").and_then(toml::Value::as_str) != Some(commit)
        || acceptance
            .get("decision_id")
            .and_then(toml::Value::as_str)
            .is_none()
    {
        bail!("the recorded decision does not name the accepted commit: {acceptance}");
    }
    Ok(())
}

async fn driver_click(driver: &WebDriver, selector: &str) -> Result<()> {
    let element = ui::visible(driver, selector).await?;
    ui::click(&element, selector).await?;
    Ok(())
}

/// Diagnostics only: wraps the page's Tauri `invoke` so that the answers to
/// the two new-attempt commands are kept in `window.__naLog`. The wrapper
/// returns the same promise the page gets, so nothing it sees changes.
async fn record_new_attempt_answers(driver: &WebDriver) -> Result<()> {
    const INSTALL: &str = r#"
        const core = window.__TAURI__.core;
        if (!window.__naLog) {
            window.__naLog = [];
            const invoke = core.invoke;
            core.invoke = function (command, args, options) {
                const pending = invoke.call(this, command, args, options);
                if (command === "start_new_attempt" || command === "authorize_new_attempt") {
                    pending.then(
                        (value) => window.__naLog.push({ command: command, ok: JSON.stringify(value).slice(0, 800) }),
                        (error) => window.__naLog.push({ command: command, err: String(error) })
                    );
                }
                return pending;
            };
        }
        return true;
    "#;
    driver.execute(INSTALL, vec![]).await?;
    Ok(())
}

/// What a refused start left behind, for the failure message: the answers the
/// backend gave the page, the messages the page shows, and the persisted Task.
async fn new_attempt_diagnostics(driver: &WebDriver, root: &Path, task_id: &str) -> String {
    const READ: &str = r#"
        const alerts = Array.from(document.querySelectorAll('[role="alert"]'))
            .map((element) => element.textContent.trim());
        const start = document.querySelector('[data-testid="new-attempt-start"]');
        return {
            answers: window.__naLog || [],
            alerts: alerts,
            confirm_open: !!document.querySelector('[data-testid="new-attempt-confirm"]'),
            start_disabled: start ? start.disabled : null,
            busy_text: start ? start.textContent.trim() : null
        };
    "#;
    let page = match driver.execute(READ, vec![]).await {
        Ok(value) => value.json().to_string(),
        Err(error) => format!("page could not be read: {error}"),
    };
    let task = match read_task_record(root, task_id) {
        Ok(record) => {
            let activity: Vec<String> = record
                .get("activity")
                .and_then(toml::Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.get("kind")?.get("type")?.as_str())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            format!(
                "status = {:?}\nnew_attempt = {:?}\nnew_attempt_confirmed = {:?}\nworker_handoff = {:?}\nactivity = {activity:?}",
                record.get("status"),
                record.get("new_attempt"),
                record.get("new_attempt_confirmed"),
                record.get("worker_handoff"),
            )
        }
        Err(error) => format!("task record could not be read: {error:#}"),
    };
    format!("page: {page}\ntask:\n{task}")
}

fn read_task_record(root: &Path, task_id: &str) -> Result<toml::value::Table> {
    for file in toml_files(root)? {
        let raw = std::fs::read_to_string(&file)?;
        let Ok(document) = raw.parse::<toml::Value>() else {
            continue;
        };
        if let Some(record) = task_record(&document, task_id) {
            return Ok(record.clone());
        }
    }
    bail!("no persisted Task record for {task_id}")
}

fn mutate_task_record(
    root: &Path,
    task_id: &str,
    mutate: impl FnOnce(&mut toml::value::Table) -> Result<()>,
) -> Result<()> {
    for file in toml_files(root)? {
        let raw = std::fs::read_to_string(&file)?;
        let Ok(mut document) = raw.parse::<toml::Value>() else {
            continue;
        };
        let Some(record) = document
            .get_mut("tasks")
            .and_then(toml::Value::as_array_mut)
            .and_then(|tasks| {
                tasks
                    .iter_mut()
                    .find(|task| task.get("id").and_then(toml::Value::as_str) == Some(task_id))
            })
            .and_then(toml::Value::as_table_mut)
        else {
            continue;
        };
        mutate(record)?;
        std::fs::write(&file, toml::to_string(&document)?)?;
        return Ok(());
    }
    bail!("no persisted Task record for {task_id}")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_worker_starts_a_new_attempt_only_after_a_person_confirms() {
    let context = TestContext::new("worker_recovery_new_attempt").expect("harness setup");
    let result = new_attempt_journey(&context).await;
    context.finish(result);
}

async fn new_attempt_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    let block_dir = agent.block_agent_runs()?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "preserved-uncommitted.txt");
    context.set_child_env(fake_agent::BLOCK_DIR_VAR, block_dir.as_os_str());
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    // An interrupted Worker: its provider is stopped mid-run with uncommitted
    // output in the Task Checkout. The run's outcome is unknown.
    let session = context.start_session("new-attempt-interrupted").await?;
    let interrupted = async {
        let project_id = register_project(session.driver(), &repository).await?;
        let (task_id, title) =
            create_task(session.driver(), &project_id, "New attempt", &[]).await?;
        ui::invoke(
            session.driver(),
            "update_task_status",
            json!({ "taskId": task_id, "status": "in_progress" }),
        )
        .await?;
        let _ = await_status(session.driver(), &project_id, &task_id, &["in_progress"]).await?;
        for _ in 0..EXECUTION_DEADLINE.as_secs() {
            if !agent.blocked_pids()?.is_empty() {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        if agent.blocked_pids()?.is_empty() {
            bail!("the fake Worker never reached its deterministic blocked point");
        }
        let provider_pid = agent.blocked_pids()?[0];
        let listed = ui::invoke(
            session.driver(),
            "list_tasks",
            json!({ "projectId": project_id }),
        )
        .await?;
        let found = find_task(&listed, &task_id).context("interrupted Task disappeared")?;
        let worktree = found
            .get("worktree_path")
            .and_then(Value::as_str)
            .context("Task Checkout was not recorded")?
            .to_string();
        let branch = branch_name_of(&found)?;
        ui::invoke(
            session.driver(),
            "stop_task_execution",
            json!({ "taskId": task_id }),
        )
        .await?;
        let stopped_at = Instant::now();
        while agent.is_running(provider_pid) && stopped_at.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(POLL).await;
        }
        if agent.is_running(provider_pid) {
            bail!("the product's Stop returned but fake provider {provider_pid} remained alive");
        }
        Ok::<_, anyhow::Error>((project_id, task_id, title, worktree, branch, provider_pid))
    }
    .await;
    let (project_id, task_id, title, worktree, branch, first_pid) = context
        .close_session_with(session, "new-attempt-interrupted", interrupted)
        .await?;
    let before_tip = repository
        .branch_tip(&branch)?
        .context("Task branch disappeared on shutdown")?;

    // The decision is made in the drawer, from what it shows. Nothing starts
    // until the person confirms the exact attempt.
    let session = context.start_session("new-attempt-decision").await?;
    let outcome: Result<()> = async {
        // The stopped provider's termination is confirmed, but its output was
        // abandoned. That evidence does not resolve the separate durable resource
        // obligation. Resolve it through the existing Settings route, with the
        // exact hold disclosure and explicit residual-risk acknowledgement, before
        // authorizing the next attempt.
        navigation_stage(session.driver(), &project_id, &task_id, Step::RecoveryHold, async {
            ui::visible(session.driver(), "[data-testid=\"nav-settings\"]")
                .await?
                .click()
                .await?;
            let hold = ui::visible(
                session.driver(),
                "[data-testid^=\"resource-recovery-hold-\"]",
            )
            .await?;
            let hold_text = hold.prop("textContent").await?.unwrap_or_default();
            for fact in [&worktree, "output \"abandoned\"", "managed termination confirmed"] {
                if !hold_text.contains(fact) {
                    bail!("the recovery route omits {fact:?}: {hold_text}");
                }
            }
            driver_click(
                session.driver(),
                "[data-testid^=\"resource-recovery-acknowledge-\"]",
            )
            .await?;
            driver_click(
                session.driver(),
                "[data-testid^=\"resource-recovery-accept-\"]",
            )
            .await?;
            // The acceptance is asynchronous: the page lists the holds again only
            // after the backend has recorded it.
            await_no_resource_holds(session.driver()).await?;
            Ok(())
        })
        .await?;
        return_to_board(session.driver(), &project_id, &task_id).await?;
        let task = await_status(
            session.driver(),
            &project_id,
            &task_id,
            &["backlog", "error", "in_progress"],
        )
        .await?;
        let stage = task
            .get("worker_handoff")
            .and_then(|handoff| handoff.get("stage"))
            .and_then(|stage| stage.get("state"))
            .and_then(Value::as_str);
        if stage != Some("recovery_required") {
            bail!("the interrupted Worker was not held for recovery: {task}");
        }
        super::open_drawer(session.driver(), &task_id, &title).await?;
        let shown = ui::visible(
            session.driver(),
            "[data-testid=\"new-attempt-evidence\"]",
        )
        .await?
        .prop("textContent")
        .await?
        .unwrap_or_default();
        for fact in ["Interrupted run: 1", &branch, &worktree] {
            if !shown.contains(fact) {
                bail!("the new-attempt evidence omits {fact:?}: {shown}");
            }
        }
        let dirty = ui::visible(session.driver(), "[data-testid=\"new-attempt-dirty\"]")
            .await?
            .prop("textContent")
            .await?
            .unwrap_or_default();
        if !dirty.contains("preserved-uncommitted.txt") {
            bail!("the uncommitted work the attempt would commit is not shown: {dirty}");
        }
        let effects = ui::visible(session.driver(), "[data-testid=\"new-attempt-effects\"]")
            .await?
            .prop("textContent")
            .await?
            .unwrap_or_default();
        for warning in ["git add -A", "shell commands"] {
            if !effects.contains(warning) {
                bail!("the effects of starting omit {warning:?}: {effects}");
            }
        }
        if coding_runs(&agent)? != 1 {
            bail!("reading the evidence started a Worker");
        }

        // Confirmation is explicit: the confirmation opens, its acknowledgement is
        // required, and only then does the start button act.
        driver_click(session.driver(), "[data-testid=\"new-attempt-review\"]").await?;
        ui::visible(session.driver(), "[data-testid=\"new-attempt-confirm\"]").await?;
        driver_click(session.driver(), "[data-testid=\"new-attempt-acknowledge\"]").await?;
        record_new_attempt_answers(session.driver()).await?;
        driver_click(session.driver(), "[data-testid=\"new-attempt-start\"]").await?;

        let launched_at = Instant::now();
        let second_pid = loop {
            if let Some(pid) = agent.blocked_pids()?.into_iter().find(|pid| *pid != first_pid) {
                break pid;
            }
            if launched_at.elapsed() > EXECUTION_DEADLINE {
                let diagnostics = new_attempt_diagnostics(session.driver(), &root, &task_id).await;
                bail!("the new attempt never launched its provider\n{diagnostics}");
            }
            tokio::time::sleep(POLL).await;
        };
        let record = read_task_record(&root, &task_id)?;
        if record.get("new_attempt").is_some() {
            bail!("the authorization was not consumed by the start that launched");
        }
        let activity = record
            .get("activity")
            .and_then(toml::Value::as_array)
            .context("activity timeline is missing")?;
        let kinds: Vec<&str> = activity
            .iter()
            .filter_map(|entry| entry.get("kind")?.get("type")?.as_str())
            .collect();
        let runs_started_2 = activity
            .iter()
            .filter(|entry| {
                entry.get("kind").and_then(|k| k.get("type")).and_then(toml::Value::as_str)
                    == Some("run_started")
                    && entry.get("kind").and_then(|k| k.get("run")).and_then(toml::Value::as_integer)
                        == Some(2)
            })
            .count();
        if runs_started_2 != 1 || !kinds.contains(&"new_attempt_authorized") {
            bail!("the timeline does not show one authorization and one new run: {kinds:?}");
        }
        if repository.branch_tip(&branch)?.as_deref() != Some(before_tip.as_str()) {
            bail!("starting the new attempt changed the branch tip");
        }
        if std::fs::read_to_string(Path::new(&worktree).join("preserved-uncommitted.txt"))
            .ok()
            .as_deref()
            != Some(fake_agent::WORK_CONTENT)
        {
            bail!("starting the new attempt changed the preserved checkout");
        }
        if coding_runs(&agent)? != 2 {
            bail!("the new attempt did not launch exactly one new Worker");
        }

        ui::invoke(
            session.driver(),
            "stop_task_execution",
            json!({ "taskId": task_id }),
        )
        .await?;
        let stopped_at = Instant::now();
        while agent.is_running(second_pid) && stopped_at.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(POLL).await;
        }
        if agent.is_running(second_pid) {
            bail!("the product's Stop returned but the new attempt's provider remained alive");
        }
        Ok(())
    }
    .await;
    context
        .close_session_with(session, "new-attempt-decision", outcome)
        .await?;

    // A restart after the new run was stopped holds it for a person again and
    // launches nothing: the decision was consumed, and a new one is required.
    let session = context.start_session("new-attempt-restart").await?;
    let outcome: Result<()> = async {
        let task = await_status(
            session.driver(),
            &project_id,
            &task_id,
            &["backlog", "error", "in_progress"],
        )
        .await?;
        let handoff = task
            .get("worker_handoff")
            .context("the new attempt's handoff disappeared")?;
        if handoff.get("run").and_then(Value::as_u64) != Some(2)
            || handoff
                .get("stage")
                .and_then(|stage| stage.get("state"))
                .and_then(Value::as_str)
                != Some("recovery_required")
        {
            bail!("the stopped new attempt was not held for recovery after restart: {handoff}");
        }
        if coding_runs(&agent)? != 2 {
            bail!("restart launched a Worker that was not authorized");
        }
        navigation_stage(
            session.driver(),
            &project_id,
            &task_id,
            Step::ConfirmBoard,
            confirm_project_board(session.driver(), &project_id),
        )
        .await?;
        super::open_drawer(session.driver(), &task_id, &title).await?;
        ui::visible(session.driver(), "[data-testid=\"new-attempt-panel\"]").await?;
        Ok(())
    }
    .await;
    context
        .close_session_with(session, "new-attempt-restart", outcome)
        .await
}

async fn await_no_resource_holds(driver: &WebDriver) -> Result<()> {
    let started = Instant::now();
    while super::count(driver, "[data-testid^=\"resource-recovery-hold-\"]").await? != 0 {
        if started.elapsed() > RENDER_DEADLINE {
            bail!("Settings still lists a resource hold after its risk was accepted");
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// Select the Project in the rail and return to its board.
async fn return_to_board(driver: &WebDriver, project_id: &str, task_id: &str) -> Result<()> {
    navigation_stage(driver, project_id, task_id, Step::SelectProject, async {
        ui::visible(driver, &format!("[data-testid=\"rail-project-{project_id}\"]"))
            .await?
            .click()
            .await?;
        Ok(())
    })
    .await?;
    // The click leaves the pointer on the Project Rail, whose expanded overlay
    // covers the Sidebar; `open_nav` releases it before clicking.
    navigation_stage(
        driver,
        project_id,
        task_id,
        Step::OpenNav,
        open_nav(driver, "dashboard", KANBAN_BOARD),
    )
    .await?;
    navigation_stage(
        driver,
        project_id,
        task_id,
        Step::ConfirmBoard,
        confirm_project_board(driver, project_id),
    )
    .await
}

/// Negative control for [`return_to_board`]: the Dashboard click is swallowed,
/// so the board does not open. The failure must keep its cause, name the stage
/// in the published diagnostics, and leave a screenshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_board_that_does_not_open_is_reported_at_its_navigation_stage() {
    let context = TestContext::new("worker_recovery_blocked_board").expect("harness setup");
    let result = blocked_board_journey(&context).await;
    context.finish(result);
}

async fn blocked_board_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("blocked-board").await?;
    let mut ids = None;
    let outcome: Result<()> = async {
        let driver = session.driver();
        let project_id = register_project(driver, &repository).await?;
        let (task_id, _) = create_task(driver, &project_id, "Blocked board", &[]).await?;
        // A reload puts the new Project in the rail. Settings is then opened as
        // the recovery journey opens it.
        ui::refresh(driver).await?;
        ui::assert_frontend_is_real(driver).await?;
        driver_click(driver, "[data-testid=\"nav-settings\"]").await?;
        ui::visible(driver, "[data-testid^=\"settings-tab-\"]").await?;
        driver
            .execute(
                r#"window.addEventListener('click', (event) => {
                    if (event.target.closest('[data-testid="nav-dashboard"]')) {
                        event.stopImmediatePropagation();
                        event.preventDefault();
                    }
                }, true);"#,
                vec![],
            )
            .await?;
        ids = Some((project_id.clone(), task_id.clone()));
        return_to_board(driver, &project_id, &task_id).await
    }
    .await;
    // The expected navigation error must not hide a failed teardown, so closing
    // the session has to succeed before that error is examined.
    context
        .close_session(session, "blocked-board", &outcome)
        .await?;
    let Err(error) = outcome else {
        bail!("the board opened although its click was swallowed");
    };
    let Some((project_id, task_id)) = ids else {
        return Err(error);
    };

    if !format!("{error:#}").contains("did not render") {
        bail!("the navigation failure lost its original cause: {error:#}");
    }
    let artifacts = context.artifacts_dir();
    card_diagnostics::write_if_present(artifacts, &error)?;
    let written = std::fs::read_to_string(artifacts.join(card_diagnostics::FILE_NAME))?;
    let trail: Value = serde_json::from_str(&written)?;
    let page = &trail["page"];
    if trail["step"] != "open_nav"
        || page["board_present"] != false
        || page["settings_present"] != true
        || page["expected_project_in_rail"] != true
        || page["expected_project_selected"] != true
    {
        bail!("the diagnostics do not describe a board that did not open: {written}");
    }
    if written.contains(&project_id) || written.contains(&task_id) {
        bail!("the diagnostics copied an id: {written}");
    }
    let screenshot = std::fs::read(artifacts.join("blocked-board-screenshot.png"))
        .context("the failure left no screenshot")?;
    if !screenshot.starts_with(b"\x89PNG") {
        bail!("the failure screenshot is not a PNG");
    }
    Ok(())
}

/// Wait until the board is on screen and the rail marks this Project as the
/// selected one. The board renders only once its Tasks have loaded.
async fn confirm_project_board(driver: &WebDriver, project_id: &str) -> Result<()> {
    ui::visible(driver, KANBAN_BOARD)
        .await
        .context("the Task board is not open")?;
    ui::visible(driver, &format!("[data-testid=\"rail-project-{project_id}\"].active"))
        .await
        .context("the board's Project is not the selected one")?;
    Ok(())
}

/// The coding runs the fake provider has seen: runs that carried a prompt and
/// the Bash tool, as the ordinary coding Worker does.
fn coding_runs(agent: &FakeAgent) -> Result<usize> {
    Ok(agent_runs(agent)?
        .iter()
        .filter(|run| {
            run.is_coding_run()
        })
        .count())
}
