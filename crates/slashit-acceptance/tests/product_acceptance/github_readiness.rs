// SPDX-License-Identifier: MPL-2.0
//! GitHub readiness in Settings: what is missing is named, local work keeps
//! going, the official page opens without `gh`, and Check again re-verifies.
//!
//! Two journeys on the real rendered Settings page. The first has `gh` present
//! and scripts the repository's remote and the CLI's sign-in: no remote, a
//! remote that is not on GitHub, a signed-out CLI, an unreachable GitHub, then
//! ready. The second starts with no `gh` on the `PATH` at all, then puts one
//! there and checks again. A stand-in `xdg-open` records every address the
//! product opens, and the fake `gh` records every call, so neither a sign-in
//! nor an installation is ever started by the product.

use super::github_issue_link::{await_opened, install_url_opener};
use super::human_review::{click, install_fakes};
use super::*;
use slashit_acceptance::fake_agent::FakeAgent;
use slashit_acceptance::fake_gh;

const PANEL: &str = "[data-testid=\"github-availability\"]";
const STATE: &str = "[data-testid=\"github-availability-state\"]";
const HELP: &str = "[data-testid=\"github-availability-help\"]";
const RECHECK: &str = "[data-testid=\"github-availability-recheck\"]";

const GH_INSTALL_URL: &str = "https://cli.github.com/";
const GH_LOGIN_URL: &str = "https://cli.github.com/manual/gh_auth_login";

#[tokio::test(flavor = "multi_thread")]
async fn settings_names_each_github_prerequisite_while_local_work_stays_usable() {
    let context = TestContext::new("github_readiness").expect("harness setup");
    let outcome = present_journey(&context).await;
    context.finish(outcome);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_gh_settings_explains_opens_the_install_page_and_rechecks() {
    let context = TestContext::new("github_readiness_no_gh").expect("harness setup");
    let outcome = missing_journey(&context).await;
    context.finish(outcome);
}

async fn present_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    let opened = install_url_opener(context, &root, &agent)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let repo = repository.path_buf();

    let session = context.start_session("github-readiness").await?;
    let driver = session.driver();
    let outcome = async {
        ui::assert_frontend_is_real(driver).await?;
        let prerequisites = create_prerequisites(driver, &repository, "Readiness", "Never runs.").await?;
        open_settings(driver, &prerequisites.project_id).await?;

        // The fixture's own `origin` is a local bare repository: not GitHub.
        let text = await_state(driver, "NonGithubRemote").await?;
        expect_text(&text, "not on github.com")?;
        screenshot(driver, context, "non-github-remote").await?;

        // A repository without a remote.
        git_support::git_out(&repo, &["remote", "remove", "origin"])?;
        recheck(driver).await?;
        let text = await_state(driver, "NoRemote").await?;
        expect_text(&text, "no `origin` remote")?;
        screenshot(driver, context, "no-remote").await?;

        // A GitHub remote and a signed-in CLI.
        git_support::git_out(&repo, &["remote", "add", "origin", fake_gh::REPOSITORY_URL])?;
        recheck(driver).await?;
        await_state(driver, "Ready").await?;
        if count(driver, HELP).await? != 0 {
            bail!("a ready GitHub still offers an installation link");
        }

        // A CLI that is installed but signed out: guidance, a page that opens
        // without gh, and no sign-in started on the person's behalf.
        gh.script_auth_failure(Some(
            "You are not logged in to any GitHub hosts. To log in, run: gh auth login\n",
        ))?;
        recheck(driver).await?;
        let text = await_state(driver, "GhUnauthenticated").await?;
        expect_text(&text, "gh auth login")?;
        screenshot(driver, context, "unauthenticated").await?;
        click(driver, HELP, "the sign-in help link").await?;
        await_opened(&opened, GH_LOGIN_URL).await?;
        local_work_is_usable(driver, &prerequisites).await?;

        // GitHub cannot be reached.
        gh.script_auth_failure(Some("error connecting to api.github.com\n"))?;
        recheck(driver).await?;
        let text = await_state(driver, "NetworkUnavailable").await?;
        expect_text(&text, "could not be reached")?;

        // Back to ready after the person fixes it.
        gh.script_auth_failure(None)?;
        recheck(driver).await?;
        await_state(driver, "Ready").await?;

        if gh.invocations()?.iter().any(|args| args.first().map(String::as_str) == Some("auth") && args.get(1).map(String::as_str) == Some("login")) {
            bail!("the product started a GitHub sign-in");
        }
        if gh.create_attempts()? != 0 {
            bail!("checking GitHub readiness opened a pull request");
        }
        local_work_is_usable(driver, &prerequisites).await
    }
    .await;
    context.close_session(session, "github-readiness", &outcome).await?;
    outcome
}

