// SPDX-License-Identifier: MPL-2.0
//! Human Review as a decision point: approving (with and without a pull
//! request), requesting changes, and closing a task without merging it.
//!
//! Every decision is made by clicking the drawer or the board, the way a
//! person makes it. What each journey then holds the product to is read from
//! three places that cannot vouch for each other: the product's own
//! `list_tasks`, the task file on disk (and again after a restart), and the
//! external programs and repositories it acted on -- the prompt the fake agent
//! received, the pull requests the fake `gh` opened, and the refs in git.

use super::*;
use slashit_acceptance::fake_gh::{self, FakeGh};
use thirtyfour::Key;

pub(super) const HR_PANEL: &str = "[data-testid=\"human-review\"]";
pub(super) const HR_APPROVE: &str = "[data-testid=\"human-review-approve\"]";
pub(super) const HR_REQUEST_CHANGES: &str = "[data-testid=\"human-review-request-changes\"]";
pub(super) const HR_FEEDBACK: &str = "[data-testid=\"human-review-feedback\"]";
pub(super) const HR_SEND_FEEDBACK: &str = "[data-testid=\"human-review-send-feedback\"]";
pub(super) const HR_APPROVED: &str = "[data-testid=\"human-review-approved\"]";
pub(super) const HR_DELIVERY: &str = "[data-testid=\"human-review-delivery\"]";
const HR_PR_ERROR: &str = "[data-testid=\"human-review-pr-error\"]";
pub(super) const HR_RETRY_PR: &str = "[data-testid=\"human-review-retry-pr\"]";
const HR_PR_LINK: &str = "[data-testid=\"human-review-pr-link\"]";
const HR_ITERATION: &str = "[data-testid=\"human-review-iteration\"]";
const HR_HISTORY_ENTRY: &str = "[data-testid=\"human-review-history-entry\"]";
const HR_APPROVAL_STALE: &str = "[data-testid=\"human-review-approval-stale\"]";
const HR_APPROVE_AGAIN: &str = "[data-testid=\"human-review-approve-again\"]";
const DRAWER_REVIEW_VERDICT: &str = "[data-testid=\"task-drawer-review-verdict\"]";
const CLOSE_DIALOG: &str = "[data-testid=\"close-without-merge-dialog\"]";
const CLOSE_CONSEQUENCES: &str = "[data-testid=\"close-without-merge-consequences\"]";
const CLOSE_CANCEL: &str = "[data-testid=\"close-without-merge-cancel\"]";
const CLOSE_CONFIRM: &str = "[data-testid=\"close-without-merge-confirm\"]";
const CLOSE_ERROR: &str = "[data-testid=\"close-without-merge-error\"]";
const HR_COMPLETE_LOCALLY: &str = "[data-testid=\"human-review-complete-locally\"]";
const HR_COMPLETE_CONFIRM_BOX: &str = "[data-testid=\"human-review-complete-locally-confirm\"]";
const HR_COMPLETE_CONSEQUENCES: &str = "[data-testid=\"human-review-complete-locally-consequences\"]";
const HR_COMPLETE_CONFIRM: &str = "[data-testid=\"human-review-complete-locally-confirm-button\"]";
const HR_COMPLETE_CANCEL: &str = "[data-testid=\"human-review-complete-locally-cancel\"]";
const HR_ERROR: &str = "[data-testid=\"human-review-error\"]";
const CARD_SYNC_PR: &str = "[data-testid=\"task-card-sync-pr\"]";
const PR_CREATED_COLUMN: &str = "[data-testid=\"column-prcreated\"]";

/// The lines the coding prompt fences each piece of feedback with
/// (`queue::prompt` in the backend).
const FEEDBACK_BEGIN: &str = "----- BEGIN HUMAN REVIEW FEEDBACK -----";
const FEEDBACK_END: &str = "----- END HUMAN REVIEW FEEDBACK -----";

/// Lower case on purpose: WebDriver's typed text must come out exactly as
/// written, and nothing here depends on a modifier key.
pub(super) const FEEDBACK: &str = "count blank lines separately and keep the output format (review-feedback-7f3a)";

impl GitFixture {
    /// Make `origin` read as a GitHub repository, to `git remote get-url` and
    /// to `gh`, while every push still lands in the local bare repository
    /// beside the fixture. Nothing ever fetches from `origin`.
    pub(super) fn point_origin_at_github(&self) -> Result<()> {
        let push_url = self.origin_path()?;
        let push_url = push_url.to_str().context("the origin path is not UTF-8")?;
        git(&self.path, &["remote", "set-url", "origin", fake_gh::REPOSITORY_URL])?;
        git(&self.path, &["remote", "set-url", "--push", "origin", push_url])
    }

    /// Makes `origin` an scp-style GitHub address that SlashIt reads as GitHub,
    /// while fetches and listings reach the local bare repository through the
    /// `ssh` stand-in in `fixtures/ssh-to-local-origin`, the same arrangement
    /// `stacked_tasks` uses. A delivery check needs to fetch the pull request's
    /// branch, which an address rewrite would hide from the product's own
    /// reading of `origin`.
    pub(super) fn serve_github_from_origin(&self) -> Result<()> {
        let origin = self.origin_path()?.to_str().context("the origin path is not UTF-8")?;
        let shim = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("ssh-to-local-origin");
        let shim = shim.to_str().context("the ssh stand-in's path is not UTF-8")?;
        git(&self.path, &["remote", "set-url", "origin", "git@github.com:slashit-acceptance/fixture.git"])?;
        git(&self.path, &["config", "core.sshCommand", &format!("'{shim}' '{origin}'")])
    }

    fn origin_path(&self) -> Result<&Path> {
        self.origin
            .as_deref()
            .context("this fixture was created without an origin")
    }

    /// What `branch` points at in the bare `origin`, if it is there at all.
    pub(super) fn origin_tip(&self, branch: &str) -> Result<Option<String>> {
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(self.origin_path()?)
            .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .with_context(|| format!("could not resolve {branch} in origin"))?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_string()))
    }
}

/// The fake agent and the fake `gh`, both on the application's `PATH`.
pub(super) fn install_fakes(context: &TestContext, root: &Path) -> Result<(FakeAgent, FakeGh)> {
    let agent = FakeAgent::install(root)?;
    let gh = FakeGh::install(root, &agent)?;
    context.set_child_env("PATH", agent.path_value());
    context.set_child_env(fake_agent::MARKER_DIR_VAR, agent.marker_dir());
    context.set_child_env(fake_gh::DIR_VAR, gh.dir());
    start_on_the_legacy_auto_placement(&context.state().config_file())?;
    Ok((agent, gh))
}

pub(super) async fn read_task(driver: &WebDriver, executed: &ExecutedTask) -> Result<Value> {
    let listed = ui::invoke(driver, "list_tasks", json!({ "projectId": executed.project_id })).await?;
    find_task(&listed, &executed.id).with_context(|| format!("the product no longer lists {}", executed.id))
}

fn branch_of(task: &Value) -> Result<String> {
    Ok(task
        .get("branch_name")
        .and_then(Value::as_str)
        .context("the task records no branch")?
        .to_string())
}

