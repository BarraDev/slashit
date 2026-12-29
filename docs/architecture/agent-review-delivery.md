# Agent review and delivery

An external agent can read a Task's review and delivery state, ask a person to
approve its changes, and, once a person authorizes it, open its pull request.
A person makes every approval and publication decision.

## Verbs

| CLI | IPC request | Effect |
|---|---|---|
| `slashit review <task>` | `GetReviewState` | reads decisions, approval coverage, branch commit, requests (JSON) |
| `slashit delivery <task>` | `GetDeliveryState` | reads the pull request, failures, requests to open one (JSON) |
| `slashit pr-review <task> [--markdown <file>]` | `GetPrCommentReview` | reads the PR Comment Review: findings, overrides, approvals, fix and reply evidence, and whether the analyzed head is current (JSON or Markdown) |
| `slashit request <task> approve\|open-pr\|request-changes --commit <sha> --actor <name> [--feedback <text>]` | `RequestOperation` | files a question for a person; `request-changes` requires `--feedback` |
| `slashit request-changes <task> --feedback <text>` | `RequestOperation` (`request_changes`) | a proposal only: shows the Task, candidate and pull request, then files a pending request. A person confirms or edits it in the Task Drawer; the CLI has no direct decision path, because a same-user IPC peer cannot be told from an agent |
| `slashit open-pr <task> --request <id> --actor <name>` | `OpenPr` | spends one authorization |

There is no verb that decides a request, and no `approve_task` over IPC.
`GetPrCommentReview` answers from the Task's stored review plan and one
time-limited `gh pr view` of the pull request's head: it never analyzes, starts
a fix agent, approves a finding, edits the plan or writes to GitHub. Its
`head_check.state` is `current` or `stale` (the remote head equals or differs
from `analyzed_head_oid`), `unavailable` (the read failed, or the Task links no
pull request or another one than the plan read) or `unknown` (no stored plan, or
one without an analyzed head). It is observed per read and never stored. Each finding
carries a `finding_id` derived from the stored plan (`<kind>:<comment id>`, or
`item:<position>` for a finding with no comment), so two reads of the same plan
name it alike. The Markdown export is written by the CLI process to a new file;
the instance writes nothing.
Merging and force pushes are not reachable this way.

### Request Changes

An agent's `request-changes` request carries proposed feedback and is bound like
the others (Task, full commit, current Human Review arrival). Filing it changes
no lifecycle state. It is eligible only while the Task is in Human Review with
no decision in the current arrival, so a published Task qualifies only after
Review again opened a fresh arrival. Asking again with the same text answers
with the open request; other text, or another agent, is refused. The drawer
shows the proposal in an editable box. Confirming sends the person's text
through the one `request_changes` workflow; the decision (with the confirmed
text, which may differ from the proposal) is written in the same board write
that queues the Task, so earlier approvals, Runs, publication records and the
pull request are untouched. Declining records a refusal and moves nothing. A
moved branch, a new arrival, expiry or a Task that left Human Review makes the
request unconfirmable. States: `pending`, `confirmed` (edited when the decision
text differs from the proposal), `refused`, `expired`, `invalidated`.

`slashit request-changes` files this same proposal; it is not a Human decision.
Same-user peer authentication and a terminal prompt cannot tell a person from
an agent running as the same user, so no IPC verb records a Human Request
Changes decision. The CLI reads the Task, names its current candidate and files
a pending request. Only the Task Drawer's confirmation (a person, in the
desktop app) sends the Task back. Limitation: the CLI cannot send a Task back
on its own, and the desktop app must be running to show the request.

## Mechanism

Operation-specific authorization, confirmed by a person, held by the instance.

1. The agent files a request. It is bound to one Task, one full commit ID, one
   operation and the Task's current Human Review arrival.
2. The Task drawer shows the Task, the commit, the intended action and the name
   the agent gave itself. The person approves or refuses.
3. For `approve`, the person's decision records the Human Review approval of
   that commit, in the same board write. The agent executes nothing. The
   Changes tab must have shown that commit's diff before the drawer offers
   approval; a diff still loading, or loaded behind another tab, does not count.