async fn missing_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let agent = FakeAgent::install(&root)?;
    let opener = root.join("opener-bin");
    std::fs::create_dir_all(&opener)?;
    let log = root.join("opened-urls.txt");
    slashit_acceptance::fixture::write_executable(
        &opener.join("xdg-open"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n", log.display()),
    )?;
    let later = root.join("installed-later-bin");
    std::fs::create_dir_all(&later)?;
    let agent_bin = agent.executable().parent().context("the fake agent has no directory")?.to_path_buf();
    // The host PATH with every directory's `gh` hidden, whatever the machine
    // running this has installed, then the directory the "installation" uses.
    let host = std::env::join_paths(
        [opener, agent_bin].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
    )?;
    let hidden = slashit_acceptance::developer_tools::isolate_names(&host, &root.join("gh-hidden"), &["gh"])?;
    context.set_child_env(
        "PATH",
        std::env::join_paths(std::env::split_paths(&hidden).chain([later.clone()]))?,
    );
    context.set_child_env(slashit_acceptance::fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    let gh_dir = root.join("gh-invocations");
    std::fs::create_dir_all(&gh_dir)?;
    context.set_child_env(fake_gh::DIR_VAR, &gh_dir);

    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    git_support::git_out(&repository.path_buf(), &["remote", "set-url", "origin", fake_gh::REPOSITORY_URL])?;

    let session = context.start_session("github-readiness-no-gh").await?;
    let driver = session.driver();
    let outcome = async {
        ui::assert_frontend_is_real(driver).await?;
        let prerequisites = create_prerequisites(driver, &repository, "No gh", "Never runs.").await?;
        open_settings(driver, &prerequisites.project_id).await?;

        let text = await_state(driver, "GhMissing").await?;
        expect_text(&text, "Local work does not need it")?;
        expect_text(&text, GH_INSTALL_URL)?;
        if text.to_lowercase().contains("pacman") {
            bail!("the installation guidance is Arch-only: {text:?}");
        }
        screenshot(driver, context, "gh-missing").await?;
        local_work_is_usable(driver, &prerequisites).await?;

        // The official page opens in the browser without gh.
        click(driver, HELP, "the install page link").await?;
        await_opened(&log, GH_INSTALL_URL).await?;

        // Still missing after a recheck: the answer does not change by itself.
        recheck(driver).await?;
        await_state(driver, "GhMissing").await?;

        // The person installs gh, then checks again.
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("gh");
        std::os::unix::fs::symlink(&script, later.join("gh"))?;
        recheck(driver).await?;
        await_state(driver, "Ready").await?;
        local_work_is_usable(driver, &prerequisites).await
    }
    .await;
    context.close_session(session, "github-readiness-no-gh", &outcome).await?;
    outcome
}

async fn open_settings(driver: &WebDriver, project_id: &str) -> Result<()> {
    page(
        driver,
        "localStorage.setItem('slashit_current_page', 'settings'); \
         localStorage.setItem('slashit_selected_project', arguments[0]); return true;",
        vec![json!(project_id)],
    )
    .await?;
    ui::refresh(driver).await?;
    ui::assert_frontend_is_real(driver).await?;
    ui::visible(driver, PANEL).await.context("Settings shows no GitHub readiness panel")?;
    Ok(())
}

/// Request a recheck. A press on the disabled button (a check is running) is a
/// correct product no-op, so wait until the button accepts a press first. The
/// caller's state assertion stays a separate step.
async fn recheck(driver: &WebDriver) -> Result<()> {
    await_recheck_enabled(driver).await?;
    click(driver, RECHECK, "the Check again button").await
}

async fn await_recheck_enabled(driver: &WebDriver) -> Result<()> {
    ui::await_enabled("the Check again button", RENDER_DEADLINE, POLL, || async {
        let reading = page(
            driver,
            "const b = document.querySelector(arguments[0]); \
             return b ? { shown: true, enabled: !b.disabled, label: b.textContent } : { shown: false, enabled: false, label: '' };",
            vec![Value::String(RECHECK.to_string())],
        )
        .await?;
        Ok(ui::ControlReading {
            label: reading["label"].as_str().unwrap_or_default().to_string(),
            shown: reading["shown"].as_bool().unwrap_or(false),
            enabled: reading["enabled"].as_bool().unwrap_or(false),
            context: String::new(),
        })
    })
    .await
    .map(|_| ())
}

/// Wait for the panel to settle on `state`; returns the panel's text.
async fn await_state(driver: &WebDriver, state: &str) -> Result<String> {
    let started = Instant::now();
    loop {
        let shown = page(
            driver,
            "const s = document.querySelector(arguments[0]); \
             return s ? s.getAttribute('data-state') : null;",
            vec![Value::String(STATE.to_string())],
        )
        .await?;
        if shown.as_str() == Some(state) {
            return Ok(text_of(driver, PANEL).await?.unwrap_or_default());
        }
        if started.elapsed() > RENDER_DEADLINE {
            let text = text_of(driver, PANEL).await?.unwrap_or_default();
            bail!("GitHub readiness never reached {state}; the panel shows {shown:?}: {text:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

fn expect_text(text: &str, wanted: &str) -> Result<()> {
    if !text.contains(wanted) {
        bail!("the panel does not say {wanted:?}: {text:?}");
    }
    Ok(())
}

/// The Project's board and its Task open through the rendered UI, Settings
/// opens again, and the Task is still in the backlog.
async fn local_work_is_usable(driver: &WebDriver, prerequisites: &Prerequisites) -> Result<()> {
    page(driver, "localStorage.setItem('slashit_current_page', 'dashboard'); return true;", vec![]).await?;
    ui::refresh(driver).await?;
    ui::assert_frontend_is_real(driver).await?;
    open_drawer(driver, &prerequisites.task_id, &prerequisites.title)
        .await
        .context("the Task does not open from the Project board")?;
    open_settings(driver, &prerequisites.project_id).await?;
    let listed = ui::invoke(driver, "list_tasks", json!({ "projectId": prerequisites.project_id })).await?;
    let task = find_task(&listed, &prerequisites.task_id).context("the Task is no longer listed")?;
    if status_of(&task) != Some("backlog") {
        bail!("the Task left the backlog: {:?}", status_of(&task));
    }
    Ok(())
}

async fn screenshot(driver: &WebDriver, context: &TestContext, name: &str) -> Result<()> {
    let path = context.artifacts_dir().join(format!("github-readiness-{name}.png"));
    driver.screenshot(&path).await.with_context(|| format!("screenshot {}", path.display()))
}
