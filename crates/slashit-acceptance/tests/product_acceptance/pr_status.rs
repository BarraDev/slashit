// SPDX-License-Identifier: MPL-2.0
//! Pull request status: what GitHub says about a task's pull request, on its
//! card and in its drawer.
//!
//! The fake `gh` stands in for GitHub; the journey scripts what `pr view`
//! answers and follows the answer to the screen through the product's own
//! refreshes: opening the board, the drawer's Refresh and the card's.

use super::human_review::{
    approve_and_open_the_pull_request, await_approval, await_task, click, install_fakes,
    open_reviewed_drawer, open_reviewed_drawer_to_approve, push_from_another_clone, read_task,
    HR_APPROVE, HR_APPROVED,
};
use super::task_runs::git_out;
use super::*;
use slashit_acceptance::fake_gh::FakeGh;

const PR_URL: &str = "https://github.com/slashit-acceptance/fixture/pull/1";
const DRAWER_PR: &str = "[data-testid=\"task-drawer-pr\"]";
const DRAWER_PR_STATE: &str = "[data-testid=\"task-drawer-pr-state\"]";
const DRAWER_PR_CHECKS: &str = "[data-testid=\"task-drawer-pr-checks\"]";
const DRAWER_PR_REFRESH: &str = "[data-testid=\"task-drawer-pr-refresh\"]";
const DRAWER_FAILING_CHECK: &str = "[data-testid=\"task-drawer-pr-failing-check\"]";
const DRAWER_RECONCILE_MERGED: &str = "[data-testid=\"task-drawer-reconcile-merged\"]";
const DRAWER_CLOSED_WITHOUT_DELIVERY: &str =
    "[data-testid=\"task-drawer-closed-without-delivery\"]";
/// How slow GitHub is made to answer while a Refresh is watched waiting.
const SLOW_VIEW_SECONDS: u32 = 3;
/// How soon a pressed Refresh must reach `gh`. Far inside the background
/// poll's thirty seconds, so a poll landing in this window is unlikely; the
/// drawer's Refresh above is proven without that assumption.
const PRESS_TO_GH: Duration = Duration::from_secs(3);

fn answer(rollup: Value) -> Value {
    json!({
        "state": "OPEN",
        "statusCheckRollup": rollup,
        "reviewDecision": "REVIEW_REQUIRED",
        "mergeable": "MERGEABLE",
    })
}

fn running() -> Value {
    answer(
        json!([{ "__typename": "CheckRun", "name": "build", "status": "IN_PROGRESS", "conclusion": "" }]),
    )
}

fn failing() -> Value {
    answer(json!([
        { "__typename": "CheckRun", "name": "unit tests", "status": "COMPLETED", "conclusion": "FAILURE" },
        { "__typename": "StatusContext", "context": "lint", "state": "SUCCESS" },
    ]))
}

fn passing() -> Value {
    answer(json!([
        { "__typename": "CheckRun", "name": "unit tests", "status": "COMPLETED", "conclusion": "SUCCESS" },
        { "__typename": "StatusContext", "context": "lint", "state": "SUCCESS" },
    ]))
}

/// A task with an open pull request shows its CI on the card and in the
/// drawer, and each refresh shows what GitHub says now.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_requests_ci_status_shows_on_its_card_and_in_its_drawer() {
    let context = TestContext::new("pr_status").expect("harness setup");
    let outcome = pr_status_journey(&context).await;
    context.finish(outcome);
}

async fn pr_status_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (_agent, gh) = install_fakes(context, &root)?;
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    gh.script_pr_view(&running())?;

    let session = context.start_session("pr-status").await?;
    let outcome = follow_the_checks(session.driver(), &gh, &repository).await;
    context
        .close_session_with(session, "pr-status", outcome)
        .await
}

