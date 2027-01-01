// SPDX-License-Identifier: MPL-2.0
//! Loss of the window's renderer, in the real application with running work.
//!
//! A pull request is approved and opened and a Conversation message submitted,
//! then an agent run and a terminal's shell are left live. An ordinary refresh
//! shows what a reloaded page reads back. Then the web process of this
//! journey's own application is killed. The first loss reloads the window,
//! which attaches to the terminal again; the second is left alone and raises
//! the native notice. Neither repeats anything.
//!
//! WebKitWebDriver deletes its session when a web process dies, so from the
//! first kill on, everything is read from disk and from the display.

use super::*;
use super::conversations::{await_conversation_idle, open_conversations, open_nav, submit_message};
use super::human_review::{approve_and_open_the_pull_request, install_fakes, persisted_review};
use super::task_runs::create_task;
use slashit_acceptance::fake_gh::FakeGh;
use slashit_acceptance::process::{self, ProcessInfo};

const NEW_TERMINAL: &str = "[data-testid=\"new-terminal-button\"]";
const CLOSE_TERMINAL: &str = "[data-testid=\"terminal-close\"]";
const MESSAGE: &str = "what is running right now";
const NOTICE_TITLE: &str = "the desktop view stopped";
/// Longer than the application gives its reload before reporting it stalled.
const PAST_RELOAD_TIMEOUT: Duration = Duration::from_secs(35);

/// Records each shell that starts, so a second one would be counted.
const COUNTING_SHELL: &str =
    "#!/bin/sh\necho $$ >> \"$SHELL_STARTS\"\nwhile :; do sleep 1; done\n";

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_renderer_reloads_once_keeps_live_work_and_repeats_nothing() {
    let context = TestContext::new("reload_continuity").expect("harness setup");
    let outcome = journey(&context).await;
    context.finish(outcome);
}

/// Everything the journey's actions leave behind, read without the window.
#[derive(Debug, PartialEq)]
struct Effects {
    agent_runs: usize,
    pull_request_creations: usize,
    github_posts: usize,
    approvals: Vec<(String, Option<String>)>,
    pushed_tip: Option<String>,
    conversation_files: Vec<(PathBuf, Vec<u8>)>,
    shell_starts: Vec<String>,
    task_statuses: [String; 2],
}

struct Work<'a> {
    agent: FakeAgent,
    gh: FakeGh,
    repository: GitFixture,
    root: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    starts: PathBuf,
    context: &'a TestContext,
}

async fn journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    let release = agent.block_agent_runs()?;
    context.set_child_env(fake_agent::BLOCK_DIR_VAR, &release);
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "renderer-loss.txt");
    let shell = root.join("counting-shell.sh");
    slashit_acceptance::fixture::write_executable(&shell, COUNTING_SHELL)?;
    let starts = root.join("shell-starts");
    context.set_child_env("SHELL", shell.as_os_str().to_os_string());
    context.set_child_env("SHELL_STARTS", starts.as_os_str().to_os_string());
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let work = Work {
        agent,
        gh,
        repository,
        root,
        config_home: context.state().config_home(),
        data_home: context.state().data_home(),
        starts,
        context,
    };
    let session = context.start_session("renderer-loss").await?;
    let outcome = lose_the_renderer_twice(session.driver(), &work).await;
    // A blocked run outlives the application; let it end either way.
    let _ = work.agent.release_blocked_runs();
    context.close_session_with(session, "renderer-loss", outcome).await
}

async fn lose_the_renderer_twice(driver: &WebDriver, work: &Work<'_>) -> Result<()> {
    // --- Actions a replay would repeat --------------------------------------
    // Every run blocks in this session; these are let go as they appear.
    let release_runs = async {
        loop {
            work.agent.release_blocked_runs()?;
            tokio::time::sleep(POLL).await;
        }
    };
    let act = async {
        let (executed, _) =
            approve_and_open_the_pull_request(driver, &work.agent, &work.gh, &work.repository).await?;
        open_conversations(driver, &executed.project_id).await?;
        submit_message(driver, MESSAGE).await?;
        await_conversation_idle(driver, &executed.project_id, 2).await?;
        Ok::<_, anyhow::Error>(executed)
    };
    let released: Result<std::convert::Infallible> = tokio::select! {
        executed = act => return live_work_then_losses(driver, work, executed?).await,
        released = release_runs => released,
    };
    match released? {}
}

