use super::*;

const CHILD_PR_URL: &str = "https://github.com/testorg/testrepo/pull/21";
const MERGED_PARENT: &str =
    r#"[{"number":7,"state":"MERGED","baseRefName":"main","isCrossRepository":false}]"#;

/// How the parent's pull request landed on the remote's `main`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Landing {
    /// One new commit holding the parent's changes.
    Squash,
    /// The parent's commits replayed on `main` with new object IDs.
    Rebase,
    /// A merge commit whose second parent is the parent's tip.
    Merge,
}

#[derive(Clone, Copy, Debug)]
struct Spec {
    landing: Landing,
    /// The parent's branch is deleted on `origin` after landing.
    delete_parent: bool,
    /// The parent got another commit after the task forked from
    /// it, and that commit landed with the rest.
    parent_commit_after_fork: bool,
    /// The parent's last commit was amended (and force-pushed)
    /// after the task forked from it, so what landed does not
    /// contain the commit the task was built on.
    amend_parent_after_fork: bool,
    /// `main` itself changed the task's own file before the
    /// parent landed, so replaying the task's commits conflicts.
    main_edits_child_file: bool,
    /// `main` itself already made the task's first change (B1)
    /// before the parent landed, so replaying B1 leaves it empty.
    main_has_first_child_change: bool,
    /// The parent had this many commits of its own (on p.txt)
    /// before A1, all listed in its pull request.
    parent_commits_before_a1: usize,
    /// The task forked from the parent while the parent still had
    /// no commits of its own, so the fork point is `main`'s commit.
    child_forks_before_parent_commits: bool,
    /// A1 also writes c.txt (c1) and A2 rewrites it (c2), so
    /// replaying A1 onto what landed conflicts on a.txt and c.txt.
    parent_touches_a_second_file: bool,
}

impl Spec {
    fn new(landing: Landing) -> Self {
        Spec {
            landing,
            delete_parent: false,
            parent_commit_after_fork: false,
            amend_parent_after_fork: false,
            main_edits_child_file: false,
            main_has_first_child_change: false,
            parent_commits_before_a1: 0,
            child_forks_before_parent_commits: false,
            parent_touches_a_second_file: false,
        }
    }
}

/// A stack whose parent has landed on the remote's `main`.
struct Landed {
    repo: RepoFixture,
    /// The task's own Git worktree, with `task-branch` checked out.
    worktree: PathBuf,
    /// The parent's tip the task's branch was created at (`A2`).
    base_commit: String,
    /// The task's branch tip before anything ran (`B2`).
    child_tip: String,
    /// What the parent's pull request listed as its commits.
    pr_commits: Vec<String>,
    /// What GitHub reports as the parent's `mergeCommit`.
    merge_commit: String,
}

fn commit_file(dir: &Path, file: &str, content: &str, subject: &str) {
    std::fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", subject]);
}

/// `git` that may fail, for the steps a test expects to fail.
fn git_status(dir: &Path, args: &[&str]) -> (bool, String) {
    let output = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

/// `main` <- `task-parent` (A1: a.txt v1; A2: a.txt v2 and
/// a2.txt, so A2 rewrites A1's line) <- `task-branch` (B1, B2 on
/// b.txt), the parent pushed, the task's branch in a worktree of
/// its own and never pushed. Then, on a separate clone standing in
/// for GitHub, `main` gets its own commit M2 and the parent lands
/// as `spec.landing` says. The checkout's `origin/main` is left
/// stale on purpose: nothing the code under test relies on may
/// come from an earlier fetch.
fn land(spec: Spec) -> Landed {
    let repo = RepoFixture::new();
    let co = repo.checkout.clone();
    git(&co, &["config", "user.name", "Test"]);
    git(&co, &["config", "user.email", "test@example.com"]);
    git(&co, &["checkout", "-q", "-b", "task-parent"]);
    let parent_commits = |co: &Path| {
        for n in 0..spec.parent_commits_before_a1 {
            commit_file(co, "p.txt", &format!("{n}\n"), &format!("P{n}"));
        }
        if spec.parent_touches_a_second_file {
            std::fs::write(co.join("c.txt"), "c1\n").unwrap();
        }
        commit_file(co, "a.txt", "v1\n", "A1");
        std::fs::write(co.join("a2.txt"), "x\n").unwrap();
        if spec.parent_touches_a_second_file {
            std::fs::write(co.join("c.txt"), "c2\n").unwrap();
        }
        commit_file(co, "a.txt", "v2\n", "A2");
    };
    if !spec.child_forks_before_parent_commits {
        parent_commits(&co);
    }
    let base_commit = git(&co, &["rev-parse", "task-parent"]);
    git(&co, &["checkout", "-q", "-b", "task-branch"]);
    commit_file(&co, "b.txt", "b1\n", "B1");
    commit_file(&co, "b.txt", "b2\n", "B2");
    let child_tip = git(&co, &["rev-parse", "task-branch"]);
    if spec.child_forks_before_parent_commits {
        git(&co, &["checkout", "-q", "task-parent"]);
        parent_commits(&co);
    }
    git(&co, &["push", "-q", "origin", "task-parent"]);
    git(&co, &["checkout", "-q", "main"]);
    let worktree = repo._tmp.path().join("task-worktree");
    git(
        &co,
        &[
            "worktree",
            "add",
            "-q",
            worktree.to_str().unwrap(),
            "task-branch",
        ],
    );

    if spec.parent_commit_after_fork {
        git(&co, &["checkout", "-q", "task-parent"]);
        commit_file(&co, "a.txt", "v3\n", "A3");
        git(&co, &["push", "-q", "origin", "task-parent"]);
        git(&co, &["checkout", "-q", "main"]);
    }
    if spec.amend_parent_after_fork {
        git(&co, &["checkout", "-q", "task-parent"]);
        std::fs::write(co.join("a.txt"), "v2 amended\n").unwrap();
        git(&co, &["commit", "-q", "-a", "--amend", "-m", "A2 amended"]);
        git(&co, &["push", "-q", "-f", "origin", "task-parent"]);
        git(&co, &["checkout", "-q", "main"]);
    }

    let hub = repo._tmp.path().join("hub");
    git(
        repo._tmp.path(),
        &[
            "clone",
            "-q",
            "-b",
            "main",
            repo.remote.to_str().unwrap(),
            hub.to_str().unwrap(),
        ],
    );
    let pr_commits: Vec<String> = git(
        &hub,
        &["rev-list", "--reverse", "origin/main..origin/task-parent"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    if spec.main_edits_child_file {
        commit_file(&hub, "b.txt", "main's own b\n", "M2");
    } else if spec.main_has_first_child_change {
        commit_file(&hub, "b.txt", "b1\n", "M2");
    } else {
        commit_file(&hub, "m.txt", "m2\n", "M2");
    }
    match spec.landing {
        Landing::Squash => {
            git(&hub, &["merge", "-q", "--squash", "origin/task-parent"]);
            git(&hub, &["commit", "-q", "-m", "Parent work (#7)"]);
        }
        Landing::Rebase => {
            for commit in &pr_commits {
                git(&hub, &["cherry-pick", commit]);
            }
        }
        Landing::Merge => {
            git(
                &hub,
                &[
                    "merge",
                    "-q",
                    "--no-ff",
                    "origin/task-parent",
                    "-m",
                    "Merge pull request #7",
                ],
            );
        }
    }
    let merge_commit = git(&hub, &["rev-parse", "HEAD"]);
    git(&hub, &["push", "-q", "origin", "main"]);
    if spec.delete_parent {
        git(&hub, &["push", "-q", "origin", "--delete", "task-parent"]);
    }
    Landed {
        repo,
        worktree,
        base_commit,
        child_tip,
        pr_commits,
        merge_commit,
    }
}

/// `gh`'s answers for a parent whose pull request #7 was merged
/// into `main`: the lookup by head branch, the pull request
/// itself with its merge commit, and its commits, listed through
/// the REST API with every page read.
fn merged_parent_answers(landed: &Landed) -> Vec<(String, String)> {
    merged_parent_answers_listing(landed, &landed.pr_commits)
}

/// [`merged_parent_answers`], with `listed` as the commits the
/// REST API lists for the pull request.
fn merged_parent_answers_listing(landed: &Landed, listed: &[String]) -> Vec<(String, String)> {
    let view = format!(
        r#"{{"state":"MERGED","baseRefName":"main","headRefName":"task-parent","isCrossRepository":false,"mergeCommit":{{"oid":"{}"}}"#,
        landed.merge_commit,
    );
    vec![
        any_pr_list_of("task-parent", MERGED_PARENT),
        (
            "pr view 7 --json state,baseRefName,headRefName,isCrossRepository,mergeCommit"
                .to_string(),
            format!("printf '%s' '{view}}}'"),
        ),
        (
            "api --paginate repos/{owner}/{repo}/pulls/7/commits --jq .[].sha".to_string(),
            format!("printf '%s\\n' {}", listed.join(" ")),
        ),
    ]
}

/// A task stacked on `task-parent`, on `task-branch` in the
/// fixture's worktree, whose recorded fork point is `base_commit`.
async fn seed_stacked_task(
    state: &crate::AppState,
    landed: &Landed,
    base_commit: Option<&str>,
) -> Uuid {
    let task_id = seed_origin_task(state, &landed.repo, stacked_on_parent(), true).await;
    let mut tasks = state.task.tasks.write().await;
    let task = tasks.get_mut(&task_id).unwrap();
    // Not Human Review: a pull request for a task awaiting a decision
    // is refused without an approval (U3a), and restacking reads no
    // status, so this fixture uses a state the delivery is allowed from.
    task.status = TaskStatus::Done;
    task.worktree_path = Some(landed.worktree.to_str().unwrap().to_string());
    task.base_commit = base_commit.map(str::to_string);
    task_id
}

fn backup_ref(task_id: Uuid) -> String {
    format!("refs/slashit/restack-backup/{task_id}")
}

/// Where `refname` points, read exactly, or `None`.
fn ref_at(dir: &Path, refname: &str) -> Option<String> {
    git(
        dir,
        &["for-each-ref", "--format=%(refname) %(objectname)", refname],
    )
    .lines()
    .find_map(|line| {
        let (name, oid) = line.split_once(' ')?;
        (name == refname).then(|| oid.to_string())
    })
}

fn local_tip(landed: &Landed) -> String {
    ref_at(&landed.repo.checkout, "refs/heads/task-branch").expect("task branch")
}

fn remote_main(landed: &Landed) -> String {
    git(
        &landed.repo.checkout,
        &["ls-remote", "origin", "refs/heads/main"],
    )
    .split_whitespace()
    .next()
    .unwrap()
    .to_string()
}

/// Whether the worktree is in the middle of a rebase or a merge.
fn mid_operation(worktree: &Path) -> bool {
    ["rebase-merge", "rebase-apply", "MERGE_HEAD"]
        .iter()
        .any(|name| {
            let path = git(worktree, &["rev-parse", "--git-path", name]);
            worktree.join(path).exists()
        })
}

fn subjects(dir: &Path, range: &str) -> Vec<String> {
    git(dir, &["log", "--reverse", "--format=%s", range])
        .lines()
        .map(str::to_string)
        .collect()
}

/// Everything a refusal must have left alone: the task's branch
/// and worktree exactly as they were, no backup ref, nothing on
/// the remote, no pull request, and the task's record untouched.
async fn assert_untouched(
    name: &str,
    state: &crate::AppState,
    landed: &Landed,
    task_id: Uuid,
    mock: &MockGh,
) {
    assert_eq!(
        local_tip(landed),
        landed.child_tip,
        "{name}: the branch must not move"
    );
    assert_eq!(
        git(&landed.worktree, &["symbolic-ref", "HEAD"]),
        "refs/heads/task-branch",
        "{name}: the worktree must be back on its branch"
    );
    assert!(
        !mid_operation(&landed.worktree),
        "{name}: no rebase may be left behind"
    );
    assert_eq!(
        ref_at(&landed.repo.checkout, &backup_ref(task_id)),
        None,
        "{name}"
    );
    assert_eq!(
        landed.repo.remote_has_branch("task-branch"),
        None,
        "{name}: nothing may be pushed"
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        None,
        "{name}: {}",
        mock.read_log()
    );
    let tasks = state.task.tasks.read().await;
    let task = &tasks[&task_id];
    assert_eq!(
        task.base_commit.as_deref(),
        Some(landed.base_commit.as_str()),
        "{name}"
    );
    assert_eq!(task.branch_origin, stacked_on_parent(), "{name}");
    assert!(task.pr_url.is_none(), "{name}");
}

/// Squash and rebase merges give the parent's work new commits on
/// `main`, so the task's branch still carries the parent's old
/// ones and a pull request from it would list them all. Before
/// the first push the branch is replayed from its recorded fork
/// point onto `main` as `origin` has it now: the pull request
/// then holds exactly the task's commits and files, the push is
/// the branch's creation, and the task records the new base and
/// that the branch now starts from the default base. Whether the
/// parent's branch was kept or deleted after merging, and whether
/// the parent had more commits after the task forked, make no
/// difference.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpublished_task_is_restacked_onto_the_default_branch_its_parent_landed_on() {
    let _guard = PATH_LOCK.lock().await;
    let cases = [
        ("squash, parent kept", Spec::new(Landing::Squash)),
        (
            "squash, parent deleted",
            Spec {
                delete_parent: true,
                ..Spec::new(Landing::Squash)
            },
        ),
        ("rebase, parent kept", Spec::new(Landing::Rebase)),
        (
            "rebase, parent deleted",
            Spec {
                delete_parent: true,
                ..Spec::new(Landing::Rebase)
            },
        ),
        (
            "squash, parent committed after the fork",
            Spec {
                parent_commit_after_fork: true,
                ..Spec::new(Landing::Squash)
            },
        ),
    ];
    for (name, spec) in cases {
        let landed = land(spec);
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let parent_task_id = seed_task(
            &state,
            landed.repo.checkout.to_str().unwrap(),
            Some("task-parent"),
            TaskStatus::Done,
        )
        .await;
        let repository_id = {
            let tasks = state.task.tasks.read().await;
            state.project.projects.read().await[&tasks[&task_id].project_id]
                .repository_id
                .unwrap()
        };
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.dependencies = vec![parent_task_id];
            task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
                format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
                policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
                task_id,
                repository_id,
                branch: "task-branch".to_string(),
                admitted_commit: landed.base_commit.clone(),
                dependencies: vec![crate::domain::task::DependencyAdmission {
                    task_id: parent_task_id,
                    requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                        landed.base_commit.clone(),
                    ]),
                }],
            });
        }
        assert_eq!(landed.repo.remote_has_branch("task-branch"), None, "{name}");

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{name}");
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
            "{name}: {}",
            mock.read_log()
        );
        let onto = remote_main(&landed);
        let tip = local_tip(&landed);
        assert_ne!(
            tip, landed.child_tip,
            "{name}: the branch must have been restacked"
        );
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(tip.as_str()),
            "{name}: the restacked branch is what was pushed"
        );
        let co = &landed.repo.checkout;
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"],
            "{name}"
        );
        assert_eq!(
            git(
                co,
                &["diff", "--name-only", "origin/main...origin/task-branch"]
            ),
            "b.txt",
            "{name}"
        );
        assert_eq!(git(co, &["rev-parse", "task-branch^^"]), onto, "{name}");
        assert_eq!(
            git(&landed.worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/task-branch",
            "{name}"
        );
        assert_eq!(
            git(&landed.worktree, &["status", "--porcelain"]),
            "",
            "{name}"
        );
        assert!(!mid_operation(&landed.worktree), "{name}");
        assert_eq!(
            ref_at(co, &backup_ref(task_id)),
            None,
            "{name}: the backup is retired"
        );
        let tasks = state.task.tasks.read().await;
        let task = &tasks[&task_id];
        assert_eq!(task.base_commit.as_deref(), Some(onto.as_str()), "{name}");
        assert_eq!(
            task.branch_origin,
            Some(crate::domain::BranchOrigin::DefaultBase {
                branch: Some("main".to_string())
            }),
            "{name}"
        );
        assert_eq!(
            task.checkout_admission
                .as_ref()
                .map(|a| a.admitted_commit.as_str()),
            Some(onto.as_str()),
            "{name}: admission follows the restacked checkout"
        );
        assert_eq!(
            task.checkout_admission
                .as_ref()
                .map(|a| &a.dependencies[0].requirement),
            Some(&crate::domain::task::DependencyRequirement::Commits(vec![
                landed.merge_commit.clone()
            ])),
            "{name}: parent requirement follows the verified merged parent"
        );
        assert_eq!(task.pr_url.as_deref(), Some(CHILD_PR_URL), "{name}");
    }
}