async fn follow_the_checks(driver: &WebDriver, gh: &FakeGh, repository: &GitFixture) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    let Prerequisites {
        project_id,
        task_id,
        title,
    } = create_prerequisites(driver, repository, "PR status", "Never runs.").await?;
    ui::invoke(
        driver,
        "link_pr",
        json!({ "taskId": task_id, "prUrl": PR_URL }),
    )
    .await?;
    ui::invoke(
        driver,
        "update_task_status",
        json!({ "taskId": task_id, "status": "pr_created" }),
    )
    .await?;

    // Opening the board shows the first reading. Either the board's own
    // check or the background poll may be what asked; the refreshes below
    // are each proven to ask themselves.
    open_board(driver, &project_id).await?;
    await_badge(driver, &task_id, "ci_running", "CI running").await?;

    // GitHub now reports a failed check. The drawer's Refresh asks again.
    gh.script_pr_view(&failing())?;
    open_drawer(driver, &task_id, &title).await?;
    ui::visible(driver, DRAWER_PR)
        .await
        .context("the drawer has no Pull request section")?;
    await_text(
        driver,
        DRAWER_PR_STATE,
        |t| t == "Open",
        "the pull request as Open",
    )
    .await?;
    // GitHub answers slowly, so the drawer is seen waiting on this press's
    // own request: the button holds "Refreshing…" until `gh` answers, which
    // no background poll can make it do.
    gh.delay_pr_view(Some(SLOW_VIEW_SECONDS))?;
    // Timed from before the click, so a slow click only lengthens it: a
    // Refresh that never waited on `gh` still cannot reach the delay.
    let pressed = Instant::now();
    click(driver, DRAWER_PR_REFRESH, "the pull request's Refresh").await?;
    await_text(
        driver,
        DRAWER_PR_REFRESH,
        |t| t == "Refreshing…",
        "Refreshing… on the pressed button",
    )
    .await?;
    await_text(
        driver,
        DRAWER_PR_REFRESH,
        |t| t == "Refresh",
        "Refresh again once GitHub answered",
    )
    .await?;
    if pressed.elapsed() < Duration::from_secs(SLOW_VIEW_SECONDS.into()) {
        bail!(
            "the drawer's Refresh finished in {:?}, before GitHub could have answered",
            pressed.elapsed()
        );
    }
    gh.delay_pr_view(None)?;
    await_badge(driver, &task_id, "ci_failing", "CI failing").await?;
    await_text(
        driver,
        DRAWER_PR_CHECKS,
        |t| t.starts_with("Failing"),
        "Checks: Failing",
    )
    .await?;
    let names = texts(driver, DRAWER_FAILING_CHECK).await?;
    if names != ["unit tests"] {
        bail!("the drawer names the failing checks {names:?}, expected only \"unit tests\"");
    }

    // The checks pass on a new push. The card's own Refresh shows it, from
    // a column that is not waiting on the pull request: Refresh observes, and
    // must not move the task to PR Created or otherwise take it back.
    gh.script_pr_view(&passing())?;
    close_drawer(driver).await?;
    ui::invoke(
        driver,
        "update_task_status",
        json!({ "taskId": task_id, "status": "backlog" }),
    )
    .await?;
    let asked = gh.view_count()?;
    click(
        driver,
        // Found in the Backlog column, so the board has redrawn the card
        // there before it is pressed.
        &format!("{BACKLOG_COLUMN} [data-card-task-id=\"{task_id}\"] [data-testid=\"task-card-pr-refresh\"]"),
        "the card's Refresh",
    )
    .await?;
    await_asked_since(gh, asked).await?;
    await_badge(driver, &task_id, "ci_passed", "CI passed").await?;
    open_drawer(driver, &task_id, &title).await?;
    await_text(
        driver,
        DRAWER_PR_CHECKS,
        |t| t == "Passing",
        "Checks: Passing",
    )
    .await?;
    if !texts(driver, DRAWER_FAILING_CHECK).await?.is_empty() {
        bail!("the drawer still names a failing check after the checks passed");
    }

    // Refreshing is not a change to the task: its column is what it was.
    let listed = ui::invoke(driver, "list_tasks", json!({ "projectId": project_id })).await?;
    let task = find_task(&listed, &task_id).context("the task disappeared")?;
    if status_of(&task) != Some("backlog") {
        bail!(
            "the card's Refresh moved the task to {:?}",
            status_of(&task)
        );
    }
    Ok(())
}

