# Large-diff responsiveness: validation runbook

This is a runbook for a refresh that a human has authorized. Preparing it
started no instance and touched no desktop.

## Why the existing numbers are not enough

For a real 7.4 MiB patch the native Git cost (`git show` about 60-68 ms,
`git show --stat` about 40-43 ms) and the frontend parse (about 60 ms) are
small. They say nothing about rendering, layout or input latency in the
webview. The older synthetic fixture (400 files x 300 lines) also differs from
the real workload, which is one exceptionally large file: 124,240 added lines
in 8 new files, 115,126 of them in one generated text file.

## Payloads

1. **The held Task's real Changes view**: a Task whose candidate is a single
   exceptionally large generated file (about 7.4 MiB) plus a few normal files.
   Use a Task that is held for this purpose: open its Changes view only, and do
   not close, clean, modify or rerun it. Host numbers for its patch can be had
   read-only with `git show` from any checkout that has the candidate commit.
2. **The single-large-file fixture**: deterministic and fixed-seed, from
   `src/components/diff_viewer/single_large_file.rs`.
   `scripts/measure-diff-responsiveness.sh fixture OUT.patch` writes it
   (print its sha256 in the report). To use it as a Task payload, commit the
   patch's content as new files in a scratch Task's Checkout on a throwaway
   Task, never on the held Task.

## Builds

- **Baseline**: the current `target/dogfood` build. It has no Drawer overview
  change: opening Human Review loads Changes immediately.
- **Comparison**: the dogfood bridge rebuilt after the Drawer overview change integrates. Human
  Review opens an overview and loads Changes on request (View Changes).

Record the exact commit of each build. Do not compare across other changes.

## Steps (per build, per payload, run twice)

Run both builds on the same machine with nothing else heavy running. Alternate
builds between runs if a refresh allows only one at a time, and say so.

1. Start from the Board with the Task in Human Review and the Drawer closed.
   Note the webview process id (`pgrep -f WebKitWebProcess`) and its RSS.
2. Open the Drawer. Baseline: Changes starts loading at once. Comparison: note
   the overview appears, then click View Changes. Start timing at the click
   (comparison) or at opening the Drawer (baseline).
3. Record: time to visible loading feedback; time to first diff file visible.
4. While it loads, in order: switch to another Drawer tab and back; click a
   Board card; close the Drawer. Record whether each reacts at once or only
   after the load ends.
5. Sample webview RSS before, during (peak) and after load.
6. Reopen the same candidate: close the Drawer, reopen, open Changes. Record
   time to content and whether the reader's place is kept.
7. Make a new commit in the throwaway Task, so the candidate changes, and open
   Changes again. Record time to content. Never do this on the held Task.
8. Repeat the whole sequence once more (run 2).

Metrics and their instrumentation sources (several are not measurable without
added instrumentation) are listed by `scripts/measure-diff-responsiveness.sh
metrics`. Record "not measured" rather than guessing. Host-side numbers come
from `scripts/measure-diff-responsiveness.sh host`.

## Pass criteria

- The Board and Drawer navigation (tab switch, close, Board click) react
  while Changes is loading, with no frozen UI.
- Loading feedback is truthful and indeterminate: it says Changes are loading
  and shows no percentage or count it does not know.
- Loading ends in the diff, or in a visible error. Never in an endless spinner.
- The comparison build is no worse than baseline on any recorded metric, and
  opening Human Review no longer loads Changes on its own.

Report both builds' table side by side, with run 1 and run 2, the commits, and
any metric not measured.

## Unverified recommendation (not implemented)

Reading the code suggests the frontend renders every line of the one huge file
at once. Rendering the file's lines in a bounded window (or collapsing a file
above a line threshold until the reader asks) is the likely bounded
improvement. This is a hypothesis: measure rendering in the comparison build
first, and implement only if the numbers show a frozen UI.
