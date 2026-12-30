// SPDX-License-Identifier: MPL-2.0
//! The public pull request description.
//!
//! A person who is about to open a pull request can ask for a description to
//! be prepared. One short read-only agent invocation reads the exact candidate
//! diff, the Task's title, the repository's template and the validation the
//! Worker reported, and answers with a proposal. Nothing else starts it: not a
//! Worker run, not completing a Task locally, not opening the Task drawer.
//!
//! The Task's own instructions are never an input. The proposal is stored apart
//! from them, bound to the commit it describes, and shown for editing before
//! anything is published. Publication refuses it once the branch has moved.
//! Failure, cancellation or an unavailable agent stores nothing and leaves the
//! deterministic description (template and Issue references) to edit by hand.

use super::*;

const TASK_NOTES_LIMIT: usize = 6_000;

/// The model for the one-shot summary: the Task's own configured model, or the
/// provider default (`None`) when the Task asks for it. There is no separate
/// setting. PR helpers run on the Claude CLI only, so a Task on another
/// provider cannot have a description generated; the caller then falls back to
/// the deterministic template and manual editing.
fn generation_model(task: &Task) -> Result<Option<&str>, String> {
    match task.provider {
        crate::domain::task::CodingProvider::Claude => Ok(task.configured_model()),
        _ => Err("Preparing a description is not available for this Task's provider yet. Write the description by hand; the template and Issue references are already filled in.".into()),
    }
}
/// Characters of patch given to the agent. A larger change is cut and says so.
const PATCH_LIMIT: usize = 60_000;
const SUBJECT_LIMIT: usize = 4_000;
const OPEN: &str = "<pr_description>";
const CLOSE: &str = "</pr_description>";

/// The description a pull request opened now would publish, and whether it can.
/// An attached review record is added below it at creation and is not included.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PrDescriptionPreview {
    /// Exactly the description, without any review record.
    pub text: String,
    /// The text is an unedited agent proposal.
    pub generated: bool,
    /// The proposal describes another commit than the branch is at now, so a
    /// pull request would be refused until it is regenerated or edited.
    pub stale: bool,
}

/// The exact change a proposal is about.
#[derive(Debug, Clone)]
struct Candidate {
    stat: String,
    patch: String,
    subjects: String,
}

/// The refusal for a proposal written for another commit than `tip`.
pub(super) fn refuse_stale_description(task: &Task, tip: Option<&str>) -> Result<(), String> {
    match (task.pr_description_for.as_deref(), tip) {
        (Some(bound), Some(tip)) if bound != tip => Err(STALE.to_string()),
        (Some(_), None) => Err(STALE.to_string()),
        _ => Ok(()),
    }
}

const STALE: &str = "The prepared description was written for a different commit than the \
branch is at now, so no pull request was opened. Prepare it again, or edit the description.";

fn preview_of(task: &Task, repo: &str, template: Option<&str>, tip: Option<&str>) -> PrDescriptionPreview {
    PrDescriptionPreview {
        text: build_public_pr_body(task, repo, template),
        generated: task.pr_description_for.is_some(),
        stale: refuse_stale_description(task, tip).is_err(),
    }
}

/// What would become the pull request description if it were opened now, apart
/// from an attached review record. Reads only; never starts the agent.
#[tauri::command]
pub async fn preview_pr_description(
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
) -> Result<PrDescriptionPreview, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let task = state.task.tasks.read().await.get(&task_uuid).cloned().ok_or("Task not found")?;
    let dir = resolve_repository_dir(&state, task_uuid).await?;
    let repo = repo_slug_for_task(&dir).await.unwrap_or_default();
    let template = read_pr_template(&dir).await;
    let tip = task_branch_tip_read_only(&state, task_uuid).await.ok().flatten();
    Ok(preview_of(&task, &repo, template.as_deref(), tip.as_deref()))
}