/// `(decision, feedback)` for every review entry, oldest first.
fn review_entries(task: &Value) -> Vec<(String, Option<String>)> {
    task.pointer("/human_review/entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    (
                        e.get("decision").and_then(Value::as_str).unwrap_or_default().to_string(),
                        e.get("feedback").and_then(Value::as_str).map(str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Each decision with the commit it recorded, oldest first: the approval record
/// as the product persists it.
fn approval_record(task: &Value) -> Vec<(String, Option<String>)> {
    task.pointer("/human_review/entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    (
                        e.get("decision").and_then(Value::as_str).unwrap_or_default().to_string(),
                        e.get("approved_tip").and_then(Value::as_str).map(str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What the task file holds for one task's review.
pub(super) struct PersistedReview {
    pub(super) status: String,
    description: Option<String>,
    /// `(decision, feedback)`, oldest first.
    pub(super) entries: Vec<(String, Option<String>)>,
    pub(super) pr_error: Option<String>,
}

/// The same record, as the task file holds it.
pub(super) fn persisted_review(root: &Path, task_id: &str) -> Result<PersistedReview> {
    for file in toml_files(root)? {
        let Ok(contents) = std::fs::read_to_string(&file) else { continue };
        let Ok(document) = contents.parse::<toml::Value>() else { continue };
        let Some(record) = task_record(&document, task_id) else { continue };
        let status = record.get("status").and_then(toml::Value::as_str).unwrap_or_default().to_string();
        let description = record.get("description").and_then(toml::Value::as_str).map(str::to_string);
        let review = record.get("human_review");
        let entries = review
            .and_then(|r| r.get("entries"))
            .and_then(toml::Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        (
                            e.get("decision").and_then(toml::Value::as_str).unwrap_or_default().to_string(),
                            e.get("feedback").and_then(toml::Value::as_str).map(str::to_string),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let pr_error = review
            .and_then(|r| r.get("pr_error"))
            .and_then(toml::Value::as_str)
            .map(str::to_string);
        return Ok(PersistedReview { status, description, entries, pr_error });
    }
    bail!("no task file under {} holds task {task_id}", root.display())
}

/// Wait until the product reports the task with `accept` true of it.
pub(super) async fn await_task(
    driver: &WebDriver,
    executed: &ExecutedTask,
    what: &str,
    accept: impl Fn(&Value) -> bool,
) -> Result<Value> {
    let started = Instant::now();
    loop {
        let task = read_task(driver, executed).await?;
        if accept(&task) {
            return Ok(task);
        }
        if started.elapsed() > EXECUTION_DEADLINE {
            bail!("the task never reached {what}; it is now {task}");
        }
        tokio::time::sleep(POLL).await;
    }
}

pub(super) async fn attribute(driver: &WebDriver, selector: &str, name: &str) -> Result<Option<String>> {
    Ok(ui::visible(driver, selector).await?.attr(name).await?)
}

pub(super) async fn click(driver: &WebDriver, selector: &str, what: &str) -> Result<()> {
    // A press can land on an element the page has just re-rendered (the drawer
    // and its dialog are replaced as state arrives). Such a press is retried
    // against a fresh query, bounded by the element deadline, rather than failed.
    let started = Instant::now();
    loop {
        let element = ui::visible(driver, selector)
            .await
            .with_context(|| format!("{what} is not offered"))?;
        match ui::click(&element, selector).await {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(
                    error.as_inner(),
                    thirtyfour::error::WebDriverErrorInner::StaleElementReference(_)
                ) && started.elapsed() < ui::ELEMENT_TIMEOUT =>
            {
                continue;
            }
            Err(error) => return Err(error).with_context(|| format!("could not press {what}")),
        }
    }
}

/// The window property the Human Review panel reads to hold its coverage
/// cadence (`src/components/task_review.rs`): while it is set the panel asks
/// nothing on the cadence and publishes no answer, so what a person is shown
/// is frozen. Held for exactly the one step of [`changes_scope`] that needs the
/// panel not to learn a branch move on its own, so that step's refusal is
/// proven rather than raced against. It is page-scoped, so a reload clears it.
const COVERAGE_POLL_HOLD: &str = "__slashitCoveragePollHold";

async fn hold_coverage_poll(driver: &WebDriver) -> Result<()> {
    page(
        driver,
        "window[arguments[0]] = true; return true;",
        vec![Value::String(COVERAGE_POLL_HOLD.to_owned())],
    )
    .await?;
    if page(
        driver,
        "return window[arguments[0]] === true;",
        vec![Value::String(COVERAGE_POLL_HOLD.to_owned())],
    )
    .await?
        != Value::Bool(true)
    {
        bail!("the coverage cadence could not be held");
    }
    Ok(())
}

async fn release_coverage_poll(driver: &WebDriver) -> Result<()> {
    page(
        driver,
        "delete window[arguments[0]]; return true;",
        vec![Value::String(COVERAGE_POLL_HOLD.to_owned())],
    )
    .await?;
    Ok(())
}

/// Wait until an approval control is shown and enabled, and return its label.
///
/// The label is not readiness: the controls stay disabled until the commit to
/// approve is read, so a click on a label that already reads right does
/// nothing. Read the control's state, not only its text.
pub(super) async fn await_approval(driver: &WebDriver, selector: &str, what: &str) -> Result<String> {
    slashit_acceptance::ui::await_enabled(what, EXECUTION_DEADLINE, POLL, || approval_reading(driver, selector)).await
}

async fn approval_reading(driver: &WebDriver, selector: &str) -> Result<slashit_acceptance::ui::ControlReading> {
    // One read of the page, so a re-rendered button cannot fail the wait with a
    // stale element between its fields.
    let reading = page(
        driver,
        "const c = document.querySelector(arguments[0]);
         const text = (s) => { const e = document.querySelector(s); return e ? e.textContent : null; };
         return {
            label: c ? c.textContent : '',
            shown: !!c && c.getClientRects().length > 0,
            enabled: !!c && !c.disabled,
            commit: text(arguments[1]),
            commitError: text(arguments[2]),
            actionError: text(arguments[3]),
         };",
        vec![
            Value::String(selector.to_owned()),
            Value::String("[data-testid=\"human-review-approval-commit\"]".to_owned()),
            Value::String("[data-testid=\"human-review-commit-error\"]".to_owned()),
            Value::String(HR_ERROR.to_owned()),
        ],
    )
    .await?;
    let field = |name: &str| reading.get(name).cloned().unwrap_or(Value::Null);
    // Page text can be a long backend error; a failure report must stay short.
    let bounded = |name: &str| {
        let text = field(name).to_string();
        if text.chars().count() > 300 {
            format!("{}...", text.chars().take(300).collect::<String>())
        } else {
            text
        }
    };
    Ok(slashit_acceptance::ui::ControlReading {
        label: field("label").as_str().unwrap_or_default().to_owned(),
        shown: field("shown").as_bool().unwrap_or(false),
        enabled: field("enabled").as_bool().unwrap_or(false),
        context: format!(
            "Commit shown: {}. Commit error: {}. Action error: {}.",
            bounded("commit"),
            bounded("commitError"),
            bounded("actionError")
        ),
    })
}

async fn await_gone(driver: &WebDriver, selector: &str, what: &str) -> Result<()> {
    let started = Instant::now();
    while count(driver, selector).await? != 0 {
        if started.elapsed() > RENDER_DEADLINE {
            bail!("{what} is still shown");
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// Saves a PNG of the window to `SLASHIT_HUMAN_REVIEW_SCREENSHOT_DIR/<name>.png`
/// when that variable is set, as visual evidence. It asserts nothing and does
/// nothing when the variable is unset.
async fn capture_evidence(driver: &WebDriver, name: &str) -> Result<()> {
    let Some(dir) = std::env::var_os("SLASHIT_HUMAN_REVIEW_SCREENSHOT_DIR") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    driver
        .screenshot(&dir.join(format!("{name}.png")))
        .await
        .with_context(|| format!("could not save the screenshot {name}"))
}

/// Waits until the approved status says `expected`. The panel reaches
/// `current` only after its own read of the branch, so a check made right after
/// the approval would read the answer from before it.
async fn await_data_approval(driver: &WebDriver, expected: &str, what: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let found = attribute(driver, HR_APPROVED, "data-approval").await?;
        if found.as_deref() == Some(expected) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("{what}: the approved status is {found:?}, not {expected:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

pub(super) async fn open_reviewed_drawer(driver: &WebDriver, executed: &ExecutedTask) -> Result<()> {
    open_drawer(driver, &executed.id, &executed.title).await?;
    ui::visible(driver, HR_PANEL).await.context("the drawer shows no Human Review section")?;
    Ok(())
}

/// Opens the reviewed drawer and then its Changes view, the way a person
/// approves: Human Review opens to an overview, and approval waits for the
/// reviewed commit to be on screen.
pub(super) async fn open_reviewed_drawer_to_approve(driver: &WebDriver, executed: &ExecutedTask) -> Result<()> {
    open_reviewed_drawer(driver, executed).await?;
    view_changes_to_approve(driver).await
}

/// Opens the Changes view of a drawer that is already open on its overview,
/// the step a person takes before approving. Approval waits for the reviewed
/// commit to be on screen, so a drawer that was re-reviewed needs this again.
pub(super) async fn view_changes_to_approve(driver: &WebDriver) -> Result<()> {
    click(driver, HR_VIEW_CHANGES, "View Changes").await?;
    ui::visible(driver, DRAWER_CHANGES).await.context("the Changes view did not open")?;
    Ok(())
}

// --- Journey A ----------------------------------------------------------------

/// Approve & Create PR: the approval is recorded, the existing pull request
/// flow opens the pull request for the task's own branch, the task reaches
/// PR Created, and after a restart the drawer still says both.
#[tokio::test(flavor = "multi_thread")]
async fn approving_a_task_opens_its_pull_request_and_the_decision_survives_a_restart() {
    let context = TestContext::new("human_review_approve").expect("harness setup");
    let outcome = approve_journey(&context).await;
    context.finish(outcome);
}

async fn approve_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    // Real work, so a real AI review runs and the drawer has a summary.
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("approve").await?;
    let outcome = approve_and_open_the_pull_request(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "approve", &outcome).await?;
    let (executed, pr_url) = outcome?;

    assert_persisted(&root, &executed, "pr_created")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] || persisted.pr_error.is_some() {
        bail!(
            "the task file holds review {:?} with pull request error {:?}",
            persisted.entries,
            persisted.pr_error
        );
    }

    let session = context.start_session("approve-restart").await?;
    let outcome = still_approved_after_restart(session.driver(), &executed, &pr_url).await;
    context.close_session(session, "approve-restart", &outcome).await?;
    outcome
}

pub(super) async fn approve_and_open_the_pull_request(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<(ExecutedTask, String)> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let task = read_task(driver, &executed).await?;
    let branch = branch_of(&task)?;
    let branch_tip = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let main_before = repository.branch_tip("main")?;
    let origin_main_before = repository.origin_tip("main")?;
    if !review_entries(&task).is_empty() {
        bail!("a task that was never reviewed already has decisions: {task}");
    }

    open_reviewed_drawer_to_approve(driver, &executed).await?;
    // Decision-ready: the AI review's outcome in words, then the choices.
    let verdict = await_text(driver, DRAWER_REVIEW_VERDICT, |t| !t.is_empty(), "the AI review").await?;
    if verdict.contains("Rejected") || verdict.contains("FixesApplied") {
        bail!("the AI review is shown as a raw status: {verdict:?}");
    }
    let approve_label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if approve_label != "Approve & Create PR" || attribute(driver, HR_APPROVE, "data-creates-pr").await?.as_deref() != Some("true") {
        bail!("a GitHub project should offer Approve & Create PR, the drawer offers {approve_label:?}");
    }
    ui::visible(driver, HR_REQUEST_CHANGES).await.context("Request Changes is not offered")?;
    if gh.create_attempts()? != 0 {
        bail!("a pull request was attempted before anyone approved");
    }

    // --- The action under test --------------------------------------------
    click(driver, HR_APPROVE, "Approve & Create PR").await?;

    let settled = await_task(driver, &executed, "PR Created", |t| status_of(t) == Some("pr_created")).await?;
    let pr_url = settled
        .get("pr_url")
        .and_then(Value::as_str)
        .context("a task in PR Created records no pull request")?
        .to_string();
    if gh.pr_for(&branch)?.as_deref() != Some(pr_url.as_str()) {
        bail!("the task records {pr_url}, but gh opened {:?} for {branch}", gh.pr_for(&branch)?);
    }
    if gh.create_attempts()? != 1 {
        bail!("gh pr create ran {} times for one approval", gh.create_attempts()?);
    }
    if review_entries(&settled) != vec![("approved".to_string(), None)] {
        bail!("the approval is recorded as {:?}", review_entries(&settled));
    }
    // The branch was delivered as it is; nothing was merged anywhere.
    if repository.origin_tip(&branch)?.as_deref() != Some(branch_tip.as_str()) {
        bail!("origin does not hold {branch} at the reviewed commit {branch_tip}");
    }
    if repository.branch_tip("main")? != main_before || repository.origin_tip("main")? != origin_main_before {
        bail!("approving changed main");
    }

    ui::visible(driver, HR_APPROVED).await.context("the drawer does not say Approved")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("created") {
        bail!("the drawer does not show the pull request as created");
    }
    for (control, what) in [(HR_APPROVE, "Approve, once approved"), (HR_REQUEST_CHANGES, "Request Changes, once approved")] {
        assert_not_offered(driver, control, what).await?;
    }
    close_drawer(driver).await?;
    assert_card_in_column(driver, PR_CREATED_COLUMN, &executed.title).await?;
    Ok((executed, pr_url))
}

async fn still_approved_after_restart(driver: &WebDriver, executed: &ExecutedTask, pr_url: &str) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    show_on_board(driver, &executed.project_id, PR_CREATED_COLUMN, &executed.title).await?;
    let task = read_task(driver, executed).await?;
    if status_of(&task) != Some("pr_created") || review_entries(&task) != vec![("approved".to_string(), None)] {
        bail!("after a restart the task is {task}");
    }
    open_reviewed_drawer(driver, executed).await?;
    ui::visible(driver, HR_APPROVED).await.context("after a restart the drawer does not say Approved")?;
    let link = await_text(driver, HR_PR_LINK, |t| !t.is_empty(), "the pull request").await?;
    if link != pr_url {
        bail!("after a restart the drawer links {link:?}, not {pr_url:?}");
    }
    assert_not_offered(driver, HR_APPROVE, "Approve, after a restart").await
}

// --- Journey B ----------------------------------------------------------------

/// A pull request that cannot be opened keeps the approval, says why in the
/// drawer (still after a restart), and Retry Create PR opens it without a
/// second approval.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pull_request_keeps_the_approval_and_retrying_needs_no_second_approval() {
    let context = TestContext::new("human_review_pr_failure").expect("harness setup");
    let outcome = pr_failure_journey(&context).await;
    context.finish(outcome);
}

async fn pr_failure_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;
    gh.fail_pr_creation(true)?;

    let session = context.start_session("pr-failure").await?;
    let outcome = approve_while_github_fails(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "pr-failure", &outcome).await?;
    let executed = outcome?;

    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.status != "human_review" || persisted.entries != vec![("approved".to_string(), None)] {
        bail!("the task file holds {} with review {:?}", persisted.status, persisted.entries);
    }
    if !persisted.pr_error.as_deref().is_some_and(|e| e.contains(fake_gh::CREATE_FAILURE)) {
        bail!("the task file does not keep why the pull request failed: {:?}", persisted.pr_error);
    }

    gh.fail_pr_creation(false)?;
    let session = context.start_session("pr-retry").await?;
    let outcome = retry_after_restart(session.driver(), &gh, &executed).await;
    context.close_session(session, "pr-retry", &outcome).await?;
    outcome?;

    assert_persisted(&root, &executed, "pr_created")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] || persisted.pr_error.is_some() {
        bail!(
            "after the retry the task file holds review {:?}, error {:?}",
            persisted.entries,
            persisted.pr_error
        );
    }
    Ok(())
}

async fn approve_while_github_fails(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<ExecutedTask> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let main_before = repository.branch_tip("main")?;
    open_reviewed_drawer_to_approve(driver, &executed).await?;
    let label = await_approval(driver, HR_APPROVE, "Approve & Create PR").await?;
    if label != "Approve & Create PR" {
        bail!("the drawer offers {label:?}, not Approve & Create PR");
    }

    click(driver, HR_APPROVE, "Approve & Create PR").await?;

    let task = await_task(driver, &executed, "a recorded pull request failure", |t| {
        t.pointer("/human_review/pr_error").is_some_and(|e| !e.is_null())
    })
    .await?;
    if status_of(&task) != Some("human_review") {
        bail!("a failed pull request moved the task to {:?}", status_of(&task));
    }
    if review_entries(&task) != vec![("approved".to_string(), None)] {
        bail!("the failure changed the decision: {:?}", review_entries(&task));
    }
    if gh.create_attempts()? != 1 {
        bail!("gh pr create ran {} times", gh.create_attempts()?);
    }

    // Inline, in the drawer: approved, and why there is no pull request.
    ui::visible(driver, HR_APPROVED).await.context("a failed pull request hid the approval")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("failed") {
        bail!("the drawer does not show the pull request as failed");
    }
    let shown = await_text(driver, HR_PR_ERROR, |t| !t.is_empty(), "the failure").await?;
    if !shown.contains(fake_gh::CREATE_FAILURE) {
        bail!("the drawer shows {shown:?}, not what gh reported");
    }
    ui::visible(driver, HR_RETRY_PR).await.context("Retry Create PR is not offered")?;
    for (control, what) in [(HR_APPROVE, "Approve, a second time"), (HR_REQUEST_CHANGES, "Request Changes, once approved")] {
        assert_not_offered(driver, control, what).await?;
    }
    if repository.branch_tip("main")? != main_before {
        bail!("approving changed main");
    }
    Ok(executed)
}

async fn retry_after_restart(driver: &WebDriver, gh: &FakeGh, executed: &ExecutedTask) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;
    open_reviewed_drawer(driver, executed).await?;
    ui::visible(driver, HR_APPROVED).await.context("after a restart the approval is gone")?;
    let shown = await_text(driver, HR_PR_ERROR, |t| !t.is_empty(), "the failure").await?;
    if !shown.contains(fake_gh::CREATE_FAILURE) {
        bail!("after a restart the drawer shows {shown:?}");
    }

    click(driver, HR_RETRY_PR, "Retry Create PR").await?;

    let task = await_task(driver, executed, "PR Created", |t| status_of(t) == Some("pr_created")).await?;
    if review_entries(&task) != vec![("approved".to_string(), None)] {
        bail!("retrying recorded another decision: {:?}", review_entries(&task));
    }
    if gh.create_attempts()? != 2 {
        bail!("expected one failed and one successful gh pr create, saw {}", gh.create_attempts()?);
    }
    let branch = branch_of(&task)?;
    if gh.pr_for(&branch)?.as_deref() != task.get("pr_url").and_then(Value::as_str) {
        bail!("the task does not record the pull request gh opened");
    }
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("created") {
        bail!("after the retry the drawer does not show the pull request");
    }
    Ok(())
}

// --- Approval without GitHub ----------------------------------------------------

/// A project whose `origin` is not on GitHub can still be approved. Nothing
/// is pushed, merged or finished, and the drawer says why there is no pull
/// request.
#[tokio::test(flavor = "multi_thread")]
async fn approving_without_a_github_remote_records_the_decision_and_merges_nothing() {
    let context = TestContext::new("human_review_no_github").expect("harness setup");
    let outcome = no_github_journey(&context).await;
    context.finish(outcome);
}

async fn no_github_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    // `origin` is the fixture's local bare repository.
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("no-github").await?;
    let outcome = approve_without_github(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "no-github", &outcome).await?;
    let executed = outcome?;

    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.status != "human_review" || persisted.entries != vec![("approved".to_string(), None)] {
        bail!("the task file holds {} with review {:?}", persisted.status, persisted.entries);
    }
    Ok(())
}

async fn approve_without_github(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<ExecutedTask> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let branch = branch_of(&read_task(driver, &executed).await?)?;
    let branch_tip = repository.branch_tip(&branch)?;
    let main_before = repository.branch_tip("main")?;
    let origin_main_before = repository.origin_tip("main")?;

    open_reviewed_drawer_to_approve(driver, &executed).await?;
    let label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if label != "Approve" || attribute(driver, HR_APPROVE, "data-creates-pr").await?.as_deref() != Some("false") {
        bail!("without GitHub the drawer should offer a plain Approve, it offers {label:?}");
    }

    click(driver, HR_APPROVE, "Approve").await?;

    ui::visible(driver, HR_APPROVED).await.context("the drawer does not say Approved")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("unavailable") {
        bail!("the drawer does not explain that no pull request can be created");
    }
    let explained = await_text(driver, HR_DELIVERY, |t| !t.is_empty(), "the explanation").await?;
    for expected in ["cannot create a GitHub pull request", "not a GitHub repository", "Nothing was merged"] {
        if !explained.contains(expected) {
            bail!("the explanation {explained:?} does not say {expected:?}");
        }
    }
    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || task.get("pr_url").is_some_and(|u| !u.is_null()) {
        bail!("approving without GitHub moved or delivered the task: {task}");
    }
    if review_entries(&task) != vec![("approved".to_string(), None)] {
        bail!("the approval is recorded as {:?}", review_entries(&task));
    }
    if !gh.invocations()?.is_empty() {
        bail!("gh was run for a project with no GitHub remote: {:?}", gh.invocations()?);
    }
    if repository.origin_tip(&branch)?.is_some() {
        bail!("{branch} was pushed although no pull request can be created");
    }
    if repository.branch_tip(&branch)? != branch_tip {
        bail!("approving moved the task branch");
    }
    if repository.branch_tip("main")? != main_before || repository.origin_tip("main")? != origin_main_before {
        bail!("approving merged something into main");
    }
    if !executed.worktree_path.is_dir() {
        bail!("approving removed the Task Checkout");
    }
    Ok(executed)
}

// --- Journey C ----------------------------------------------------------------

/// Request Changes: the feedback is kept apart from the description, reaches
/// the next run's prompt in its own section, and the drawer shows the later
/// review with the earlier feedback, also after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn requested_changes_reach_the_next_run_and_the_review_history_survives_a_restart() {
    let context = TestContext::new("human_review_request_changes").expect("harness setup");
    let outcome = request_changes_journey(&context).await;
    context.finish(outcome);
}

async fn request_changes_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, _gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("request-changes").await?;
    let outcome = send_back_with_feedback(session.driver(), &agent, &repository).await;
    context.close_session(session, "request-changes", &outcome).await?;
    let (executed, description) = outcome?;

    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.status != "human_review" {
        bail!("the task file holds status {}", persisted.status);
    }
    if persisted.description.as_deref() != Some(description.as_str()) {
        bail!("the task file's description changed: {:?}", persisted.description);
    }
    if persisted.entries != vec![("changes_requested".to_string(), Some(FEEDBACK.to_string()))] {
        bail!("the task file holds review history {:?}", persisted.entries);
    }

    let session = context.start_session("request-changes-restart").await?;
    let outcome = history_after_restart(session.driver(), &executed).await;
    context.close_session(session, "request-changes-restart", &outcome).await?;
    outcome
}

async fn send_back_with_feedback(
    driver: &WebDriver,
    agent: &FakeAgent,
    repository: &GitFixture,
) -> Result<(ExecutedTask, String)> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let description = read_task(driver, &executed)
        .await?
        .get("description")
        .and_then(Value::as_str)
        .context("the task has no description")?
        .to_string();

    open_reviewed_drawer(driver, &executed).await?;
    click(driver, HR_REQUEST_CHANGES, "Request Changes").await?;
    let send = ui::visible(driver, HR_SEND_FEEDBACK).await.context("no way to send feedback")?;
    if send.prop("disabled").await?.as_deref() != Some("true") {
        bail!("feedback can be sent before anything is written");
    }
    ui::visible(driver, HR_FEEDBACK).await?.send_keys(FEEDBACK).await.context("could not type the feedback")?;

    click(driver, HR_SEND_FEEDBACK, "Send back to the agent").await?;

    // Out of Human Review and run again, from the queue, by the executor.
    let runs = await_agent_runs(agent, 2).await?;
    let returned = await_task(driver, &executed, "Human Review after the rerun", |t| {
        status_of(t) == Some("human_review") && t.pointer("/human_review/arrivals").and_then(Value::as_u64) == Some(2)
    })
    .await?;

    // The prompt the agent actually received.
    let first = runs[0].prompt.as_deref().context("the first run read no prompt")?;
    let second = runs[1].prompt.as_deref().context("the rerun read no prompt")?;
    if first.contains("Human Review Feedback") || first.contains(FEEDBACK) {
        bail!("the first run was given feedback nobody had written yet");
    }
    let fenced = format!("{FEEDBACK_BEGIN}\n{FEEDBACK}\n{FEEDBACK_END}");
    if !second.contains("## Human Review Feedback") || !second.contains(&fenced) {
        bail!("the rerun's prompt does not carry the feedback in its own section:\n{second}");
    }
    let section = &second[second.find("## Human Review Feedback").unwrap()..];
    if section.contains(&description) {
        bail!("the feedback section repeats the description");
    }
    if !second.contains(&format!("## Description\n{description}")) {
        bail!("the rerun's prompt lost the task description:\n{second}");
    }
    if resolve(&runs[1].working_dir) != resolve(&executed.worktree_path) {
        bail!("the rerun did not continue in the task's checkout");
    }

    // The definition of the task is exactly what it was.
    if returned.get("description").and_then(Value::as_str) != Some(description.as_str()) {
        bail!("the description changed: {:?}", returned.get("description"));
    }
    if review_entries(&returned) != vec![("changes_requested".to_string(), Some(FEEDBACK.to_string()))] {
        bail!("the review history is {:?}", review_entries(&returned));
    }

    // Still in the open drawer: a later review, with the earlier feedback,
    // undecided again.
    assert_later_review_shown(driver).await?;
    Ok((executed, description))
}

async fn assert_later_review_shown(driver: &WebDriver) -> Result<()> {
    let iteration = ui::visible(driver, HR_ITERATION).await.context("the drawer does not show this is a later review")?;
    if iteration.attr("data-iteration").await?.as_deref() != Some("2") {
        bail!("the drawer numbers this review {:?}", iteration.attr("data-iteration").await?);
    }
    let earlier = await_text(driver, HR_HISTORY_ENTRY, |t| !t.is_empty(), "the earlier feedback").await?;
    if !earlier.contains(FEEDBACK) {
        bail!("the drawer shows earlier feedback {earlier:?}");
    }
    ui::visible(driver, HR_APPROVE).await.context("the later review cannot be approved")?;
    ui::visible(driver, HR_REQUEST_CHANGES).await.context("the later review cannot be sent back")?;
    Ok(())
}

async fn history_after_restart(driver: &WebDriver, executed: &ExecutedTask) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;
    let task = read_task(driver, executed).await?;
    if review_entries(&task) != vec![("changes_requested".to_string(), Some(FEEDBACK.to_string()))] {
        bail!("after a restart the review history is {:?}", review_entries(&task));
    }
    open_reviewed_drawer(driver, executed).await?;
    assert_later_review_shown(driver).await
}

// --- Journey D ----------------------------------------------------------------

/// Done from Human Review asks first, says what it does, can be answered
/// from the keyboard, changes nothing when cancelled, reports a close Git
/// refused as not done, and when confirmed over a clean checkout closes the
/// task without merging: the
/// checkout is removed and the work stays on its branch.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_reviewed_task_without_merging_is_confirmed_first_and_keeps_its_work() {
    let context = TestContext::new("human_review_close").expect("harness setup");
    let outcome = close_journey(&context).await;
    context.finish(outcome);
}