/// A stacked task whose parent landed, approved at its current tip and
/// not yet delivered, with the mock `gh` that answers for it.
async fn approved_restackable_task(
) -> (Landed, MockGh, crate::AppState, tempfile::TempDir, Uuid) {
    let landed = land(Spec::new(Landing::Squash));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let parent_task_id = seed_task(
        &state,
        landed.repo.checkout.to_str().unwrap(),
        Some("task-parent"),
        TaskStatus::Done,
    )
    .await;
    let repository_id = {
        let tasks = state.task.tasks.read().await;
        state.project.projects.read().await[&tasks[&task_id].project_id]
            .repository_id
            .unwrap()
    };
    let approved = landed.child_tip.clone();
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.dependencies = vec![parent_task_id];
        task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
            format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
            policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
            task_id,
            repository_id,
            branch: "task-branch".to_string(),
            admitted_commit: landed.base_commit.clone(),
            dependencies: vec![crate::domain::task::DependencyAdmission {
                task_id: parent_task_id,
                requirement: crate::domain::task::DependencyRequirement::Commits(vec![landed
                    .base_commit
                    .clone()]),
            }],
        });
        task.status = TaskStatus::HumanReview;
        task.human_review
            .approve(Some(approved), chrono::Utc::now());
    }
    (landed, mock, state, tmp, task_id)
}

fn creates(mock: &MockGh) -> usize {
    mock.read_log().matches("\npr\ncreate\n").count()
}

/// An approved delivery that restacks replays the approved commits onto the
/// default branch, which gives the branch a different tip. The approval of
/// the old tip stays in the history but does not cover the new one: nothing
/// is pushed and no pull request is opened until a person approves the
/// restacked commit, and then exactly one pull request is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_restack_retires_the_approval_and_a_fresh_one_publishes_the_new_tip() {
    let _guard = PATH_LOCK.lock().await;
    let (landed, mock, state, _tmp, task_id) = approved_restackable_task().await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("the old approval does not cover the restacked commit");

    let tip = local_tip(&landed);
    assert_ne!(tip, landed.child_tip, "the branch was restacked");
    assert!(error.contains("restacked") && error.contains(&tip), "{error}");
    assert_eq!(creates(&mock), 0, "{}", mock.read_log());
    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
    {
        let tasks = state.task.tasks.read().await;
        let task = &tasks[&task_id];
        assert_eq!(task.status, TaskStatus::HumanReview);
        assert!(!task.human_review.is_approved(), "the new candidate is undecided");
        assert_eq!(task.human_review.entries.len(), 1, "the old approval is history");
        assert_eq!(
            task.human_review.entries[0].approved_tip.as_deref(),
            Some(landed.child_tip.as_str())
        );
    }

    // The old approval cannot be used again, and nothing was published.
    let again = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("still undecided");
    assert_eq!(creates(&mock), 0, "{again}");

    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .human_review
        .approve(Some(tip.clone()), chrono::Utc::now());
    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    assert_eq!(creates(&mock), 1, "{}", mock.read_log());
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(tip.as_str())
    );
    let task = state.task.tasks.read().await[&task_id].clone();
    assert_eq!(task.pr_url.as_deref(), Some(CHILD_PR_URL));
    assert_eq!(task.pr_create_unconfirmed, None);
    assert_eq!(task.human_review.entries.len(), 2);
}

/// With a merge commit the parent's own commits are on `main`
/// unchanged, so the task's branch already differs from `main` by
/// exactly its own commits. Nothing is rewritten and nothing about
/// the task's recorded provenance changes; the pull request is
/// opened against `main` with the branch as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_parent_landed_with_a_merge_commit_is_opened_without_a_rewrite() {
    let _guard = PATH_LOCK.lock().await;
    for delete_parent in [false, true] {
        let landed = land(Spec {
            delete_parent,
            ..Spec::new(Landing::Merge)
        });
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let parent_task_id = seed_task(
            &state,
            landed.repo.checkout.to_str().unwrap(),
            Some("task-parent"),
            TaskStatus::Done,
        )
        .await;
        let repository_id = {
            let tasks = state.task.tasks.read().await;
            state.project.projects.read().await[&tasks[&task_id].project_id]
                .repository_id
                .unwrap()
        };
        let admission = crate::domain::task::CheckoutAdmission {
            format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
            policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
            task_id,
            repository_id,
            branch: "task-branch".into(),
            admitted_commit: landed.child_tip.clone(),
            dependencies: vec![crate::domain::task::DependencyAdmission {
                task_id: parent_task_id,
                requirement: crate::domain::task::DependencyRequirement::Commits(vec![landed
                    .base_commit
                    .clone()]),
            }],
        };
        {
            let mut tasks = state.task.tasks.write().await;
            let task = tasks.get_mut(&task_id).unwrap();
            task.dependencies = vec![parent_task_id];
            task.checkout_admission = Some(admission.clone());
        }

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{delete_parent}");
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
        );
        assert_eq!(local_tip(&landed), landed.child_tip, "no rewrite");
        assert_eq!(
            landed.repo.remote_has_branch("task-branch").as_deref(),
            Some(landed.child_tip.as_str())
        );
        let co = &landed.repo.checkout;
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"]
        );
        assert_eq!(
            git(
                co,
                &["diff", "--name-only", "origin/main...origin/task-branch"]
            ),
            "b.txt"
        );
        assert_eq!(ref_at(co, &backup_ref(task_id)), None);
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
        assert_eq!(
            tasks[&task_id].checkout_admission.as_ref(),
            Some(&admission),
            "the required commit already on landed main keeps its admission intact"
        );
    }
}

/// Replaying from the recorded fork point is not the same as a
/// plain `git rebase main`. When a later parent commit rewrites an
/// earlier one's lines and the parent was squashed, the plain
/// rebase tries to replay the parent's commits too and conflicts
/// on the first of them; the restack replays only the task's.
#[tokio::test(flavor = "multi_thread")]
async fn the_restack_succeeds_where_a_plain_rebase_onto_main_would_conflict() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));

    let scratch = landed.repo._tmp.path().join("scratch");
    git(
        landed.repo._tmp.path(),
        &[
            "clone",
            "-q",
            landed.repo.checkout.to_str().unwrap(),
            scratch.to_str().unwrap(),
        ],
    );
    git(
        &scratch,
        &["checkout", "-q", "-b", "child", &landed.child_tip],
    );
    git(
        &scratch,
        &[
            "fetch",
            "-q",
            landed.repo.remote.to_str().unwrap(),
            "main:landed-main",
        ],
    );
    let (plain_ok, plain_out) = git_status(&scratch, &["rebase", "landed-main"]);
    assert!(!plain_ok, "a plain rebase must conflict here: {plain_out}");
    assert!(plain_out.contains("a.txt"), "{plain_out}");

    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    let co = &landed.repo.checkout;
    git(co, &["fetch", "-q", "origin"]);
    assert_eq!(
        subjects(co, "origin/main..origin/task-branch"),
        ["B1", "B2"]
    );
    assert_eq!(git(co, &["show", "origin/task-branch:a.txt"]), "v2");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_required_non_parent_commit_missing_from_landed_base_refuses_without_mutation() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let parent_task_id = seed_task(
        &state,
        landed.repo.checkout.to_str().unwrap(),
        Some("task-parent"),
        TaskStatus::Done,
    )
    .await;
    let other_dependency_id = seed_task(
        &state,
        landed.repo.checkout.to_str().unwrap(),
        Some("another-dependency-branch"),
        TaskStatus::Done,
    )
    .await;
    let repository_id = {
        let tasks = state.task.tasks.read().await;
        state.project.projects.read().await[&tasks[&task_id].project_id]
            .repository_id
            .unwrap()
    };
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.dependencies = vec![parent_task_id, other_dependency_id];
        task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
            format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
            policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
            task_id,
            repository_id,
            branch: "task-branch".into(),
            admitted_commit: landed.child_tip.clone(),
            dependencies: vec![
                crate::domain::task::DependencyAdmission {
                    task_id: parent_task_id,
                    requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                        landed.base_commit.clone(),
                    ]),
                },
                crate::domain::task::DependencyAdmission {
                    task_id: other_dependency_id,
                    requirement: crate::domain::task::DependencyRequirement::Commits(vec![
                        landed.pr_commits[0].clone(),
                    ]),
                },
            ],
        });
    }
    let record_before = serde_json::to_value(&state.task.tasks.read().await[&task_id]).unwrap();
    let refs_before = git(
        &landed.repo.checkout,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
    .lines()
    .filter(|line| !line.starts_with("refs/remotes/"))
    .collect::<Vec<_>>()
    .join("\n");

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("unlanded required work refuses restack");

    assert!(
        error.contains("admitted dependency work is not present on the landed base"),
        "{error}"
    );
    assert_untouched("missing required commit", &state, &landed, task_id, &mock).await;
    let refs_after = git(
        &landed.repo.checkout,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
    .lines()
    .filter(|line| !line.starts_with("refs/remotes/"))
    .collect::<Vec<_>>()
    .join("\n");
    assert_eq!(refs_after, refs_before, "all local refs stay unchanged");
    assert_eq!(
        serde_json::to_value(&state.task.tasks.read().await[&task_id]).unwrap(),
        record_before,
        "the complete Task record is unchanged"
    );
    assert!(landed.worktree.is_dir(), "the checkout is preserved");
    assert_eq!(
        git(&landed.worktree, &["rev-parse", "HEAD"]),
        landed.child_tip
    );
}

/// When the parent was amended after the task forked from it, the
/// commit the task was built on is not among what landed. Replaying
/// onto `main` would silently drop what the task inherited, and
/// opening the branch as it is would list the old parent commits,
/// so pull request creation is refused before anything changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_built_on_a_parent_commit_that_did_not_land_is_refused() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec {
        amend_parent_after_fork: true,
        ..Spec::new(Landing::Squash)
    });
    assert!(!landed.pr_commits.contains(&landed.base_commit));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("refused");

    assert!(
        error.contains("not among the commits of pull request #7"),
        "{error}"
    );
    assert!(error.contains(&landed.base_commit), "{error}");
    assert_untouched("amended parent", &state, &landed, task_id, &mock).await;
}

/// A worktree with uncommitted changes is never rebased, and the
/// refusal comes before the backup ref is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_worktree_with_uncommitted_changes_is_refused_before_anything_changes() {
    let _guard = PATH_LOCK.lock().await;
    for (name, file, content) in [
        ("tracked change", "b.txt", "not committed\n"),
        ("untracked file", "notes.txt", "scratch\n"),
    ] {
        let landed = land(Spec::new(Landing::Squash));
        std::fs::write(landed.worktree.join(file), content).unwrap();
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err(name);

        assert!(error.contains("uncommitted changes"), "{name}: {error}");
        assert!(error.contains(file), "{name}: {error}");
        assert_untouched(name, &state, &landed, task_id, &mock).await;
        assert_eq!(
            std::fs::read_to_string(landed.worktree.join(file)).unwrap(),
            content,
            "{name}"
        );
    }
}

/// A task commit that conflicts with `main` stops the rebase. It
/// is aborted, the branch and the worktree are back exactly where
/// they were, the backup is retired once that is verified, and
/// the refusal names the conflicting file. Nothing is pushed and
/// no pull request is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_restack_that_conflicts_is_aborted_and_refused() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec {
        main_edits_child_file: true,
        ..Spec::new(Landing::Squash)
    });
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("conflict");

    assert!(error.contains("b.txt"), "{error}");
    assert!(error.contains("Nothing was pushed"), "{error}");
    assert_untouched("conflict", &state, &landed, task_id, &mock).await;
}

/// A branch whose recorded fork point is no longer among its
/// ancestors was already moved off it, by an earlier restack or by
/// hand. It is not replayed a second time: the pull request is
/// opened from the branch as it is, as it was before restacking
/// existed, and the task's record is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_already_moved_off_its_fork_point_is_not_restacked_again() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    git(&landed.worktree, &["fetch", "-q", "origin", "main"]);
    git(
        &landed.worktree,
        &[
            "rebase",
            "-q",
            "--onto",
            "FETCH_HEAD",
            &landed.base_commit,
            "task-branch",
        ],
    );
    let moved = local_tip(&landed);
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
    assert_eq!(local_tip(&landed), moved, "not replayed again");
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(moved.as_str())
    );
    assert!(
        !mock.read_log().contains("\npr\nview\n7\n"),
        "{}",
        mock.read_log()
    );
    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks[&task_id].base_commit.as_deref(),
        Some(landed.base_commit.as_str())
    );
    assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
}

/// A task branch that is already on `origin`, or already has a
/// pull request, is published and is never rewritten; no push
/// here is ever forced. On `origin` with no pull request yet (an
/// earlier push went through and `gh pr create` did not), it is
/// opened as it is only when no restack is needed, as after a
/// merge-commit landing. When one would be needed, opening it
/// would list the parent's commits again, so pull request
/// creation is refused and the remote branch keeps its commit.
/// A branch with a pull request already has it linked, as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_published_task_branch_is_never_rewritten() {
    let _guard = PATH_LOCK.lock().await;

    // Pushed at B2, then committed on locally: the lease the
    // refusal suggests must name what origin has, not the local
    // tip, or it would be stale and the push would be refused.
    let landed = land(Spec::new(Landing::Squash));
    git(
        &landed.repo.checkout,
        &["push", "-q", "origin", "task-branch"],
    );
    commit_file(&landed.worktree, "b.txt", "b3\n", "B3");
    let local = local_tip(&landed);
    assert_ne!(local, landed.child_tip);
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("pushed, needs restack");

    assert!(error.contains("already on origin"), "{error}");
    assert!(error.contains("Restack onto merged parent"), "{error}");
    assert!(!error.contains(&local), "{error}");
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        None,
        "{}",
        mock.read_log()
    );
    assert_eq!(local_tip(&landed), local);
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(landed.child_tip.as_str())
    );
    assert_eq!(ref_at(&landed.repo.checkout, &backup_ref(task_id)), None);
    {
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(landed.base_commit.as_str())
        );
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
        assert!(tasks[&task_id].pr_url.is_none());
    }
    drop(mock);
    drop(state);

    let landed = land(Spec::new(Landing::Merge));
    git(
        &landed.repo.checkout,
        &["push", "-q", "origin", "task-branch"],
    );
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "main".into()
        ]),
    );
    assert_eq!(local_tip(&landed), landed.child_tip);
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(landed.child_tip.as_str())
    );
    drop(mock);
    drop(state);

    let landed = land(Spec::new(Landing::Squash));
    let existing = "https://github.com/testorg/testrepo/pull/20";
    let mut answers = merged_parent_answers(&landed);
    answers.push((
        "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository".to_string(),
        format!(r#"printf '%s' '[{{"url":"{existing}","headRefName":"task-branch","isCrossRepository":false}}]'"#),
    ));
    let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(existing));
    assert_eq!(local_tip(&landed), landed.child_tip);
    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
    assert_eq!(pr_create_tail(&mock.read_log()), None);
}

