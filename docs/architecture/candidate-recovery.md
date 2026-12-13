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
resumes only from a state it can verify; it never guesses.

- Interrupted after the intent or the original reference, before any replay:
  Apply resumes, provided the Checkout has the Task branch checked out at the
  original candidate and is clean.
- Interrupted after the replay finished: a branch that is exactly the verified
  replay is adopted and the remaining steps run.
- A **detached** Checkout (or a different branch checked out) is refused with
  "does not have ... checked out": no branch or Task record moves and both
  candidates stay referenced. The original-candidate reference is created before
  that check, so it may exist after the refusal. Check the Task branch out again, then repeat
  Apply. A recovery already on hold for that reason is retried the same way.
- A rebase left **in progress** is neither continued nor aborted by SlashIt:
  an application lease cannot exclude external writers to the Checkout. Apply
  refuses and keeps the recovery on an explicit hold with both candidates
  referenced; a person must inspect and settle the Checkout by hand. SlashIt
  does not promise that a repeated Apply or Rollback can continue it.
- Any other unexpected branch or record state also puts the recovery on an
  explicit **hold** that keeps both candidates.

An unfinished or held recovery makes the Task refuse approval and every other
branch change until Apply or Rollback settles it.

## Preconditions that refuse before any change

- **Durability.** The Task board's directory must be synchronizable. A board
  write on a filesystem that cannot synchronize directories
  (`DirectorySync::Unsupported`: some network and FUSE filesystems, and a
  Windows volume that refuses the directory flush) is reported as unconfirmed,
  not as durable: the Apply or Rollback write that records intent returns an
  unconfirmed-durability error before any Git step, and a repeat refuses until the
  filesystem can answer. The confirmation is a best-effort probe of the board
  directory made after the save, not a result of the save itself; because it
  fails closed, Rollback can never complete on a filesystem that cannot
  synchronize directories. Preview does not probe the filesystem.
  Guarantees per platform are in `crates/slashit-durable-fs/src/lib.rs`
  (Linux/Unix `fsync` of file and directory; macOS `F_FULLFSYNC` for files;
  Windows `FlushFileBuffers` on a backup-semantics directory handle, which
  Microsoft does not document). Shared persistence semantics are unchanged.
- **Push destination.** Publication pushes to `origin`. Preview and Apply read
  the Task branch back from `origin`'s push URL and refuse when `origin` has
  more than one push URL. The push names `origin` and an explicit refspec, so
  `branch.<name>.pushRemote`, `remote.pushDefault`, `remote.origin.push` and
  `push.default` do not change where or what it writes and are not consulted.
- **Author repair.** The private-email author repair rewrites the tip commit,
  which would no longer be the approved recovered commit. For a recovered
  candidate it is refused before the Task is reserved or any ref is exported or
  moved; the approved commit and its ancestry are unchanged.

## Rollback

Before any decision on the recovered candidate and before publication, Rollback
restores the original tip, `base_commit`, `branch_origin` and arrival count from
the record. The recovered commit stays reachable from its own reference. After
approval or publication recovery is forward-only and Rollback refuses; remote
branches are never reset and approval and publication history are never erased.
