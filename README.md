# SlashIt

<p align="center">
  <img src="logo.svg" alt="SlashIt logo" width="132" height="132">
</p>

<p align="center">
  <strong>Mission control for AI coding agents — from "here's a task" to "the PR is merged" without leaving the window.</strong>
</p>

<p align="center">
  <a href="https://github.com/BarraDev/slashit/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/BarraDev/slashit/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MPL-2.0" src="https://img.shields.io/badge/license-MPL--2.0-blue.svg"></a>
  <a href="https://github.com/BarraDev/slashit/releases"><img alt="GitHub release" src="https://img.shields.io/github/v/release/BarraDev/slashit?include_prereleases"></a>
  <a href="https://github.com/BarraDev/slashit/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/BarraDev/slashit"></a>
</p>

Delegating code to an AI agent works fine for one task. Doing it for five tasks across three repos, each in its own branch, with reviewer comments coming in on yesterday's PR, is where it falls apart.

SlashIt is a desktop app that turns that into a workflow you can actually run. Stage tasks on a Kanban board, hand each one to an agent in its own isolated Task Checkout, and queue several to run in parallel. Keep a terminal — or several — open next to each one for when you want to take over. When the agent comes back with a draft, review the diff, open a PR, and — when reviewers leave comments — triage them one by one, let the agent propose Fix / Skip / Question per comment, apply the approved fixes, and reply back on the PR without ever opening GitHub.

It's built for people who've already outgrown a single terminal tab and a stack of disposable branches.

## What you can do with it

**Plan and dispatch work**
- Kanban board across Backlog, Error, Queue, In Progress, AI Review, Human Review, PR Open, and Done — per project, fully local.
- Pull issues in from GitHub or Jira instead of retyping them.
- Drop a card into the queue and an agent picks it up; configurable concurrency keeps things sane.

**Run many things at once**
- Every task gets its own Task Checkout — today, a real Git worktree on its own branch — so parallel agents never trample each other and you can keep reviewing one change while another keeps cooking.
- Each Task Checkout has its own set of PTY-backed terminals — split them, group them by task, drop into one when you need to take over.
- A persistent session model is the long-term goal: close the window, the agents and terminals keep running in the background, reattach later and pick up exactly where you left off (think `tmux`, but for whole AI workflows).

**Coordinate related projects in a Workspace** *(in progress)*
- A Workspace is meant to bring several related projects under one context — useful when your work spans, say, a backend repo, a frontend repo, and a shared library. Each project belongs to at most one Workspace.
- A Workspace has its own root folder. The engine is ready to start a member project's task agent from that folder, so instructions and agent memory kept there are defined once and shared by every project in the Workspace, instead of being scattered as `.claude/`, `.codex/`, etc. across every project repo.
- Tasks still execute in their own Task Checkouts; the Workspace adds shared context, not shared mutable state.
- Each Task's diff, review, commit and pull request cover only its own Task Checkout. Edits an agent makes elsewhere in the Workspace are not included in that Task's delivery.
- You can attach a project to a Workspace, and detach it, from the Workspaces page. Not yet available, but planned: Workspace-wide defaults, an overview across its projects, and coordinated multi-project changes. See [`docs/architecture/product-model.md`](docs/architecture/product-model.md).

**Close the loop on PRs**
- Open pull requests directly from a finished task.
- The PR review assistant pulls every reviewer comment, asks the agent for a per-comment recommendation, lets you edit the reasoning and the proposed change, then applies approved fixes in one pass and posts replies back on the PR.

