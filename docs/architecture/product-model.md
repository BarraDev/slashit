# Product model

This document defines the words SlashIt uses for its own concepts and how
those concepts relate. "Workspace" has meant three different things in this
repository: a group of projects, the isolated copy a task works in, and a
Jujutsu working copy used while developing SlashIt. This document gives each
of them one name.

Where a statement describes behavior, it describes `main` today. Anything not
yet built is marked **planned**.

## Core concepts

**Workspace.** A product-level container over several Projects: the context
in which related Projects are managed together. Unqualified, "Workspace"
always means this Product Workspace, in product text, docs and UI.

**Project.** One project, repository, or root folder managed by SlashIt. A
Project owns its Tasks and its board.

**ProjectScope.** A Project's relationship to Workspaces: either `Standalone`
or `InWorkspace { workspace_id }`.

**Task.** One unit of work that belongs to one Project, tracked on that
Project's board.

**Task Checkout.** The isolated working copy a Task owns while it is being
worked on, so parallel Tasks never edit the same files. This is the
implementation-neutral product term.

**Git worktree.** The only Task Checkout backend that exists today.

**JJ workspace.** A Jujutsu concept: an additional working copy of a
Jujutsu repository. It is **not** a Task Checkout backend. SlashIt's
Jujutsu integration (status and change operations such as new, describe and
abandon) is separate from Task Checkouts. Jujutsu support is experimental and
disabled by default (feature flag `experimental_jj`, Settings > Jujutsu). With
it off, SlashIt still recognizes a Jujutsu repository, but never runs `jj`,
never initializes one, and refuses Task Checkouts in it with a message naming
the flag; it does not apply Git semantics to the workspace or convert it.
Git is the supported workflow.

**Developer workspace.** The isolated checkout a maintainer or agent uses
while developing SlashIt itself, normally a JJ workspace. It is part of the
development process, not of the product.

## Relationships

```text
Workspace  0..1 ── 0..n  Project     (membership stored on the Project)
Project    1    ── 1      primary Conversation
Project    1    ── 0..n  Task
Task       1    ── 0..1  Task Checkout  (according to lifecycle state)
```

- **Membership lives on the Project.** `Project.scope` is the only record of
  which Workspace a Project belongs to. A Workspace does not keep a list of
  its Projects; the members of a Workspace are the Projects whose scope names
  it.
- **Zero or one Workspace per Project.** `ProjectScope` has no way to name
  two Workspaces. A Project that is in no Workspace is `Standalone`, which is
  also what every Project created by the app today starts as.
- **A Workspace with members cannot be deleted.** Deletion is refused while
  any Project's scope still names it, so no Project is left pointing at a
  Workspace that no longer exists.
- **A Conversation belongs to its Project.** The Project's primary
  Conversation has its own durable id and an ordered SlashIt-owned history.
  It can be opened and used when the Project has no Tasks and does not
  require a Task Checkout. A Workspace member Project keeps its own
  Conversation; Workspaces do not own Conversations.
- **Tasks are Project resources, not Conversation owners.** The Project
  Coordinator can discuss bounded Task metadata and propose normal Task work:
  queueing a Backlog Task, or one additional request on a Backlog Task. A human
  must approve the exact input before the normal Task executor runs it in that
  Task's Checkout. Direct delegation to a Worker is retired.
- **The Coordinator operates SlashIt through explicit capabilities.** It
  does not edit repository files, own a Task Checkout or run Task
  implementation. Creating a Task and editing a Task's title, description,
  priority or category are Human-gated capabilities: the Coordinator
  proposes, a Human approves the exact proposal, and the result is an
  ordinary Project Task in Backlog or the same Task with those fields
  changed. Neither capability queues, starts or checks out a Task;
  execution stays Task lifecycle scope. Today the Coordinator's scope is one
  Project. A Workspace-level Coordinator is possible later and is not
  implemented.
- **A Task Checkout belongs to exactly one Task.** It is created or
  reattached when the Task is executed or when a checkout is requested for
  it, and it survives the end of a run, so the next run continues from the
  work already there. It is removed only by an explicit destructive action,
  such as finishing the Task. A Task that has never run, or whose checkout
  has been cleaned up, has none.

## Workspace purpose

A Workspace is meant to be more than visual grouping. Its intended role is
to manage several Projects as one context:

- manage multiple Projects together;
- give an overview across them;
- hold shared defaults and configuration;
- provide shared context to coding agents;
- coordinate work that spans Projects.

Only part of that exists today.

**Current:**

