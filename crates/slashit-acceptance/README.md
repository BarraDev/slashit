# slashit-acceptance

Rust-only desktop acceptance harness. It drives the **real** SlashIt
application — real Tauri process, real Leptos/WASM frontend, real Rust
backend — over the W3C WebDriver protocol, against a private state root.

No Node, npm, pnpm, Bun or WebdriverIO is involved at any point. The client is
[`thirtyfour`]; the Linux provider is the official `tauri-driver`.

## Running the journeys

```bash
# 1. Build the application under test. CI runs the same script.
scripts/build-acceptance-app.sh

# 2. Run them: every product journey, one exact journey, one journey on your
#    own display, one CI shard, or the harness suite.
scripts/run-desktop-acceptance.sh
scripts/run-desktop-acceptance.sh --exact storage::storage_settings_measure_disk_usage_and_offer_nothing_destructive
scripts/run-desktop-acceptance.sh --visible --exact <name>
scripts/run-desktop-acceptance.sh --shard 1
scripts/run-desktop-acceptance.sh --harness
```

`--list` prints the selected test names, and arguments after `--` go to the
test binary unchanged. Journeys always run one at a time.

**CI shards.** Hosted CI splits the product journeys across three runners
(`Desktop acceptance / product shard 1..3`) so they run concurrently instead
of one 11-12 minute job. Shard 2 also runs `tests/acceptance.rs` once, using
its already built application. A harness failure does not skip the product
journeys in that shard. `--shard <N>` reads
[`shard-manifest.txt`](shard-manifest.txt) and runs exactly the journeys CI's
shard `N` runs, so a shard failure reproduces locally without retyping test
names. `scripts/check-acceptance-shards.sh` (run in the "Lint and
structural checks" job) proves the manifest assigns every journey `cargo test --list`
reports to exactly one shard; editing the manifest to rebalance shards or add
a newly-written journey to one is normal, but leaving a journey unassigned or
in two shards fails that check.

**Consolidating coverage.** Before removing a journey, assign each of its
unique assertions to a surviving desktop journey or a direct test. Keep real
window, process, disk, restart and negative-observation claims at the layer
that can prove them. Rebalance with hosted journey timings, then compare both
the slowest shard and total runner time; the manifest check proves assignment,
not the value of the coverage.

The build step is not optional: a plain `cargo build` produces a binary that
loads http://localhost:1420 and shows a connection-error page. The script runs
`cargo tauri build --debug --no-bundle`, which enables `custom-protocol`,
embeds dist/ and loads tauri://localhost. Before embedding, it removes the
frontend module's WebAssembly `name` section. In a debug build that section
is about nine tenths of the module, and it holds function names for stack
traces, which the harness never collects. Keeping it costs seconds on every
application start. The removal is verified: every other section, code and
data included, must be byte-identical, or the build fails
(`src/wasm_names.rs`). The Subresource Integrity pin Trunk writes for the
module in `dist/index.html` moves to the stripped module, and nothing else in
the page changes. The profile, debug assertions and `trunk serve` are
unchanged. The script records the binary it built, and the runner refuses a
binary that has changed since.

**Display.** By default the runner starts a private Xvfb display and a private
D-Bus session for the run and points only the test process tree at them
(`GDK_BACKEND=x11`, no `WAYLAND_DISPLAY`). The private bus activates no
services, so none of your desktop's services start with your real HOME. No window opens on your desktop,
and the application's tray icon does not reach your panel. `--visible` uses
your own session instead. Hidden mode never falls back to it: without Xvfb it
stops and says what to install (Arch `xorg-server-xvfb`, Debian and Ubuntu
`xvfb`).

The journeys also need `tauri-driver` on `PATH` and a `WebKitWebDriver`. The
provider is installed with `cargo install tauri-driver --version "^2" --locked`;
on Debian and Ubuntu the native driver is `apt install webkit2gtk-driver`.
The renderer-loss journey also needs `xdotool`, to find the native notice.
`gdb` is optional: with it, a crashed web process's failure record has a stack.

> **Rebuild after any ordinary cargo command that touches `slashit-ui`.**
> `cargo build`, `cargo test -p slashit-ui` and `cargo clippy` all write
> `target/debug/slashit-ui` without `custom-protocol`, silently replacing the
> acceptance binary with one that has no frontend embedded. The runner notices
> the changed binary before starting, and the harness also detects a
> development build at runtime rather than timing out. CI is unaffected: the
> compile job and the acceptance job are separate checkouts.

The harness's own unit tests — port reservation, process-group teardown, state
roots, artifact pruning — need none of that and run in the ordinary
`cargo test` sweep.

### Timing and failure records

The build script prints `ACCEPTANCE_PHASE` JSON lines for the frontend build,
WASM processing, Tauri application build, verification and total build time.
The runner prints setup and desktop execution durations. Each journey prints
one `ACCEPTANCE_RESULT_JSON` record and appends the same content to a
run-specific `target/acceptance/journey-timings-*.jsonl` file. It contains the
journey name, elapsed milliseconds, outcome, a low-cardinality failure class,
and provider-log basenames; it does not copy assertion text, page content or
environment values into the timing record.

Failed journeys also retain `journey-result.json` beside their existing
screenshots, page source and `*-provider.log`. The provider log records
`tauri-driver` output and any output its native driver/application descendants
inherit; the harness does not configure a separate product application log.
A start that fails writes `*-start-failure.txt` (raw: native driver status,
URL, provider log tail) and `*-start-summary.json` (milestones, error and
provider log classes, provider state and exit code, `native_ready`, elapsed
time, artifact basenames) beside the provider log.
Failure classes are diagnostic hints based on concrete error markers. The
original libtest failure and captured page evidence remain authoritative.
CI artifact names include the workflow attempt so a failed rerun cannot collide
with an artifact from an earlier attempt. Failures before the test runner
creates `target/acceptance` remain available in their GitHub Actions step logs.

Publication policy: the CI failure artifact is an allowlist of
`journey-timings*.jsonl`, `*/journey-result.json`, `*/*-start-summary.json`,
`*/coordinator-diagnostics.json`, `*/card-open-diagnostics.json`,
`*/apply-click-diagnostics.json`,
`*/conversation-diagnostics.json`, `*/failure-summary.json` and
`*/*-failure-diagnostics.json` only. Page source, screenshots, native driver
status, URLs, window titles, provider logs, prompts and model answers stay on
the runner and are not uploaded. One exception: the session record's
`web_process_deaths` quotes at most 20 filtered lines of the provider log, each
with paths hidden and cut to 240 bytes.

#### Failure records for every journey

A failed journey writes these without the journey doing anything:

- `failure-summary.json`: the failure class, fixed words for the error, the
  HTTP status it names, the harness's last stages (`visible`, `invoke`, recorded
  clicks, key input, reloads and scripts, session start and the failed step, with
  the last successful one), versions and runner. `session_records` names the
  complete session records, and `sessions_not_recorded` those whose write failed.
