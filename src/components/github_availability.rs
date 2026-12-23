// SPDX-License-Identifier: MPL-2.0
//! Whether GitHub actions can run here, and if not, which prerequisite is
//! missing. Shown in Settings and beside a GitHub action that failed.
//!
//! Local work never needs GitHub: this panel only explains. It installs
//! nothing and starts no sign-in. The install page opens in the browser (which
//! needs no `gh`), and "Check again" asks the backend again after the person
//! has fixed the prerequisite. When the Project is known its repository's
//! `origin` is classified too.

use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::models::github::{GithubAvailability, GithubPrerequisite};
use crate::services::github_service::check_github_availability;
use crate::services::{get_project_path, open_url_external};

#[component]
pub fn GithubAvailabilityPanel(
    /// The Project whose repository is classified; empty for the CLI alone.
    #[prop(into)]
    project_id: Signal<String>,
    /// Check the CLI alone, ignoring the Project's repository. For pages
    /// whose actions run `gh --repo` and never need the Project's `origin`.
    #[prop(optional)]
    cli_only: bool,
) -> impl IntoView {
    let availability = RwSignal::new(None::<Result<GithubAvailability, String>>);
    let checking = RwSignal::new(false);
    let open_error = RwSignal::new(None::<String>);

    let recheck = move || {
        // A check already running re-reads the Project when it finishes, so a
        // Project change during it is not dropped.
        if checking.get_untracked() {
            return;
        }
        checking.set(true);
        spawn_local(async move {
            loop {
                let requested = project_id.get_untracked();
                let path = if !checks_repository(cli_only, &requested) {
                    None
                } else {
                    get_project_path(requested.clone()).await.ok().flatten()
                };
                let answer = check_github_availability(path).await;
                let current = project_id.try_get_untracked();
                match current {
                    // The component is gone.
                    None => return,
                    // The Project changed meanwhile: this answer belongs to
                    // the old one. Check again for the latest.
                    Some(now) if !answer_is_current(&requested, &now) => continue,
                    Some(_) => {
                        availability.try_set(Some(answer));
                        checking.try_set(false);
                        return;
                    }
                }
            }
        });
    };
    Effect::new(move |previous: Option<String>| {
        let id = project_id.get();
        if previous.as_deref().is_some_and(|p| p != id) {
            availability.set(None);
        }
        recheck();
        id
    });

    view! {
        <div data-testid="github-availability" class="p-4 rounded-xl bg-white/5 border border-white/10 space-y-3">
            <div>
                <p class="font-medium text-white/90">"GitHub"</p>
                <p class="text-sm text-white/40 mt-1">
                    "Needed only for pull requests and issues. Projects, Tasks, Runs, conversations and local Git work without it."
                </p>
            </div>
            {move || match availability.get() {
                None => view! { <p class="text-sm text-white/50">"Checking…"</p> }.into_any(),
                Some(Err(e)) => view! {
                    <p data-testid="github-availability-state" role="alert" class="text-sm text-amber-300">
                        {format!("Could not check GitHub: {e}")}
                    </p>
                }.into_any(),
                Some(Ok(a)) => {
                    let ready = a.state == GithubPrerequisite::Ready;
                    let url = a.help_url.clone();
                    view! {
                        <div>
                            <p
                                data-testid="github-availability-state"
                                data-state=format!("{:?}", a.state)
                                class=if ready { "text-sm font-medium text-emerald-300" } else { "text-sm font-medium text-amber-300" }
                            >
                                {a.state.label()}
                            </p>
                            {(!ready).then(|| view! {
                                <p class="text-sm text-white/60 mt-1 whitespace-pre-wrap break-words">{a.message.clone()}</p>
                            })}
                            {url.map(|url| {
                                let target = url.clone();
                                view! {
                                    <button
                                        data-testid="github-availability-help"
                                        class="mt-2 text-sm text-blue-300 hover:text-blue-200 underline"
                                        on:click=move |_| {
                                            let target = target.clone();
                                            spawn_local(async move {
                                                match open_url_external(target).await {
                                                    Ok(()) => { open_error.try_set(None); }
                                                    Err(e) => { open_error.try_set(Some(format!("Could not open the page: {e}"))); }
                                                }
                                            });
                                        }
                                    >
                                        {format!("Open {url}")}
                                    </button>
                                }
                            })}
                        </div>
                    }.into_any()
                }
            }}
            {move || open_error.get().map(|e| view! { <p role="alert" class="text-sm text-red-300">{e}</p> })}
            <button
                data-testid="github-availability-recheck"
                disabled=move || checking.get()
                on:click=move |_| recheck()
                class="px-3 py-2 rounded-lg bg-white/10 hover:bg-white/15 text-sm text-white/80 disabled:opacity-50"
            >
                {move || if checking.get() { "Checking…" } else { "Check again" }}
            </button>
        </div>
    }
}

/// Whether the Project's repository takes part in the check.
fn checks_repository(cli_only: bool, project_id: &str) -> bool {
    !cli_only && !project_id.is_empty()
}

/// An answer may be shown only for the Project that is current now.
fn answer_is_current(requested: &str, current: &str) -> bool {
    requested == current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_only_never_reads_the_repository() {
        assert!(!checks_repository(true, "p1"));
        assert!(!checks_repository(false, ""));
        assert!(checks_repository(false, "p1"));
    }

    #[test]
    fn an_older_projects_answer_is_rejected() {
        assert!(answer_is_current("a", "a"));
        assert!(!answer_is_current("a", "b"));
    }
}
