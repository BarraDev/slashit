# Development Workflow

This document explains how maintainers and coding agents develop SlashIt:
where work happens, which tools to use, and how changes become pull requests.
[`AGENTS.md`](../AGENTS.md) holds the short normative rules; this document
explains the procedure behind them and why they exist.

External contributors do not need any of this. Forking the repository and
using plain Git, as described in [`CONTRIBUTING.md`](../CONTRIBUTING.md), is
fully supported.

Commands below were checked against `jj` 0.42.0, the version pinned in the
project `mise.toml`.

Paths are given relative to the canonical repository root. Its parent
directory, the *project parent*, holds the canonical repository, developer
workspaces, and local private state. Where the project parent lives on disk
is up to each maintainer.

## 1. Terminology

These are JJ and development terms. They describe how SlashIt itself is
developed, not what the SlashIt application manages.

| Term | Meaning |
|---|---|
| JJ workspace | A working copy attached to the shared repository store. Each has a name and its own working-copy commit. `default` is the name of the canonical root's JJ workspace; it is not a bookmark. |
| Working-copy commit, `@` | The commit that holds the files on disk in the current JJ workspace. `jj` snapshots edits into it automatically; there is no staging step. `<name>@` addresses another JJ workspace's working-copy commit. |
| Change ID and commit ID | The change ID (letters `k` to `z`, such as `kxqlzmno`) stays the same when a change is edited, described, or rebased. The commit ID (hex) identifies one exact snapshot and changes on every rewrite. Record both when a snapshot matters. |
| Completed checkpoint | A described, validated change that `jj new` has left behind, so it sits at `@-` or lower. |
| Empty continuation | The empty, undescribed `@` that `jj new` creates on top of a completed checkpoint. |
| Bookmark | A named pointer to a commit; JJ's equivalent of a Git branch. `main` is the primary bookmark. A publication bookmark is the one pushed for a pull request. Bookmarks do not follow `@`, but they do follow rewrites of the commit they point to. |
| Canonical root workspace | The `default` JJ workspace at the canonical repository root (section 2). |
| Developer workspace | A JJ workspace under `../workspaces/<slug>` where one owner does one unit of work. |

None of these is a product concept. A Product Workspace is the SlashIt
container that groups Projects. A Git worktree is Git's own multi-checkout
mechanism, which this workflow does not use on the canonical `.git`
(section 7). A Task Checkout is the isolated working copy the application
creates for a Task; it is always a Git worktree, and a JJ workspace is not a
Task Checkout backend. See
[`docs/architecture/product-model.md`](architecture/product-model.md).

## 2. Repository roles

Four kinds of checkout exist. They look alike on disk but serve different
purposes.

| Role | Location | Purpose |
|---|---|---|
| Canonical coordination root | The canonical repository root | Holds the colocated `.git` and `.jj` store. Used to fetch and import, create developer workspaces, inspect publications, normalize after merges, and inspect the repository safely. Not a place for product edits. |
| JJ developer workspace | `../workspaces/<slug>` | Where all product edits happen. Shares the repository store with the root but has its own working copy, `@`, and `target/`. |
| Git-only disposable clone | `../workspaces/<slug>-git` | Rare. An independent `git clone` for tasks that need a real `.git` directory (section 7). |
| SlashIt product task worktrees | `<data_dir>/worktrees/<project-key>/<branch>` or a user-configured path | Created by the SlashIt application for the tasks it manages. They belong to the product, not to this development workflow. See [`docs/architecture/state-locations.md`](architecture/state-locations.md). |

The canonical root stays clean because it is shared. Every workspace's
changes, the Git refs, and the operation log all live in its store, so edits
made there are the easiest to confuse with someone else's work.

Its steady state is: `default@` is an empty, undescribed change whose parent
is `main`. Check it with:

```bash
mise exec -- jj --ignore-working-copy log -r 'default@ | main'
```

## 3. Directory layout

```text
<project parent>/
  slashit-app/          canonical repository root (this repository)
  workspaces/           JJ developer workspaces and Git-only clones
    <slug>/
    <slug>-git/
  slashit-private/      local maintainer state; not a Git repository, never pushed
    reports/            one report per substantial unit of work
    archive/            retired local material kept for reference
    handoff-queue/      handoff notes between sessions
```

This layout is the maintainer and agent convention. External contributors do
not need to reproduce it; an ordinary clone or fork works.

`slashit-private/` is local, untracked maintainer state, not part of the
repository or of its public contract. `workspaces/` and `slashit-private/` sit
outside the repository, so no ignore rule is needed for them. Handoff notes
belong in `slashit-private/handoff-queue/`. Some agent tooling instead writes a
`handoff-queue/` directory at a checkout's root, so `.gitignore` also ignores
`/handoff-queue/` there to keep such notes from ever becoming tracked.

## 4. Starting a unit

A unit is one coherent piece of work that will most likely become one pull
request. All product edits happen in a JJ developer workspace, and
substantial work gets a dedicated one.

1. Update deliberately. The repository store is shared, so a fetch from any
   workspace updates all of them; this procedure runs it from the canonical
   root. `jj git fetch` changes
   repository state, so run it on purpose rather than as a side effect.
   Then confirm where `main` is:

   ```bash
   cd <project parent>/slashit-app
   mise exec -- jj git fetch
   mise exec -- jj --ignore-working-copy log -r 'main | main@origin'
   ```

   If the fetch moved `main`, move the root's empty `default` change onto it
   with `mise exec -- jj new main`, after confirming that `jj status` shows
   no edits there.

2. Create the workspace from `main`. Pick a short slug that describes the
   work, such as `terminal-resize` or `dev-workflow-contract`, and use it for
   both the directory and the workspace name. When the purpose is already
   known, pass the description now:

   ```bash
   mise exec -- jj workspace add ../workspaces/<slug> \
     --name <slug> -r main -m "<type>(<scope>): <summary>"
   ```

3. Enter the workspace and confirm the toolchain and the base:

   ```bash
   cd ../workspaces/<slug>
   mise exec -- jj --version
   mise exec -- jj log -r '@ | @-'
   ```

   If mise reports that the workspace's `mise.toml` is not trusted, run
   `mise trust` there.

Rules:

- One writer per workspace. A second agent that needs to write gets its own
  workspace.
- Know the base. Record the commit ID of `main` the workspace started from.
- Ordinary local work needs no bookmark. Do not create backup or archive
  bookmarks either. The operation log (`jj op log`) already records every
  prior state, and extra bookmarks clutter the shared repository.

### Coordinate parallel deliveries

Before dispatching independent Tasks in parallel, keep a concise coordination
matrix with each Task's actual base, owned files and responsibilities, shared
interfaces or persistence contracts, dependencies, and intended integration
order. Read the saved Task scopes and inspect current candidates; do not infer
ownership from titles alone. File overlap is a review signal, not proof of a
conflict: decide whether the changes touch the same behavior, structural
boundary, or tests before serializing work.

The coordinating Workhorse owns routine authorized Task setup, admission,
execution monitoring, independent validation, and delivery preparation. Use
the supported CLI or IPC operation rather than asking the Human to click
through routine controls. To start one specific eligible queued Task, use
`slashit move <task-id> in_progress`; the backend routes this to exact-Task
queue promotion and enforces its lifecycle, capacity, and start guards. A
backend refusal is a real blocker and must be reported, not bypassed. This
does not authorize changing persisted state directly, approving, publishing,
or integrating a candidate. Stagger resource-intensive validation when
memory or storage pressure makes concurrent builds unsafe; do not leave an
eligible independent Task waiting for Human initiation when Workhorse can
safely admit it.

Coordinate modularization with feature work before dispatch. Extract a boundary
first when it simplifies an upcoming implementation; integrate the feature
first when extraction would disturb an active candidate; run both in parallel
only when their behavior and structural ownership are independent. Keep
mechanical moves separate from feature changes.

Before starting a new Task, refresh remote `main` and verify the base SlashIt
will assign. Do not silently use stale local `main`. For active or completed
candidates, compare their actual base and changed files with current `main` and
recently integrated work; do not automatically restack, rebase, or rewrite a
candidate when the base advances. Before recommending integration, refresh
remote `main` and PR head, inspect semantic compatibility as well as merge
conflicts, and identify which exact-candidate validation remains applicable.
Use the supported SlashIt recovery and reconciliation workflow whenever a
candidate identity must change, and obtain fresh approval for that exact
candidate.

## 5. JJ workspace lifecycle

### Preflight

Run this before the first mutation of a session or of a unit, and again after
anything that could have changed the answers (a fetch, another agent's
activity, a failed command). It is read-only in intent, but an ordinary `jj`
command snapshots the working copy, and in the colocated canonical root it also
imports and exports Git refs. So the flag depends on where you are:

- Canonical root: put `--ignore-working-copy` on every `jj` command below.
- Your own developer workspace: use ordinary commands. The snapshot is what
  makes step 3 true; with the flag, `@` shows the last snapshot and reports an
  edited change as empty.

```bash
# 1. Which kind of checkout is this? A JJ developer workspace has no .git; the
#    canonical root and a Git-only clone do.
pwd; test -e .git && echo "has .git" || echo "no .git"
mise exec -- jj workspace list

# 2. Ownership: is anyone else mutating this workspace? Recent operations
#    that are not yours mean it is not yours to edit.
mise exec -- jj op log --limit 5

# 3. Active revision and parent: what is @, is it empty, what is @-?
mise exec -- jj log -r '@ | @-'

# 4. Publication bookmark against the remote it will be pushed to. The local
#    bookmark must exist once, not be conflicted, and agree with <bookmark>@origin.
mise exec -- jj --ignore-working-copy bookmark list -a <bookmark>

# 5. The remote head as GitHub reports it, not as the last push printed it.
gh api repos/BarraDev/slashit/git/ref/heads/<bookmark> --jq .object.sha
```

