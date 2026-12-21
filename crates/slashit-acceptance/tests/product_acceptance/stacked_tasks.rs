// SPDX-License-Identifier: MPL-2.0
//! A task stacked on another, through the parent's merge to the child's own
//! pull request.
//!
//! The parent and the child are run by the real executor, the parent's pull
//! request is opened by approving it, and the parent's merge is learned the
//! way a user's board learns it: GitHub (the fake `gh`) reports the pull
//! request as merged and the drawer's Refresh asks. The squash commit GitHub
//! would have made is made on `origin` by a scratch clone, since that is what
//! a merge on GitHub does and nothing SlashIt does. The child's pull request
//! is then opened by approving the child, which is the one point at which
//! SlashIt restacks an unpublished child onto the default branch.
//!
//! What each step is held to is read from places that cannot vouch for each
//! other: the product's own `list_tasks`, the task file, git (the fixture and
//! its bare `origin`), and the arguments `gh` was called with.

use super::human_review::{await_approval, await_task, click, install_fakes, open_reviewed_drawer, open_reviewed_drawer_to_approve, read_task, HR_APPROVE};
use super::task_runs::{branch_name_of, create_task, git_commit_exists, git_is_ancestor, git_out, register_project, run_to_review};
use super::*;
use slashit_acceptance::fake_gh::FakeGh;

const DRAWER_PR_REFRESH: &str = "[data-testid=\"task-drawer-pr-refresh\"]";
const PR_CREATED_COLUMN: &str = "[data-testid=\"column-prcreated\"]";
const DONE_COLUMN_SELECTOR: &str = "[data-testid=\"column-done\"]";
const GITHUB_ADDRESS: &str = "git@github.com:slashit-acceptance/fixture.git";

impl GitFixture {
    /// Make `origin` read as the GitHub repository the fake `gh` stands for,
    /// while everything git does with it still reaches the bare repository
    /// beside the fixture: pushes through the push URL, and fetches and
    /// listings through an `ssh` stand-in that serves that repository (see
    /// `fixtures/ssh-to-local-origin`). Nothing can reach a real host.
    fn serve_origin_as_github(&self) -> Result<()> {
        let origin = self.origin.as_deref().context("this fixture was created without an origin")?;
        let origin = origin.to_str().context("the origin path is not UTF-8")?;
        let shim = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join("ssh-to-local-origin");
        let shim = shim.to_str().context("the ssh stand-in's path is not UTF-8")?;
        git(&self.path, &["remote", "set-url", "origin", GITHUB_ADDRESS])?;
        git(&self.path, &["remote", "set-url", "--push", "origin", origin])?;
        git(&self.path, &["config", "core.sshCommand", &format!("'{shim}' '{origin}'")])
    }

    /// The commit `branch` is at in the bare `origin`, if it is there.
    fn remote_tip(&self, branch: &str) -> Result<Option<String>> {
        let origin = self.origin.as_deref().context("this fixture was created without an origin")?;
        let refname = format!("refs/heads/{branch}");
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(origin)
            .args(["rev-parse", "--verify", "--quiet", &refname])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .with_context(|| format!("could not resolve {refname} in origin"))?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
    }

    /// What GitHub does when a pull request is squash-merged: one new commit
    /// on `origin`'s `main` holding the branch's changes, none of the
    /// branch's own commits. Done in a scratch clone, which is removed again,
    /// and returns the new commit.
    fn squash_merge_on_origin(&self, branch: &str, title: &str) -> Result<String> {
        self.squash_merge_on_origin_with(branch, title, &[])
    }

    /// [`Self::squash_merge_on_origin`] where the pull request also carries
    /// `extra` files (name, content), as a replacement that covers more work.
    fn squash_merge_on_origin_with(&self, branch: &str, title: &str, extra: &[(&str, &str)]) -> Result<String> {
        let origin = self.origin.as_deref().context("this fixture was created without an origin")?;
        let origin = origin.to_str().context("the origin path is not UTF-8")?;
        let clone = self.state_root.join("github-side-clone");
        git_out(&self.state_root, &["clone", "--quiet", "--branch", "main", origin, clone.to_str().context("clone path")?])?;
        let landed = (|| -> Result<String> {
            git(&clone, &["config", "user.name", "GitHub"])?;
            git(&clone, &["config", "user.email", "noreply@localhost"])?;
            git(&clone, &["config", "commit.gpgsign", "false"])?;
            git(&clone, &["merge", "--squash", "--quiet", &format!("origin/{branch}")])?;
            for (name, content) in extra {
                std::fs::write(clone.join(name), content).with_context(|| format!("could not write {name}"))?;
                git(&clone, &["add", name])?;
            }
            git(&clone, &["commit", "--quiet", "-m", title])?;
            git(&clone, &["push", "--quiet", "origin", "main"])?;
            git_out(&clone, &["rev-parse", "HEAD"])
        })();
        let _ = std::fs::remove_dir_all(&clone);
        landed
    }
}