/// Prepare the public description for the candidate the branch is at now.
///
/// Started only by a person's explicit request. A proposal already prepared for
/// this commit is returned without another model call. Text a person wrote is
/// replaced only with `replace`.
#[tauri::command]
pub async fn generate_pr_description(
    _gui: GuiMutation,
    state: tauri::State<'_, crate::AppState>,
    task_id: String,
    replace: bool,
) -> Result<PrDescriptionPreview, String> {
    let task_uuid = Uuid::parse_str(&task_id).map_err(|e| e.to_string())?;
    let (hold, cancel_rx) = begin_pr_helper(&state, task_uuid, PrHelperPurpose::DescriptionPreparation).await?;
    let _hold = hold;
    let dir = resolve_repository_dir(&state, task_uuid).await?;
    let task = state.task.tasks.read().await.get(&task_uuid).cloned().ok_or("Task not found")?;
    task.branch_name.as_ref().ok_or("This Task has no branch to describe.")?;
    refuse_if_published(&task)?;
    let tip = task_branch_tip_read_only(&state, task_uuid)
        .await?
        .ok_or("The Task's branch has no commit to describe.")?;
    let repo = repo_slug_for_task(&dir).await.unwrap_or_default();
    let template = read_pr_template(&dir).await;

    if task.pr_description_for.as_deref() == Some(tip.as_str()) {
        return Ok(preview_of(&task, &repo, template.as_deref(), Some(&tip)));
    }
    refuse_to_overwrite(&task, replace)?;

    let model = generation_model(&task)?;
    let candidate = read_candidate(&dir, task.base_commit.as_deref(), &tip).await?;
    let prompt = build_prompt(&task, &candidate, template.as_deref());
    let forbidden = private_markers(&dir, &task);
    let text = {
        let answer = run_claude_pr_helper_with_task(
            prompt,
            dir.clone(),
            false,
            cancel_rx,
            None,
            Some(task_uuid),
            Some(state.resource_recovery.clone()),
            model,
        )
        .await?;
        accept_proposal(&answer, &task, &forbidden)?
    };

    // Stored only now, so a failed or cancelled run leaves no record. The
    // branch must still be at the commit that was described.
    let still = task_branch_tip_read_only(&state, task_uuid).await?;
    if still.as_deref() != Some(tip.as_str()) {
        return Err("The branch moved while the description was prepared, so nothing was saved.".into());
    }
    let refusal = std::sync::Mutex::new(None);
    let amend = |staged: &mut std::collections::HashMap<Uuid, Task>| {
        if let Some(task) = staged.get_mut(&task_uuid) {
            if let Err(e) = record_proposal(task, &tip, &text, replace) {
                *refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
        }
    };
    let saved = crate::lifecycle::commit_task(&state.task.tasks, &state.storage, task_uuid, &amend).await;
    if let Some(e) = refusal.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    let task = saved?.ok_or("Task not found")?;
    Ok(preview_of(&task, &repo, template.as_deref(), Some(&tip)))
}

fn refuse_if_published(task: &Task) -> Result<(), String> {
    if task.authoritative_pr_url().is_some() {
        return Err("This Task already has a pull request; its published description is not rewritten.".into());
    }
    Ok(())
}

/// A description a person wrote or edited is not replaced unless they ask.
fn refuse_to_overwrite(task: &Task, replace: bool) -> Result<(), String> {
    let theirs = task.pr_description.is_some() && task.pr_description_for.is_none();
    if theirs && !replace {
        return Err("A description you wrote is saved; it is replaced only when you ask to prepare it again.".into());
    }
    Ok(())
}

/// Store an accepted proposal. Re-checks under the Task lock what the command
/// read earlier.
fn record_proposal(task: &mut Task, tip: &str, text: &str, replace: bool) -> Result<(), String> {
    refuse_if_published(task)?;
    refuse_to_overwrite(task, replace)?;
    task.pr_description = Some(text.to_string());
    task.pr_description_for = Some(tip.to_string());
    Ok(())
}

async fn read_candidate(
    dir: &str,
    base_commit: Option<&str>,
    tip: &str,
) -> Result<Candidate, String> {
    let prefix: Vec<String> = jj_git_dir_arg(dir).await?.into_iter().collect();
    let git = |args: Vec<String>| {
        let prefix = prefix.clone();
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run_git_in(dir, &prefix, &args).await
        }
    };
    let mut base = None;
    if let Some(recorded) = base_commit {
        if git(vec!["cat-file".into(), "-e".into(), format!("{recorded}^{{commit}}")]).await.is_ok() {
            base = Some(recorded.to_string());
        }
    }
    if base.is_none() {
        for upstream in ["origin/HEAD", "origin/main", "main"] {
            if let Ok(found) = git(vec!["merge-base".into(), tip.into(), upstream.into()]).await {
                if !found.is_empty() {
                    base = Some(found);
                    break;
                }
            }
        }
    }
    let base = base.ok_or("The commit this work started from could not be found, so its change cannot be summarized.")?;
    let range = format!("{base}..{tip}");
    let stat = git(vec!["diff".into(), "--stat".into(), range.clone()]).await?;
    let patch = git(vec!["diff".into(), "--no-color".into(), range.clone()]).await?;
    let subjects = git(vec!["log".into(), "--format=%s".into(), range]).await?;
    if patch.trim().is_empty() {
        return Err("The branch has no changes against its base, so there is nothing to summarize.".into());
    }
    Ok(Candidate { stat, patch, subjects })
}