- A Workspace has an id and a name, and is kept in a registry outside any
  Project. Its context root is either a custom folder the person chose
  (`root_path`) or, by default, a SlashIt-managed folder at
  `data/workspaces/<id>` under the application data directory. The managed
  folder is created with the Workspace and again when a custom root is
  cleared. Reading the root reports whether it exists and never creates it.
  Creating a Workspace never asks for a folder and never writes into a
  Project's repository. Setting a custom root only validates the folder.
  Changing the root, or deleting a Workspace, never moves, overwrites or
  deletes a folder; deleting leaves the managed folder in place.
- Every Project is still created `Standalone`. Organize Projects in the Project
  Rail is the management surface. It creates a Workspace, renames it, sets or
  clears its custom root, attaches a standalone Project, detaches a member back
  to standalone, moves a member to another Workspace, renames a Project and
  removes a Project from SlashIt. Each action is saved on its own. A move is a
  detach followed by an attach; if the attach is refused, the Project stays
  standalone and the message says so. The backend refuses attaching a Project
  that already belongs to a Workspace, so the UI always detaches first. There
  is no drag-and-drop and no ordering preference.
- The Workspaces entry in the main sidebar is retired. The rail groups each
  Workspace's active member Projects under it. The chevron expands or
  collapses the group; that state is kept in memory only. The name enters
  Workspace context, which shows the Workspace's root and its member Projects.
  A Workspace with no active members stays reachable.
- Navigation scope. In Workspace context the content area shows the Workspace
  home, plus the global pages Settings and MCP. Project pages (Kanban,
  terminals, Project settings) are not shown. Settings receives no Project id
  in that context, so the last selected Project's storage is not presented as
  the Workspace's. Choosing a Project leaves Workspace context. Removing a
  Project changes the selection only when that Project was the selected one in
  Project context. A Workspace has no Conversation yet, and there is no
  aggregate view across member Projects beyond that list.
- Removing a Project is not deletion. The removal sets `removed_at` and
  `updated_at` and nothing else: the Project keeps its id, Repository association, configuration,
  Tasks, Conversations, history, worktrees, branches, files and its Workspace
  membership record. Removed Projects are left out of the active Project list
  and refuse new work at every front door. Removal is refused, with the reason
  listed, while a Task is queued, running, in AI review or Human Review, or a
  delivery is in flight. The UI does not call `delete_project`.
- Removal is refused while the Project's registered folder is unavailable:
  the path is missing, or it is no longer a directory. The refusal names the
  folder and says how to restore it: put the folder back at its registered
  path, then remove the Project again. The Project stays visible and nothing
  is written. No restore by ID and no Repository relocation exists yet, so
  this refusal is the only recovery path for a removed Project's folder.
  Limitation: the check runs when removal is requested, under the Project
  gate. A folder moved or deleted after a successful removal is not detected
  or prevented by any filesystem check; reopening the folder at its registered
  path is the recovery, as before.
- A Project that names a Workspace missing from the registry stays in the
  rail under "Unresolved membership" until it is repaired in Organize Projects.
- When a member Project's Task is executed, the coding agent runs from its
  Task Checkout, as a standalone Project's does. If the Workspace has a custom
  root, that root's `CLAUDE.md` and `AGENTS.md` are copied as text into Claude
  Code's appended system prompt and into OpenCode's
  `slashit-workspace-instructions.md`, in a per-run configuration directory. The
  copy takes regular files only: a symbolic link is left out, and so is a file
  over 32 KiB or one that is not UTF-8. `@` imports are not resolved. The copy
  grants the Worker no path. A Workspace without a custom root adds no context.
  If a configured custom root is missing, the run is refused before it starts
  and its Task Checkout is released. The Task is recorded as an Error that names
  the missing folder, so it holds no execution capacity and no later pass starts
  it. SlashIt does not fall back silently: the person restores the folder or
  changes the root, then moves the Task back to Queue to run it. Other agent
  runs, such as AI review and PR review fixes, do not use the Workspace root.
- **Verified execution limits (as of this increment).** No coding Worker is
  granted the Workspace root as a working directory or as an `--add-dir`.
  OpenCode keeps `external_directory` denied. ACP sends additional directories
  only to an agent that advertises the capability, and no coding run sends any.
  Neither the root nor a prompt confines writes: the shell is not an OS sandbox,
  and SlashIt's delivery covers only the Task Checkout. The managed root is
  created and reported, but no run reads it; making it a launch context is an
  open decision.
- **Execution and delivery boundary.** The agent may read anything it can
  reach, including the Workspace's instruction files and other member
  Projects. Its writes belong in the Task Checkout, and the coding prompt
  says so. SlashIt's diff, AI review, Human Review, commit and pull request
  cover only the Task Checkout. A file the agent edits elsewhere under the
  Workspace root, such as a sibling Project's primary checkout, is outside the
  Task's delivery: it is not in the Task's diff, not committed, and not sent to
  a pull request. SlashIt does not scan for or report such edits, and a
  Workspace does not make Task delivery span several repositories.