async fn live_work_then_losses(driver: &WebDriver, work: &Work<'_>, executed: ExecutedTask) -> Result<()> {
    let project_id = &executed.project_id;
    // --- Live work ----------------------------------------------------------
    let (task_id, title) = create_task(driver, project_id, "Renderer loss", &[]).await?;
    ui::invoke(
        driver,
        "reorder_task",
        json!({ "taskId": task_id, "newStatus": "queue", "newPosition": 0, "expectedStatus": "backlog" }),
    )
    .await?;
    ui::invoke(driver, "run_queued_task", json!({ "taskId": task_id, "expectedStatus": "queue" })).await?;
    let agent_pid = await_one_blocked_agent(&work.agent).await?;
    let tasks = [executed.id.as_str(), task_id.as_str()];

    // The board a reloaded page reads back.
    open_nav(driver, "dashboard", "main").await?;
    open_board(driver, project_id).await?;
    assert_card_in_column(driver, "[data-testid=\"column-inprogress\"]", &title).await?;
    assert_card_in_column(driver, "[data-testid=\"column-prcreated\"]", &executed.title).await?;
    ui::refresh(driver).await.context("could not reload the application window")?;
    ui::assert_frontend_is_real(driver).await?;

    open_nav(driver, "agent", NEW_TERMINAL).await?;
    ui::visible(driver, NEW_TERMINAL).await?
        .click().await.context("could not create a terminal")?;
    // The shell starts before its session is listed, so wait for both.
    let started = Instant::now();
    let session_id = loop {
        let mut sessions = session_ids(driver).await?;
        let shells = shell_starts(&work.starts);
        if sessions.len() == 1 && shells.len() == 1 {
            break sessions.remove(0);
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("expected one terminal session and one shell, found {sessions:?} and {shells:?}");
        }
        tokio::time::sleep(POLL).await;
    };
    let shell_pid: u32 = shell_starts(&work.starts)[0].parse().context("the shell's process id")?;
    let before = effects(work, &executed, tasks)?;
    if before.pull_request_creations != 1 {
        bail!("expected one pull request, found {}", before.pull_request_creations);
    }

    ui::refresh(driver).await.context("could not reload the application window")?;
    ui::assert_frontend_is_real(driver).await?;
    ui::assert_absent(driver, "#boot-screen").await?;
    ui::visible(driver, CLOSE_TERMINAL).await
        .context("the reloaded page does not show the running terminal")?;
    if session_ids(driver).await? != [session_id.clone()] {
        bail!("the refresh changed the terminal sessions");
    }

    // --- First loss: one reload ---------------------------------------------
    let attached = await_attached(work, &session_id, None).await?;
    let lost_at = Instant::now();
    let renderer = await_renderer(work, None).await?;
    kill_renderer(&renderer)?;
    let events = await_losses(work, 1).await?;
    if events[0]["recovery"] != "reload" {
        bail!("the first loss was not answered with a reload: {}", events[0]);
    }
    let replacement = await_renderer(work, Some(&renderer)).await?;
    await_attached(work, &session_id, Some(&attached))
        .await
        .context("the reload brought back no page that attached to the terminal")?;
    // Past the reload's deadline: a frontend that was not reported ready would
    // have raised the notice by now.
    tokio::time::sleep(PAST_RELOAD_TIMEOUT.saturating_sub(lost_at.elapsed())).await;
    if notice_is_shown()? {
        bail!("a notice was raised although the reload brought the window back");
    }
    assert_unchanged(work, &executed, tasks, &before, agent_pid, shell_pid)?;

    // --- Second loss: the notice, and no reload -----------------------------
    kill_renderer(&replacement)?;
    let events = await_losses(work, 2).await?;
    let second = &events[1];
    if second["recovery"] != "none"
        || second["backend"]["ipc"] != "responsive"
        || second["backend"]["agent_runs"] != 1
        || second["backend"]["terminal_sessions"] != 1
    {
        bail!("the second loss was not reported with the backend's live work: {second}");
    }
    let started = Instant::now();
    while !notice_is_shown()? {
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("the second loss showed no native notice");
        }
        tokio::time::sleep(POLL).await;
    }
    tokio::time::sleep(RESTART_WINDOW).await;
    assert_unchanged(work, &executed, tasks, &before, agent_pid, shell_pid)?;
    let events = losses(work)?;
    if events.len() != 2 {
        bail!("expected two recorded losses, found {events:?}");
    }
    Ok(())
}

