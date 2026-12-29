// SPDX-License-Identifier: MPL-2.0
//! Needs you: which tasks cannot make progress without the user.
//!
//! Nothing about attention is stored, so every journey reads it where a
//! person does -- the card chip, the header count, the project rail -- and
//! holds it against the record the product reports and, across a restart,
//! against the task file. Tasks reach Error and Human Review either through a
//! real run or through `update_task_status`, which is what dragging a card
//! sends.

use super::human_review::{
    attribute, await_approval, await_task, click, install_fakes, open_reviewed_drawer, open_reviewed_drawer_to_approve,
    persisted_review, read_task, view_changes_to_approve, HR_APPROVE, HR_APPROVED, HR_DELIVERY, HR_FEEDBACK,
    HR_REQUEST_CHANGES, HR_RETRY_PR, HR_SEND_FEEDBACK, FEEDBACK,
};
use super::*;
use slashit_acceptance::fake_gh::{self, FakeGh};

const HEADER_NEEDS_YOU: &str = "[data-testid=\"header-needs-you\"]";
const HR_DELIVERING: &str = "[data-testid=\"human-review-delivering\"]";
const HR_ATTEMPT: &str = "[data-testid=\"human-review-attempt\"]";
const PR_CREATED_COLUMN: &str = "[data-testid=\"column-prcreated\"]";

/// Long enough that a 250 ms poll sees the attempt running, the way a person
/// sees a real push and GitHub round trip.
const SLOW_CREATE_SECONDS: u32 = 4;
/// Long enough for the retry after the restart to still be running once the
/// journey has closed the drawer, switched projects and read the rail.
const SLOW_UNSELECTED_SECONDS: u32 = 10;

/// What one card shows, read in one pass so the parts agree with each other.
#[derive(Debug, Clone, Default)]
pub(super) struct Card {
    /// `data-reason` of the "Needs you" chip, if there is one.
    pub(super) reason: Option<String>,
    pub(super) chip_text: Option<String>,
    chip_classes: Option<String>,
    delivering: bool,
    /// The text of the card's human decision badge, if shown.
    decision: Option<String>,
    sync_pr: bool,
    /// Every link on the card.
    links: Vec<String>,
    text: String,
    highlighted: bool,
    focused: bool,
    /// The card's own pixel is what is on screen at its centre.
    on_screen: bool,
}

const READ_CARD: &str = r#"
const card = document.querySelector(`[data-card-task-id="${arguments[0]}"]`);
if (!card) return null;
const chip = card.querySelector('[data-testid="task-card-attention"]');
const decision = card.querySelector('[data-testid="task-card-human-decision"]');
const r = card.getBoundingClientRect();
const x = r.left + r.width / 2, y = r.top + Math.min(r.height / 2, 24);
const hit = (x >= 0 && y >= 0 && x < innerWidth && y < innerHeight) ? document.elementFromPoint(x, y) : null;
return {
  reason: chip ? chip.getAttribute('data-reason') : null,
  chip_text: chip ? chip.textContent.trim() : null,
  chip_classes: chip ? chip.className : null,
  delivering: !!card.querySelector('[data-testid="task-card-delivering"]'),
  decision: decision ? decision.textContent.trim() : null,
  sync_pr: !!card.querySelector('[data-testid="task-card-sync-pr"]'),
  links: [...card.querySelectorAll('a[href]')].map(a => a.getAttribute('href')),
  text: card.textContent,
  highlighted: card.getAttribute('data-attention-highlight') === 'true',
  focused: document.activeElement === card,
  on_screen: !!hit && card.contains(hit),
};
"#;

async fn card(driver: &WebDriver, task_id: &str) -> Result<Option<Card>> {
    let found = page(driver, READ_CARD, vec![Value::String(task_id.to_string())]).await?;
    if found.is_null() {
        return Ok(None);
    }
    let text = |key: &str| found.get(key).and_then(Value::as_str).map(str::to_string);
    let flag = |key: &str| found.get(key).and_then(Value::as_bool).unwrap_or(false);
    Ok(Some(Card {
        reason: text("reason"),
        chip_text: text("chip_text"),
        chip_classes: text("chip_classes"),
        delivering: flag("delivering"),
        decision: text("decision"),
        sync_pr: flag("sync_pr"),
        links: found
            .get("links")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        text: text("text").unwrap_or_default(),
        highlighted: flag("highlighted"),
        focused: flag("focused"),
        on_screen: flag("on_screen"),
    }))
}