- `<session>-failure-diagnostics.json`, one per failed session, written while
  the application is still up. A session is captured when
  `close_session` receives a failure, and also when it is dropped without being
  closed, which is what an early `?` does.
- `failure-error.txt` (local only): the original error, cut after 256 KiB.
- `<session>-driver-responses.txt` (local only): what the driver answered when
  a diagnostic call failed, cut after 256 KiB.
- `<label>-window.txt` (local only): the URL, the title and the raw errors of the
  calls that captured them. The log names the file and repeats none of it.

A start that fails writes a session record too, with the processes seen while it
started and no page state.

In a session record, `processes` is read from `/proc` before any WebDriver call,
so a lost session is still recorded: each application, driver and WebKit process
seen is `alive`,
`zombie` (with its exit code or signal) or `gone`, and `appeared` says whether
it was there `at_start` (after mount) or showed up `later`, with
`first_seen_ms`. `processes_changed_during_capture` holds what differs in a
second reading, taken after the WebDriver calls. The session looks for new renderers twice a second, so one that
lives for less than that can be missed. `session_answer` says
whether WebDriver still answered. `page` holds the route (the page
rendered, not the one stored for the next start), focus, scroll,
overlays, checked controls, mount state and the in-page probe: recent pointer
events with their target and the element under the pointer, named keys (never
typed characters), change and submit events, backend calls with start, end and
outcome, and error counts. `driver_output_tail` counts failure markers in the
provider log. `renderer_terminations` holds the reason and backend counts the
application logged for a lost renderer. `unknowns` names what could not be established; for example the
exit status of a process that is gone is not readable, because the harness is
not its parent (unless it was observed as a zombie), and the kernel log is not read (CI prints the matching lines of `dmesg` in the
job log when a shard fails).