async fn close_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("close").await?;
    let outcome = close_without_merging(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "close", &outcome).await?;
    let (executed, work) = outcome?;

    assert_persisted(&root, &executed, "done")?;
    if executed.worktree_path.exists() {
        bail!("the Task Checkout outlived the application that removed it");
    }
    assert_work_survives(&repository, &work, "closing the task without merging")
}

async fn close_without_merging(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<(ExecutedTask, EstablishedWork)> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let work = establish_work(driver, repository, &executed).await?;
    let main_before = repository.branch_tip("main")?;

    // The backend itself refuses an unconfirmed close.
    let refusal = ui::invoke_expecting_refusal(
        driver,
        "reorder_task",
        json!({ "taskId": executed.id, "newStatus": "done", "newPosition": 0 }),
    )
    .await?;
    if !refusal.contains("closes it without merging") {
        bail!("an unconfirmed close was refused for another reason: {refusal}");
    }

    // --- First attempt: the card menu, Move to, Done; then Cancel ------------
    move_to_done_from_the_menu(driver, &executed.title).await?;
    assert_consequences_explained(driver, &executed, &work).await?;
    // Keyboard: focus starts on the safe choice, Tab stays inside the
    // dialog, and Escape cancels.
    await_focus(driver, "close-without-merge-cancel").await?;
    press(driver, Key::Tab).await?;
    await_focus(driver, "close-without-merge-confirm").await?;
    press(driver, Key::Tab).await?;
    await_focus(driver, "close-without-merge-cancel").await?;
    press(driver, Key::Escape).await?;
    await_gone(driver, CLOSE_DIALOG, "the confirmation, after Escape").await?;

    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || !executed.worktree_path.is_dir() {
        bail!("cancelling changed the task: {task}");
    }
    if repository.branch_tip(&work.branch)?.as_deref() != Some(work.commit.as_str()) {
        bail!("cancelling moved the task branch");
    }
    assert_card_in_column(driver, HUMAN_REVIEW_COLUMN, &executed.title).await?;

    // --- Second attempt: a drop on Done, confirmed over a dirty checkout ---
    //
    // Git refuses to remove a checkout holding uncommitted work, so nothing
    // is closed, and the dialog has to say so rather than report success.
    let stray = executed.worktree_path.join("uncommitted-note.txt");
    std::fs::write(&stray, "not committed\n").context("could not dirty the checkout")?;
    drag_card_to(driver, &executed.title, DONE_COLUMN).await?;
    assert_consequences_explained(driver, &executed, &work).await?;
    click(driver, CLOSE_CONFIRM, "Close without merging").await?;
    let refused = await_text(driver, CLOSE_ERROR, |t| !t.is_empty(), "why the task was not closed").await?;
    if !refused.contains("was not closed") || !refused.contains("modified or untracked files") {
        bail!("a refused close was reported as {refused:?}");
    }
    ui::visible(driver, CLOSE_DIALOG).await.context("a refused close dismissed the dialog")?;
    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || !stray.is_file() {
        bail!("a refused close changed the task or its checkout: {task}");
    }
    click(driver, CLOSE_CANCEL, "Cancel").await?;
    await_gone(driver, CLOSE_DIALOG, "the confirmation, after Cancel").await?;
    std::fs::remove_file(&stray).context("could not clean the checkout")?;

    // --- Third attempt: the menu again, confirmed over a clean checkout ----
    move_to_done_from_the_menu(driver, &executed.title).await?;
    assert_consequences_explained(driver, &executed, &work).await?;
    click(driver, CLOSE_CONFIRM, "Close without merging").await?;
    await_gone(driver, CLOSE_DIALOG, "the confirmation, after closing").await?;

    let settled = await_status(driver, &executed.project_id, &executed.id, &["done"]).await?;
    await_worktree_removal(repository, &executed.worktree_path).await?;
    if let Some(still) = await_worktree_path_cleared(driver, &executed).await? {
        bail!("the closed task still records its checkout at {still}");
    }
    if settled.get("pr_url").is_some_and(|u| !u.is_null()) || !gh.invocations()?.is_empty() {
        bail!("closing without merging created a pull request");
    }
    if repository.branch_tip(&work.branch)?.as_deref() != Some(work.commit.as_str()) {
        bail!("the branch no longer holds the work the dialog said it would keep");
    }
    if repository.branch_tip("main")? != main_before {
        bail!("closing without merging changed main");
    }
    assert_work_survives(repository, &work, "closing the task without merging")?;
    assert_card_in_column(driver, DONE_COLUMN, &executed.title).await?;
    Ok((executed, work))
}