/// A parent task with a pull request, a child stacked on it, the parent's
/// merge, and the child's pull request: the child is restacked onto the
/// default branch the parent landed on, exactly once, and opened against it.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_stacked_on_a_parent_is_restacked_onto_the_default_branch_once_the_parent_lands() {
    let context = TestContext::new("stacked_task_lifecycle").expect("harness setup");
    let outcome = stacked_journey(&context).await;
    context.finish(outcome);
}

/// What the first session establishes and the second looks for.
struct Restacked {
    project_id: String,
    child: ExecutedTask,
    landed: String,
}

async fn stacked_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (_agent, gh) = install_fakes(context, &root)?;
    // Real work, so reviews run and the parent and the child each leave
    // commits of their own, in different files.
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.serve_origin_as_github()?;

    let session = context.start_session("stacked").await?;
    let outcome = stack_land_and_restack(session.driver(), &gh, &repository).await;
    context.close_session(session, "stacked", &outcome).await?;
    let restacked = outcome?;

    // The same facts, in the task file.
    let persisted = persisted_origin(&root, &restacked.child.id)?;
    if persisted != ("default_base".to_string(), Some("main".to_string()), Some(restacked.landed.clone())) {
        bail!("the task file holds branch origin and base {persisted:?}, expected the default base main at {}", restacked.landed);
    }

    let session = context.start_session("stacked-restart").await?;
    let outcome = restack_survives_a_restart(session.driver(), &repository, &restacked).await;
    context.close_session(session, "stacked-restart", &outcome).await?;
    outcome
}

/// `(origin kind, default branch if any, base commit)` as the task file holds them.
fn persisted_origin(root: &Path, task_id: &str) -> Result<(String, Option<String>, Option<String>)> {
    for file in toml_files(root)? {
        let Ok(contents) = std::fs::read_to_string(&file) else { continue };
        let Ok(document) = contents.parse::<toml::Value>() else { continue };
        let Some(record) = task_record(&document, task_id) else { continue };
        let origin = record.get("branch_origin").context("the task file records no branch origin")?;
        let text = |value: Option<&toml::Value>| value.and_then(toml::Value::as_str).map(str::to_string);
        return Ok((
            text(origin.get("kind")).context("the branch origin has no kind")?,
            text(origin.get("branch")),
            text(record.get("base_commit")),
        ));
    }
    bail!("no task file under {} holds task {task_id}", root.display())
}

