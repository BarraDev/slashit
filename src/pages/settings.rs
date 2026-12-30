// SPDX-License-Identifier: MPL-2.0
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use crate::components::markdown::render_release_notes_markdown;
use crate::components::toast;
use crate::components::update_banner::{
    abandon_stalled, check_now, request_restart, set_update_channel, start_install,
    timestamp_label, UpdaterActivity, UpdaterContext,
};
use crate::services::updater_service::{format_bytes, CHANNEL_PRERELEASE, CHANNEL_STABLE};

/// Helper to get checked state from checkbox event
fn event_target_checked(ev: &leptos::ev::Event) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
        .map(|i| i.checked())
        .unwrap_or(false)
}

/// Persists the diff default. Returns `false` when the browser store refused or is unavailable.
fn save_diff_collapsed(collapsed: bool) -> bool {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .map(|s| {
            s.set_item("slashit_diff_default_collapsed", if collapsed { "true" } else { "false" })
                .is_ok()
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SettingsTab {
    General,
    Repository,
    Storage,
    Queue,
    Jujutsu,
    Theme,
    Updates,
}

/// The tabs offered in the current context. Repository and Storage act on one
/// Project, so they are hidden outside Project context.
fn visible_tabs(has_project: bool) -> Vec<SettingsTab> {
    [
        SettingsTab::General,
        SettingsTab::Repository,
        SettingsTab::Storage,
        SettingsTab::Queue,
        SettingsTab::Jujutsu,
        SettingsTab::Theme,
        SettingsTab::Updates,
    ]
    .into_iter()
    .filter(|tab| has_project || !matches!(tab, SettingsTab::Repository | SettingsTab::Storage))
    .collect()
}

/// The active tab when the context changes: kept when still offered, otherwise General.
fn tab_for_context(active: SettingsTab, has_project: bool) -> SettingsTab {
    if visible_tabs(has_project).contains(&active) {
        active
    } else {
        SettingsTab::General
    }
}

/// What the experimental Jujutsu setting presents: the toggle only when the
/// backend's effective value is known, otherwise the unavailable panel with Retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JjSettingPanel {
    Toggle,
    Unavailable,
}

fn jj_setting_panel(load_error: Option<&str>) -> JjSettingPanel {
    if load_error.is_some() {
        JjSettingPanel::Unavailable
    } else {
        JjSettingPanel::Toggle
    }
}

impl SettingsTab {
    fn title(&self) -> &'static str {
        match self {
            SettingsTab::General => "General",
            SettingsTab::Repository => "Repository",
            SettingsTab::Storage => "Storage",
            SettingsTab::Queue => "Queue",
            SettingsTab::Jujutsu => "Jujutsu",
            SettingsTab::Theme => "Theme",
            SettingsTab::Updates => "Updates",
        }
    }

    fn icon(&self) -> &'static str {
        match self {
            SettingsTab::General => "M10.325 4.317c.426-1.756 2.924-1.756 3.35 0a1.724 1.724 0 002.573 1.066c1.543-.94 3.31.826 2.37 2.37a1.724 1.724 0 001.065 2.572c1.756.426 1.756 2.924 0 3.35a1.724 1.724 0 00-1.066 2.573c.94 1.543-.826 3.31-2.37 2.37a1.724 1.724 0 00-2.572 1.065c-.426 1.756-2.924 1.756-3.35 0a1.724 1.724 0 00-2.573-1.066c-1.543.94-3.31-.826-2.37-2.37a1.724 1.724 0 00-1.065-2.572c-1.756-.426-1.756-2.924 0-3.35a1.724 1.724 0 001.066-2.573c-.94-1.543.826-3.31 2.37-2.37.996.608 2.296.07 2.572-1.065z M15 12a3 3 0 11-6 0 3 3 0 016 0z",
            // Branching fork: a repository's history.
            SettingsTab::Repository => "M6 3v12m0 0a3 3 0 103 3m-3-3a3 3 0 013 3m0 0h3a6 6 0 006-6V9m0 0a3 3 0 10-3-3 3 3 0 003 3z",
            // Database / stacked-discs outline.
            SettingsTab::Storage => "M4 7v10c0 2.21 3.582 4 8 4s8-1.79 8-4V7M4 7c0 2.21 3.582 4 8 4s8-1.79 8-4M4 7c0-2.21 3.582-4 8-4s8 1.79 8 4m0 5c0 2.21-3.582 4-8 4s-8-1.79-8-4",
            // Stacked lines of differing length: a list waiting its turn.
            SettingsTab::Queue => "M4 6h16M4 12h10M4 18h6",
            SettingsTab::Jujutsu => "M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15",
            SettingsTab::Theme => "M20.354 15.354A9 9 0 018.646 3.646 9.003 9.003 0 0012 21a9.003 9.003 0 008.354-5.646z",
            // Download-into-tray. Deliberately not the Jujutsu refresh arrows:
            // two tabs sharing one glyph makes the rail unreadable.
            SettingsTab::Updates => "M12 3v11m0 0l-4-4m4 4l4-4M4 15v3a2 2 0 002 2h12a2 2 0 002-2v-3",
        }
    }
}