`web_process_deaths` says how each web process of the session ended
(`src/web_process.rs`). The harness traces them with `ptrace` from their start,
which needs no privilege because it is their ancestor, so the record has the
terminating signal or exit code, `SIGKILL` included. It also has the last fault
signals received, the crashing thread's frames as function and module names
with offsets, and the lines of stderr that name the process or look like a
crash, with paths hidden. The same text is printed in the test output. Tracing
pauses a process briefly at each signal, so it can shift the timing of a race,
and a process that ends within 50 ms of starting can be missed.

The stack needs a core dump: a file at an absolute `core_pattern`, which CI
sets, or one stored by `systemd-coredump`, and `gdb` to read it. The runner
raises `ulimit -c`. Without a core the record says why. The full stack
(`*-web-process-<pid>-stack.txt`), the stderr of the whole process tree over the
process's life (`*-stderr.txt`) and, with `systemd-coredump`, the core itself
stay local in the failed run's directory. A core is a copy of the process's
memory and is never uploaded.

The probe is installed after mount and again by `ui::visible` and `ui::invoke`,
so it restarts after a page reload. What it held when the page was left is kept
for the last three pages (`page.earlier_pages`). Only actions made through
`ui::click`, `ui::send_keys` and `ui::refresh` are on the harness timeline; a
journey that calls the driver directly leaves only the page's own events. After
the Project click that opens a board, `active_project` on the timeline says
whether the rail marks the `expected` Project, an `other` one or `none`, or that
the page gave `no_answer`. A failed `ui::click` also records the driver's answer
as `click_response`.

A string from the page or driver is copied only if it is a literal in the
frontend's source, a command the backend registers or a fixed word. Test ids
that end in data are cut to their prefix, anything else is `unrecognized`, and
no text, value, title, URL or message is copied. `failure_record::tests` covers this, and five controls in
`tests/acceptance.rs` prove the capture against the real application: a stale
element, a click that lands on an overlay, a killed renderer, a reload and an
ordinary assertion.

`card-open-diagnostics.json` is written when a journey fails because a Task's
drawer would not open, or because the Worker Recovery new-attempt journey could
not get back to the Task's board (`recovery_hold`, `select_project`,
`open_nav`, `confirm_board`). It holds the step reached, the elapsed time and
number of attempts, a fixed word for a driver error, and booleans and a card
count for what the page showed, including whether the expected Project is in the
rail and selected (`null` when the step names none).
`card_diagnostics::tests` covers that no message text is copied into it.

`apply-click-diagnostics.json` covers one press: Apply in PR Comment Review when
only an approval is left to record. The page is watched from before the fix is
ticked and read after the press is answered, so nothing runs in between. Each
sample is a state that differed from the one before: the label as a fixed word,
enabled, the item's checkbox and decision, busy signals and the boxes of the
dialog's stacked parts. For the button and the checkbox it holds the box, the
clipping ancestors with their scroll, and the element at the point the driver
aims for. `reach` sums that up as `hittable`, `clipped`, `covered`,
`outside_viewport`, `no_box` or `absent`. `trusted_click_on_apply` says whether
the driver's click arrived. `apply_click_diagnostics::tests` covers its bounds
and that no page text is copied into it.

The screenshot of such a failure is `<label>-screenshot.png` in the journey's
`target/acceptance/` directory. A local run keeps it. CI does not upload it, so
it is gone with the hosted runner. The file is written only when the screenshot
succeeds within 10 seconds. If the capture fails or times out, no file is
written, and the failure summary's `screenshot:` note says why.

`conversation-diagnostics.json` is written when the Coordinator model journey
fails on its next run, or the Project switch journey fails while switching. It
holds counts, booleans and fixed words only (`src/conversation_diagnostics.rs`).
For a turn, it holds the saved message count, its recorded outcome or refusal,
and how many processes, prompts and records the fake agent added. The turn's
Conversation values come from the last snapshot the journey polled
(`observation: last_poll`) and are null when it failed before one arrived
(`none`). A `turn_outcome` of `unanswered_after_reconciliation` means the
application added the failure when the Conversation was read; the original turn
recorded no outcome. For a switch, it holds which Project was expected, selected
and shown, what the view's reads returned, and what was rendered.
`followup_read_entries_after_reconciliation` is the backend's entry count from a
separate read made after the view was read and before the screenshot. That read
can itself add recovery entries, and it is not an atomic snapshot with the rest
of the record. The words `alpha` and `beta` stand for the two fixture Projects.