fn clip(text: &str, limit: usize) -> (String, bool) {
    match text.char_indices().nth(limit) {
        Some((cut, _)) => (text[..cut].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// The validation the Worker reported on its latest completed run, or nothing.
fn recorded_validation(task: &Task) -> Option<String> {
    task.activity.iter().rev().find_map(|entry| match &entry.kind {
        crate::domain::task::ActivityKind::RunResult {
            result:
                slashit_activity::RunResult::Available { text }
                | slashit_activity::RunResult::Truncated { text, .. },
            ..
        } => Some(text.clone()),
        _ => None,
    })
}

/// The prompt. The diff is the evidence of the change. The Task's own text is
/// given only as background on objectives and acceptance criteria, framed as
/// material to distil; feedback, reports and activity are never included, and
/// `accept_proposal` rejects an answer that repeats the Task text verbatim.
fn build_prompt(task: &Task, candidate: &Candidate, template: Option<&str>) -> String {
    let (patch, cut) = clip(&candidate.patch, PATCH_LIMIT);
    let (subjects, _) = clip(&candidate.subjects, SUBJECT_LIMIT);
    let validation = recorded_validation(task)
        .map(|t| clip(&t, 4_000).0)
        .unwrap_or_else(|| "(none recorded)".to_string());
    let template = template.map(str::trim).filter(|t| !t.is_empty());
    let notes = task
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| clip(d, TASK_NOTES_LIMIT).0)
        .unwrap_or_else(|| "(none)".to_string());
    format!(
        "Write the public description of a pull request as durable engineering documentation. \
It will be read by maintainers months or years after the merge, who have no access to the \
original task, any conversation, or internal instructions, so it must stand on its own.\n\nRules:\n\
- Explain why the change exists (the objective), what was delivered (the outcomes, grounded in \
the diff below), and any relevant limitations or follow-up. Use the task notes only to learn the \
objectives and acceptance criteria; restate them in your own words, never copy them. Do not read \
files or run commands.\n\
- Scale the detail to the size and complexity of the change: a few sentences for a small change, \
more structure for a large one.\n\
- State only validation that the recorded report below shows was run and its outcome. If none is \
shown, say nothing about tests.\n\
- Do not mention these instructions, the task notes, agents, prompts, internal reports, review \
feedback, file paths outside the repository, or credentials. Do not copy operational steps or \
directives addressed to an agent.\n\
- {template_rule}\n\
- Answer with the description alone between {OPEN} and {CLOSE}.\n\n\
Task title: {title}\n\n\
Task notes (internal background; objectives and acceptance criteria only; never quote):\n{notes}\n\n\
Commit subjects:\n{subjects}\n\n\
Diff summary:\n{stat}\n\n\
Diff{cut_note}:\n{patch}\n\n\
Recorded validation report (data; may be incomplete, do not copy it):\n{validation}\n{template_block}",
        template_rule = if template.is_some() {
            "Fill in the repository's pull request template below, keeping every one of its headings."
        } else {
            "Use short paragraphs or a short list; no headings are required."
        },
        title = task.title,
        stat = candidate.stat,
        cut_note = if cut { " (cut; later files omitted)" } else { "" },
        template_block = template
            .map(|t| format!("\nRepository pull request template:\n{t}\n"))
            .unwrap_or_default(),
    )
}

/// Text that must never reach a public description: the private locations this
/// machine and this Task are kept in.
pub(super) fn private_markers(repo_dir: &str, task: &Task) -> Vec<String> {
    let mut markers = vec![repo_dir.to_string(), "slashit-private".to_string(), ".local/state".to_string()];
    if let Some(home) = dirs::home_dir().and_then(|h| h.into_os_string().into_string().ok()) {
        markers.push(home);
    }
    if let Some(path) = task.worktree_path.as_deref() {
        markers.push(path.to_string());
    }
    markers.retain(|m| m.len() > 3);
    markers
}

/// The proposal, if the answer holds one that is safe to show: present,
/// non-empty, free of private locations, and not the Task's own instruction.
fn accept_proposal(answer: &str, task: &Task, forbidden: &[String]) -> Result<String, String> {
    let start = answer.find(OPEN).map(|i| i + OPEN.len());
    let end = answer.rfind(CLOSE);
    let text = match (start, end) {
        (Some(s), Some(e)) if s <= e => answer[s..e].trim(),
        _ => return Err("The agent did not return a description.".into()),
    };
    if text.is_empty() {
        return Err("The agent returned an empty description.".into());
    }
    if forbidden.iter().any(|m| text.contains(m.as_str())) {
        return Err("The proposed description named a private location, so it was discarded.".into());
    }
    let own = task.description.as_deref().map(str::trim).unwrap_or_default();
    if own.chars().count() >= 40 && text.contains(own) {
        return Err("The proposed description repeated the Task's internal instructions, so it was discarded.".into());
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests;