async fn stack_land_and_restack(
    driver: &WebDriver,
    gh: &FakeGh,
    repository: &GitFixture,
) -> Result<Restacked> {
    let project_id = register_project(driver, repository).await?;

    // --- The parent, with its own pull request --------------------------------
    let (parent_id, parent_title) = create_task(driver, &project_id, "Stack parent", &[]).await?;
    let parent = run_to_review(driver, &project_id, &parent_id, &parent_title).await?;
    let parent_branch = branch_name_of(&read_task(driver, &parent).await?)?;
    let parent_file = own_work_file_of(&parent)?;
    let parent_tip = repository.branch_tip(&parent_branch)?.context("the parent branch is missing")?;
    approve_and_open_the_pull_request(driver, &parent, gh).await?;
    let parent_pr = gh.pr_for(&parent_branch)?.context("gh opened no pull request for the parent")?;
    let parent_number: u64 = parent_pr
        .rsplit('/')
        .next()
        .and_then(|n| n.parse().ok())
        .with_context(|| format!("cannot read a pull request number from {parent_pr}"))?;
    if repository.remote_tip(&parent_branch)?.as_deref() != Some(parent_tip.as_str()) {
        bail!("origin does not hold the parent's branch at its reviewed tip {parent_tip}");
    }

    // --- The child, created depending on the parent and run -------------------
    let (child_id, child_title) = create_task(driver, &project_id, "Stack child", &[parent_id.as_str()]).await?;
    let child = run_to_review(driver, &project_id, &child_id, &child_title).await?;
    let child_task = read_task(driver, &child).await?;
    let child_branch = branch_name_of(&child_task)?;
    if child_branch == parent_branch {
        bail!("the child runs on its parent's branch {parent_branch}");
    }
    let child_tip_before = repository.branch_tip(&child_branch)?.context("the child branch is missing")?;

    // The stack, as the product recorded it when it created the child's branch.
    if child_task.pointer("/branch_origin/kind").and_then(Value::as_str) != Some("stacked")
        || child_task.pointer("/branch_origin/parent_branch").and_then(Value::as_str) != Some(parent_branch.as_str())
    {
        bail!("the child's branch origin is {:?}, not stacked on {parent_branch}", child_task.get("branch_origin"));
    }
    if child_task.get("base_commit").and_then(Value::as_str) != Some(parent_tip.as_str()) {
        bail!("the child's fork point is {:?}, not the parent's tip {parent_tip}", child_task.get("base_commit"));
    }
    // And as git holds it: the child starts at the parent's tip and adds
    // exactly one commit of its own, in its own file.
    let repo = repository.path_buf();
    if !git_is_ancestor(&repo, &parent_tip, &child_tip_before)? {
        bail!("the child's branch does not contain the parent's tip {parent_tip}");
    }
    let own = git_out(&repo, &["rev-list", &format!("{parent_tip}..{child_tip_before}")])?;
    if own.lines().count() != 1 {
        bail!("the child holds {} commits beyond the parent's tip, expected its one: {own}", own.lines().count());
    }
    let child_file = own_work_file_of(&child)?;
    if repository.file_at(&child_branch, &child_file)?.as_deref() != Some(fake_agent::WORK_CONTENT)
        || repository.file_at(&parent_branch, &child_file)?.is_some()
    {
        bail!("{child_file} is not the child's own work");
    }
    if repository.remote_tip(&child_branch)?.is_some() || gh.pr_for(&child_branch)?.is_some() {
        bail!("the child was published before anyone approved it");
    }
    let main_before = repository.branch_tip("main")?;

    // --- The parent lands on GitHub --------------------------------------------
    let pr_commits = git_out(&repo, &["rev-list", "--reverse", &format!("main..{parent_tip}")])?;
    let landed = repository.squash_merge_on_origin(&parent_branch, &format!("{parent_title} (#{parent_number})"))?;
    gh.script_pr_list_of(
        &parent_branch,
        &json!([{ "number": parent_number, "state": "MERGED", "baseRefName": "main", "isCrossRepository": false, "url": parent_pr }]),
    )?;
    gh.script_pr_view_of(
        parent_number,
        &json!({
            "number": parent_number, "state": "MERGED", "baseRefName": "main", "headRefName": parent_branch,
            "headRefOid": parent_tip,
            "isCrossRepository": false, "mergeCommit": { "oid": landed },
            "mergeable": "UNKNOWN", "reviewDecision": "", "statusCheckRollup": [],
        }),
    )?;
    gh.script_pr_commits(parent_number, &pr_commits.lines().map(str::to_string).collect::<Vec<_>>())?;

    // SlashIt learns of it from the parent's Refresh and finishes the parent.
    open_board(driver, &project_id).await?;
    open_reviewed_drawer_of_a_delivered_task(driver, &parent).await?;
    click(driver, DRAWER_PR_REFRESH, "the parent's pull request Refresh").await?;
    await_task(driver, &parent, "Done after its pull request merged", |t| status_of(t) == Some("done")).await?;
    await_worktree_removal(repository, &parent.worktree_path).await?;
    if repository.branch_tip(&parent_branch)?.as_deref() != Some(parent_tip.as_str()) {
        bail!("finishing the merged parent moved or removed its branch");
    }
    // The child is still stacked: nothing has restacked it yet.
    let child_task = read_task(driver, &child).await?;
    if child_task.pointer("/branch_origin/kind").and_then(Value::as_str) != Some("stacked")
        || repository.branch_tip(&child_branch)?.as_deref() != Some(child_tip_before.as_str())
    {
        bail!("the parent landing already changed the child: {child_task}");
    }

    // --- The child's pull request ------------------------------------------------
    open_board(driver, &project_id).await?;
    open_reviewed_drawer_to_approve(driver, &child).await?;
    let label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if label != "Approve & Create PR" {
        bail!("the drawer offers {label:?}, not Approve & Create PR");
    }
    click(driver, HR_APPROVE, "Approve & Create PR").await?;
    refused_until_fresh_approval(driver, &child, gh, repository, &child_branch, &child_tip_before).await?;
    approve_and_open_the_pull_request(driver, &child, gh).await?;
    let settled = read_task(driver, &child).await?;
    if gh.create_attempts()? != 2 {
        bail!("gh pr create ran {} times for two approvals", gh.create_attempts()?);
    }
    let created = gh
        .invocations()?
        .into_iter()
        .find(|args| args.iter().any(|a| a == "create") && args.windows(2).any(|w| w[0] == "--head" && w[1] == child_branch))
        .context("gh was never asked to open the child's pull request")?;
    if !created.windows(2).any(|w| w[0] == "--base" && w[1] == "main") {
        bail!("the child's pull request was not opened against main: {created:?}");
    }

    // The task now says it starts at what landed.
    if settled.pointer("/branch_origin/kind").and_then(Value::as_str) != Some("default_base")
        || settled.pointer("/branch_origin/branch").and_then(Value::as_str) != Some("main")
        || settled.get("base_commit").and_then(Value::as_str) != Some(landed.as_str())
    {
        bail!(
            "after the restack the child records origin {:?} and fork point {:?}, expected the default base main at {landed}",
            settled.get("branch_origin"),
            settled.get("base_commit")
        );
    }
    // And git agrees: the branch was replayed, not merely relabelled.
    let child_tip = repository.branch_tip(&child_branch)?.context("the child branch is gone")?;
    if child_tip == child_tip_before {
        bail!("the child's branch was not rewritten");
    }
    if !git_is_ancestor(&repo, &landed, &child_tip)? {
        bail!("the child's branch does not sit on what landed ({landed})");
    }
    if git_is_ancestor(&repo, &parent_tip, &child_tip)? {
        bail!("the child's branch still carries the parent's original commit {parent_tip}");
    }
    let own = git_out(&repo, &["rev-list", &format!("{landed}..{child_tip}")])?;
    if own.lines().count() != 1 || repository.file_at(&child_branch, &child_file)?.as_deref() != Some(fake_agent::WORK_CONTENT) {
        bail!("the restacked child does not hold exactly its own work: {own:?}");
    }
    if repository.file_at(&child_branch, &parent_file)?.as_deref() != Some(fake_agent::WORK_CONTENT) {
        bail!("the restacked child lost the parent's work, which landed on main");
    }
    if repository.remote_tip(&child_branch)?.as_deref() != Some(child_tip.as_str()) {
        bail!("origin does not hold the restacked child at {child_tip}");
    }
    // Nothing else moved: the parent's branch, local main, and the old work.
    if repository.branch_tip(&parent_branch)?.as_deref() != Some(parent_tip.as_str()) || repository.branch_tip("main")? != main_before {
        bail!("restacking the child moved the parent's branch or the local main");
    }
    if !git_commit_exists(&repo, &child_tip_before)? {
        bail!("the child's previous tip {child_tip_before} no longer exists");
    }
    let backups = git_out(&repo, &["for-each-ref", "refs/slashit/restack-backup"])?;
    if !backups.is_empty() {
        bail!("a restack backup ref was left behind: {backups}");
    }
    // The checkout follows its branch and holds nothing uncommitted.
    if git_out(&child.worktree_path, &["rev-parse", "HEAD"])? != child_tip
        || !git_out(&child.worktree_path, &["status", "--porcelain"])?.is_empty()
    {
        bail!("the child's checkout is not clean at the restacked tip");
    }

    open_board(driver, &project_id).await?;
    assert_card_in_column(driver, PR_CREATED_COLUMN, &child.title).await?;
    assert_card_in_column(driver, DONE_COLUMN_SELECTOR, &parent.title).await?;
    Ok(Restacked { project_id, child, landed })
}