`coordinator-diagnostics.json` is written only when a Coordinator journey fails
while it waits for a proposal card. Its permitted content is fixed, and
`coordinator_diagnostics::tests` fails if any other field appears:

- `schema_version` (always `1`), `invoked` (a boolean), and `invocations` (a
  count of the Coordinator runs the fake agent claimed).
- `runs`: one entry per claimed run, with a `position` number, `scripted` set
  to `found`, `missing` or `not_applicable`, and `structured` set to `object`,
  `none` or `not_applicable`. A trace line outside that vocabulary is recorded
  as `unrecognized` and its text is not copied.
- `rendered_proposal_cards` (a count of proposal cards on screen) and
  `persisted_actions` (a count of the actions the application stored). Either
  is `null` when it could not be read.

The fake agent writes the `runs` trace. Its only values are the same fixed
words, so a run's answer, prompt, path or environment never reaches the record. Each diagnostic
WebDriver call (URL, title, screenshot, page source) and the bounded
WebDriver quit on a failed start is wrapped in a 10-second timeout and is
never retried. The timeout drops the call's future; it does not bound the
session handle's own drop, which thirtyfour runs as a synchronous DELETE with
its own 120-second default. No total time is promised for a failure.

### Configuration

| Variable | Meaning |
| --- | --- |
| `SLASHIT_ACCEPTANCE_BIN` | The application binary to test. Defaults to `target/debug/slashit-ui`. |
| `SLASHIT_ACCEPTANCE_NATIVE_DRIVER` | Path to `WebKitWebDriver`. Optional; `tauri-driver` searches `PATH` otherwise. |

The harness also sets `SLASHIT_DEBUG_DISK_SPACE_FILE` for the application
itself; see Isolation below.

### Arch Linux

Arch ships no `WebKitWebDriver` binary at all: `webkit2gtk-4.1` installs no
`/usr/bin` entries, and the standard packages do not provide a compatible
one. Without it every journey fails at session start, waiting for
`tauri-driver` to accept a connection; that is a missing local driver, not a
product failure. Extracting Debian's `webkit2gtk-driver` package for the
same upstream version is a workaround worth investigating for local use; this
note does not guarantee it works on every machine. Hosted Linux CI provides
the authoritative desktop acceptance result. Because it needs its own ICU, point the harness
at a wrapper rather than exporting `LD_LIBRARY_PATH` into the whole test run:

```bash
cat > /tmp/WebKitWebDriver <<'SH'
#!/bin/sh
exec env LD_LIBRARY_PATH=/path/to/icu/usr/lib/x86_64-linux-gnu \
    /path/to/deb/root/usr/bin/WebKitWebDriver "$@"
SH
chmod +x /tmp/WebKitWebDriver
export SLASHIT_ACCEPTANCE_NATIVE_DRIVER=/tmp/WebKitWebDriver
```

## Regenerating the README screenshots

`scripts/capture-readme-screenshots.sh` rebuilds the README's PR Comment Review
and Kanban images from a synthetic dataset (a fictional `harbor-api` project,
reviewers such as `maya-ortiz-demo`, PR `slashit-demo/harbor-api#42`). It is
documentation tooling, not a journey: it lives in its own test target,
`tests/readme_screenshots.rs`, outside `product_acceptance` and the CI shard
manifest, and CI never runs it. Run it locally after
`scripts/build-acceptance-app.sh`; it reuses the harness's private state root
and fake `claude` and `gh`, writes to `target/readme-screenshots/`, and copies
into `docs/assets/screenshots/` only after a clean run (`--no-install` to
skip the copy). Images may differ slightly between runs (card animation), so
do not compare them byte for byte.

## What the harness guarantees