#[component]
pub fn Settings(
    /// The project whose storage is being configured. Empty when no project is
    /// selected, which the Storage tab renders as an explanatory empty state
    /// rather than a control that silently does nothing.
    /// A signal, so a Project switch updates the Repository and Storage tabs in
    /// place instead of remounting Settings and resetting the active tab.
    #[prop(into)]
    project_id: Signal<String>,
) -> impl IntoView {
    let (active_tab, set_active_tab) = signal(SettingsTab::General);

    let show_about = RwSignal::new(false);

    // Experimental Jujutsu support. Off until the backend says otherwise.
    let jj_enabled = RwSignal::new(false);
    let jj_error = RwSignal::new(None::<String>);
    // One toggle at a time, and the box always shows what the backend reports.
    let jj_pending = RwSignal::new(false);
    // None until loaded; Some(error) when the effective value is unknown, so the
    // unchecked default is never presented as the backend's value.
    let jj_load_error = RwSignal::new(None::<String>);
    let jj_loading = RwSignal::new(true);
    let load_flags = move || {
        jj_loading.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match crate::services::feature_service::get_feature_flags().await {
                Ok(flags) => {
                    jj_enabled.set(crate::services::feature_service::experimental_jj_from(&flags));
                    jj_load_error.set(None);
                }
                Err(e) => jj_load_error.set(Some(e)),
            }
            jj_loading.set(false);
        });
    };
    load_flags();

    // Repository and Storage act on one Project. Outside Project context they are
    // hidden rather than shown as Workspace settings. A Project removed or
    // selected while Settings is open updates the rail and moves a hidden tab.
    let has_project = Signal::derive(move || !project_id.get().is_empty());
    Effect::new(move |_| {
        let fallback = tab_for_context(active_tab.get(), has_project.get());
        if fallback != active_tab.get_untracked() {
            set_active_tab.set(fallback);
        }
    });

    let (diff_collapsed, set_diff_collapsed) = signal({
        web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .and_then(|s| s.get_item("slashit_diff_default_collapsed").ok().flatten())
            .map(|v| v == "true")
            .unwrap_or(false)
    });

    view! {
        <div class="space-y-6">
            <div class="mb-6">
                <h1 class="text-2xl font-bold text-white/90">"Settings"</h1>
                <p class="text-sm text-white/40 mt-1">
                    {move || if has_project.get() {
                        "Application preferences, and settings for the selected Project"
                    } else {
                        "Application preferences. Select a Project to configure its repository and storage."
                    }}
                </p>
            </div>

            <div class="flex gap-6">
                <div class="w-64 shrink-0">
                    <div class="border border-white/10 rounded-xl bg-white/[0.02] overflow-hidden">
                        <div class="p-2 space-y-1">
                            {move || visible_tabs(has_project.get()).into_iter().map(|tab| {
                                let tab_clone = tab;
                                view! {
                                    <button
                                        data-testid=format!("settings-tab-{}", tab.title().to_lowercase())
                                        on:click=move |_| set_active_tab.set(tab_clone)
                                        aria-current=move || (active_tab.get() == tab_clone).then_some("true")
                                        class=move || format!(
                                            "w-full flex items-center gap-3 px-4 py-3 rounded-lg text-left transition-all {}",
                                            if active_tab.get() == tab_clone {
                                                "bg-blue-500/20 text-blue-300"
                                            } else {
                                                "text-white/60 hover:text-white/90 hover:bg-white/5"
                                            }
                                        )
                                    >
                                        <svg class="w-5 h-5 shrink-0" fill="none" viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.5">
                                            <path stroke-linecap="round" stroke-linejoin="round" d={tab_clone.icon()} />
                                        </svg>
                                        <span class="font-medium">{tab_clone.title()}</span>
                                    </button>
                                }
                            }).collect::<Vec<_>>()}
                        </div>
                    </div>
                </div>

                <div class="flex-1 min-w-0">
                    <div class="border border-white/10 rounded-xl bg-white/[0.02] p-6">
                        {move || {
                            match active_tab.get() {
                                SettingsTab::General => view! {
                                    <div class="space-y-6">
                                        <div>
                                            <h2 class="text-lg font-semibold text-white/90 mb-4">"General Settings"</h2>
                                            <p class="text-sm text-white/50 mb-4">"SlashIt currently uses only its dark appearance. See the Theme tab for details."</p>

                                            <div class="flex items-center justify-between p-4 rounded-xl bg-white/5 border border-white/10">
                                                <div>
                                                    <p class="font-medium text-white/90">"Collapse diff files by default"</p>
                                                    <p class="text-sm text-white/40 mt-1">"When opening a diff, show file headers only. You can still toggle each file or use Expand all."</p>
                                                </div>
                                                <label class="relative inline-flex items-center cursor-pointer">
                                                    <input
                                                        type="checkbox"
                                                        prop:checked=diff_collapsed
                                                        on:change=move |ev| {
                                                            let v = event_target_checked(&ev);
                                                            if save_diff_collapsed(v) {
                                                                set_diff_collapsed.set(v);
                                                            } else {
                                                                toast::error("Could not save the diff setting; it was not changed.".to_string());
                                                                // Put the checkbox back to the value that is actually stored.
                                                                if let Some(input) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok()) {
                                                                    input.set_checked(diff_collapsed.get_untracked());
                                                                }
                                                            }
                                                        }
                                                        class="sr-only peer"
                                                    />
                                                    <div class="w-11 h-6 bg-white/10 peer-focus:outline-none peer-focus:ring-2 peer-focus:ring-blue-500/50 rounded-full peer peer-checked:after:translate-x-full peer-checked:after:border-white after:content-[''] after:absolute after:top-[2px] after:left-[2px] after:bg-white after:rounded-full after:h-5 after:w-5 after:transition-all peer-checked:bg-blue-500"></div>
                                                </label>
                                            </div>
                                        </div>

                                        <crate::components::github_availability::GithubAvailabilityPanel project_id=project_id />

                                        <crate::components::conversation_settings::ConversationSendSettings />

                                        <crate::components::resource_recovery::ResourceRecovery />

                                        <div class="flex items-center justify-between p-4 rounded-xl bg-white/5 border border-white/10">
                                            <div>
                                                <p class="font-medium text-white/90">"About SlashIt"</p>
                                                <p class="text-sm text-white/40 mt-1">"Version, build, and diagnostics for bug reports."</p>
                                            </div>
                                            <button
                                                data-testid="settings-about-open"
                                                on:click=move |_| show_about.set(true)
                                                class="shrink-0 px-3 py-2 rounded-lg bg-white/10 hover:bg-white/15 text-sm text-white/80"
                                            >
                                                "About SlashIt"
                                            </button>
                                        </div>
                                    </div>
                                }.into_any(),

                                SettingsTab::Repository => view! {
                                    <crate::components::RepositorySetup project_id=project_id.get() />
                                    <crate::components::build_integrations::BuildIntegrations project_id=project_id.get() />
                                }.into_any(),

                                SettingsTab::Storage => view! {
                                    <div class="space-y-10">
                                        <crate::components::DiskUsage />
                                        <crate::components::StorageSettings project_id=project_id.get() />
                                        <crate::components::OrphanReclaim project_id=project_id.get() />
                                    </div>
                                }.into_any(),

                                SettingsTab::Queue => view! {
                                    <crate::components::QueueSettings />
                                }.into_any(),

                                SettingsTab::Jujutsu => view! {
                                    <div class="space-y-6">
                                        <div>
                                            <h2 class="text-lg font-semibold text-white/90 mb-4">"Jujutsu (experimental)"</h2>
                                            <div class="space-y-4">
                                                {move || jj_load_error.get().map(|e| view! {
                                                    <div class="p-4 rounded-xl bg-red-500/10 border border-red-500/20" data-testid="experimental-jj-unavailable">
                                                        <p class="text-sm text-red-300">"The experimental Jujutsu setting is unavailable: its current value could not be loaded. "{e}</p>
                                                        <button class="mt-2 text-sm underline text-white/80" data-testid="experimental-jj-retry"
                                                            prop:disabled=move || jj_loading.get()
                                                            on:click=move |_| load_flags()>"Retry"</button>
                                                    </div>
                                                })}
                                                <div class="p-4 rounded-xl bg-amber-500/10 border border-amber-500/20"
                                                    style:display=move || if jj_setting_panel(jj_load_error.get().as_deref()) == JjSettingPanel::Toggle { "block" } else { "none" }>
                                                    <label class="flex items-start gap-3 cursor-pointer">
                                                        <input type="checkbox" data-testid="experimental-jj-toggle"
                                                            prop:checked=move || jj_enabled.get()
                                                            prop:disabled=move || jj_pending.get()
                                                            on:change=move |ev| {
                                                                let wanted = event_target_checked(&ev);
                                                                if jj_pending.get_untracked() {
                                                                    return;
                                                                }
                                                                jj_pending.set(true);
                                                                wasm_bindgen_futures::spawn_local(async move {
                                                                    let result = crate::services::feature_service::set_feature_flag(
                                                                        crate::services::feature_service::EXPERIMENTAL_JJ, wanted).await;
                                                                    jj_error.set(result.as_ref().err().cloned());
                                                                    // A failed or overridden write can still have
                                                                    // changed what is in force: show the backend's
                                                                    // value, not the requested one.
                                                                    let reported = match result {
                                                                        Ok(flags) => Ok(flags),
                                                                        Err(_) => crate::services::feature_service::get_feature_flags().await,
                                                                    };
                                                                    if let Ok(flags) = reported {
                                                                        jj_enabled.set(crate::services::feature_service::experimental_jj_from(&flags));
                                                                    }
                                                                    jj_pending.set(false);
                                                                });
                                                            } />
                                                        <span>
                                                            <span class="block font-medium text-white/90">"Experimental Jujutsu support"</span>
                                                            <span class="block text-sm text-white/60 mt-1">
                                                                "Git is the supported workflow. Jujutsu is experimental and off by default: while it is off, SlashIt never runs jj and refuses Jujutsu repositories without changing them. Applies immediately; it is also the feature flag "
                                                                <code class="text-xs font-mono">"experimental_jj"</code>
                                                                " (daemon: "
                                                                <code class="text-xs font-mono">"slashitd --feature experimental_jj=true"</code>
                                                                ")."
                                                            </span>
                                                        </span>
                                                    </label>
                                                    {move || jj_error.get().map(|e| view! { <p class="text-xs text-red-400 mt-2" data-testid="experimental-jj-error">{e}</p> })}
                                                </div>
                                            </div>
                                            <div class="space-y-4 mt-4" style:display=move || if jj_enabled.get() { "block" } else { "none" } data-testid="jj-config">
                                                <div class="p-4 rounded-xl bg-blue-500/10 border border-blue-500/20">
                                                    <p class="text-sm text-blue-300 font-medium mb-2">"User configuration"</p>
                                                    <p class="text-sm text-white/60">
                                                        "Jujutsu user configuration is managed via the jj CLI. To set your identity, run in a terminal:"
                                                    </p>
                                                    <div class="mt-3 space-y-1">
                                                        <code class="block text-xs text-white/80 bg-white/5 px-3 py-2 rounded-lg font-mono">
                                                            "jj config set --user user.name 'Your Name'"
                                                        </code>
                                                        <code class="block text-xs text-white/80 bg-white/5 px-3 py-2 rounded-lg font-mono">
                                                            "jj config set --user user.email 'you@example.com'"
                                                        </code>
                                                    </div>
                                                </div>
                                                <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                                                    <p class="font-medium text-white/90">"Git colocation"</p>
                                                    <p class="text-sm text-white/50 mt-1">
                                                        "Task Checkouts are Git worktrees, so a Jujutsu project needs a repository colocated with Git. SlashIt initializes new Jujutsu repositories colocated. For an existing repository that is not colocated, run "
                                                        <code class="text-xs font-mono">"jj git colocation enable"</code>
                                                        " in the project folder."
                                                    </p>
                                                </div>
                                            </div>
                                        </div>
                                    </div>
                                }.into_any(),

                                SettingsTab::Theme => view! {
                                    <div class="space-y-6">
                                        <div>
                                            <h2 class="text-lg font-semibold text-white/90 mb-4">"Appearance"</h2>
                                            <p class="text-sm text-white/50 mb-4">
                                                "SlashIt currently uses only its dark appearance. Light and system modes and color themes are not available yet, so no appearance choice is saved."
                                            </p>
                                            <div class="p-4 rounded-xl border border-white/10 bg-white/5 max-w-xs">
                                                <p class="font-medium text-white/90">"Dark"</p>
                                                <p class="text-xs text-white/50 mt-1">"Always use dark mode"</p>
                                            </div>
                                        </div>
                                    </div>
                                }.into_any(),

                                SettingsTab::Updates => view! {
                                    <UpdatesTab />
                                }.into_any(),

                            }
                        }}
                    </div>
                </div>
            </div>

            <crate::components::about_dialog::AboutSlashItDialog show=show_about />
        </div>
    }
}

