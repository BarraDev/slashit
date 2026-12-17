# IPC security model

SlashIt exposes a control channel so the `slashit` CLI, and any daemon, can
drive a running instance. This document states what that channel can do, what
protects it, and what would have to exist before it could accept a connection
from another machine.

The short version: **the IPC channel is a code-execution channel**. Local
transports are protected by the operating system, TCP is off by default and
authenticated when on, and remote access is refused rather than shipped weak.

## Layers

The crate is split so that adding a transport never means touching a command,
and changing a command never means touching a platform:

| Layer | Module | Responsibility |
|---|---|---|
| Protocol | `protocol.rs` | the command set, the envelope, versioning |
| Framing | `framing.rs` | one newline-delimited JSON value, size-bounded |
| Transport | `transport/` | moving bytes, and what the OS proves about the peer |
| Authentication | `auth.rs` | bearer tokens for transports the OS does not control |
| Configuration | `config.rs` | which listeners exist, where clients look |
| Endpoint | `endpoint.rs` | platform-native addresses, bind-address policy |

## Transports

| Platform | Local transport | Peer identity established by |
|---|---|---|
| Linux, macOS | Unix domain socket at `$XDG_RUNTIME_DIR/slashit-app/slashit.sock` | the 0700 directory containing it |
| Windows | named pipe `\\.\pipe\slashit-<user>` | an explicit owner-only DACL (current user SID + `LocalSystem`); remote clients rejected |
| any | loopback TCP, **off by default** | nothing — a bearer token is required |

When `XDG_RUNTIME_DIR` is unset (normal on macOS and Windows) the fallback is
`<tmp>/slashit-<uid>`, never a fixed unqualified name: `/tmp` is world-writable
and shared between users, so a predictable path there can be pre-created or
squatted by another local user.

`endpoint::runtime_dir()` is the single source of truth for that directory.
`AppPaths` defers to it rather than deriving its own, because the two
disagreeing is not cosmetic — the server would bind one path while the PID file
and every diagnostic pointed at another.

### Why the directory, not the socket

Permissions on a socket file can only be applied *after* `bind()` returns,
which leaves a window in which the socket exists at its final path with the
process umask. A 0700 parent closes that window because no other user can
traverse into it. The 0600 on the socket itself is belt and braces for the case
where the directory is ever relaxed.

### Endpoint ownership

A socket left behind by a crash must be cleared, but one belonging to a live
instance must not: removing it and rebinding silently steals every subsequent
client connection from the running app. Connecting is the only reliable
liveness test — a bound socket accepts, an orphaned inode refuses. On Windows
the equivalent is `first_pipe_instance(true)`, which fails if another process
already owns the name.

This mattered less when only the GUI could bind. With a daemon it is routine
for two instances to be started, so the check is load-bearing.

## What a client can do

Most verbs are read-only. Four are not (these are the verbs
`IpcRequest::spawns_agent()` reports), and together they are a full
code-execution primitive:

```text
CreateTask  { project_id, title, description, ... }
MoveTask    { task_id, status: "in_progress" }
EnqueueTask { task_id }
EditTask    { task_id, title, description, ... }
```

Moving a task into `in_progress` reaches the queue executor, which creates a
worktree and spawns the configured agent with the task's attacker-controlled
description as its prompt. EditTask can rewrite that title and description
on a task that is already queued or in progress. Editing a queued task
changes the prompt of its first run; editing an in-progress task does not
change the run already executing, only a later run (a retry, a review or fix
pass, or a restart after hydration requeues it). A Claude Code agent is spawned
with `--permission-mode auto`, with no `--tools` restriction, and never with
`--dangerously-skip-permissions`. An OpenCode agent runs `opencode acp` under
its own permission policy and receives none of Claude's CLI flags (see
`src-tauri/src/agents/AGENTS.md`).

A Task in Human Review is not moved by the control channel. `MoveTask` to any
other status and `EnqueueTask` are refused for it, and nothing is written. Each
of those leaves Human Review only through a decision the application records
(approving the changes, requesting changes, closing the Task, or the desktop's
own queue action), so a typed command cannot discard a pending decision or reach
Done through Queue. This is a refusal of these verbs, not an authorization
boundary: the control channel does not distinguish a person from an agent that
runs as the same OS user, and it does not gate the desktop's own actions.

`OpenPr` publishes a branch, but only the one commit a person authorized, once
([agent-review-delivery.md](agent-review-delivery.md)). It is not an
agent-spawning verb.

Other verbs change state without running anything: `SetTaskModel`,
`SetTaskReviewerModel`, `SetTaskReviewMode` and `SetTaskDependencies` edit what
a Task's *next* run is started with (`task.model`, `reviewer_model`,
`review_mode`, `dependencies`). `ListRuntimeModels` reads the model catalog
(`agents::model_catalog`) and changes nothing; with `refresh` it runs
`opencode models` again, and it checks no provider authentication. They are classified
as mutating — they are audited and refused while the instance shuts down — but
the question "does this run an agent?" is what `spawns_agent()` answers, and
they do not reach it: a Task whose runs are unresolved refuses the write with
the same refusal the desktop gives, an unknown model identifier is refused
rather than substituted, and a dependency cycle or a Task that holds a checkout
is refused with nothing written. These writes go through the desktop command's
own handlers rather than a second copy of the rules.