/// A person can finish a held merged delivery from its Task Drawer. The
/// journey keeps the approved Task branch unchanged while an external PR
/// update adds a separate path, then confirms that SlashIt rechecks evidence
/// and reconciles the exact approved change.
#[tokio::test(flavor = "multi_thread")]
async fn historical_merged_delivery_action_completes_a_held_merge() {
    let context = TestContext::new("held_merged_delivery_reconciliation").expect("harness setup");
    let outcome = held_merge_journey(&context).await;
    context.finish(outcome);
}

async fn held_merge_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root).expect("fake agent and GitHub");
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "approved-work.txt");
    let repository = GitFixture::create(&root.join("fixture-repo")).expect("Git fixture");
    repository
        .point_origin_at_github()
        .expect("the fake GitHub points to the local private fixture");

    let session = context.start_session("held-merge-reconciliation").await?;
    let outcome = async {
        let update =
            approved_then_externally_updated(session.driver(), &agent, &gh, &repository, &root)
                .await?;
        let merge_commit = squash_onto_base(&repository, &update.branch, &update.head)?;
        gh.script_pr_view_of(
            update.number,
            &pr_view(
                update.number,
                &update.branch,
                &update.head,
                "MERGED",
                json!({ "oid": merge_commit }),
            ),
        )?;

        let executed = update.executed;
        let approved = update.approved;
        let branch = update.branch;
        refresh_the_drawer_of(session.driver(), &executed).await?;
        let held = await_task(
            session.driver(),
            &executed,
            "the merged delivery to be held for reconciliation",
            |task| status_of(task) == Some("pr_created") && !task["merged_delivery_hold"].is_null(),
        )
        .await?;
        if held["human_review"]["entries"][0]["approved_tip"].as_str() != Some(approved.as_str()) {
            bail!("the held Task no longer names its exact approved commit: {held}");
        }

        ui::visible(session.driver(), DRAWER_RECONCILE_MERGED)
            .await
            .context("the held merged delivery has no Task Drawer reconciliation action")?;
        click(
            session.driver(),
            DRAWER_RECONCILE_MERGED,
            "Reconcile merged delivery",
        )
        .await?;
        await_text(
            session.driver(),
            "div[role=dialog]",
            |text| text.contains("exact approval") && text.contains("Checkout"),
            "the exact-evidence confirmation dialog",
        )
        .await?;
        click(
            session.driver(),
            "div[role=dialog] button:nth-of-type(2)",
            "the explicit reconciliation confirmation",
        )
        .await?;
        let done = await_task(
            session.driver(),
            &executed,
            "Done after verified merged delivery",
            |task| status_of(task) == Some("done"),
        )
        .await?;
        if done["human_review"]["entries"][0]["approved_tip"].as_str() != Some(approved.as_str()) {
            bail!("reconciliation changed the historical approval: {done}");
        }
        if done["merged_delivery_hold"].is_null() {
            bail!("the reconciliation removed its durable merge evidence: {done}");
        }
        if repository.branch_tip(&branch)?.as_deref() != Some(approved.as_str()) {
            bail!("the Task's approved branch moved during reconciliation");
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    context
        .close_session_with(session, "held-merge-reconciliation", outcome)
        .await
}

/// A merge can be held while its Task is in Human Review, where Done is
/// refused. The drawer offers both ways to finish it there, and reconciling
/// from it works.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_merge_in_human_review_is_finished_from_its_drawer() {
    let context = TestContext::new("held_merge_in_human_review").expect("harness setup");
    let outcome = held_in_review_journey(&context).await;
    context.finish(outcome);
}

async fn held_in_review_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "approved-work.txt");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("held-merge-in-human-review").await?;
    let outcome = finish_from_human_review(session.driver(), &agent, &gh, &repository, &root).await;
    context
        .close_session_with(session, "held-merge-in-human-review", outcome)
        .await
}

