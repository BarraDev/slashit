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
rotates at 64 KiB and keeps two older files. Nothing is uploaded.

SlashIt does not reload or recreate the view, restart, quit, or stop work.

## Recovery and its limits

Check the backend with `slashit status` and `slashit runs <task id>`. Restart
SlashIt once no work is running, with the tray's Quit or `slashit quit`.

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