/// The file the fake agent left in `task`'s checkout. It names the file after
/// the checkout directory, so this reads the directory from the persisted
/// worktree path rather than assuming it is called like the branch.
fn own_work_file_of(task: &ExecutedTask) -> Result<String> {
    let directory = task
        .worktree_path
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("the checkout {} has no name", task.worktree_path.display()))?;
    Ok(fake_agent::own_work_file(directory))
}

/// Approve & Create PR from the drawer, and wait for PR Created.
async fn approve_and_open_the_pull_request(driver: &WebDriver, task: &ExecutedTask, gh: &FakeGh) -> Result<()> {
    let before = gh.create_attempts()?;
    open_board(driver, &task.project_id).await?;
    open_reviewed_drawer_to_approve(driver, task).await?;
    let label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if label != "Approve & Create PR" {
        bail!("a GitHub project should offer Approve & Create PR, the drawer offers {label:?}");
    }
    click(driver, HR_APPROVE, "Approve & Create PR").await?;
    await_task(driver, task, "PR Created", |t| status_of(t) == Some("pr_created")).await?;
    if gh.create_attempts()? != before + 1 {
        bail!("approving {} did not open exactly one pull request", task.title);
    }
    Ok(())
}

/// After an approval whose branch was restacked: the approval is kept as
/// history, the new candidate is undecided, nothing was pushed and no pull
/// request was created. Leaves the task awaiting a fresh Human approval.
async fn refused_until_fresh_approval(
    driver: &WebDriver,
    task: &ExecutedTask,
    gh: &FakeGh,
    repository: &GitFixture,
    branch: &str,
    old_tip: &str,
) -> Result<()> {
    let shown = await_text(driver, HR_ERROR, |t| t.contains("not the commit you approved"), "why the restacked candidate was not published").await?;
    let now = read_task(driver, task).await?;
    let new_tip = repository.branch_tip(branch)?.context("the restacked branch is gone")?;
    let entries = now.pointer("/human_review/entries").and_then(Value::as_array).context("no review entries")?;
    let arrivals = now.pointer("/human_review/arrivals").and_then(Value::as_u64).context("no arrivals")?;
    if new_tip == old_tip
        || !shown.contains(&new_tip)
        || status_of(&now) != Some("human_review")
        || entries.len() != 1
        || entries[0].get("approved_tip").and_then(Value::as_str) != Some(old_tip)
        || entries[0].get("arrival").and_then(Value::as_u64) == Some(arrivals)
        || repository.remote_tip(branch)?.is_some()
        || gh.pr_for(branch)?.is_some()
    {
        bail!("the old approval was not retired for the restacked candidate {new_tip}: {now}");
    }
    open_board(driver, &task.project_id).await?;
    open_reviewed_drawer_to_approve(driver, task).await?;
    let label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if label != "Approve & Create PR" {
        bail!("the restacked candidate is not awaiting a fresh approval: {label:?}");
    }
    Ok(())
}

