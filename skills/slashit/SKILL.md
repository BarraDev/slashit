---
name: slashit
description: Use when working with SlashIt, the desktop app that runs AI coding Tasks in Git worktrees, or when asked to list SlashIt projects or tasks, read a Task's record or runs, create a Task, queue a Task, or move a Task between columns with the `slashit` command-line client. Approvals, Request Changes decisions, pull request authorization and merges are made by a person in the SlashIt desktop app; this skill never makes them.
---

# SlashIt

SlashIt runs AI coding agents on Tasks. Each Task runs in its own isolated Git
worktree (its Task Checkout) inside one of the user's Projects. The `slashit`
command-line client talks to a running SlashIt instance, either the desktop app
or the headless `slashitd` daemon. This skill covers only what that client can
do.

## Before you rely on it

1. **Check that the client exists.** Run `slashit --help`. If the command is
   missing, the user has to install SlashIt first. Not every package includes
   the client: the `.deb` and `.rpm` packages do, while the AppImage, macOS and
   Windows installers do not. See
   <https://github.com/BarraDev/slashit/blob/main/docs/installation.md>.
2. **Check that an instance answers.** Run `slashit ping`. It makes one
   connection attempt and exits at once if nothing answers. If SlashIt is not
   running, tell the user to start the desktop app or `slashitd`. Do not guess
   at the state of Tasks you cannot read.
3. **A version number proves nothing about a verb.** Before relying on any verb,
   run `slashit <verb> --help` and make one read-only call, such as
   `slashit projects`.

## Endpoint

The client picks the instance endpoint in this order:

1. `--endpoint <ENDPOINT>` on the command line;
2. the `SLASHIT_IPC_ENDPOINT` environment variable;
3. the default local socket.

Endpoint forms: `unix:/path/to.sock`, `pipe:\\.\pipe\name`, `tcp:127.0.0.1:8731`.
Only `--wait` (with `--timeout`, default 30 seconds) polls for the instance to
appear. Pass `--json` to any verb for raw JSON.

## Verbs

| Verb | What it does |
|---|---|
| `slashit ping` | Reports which instance answers, and on which endpoint. |
| `slashit projects` | Lists Projects. |
| `slashit tasks [--project <PROJECT_ID>]` | Lists Tasks, optionally for one Project. |
| `slashit inspect <TASK_ID>` | Prints one Task's full record as JSON. Read-only. |
| `slashit runs <TASK_ID>` | Prints the Task's recent run evidence. Read-only; the amount is bounded by the instance. |
| `slashit create --project <PROJECT_ID> <TITLE> [--description <TEXT>] [--priority urgent\|high\|medium\|low] [--review-mode manual\|automatic]` | Creates a Task. An unrecognised priority is saved as `medium`, so pass one of the four values. |
| `slashit enqueue <TASK_ID>` | Adds a Task to the queue. SlashIt decides when it runs. A Task in Human Review cannot be queued from the command line. |
| `slashit move <TASK_ID> <STATUS>` | Moves a Task. `STATUS` is one of `backlog`, `queue`, `in_progress`, `ai_review`, `human_review`, `done`, `error`. Moving a Task in Human Review to `done` is refused. |

Identifiers and values:

- Use the **full Task UUID** in scripts and notes. `slashit --json tasks` prints
  full IDs; the table view shows short 8-character IDs. A unique hexadecimal
  prefix of at least 8 characters is also accepted and resolved against the
  instance's Task list. An ambiguous prefix is refused, and nothing is guessed.
- Enum values are lowercase `snake_case` (`in_progress`, `human_review`), both as
  arguments and in JSON. Do not use Rust-style `PascalCase` names (`InProgress`).

## Human decisions stay with a person

Approving a commit, Request Changes decisions, authorizing or opening a pull
request, and merging are decisions a person makes in the SlashIt desktop app.
The CLI has no verb that makes one of these decisions. Its `request`,
`request-changes` and `open-pr` verbs only file a request for a person, or act
on a request a person has already authorized. Never use any verb or option to
record, imitate or bypass a human decision. When a Task is waiting for one,
tell the user it needs a decision in the SlashIt desktop app, and stop.

## Local work and GitHub

SlashIt works with Git, and each Task Checkout is a Git worktree. Jujutsu
support is experimental and off by default, so none of the verbs above need it.
Features that touch GitHub or pull requests use the GitHub CLI (`gh`), which must
be installed and signed in. Local Git work does not need `gh`.