**Planned, not yet modeled:**

- first-class Workspace defaults and configuration;
- aggregate views across member Projects;
- coordinated operations over several Projects;
- broader agent-context behavior beyond the execution working directory.

Workspace defaults and configuration are planned as a capability of the
Workspace itself, not as a separate entity.

## Task Checkout

"Task Checkout" is the product term for a Task's isolated working copy.
Product text, UI copy and user-facing docs use it. Backend docs and code name
the concrete backend, "Git worktree", when the implementation matters.

Today every Task Checkout is a Git worktree on its own branch, recorded on
the Task as its checkout path, branch name and base commit, and whether the
branch starts from the default base, from the Project's local base, or is
stacked on a dependency's branch (which the Task's pull request then
targets). SlashIt places it under its data directory, and adopts a Git
worktree of the Task's branch that already exists elsewhere (see
[state-locations.md](state-locations.md#worktrees)).

How a checkout is created, how a stack is built and restacked, and which tools
core behavior does not depend on are in
[task-checkouts-and-stacks.md](task-checkouts-and-stacks.md).

### Base of a Task's branch

A Task needs a safe, explicit version-control base. A remote is optional:
running a Task, its checkout, its commits, AI Review and Human Review work
in a repository with no remote at all. Pushing and pull requests are
additional, and are offered only where a supported remote exists.

An ordinary branch starts at an exact commit resolved from local refs when
the branch is created, and never re-derived afterwards:

1. **Origin's default branch**, when `refs/remotes/origin/HEAD` names a
   fetched branch of `origin` (or, in a JJ repository without it, JJ's
   `trunk()` is exactly `<branch>@origin`). The Task records it as starting
   from the default base, and its pull request targets that branch. A
   remote-backed repository behaves as it always did.
2. Otherwise, the **Project's local base** (`Project.base`): a local branch
   (in a colocated JJ repository, a bookmark) captured when the Project was
   registered or its version control initialized, when that was unambiguous
   (Git's `HEAD` on a branch that agrees with `origin`, the bookmark JJ's
   `trunk()` names, or the bookmark Initialize with Jujutsu created), or
   chosen explicitly in Settings > Repository. A colocated JJ repository's
   only bookmark is suggested there, never captured on its own. Switching the
   primary checkout to another branch does not move it. The Task records it as
   starting from the local base; a pull request for it targets that branch on
   `origin` only once `origin` has it and contains the Task's starting commit.
3. Otherwise the Task is refused with what to do. The primary checkout's
   `HEAD` is never used.

Steps 1 and 2 are the default, and what every Project stored before there was
a choice gets. A person can instead **choose the Project's local base branch
over any remote default** in Settings > Repository
(`domain::ProjectBase::PreferredLocalBranch`). That Project's Tasks start at
the exact commit its local branch names and origin is not consulted, so
adding, fetching or changing a remote never moves where its Tasks start; only
choosing origin's default branch in Settings does. A choice that would leave
no usable base is refused when it is made. Settings shows where the local
branch stands against origin's (the same commit, ahead, behind or diverged)
without suggesting which to use. Neither choice fetches or pushes.

The guard remains for a Project that has not made the choice: once SlashIt
has integrated work into a local branch (see Local delivery below), a Task is
not started from `origin/<branch>` while the local branch has commits origin's
lacks, since it would silently lack that work. The refusal names the ways out,
and choosing the local branch is one of them.

A malformed `refs/remotes/origin/HEAD` (pointing outside `origin`) is
refused rather than skipped. "Detect default branch" in Settings >
Repository runs the equivalent of `git remote set-head origin --auto` on
explicit request: it reads origin over the network and writes only
`refs/remotes/origin/HEAD`, and refuses when origin's default branch is
ambiguous.

A folder with no version control, or a Git repository with no commit, is
registered in a setup-required state. It is never initialized on its own;
Initialize (in Create Project or Settings > Repository) creates the repository
without choosing a branch name, so the tool's own configuration names it, and
records the folder's current files, ignore rules applied, as the first commit.
Jujutsu is initialized colocated with Git (`jj git init --colocate`), since
Task Checkouts are Git worktrees. Initializing refuses, changing nothing,
rather than record less than it showed: when the folder holds another
repository (Git, or Jujutsu without Git colocation), when a file exceeds
Jujutsu's own `snapshot.max-new-file-size` (for Jujutsu), or when the folder
no longer holds the files that were shown. A Jujutsu initialization that fails
after `jj git init` removes the `.jj` and `.git` it created (and nothing
else), leaving the folder as it was; if even that fails, the error names what
was left behind. A Git initialization whose first commit fails leaves a
repository with no commit, which initializing again completes.

Branches created by earlier versions may record no origin, or a default
base with no branch, and keep what they recorded. Projects registered by
earlier versions have no local base until one is chosen. The record
describes where the branch starts now, and changes only when SlashIt itself
rewrites the branch onto another base: a stacked branch that was never
pushed, whose dependency's pull request was merged into the default branch,
is replayed onto the default branch before its first pull request is
opened, and from then on is recorded as starting there, at the exact commit
it was replayed onto.

A JJ workspace is not an available Task Checkout backend. A Jujutsu
Project gets Git worktrees for its Tasks only when its repository is
colocated with Git; a Jujutsu repository that is not (`jj git init
--no-colocate`) is recognised and refused, with `jj git colocation enable`
as the way forward, and cannot get a Task Checkout.

Work in a Task Checkout is recorded as a Git commit on its branch: the
coding agent's work when its run ends, and the fixes applied by AI review
and by PR review. This does not depend on `jj` being installed, and `jj`
is not run for it; a colocated jj repository sees the commit when jj next
imports from Git. Nothing is committed while the checkout does not have
the Task's branch checked out, is in the middle of a rebase, merge,
cherry-pick, revert or bisect, or has unresolved conflicts. A commit that
fails is reported on the Task: the agent's own work that cannot be
committed fails the Task, and PR review fixes that could not be committed
are not pushed. An apply in which any fix fails commits and pushes none
of its fixes, since the failed fix may have left partial edits anywhere in
the checkout; every edit stays on disk for the user to review. Applying the
PR review again commits and pushes the fixes an earlier apply made but did
not commit (because the commit failed, was cancelled, or was withheld after
a failed fix), without making them again. A fix already committed is
never committed again, and an apply that made no new fix and has no such
uncommitted fix commits nothing.

### Approval coverage

A Human Review approval records the commit it covers, and that record never
moves. Three values are kept apart and never assumed equal:

- The approved commit, from the approval record.
- The Task branch's tip, read from the Project's repository without fetching,
  exporting or importing. A tip other than the approved commit makes the
  approval stale.
- The published pull request's head, as the status poll last read it from
  GitHub, with the time it was read. The panel never asks GitHub on its own
  cadence. An unanswered or failed read is unverified, never current, and so is
  a read older than two poll intervals.

A branch at the approved commit does not show the approval as current while
the published pull request's head is another commit, or has not been read.
The panel then names the approved commit and the pull request's head, and says
that changes after the approved commit need review in the pull request. Once a
pull request exists, the approval is not renewed; the pull request's review and
merge decide later changes. A Task without a recorded GitHub pull request is
judged by its branch alone.

**Reviewing a published Task again** keeps the delivered approval in the history
and starts a new Human Review with no decision. The `reopen_task_review` command
does it from PR Created, or from Human Review with a current approval and a pull
request; so does any manual move from PR Created to Human Review. It clears the
earlier AI review outcome and delivery error, and keeps the branch, Task
Checkout and pull request. It is used when the branch moved without a SlashIt
run, and publishes nothing. It is refused, changing nothing, while a publication
is unsettled, a delivery or an agent run is live, the pull request is recorded
merged or closed, or the Task could not be queued (unfinished cleanup, restack,
recovery or integration). The drawer does not offer the command yet.

### Corrections after a pull request exists

Status: partly implemented. Until the remaining implementation Tasks in
[post-pr-corrections.md](post-pr-corrections.md#implementation-tasks) land,
a published Task can be reviewed again (above) but changes cannot be requested
from PR Created, and an approval is not renewed within its arrival. The full contract, its
transitions, failure cases and tests are in that document; this section
states the product decisions both documents share.

- **Two instruction sources, one lifecycle.** Native Request Changes and PR
  Comment Review are separate sources of correction instructions. Both feed
  the same correction lifecycle, which owns execution, persistence, recovery,
  approval provenance and publication. There is no separate correction engine
  per source.
- **Approval and publication are separate.** Approving the corrected commit
  records a decision and does not update the pull request. Publishing the
  approved commit to the existing pull request is its own step (the Approve &
  Update PR action, or Publish to PR), and the earlier approval stays in the
  history as a separate, stale entry.
- **G1 is scoped to an active correction.** While a post-PR correction is
  active, a CLOSED pull request answer records only the pull request's state;
  the correction's status, Run and Task Checkout are kept. CLOSED behavior for
  any other Task is unchanged.
- **G2 needs full remote-head provenance.** A published correction is
  delivered, and a Task moves back to PR Created, only when the approval is
  current, the open pull request reports a full head equal to the approved
  commit, and `pr_publication` records that commit as published to that pull
  request. Anything less is "not yet observed": the Task stays in Human Review
  and the approval stays current.
- **Rule D: a merge completes a Task only on delivery evidence.** A pull
  request reported merged completes its Task (in PR Created or Human Review)
  only when the head GitHub merged, from the same answer as the merge commit,
  is the commit the current approval recorded. This applies to every Task, not
  only corrected ones: a pull request merged at a head nobody approved in
  SlashIt is held, not completed. The check is the same for squash, rebase and
  merge commits, and never inspects the merge commit's ancestry or tree.
  Two proofs are kept apart. Git ancestry decides only whether a Task Checkout
  may be admitted on a dependency's commit (see
  [task-checkouts-and-stacks.md](task-checkouts-and-stacks.md)). Verified
  approval evidence, as described here, decides whether a merge completes a
  Task. Ancestry never completes a Task, and a Held delivery establishes neither
  approval coverage nor successful completion.
  Outcomes:
  - **Delivered:** the Task completes as before, with its checkout cleaned up.
    Every approval stays in the history.
  - **Unavailable** (GitHub gave no full head or merge commit): nothing is
    written, and the next poll or refresh asks again.
  - **Held** (no current approval, a legacy approval with no recorded commit,
    a head other than the approved commit, or an unsettled or contradictory
    publication record): the merge and its commit are recorded and the Task
    shows the reason. Its status, checkout, branch, approvals and publication
    record are kept, and nothing is cleaned up. A hold is not reconsidered
    automatically, because GitHub does not move a merged head. Moving the
    Task to Done from any other column is refused while the merge is held, even
    as a confirmed close without merging. A Task that left PR Created and Human
    Review is first moved back to Human Review and approved again, because
    leaving review withdrew its approval. A hold names one pull request: when the
    Task is now delivered through another, it refuses Done only if that one is
    recorded as merged too, and it does not block reconciling it. Unlinking the
    pull request does not resolve the hold: Done stays refused until the pull
    request is linked again and its delivery is resolved. A person
    finishes a held Task by reconciling the merged delivery, or by acknowledging a
    merge whose head moved on (below), and publishes again first when the
    publication is unsettled. The Task drawer offers both in PR Created and Human
    Review.
    Missing work goes to a follow-up Task. A merge that neither path can verify
    leaves the Task in its current status.
  This rule applies on the background poll, on Check now, and on the Kanban
  refresh and link paths that finish a Task on a merged answer.

### Acknowledging a merge that Rule D holds

A person can finish a held merge whose head moved on after the approval. Two
layers are shown apart, and confirming is a human action in the app.

- **Git content proof, which gates.** The merged head's tree is the merged tree,
  or the merge commit has one parent, that parent and the head have one common
  base, and composing them without conflicts reproduces the merged tree exactly.
  This shows equivalent content, not which merge strategy GitHub used. The
  composition runs in a scratch repository with no attributes and no
  configuration, so only Git's built-in merges apply and no local merge driver
  can run.
- **Reverted work refuses.** If the common base already holds commits of the
  Task, composing from the Task's base must reproduce the merged tree too (Git
  2.40 or newer). That range includes base commits merged into the Task branch
  before approval, so a later base change to the same lines also refuses, though
  nothing was reverted. Work that reached the base under other commit IDs (a
  cherry-pick or squash) is judged by content: the base side must not take back,
  in the merge commit or in any base commit that reached the head after approval
  (by a merge or a fast-forward), a line the approval added or removed exactly
  once, a file mode the approval set (judged apart from the content, which may
  have evolved), or a whole file. Only what the base held can be taken back: a
  base that still had a line the approval removed, and adds more copies of it,
  has advanced and does not refuse. Neither does a side branch that forked before
  the line or file existed. An approved path that is not valid UTF-8, and
  that the head changed after approval, refuses because its history cannot be
  searched. Repeated lines are not evidence, so a revert made only
  of repeated lines is not detected. When the base branch was fast-forwarded to
  the merged head, the Task branch's own follow-ups cannot be told from base
  commits, so a follow-up before the head that rewrote approved work refuses
  too, although the trees are identical. A path the merge has exactly as the
  Task's base did refuses whichever side put it back. The one exception is shown
  with a warning instead: an ordinary follow-up on the Task branch deleted a file
  the approval had added (or renamed it, which looks the same), other approved
  changes remain, and the assessment records that exact path as an intentional
  removal. Git shows a deletion but not whether it was meant, so without that
  disposition the refusal lists each path, the commit that deleted it and the
  assessment file. The disposition excuses no other kind of reversal. Another
  approved change remains only when the merge has a path exactly as approved (an
  approved deletion included), a line the approval added, a removal the approval
  made in a file where it added no lines and only removed them, while the file
  still has other approved lines, or a mode that was the whole approved change. A
  path that only differs from the Task's base, such as one replaced with
  unrelated text, does not count.