Then confirm the authorization the next operation needs (section 13) and read
the `AGENTS.md` of every directory you are about to touch.

Stop under section 15 when the answers disagree with what you were told: you
are in the canonical root and about to edit product files, `@` holds edits you
did not make, the bookmark is conflicted or its change is divergent, or the
remote head is not the commit you expected.

### Work

Inside the workspace, use ordinary `jj` commands (`jj status`, `jj diff`,
`jj describe`, `jj new`, `jj split`, `jj squash`). Each workspace has its own
`@`, so these do not affect other workspaces' working copies.

Give a meaningful active change its description early, before or at the
start of the edits:

```bash
mise exec -- jj describe -m "<type>(<scope>): <summary>"
```

Describing is not committing. The files you edit are the content of `@`, so
`jj status` keeps listing them as working-copy changes after `jj describe`;
that is expected. A description is what makes the change identifiable in the
log, in other workspaces, and to reviewers.

### Complete a checkpoint

When the change is implemented and validated:

1. Make sure the description is still accurate.
2. Record its change ID and commit ID:

   ```bash
   mise exec -- jj log --no-graph -r @ -T 'change_id ++ " " ++ commit_id ++ "\n"'
   ```

3. Start an empty continuation:

   ```bash
   mise exec -- jj new
   ```

Afterwards the graph is:

```text
@   empty, undescribed continuation
@-  completed, described checkpoint
```

A developer workspace that is idle or waiting for review should look like
this: nothing unfinished sits in `@`, and further edits cannot silently land
in the completed change. This is a workflow boundary, not a technical lock.
The completed checkpoint can still be rewritten by any command that targets
it.

### Inspect from elsewhere

Every workspace's working-copy commit is addressable as `<name>@`:

```bash
mise exec -- jj --ignore-working-copy log -r '<slug>@ | <slug>@-'
mise exec -- jj workspace list
```

### Update onto a newer `main`

Before publication, rebasing is normal. Fetch (section 4), then rebase the
whole branch of work:

```bash
mise exec -- jj git fetch
mise exec -- jj rebase -b @ -o main
```

If an operation in another workspace rewrote this workspace's commit, `jj`
reports the working copy as stale. Run `mise exec -- jj workspace update-stale`
to bring it back in sync.

After publication, do not rebase to follow `main`. `-b @` rebases every
ancestor that is not on `main`, including the published checkpoint, so it
rewrites published history; the GitHub squash merge resolves the base. If a
rebase is genuinely needed, for example to resolve conflicts, it is a rewrite
of a published checkpoint and needs the owner's approval (section 13).

### Publish

Publication needs explicit approval (section 13). The publication bookmark
must point at the completed checkpoint, named by an explicit revision. `jj
bookmark create`, `set`, and `move` default to `@` when no revision is given,
and `@` is the empty continuation, so never rely on the default:

```bash
mise exec -- jj bookmark create <bookmark> -r <completed-change-id>
mise exec -- jj git push -b <bookmark> --dry-run
mise exec -- jj git push -b <bookmark>
```

The dry run must list only that bookmark, as `add` for a new one. `jj git
push -b` starts tracking a new bookmark automatically; the empty continuation
above the bookmark is not pushed. `jj` refuses to push a commit with no
description, but that is a safety net, not the publication rule.

JJ workspaces have no `.git`, so `gh` cannot discover the repository from
inside one. Pass the repository explicitly (`gh pr create -R BarraDev/slashit
...`) or run `gh` from the canonical root.

### Review corrections

A review correction becomes a child of the published checkpoint. The empty
continuation already is that child, so reuse it rather than creating another
one with `jj new <published-commit>`:

1. Confirm with `mise exec -- jj log -r '@ | @-'` that `@` is empty and `@-`
   is the published checkpoint, then describe the existing empty `@` before
   editing, for example
   `mise exec -- jj describe -m "fix(<scope>): <summary>"`.
2. Edit and validate. The published checkpoint below it is not touched.
3. Complete the checkpoint with `jj new`, as above.
4. With approval, prove ancestry and advance the bookmark explicitly:

   ```bash
   mise exec -- jj log -r '<bookmark>@origin::<correction-change-id>'
   mise exec -- jj bookmark move <bookmark> --to <correction-change-id>
   mise exec -- jj git push -b <bookmark> --dry-run
   mise exec -- jj git push -b <bookmark>
   ```

The first command must show the remote bookmark's commit, which is what was
published, as an ancestor of the correction. Do not check against the local
bookmark: it follows rewrites of its target, so it can still look like an
ancestor after the published commit was rewritten. `jj bookmark move`
refuses backward or sideways moves unless given `--allow-backwards`; do not
pass it here. The dry run must report `move forward` for that bookmark and
nothing else.

Step 4 is where a mistake becomes public, so before running it prove the
correction is what you believe it is:

- It changes something. For a source correction `mise exec -- jj diff -r
  <correction-change-id> --stat` must list the intended files. A correction
  with an empty diff is not a fix, whatever its description says, and a
  successful `jj describe`, commit or push proves nothing about content.
- Its parent is the published checkpoint:
  `mise exec -- jj log -r '<correction-change-id>- | <bookmark>@origin'` shows
  one commit.
- The tests ran against exactly this commit. Record
  `jj log --no-graph -r <correction-change-id> -T commit_id` before the run
  and again after it, and make sure `jj status` showed no edits on top.
- Edit the change where it lives. Editing the same change from a Git
  checkout or with Git porcelain makes it divergent (two commits, one change
  ID), and a push from the Git side can then publish a copy that lacks the
  content. Check for it with `mise exec -- jj log -r 'divergent()'`.

After the push, read GitHub back instead of trusting the push output:

```bash
scripts/verify-published-commit.sh BarraDev/slashit <bookmark> <full-commit-id> --path <changed-dir>/
```

It fails unless the remote head is exactly that commit, the commit changes
files, and it touches the given path. Equal commit IDs imply equal trees, so
the published tree is the tree that was tested. The script does not say the
hosted checks passed.

### Published-history policy

Before publication, rewriting changes (`describe`, `squash`, `split`,
`rebase`) is normal JJ work. Once a commit has been pushed as a publication
or reviewed, preserve it: corrections are child changes, and the bookmark
advances by fast-forward.

This is SlashIt policy, not a property `jj` enforces. The default
`immutable_heads()` covers `trunk()` (normally `main`), tags, and untracked
remote bookmarks; a pushed publication bookmark is tracked, so `jj` will
rewrite its commits if asked. `jj git push` also behaves like `git push
--force-with-lease`: it pushes a sideways or backward bookmark move without
any `--force` flag, labeling it `move sideways` or `move backward` in the dry
run. Rewriting a published checkpoint, or pushing anything other than `add`
or `move forward`, needs an explicit reason and the repository owner's
approval.

### Pull request shape

A pull request may contain the initial checkpoint and one or more corrective
checkpoints. Do not squash them locally just for appearance; the GitHub
squash merge produces the single commit on `main`.

### After the merge

1. Verify that the squash commit on `main` has the tree you expect, for
   example by comparing `git rev-parse <merge-commit>^{tree}` with the tree
   of the final checkpoint.
2. Confirm the developer workspace holds no unique work:

   ```bash
   mise exec -- jj --ignore-working-copy log -r '::<slug>@ ~ ::main'
   ```

   Every listed change must be the empty, undescribed `<slug>@` or one of the
   merged checkpoints.
3. From the canonical root, fetch the new `main` and move the root's empty
   `default` change onto it with `mise exec -- jj new main`, after
   confirming that `jj status` there shows no edits.
4. Retire the local publication bookmark with
   `mise exec -- jj bookmark forget <bookmark>`. Do not use `jj bookmark
   delete`, which schedules deletion of the remote branch on the next push.
5. Remove the workspace, from the canonical root:

   ```bash
   cd <project parent>/slashit-app
   mise exec -- jj workspace forget <slug>
   rm -rf <project parent>/workspaces/<slug>
   ```

Deleting the remote branch is a separate operation with its own approval
(section 13).

`jj workspace forget` stops tracking the workspace's working copy and does
not touch the directory on disk. It does not abandon described or non-empty
work; only an empty, undescribed working-copy commit is discarded. The `rm`
removes the directory and its `target/`. To discard unmerged work, run `jj
abandon` on it explicitly; do not rely on forgetting the workspace. The same
steps close a workspace whose work is being deliberately abandoned.

The merged checkpoints stay in the store as visible commits. While the remote
branch exists, `bookmark forget` leaves it as an untracked remote bookmark,
which makes those commits immutable. Both are expected.

### Retire remote branches

Deleting a remote branch requires the repository owner's explicit approval for
that deletion, every time (section 13). This procedure does not grant it, and an
approval given for other references does not carry over.

Deleting a remote branch changes local JJ state at the next `jj git fetch`.
JJ drops the remote-tracking bookmark and any local bookmark that tracked it,
and it abandons commits that nothing else reaches. A squash merge does not make
the pre-squash commits disposable: once the branch is gone, they exist only in
the local store. Run JJ through the pinned binary (`mise exec -- jj`). In the
canonical root, inspect with `--ignore-working-copy` as section 5 describes. That
flag reads the last snapshot, so it can miss files edited in a developer
workspace since its last JJ command; step 3 covers workspaces. Follow this order
for each deleted or to-be-deleted branch:

1. Record a baseline and keep it with the report: the visible history
   (`mise exec -- jj --ignore-working-copy log -r '::visible_heads()' --no-graph -T 'commit_id ++ "\n"'`),
   the workspace list (`mise exec -- jj --ignore-working-copy workspace list`),
   the bookmark list (`mise exec -- jj --ignore-working-copy bookmark list -a`),
   and `mise exec -- jj --ignore-working-copy log -r 'conflicts() | divergent()'`.
2. Inventory the name and record each head commit ID:
   `mise exec -- jj --ignore-working-copy bookmark list -a exact:<name> -T 'name ++ " " ++ if(remote, remote, "-") ++ " " ++ if(conflict, "CONFLICT", "ok") ++ " " ++ if(normal_target, normal_target.commit_id(), "none") ++ "\n"'`.
   Once the name is forgotten, the commit ID is the only way to refer to the
   head. If any row reads `CONFLICT`, stop before step 4 and report it: a
   conflicted bookmark has no single head to preserve. Note any divergent change.
3. Check each head against every workspace and against unpublished work. List
   the workspaces with `mise exec -- jj --ignore-working-copy workspace list`,
   then run `mise exec -- jj --ignore-working-copy log -r '((<head>:: | ::<head>) & ::<slug>@) ~ ::main'`
   for each `<slug>`, and `mise exec -- jj --ignore-working-copy log -r '(<head>:: ~ <head>) ~ ::main'`
   for unpublished descendants. A
   non-empty result protects the head. Do not forget or delete a protected head;
   record it in the report and wait for the repository owner's decision.
   A workspace's `@` is only as current as its last snapshot. For each workspace
   the query involves, its owner must confirm that the working copy is current:
   the owner runs `mise exec -- jj status` there and records the output. Do not run an
   ordinary JJ command in a workspace you do not own, because it snapshots that
   workspace. A head is protected if an unconfirmed workspace shows any relation
   to it.
4. Preserve the heads before anything is forgotten. Fetch them by SHA into a
   disposable bare repository (`git fetch <canonical .git> <sha>...`; verified
   with the pinned Git), name each with `git update-ref refs/archive/<name> <sha>`,
   and run `git -C <scratch-repo> bundle create <file> --all`, where the scratch
   repository is outside the canonical repository and holds only the archive
   refs. Run `git bundle verify`, restore the bundle into a second disposable repository,
   and compare each restored SHA and tree with the original. Stop if any check
   fails.
5. Forget the exact names: `mise exec -- jj bookmark forget --include-remotes exact:<name> ...`.
   Confirm first that the step 2 listing matches only the intended rows. Do not
   use `bookmark delete`, which schedules a remote deletion on the next push; do
   not use `abandon`; do not use glob patterns.
6. Delete the remote branch after step 5 and before any fetch. Do not fetch while
   a forgotten branch is still live on the remote: the fetch imports it back as
   an untracked `origin` bookmark. If that happened, repeat step 5 before
   deleting.
7. Fetch, then compare with the baseline from step 1: the visible history, the
   workspace list, the bookmarks you keep, and the conflicts and divergent
   changes. Any commit that leaves the visible history, or any new conflict, is
   a stop.

Keep other writers out of the store. Run `mise exec -- jj --ignore-working-copy op log --limit 3` before each step,
and stop if an operation you did not start appears. Rehearse a non-trivial
sequence in a disposable colocated repository with a local bare remote
(section 9), including a deleted branch whose commit only it reaches. A rehearsal
proves the mechanism, not your repository's state, so still run steps 1 to 7 on
the real one. Do not restore an earlier operation with `jj op restore` until you
have shown that nothing done since would be overwritten.

## 6. Colocated Git/JJ safety

The canonical root is colocated: `.jj` and `.git` describe the same
repository. To keep them consistent, `jj` automatically imports Git refs and
`HEAD` at the start of a command and exports its own changes back to Git
afterward.

As a result, a command that looks read-only, such as `jj log` or `jj status`,
can still:

- snapshot the working copy into a new commit;
- import moved Git refs and record a new operation;
- export bookmarks to Git refs.

For genuine inspection, especially in the canonical root while another agent
may be working, pass `--ignore-working-copy`:

```bash
mise exec -- jj --ignore-working-copy log
mise exec -- jj --ignore-working-copy diff -r <rev> --stat
```

This skips the working-copy snapshot and the automatic Git import that goes
with it. It has limits:

- the view can be stale: files on disk and Git refs changed outside `jj` are
  not reflected;
- it does not make a mutating subcommand safe. `jj --ignore-working-copy
  rebase ...` still rewrites commits.

Read-only Git plumbing is also acceptable for inspection: `git rev-parse`,
`git cat-file`, `git ls-tree`, `git diff-tree`, `git ls-remote`. Git porcelain
that moves refs, `HEAD`, or the index (`git commit`, `git checkout`,
`git switch`, `git reset`, `git rebase`, `git stash`) is not part of the
normal workflow; it bypasses `jj` and forces a later import to reconcile the
difference.

## 7. Git-only exception

Some tasks genuinely need a real `.git` directory:

- dogfooding SlashIt's own Git worktree backend;
- reproducing the behavior of an external plain-Git contributor;
- `git bisect`;
- third-party tools that require `.git`.

For these, create a disposable independent clone from the canonical
repository root:

```bash
git clone https://github.com/BarraDev/slashit.git ../workspaces/<slug>-git
```

Delete the clone when the task is done.

Never run `git worktree add` against the canonical `.git`. Git worktrees
register themselves in the canonical repository's `.git/worktrees/`, add refs
and `HEAD`s that `jj` then imports, and tie a throwaway experiment to the
shared store. The same applies to pointing a SlashIt development build at the
canonical root as a project: the product would create its task worktrees
against the canonical `.git`. Use a `<slug>-git` clone as the project instead.

JJ developer workspaces have no `.git` directory. This is expected.

`jj` imports the refs and `HEAD` of every Git worktree registered in the
canonical `.git`, so a worktree made there shows up as a stray bookmark in
the shared store, and its `HEAD` moves under `jj`'s feet. Making one
"temporarily" is not harmless. `git worktree list` run in the canonical root
shows what is registered; report a worktree you did not create instead of
removing it.

`jj git init --colocate` inside a Git worktree is refused ("Cannot create a
colocated jj repo inside a Git worktree", checked with the pinned `jj`), so a
worktree cannot be converted into a JJ workspace. For a real `.git` use the
independent clone above, which is its own repository.

### When the preferred JJ operation fails

A failing `jj` command is information, not an obstacle to route around.
Switching to Git porcelain or to another kind of checkout leaves a state `jj`
did not make and a later import has to reconcile, which is how a correction
ends up published as an empty commit. Recover inside the workflow:

| Symptom | Do |
|---|---|
| `jj workspace add` fails | Read the error. Usually the path exists or the working directory is wrong. Fix that; do not fall back to `git worktree add`. |
| "working copy is stale" | `mise exec -- jj workspace update-stale`, then repeat the preflight. |
| Conflicted bookmark (`??`) or divergent change | Do not push. The workspace that owns the change decides which side is kept. Report it; resolve with `jj bookmark set` or `jj abandon` only if you own it. |
| A push dry run shows anything but `add` or `move forward` | Stop (section 15). Never retry with a force option. |
| A tool needs a real `.git` | The Git-only exception above: an independent clone, not a worktree and not a colocation. |
| `jj` itself misbehaves | Check `mise exec -- jj --version` against the pin, and reproduce in a disposable repository (section 9). Report the failure; do not improvise another VCS flow. |

If a Git-only step really is the only way forward, record why in the report.

## 8. Mise and toolchain policy

Project tools come from the project `mise.toml`. Today it pins one tool:

```toml
[tools]
jj = "0.42.0"
```

Run it as `mise exec -- jj ...` so every workspace and every agent uses the
same version. A global `jj`, especially one tracking `latest`, can behave
differently from the pinned version while both operate on the same shared
repository store.

Rules:

- Do not add a tool to `mise.toml` for the convenience of one agent or one
  session.
- A new shared tool needs a stated reason in its pull request and must be
  exercised by CI.
- No lockfile is required beyond the exact version pin.

### Rust toolchain

The Rust version is pinned in one place, `rust-toolchain.toml` at the
repository root. rustup selects it for any `cargo` or `rustc` run inside a
checkout, including CI and the release workflow, so there is no `stable`
selector and no version literal in the workflows. Outside the repository
nothing changes: your global default toolchain is untouched.

- Install it with `rustup toolchain install` (no argument) from inside the
  checkout. By default rustup also installs it on first use.
- The file pins only the compiler (profile `minimal`). Components and targets
  are added by the jobs that need them (`clippy`, `wasm32-unknown-unknown`,
  the macOS release targets), so a checkout or job does not carry
  capabilities it does not use. Developers add `clippy` and `rustfmt`
  themselves (`rustup component add clippy rustfmt`); rustup applies them to
  the pinned toolchain.
- A `cargo` that bypasses the rustup proxies (a distribution-packaged Rust
  on `PATH` ahead of `~/.cargo/bin`) also bypasses the file. Check with
  `rustc --version` inside the checkout.
- This is a toolchain pin, not an MSRV declaration; `Cargo.toml` carries no
  `rust-version`.
- Bump it deliberately in its own pull request: change the `channel`, run the
  exact Clippy command from CI, and address any new lints or warnings.

## 9. Disposable JJ experiments

Checking how `jj` behaves, for example before documenting a workflow, belongs
in a throwaway repository, never in the shared store. The pinned `jj` comes
from the project `mise.toml`, but `mise -C <dir>` and `mise exec --cd <dir>`
run the command *in* `<dir>`. Pointing either at a SlashIt checkout to get
the pinned version makes every experimental command act on the real
repository.

Instead:

1. Resolve the pinned binary to an absolute path from a SlashIt checkout,
   then leave it. Give the experiment its own identity and an empty `jj`
   config, so neither personal settings nor any config file is involved:

   ```bash
   JJ_BIN=$(mise which jj)   # run inside a SlashIt checkout
   SANDBOX=$(mktemp -d)
   : >"$SANDBOX/config.toml"
   export JJ_CONFIG="$SANDBOX/config.toml"
   export JJ_USER="Sandbox" JJ_EMAIL="sandbox@example.invalid"
   git init --bare "$SANDBOX/remote.git"
   mkdir "$SANDBOX/repo" && cd "$SANDBOX/repo"
   pwd                       # must print the sandbox path
   "$JJ_BIN" git init --colocate .
   "$JJ_BIN" git remote add origin "file://$SANDBOX/remote.git"
   ```

2. Run every experimental command as `"$JJ_BIN" ...` with the sandbox as the
   current directory, and confirm `pwd` again after steps that change
   directory.
3. Before any experimental push, prove the remote belongs to the sandbox:
   `"$JJ_BIN" git remote list`, `git config --get-all remote.origin.url`,
   and `git config --get-all remote.origin.pushurl` must resolve inside
   `$SANDBOX` (a push URL may be absent), and
   `git config --get-regexp '^url\.'` must show no URL rewrite. Stop if any
   of them names GitHub, `BarraDev`, or a SlashIt checkout.
4. Delete the sandbox when the evidence is recorded.

Never use the production GitHub remote for workflow experiments.

## 10. Cargo target policy

Policy: **per-workspace target**. Each workspace builds into its own
`target/` at the workspace root. `.cargo/config.toml` sets
`target-dir = "target"`, which resolves relative to the workspace. Do not
set `CARGO_TARGET_DIR` in your shell or agent environment: it overrides the
config file and silently turns every workspace's builds into a shared target.

Why:

- The acceptance harness (`crates/slashit-acceptance`) locates the application
  binary at `target/debug/slashit-ui` relative to the workspace root.
- Concurrent agents in different workspaces must not overwrite each other's
  application binaries and build artifacts.
- A shared target directory would also share Cargo's build lock, so one
  agent's build would block another's.

Operational rules:

- Keep roughly two or three active mutating workspaces; each `target/` is
  large.
- Delete the workspace's `target/` when closing the workspace (the `rm -rf` in
  section 5 does this).
