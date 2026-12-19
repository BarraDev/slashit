---
name: slashit
description: Use when working with SlashIt, the desktop app that runs AI coding Tasks against Git projects, or when asked to list SlashIt projects or tasks, read a task's record or runs, create a task, queue a task, or move a task between columns with the `slashit` command-line client. Approvals, Request Changes decisions, pull request authorization and merges are human decisions made in the SlashIt desktop app; this skill never makes them.
---

# SlashIt

SlashIt runs AI coding agents on Tasks, one Task per isolated Git worktree
(a Task Checkout), across one or more Projects. The `slashit` command-line
client talks to a running SlashIt instance (the desktop app or its headless
daemon). This skill covers only what that client can do.

## Check before you rely on a verb

A version number does not prove a verb exists. Before relying on one:

1. Run `slashit <verb> --help` and use what it prints.
2. Make one read-only call, such as `slashit ping`, and check the answer.

If `ping` reports that SlashIt is not running, stop and tell the user to start
the app or the daemon. Do not guess at the state of Tasks you cannot read.

## Connecting

The endpoint is chosen in this order:

1. `--endpoint <ENDPOINT>` on the command line;
2. the `SLASHIT_IPC_ENDPOINT` environment variable;
3. the default local socket.

Endpoint forms: `unix:/path/to.sock`, `pipe:\\.\pipe\name`, `tcp:127.0.0.1:8731`.

`ping` makes one connection attempt and exits at once when nothing answers.
Only `--wait` (with `--timeout`, default 30 seconds) polls for the instance to
appear. Pass `--json` to any verb for raw JSON.

## Read and coordinate verbs

| Verb | What it does |
|---|---|
| `slashit ping` | Reports which instance answers and on which endpoint. |
| `slashit projects` | Lists Projects. |
| `slashit tasks [--project <PROJECT_ID>]` | Lists Tasks, optionally for one Project. |
| `slashit inspect <TASK_ID>` | Prints one Task's full record as JSON. Read-only. |
| `slashit runs <TASK_ID>` | Prints the Task's recent run evidence. Read-only; the amount is bounded by the instance. |
| `slashit create --project <PROJECT_ID> <TITLE> [--description <TEXT>] [--priority urgent\|high\|medium\|low] [--review-mode manual\|automatic]` | Creates a Task. An unrecognised priority silently becomes `medium`, so pass one of the four values. |
| `slashit enqueue <TASK_ID>` | Adds a Task to the queue. SlashIt decides when it runs. |
| `slashit move <TASK_ID> <STATUS>` | Moves a Task. `STATUS` is one of `backlog`, `queue`, `in_progress`, `ai_review`, `human_review`, `done`, `error`. |

Notes on identifiers and values:

- Use the **full Task UUID** in scripts and notes. `slashit --json tasks` prints
  full IDs; the table view shows only short 8-character IDs. The client also
  accepts a unique hexadecimal prefix of at least 8 characters and resolves it
  against the instance's Task list. An ambiguous prefix is refused, and nothing
  is guessed.
- Enum values are lowercase `snake_case` (`in_progress`, `human_review`), both
  as arguments and in JSON. Do not use the Rust-style `PascalCase` names
  (`InProgress`).
- Tasks in Human Review cannot be queued from the command line, and moving one to
  `done` is refused. A person decides those Tasks in the desktop app.

## Human decisions stay with a person

Approving a commit, Request Changes decisions, authorizing or opening a pull
request, and merging are decisions a person makes in the SlashIt desktop app.
The `request`, `request-changes` and `open-pr` verbs only file a request for a
person or act on one a person has already authorized. Never use any verb or
option to record, imitate or bypass one of these decisions. When a Task needs
one, report to the user that it is waiting for a human decision, and stop.

## Local work and GitHub

SlashIt works with Git. Jujutsu support is experimental and off by default, so
the verbs above need no Jujutsu. Features that touch GitHub or pull requests use
the GitHub CLI (`gh`), which must be installed and signed in. Local Git work does
not need `gh`.

## Install

See [docs/installation.md](../../docs/installation.md) for installing SlashIt
and the `slashit` command. Per-tool steps for adding this skill are in
[README.md](README.md).
