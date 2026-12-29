# Project lifecycle commands

A Project can name two commands that run in a Task Checkout around the delivery
of a coding Worker's run. They are the same for every Worker provider.

| Point | When it runs |
|---|---|
| `post_run` | After a Worker run ended successfully. |
| `pre_commit` | After `post_run`, immediately before SlashIt commits the run's changes. |

Both gate that commit. Files a command changes in the checkout are part of it.
Neither runs after a Worker run that failed or was stopped. They do **not** run
before the commits made by the AI review's fix agent or by pull request comment
fixes.

## Configuration

Set in the Project's repository settings. Each command is a program, its
arguments (executed directly, without a shell) and a timeout from 1 to 3600
seconds (default 600). The program and arguments cannot contain line breaks.
Only the desktop app can set them: the CLI, the Project
Coordinator and a portable import cannot, because the commands run code on this
computer. A run uses the commands configured when it started.

The command runs with SlashIt's environment and the person's permissions. It is
not sandboxed, and it usually runs code the Worker just wrote.

## Outcomes

Only exit status 0, with the output retained, lets the run go on.

| Outcome | Task |
|---|---|
| Nonzero exit, timeout, program could not be started, too much output, unknown exit status | `Error`, nothing committed, checkout kept. For an ordinary run, retry the Task: the Worker runs again on the same checkout and the commands run again. A run authorized as a new attempt goes back to Worker recovery instead: an ordinary retry is not offered, and another new attempt needs explicit authorization again. |
| End of the process tree not confirmed, a process outlived the command (including past its timeout or the output limit), or the command was refused because an earlier process on the checkout is not confirmed ended | Worker recovery, as for any run whose processes may still be writing. A resource hold on the checkout may remain; resolve it in Settings. |
| Stop or shutdown | The command's tree is ended and awaited; nothing is committed. The run stays unfinished, so the Task goes to Worker recovery (at once on Stop, at the next startup after a shutdown) and an ordinary retry is not offered. |
| SlashIt is killed or crashes during a command | The command's process group is ended. The outcome is unknown: startup moves the Task to Worker recovery and keeps the checkout's resource hold. Nothing runs again on its own. |

The process is launched by the same bounded supervisor as other owned
processes, with exclusive access to the checkout and a durable resource hold.
A process the command leaves running in the background, in its process group, is
ended when the program exits; the exit status alone then decides the outcome.

A descendant that leaves the process group (for example with `setsid`) is not
observed unless it keeps an output pipe open, and it is not ended when SlashIt
dies.

On Unix a small watcher process in the command's group ends the group when the
command's run is over (including a program that could not be executed) or
SlashIt dies. It learns of both through a pipe that belongs to that command. On
Windows the Job Object covers this.

## Retained output

Each command's outcome, stdout (at most 8 MiB) and the start of stderr are
written to `lifecycle-logs/<task id>/run-<n>-<point>.log` in the application
data directory, readable by the owner only. A command that is cancelled, times
out or exceeds the output limit keeps what was read until then. The captured
output is not redacted, and the files are not removed when the Task is deleted.
The command line, and the end of each stream quoted in the run's log, have known
secret forms masked.