- Experiments with a different target layout, such as a shared target or a
  compiler cache, belong in a disposable workspace, not in project config.
- Cargo's registry and Git download caches under `~/.cargo` remain shared
  globally. Only build output is per workspace.

### Resource safety

Diagnose capacity before a large build, not after it fails:

```bash
df -h . "${TMPDIR:-/tmp}"; free -g
```

A `/tmp` mounted as tmpfs consumes memory, so leftovers there can starve a
build as surely as a full disk. Cap build parallelism (`cargo ... -j <n>`)
when memory is short.

Cleanup is limited to what the agent owns:

- Allowed without asking: the `target/` of your own workspace, and temporary
  files you created.
- Needs explicit authorization: anything else, including other workspaces and
  their `target/`, shared Cargo caches, `~/.cargo`, `~/.rustup` and installed
  Rust toolchains, Git worktrees you did not create, and any directory whose
  owner you cannot name. Removing a toolchain or cache to make room is not a
  routine diagnosis step; it breaks other workspaces' builds and may be slow
  or impossible to restore.
- Report leftovers you find (stale worktrees, large temporary trees) with
  their paths and sizes instead of removing them.

## 11. Agent and subagent model

- **One mutating owner per workspace.** The owner is the only process that
  edits files, runs `jj` mutations, or builds there.
- **Read-only parallel reviewers** are useful for bounded, independent
  questions. They may read a shared workspace but must not write to it or
  start builds that contend with the owner's.
- **No nested subagent trees.** The main agent spawns subagents; subagents do
  not spawn their own.
- **The main agent re-verifies.** Subagent output is evidence. Before a claim
  drives a decision, the main agent checks it against the code or tool
  output.
- **Adversarial review is proportional.** Use an independent adversarial
  reviewer for high-blast-radius or publication-shaping changes, not for
  routine edits.
- **Do not poll.** Check CI and review bots when a decision depends on them,
  not on a loop.
- **Stop at genuine decisions.** Product choices, scope changes, and anything
  requiring authorization go back to the maintainer instead of being guessed.

## 12. Reports and sessions

Each substantial unit ends with one authoritative report in
`../slashit-private/reports/`, named
`<YYYY-MM-DD>-<slug>.md`. A report records the starting state, what changed,
how it was validated, and the next action. An optional bounded worklog may sit
beside it. Full chat transcripts are not kept.

Reports are local, private evidence. They are not committed and are not
linked from public text. When a report contains a lesson that should outlive
it, rewrite that lesson into real project documentation (this file,
`AGENTS.md`, or an architecture doc).

Start a fresh agent session for each substantial unit. Long sessions
accumulate stale assumptions, and the report is the handoff.

## 13. Pull request and publication workflow

**Boundaries.** A pull request is a semantic, causal delivery unit: one
coherent change a reviewer can understand and a future reader can find. Do not
open one PR per review finding, and do not bundle unrelated changes.

**Stacks.** Stack PRs, for example with `gh stack`, only when a later change
genuinely depends on an earlier one. Every PR in a stack must be independently
truthful: its title, body, and diff describe what that PR alone does, and it
builds and passes its checks at its own tip. Settle the shape of a stack
before creating it; reshaping a published stack is expensive.

**Durable text.** PR titles and bodies, commit messages, and source comments
are read long after the work ends. Describe the problem, the change, and how
it was verified. Do not include internal work-tracking labels, session
narration, SHAs other than the current head, private report paths, or AI
attribution. See "No AI Attribution" in `AGENTS.md`.

**Pull request description.** It holds a durable change summary, the guarantees
the change makes, the verification of its exact head, and its material
limitations. It does not hold review histories, review dispositions, or test
counts, which a later head makes stale. Keep the description current with the
head it describes.

**Review findings.** Where practical, fix a review finding in the PR that
introduced the problem rather than in a follow-up PR, as a corrective child
change (section 5). Do not post transient agent-status comments; reply to
review threads with what changed.

Investigate a review claim before changing code (section 18, step 5). A
hypothetical issue is actionable when its execution conditions are feasible and
sufficient evidence demonstrates the defect. A test whose premise is invalid or
unreachable is not proof of a defect. Correct a verified defect within the
pull request's relevant scope, without a fixed limit on review rounds. Do not
change code only to satisfy a reviewer's preference.

Record each disposition where it belongs. An inline finding is dispositioned in
its original thread. An outside-diff finding, which GitHub cannot attach to a
line, is dispositioned in a concise pull request conversation comment that links
to the review it came from. Neither the description nor those comments repeat
review histories or old test counts.

**Evidence.** Hosted CI is evidence, not complete proof. For example, it does not run
tests marked `#[ignore]`, such as the PTY tests. Run the relevant
local checks too, and do not merge with a known blocker open.

**Authorization gates.**

| Operation | Gate |
|---|---|
| Edits, `jj` changes, builds, and tests in your own workspace | None |
| Creating a publication bookmark, pushing, and creating or editing PRs, issues, or comments | Explicit authorization for that publication |
| Abandoning or deleting work or workspaces you do not own | Explicit authorization from the owner |
| Merging, force-pushing or otherwise rewriting a published checkpoint, deleting remote branches or tags, and changing repository or GitHub settings | The repository owner's explicit approval, every time |

## 14. Merge gates and security checks

Several kinds of control apply to a merge. Only the first is enforced as a merge gate by GitHub.

**GitHub-enforced: ruleset `Main Protect` (ID 24351287, active).** Verified
against the ruleset on 2026-11-06:

- Changes reach the default branch through a pull request, with zero required
  approving reviews.
- Squash is the only allowed merge method, and history must be linear.
- Non-fast-forward updates and deletion of `main` are refused.
- No bypass actors.
- `require_extra_approval_for_unattributed_changes` is `true`. The ruleset
  read-back shows the setting, but this document does not verify its effect on
  a merge.
- No required status checks. GitHub does not block a merge on a red or pending
  CI run, so the CI requirement below is procedural.

**Repository-owner merge policy (procedural).** Whoever merges applies the
rules in this section. GitHub does not enforce them, and merging is the
owner's decision (`AGENTS.md`, Authorization).

**Hosted CI (procedural).** Wait for green before merging. Every functional check in `ci.yml`:

- Agent docs
- Dogfood supervisor harness
- Lint and structural checks
- Backend and harness tests
- Frontend tests and build
- Desktop acceptance / product shard 1, 2 and 3 (shard 2 also runs the harness suite)
- Compile check (windows-latest)
- IPC tests (windows-latest)
- Updater transport tests (windows-latest)
- Durable write tests (ubuntu-22.04, windows-latest)