/// A branch another task is stacked on, or another local branch
/// contains, is not restacked: that dependent would be left on
/// the old commits, its pull request would list them, and once
/// this branch landed the dependent's own fork point would be
/// missing from it, so it could never be restacked. Refused
/// before anything changes, naming the dependent. A task in a
/// project of another repository whose recorded stack parent
/// happens to have the same name is not a dependent.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_another_branch_builds_on_is_not_restacked() {
    let _guard = PATH_LOCK.lock().await;
    for dependent_task in [true, false] {
        let name = if dependent_task {
            "dependent task"
        } else {
            "local branch"
        };
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        if dependent_task {
            let project_id = state.task.tasks.read().await[&task_id].project_id;
            let mut grandchild =
                create_test_task_full("grandchild work", project_id, TaskStatus::InProgress, 1);
            grandchild.branch_name = Some("task-grandchild".to_string());
            grandchild.branch_origin = Some(crate::domain::BranchOrigin::Stacked {
                parent_branch: "task-branch".to_string(),
            });
            state
                .task
                .tasks
                .write()
                .await
                .insert(grandchild.id, grandchild);
        } else {
            git(
                &landed.repo.checkout,
                &["branch", "experiment", "task-branch"],
            );
        }

        let error = create_pr_inner(&state, &task_id.to_string())
            .await
            .expect_err(name);

        if dependent_task {
            assert!(error.contains("grandchild work"), "{name}: {error}");
            assert!(error.contains("task-grandchild"), "{name}: {error}");
        } else {
            assert!(error.contains("experiment"), "{name}: {error}");
        }
        assert!(error.contains("strand"), "{name}: {error}");
        assert_untouched(name, &state, &landed, task_id, &mock).await;
    }

    let landed = land(Spec::new(Landing::Squash));
    let elsewhere = RepoFixture::new();
    let _mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let other = seed_task(
        &state,
        elsewhere.checkout.to_str().unwrap(),
        Some("task-grandchild"),
        TaskStatus::InProgress,
    )
    .await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&other)
        .unwrap()
        .branch_origin = Some(crate::domain::BranchOrigin::Stacked {
        parent_branch: "task-branch".to_string(),
    });

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(
        result.as_deref(),
        Ok(CHILD_PR_URL),
        "another repository's task"
    );
    assert_ne!(local_tip(&landed), landed.child_tip, "restacked");
}

/// `gh pr view --json commits` lists only a pull request's first
/// 100 commits. A fork point further in is still found, because
/// the commits are listed through the REST API, every page read.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_point_past_the_first_hundred_parent_commits_is_found() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec {
        parent_commits_before_a1: 105,
        ..Spec::new(Landing::Squash)
    });
    assert_eq!(landed.pr_commits.last(), Some(&landed.base_commit));
    assert!(landed.pr_commits.len() > 100);
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    let co = &landed.repo.checkout;
    git(co, &["fetch", "-q", "origin"]);
    assert_eq!(
        subjects(co, "origin/main..origin/task-branch"),
        ["B1", "B2"]
    );
}

/// GitHub lists at most 250 commits of a pull request. When the
/// listing is that long and the fork point is not in it, it may
/// simply be past the end, so the refusal says the pull request
/// is too long to prove it, not that the parent was rewritten.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_pull_request_too_long_to_list_is_refused_as_unprovable() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let listed: Vec<String> = (0..250).map(|n| format!("{n:040x}")).collect();
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers_listing(&landed, &listed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("unprovable");

    assert!(error.contains("250"), "{error}");
    assert!(!error.contains("was rewritten"), "{error}");
    assert_untouched("too long", &state, &landed, task_id, &mock).await;
}

/// A task that forked from its parent before the parent had any
/// commits of its own started from `main`'s commit, which is not
/// among the parent's pull request commits and never needed to
/// be. Nothing needs rewriting: the pull request is opened, not
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_forked_before_its_parent_had_commits_is_opened_without_a_rewrite() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec {
        child_forks_before_parent_commits: true,
        ..Spec::new(Landing::Squash)
    });
    assert!(!landed.pr_commits.contains(&landed.base_commit));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "main".into()
        ]),
    );
    assert_eq!(local_tip(&landed), landed.child_tip, "no rewrite");
    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks[&task_id].base_commit.as_deref(),
        Some(landed.base_commit.as_str())
    );
    assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
}

/// A task commit that `main` already made becomes empty when
/// replayed, and git drops it. The replayed branch then no longer
/// holds each of the task's commits, fails verification, and is
/// put back exactly where it was; pull request creation is
/// refused with nothing pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_that_loses_a_task_commit_is_rolled_back_and_refused() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec {
        main_has_first_child_change: true,
        ..Spec::new(Landing::Squash)
    });
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("unverified");

    assert!(error.contains("did not verify"), "{error}");
    assert!(error.contains("is back at"), "{error}");
    assert_untouched("empty replay", &state, &landed, task_id, &mock).await;
}

/// The task's record is compared before the restack is written
/// onto it. When the branch, fork point or parent it records
/// changed while the rebase ran, the restack is not recorded over
/// it: the branch is rolled back and pull request creation is
/// refused. A `post-rewrite` hook holds the rebase open while the
/// record is changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_restack_whose_task_changed_meanwhile_is_rolled_back() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let hooks = landed.repo._tmp.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let entered = landed.repo._tmp.path().join("hook-entered");
    let release = landed.repo._tmp.path().join("hook-release");
    write_executable(
        &hooks.join("post-rewrite"),
        &format!(
            "#!/bin/sh\ncat >/dev/null\ntouch {entered:?}\nwhile [ ! -e {release:?} ]; do sleep 0.05; done\n"
        ),
    );
    git(
        &landed.repo.checkout,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let repository_id = {
        let tasks = state.task.tasks.read().await;
        state.project.projects.read().await[&tasks[&task_id].project_id]
            .repository_id
            .unwrap()
    };
    {
        let mut tasks = state.task.tasks.write().await;
        let task = tasks.get_mut(&task_id).unwrap();
        task.dependencies.clear();
        task.checkout_admission = Some(crate::domain::task::CheckoutAdmission {
            format_version: crate::domain::task::CheckoutAdmission::FORMAT_VERSION,
            policy_version: crate::domain::task::CheckoutAdmission::POLICY_VERSION,
            task_id,
            repository_id,
            branch: "task-branch".to_string(),
            admitted_commit: landed.base_commit.clone(),
            dependencies: Vec::new(),
        });
    }
    let state = std::sync::Arc::new(state);

    let running = tokio::spawn({
        let state = state.clone();
        let task_id = task_id.to_string();
        async move { create_pr_inner(&state, &task_id).await }
    });
    for _ in 0..600 {
        if entered.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        entered.exists(),
        "the rebase never reached its post-rewrite hook"
    );
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .checkout_admission = None;
    std::fs::write(&release, "").unwrap();
    let error = running.await.unwrap().expect_err("changed meanwhile");

    assert!(
        error.contains("changed while the branch was being restacked"),
        "{error}"
    );
    assert!(error.contains("is back at"), "{error}");
    assert_eq!(local_tip(&landed), landed.child_tip);
    assert!(!mid_operation(&landed.worktree));
    assert_eq!(ref_at(&landed.repo.checkout, &backup_ref(task_id)), None);
    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
    assert_eq!(pr_create_tail(&mock.read_log()), None);
    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks[&task_id].base_commit.as_deref(),
        Some(landed.base_commit.as_str())
    );
}

/// A commit made from the task's terminal while the restack runs
/// is the user's, and a rollback never takes it off the branch.
/// The `post-rewrite` hook holds the rebase open after it moved
/// the branch, the test commits on the branch in the worktree as
/// a terminal would, and the rebased branch then fails to verify.
/// The branch is left at the user's commit, the backup keeps the
/// old tip, and pull request creation is refused naming both,
/// with nothing pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_commit_during_a_restack_is_never_rolled_back() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let hooks = landed.repo._tmp.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let entered = landed.repo._tmp.path().join("hook-entered");
    let release = landed.repo._tmp.path().join("hook-release");
    write_executable(
        &hooks.join("post-rewrite"),
        &format!(
            "#!/bin/sh\ncat >/dev/null\ntouch {entered:?}\nwhile [ ! -e {release:?} ]; do sleep 0.05; done\n"
        ),
    );
    git(
        &landed.repo.checkout,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    /// Releases the hook when dropped, so a failing assertion
    /// cannot leave it looping.
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }
    let release = Release(release);
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let state = std::sync::Arc::new(state);

    let running = tokio::spawn({
        let state = state.clone();
        let task_id = task_id.to_string();
        async move { create_pr_inner(&state, &task_id).await }
    });
    for _ in 0..600 {
        if entered.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        entered.exists(),
        "the rebase never reached its post-rewrite hook"
    );
    commit_file(&landed.worktree, "u.txt", "u\n", "U");
    let user = git(&landed.worktree, &["rev-parse", "HEAD"]);
    drop(release);
    let error = running.await.unwrap().expect_err("moved meanwhile");

    assert!(error.contains("did not write the branch"), "{error}");
    assert!(error.contains(&user), "{error}");
    assert!(error.contains(&backup_ref(task_id)), "{error}");
    assert_eq!(
        local_tip(&landed),
        user,
        "the user's commit stays the branch's tip"
    );
    assert_eq!(
        ref_at(&landed.repo.checkout, &backup_ref(task_id)).as_deref(),
        Some(landed.child_tip.as_str()),
        "the backup keeps the old tip"
    );
    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
    assert_eq!(pr_create_tail(&mock.read_log()), None);
    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks[&task_id].base_commit.as_deref(),
        Some(landed.base_commit.as_str())
    );
    assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
}

/// Deleting the backup ref after the restack is recorded can fail.
/// That does not hold up the pull request, which is pushed and
/// opened from the restacked branch against `main`, and the task
/// records the default base. The backup is left holding exactly
/// the old tip, and nothing uses it again: creating the pull
/// request again goes nowhere near restacking or recovery, and
/// leaves the backup as it is. A `post-rewrite` hook locks the
/// backup ref so that deleting it fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_cannot_be_deleted_after_recording_does_not_hold_up_the_pull_request() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    // `pr list` answers from a file: empty until the pull request exists, as
    // GitHub's own listing is, so the retry sees the pull request it linked.
    let listed = landed.repo._tmp.path().join("pr-listed");
    std::fs::write(&listed, "[]").unwrap();
    let mut answers = merged_parent_answers(&landed);
    answers.push((
        "pr list --head task-branch --state all --limit 30 --json url,headRefName,isCrossRepository"
            .to_string(),
        format!("cat {}", listed.display()),
    ));
    let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let backup = backup_ref(task_id);
    let common = git(
        &landed.repo.checkout,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let lock = PathBuf::from(&common).join(format!("{backup}.lock"));
    let hooks = landed.repo._tmp.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    write_executable(
        &hooks.join("post-rewrite"),
        &format!("#!/bin/sh\ncat >/dev/null\ntouch {lock:?}\n"),
    );
    git(
        &landed.repo.checkout,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    assert!(lock.exists(), "the hook locked the backup ref");
    let tip = local_tip(&landed);
    assert_ne!(tip, landed.child_tip, "restacked");
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(tip.as_str())
    );
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "main".into()
        ]),
    );
    {
        let tasks = state.task.tasks.read().await;
        assert_eq!(
            tasks[&task_id].branch_origin,
            Some(crate::domain::BranchOrigin::DefaultBase {
                branch: Some("main".to_string())
            })
        );
        assert_eq!(
            tasks[&task_id].base_commit.as_deref(),
            Some(remote_main(&landed).as_str())
        );
    }
    assert_eq!(
        ref_at(&landed.repo.checkout, &backup).as_deref(),
        Some(landed.child_tip.as_str()),
        "the backup holds exactly the old tip"
    );

    git(
        &landed.repo.checkout,
        &["config", "--unset", "core.hooksPath"],
    );
    std::fs::remove_file(&lock).unwrap();
    std::fs::write(
        &listed,
        format!(r#"[{{"url":"{CHILD_PR_URL}","headRefName":"task-branch","isCrossRepository":false}}]"#),
    )
    .unwrap();
    let again = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(again.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    assert_eq!(local_tip(&landed), tip, "not restacked again");
    assert_eq!(
        ref_at(&landed.repo.checkout, &backup).as_deref(),
        Some(landed.child_tip.as_str()),
        "the retry leaves the backup alone"
    );
}

/// A task with no recorded fork point, or one that is not a full
/// object ID, cannot be proven to carry only the parent's landed
/// work below its own. It gets exactly what it got before
/// restacking existed: the pull request against where the parent
/// landed, the branch as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_without_a_recorded_fork_point_keeps_the_earlier_behavior() {
    let _guard = PATH_LOCK.lock().await;
    for base_commit in [None, Some("abc1234")] {
        let landed = land(Spec::new(Landing::Squash));
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, base_commit).await;

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{base_commit:?}");
        assert_eq!(
            pr_create_tail(&mock.read_log()),
            Some(vec![
                "--head".into(),
                "task-branch".into(),
                "--base".into(),
                "main".into()
            ]),
        );
        assert_eq!(local_tip(&landed), landed.child_tip, "{base_commit:?}");
        assert!(
            !mock.read_log().contains("\npr\nview\n7\n"),
            "{base_commit:?}"
        );
        let tasks = state.task.tasks.read().await;
        assert_eq!(tasks[&task_id].base_commit.as_deref(), base_commit);
        assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
    }
}

/// While the parent's pull request is open the task's pull request
/// belongs on the parent's branch, and the task's branch is left
/// exactly as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_parent_is_still_open_is_not_restacked() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &[any_pr_list_of(
            "task-parent",
            r#"[{"number":7,"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
        )],
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL));
    assert_eq!(
        pr_create_tail(&mock.read_log()),
        Some(vec![
            "--head".into(),
            "task-branch".into(),
            "--base".into(),
            "task-parent".into()
        ]),
    );
    assert_eq!(local_tip(&landed), landed.child_tip);
    assert!(
        !mock.read_log().contains("\npr\nview\n7\n"),
        "{}",
        mock.read_log()
    );
    let tasks = state.task.tasks.read().await;
    assert_eq!(
        tasks[&task_id].base_commit.as_deref(),
        Some(landed.base_commit.as_str())
    );
    assert_eq!(tasks[&task_id].branch_origin, stacked_on_parent());
}