There is no sandbox between "wrote a string into a task description" and
"arbitrary command execution in a checkout of your repository". These verbs are
marked in the protocol by `IpcRequest::spawns_agent()`, and the classification
is tested so a new verb cannot quietly join them unnoticed.

That is acceptable for a local, owner-only endpoint: an attacker who can
already write to a 0700 directory owned by you can equally run the command at a
shell. It is not acceptable for anything reachable over a network.

## Authentication and authorization

Two questions, answered in order, for every request:

1. **Did the OS establish who this is?** A Unix socket or a named pipe gives
   `TransportAuth::OsVerifiedOwner`. TCP gives `RequiresToken`, and the request
   is refused unless the envelope carries a token matching the one stored in
   `credentials.toml` (mode 0600). The comparison is constant-time; a
   byte-by-byte compare that returns early leaks the matching prefix length
   through timing.

2. **Is this peer allowed this verb?** A peer that is not OS-verified is denied
   every verb that `needs_verified_peer()` reports, regardless of a valid token.
   That is every `spawns_agent()` verb, `ApplyImport` (it creates Tasks), and
   `PreviewImport` (it reads a file at a path the client names, so its refusal
   happens before the file is opened), and `ExportProject` (it writes a new file
   at a path the client names, so its refusal happens before the destination is
   opened or created). A loopback TCP client can read status and the other
   read-only verbs; it cannot cause code to run, create Tasks, make the instance
   read a file it names, or make it write one.

   No remote export contract exists. The CLI and Tauri reach the local endpoint,
   which is OS-verified, so both keep working. Export over TCP is refused with
   the same message as the other gated verbs, even with a valid token.

`RequestOperation` and `OpenPr` need a verified peer too: one puts a decision in
front of a person and the other publishes. Neither records a decision, and no
verb does; see [agent-review-delivery.md](agent-review-delivery.md).

Every mutating request is written to an audit line with the verb, the endpoint
and whether the peer was OS-verified. Payloads are never logged — task
descriptions are user data — and neither is the token.

## TCP

Off by default. When enabled in `ipc.toml` it binds loopback only:

```toml
[tcp]
enabled = false
address = "127.0.0.1"
port = 8731
allow_remote = false
```

`check_bind_address` refuses any non-loopback bind, including `0.0.0.0` and
`::`, before the listener is created, so a refused address is never briefly
live. Setting `allow_remote = true` does not make remote access work — the bind
is still refused. The option exists so the refusal can name the missing
security controls instead of the missing option.

## Remote access

Not implemented, deliberately. Shipping the current command set on a network
listener would be publishing a remote shell.

Before any off-loopback listener may be enabled, **all** of the following must
exist:

1. **Mutually authenticated transport.** TLS with client certificates, or an
   equivalent. Not "plaintext behind a VPN" — a VPN is a network boundary, not
   an authentication decision, and it fails open for anyone already inside it.
2. **A capability model.** Verbs separately grantable, with the agent-spawning
   verbs denied by default. The `spawns_agent()` classifier is the hook this
   would build on.
3. **Per-identity authorization.** Which projects a credential may touch, not
   just whether it may connect.
4. **Rate limiting and connection caps**, so a credential leak is not also a
   denial-of-service vector.
5. **An append-only audit log** of every mutating request with its
   authenticated identity, written outside any project directory. The current
   audit line is a start, not this.
6. **Explicit opt-in per listener**, with the bound address shown in the UI
   while it is live.

Anything less should be refused rather than shipped weak. A partial
implementation here is worse than none, because it looks like security.

## Protocol hardening

| Control | Implementation |
|---|---|
| Bounded requests | 1 MiB cap; an oversized request is reported as too large, not parsed as a truncated prefix |
| Framing | one newline-delimited JSON value per message, enforced in one place for every transport |
| Versioning | `IpcEnvelope.version`; a mismatch is an explicit message naming both versions |
| Legacy clients | a pre-envelope bare request gets a protocol-version message, not a serde error |
| Timeouts | a peer that connects and stalls cannot hold a connection open indefinitely |
| Malformed input | rejected with a clear message |
| Endpoint theft | refused; see endpoint ownership above |

## Remaining gaps

Real and currently accepted:

- **The audit log is a log line, not an append-only store.** Sufficient for a
  local channel; item 5 above for anything more.
- **Secrets remain reachable indirectly.** `AgentConfig::api_key` is not
  exposed by any IPC command, but a spawned agent inherits the environment, so
  code execution implies key access. This follows from the code-execution
  primitive rather than adding to it.

## Reporting

Security issues should go to the process in [`SECURITY.md`](../../SECURITY.md),
not to the public issue tracker.

## Task deletion is a Human decision

`DeleteTask` is still a verb, but the handler never deletes: it answers with a
refusal and changes nothing, so the CLI (`slashit delete`), a token-only TCP
peer and an agent cannot delete a Task. Deletion happens from the desktop (card
menu, Edit Task, bulk Delete), each of which asks first, and then calls
`lifecycle::delete`, which keeps every refusal (lease, running agent, unsafe
Checkout cleanup). Compatibility: `slashit delete TASK_ID` used to delete and now
exits with an error.