- **What changed approved paths.** The preview lists each approved path the merge
  does not hold as approved: how many of the lines the approval added are there,
  how many it removed are present again, whether a file mode the approval set is
  gone, and each commit that changed it or merged a change to it since, as a base
  advance, an integration merge, or a follow-up on the Task branch. After a
  rebase merge or a cherry-pick, a base commit with a Task commit's author, author
  date and subject is shown as a likely copy of it, not as a base advance. The
  match is an inference: independent commits can share all three. This informs
  the person and does not gate: a follow-up or an integration merge on the Task's
  side that dropped part of the approved change to a path is shown, not refused.
  The confirmation record keeps this list.
- **A blocked acknowledgment** for reverted or unproven content names the paths
  and commits, a command to inspect them, and what can be done: a follow-up Task
  for missing work, or reconciling the merged delivery when the merge holds every
  approved path unchanged. Otherwise the Task keeps its current status, because
  a held merge cannot be moved to Done.
- **Local work.** Uncommitted or unmerged local work refuses whatever anyone
  says about its value.
- **Confirmation.** It is bound to the pull request, the commits, the base
  branch and bases of the proof, the Task branch tip, the Task Checkout's commit
  and `HEAD`, the Human Review arrival, and the exact assessment and
  approved-path evidence shown. A change to any of them needs a new preview. A
  warning blocks nothing.