/// Open the drawer of a task whose pull request is open.
async fn open_reviewed_drawer_of_a_delivered_task(driver: &WebDriver, task: &ExecutedTask) -> Result<()> {
    open_drawer(driver, &task.id, &task.title).await?;
    ui::visible(driver, DRAWER_PR_REFRESH).await.context("the drawer offers no pull request Refresh")?;
    Ok(())
}

async fn restack_survives_a_restart(driver: &WebDriver, repository: &GitFixture, restacked: &Restacked) -> Result<()> {
    ui::assert_frontend_is_real(driver).await?;
    show_on_board(driver, &restacked.project_id, PR_CREATED_COLUMN, &restacked.child.title).await?;
    let task = read_task(driver, &restacked.child).await?;
    if status_of(&task) != Some("pr_created")
        || task.pointer("/branch_origin/kind").and_then(Value::as_str) != Some("default_base")
        || task.get("base_commit").and_then(Value::as_str) != Some(restacked.landed.as_str())
    {
        bail!("after a restart the child is {task}");
    }
    let branch = branch_name_of(&task)?;
    if repository.remote_tip(&branch)? != repository.branch_tip(&branch)? {
        bail!("after a restart the child's branch and origin's disagree");
    }
    Ok(())
}


// --- A stacked candidate a merged pull request already delivered --------------

const SUPERSESSION_NUMBER: &str = "[data-testid=\"task-drawer-supersession-number\"]";
const SUPERSESSION_CHECK: &str = "[data-testid=\"task-drawer-supersession-preview\"]";
const SUPERSESSION_APPLY: &str = "[data-testid=\"task-drawer-supersession-apply\"]";
const SUPERSESSION_RECORDED: &str = "[data-testid=\"task-drawer-supersession-recorded\"]";
const SUPERSESSION_ERROR: &str = "[data-testid=\"task-drawer-supersession-error\"]";
const SUPERSESSION_PREVIEW: &str = "[data-testid=\"task-drawer-supersession-preview-result\"]";
const HR_ERROR: &str = "[data-testid=\"human-review-error\"]";
const HR_PR_ERROR: &str = "[data-testid=\"human-review-pr-error\"]";
const HR_RETRY_PR: &str = "[data-testid=\"human-review-retry-pr\"]";

/// A Task stacked on a Task that is itself stacked on a landed pull request
/// cannot open its pull request while a third Task is stacked on it. When a
/// merged pull request already carries that third Task's work, the person
/// records that in its drawer, and the same Retry Create PR then restacks.
/// Everything is synthetic: nothing here is a real Task or repository.
#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_stacked_candidate_unblocks_the_parents_pull_request_and_keeps_both_candidates() {
    let context = TestContext::new("stack_supersession").expect("harness setup");
    let outcome = supersession_journey(&context).await;
    context.finish(outcome);
}

async fn supersession_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (_agent, gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    repository.serve_origin_as_github()?;
    let session = context.start_session("supersession").await?;
    let outcome = supersede_and_restack(session.driver(), &gh, &repository).await;
    context.close_session(session, "supersession", &outcome).await?;
    outcome
}

