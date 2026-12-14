# Candidate recovery

A Task stacked on a dependency's candidate carries that candidate's commits.
When the dependency is later squash-integrated into the default branch, the
Task's branch still lists the dependency's old commits, and a pull request from
it would republish them. For a Task that is **unapproved and unpublished**,
`slashit recover-candidate` repairs this without touching any decision a person
made: it replays exactly the Task's own commits (`base_commit..candidate`) onto
the integrated default branch and presents the result as a new Human Review
arrival.

Implementation: `src-tauri/src/commands/candidate_recovery.rs`. State:
`Task::candidate_recovery`. It reuses the Task lifecycle lease, the PR side-effect
reservation, `worktree::restack::Restack` and durable Task writes.

## Operations

All three are explicit CLI invocations. Approval and publication never rewrite a
candidate. Fetch the default branch first: nothing here fetches, so the target
is exactly what the preview showed.

```bash
slashit recover-candidate preview <task> [--target-branch main]   # read-only
slashit recover-candidate apply <task> --candidate <sha> --base <sha> \
    --target-branch <name> --target <sha> --dependency <task-id>   # identities from preview
slashit recover-candidate rollback <task>                          # before approval/publication
```

**Preview** writes no Task, branch or reference. It reports the candidate, the
recorded base and branch origin, the dependency and how its squash integration
was verified, the target revision, whether the recorded base is an ancestor of
the target (the historical mismatch), the Task's own changed paths, the paths
the replay would change, conflicts, the resulting tree and ancestry, and whether
the delta is limited to the Task's paths. `can_apply` is true only when nothing
refuses.

**Apply** revalidates every expected identity under the lifecycle lease, then:

1. records the intent durably;
2. creates `refs/slashit/candidate-recovery/<task>/<id>/original` (never overwritten);
3. replays the Task's commits and checks the tree equals the previewed tree;
4. creates the `.../recovered` reference and records phase `replayed`;
5. in one durable write, moves `base_commit` and `branch_origin` to the target,
   records a new Human Review arrival and records phase `recovered`.

The Task, Run, Checkout owner, dependency, checkout admission and review history
are unchanged. The new arrival has no decision: the recovered commit needs a fresh
Human approval of exactly that commit, and publication additionally verifies the
outgoing ancestry (target is an ancestor; only the recovered commits and paths
are outgoing).

Apply refuses an active Worker or helper, a dirty or mid-operation Checkout, a
changed candidate, base or target, an unverified or incomplete dependency, a
conflict, a delta beyond the Task's paths, an existing decision, any pull request
or publication state, and a branch another ref or Task also claims.

## Interruption

Each step is written before the next. Repeating Apply with the same identities
resumes only from a state it can verify; it never guesses. Only the cases below
are supported; anything else is a hold.

- Interrupted after the intent, before any replay: Apply resumes, provided the
  Checkout has the Task branch checked out at the original candidate and is
  clean. The original-candidate reference is created before the branch moves, so
  after an interruption right after the intent it **may not exist yet**.
- Interrupted after the replay finished: a branch that is exactly the verified
  replay is adopted and the remaining steps run.
- **Rollback** with the original-candidate reference missing (the intent was
  recorded and the reference was never created) rebuilds it only when the Task
  record, the exact branch tip and a clean registered Checkout prove the branch
  never moved and the recovered reference does not exist. Otherwise it holds
  and changes nothing; it never recreates a reference from a guess.
- A **detached** Checkout (or a different branch checked out) is refused with
  "does not have ... checked out": no branch or Task record moves. Whether the
  original reference exists after that refusal depends on how far the earlier
  attempt got; check with `git for-each-ref refs/slashit/candidate-recovery/`
  rather than assuming it. The original candidate is also the commit the Task
  record names (`original_tip`). Check the Task branch out again at the
  recorded tip, then repeat Apply or Rollback. Do this only when **no rebase is
  active** in the Checkout (`git status` reports no rebase, and neither
  `rebase-merge` nor `rebase-apply` exists in the Checkout's Git directory). If
  a rebase is active, do not check out the tip and do not retry: stop and follow
  the manual inspection procedure in the next bullet.
- A rebase left **in progress** is not supported. SlashIt neither continues nor
  aborts it, because the lifecycle lease cannot exclude external writers to the
  Checkout. Apply and Rollback refuse and keep the recovery on an explicit hold.
  Stop repeating either command. Leave the Checkout and every existing
  reference as they are, inspect and save the rebase state (`git status`,
  `.git/rebase-merge` of the Checkout's Git directory), and settle it by hand;
  a repeated Apply or Rollback is not a way to continue or settle it. Once the
  Checkout is back to a clean state, whether a hold can be retried is decided
  by the checks above, not assumed.
- Any other unexpected branch or record state also puts the recovery on an
  explicit **hold**.

An unfinished or held recovery makes the Task refuse approval and every other
branch change until it is settled.

## Preconditions that refuse before any change

- **Durability.** Every Task-board write recovery makes is judged by that
  write's own `slashit_durable_fs::Committed` result, `is_fully_durable()`,
  which aggregates the file's entry, the entries of any directories the write
  created and the board directory. A write whose entries cannot all be
  synchronized (`DirectorySync::Unsupported`: some network and FUSE
  filesystems, and a Windows volume that refuses the directory flush) is
  reported as in place but unconfirmed, never as durable: Apply or Rollback
  returns before any Git step, a repeat re-saves the board (the crate re-syncs
  an owed directory entry on the next write) and continues only when that write
  is fully durable, and a finished recovery is not reported settled until a
  write confirms it. On a filesystem that never can, Apply and Rollback cannot
  complete. Preview does not write. Guarantees per platform are in
  `crates/slashit-durable-fs/src/lib.rs` (Linux/Unix `fsync` of file and
  directory; macOS `F_FULLFSYNC` for files; Windows `FlushFileBuffers` on a
  backup-semantics directory handle, which Microsoft does not document).
- **Publication.** Recovery rewrites only an unpublished Task branch. Preview,
  Apply, resume and Rollback read the branch back from every configured
  remote's push URLs and from `branch.<name>.pushRemote` and
  `remote.pushDefault` (a remote name or a URL). The branch found on any of
  them is publication: recovery refuses (or, once started, holds with both
  candidates kept) and never touches the remote. A destination that cannot be
  read, or a missing `origin`, is a refusal, not evidence of absence. This is a
  point-in-time read; it cannot see a push made after it. The application's own
  push still names `origin` and an explicit refspec (`pushed_branch_head`).
- **Author repair.** The private-email author repair would rewrite the tip
  commit, which would no longer be the approved recovered commit. For a
  recovered candidate it is refused under the Task lifecycle lease, in the same
  admission that would end an owner, before any owner is ended, any email is
  set, any bookmark or branch is rewritten or `jj git export` runs. A recovery
  recorded while the repair waited for the lease is therefore still refused.

## Rollback

Before any decision on the recovered candidate and before publication, Rollback
restores the original tip, `base_commit`, `branch_origin` and arrival count from
the record. The recovered commit stays reachable from its own reference. After
approval or publication recovery is forward-only and Rollback refuses; remote
branches are never reset and approval and publication history are never erased.
