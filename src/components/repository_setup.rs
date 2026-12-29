// SPDX-License-Identifier: MPL-2.0
//! Repository settings for one project: whether it can run tasks, where
//! new tasks start, what is known about its remote, and the explicit
//! actions that fix each.
//!
//! Every action here is a button a person presses; nothing runs because
//! the panel was opened. Each action's own answer replaces what is shown.

use crate::components::toast;
use crate::models::repository_setup::{
    sync_refusal_message, BaseSource, BaseSync, Head, InitPreview, Readiness, RemoteState, Vcs,
    LifecycleCommand, LifecycleCommands, VcsInitKind,
};
use crate::services::repository_setup_service::{
    detect_remote_default_branch, get_project_readiness, initialize_project_vcs,
    preview_vcs_initialization, set_project_base, set_project_base_source, set_project_base_sync,
    get_project_lifecycle_commands, set_project_lifecycle_commands,
};
use leptos::prelude::*;
use leptos::task::spawn_local;

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

#[component]
pub fn RepositorySetup(project_id: String) -> impl IntoView {
    let readiness = RwSignal::new(None::<Readiness>);
    let preview = RwSignal::new(None::<InitPreview>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let chosen = RwSignal::new(String::new());
    let pid = StoredValue::new(project_id);

    // Show `answer` as the new state, or its failure in place.
    let apply = move |answer: Result<Readiness, String>| {
        match answer {
            Ok(report) => {
                error.set(None);
                let needs_init =
                    report.vcs == Vcs::None || (report.vcs == Vcs::Git && !report.has_commits);
                let path = report.path.clone();
                readiness.set(Some(report));
                preview.set(None);
                if needs_init {
                    spawn_local(async move {
                        match preview_vcs_initialization(path).await {
                            Ok(p) => preview.set(Some(p)),
                            Err(e) => error.set(Some(e)),
                        }
                    });
                }
            }
            Err(e) => error.set(Some(e)),
        }
        busy.set(false);
    };

    let refresh = move || {
        let id = pid.get_value();
        if id.is_empty() {
            return;
        }
        spawn_local(async move { apply(get_project_readiness(id).await) });
    };
    refresh();

    let choose_base = move |branch: String| {
        busy.set(true);
        let id = pid.get_value();
        spawn_local(async move {
            let answer = set_project_base(id, branch.clone()).await;
            if answer.is_ok() {
                toast::success(format!("New tasks will start from {branch} when origin does not name a default branch."));
            }
            apply(answer);
        });
    };
    // A refusal can come after the save. What is shown is read back from the
    // project, never the value that was clicked.
    let read_back = move |id: String, refusal: String| async move {
        match get_project_readiness(id).await {
            Ok(report) => {
                let message = sync_refusal_message(&refusal, Ok(&report));
                apply(Ok(report));
                error.set(Some(message));
            }
            Err(reload) => {
                // Unknown until it can be read again: no stale choice or checkbox.
                readiness.set(None);
                preview.set(None);
                error.set(Some(sync_refusal_message(&refusal, Err(&reload))));
                busy.set(false);
            }
        }
    };
    let choose_source = move |prefer_local: bool| {
        busy.set(true);
        let id = pid.get_value();
        spawn_local(async move {
            match set_project_base_source(id.clone(), prefer_local).await {
                Ok(report) => {
                    toast::success(if prefer_local {
                        "New tasks will start from your local base branch, whatever origin has.".to_string()
                    } else {
                        "New tasks will start from origin's default branch where the repository names one.".to_string()
                    });
                    apply(Ok(report));
                }
                // Choosing the local branch also stops fetching, so the policy is read back too.
                Err(refusal) => read_back(id, refusal).await,
            }
        });
    };
    let choose_sync = move |fetch_remote: bool| {
        busy.set(true);
        let id = pid.get_value();
        spawn_local(async move {
            match set_project_base_sync(id.clone(), fetch_remote).await {
                Ok(report) => {
                    toast::success(if fetch_remote {
                        "Each new task will fetch origin's default branch first and start from origin's revision; unpushed local commits are not included. If the fetch fails, the task is not started.".to_string()
                    } else {
                        "New tasks will start from the repository's branches as they are, without fetching.".to_string()
                    });
                    apply(Ok(report));
                }
                Err(refusal) => read_back(id, refusal).await,
            }
        });
    };
    let detect = move |_| {
        busy.set(true);
        let id = pid.get_value();
        spawn_local(async move { apply(detect_remote_default_branch(id).await) });
    };
    let initialize = move |kind: VcsInitKind| {
        // Only what the preview on screen showed is initialized; the backend
        // refuses when the folder no longer holds that many files.
        let Some(shown) = preview.get_untracked().map(|p| p.files) else {
            return;
        };
        busy.set(true);
        let id = pid.get_value();
        spawn_local(async move {
            let answer = initialize_project_vcs(id, kind, shown).await;
            if answer.is_ok() {
                toast::success("Version control initialized; tasks can start.".to_string());
            }
            apply(answer);
        });
    };

    view! {
        <div class="space-y-6" data-testid="repository-setup">
            <h2 class="text-lg font-semibold text-white/90">"Repository"</h2>
            {move || pid.get_value().is_empty().then(|| view! {
                <p class="text-sm text-white/50">"Select a project to see its repository setup."</p>
            })}
            {move || error.get().map(|e| view! {
                <div class="p-3 rounded-lg bg-red-500/10 border border-red-500/30 text-red-400 text-sm whitespace-pre-line" data-testid="repository-setup-error">{e}</div>
            })}
            // Nothing authoritative is shown until the saved state is read again.
            {move || (readiness.get().is_none() && error.get().is_some() && !pid.get_value().is_empty()).then(|| view! {
                <button type="button" data-testid="repository-reload"
                    class="px-3 py-1.5 rounded-lg text-sm bg-white/10 text-white/80 hover:bg-white/20"
                    on:click=move |_| refresh()>"Read the saved setting again"</button>
            })}
            {move || readiness.get().map(|r| {
                let ready = r.base.clone();
                let blocked = r.blocked.clone();
                let pending_fetch = r.pending_fetch.clone();
                view! {
                    <div class="space-y-4">
                        <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                            <p class="text-sm text-white/40">"Folder"</p>
                            <p class="text-sm text-white/80 font-mono break-all">{r.path.clone()}</p>
                            <p class="text-sm text-white/60 mt-2" data-testid="repository-vcs">{r.vcs.label()}</p>
                            {match &r.head {
                                Head::Detached => Some(view! { <p class="text-xs text-white/40 mt-1">"Git HEAD is detached (normal in a colocated Jujutsu repository)."</p> }.into_any()),
                                Head::Branch { branch } => Some(view! { <p class="text-xs text-white/40 mt-1">{format!("The primary checkout is on {branch}.")}</p> }.into_any()),
                                _ => None,
                            }}
                        </div>

                        // Local execution.
                        <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-2" data-testid="repository-tasks">
                            <p class="font-medium text-white/90">"Running tasks"</p>
                            {match (ready, blocked) {
                                (Some(base), _) => view! {
                                    <p class="text-sm text-green-400" data-testid="repository-ready">
                                        {match base.source {
                                            BaseSource::Remote if r.base_sync == BaseSync::FetchRemote => format!("Ready. A new, non-stacked task checkout fetches origin's default branch {} and starts from that fetched commit (last fetched: {}). Existing checkouts are adopted without fetching; stacked tasks start from their dependency.", base.branch, short(&base.commit)),
                                            BaseSource::Remote => format!("Ready. New tasks start from origin's default branch {} ({}).", base.branch, short(&base.commit)),
                                            BaseSource::Local if r.prefers_local => format!("Ready. New tasks start from the local branch {} ({}), as you chose. Origin is not consulted.", base.branch, short(&base.commit)),
                                            BaseSource::Local => format!("Ready. New tasks start from the local branch {} ({}).", base.branch, short(&base.commit)),
                                        }}
                                    </p>
                                }.into_any(),
                                (None, Some(why)) => view! {
                                    <p class="text-sm text-amber-400" data-testid="repository-blocked">{why}</p>
                                }.into_any(),
                                (None, None) => match pending_fetch {
                                    Some(branch) => view! {
                                        <p class="text-sm text-sky-400" data-testid="repository-pending-fetch">
                                            {format!("Ready, pending synchronization. Origin's default branch {branch} has not been fetched here yet. A new, non-stacked checkout will fetch it before starting; existing checkouts are adopted without fetching, and stacked tasks start from their dependency. A failed fetch refuses that new checkout.")}
                                        </p>
                                    }.into_any(),
                                    None => ().into_any(),
                                },
                            }}
                        </div>

                        // The project's local base branch.
                        {(r.vcs == Vcs::Git || r.vcs == Vcs::JjColocated).then(|| {
                            let branches = r.local_branches.clone();
                            let current = r.project_base.clone();
                            let proposal = r.proposal.clone();
                            let reason = r.proposal_reason.clone();
                            view! {
                                <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-3" data-testid="repository-base">
                                    <p class="font-medium text-white/90">"Base branch"</p>
                                    <p class="text-xs text-white/40">"The local branch tasks start from: always, if you choose it below, otherwise when origin does not name a default branch. Switching the branch you have checked out does not change it."</p>
                                    <p class="text-sm text-white/70" data-testid="repository-base-current">
                                        {current.clone().map(|b| format!("Base branch: {b}")).unwrap_or_else(|| "No base branch chosen.".to_string())}
                                    </p>
                                    {proposal.map(|branch| {
                                        let label = format!("Use {branch} as base branch");
                                        view! {
                                            <button type="button" data-testid="repository-base-use-proposal"
                                                class="px-3 py-1.5 rounded-lg text-sm bg-blue-500/20 text-blue-300 hover:bg-blue-500/30"
                                                disabled=move || busy.get()
                                                on:click=move |_| choose_base(branch.clone())>{label}</button>
                                        }
                                    })}
                                    {reason.map(|why| view! { <p class="text-xs text-white/50">{why}</p> })}
                                    {(!branches.is_empty()).then(|| view! {
                                        <div class="flex gap-2 items-center">
                                            <select data-testid="repository-base-select"
                                                class="px-3 py-1.5 rounded-lg bg-white/5 border border-white/10 text-sm text-white/80"
                                                on:change=move |ev| chosen.set(event_target_value(&ev))>
                                                <option value="">"Choose a branch"</option>
                                                {branches.into_iter().map(|b| view! { <option value=b.clone()>{b.clone()}</option> }).collect::<Vec<_>>()}
                                            </select>
                                            <button type="button" data-testid="repository-base-set"
                                                class="px-3 py-1.5 rounded-lg text-sm bg-white/10 text-white/80 hover:bg-white/20"
                                                disabled=move || busy.get() || chosen.get().is_empty()
                                                on:click=move |_| choose_base(chosen.get())>"Set as base branch"</button>
                                        </div>
                                    })}
                                </div>
                            }
                        })}

                        // Where new tasks start when a remote exists: a choice a
                        // person makes, never one a remote makes for them.
                        {(r.vcs == Vcs::Git || r.vcs == Vcs::JjColocated).then(|| {
                            let base_branch = r.project_base.clone();
                            let has_remote = r.remote != RemoteState::NoOrigin;
                            let prefers_local = r.prefers_local;
                            let base_sync = r.base_sync;
                            let standing = r.standing.clone();
                            // The policy needs no local base branch, and an enabled one can
                            // always be turned off, even with origin gone.
                            let fetches = base_sync == BaseSync::FetchRemote;
                            let sync_control = (has_remote || fetches).then(|| view! {
                                <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                                    <label class="flex items-start gap-2 text-xs text-white/70" data-testid="repository-base-sync">
                                        <input type="checkbox" class="mt-0.5" data-testid="repository-base-sync-fetch"
                                            prop:checked=fetches
                                            disabled=move || busy.get()
                                            on:change=move |_| choose_sync(!fetches) />
                                        <span>"Fetch origin's default branch before each new task and start from the latest remote base. The task starts from origin's revision as fetched, so commits on your local branches that you have not pushed are not in it. A failed fetch stops the task instead of starting it elsewhere. Your local branches and existing task checkouts are never moved."</span>
                                    </label>
                                </div>
                            });
                            let source = base_branch.map(|branch| view! {
                                <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-3" data-testid="repository-source" data-prefers-local=prefers_local.to_string()>
                                    <p class="font-medium text-white/90">"Where new tasks start"</p>
                                    {if has_remote || prefers_local {
                                        view! {
                                            <p class="text-xs text-white/40">"Your choice, saved with the project. Adding, fetching or changing a remote never changes it, and neither choice pushes anything. Origin is fetched only if you turn that on below."</p>
                                            <div class="space-y-2">
                                                <button type="button" data-testid="repository-source-remote" data-active=(!prefers_local).to_string()
                                                    class=if prefers_local { "w-full text-left p-3 rounded-lg border border-white/10 bg-white/[0.03] hover:bg-white/10" } else { "w-full text-left p-3 rounded-lg border border-blue-400/40 bg-blue-500/10" }
                                                    disabled=move || busy.get() || !prefers_local
                                                    on:click=move |_| choose_source(false)>
                                                    <span class="block text-sm text-white/85">{if prefers_local { "Origin's default branch" } else { "Origin's default branch (current)" }}</span>
                                                    <span class="block text-xs text-white/45">"Where the repository names one, new tasks start from origin's default branch, and from the local base branch otherwise. This is how projects behave unless you choose otherwise."</span>
                                                </button>
                                                <button type="button" data-testid="repository-source-local" data-active=prefers_local.to_string()
                                                    class=if prefers_local { "w-full text-left p-3 rounded-lg border border-blue-400/40 bg-blue-500/10" } else { "w-full text-left p-3 rounded-lg border border-white/10 bg-white/[0.03] hover:bg-white/10" }
                                                    disabled=move || busy.get() || prefers_local
                                                    on:click=move |_| choose_source(true)>
                                                    <span class="block text-sm text-white/85">{if prefers_local { format!("Local branch {branch} (current)") } else { format!("Local branch {branch}") }}</span>
                                                    <span class="block text-xs text-white/45">"New tasks start from your local branch, including work you integrated locally, whatever origin has. Work integrated into it stays available without publishing."</span>
                                                </button>
                                            </div>
                                            {standing.map(|st| view! { <p class="text-xs text-white/60" data-testid="repository-source-standing">{st.describe()}</p> })}
                                        }.into_any()
                                    } else {
                                        view! {
                                            <p class="text-sm text-white/60" data-testid="repository-source-local-only">{format!("This repository has no remote, so new tasks start from the local branch {branch}. If you add one later, origin's default branch is used where the repository names one, unless you choose the local branch here.")}</p>
                                        }.into_any()
                                    }}
                                </div>
                            });
                            view! { {source} {sync_control} }
                        })}

                        // Remote delivery: optional.
                        {(r.vcs == Vcs::Git || r.vcs == Vcs::JjColocated).then(|| view! {
                            <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-2" data-testid="repository-remote">
                                <p class="font-medium text-white/90">"Remote"</p>
                                {match r.remote.clone() {
                                    RemoteState::NoOrigin => view! {
                                        <p class="text-sm text-white/60" data-testid="repository-remote-none">
                                            "No remote named origin. Tasks run, commit and are reviewed locally; pull requests become available once a GitHub repository is added as origin."
                                        </p>
                                    }.into_any(),
                                    RemoteState::DefaultBranch { branch } => view! {
                                        <p class="text-sm text-white/60">{format!("origin's default branch: {branch}")}</p>
                                    }.into_any(),
                                    RemoteState::DefaultBranchUnknown => view! {
                                        <p class="text-sm text-white/60">"origin's default branch is not recorded in this repository. Tasks can still start from the base branch."</p>
                                    }.into_any(),
                                    RemoteState::DefaultBranchUnusable { reason } => view! {
                                        <p class="text-sm text-amber-400">{reason}</p>
                                    }.into_any(),
                                }}
                                {(r.remote != RemoteState::NoOrigin).then(|| view! {
                                    <div>
                                        <button type="button" data-testid="repository-detect-default-branch"
                                            class="px-3 py-1.5 rounded-lg text-sm bg-white/10 text-white/80 hover:bg-white/20"
                                            disabled=move || busy.get()
                                            on:click=detect>"Detect default branch"</button>
                                        <p class="text-xs text-white/40 mt-1">"Asks origin which branch is its default and records it as origin/HEAD in this repository. Nothing is fetched or pushed, and origin is not changed."</p>
                                    </div>
                                })}
                            </div>
                        })}

                        // Initialization.
                        {move || preview.get().map(|p| {
                            let action = p.action.clone();
                            let git_refusal = p.refusal(VcsInitKind::Git);
                            let jj_refusal = p.refusal(VcsInitKind::Jujutsu);
                            let offers_jj = p.vcs == Vcs::None && p.jj_available;
                            let git_disabled = git_refusal.is_some();
                            // Said once when it is the same reason for both.
                            let jj_reason = jj_refusal.clone().filter(|why| offers_jj && Some(why) != git_refusal.as_ref());
                            view! {
                                <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-3" data-testid="repository-initialize">
                                    <p class="font-medium text-white/90">"Initialize version control"</p>
                                    {action.map(|a| view! { <p class="text-sm text-white/60" data-testid="repository-initialize-action">{a}</p> })}
                                    <div class="flex gap-2">
                                        <button type="button" data-testid="repository-initialize-git"
                                            class="px-3 py-1.5 rounded-lg text-sm bg-purple-500/20 text-purple-300 hover:bg-purple-500/30"
                                            disabled=move || busy.get() || git_disabled
                                            on:click=move |_| initialize(VcsInitKind::Git)>"Initialize with Git"</button>
                                        {offers_jj.then(|| {
                                            let disabled = jj_refusal.is_some();
                                            view! {
                                                <button type="button" data-testid="repository-initialize-jujutsu"
                                                    class="px-3 py-1.5 rounded-lg text-sm bg-purple-500/20 text-purple-300 hover:bg-purple-500/30"
                                                    disabled=move || busy.get() || disabled
                                                    on:click=move |_| initialize(VcsInitKind::Jujutsu)>"Initialize with Jujutsu"</button>
                                            }
                                        })}
                                    </div>
                                    {git_refusal.map(|why| view! { <p class="text-xs text-amber-400" data-testid="repository-initialize-git-blocked">{why}</p> })}
                                    {jj_reason.map(|why| view! { <p class="text-xs text-amber-400" data-testid="repository-initialize-jujutsu-blocked">{format!("Jujutsu: {why}")}</p> })}
                                </div>
                            }
                        })}
                    </div>
                }
            })}
            {(!pid.get_value().is_empty()).then(|| view! {
                <LifecycleCommandsSettings project_id=pid.get_value() />
            })}
        </div>
    }
}

/// The commands run in a Task Checkout after a Worker run and before its
/// commit. Saved only by the button; nothing runs from this panel.
#[component]
fn LifecycleCommandsSettings(project_id: String) -> impl IntoView {
    let pid = StoredValue::new(project_id);
    let post_run = RwSignal::new(String::new());
    let post_run_timeout = RwSignal::new("600".to_string());
    let pre_commit = RwSignal::new(String::new());
    let pre_commit_timeout = RwSignal::new("600".to_string());
    let error = RwSignal::new(None::<String>);
    // The fields and Save stay off until the stored commands were read and
    // while a save is pending, so a late answer never replaces what was typed
    // and an unread form never replaces what is stored. They stay off for
    // stored commands the form cannot hold unchanged.
    let loaded = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let locked = move || busy.get() || !loaded.get();

    let show = move |commands: LifecycleCommands| {
        if let Some(why) = commands.form_refusal() {
            loaded.set(false);
            return error.set(Some(why));
        }
        for (command, text, timeout) in [
            (commands.post_run, post_run, post_run_timeout),
            (commands.pre_commit, pre_commit, pre_commit_timeout),
        ] {
            text.set(command.as_ref().map(LifecycleCommand::as_lines).unwrap_or_default());
            timeout.set(command.map_or(600, |c| c.timeout_secs).to_string());
        }
        loaded.set(true);
    };
    spawn_local(async move {
        match get_project_lifecycle_commands(pid.get_value()).await {
            Ok(commands) => show(commands),
            Err(e) => error.set(Some(e)),
        }
    });

    let save = move |_| {
        let commands = LifecycleCommand::from_form(&post_run.get_untracked(), &post_run_timeout.get_untracked())
            .and_then(|post_run| {
                LifecycleCommand::from_form(&pre_commit.get_untracked(), &pre_commit_timeout.get_untracked())
                    .map(|pre_commit| LifecycleCommands { post_run, pre_commit })
            });
        let commands = match commands {
            Ok(commands) => commands,
            Err(e) => return error.set(Some(e)),
        };
        busy.set(true);
        spawn_local(async move {
            match set_project_lifecycle_commands(pid.get_value(), commands).await {
                Ok(saved) => {
                    error.set(None);
                    show(saved);
                    toast::success("Lifecycle commands saved. They apply to runs started from now on.".to_string());
                }
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };

    let field = move |label: &'static str, id: &'static str, text: RwSignal<String>, timeout: RwSignal<String>| view! {
        <div class="space-y-1">
            <label for=id class="block text-sm text-white/80">{format!("{label} command")}</label>
            <textarea rows="3" id=id data-testid=id
                class="w-full p-2 rounded-lg bg-black/30 border border-white/10 text-xs font-mono text-white/80"
                disabled=locked
                prop:value=move || text.get()
                on:input=move |ev| text.set(event_target_value(&ev))></textarea>
            <label class="text-xs text-white/50">{format!("{label} timeout (seconds) ")}
                <input type="number" min="1" max="3600"
                    class="w-24 p-1 rounded bg-black/30 border border-white/10 text-white/80"
                    disabled=locked
                    prop:value=move || timeout.get()
                    on:input=move |ev| timeout.set(event_target_value(&ev)) />
            </label>
        </div>
    };

    view! {
        <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-3" data-testid="repository-lifecycle-commands">
            <p class="font-medium text-white/90">"Lifecycle commands"</p>
            <p class="text-xs text-white/40">"Run in the task checkout after a successful Worker run, before its changes are committed. Write the program on the first line and one argument per line; no shell is used. A failure or timeout commits nothing. They run on this computer with your permissions, usually on code the Worker just changed."</p>
            {field("Post-run", "lifecycle-post-run", post_run, post_run_timeout)}
            {field("Pre-commit", "lifecycle-pre-commit", pre_commit, pre_commit_timeout)}
            {move || error.get().map(|e| view! { <p class="text-xs text-red-400">{e}</p> })}
            <button type="button" data-testid="lifecycle-save"
                class="px-3 py-1.5 rounded-lg text-sm bg-white/10 text-white/80 hover:bg-white/20"
                disabled=locked
                on:click=save>"Save commands"</button>
        </div>
    }
}