async fn finish_from_human_review(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
    root: &Path,
) -> Result<()> {
    let update = approved_then_externally_updated(driver, agent, gh, repository, root).await?;
    let answer = |state: &str, merge_commit: Value| {
        pr_view(update.number, &update.branch, &update.head, state, merge_commit)
    };
    gh.script_pr_view_of(update.number, &answer("OPEN", Value::Null))?;
    super::await_toast(driver, "success", "Pull request created").await?;

    // The review is reopened while the pull request is open, and approved again.
    ui::invoke(
        driver,
        "update_task_status",
        json!({ "taskId": update.executed.id, "status": "human_review" }),
    )
    .await?;
    open_reviewed_drawer_to_approve(driver, &update.executed).await?;
    await_approval(driver, HR_APPROVE, "the approve action").await?;
    click(driver, HR_APPROVE, "Approve").await?;
    ui::visible(driver, HR_APPROVED)
        .await
        .context("the drawer does not say Approved")?;
    if !driver.find_all(By::Css(DRAWER_RECONCILE_MERGED)).await?.is_empty() {
        bail!("an open pull request offers a merged-delivery action");
    }

    let merge_commit = squash_onto_base(repository, &update.branch, &update.head)?;
    gh.script_pr_view_of(update.number, &answer("MERGED", json!({ "oid": merge_commit })))?;
    close_drawer(driver).await?;
    open_reviewed_drawer(driver, &update.executed).await?;
    click(driver, DRAWER_PR_REFRESH, "the pull request's Refresh").await?;
    await_task(
        driver,
        &update.executed,
        "the merge to be held in Human Review",
        |task| status_of(task) == Some("human_review") && !task["merged_delivery_hold"].is_null(),
    )
    .await?;

    let refused = ui::invoke(
        driver,
        "update_task_status",
        json!({ "taskId": update.executed.id, "status": "done", "closeWithoutMerge": true }),
    )
    .await
    .err()
    .context("a held Task was moved to Done")?;
    if !format!("{refused:#}").contains("Reconcile merged delivery") {
        bail!("the refusal does not name the drawer's action: {refused:#}");
    }
    ui::visible(driver, ACK_PREVIEW)
        .await
        .context("Human Review does not offer the acknowledgment preview")?;
    click(driver, DRAWER_RECONCILE_MERGED, "Reconcile merged delivery").await?;
    await_text(
        driver,
        "div[role=dialog]",
        |text| text.contains("exact approval") && text.contains("Checkout"),
        "the exact-evidence confirmation dialog",
    )
    .await?;
    click(
        driver,
        "div[role=dialog] button:nth-of-type(2)",
        "the explicit reconciliation confirmation",
    )
    .await?;
    await_task(
        driver,
        &update.executed,
        "Done after verified merged delivery",
        |task| status_of(task) == Some("done"),
    )
    .await?;
    Ok(())
}

/// A merged PR whose merge commit does not carry the approved change is
/// ambiguous evidence. The drawer still offers the Human action, but SlashIt
/// refuses it and the Task keeps its approval, branch and open state.
#[tokio::test(flavor = "multi_thread")]
async fn historical_merged_delivery_action_refuses_an_ambiguous_merge() {
    let context = TestContext::new("merged_delivery_ambiguous").expect("harness setup");
    let outcome = ambiguous_merge_journey(&context).await;
    context.finish(outcome);
}

