# Loss of the frontend renderer

The desktop window is drawn by a WebKit web process that is separate from the
SlashIt process. If it terminates, the window can stay gray while the backend,
the control channel and running work carry on. Showing or hiding the window
does not bring the view back.

## What SlashIt does (Linux)

On WebKitGTK's `web-process-terminated` signal SlashIt:

- appends one event to `logs/renderer.jsonl` in its data directory, and
- shows a native notice outside the window.

One renderer's loss produces one event and one notice.

The event holds the time, WebKit's termination reason, the application version,
channel and source commit, the WebKitGTK and Tauri versions, the backend
process ID, whether the control channel answered a ping, and the number of
agent runs and terminal sessions. A version that is not exactly
`MAJOR.MINOR.PATCH` is recorded as `null`, with none of the reported text. The
event holds no prompts, task or pull request
content, credentials, URLs or screenshots. The file is owner-readable only,
rotates at 64 KiB and keeps two older files. Files that already exist with
wider permissions are restricted before the event is written. If any of them
is a link or belongs to another user, the event is not recorded and the notice
says so. Nothing is uploaded.

SlashIt does not reload or recreate the view, restart, quit, or stop work.

## Recovery and its limits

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

Restarting only the renderer is not supported. It has not been shown to keep
the backend's work intact.

## Limits of the detection

- The signal gives a reason, not an exit status, signal number or process ID.
  A core dump, where the system keeps one, is the source for those.
- The reason does not say what caused the termination.
- A renderer that is alive but not painting raises no signal.
- macOS and Windows are not covered.