/// Leftovers of an earlier restack that did not finish. A rebase
/// of the task's branch still in progress in its worktree is
/// aborted only when it is provably SlashIt's: the backup ref
/// exists and the branch still points at it, which is what an
/// unfinished rebase leaves, since git moves the branch only at
/// the end, the rebase replays onto what `origin/main` holds, and
/// every move of the worktree's `HEAD` since it started carries
/// one restack's reflog marker. A rebase onto another commit, one
/// without the marker, or one with a terminal commit on top is
/// the user's, and so is a stop whose conflict was resolved or
/// beside which another file was edited or staged, or one conflict
/// of which was resolved and staged while another is left: undoing it would
/// discard that work. The restack then runs again from the start. A backup
/// that still equals the branch is reused. Anything else (a backup
/// the branch no longer equals, with or without a rebase in
/// progress, or a rebase SlashIt has no backup for) is refused
/// with the backup ref or the rebase named, and nothing is
/// aborted, deleted or pushed.
#[tokio::test(flavor = "multi_thread")]
async fn an_unfinished_earlier_restack_is_recovered_only_when_provably_its_own() {
    let _guard = PATH_LOCK.lock().await;
    #[derive(Debug, Clone, Copy)]
    enum Leftover {
        OwnRebaseInProgress,
        BackupAtTip,
        RebaseWithBackupElsewhere,
        BackupElsewhere,
        RebaseWithoutBackup,
        RebaseOntoAnotherCommit,
        RebaseWithForeignMoves,
        UnmarkedRebase,
        ResolvedStop,
        EditBesidesTheStop,
        StagedBesidesTheStop,
        PartlyResolvedStop,
    }
    for leftover in [
        Leftover::OwnRebaseInProgress,
        Leftover::BackupAtTip,
        Leftover::RebaseWithBackupElsewhere,
        Leftover::BackupElsewhere,
        Leftover::RebaseWithoutBackup,
        Leftover::RebaseOntoAnotherCommit,
        Leftover::RebaseWithForeignMoves,
        Leftover::UnmarkedRebase,
        Leftover::ResolvedStop,
        Leftover::EditBesidesTheStop,
        Leftover::StagedBesidesTheStop,
        Leftover::PartlyResolvedStop,
    ] {
        let landed = land(Spec {
            parent_touches_a_second_file: matches!(leftover, Leftover::PartlyResolvedStop),
            ..Spec::new(Landing::Squash)
        });
        let mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &merged_parent_answers(&landed),
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        let backup = backup_ref(task_id);
        let wt = &landed.worktree;
        let start_rebase = || {
            git(wt, &["fetch", "-q", "origin", "main"]);
            let (ok, out) = git_status(
                wt,
                &[
                    "rebase",
                    "-x",
                    "false",
                    "--onto",
                    "FETCH_HEAD",
                    &landed.base_commit,
                    "task-branch",
                ],
            );
            assert!(!ok, "the rebase must stop part way: {out}");
            assert!(mid_operation(wt));
        };
        // What SlashIt's own rebase leaves when it stops on a
        // conflict: every move of the worktree's `HEAD` marked
        // with its reflog action, onto `origin/main` as fetched
        // then. Replaying from `main`'s first commit makes A1's
        // a.txt collide with the squashed parent's. Onto any
        // other commit, `-x false` stops it after the first pick.
        let start_marked_rebase = |onto: &str| {
            git(wt, &["fetch", "-q", "origin", "main"]);
            let own_onto = onto == "refs/remotes/origin/main";
            let from = if own_onto {
                format!("{}~2", landed.base_commit)
            } else {
                landed.base_commit.clone()
            };
            let stop: &[&str] = if own_onto { &[] } else { &["-x", "false"] };
            let output = StdCommand::new("git")
                .args([
                    "-c",
                    "core.logAllRefUpdates=always",
                    "-c",
                    "rerere.enabled=false",
                    "rebase",
                ])
                .args(stop)
                .args(["--onto", onto, from.as_str(), "task-branch"])
                .current_dir(wt)
                .env(
                    "GIT_REFLOG_ACTION",
                    format!("slashit-restack/{}", Uuid::new_v4()),
                )
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git");
            assert!(!output.status.success(), "the rebase must stop part way");
            assert!(mid_operation(wt));
            if own_onto && !matches!(leftover, Leftover::PartlyResolvedStop) {
                assert_eq!(
                    git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                    "a.txt"
                );
            }
        };
        match leftover {
            Leftover::OwnRebaseInProgress => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
            }
            Leftover::RebaseOntoAnotherCommit => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main~1");
            }
            Leftover::RebaseWithForeignMoves => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
                commit_file(wt, "u.txt", "u\n", "U");
            }
            Leftover::UnmarkedRebase => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_rebase();
            }
            Leftover::ResolvedStop => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
                std::fs::write(wt.join("a.txt"), "resolved\n").unwrap();
                git(wt, &["add", "a.txt"]);
            }
            Leftover::EditBesidesTheStop => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
                std::fs::write(wt.join("m.txt"), "edited\n").unwrap();
            }
            Leftover::PartlyResolvedStop => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
                assert_eq!(
                    git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                    "a.txt\nc.txt"
                );
                std::fs::write(wt.join("a.txt"), "resolved\n").unwrap();
                git(wt, &["add", "a.txt"]);
                assert_eq!(
                    git(wt, &["diff", "--name-only", "--diff-filter=U"]),
                    "c.txt"
                );
            }
            Leftover::StagedBesidesTheStop => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
                start_marked_rebase("refs/remotes/origin/main");
                std::fs::write(wt.join("m.txt"), "edited\n").unwrap();
                std::fs::write(wt.join("n.txt"), "new\n").unwrap();
                git(wt, &["add", "m.txt", "n.txt"]);
            }
            Leftover::BackupAtTip => {
                git(wt, &["update-ref", &backup, &landed.child_tip, ""]);
            }
            Leftover::RebaseWithBackupElsewhere => {
                git(wt, &["update-ref", &backup, &landed.base_commit, ""]);
                start_rebase();
            }
            Leftover::BackupElsewhere => {
                git(wt, &["update-ref", &backup, &landed.base_commit, ""]);
            }
            Leftover::RebaseWithoutBackup => start_rebase(),
        }

        let result = create_pr_inner(&state, &task_id.to_string()).await;

        match leftover {
            Leftover::OwnRebaseInProgress | Leftover::BackupAtTip => {
                assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{leftover:?}");
                assert!(!mid_operation(wt), "{leftover:?}");
                let co = &landed.repo.checkout;
                git(co, &["fetch", "-q", "origin"]);
                assert_eq!(
                    subjects(co, "origin/main..origin/task-branch"),
                    ["B1", "B2"],
                    "{leftover:?}"
                );
                assert_eq!(ref_at(co, &backup), None, "{leftover:?}");
                let tasks = state.task.tasks.read().await;
                assert_eq!(
                    tasks[&task_id].branch_origin,
                    Some(crate::domain::BranchOrigin::DefaultBase {
                        branch: Some("main".to_string())
                    })
                );
            }
            Leftover::RebaseWithBackupElsewhere | Leftover::BackupElsewhere => {
                let error = result.expect_err("refused");
                assert!(error.contains(&backup), "{leftover:?}: {error}");
                assert_eq!(
                    ref_at(&landed.repo.checkout, &backup).as_deref(),
                    Some(landed.base_commit.as_str()),
                    "{leftover:?}: the backup is kept"
                );
                assert_eq!(local_tip(&landed), landed.child_tip, "{leftover:?}");
                assert_eq!(
                    mid_operation(wt),
                    matches!(leftover, Leftover::RebaseWithBackupElsewhere),
                    "{leftover:?}: a rebase that is not provably SlashIt's is not aborted"
                );
                assert_eq!(
                    landed.repo.remote_has_branch("task-branch"),
                    None,
                    "{leftover:?}"
                );
                assert_eq!(pr_create_tail(&mock.read_log()), None, "{leftover:?}");
            }
            Leftover::RebaseOntoAnotherCommit
            | Leftover::RebaseWithForeignMoves
            | Leftover::UnmarkedRebase
            | Leftover::ResolvedStop
            | Leftover::EditBesidesTheStop
            | Leftover::StagedBesidesTheStop
            | Leftover::PartlyResolvedStop => {
                let error = result.expect_err("refused");
                assert!(error.contains(&backup), "{leftover:?}: {error}");
                if matches!(
                    leftover,
                    Leftover::ResolvedStop
                        | Leftover::EditBesidesTheStop
                        | Leftover::StagedBesidesTheStop
                        | Leftover::PartlyResolvedStop
                ) {
                    assert!(
                        error.contains("changes SlashIt did not make"),
                        "{leftover:?}: {error}"
                    );
                }
                match leftover {
                    Leftover::PartlyResolvedStop => {
                        assert!(error.contains("a.txt staged with content"), "{error}");
                        assert_eq!(
                            std::fs::read_to_string(wt.join("a.txt")).unwrap(),
                            "resolved\n",
                            "the partial resolution is kept"
                        );
                    }
                    Leftover::ResolvedStop => assert_eq!(
                        std::fs::read_to_string(wt.join("a.txt")).unwrap(),
                        "resolved\n",
                        "the resolution is kept"
                    ),
                    Leftover::EditBesidesTheStop => assert_eq!(
                        std::fs::read_to_string(wt.join("m.txt")).unwrap(),
                        "edited\n",
                        "the edit is kept"
                    ),
                    Leftover::StagedBesidesTheStop => {
                        assert_eq!(
                            std::fs::read_to_string(wt.join("m.txt")).unwrap(),
                            "edited\n"
                        );
                        assert_eq!(std::fs::read_to_string(wt.join("n.txt")).unwrap(), "new\n");
                    }
                    _ => {}
                }
                assert!(
                    mid_operation(wt),
                    "{leftover:?}: a rebase that is not provably SlashIt's is not aborted"
                );
                assert_eq!(
                    ref_at(&landed.repo.checkout, &backup).as_deref(),
                    Some(landed.child_tip.as_str()),
                    "{leftover:?}: the backup is kept"
                );
                assert_eq!(local_tip(&landed), landed.child_tip, "{leftover:?}");
                assert_eq!(
                    landed.repo.remote_has_branch("task-branch"),
                    None,
                    "{leftover:?}"
                );
                assert_eq!(pr_create_tail(&mock.read_log()), None, "{leftover:?}");
            }
            Leftover::RebaseWithoutBackup => {
                let error = result.expect_err("refused");
                assert!(error.contains("in the middle of a rebase"), "{error}");
                assert!(
                    mid_operation(wt),
                    "a rebase SlashIt did not start is left alone"
                );
                assert_eq!(local_tip(&landed), landed.child_tip);
                assert_eq!(ref_at(&landed.repo.checkout, &backup), None);
                assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
                assert_eq!(pr_create_tail(&mock.read_log()), None);
            }
        }
    }
}

/// A task whose worktree is gone cannot be restacked there, and
/// SlashIt does not create one on its own. Opening the branch as
/// it is would list the parent's commits, so it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_that_needs_a_restack_but_has_no_worktree_is_refused() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&task_id)
        .unwrap()
        .worktree_path = None;

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("refused");

    assert!(error.contains("no worktree"), "{error}");
    assert_untouched("no worktree", &state, &landed, task_id, &mock).await;
}

/// A restack is recorded on the task in one durable write before
/// anything is pushed. When that write fails, the replayed branch
/// does not stay behind a task record that still names the old
/// fork point and parent: it is rolled back to its old tip, the
/// backup is retired once that is verified, and pull request
/// creation is refused with nothing pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_restack_the_task_cannot_record_is_rolled_back() {
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    std::fs::create_dir_all(state.storage.paths().config_dir()).unwrap();
    block_task_persistence(&state.storage);

    let error = create_pr_inner(&state, &task_id.to_string())
        .await
        .expect_err("refused");

    assert!(error.contains("could not record the restack"), "{error}");
    assert!(error.contains("is back at"), "{error}");
    assert_untouched("unrecorded restack", &state, &landed, task_id, &mock).await;
}

/// The `jj` on `PATH`, when there is one that runs: the version
/// `mise.toml` pins, on CI and under `mise exec`.
fn installed_jj() -> Option<PathBuf> {
    let runs = StdCommand::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    runs.then(|| PathBuf::from("jj"))
}

