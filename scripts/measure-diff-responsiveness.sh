#!/usr/bin/env bash
# Prepares the large-diff responsiveness comparison. It never starts, restarts
# or drives a desktop instance.
#
#   scripts/measure-diff-responsiveness.sh fixture OUT.patch
#       Writes the deterministic single-large-file patch (about 7 MiB, 124,240
#       added lines, 115,126 of them in ONE file, plus 7 normal files).
#   scripts/measure-diff-responsiveness.sh host [--runs N] [--scratch PARENT_DIR] [REV[=label]...]
#       Host-side numbers for the fixture and each REV: patch bytes, git
#       show/stat time, frontend parse time. Delegates REV timing to
#       scripts/measure-diff-loading.sh when that script exists.
#   scripts/measure-diff-responsiveness.sh metrics
#       Prints the metric table below.
#
# THE HOST NUMBERS DO NOT SHOW DESKTOP RESPONSIVENESS. Earlier measurements
# (git show about 60-68 ms, git stat about 40-43 ms, parse about 60 ms for a
# real 7.4 MiB patch) say the native and parse costs are small. Rendering,
# layout and input latency happen in the webview and need the desktop session.
#
# Desktop metrics and where each one comes from. "Not measurable" means the
# product has no instrumentation for it today; do not report a number for it
# unless instrumentation is added first, and say so in the report.
#
#  metric                               source
#  ------------------------------------ -------------------------------------
#  click -> visible loading feedback    Acceptance journey: click View Changes,
#                                       poll for the "Loading changes…" text
#                                       (src/components/task_drawer.rs) with
#                                       ui::await_enabled; elapsed is the
#                                       poll time. Manual: screen recording
#                                       at 60 fps, frame count / 60.
#  time to first useful diff content    Acceptance journey: click -> first
#                                       [data-testid=diff-file] visible.
#  IPC transfer and decoding            Not separable. The get_task_diff
#                                       invoke is one call; the held-reply
#                                       fault (ui::arm_invoke_fault Hold)
#                                       gives issue time and delivery time
#                                       but not the transfer inside it. The
#                                       payload size (bytes) is known.
#  WASM-side processing (parse)         Host parse time only (this script).
#                                       In-webview parse time: not measurable
#                                       without added instrumentation.
#  rendering and layout                 Not separable from first content;
#                                       the browser Performance panel in a
#                                       dev webview would show it, a release
#                                       build has none.
#  UI responsiveness during load        Acceptance journey: during the load,
#                                       click a Board card / tab and time the
#                                       reaction; a frozen main thread shows
#                                       as a click that completes only after
#                                       the load does. No frame-rate probe.
#  memory during load                   Sample the webview process RSS from
#                                       the host: `ps -o rss= -p PID` for the
#                                       WebKitWebProcess of the instance,
#                                       before, during and after load.
#  tab switch / close Drawer in load    Acceptance journey, same timing as
#                                       the responsiveness probe.
#  Board interaction in load            Same.
#  reopen same candidate                Acceptance journey: close, reopen;
#                                       time click -> content again.
#  select a changed candidate           Same, after a new commit lands.
#
# Validation runbook for the next authorized dogfood refresh: docs/design/large-diff-validation.md
set -euo pipefail

# Resolve the script's own path and the caller's directory before changing
# directory, so relative invocations and relative arguments keep working.
self="$(realpath "${BASH_SOURCE[0]}")"
caller_pwd="$PWD"
root="$(cd "$(dirname "$self")/.." && pwd -P)"
cd "$root"

cmd="${1:-}"
[ $# -gt 0 ] && shift

case "$cmd" in
  fixture)
    out="${1:?usage: $0 fixture OUT.patch}"
    case "$out" in /*) ;; *) out="$caller_pwd/$out" ;; esac
    out="$(realpath -m "$out")"
    SLASHIT_FIXTURE_OUT="$out" \
      cargo test -q -p slashit-frontend write_single_large_file_patch -- --ignored >/dev/null
    printf 'wrote %s bytes=%s sha256=%s\n' "$out" "$(wc -c < "$out")" "$(sha256sum "$out" | cut -d' ' -f1)"
    ;;
  host)
    runs=2
    scratch_base="${TMPDIR:-/tmp}"
    specs=()
    while [ $# -gt 0 ]; do
      case "$1" in
        --runs) runs="$2"; shift 2 ;;
        --scratch) scratch_base="$2"; shift 2 ;;
        *) specs+=("$1"); shift ;;
      esac
    done
    case "$scratch_base" in /*) ;; *) scratch_base="$caller_pwd/$scratch_base" ;; esac
    # --scratch names a parent directory the caller owns. Work happens in a
    # fresh subdirectory created here; only that subdirectory is ever removed.
    mkdir -p "$scratch_base"
    scratch="$(mktemp -d "$scratch_base/measure-diff-responsiveness.XXXXXX")"
    trap 'rm -rf -- "$scratch"' EXIT
    printf 'payload\trun\tbytes\tparse_ms\n'
    for run in $(seq 1 "$runs"); do
      line=$(cargo test -q -p slashit-frontend single_large_file_parse_timing -- --ignored --nocapture 2>/dev/null \
        | sed -n 's/^single-large-file bytes=\([0-9]*\) .*parse_ms=\([0-9.]*\)$/\1\t\2/p' | head -1)
      printf 'single-large-file\t%s\t%s\n' "$run" "${line:-n/a	n/a}"
    done
    if [ "${#specs[@]}" -gt 0 ]; then
      if [ -x scripts/measure-diff-loading.sh ]; then
        scripts/measure-diff-loading.sh --runs "$runs" --scratch "$scratch/rev" "${specs[@]}"
      else
        echo "scripts/measure-diff-loading.sh is not in this checkout; REV timing skipped" >&2
      fi
    fi
    ;;
  metrics)
    sed -n '/^# Desktop metrics/,/^# Validation runbook/p' "$self" | sed 's/^# \{0,1\}//'
    ;;
  *)
    sed -n '2,13p' "$self" | sed 's/^# \{0,1\}//'
    exit 2
    ;;
esac