/// When a page last attached to the terminal, as the backend persisted it.
/// Waits for a value other than `previous`.
async fn await_attached(work: &Work<'_>, session_id: &str, previous: Option<&str>) -> Result<String> {
    let started = Instant::now();
    loop {
        let mut files = Vec::new();
        collect_files(&work.data_home, &mut files)?;
        let attached = files.iter().find_map(|(_, content)| {
            let text = String::from_utf8_lossy(content);
            let session = text.split("[[sessions]]").find(|s| s.contains(session_id))?;
            let line = session.lines().find(|line| line.starts_with("last_attached_at"))?;
            Some(line.to_string())
        });
        if let Some(attached) = attached {
            if previous != Some(attached.as_str()) {
                return Ok(attached);
            }
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("no new attach to terminal {session_id} was recorded after {previous:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

fn effects(work: &Work<'_>, executed: &ExecutedTask, tasks: [&str; 2]) -> Result<Effects> {
    let branch = work
        .gh
        .invocations()?
        .iter()
        .find_map(|args| {
            let head = args.iter().position(|arg| arg == "--head")?;
            args.get(head + 1).cloned()
        })
        .context("gh was never given a head branch")?;
    let mut conversation_files = Vec::new();
    collect_files(&work.data_home, &mut conversation_files)?;
    conversation_files.retain(|(path, _)| path.to_string_lossy().contains("conversation"));
    conversation_files.sort();
    if !conversation_files
        .iter()
        .any(|(_, content)| String::from_utf8_lossy(content).contains(MESSAGE))
    {
        bail!("no stored Conversation holds the submitted message");
    }
    Ok(Effects {
        agent_runs: agent_runs(&work.agent)?.len(),
        pull_request_creations: work.gh.create_attempts()?,
        github_posts: work.gh.posts()?.len(),
        approvals: persisted_review(&work.root, &executed.id)?.entries,
        pushed_tip: work.repository.origin_tip(&branch)?,
        conversation_files,
        shell_starts: shell_starts(&work.starts),
        task_statuses: [
            persisted_review(&work.root, tasks[0])?.status,
            persisted_review(&work.root, tasks[1])?.status,
        ],
    })
}

/// The files under `dir`. The application is still writing there, so an entry
/// that is gone by the time it is read, such as a temporary file, is left out.
fn collect_files(dir: &Path, found: &mut Vec<(PathBuf, Vec<u8>)>) -> Result<()> {
    let Some(entries) = unless_vanished(std::fs::read_dir(dir))? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let Some(kind) = unless_vanished(entry.file_type())? else {
            continue;
        };
        if kind.is_dir() {
            collect_files(&entry.path(), found)?;
        } else if kind.is_file() {
            if let Some(content) = unless_vanished(std::fs::read(entry.path()))? {
                found.push((entry.path(), content));
            }
        }
    }
    Ok(())
}

fn unless_vanished<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn assert_unchanged(
    work: &Work<'_>,
    executed: &ExecutedTask,
    tasks: [&str; 2],
    before: &Effects,
    agent_pid: u32,
    shell_pid: u32,
) -> Result<()> {
    let after = effects(work, executed, tasks)?;
    if after != *before {
        bail!("losing the renderer changed what had been done: {before:?}, then {after:?}");
    }
    if !work.agent.is_running(agent_pid) {
        bail!("the agent run did not survive the loss");
    }
    if !Path::new(&format!("/proc/{shell_pid}")).exists() {
        bail!("the terminal's shell did not survive the loss");
    }
    Ok(())
}

/// The web processes of this journey's application, found by its own private
/// configuration directory, so no other instance's process can match.
fn renderers(work: &Work<'_>) -> Vec<ProcessInfo> {
    // No process group is negative, so only the environment can match.
    let mut found = process::snapshot(-1, &work.config_home);
    found.retain(|p| p.role == "renderer" && p.state != 'Z');
    found
}

/// Waits for exactly one web process that is not `previous`.
async fn await_renderer(work: &Work<'_>, previous: Option<&ProcessInfo>) -> Result<ProcessInfo> {
    let started = Instant::now();
    loop {
        let found = renderers(work);
        if let [only] = found.as_slice() {
            if previous.is_none_or(|old| (old.pid, old.started) != (only.pid, only.started)) {
                return Ok(only.clone());
            }
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("expected one new web process for this application, found {found:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

fn kill_renderer(renderer: &ProcessInfo) -> Result<()> {
    let status = std::process::Command::new("kill")
        .args(["-KILL", &renderer.pid.to_string()])
        .status()
        .context("could not run kill")?;
    if !status.success() {
        bail!("could not kill the web process {}", renderer.pid);
    }
    Ok(())
}

/// What the application recorded in its renderer log.
fn losses(work: &Work<'_>) -> Result<Vec<Value>> {
    let log = work.context.state().data_home().join("slashit-app/logs/renderer.jsonl");
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).context("a renderer log line is not JSON"))
        .collect()
}

async fn await_losses(work: &Work<'_>, count: usize) -> Result<Vec<Value>> {
    let started = Instant::now();
    loop {
        let events = losses(work)?;
        if events.len() >= count {
            return Ok(events);
        }
        if started.elapsed() > ui::ELEMENT_TIMEOUT {
            bail!("expected {count} recorded renderer losses, found {events:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether the native notice is on this run's display. WebDriver cannot see it.
fn notice_is_shown() -> Result<bool> {
    let found = std::process::Command::new("xdotool")
        .args(["search", "--name", NOTICE_TITLE])
        .output()
        .context("could not run xdotool, which finds the native notice")?;
    Ok(found.status.success())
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
