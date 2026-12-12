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

Each step is written before the next and is idempotent; repeat Apply with the
same identities to continue. After a restart the branch, references and record
are compared: a branch that is exactly the verified replay is adopted, anything
else puts the recovery on an explicit **hold** that keeps both candidates. An
unfinished or held recovery makes the Task refuse approval and every other branch
change until Apply or Rollback settles it.

## Rollback

Before any decision on the recovered candidate and before publication, Rollback
restores the original tip, `base_commit`, `branch_origin` and arrival count from
the record. The recovered commit stays reachable from its own reference. After
approval or publication recovery is forward-only and Rollback refuses; remote
branches are never reset and approval and publication history are never erased.
