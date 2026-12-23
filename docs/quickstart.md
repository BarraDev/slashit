# Quickstart: from install to your first Task

This guide takes you from an installed SlashIt to one Task that an agent has
run. It is for the experimental prerelease described in
[`installation.md`](installation.md). That page is the single authority for
versions, asset names, the verification the guide records and what has been
verified. This guide does not repeat them.

Each step is labelled:

- **[GUI]** needs the desktop app's window.
- **[CLI]** runs the `slashit` command in a terminal. It needs the CLI installed.
- **[SHELL]** is any other shell command, such as installing a package.

Steps marked **GUI gate** cannot be done from the CLI. Stop there until you have
done them in the desktop app.

## Which path to take

- **Desktop-first (no CLI needed).** Use the desktop app for everything. This works
  on every installer, including the AppImage, macOS and Windows, which do not
  include the CLI. Go to [Path A](#path-a-desktop-only).
- **CLI path.** Use the desktop app for the steps marked GUI, and `slashit` for
  the rest. You need the CLI, which the `.deb` and `.rpm` packages install. Go to
  [Path B](#path-b-with-the-cli).

Both paths need the desktop app or the daemon running, because the CLI talks to
a running instance.

## Path A: desktop only

Every step here is **[GUI]**.

1. Launch SlashIt. Follow [`installation.md`](installation.md) for your platform.
2. Click **Add project** in the project rail, choose **Open Folder** and select a
   local Git repository. Choose **Create Project** to start from a new folder.
3. Create a Task on the board for that Project.
4. A Task runs on a coding provider. A new Task uses Claude Code: install it and
   sign in before you run a Task (see step 6 of Path B).
   Then open the Task's card menu and choose **Add to Queue**, or open the Task Drawer
   and use **Start**. The Task then runs in its own Task Checkout.
5. Watch the Task. When the run finishes it moves to AI Review or Human Review.
6. Review it in the Task Drawer: read the diff, then approve or request changes.
   Opening a pull request needs `gh` (see step 6 of Path B).

Path A is complete when the Task has a finished run and you have made a review
decision in the Task Drawer.

## Path B: with the CLI

### 1. Install [SHELL]

Follow [`installation.md`](installation.md) for your platform. SlashIt needs
`git` on the machine. It does not need Jujutsu.

### 2. Validate the install [SHELL]

The command depends on which package you installed.

| You installed | Validate with | Notes |
|---|---|---|
| `.deb` or `.rpm` | `slashit --version` | These packages install the CLI at `/usr/bin/slashit`. |
| AppImage, macOS or Windows | Build the CLI from source, then `./target/release/slashit --version` | These installers do not include the CLI. Run `cargo build -p slashit --release` in a checkout of the repository. |

`slashit --version` prints `slashit` followed by the version. If the command is
not found, the CLI is not installed on this machine. Use [Path A](#path-a-desktop-only)
instead, or build the CLI as shown above. The validate step does not show that
the app itself launches. Launch the app to check that (see step 3).

After building, add `target/release` to your `PATH` or invoke
`./target/release/slashit` in the following commands (Windows:
`target\release\slashit.exe`).

### 3. Start the app or the daemon

Choose one.

- **[GUI]** Start the SlashIt desktop app. It runs the queue and the IPC server
  in its window.
- **[SHELL]** Start the headless daemon with `slashitd` in a terminal. It runs
  the queue and the IPC server with no window. If `slashitd` is not on your
  `PATH`, build it with `cargo build -p slashit-ui --bin slashitd --release`,
  then run `./target/release/slashitd`.
  [`installation.md`](installation.md) states which packages include it.
  Because the daemon has no window, review, approval and pull request steps need
  the desktop app (see step 8).

Only one instance can run at a time. Stop the daemon before starting the
desktop app, and quit the desktop app before restarting the daemon; the second
instance exits on startup.

### 4. Check that an instance answers [CLI]

```bash
slashit ping                      # reports which instance answered, and its endpoint
slashit daemon status             # reports whether a headless daemon is the one answering
```

If nothing is running, `slashit ping` prints
`Error: SlashIt is not running` and exits with status 1. Start the app or the
daemon, or use `--wait` to wait for it to start. The default wait is 30 seconds;
`--timeout SECONDS` changes it.

### 5. Open a local Git Project [GUI]

**GUI gate.** The CLI has no verb that creates a Project. Create one in the
desktop app.

1. Click **Add project** in the project rail.
2. Choose **Open Folder** and select a local Git repository. Choose **Create
   Project** to start from a new folder instead.

A Project created with `slashit import --apply` is not linked to a local
repository, so its Tasks cannot run until you link one in the desktop app.

Once the Project exists, list it from the CLI and keep its ID:

```bash
slashit projects                  # [CLI] the first column is the Project ID
```

### 6. Check provider availability

A Task runs on one coding provider. A new Task uses Claude Code. The `slashit`
CLI has no verb that sets a Task's provider, so choose OpenCode for a Task in
the desktop app's Task editor.

- **Claude Code (default).** SlashIt starts the `claude` program on your
  machine. Install Claude Code and sign in to it before you run a Task.
- **OpenCode.** SlashIt starts `opencode acp` and talks to it over the Agent
  Client Protocol. Install OpenCode and sign in to it before you choose it for a
  Task.
- **GitHub CLI (`gh`).** Only needed for GitHub Issues and pull request features,
  such as opening a pull request and reading its state or review comments. A Task
  can run without it.

List the models each provider offers:

```bash
slashit models                    # [CLI] add --provider claude or --provider opencode
```

This lists catalog entries only. SlashIt does not check provider authentication
from the command line, so a model in this list does not show that you can use it.

### 7. Create and queue a first Task [CLI]

```bash
slashit create --project PROJECT_ID "Add a short note to the README"
slashit tasks --project PROJECT_ID     # find the new Task's ID
slashit enqueue TASK_ID                # add the Task to the queue
slashit queue                          # show the queue
```

Replace `PROJECT_ID` with the Project ID from step 5. `create` takes an optional
`--description`, `--priority` and `--review-mode` (`manual` or `automatic`). The
default review mode is `automatic`. An automatic Task with no AI Reviewer model
does not start an AI Review. Its finished run waits in Human Review with that
skip recorded. Task arguments also accept a unique prefix of the ID. A prefix that
matches more than one Task is refused.

Follow the run:

```bash
slashit runs TASK_ID                   # recent execution evidence
slashit inspect TASK_ID                # the Task's full record as JSON
```

### 8. Review and deliver the change [GUI]

**GUI gate.** This is desktop only.

When the run finishes, the Task moves to AI Review or to Human Review. Open the
Task Drawer in the desktop app to:

- read the diff in the Task's own Task Checkout;
- approve or request changes;
- open the pull request (this needs `gh`, see step 6);
- triage PR review comments with the PR Comment Review assistant.

From the CLI you can read the review and delivery state, but you cannot approve
or publish:

```bash
slashit review TASK_ID                 # review state as JSON (read-only)
slashit delivery TASK_ID               # delivery state as JSON (read-only)
slashit pr-review TASK_ID              # PR Comment Review findings (read-only)
```

`slashit request` and `slashit request-changes` file a request only. A person
confirms it in the Task Drawer. `slashit delete` is refused: delete a Task from
the desktop app, which asks first.

## What this guide does not verify

- The install and launch steps on each platform. See
  [`installation.md`](installation.md) for what was and was not verified.
- An end-to-end run of a first Task on a real machine. The CLI verbs above are
  the ones named in `slashit --help` on this revision. The run itself is not
  recorded here.
- The provider sign-in steps for Claude Code and OpenCode.