- **The Checkout through removal.** The verified `HEAD` is held with Git's ref
  lock until the Checkout is removed, so Git cannot switch or commit there; a
  Checkout that changed first is refused and kept. A `git checkout` attempted
  while it is held can still rewrite files before failing, and Git's removal
  then keeps the dirty Checkout. A process that ignores Git's locks is not
  stopped.
- **The record of what was shown** is written before the Task is finished, to
  `delivery-acknowledgments/<task-id>.json` in SlashIt's data directory: the
  confirmed identities, the assessment's version and author, and the warning. A
  version distinguishes readable content, not each reason an assessment was
  unavailable. It is not on the Task board, whose readers refuse fields they do
  not declare, so it does not appear on the timeline, travel with a Project's
  state or export. The board says whether the Task was finished.
- **Functional assessment, which informs.** A coordinator or reviewer writes
  `delivery-assessments/<task-id>.json` in SlashIt's data directory (the
  preview shows the full path when there is none). Without it, the result is
  "not verified". It gates only through `intentional_removals`, described below.

```json
{
  "approved_commit": "<full id>",
  "merged_head": "<full id>",
  "merge_commit": "<full id>",
  "review_arrival": 1,
  "author": "who assessed it",
  "items": [
    {
      "requirement": "what was required",
      "classification": "better",
      "explanation": "how the merged version meets it better",
      "evidence": ["where to check it; an AI summary is auxiliary evidence"]
    }
  ],
  "intentional_removals": [
    {
      "paths": ["scratch/run.log"],
      "explanation": "why the approved file was meant to go",
      "evidence": ["the commit that removed it"]
    }
  ]
}
```