async fn assert_consequences_explained(
    driver: &WebDriver,
    executed: &ExecutedTask,
    work: &EstablishedWork,
) -> Result<()> {
    ui::visible(driver, CLOSE_DIALOG).await.context("moving to Done did not ask first")?;
    let text = await_text(driver, CLOSE_CONSEQUENCES, |t| !t.is_empty(), "the consequences").await?;
    let worktree = executed.worktree_path.to_string_lossy();
    for expected in [
        "No pull request will be created.",
        "Nothing will be merged into main",
        "The task will be marked Done.",
        &format!("Task Checkout at {worktree} will be removed"),
        &format!("stay on the branch {}", work.branch),
    ] {
        if !text.contains(expected) {
            bail!("the confirmation does not say {expected:?}: {text:?}");
        }
    }
    Ok(())
}

/// The `data-testid` of the element that has keyboard focus, waited for.
async fn await_focus(driver: &WebDriver, testid: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let focused = page(
            driver,
            "const e = document.activeElement; return e ? e.getAttribute('data-testid') : null;",
            Vec::new(),
        )
        .await?;
        if focused.as_str() == Some(testid) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("keyboard focus is on {focused}, not {testid}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Press one key where keyboard focus is, as a person would.
async fn press(driver: &WebDriver, key: Key) -> Result<()> {
    driver
        .active_element()
        .await
        .context("nothing has keyboard focus")?
        .send_keys(key)
        .await
        .context("could not press the key")
}

/// Move to, Done, from the card's own menu.
async fn move_to_done_from_the_menu(driver: &WebDriver, title: &str) -> Result<()> {
    open_card_menu(driver, title).await?;
    // The submenu opens on hover; `mouseenter` is what its handler listens to.
    page(
        driver,
        "document.querySelector('[data-testid=\"task-menu-move-to\"]').dispatchEvent(new MouseEvent('mouseenter')); return true;",
        Vec::new(),
    )
    .await?;
    click(driver, "[data-testid=\"task-menu-move-done\"]", "Move to Done").await
}

/// Open a card's menu through its options button.
///
/// Clicked from script: the button only becomes opaque on hover, and
/// WebDriver refuses to click an element it considers invisible. The click
/// still goes through the button's own handler.
pub(super) async fn open_card_menu(driver: &WebDriver, title: &str) -> Result<()> {
    let opened = page(
        driver,
        r#"
        const [title] = arguments;
        for (const card of document.querySelectorAll('[data-testid="task-card"]')) {
            const t = card.querySelector('[data-testid="task-title"]');
            if (t && t.textContent === title) {
                card.parentElement.querySelector('[data-testid="task-card-menu"]').click();
                return true;
            }
        }
        return false;
        "#,
        vec![Value::String(title.to_string())],
    )
    .await?;
    if opened != Value::Bool(true) {
        bail!("no card titled {title:?} to open a menu on");
    }
    ui::visible(driver, "[data-testid=\"task-menu-move-to\"]").await.context("the card menu did not open")?;
    Ok(())
}

/// Drag a card onto a column with the events a real drag delivers, in the
/// order the board's own handlers expect them.
///
/// Dispatched from script: WebDriver's pointer actions do not start an HTML5
/// drag in WebKitGTK. Every handler that runs is the board's own.
async fn drag_card_to(driver: &WebDriver, title: &str, column: &str) -> Result<()> {
    let dropped = page(
        driver,
        r#"
        const [title, columnSelector] = arguments;
        const column = document.querySelector(columnSelector);
        let card = null;
        for (const c of document.querySelectorAll('[data-testid="task-card"]')) {
            const t = c.querySelector('[data-testid="task-title"]');
            if (t && t.textContent === title) { card = c; }
        }
        if (!card || !column) { return false; }
        const dataTransfer = new DataTransfer();
        const fire = (target, type) => target.dispatchEvent(
            new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer })
        );
        fire(card, 'dragstart');
        fire(column, 'dragover');
        fire(column, 'drop');
        fire(card, 'dragend');
        return true;
        "#,
        vec![Value::String(title.to_string()), Value::String(column.to_string())],
    )
    .await?;
    if dropped != Value::Bool(true) {
        bail!("could not drag {title:?} to {column}");
    }
    Ok(())
}

// --- Journey: completing approved changes locally -------------------------------

/// A project that cannot take a pull request: approved changes are completed
/// locally only after saying what that does, a checkout Git will not remove
/// keeps the task in Human Review, and the finished task keeps its branch,
/// merges nothing, and says so after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn approved_changes_are_completed_locally_without_merging_and_the_branch_survives_a_restart() {
    let context = TestContext::new("human_review_complete_locally").expect("harness setup");
    let outcome = complete_locally_journey(&context).await;
    context.finish(outcome);
}

async fn complete_locally_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    // `origin` is the fixture's local bare repository, not a GitHub one.
    let repository = GitFixture::create(&root.join("fixture-repo"))?;

    let session = context.start_session("complete-locally").await?;
    let outcome = complete_approved_changes_locally(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "complete-locally", &outcome).await?;
    let (executed, work) = outcome?;

    assert_persisted(&root, &executed, "done")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] {
        bail!("the task file holds review {:?}", persisted.entries);
    }

    let session = context.start_session("complete-locally-restart").await?;
    let outcome = still_completed_after_restart(session.driver(), &executed, &work, &repository).await;
    context.close_session(session, "complete-locally-restart", &outcome).await?;
    outcome
}

async fn complete_approved_changes_locally(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<(ExecutedTask, EstablishedWork)> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let work = establish_work(driver, repository, &executed).await?;
    let main_before = repository.branch_tip("main")?;
    let origin_main_before = repository.origin_tip("main")?;

    // Nothing to complete until someone has approved.
    open_reviewed_drawer_to_approve(driver, &executed).await?;
    await_approval(driver, HR_APPROVE, "the approve action").await?;
    assert_not_offered(driver, HR_COMPLETE_LOCALLY, "Complete locally before any decision").await?;
    let refusal = ui::invoke_expecting_refusal(driver, "complete_task_locally", json!({ "taskId": executed.id })).await?;
    if !refusal.contains("Approve the changes") {
        bail!("completing unapproved changes was refused for another reason: {refusal}");
    }

    click(driver, HR_APPROVE, "Approve").await?;
    ui::visible(driver, HR_APPROVED).await.context("the drawer does not say Approved")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("unavailable") {
        bail!("the drawer does not explain that no pull request can be created");
    }
    // A pull request cannot exist here, so the card offers no search for one.
    await_gone(driver, CARD_SYNC_PR, "Sync PR on the card of a project that takes no pull request").await?;

    // --- First: ask, read what it does, and cancel ---------------------------
    click(driver, HR_COMPLETE_LOCALLY, "Complete locally").await?;
    ui::visible(driver, HR_COMPLETE_CONFIRM_BOX).await.context("Complete locally did not ask first")?;
    let text = await_text(driver, HR_COMPLETE_CONSEQUENCES, |t| !t.is_empty(), "the consequences").await?;
    let worktree = executed.worktree_path.to_string_lossy();
    for expected in [
        "No pull request will be created.",
        "Nothing will be merged into main",
        &format!("Task Checkout at {worktree} will be removed"),
        &format!("stay on the branch {}", work.branch),
    ] {
        if !text.contains(expected) {
            bail!("the confirmation does not say {expected:?}: {text:?}");
        }
    }
    click(driver, HR_COMPLETE_CANCEL, "Cancel").await?;
    await_gone(driver, HR_COMPLETE_CONFIRM_BOX, "the confirmation, after Cancel").await?;
    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || !executed.worktree_path.is_dir() {
        bail!("cancelling changed the task: {task}");
    }

    // --- Second: Git will not remove a checkout holding uncommitted work -----
    let stray = executed.worktree_path.join("uncommitted-note.txt");
    std::fs::write(&stray, "not committed\n").context("could not dirty the checkout")?;
    click(driver, HR_COMPLETE_LOCALLY, "Complete locally").await?;
    click(driver, HR_COMPLETE_CONFIRM, "Complete locally").await?;
    let refused = await_text(driver, HR_ERROR, |t| !t.is_empty(), "why the task was not completed").await?;
    if !refused.contains("was not completed") || !refused.contains("modified or untracked files") {
        bail!("a refused completion was reported as {refused:?}");
    }
    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || !stray.is_file() || !executed.worktree_path.is_dir() {
        bail!("a refused completion changed the task or its checkout: {task}");
    }
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() == Some("completed_locally") {
        bail!("the drawer claims a completion Git refused");
    }
    std::fs::remove_file(&stray).context("could not clean the checkout")?;

    // --- Third: confirmed over a clean checkout ------------------------------
    // The confirmation is still open after the refusal.
    click(driver, HR_COMPLETE_CONFIRM, "Complete locally").await?;
    await_text(
        driver,
        HR_DELIVERY,
        |t| t.contains("Completed locally"),
        "the completion in the drawer",
    )
    .await?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("completed_locally") {
        bail!("the drawer does not show the task as completed locally");
    }
    let said = await_text(driver, HR_DELIVERY, |t| !t.is_empty(), "the completion").await?;
    for expected in ["Nothing was merged or pushed", &format!("branch {}", work.branch)] {
        if !said.contains(expected) {
            bail!("the drawer says {said:?}, not {expected:?}");
        }
    }
    assert_not_offered(driver, HR_COMPLETE_LOCALLY, "Complete locally again").await?;

    let settled = await_status(driver, &executed.project_id, &executed.id, &["done"]).await?;
    await_worktree_removal(repository, &executed.worktree_path).await?;
    if let Some(still) = await_worktree_path_cleared(driver, &executed).await? {
        bail!("the completed task still records its checkout at {still}");
    }
    if settled.get("pr_url").is_some_and(|u| !u.is_null()) || !gh.invocations()?.is_empty() {
        bail!("completing locally created a pull request");
    }
    if repository.origin_tip(&work.branch)?.is_some() {
        bail!("{} was pushed although nothing may be", work.branch);
    }
    if repository.branch_tip("main")? != main_before || repository.origin_tip("main")? != origin_main_before {
        bail!("completing locally changed main");
    }
    assert_work_survives(repository, &work, "completing the task locally")?;
    assert_card_in_column(driver, DONE_COLUMN, &executed.title).await?;
    assert_not_offered(driver, CARD_SYNC_PR, "Sync PR on a task completed locally").await?;
    Ok((executed, work))
}