4. For `open-pr`, a person must already have approved exactly that commit. The
   decision authorizes one use within 10 minutes and publishes nothing.
5. `OpenPr` rechecks the binding and the branch, durably marks the request used,
   and only then runs the same delivery the desktop's Create PR runs, limited to
   the authorized commit.

No code or token is given to the agent. The request ID only names a record, and
the record names the only thing it can be used for, so there is nothing to copy,
replay or move to another Task, commit or operation.

| Property | Rule |
|---|---|
| Expiry | a request waits 30 minutes; an authorization lasts 10. Repeating a decision does not extend it |
| Single use | `used` is written before any effect. A failed or interrupted delivery needs a new request and a new decision |
| Moved branch | refused at decision and at use, and recorded; the branch returning to the commit does not revive the request |
| Changed Task | a different approved commit or an existing pull request invalidates it |
| Left Human Review | the write that moves the Task out retires every undecided request and unused authorization for good; coming back revives none |
| Outcome | `pr_opened`; `pr_unsettled` (the pull request exists, recording it failed); `unconfirmed` (a push was started, no pull request confirmed); `failed` (nothing was pushed). Only the first is an `ok` reply |
| Durability | a write that is in place but not confirmed durable says so. A consumption in that state publishes nothing |
| Restack | a delivery that would restack the branch (a landed parent) is refused, because it publishes another commit; a person opens that one |
| Retry | asking again for the same operation and commit under the same name returns the open request; one request per operation is open at a time; a refused one is not asked again |
| Restart | requests, decisions and uses are stored on the Task. A use with no outcome means the outcome is unknown |
| Headless | `slashitd` refuses to file requests: nobody can be shown them |

The audit record keeps the requesting name, the person's decision and time, the
executing name and the outcome, separately. A Task keeps at most 50 requests;
only ones that never authorized anything are dropped. Portable export omits them.

## Threat model

**Protected against.** An agent, or a script, that uses the `slashit` CLI or
speaks the IPC protocol and tries to approve changes, authorize itself, publish
without a decision, publish a different commit, reuse a decision, or publish
twice after a lost reply or a crash. A client the operating system has not
identified (TCP) cannot file or execute a request at all.

**Not protected against.** A hostile process running as the same OS user. It can
drive the desktop window with input automation, edit the Task files while the
instance is stopped, replace the binaries, or run `git push` and `gh` itself.
The control channel was never a boundary against that user (see
[ipc-security.md](ipc-security.md)), and this design does not make it one. The
authorization governs what SlashIt does and records, not what the user's account
can do.

- The desktop command is reachable from the application's webview, not from the
  control channel. That separation is the approval control. `GuiMutation` is
  only a shutdown guard and authorizes nothing.
- "A person decided" means the desktop command was invoked. SlashIt does not
  authenticate who is at the screen.
- Agent names are self-declared and shown as such. They are for the record, not
  for access control, so any agent may use an authorization that was given.
- An agent can ask repeatedly for new commits. One open request per operation
  and the record limit bound this; there is no rate limit.

## Limitations

- A pending request is shown on its Task's Board card and List row, counts in
  "Needs you", and is decided only in the Task's drawer. It raises no
  notification. The board and the project rail read it on a timer, so a change
  can take a few seconds to appear. A request whose branch no longer exists is
  left off the cards, rows and count, and the drawer reports it as invalidated.
- Besides these three requests, the board surfaces the unanswered Question
  items of a Task's stored PR review plan, the only clarification questions
  SlashIt records. A question stops being listed once it is decided and that
  decision is saved, the Task is Done, or its pull request is merged, closed or no longer the linked one.
  A saved answer can be changed until its fix is made. Re-analysis keeps it,
  unapproved, while the comment is unchanged; an edited comment is analyzed
  afresh and can be asked about again. That a decision answered a question is
  kept in the machine's data directory (`pr-question-answers/`), not on the
  board, so earlier builds can still read the board. Without that file the
  decision stays saved, but it can no longer be changed and re-analysis may
  replace it.
- A request to approve covers a first decision on the changes. Approving again
  after a branch moved stays in the Human Review panel.