The macOS compile, updater transport and durable write checks are not part of
pull request CI. `macos-validation.yml` runs them weekly on the default branch
and on demand, and a release requires a run on its exact commit
([`releasing.md`](releasing.md#5-publish-the-draft)).

**Advisory; may finish after the merge.**

- CodeQL (GitHub default setup: Actions, JavaScript/TypeScript and Rust, on
  pull requests, pushes to `main`, and weekly). A pending CodeQL run does not
  block a merge once the functional checks are green. A CodeQL check that has
  already finished red must be inspected before merging. A confirmed false
  positive is dismissed in the code scanning alert with a factual reason;
  do not rewrite otherwise-correct code, including test code, just to turn
  the check green.
- CodeRabbit. It is advisory and is governed by section 18. It is not a merge
  gate, and a new head does not by itself require a new review. A review counts
  only for the commit it names. A rate-limited, skipped, or outdated review is
  NOT REVIEWED, not a passed review, and the pull request must say so.

Neither advisory check replaces the enforced gates above or the owner's
approval.

**Asynchronous and periodic.** Review the repository's Security tab weekly or
once per development round:

- Dependabot alerts: triage Critical and High within one working day; batch
  Medium and Low into a periodic dependency update.
- Secret scanning alerts. Push protection is enabled, so a push containing a
  detected secret is rejected before it reaches GitHub.
- New CodeQL alerts on `main`, from post-merge and weekly runs. They stay
  actionable even though CodeQL does not gate the pull request.

**Review dispositions.** Before a pull request merges, every review thread and
every review-body finding has a recorded disposition, stated in the pull request:

- FIXED: the code change, with the commit and the test that proves it.
- INVALID: why the finding does not apply.
- ACCEPTED: the limitation, and that the owner accepted it.
- DEFERRED: the Issue or pull request that tracks it.
- NOT REVIEWED: a reviewer that was skipped, rate-limited, or reviewed only an
  earlier commit. A merge on a head that reviewer did not review says so in the
  pull request.

A thread that is resolved without one of these dispositions does not count.

A reviewer's acknowledgement also satisfies the disposition for a thread, and
needs no redundant reply, when all of these hold: the original finding is
identifiable; the correcting commit exists on the pull request branch; source
or test evidence supports the correction; the reviewer explicitly acknowledges
that fix; and the thread is resolved. The acknowledgement covers the reviewed
correction only, not later heads, and it does not renew a Human Review
approval. The five dispositions above keep their meanings.

An unresolved finding that would change behavior, persistence or authorization
blocks the merge.

## 15. Failure gates

Stop and report instead of guessing when:

- the exact base a unit was asked to start from has moved;
- a rebase or other command would rewrite a published checkpoint;
- the local publication bookmark and `<bookmark>@origin` differ before a
  correction is published;
- a developer workspace being cleaned up still holds unique work;
- a publication dry run shows anything other than `add` or `move forward`
  for the intended bookmark, or lists any other bookmark;
- a bookmark operation could schedule a remote deletion;
- it cannot be proven that removing a workspace loses nothing;
- a sandbox remote or push URL resolves outside the sandbox;
- the preflight (section 5) disagrees with what you were told;
- the next step would use a different VCS or checkout kind because a `jj`
  operation failed (section 7);
- reading the published branch back shows a head or content other than the
  one you tested.

## 16. Verification discipline

A claim of success needs evidence that is about the thing being claimed.
These substitutes are common and wrong:

| Substitute | Why it fails | Check instead |
|---|---|---|
| The last line of `cargo test ... \| tail` | The pipeline's status is `tail`'s. A failing run looks successful. | Run without the pipe and read `$?`, or use `set -o pipefail`, or write to a file and check the status first. |
| A passing run | It may have run another revision, or with uncommitted edits. | Record the commit ID before and after the run and keep `jj status` clean (section 5, Review corrections). |
| A successful push or commit | It proves a ref moved, not that the content is there. | `scripts/verify-published-commit.sh`. |
| A passing local merge of two branches | It validates that union only. Two unmerged pull requests are not integrated by it, and the merge that eventually lands may resolve differently. | Say "validated on a local union"; re-validate after the first PR merges, on the exact tree to be published. |
| An old CodeRabbit review | A review of an earlier commit says nothing about the head, and a rate-limited run is not a review. | Compare the review's `commit_id` with the PR head: `gh api repos/BarraDev/slashit/pulls/<n>/reviews --jq '.[] \| {user: .user.login, commit_id}'`. |
| "CI is green" while jobs run | A check with no conclusion is pending. | `gh pr view <n> -R BarraDev/slashit --json statusCheckRollup`; report pending checks as pending. |

Local tests show how the code behaves in the tests. They do not demonstrate
power-loss durability, behavior on an operating system other than the one they
ran on, or anything the hosted `ignore`d tests cover. State those limits in
the report instead of implying them.

### Ignored tests and the legacy Playwright suite

Ignored tests are never run in CI, so a change that touches their area needs a
local run that is named in the report. List them with
`cargo test -p slashit-ui -- --list --ignored`, then run one by its full name
with `cargo test -p slashit-ui -- --ignored --exact <name>`.

- `src-tauri/src/pty/tests.rs` spawns real shells and needs a Unix shell. Some
  tests change `SHELL` for the whole process, so run them one at a time.
- `src-tauri/src/host_process.rs` has two ignored tests that need network and
  an AppImage launch (`APPDIR` set).
- `src-tauri/src/agents/runner.rs` has two ignored tests. One runs the real Claude
  Code CLI, which needs a login and spends tokens. The other is a probe helper that
  does nothing unless `SLASHIT_ISOLATED_SETTINGS_OUT` is set.

The root `tests/e2e/` specs (15 files), `playwright.config.ts`, `package.json`
and `package-lock.json` form a Playwright suite that is not part of the
maintained acceptance path. Findings as of this writing:

- No workflow under `.github/`, no script under `scripts/` and no documented
  development command runs `playwright` or `npm run test:e2e*`. The Rust
  acceptance harness (`crates/slashit-acceptance`) says no Node, npm, Bun or
  WebdriverIO is involved.
- One consumer remains: `scripts/release-preflight.sh` reads the `version` in
  `package.json` and refuses a release whose version differs (see
  `docs/releasing.md`).
- The specs were not run for this note, so their current pass state is unknown.

Recommended separate cleanup, only with the owner's agreement: first move the
release version check off `package.json` (updating `scripts/release-preflight.sh`,
`scripts/test-release-preflight.sh` and `docs/releasing.md`), then remove
`tests/e2e/`, `playwright.config.ts`, `package.json`, `package-lock.json`, and the
`playwright-report/` and `test-results/` entries in `.gitignore`.

## 17. Change size and review standards

These standards apply to backend, frontend, Tauri IPC, integration, and
architecture work alike. They refine the rules above; they do not replace them.

- **Callers first.** Before changing a shared function, type, or interface, find
  every caller and indirect reference: Tauri command names used by `invoke`,
  entries in the `generate_handler!` list, tests, and scripts. Fix the root
  cause once, in the shared code.
- **Simple before general.** Prefer an existing project mechanism, then plain
  code, over a new abstraction, wrapper, option, or dependency. Remove redundant
  code only after confirming it has no caller and protects no invariant.
- **Keep safeguards.** Code that looks redundant or unused can still enforce
  authorization (for example `GuiMutation` admission), durable persistence and
  write ordering, checkout ownership, provider leases, or recovery evidence.
  Establish its purpose before removing it, and never remove such code to
  shorten a diff.
- **Evidence for findings.** A review finding states a reproduction, a reachable
  failure path, or a violated invariant, and it is checked against the current
  code before it is reported.
- **Established behavior stability.** Treat established, previously released
  behavior as stable. Modify existing shared behavior only for a reproduced
  defect, a proven violated invariant, or an unavoidable requirement of an
  explicitly authorized feature. Before changing it, identify affected callers,
  established invariants, compatibility consequences, and narrower alternatives.
  Passing tests or AI reviewer agreement alone is not sufficient justification.
  Do not perform opportunistic refactoring or cleanup. If the required correction
  exceeds the authorized scope, stop and request an explicit decision.
- **Verify current state first.** Before proposing implementation work, check the
  finding against the current intended base commit and relevant existing tests.
  Historical documentation and older source revisions may explain past behavior,
  but are not evidence of current implementation. Explicitly identify when a
  reported defect has already been fixed.
- **Coverage by risk.** Choose regression tests by the correctness and safety
  risk of the change, not by a fixed count. Behavior that protects data,
  authorization, or ownership needs tests for its failure and negative paths.
  Comment-only and documentation-only changes need no test run beyond the
  documentation check.
- **Limitations.** Record a significant intentional limitation where the code or
  its nearest `AGENTS.md` describes it, with the condition that would justify
  revisiting it.
- **Gates stay authoritative.** A clean review verdict does not replace hosted
  CI, exact-commit validation, or the publication gates in sections 13 and 14.

## 18. Pull request review lifecycle (CodeRabbit)

CodeRabbit is advisory (section 14). It does not replace local checks (section
16) or hosted CI. Its review events are a shared, rate-limited resource, so
request them deliberately. The repository settings are in `.coderabbit.yaml`.

### Capacity

Read the capacity of the account, not the documentation. Run
`@coderabbitai rate limit` on the pull request. It reports whether a review is
available now and, if not, when to try again. Checking does not use a review.

- The review run configuration on PR #281 (2026-10-29) shows the plan
  **Advanced**. The layers were "Repository YAML (base), Repository UI
  (inherited)". The free and OSS numbers do not apply to this repository.
- Advanced, as documented: 10 PR reviews per hour per developer at base, with
  a lower refill rate under the Fair Usage bands at high recent volume. Free
  gives PR summaries only, with code reviews through the IDE and CLI. OSS uses
  a separate tier that depends on repository popularity.
- The allowance is per developer and rolling.

### Commands

| Command | Starts a review (one event) | Use |
|---|---|---|
| `@coderabbitai review` | Yes | Review the commits pushed since the last review. The usual request. |
| `@coderabbitai full review` | Yes | Review every file again. Use only when an incremental review cannot cover the change. |
| `@coderabbitai rate limit` (also `rate-limit`, `limits`, `quota`) | No | Check capacity before requesting a review. |
| `@coderabbitai reviews remaining?` | No | Plain question; reports the same status. |
| `@coderabbitai pause` (also `ignore`) | No | Stop automatic reviews on a PR that is not ready for feedback. |
| `@coderabbitai resume` | Starts an incremental review of the commits pushed while paused. Counts as one event (inferred from the rate-limit table; the command page does not state the count). | Restart automatic reviews. Usually unnecessary with `auto_incremental_review: false`. |
| `@coderabbitai ignore` in the PR description | No | Stops automatic reviews. A manual `review` still works. |

A blocked or rate-limited request does not consume a review. A check named
"CodeRabbit" with the conclusion "neutral" and the title "Review rate limited"
is not a review. Neither is a "skipping" status.

### Lifecycle

1. **Local first.** Run the tests, focused adversarial reviews, clippy, and
   rustfmt before requesting review (sections 5 and 16). Review events spent on
   known failures are wasted.
2. **Draft during implementation.** Open the PR as a draft with
   `gh pr create --draft -R BarraDev/slashit`. Drafts are not reviewed while
   `drafts: false`. The SlashIt application cannot create draft PRs yet.
3. **Ready for review.** Run `gh pr ready <n> -R BarraDev/slashit`. The
   rate-limit table counts marking a draft ready as one review event.
4. **Pushes are silent.** With `auto_incremental_review: false`, a push does not
   start a review. Keep the branch stable while findings are investigated.
5. **Investigate before changing code.** For each finding: Claim → Reproduce →
   Assess impact → Decide → Fix if justified → Verify → Document. Reproduce it
   against the exact commit and record the result in the reply.
6. **Batch, then review once.** Put related corrections in one child change
   (section 5, Review corrections). Check capacity with `rate limit`, then post
   one `@coderabbitai review`. Post `full review` only when justified.
7. **Verify the review.** Compare the review's `commit_id` with the PR head, as
   section 16 describes. A review of an older commit says nothing about the
   head, which stays NOT REVIEWED (section 14). Do not request a review after
   each fix or documentation-only change; request one under step 6 or when the
   owner asks.
8. **Merge is the owner's decision** (section 14). The review verdict does not
   replace hosted CI or the owner's approval.

### Configuration

`reviews.auto_review` in `.coderabbit.yaml`:

- `drafts: false` (the default, now explicit): draft PRs are skipped.
- `auto_incremental_review: false`: pushes do not start reviews. The first review
  on opening remains automatic, according to the documentation.
- `auto_pause_after_reviewed_commits: 2` (default `5`; `0` never pauses): a
  second line of defense if incremental reviews are enabled again.
- `base_branches: [".*"]` (unchanged): stacked PRs target other PR branches
  (section 13), so restricting the base branches would leave stacks unreviewed.
- `inheritance: true` (unchanged). The repository file is the base layer. The
  review metadata also lists "Repository UI (inherited)", so dashboard settings
  can change behavior. When observed behavior differs from this file, check the
  CodeRabbit dashboard first.

Keep the review profile, path instructions, and custom checks unchanged. Do not
disable CI or all automatic reviews to save capacity.

### Verified and unverified

- Verified: the file is valid YAML and validates against CodeRabbit's published
  schema with zero errors. The schema defaults match the documentation. No CI
  workflow references CodeRabbit.
- Not verified by a live run: that the first review still starts on opening
  with `auto_incremental_review: false`; that a draft marked ready is reviewed;
  and whether dashboard settings override the file. Verify these on the next
  real PR by reading the check runs. Do not spend review events only to test
  settings.

### Known gap

SlashIt creates pull requests without a draft option. Until that changes, open
a PR that needs time in draft form with `gh pr create --draft`.

## 19. The isolated dogfood instance

The dogfood instance is the desktop development build that a maintainer runs
for SlashIt's own dogfooding. It is deliberately isolated: the owner's real
application state, and the instance's state, stay apart even though both run
under the same login.

### The declared environment

The instance always launches with exactly these values, never with XDG
defaults derived from `HOME`:

| Variable | Value | Why |
|---|---|---|
| `XDG_CONFIG_HOME` | `~/.local/state/slashit-dogfood/config` | isolated configuration and secrets |
| `XDG_DATA_HOME` | `~/.local/state/slashit-dogfood/data` | isolated project data; the dogfood development checkout and its task worktrees live under here |
| `XDG_CACHE_HOME` | `~/.local/state/slashit-dogfood/cache` | regenerable caches |
| `XDG_STATE_HOME` | `~/.local/state/slashit-dogfood` | isolated state home |
| `XDG_RUNTIME_DIR` | `/run/user/<uid>/slashit-dogfood` | isolated socket and PID file: `/run/user/<uid>/slashit-dogfood/slashit-app/slashit.sock` is this instance's control endpoint |
| `GH_CONFIG_DIR` | `~/.config/gh` | real GitHub credentials, deliberately shared |
| `HOME` | the real home | the desktop session's display and PATH flow through unchanged |

Integrated terminals (`src-tauri/src/pty/terminal_env.rs`) do not get the
redirected `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME` or
`XDG_STATE_HOME`: a value inside the redirected `XDG_STATE_HOME` is replaced by
the daily default, so the shell is the owner's daily shell. `XDG_RUNTIME_DIR`
is the one deliberate exception and stays the instance's. To keep a value that
sits inside the redirected state home, set `SLASHIT_TERMINAL_<NAME>` (for
example `SLASHIT_TERMINAL_XDG_CONFIG_HOME`) to the exact value the terminal
should receive.

### Launch and supervision

`scripts/supervise-dogfood.sh` is the mechanism. Run it with `start`, `run`,
`stop`, `restart`, `status`, `verify` or `env` (see the script header). Its
responsibilities:

- **One declared layout.** The binary, the verified CLI and the script live in
  the same workspace checkout, and the script resolves that checkout from its
  own location, so the layout is declared in exactly one place. The systemd
  user unit shares it by running the script's `run` verb rather than naming
  the binary.
- **Explicit environment.** A start spawns the binary with only the declared
  `XDG_*` and `GH_CONFIG_DIR` values set, then reads the new PID's
  `/proc/<pid>/environ` and refuses, loudly, if the running process does not
  carry the declaration. A declared value that would equal the default
  directory derived from `HOME` (`~/.config`, `~/.local/share`, `~/.cache`,
  `~/.local/state`, `/run/user/<uid>`) also refuses. Repeated and trailing
  slashes are normalized before that comparison, and the same normalized form
  is used for HOME. A declared path, or HOME, that contains a `.` or `..`
  component is refused outright, because `$HOME/.local/state/.` names the
  default directory without spelling it. The comparison is lexical: symbolic
  links are not resolved, so a link that points at a default directory is not
  detected, and the directory a path names is never changed by the check.
- **Linux only.** The supervisor and its test suite need `/proc`, `flock(1)`,
  `setsid(1)` and the systemd user unit. On any other platform the script
  exits 1 with `unsupported platform` before it uses them. macOS and Windows
  support is not implemented.
- **One instance, serially supervised.** `start`, `run`, `stop` and `restart`
  take an advisory `flock` on the supervisor directory first, so concurrent
  lifecycle operations refuse instead of interleaving. The FIRST check of a
  `start` (and of `run`) is the control socket: a start refuses while an
  instance already answers, and refuses an ambiguous socket path (present
  without a verified answer) before any binary handling.
- **Verified binary and CLI.** A start refuses a binary that does not answer
  `--version` (unknown provenance) and, equally, the CLI used for endpoint
  verification: `status` and `verify` never trust `slashit` found on PATH,
  only the CLI beside the binary or the one named in `SLASHIT_DOGFOOD_CLI`,
  and a CLI that does not answer `--version` is refused. `status` reports the
  recorded binary path, the launch-time commit of the checkout the binary was
  built in, the PID and the endpoint; where the endpoint cannot be checked
  because no verified CLI is available, it says "cannot verify (no CLI)"
  instead of claiming `stopped`, and `verify` says the same instead of "no
  instance answers".
- **Endpoint verification.** `start` and `verify` confirm the instance
  through `slashit --endpoint ... ping`, including that the answering PID and
  endpoint are the declared ones.
- **Identity and endpoint evidence before any signal or quit.** A pid written
  in the launch record is never signaled on its own. `start` and `run` record
  the instance's boot id and start time (`/proc/<pid>/stat`, field 22), and a
  stop or restart acts on a process only while both still match. When the
  endpoint answers, a stop or restart acts on the answering pid only when all
  of these hold, and otherwise refuses before any `quit`, TERM or KILL: the
  launch record, if it names a pid, names that same pid with a matching
  identity; the answer declares mode `gui` and the declared endpoint; the pid's
  identity can be read and its process environment carries the declared
  `XDG_*` and `GH_CONFIG_DIR` values; and the identity is read again after the
  environment, so both reads describe the same process. With no answer, a
  matching launch record is signaled only when its process carries the declared
  environment. A record that names a pid whose identity is missing, malformed
  or unreadable is refused, never signaled; a record that names a pid now held
  by a different process (or left over from a previous boot) is reported as
  stale and is not signaled. `stop --force` escalates to SIGTERM and then
  SIGKILL, and only to the verified process. Operator recovery for a refused
  record: inspect the pid (for example `ps -o pid,lstart,args -p <pid>`); if it
  is not the instance, remove the record file
  `~/.local/state/slashit-dogfood/supervisor/instance` by hand; if it is the
  instance, end it by hand.
- **Limits of that evidence.** The environment is not an authentication. The
  declared values are set by the launcher, and any process of the same user can
  read and copy them, so a same-user process that carries the declared values
  and answers on the socket passes these checks. The checks guard against stale
  records, reused pids, manual launches with another environment, and unrelated
  processes that did not declare this environment. They do not defend against a
  deliberate same-user process. The answering pid is not bound to the socket
  path by the kernel in these checks. The identity is re-read immediately before
  each signal, but the instant between that read and `kill(2)` is not closed.
  Bash has no pidfd, so a pid reused within that window is not excluded in
  theory; the window is about a millisecond, and Linux allocates pids
  sequentially. The re-read that follows the environment check is covered by a
  deterministic case, which needs no pid reuse: PATH shims report a changed
  start time once the environment has been read. That case shows the re-read
  refuses before any quit. The window between the re-read and `kill(2)` is not
  covered, because only a real pid reuse could exercise it. The suite also
  cannot force a crash between a spawn and its provisional record (see "Failed
  starts keep ownership"). None of these is a crash-safety guarantee.
- **Failed starts keep ownership.** `start` writes a provisional launch record
  (`state provisional`, with the child's identity) as soon as the child's pid is
  known, before it waits for readiness. A start that then fails (no answer
  within `SLASHIT_DOGFOOD_START_TIMEOUT`, a mode, endpoint or environment
  mismatch, the child exiting during startup, or a failed record write) ends
  that child by its verified identity, with TERM and then KILL, and exits 1.
  Four cases of a provisional record, and what each one allows:
  - **A live child with a verified identity.** `stop --force` ends it, by that
    identity. The next `start` refuses while it lives.
  - **A live child whose identity cannot be read.** Nothing is signaled. The
    record is kept, the next `start` refuses, and `stop --force` refuses with
    the reason. It is not a way around identity verification. Recovery is by
    hand: inspect the pid (for example `ps -o pid,lstart,args -p <pid>`), and
    end it yourself only if it is the instance.
  - **A child that has already exited.** The record is stale, and `stop` reports
    nothing to signal. `start` proceeds once the endpoint path is absent. If
    the exited child left its path behind, an operator removes it by hand first,
    as described in the stale-endpoint limitation below.
  - **Operator-required manual recovery.** Any record whose pid is live but
    unverifiable, and any endpoint path that exists without a verified answer,
    is resolved by an operator, never by `--force`.
  A verified record replaces the provisional one by an atomic rename. A write
  that fails for either record is a failed start and is never reported as
  success. The rename claims no durability, because no fsync is issued.
  If the provisional write itself fails, no record exists, and the start says
  so: a child whose identity was captured is ended by that identity, and a child
  that survives, or whose identity cannot be read, is reported with no record
  claim. Check it with `pgrep -a slashit-ui` and end it by hand if it is the
  instance. No fixture survives SIGKILL, so the branch where such a child
  survives it is checked by reading the code only.
  Known gap: if the spawn wrapper does not report the child's pid within 5
  seconds, the start fails without a record; check with `pgrep` before starting
  again. A supervisor killed while it waits leaves the same provisional record
  over a live child; `stop --force` ends that child when its identity is
  verified, and `start` proceeds once the child has exited. A short window
  remains between the spawn and the provisional record: the spawn wrapper's
  startup and one identity read. The provenance lookup now runs before the
  spawn, which shortens that window but does not close it. A supervisor killed
  inside it leaves a live child with no record. While that child has not yet
  bound its endpoint, a later `start` sees no answer and can launch a second
  instance. After a supervisor was killed mid-start, run `pgrep -a slashit-ui`
  before `start`. A child ended this way can leave its endpoint path behind, since
  the supervisor never unlinks a path after its recorded process ends. The next
  `start` then refuses that path as unverifiable until an operator has checked
  that no process owns it and removed it by hand (the stale-endpoint limitation
  below). Separately, a helper that inherited the lifecycle lock, such as a
  readiness-loop sleep or a CLI call bounded by `SLASHIT_DOGFOOD_CLI_TIMEOUT`,
  may hold that lock for a moment after its supervisor is killed; a lifecycle
  command then refuses with "another lifecycle operation" until it exits. That
  refusal signals nothing.
- **Backup before any restart.** `restart` needs a running instance. With
  nothing running or recorded it refuses before it stops or backs up anything,
  so a stopped instance comes back with `start`, which takes no backup.
  `restart` stops the instance over the
  control channel (so it can end its terminals cleanly; `stop --force`
  escalates to SIGTERM and SIGKILL and does not run that shutdown), then it
  copies exactly the compared snapshot set into
  `~/.local/state/slashit-dogfood/supervisor/backup/<stamp>/` and verifies the
  copy against a `sha256sum` manifest before starting anything new. After the
  start it compares checksums again and exits 1 with a file list when the
  state changed. The comparison and the backup exclude the supervisor's own
  directory, the cache, the instance's logs, the terminal session records
  file (which the application rewrites at every startup by design), and the
  workspace and Task Checkouts under `data/slashit-app/worktrees/`.
  Uncommitted checkout content is not a restart invariant; the checkouts
  survive a restart untouched, and comparing or backing them up would
  checksum whole `target/` build trees.
- **No healthy-instance churn.** A restart of a healthy instance is itself a
  state-changing operation: run it only under this procedure, never to
  "refresh" a working instance.

A healthy instance is verified from outside its window:

```bash
scripts/supervise-dogfood.sh status
scripts/supervise-dogfood.sh verify
```

### Build modes, frontend verification and recovery

Three build modes exist. They do not share a binary path:

| Mode | How it is built and run | Frontend | Binary |
|---|---|---|---|
| Development | `trunk serve` or `./dev.sh`; `cargo tauri dev` | loaded from `http://localhost:1420`; the supervisor refuses a start while nothing answers there | `target/debug/slashit-ui` (no sidecar) |
| Self-contained dogfood | `scripts/build-dogfood-app.sh`, then `scripts/supervise-dogfood.sh start` | embedded in the binary; no Trunk and no server at run time | `target/dogfood/slashit-ui`, with `slashit` and `slashit-ui.frontend` beside it |
| Production AppImage | the release pipeline (`docs/releasing.md`) | embedded | not supervised by this script |

- **Promotion.** `cargo tauri build` writes `target/debug/slashit-ui`, which
  `scripts/build-acceptance-app.sh` also overwrites with a binary that has no
  embedded frontend. The dogfood build therefore copies its binary and CLI into
  `target/dogfood/` and writes the sidecar there, last, through a rename. The
  sidecar `slashit-ui.frontend` records `mode=embedded`, the binary's `sha256`
  and the embedded WASM name. The supervisor treats a sidecar whose digest does
  not match the binary as stale and refuses it. Promoted artifacts live inside
  the workspace's `target/` and are regenerable. They are not Task data and are
  not part of the restart snapshot.
- **Source identity and one build at a time.** The sidecar also records the
  source: `vcs`, `commit` (a concrete commit id), `dirty`, `source_digest`,
  the promoted CLI's `cli_sha256`, and for JJ the `change` id. A Git checkout
  (colocated JJ included) uses `git rev-parse HEAD`, so a detached HEAD works
  and a branch name is never an identity. A JJ-only workspace, which has no
  `.git`, records the commit id of `@-`, the checkpoint that the empty working-copy
  commit `@` sits on, after JJ's working-copy snapshot. The `@` commit id changes
  at the next edit or describe, so it is not the recorded identity: an operator
  who adopts or checks such a build names `@-`. `dirty` means `@` is not empty. A
  build whose source has no commit identity (an unborn
  HEAD, no VCS, a failing or conflicted `jj`) is refused before it starts; there
  is no `unknown` or HEAD fallback. A dirty source is refused too: uncommitted
  Git changes, or a non-empty JJ `@`. Commit the Git change, or describe the JJ
  change and run `jj new`, then build; so every promoted sidecar has `dirty=no`.
  The identity is read again after the build
  and any difference, including an edit to an already-dirty file, refuses
  promotion. The binary is hashed from the staged copy that is renamed into
  place, and re-hashed just before the rename. `target/dogfood/.build.lock` is
  an `flock` held across build and publication; a second build is refused, and
  the kernel releases the lock when the holder dies. Linked Git worktrees and
  linked JJ workspaces share the primary checkout's `target/dogfood` and lock.
  Accepted gap: comparing identity before and after cannot see a source edit
  that is made during the build and reverted before it ends, and files that Git
  or JJ ignore are not covered. Closing it needs a build from an immutable export
  in a scratch directory, which gives up the incremental build caches.
- **Failure keeps the last good pair.** A failed trunk or cargo build publishes
  nothing. A failure during promotion restores the previously promoted binary,
  CLI and sidecar, so the sidecar always describes the binary beside it.
- **Frontend is not webview evidence.** `verify` proves the control channel,
  the endpoint and the declared environment. It states that the webview is not
  verified, because rendering needs a screenshot. A running instance whose
  binary was rebuilt after it started is reported as `STALE INSTANCE` and must
  be restarted to load the current frontend.
- **Backup retention.** `restart` keeps the newest five snapshots under
  `~/.local/state/slashit-dogfood/supervisor/backup/` and deletes older ones
  after each successful backup. WebKit's regenerable caches
  (`WebKitCache/`, `CacheStorage/`, `mediakeys/`, `hsts-storage.sqlite*`) are
  not compared or backed up. A reload rewrites the WebKit origin storage
  (`localstorage/`, `storage/`) that holds UI preferences; a restart reports
  those rewrites and does not fail on them. Application state still fails the
  restart.
- **Recovery after a reboot.** No systemd unit is enabled automatically. After
  a reboot, run `scripts/supervise-dogfood.sh start` (or, if the unit is
  installed, `systemctl --user start slashit-dogfood.service`), then `status`
  and `verify`. Check the persisted Task and Project records, and confirm the
  webview renders by looking at the window. Enabling autostart is a separate
  owner decision.
- **Quiesce ownership.** A restart closes admission with an operation id it
  generates (`sup-<pid>-<uuid>`) and reopens admission only for that id. A
  refused quiesce is reported with its reason (`shutdown` or `held`); the
  restart stops nothing and does not reopen the fence, because it never took
  it. A lost reply is treated as possibly taken, and only that operation is
  reopened. If a restart is killed after its quiesce was acknowledged, the
  instance refuses new work until it is stopped or resumed. No deadline is
  applied: the state is fail-closed and a cooperative stop still works. The
  operation id is written to `supervisor/quiesce` before the request is sent,
  so the operator can recover from it; the procedure is in
  "Abrupt interruption" below.
- **Abrupt interruption (SIGKILL, power loss, a crashed terminal).** A killed
  supervisor runs no cleanup, so admission can stay closed. Nothing reopens it
  on its own, and that is intended.
  - *Find the hold:* `scripts/supervise-dogfood.sh activity`. Exit 1 with
    `admission-quiesce:<operation>` means the record names the verified
    instance. `scripts/refresh-dogfood.sh --check` prints the same line. The
    record itself is `supervisor/quiesce` (owner-only): `operation`, `state`
    (`requested` means the request was written; the instance may not have
    closed admission), `pid`, `endpoint` and `recorded_at`. The instance does
    not report its admission state, so the record is the only evidence and
    `activity` treats a matching record as held.
  - *Confirm the instance:* `scripts/supervise-dogfood.sh verify`, then compare
    its answering pid with `pid` in the record. A stale record names a pid that
    no longer serves the endpoint (`activity` reports it as stale and not
    held). It grants nothing; the instance was started after that quiesce.
  - *Decide:* if the verified instance is the recorded pid and its work is what
    you expect, reopen admission: `scripts/supervise-dogfood.sh resume-quiesce`.
    It sends only the recorded id, and reports one of these outcomes:
    `admission reopened` (run `activity` again; exit 0 means idle); `does not
    hold admission` (that operation holds nothing; admission is unchanged, and
    a restart that still reports `held by another quiesce operation` is held
    by someone else, so use the stop-and-start path); `shutdown` (a shutdown
    fence holds admission closed and is never reopened: wait for it to finish,
    then start again); `could not be confirmed` (the record is kept; retry
    when the endpoint answers). If the instance is unverified, does not answer
    or you cannot tell who holds the quiesce, stop and start instead:
    `scripts/supervise-dogfood.sh stop`, then `start`. A graceful stop is
    allowed under a quiesce, and the new instance starts with admission open.
  - *Never:* delete `supervisor/quiesce` to clear a hold (the record is the
    only record of the id, and the instance is the only proof the hold is gone);
    edit it to another id; pass an id that you did not read from the record and
    match to the verified pid; run `stop --force`, `restart --force` or `kill`
    against a live instance to get past a hold (the hold is a fence, not a
    failure to clear); start a second instance while one answers; or remove any
    recovery or backup directory.
  - *A restart refuses while the record names the live pid:* it refuses before
    it quiesces or stops anything, forced or not, and does not overwrite the
    record. Run `resume-quiesce` first. A record for another pid does not block
    a restart; that restart replaces it.
- **Recovery copies.** An interrupted or divergent restart keeps the executable
  it captured under `~/.local/state/slashit-dogfood/supervisor/recover/`
  (`slashit-ui` and `slashit-ui.frontend`). Discover it with
  `scripts/refresh-dogfood.sh --check`, `scripts/supervise-dogfood.sh activity`
  or `ls -la ~/.local/state/slashit-dogfood/supervisor/recover`. While it
  exists, every restart refuses, forced or not, before it quiesces or stops
  anything, and nothing overwrites or deletes it.
  - *Identity:* `sha256sum recover/slashit-ui` and `grep '^commit=' recover/slashit-ui.frontend`.
    Compare them with `supervisor/instance` (its `sha256` and `commit` fields)
    and `supervisor/state-writer`.
  - *Provenance:* the frontend sidecar must say `mode=embedded` and `dirty=no`,
    and its commit must be the one the state writer records or a descendant of
    the one it records.
  - *Backup:* a divergent restart names its backup under
    `supervisor/backup/<stamp>/`. Compare `manifest.sha256` with the copy
    listed in the refusal before you decide anything.
  - *Still required when:* the instance is stopped and no start has succeeded
    since the copy was made; or the running build is not verified; or the
    state differs from the backup and the difference is not yet explained.
  - *No longer required when:* `scripts/supervise-dogfood.sh verify` and
    `status` show a verified instance running a build that descends from the
    copy's commit, and any state difference has been reviewed and accepted.
  - *Archive, never delete:* hold the lifecycle lock for the whole move, so no
    start, stop or restart can run between the check and the move. A separate
    `flock ... true` releases the lock before the move and protects nothing.
    Run this in one shell, from the state directory, with `set -eu` so any
    failure stops the move:
    `(set -eu; flock -n 9 || { echo "a lifecycle operation is running" >&2; exit 1; }; S=~/.local/state/slashit-dogfood/supervisor; mkdir -p "$S/recover-archive"; D="$S/recover-archive/$(date -u +%Y%m%dT%H%M%SZ)-$$"; mkdir "$D"; mv -T "$S/recover" "$D/recover") 9>~/.local/state/slashit-dogfood/supervisor/lifecycle.lock`.
    The `mkdir "$D"` (no `-p`) fails if the archive name already exists, and
    `mv -T` never moves the directory into an existing one, so nothing is
    overwritten.
  - *Restarting again is allowed when:* `supervisor/recover` is absent or empty,
    `activity` exits 0, and no other quiesce operation holds admission.
  - Do not remove the recovery directory or any backup directory with `rm`.

### Optional systemd user unit

`scripts/slashit-dogfood.service` runs `scripts/supervise-dogfood.sh run`,
which validates like `start` (ambient environment must agree with the
declaration, live-socket refusal, binary provenance) and then execs the
binary in the foreground with the declared environment, so `systemctl --user`
adds automatic restarts and journal logging. The unit carries explicit
`Environment=` entries mirroring the declaration; the binary and CLI
locations are not duplicated in the unit, because `run` resolves them from
the checkout the script belongs to. When the unit owns the instance,
lifecycle actions go through systemd; the script's `status` and `verify`
keep working because they check the control socket, and a scripted `start`
or a unit start still refuses a second instance. A verified backup comes only
from the script's `restart`, which needs a running instance. After
`systemctl --user stop`, `restart` refuses with `nothing found to operate on`
and backs up nothing. A stopped instance comes back with
`systemctl --user start slashit-dogfood.service` (no backup) or
`scripts/supervise-dogfood.sh start`.

**Deployment blocker: a stale endpoint after a crash.** Do not install or enable
the unit yet. The application removes its control socket only on a clean drop,
and a forced stop leaves it too. The next `run` or `start` then refuses that
path as unverifiable, so `Restart=on-failure` loops until an operator verifies
that no process owns the path and removes it by hand. The script does not
recover this automatically.

### Validating changes to the mechanism

`scripts/test-supervise-dogfood.sh` exercises the script against stub
binaries and a stub CLI inside a throwaway directory (125 checks in one clean
run). It is Linux only, and it runs through `TMPDIR` like any test, so a
scratch location can be chosen. CI runs it in the `supervisor-harness` job of
`.github/workflows/ci.yml`. Its cases cover: start, refusal of a second
start and of a concurrent lifecycle
operation, the `run` entry point's duplicate and ambient-environment
refusals, truthful cannot-verify reporting when the CLI is absent, refusing
default XDG values, the process-environment check, the binary and CLI
provenance gates, `status` and `stop`, the `--force` escalation, the
controlled restart with a checksum-verified backup over exactly the compared
snapshot set, and a caught state divergence. The process-identity cases use
disposable `sleep` processes as unrelated live pids: stale, mismatched,
previous-boot, missing, malformed and endpoint-disagreeing records must refuse
with their stated reason and leave the unrelated pid alive, and one
identity-matched control must still be stopped. With no launch record, an
endpoint answer must declare mode `gui`, the declared endpoint and the declared
environment before anything is quit or signaled: a foreign pid that fails any of
these is refused by stop, graceful or forced, and by restart, and it survives
with no `quit` sent. Failed starts must end their own child, and a failed
provisional or verified record write is covered: a failed provisional write is
reported without any record claim, with a readable identity and with an
unreadable one. XDG values
with trailing or repeated slashes must still refuse the default directories,
and so must `.` and `..` components in the declared values and in HOME. HOME
with a trailing slash, and a state base with one, are compared in normalized
form. An endpoint that names one process while the launch record names another
is refused by stop (forced and graceful) and by restart, before any quit or
signal, with both processes alive.

Every supervisor call in the suite is bounded by a timeout. The suite signals
only processes it started itself, or the supervisor and stub instance that its
own fixture carries. A disposable process is signaled only while its start time
still matches the one captured when the harness started it. A stub instance is
signaled only while its environment carries this run's fixture marker, a unique
temporary path that only this run's processes carry; for stub instances the
marker is the ownership check, and no start time is compared. It never matches
command lines to choose a target: a look-alike process with the supervisor's
command line survives the crash fixture, and a stale stub pid file that names an
unrelated process is not signaled. Outside that, the suite writes only to its
own temporary directory.

Fault injection: each protection removed in a scratch copy was detected by the
suite (the harness pattern-kill, the endpoint and record disagreement check,
the `.`/`..` gate, HOME normalization, the Linux guard, and the cleanup
ownership check). The identity re-read after the environment check is covered
by the shim case described above; removing it is detected by that case.