async fn ambiguous_merge_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root).expect("fake agent and GitHub");
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "approved-work.txt");
    let repository = GitFixture::create(&root.join("fixture-repo")).expect("Git fixture");
    repository
        .point_origin_at_github()
        .expect("the fake GitHub points to the local private fixture");

    let session = context.start_session("merged-delivery-ambiguous").await?;
    let outcome = async {
        let update =
            approved_then_externally_updated(session.driver(), &agent, &gh, &repository, &root)
                .await?;
        // The merge commit is the base itself, so its tree lacks the approved
        // change. GitHub says "Merged"; the evidence does not match the approval.
        let base = repository
            .branch_tip("main")?
            .context("the configured main branch is missing")?;
        gh.script_pr_view_of(
            update.number,
            &pr_view(
                update.number,
                &update.branch,
                &update.head,
                "MERGED",
                json!({ "oid": base }),
            ),
        )?;
        refresh_the_drawer_of(session.driver(), &update.executed).await?;
        await_text(
            session.driver(),
            DRAWER_PR_STATE,
            |t| t == "Merged",
            "the pull request as Merged",
        )
        .await?;
        ui::visible(session.driver(), DRAWER_RECONCILE_MERGED)
            .await
            .context("the merged pull request has no Task Drawer reconciliation action")?;
        click(
            session.driver(),
            DRAWER_RECONCILE_MERGED,
            "Reconcile merged delivery",
        )
        .await?;
        await_text(
            session.driver(),
            "div[role=dialog]",
            |text| text.contains("exact approval") && text.contains("Checkout"),
            "the exact-evidence confirmation dialog",
        )
        .await?;
        click(
            session.driver(),
            "div[role=dialog] button:nth-of-type(2)",
            "the explicit reconciliation confirmation",
        )
        .await?;
        super::await_toast(
            session.driver(),
            "error",
            "Could not reconcile the merged delivery",
        )
        .await?;
        assert_held_task_unchanged(session.driver(), &repository, &update).await
    }
    .await;
    context
        .close_session_with(session, "merged-delivery-ambiguous", outcome)
        .await
}

/// A pull request closed without a merge is not delivered work. The drawer
/// explains that the Task stays open, offers no merged-delivery action, and
/// the Task and its approved branch are left as they were.
#[tokio::test(flavor = "multi_thread")]
async fn historical_merged_delivery_action_leaves_closed_unmerged_work_open() {
    let context = TestContext::new("merged_delivery_closed_unmerged").expect("harness setup");
    let outcome = closed_unmerged_journey(&context).await;
    context.finish(outcome);
}

async fn closed_unmerged_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root).expect("fake agent and GitHub");
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "approved-work.txt");
    let repository = GitFixture::create(&root.join("fixture-repo")).expect("Git fixture");
    repository
        .point_origin_at_github()
        .expect("the fake GitHub points to the local private fixture");

    let session = context.start_session("merged-delivery-closed").await?;
    let outcome = async {
        let update =
            approved_then_externally_updated(session.driver(), &agent, &gh, &repository, &root)
                .await?;
        gh.script_pr_view_of(
            update.number,
            &pr_view(
                update.number,
                &update.branch,
                &update.head,
                "CLOSED",
                Value::Null,
            ),
        )?;
        refresh_the_drawer_of(session.driver(), &update.executed).await?;
        await_text(
            session.driver(),
            DRAWER_PR_STATE,
            |t| t == "Closed",
            "the pull request as Closed",
        )
        .await?;
        ui::visible(session.driver(), DRAWER_CLOSED_WITHOUT_DELIVERY)
            .await
            .context("the closed pull request does not say its Task stays open")?;
        if !session
            .driver()
            .find_all(By::Css(DRAWER_RECONCILE_MERGED))
            .await?
            .is_empty()
        {
            bail!("a pull request closed without a merge offers a merged-delivery action");
        }
        assert_held_task_unchanged(session.driver(), &repository, &update).await
    }
    .await;
    context
        .close_session_with(session, "merged-delivery-closed", outcome)
        .await
}

const ACK_PREVIEW: &str = "[data-testid=\"task-drawer-ack-preview\"]";
const ACK_PANEL: &str = "[data-testid=\"task-drawer-ack-preview-panel\"]";
const ACK_PROOF: &str = "[data-testid=\"task-drawer-ack-proof\"]";
const ACK_ASSESSMENT: &str = "[data-testid=\"task-drawer-ack-assessment\"]";
const ACK_ASSESSMENT_PATH: &str = "[data-testid=\"task-drawer-ack-assessment-path\"]";
const ACK_CONFIRM: &str = "[data-testid=\"task-drawer-ack-confirm\"]";
const ACK_ERROR: &str = "[data-testid=\"task-drawer-ack-error\"]";