/// Wait until the card for `task_id` satisfies `accept`.
async fn await_card(
    driver: &WebDriver,
    task_id: &str,
    what: &str,
    accept: impl Fn(&Card) -> bool,
) -> Result<Card> {
    let started = Instant::now();
    let mut last = None;
    loop {
        if let Some(shown) = card(driver, task_id).await? {
            if accept(&shown) {
                return Ok(shown);
            }
            last = Some(shown);
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the card for {task_id} never showed {what}; it last showed {last:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

pub(super) async fn await_reason(driver: &WebDriver, task_id: &str, reason: Option<&str>) -> Result<Card> {
    await_card(driver, task_id, &format!("attention {reason:?}"), |c| {
        c.reason.as_deref() == reason && !c.delivering
    })
    .await
}

async fn header_count(driver: &WebDriver) -> Result<Option<u64>> {
    Ok(attribute(driver, HEADER_NEEDS_YOU, "data-count")
        .await?
        .and_then(|c| c.parse().ok()))
}

pub(super) async fn await_header(driver: &WebDriver, expected: u64) -> Result<()> {
    let started = Instant::now();
    loop {
        let shown = header_count(driver).await?;
        if shown == Some(expected) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the header never said Needs you: {expected}; it says {shown:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The rail's badge for a project; `None` when it shows none.
async fn rail_count(driver: &WebDriver, project_id: &str) -> Result<Option<u64>> {
    let found = page(
        driver,
        "const e = document.querySelector(arguments[0]); return e ? e.getAttribute('data-count') : null;",
        vec![Value::String(format!("[data-testid=\"rail-attention-{project_id}\"]"))],
    )
    .await?;
    Ok(found.as_str().and_then(|c| c.parse().ok()))
}

pub(super) async fn await_rail(driver: &WebDriver, project_id: &str, expected: Option<u64>) -> Result<()> {
    let started = Instant::now();
    loop {
        let shown = rail_count(driver, project_id).await?;
        if shown == expected {
            return Ok(());
        }
        // Longer than a render: an unselected project is read on the rail's
        // own poll.
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the rail badge for {project_id} never showed {expected:?}; it shows {shown:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn select_project(driver: &WebDriver, project_id: &str) -> Result<()> {
    ui::visible(driver, &format!("[data-testid=\"rail-project-{project_id}\"]"))
        .await?
        .click()
        .await
        .with_context(|| format!("could not select project {project_id}"))?;
    ui::visible(driver, KANBAN_BOARD).await.map(|_| ())
}

async fn move_to(driver: &WebDriver, task_id: &str, status: &str) -> Result<()> {
    ui::invoke(driver, "update_task_status", json!({ "taskId": task_id, "status": status })).await?;
    Ok(())
}

fn assert_chip(card: &Card, reason: &str, text: &str, colour: &str) -> Result<()> {
    if card.reason.as_deref() != Some(reason) || card.chip_text.as_deref() != Some(text) {
        bail!("expected the chip {text:?}, the card shows {:?} ({:?})", card.chip_text, card.reason);
    }
    if !card.chip_classes.as_deref().is_some_and(|c| c.contains(colour)) {
        bail!("the {text:?} chip is not {colour}: {:?}", card.chip_classes);
    }
    Ok(())
}

// --- Journey A: current-project attention ------------------------------------

/// A failed task and an undecided review need the user; a task in the backlog
/// does not. The header counts both, and pressing it walks the board to each
/// in turn, bringing a Human Review card that starts off-screen into view.
#[tokio::test(flavor = "multi_thread")]
async fn the_header_counts_what_needs_you_and_takes_you_to_it() {
    let context = TestContext::new("needs_you_current_project").expect("harness setup");
    let outcome = current_project_journey(&context).await;
    context.finish(outcome);
}

async fn current_project_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("needs-you").await?;
    let outcome = walk_to_what_needs_you(session.driver(), &repository).await;
    context.close_session_with(session, "needs-you", outcome).await
}

async fn walk_to_what_needs_you(driver: &WebDriver, repository: &GitFixture) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    // Narrow enough that Human Review, the fourth column, starts off-screen.
    // Best effort: the precondition below is what the journey relies on.
    let _ = driver.set_window_rect(0, 0, 800, 860).await;

    let Prerequisites { project_id, task_id: failed, .. } =
        create_prerequisites(driver, repository, "Needs you failed", "Never runs.").await?;
    let (review, _) = create_task_in(driver, &project_id, "Needs you review").await?;
    let (ordinary, _) = create_task_in(driver, &project_id, "Needs you ordinary").await?;
    // A persisted AI Review status is not liveness. Moved there by hand it
    // has no executor-owned review run, so it stays put and is not counted as
    // Running.
    let (reviewing, _) = create_task_in(driver, &project_id, "Needs you ai review").await?;
    move_to(driver, &failed, "error").await?;
    move_to(driver, &review, "human_review").await?;
    move_to(driver, &reviewing, "ai_review").await?;

    open_board(driver, &project_id).await?;
    await_header(driver, 2).await?;
    let failed_card = await_reason(driver, &failed, Some("failed")).await?;
    assert_chip(&failed_card, "failed", "Needs you \u{00B7} Failed", "red")?;
    let review_card = await_reason(driver, &review, Some("review")).await?;
    assert_chip(&review_card, "review", "Needs you \u{00B7} Review", "violet")?;
    await_reason(driver, &ordinary, None).await?;
    await_reason(driver, &reviewing, None).await?;
    if attribute(driver, "[data-testid=\"header-running\"]", "data-count").await?.as_deref() != Some("0") {
        bail!("Running counted a persisted AI Review without an owned run");
    }

    // Precondition: the Human Review card is not on screen yet. A window
    // manager may ignore the resize above (a wide Wayland desktop does), and
    // then every column fits; narrowing the board's own horizontal scroller
    // stands in for a narrower window. The scrolling and focusing under test
    // are still the product's.
    page(
        driver,
        "const s = document.querySelector('[data-testid=\"kanban-board\"] .overflow-x-auto'); \
         if (s && s.scrollWidth <= s.clientWidth + 300) { s.style.maxWidth = '700px'; } \
         if (s) { s.scrollLeft = 0; } return null;",
        vec![],
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    if card(driver, &review).await?.is_some_and(|c| c.on_screen) {
        bail!("the Human Review card is already on screen, so this journey cannot prove the header scrolls to it");
    }

    // First press: the first task in board order, the failure in Error.
    click(driver, HEADER_NEEDS_YOU, "Needs you").await?;
    await_card(driver, &failed, "the header's highlight", |c| c.highlighted && c.on_screen).await?;

    // Second press: the review, scrolled into view, outlined and focused.
    click(driver, HEADER_NEEDS_YOU, "Needs you, again").await?;
    let shown = await_card(driver, &review, "the header's highlight, on screen", |c| {
        c.highlighted && c.on_screen && c.focused
    })
    .await?;
    if card(driver, &failed).await?.is_some_and(|c| c.highlighted) {
        bail!("two cards are outlined at once");
    }
    // Pointing at a card changes nothing about it.
    if shown.reason.as_deref() != Some("review") {
        bail!("the highlight changed the card: {shown:?}");
    }
    let listed = ui::invoke(driver, "list_tasks", json!({ "projectId": project_id })).await?;
    for (id, status) in [(&failed, "error"), (&review, "human_review"), (&ordinary, "backlog"), (&reviewing, "ai_review")] {
        let task = find_task(&listed, id).context("a task disappeared")?;
        if status_of(&task) != Some(status) {
            bail!("pressing Needs you moved {id} to {:?}", status_of(&task));
        }
    }

    // The outline is a cue, not a state.
    await_card(driver, &review, "the highlight to fade", |c| !c.highlighted).await?;
    Ok(())
}

// --- Journeys B and E: PR delivery attention, and a restart -------------------

/// Approving with a pull request that cannot be opened: while the attempt
/// runs the task waits on SlashIt, not on the user; once it fails the card
/// says "PR not created" instead of a green Approved, without the raw error.
/// A retry that fails again is visibly a new attempt. After a restart the
/// same reasons are derived from the task file alone, and a retry that
/// succeeds clears the attention and shows the pull request.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_that_was_not_created_needs_you_until_a_retry_opens_it() {
    let context = TestContext::new("needs_you_delivery").expect("harness setup");
    let outcome = delivery_journey(&context).await;
    context.finish(outcome);
}

async fn delivery_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;
    // A second project, to look at the first from while it is not selected.
    let elsewhere = GitFixture::create(&root.join("fixture-repo-elsewhere"))?;
    gh.fail_pr_creation(true)?;
    gh.delay_pr_creation(Some(SLOW_CREATE_SECONDS))?;

    let session = context.start_session("delivery").await?;
    let outcome = fail_delivery_twice(session.driver(), &agent, &gh, &repository, &elsewhere).await;
    let (executed, failed, review, other_project) = context.close_session_with(session, "delivery", outcome).await?;

    // Nothing about attention was written down: the task file holds the
    // decision and the failure, and nothing else is needed to derive it.
    let persisted = persisted_review(&root, &executed.id)?;
    if persisted.status != "human_review" || !persisted.pr_error.is_some() {
        bail!("the task file holds {} with pull request error {:?}", persisted.status, persisted.pr_error);
    }
    for file in toml_files(&root)? {
        let contents = std::fs::read_to_string(&file).unwrap_or_default();
        if contents.contains("needs_you") || contents.contains("attention") {
            bail!("{} persists attention state", file.display());
        }
    }

    gh.fail_pr_creation(false)?;
    // Long enough to switch projects and read the rail while it runs.
    gh.delay_pr_creation(Some(SLOW_UNSELECTED_SECONDS))?;
    let session = context.start_session("delivery-restart").await?;
    let outcome =
        derive_again_and_deliver(session.driver(), &gh, &executed, &failed, &review, &other_project).await;
    context.close_session_with(session, "delivery-restart", outcome).await
}

async fn fail_delivery_twice(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
    elsewhere: &GitFixture,
) -> Result<(ExecutedTask, String, String, String)> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let other_project = create_prerequisites(driver, elsewhere, "Elsewhere", "Never runs.").await?.project_id;
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;
    await_reason(driver, &executed.id, Some("review")).await?;
    await_header(driver, 1).await?;

    open_reviewed_drawer_to_approve(driver, &executed).await?;
    let label = await_approval(driver, HR_APPROVE, "Approve & Create PR").await?;
    if label != "Approve & Create PR" {
        bail!("the drawer offers {label:?}, not Approve & Create PR");
    }
    click(driver, HR_APPROVE, "Approve & Create PR").await?;

    // While the attempt runs: Creating PR, and nothing asked of the user.
    let running = await_card(driver, &executed.id, "Creating PR", |c| c.delivering).await?;
    if running.reason.is_some() {
        bail!("the card asks for the user while its pull request is being opened: {running:?}");
    }
    await_header(driver, 0).await?;
    ui::visible(driver, HR_DELIVERING).await.context("the drawer does not say a pull request is being created")?;

    // Once it fails: PR not created, amber, instead of a green Approved.
    let failed_card = await_reason(driver, &executed.id, Some("pr_not_created")).await?;
    assert_chip(&failed_card, "pr_not_created", "Needs you \u{00B7} PR not created", "amber")?;
    if failed_card.decision.is_some() {
        bail!("the card still shows {:?} beside the failure", failed_card.decision);
    }
    if failed_card.text.contains(fake_gh::CREATE_FAILURE) || failed_card.text.contains("fake gh") {
        bail!("the card shows what gh printed: {:?}", failed_card.text);
    }
    await_header(driver, 1).await?;
    ui::visible(driver, HR_APPROVED).await.context("the drawer lost the approval")?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("failed") {
        bail!("the drawer does not show the pull request as failed");
    }
    await_attempt(driver, 1).await?;

    // A retry that fails again is visibly a new attempt, not nothing.
    click(driver, HR_RETRY_PR, "Retry Create PR").await?;
    let again = await_card(driver, &executed.id, "Creating PR on retry", |c| c.delivering).await?;
    if again.reason.is_some() {
        bail!("the card asks for the user while the retry runs: {again:?}");
    }
    await_text(driver, HR_RETRY_PR, |t| t == "Creating…", "Creating… on the retry button").await?;
    await_header(driver, 0).await?;
    await_reason(driver, &executed.id, Some("pr_not_created")).await?;
    await_attempt(driver, 2).await?;
    if gh.create_attempts()? != 2 {
        bail!("gh pr create ran {} times, expected two failed attempts", gh.create_attempts()?);
    }

    // The other two reasons, for the restart to derive again.
    let (failed, _) = create_task_in(driver, &executed.project_id, "Needs you failed").await?;
    move_to(driver, &failed, "error").await?;
    let (review, _) = create_task_in(driver, &executed.project_id, "Needs you review").await?;
    move_to(driver, &review, "human_review").await?;
    await_header(driver, 3).await?;
    Ok((executed, failed, review, other_project))
}

async fn await_attempt(driver: &WebDriver, number: u64) -> Result<()> {
    let started = Instant::now();
    loop {
        let shown = attribute(driver, HR_ATTEMPT, "data-attempt").await.ok().flatten();
        if shown.as_deref() == Some(number.to_string().as_str()) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the drawer never numbered attempt {number}; it shows {shown:?}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn derive_again_and_deliver(
    driver: &WebDriver,
    gh: &FakeGh,
    executed: &ExecutedTask,
    failed: &str,
    review: &str,
    other_project: &str,
) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    // Seen from another project first: the backend's summary, derived again
    // from the task files, says 3.
    open_board(driver, other_project).await?;
    await_header(driver, 0).await?;
    await_rail(driver, &executed.project_id, Some(3)).await?;
    select_project(driver, &executed.project_id).await?;
    await_header(driver, 3).await?;
    await_reason(driver, failed, Some("failed")).await?;
    await_reason(driver, review, Some("review")).await?;
    let pr_card = await_reason(driver, &executed.id, Some("pr_not_created")).await?;
    if pr_card.decision.is_some() {
        bail!("after a restart the card shows {:?} beside the failure", pr_card.decision);
    }
    await_rail(driver, &executed.project_id, Some(3)).await?;

    open_reviewed_drawer(driver, executed).await?;
    click(driver, HR_RETRY_PR, "Retry Create PR").await?;
    await_card(driver, &executed.id, "Creating PR after the restart", |c| c.delivering && c.reason.is_none()).await?;
    await_header(driver, 2).await?;

    // Switch away while it runs: the backend knows the attempt is running, so
    // the project's badge drops the task before any pull request exists.
    close_drawer(driver).await?;
    select_project(driver, other_project).await?;
    await_rail(driver, &executed.project_id, Some(2)).await?;
    let task = read_task(driver, executed).await?;
    if status_of(&task) != Some("human_review") || gh.create_attempts()? != 3 {
        bail!("the badge was read after the attempt ended, so it proves nothing about one in flight: {task}");
    }
    if task.pointer("/human_review/pr_error").is_none_or(Value::is_null) {
        bail!("the earlier failure is no longer recorded while the retry runs: {task}");
    }
    select_project(driver, &executed.project_id).await?;

    let task = await_task(driver, executed, "PR Created", |t| status_of(t) == Some("pr_created")).await?;
    if gh.create_attempts()? != 3 {
        bail!("expected two failed attempts and one that opened the pull request, saw {}", gh.create_attempts()?);
    }
    let url = task.get("pr_url").and_then(Value::as_str).context("the task records no pull request")?;
    // Answered while its drawer was closed and the board had been mounted
    // again: the new board still reads the outcome.
    open_reviewed_drawer(driver, executed).await?;
    if attribute(driver, HR_DELIVERY, "data-delivery").await?.as_deref() != Some("created") {
        bail!("the drawer does not show the pull request");
    }
    await_reason(driver, &executed.id, None).await?;
    await_header(driver, 2).await?;
    await_card(driver, &executed.id, "a link to the pull request", |c| c.links.iter().any(|l| l == url)).await?;
    assert_card_in_column(driver, PR_CREATED_COLUMN, &executed.title).await
}

// --- Journey C: decision transitions ------------------------------------------

/// Human Review needs the user only while undecided: requesting changes
/// requeues the task and the attention goes with it, the next run brings it
/// back undecided, and an approval with nothing left to deliver needs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_undecided_review_needs_you() {
    let context = TestContext::new("needs_you_decisions").expect("harness setup");
    let outcome = decisions_journey(&context).await;
    context.finish(outcome);
}

async fn decisions_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    // No GitHub remote: approving records the decision and delivers nothing,
    // so nothing can fail.
    let (agent, _gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("decisions").await?;
    let outcome = decide_twice(session.driver(), &agent, &repository).await;
    context.close_session_with(session, "decisions", outcome).await
}

async fn decide_twice(driver: &WebDriver, agent: &FakeAgent, repository: &GitFixture) -> Result<()> {
    let executed = execute_one_task(driver, agent, repository).await?;
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;
    let undecided = await_reason(driver, &executed.id, Some("review")).await?;
    if undecided.sync_pr {
        bail!("Sync PR is offered for changes nobody has decided on");
    }
    await_header(driver, 1).await?;

    open_reviewed_drawer(driver, &executed).await?;
    click(driver, HR_REQUEST_CHANGES, "Request Changes").await?;
    ui::visible(driver, HR_FEEDBACK).await?.send_keys(FEEDBACK).await.context("could not type the feedback")?;
    click(driver, HR_SEND_FEEDBACK, "Send back to the agent").await?;

    // Requeued: nothing asked of the user while it waits and runs.
    await_header(driver, 0).await?;
    await_card(driver, &executed.id, "no attention once requeued", |c| c.reason.is_none()).await?;
    let started = Instant::now();
    loop {
        // The header first: whatever it says was true of a record at least
        // as old as the one read next, so a 1 here with the task not yet back
        // in Human Review is a real early count, not a race between reads.
        let shown = header_count(driver).await?;
        let task = read_task(driver, &executed).await?;
        let arrivals = task.pointer("/human_review/arrivals").and_then(Value::as_u64);
        if status_of(&task) == Some("human_review") && arrivals == Some(2) {
            break;
        }
        // Every moment between the request and the next arrival.
        if shown != Some(0) {
            bail!("the task needed the user while {:?}", status_of(&task));
        }
        if started.elapsed() > EXECUTION_DEADLINE {
            bail!("the task never came back to Human Review: {task}");
        }
        tokio::time::sleep(POLL).await;
    }

    // Back in Human Review with new changes: undecided again. Approval covers
    // the commit on screen, so the person opens the new changes first.
    await_reason(driver, &executed.id, Some("review")).await?;
    await_header(driver, 1).await?;
    view_changes_to_approve(driver).await?;

    let label = await_approval(driver, HR_APPROVE, "Approve").await?;
    if label != "Approve" {
        bail!("the drawer offers {label:?}, not Approve");
    }
    click(driver, HR_APPROVE, "Approve").await?;
    ui::visible(driver, HR_APPROVED).await.context("the approval was not shown")?;
    await_header(driver, 0).await?;
    await_card(driver, &executed.id, "Approved without attention", |c| {
        c.reason.is_none() && c.decision.as_deref() == Some("Approved")
    })
    .await?;
    // This project takes no pull request (plain Approve above), so there is
    // none to find and link: the card stops offering Sync PR once SlashIt
    // has said so.
    await_card(driver, &executed.id, "no Sync PR where no pull request can exist", |c| !c.sync_pr).await?;
    let task = read_task(driver, &executed).await?;
    if status_of(&task) != Some("human_review") {
        bail!("approving without a pull request moved the task to {:?}", status_of(&task));
    }
    Ok(())
}

// --- Journey D: cross-project rail --------------------------------------------

/// The rail shows every project's count, selected or not; the header counts
/// only the project on screen.
#[tokio::test(flavor = "multi_thread")]
async fn the_rail_shows_every_project_and_the_header_only_the_current_one() {
    let context = TestContext::new("needs_you_rail").expect("harness setup");
    let outcome = rail_journey(&context).await;
    context.finish(outcome);
}

async fn rail_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let first = GitFixture::create(&root.join("fixture-repo-a"))?;
    let second = GitFixture::create(&root.join("fixture-repo-b"))?;
    let session = context.start_session("rail").await?;
    let outcome = compare_projects(session.driver(), &first, &second).await;
    context.close_session_with(session, "rail", outcome).await
}

async fn compare_projects(driver: &WebDriver, first: &GitFixture, second: &GitFixture) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let a = create_prerequisites(driver, first, "Project A failed", "Never runs.").await?;
    let (a_review, _) = create_task_in(driver, &a.project_id, "Project A review").await?;
    let b = create_prerequisites(driver, second, "Project B failed", "Never runs.").await?;
    move_to(driver, &a.task_id, "error").await?;
    move_to(driver, &a_review, "human_review").await?;
    move_to(driver, &b.task_id, "error").await?;

    // B on screen: its header counts B alone; A's badge says 2.
    open_board(driver, &b.project_id).await?;
    await_header(driver, 1).await?;
    await_rail(driver, &a.project_id, Some(2)).await?;
    await_rail(driver, &b.project_id, Some(1)).await?;

    // Switching to A: the header follows, and B keeps its badge.
    select_project(driver, &a.project_id).await?;
    await_header(driver, 2).await?;
    await_reason(driver, &a_review, Some("review")).await?;
    await_rail(driver, &b.project_id, Some(1)).await?;
    await_rail(driver, &a.project_id, Some(2)).await?;

    // A change in the project not on screen reaches its badge.
    move_to(driver, &b.task_id, "backlog").await?;
    await_rail(driver, &b.project_id, None).await?;
    await_header(driver, 2).await
}

// --- Journey F: agent requests on the board and the list ---------------------

const REQUEST_CHIP: &str = "[data-testid=\"task-request-chip\"]";
const STALE_NOTICE: &str = "[data-testid=\"agent-request-stale\"]";
const DRAWER_REQUEST: &str = "[data-testid=\"agent-request\"]";

/// A request filed over the control channel shows on its card and its row, and
/// survives switching between them. Its chip opens the drawer on that request,
/// highlighted and focused. Refusing it there is not reported back as a stale
/// request; a chip pressed for a request refused meanwhile is.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_request_chip_opens_its_request_and_says_when_it_is_stale() {
    let context = TestContext::new("needs_you_agent_request").expect("harness setup");
    let outcome = agent_request_journey(&context).await;
    context.finish(outcome);
}

async fn agent_request_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, _gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let socket = context.state().runtime_dir().join(slashit_ipc::APPLICATION).join("slashit.sock");
    let session = context.start_session("agent-request").await?;
    let outcome = answer_agent_requests(session.driver(), &agent, &repository, socket).await;
    context.close_session_with(session, "agent-request", outcome).await
}

/// File a request to approve `commit`, as `slashit request` does.
async fn file_request(socket: &Path, task_id: &str, commit: &str) -> Result<String> {
    let options = slashit_ipc::client::ClientOptions {
        endpoint: slashit_ipc::Endpoint::Unix { path: socket.to_path_buf() },
        token: None,
        wait: RENDER_DEADLINE,
    };
    let request = slashit_ipc::IpcRequest::RequestOperation {
        task_id: task_id.to_string(),
        operation: "approve".to_string(),
        commit: commit.to_string(),
        actor: "journey-agent".to_string(),
        feedback: None,
    };
    let response = slashit_ipc::client::send(&request, &options).await?;
    if !response.ok {
        bail!("the request was not filed: {:?}", response.error);
    }
    response.data["id"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("the filed request has no id: {}", response.data))
}

async fn await_page(driver: &WebDriver, what: &str, script: &str, args: Vec<Value>) -> Result<()> {
    let started = Instant::now();
    loop {
        if page(driver, script, args.clone()).await? == Value::Bool(true) {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the window never showed {what}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn await_present(driver: &WebDriver, selector: &str, present: bool) -> Result<()> {
    await_page(
        driver,
        &format!("{selector} to be {}", if present { "shown" } else { "gone" }),
        "return !!document.querySelector(arguments[0]) === arguments[1];",
        vec![Value::String(selector.to_string()), Value::Bool(present)],
    )
    .await
}

async fn answer_agent_requests(
    driver: &WebDriver,
    agent: &FakeAgent,
    repository: &GitFixture,
    socket: PathBuf,
) -> Result<()> {
    let executed = execute_one_task(driver, agent, repository).await?;
    let commit = git_support::git_out(&executed.worktree_path, &["rev-parse", "HEAD"])?.trim().to_string();
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;

    // On the card, then on the row, and on the card again.
    let request = file_request(&socket, &executed.id, &commit).await?;
    let chip = format!("{REQUEST_CHIP}[data-request-id=\"{request}\"]");
    await_present(driver, &format!("[data-card-task-id=\"{}\"] {chip}", executed.id), true).await?;
    click(driver, "[data-testid=\"tasks-view-list\"]", "the List view").await?;
    let row_chip = format!("[data-testid=\"task-row\"] {chip}");
    await_present(driver, &row_chip, true).await?;

    // The row's chip opens the drawer on that request.
    click(driver, &row_chip, "the request chip").await?;
    let shown = format!("[data-agent-request-id=\"{request}\"]");
    await_page(
        driver,
        "the request highlighted and focused in the drawer",
        "const e = document.querySelector(arguments[0]); \
         return !!e && e === document.activeElement && e.classList.contains('ring-2');",
        vec![Value::String(shown)],
    )
    .await?;
    await_present(driver, STALE_NOTICE, false).await?;

    // The person's own answer is not a stale request.
    click(driver, "[data-testid=\"agent-request-refuse\"]", "Refuse").await?;
    await_present(driver, DRAWER_REQUEST, false).await?;
    await_present(driver, STALE_NOTICE, false).await?;
    click(driver, "[data-testid=\"task-drawer-close\"]", "Close").await?;
    await_present(driver, &row_chip, false).await?;
    click(driver, "[data-testid=\"tasks-view-board\"]", "the Board view").await?;
    await_present(driver, KANBAN_BOARD, true).await?;
    await_present(driver, REQUEST_CHIP, false).await?;

    // Refused elsewhere while its chip is still on screen. Decided and pressed
    // in one script, so no board poll can remove the chip in between. A new
    // commit, since a refusal stands for the commit it answered.
    git(&executed.worktree_path, &["commit", "--allow-empty", "-m", "Another revision"])?;
    let commit = git_support::git_out(&executed.worktree_path, &["rev-parse", "HEAD"])?.trim().to_string();
    let request = file_request(&socket, &executed.id, &commit).await?;
    let chip = format!("{REQUEST_CHIP}[data-request-id=\"{request}\"]");
    await_present(driver, &chip, true).await?;
    page(
        driver,
        "const chip = document.querySelector(arguments[0]); \
         window.__TAURI__.core.invoke('decide_agent_request', { taskId: arguments[1], \
         requestId: arguments[2], commit: arguments[3], authorize: false, feedback: null }) \
         .then(() => chip.click()); return true;",
        vec![
            Value::String(chip.clone()),
            Value::String(executed.id.clone()),
            Value::String(request),
            Value::String(commit),
        ],
    )
    .await?;
    await_page(
        driver,
        "the notice that the request was already refused",
        "const e = document.querySelector(arguments[0]); \
         return !!e && e.textContent.includes('already refused');",
        vec![Value::String(STALE_NOTICE.to_string())],
    )
    .await?;
    await_present(driver, &chip, false).await
}

// --- Journey G: the exact request expires, and a question is followed --------

/// Outlasts the restart between filing the request and seeing it pending: the
/// harness allows a session 150 seconds to start.
const REQUEST_LIFE: Duration = Duration::from_secs(180);
const QUESTION_CHIP: &str = "[data-testid=\"task-question-chip\"][data-question-id=\"7001\"]";
const SEEDED_PR: &str = "https://github.com/octo/widgets/pull/12";

/// A request's chip opens the drawer on that request, which says so when that
/// request expires. A PR review question shows on the card and the row, and its
/// chip leads to the same question in PR review, where rejecting it clears it.
#[tokio::test(flavor = "multi_thread")]
async fn an_opened_request_says_when_it_expires_and_a_question_chip_reaches_its_question() {
    let context = TestContext::new("needs_you_expiry_and_question").expect("harness setup");
    let outcome = expiry_and_question_journey(&context).await;
    context.finish(outcome);
}

async fn expiry_and_question_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, _gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let socket = context.state().runtime_dir().join(slashit_ipc::APPLICATION).join("slashit.sock");

    let session = context.start_session("file-request").await?;
    let filed = async {
        let executed = execute_one_task(session.driver(), &agent, &repository).await?;
        let commit = git_support::git_out(&executed.worktree_path, &["rev-parse", "HEAD"])?.trim().to_string();
        let request = file_request(&socket, &executed.id, &commit).await?;
        // The window's clock, so the harness needs no date formatting of its own.
        let expires = page(
            session.driver(),
            "return new Date(Date.now() + arguments[0]).toISOString();",
            vec![Value::from(REQUEST_LIFE.as_millis() as u64)],
        )
        .await?;
        Ok::<_, anyhow::Error>((executed, request, expires))
    }
    .await;
    let (executed, request, expires) = match filed {
        Ok(filed) => {
            context.close_session_with(session, "file-request", Ok(())).await?;
            filed
        }
        Err(e) => return context.close_session_with(session, "file-request", Err(e)).await,
    };

    shorten_request_and_seed_question(&root, &executed.id, &expires)?;

    let session = context.start_session("expiry").await?;
    let outcome = follow_both_chips(session.driver(), &executed, &request, &expires).await;
    context.close_session_with(session, "expiry", outcome).await
}

/// Edits the stopped application's board: the filed request now expires at
/// `expires`, and the Task links a pull request whose stored review holds one
/// question.
fn shorten_request_and_seed_question(root: &Path, task_id: &str, expires: &Value) -> Result<()> {
    let file = super::pr_comment_review::board_holding(root, task_id)?;
    let mut document: toml::Value = std::fs::read_to_string(&file)?.parse()?;
    let task = document
        .get_mut("tasks")
        .and_then(toml::Value::as_array_mut)
        .and_then(|tasks| {
            tasks.iter_mut().find(|t| t.get("id").and_then(toml::Value::as_str) == Some(task_id))
        })
        .and_then(toml::Value::as_table_mut)
        .context("the board does not hold the task")?;
    let expires = expires.as_str().context("the window gave no time")?;
    task.get_mut("agent_requests")
        .and_then(toml::Value::as_array_mut)
        .and_then(|requests| requests.first_mut())
        .and_then(toml::Value::as_table_mut)
        .context("the task records no request")?
        .insert("expires_at".to_string(), toml::Value::String(expires.to_string()));
    task.insert("pr_url".to_string(), toml::Value::String(SEEDED_PR.to_string()));
    let plan = json!({
        "generated_at": "2026-11-16T10:00:00Z",
        "pr_url": SEEDED_PR,
        "comments": [{ "id": 7001, "kind": "conversation", "author": "reviewer", "body": "Bound the retries?" }],
        "items": [{
            "comment_id": 7001,
            "summary": "Bound the retry loop",
            "decision": "question",
            "reasoning": "Which limit should the loop have?",
            "proposed_change": "Add a limit.",
        }],
        "raw_plan": "",
    });
    task.insert("pr_review_plan".to_string(), toml::Value::try_from(plan)?);
    std::fs::write(&file, toml::to_string(&document)?)?;
    Ok(())
}

async fn follow_both_chips(
    driver: &WebDriver,
    executed: &ExecutedTask,
    request: &str,
    expires: &Value,
) -> Result<()> {
    show_on_board(driver, &executed.project_id, HUMAN_REVIEW_COLUMN, &executed.title).await?;
    let chip = format!("{REQUEST_CHIP}[data-request-id=\"{request}\"]");
    let card = format!("[data-card-task-id=\"{}\"]", executed.id);
    await_present(driver, &format!("{card} {chip}"), true).await?;
    await_present(driver, &format!("{card} {QUESTION_CHIP}"), true).await?;
    click(driver, "[data-testid=\"tasks-view-list\"]", "the List view").await?;
    let row = "[data-testid=\"task-row\"]";
    await_present(driver, &format!("{row} {chip}"), true).await?;
    await_present(driver, &format!("{row} {QUESTION_CHIP}"), true).await?;

    // Open the request while it is pending, and leave it until it expires.
    click(driver, &chip, "the request chip").await?;
    await_present(driver, &format!("[data-agent-request-id=\"{request}\"].ring-2"), true).await?;
    await_present(driver, STALE_NOTICE, false).await?;
    let left = page(driver, "return Math.max(0, Date.parse(arguments[0]) - Date.now());", vec![expires.clone()])
        .await?
        .as_u64()
        .context("the window gave no remaining time")?;
    tokio::time::sleep(Duration::from_millis(left)).await;
    await_page(
        driver,
        "the notice that the opened request expired",
        "const e = document.querySelector(arguments[0]); \
         return !!e && e.textContent.includes('has expired');",
        vec![Value::String(STALE_NOTICE.to_string())],
    )
    .await?;
    await_present(driver, "[data-testid=\"agent-request-authorize\"]", false).await?;
    click(driver, "[data-testid=\"task-drawer-close\"]", "Close").await?;
    await_present(driver, &chip, false).await?;

    // The question's chip opens the drawer on it, and PR review on it.
    click(driver, &format!("{row} {QUESTION_CHIP}"), "the question chip").await?;
    await_present(driver, "[data-review-question-id=\"7001\"].ring-2", true).await?;
    click(driver, "[data-testid=\"review-question-answer\"]", "Answer in PR review").await?;
    await_page(
        driver,
        "the question focused in PR review",
        "const e = document.querySelector(arguments[0]); \
         return !!e && e === document.activeElement;",
        vec![Value::String("[data-testid=\"pr-review-item\"][data-comment-id=\"7001\"]".to_string())],
    )
    .await?;

    // Rejecting it and saving clears it from the row and the card.
    page(
        driver,
        "const s = document.querySelector('[data-testid=\"pr-review-item\"][data-comment-id=\"7001\"] select'); \
         s.value = 'skip'; s.dispatchEvent(new Event('change', { bubbles: true }));",
        vec![],
    )
    .await?;
    click(driver, "[data-testid=\"pr-review-save-instructions\"]", "Save instructions").await?;
    await_present(driver, &format!("{row} {QUESTION_CHIP}"), false).await?;
    click(driver, "[data-testid=\"pr-review-close\"]", "Close").await?;
    click(driver, "[data-testid=\"tasks-view-board\"]", "the Board view").await?;
    await_present(driver, &card, true).await?;
    await_present(driver, &format!("{card} {QUESTION_CHIP}"), false).await
}