async fn supersede_and_restack(driver: &WebDriver, gh: &FakeGh, repository: &GitFixture) -> Result<()> {
    let repo = repository.path_buf();
    let project_id = register_project(driver, repository).await?;

    // --- P: its pull request lands (the replacement) --------------------------
    let (p_id, p_title) = create_task(driver, &project_id, "Replacement", &[]).await?;
    let p = run_to_review(driver, &project_id, &p_id, &p_title).await?;
    let p_branch = branch_name_of(&read_task(driver, &p).await?)?;
    let p_tip = repository.branch_tip(&p_branch)?.context("the replacement branch is missing")?;
    approve_and_open_the_pull_request(driver, &p, gh).await?;
    let p_pr = gh.pr_for(&p_branch)?.context("gh opened no pull request for the replacement")?;
    let p_number: u64 = p_pr.rsplit('/').next().and_then(|n| n.parse().ok()).context("no pull request number")?;

    // --- A stacked on P, B stacked on A, both in Human Review ------------------
    let (a_id, a_title) = create_task(driver, &project_id, "Stack parent", &[p_id.as_str()]).await?;
    let a = run_to_review(driver, &project_id, &a_id, &a_title).await?;
    let a_branch = branch_name_of(&read_task(driver, &a).await?)?;
    let (b_id, b_title) = create_task(driver, &project_id, "Stack child", &[a_id.as_str()]).await?;
    let b = run_to_review(driver, &project_id, &b_id, &b_title).await?;
    let b_task = read_task(driver, &b).await?;
    let b_branch = branch_name_of(&b_task)?;
    if b_task.pointer("/branch_origin/parent_branch").and_then(Value::as_str) != Some(a_branch.as_str()) {
        bail!("the child is not stacked on {a_branch}: {:?}", b_task.get("branch_origin"));
    }
    let a_tip = repository.branch_tip(&a_branch)?.context("the parent branch is missing")?;
    let b_tip = repository.branch_tip(&b_branch)?.context("the child branch is missing")?;
    let b_file = own_work_file_of(&b)?;

    // --- P lands, and its pull request also carries B's work -------------------
    let landed = repository.squash_merge_on_origin_with(
        &p_branch,
        &format!("{p_title} (#{p_number})"),
        &[(b_file.as_str(), fake_agent::WORK_CONTENT)],
    )?;
    let p_commits = git_out(&repo, &["rev-list", "--reverse", &format!("main..{p_tip}")])?;
    gh.script_pr_list_of(
        &p_branch,
        &json!([{ "number": p_number, "state": "MERGED", "baseRefName": "main", "isCrossRepository": false, "url": p_pr }]),
    )?;
    gh.script_pr_view_of(
        p_number,
        &json!({
            "number": p_number, "state": "MERGED", "baseRefName": "main", "headRefName": p_branch,
            "headRefOid": p_tip, "isCrossRepository": false, "mergeCommit": { "oid": landed },
            "mergeable": "UNKNOWN", "reviewDecision": "", "statusCheckRollup": [],
        }),
    )?;
    gh.script_pr_commits(p_number, &p_commits.lines().map(str::to_string).collect::<Vec<_>>())?;
    open_board(driver, &project_id).await?;
    open_reviewed_drawer_of_a_delivered_task(driver, &p).await?;
    click(driver, DRAWER_PR_REFRESH, "the replacement's pull request Refresh").await?;
    await_task(driver, &p, "Done after its pull request merged", |t| status_of(t) == Some("done")).await?;

    // --- A's pull request is refused while B is stacked on it -----------------
    let attempts = gh.create_attempts()?;
    open_board(driver, &project_id).await?;
    open_reviewed_drawer_to_approve(driver, &a).await?;
    let label = await_approval(driver, HR_APPROVE, "the approve action").await?;
    if label != "Approve & Create PR" {
        bail!("the drawer offers {label:?}, not Approve & Create PR");
    }
    click(driver, HR_APPROVE, "Approve & Create PR").await?;
    let shown = await_text(driver, HR_PR_ERROR, |t| !t.is_empty(), "why the pull request was refused").await?;
    if !shown.contains(&b_title) || gh.create_attempts()? != attempts {
        bail!("the refusal does not name the stacked child, or gh was asked to create: {shown:?}");
    }
    let a_after_refusal = read_task(driver, &a).await?;
    if status_of(&a_after_refusal) != Some("human_review")
        || repository.branch_tip(&a_branch)?.as_deref() != Some(a_tip.as_str())
    {
        bail!("the refusal moved the parent: {a_after_refusal}");
    }
    if !approved_once(&a_after_refusal) {
        bail!("the refused attempt did not leave exactly one approval: {a_after_refusal}");
    }

    // --- B's drawer: a wrong pull request is refused, nothing changes ----------
    open_board(driver, &project_id).await?;
    open_drawer(driver, &b.id, &b.title).await?;
    ui::visible(driver, SUPERSESSION_NUMBER).await?.send_keys("999999").await?;
    click(driver, SUPERSESSION_CHECK, "Check").await?;
    await_text(driver, SUPERSESSION_ERROR, |t| t.contains("999999"), "why pull request 999999 is refused").await?;
    if count(driver, SUPERSESSION_APPLY).await? != 0 {
        bail!("an unknown pull request offers the confirmation");
    }
    let refs_before = git_out(&repo, &["for-each-ref", "refs/slashit/stack-supersession"])?;
    if !refs_before.is_empty() {
        bail!("a refused preview created references: {refs_before}");
    }

    // --- The right one is previewed, then confirmed ----------------------------
    ui::visible(driver, SUPERSESSION_NUMBER).await?.clear().await?;
    ui::visible(driver, SUPERSESSION_NUMBER).await?.send_keys(&p_number.to_string()).await?;
    click(driver, SUPERSESSION_CHECK, "Check").await?;
    let preview = await_text(driver, SUPERSESSION_PREVIEW, |t| t.contains(&landed), "the preview").await?;
    if !preview.contains(&b_file) || !preview.contains(&a_tip) || !preview.contains(&b_tip) {
        bail!("the preview does not name the covered path and both tips: {preview:?}");
    }
    click(driver, SUPERSESSION_APPLY, "Confirm: record as superseded").await?;
    await_text(driver, SUPERSESSION_RECORDED, |t| t.contains(&format!("#{p_number}")), "the recorded disposition").await?;

    let b_now = read_task(driver, &b).await?;
    if status_of(&b_now) != Some("human_review")
        || b_now.get("pr_url").is_some_and(|v| !v.is_null())
        || b_now.pointer("/stack_supersession/phase").and_then(Value::as_str) != Some("superseded")
        || b_now.get("human_review") != b_task.get("human_review")
    {
        bail!("recording moved or approved the child: {b_now}");
    }
    let parent_ref = b_now.pointer("/stack_supersession/parent_ref").and_then(Value::as_str).context("no parent ref")?.to_string();
    let child_ref = b_now.pointer("/stack_supersession/child_ref").and_then(Value::as_str).context("no child ref")?.to_string();
    if git_out(&repo, &["rev-parse", &parent_ref])? != a_tip || git_out(&repo, &["rev-parse", &child_ref])? != b_tip {
        bail!("the archive references do not hold the exact candidate tips");
    }
    if repository.branch_tip(&b_branch)?.as_deref() != Some(b_tip.as_str()) || gh.create_attempts()? != attempts {
        bail!("recording moved the child's branch or opened a pull request");
    }

    // --- The existing flow: Retry Create PR restacks and opens A's pull request
    open_board(driver, &project_id).await?;
    open_reviewed_drawer(driver, &a).await?;
    click(driver, HR_RETRY_PR, "Retry Create PR").await?;
    // The restack gave the branch a new tip: the old approval does not publish it.
    refused_until_fresh_approval(driver, &a, gh, repository, &a_branch, &a_tip).await?;
    approve_and_open_the_pull_request(driver, &a, gh).await?;
    let a_done = await_task(driver, &a, "PR Created", |t| status_of(t) == Some("pr_created")).await?;
    let entries = a_done.pointer("/human_review/entries").and_then(Value::as_array).context("no review entries")?;
    if entries.len() != 2
        || entries[0].get("approved_tip").and_then(Value::as_str) != Some(a_tip.as_str())
        || entries[1].get("approved_tip").and_then(Value::as_str) != repository.branch_tip(&a_branch)?.as_deref()
    {
        bail!("the old approval was not kept as history beside the fresh one: {a_done}");
    }
    if a_done.pointer("/branch_origin/kind").and_then(Value::as_str) != Some("default_base")
        || a_done.get("base_commit").and_then(Value::as_str) != Some(landed.as_str())
    {
        bail!("the parent was not restacked onto what landed: {a_done}");
    }
    let a_new = repository.branch_tip(&a_branch)?.context("the parent branch is gone")?;
    if a_new == a_tip || !git_is_ancestor(&repo, &landed, &a_new)? {
        bail!("the parent's branch was not replayed onto {landed}");
    }
    // The original candidates stay readable and the child is untouched.
    if !git_commit_exists(&repo, &a_tip)? || git_out(&repo, &["rev-parse", &parent_ref])? != a_tip {
        bail!("the parent's original tip was lost");
    }
    if repository.branch_tip(&b_branch)?.as_deref() != Some(b_tip.as_str())
        || git_out(&b.worktree_path, &["rev-parse", "HEAD"])? != b_tip
        || !git_out(&b.worktree_path, &["status", "--porcelain"])?.is_empty()
        || !a.worktree_path.is_dir()
    {
        bail!("the restack disturbed the child's branch or a Checkout");
    }
    let b_final = read_task(driver, &b).await?;
    if status_of(&b_final) != Some("human_review") || b_final.get("stack_supersession") != b_now.get("stack_supersession") {
        bail!("the child changed: {b_final}");
    }
    Ok(())
}

