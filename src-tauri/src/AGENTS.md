# AGENTS.md (src-tauri/src)

Backend source for Tauri v2. This folder contains all Rust backend code organized by domain.

## Module Structure

- **lib.rs** - App state definition, Tauri command registration, app entry point
- **main_window.rs** - The main window, built in `setup()` with the navigation boundary: only the application origin may navigate it, and new-window requests are refused. External links leave through the frontend's opener
- **main.rs** - Backend entry point. On Linux it first calls `rtprio_guard`, then `slashit_ui_lib::run()`
- **renderer_watch.rs** - Linux-only. On WebKitGTK's `web-process-terminated` it writes one bounded local `logs/renderer.jsonl` event (enums, counts and versions only) and reloads the WebView, once per application run; a later loss, or a frontend that has not mounted 30 seconds after the reload, shows a native notice instead. It never restarts or stops anything; see `docs/architecture/renderer-loss.md`
- **rtprio_guard.rs** - Linux-only, temporary startup guard for the WebKitGTK startup crash (the official AppImage bundles 2.50.4). It reads the loaded WebKitGTK version and, for versions before 2.54.1 and for unknown versions, lowers the soft `RLIMIT_RTPRIO` before the window opens. It leaves the limit alone for 2.54.1 and later. Only the GUI entry point calls it; `slashitd` and the CLI do not. Remove it once the official release is built with a WebKitGTK that does not need it and a CI-built artifact passes the startup matrix without it
- **commands/** - Tauri IPC command handlers organized by domain
- **domain/** - Shared domain models (Agent, Project, Repository, Session, Task, Workspace)
- **agents/** - Claude Code agent execution, and OpenCode Workers over ACP, which run under a pinned policy that allows reads, searches, edits and the shell, and denies everything else, including `external_directory` for file tools. The shell is not confined to the Task Checkout and runs as the host account. The policy is not an OS sandbox, and `read` follows a symbolic link inside the checkout to its target (see `agents/AGENTS.md` and the `agents/opencode_run.rs` module doc)
- **acp/** - Agent Communication Protocol implementation
- **session/** - Session management
- **config/** - Persistent storage using TOML files in system directories. Every Task board, configuration and Project Conversation write goes through `slashit_durable_fs` (temporary file, file sync, atomic replace, directory sync). Its guarantee is per file, not a transaction across files, Git or processes. A write that fails before the replacement leaves the file as it was (`WriteError::NotPublished`); one that fails after it leaves the new content visible but not confirmed durable (`WriteError::PublishedNotDurable`, `ConfigWriteError::PublishedNotDurable` for configuration-class files). Configuration-class callers must treat the second as neither "nothing was saved" nor committed: memory follows the visible file (`adopt_published`), no destructive step that depends on the change runs until `Storage::confirm_config_durable` succeeds (startup uses `reconfirm_config_durable` before it deletes for an absent Project), and the message says the durability is unconfirmed. A filesystem that cannot synchronize a directory (`DirectorySync::Unsupported`) is not a confirmation: ordinary saves succeed, but `confirm_config_durable`/`reconfirm_config_durable` return `ConfigWriteError::Unconfirmable`, so Project deletion and startup cleanup keep their records and delete nothing, and a legacy Task board is not retired. Task board writers hold the board in memory, so after `WriteError::PublishedNotDurable` they adopt what the file now holds (`config::storage::board_write_published`; `lifecycle::publish`, the delete path and the executor's stop path do) and still return an error that says the change is in place; leaving memory on the previous board would let the next save of any sibling write it back over the published change. Conversations are re-read from disk at the start of every request, so they need no adoption. State-location migration (`config/migration.rs`) deletes the source and the retired destination only after `slashit_durable_fs::sync_tree` on staging and `sync_directory` on the parent both confirm; otherwise it keeps them and warns. The previous release's board types refuse a key they do not know, so review-fix facts it lacks (`recovered_commits`, `fix_commit_recovered`, `fix_unproven_on_pr`, `fix_commit_off_branch`) are never written under their own names, and neither are the plan's `findings`: `config/fix_attribution.rs` stores them in fields that release has, with an unresolved-fix record that stops its Auto-push while a recovered commit is held, also one the branch has lost since, and that its Resolve refuses to clear, and restores them on load. The `slashit-ipc` crate's own writes (the TCP transport's credential in `crates/slashit-ipc/src/auth.rs`, and `IpcConfig::save`) are plain owner-only temp-file-and-rename IO outside this protocol: the token is regenerable, TCP is off by default, and `IpcConfig::save` has no production caller, so this sentence covers this crate's writes only.
- **worktree/** - Git worktrees, the only Task Checkout backend, committing a Task Checkout's changes, proving a commit reached a pull request's remote branch (`delivery`: an exact-commit ancestry check against the object ID that `origin`'s single push destination reports in that request, never a local ref, `FETCH_HEAD` or a clean tree, and read from the commit objects themselves, ignoring replace refs and grafts; its remote queries go through `remote_read`, which bounds them and ends their process tree when the owning operation is cancelled; a fix's recorded effect, everything that changed in the checkout during its agent's run, must still be in the remote branch as read when a reply is posted, and it means "attributed to that run", not "satisfies the review comment"; content Git does not diff as text is proven only by its exact blob, and Auto-push publishes no commit in which a fix it owes is not found), task diffs, restacking a task branch onto a new base, scanning for Task Checkouts and task branches no Task owns and reclaiming them one at a time on request, the base a task branch starts from (origin's default branch, else the project's local base, or only the local base when a person chose it over any remote), integrating a Task's approved commit into a local branch (`integration`: plan, compare-and-swap advance and crash observation in plumbing that never touches a working tree, index or the Task branch, except that a checked-out target is fast-forwarded by Git itself in the one checkout a person confirmed, after `inspect_checkout` proves it clean; shell-quoted manual commands; driven by `commands/integration.rs`), and a project's repository readiness and explicit setup (version control initialization, detecting origin's default branch)
- **queue/** - Task queue, admission, the disk-space start guard, the executor that launches agent runs, the CodeRabbit CLI call made during AI Review (`queue/coderabbit.rs`: `review --agent` NDJSON; a run that does not complete is recorded on the timeline, never read as no findings; paid usage credits are never authorized), and the tool calls a run keeps for its task's activity timeline. The executor's handle maps are the one live-run registry: `task_run` and `live_runs` answer whether SlashIt owns a run for a task and in which `AgentStatus` (starting, running, stopping), and `AgentEvent::RunState` announces every change. A task's persisted status never answers that question
- **pty/** - Terminal (PTY) sessions
- **build_integrations.rs** - Build integrations a project can turn on. The one today routes plain Cargo through mbx: its only record is `mr_boxington` on the Rust tool in the project's own mise configuration, read from the main checkout at every spawn. A Rust entry inherited from a parent directory is read, never copied or edited: changing it is refused, and mise template values are not parsed. That search skips the global files and stops at mise's ceiling. While it is on, `cargo_route` gives the mbx shim directory (else mise's wrapper directory) and the Claude runner, the OpenCode runner and the terminals put it first on PATH, again after shell startup files. A new kind of process that can build a project must apply it too. OpenCode's shell is re-routed through `BASH_ENV`. The settings refuse to turn it on when it could not take effect (mbx not declared to mise, no runnable shim or wrapper, a `target-dir` pinned inside the checkout, Windows, a terminal shell other than bash, zsh or fish). SlashIt never installs mise or mbx, and a route that later breaks is never a reason to refuse a run
- **pr_apply.rs** - The PR Comment Review Apply operation of each Task, owned by the backend so the dialog can close and reattach. In memory only; it admits nothing (the PR helper lease does)
- **coordinator_reads.rs** - Read-only, Project-scoped, bounded lookups the Project Coordinator can request: Tasks (inspect, list, activity, pull request), the Project, and pages of earlier Conversation messages (`inspect_conversation_history`, answered from the turn's in-memory Conversation); never persisted, never a mutation
- **conversation_context.rs** - The one pure, deterministic Context Builder for Coordinator provider invocations: a logical-character budget, stable field ceilings with markers, open proposals read from records, a bounded Task index, history omission signals, and a counts-only `ContextSnapshot`. Both Conversation assembly sites call it; see `docs/design/context-management.md`
- **coordinator_diagnostics.rs** - Content-free `[coordinator-context]`, `[coordinator-invocation]` and `[coordinator-turn]` log lines for each Coordinator turn: ids, counts, sizes, durations and enum values only. Pure formatters over the `ContextSnapshot` and the `drive` events; never message, prompt, projection, title or result text
- **conversation_actions.rs** - Human-gated Task operations proposed from a Project Conversation (create, edit): the proposal, the decision, and the recoverable write order that keeps a retried approval from repeating its effect. An approved `TaskMutation::EnqueueTask` is bound to the exact coding input the Human saw (`queue::prompt::task_input_digest`) and refuses to queue a Task edited since. Queueing records that input on the Task (`approved_execution`, scoped to its next run); the executor compares it in the write that records the run's start, hands the provider the prompt built from that same snapshot, and fails a changed Task closed (Error, reason shown, no run). The binding ends with that start, any move of the Task, or the refusal
- **pr_status.rs** - What GitHub last said about the pull requests linked to tasks: the one place `gh pr view` runs for a status (bounded by a timeout), and the in-memory cache the executor's poll, the refresh commands and the board share. Never persisted
- **storage_accounting/** - Read-only measurement of the disk SlashIt uses: which of it SlashIt owns, which is rebuildable, and how full the disk is. Never deletes anything
- **release_channel.rs** - The release channel a published version belongs to, read from `.github/release-channels.txt`. Std-only, because `build.rs` compiles it too: the build stamps the channel it was published on, and the application reports that, never the person's selected update channel. Plain `MAJOR.MINOR.PATCH` versions only
- **update_feed.rs** - Which published release the updater offers. Lists GitHub's releases (bounded pages, timeouts, no credentials, a five-minute cache), applies the channel rule, takes the highest semantic version newer than the running build, and never offers a draft, a release without its updater manifest asset, or a downgrade. Selection is pure; the plugin still verifies every payload's signature
- **ipc/** - Control channel server for the `slashit` CLI (see below)
- **portability/** - Portable Project export v1 (`ExportProject`), the read-only import preview (`PreviewImport`), and import apply (`ApplyImport`), which creates one inert Project and its Tasks with no Repository and no runtime authority. Apply stages the board, commits the Project to the configuration file, then publishes the board, and reverts the Project if the board cannot be published. The bundle is a versioned JSON file whose checksum covers only its payload, and it is not authentication. Export reads the live in-memory Project and Tasks under the Project gate and every Task lease, refuses any Task that may still run or holds unsettled lifecycle state, and never writes Conversations, credentials, local paths, or execution authority. Preview reads the file and the instance's memory only, never `Storage::load_config`, which can move a damaged config aside. See `docs/architecture/portable-project-export.md`.
- **bin/** - The `slashitd` daemon entry point

## AppState Pattern

Commands that need domain state receive `AppState` via Tauri's `manage()`
mechanism (see Managed state below for the one other registered type). State is
organized by domain: one field per feature area (`state.task`, `state.queue`,
`state.agent`, ...), plus shared services such as the event sink and the
resolved paths. The `AppState` struct in `lib.rs` is the authoritative
field list; do not copy it here.

Most per-domain state types are defined in their respective `commands/`
submodule.

## Tauri Commands

Commands are registered in `lib.rs` using `tauri::generate_handler!`. All commands must:
1. Accept parameters matching the frontend's `invoke()` call
2. Return `std::result::Result<T, E>` where E implements `serde::Serialize`
3. Follow the Managed state rule below: take `tauri::State<'_, AppState>` only when they need domain state, reach sub-state through an `AppState` field, and never request a subordinate state type; a command that needs no managed state takes no `tauri::State` parameter

## Tauri Commands Exposed

- `list_agent_requests`, `decide_agent_request` - What external agents asked a person to approve or authorize, and the person's decision, in `commands/agent_requests.rs`. Deciding has no IPC verb; see `docs/architecture/agent-review-delivery.md`
- `get_task_diff` - The patch of a Task's Git worktree against its base commit, in `commands/jj.rs`
- `get_task_diff_stat` - The diffstat of the same range, in `commands/jj.rs`. In Human Review both answer with the branch tip's content (the commit an approval records), not the checkout's
- `get_task_review_changes` - In Human Review: that tip, its diff, and the checkout's uncommitted edits as a separate diff against it, in `commands/jj.rs`. Answers nothing outside Human Review
- `inspect_task_publication` - Before Publish to PR: the candidate commit, with its diffs against its first parent, the latest recorded approval and the remote branch head, in `commands/pr/publication.rs`. `publish_task_to_pr` pushes with a compare-and-swap on that inspected remote head, fast-forward only, and refuses a moved one
- `list_task_board_diagnostics` - The Task boards the startup load could not read, with the Project each belongs to and whether it is loaded, in `commands/task_boards.rs`. Read from that load's record, never from disk

## Two front ends, one backend

The backend runs under the desktop app *and* under `slashitd`, the headless
daemon. Almost everything is shared. Only three things differ, and each is
behind an abstraction — code below the command layer must use the abstraction
rather than reaching for Tauri:

- **app_core.rs** — `app_core::build_state()` builds `AppState` from disk.
  Both entry points call it. It is `async`: hydration takes tokio locks, and
  a `blocking_write()` / `blocking_read()` panics on a runtime thread. Never
  reintroduce a blocking lock acquisition on a startup path.
- **events.rs** — `EventSink` replaces `AppHandle::emit`. The GUI installs
  `TauriEventSink`, the daemon installs `LoggingEventSink`, tests use
  `NullEventSink` or `RecordingEventSink`. `AppState::events()` returns the
  installed sink.
- **instance.rs** — `InstanceControl` covers showing the window and requesting
  a quit. The daemon's `DaemonControl::show_window` returns an error rather
  than pretending to succeed.
- **daemon.rs** / **bin/slashitd.rs** — the headless entry point. See
  `docs/architecture/daemon.md`.

Do not add a `tauri::AppHandle` field to anything in `queue/`, `agents/`,
`worktree/`, `session/`, `acp/`, `pty/manager.rs` or `config/`. Those
modules are Tauri-free and must stay that way, or the daemon stops building.

## The control channel

**ipc/** serves the `slashit` CLI over the transports in the `slashit-ipc`
crate: a Unix socket on Linux and macOS, a named pipe on Windows, and an
optional loopback-only TCP listener that is off by default and requires a
bearer token.

Treat it as a privileged interface. `IpcRequest::CreateTask` + `IpcRequest::MoveTask(in_progress)`
reaches the queue executor, which spawns an agent with full tool access, so it
is a code-execution channel. Verbs with that reach are marked by
`IpcRequest::spawns_agent()` and are denied to any peer the OS did not
authenticate. Read `docs/architecture/ipc-security.md` before changing
anything in `ipc/` or in `crates/slashit-ipc`.

## Managed state

`lib.rs` registers `AppState` as the root for domain state, and one other managed
type: `RestartRequested` (`lib.rs`, the `.manage(RestartRequested(...))` call),
which `updater_restart` requests to restart after an update. A command that needs
domain state requests **`tauri::State<'_, AppState>`** and reaches sub-state
through a field (`state.roadmap`, `state.task`, ...). A command must not request
a subordinate state type that `run()` does not register, such as
`tauri::State<'_, RoadmapState>`: it compiles and then fails at run time with
"state not managed", because Tauri resolves by `TypeId` against the managed map.
This has already happened once; do not reintroduce it. A command may request a
separately registered state type only when `run()` registers it and the command
names its owner, as `updater_restart` does. A command that needs no managed state
takes no `tauri::State` parameter; do not add an unused `AppState` parameter to
satisfy this rule.

## Paths

`config/paths.rs` is the single source of truth for every path. Do not call
`ProjectDirs::from(...)` anywhere else. The runtime directory (socket, PID
file) comes from `slashit_ipc::endpoint::runtime_dir()` so the server and the
diagnostics cannot disagree.

The identity triple `("com", "barradev", "slashit-app")` and the bundle
identifier `com.barradev.slashit-app` are **frozen**. They are user-data and OS
identity, not binary names — the GUI binary is `slashit-ui` and the daemon is
`slashitd`, and neither name may leak into a storage path.