/// In a jj-colocated repository the restack is still a Git ref
/// update. The push path's `jj git export` must not undo it or
/// leave the bookmark conflicted: jj imports the moved branch, and
/// the restacked commits are what is pushed and what jj's
/// bookmark names afterwards. Skipped where no `jj` is installed.
#[tokio::test(flavor = "multi_thread")]
async fn a_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes() {
    let _guard = PATH_LOCK.lock().await;
    let Some(jj_bin) = installed_jj() else {
        eprintln!("skipped: no jj is installed");
        return;
    };
    let landed = land(Spec::new(Landing::Squash));
    let jj_at = |args: &[&str]| {
        let output = StdCommand::new(&jj_bin)
            .args(args)
            .current_dir(&landed.repo.checkout)
            .env("JJ_USER", "Test")
            .env("JJ_EMAIL", "test@example.com")
            .output()
            .expect("run jj");
        assert!(
            output.status.success(),
            "jj {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    jj_at(&["git", "init", "--colocate"]);
    assert_eq!(
        jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
        landed.child_tip
    );
    let mock = MockGh::setup_answering(
        CHILD_PR_URL,
        r#"{"state":"OPEN"}"#,
        &merged_parent_answers(&landed),
    );
    let (state, _tmp) = build_test_state().await;
    let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;

    let result = create_pr_inner(&state, &task_id.to_string()).await;

    assert_eq!(result.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());
    let tip = local_tip(&landed);
    assert_ne!(tip, landed.child_tip);
    assert_eq!(
        landed.repo.remote_has_branch("task-branch").as_deref(),
        Some(tip.as_str())
    );
    assert_eq!(
        jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
        tip,
        "jj's bookmark follows the restacked branch"
    );
    assert_eq!(
        local_tip(&landed),
        tip,
        "a jj command afterwards leaves the branch where it is"
    );
    let bookmarks = jj_at(&["bookmark", "list", "task-branch"]);
    assert!(!bookmarks.contains("conflict"), "{bookmarks}");
}

/// A stacked task whose branch is published and whose pull
/// request is open, after its parent landed. Only `gh` is faked,
/// and statefully: the child's pull request base, state and the
/// remote branch's tip at the moment of a retarget live in files.
mod published {
    use super::*;
    use crate::commands::pr::republish::{self, RepublishStatus, Stage};

    const CHILD_NUMBER: u64 = 21;

    struct Pub {
        landed: Landed,
        state: crate::AppState,
        _tmp: tempfile::TempDir,
        task_id: Uuid,
        mock: MockGh,
        base_file: PathBuf,
        seen_file: PathBuf,
    }

    /// Clears the test hooks however the test ends.
    struct Hooks;
    impl Drop for Hooks {
        fn drop(&mut self) {
            *republish::CRASH_AFTER.lock().unwrap() = None;
            *republish::BEFORE_PUSH.lock().unwrap() = None;
        }
    }

    fn crash_after(stage: Stage) -> Hooks {
        *republish::CRASH_AFTER.lock().unwrap() = Some(stage);
        Hooks
    }

    /// The task's branch pushed, a pull request open for it whose
    /// base is `pr_base`, the parent's pull request merged as
    /// `spec` says.
    async fn published(spec: Spec, pr_base: &str) -> Pub {
        let landed = land(spec);
        let co = landed.repo.checkout.clone();
        git(&co, &["push", "-q", "origin", "task-branch"]);
        let dir = landed.repo._tmp.path().to_path_buf();
        let base_file = dir.join("pr-base");
        let state_file = dir.join("pr-state");
        let seen_file = dir.join("seen-at-retarget");
        std::fs::write(&base_file, pr_base).unwrap();
        std::fs::write(&state_file, "OPEN").unwrap();
        let remote = landed.repo.remote.display();
        let mut answers = merged_parent_answers(&landed);
        answers.push((
            "pr list --head task-branch --state all '*'".to_string(),
            format!(
                r#"printf '[{{"number":{CHILD_NUMBER},"state":"%s","baseRefName":"%s","isCrossRepository":false}}]' "$(cat {state})" "$(cat {base})""#,
                state = state_file.display(),
                base = base_file.display()
            ),
        ));
        answers.push((
            format!("pr view {CHILD_NUMBER} --json state,baseRefName,headRefName"),
            format!(
                r#"printf '{{"state":"%s","baseRefName":"%s","headRefName":"task-branch"}}' "$(cat {state})" "$(cat {base})""#,
                state = state_file.display(),
                base = base_file.display()
            ),
        ));
        answers.push((
            format!("pr edit {CHILD_NUMBER} --base main"),
            format!(
                "printf main > {base}; git --git-dir {remote} rev-parse refs/heads/task-branch > {seen}",
                base = base_file.display(),
                seen = seen_file.display()
            ),
        ));
        let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
        let (state, tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&task_id)
            .unwrap()
            .pr_url = Some(CHILD_PR_URL.to_string());
        Pub {
            landed,
            state,
            _tmp: tmp,
            task_id,
            mock,
            base_file,
            seen_file,
        }
    }

    impl Pub {
        fn republish_backup(&self) -> Option<String> {
            ref_at(
                &self.landed.repo.checkout,
                &crate::worktree::restack::republish_backup_ref(self.task_id),
            )
        }
        fn remote_child(&self) -> Option<String> {
            self.landed.repo.remote_has_branch("task-branch")
        }
        fn pr_base(&self) -> String {
            std::fs::read_to_string(&self.base_file).unwrap()
        }
        fn retargeted(&self) -> bool {
            self.mock.read_log().contains("\npr\nedit\n")
        }
        async fn task(&self) -> Task {
            self.state.task.tasks.read().await[&self.task_id].clone()
        }
        async fn status(&self) -> Result<Option<RepublishStatus>, String> {
            republish::status(&self.state, self.task_id).await
        }
        async fn restack(&self) -> Result<republish::RepublishOutcome, String> {
            republish::restack(&self.state, self.task_id).await
        }
    }

    /// What a finished restack must leave: the remote branch is
    /// the restacked local one, holding only the task's own
    /// commits and files; the pull request targets `main`; the
    /// task records the new base and no pending restack; and the
    /// previous tip is still recoverable.
    async fn assert_restacked(p: &Pub, name: &str) {
        let co = &p.landed.repo.checkout;
        let tip = local_tip(&p.landed);
        let onto = remote_main(&p.landed);
        assert_ne!(
            tip, p.landed.child_tip,
            "{name}: the branch must have been rewritten"
        );
        assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()), "{name}");
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"],
            "{name}"
        );
        assert_eq!(
            git(
                co,
                &["diff", "--name-only", "origin/main...origin/task-branch"]
            ),
            "b.txt",
            "{name}"
        );
        assert_eq!(git(co, &["rev-parse", "task-branch^^"]), onto, "{name}");
        assert_eq!(p.pr_base(), "main", "{name}");
        assert_eq!(
            p.republish_backup(),
            None,
            "{name}: dropped only after everything is recorded"
        );
        assert_eq!(
            git(&p.landed.worktree, &["status", "--porcelain"]),
            "",
            "{name}"
        );
        assert_eq!(
            git(&p.landed.worktree, &["symbolic-ref", "HEAD"]),
            "refs/heads/task-branch",
            "{name}"
        );
        assert!(!mid_operation(&p.landed.worktree), "{name}");
        let task = p.task().await;
        assert_eq!(task.pending_republish, None, "{name}");
        assert_eq!(task.base_commit.as_deref(), Some(onto.as_str()), "{name}");
        assert_eq!(
            task.branch_origin,
            Some(crate::domain::BranchOrigin::DefaultBase {
                branch: Some("main".to_string())
            }),
            "{name}"
        );
    }

    /// Everything a refusal before any rewrite must leave alone.
    async fn assert_unchanged(p: &Pub, name: &str) {
        assert_eq!(
            local_tip(&p.landed),
            p.landed.child_tip,
            "{name}: local branch"
        );
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str()),
            "{name}: remote branch"
        );
        assert_eq!(p.republish_backup(), None, "{name}: no backup");
        assert!(!p.retargeted(), "{name}: {}", p.mock.read_log());
        assert!(!mid_operation(&p.landed.worktree), "{name}");
        let task = p.task().await;
        assert_eq!(task.pending_republish, None, "{name}");
        assert_eq!(
            task.base_commit.as_deref(),
            Some(p.landed.base_commit.as_str()),
            "{name}"
        );
        assert_eq!(task.branch_origin, stacked_on_parent(), "{name}");
    }

    /// With experimental Jujutsu support off, a restack of a repository holding
    /// `.jj` is refused before `observe` fetches the default branch, so no
    /// remote-tracking ref moves and nothing is recorded or rewritten.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_with_jj_disabled_refuses_before_fetching_anything() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let co = p.landed.repo.checkout.clone();
        std::fs::create_dir_all(co.join(".jj")).unwrap();
        let tracking = || ref_at(&co, "refs/remotes/origin/main");
        let before = tracking();
        assert_ne!(
            before,
            Some(remote_main(&p.landed)),
            "the remote default branch is ahead, so a fetch would move the ref"
        );

        let refusal = republish::restack_with(&p.state, p.task_id, false)
            .await
            .unwrap_err();

        assert!(refusal.contains("experimental_jj"), "{refusal}");
        assert_eq!(tracking(), before, "no fetch moved the remote-tracking ref");
        assert_unchanged(&p, "jj disabled").await;
        assert!(co.join(".jj").is_dir());
    }

    /// 1 and 3: a squash or a rebase landing leaves the parent's
    /// commits on the published child; restacking replaces the
    /// remote branch with the child's own commits, then
    /// retargets, whether the pull request still targets the
    /// parent or GitHub already moved it when the parent's branch
    /// was deleted. 4: the previous tip is kept. 10: a pull
    /// request already on `main` is not edited again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_child_is_restacked_after_a_squash_or_rebase_merge() {
        let _guard = PATH_LOCK.lock().await;
        let cases = [
            (
                "squash, parent kept",
                Spec::new(Landing::Squash),
                "task-parent",
            ),
            (
                "squash, parent deleted, retargeted by GitHub",
                Spec {
                    delete_parent: true,
                    ..Spec::new(Landing::Squash)
                },
                "main",
            ),
            (
                "rebase, parent kept",
                Spec::new(Landing::Rebase),
                "task-parent",
            ),
            (
                "rebase, parent deleted, retargeted by GitHub",
                Spec {
                    delete_parent: true,
                    ..Spec::new(Landing::Rebase)
                },
                "main",
            ),
        ];
        for (name, spec, pr_base) in cases {
            let p = published(spec, pr_base).await;
            let before = p.status().await.unwrap();
            assert!(
                matches!(
                    before,
                    Some(RepublishStatus::NeedsRestack { rewrites: true, .. })
                ),
                "{name}: {before:?}"
            );

            let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

            assert!(outcome.rewritten, "{name}");
            assert_eq!(outcome.previous_tip, p.landed.child_tip, "{name}");
            assert_eq!(outcome.new_tip, local_tip(&p.landed), "{name}");
            assert_restacked(&p, name).await;
            assert_eq!(
                p.retargeted(),
                pr_base != "main",
                "{name}: edit only when not already on main: {}",
                p.mock.read_log()
            );
            assert_eq!(
                p.status().await.unwrap(),
                None,
                "{name}: nothing left to do"
            );
            // And the whole sequence is not repeated.
            let again = p.restack().await;
            assert!(again.is_err(), "{name}: nothing to restack twice");
            assert_eq!(p.remote_child(), Some(local_tip(&p.landed)), "{name}");
        }
    }

    /// A published child whose AI review fix is still unresolved
    /// keeps its unsettled commits off the pull request: the
    /// restack that would replay and push them is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_child_with_an_unresolved_review_fix_is_not_restacked() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        {
            let mut tasks = p.state.task.tasks.write().await;
            let task = tasks.get_mut(&p.task_id).unwrap();
            task.review_fix_residue = Some(crate::domain::task::ReviewFixResidue {
                attempt_id: Uuid::new_v4(),
                branch: task.branch_name.clone().unwrap(),
                checkout_path: task.worktree_path.clone().unwrap_or_default(),
                base_head: p.landed.child_tip.clone(),
                reason: "the fix committed and its record did not settle".to_string(),
                commit_authorized: false,
                apply_scope: false,
                awaiting_commit: true,
            });
        }
        let before = p.remote_child();
        let Err(refusal) = p.restack().await else {
            panic!("an unresolved review fix must refuse the restack");
        };
        assert!(
            refusal.contains("unresolved"),
            "the refusal must say why: {refusal}"
        );
        assert_eq!(p.remote_child(), before, "nothing was pushed");
    }

    /// 2: with a merge commit the parent's commits are on `main`
    /// as they are, so nothing is rewritten and nothing is
    /// pushed; only the pull request is retargeted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_reports_that_the_review_record_is_for_the_replaced_commit() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let approved = p.landed.child_tip.clone();
        let record = crate::domain::review_record::ReviewRecord {
            commit: approved.clone(),
            text: "stored".to_string(),
            attached_at: chrono::Utc::now(),
        };
        p.state.storage.save_review_record(p.task_id, &record).unwrap();
        let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
        p.state.set_event_sink(sink.clone());

        let outcome = p.restack().await.expect("restack");

        let told: Vec<String> = sink
            .recorded()
            .iter()
            .filter(|(event, _)| event == "pr-review-record-omitted")
            .filter_map(|(_, message)| message.as_str().map(str::to_string))
            .collect();
        let [notice] = told.as_slice() else {
            panic!("one notice: {told:?}");
        };
        assert!(
            notice.contains(&approved) && notice.contains(&outcome.new_tip),
            "{notice}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_child_after_a_merge_commit_is_only_retargeted() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Merge), "task-parent").await;
        let before = p.status().await.unwrap();
        assert!(
            matches!(
                before,
                Some(RepublishStatus::NeedsRestack {
                    rewrites: false,
                    ..
                })
            ),
            "{before:?}"
        );

        let outcome = p.restack().await.unwrap();

        assert!(!outcome.rewritten);
        assert_eq!(local_tip(&p.landed), p.landed.child_tip);
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert_eq!(p.republish_backup(), None);
        assert_eq!(p.pr_base(), "main");
        let co = &p.landed.repo.checkout;
        git(co, &["fetch", "-q", "origin"]);
        assert_eq!(
            subjects(co, "origin/main..origin/task-branch"),
            ["B1", "B2"]
        );
        assert_eq!(p.task().await.pending_republish, None);
        assert_eq!(p.status().await.unwrap(), None);
    }

    /// 9: the pull request is retargeted only after the rewritten
    /// branch is on the remote.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_pull_request_is_retargeted_after_the_remote_has_the_new_tip() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        p.restack().await.unwrap();
        let seen = std::fs::read_to_string(&p.seen_file).unwrap();
        assert_eq!(
            seen.trim(),
            local_tip(&p.landed),
            "the remote already had the new tip at the retarget"
        );
        assert_ne!(seen.trim(), p.landed.child_tip);
    }

    /// The task's branch pushed, with no pull request anywhere: what
    /// an earlier push that was never followed by `gh pr create`
    /// leaves. `pr list` answers from a file, so a test can open one.
    async fn pushed_without_pr(spec: Spec) -> Pub {
        let landed = land(spec);
        let co = landed.repo.checkout.clone();
        git(&co, &["push", "-q", "origin", "task-branch"]);
        let dir = landed.repo._tmp.path().to_path_buf();
        let base_file = dir.join("pr-base");
        let seen_file = dir.join("seen-at-retarget");
        let listed = dir.join("pr-listed");
        std::fs::write(&base_file, "main").unwrap();
        std::fs::write(&listed, "[]").unwrap();
        let mut answers = merged_parent_answers(&landed);
        answers.push((
            "pr list --head task-branch --state all '*'".to_string(),
            format!("cat {}", listed.display()),
        ));
        answers.push((
            format!("pr view {CHILD_NUMBER} --json state,baseRefName,headRefName"),
            format!(
                r#"printf '{{"state":"OPEN","baseRefName":"%s","headRefName":"task-branch"}}' "$(cat {})""#,
                base_file.display()
            ),
        ));
        answers.push((
            format!("pr edit {CHILD_NUMBER} --base main"),
            format!("printf main > {}", base_file.display()),
        ));
        let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
        let (state, tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        Pub {
            landed,
            state,
            _tmp: tmp,
            task_id,
            mock,
            base_file,
            seen_file,
        }
    }

    impl Pub {
        fn open_a_pull_request(&self) {
            let dir = self.landed.repo._tmp.path();
            std::fs::write(
                dir.join("pr-listed"),
                format!(
                    r#"[{{"number":{CHILD_NUMBER},"state":"OPEN","baseRefName":"task-parent","isCrossRepository":false}}]"#
                ),
            )
            .unwrap();
        }
        fn created_a_pull_request(&self) -> bool {
            self.mock.read_log().contains("\npr\ncreate\n")
        }
    }

    /// The residual gap: pushed to origin, no pull request, parent
    /// squash- or rebase-merged. Creating the pull request refuses
    /// (it never rewrites a pushed branch); the explicit restack
    /// is what moves it, with no retarget because there is no pull
    /// request, and creation then targets the default branch and
    /// lists only the task's own commits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pushed_child_without_a_pull_request_is_restacked_then_its_pull_request_is_created(
    ) {
        let _guard = PATH_LOCK.lock().await;
        for (name, spec) in [
            ("squash", Spec::new(Landing::Squash)),
            ("rebase", Spec::new(Landing::Rebase)),
            (
                "squash, parent deleted",
                Spec {
                    delete_parent: true,
                    ..Spec::new(Landing::Squash)
                },
            ),
        ] {
            let p = pushed_without_pr(spec).await;
            let refused = create_pr_inner(&p.state, &p.task_id.to_string())
                .await
                .expect_err(name);
            assert!(
                refused.contains("Restack onto merged parent"),
                "{name}: {refused}"
            );
            assert!(!p.created_a_pull_request(), "{name}");
            assert_unchanged(&p, name).await;

            let before = p.status().await.unwrap();
            assert!(
                matches!(
                    before,
                    Some(RepublishStatus::NeedsRestack {
                        pr_number: None,
                        rewrites: true,
                        ..
                    })
                ),
                "{name}: {before:?}"
            );
            let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

            assert!(outcome.rewritten, "{name}");
            assert_eq!(outcome.previous_tip, p.landed.child_tip, "{name}");
            let co = &p.landed.repo.checkout;
            let tip = local_tip(&p.landed);
            assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()), "{name}");
            git(co, &["fetch", "-q", "origin"]);
            assert_eq!(
                subjects(co, "origin/main..origin/task-branch"),
                ["B1", "B2"],
                "{name}"
            );
            assert_eq!(p.republish_backup(), None, "{name}");
            assert!(
                !p.retargeted(),
                "{name}: nothing to retarget: {}",
                p.mock.read_log()
            );
            let task = p.task().await;
            assert_eq!(task.pending_republish, None, "{name}");
            assert_eq!(
                task.base_commit.as_deref(),
                Some(remote_main(&p.landed).as_str()),
                "{name}"
            );
            assert_eq!(p.status().await.unwrap(), None, "{name}");

            let url = create_pr_inner(&p.state, &p.task_id.to_string())
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(url, CHILD_PR_URL, "{name}");
            assert_eq!(
                pr_create_tail(&p.mock.read_log()),
                Some(vec![
                    "--head".into(),
                    "task-branch".into(),
                    "--base".into(),
                    "main".into()
                ]),
                "{name}"
            );
            assert_eq!(
                local_tip(&p.landed),
                tip,
                "{name}: creation does not rewrite again"
            );
        }
    }

    /// A merge-commit landing needs neither a rewrite nor a
    /// retarget for a branch with no pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pushed_child_without_a_pull_request_after_a_merge_commit_needs_nothing() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Merge)).await;
        assert_eq!(p.status().await.unwrap(), None);
        assert!(p.restack().await.is_err());
        assert_unchanged(&p, "merge landing").await;
    }

    /// A branch not on origin is the unpublished restack's, at
    /// pull request creation: no published restack is offered.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unpushed_child_is_not_offered_a_published_restack() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        git(
            &p.landed.repo.checkout,
            &["push", "-q", "origin", ":refs/heads/task-branch"],
        );
        assert_eq!(p.status().await.unwrap(), None);
        assert!(p.restack().await.is_err());
    }

    /// The rewrite is refused for a dirty checkout and for a remote
    /// that differs from the local tip, as with a pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pushed_child_without_a_pull_request_keeps_the_published_refusals() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        std::fs::write(p.landed.worktree.join("scratch.txt"), "wip\n").unwrap();
        let err = p.restack().await.expect_err("dirty");
        assert!(err.contains("uncommitted"), "{err}");
        assert_unchanged(&p, "dirty").await;
        drop(p);

        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        commit_file(&p.landed.worktree, "later.txt", "l\n", "local only");
        let remote = p.remote_child();
        let err = p.restack().await.expect_err("remote differs");
        assert!(err.contains("Push or fetch"), "{err}");
        assert_eq!(p.remote_child(), remote);
        assert_eq!(p.republish_backup(), None);
        assert_eq!(p.task().await.pending_republish, None);
    }

    /// A crash at any boundary is finished by a retry that replays
    /// once and ends as an uninterrupted run does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pushed_child_without_a_pull_request_survives_a_crash_at_any_boundary() {
        let _guard = PATH_LOCK.lock().await;
        for stage in [
            Stage::Planned,
            Stage::BackedUp,
            Stage::Replayed,
            Stage::Recorded,
            Stage::Pushed,
        ] {
            let name = format!("{stage:?}");
            let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
            {
                let _hooks = crash_after(stage);
                let err = p.restack().await.expect_err("crash");
                assert!(err.contains("injected"), "{name}: {err}");
            }
            let before = local_tip(&p.landed);
            p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));
            if matches!(stage, Stage::Replayed | Stage::Recorded | Stage::Pushed) {
                assert_eq!(local_tip(&p.landed), before, "{name}: not replayed twice");
            }
            assert_eq!(p.remote_child(), Some(local_tip(&p.landed)), "{name}");
            assert_eq!(p.republish_backup(), None, "{name}");
            assert_eq!(p.task().await.pending_republish, None, "{name}");
            assert!(!p.retargeted(), "{name}");
        }
    }

    /// The remote moved after approval: the exact lease refuses and
    /// the other actor's work is intact; the backup keeps the tip.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_that_moved_after_approval_is_not_overwritten_without_a_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        let hub = p.landed.repo._tmp.path().join("hub");
        let moved = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        {
            let moved = moved.clone();
            *republish::BEFORE_PUSH.lock().unwrap() = Some(Box::new(move || {
                git(&hub, &["checkout", "-q", "-b", "other", "origin/main"]);
                commit_file(&hub, "other.txt", "x\n", "someone else");
                git(
                    &hub,
                    &["push", "-q", "-f", "origin", "other:refs/heads/task-branch"],
                );
                *moved.lock().unwrap() = git(&hub, &["rev-parse", "HEAD"]);
            }));
        }
        let _hooks = Hooks;

        let err = p.restack().await.expect_err("lease");
        let other = moved.lock().unwrap().clone();
        assert!(err.contains("it is not known whether"), "{err}");
        assert!(err.contains(&other), "{err}");
        assert!(!err.contains("Nothing on origin"), "{err}");
        assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
        assert_eq!(
            p.republish_backup().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert!(p.task().await.pending_republish.is_some());
    }

    /// The remote applies the push and its connection then drops, so the push
    /// fails although it landed. The restack stays pending, and the record of
    /// the replaced commit is reported all the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_that_landed_and_reported_a_failure_still_reports_the_record() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        // Run by `receive-pack` once the ref has moved; its parent is that
        // `receive-pack`, which this ends before it can answer the push.
        let hook = p.landed.repo.remote.join("hooks").join("reference-transaction");
        let ran = p.landed.repo._tmp.path().join("hook-ran");
        crate::test_helpers::write_executable(
            &hook,
            &format!(
                "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\ntouch '{}'\nkill -9 $PPID\n",
                ran.display()
            ),
        );

        let approved = p.landed.child_tip.clone();
        let record = crate::domain::review_record::ReviewRecord {
            commit: approved.clone(),
            text: "stored".to_string(),
            attached_at: chrono::Utc::now(),
        };
        p.state.storage.save_review_record(p.task_id, &record).unwrap();
        let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
        p.state.set_event_sink(sink.clone());

        let error = p.restack().await.expect_err("the push reported a failure");

        assert!(ran.exists(), "the push went through the hook");
        let pushed = p.remote_child().expect("the branch is on origin");
        assert_ne!(pushed, approved);
        assert!(error.contains(&pushed), "{error}");
        assert!(!error.contains("Nothing on origin"), "{error}");
        assert!(p.task().await.pending_republish.is_some());
        let told = sink
            .recorded()
            .iter()
            .filter(|(event, _)| event == "pr-review-record-omitted")
            .count();
        assert_eq!(told, 1);

        std::fs::remove_file(&hook).unwrap();
        let outcome = p.restack().await.expect("the retry finishes it");
        assert_eq!(outcome.new_tip, pushed);
        assert!(p.task().await.pending_republish.is_none());
    }

    /// The push fails and origin cannot be read back, whether or not the
    /// push had landed: the outcome is reported as unknown, the restack's
    /// record and backup are kept, and a retry finishes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_push_with_an_unreadable_origin_reports_an_unknown_outcome() {
        let _guard = PATH_LOCK.lock().await;
        for landed in [false, true] {
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            let remote = p.landed.repo.remote.clone();
            let gone = p.landed.repo._tmp.path().join("unreachable.git");
            let hook = remote.join("hooks").join("reference-transaction");
            let _hooks = Hooks;
            if landed {
                // The ref has moved; take the remote away and end
                // `receive-pack` before it can answer.
                crate::test_helpers::write_executable(
                    &hook,
                    &format!(
                        "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\nmv '{}' '{}'\n\
                         kill -9 $PPID\n",
                        remote.display(),
                        gone.display()
                    ),
                );
            } else {
                let (remote, gone) = (remote.clone(), gone.clone());
                *republish::BEFORE_PUSH.lock().unwrap() = Some(Box::new(move || {
                    std::fs::rename(remote, gone).unwrap();
                }));
            }

            let error = p.restack().await.expect_err("the push reported a failure");

            let rewritten = local_tip(&p.landed);
            assert!(
                error.contains("it is not known whether"),
                "{landed}: {error}"
            );
            assert!(error.contains(&rewritten), "{landed}: {error}");
            assert!(!error.contains("Nothing on origin"), "{landed}: {error}");
            let pending = p.task().await.pending_republish.expect("record kept");
            assert_eq!(pending.rewritten_tip.as_deref(), Some(rewritten.as_str()));
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str())
            );
            assert!(!p.retargeted(), "{landed}");

            std::fs::rename(&gone, &remote).unwrap();
            if landed {
                std::fs::remove_file(&hook).unwrap();
            }
            let expected = if landed {
                &rewritten
            } else {
                &p.landed.child_tip
            };
            assert_eq!(p.remote_child().as_ref(), Some(expected), "{landed}");
            p.restack().await.expect("the retry finishes it");
            assert_restacked(&p, "after origin is readable again").await;
        }
    }

    /// The push is rejected and origin reads back at the approved tip: the
    /// outcome is known, and the record is kept for a retry.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_push_that_reads_back_unchanged_says_nothing_changed() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let hook = p.landed.repo.remote.join("hooks").join("pre-receive");
        crate::test_helpers::write_executable(&hook, "#!/bin/sh\nexit 1\n");

        let error = p.restack().await.expect_err("rejected");

        assert!(error.contains("Nothing on origin was changed"), "{error}");
        assert_eq!(p.remote_child().as_ref(), Some(&p.landed.child_tip));
        assert!(p.task().await.pending_republish.is_some());
        std::fs::remove_file(&hook).unwrap();
        p.restack().await.expect("the retry finishes it");
        assert_restacked(&p, "after the rejection is lifted").await;
    }

    /// A pull request that appears after the push, before a retry
    /// finishes, is retargeted rather than left on the old parent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_opened_after_the_push_is_retargeted_on_retry() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        {
            let _hooks = crash_after(Stage::Pushed);
            p.restack().await.expect_err("crash");
        }
        p.open_a_pull_request();
        std::fs::write(&p.base_file, "task-parent").unwrap();
        p.restack().await.expect("finishes");
        assert!(p.retargeted(), "{}", p.mock.read_log());
        assert_eq!(p.task().await.pending_republish, None);
    }

    /// Store a review record for the approved tip and record what is told.
    fn attach_record(p: &Pub) -> std::sync::Arc<crate::events::RecordingEventSink> {
        let record = crate::domain::review_record::ReviewRecord {
            commit: p.landed.child_tip.clone(),
            text: "stored".to_string(),
            attached_at: chrono::Utc::now(),
        };
        p.state.storage.save_review_record(p.task_id, &record).unwrap();
        let sink = std::sync::Arc::new(crate::events::RecordingEventSink::new());
        p.state.set_event_sink(sink.clone());
        sink
    }

    /// The review record notices told so far.
    fn record_notices(sink: &crate::events::RecordingEventSink) -> Vec<String> {
        sink.recorded()
            .iter()
            .filter(|(event, _)| event == "pr-review-record-omitted")
            .filter_map(|(_, message)| message.as_str().map(str::to_string))
            .collect()
    }

    fn assert_one_unlinked_notice(p: &Pub, notices: &[String]) {
        let [notice] = notices else {
            panic!("one notice: {notices:?}");
        };
        assert!(
            notice.contains(&format!("#{CHILD_NUMBER}"))
                && notice.contains(&p.landed.child_tip)
                && notice.contains(&local_tip(&p.landed)),
            "{notice}"
        );
    }

    /// The branch has an open pull request the Task has no saved link to: the
    /// record of the replaced commit is reported for it all the same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_reports_the_review_record_for_an_unlinked_pull_request() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        p.state
            .task
            .tasks
            .write()
            .await
            .get_mut(&p.task_id)
            .unwrap()
            .pr_url = None;
        let sink = attach_record(&p);

        p.restack().await.expect("restack");

        assert_one_unlinked_notice(&p, &record_notices(&sink));
    }

    /// Nothing is reported while the branch has no pull request. One found
    /// while retargeting is reported for, even when the retarget then fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_retarget_still_reports_the_record_for_the_pull_request_it_found() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        let sink = attach_record(&p);
        {
            let _hooks = crash_after(Stage::Pushed);
            p.restack().await.expect_err("crash");
        }
        assert_eq!(record_notices(&sink), Vec::<String>::new());
        p.open_a_pull_request();
        // The mocked `gh pr edit` cannot write its base over a directory.
        std::fs::remove_file(&p.base_file).unwrap();
        std::fs::create_dir(&p.base_file).unwrap();

        let error = p.restack().await.expect_err("the retarget fails");

        assert!(error.contains("could not be retargeted"), "{error}");
        assert_one_unlinked_notice(&p, &record_notices(&sink));
    }

    /// A pull request opened after the approval was never part of
    /// it: nothing is pushed under it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_opened_after_approval_stops_the_push() {
        let _guard = PATH_LOCK.lock().await;
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        {
            let _hooks = crash_after(Stage::Recorded);
            p.restack().await.expect_err("crash");
        }
        p.open_a_pull_request();

        let err = p.restack().await.expect_err("a pull request appeared");
        assert!(err.contains("opened for it since"), "{err}");
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert!(p.task().await.pending_republish.is_some());
    }

    /// 5: a dirty checkout is refused before anything changes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dirty_checkout_is_refused_before_anything_changes() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        std::fs::write(p.landed.worktree.join("scratch.txt"), "wip\n").unwrap();

        let err = p.restack().await.expect_err("dirty checkout");
        assert!(err.contains("uncommitted"), "{err}");
        assert_unchanged(&p, "dirty").await;
        assert!(p.landed.worktree.join("scratch.txt").exists());
        let status = p.status().await.unwrap();
        assert!(
            matches!(status, Some(RepublishStatus::Blocked { .. })),
            "{status:?}"
        );
    }

    /// 6: another task stacked on this branch would be stranded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_child_with_a_dependent_task_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let project_id = p.task().await.project_id;
        let mut grandchild =
            create_test_task_full("grandchild work", project_id, TaskStatus::InProgress, 1);
        grandchild.branch_name = Some("task-grandchild".to_string());
        grandchild.branch_origin = Some(crate::domain::BranchOrigin::Stacked {
            parent_branch: "task-branch".to_string(),
        });
        p.state
            .task
            .tasks
            .write()
            .await
            .insert(grandchild.id, grandchild);

        let err = p.restack().await.expect_err("dependent");
        assert!(
            err.contains("task-grandchild") && err.contains("strand"),
            "{err}"
        );
        assert_unchanged(&p, "dependent").await;
    }

    /// 7: a merge commit of the child's own would be flattened.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_child_with_its_own_merge_commit_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let mut p = published(Spec::new(Landing::Squash), "task-parent").await;
        let wt = p.landed.worktree.clone();
        git(
            &wt,
            &["checkout", "-q", "-b", "side", &p.landed.base_commit],
        );
        commit_file(&wt, "side.txt", "s\n", "S1");
        git(&wt, &["checkout", "-q", "task-branch"]);
        git(&wt, &["merge", "-q", "--no-ff", "side", "-m", "merge side"]);
        git(&wt, &["push", "-q", "origin", "task-branch"]);
        p.landed.child_tip = local_tip(&p.landed);

        let err = p.restack().await.expect_err("merge commit");
        assert!(err.contains("merge commit"), "{err}");
        assert_unchanged(&p, "own merge commit").await;
    }

    /// The local and remote tips must be the same, so the update
    /// never publishes commits nobody pushed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_child_whose_remote_differs_from_its_local_tip_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let mut p = published(Spec::new(Landing::Squash), "task-parent").await;
        commit_file(&p.landed.worktree, "later.txt", "l\n", "local only");
        let remote = p.remote_child();
        p.landed.child_tip = local_tip(&p.landed);

        let err = p.restack().await.expect_err("unpushed commit");
        assert!(err.contains("Push or fetch"), "{err}");
        assert_eq!(p.remote_child(), remote);
        assert_eq!(local_tip(&p.landed), p.landed.child_tip);
        assert_eq!(p.republish_backup(), None);
        assert_eq!(p.task().await.pending_republish, None);
    }

    /// A local branch that contains the child's tip would be
    /// stranded too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_child_another_local_branch_builds_on_is_refused() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        git(
            &p.landed.repo.checkout,
            &["branch", "experiment", "task-branch"],
        );

        let err = p.restack().await.expect_err("built on");
        assert!(
            err.contains("experiment") && err.contains("strand"),
            "{err}"
        );
        assert_unchanged(&p, "built on").await;
    }

    /// 11: a replay that conflicts is rolled back before anything
    /// reaches the remote.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conflicting_replay_leaves_the_remote_and_the_branch_alone() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(
            Spec {
                main_edits_child_file: true,
                ..Spec::new(Landing::Squash)
            },
            "task-parent",
        )
        .await;

        let err = p.restack().await.expect_err("conflict");
        assert!(err.contains("failed") || err.contains("conflict"), "{err}");
        assert_unchanged(&p, "conflict").await;
    }

    /// 11: a process that dies after the local rewrite, before
    /// the push, leaves the remote exactly as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_crash_before_the_push_leaves_the_remote_unchanged() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let _hooks = crash_after(Stage::Recorded);

        let err = p.restack().await.expect_err("crash");
        assert!(err.contains("injected"), "{err}");

        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert!(!p.retargeted());
        assert_eq!(
            p.republish_backup().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        let task = p.task().await;
        let pending = task
            .pending_republish
            .expect("a pending restack is recorded");
        assert_eq!(pending.previous_tip, p.landed.child_tip);
        assert_eq!(
            pending.rewritten_tip.as_deref(),
            Some(local_tip(&p.landed).as_str())
        );
        let status = p.status().await.unwrap();
        assert!(
            matches!(
                status,
                Some(RepublishStatus::Interrupted {
                    rewritten: true,
                    ..
                })
            ),
            "{status:?}"
        );
    }

    /// 12: a crash at any boundary is finished by a retry that
    /// replays the child's commits once, never forces over
    /// anything, and ends in the same state as an uninterrupted
    /// run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_retry_after_a_crash_at_any_boundary_finishes_without_replaying_twice() {
        let _guard = PATH_LOCK.lock().await;
        for stage in [
            Stage::Planned,
            Stage::BackedUp,
            Stage::Replayed,
            Stage::Recorded,
            Stage::Pushed,
        ] {
            let name = format!("{stage:?}");
            let p = published(Spec::new(Landing::Squash), "task-parent").await;
            {
                let _hooks = crash_after(stage);
                let err = p.restack().await.expect_err("crash");
                assert!(err.contains("injected"), "{name}: {err}");
            }
            let rewritten_before = local_tip(&p.landed);

            let outcome = p.restack().await.unwrap_or_else(|e| panic!("{name}: {e}"));

            assert!(outcome.rewritten, "{name}");
            if matches!(stage, Stage::Replayed | Stage::Recorded | Stage::Pushed) {
                assert_eq!(
                    local_tip(&p.landed),
                    rewritten_before,
                    "{name}: the branch is not replayed a second time"
                );
            }
            assert_restacked(&p, &name).await;
        }
    }

    /// 8: another actor updated the remote branch after the
    /// restack was approved: the guarded push fails, nothing is
    /// overwritten, a retry does not observe the new tip and
    /// force it, and the user can discard the local rewrite.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_that_moved_after_approval_is_never_overwritten() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let hub = p.landed.repo._tmp.path().join("hub");
        let moved = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        {
            let moved = moved.clone();
            let hub = hub.clone();
            *republish::BEFORE_PUSH.lock().unwrap() = Some(Box::new(move || {
                git(&hub, &["checkout", "-q", "-b", "other", "origin/main"]);
                commit_file(&hub, "other.txt", "x\n", "someone else");
                git(
                    &hub,
                    &["push", "-q", "-f", "origin", "other:refs/heads/task-branch"],
                );
                *moved.lock().unwrap() = git(&hub, &["rev-parse", "HEAD"]);
            }));
        }
        let _hooks = Hooks;

        let err = p.restack().await.expect_err("lease");
        let other = moved.lock().unwrap().clone();
        assert!(!other.is_empty(), "the hook ran");
        assert!(err.contains("it is not known whether"), "{err}");
        assert!(!err.contains("Nothing on origin"), "{err}");
        assert_eq!(
            p.remote_child().as_deref(),
            Some(other.as_str()),
            "the other actor's work is intact"
        );
        assert!(!p.retargeted());
        assert_eq!(
            p.republish_backup().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        let pending = p.task().await.pending_republish.expect("still pending");
        assert!(pending.rewritten_tip.is_some());

        // A retry does not look at the remote again and force it.
        let again = p.restack().await.expect_err("still refused");
        assert!(again.contains("origin"), "{again}");
        assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
        assert!(!p.retargeted());

        // Back to the previous tip, recorded as it was.
        republish::discard(&p.state, p.task_id).await.unwrap();
        assert_eq!(local_tip(&p.landed), p.landed.child_tip);
        assert_eq!(git(&p.landed.worktree, &["status", "--porcelain"]), "");
        assert_eq!(p.remote_child().as_deref(), Some(other.as_str()));
        assert_eq!(p.republish_backup(), None);
        let task = p.task().await;
        assert_eq!(task.pending_republish, None);
        assert_eq!(
            task.base_commit.as_deref(),
            Some(p.landed.base_commit.as_str())
        );
        assert_eq!(task.branch_origin, stacked_on_parent());
    }

    /// Once origin has the restacked branch, discarding would leave
    /// the local branch behind it, so it is refused and nothing moves.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_origin_already_has_cannot_be_discarded() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        {
            let _hooks = crash_after(Stage::Pushed);
            p.restack().await.expect_err("crash after the push");
        }
        let tip = local_tip(&p.landed);

        let err = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("already published");
        assert!(err.contains("Origin already has"), "{err}");
        assert_eq!(local_tip(&p.landed), tip);
        assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
        assert!(p.task().await.pending_republish.is_some());
        // Finishing it instead works.
        p.restack().await.unwrap();
        assert_restacked(&p, "finished after discard was refused").await;
    }

    /// A restack at `stage`, crashed, so that the task is left with a
    /// pending record and whatever that boundary leaves behind.
    async fn crashed_at(spec: Spec, stage: Stage) -> Pub {
        let p = published(spec, "task-parent").await;
        let _hooks = crash_after(stage);
        p.restack().await.expect_err("crash");
        p
    }

    /// What a refusal of Resume and Discard must leave untouched.
    async fn assert_recovery_intact(p: &Pub, tip: &str, name: &str) {
        assert_eq!(
            local_tip(&p.landed),
            tip,
            "{name}: the branch is where it was"
        );
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str()),
            "{name}: origin"
        );
        assert_eq!(
            p.republish_backup().as_deref(),
            Some(p.landed.child_tip.as_str()),
            "{name}: backup"
        );
        assert!(
            p.task().await.pending_republish.is_some(),
            "{name}: the record"
        );
        assert!(!p.retargeted(), "{name}");
    }

    /// 6, 7, 8: a commit made outside SlashIt on top of the rewritten
    /// tip is never adopted, published or discarded: Resume and
    /// Discard both refuse, the commit, the backup and the record
    /// stay, and a manual way back is named.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_on_top_of_the_rewritten_tip_blocks_resume_and_discard() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
        let drifted = local_tip(&p.landed);

        let resume = p.restack().await.expect_err("drift");
        assert!(
            resume.contains("will not adopt")
                && resume.contains("refs/slashit/republish-backup/"),
            "{resume}"
        );
        assert_recovery_intact(&p, &drifted, "resume").await;

        let discard = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("drift");
        assert!(
            discard.contains("will not move")
                && discard.contains("refs/slashit/republish-backup/"),
            "{discard}"
        );
        assert_recovery_intact(&p, &drifted, "discard").await;
        assert!(subjects(
            &p.landed.repo.checkout,
            &format!("{}~1..{drifted}", drifted)
        )
        .contains(&"outside commit".to_string()));
        let task = p.task().await;
        assert!(task.pending_republish.unwrap().rewritten_tip.is_some());
    }

    /// 9: a branch found after a crash between the replay and its
    /// record is adopted only if it is the replay: a commit on top, or
    /// a different change under the same count, is refused for both
    /// Resume and Discard, with everything kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_branch_that_is_not_the_replay_is_not_adopted() {
        let _guard = PATH_LOCK.lock().await;
        for case in ["commit on top", "amended change"] {
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
            let wt = &p.landed.worktree;
            if case == "commit on top" {
                commit_file(wt, "drift.txt", "d\n", "outside commit");
            } else {
                std::fs::write(wt.join("b.txt"), "something else\n").unwrap();
                git(wt, &["commit", "-q", "-a", "--amend", "-m", "B2"]);
            }
            let drifted = local_tip(&p.landed);

            let resume = p.restack().await.expect_err(case);
            assert!(
                resume.contains("not the approved branch"),
                "{case}: {resume}"
            );
            assert_recovery_intact(&p, &drifted, case).await;
            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err(case);
            assert!(
                discard.contains("not the restack's result"),
                "{case}: {discard}"
            );
            assert_recovery_intact(&p, &drifted, case).await;
            let task = p.task().await;
            assert_eq!(
                task.pending_republish.unwrap().rewritten_tip,
                None,
                "{case}: still unrecorded"
            );
            assert_eq!(
                task.base_commit.as_deref(),
                Some(p.landed.base_commit.as_str()),
                "{case}"
            );
        }
    }

    /// A restack that crashed before its backup existed, then found
    /// the branch moved from outside, must not send the user to a
    /// backup ref that was never created: Resume and Discard name the
    /// approved commit itself, and change nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_before_any_backup_does_not_name_a_backup() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Planned).await;
        assert_eq!(
            p.republish_backup(),
            None,
            "the crash came before the backup"
        );
        commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
        let drifted = local_tip(&p.landed);
        let record = p.task().await.pending_republish;

        let resume = p.restack().await.expect_err("drift");
        assert!(resume.contains("not the approved branch"), "{resume}");
        assert!(!resume.contains("republish-backup"), "{resume}");
        assert!(resume.contains(&p.landed.child_tip), "{resume}");
        let discard = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("drift");
        assert!(discard.contains("not the restack's result"), "{discard}");
        assert!(!discard.contains("republish-backup"), "{discard}");
        assert!(discard.contains(&p.landed.child_tip), "{discard}");

        assert_eq!(local_tip(&p.landed), drifted);
        assert_eq!(
            p.republish_backup(),
            None,
            "no backup was created by a refusal"
        );
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert_eq!(p.task().await.pending_republish, record);
        assert!(!p.retargeted());
    }

    /// When the backup does exist at the approved tip, the refusal may
    /// say so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_with_a_backup_at_the_approved_tip_names_it() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
        commit_file(&p.landed.worktree, "drift.txt", "d\n", "outside commit");
        let drifted = local_tip(&p.landed);

        let resume = p.restack().await.expect_err("drift");
        assert!(
            resume.contains("kept in refs/slashit/republish-backup/"),
            "{resume}"
        );
        let discard = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("drift");
        assert!(
            discard.contains("kept in refs/slashit/republish-backup/"),
            "{discard}"
        );
        assert_recovery_intact(&p, &drifted, "backup present").await;
    }

    /// The replay SlashIt made, found after a crash between the replay
    /// and its record, is adopted: a rebase changes the commit IDs and
    /// the committer and nothing else, which is what is not compared.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_exact_replay_found_after_a_crash_is_adopted() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
        assert!(p
            .task()
            .await
            .pending_republish
            .unwrap()
            .rewritten_tip
            .is_none());
        let replayed = local_tip(&p.landed);
        assert_ne!(replayed, p.landed.child_tip);

        p.restack()
            .await
            .expect("the exact replay is adopted and published");
        assert_restacked(&p, "adopted").await;
        assert_eq!(
            local_tip(&p.landed),
            replayed,
            "adopted, not replayed again"
        );
    }

    /// The same patches are not enough: a commit someone reworded or
    /// re-attributed after the replay is not the replay SlashIt was
    /// authorized to make. Resume and Discard both refuse, and the
    /// record, the backup, the branch and origin stay as they were.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replay_with_changed_metadata_is_not_adopted() {
        let _guard = PATH_LOCK.lock().await;
        for case in ["reworded", "re-attributed"] {
            let p = crashed_at(Spec::new(Landing::Squash), Stage::Replayed).await;
            let wt = &p.landed.worktree;
            let before_patch = git(wt, &["show", "--format=", "HEAD"]);
            if case == "reworded" {
                git(
                    wt,
                    &["commit", "-q", "--amend", "-m", "a different message"],
                );
            } else {
                git(
                    wt,
                    &[
                        "commit",
                        "-q",
                        "--amend",
                        "--no-edit",
                        "--author",
                        "Someone Else <else@example.com>",
                    ],
                );
            }
            assert_eq!(
                git(wt, &["show", "--format=", "HEAD"]),
                before_patch,
                "{case}: same patch"
            );
            let drifted = local_tip(&p.landed);

            let resume = p.restack().await.expect_err(case);
            assert!(
                resume.contains("not the approved branch")
                    && resume.contains("message or author"),
                "{case}: {resume}"
            );
            assert_recovery_intact(&p, &drifted, case).await;
            let discard = republish::discard(&p.state, p.task_id)
                .await
                .expect_err(case);
            assert!(
                discard.contains("not the restack's result"),
                "{case}: {discard}"
            );
            assert_recovery_intact(&p, &drifted, case).await;
            assert_eq!(
                p.task().await.pending_republish.unwrap().rewritten_tip,
                None,
                "{case}"
            );
        }
    }

    /// A pull request that merged while the restack is unfinished
    /// cannot be turned into a cleanup of the checkout, however the
    /// terminalization is reached: the record, the backup, the branch
    /// and the checkout all survive.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_merged_pull_request_does_not_clean_up_an_unfinished_restack() {
        let _guard = PATH_LOCK.lock().await;
        for stage in [Stage::BackedUp, Stage::Recorded, Stage::Pushed] {
            let p = crashed_at(Spec::new(Landing::Squash), stage).await;
            // A published branch with an open pull request is PrCreated. The
            // fixture's seeded status is not Human Review, so this sets the
            // state the assertions below are about.
            p.state
                .task
                .tasks
                .write()
                .await
                .get_mut(&p.task_id)
                .expect("the fixture task exists")
                .status = TaskStatus::PrCreated;
            let tip = local_tip(&p.landed);
            for origin in [
                crate::lifecycle::Origin::Automatic,
                crate::lifecycle::Origin::User,
            ] {
                let refusal = crate::lifecycle::terminalize(
                    crate::commands::task::terminalize_ctx(&p.state),
                    p.task_id,
                    origin,
                    crate::lifecycle::TerminalizeRequest::new(TaskStatus::Done),
                )
                .await
                .expect_err("the restack owns the checkout");
                assert!(matches!(
                    refusal,
                    crate::lifecycle::TerminalizeRefusal::RepublishPending
                ));
            }
            assert!(p.landed.worktree.exists(), "{stage:?}: the checkout");
            assert_eq!(local_tip(&p.landed), tip, "{stage:?}: the branch");
            assert_eq!(
                p.republish_backup().as_deref(),
                Some(p.landed.child_tip.as_str()),
                "{stage:?}: backup"
            );
            let task = p.task().await;
            assert!(task.pending_republish.is_some(), "{stage:?}: the record");
            assert_ne!(task.status, TaskStatus::Done);
        }
    }

    /// 10: without the task's worktree, Resume still finishes a
    /// recorded restack (it only needs the repository), refuses one
    /// that was not rewritten yet, and Discard works only where the
    /// branch needs no moving back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_without_a_worktree_recovers_only_where_nothing_has_to_be_checked_out() {
        let _guard = PATH_LOCK.lock().await;
        // Recorded: Resume finishes it.
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        p.state
            .task
            .tasks
            .write()
            .await
            .get_mut(&p.task_id)
            .unwrap()
            .worktree_path = None;
        p.restack()
            .await
            .expect("a recorded restack needs no worktree to finish");
        assert_eq!(p.remote_child(), Some(local_tip(&p.landed)));
        assert_eq!(p.pr_base(), "main");

        // Recorded, before the push: Discard needs a worktree to move the branch back.
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        p.state
            .task
            .tasks
            .write()
            .await
            .get_mut(&p.task_id)
            .unwrap()
            .worktree_path = None;
        let tip = local_tip(&p.landed);
        let err = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("no worktree");
        assert!(err.contains("no worktree"), "{err}");
        assert_recovery_intact(&p, &tip, "discard without a worktree").await;

        // Backed up, not rewritten: Resume cannot replay, Discard needs no checkout.
        let p = crashed_at(Spec::new(Landing::Squash), Stage::BackedUp).await;
        p.state
            .task
            .tasks
            .write()
            .await
            .get_mut(&p.task_id)
            .unwrap()
            .worktree_path = None;
        let err = p.restack().await.expect_err("no worktree");
        assert!(err.contains("no worktree"), "{err}");
        assert_recovery_intact(&p, &p.landed.child_tip, "resume without a worktree").await;
        republish::discard(&p.state, p.task_id).await.unwrap();
        assert_unchanged(&p, "discarded without a worktree").await;
    }

    /// 1-3: while a restack is pending, the pull request flows that
    /// could advance the branch are refused by the backend, and a task
    /// without one is not touched. Resume and Discard still run.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_pull_request_flows_are_refused_while_a_restack_is_pending() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        let id = p.task_id.to_string();
        let tip = local_tip(&p.landed);

        let create = create_pr_inner(&p.state, &id).await.expect_err("create");
        assert!(create.contains("unfinished"), "{create}");
        let helper =
            begin_pr_helper(&p.state, p.task_id, crate::queue::PrHelperPurpose::Editing)
                .await
                .err()
                .expect("helper");
        assert!(helper.contains("unfinished"), "{helper}");
        let reserve = reserve_task_for_pr_side_effect(&p.state, p.task_id)
            .await
            .err()
            .expect("reserve");
        assert!(reserve.contains("unfinished"), "{reserve}");
        assert!(
            !p.mock.read_log().contains("\npr\ncreate\n"),
            "{}",
            p.mock.read_log()
        );
        assert_eq!(local_tip(&p.landed), tip);
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );

        // Another task is not affected.
        let other = seed_task(
            &p.state,
            p.landed.repo.checkout.to_str().unwrap(),
            Some("task-other"),
            TaskStatus::Done,
        )
        .await;
        assert!(
            begin_pr_helper(&p.state, other, crate::queue::PrHelperPurpose::Editing)
                .await
                .is_ok()
        );
        assert!(reserve_task_for_pr_side_effect(&p.state, other)
            .await
            .is_ok());

        // Reading, Resume and Discard stay available.
        assert!(matches!(
            p.status().await.unwrap(),
            Some(RepublishStatus::Interrupted { .. })
        ));
        p.restack().await.unwrap();
        assert_restacked(&p, "resumed after the guards refused").await;
        assert!(
            begin_pr_helper(&p.state, p.task_id, crate::queue::PrHelperPurpose::Editing)
                .await
                .is_ok(),
            "no longer pending"
        );
    }

    /// A rebase the crash left stopped keeps the branch ref where it
    /// was, so Discard must look at the worktree and not only at the
    /// tip: it refuses, and the record and backup stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_rebase_blocks_discard_and_resume() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(
            Spec {
                main_edits_child_file: true,
                ..Spec::new(Landing::Squash)
            },
            Stage::BackedUp,
        )
        .await;
        let wt = &p.landed.worktree;
        git(wt, &["fetch", "-q", "origin"]);
        let (ok, out) = git_status(
            wt,
            &[
                "rebase",
                "--merge",
                "--onto",
                "origin/main",
                &p.landed.base_commit,
                "task-branch",
            ],
        );
        assert!(
            !ok && mid_operation(wt),
            "setup: a rebase stopped on a conflict: {out}"
        );

        let discard = republish::discard(&p.state, p.task_id)
            .await
            .expect_err("mid rebase");
        assert!(discard.contains("middle of a rebase"), "{discard}");
        let resume = p.restack().await.expect_err("mid rebase");
        assert!(resume.contains("middle of a rebase"), "{resume}");
        assert!(
            mid_operation(wt),
            "SlashIt never touches a rebase it did not just start"
        );
        assert_eq!(
            p.republish_backup().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
        assert!(p.task().await.pending_republish.is_some());
        assert_eq!(
            p.remote_child().as_deref(),
            Some(p.landed.child_tip.as_str())
        );
    }

    /// If the pull request was merged or closed while the restack
    /// was pending, nothing is pushed over its branch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pull_request_that_is_no_longer_open_is_not_republished() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        std::fs::write(p.landed.repo._tmp.path().join("pr-state"), "MERGED").unwrap();
        let tip = local_tip(&p.landed);

        let err = p.restack().await.expect_err("merged meanwhile");
        assert!(err.contains("not open") && err.contains("MERGED"), "{err}");
        assert_recovery_intact(&p, &tip, "merged meanwhile").await;
    }

    /// The status says Discard is blocked once origin has the branch.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_status_says_when_discard_is_blocked() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Pushed).await;
        let status = p.status().await.unwrap();
        assert!(
            matches!(
                &status,
                Some(RepublishStatus::Interrupted {
                    rewritten: true,
                    discard_blocked: Some(_),
                    ..
                })
            ),
            "{status:?}"
        );
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        let status = p.status().await.unwrap();
        assert!(
            matches!(
                &status,
                Some(RepublishStatus::Interrupted {
                    rewritten: true,
                    discard_blocked: None,
                    ..
                })
            ),
            "{status:?}"
        );
    }

    /// A remote that cannot be asked is unknown, not "Discard allowed"
    /// (and Discard itself refuses, so the offer would be a lie).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_status_does_not_offer_discard_when_origin_cannot_be_asked() {
        let _guard = PATH_LOCK.lock().await;
        let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
        git(
            &p.landed.repo.checkout,
            &["remote", "set-url", "origin", "/nonexistent/remote"],
        );
        let status = p.status().await.unwrap();
        let Some(RepublishStatus::Interrupted {
            discard_blocked: Some(reason),
            ..
        }) = &status
        else {
            panic!("a failed remote query must block Discard: {status:?}");
        };
        assert!(reason.contains("could not be checked"), "{reason}");
        let tip = local_tip(&p.landed);
        republish::discard(&p.state, p.task_id)
            .await
            .expect_err("fails closed");
        assert!(p.task().await.pending_republish.is_some());
        assert_eq!(local_tip(&p.landed), tip);
    }

    /// The explanation the merged-PR poll leaves on a task whose
    /// cleanup a pending restack refused goes with the restack, on
    /// a successful Resume and on a successful Discard; any other
    /// error on the task stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolving_the_restack_clears_only_its_own_merge_explanation() {
        let _guard = PATH_LOCK.lock().await;
        for resume in [true, false] {
            for (own, message) in [
                (
                    true,
                    crate::lifecycle::merged_while_republish_pending_message(),
                ),
                (false, "the agent crashed".to_string()),
            ] {
                let p = crashed_at(Spec::new(Landing::Squash), Stage::Recorded).await;
                p.state
                    .task
                    .tasks
                    .write()
                    .await
                    .get_mut(&p.task_id)
                    .unwrap()
                    .error_message = Some(message.clone());
                if resume {
                    p.restack().await.expect("resume");
                } else {
                    republish::discard(&p.state, p.task_id)
                        .await
                        .expect("discard");
                }
                let task = p.task().await;
                assert!(task.pending_republish.is_none());
                let expected = if own { None } else { Some(message) };
                assert_eq!(task.error_message, expected, "resume={resume} own={own}");
            }
        }
    }

    /// A published branch in a jj-colocated repository: the rewrite is
    /// still a Git ref update, the guarded push sends it, and jj's
    /// bookmark follows it without a conflict. Skipped where no `jj`
    /// is installed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_published_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes() {
        let _guard = PATH_LOCK.lock().await;
        let Some(jj_bin) = installed_jj() else {
            eprintln!("skipped: no jj is installed");
            return;
        };
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        let jj_at = |args: &[&str]| {
            let output = StdCommand::new(&jj_bin)
                .args(args)
                .current_dir(&p.landed.repo.checkout)
                .env("JJ_USER", "Test")
                .env("JJ_EMAIL", "test@example.com")
                .output()
                .expect("run jj");
            assert!(
                output.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        jj_at(&["git", "init", "--colocate"]);

        p.restack()
            .await
            .expect("the published restack in a colocated repository");

        assert_restacked(&p, "colocated").await;
        let tip = local_tip(&p.landed);
        assert_ne!(tip, p.landed.child_tip);
        assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
        assert_eq!(
            jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
            tip,
            "jj's bookmark follows the restacked branch"
        );
        assert_eq!(
            local_tip(&p.landed),
            tip,
            "a jj command afterwards leaves the branch where it is"
        );
        assert!(!jj_at(&["bookmark", "list", "task-branch"]).contains("conflict"));
    }

    /// The same for a pushed branch with no pull request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_no_pull_request_restack_in_a_jj_colocated_repository_is_what_jj_sees_and_pushes()
    {
        let _guard = PATH_LOCK.lock().await;
        let Some(jj_bin) = installed_jj() else {
            eprintln!("skipped: no jj is installed");
            return;
        };
        let p = pushed_without_pr(Spec::new(Landing::Squash)).await;
        let jj_at = |args: &[&str]| {
            let output = StdCommand::new(&jj_bin)
                .args(args)
                .current_dir(&p.landed.repo.checkout)
                .env("JJ_USER", "Test")
                .env("JJ_EMAIL", "test@example.com")
                .output()
                .expect("run jj");
            assert!(
                output.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        jj_at(&["git", "init", "--colocate"]);

        p.restack()
            .await
            .expect("the restack in a colocated repository");

        let tip = local_tip(&p.landed);
        assert_ne!(tip, p.landed.child_tip);
        assert_eq!(p.remote_child().as_deref(), Some(tip.as_str()));
        assert_eq!(
            jj_at(&["log", "--no-graph", "-r", "task-branch", "-T", "commit_id"]),
            tip
        );
        assert!(!jj_at(&["bookmark", "list", "task-branch"]).contains("conflict"));
        assert!(!p.retargeted());
    }

    /// A restack that is only planned can be discarded too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_planned_restack_can_be_discarded() {
        let _guard = PATH_LOCK.lock().await;
        let p = published(Spec::new(Landing::Squash), "task-parent").await;
        {
            let _hooks = crash_after(Stage::BackedUp);
            p.restack().await.expect_err("crash");
        }
        republish::discard(&p.state, p.task_id).await.unwrap();
        assert_unchanged(&p, "discarded").await;
    }

    /// Nothing is offered while the parent is still open.
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_offered_while_the_parent_is_open() {
        let _guard = PATH_LOCK.lock().await;
        let landed = land(Spec::new(Landing::Squash));
        git(
            &landed.repo.checkout,
            &["push", "-q", "origin", "task-branch"],
        );
        let _mock = MockGh::setup_answering(
            CHILD_PR_URL,
            r#"{"state":"OPEN"}"#,
            &[any_pr_list_of(
                "task-parent",
                r#"[{"number":7,"state":"OPEN","baseRefName":"main","isCrossRepository":false}]"#,
            )],
        );
        let (state, _tmp) = build_test_state().await;
        let task_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
        state
            .task
            .tasks
            .write()
            .await
            .get_mut(&task_id)
            .unwrap()
            .pr_url = Some(CHILD_PR_URL.to_string());

        assert_eq!(republish::status(&state, task_id).await.unwrap(), None);
        assert!(republish::restack(&state, task_id).await.is_err());
        assert_eq!(local_tip(&landed), landed.child_tip);
    }
}

/// A stacked child recorded as superseded by the parent's landed pull request
/// (whose head is the replacement Task's branch) no longer strands under the
/// restack: the parent Task's branch is replayed onto the current default
/// branch, only that Task's base moves, both Checkouts and the child's branch
/// stay, and both original tips stay kept by the archive references.
#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_child_lets_the_parent_restack_and_nothing_else_moves() {
    use crate::commands::stack_supersession as sup;
    let _guard = PATH_LOCK.lock().await;
    let landed = land(Spec::new(Landing::Squash));
    let co = &landed.repo.checkout;
    git(co, &["fetch", "-q", "origin"]);
    let mut answers = merged_parent_answers(&landed);
    answers.push((
        "repo view --json nameWithOwner".to_string(),
        r#"printf '%s' '{"nameWithOwner":"testorg/testrepo"}'"#.to_string(),
    ));
    let mock = MockGh::setup_answering(CHILD_PR_URL, r#"{"state":"OPEN"}"#, &answers);
    let (state, _tmp) = build_test_state().await;
    let parent_id = seed_stacked_task(&state, &landed, Some(&landed.base_commit)).await;
    let project_id = state.task.tasks.read().await[&parent_id].project_id;

    // The replacement Task owns the landed pull request #7 from `task-parent`.
    let mut replacement = create_test_task_full("replacement", project_id, TaskStatus::Done, 1);
    replacement.branch_name = Some("task-parent".to_string());
    replacement.pr_url = Some("https://github.com/testorg/testrepo/pull/7".to_string());
    let replacement_id = replacement.id;

    // The child: its only change (m.txt) is what `main` holds from the merge.
    let child_wt = landed.repo._tmp.path().join("child-worktree");
    git(co, &["worktree", "add", "-q", "-b", "task-child", child_wt.to_str().unwrap(), "task-branch"]);
    git(&child_wt, &["config", "user.name", "Test"]);
    git(&child_wt, &["config", "user.email", "test@example.com"]);
    commit_file(&child_wt, "m.txt", "m2\n", "child");
    let child_tip = git(&child_wt, &["rev-parse", "HEAD"]);
    let mut child = create_test_task_full("child", project_id, TaskStatus::HumanReview, 2);
    child.branch_name = Some("task-child".to_string());
    child.worktree_path = Some(child_wt.to_str().unwrap().to_string());
    child.base_commit = Some(landed.child_tip.clone());
    child.branch_origin = Some(crate::domain::BranchOrigin::Stacked {
        parent_branch: "task-branch".to_string(),
    });
    let child_id = child.id;
    {
        let mut tasks = state.task.tasks.write().await;
        tasks.insert(replacement_id, replacement);
        tasks.insert(child_id, child);
    }

    // The parent is Done (not Human Review) and holds an approval of its old
    // tip: the restack must still retire it.
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&parent_id)
        .unwrap()
        .human_review
        .approve(Some(landed.child_tip.clone()), chrono::Utc::now());

    // Without the disposition the child strands the restack.
    let blocked = create_pr_inner(&state, &parent_id.to_string()).await.unwrap_err();
    assert!(blocked.contains("child"), "{blocked}");
    assert_eq!(local_tip(&landed), landed.child_tip);

    let expected = sup::Expected {
        parent_task: parent_id,
        replacement_task: replacement_id,
        parent_tip: landed.child_tip.clone(),
        child_tip: child_tip.clone(),
        pr_number: 7,
        merge_commit: landed.merge_commit.clone(),
        target_branch: "main".to_string(),
    };
    let preview = sup::preview(&state, child_id, parent_id, replacement_id, 7, Some("main"))
        .await
        .unwrap();
    assert!(preview.can_apply, "{:?}", preview.refusals);
    let outcome = sup::apply(&state, child_id, &expected).await.unwrap();
    let rec = outcome.supersession;

    // The restack consumed the disposition, but the rewritten candidate needs
    // its own approval, whatever column the Task is in: nothing is published.
    let refused = create_pr_inner(&state, &parent_id.to_string()).await.unwrap_err();
    assert!(refused.contains("restacked") && refused.contains("approve"), "{refused}");
    assert_eq!(creates(&mock), 0, "{}", mock.read_log());
    assert_eq!(landed.repo.remote_has_branch("task-branch"), None);
    {
        let tasks = state.task.tasks.read().await;
        assert_eq!(tasks[&parent_id].status, TaskStatus::Done);
        assert!(!tasks[&parent_id].human_review.is_approved(), "the old approval was retired");
    }
    let new_tip = local_tip(&landed);
    state
        .task
        .tasks
        .write()
        .await
        .get_mut(&parent_id)
        .unwrap()
        .human_review
        .approve(Some(new_tip.clone()), chrono::Utc::now());
    let url = create_pr_inner(&state, &parent_id.to_string()).await;
    assert_eq!(url.as_deref(), Ok(CHILD_PR_URL), "{}", mock.read_log());

    // Only the parent Task's branch and base moved.
    assert_ne!(local_tip(&landed), landed.child_tip);
    assert_eq!(ref_at(co, "refs/heads/task-child").as_deref(), Some(child_tip.as_str()));
    assert_eq!(ref_at(co, &rec.parent_ref).as_deref(), Some(landed.child_tip.as_str()));
    assert_eq!(ref_at(co, &rec.child_ref).as_deref(), Some(child_tip.as_str()));
    assert!(landed.worktree.is_dir() && child_wt.is_dir());
    assert_eq!(git(&child_wt, &["rev-parse", "HEAD"]), child_tip);
    assert_eq!(git(&landed.worktree, &["symbolic-ref", "HEAD"]), "refs/heads/task-branch");
    let tasks = state.task.tasks.read().await;
    assert_ne!(tasks[&parent_id].base_commit.as_deref(), Some(landed.base_commit.as_str()));
    assert_eq!(tasks[&child_id].base_commit.as_deref(), Some(landed.child_tip.as_str()));
    assert_eq!(tasks[&child_id].status, TaskStatus::HumanReview);
    assert_eq!(tasks[&child_id].stack_supersession.as_ref(), Some(&rec));
    assert!(tasks[&child_id].pr_url.is_none());
}