/// A merge onto a base that advanced is previewed with its Git content proof
/// apart from the functional assessment: missing first, then a warning. A
/// preview made before the assessment changed cannot be confirmed.
#[tokio::test(flavor = "multi_thread")]
async fn an_evolved_merge_preview_separates_the_proof_from_the_assessment() {
    let context = TestContext::new("evolved_merge_preview").expect("harness setup");
    let outcome = evolved_preview_journey(&context).await;
    context.finish(outcome);
}

async fn evolved_preview_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_FILE_VAR, "approved-work.txt");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.point_origin_at_github()?;

    let session = context.start_session("evolved-merge-preview").await?;
    let outcome = preview_then_acknowledge(session.driver(), &agent, &gh, &repository, &root).await;
    context
        .close_session_with(session, "evolved-merge-preview", outcome)
        .await
}

async fn preview_then_acknowledge(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
    root: &Path,
) -> Result<()> {
    let update = approved_then_externally_updated(driver, agent, gh, repository, root).await?;
    let merge_commit = squash_onto_advanced_base(repository, &update.branch, &update.head)?;
    gh.script_pr_view_of(
        update.number,
        &pr_view(
            update.number,
            &update.branch,
            &update.head,
            "MERGED",
            json!({ "oid": merge_commit }),
        ),
    )?;
    refresh_the_drawer_of(driver, &update.executed).await?;
    let held = await_task(
        driver,
        &update.executed,
        "the merged delivery to be held",
        |task| status_of(task) == Some("pr_created") && !task["merged_delivery_hold"].is_null(),
    )
    .await?;

    click(driver, ACK_PREVIEW, "Review evolved merge").await?;
    await_text(
        driver,
        ACK_PROOF,
        |t| t.contains("Content equivalence: composing") && t.contains("Composition result: tree"),
        "the Git content proof",
    )
    .await?;
    await_text(
        driver,
        ACK_ASSESSMENT,
        |t| t.contains("Not verified") && t.contains("No functional assessment was supplied"),
        "the missing assessment as not verified",
    )
    .await?;
    let path = texts(driver, ACK_ASSESSMENT_PATH)
        .await?
        .pop()
        .context("the preview names no assessment file")?;
    assert_held_task_unchanged(driver, repository, &update).await?;

    // The assessment arrives after the preview that is still on screen.
    let assessment = json!({
        "approved_commit": update.approved,
        "merged_head": update.head,
        "merge_commit": merge_commit,
        "review_arrival": held["human_review"]["arrivals"],
        "author": "acceptance reviewer",
        "items": [{
            "requirement": "keep the retry",
            "classification": "residual",
            "explanation": "The merged version has no retry.",
            "evidence": ["review note"],
        }],
    });
    let path = Path::new(&path);
    std::fs::create_dir_all(path.parent().context("the assessment path has no parent")?)?;
    std::fs::write(path, assessment.to_string())?;
    click(driver, ACK_CONFIRM, "the confirmation of the stale preview").await?;
    await_text(
        driver,
        ACK_ERROR,
        |t| t.contains("Preview it again"),
        "the refusal of a stale preview",
    )
    .await?;
    if !driver.find_all(By::Css(ACK_PANEL)).await?.is_empty() {
        bail!("the stale preview can still be confirmed");
    }
    assert_held_task_unchanged(driver, repository, &update).await?;

    click(driver, ACK_PREVIEW, "Review evolved merge again").await?;
    await_text(
        driver,
        ACK_ASSESSMENT,
        |t| t.contains("Warning:") && t.contains("Residual") && t.contains("keep the retry"),
        "the warning in the assessment layer",
    )
    .await?;
    await_text(
        driver,
        ACK_PROOF,
        |t| t.contains("Content equivalence") && !t.contains("keep the retry"),
        "the proof layer without the assessment",
    )
    .await?;
    await_text(
        driver,
        ACK_CONFIRM,
        |t| t.contains("despite the warning"),
        "a confirmation that names the warning",
    )
    .await?;
    click(driver, ACK_CONFIRM, "the confirmation").await?;
    await_task(
        driver,
        &update.executed,
        "Done after the acknowledgment",
        |task| status_of(task) == Some("done"),
    )
    .await?;
    // What was shown is kept beside the assessments, not on the Task.
    let record = path
        .parent()
        .and_then(Path::parent)
        .zip(path.file_name())
        .map(|(data, file)| data.join("delivery-acknowledgments").join(file))
        .context("the assessment path names no data directory")?;
    let record: Value = serde_json::from_slice(
        &std::fs::read(&record)
            .with_context(|| format!("no acknowledgment record at {}", record.display()))?,
    )?;
    let warned = record["warning"]
        .as_str()
        .is_some_and(|w| w.contains("keep the retry"));
    if record["assessment_author"] != "acceptance reviewer" || !warned {
        bail!("the record does not hold the assessment and warning shown: {record}");
    }
    if repository.branch_tip(&update.branch)?.as_deref() != Some(update.approved.as_str()) {
        bail!("the Task's approved branch moved during the acknowledgment");
    }
    Ok(())
}

