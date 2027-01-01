# Loss of the frontend renderer

The desktop window is drawn by a WebKit web process that is separate from the
SlashIt process. If it terminates, the window can stay gray while the backend,
the control channel and running work carry on. Showing or hiding the window
does not bring the view back.

## What SlashIt does (Linux)

On WebKitGTK's `web-process-terminated` signal SlashIt:

- appends one event to `logs/renderer.jsonl` in its data directory, and
- on the first loss since it started, reloads the WebView once; on a later
  loss, shows a native notice outside the window and leaves the view alone.

The notice is also shown when the frontend has not mounted again within 30
seconds of the automatic reload. One renderer's loss produces one event. The
limit of one reload lasts until SlashIt restarts, so a renderer that keeps
dying cannot cause a loop.

The event holds the time, WebKit's termination reason, what was done
(`reload` or `none`), the application version,
channel and source commit, the WebKitGTK and Tauri versions, the backend
process ID, whether the control channel answered a ping, and the number of
agent runs and terminal sessions. A version that is not exactly
`MAJOR.MINOR.PATCH` is recorded as `null`, with none of the reported text. The
event holds no prompts, task or pull request
content, credentials, URLs or screenshots. The file is owner-readable only,
rotates at 64 KiB and keeps two older files. Files that already exist with
wider permissions are restricted before the event is written. If any of them
is a link or belongs to another user, the event is not recorded. A notice about
that loss says so, including the one for a reload that stalls. A first loss
whose reload succeeds shows no notice, so a failure to record it is reported
only on standard error. Nothing is uploaded.

SlashIt does not recreate the view, restart, quit, or stop work.

## What a reload keeps

The reload starts the frontend again, behind a loading screen. The page reads
the board, Task state and terminal sessions back from the backend and attaches
to the terminals that are already running. It replays no earlier action: agent
runs, queued work and terminals live in the backend, and approving, submitting
and publishing happen only when a person asks. What was held by the page alone
is lost, such as text not yet saved and dialogs that were open. A request the
page had already sent carries on in the backend, but its answer has no page to
return to; check the current state before repeating it.

## When the view does not come back

The notice names the affected instance's process ID and control-channel
endpoint. Pass that endpoint to every command: without `--endpoint`, `slashit`
uses its default endpoint, which may belong to another instance. The notice
shows the commands with the endpoint already quoted for a POSIX shell.

1. Run `slashit --endpoint <quoted-endpoint> ping`. Continue only if both
   `PID` and `Endpoint` match the notice.
2. Check for work with `slashit --endpoint <quoted-endpoint> status` and
   `slashit --endpoint <quoted-endpoint> runs <task id>`.
3. Only when no work is active or queued, quit with that instance's tray Quit
   or `slashit --endpoint <quoted-endpoint> quit`, then start SlashIt again.

If the endpoint is unknown, or cannot be written faithfully as a command, the
notice says so and shows no command. Do not use a bare `slashit` command
instead; it may reach another instance.

While agents or terminal sessions are running, Quit asks the window for
confirmation. A window without a renderer cannot give it, and there is no
command that forces the quit. Agent runs can be left to finish first; terminal
sessions cannot be closed without the view.

## Limits of the detection

- The signal gives a reason, not an exit status, signal number or process ID.
  A core dump, where the system keeps one, is the source for those.
- The reason does not say what caused the termination.
- A renderer that is alive but not painting raises no signal.
- macOS and Windows are not covered.