`classification` is `delivered`, `delivered_by_other_means`, `better`,
`discardable`, `residual`, `better_outside_merge` or `not_verified`. An item
needs a requirement and evidence, and `better` and `discardable` need an
explanation too. `intentional_removals` is optional; each entry needs an
explanation and evidence, and its paths are matched exactly, never as patterns or
directories. A worked example for a real merge is
[delivery-assessment-pr421.json](../examples/delivery-assessment-pr421.json). `residual` and `better_outside_merge` warn against silent
acknowledgment. Acknowledging closes no issue and creates no follow-up Task.

### Local delivery

A Task whose changes a person approved can be finished without a pull request:
**Complete locally** removes its Task Checkout, marks it Done and keeps its
branch, unmerged. A Project that cannot open a pull request (no GitHub
`origin`) offers it as the way to finish. A Project that can keeps the pull
request as its default and offers "Approve for local delivery" beside "Approve &
Create PR", so keeping work local is always a named choice and never implied.
A Task that has, or is getting, a pull request is not completed locally.

**Integrate locally** then advances a local branch to the exact commit that
was approved (not whatever the Task branch holds later) and nothing else. It
is a delivery fact about the Task (`Task.local_integration`), not a lifecycle
status, and it never pushes. The drawer shows the destination branch, the
approved and current destination commits, the strategy (fast-forward or a
merge commit made without touching any working tree), the Task branch's
unapproved extra commits, whether a remote exists, and the checkout affected,
and integrates only after a deliberate confirmation of exactly that. A
conflict is found beforehand and nothing changes. An integration that was
started and not finished is recorded durably and offers Resume or Discard; the
destination branch itself says which. An approval that recorded no commit
shows the actual commit and what it changes, and is reconfirmed by a person
before anything is integrated.