/// The base gains a commit of its own, then GitHub squashes the head onto it.
fn squash_onto_advanced_base(
    repository: &GitFixture,
    branch: &str,
    head: &str,
) -> Result<String> {
    let dir = repository.path_buf();
    let origin = repository
        .origin
        .as_deref()
        .context("the fixture has no origin")?;
    let origin = origin.to_str().context("the origin path is not UTF-8")?;
    git_out(&dir, &["fetch", origin, &format!("refs/heads/{branch}")])?;
    std::fs::write(dir.join("base-only.txt"), "base\n")?;
    git_out(&dir, &["add", "base-only.txt"])?;
    git_out(&dir, &["commit", "-m", "Advance the base"])?;
    let base = repository
        .branch_tip("main")?
        .context("the configured main branch is missing")?;
    let tree = git_out(&dir, &["merge-tree", "--write-tree", &base, head])?;
    let merge_commit = git_out(
        &dir,
        &["commit-tree", &tree, "-p", &base, "-m", "Squash the PR"],
    )?;
    git_out(&dir, &["update-ref", "refs/heads/main", &merge_commit])?;
    Ok(merge_commit)
}

/// An approved Task whose branch has since received an external update.
struct ExternalUpdate {
    executed: ExecutedTask,
    number: u64,
    branch: String,
    approved: String,
    head: String,
}

/// Approves a Task, then pushes an external update onto its approved branch
/// from another clone. The approved branch tip must not move.
async fn approved_then_externally_updated(
    driver: &WebDriver,
    agent: &FakeAgent,
    gh: &FakeGh,
    repository: &GitFixture,
    root: &Path,
) -> Result<ExternalUpdate> {
    let (executed, pr_url) =
        approve_and_open_the_pull_request(driver, agent, gh, repository).await?;
    let task = read_task(driver, &executed).await?;
    let branch = task["branch_name"]
        .as_str()
        .context("the Task has no branch")?
        .to_string();
    let approved = repository
        .branch_tip(&branch)?
        .context("the approved Task branch is missing")?;
    let head = push_from_another_clone(repository, &branch, root)?;
    if repository.branch_tip(&branch)?.as_deref() != Some(approved.as_str()) {
        bail!("the external PR update changed the approved Task branch");
    }
    let number: u64 = pr_url
        .rsplit('/')
        .next()
        .context("the PR URL has no number")?
        .parse()
        .context("the PR URL number is invalid")?;
    Ok(ExternalUpdate {
        executed,
        number,
        branch,
        approved,
        head,
    })
}

/// GitHub's squash merge has the PR head's tree and the configured local base
/// as its parent. Imports only from this disposable fixture's origin.
fn squash_onto_base(repository: &GitFixture, branch: &str, head: &str) -> Result<String> {
    let origin = repository
        .origin
        .as_deref()
        .context("the fixture has no origin")?;
    let origin = origin.to_str().context("the origin path is not UTF-8")?;
    git_out(
        &repository.path_buf(),
        &["fetch", origin, &format!("refs/heads/{branch}")],
    )?;
    let tree = git_out(
        &repository.path_buf(),
        &["rev-parse", &format!("{head}^{{tree}}")],
    )?;
    let base = repository
        .branch_tip("main")?
        .context("the configured main branch is missing")?;
    let merge_commit = git_out(
        &repository.path_buf(),
        &["commit-tree", &tree, "-p", &base, "-m", "Squash the PR"],
    )?;
    git_out(
        &repository.path_buf(),
        &["update-ref", "refs/heads/main", &merge_commit],
    )?;
    Ok(merge_commit)
}