async fn still_completed_after_restart(
    driver: &WebDriver,
    executed: &ExecutedTask,
    work: &EstablishedWork,
    repository: &GitFixture,
) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    show_on_board(driver, &executed.project_id, DONE_COLUMN, &executed.title).await?;
    assert_not_offered(driver, CARD_SYNC_PR, "Sync PR on a task completed locally, after a restart").await?;
    open_reviewed_drawer(driver, executed).await?;
    ui::visible(driver, HR_APPROVED).await.context("after a restart the drawer does not say Approved")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("completed_locally") {
        bail!("after a restart the drawer does not show the task as completed locally");
    }
    assert_not_offered(driver, HR_COMPLETE_LOCALLY, "Complete locally, after a restart").await?;

    // Asking again is answered with the task, and records nothing more.
    let again = ui::invoke(driver, "complete_task_locally", json!({ "taskId": executed.id })).await?;
    let completions = again
        .get("activity")
        .and_then(Value::as_array)
        .map(|entries| {
            entries.iter().filter(|e| e.pointer("/kind/type").and_then(Value::as_str) == Some("completed_locally")).count()
        })
        .unwrap_or_default();
    if status_of(&again) != Some("done") || completions != 1 {
        bail!("asking again after a restart answered {again}");
    }
    assert_work_survives(repository, work, "a restart after completing the task locally")
}

// --- The Changes tab and the commit an approval covers ---------------------------

const REVIEW_COMMIT: &str = "[data-testid=\"review-changes-commit\"]";
const REVIEW_PENDING: &str = "[data-testid=\"review-changes-pending\"]";
const HR_CURRENT_COMMIT: &str = "[data-testid=\"human-review-approval-commit\"]";
const HR_VIEW_CHANGES: &str = "[data-testid=\"human-review-view-changes\"]";

/// What a person is shown while deciding is the commit an approval records,
/// with uncommitted edits listed apart; a branch that moves after the tab was
/// read is never approved under the old picture.
#[tokio::test(flavor = "multi_thread")]
async fn the_changes_tab_shows_the_commit_an_approval_covers_and_lists_uncommitted_edits_apart() {
    let context = TestContext::new("human_review_changes_scope").expect("harness setup");
    let outcome = changes_scope_journey(&context).await;
    context.finish(outcome);
}

async fn changes_scope_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, _gh) = install_fakes(context, &root)?;
    // A file of the task's own, so the commit it ends in is not empty.
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("changes-scope").await?;
    let outcome = changes_scope(session.driver(), &agent, &repository).await;
    context.close_session(session, "changes-scope", &outcome).await?;
    outcome
}

async fn changes_scope(driver: &WebDriver, agent: &FakeAgent, repository: &GitFixture) -> Result<()> {
    // A run of this journey that died while the cadence was held must not
    // hold this one: the key is cleared before anything looks at the panel.
    release_coverage_poll(driver).await?;
    let executed = execute_one_task(driver, agent, repository).await?;
    let branch = branch_of(&read_task(driver, &executed).await?)?;
    let tip = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let directory = executed
        .worktree_path
        .file_name()
        .and_then(OsStr::to_str)
        .context("the checkout has no name")?;
    let work_file = fake_agent::own_work_file(directory);

    // Edits no commit holds: a new file, and the committed work file deleted.
    // The deletion is the one that would hide committed content from a diff
    // of the checkout.
    std::fs::write(executed.worktree_path.join("pending-only.txt"), "not committed\n")?;
    std::fs::remove_file(executed.worktree_path.join(&work_file))?;

    open_reviewed_drawer(driver, &executed).await?;
    // Human Review opens to the overview: no diff is loaded until the person asks,
    // and approval waits for the reviewed commit on screen.
    ui::visible(driver, HR_VIEW_CHANGES).await?;
    assert_not_offered(driver, REVIEW_COMMIT, "the Changes view before View Changes is pressed").await?;
    click(driver, HR_VIEW_CHANGES, "View Changes").await?;
    let shown = await_text(driver, REVIEW_COMMIT, |t| !t.is_empty(), "the commit the changes are for, shown after View Changes").await?;
    if shown != tip[..12] {
        bail!("the Changes tab names commit {shown}, the branch is at {tip}");
    }
    let pending = await_text(driver, REVIEW_PENDING, |t| t.contains("pending-only.txt"), "the uncommitted edits").await?;
    if !pending.contains("not part of this commit") {
        bail!("the uncommitted edits are not said to be outside the commit: {pending}");
    }
    let all = ui::visible(driver, DRAWER_CHANGES).await?.prop("textContent").await?.unwrap_or_default();
    let primary = all.replace(&pending, "");
    if !primary.contains(&work_file) || primary.contains("pending-only.txt") {
        bail!("the primary diff is not the committed content: {primary}");
    }
    // The panel has read the branch before anything moves, so a later move is
    // learned by the cadence, not by the panel's first ask.
    await_text(driver, HR_CURRENT_COMMIT, |t| t.contains(&tip), "the panel to read the branch before it moves").await?;

    // The branch moves outside SlashIt while the panel is deciding. The panel
    // asks the branch's commit on a cadence, so it learns the move on its
    // own: the commit it offers becomes the moved one, and the Changes tab
    // follows it without anyone reopening anything.
    git(
        &executed.worktree_path,
        &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--allow-empty", "-q", "-m", "moved"],
    )?;
    let moved = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    await_text(driver, HR_CURRENT_COMMIT, |t| t.contains(&moved), "the panel to read the moved branch").await?;
    // Nobody reopens the tab: it follows the branch, and approval waits for it.
    await_text(driver, REVIEW_COMMIT, |t| t == &moved[..12], "the Changes tab to follow the branch").await?;
    assert_not_offered(driver, HR_APPROVED, "an approval").await?;

    // Approving while the branch has moved again: the person is shown
    // `moved`, the branch is already at `moved_again`, and the click sends
    // the commit on screen. The panel's cadence is held for exactly this
    // step, so no ask of its own can land between the commit and the click
    // and learn the newer move first: what is shown is provably `moved`,
    // and the refusal is proven, not raced against.
    hold_coverage_poll(driver).await?;
    git(
        &executed.worktree_path,
        &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--allow-empty", "-q", "-m", "moved again"],
    )?;
    let moved_again = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    assert_ne!(moved_again, moved, "the move must give the branch another commit");
    await_approval(driver, HR_APPROVE, "Approve while the branch has moved").await?;
    click(driver, HR_APPROVE, "Approve while the branch has moved").await?;
    let refused =
        await_text(driver, HR_ERROR, |t| t.contains("moved after it was shown"), "the refused approval").await?;
    if !refused.contains("nothing was approved") {
        bail!("the refusal does not say nothing was approved: {refused}");
    }
    // The cadence is released before the panel reads the branch again, so
    // what this wait observes is the cadence, as a person's panel would.
    release_coverage_poll(driver).await?;
    // A refusal records nothing, and the panel then asks what the branch is
    // now, so what is offered next is the branch as it is.
    let task = read_task(driver, &executed).await?;
    if task.pointer("/human_review/entries").and_then(Value::as_array).is_some_and(|e| !e.is_empty()) {
        bail!("the refused approval was recorded: {task}");
    }
    assert_not_offered(driver, HR_APPROVED, "an approval that was refused").await?;
    await_text(
        driver,
        HR_CURRENT_COMMIT,
        |t| t.contains(&moved_again),
        "the panel to read the branch after the refusal",
    )
    .await?;
    await_text(driver, REVIEW_COMMIT, |t| t == &moved_again[..12], "the Changes tab to follow the refused branch").await?;

    // Decided on what is shown now: the approval names the exact commit it
    // covers.
    await_approval(driver, HR_APPROVE, "the approve action on the moved branch").await?;
    click(driver, HR_APPROVE, "Approve the commit on screen").await?;
    let approved_line = await_text(
        driver,
        HR_APPROVED,
        |t| t.contains("Approved for") && t.contains(&moved_again[..12]) && !t.contains("stale"),
        "the approval to name the commit it covers",
    )
    .await?;
    await_data_approval(driver, "current", &format!("a covering approval, shown as: {approved_line}")).await?;
    capture_evidence(driver, &format!("A-current-approval-of-{}", &moved_again[..12])).await?;
    let task = read_task(driver, &executed).await?;
    let approved = task
        .pointer("/human_review/entries/0/approved_tip")
        .and_then(Value::as_str)
        .context("the approval records no commit")?;
    if approved != moved_again {
        bail!("the approval records {approved}, the commit on screen was {moved_again}");
    }
    if !executed.worktree_path.join("pending-only.txt").is_file() {
        bail!("approving touched the uncommitted edits");
    }

    // The branch moves again, now after the approval. The panel flags the
    // approval stale on its own cadence: the status line names the approved
    // commit, the branch's tip now, and says stale, so it never keeps
    // reading as if the current branch were approved. This is the assertion
    // a hidden stale indicator fails.
    // The commit adds enough lines that this Task's Diff overflows its file
    // list, so the reading position has somewhere to be.
    let long: String = (1..=REVIEW_FIXTURE_LINES).map(|n| format!("line {n} of the review fixture {FILLER}\n")).collect();
    std::fs::write(executed.worktree_path.join(REVIEW_FIXTURE_FILE), long)?;
    git(&executed.worktree_path, &["add", REVIEW_FIXTURE_FILE])?;
    git(
        &executed.worktree_path,
        &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "moved after the approval"],
    )?;
    let later = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let stale_line = await_text(
        driver,
        HR_APPROVED,
        |t| t.contains("stale") && t.contains(&approved[..12]) && t.contains(&later[..12]),
        "the stale approval to be flagged",
    )
    .await?;
    await_data_approval(driver, "stale", &format!("the stale status, shown as: {stale_line}")).await?;
    capture_evidence(driver, &format!("B-stale-approved-{}-branch-now-{}", &approved[..12], &later[..12])).await?;
    if attribute(driver, HR_APPROVAL_STALE, "data-coverage").await?.as_deref() != Some("Moved") {
        bail!("the stale approval does not report what the branch did");
    }

    // Renewing approves the branch as it is now: the stale flag disappears,
    // the renewal becomes the current decision, and the earlier approval
    // stays in the history without ever being shown as current again.
    await_approval(driver, HR_APPROVE_AGAIN, "Approve the branch as it is now").await?;
    // The renewal's own coverage read is the window in which the panel still
    // holds the answer for the earlier approval. The cadence is held through
    // the renewal, so that answer stays on screen until the held step ends. The
    // panel must not show the earlier approval's details beside the renewal.
    hold_coverage_poll(driver).await?;
    click(driver, HR_APPROVE_AGAIN, "Approve the branch as it is now").await?;
    await_data_approval(driver, "unknown", "the renewal before the branch is read again").await?;
    if count(driver, HR_APPROVAL_STALE).await? != 0 {
        bail!("the earlier approval's stale details are shown beside the renewal");
    }
    if count(driver, HR_APPROVE_AGAIN).await? != 0 {
        bail!("the renewal control is still offered for the earlier approval");
    }
    capture_evidence(driver, &format!("C0-renewal-pending-unverified-of-{}", &later[..12])).await?;
    release_coverage_poll(driver).await?;
    await_absent_from_drawer(driver, HR_APPROVAL_STALE, "the stale flag after the renewal").await?;
    let renewed = await_text(
        driver,
        HR_APPROVED,
        |t| t.contains("Approved for") && t.contains(&later[..12]) && !t.contains("stale"),
        "the renewed approval",
    )
    .await?;
    await_data_approval(driver, "current", &format!("the renewed approval, shown as: {renewed}")).await?;
    capture_evidence(driver, &format!("C-renewed-approval-of-{}", &later[..12])).await?;
    let task = read_task(driver, &executed).await?;
    let entries = task
        .pointer("/human_review/entries")
        .and_then(Value::as_array)
        .context("the renewal left no review entries")?;
    let kept = entries.first().and_then(|e| e.get("approved_tip")).and_then(Value::as_str);
    let current = entries.last().and_then(|e| e.get("approved_tip")).and_then(Value::as_str);
    if kept != Some(approved) {
        bail!("the earlier approval did not stay in the history: the entries hold {entries:?}");
    }
    if current != Some(later.as_str()) {
        bail!("the renewal did not record the branch as it is now: the entries hold {entries:?}");
    }

    // The board's Diff for the same Task names the same commit and the edits
    // that are not part of it.
    close_drawer(driver).await?;
    await_gone(driver, "[data-testid=\"task-drawer\"]", "the drawer").await?;
    // Dispatched as a DOM click: the card sits in a scrolled column and WebDriver
    // refuses the pointer click, but the button's own handler still runs.
    ui::visible(driver, "[title=\"View diff\"]").await.context("the board's Diff is not offered")?;
    driver
        .execute("document.querySelector(arguments[0]).click();", vec![json!("[title=\"View diff\"]")])
        .await
        .context("could not press the board's Diff")?;
    let heading = await_text(driver, "h2", |t| t.contains("commit"), "the board's Diff title").await?;
    if !heading.contains(&later[..12]) || !heading.contains("not approved") {
        bail!("the board's Diff does not name the approved commit and the uncommitted edits: {heading}");
    }
    check_diff_viewer_controls(driver).await
}