**Stay in flow**
- Works with whatever version-control setup you already have — Git is the supported workflow. [Jujutsu](https://github.com/jj-vcs/jj) (`jj`) support is experimental and off by default; opt in under Settings > Jujutsu (feature flag `experimental_jj`, or start the daemon with `slashitd --feature experimental_jj=true`; `slashit features` only shows the state). With it off, SlashIt never runs `jj` and refuses a Jujutsu repository without changing it.
- A `slashit` CLI controls the running app from any terminal — handy for shell scripts and for other agents to talk to. The `.deb` and `.rpm` packages include it; elsewhere, build it from source.
- System tray keeps agents and terminals alive when the window closes, and a headless `slashitd` keeps them running with no window at all — see [`docs/architecture/daemon.md`](docs/architecture/daemon.md).
- Updates are downloaded from GitHub Releases and verified against a signing key before they are applied. The installers themselves are not yet code-signed by Windows or Apple, so the first launch of a fresh install shows an OS warning — see [`docs/releasing.md`](docs/releasing.md).

## Screenshots

### PR review assistant

Triage every reviewer comment on a pull request, decide Fix / Skip / Question per item, edit the agent's reasoning and proposed change inline, then apply all approved fixes in one pass with optional auto-push. Apply never comments on the PR: each proposed reply is shown with its exact text, and only the replies you select are posted. A task still awaiting its Human Review decision keeps its fixes in the local branch until its changes are approved.

<p align="center">
  <img src="docs/assets/screenshots/pr-comment-review.png" alt="SlashIt PR Comment Review modal: per-comment Fix/Skip/Question dropdown, editable reasoning and proposed change, footer toggles for auto-push, auto-reply, and only-new filter, plus Re-discuss / Re-analyze / Apply actions" width="900">
</p>

### Task flow overview

The board below follows tasks from the queue through review to done. Parts of the app are still being polished.

<p align="center">
  <img src="docs/assets/screenshots/dashboard-kanban.png" alt="SlashIt Kanban board showing tasks moving from Queue through In Progress, AI Review, Human Review and PR Open to Done, with progress bars, priority labels and a linked pull request" width="900">
</p>

## Status and Roadmap

SlashIt is currently pre-1.0 software. The core app, CLI, IPC server, headless daemon, queue, terminals, updater and CI/release workflows are in place. Experimental prereleases are published on the [Releases page](https://github.com/BarraDev/slashit/releases). They are not production-ready, and each installation guide states what was verified for it.

Near-term roadmap:

- Publish experimental prereleases, each with its known limitations stated in [`CHANGELOG.md`](CHANGELOG.md) and [`docs/installation.md`](docs/installation.md). The procedure is written down in [`docs/releasing.md`](docs/releasing.md).
- Code-sign the installers, so a first launch stops triggering SmartScreen and Gatekeeper warnings.
- Cargo workspace layout cleanup (the root crate is both a package and a workspace).
- Continue hardening queue execution, agent recovery, and cross-platform packaging.

## Built with

Rust end to end — a [Leptos](https://leptos.dev/) 0.8 frontend compiled to WASM, a [Tauri](https://tauri.app/) v2 backend on the tokio runtime, and a standalone CLI that talks to the running app over JSON-lines on a per-user Unix domain socket (Linux, macOS) or a named pipe (Windows) — exact locations and access control in [`docs/architecture/ipc-security.md`](docs/architecture/ipc-security.md). Module-level layout is documented in [`AGENTS.md`](AGENTS.md).

## Installation

### Install with your AI coding agent

Paste this into Codex, Claude Code, OpenCode or another coding agent on the machine where you want SlashIt:

```text
Install SlashIt on this machine from its public repository, https://github.com/BarraDev/slashit.

1. Read the installation guide, https://github.com/BarraDev/slashit/blob/main/docs/installation.md. It is the single authority for versions, asset names and what has been verified, including the verification the guide records. Do not rely on any version number or hash I give you; use the ones in that guide.
2. Identify my operating system and CPU architecture, and choose the matching installer from the guide's table.
3. Download that installer from the GitHub Releases page, and check its file name against the guide. The guide records no installer checksums; if I ask for verification, say so.
4. Before any system-wide change (installing a package, running sudo, changing system or security settings, or installing build tools), show me the exact command and wait for my confirmation.
5. After installing, verify it. If the `slashit` CLI is in the package, run `slashit --version`. If it is not, say so and offer to build it from source with `cargo build -p slashit --release`.
6. Explain the optional dependencies. `git` is required. Claude Code or OpenCode is needed to run a Task. The GitHub CLI `gh` is only needed for GitHub Issues and pull request features. Ask before installing any of them.
7. Then help me with first use by following https://github.com/BarraDev/slashit/blob/main/docs/quickstart.md. Start with the desktop app, and tell me which steps need me to act in its window.

Do not invent steps that the guide does not state. Tell me what you could not verify.
```

### Pre-built Binaries

Experimental prereleases are published to [GitHub Releases](https://github.com/BarraDev/slashit/releases). The current installation guide, [`docs/installation.md`](docs/installation.md), names each installer, what was verified for it, and its known limitations. If SlashIt is already installed, follow the backup procedure in [`docs/installation.md`](docs/installation.md) (Your data) before installing. The Linux artifacts are x86-64; ARM Linux needs a [source build](#build-from-source). To build from source instead, see [build from source](#build-from-source).

Copy the line for your platform. Replace `<version>` with the version named in [`docs/installation.md`](docs/installation.md), and download the file from the Releases page first:

```bash
# Debian / Ubuntu
sudo apt install ./SlashIt_<version>_amd64.deb
# Fedora / RHEL-like
sudo dnf install ./SlashIt-<version>-1.x86_64.rpm
# Linux AppImage
chmod +x SlashIt_<version>_amd64.AppImage && ./SlashIt_<version>_amd64.AppImage
# macOS: open SlashIt_<version>_aarch64.dmg (Apple silicon) or SlashIt_<version>_x64.dmg (Intel)
# Windows: run SlashIt_<version>_x64-setup.exe or SlashIt_<version>_x64_en-US.msi
```

Then follow [`docs/quickstart.md`](docs/quickstart.md) to validate the install and run a first Task.

| Platform | Format |
|----------|--------|
| Linux | `.AppImage`, `.deb`, `.rpm` |
| macOS | `.dmg` |
| Windows | `.msi`, `.exe` |

The `.deb` and `.rpm` packages install the `slashit` CLI at `/usr/bin/slashit`. The AppImage, macOS and Windows installers do not include it; build it with `cargo build -p slashit --release` (see [Build from Source](#build-from-source)). Whether a package also contains the `slashitd` daemon is stated in [`docs/installation.md`](docs/installation.md); if it is not there, build it with `cargo build -p slashit-ui --bin slashitd --release`.

Installers are not code-signed yet, so the first launch will show a SmartScreen or Gatekeeper warning. [`docs/releasing.md`](docs/releasing.md) explains exactly what is and is not signed.

### Build from Source

**Prerequisites:**

- Rust through [rustup](https://rustup.rs/); `rust-toolchain.toml` pins the version
- [Trunk](https://trunkrs.dev/) (`cargo install trunk`)
- `clippy` and `rustfmt` components (`rustup component add clippy rustfmt`)
- `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown`)
- System dependencies (Linux): `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`

```bash
# Clone the repository
git clone https://github.com/BarraDev/slashit.git
cd slashit

# Development mode (recommended)
./dev.sh

# Or manually
NO_AT_BRIDGE=1 cargo tauri dev

# Production build
cargo tauri build

# Build CLI only
cargo build -p slashit --release

# Build the headless daemon only
cargo build -p slashit-ui --bin slashitd --release
```

On non-GNOME Linux desktops such as i3 or sway, `NO_AT_BRIDGE=1` prevents a known WebKitGTK AT-SPI accessibility bridge crash.

## CLI Usage

The `slashit` CLI lets you control the running app from any terminal:

```bash
slashit status                              # App status overview
slashit projects                            # List projects
slashit tasks [--project ID]                # List tasks
slashit runs TASK_ID                        # Show one Task's recent execution evidence
slashit review TASK_ID                      # Review state as JSON
slashit delivery TASK_ID                    # Delivery state as JSON
slashit pr-review TASK_ID [--markdown FILE] # PR Comment Review findings (read-only; --json for all fields)
slashit request TASK_ID approve --commit SHA --actor NAME   # Ask a person (or: open-pr, request-changes --feedback TEXT)
slashit request-changes TASK_ID --feedback TEXT            # Propose changes; a person confirms in the Task Drawer
slashit open-pr TASK_ID --request ID --actor NAME           # Use a person's authorization once
slashit create --project ID "Task title"    # Create task
slashit move TASK_ID queue                  # Move task to status
slashit edit TASK_ID --title "New title"    # Edit task
slashit models [--provider claude|opencode] [--refresh]   # List provider models (catalog only, auth not checked)
slashit set-model TASK_ID MODEL             # Set the model a Task's runs use
slashit set-reviewer-model TASK_ID MODEL    # Set the AI Reviewer model (empty clears it)
slashit set-review-mode TASK_ID manual      # Set how finished runs are reviewed (automatic needs a reviewer)
slashit set-dependencies TASK_ID DEP_TASK   # Set or clear a structured dependency
slashit delete TASK_ID                      # Refused: delete from the desktop app, which asks first
slashit queue                               # Queue status
slashit enqueue TASK_ID                     # Add task to queue
slashit terminals                           # List active terminals
slashit show                                # Bring window to front
```

Add `--json` to any command for machine-readable output. Use `--wait` to wait for the app to start.

## Configuration

Configuration is stored in your system config directory:

- Linux: `~/.config/slashit-app/`
- macOS: `~/Library/Application Support/com.barradev.slashit-app/`
- Windows: `%APPDATA%\barradev\slashit-app\config\`

### Your project stays clean

SlashIt writes nothing inside your working tree unless you ask it to. Boards,
worktrees, terminal history and logs all live outside the project by default.

Per project, under **Settings → Storage**, you can choose where the board is
kept:

| Choice | Where | Use it when |
|---|---|---|
| Outside the project *(default)* | `<data_dir>/projects/<project-key>/<project-id>/` | You want the repository untouched |
| Inside the project | `<repo>/.slashit/<project-id>/` | You want the board committed and shared with your team |
| Detect automatically | `.slashit/` if it already exists and has content, otherwise outside | Upgrading, or moving between machines |

The inside-the-project board is ordinary files in your repository. Its
`tasks.toml` records Task titles, descriptions, review decisions and activity,
and SlashIt does not ignore `.slashit/` for you. Add it to `.gitignore` if the
board should stay local, or commit it knowingly.

Switching between them previews the move first — how many files, how large, and
any conflicts — and nothing is moved until you confirm. Your API keys, terminal
scrollback and logs are never part of that choice; they always stay outside the
project.

Worktrees are created under `<data_dir>/worktrees/`, not as siblings of your
repository, and a task's branch starts from `origin`'s default branch, not
from whatever you have checked out. Worktrees other tools already created for
a task's branch are used where they are.

Full details in [`docs/architecture/state-locations.md`](docs/architecture/state-locations.md).

## Development

Useful local checks:

```bash
cargo fmt --check
cargo clippy -p slashit-ui -p slashit -p slashit-ipc -- -D warnings
cargo test -p slashit-ui -p slashit-ipc
trunk build
```

Cutting a release is a separate procedure — version bump locations, the version grammar the Windows installer accepts, and the draft-then-publish step are all written down in [`docs/releasing.md`](docs/releasing.md).

This repository uses Jujutsu (`jj`) as the primary version-control workflow with a colocated Git repository for GitHub compatibility. Plain Git contributions are welcome.

To generate platform icons after updating `logo.svg`, run:

```bash
cargo tauri icon logo.svg
```

## Contributing

Contributions are welcome. Bugs, feature requests and open work are tracked in the [issue tracker](https://github.com/BarraDev/slashit/issues). Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request; it explains how to link pull requests to issues.

Security vulnerabilities should be reported privately; see [SECURITY.md](SECURITY.md).

## Sponsors

<a href="https://coderabbit.ai">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/coderabbit-dark.png">
    <img src="docs/assets/coderabbit-light.png" alt="CodeRabbit" width="180">
  </picture>
</a>

CodeRabbit is our code review sponsor. It gives this project higher review limits for its AI pull request reviews.

Thank you, CodeRabbit, for sponsoring SlashIt and increasing our review limits.

## License

SlashIt is licensed under the [Mozilla Public License 2.0](LICENSE). The history of the change from Apache-2.0 is in [LICENSE-HISTORY.md](LICENSE-HISTORY.md).