- **Isolation.** Every run gets a fresh `XDG_CONFIG_HOME`, `XDG_DATA_HOME`,
  `XDG_CACHE_HOME` and `XDG_RUNTIME_DIR` under a temporary directory. The
  developer's real SlashIt state is never read or written.
  The application's free disk space is faked too: every run starts with a
  file reporting plenty of space, which debug builds of SlashIt read through
  `SLASHIT_DEBUG_DISK_SPACE_FILE` instead of the real filesystem when they
  decide whether to start a task. On a host with little free space, a
  release binary ignores it and pauses every start, so test a debug build.
- **No developer-installed CodeRabbit.** The application never finds a
  `coderabbit` CLI in any directory named on its `PATH`, so AI Review takes
  the same "CLI not found" path locally that it takes in CI, and no journey
  calls the CodeRabbit service or touches your credentials for it. Every
  `PATH` entry that holds `coderabbit` is replaced, for the WebDriver
  provider and the application it launches, by a mirror of that directory
  without it, and empty or relative entries are dropped
  (`src/developer_tools.rs`).
  This is the only tool isolated this way, and it is removed only by that
  name. The rest of `PATH` is still yours, not hermetic: `git`, `jj` and
  everything else resolve as they do in your shell, except `claude` and
  `gh`, which the journeys that use them shadow with fixtures. Your shell and
  your installation are not changed.
- **Dynamic ports.** No fixed 4444/4445. Ports come from the kernel, are held
  until the moment the provider is spawned, and are re-checked afterwards.
- **Ownership.** The provider runs as the leader of its own process group, and
  teardown signals the group — `tauri-driver` does not reap `WebKitWebDriver`,
  and `WebKitWebDriver` does not reap the application.
- **Verified cleanup.** After each session the harness proves no process is
  still running against the run's state root, by matching `/proc/*/environ`
  rather than trusting a process name or a signal's return value.
- **Real readiness.** Waits are on conditions — the provider accepting
  connections, the session existing, the Leptos root mounting — never on a
  fixed sleep.
- **Evidence on failure.** URL, title, screenshot, page source and the
  provider log are captured while the application is still alive, into
  `target/acceptance/`, and stay local (see the publication policy above).
  Successful runs delete everything; failed runs are retained, oldest first,
  up to a bounded count.
- **A click that opens nothing says why.** `open_drawer` clicks a card once.
  If its drawer does not appear, the failure message carries what the page
  saw: each pointer, mouse, drag and scroll event with where the card was,
  which task the card showed, whether the card or the element the button went
  down on left the page, any drawer that appeared or went, the board's scroll
  position and the element at the card's centre. A click whose button comes
  up over a different element than it went down on is delivered to their
  common ancestor. When that ancestor is not the card, the card's handler
  never sees the click, so a card that moves between the two events can open
  nothing. The event targets can help tell that apart from other failures;
  they do not identify the cause. The product's project rail is expected to
  expand over a fixed-width layout slot, so Sidebar and board geometry should
  not move while its labels appear. Each event also carries the card's rect, the
  element under the pointer, the board's scroll position and the widths of the
  project rail and the sidebar at that moment, and a frame-by-frame record
  lists every change of the card's place or of those widths, so a card that
  slides under a stationary pointer is visible as a run of rects. A record of
  the click reaching the card element itself separates a click the card never
  received from one its handler ignored. The probe still listens before the
  card's own handler runs, so the record does not show the handler's decision.

## Platforms

**The acceptance runtime is implemented for Linux only.** `ports`,
`diagnostics` and `ui` speak nothing but the WebDriver protocol and compile
everywhere; `driver`, `process`, `state` and `context` are
`#[cfg(target_os = "linux")]`, because behind them are Unix process groups,
POSIX signals, `/proc` and XDG directories. `tests/acceptance.rs` is gated the
same way.

macOS and Windows are therefore *unimplemented*, not merely untested. Each
would add its own `#[cfg]` implementation of the same module names — a macOS
provider driving the embedded `tauri-plugin-wdio-webdriver` server, a Windows
one driving `msedgedriver` with Job Objects instead of process groups — and
reuse the portable half unchanged. Until then, CI compiles this crate on
macOS and Windows so the boundary fails loudly if a `/proc` read or a
`libc::kill` escapes its gate.

## Scope

Two journeys, `app_boots_and_frontend_is_real` and `state_survives_restart`,
and the five failure-record controls. They exist to prove the harness, not the
product. Broader acceptance coverage
belongs in follow-up suites built on these primitives.

[`thirtyfour`]: https://docs.rs/thirtyfour