const DIFF_MAXIMIZE: &str = "[data-testid=\"diff-maximize\"]";
const DIFF_TALLER: &str = "[data-testid=\"diff-taller\"]";
const DIFF_SHORTER: &str = "[data-testid=\"diff-shorter\"]";
const DIFF_WRAP: &str = "[data-testid=\"diff-wrap\"]";
const DIFF_LINES: &str = "[data-testid=\"diff-lines\"]";

/// The file the review journey adds to its commit. It is long enough that the
/// Diff overflows its file list, which the reading-position check needs.
const REVIEW_FIXTURE_FILE: &str = "long-review.txt";
const REVIEW_FIXTURE_LINES: usize = 400;
/// Long enough that a line wraps in the modal, so wrapping changes every
/// line's height and the reading-position checks see the lines move.
const FILLER: &str = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore et dolore magna aliqua ut enim ad minim veniam quis nostrud exercitation ullamco laboris";

/// Moves the file list to the middle of its overflow. Reports how far it can
/// scroll (`room`) and where it landed (`top`); the caller requires both to be
/// positive, so a fixture that does not overflow fails instead of passing.
const DIFF_SCROLL_TO_MIDDLE: &str = r#"
    const pane = document.querySelector('[data-testid="diff-files"]');
    const room = pane.scrollHeight - pane.clientHeight;
    pane.scrollTop = Math.floor(room / 2);
    return { room, top: pane.scrollTop };
"#;
const DIFF_PANE_HEIGHT: &str = r#"
    return document.querySelector('[data-testid="diff-files"]').scrollHeight;
"#;
const DIFF_SCROLL_TOP: &str = r#"
    return document.querySelector('[data-testid="diff-files"]').scrollTop;
"#;

/// The state of the diff viewer open in the modal: its box, its file list's
/// selection, and the height limit its file list sits under.
const DIFF_VIEWER_STATE: &str = r#"
    const viewer = document.querySelector('[data-testid="diff-viewer"]');
    const pane = document.querySelector('[data-testid="diff-files"]');
    const box = viewer.getBoundingClientRect();
    const current = document.querySelector('[data-testid="diff-file-nav-item"][aria-current="true"]');
    return {
        current: current ? current.dataset.path : null,
        viewerWidth: box.width,
        viewerHeight: box.height,
        innerWidth: window.innerWidth,
        innerHeight: window.innerHeight,
        paneMaxHeight: parseFloat(getComputedStyle(pane.parentElement).maxHeight),
        pressed: document.querySelector('[data-testid="diff-maximize"]').getAttribute('aria-pressed'),
    };
"#;

/// The text of the first diff line not scrolled past the top of the file list,
/// and how far its top is below the list's top. Which line the reader is at,
/// as opposed to which pixel offset.
const DIFF_TOP_LINE: &str = r#"
    const pane = document.querySelector('[data-testid="diff-files"]');
    const top = pane.getBoundingClientRect().top;
    for (const row of pane.querySelectorAll('[data-line-kind="addition"]')) {
        const box = row.getBoundingClientRect();
        if (box.bottom > top + 1) return { text: row.textContent.trim(), below: box.top - top };
    }
    return null;
"#;

/// The old and new gutter cells of one added line and one removed line.
const DIFF_GUTTERS: &str = r#"
    const cells = (row) => row ? [...row.children].slice(0, 2).map((c) => c.textContent.trim()) : null;
    return {
        added: cells(document.querySelector('[data-line-kind="addition"]')),
        removed: cells(document.querySelector('[data-line-kind="deletion"]')),
    };
"#;

async fn diff_viewer_state(driver: &WebDriver) -> Result<Value> {
    Ok(driver.execute(DIFF_VIEWER_STATE, vec![]).await?.json().clone())
}

/// Places the file list at the middle of its overflow, then waits until the
/// offset and the selected file have settled before reading them. The reader's
/// position is captured only when the list sits at the offset that was set and
/// two consecutive reads agree, so a reactive re-render that resets the list or
/// the selection is not mistaken for the starting point. Returns the offset and
/// the viewer's state. The selected file must be exactly `REVIEW_FIXTURE_FILE`
/// and the offset must be nonzero. Fails with the last reading once
/// `RENDER_DEADLINE` passes.
async fn settle_reading_position(driver: &WebDriver) -> Result<(f64, Value)> {
    let scroll = driver.execute(DIFF_SCROLL_TO_MIDDLE, vec![]).await?.json().clone();
    if number_at(&scroll, "room")? <= 0.0 {
        bail!("the file list cannot scroll, so its reading position is not tested: {scroll}");
    }
    let target = number_at(&scroll, "top")?;
    if target <= 0.0 {
        bail!("the reader's starting offset in the file list is not past the top: {scroll}");
    }
    let expected = json!(REVIEW_FIXTURE_FILE);
    let started = Instant::now();
    let mut previous: Option<(f64, Value)> = None;
    loop {
        let top = driver
            .execute(DIFF_SCROLL_TOP, vec![])
            .await?
            .json()
            .as_f64()
            .context("the file list reports no scroll offset")?;
        let state = diff_viewer_state(driver).await?;
        let on_fixture = state.get("current") == Some(&expected);
        let reading = (top, state);
        let stable = previous.as_ref().is_some_and(|(prev_top, prev_state)| {
            (prev_top - top).abs() <= 1.0 && prev_state.get("current") == reading.1.get("current")
        });
        if on_fixture && top > 0.0 && (top - target).abs() <= 1.0 && stable {
            return Ok((target, reading.1));
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!(
                "the reading position did not settle at {target}px: the file list is at {top}px with selection {:?}",
                reading.1.get("current")
            );
        }
        previous = Some(reading);
        tokio::time::sleep(POLL).await;
    }
}

fn number_at(state: &Value, key: &str) -> Result<f64> {
    state
        .get(key)
        .and_then(Value::as_f64)
        .with_context(|| format!("the diff viewer reports no {key}: {state}"))
}

fn same_file(before: &Value, after: &Value) -> Result<()> {
    if before.get("current") != after.get("current") {
        bail!("the viewer moved from file {:?} to {:?}", before.get("current"), after.get("current"));
    }
    Ok(())
}