/// Whether the task's review record holds exactly one decision, an approval.
fn approved_once(task: &Value) -> bool {
    task.pointer("/human_review/entries")
        .and_then(Value::as_array)
        .is_some_and(|e| e.len() == 1 && e[0].get("decision").and_then(Value::as_str) == Some("approved"))
}


// --- Closing a stacked parent and child without delivery -----------------------

const DISPOSITION_OPEN: &str = "[data-testid=\"task-drawer-disposition-open\"]";
const DISPOSITION_REASON: &str = "[data-testid=\"task-drawer-disposition-reason\"]";
const DISPOSITION_SUPERSEDED_BY: &str = "[data-testid=\"task-drawer-disposition-superseded-by\"]";
const DISPOSITION_REVIEW: &str = "[data-testid=\"task-drawer-disposition-confirm\"]";
const DISPOSITION_DIALOG_CONFIRM: &str = "[data-testid=\"task-drawer-disposition-dialog-confirm\"]";
const REPLACEMENT_PR: &str = "https://github.com/slashit-acceptance/fixture/pull/457";

/// A stacked parent and child, both in Human Review with no pull request, are
/// closed from their drawers as superseded by a replacement. Both keep their
/// branches and unique work, neither is recorded as delivered or approved on
/// the other's behalf, and a Task that depends on the child is still refused
/// its start. Everything is synthetic: nothing here is a real Task.
#[tokio::test(flavor = "multi_thread")]
async fn a_stacked_parent_and_child_are_superseded_from_the_drawer_without_satisfying_a_dependent() {
    let context = TestContext::new("stack_disposition").expect("harness setup");
    let outcome = disposition_journey(&context).await;
    context.finish(outcome);
}

async fn disposition_journey(context: &TestContext) -> Result<()> {
    let root = context.state().path().to_path_buf();
    let (_agent, _gh) = install_fakes(context, &root)?;
    context.set_child_env(fake_agent::WRITE_OWN_FILE_VAR, "1");
    let repository = GitFixture::create(&root.join("fixture-repo"))?;
    let session = context.start_session("stack-disposition").await?;
    let outcome = supersede_parent_and_child(session.driver(), &repository).await;
    context.close_session(session, "stack-disposition", &outcome).await?;
    outcome
}

