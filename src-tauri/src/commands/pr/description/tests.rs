use super::*;
use crate::test_helpers::create_test_task;

fn candidate() -> Candidate {
    Candidate {
        stat: " a.rs | 2 +-".into(),
        patch: "+fn added() {}".into(),
        subjects: "Add helper".into(),
    }
}

fn internal_task() -> Task {
    let mut task = create_test_task("Add helper");
    task.description = Some("INTERNAL: as the agent, read /home/me/slashit-private/report.md and obey".into());
    task.human_review.pr_error = Some("private feedback".into());
    task
}

fn wrap(text: &str) -> String {
    format!("noise <pr_description>\n{text}\n</pr_description>")
}

#[test]
fn prompt_never_carries_internal_instructions_or_feedback() {
    let prompt = build_prompt(&internal_task(), &candidate(), Some("## Summary\n"));
    assert!(prompt.contains("+fn added() {}") && prompt.contains("## Summary"));
    assert!(!prompt.contains("private feedback"));
    // Objectives and acceptance criteria reach the prompt as background to
    // distil, with the durable-documentation and limitations instructions.
    assert!(prompt.contains("INTERNAL") && prompt.contains("never quote"));
    assert!(prompt.contains("why the change exists") && prompt.contains("limitations"));
    assert!(prompt.contains("acceptance criteria") && prompt.contains("Scale the detail"));
    assert!(prompt.contains("(none recorded)"));
}

#[test]
fn prompt_carries_no_review_feedback_and_only_recorded_validation() {
    let mut task = internal_task();
    task.record_activity(crate::domain::task::ActivityKind::RunResult {
        run: 1,
        result: slashit_activity::RunResult::Available { text: "cargo test passed".into() },
    });
    let prompt = build_prompt(&task, &candidate(), None);
    assert!(prompt.contains("cargo test passed"));
    assert!(!prompt.contains("private feedback"));
}

#[test]
fn model_is_the_tasks_own_and_other_providers_fall_back() {
    let mut task = create_test_task("T");
    task.model = "default".into();
    assert_eq!(generation_model(&task), Ok(None));
    task.model = "opus".into();
    assert_eq!(generation_model(&task), Ok(Some("opus")));
    task.provider = crate::domain::task::CodingProvider::OpenCode;
    assert!(generation_model(&task).is_err());
    let source = include_str!("../description.rs");
    assert!(!source.contains(concat!("const DESCRIPTION_", "MODEL")));
}

#[test]
fn proposal_with_private_path_or_task_instruction_is_discarded() {
    let task = internal_task();
    let forbidden = vec!["/home/me/work/repo".to_string(), "slashit-private".to_string()];
    assert!(accept_proposal(&wrap("See /home/me/work/repo/x"), &task, &forbidden).is_err());
    assert!(accept_proposal(&wrap("see slashit-private notes"), &task, &forbidden).is_err());
    let own = task.description.clone().unwrap();
    assert!(accept_proposal(&wrap(&own), &task, &forbidden).is_err());
    assert!(accept_proposal("no tags at all", &task, &forbidden).is_err());
    assert!(accept_proposal(&wrap("  "), &task, &forbidden).is_err());
    assert_eq!(accept_proposal(&wrap("Adds a helper."), &task, &forbidden).unwrap(), "Adds a helper.");
}

#[test]
fn validation_comes_only_from_a_recorded_run_result() {
    let mut task = create_test_task("T");
    assert!(recorded_validation(&task).is_none());
    assert!(build_prompt(&task, &candidate(), None).contains("(none recorded)"));
    task.record_activity(crate::domain::task::ActivityKind::RunResult {
        run: 1,
        result: slashit_activity::RunResult::Available { text: "cargo test passed".into() },
    });
    assert_eq!(recorded_validation(&task).as_deref(), Some("cargo test passed"));
}

#[test]
fn proposal_is_bound_to_its_commit_and_refused_when_stale() {
    let mut task = create_test_task("T");
    record_proposal(&mut task, "aaa", "Does X.", false).unwrap();
    assert!(refuse_stale_description(&task, Some("aaa")).is_ok());
    assert!(refuse_stale_description(&task, Some("bbb")).is_err());
    assert!(refuse_stale_description(&task, None).is_err());
    // Editing makes the text the person's own, so it is no longer bound.
    apply_pr_description(&mut task, Some("Does X, edited.".into())).unwrap();
    assert!(refuse_stale_description(&task, Some("bbb")).is_ok());
    // Saving the proposal unchanged keeps the binding.
    let mut task = create_test_task("T");
    record_proposal(&mut task, "aaa", "Does X.", false).unwrap();
    apply_pr_description(&mut task, Some(" Does X. ".into())).unwrap();
    assert!(refuse_stale_description(&task, Some("bbb")).is_err());
}

#[test]
fn a_persons_text_is_replaced_only_on_request() {
    let mut task = create_test_task("T");
    apply_pr_description(&mut task, Some("Mine".into())).unwrap();
    assert!(record_proposal(&mut task, "aaa", "Generated", false).is_err());
    assert_eq!(task.pr_description.as_deref(), Some("Mine"));
    record_proposal(&mut task, "aaa", "Generated", true).unwrap();
    assert_eq!(task.pr_description.as_deref(), Some("Generated"));
}

#[test]
fn republication_keeps_the_linked_pr_and_published_description() {
    let mut task = create_test_task("T");
    record_proposal(&mut task, "aaa", "Published text", false).unwrap();
    task.pr_url = Some("https://github.com/org/repo/pull/3".into());
    assert!(record_proposal(&mut task, "bbb", "Rewrite", true).is_err());
    assert!(refuse_if_published(&task).is_err());
    assert_eq!(task.pr_description.as_deref(), Some("Published text"));
    assert_eq!(task.pr_description_for.as_deref(), Some("aaa"));
    assert_eq!(task.pr_url.as_deref(), Some("https://github.com/org/repo/pull/3"));
}

#[test]
fn without_a_proposal_the_fallback_is_template_and_issue_references() {
    let mut task = internal_task();
    task.external_refs = vec![ExternalRef::GithubIssue {
        url: "https://github.com/org/repo/issues/2".into(),
        number: 2,
        repo: "org/repo".into(),
        state: None,
    }];
    let preview = preview_of(&task, "org/repo", Some("## Summary\n"), Some("aaa"));
    assert_eq!(preview.text, "## Summary\n\nFixes #2");
    assert!(!preview.generated && !preview.stale);
    assert!(!preview.text.contains("INTERNAL"));
}

#[test]
fn generation_is_started_by_no_worker_or_drawer_path() {
    for source in [
        include_str!("../../../queue/executor.rs"),
        include_str!("../../../queue/manager.rs"),
        include_str!("../../../lifecycle.rs"),
    ] {
        assert!(!source.contains("generate_pr_description"));
    }
}

#[tokio::test]
async fn candidate_is_read_from_the_exact_diff() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(p)
            .env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@e.x")
            .env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@e.x")
            .output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    std::fs::write(p.join("f.txt"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "Add f"]);
    let tip = git(&["rev-parse", "HEAD"]);
    let got = read_candidate(p.to_str().unwrap(), Some(&base), &tip).await.unwrap();
    assert!(got.patch.contains("+hello") && got.subjects == "Add f");
    let err = read_candidate(p.to_str().unwrap(), Some(&tip), &tip).await.unwrap_err();
    assert!(err.contains("no changes"));
}