/// The line at the top of the file list is `before`, at the same distance from
/// the list's top, in the layout just chosen.
/// Layout settles over a frame or two, so this waits for it.
async fn same_line(driver: &WebDriver, before: &Value, change: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let now = driver.execute(DIFF_TOP_LINE, vec![]).await?.json().clone();
        let below = |v: &Value| v.get("below").and_then(Value::as_f64);
        let near = matches!((below(&now), below(before)), (Some(a), Some(b)) if (a - b).abs() <= 2.0);
        if now.get("text") == before.get("text") && near {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("{change} moved the reader from line {before} to {now}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The file list is still at the offset the reader left it at, to within a pixel.
async fn same_offset(driver: &WebDriver, before: f64, change: &str) -> Result<()> {
    let after = driver
        .execute(DIFF_SCROLL_TOP, vec![])
        .await?
        .json()
        .as_f64()
        .context("the file list reports no scroll offset")?;
    if (before - after).abs() > 1.0 {
        bail!("{change} moved the reading position from {before}px to {after}px");
    }
    Ok(())
}

fn fills_window(state: &Value) -> Result<()> {
    let (width, height) = (number_at(state, "viewerWidth")?, number_at(state, "viewerHeight")?);
    let (inner_width, inner_height) = (number_at(state, "innerWidth")?, number_at(state, "innerHeight")?);
    if width < inner_width - 40.0 || height < inner_height - 40.0 {
        bail!("the maximized viewer is {width}x{height} in a {inner_width}x{inner_height} window");
    }
    Ok(())
}

/// The board's Diff viewer: gutters tell the old and new sides apart, resize
/// and maximize keep the file the reader is on, and wrapping switches on. The
/// window is then made small, and maximizing still fills it.
async fn check_diff_viewer_controls(driver: &WebDriver) -> Result<()> {
    let gutters = driver.execute(DIFF_GUTTERS, vec![]).await?.json().clone();
    let digits = |cell: Option<&Value>| cell.and_then(Value::as_str).is_some_and(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()));
    let empty = |cell: Option<&Value>| cell.and_then(Value::as_str) == Some("");
    let added = gutters.get("added").and_then(Value::as_array).map(Vec::as_slice);
    let removed = gutters.get("removed").and_then(Value::as_array).map(Vec::as_slice);
    // The board's Diff holds only added files here, so a removed line is
    // checked only when one is shown; the host tests cover the old side.
    let Some(added) = added else {
        bail!("the diff has no added line to read gutters from: {gutters}");
    };
    if !(empty(added.first()) && digits(added.get(1))) {
        bail!("an added line does not show only its new line number: {added:?}");
    }
    if let Some(removed) = removed {
        if !(digits(removed.first()) && empty(removed.get(1))) {
            bail!("a removed line does not show only its old line number: {removed:?}");
        }
    }

    // The reader is placed in the middle of the file list first, so the file
    // and offset they were on are what every later check compares against.
    let (offset, start) = settle_reading_position(driver).await?;
    let line = driver.execute(DIFF_TOP_LINE, vec![]).await?.json().clone();
    if line.is_null() {
        bail!("the file list shows no added line to track the reading position by");
    }
    click(driver, DIFF_MAXIMIZE, "Maximize").await?;
    same_line(driver, &line, "Maximize").await?;
    let maximized = diff_viewer_state(driver).await?;
    if maximized.get("pressed").and_then(Value::as_str) != Some("true") {
        bail!("Maximize does not report that the viewer is maximized: {maximized}");
    }
    fills_window(&maximized)?;
    same_file(&start, &maximized)?;
    if attribute(driver, DIFF_TALLER, "disabled").await?.is_none() {
        bail!("Taller is still offered while the viewer is maximized");
    }
    click(driver, DIFF_MAXIMIZE, "Restore").await?;
    same_line(driver, &line, "Restore").await?;
    let restored = diff_viewer_state(driver).await?;
    if restored.get("pressed").and_then(Value::as_str) != Some("false") {
        bail!("Restore does not report that the viewer is back in the modal: {restored}");
    }
    if number_at(&restored, "viewerHeight")? >= number_at(&restored, "innerHeight")? - 40.0 {
        bail!("the restored viewer still fills the window: {restored}");
    }
    same_file(&start, &restored)?;
    same_offset(driver, offset, "Maximize and Restore").await?;

    // Taller and shorter change the file list's limit, one step at a time.
    click(driver, DIFF_TALLER, "Taller").await?;
    let taller = diff_viewer_state(driver).await?;
    same_offset(driver, offset, "Taller").await?;
    click(driver, DIFF_SHORTER, "Shorter").await?;
    click(driver, DIFF_SHORTER, "Shorter").await?;
    let shorter = diff_viewer_state(driver).await?;
    same_offset(driver, offset, "Shorter").await?;
    if attribute(driver, DIFF_SHORTER, "disabled").await?.is_none() {
        bail!("Shorter is still offered at its shortest size");
    }
    let (short, default, tall) = (
        number_at(&shorter, "paneMaxHeight")?,
        number_at(&start, "paneMaxHeight")?,
        number_at(&taller, "paneMaxHeight")?,
    );
    if !(short < default && default < tall) {
        bail!("the size steps do not order shorter {short}px, default {default}px, taller {tall}px");
    }
    same_file(&start, &shorter)?;
    same_file(&start, &taller)?;

    // Wrapping is a switch on the diff's own lines.
    let unwrapped_height = driver.execute(DIFF_PANE_HEIGHT, vec![]).await?.json().as_f64().unwrap_or(0.0);
    click(driver, DIFF_WRAP, "Wrap").await?;
    let wrapped = attribute(driver, DIFF_LINES, "class").await?.unwrap_or_default();
    if !wrapped.contains("whitespace-pre-wrap") {
        bail!("Wrap does not wrap the diff's lines: {wrapped}");
    }
    // Wrapping must reflow the text, not only switch a class, and keep the
    // reader on the same line.
    same_line(driver, &line, "Wrap").await?;
    let wrapped_height = driver.execute(DIFF_PANE_HEIGHT, vec![]).await?.json().as_f64().unwrap_or(0.0);
    if wrapped_height <= unwrapped_height {
        bail!("Wrap did not reflow the lines: the diff is {wrapped_height}px tall, {unwrapped_height}px before");
    }
    click(driver, DIFF_WRAP, "No wrap").await?;
    same_line(driver, &line, "No wrap").await?;
    let unwrapped = attribute(driver, DIFF_LINES, "class").await?.unwrap_or_default();
    if unwrapped.contains("whitespace-pre-wrap") {
        bail!("No wrap leaves the diff's lines wrapped: {unwrapped}");
    }

    // A small window: maximizing still fills it, and the file is unchanged.
    driver.set_window_rect(0, 0, 900, 600).await.context("could not size the window small")?;
    click(driver, DIFF_MAXIMIZE, "Maximize in a small window").await?;
    let small = diff_viewer_state(driver).await?;
    fills_window(&small)?;
    same_file(&start, &small)?;
    click(driver, DIFF_MAXIMIZE, "Restore in a small window").await?;
    let small_restored = diff_viewer_state(driver).await?;
    same_file(&start, &small_restored)?;
    same_offset(driver, offset, "a small window's Restore").await?;

    // Escape leaves the maximized view and does not close what is around it.
    click(driver, DIFF_MAXIMIZE, "Maximize before Escape").await?;
    driver.action_chain().send_keys(Key::Escape).perform().await.context("could not press Escape")?;
    let started = Instant::now();
    loop {
        let state = diff_viewer_state(driver).await.context("Escape closed the diff viewer instead of restoring it")?;
        if state.get("pressed").and_then(Value::as_str) == Some("false") {
            same_file(&start, &state)?;
            break;
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("Escape did not restore the maximized viewer: {state}");
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

const HR_COMMIT_ERROR: &str = "[data-testid=\"human-review-commit-error\"]";
const HR_COMMIT_RETRY: &str = "[data-testid=\"human-review-commit-retry\"]";

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_is_unverified_while_the_branch_cannot_be_read_and_recovers_on_retry() {
    let context = TestContext::new("human_review_unverified").expect("harness setup");
    let outcome = unverified_journey(&context).await;
    context.finish(outcome);
}

async fn unverified_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, _gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("human-review-unverified").await?;
    let outcome = unverified(session.driver(), &agent, &repository).await;
    context.close_session(session, "human-review-unverified", &outcome).await?;
    outcome
}

/// The Project's repository becomes unreadable after the approval. The panel
/// must not keep the approval current, must not show stale details, and must
/// offer a retry. Once the repository reads again, the approval is current.
async fn unverified(driver: &WebDriver, agent: &FakeAgent, repository: &GitFixture) -> Result<()> {
    release_coverage_poll(driver).await?;
    let executed = execute_one_task(driver, agent, repository).await?;
    open_reviewed_drawer_to_approve(driver, &executed).await?;
    await_approval(driver, HR_APPROVE, "Approve the commit on screen").await?;
    click(driver, HR_APPROVE, "Approve the commit on screen").await?;
    await_data_approval(driver, "current", "the approval before the repository is unreadable").await?;

    // Every coverage read now runs in a directory that does not exist, so
    // each one fails. The repository is restored before anything is reported.
    let path = repository.path.clone();
    let aside = path.with_file_name("fixture-repo-unreadable");
    std::fs::rename(&path, &aside).context("could not make the repository unreadable")?;
    let checked = unverified_while_unreadable(driver).await;
    let restored = std::fs::rename(&aside, &path).context("could not restore the repository");
    restored?;
    checked?;

    await_data_approval(driver, "current", "the approval once the repository reads again").await?;
    capture_evidence(driver, "E-current-after-the-branch-reads-again").await
}

async fn unverified_while_unreadable(driver: &WebDriver) -> Result<()> {
    let error = await_text(driver, HR_COMMIT_ERROR, |t| t.contains("could not be read"), "the unreadable branch to be reported").await?;
    await_data_approval(driver, "unknown", &format!("the approval while the branch is unreadable, shown as: {error}")).await?;
    if count(driver, HR_APPROVAL_STALE).await? != 0 {
        bail!("stale details are shown for a branch that could not be read");
    }
    let class = attribute(driver, HR_APPROVED, "class").await?.unwrap_or_default();
    if class.contains("emerald") {
        bail!("an approval that could not be checked is styled as current: {class}");
    }
    capture_evidence(driver, "D-unverified-while-the-branch-cannot-be-read").await?;
    // Asking again while the repository is still unreadable must not turn the
    // approval current.
    click(driver, HR_COMMIT_RETRY, "Ask again about the branch").await?;
    await_data_approval(driver, "unknown", "the approval after asking again while unreadable").await
}

// --- Review again -----------------------------------------------------------

const HR_REVIEW_AGAIN: &str = "[data-testid=\"task-drawer-review-again\"]";
const HR_APPROVE_LOCAL: &str = "[data-testid=\"human-review-approve-local\"]";

fn arrivals_of(task: &Value) -> Result<u64> {
    task.pointer("/human_review/arrivals")
        .and_then(Value::as_u64)
        .context("the task records no review arrival count")
}

#[tokio::test(flavor = "multi_thread")]
async fn review_again_opens_a_fresh_review_of_a_published_task_and_keeps_its_pull_request() {
    let context = TestContext::new("human_review_again").expect("harness setup");
    let outcome = review_again_journey(&context).await;
    context.finish(outcome);
}

async fn review_again_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("review-again").await?;
    let outcome = review_again_from_pr_created(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "review-again", &outcome).await?;
    let executed = outcome?;

    assert_persisted(&root, &executed, "human_review")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] || persisted.pr_error.is_some() {
        bail!(
            "the task file holds review {:?} with pull request error {:?} after Review again",
            persisted.entries,
            persisted.pr_error
        );
    }
    Ok(())
}

/// PR Created: Review again moves the Task to Human Review with a fresh, undecided
/// arrival. The approval stays in history, and the branch, the pull request and
/// the remote branch are the same as before. Nothing is published and no second
/// pull request is opened.
async fn review_again_from_pr_created(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<ExecutedTask> {
    let (executed, pr_url) = approve_and_open_the_pull_request(driver, agent, gh, repository).await?;
    let before = read_task(driver, &executed).await?;
    let branch = branch_of(&before)?;
    let tip_before = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let origin_before = repository.origin_tip(&branch)?;
    let arrivals_before = arrivals_of(&before)?;
    let creates_before = gh.create_attempts()?;

    open_reviewed_drawer(driver, &executed).await?;
    ui::visible(driver, HR_REVIEW_AGAIN).await.context("Review again is not offered for a PR Created task")?;

    // --- The action under test --------------------------------------------
    click(driver, HR_REVIEW_AGAIN, "Review again").await?;

    let reopened = await_task(driver, &executed, "Human Review again", |t| status_of(t) == Some("human_review")).await?;
    if arrivals_of(&reopened)? != arrivals_before + 1 {
        bail!("Review again should open one fresh arrival: {arrivals_before} became {:?}", arrivals_of(&reopened));
    }
    if review_entries(&reopened) != vec![("approved".to_string(), None)] {
        bail!("the earlier approval should stay in history, the task shows {:?}", review_entries(&reopened));
    }
    if reopened.get("pr_url").and_then(Value::as_str) != Some(pr_url.as_str()) {
        bail!("the task no longer records {pr_url}: {:?}", reopened.get("pr_url"));
    }
    if reopened.get("branch_name").and_then(Value::as_str) != Some(branch.as_str()) {
        bail!("the task's branch changed from {branch}");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(tip_before.as_str()) {
        bail!("Review again changed the checkout's branch from {tip_before}");
    }
    if repository.origin_tip(&branch)? != origin_before {
        bail!("Review again published {branch}: origin moved from {origin_before:?}");
    }
    if gh.create_attempts()? != creates_before || gh.pr_for(&branch)?.as_deref() != Some(pr_url.as_str()) {
        bail!("Review again changed the pull request: gh now holds {:?}", gh.pr_for(&branch)?);
    }

    // The undecided arrival offers the decision, and not a second Review again.
    ui::visible(driver, HR_REQUEST_CHANGES).await.context("Request Changes is not offered for the fresh arrival")?;
    assert_not_offered(driver, HR_REVIEW_AGAIN, "Review again, on an undecided arrival").await?;
    close_drawer(driver).await?;
    Ok(executed)
}

#[tokio::test(flavor = "multi_thread")]
async fn review_again_is_not_offered_for_an_approval_without_a_pull_request() {
    let context = TestContext::new("human_review_again_refused").expect("harness setup");
    let outcome = review_again_refused_journey(&context).await;
    context.finish(outcome);
}

async fn review_again_refused_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("review-again-refused").await?;
    let outcome = refuse_review_again_without_a_pull_request(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "review-again-refused", &outcome).await?;
    let executed = outcome?;

    assert_persisted(&root, &executed, "human_review")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] {
        bail!("a refused Review again changed the decisions to {:?}", persisted.entries);
    }
    Ok(())
}

/// Approved Human Review with no pull request: the drawer offers no Review
/// again, so nothing is reopened and gh opens nothing.
async fn refuse_review_again_without_a_pull_request(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<ExecutedTask> {
    let executed = execute_one_task(driver, agent, repository).await?;
    open_reviewed_drawer_to_approve(driver, &executed).await?;
    await_approval(driver, HR_APPROVE_LOCAL, "the local approval").await?;
    click(driver, HR_APPROVE_LOCAL, "Approve for local delivery").await?;
    ui::visible(driver, HR_APPROVED).await.context("the drawer does not say Approved")?;
    assert_not_offered(driver, HR_REVIEW_AGAIN, "Review again, for an approval without a pull request").await?;

    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") || review_entries(&task) != vec![("approved".to_string(), None)] {
        bail!("the approval should stand in Human Review: {task}");
    }
    if gh.create_attempts()? != 0 {
        bail!("a local approval opened a pull request");
    }
    close_drawer(driver).await?;
    Ok(executed)
}

const LINKED_PR_URL: &str = "https://github.com/slashit-acceptance/fixture/pull/1";

#[tokio::test(flavor = "multi_thread")]
async fn review_again_reopens_an_approved_review_with_a_linked_pull_request_without_publishing() {
    let context = TestContext::new("human_review_again_linked").expect("harness setup");
    let outcome = review_again_linked_journey(&context).await;
    context.finish(outcome);
}

async fn review_again_linked_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("review-again-linked").await?;
    let outcome = review_again_from_linked_approval(session.driver(), &agent, &gh, &repository).await;
    context.close_session(session, "review-again-linked", &outcome).await?;
    let executed = outcome?;

    assert_persisted(&root, &executed, "human_review")?;
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.entries != vec![("approved".to_string(), None)] || persisted.pr_error.is_some() {
        bail!(
            "the task file holds review {:?} with pull request error {:?} after Review again",
            persisted.entries,
            persisted.pr_error
        );
    }
    Ok(())
}

/// Approved Human Review with an existing linked pull request: Review again
/// opens one fresh undecided arrival. The approval and its history stay, and the
/// pull request, branch, Checkout and branch tip are the ones before. Nothing is
/// published and gh opens no second pull request.
async fn review_again_from_linked_approval(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<ExecutedTask> {
    let executed = execute_one_task(driver, agent, repository).await?;
    open_reviewed_drawer_to_approve(driver, &executed).await?;
    await_approval(driver, HR_APPROVE_LOCAL, "the local approval").await?;
    click(driver, HR_APPROVE_LOCAL, "Approve for local delivery").await?;
    ui::visible(driver, HR_APPROVED).await.context("the drawer does not say Approved")?;

    // Link an existing pull request to the approved Task. The approval stays
    // in Human Review and now sits beside a linked pull request.
    ui::invoke(driver, "link_pr", json!({ "taskId": executed.id, "prUrl": LINKED_PR_URL })).await?;
    let linked = await_task(driver, &executed, "the linked pull request", |t| {
        t.get("pr_url").and_then(Value::as_str) == Some(LINKED_PR_URL)
    })
    .await?;
    if status_of(&linked) != Some("human_review") || review_entries(&linked) != vec![("approved".to_string(), None)] {
        bail!("linking a pull request should leave the approval in Human Review: {linked}");
    }
    let branch = branch_of(&linked)?;
    let checkout_before = linked.get("worktree_path").cloned();

    // --- Before the action under test -------------------------------------
    let before = read_task(driver, &executed).await?;
    let tip_before = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let origin_before = repository.origin_tip(&branch)?;
    let arrivals_before = arrivals_of(&before)?;
    let creates_before = gh.create_attempts()?;
    let entries_before = review_entries(&before);
    let pr_before = gh.pr_for(&branch)?;

    // --- The action under test --------------------------------------------
    click(driver, HR_REVIEW_AGAIN, "Review again").await?;

    let reopened = await_task(driver, &executed, "Human Review again", |t| {
        arrivals_of(t).is_ok_and(|n| n == arrivals_before + 1)
    })
    .await?;
    if status_of(&reopened) != Some("human_review") {
        bail!("Review again should leave the Task in Human Review: {:?}", status_of(&reopened));
    }
    if review_entries(&reopened) != entries_before {
        bail!("Review again changed the review history from {entries_before:?} to {:?}", review_entries(&reopened));
    }
    if reopened.get("pr_url").and_then(Value::as_str) != Some(LINKED_PR_URL) {
        bail!("the task no longer records {LINKED_PR_URL}: {:?}", reopened.get("pr_url"));
    }
    if reopened.get("branch_name").and_then(Value::as_str) != Some(branch.as_str()) {
        bail!("the task's branch changed from {branch}");
    }
    if reopened.get("worktree_path").cloned() != checkout_before {
        bail!("Review again changed the Task Checkout from {checkout_before:?}");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(tip_before.as_str()) {
        bail!("Review again changed the checkout's branch from {tip_before}");
    }
    if repository.origin_tip(&branch)? != origin_before {
        bail!("Review again published {branch}: origin moved from {origin_before:?}");
    }
    if gh.create_attempts()? != creates_before || gh.pr_for(&branch)? != pr_before {
        bail!("Review again changed the pull requests: gh now holds {:?}", gh.pr_for(&branch)?);
    }

    // The undecided arrival offers the decision, and not a second Review again.
    ui::visible(driver, HR_REQUEST_CHANGES).await.context("Request Changes is not offered for the fresh arrival")?;
    assert_not_offered(driver, HR_REVIEW_AGAIN, "Review again, on an undecided arrival").await?;
    close_drawer(driver).await?;
    Ok(executed)
}

// --- A published pull request that another clone moved ----------------------

const DRAWER_PR_REFRESH: &str = "[data-testid=\"task-drawer-pr-refresh\"]";
const HR_PUBLISHED: &str = "[data-testid=\"human-review-published\"]";
const HR_STALE_BOX: &str = "[data-testid=\"human-review-approval-stale\"]";

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_pushed_to_by_another_clone_is_not_shown_as_covered_by_the_approval() {
    let context = TestContext::new("human_review_published_head").expect("harness setup");
    let outcome = published_head_journey(&context).await;
    context.finish(outcome);
}

async fn published_head_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, WORK_FILE);
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("published-head").await?;
    let outcome = published_head_moved(session.driver(), &agent, &gh, &repository, &root).await;
    context.close_session(session, "published-head", &outcome).await?;
    outcome
}

/// The pull request opens at the approved commit A, so the approval covers it.
/// Another clone then pushes B to the same branch, and GitHub reports B. This
/// clone never fetches, so the branch still names A. The panel must not keep
/// showing the approval as covering the pull request, and when GitHub gives no
/// head it must say the pull request is not verified.
async fn published_head_moved(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
    root: &Path,
) -> Result<()> {
    let (executed, _pr_url) = approve_and_open_the_pull_request(driver, agent, gh, repository).await?;
    let task = read_task(driver, &executed).await?;
    let branch = branch_of(&task)?;
    let approved = repository.branch_tip(&branch)?.context("the task branch is missing")?;
    let record_before = approval_record(&task);
    if record_before != [("approved".to_string(), Some(approved.clone()))] {
        bail!("the approval does not record the approved commit before the move: {record_before:?}");
    }

    open_reviewed_drawer(driver, &executed).await?;
    await_data_approval(driver, "current", "the approval of a pull request opened at the approved commit").await?;
    capture_evidence(driver, &format!("E-published-head-at-approved-{}", &approved[..12])).await?;
    close_drawer(driver).await?;

    // Another clone pushes B to the pull request's branch. Nothing here fetches it.
    let moved = push_from_another_clone(repository, &branch, root)?;
    if repository.origin_tip(&branch)?.as_deref() != Some(moved.as_str()) {
        bail!("the other clone's push did not reach origin");
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(approved.as_str()) {
        bail!("the Task's own branch moved, but only the pull request should have");
    }

    // GitHub now reports B, and the drawer asks for it.
    gh.script_pr_view(&pr_view_answer(Some(&moved)))?;
    open_reviewed_drawer(driver, &executed).await?;
    dismiss_toasts(driver).await?;
    click(driver, DRAWER_PR_REFRESH, "Refresh the pull request's status").await?;
    await_data_approval(driver, "published-moved", "the approval once GitHub reports another head").await?;
    let shown = await_text(
        driver,
        HR_APPROVED,
        |t| t.contains(&moved[..12]) && t.contains(&approved[..12]),
        "the approval to name both commits",
    )
    .await?;
    let class = attribute(driver, HR_APPROVED, "class").await?.unwrap_or_default();
    if class.contains("emerald") {
        bail!("the approval is styled as current while the pull request is at another commit: {shown}");
    }
    await_text(
        driver,
        HR_PUBLISHED,
        |t| t.contains("require review") && t.contains(&moved[..12]) && t.contains(&approved[..12]),
        "the note that changes after the approved commit need review, naming both commits",
    )
    .await?;

    // The state above is settled before these are read. Renewal is offered only
    // in the stale view, so both the renewal control and the box that holds it
    // must be absent, while the branch and the approval record stay as they were.
    let (renewals, stale_boxes) = (count(driver, HR_APPROVE_AGAIN).await?, count(driver, HR_STALE_BOX).await?);
    if renewals != 0 || stale_boxes != 0 {
        bail!(
            "the stale approval box is shown while the pull request moved, \
             with {renewals} renewal control(s) and {stale_boxes} stale box(es)"
        );
    }
    if repository.branch_tip(&branch)?.as_deref() != Some(approved.as_str()) {
        bail!("the Task's own branch moved while only the pull request should have");
    }
    let record_after = approval_record(&read_task(driver, &executed).await?);
    if record_after != record_before {
        bail!("the approval record changed while the pull request moved: {record_before:?} -> {record_after:?}");
    }
    capture_evidence(driver, &format!("F-published-head-{}-approval-{}", &moved[..12], &approved[..12])).await?;

    // GitHub answers without a head: the pull request is unverified, not current.
    gh.script_pr_view(&pr_view_answer(None))?;
    click(driver, DRAWER_PR_REFRESH, "Refresh the pull request's status again").await?;
    await_data_approval(driver, "published-unverified", "the approval once GitHub names no head").await?;
    await_text(driver, HR_PUBLISHED, |t| t.contains("did not name"), "the reason the head is not verified").await?;
    capture_evidence(driver, &format!("G-published-head-unverified-approval-{}", &approved[..12])).await?;
    Ok(())
}

fn pr_view_answer(head: Option<&str>) -> Value {
    let mut answer = json!({
        "state": "OPEN",
        "number": 1,
        "mergeable": "MERGEABLE",
        "reviewDecision": "",
        "statusCheckRollup": [],
        "baseRefName": "main",
        "isCrossRepository": false,
    });
    if let Some(head) = head {
        answer["headRefOid"] = json!(head);
    }
    answer
}

/// Another clone of the fixture's origin commits to `branch` and pushes it, the
/// way a collaborator would. It returns the commit it pushed. The Task's own
/// checkout is not touched.
pub(super) fn push_from_another_clone(repository: &GitFixture, branch: &str, root: &Path) -> Result<String> {
    let origin = repository.origin_path()?;
    let origin = origin.to_str().context("the origin path is not UTF-8")?;
    let clone = root.join("another-clone");
    let clone_path = clone.to_str().context("the clone path is not UTF-8")?;
    let run = |dir: &Path, args: &[&str]| -> Result<String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .with_context(|| format!("could not run git {args:?}"))?;
        if !output.status.success() {
            bail!("git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    run(root, &["clone", "-q", origin, clone_path])?;
    run(&clone, &["config", "user.email", "test@example.com"])?;
    run(&clone, &["config", "user.name", "Test"])?;
    run(&clone, &["checkout", "-q", branch])?;
    std::fs::write(clone.join("pushed-elsewhere.txt"), "from another clone\n")?;
    run(&clone, &["add", "."])?;
    run(&clone, &["commit", "-q", "-m", "pushed from another clone"])?;
    run(&clone, &["push", "-q", "origin", branch])?;
    run(&clone, &["rev-parse", "HEAD"])
}