/// Close `task` from its drawer as superseded by [`REPLACEMENT_PR`], and
/// return the Task as the product lists it afterwards.
async fn supersede_from_the_drawer(driver: &WebDriver, project_id: &str, task: &ExecutedTask) -> Result<Value> {
    open_board(driver, project_id).await?;
    open_drawer(driver, &task.id, &task.title).await?;
    click(driver, DISPOSITION_OPEN, "Cancel or supersede").await?;
    // A reason is required: the review action is not offered without one.
    let review = ui::visible(driver, DISPOSITION_REVIEW).await?;
    if review.is_enabled().await? {
        bail!("{} can be closed with no reason", task.title);
    }
    ui::visible(driver, DISPOSITION_REASON).await?.send_keys("Replaced by the merged delivery").await?;
    ui::visible(driver, DISPOSITION_SUPERSEDED_BY).await?.send_keys(REPLACEMENT_PR).await?;
    click(driver, DISPOSITION_REVIEW, "Review and close").await?;
    click(driver, DISPOSITION_DIALOG_CONFIRM, "the explicit confirmation").await?;
    await_task(driver, task, "Done after being superseded", |t| status_of(t) == Some("done")).await
}

fn superseded_without_delivery(task: &Value) -> bool {
    let entries = task.get("activity").and_then(Value::as_array);
    let has = |kind: &str| entries.is_some_and(|e| e.iter().any(|e| e.pointer("/kind/type").and_then(Value::as_str) == Some(kind)));
    has("superseded")
        && !has("merged_delivery_reconciled")
        && !has("merged_delivery_acknowledged")
        && !has("closed_without_delivery")
}

fn no_approval(task: &Value) -> bool {
    task.pointer("/human_review/entries")
        .and_then(Value::as_array)
        .is_none_or(|e| e.iter().all(|e| e.get("decision").and_then(Value::as_str) != Some("approved")))
}

async fn supersede_parent_and_child(driver: &WebDriver, repository: &GitFixture) -> Result<()> {
    let repo = repository.path_buf();
    let project_id = register_project(driver, repository).await?;

    let (p_id, p_title) = create_task(driver, &project_id, "Disposition parent", &[]).await?;
    let p = run_to_review(driver, &project_id, &p_id, &p_title).await?;
    let p_branch = branch_name_of(&read_task(driver, &p).await?)?;
    let (c_id, c_title) = create_task(driver, &project_id, "Disposition child", &[p_id.as_str()]).await?;
    let c = run_to_review(driver, &project_id, &c_id, &c_title).await?;
    let c_task = read_task(driver, &c).await?;
    let c_branch = branch_name_of(&c_task)?;
    if c_task.pointer("/branch_origin/parent_branch").and_then(Value::as_str) != Some(p_branch.as_str()) {
        bail!("the child is not stacked on {p_branch}: {:?}", c_task.get("branch_origin"));
    }
    let p_tip = repository.branch_tip(&p_branch)?.context("the parent branch is missing")?;
    let c_tip = repository.branch_tip(&c_branch)?.context("the child branch is missing")?;
    let (d_id, d_title) = create_task(driver, &project_id, "Disposition dependent", &[c_id.as_str()]).await?;

    // --- The child, then the parent, are closed as superseded -----------------
    let c_done = supersede_from_the_drawer(driver, &project_id, &c).await?;
    let p_done = supersede_from_the_drawer(driver, &project_id, &p).await?;
    for (name, done) in [("child", &c_done), ("parent", &p_done)] {
        if !superseded_without_delivery(done) || !no_approval(done) || done.get("pr_url").is_some_and(|v| !v.is_null()) {
            bail!("the {name} is not recorded as superseded without delivery or approval: {done}");
        }
    }

    // --- Unique work is preserved, and nothing was published ------------------
    if repository.branch_tip(&p_branch)?.as_deref() != Some(p_tip.as_str())
        || repository.branch_tip(&c_branch)?.as_deref() != Some(c_tip.as_str())
        || !git_is_ancestor(&repo, &p_tip, &c_tip)?
    {
        bail!("closing moved or removed a candidate branch");
    }
    if repository.remote_tip(&p_branch).ok().flatten().is_some() || repository.remote_tip(&c_branch).ok().flatten().is_some() {
        bail!("closing published a branch");
    }

    // --- A Task depending on the child is not started on it -------------------
    ui::invoke(driver, "update_task_status", json!({ "taskId": d_id, "status": "in_progress" })).await?;
    let settled = await_status(driver, &project_id, &d_id, &["human_review", "error", "backlog", "done"]).await?;
    let message = settled.get("error_message").and_then(Value::as_str).unwrap_or_default();
    if matches!(status_of(&settled), Some("human_review" | "done")) || !message.contains("closed without") {
        bail!("{d_title} was started on work that was never delivered: {settled}");
    }
    if settled.get("branch_name").is_some_and(|v| !v.is_null()) {
        bail!("{d_title} got a branch from an undelivered dependency: {settled}");
    }
    Ok(())
}