When the destination branch is checked out somewhere, moving only the branch
would leave that checkout's index and files at the old commit, so a plain
`update-ref` is never used. With the person's confirmation of that exact
checkout, SlashIt has Git itself fast-forward it (`merge --ff-only`), after
verifying that `HEAD` is attached to the branch and at the commit the plan was
made against, that no merge, rebase, cherry-pick, revert or bisect is under
way, that no tracked file has uncommitted changes, and that no untracked or
ignored file stands where the integration would create one. Anything else is
refused, naming it, and nothing is forced, reset or discarded. If Git is
interrupted after updating the files and before moving the branch, the next
attempt recognises exactly that state and finishes by moving the branch; any
other half-updated checkout is reported with its changes left in place.

**Complete and Integrate** does both from Human Review, as one action a person
chooses: it is offered next to "Complete locally" for an approved Task that has
no pull request, and it never replaces the pull request as a Project's default.
The integration is made while the Task is still in review, with the same
planner, locks and confirmation as above, and only once the destination holds
the approved commit is the Task completed (the same completion as Complete
locally). The two halves are separate durable facts, not one transaction:

- A refused integration (conflict, dirty or changed destination checkout,
  uncommitted work in the Task Checkout, a running agent, a stale confirmation
  or approval) changes nothing, and the Task stays in Human Review.
- The pending integration record carries `completes_task`, so Resume also
  completes the Task, and Discard drops the plan and leaves the Task in review.
- A successful integration is never undone to make the Task agree. If the Task
  Checkout cannot be removed (or the board cannot be written) after it, the
  integration stays recorded and the Task stays in Human Review with the
  reason. The drawer says the work is integrated and not completed, offers
  "Finish completing", and offers no pull request. Finishing repeats no
  integration.
- Nothing completes by itself on start: an interrupted integration or
  completion waits for a person.

The Task branch and its commits are never deleted, and nothing is pushed.

A Task that depends on a locally integrated Task starts from the Project's base
when the base holds the approved work, and so receives exactly the approved
commits; otherwise it is stacked on the dependency's branch. A dependency whose
work cannot be shown to be in the base, and whose branch is gone, refuses the
start rather than letting the Task begin without that work. A Task with several
dependencies starts only from a base that holds all of them. The rules are in
[task-checkouts-and-stacks.md](task-checkouts-and-stacks.md#stacked-tasks).

### A pull request request whose outcome is unknown

SlashIt records a request to open a Task's pull request (`pr_create_unconfirmed`:
branch, commit, start time) durably before it asks GitHub, and removes it only
when it learns the outcome. It stays when `gh pr create` fails in a way that does
not say that GitHub refused the request (a gateway or server error, a timeout, a
dropped connection, a GraphQL error that is not a refusal, an unrecognized
message) and the branch's pull request is not listed: a listing can lag behind a
pull request that was just opened. While it stays, SlashIt opens no other pull
request for the Task, and the automatic path never discards it. It is removed
when a lookup finds the pull request and links it, when GitHub refused the
request (an HTTP 4xx other than 408, or one of a short list of GraphQL
validation, permission and not-found messages) and the listing was read and
shows none, or when the request was stopped before it was sent.

A person can settle it from the task drawer (Pull request recovery), through
`resolve_unconfirmed_pr_create`, in one of two ways. Neither pushes a branch,
runs `gh pr create` or changes anything on GitHub, and both are bound to the
exact record the drawer showed (branch, commit, start time): a record that was
settled, replaced or never the Task's is refused as stale.