/// Settings > Updates.
///
/// Reads the same `UpdaterContext` the floating notice does, so the two can
/// never contradict each other and a message here cannot survive the check that
/// disproved it: `run_check` clears the failure before every attempt.
/// The label a channel spelling is shown under.
fn channel_label(channel: &str) -> &'static str {
    match channel {
        CHANNEL_PRERELEASE => "Prerelease",
        CHANNEL_STABLE => "Stable",
        _ => "Unknown",
    }
}

#[component]
fn UpdatesTab() -> impl IntoView {
    let Some(ctx) = use_context::<UpdaterContext>() else {
        return view! {
            <div class="space-y-6">
                <h2 class="text-lg font-semibold text-white/90">"Application updates"</h2>
                <p class="text-sm text-red-300">
                    "Update state is unavailable in this window. Restart SlashIt; if it persists, this is a bug."
                </p>
            </div>
        }
        .into_any();
    };

    view! {
        <div class="space-y-6">
            <div>
                <h2 class="text-lg font-semibold text-white/90 mb-4">"Application updates"</h2>
                <div class="space-y-4">
                    <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                        <div class="flex items-start justify-between gap-4">
                            <div class="min-w-0">
                                <p class="text-xs uppercase tracking-wide text-white/40">"Current version"</p>
                                <p class="font-medium text-white/90 mt-1">
                                    // Never guess a version. "Unknown" is a real,
                                    // reportable answer; a fake number is not.
                                    {move || ctx.current_version().unwrap_or_else(|| "Unknown".to_string())}
                                </p>
                                {move || ctx.last_check.get().map(|ts| {
                                    let (shown, exact) = timestamp_label(&ts);
                                    view! {
                                        <p class="text-xs text-white/40 mt-2" title=exact>{format!("Last checked: {shown}")}</p>
                                    }
                                })}
                            </div>
                            {move || {
                                // No check button where the backend would refuse the
                                // check (feature flag off). A build that cannot
                                // install may still check; the reason shown below
                                // replaces only the install action.
                                if !ctx.can_check() {
                                    return ().into_any();
                                }
                                let busy = ctx.activity.get().busy();
                                let checking = ctx.activity.get() == UpdaterActivity::Checking;
                                view! {
                                    <button
                                        on:click=move |_| check_now(ctx)
                                        disabled=busy
                                        class="shrink-0 px-3 py-2 rounded-lg bg-white/10 hover:bg-white/15 text-sm text-white/80 disabled:opacity-50 disabled:cursor-not-allowed"
                                    >
                                        {if checking { "Checking..." } else { "Check for updates" }}
                                    </button>
                                }.into_any()
                            }}
                        </div>
                    </div>

                    // The installed build's own channel, and the channel the person
                    // selected for future updates. They are different facts: a
                    // Stable selection does not relabel a Prerelease build.
                    {move || {
                        let status = ctx.status.get();
                        let installed = status
                            .as_ref()
                            .map(|s| channel_label(&s.installed_channel))
                            .unwrap_or("Unknown");
                        let version = status
                            .as_ref()
                            .map(|s| s.current_version.clone())
                            .unwrap_or_else(|| "Unknown".to_string());
                        let selected = status.as_ref().map(|s| s.update_channel.clone()).unwrap_or_default();
                        let is_prerelease = selected == CHANNEL_PRERELEASE;
                        let busy = ctx.activity.get().busy();
                        view! {
                            <div class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-4">
                                <div>
                                    <p class="text-xs uppercase tracking-wide text-white/40">"Installed build"</p>
                                    <p class="font-medium text-white/90 mt-1">{format!("{version} · {installed}")}</p>
                                </div>
                                <fieldset class="space-y-2" disabled=busy>
                                    <legend class="text-xs uppercase tracking-wide text-white/40 mb-2">"Update channel"</legend>
                                    <label class="flex items-center gap-2 text-sm text-white/80">
                                        <input
                                            type="radio"
                                            name="update-channel"
                                            value=CHANNEL_STABLE
                                            prop:checked=!is_prerelease
                                            on:change=move |_| set_update_channel(ctx, CHANNEL_STABLE)
                                        />
                                        "Stable (default)"
                                    </label>
                                    <label class="flex items-center gap-2 text-sm text-white/80">
                                        <input
                                            type="radio"
                                            name="update-channel"
                                            value=CHANNEL_PRERELEASE
                                            prop:checked=is_prerelease
                                            on:change=move |_| set_update_channel(ctx, CHANNEL_PRERELEASE)
                                        />
                                        "Prerelease"
                                    </label>
                                </fieldset>
                                {is_prerelease.then(|| view! {
                                    <p class="text-xs text-amber-300">
                                        "Prerelease builds are early and may contain regressions. Stable releases are still offered when they are newer."
                                    </p>
                                })}
                            </div>
                        }
                    }}

                    // Unsupported or disabled: the reason replaces every action.
                    {move || ctx.blocked_reason().map(|reason| view! {
                        <div class="p-4 rounded-xl bg-white/5 border border-white/15">
                            <p class="font-medium text-white/80">"In-app updates are unavailable"</p>
                            <p class="text-sm text-white/50 mt-1">{reason}</p>
                        </div>
                    })}

                    {move || {
                        let Some(failure) = ctx.failure.get() else {
                            return ().into_any();
                        };
                        let headline = failure.kind.headline();
                        let hint = failure.kind.hint();
                        let detail = format!("{}: {}", failure.stage.label(), failure.detail);
                        view! {
                            <div class="p-4 rounded-xl bg-red-500/10 border border-red-500/30">
                                <p class="font-medium text-red-200">{headline}</p>
                                <p class="text-sm text-white/60 mt-1">{hint}</p>
                                <p class="text-xs text-white/35 mt-2 font-mono break-words">{detail}</p>
                            </div>
                        }.into_any()
                    }}

                    // A completed check that found nothing is a result worth
                    // stating; silence would read as "never checked".
                    {move || ctx.up_to_date().then(|| {
                        let channel = ctx
                            .status
                            .get()
                            .map(|s| channel_label(&s.update_channel))
                            .unwrap_or("selected");
                        view! {
                            <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                                <p class="text-sm text-white/70">
                                    {format!("No newer {channel} release is available. SlashIt is up to date.")}
                                </p>
                            </div>
                        }
                    })}

                    // Things the check noticed without failing, such as a newer
                    // release that has no installer manifest yet.
                    {move || {
                        let notices = ctx.notices.get();
                        (!notices.is_empty()).then(|| view! {
                            <div class="p-4 rounded-xl bg-white/5 border border-white/10">
                                <ul class="space-y-1 text-sm text-white/60 list-disc pl-5">
                                    {notices.into_iter().map(|notice| view! { <li>{notice}</li> }).collect_view()}
                                </ul>
                            </div>
                        })
                    }}

                    {move || {
                        match ctx.activity.get() {
                            UpdaterActivity::Downloading { downloaded, total } => {
                                let percent = total
                                    .filter(|t| *t > 0)
                                    .map(|t| ((downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0));
                                let detail = match (percent, total) {
                                    (Some(p), Some(t)) => format!(
                                        "{} of {} ({:.0}%)",
                                        format_bytes(downloaded),
                                        format_bytes(t),
                                        p
                                    ),
                                    _ => format!(
                                        "{} downloaded (total size not reported)",
                                        format_bytes(downloaded)
                                    ),
                                };
                                view! {
                                    <div class="p-4 rounded-xl bg-blue-500/10 border border-blue-500/30">
                                        <p class="font-medium text-blue-200">"Downloading update"</p>
                                        <p class="text-xs text-white/50 mt-1">{detail}</p>
                                        <div class="mt-3 h-1.5 rounded-full bg-white/10 overflow-hidden">
                                            {match percent {
                                                Some(p) => view! {
                                                    <div class="h-full rounded-full bg-blue-400 transition-all" style=format!("width: {p:.1}%")></div>
                                                }.into_any(),
                                                None => view! {
                                                    <div class="h-full w-1/3 rounded-full bg-blue-400 animate-pulse"></div>
                                                }.into_any(),
                                            }}
                                        </div>
                                        {ctx.stalled.get().then(|| view! {
                                            <div class="mt-3 flex items-center justify-between gap-3">
                                                <p class="text-xs text-amber-300">"No progress for a while. It may still be running."</p>
                                                <button
                                                    on:click=move |_| abandon_stalled(ctx)
                                                    class="shrink-0 px-2.5 py-1 rounded-lg text-xs text-white/70 hover:text-white/90 hover:bg-white/5"
                                                >
                                                    "Hide"
                                                </button>
                                            </div>
                                        })}
                                    </div>
                                }.into_any()
                            }
                            UpdaterActivity::Installing => view! {
                                <div class="p-4 rounded-xl bg-blue-500/10 border border-blue-500/30">
                                    <p class="font-medium text-blue-200">"Installing update"</p>
                                    <p class="text-xs text-white/50 mt-1">"SlashIt keeps running until you restart it."</p>
                                    {ctx.stalled.get().then(|| view! {
                                        <div class="mt-3 flex items-center justify-between gap-3">
                                            <p class="text-xs text-amber-300">"This is taking longer than expected."</p>
                                            <button
                                                on:click=move |_| abandon_stalled(ctx)
                                                class="shrink-0 px-2.5 py-1 rounded-lg text-xs text-white/70 hover:text-white/90 hover:bg-white/5"
                                            >
                                                "Hide"
                                            </button>
                                        </div>
                                    })}
                                </div>
                            }.into_any(),
                            UpdaterActivity::RestartRequired => view! {
                                <div class="p-4 rounded-xl bg-emerald-500/10 border border-emerald-500/30">
                                    <div class="flex items-center justify-between gap-4">
                                        <div class="min-w-0">
                                            <p class="font-medium text-emerald-200">"Restart to finish"</p>
                                            <p class="text-xs text-white/50 mt-1">
                                                "The update is installed but not running yet. Restarting closes every terminal and agent."
                                            </p>
                                        </div>
                                        <button
                                            on:click=move |_| request_restart(ctx)
                                            class="shrink-0 px-3 py-2 rounded-lg bg-emerald-500 text-black text-sm font-semibold hover:bg-emerald-400"
                                        >
                                            "Restart now"
                                        </button>
                                    </div>
                                </div>
                            }.into_any(),
                            UpdaterActivity::Restarting => view! {
                                <div class="p-4 rounded-xl bg-emerald-500/10 border border-emerald-500/30">
                                    <p class="font-medium text-emerald-200">"Restarting SlashIt..."</p>
                                </div>
                            }.into_any(),
                            UpdaterActivity::Idle | UpdaterActivity::Checking => ().into_any(),
                        }
                    }}

                    {move || {
                        // Hidden while an install is in flight so the page can
                        // never offer to start a second one.
                        if ctx.activity.get().busy() {
                            return ().into_any();
                        }
                        let Some(update) = ctx.available.get() else {
                            return ().into_any();
                        };
                        if !ctx.update_is_visible(&update.version) {
                            return ().into_any();
                        }
                        let blocked = ctx.blocked_reason();
                        let body = update.body.clone().unwrap_or_default();
                        view! {
                            <div class="p-4 rounded-xl bg-amber-500/10 border border-amber-500/30">
                                <div class="flex items-start justify-between gap-4 mb-3">
                                    <div class="min-w-0">
                                        <p class="font-semibold text-amber-200">
                                            {format!("SlashIt {} is available", update.version)}
                                        </p>
                                        <p class="text-xs text-white/50 mt-1">
                                            {format!("You are running {}.", update.current_version)}
                                        </p>
                                        {update.date.as_deref().map(timestamp_label).map(|(shown, exact)| view! {
                                            <p class="text-xs text-white/35 mt-1" title=exact>{format!("Released {shown}")}</p>
                                        })}
                                    </div>
                                    {match blocked {
                                        Some(reason) => view! {
                                            <p class="shrink-0 max-w-[16rem] text-xs text-amber-200/80 text-right">{reason}</p>
                                        }.into_any(),
                                        None => view! {
                                            <button
                                                on:click=move |_| start_install(ctx)
                                                class="shrink-0 px-3 py-2 rounded-lg bg-amber-500 text-black text-sm font-semibold hover:bg-amber-400"
                                            >
                                                "Download and install"
                                            </button>
                                        }.into_any(),
                                    }}
                                </div>
                                {(!body.is_empty()).then(|| view! {
                                    <div
                                        class="text-xs text-white/70 bg-black/30 rounded-lg px-3 py-2 max-h-64 overflow-auto prose prose-sm prose-invert max-w-none leading-relaxed prose-pre:my-2 prose-pre:bg-black/40 prose-pre:text-xs prose-code:text-xs prose-code:before:hidden prose-code:after:hidden prose-headings:my-2 prose-p:my-1 prose-ul:my-1 prose-ol:my-1 prose-li:my-0"
                                        inner_html=render_release_notes_markdown(&body)
                                    ></div>
                                })}
                            </div>
                        }.into_any()
                    }}
                </div>
            </div>
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_initial_feature_load_shows_unavailable_panel_not_a_toggle() {
        // The unchecked default is not the backend's value: with a load error
        // the toggle must not be presented, and the Retry panel is.
        let failed = Some("backend unreachable".to_string());
        assert_eq!(jj_setting_panel(failed.as_deref()), JjSettingPanel::Unavailable);
        assert_eq!(jj_setting_panel(None), JjSettingPanel::Toggle);
    }

    #[test]
    fn unavailable_panel_and_retry_are_rendered_from_the_load_error() {
        let src = include_str!("settings.rs");
        for needle in [
            "data-testid=\"experimental-jj-unavailable\"",
            "data-testid=\"experimental-jj-retry\"",
            "on:click=move |_| load_flags()",
            "jj_setting_panel(jj_load_error.get().as_deref()) == JjSettingPanel::Toggle",
        ] {
            assert!(src.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn project_tabs_are_hidden_outside_project_context() {
        let without = visible_tabs(false);

        assert!(!without.contains(&SettingsTab::Repository));
        assert!(!without.contains(&SettingsTab::Storage));
        assert!(
            without.contains(&SettingsTab::General),
            "application settings stay available"
        );
        assert!(visible_tabs(true).contains(&SettingsTab::Storage));
    }

    #[test]
    fn a_removed_project_moves_a_project_tab_to_general_and_keeps_other_tabs() {
        assert_eq!(
            tab_for_context(SettingsTab::Storage, false),
            SettingsTab::General
        );
        assert_eq!(
            tab_for_context(SettingsTab::Repository, false),
            SettingsTab::General
        );
        assert_eq!(
            tab_for_context(SettingsTab::Queue, false),
            SettingsTab::Queue
        );
        assert_eq!(
            tab_for_context(SettingsTab::Storage, true),
            SettingsTab::Storage,
            "a valid tab is preserved"
        );
    }
}