/// What `gh pr view --json` answers for the fixture PR.
fn pr_view(number: u64, branch: &str, head: &str, state: &str, merge_commit: Value) -> Value {
    json!({
        "number": number,
        "state": state,
        "baseRefName": "main",
        "headRefName": branch,
        "headRefOid": head,
        "isCrossRepository": false,
        "mergeCommit": merge_commit,
        "mergeable": "UNKNOWN",
        "reviewDecision": "",
        "statusCheckRollup": [],
    })
}

/// The PR-created success toast occupies the drawer's lower-right controls in
/// the narrow desktop viewport. Wait for and dismiss that observed toast before
/// pressing Refresh, as other journeys do.
async fn refresh_the_drawer_of(driver: &WebDriver, executed: &ExecutedTask) -> Result<()> {
    super::await_toast(driver, "success", "Pull request created").await?;
    open_reviewed_drawer(driver, executed).await?;
    click(driver, DRAWER_PR_REFRESH, "the pull request's Refresh").await
}

/// The Task is still pr_created, its approval names the exact approved commit,
/// and its approved branch has not moved.
async fn assert_held_task_unchanged(
    driver: &WebDriver,
    repository: &GitFixture,
    update: &ExternalUpdate,
) -> Result<()> {
    let task = read_task(driver, &update.executed).await?;
    if status_of(&task) != Some("pr_created") {
        bail!("the Task left pr_created after a refused reconciliation: {task}");
    }
    if task["human_review"]["entries"][0]["approved_tip"].as_str() != Some(update.approved.as_str())
    {
        bail!("the refused reconciliation changed the historical approval: {task}");
    }
    if repository.branch_tip(&update.branch)?.as_deref() != Some(update.approved.as_str()) {
        bail!("the Task's approved branch moved during a refused reconciliation");
    }
    Ok(())
}

/// Wait until the card's pull request badge shows `signal`, labelled `label`.
async fn await_badge(driver: &WebDriver, task_id: &str, signal: &str, label: &str) -> Result<()> {
    const READ: &str = r#"
const badge = document.querySelector(`[data-card-task-id="${arguments[0]}"] [data-testid="task-card-pr"]`);
if (!badge) return null;
const shown = badge.querySelector('[data-testid="task-card-pr-signal"]');
return { signal: badge.getAttribute('data-signal'), stale: badge.getAttribute('data-stale'), text: shown ? shown.textContent.trim() : null };
"#;
    let started = Instant::now();
    loop {
        let shown = page(driver, READ, vec![Value::String(task_id.to_string())]).await?;
        let text = shown.get("text").and_then(Value::as_str).unwrap_or("");
        if shown.get("signal").and_then(Value::as_str) == Some(signal)
            && text.ends_with(label)
            && shown.get("stale").and_then(Value::as_str) == Some("false")
        {
            return Ok(());
        }
        if started.elapsed() > RENDER_DEADLINE {
            bail!("the card never showed {label:?}; its pull request badge shows {shown}");
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn texts(driver: &WebDriver, selector: &str) -> Result<Vec<String>> {
    let found = page(
        driver,
        "return [...document.querySelectorAll(arguments[0])].map(e => e.textContent.trim());",
        vec![Value::String(selector.to_string())],
    )
    .await?;
    Ok(found
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

/// Wait, briefly, for a `gh pr view` beyond the `before` already counted.
async fn await_asked_since(gh: &FakeGh, before: usize) -> Result<()> {
    let started = Instant::now();
    while gh.view_count()? <= before {
        if started.elapsed() > PRESS_TO_GH {
            bail!("pressing the card's Refresh did not ask GitHub within {PRESS_TO_GH:?}");
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}