- **Link the pull request they found.** SlashIt links it only after `gh` and
  `git` agree on the repository, GitHub answers for exactly that pull request,
  its head branch is the Task's branch in this repository and not a fork's, and
  its head commit is the attempted commit or contains it. A URL that merely
  looks valid is not enough, and a pull request SlashIt cannot verify (for
  example when origin's push URL is not an `owner/repository` URL) is refused
  with the reason. The existing link then records it and settles the request in
  the same write. `link_pr` no longer links a Task that holds an unanswered
  request by URL alone.
- **Confirm that no pull request exists.** The person checks GitHub themselves
  and acknowledges that a second pull request may then be created. SlashIt
  makes one read-only lookup first: when GitHub lists the branch's pull request
  it refuses and offers the link, and when the lookup cannot be answered it
  refuses. An empty listing is not proof, and the discard rests on the
  confirmation alone. The decision is recorded on the Task's timeline as the
  person's own ("You confirmed that no pull request exists"), with the discarded
  attempt, and the drawer words it so. A later request goes through the usual
  admission, including the Human Review approval.

Both refuse while anything owns the Task (a run, an AI review or fix, a pull
request helper, or another pull request operation) or the Task is waiting to
run, and they do not end that owner: the check is made under the Task's
lifecycle lease. They also refuse when a lifecycle transition ended the
operation. Saving differs between the two:

- Discarding writes the confirmation as a compare-and-set on the record. A write
  that published nothing is an error and leaves the record. A write that reached
  the file without being confirmed durable is reported as such (`durable:
  false`), and the drawer says the record was discarded but the change may come
  back if the computer stops before the next save.
- Linking uses the existing link, which does not tell those two apart. When the
  write fails either way, it answers with that link's error, "Pull request is at
  <url>, but SlashIt could not record it on the task: ...", carrying the
  storage's wording. The drawer shows it as an error and does not apply a task
  record. The next refresh of the board shows what was stored: the link, if the
  write reached the file, or the unanswered request, which can be linked again.

**Downgrade.** The `pr_create_unconfirmed` table (`[tasks.pr_create_unconfirmed]`)
and the timeline entry `pr_create_unconfirmed_discarded` are keys a build before
this change does not declare. That build reads a board that holds either as
unreadable (the persistent types refuse undeclared keys and unknown Activity
kinds, `Storage::inspect_tasks_file`), keeps the file byte for byte and refuses
to save over it (`ensure_board_replaceable`; the test
`an_unreadable_board_is_refused_and_left_byte_for_byte` and the schema tests in
`task_board_schema_tests.rs` cover it). To go back, copy the project's tasks file
first, then remove the `[tasks.pr_create_unconfirmed]` table and any timeline
entry whose `type` is `pr_create_unconfirmed_discarded` by hand, or open the file
once with this build and settle the request. Removing the table by hand drops
the record that a pull request may exist, so check GitHub for the branch's pull
request first.

Workspace and Task Checkout are distinct concepts at different levels:

| | Workspace | Task Checkout |
|---|---|---|
| Level | Several Projects | One Task |
| Holds | Shared context and, later, configuration | The files a Task edits |
| Lifetime | Long-lived, created by the user | Exists while its Task needs it |
| Is a working copy | No | Yes |

A Workspace root is a folder, but it is not meant to be a checkout of any
Project, and agents edit Task files in the Task Checkout, not through it. Only
the Task Checkout is delivered (see Execution and delivery boundary above). Treating the two as one concept
would suggest that grouping Projects shares their mutable state, which it
does not.

## Developer terminology

Maintainers and agents develop SlashIt in JJ developer workspaces under
`../workspaces/<slug>`. That development infrastructure has nothing to do
with the Product Workspace domain object, and a developer workspace is not a
Task Checkout either. In development-process text, write "developer
workspace" or "JJ workspace" wherever the product meaning could be inferred.

The procedure is in [development-workflow.md](../development-workflow.md).

## Code map

| Term | Code |
|---|---|
| Workspace | `domain::Workspace`, `config::WorkspaceRegistry` (`workspaces.toml`), `commands/workspace.rs` |
| Project, ProjectScope | `domain::Project`, `domain::ProjectScope` (`Project.scope`); attach/detach in `commands/project.rs` |
| Task | `domain::Task` |
| Project Conversation | `domain::conversation::Conversation`, private storage in `commands/conversation.rs` and `config::Storage` |
| Coordinator Task capabilities | `domain::conversation::ProjectAction`, executed by `conversation_actions.rs` through `lifecycle::create` and `lifecycle::record_if_changed` |
| Task Checkout | `Task.worktree_path`, `branch_name`, `base_commit`, `branch_origin` (`domain::BranchOrigin`); `worktree::WorktreeManager` |
| Base of a Task's branch | `worktree::resolve_default_base`, `Project.base` (`domain::ProjectBase`), `worktree::project_base` |
| Repository readiness and setup | `worktree::readiness`, `worktree::remote_head`, `worktree::vcs_init`; `commands/repository_setup.rs` |
| Local delivery and integration | `commands/human_review.rs`, `commands/integration.rs`, `worktree::integration`, `domain::LocalIntegration` (`Task.local_integration`) |
| Workspace root as agent context | `TaskExecutor::launch_for_membership` and `workspace_context` in `queue/executor.rs` |
| Task Checkout lifecycle | `lifecycle.rs` |
| Jujutsu integration | `commands/pr.rs` (PR delivery); `worktree` (default base, colocated init) |

## Former names and compatibility

- **"Meta-workspace"** is retired. It referred to what is now simply a
  Workspace.
- **`workspace_id` on a Task** is a legacy name for its checkout reference.
  The field is now `worktree_id`, which current code no longer sets; the
  serde alias that still reads `workspace_id` must stay so older task
  records keep loading.
- **Task workspace identifiers.** Some code still names a Task Checkout
  "workspace", for example `resolve_task_workspace` and
  `no_workspace_refusal` in `commands/pr.rs`, and the unused frontend
  `Task.workspace_id`. They will be renamed to checkout terminology when
  those files are next changed.
