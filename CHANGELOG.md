# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html) before and after `1.0.0`.

## [Unreleased]

### Added

- A Rust project's Repository settings now list build integrations, with one
  entry: mbx (mr-boxington), off by default. Turning it on records
  `mr_boxington = true` on the Rust tool in the project's mise configuration,
  and every agent run and terminal SlashIt starts for the project then runs
  plain `cargo` through mbx. It needs mise and mbx installed, `mr-boxington`
  declared in mise, and `mbx setup` run once to cover every task checkout. It
  cannot be turned on where it would not take effect, and the setting says why:
  for example when `build.target-dir` keeps build output in the checkout. It is
  not supported on Windows. SlashIt does not copy or edit a Rust entry the
  project inherits from a parent directory: changing the setting is then
  refused.
- The Apply summary in PR Comment Review shows how long the Apply and each fix
  agent run took. An Apply that completes but holds the requested Auto-push now
  says so. The summary does not yet record validation commands and their results
  for the trees they ran on, and it cannot be exported.
- Auto-push pushes nothing when it would also publish a commit that no review
  fix of the plan made, and names those commits.
- After an Apply commits or pushes its own fixes, or leaves only their edits
  uncommitted, it can be applied again without analyzing the comments again.
- PR Comment Review can be closed while Apply runs. Apply continues, and
  reopening the review shows its progress or how it ended (completed, partly
  completed, cancelled, failed or unknown). Other pull request operations on
  that Task are refused until it ends; stopping the Task still cancels it. A
  pull request seen as open or merged that would move or finish the Task takes
  effect on a later check, after Apply ends. When
  no approved fix needs to be made, committed or pushed, Apply only records
  approvals given or removed, and is refused if there are none; that refusal
  leaves the previous Apply's status in place. Apply is also refused when it has
  to read the pull request to find out whether a committed fix is still there
  (Auto-push or "Make unconfirmed fixes again") and cannot. The operation status
  is not kept across a SlashIt restart.
- On Linux, SlashIt now reports the loss of the window's WebKit renderer
  process with one event in `logs/renderer.jsonl` in SlashIt's data
  directory, and reloads the window once, behind a loading screen. If the
  renderer is lost again before SlashIt restarts, or the reload brings no page
  back, a native notice outside the window says so instead. It does not
  restart or stop anything.
- A merged pull request can also be acknowledged when the base advanced before
  a squash merge, if composing the merged head with the merge commit's only
  parent, without conflicts, reproduces the merged tree exactly, and the base
  did not take back approved work. The preview shows that content proof apart from a reviewer's functional assessment, read from
  `delivery-assessments/<task-id>.json` in SlashIt's data directory. The
  assessment warns about work left out; apart from the intentional removals
  below, it never changes the proof.
  Confirmation is refused if the Task Checkout changed, and what was shown is
  recorded in `delivery-acknowledgments/<task-id>.json` there.
  The preview also lists each approved path that later commits changed, what
  the merge keeps of it, and whether each commit was a base advance, an
  integration merge or a follow-up. A merge that has an approved path exactly as
  it was before the Task cannot be acknowledged. The one exception is a file the
  Task had added and a follow-up on the Task branch deleted, while other approved
  work remains: it is shown with a warning, and only when the assessment lists
  that exact path under `intentional_removals` with an explanation and evidence.
  A merge that stays blocked names the commits, the paths and what can be done.
- PR Comment Review records each finding's severity and whether its thread is
  current, resolved or outdated. Resolved and outdated findings are listed with
  their link and are still not analyzed or taken as corrected.
- PR Comment Review shows the Publish to PR confirmation, with its diffs, while
  a fix's commit is not verified on the pull request. Applying, publishing and
  posting replies stay three separate actions.

### Fixed

- Acknowledging a merged pull request is no longer refused as a possible revert
  when the base branch only added more copies of a line that the approved change
  had removed, or merged an older side branch that never had that line.
- A Task in Human Review whose merged pull request is held unverified can no
  longer be closed as "without merging", which removed its checkout. Its drawer
  now offers "Reconcile merged delivery" and the acknowledgment preview there too.
- A held merge of a pull request the Task is no longer delivered through does not
  block finishing the Task from its current pull request.
- The buttons at the bottom of PR Comment Review stay inside the dialog and can
  be pressed when several panels are open. The panels now scroll together above
  the buttons. Before, they could push Apply out of the dialog, where a click
  reached the board behind it.
- Fixes that share one commit are each attributed to it, also when another fix
  in the same file moved their lines. Before, such a fix lost its commit, was
  shown as not delivered and was offered for Apply again. When it cannot be told
  whether a fix is still in place, it is not shown as delivered, but its commit
  and test evidence are kept.
- A fix in a file that was later replaced with binary content is no longer shown
  as delivered. Content that cannot be compared as text counts only when it is
  exactly what the fix left. Auto-push pushes nothing while the change of a fix it
  would publish cannot be found for certain in the commit; review that commit and
  use Publish to PR.
- Apply is not offered again only to push committed fixes when Auto-push would
  refuse that push: a change is not found in the commit, a fix commit whose
  record was lost is under it, the fix commits are not on one line of history, or
  the Task is in Human Review and not approved.
- In a Jujutsu repository that is not colocated with Git, whether a fix is on the
  pull request is read from the Git repository behind it, never from another Git
  repository around it. When that repository cannot be found, nothing is claimed.
- A fix whose commit is on the pull request, but whose change was not found
  there, is shown as that. This happens when it was changed or reverted, or when
  an edit beside it makes its place unclear. It is no longer offered for Apply
  or Publish to PR, and can be made again with "Make unconfirmed fixes again".
- A fix whose commit was amended or rebased away is shown as no longer on the
  branch, with Auto-push off and for a recovered commit too. It is not offered for
  Publish to PR, and can be made again with "Make unconfirmed fixes again".
- When a newer commit is being published, was refused or is unconfirmed, the
  fixes in the commits under it show that as well.
- PR Comment Review no longer offers completed fixes as pending work. A fix no
  commit can be shown to carry is made again only when a person asks for it.
  Removing an approval, also the last one, can be recorded with Apply.
- Each fix now shows whether it is local, committed, being published, refused,
  unconfirmed, of unknown commit, or verified on the pull request. A reply that
  cannot be posted yet is listed with the reason instead of being selectable.
  When the pull request cannot be read, the dialog says why, no longer shows a
  fix as verified from an earlier check, and offers no reply to post.
- The fixes made during an Apply, and the commit that carries them, are saved
  as they happen and before anything is pushed. A commit whose record was lost
  is found again when the review is opened, and is never guessed. This search reads
  only the latest 50 first-parent commits of the Task branch and needs an exact
  match of the fix's effect, so a fix in an older commit, or in one that also holds
  other changes, stays unattributed. Auto-push does
  not push a commit found again this way or anything above it, unless the head of
  the linked pull request already holds it; publish it with Publish to PR. The check is made for
  the exact commit that is pushed, so a branch that moves meanwhile does not
  change the answer.
  Only the real history counts: a local replace ref or graft neither hides such a
  commit nor makes a fix look published. In a shallow clone, where history can be
  missing, such a commit holds Auto-push back even after it was amended away, until
  it is on the pull request or the full history is fetched.
  This holds also after the comment was edited and analyzed again. While an
  unresolved fix record may stand for such a commit, analyzing again is refused
  until the record is resolved.
  It holds after going back to 0.0.5, too. The Task board stays readable there.
  0.0.5 shows such a Task as having an unresolved fix, with the commit named,
  refuses to resolve it, and applies and publishes nothing for that Task. Return
  to this version and use Publish to PR to release it. Amending or
  rebasing the commit away does not release it. See "Downgrading to
  0.0.5" in the installation guide.
- When the reconciled review could not be saved, opening the review again tries to save
  it again. Before, it reported success and a restart brought the older record back.
- "Make unconfirmed fixes again" also makes a fix again that was reverted on the pull
  request after the review was opened. Before, that took a second Apply. A fix found there meanwhile is not made again.
- When making a fix again fails, its instruction can be corrected before the
  next try.
- A remote that stops answering no longer keeps a Task busy while SlashIt reads the
  pull request's branch. Each query ends after 60 seconds, or at once when the Task
  is moved during Apply or before a publication, and nothing is pushed on an answer
  that did not arrive.
- A completed fix that is made again, and fails or is interrupted, is pending after
  a restart. Before, an earlier Apply could show it as completed.
- The recovery panel no longer calls successful PR comment fixes that only wait
  for their commit unresolved.
- A fix whose uncommitted edits were removed, or committed by hand with other edits,
  no longer blocks Apply after the unresolved record is resolved. It is shown as
  unconfirmed and can be made again. A commit that only inherited such a fix is not
  recorded for it, and Auto-push does not publish the history that may hold it.
- Analyzing again is refused when the task branch cannot be searched for a fix commit
  whose record was lost. Before, the commit could be forgotten.
- Closing SlashIt does not wait for PR Comment Review to read a slow remote.

### Known issues

- A finding's severity is recorded only when the reviewer states it in a form
  SlashIt recognizes at the top of the comment; otherwise it is shown as not stated.

## [0.0.5]

An experimental prerelease. It is not production-ready. It keeps the startup
mitigation for the Linux AppImage failure tracked in
[issue #269](https://github.com/BarraDev/slashit/issues/269), which remains open
until the official artifact of this release has been validated. Git is now the
default supported workflow, and Jujutsu support is experimental and off by
default. It adds Workspaces with non-destructive Project removal, a clearer
Project Conversation, a public pull-request description kept apart from the
Task's own instructions, recovery of Task candidates after a dependency was
integrated, and command-line access to review, delivery, PR Comment Review,
storage and reviewer models. A Task is completed as merged only on a verified
approved delivery, the Board has six columns, and corrective pull-request
operations refuse a merged or closed pull request.

**Before you install this version, read the known issues below.** A board that
this version writes can be unreadable by 0.0.4 when one of its Tasks uses a
field this version added.

**Installing.** Choose the installer for your platform and follow
[`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.5/docs/installation.md).
It names each file, says what was checked for it, and says what was not.

### Added

- **Workspaces.** Projects can be grouped into Workspaces. A Workspace Task runs
  in its own Task Checkout and receives the Workspace's instructions as a copied
  file.
- **Non-destructive Project removal.** Removing a Project keeps its Tasks,
  Conversations, configuration, files and Git references. A removed Project is
  read-only: no Task, Worker, queue, review or pull-request operation can change
  it, and its history can still be inspected.
- **A clearer Project Conversation.** Coordinator replies render as Markdown.
  The composer supports the usual send keys, keeps a durable draft and shows run
  status more clearly. The Coordinator's model is configured in the Project
  Conversation. The Coordinator can read earlier Conversation entries, bounded
  and read-only, and completes the read-only investigations available to it
  before it responds.
- **A public pull request description, separate from the Task's instructions.**
  A Task's own instructions are never published. The Human Review panel shows
  exactly the description a new pull request would get (the repository's
  template and the Issue references, or the text you saved) and lets you edit
  it before you create the pull request. A pull request that already exists
  keeps its description. "Prepare description" asks one short read-only agent,
  using the Task's configured model, to summarize the exact change; it runs
  only when you click it. Other providers fall back to the deterministic
  template and manual editing. The proposal is tied to the commit it describes,
  and a pull request is not opened with it once the branch has moved. If it
  fails, the template and Issue references remain to edit by hand.
- **The exact publication diff.** Before a commit is published to a pull
  request, Human Review shows its changes and its differences from the approved
  revision and from the pull request head GitHub reported, each labeled.
- **Moving between Tasks in Human Review.** The Human Review drawer moves to the
  previous or next Task of the same Review column without closing.
- **Review again for published Tasks.** The Task Drawer can start a fresh Human
  Review for a published Task. The Checkout, branch, linked pull request and
  earlier approval history are kept, Request Changes is available as usual, and
  no new pull request is created. Approving and publishing stay separate
  actions.
- **Candidate recovery after dependency integration.** When a Task's dependency
  was squash-integrated, its unpublished candidate can be previewed, recovered
  onto the integrated base and rolled back. The original candidate is preserved,
  and a recovery interrupted before it finished completes when the review has
  already approved exactly the recovered commit; that approval remains the
  approval of record. Any decision that is not an approval of exactly the
  recovered commit still blocks. Read-only Task-ownership diagnostics show
  what blocks a recovery.
- **Stacked candidates onto current main.** When a parent Task's pull request was
  squash-integrated while a stacked child Task still holds unique work, the
  desktop app can record the child as superseded and restack the parent onto
  current `main`. Both candidate tips are archived first, and the restacked
  candidate needs a fresh Human Review.
- **Run continuation instructions.** A recovery Run can carry its own
  continuation instructions. They are stored apart from the Task description and
  never enter a pull-request description.
- **A fresh base for new Task Checkouts.** A Project can make each new,
  non-stacked Task Checkout start from the commit just fetched from `origin`'s
  default branch. A failed fetch refuses the new checkout instead of falling
  back. Existing checkouts are reused without fetching, and stacked Tasks
  continue from their dependency's work.
- **A per-Project pull-request auto-push default.** A Project sets whether PR
  Comment Review fixes are pushed automatically. It is off by default, and each
  Apply can override it.
- **Short Task IDs.** Task cards and the Task Drawer show an eight-character Task
  ID with a control that copies the full ID, and the CLI accepts a unique ID
  prefix wherever it takes a Task ID.
- **Find Tasks.** The Board and List views share a local Task search.
- **Recent completed Tasks.** Done shows the Tasks completed in the last 24
  hours, with a Show all option. A search also finds hidden matches.
- **Agent review and delivery from the CLI.** `slashit review` and
  `slashit delivery` read a Task's state as JSON. `slashit request` asks a
  person to approve a commit or to authorize opening its pull request, decided
  only in the desktop app, and `slashit open-pr` uses that authorization once.
  A moved branch invalidates it. `slashit request-changes` proposes correction
  feedback on a published Task, which a person confirms in the Task Drawer; the
  requester cannot record the decision or authorize publication.
- **PR Comment Review from the CLI.** `slashit pr-review` reads a Task's stored
  PR Comment Review: each finding with a stable ID, the reviewer's comment, the
  agent's summary and reasoning, the original proposal, any Human override and
  the effective instruction, the decision and approval, and what was fixed and
  replied. It reports whether the review is stale against the pull request.
  `--json` prints it in full and `--markdown FILE` exports it to a new file. It
  only reads.
- **Reviewer models from the CLI.** `slashit models` lists each provider's
  models from its catalog, without checking authentication, and
  `slashit set-reviewer-model` sets or clears a Task's AI Reviewer model.
- **Storage report from the CLI.** `slashit storage` shows how much disk
  SlashIt uses, from the latest measurement the running instance holds, and
  `slashit storage --json` prints the same status as JSON. It only reads: it
  never measures, deletes or moves anything, and its reclaimable figure is
  informational.
- **An official Agent Skill.** `skills/slashit/` holds a SlashIt Agent Skill
  and a public agent-setup prompt.
- **Arch Linux recipes for maintainers.** `scripts/sync-arch-package.sh`
  regenerates the `slashit-bin` recipe (PKGBUILD and .SRCINFO) from the
  published release asset, checks its size and SHA-256, and refuses a version
  or digest mismatch; a scheduled workflow re-checks the recipe against the
  published releases. A `slashit-git` recipe builds a development snapshot from
  `main`. Neither is published to the AUR. See `packaging/arch/README.md`.
- **A GitHub availability panel.** Settings > General shows whether GitHub is
  ready for the selected Project's repository: no remote, a remote not on
  GitHub, GitHub CLI missing or not signed in, GitHub unreachable, or ready. It
  explains that Projects, Tasks, Runs, conversations and local Git work without
  GitHub, offers to open the official page and to check again, and installs
  nothing and starts no sign-in. The error text beside GitHub-related failures
  uses the same classification.

### Changed

- **Git is the default supported workflow; Jujutsu is experimental and off by
  default.** With the `experimental_jj` feature flag off, SlashIt never starts
  `jj`, hides the Jujutsu choices when creating a Project, and refuses a
  Jujutsu repository (for example for Task Checkouts) with a message that says
  how to enable it. Existing Jujutsu repositories and Projects are not changed
  or converted. Opt in under Settings > Jujutsu, or start the daemon with
  `slashitd --feature experimental_jj=true` (`slashit features` only shows the
  current state). Git needs no `jj` installed.
- **A Task is completed as merged only on a verified approved delivery.** A
  person can acknowledge a Task whose work changed before its merge, after
  fresh checks against GitHub and the repository; it is recorded apart from a
  verified delivery. A Task can be closed without delivery as cancelled, as
  closed unmerged or as superseded, with a reason, keeping its branch and
  work. Moving a Task to Done is refused while its delivery evidence is
  unresolved.
- A pull request observed merged outside its Task's delivery lifecycle is
  recorded on the Task as an observation: no status change, no approval change,
  and no automatic completion. It does not divert a later eligible,
  evidence-verified delivery evaluation.
- **The Board has six columns.** AI Review and Error are sections of the In
  Progress group, with their own drop targets and badge counts, so every state
  stays visible and the Board fits narrow windows. The group header shows a red
  "N failed" chip, and a Task can still be dragged into the AI Review or Error
  section when the whole group is empty. This changes only the presentation;
  when Tasks enter or leave a state is unchanged.
- **The Board and List are easier to scan.** They have Detailed and Compact
  density, simpler cards with fewer redundant status and execution indicators,
  and simplified sorting controls, including sorting by status and priority.
- **The Diff Viewer reads better.** Changed files can be navigated, the reading
  space and the code comparison are easier to read, and Activity comes after
  Output and Changes.
- **The Task Drawer's review area tells what the last execution produced apart
  from what the next one will do.** It summarizes the current candidate and its
  Changes state, with an explicit View Changes action, and tells loading,
  empty, ready and failure states apart. The reading position is kept while the
  candidate is unchanged. Changes are no longer loaded automatically, and
  Approve is enabled only after Changes were opened on the candidate being
  approved.
- **Deleting a Task asks for confirmation** in the Task menu, the Edit Task
  dialog and bulk actions. `slashit delete` and control-channel deletion
  requests are refused; delete from the desktop app.
- **Automatic AI Review needs a reviewer.** Creating or updating a Task with an
  explicit Automatic review mode and no effective reviewer model is refused. A
  Task saved earlier with that combination still loads, records that no review
  ran and goes to Human Review.
- A person can edit the correction instruction of a PR Comment Review finding;
  the original proposal is kept beside the edit.

### Fixed

- Finishing an interrupted candidate recovery no longer deadlocks when the
  review already approved the recovered candidate. Review decisions now
  serialize with the recovery, and refusal messages name the real blocker
  instead of recommending an impossible "apply again".
- The `slashit-git` AUR recipe's `makedepends` now names `cargo-tauri` instead
  of `tauri-cli`, with the generated `.SRCINFO` and the packaging README
  matching, so an AUR build resolves the tool the release flow builds with.
- An approved, unpublished Task keeps its public pull-request description
  editor in the Human Review drawer. A stale generated description is named as
  stale and can be recovered by preparing it again, by editing and saving it, or
  by restoring the repository default. Description writes are refused while the
  Task's pull-request delivery is in flight.
- The GitHub signed-in check works with GitHub CLI versions older than 2.57.0,
  which have no `--active` flag: it runs again without the flag and classifies
  the active account from the output. A Git version that reports a missing
  `origin` with exit 128 is treated as a missing remote only when its error says
  "no such remote".
- Corrective pull-request operations no longer act on stale pull-request state.
  Apply, auto-push and auto-reply check the pull request's state when they run
  and refuse a merged, closed or unavailable pull request, naming the state and
  the supported continuation. A refusal tells "nothing was changed" apart from
  "fixes were produced and kept in the checkout, but not pushed". Publication is
  refused when pull-request discovery disagrees with the Task's linked pull
  request, and PR review replies are posted only after the remote publication
  is verified.
- A diff load that finishes after the drawer was left, or after the candidate
  changed, no longer replaces what is on screen.
- The Human Review approval message no longer contradicts a recorded Human
  approval.
- CodeRabbit CLI reviews work again, and a failed review is reported.
- Pull-request status checks stop at shutdown, and a Task linked only by its
  pull-request URL is polled until GitHub reports the pull request merged or
  closed.
- The integrated terminal no longer passes on XDG base-directory variables
  redirected for the SlashIt process, so its shell resolves the user's own
  configuration and tools.
- Workspace Home refreshes after a rename or a root change, and a stale
  Workspace recovers instead of breaking its panel.
- Board scrolling stays within the window again. A Kanban card's action tabs sit
  below the card and stay out of its drag image. Clicks reach the Project
  organizer again, and its name field keeps focus while the rail updates.
- The update notice keeps its actions on one line and shows dates in local
  time.
- The installation guide, the README and the new quickstart were corrected and
  completed: the 0.0.4 asset list, the provider a first Task needs, stopping
  the daemon before starting the desktop app, the `slashitd` command, the
  backup procedure for existing installations, and Linux artifacts being
  x86-64 only.

### Known issues

- **A board can be unreadable by 0.0.4.** A board this version writes loads in
  0.0.4 without loss as long as none of its Tasks uses a field this version
  added. Once one Task uses such a field, for example a saved pull-request
  description, an agent review or delivery request, continuation instructions,
  or a candidate-recovery, supersession or delivery-disposition record, 0.0.4
  refuses that Project's whole board at startup, loads none of its Tasks and
  saves nothing to it. The file is not changed, so the data is preserved, not
  destroyed. Other Projects are unaffected. Project settings this version
  added, such as the Coordinator model or the auto-push default, are ignored
  by 0.0.4. Back up your SlashIt data before you install this version (see
  [Your data](docs/installation.md#your-data)). Restoring that backup to go
  back to 0.0.4 does **not** preserve work created after the upgrade: Tasks,
  Runs and review records created with this version are not in it. The
  rollback procedure has not been tested with a 0.0.4 binary.
- **Activity can be lost on a downgrade.** A Task's Activity can exceed 200
  entries, because lifecycle milestones are kept. An older build keeps such a
  board as it is until it records a new Activity entry. Then it removes the
  oldest tool entries first, and the oldest entries of any kind when none is a
  tool entry.
- **The Linux AppImage may fail to start.** This release keeps the mitigation for
  [issue #269](https://github.com/BarraDev/slashit/issues/269). The official
  artifact of this release has not been validated yet, and the bundled WebKitGTK
  version of this release's build has not been confirmed.
- **The AppImage's Git over HTTPS fix is not yet confirmed** in a packaged build.
- **Terminal processes inherit a reduced realtime-priority limit.** While the
  mitigation is active, the SlashIt GUI process and the terminals and agents it
  starts have a soft `RLIMIT_RTPRIO` of 0. The hard limit is unchanged. The
  `slashitd` daemon and the `slashit` command-line client do not apply it.
- **The upstream WebKitGTK behavior is not fixed.** The mitigation works in
  SlashIt's own process.
- **The installers are not code-signed.** Windows SmartScreen and macOS
  Gatekeeper warn on first launch. The updater's signatures are a different
  mechanism and do not remove those warnings.
- **Installation and launch are not verified on every platform.** The release
  guide lists what was checked for each file, and treats an unverified platform as
  untested.
- **Updates have not been run end to end for this version.** An update interrupted
  by a crash or a power loss has not been tested.
- **Media playback was not tested for this build.**
- The product acceptance checks use fake agent providers. A real agent provider
  has not been run against this build.

## [0.0.4]

An experimental prerelease. It is not production-ready. It keeps the startup
mitigation for the Linux AppImage failure tracked in
[issue #269](https://github.com/BarraDev/slashit/issues/269), which remains open
until the official artifact of this release has been validated. It adds portable
Project export and import, an Issues page with GitHub Issue links, a stricter
pull-request review flow, and a source-level fix for Git over HTTPS from the
AppImage, which is not yet confirmed in a packaged build.

**Before you install this version, read the known issues below.** A board that
this version writes can be unreadable by 0.0.3 when one of its Tasks uses a field
this version added.

**Installing.** Choose the installer for your platform and follow
[`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.4/docs/installation.md).
It names each file, says what was checked for it, and says what was not.

### Added

- **Portable Project export and import.** A Project can be exported to one
  checksummed JSON file, with `slashit export` or from the desktop. A file is
  checked with a read-only preview (`slashit import --preview`, or the desktop
  Import dialog) and then applied as an inert Project. The SHA-256 checksum
  detects damage; it does not authenticate the file. Imported Tasks keep no base
  commit, and a Task in Human Review returns to Backlog. Export refuses a Project
  with queued, running or AI-review Tasks. Credentials, runtime state, approvals
  and local paths are not exported. See
  [the export format](docs/architecture/portable-project-export.md).
- **GitHub Issue links.** A Task can link GitHub Issues by URL, each at most once.
  A generated pull-request body says "Fixes #N" only for an Issue in the same
  repository, which GitHub closes on merge; any other Issue is named as related.
- **Issues page.** Lists up to 100 GitHub Issues per repository, filterable by
  Open, Closed or All, and keeps each listing in session memory. An Issue links
  to an existing Task of the Project or creates one, and an Issue that already has
  a Task in that Project is not linked twice.
- **Publish to PR.** One reviewed commit can be pushed to a Task's existing pull
  request under its own authorization. It does not approve the Task or change its
  Human Review record.
- **Human Review shows what an approval covers.** The panel names the exact
  commit an approval binds, compares it with the Task branch and with the pull
  request head GitHub last reported, and flags a stale head. Uncommitted edits in
  the checkout are listed apart and are not approved.
- **Worker and reviewer models.** The model of a Task's Worker or AI Reviewer is
  chosen from the models that role can select at runtime, in a searchable picker.
  Claude Code offers its aliases. OpenCode lists the models visible under the
  Worker's isolated configuration.
- **Review mode can be set when a Task is created with `slashit create
  --review-mode`.** In the desktop app it is changed on an existing Task. The
  `slashit` command-line client also inspects Tasks read-only, and the control
  channel can write a Task's model, review mode and dependencies.
- **About SlashIt** shows the build's version and diagnostics.
- The control channel answers `GetTaskEvidence`, read-only: one Task's recent
  execution evidence, assembled from its persisted record and Activity (run
  outcomes and failure reasons, the AI-review outcome and signoff, the
  configured Worker model and the Task's latest observed model — a Task-level
  identity, not attributed to any single run — and the newest milestones) plus
  what the running instance holds in memory for its latest run. The number of
  runs and the size of the answer are bounded, the memory-only part names
  itself, and a fix pass that itself failed is told apart from the changes
  request it answered. Reached through the new `slashit runs TASK_ID`
  command; nothing streams, nothing is stored, and no alias is ever read back
  as an observed model. Every echoed copy of a stored Activity entry, run
  failure reason and run result is redacted again under the current policy at
  read time, so a record written before a masking rule existed is echoed
  clean; a review a newer run began after is still reported, named as
  superseded by that run; and the `slashit runs` report renders every
  externally influenced value with terminal control sequences escaped.

### Changed

- An automatic AI Review runs only on a Claude reviewer model that the Task
  names. A Task without one ends in Human Review, and the Activity log says that
  no review ran. A skipped review is no longer recorded as a rejection.
- A pull-request review reply is published only after the person approves its
  exact text, and Sync posts only the approved replies it was asked to send.
- Unresolved pull-request review fixes are held until a person resolves them. Their
  edits are recorded before a fix agent can change the Task Checkout.
- The pull-request review apply agent runs under Auto permission mode, not bypass,
  with isolated customizations.
- Pull-request review auto-push is off by default.
- Pull-request status polling runs every five minutes, with a manual refresh and
  backoff, up to one hour, when GitHub rate-limits SlashIt.
- The review-fix agent runs on the Task's configured model and provider.
- `--version` and `--help` answer without starting the desktop app or touching its state.
- OpenCode Coding Workers get a native shell permission. Every action the policy
  does not name is denied.
- **Visual identity.** The sidebar shows the SlashIt logo, expanded and collapsed,
  in place of a generic "S" and the "Task orchestration" subtitle. On Linux the
  tray entry is named SlashIt. The tray name was checked in isolated library tests,
  not in an installed package.

### Security

- The Tauri core and the updater plugin were updated (Tauri 2.12.5, tauri-plugin-updater
  2.14.1), moving the `zip` crate on the Windows updater path to 9.0.5.
- Log lines no longer contain a full pull-request URL. A PR URL can come from
  imported Task data, and the log now records only the pull-request number.

### Fixed

- **Git over HTTPS from the AppImage.** The AppImage no longer passes its bundled
  library paths to host Git processes. A push from the packaged application
  previously failed with a symbol lookup error, and no pull request was created.
- The updater ignores an inherited `APPIMAGE` variable when it classifies the
  install, and its refusal for a `.deb` install names the package manager.
- Failed writes during Task lifecycle races are reported as failed writes, not as
  missing Tasks.
- A Worker run that starts after requested changes is told when its checkout
  already holds uncommitted edits.
- Lifecycle milestones are never evicted to stay within the 200-entry Activity cap.
- Creating a pull request for a Task in Human Review, singly or in bulk, now requires
  a current approval, and `slashit move <task> done` refuses a Task in Human Review.
  Approved delivery is unchanged.
- The AI Reviewer's verdict is taken from its final result.
- Each provider session records one "Session started" Activity entry.
- A Worker run that finds its work already committed no longer adds an empty Task commit.
- A pull-request review Apply is bound to the pull-request head it analyzed, and reply
  ownership is verified before a reply is posted.
- A pull-request review apply refuses uncommitted edits it did not make.
- An unreadable branch commit in Human Review is reported, with a retry.
- Only review-fix runs that change the checkout's content are credited.
- Updater release notes are rendered as safe Markdown.
- Pull-request creation is confirmed from the remote before it is recorded, and an
  unconfirmed creation is listed under Needs You.
- Email autolinks in Markdown stay clickable.
- The Settings view shows the selected section, and unsupported appearance controls
  are removed.

### Known issues

- **A board can be unreadable by 0.0.3.** When one of a Project's Tasks uses a
  field this version added, such as an AI reviewer model, a pull-request
  publication, a pull-request reply record or a review-fix record, 0.0.3 skips
  that Project's board at startup and refuses to save it. It does not change the
  file. Other Projects are unaffected. Back up your SlashIt data before you install
  this version, and before you go back to 0.0.3 (see [Your data](docs/installation.md#your-data)).
  The rollback procedure has not been tested with a 0.0.3 binary.
- **Activity can be lost on a downgrade.** A Task's Activity can exceed 200 entries,
  because lifecycle milestones are kept. An older build keeps such a board as it is
  until it records a new Activity entry. Then it removes the oldest tool entries
  first, and the oldest entries of any kind when none is a tool entry.
- **The Linux AppImage may fail to start.** This release keeps the mitigation for
  [issue #269](https://github.com/BarraDev/slashit/issues/269). The official
  artifact of this release has not been validated yet, and the bundled WebKitGTK
  version of this release's build has not been confirmed.
- **The AppImage's Git over HTTPS fix is not yet confirmed** in a packaged build.
- **Terminal processes inherit a reduced realtime-priority limit.** While the
  mitigation is active, the SlashIt GUI process and the terminals and agents it
  starts have a soft `RLIMIT_RTPRIO` of 0. The hard limit is unchanged. The
  `slashitd` daemon and the `slashit` command-line client do not apply it.
- **The upstream WebKitGTK behavior is not fixed.** The mitigation works in
  SlashIt's own process.
- **The installers are not code-signed.** Windows SmartScreen and macOS
  Gatekeeper warn on first launch. The updater's signatures are a different
  mechanism and do not remove those warnings.
- **Installation and launch are not verified on every platform.** The release
  guide lists what was checked for each file, and treats an unverified platform as
  untested.
- **Updates have not been run end to end for this version.** An update interrupted
  by a crash or a power loss has not been tested.
- **Media playback was not tested for this build.**
- The product acceptance checks use fake agent providers. A real agent provider
  has not been run against this build.

## [0.0.3]

An experimental prerelease that adds a temporary startup mitigation for the
intermittent Linux AppImage failure tracked in
[issue #269](https://github.com/BarraDev/slashit/issues/269). It is not
production-ready. It does not fix the upstream WebKitGTK behavior, and issue
#269 stays open until the official artifact of this release has been validated.

**Installing.** Choose the installer for your platform and follow
[`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.3/docs/installation.md).
It names each file, says what was checked for it, and says what was not.

**Verification update (2026-10-29).** Added after publication. The statements
marked below are kept as they were written at publication.

- The official Linux AppImage started and quit cooperatively in 24 of 24
  launches on one Arch Linux host running sway on Wayland. The unmitigated
  official 0.0.2 AppImage was killed with SIGKILL in 2 of 2 attempts on that host.
- On the same host, the in-app updater replaced an isolated copy of the official
  0.0.2 AppImage with the official 0.0.3 AppImage. The 0.0.2 process was started
  with its soft `RLIMIT_RTPRIO` lowered from outside SlashIt. The installed file
  matched the official 0.0.3 SHA-256.
- Not verified: the updater's own signature check, which was not observed; the
  embedded terminal check, which was waived; media playback; macOS, Windows and
  other Linux distributions; and an interrupted update.

### Fixed

- **A startup mitigation for the intermittent Linux AppImage failure.** On some
  Linux systems the operating system ended SlashIt during startup with SIGKILL.
  WebKitGTK moves the IPC thread of its UI process to realtime scheduling when
  the window starts. When the kernel grants that, a 200 ms CPU-time budget
  applies to the thread, and the process is ended if the budget runs out during
  a startup burst. SlashIt now lowers the soft realtime-priority limit of its
  own process before the window opens, so the kernel refuses that scheduling
  request.
- The mitigation is temporary and version-aware. It applies when the loaded
  WebKitGTK is older than 2.54.1, or when its version cannot be read. WebKitGTK
  2.54.1 and later skip it. 2.54.1 is the earliest checked release that no longer
  uses the affected path; it is not a measured minimum. The version is read from
  the library loaded at runtime, so the `.deb` and `.rpm` packages, which use
  the WebKitGTK installed on your system, follow the same rule.
- Only the desktop app applies the limit. The headless `slashitd` daemon and
  the `slashit` command-line client do not, so the agents `slashitd` runs keep
  the limit they inherited.

### Known issues

- **Terminal processes inherit a reduced realtime-priority limit.** While the
  mitigation is active, SlashIt and the terminals and agent processes it starts
  have a soft `RLIMIT_RTPRIO` of 0. A plain `chrt -f` is refused. The hard limit
  is unchanged, so a process can raise its soft limit back to the inherited hard
  limit without privilege. Applications that need realtime scheduling may need
  to do so.
- **The upstream WebKitGTK behavior is not fixed.** The mitigation works in
  SlashIt's own process. It does not change the kernel, RealtimeKit or WebKitGTK.
- **Issue #269 remains open.** The official Linux artifact of this release has
  not been validated yet. Until it is, a startup failure on your system is still
  possible, and repeated launches are not a guaranteed workaround. (Superseded
  on 2026-10-29 for one host: see the verification update above.)
- **Media playback was not tested for this build.**
- **The installers are not code-signed.** Windows SmartScreen and macOS
  Gatekeeper warn on first launch. The updater's signatures are a different
  mechanism and do not remove those warnings.
- **Installation and launch are not verified on every platform.** Which
  artifacts were checked for this build, and which were not, is recorded in
  [`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.3/docs/installation.md).
  Treat an unverified platform as untested.
- **Updates from a published release have not been run end to end.** An update
  installed through the application has been exercised only in a local
  experiment, with a disposable test key. (Superseded on 2026-10-29 for one
  host: see the verification update above.)
- **The AppImage update replaces the file without an atomic step.** An update
  interrupted by a crash or a power loss has not been tested.
- The product acceptance checks use fake agent providers. A real agent provider
  has not been run against this build.

## [0.0.2]

The first public experimental prerelease. It is not production-ready, and it
has not been validated on every platform. Read the known issues below before
you install it.

The feature set is the one described in the [0.0.1 section](https://github.com/BarraDev/slashit/blob/v0.0.2/CHANGELOG.md#001) of the changelog. That
version was prepared as a draft and never published, so there is no earlier
public install to upgrade from. This release carries 0.0.1's features forward
and changes the points listed here.

**Installing.** Choose the installer for your platform and follow
[`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.2/docs/installation.md).
It names each file, says what was checked for it, and says what was not.

### Changed

- **The updater uses HTTPS only.** Release listings, update manifests and update
  downloads are fetched over HTTPS. A redirect from HTTPS to plain HTTP is
  refused, and a redirect chain is limited to five hops. An update whose
  download location is not HTTPS is refused before anything is downloaded.
  Signature checks and release selection are unchanged.
- The contribution guide explains how pull requests reference issues, and the
  README links to the issue tracker.

### Fixed

- The Windows release job stopped before it built any installer, because the
  step that writes the release description ran under PowerShell, which rejects
  the POSIX shell syntax the step uses. The step now names its shell. A
  heuristic check in CI refuses workflow steps that use POSIX syntax without
  naming a shell, so the same failure is caught before a tag is pushed.

### Known issues

- **The Linux AppImage may fail to start.** On some Linux systems the operating
  system ends SlashIt during startup (a SIGKILL). The AppImage bundles its own
  copy of WebKitGTK, and that copy's realtime scheduling watchdog is the
  established trigger. Tracked in
  [issue #269](https://github.com/BarraDev/slashit/issues/269). This release
  does not fix it. Starting SlashIt again may succeed, but repeated launches are
  not a guaranteed workaround. The `.deb` and `.rpm` packages use the WebKitGTK
  installed on your system instead, so their behavior depends on your
  distribution.
- **The installers are not code-signed.** Windows SmartScreen and macOS
  Gatekeeper warn on first launch. The updater's signatures are a different
  mechanism and do not remove those warnings; see
  [`docs/releasing.md`](https://github.com/BarraDev/slashit/blob/v0.0.2/docs/releasing.md).
- **Installation and launch are not verified on every platform.** Which
  artifacts were installed and launched for this build, and which were not, is
  recorded in [`docs/installation.md`](https://github.com/BarraDev/slashit/blob/v0.0.2/docs/installation.md). Treat an
  unverified platform as untested.
- **Updates from a published release have not been run end to end.** The
  updater signing key's compatibility probe passed. An update installed through
  the application has been exercised only in a local experiment, with a
  disposable test key, not with the release key or a published release.
- **The AppImage update replaces the file without an atomic step.** An update
  interrupted by a crash or a power loss has not been tested, and Windows
  staged-install lifecycle defects are known and not addressed in this release.
- The product acceptance checks use fake agent providers. A real agent provider
  has not been run against this build.
- A background job whose shell has already exited keeps running when its
  terminal closes or SlashIt quits. The quit and restart dialogs say so.

## [0.0.1]

A prerelease for testers. Install it by hand the first time. After that, the
in-app updater offers later prereleases to people who choose the Prerelease
update channel, and never to people on the Stable channel. The features listed
below are the full feature set of this prerelease.

**Installing.** Download the installer for your platform from the GitHub
release page: the `.deb`, `.rpm` or `.AppImage` on Linux, the `.dmg` on macOS
(Apple Silicon and Intel), and the `.msi` or NSIS `.exe` on Windows. The
installers are not code-signed by Microsoft or Apple, so Windows SmartScreen and
macOS Gatekeeper are expected to warn on the first launch. On Windows, choose
"More info", then "Run anyway". On macOS, open the app from its context menu.
Neither warning has been seen on a real machine for this build.

**Updating.** The in-app updater is on by default. It checks GitHub Releases for
newer versions, verifies each update against SlashIt's signing key, and installs
it when you ask. For this prerelease the update path has not been run end to
end (see the known gaps). An installed 0.0.1 is designed to be offered the next
stable release once one is published. To turn the updater off, set
`auto_update = false` in `features.toml` in SlashIt's configuration directory,
then restart SlashIt. The `SLASHIT_FEATURE_AUTO_UPDATE` environment variable
overrides the file. An installation from a `.deb` or `.rpm` package is not
replaced by the in-app updater; the app says so, and you can install the newer
package from the release page.

### Added

- **Product Workspaces.** A Product Workspace groups several related Projects.
  A Project belongs to at most one, and you attach or detach Projects on the
  Workspaces page. When a member Project's task runs and the Workspace folder
  exists, the coding agent starts in that folder, so instruction files kept
  there are shared by every member Project. Each task's diff, review, commit and
  pull request still cover only its own Task Checkout. There are no combined
  views across Projects yet. A Project whose Workspace is no longer registered
  is listed under "Unresolved membership"; detaching it makes it standalone.
- **Task Checkouts.** Each task works in its own Task Checkout: a Git worktree
  on its own branch, kept in SlashIt's data directory rather than in your
  repository. SlashIt creates and removes these worktrees with Git itself, so no
  additional tool is needed. Parallel tasks never edit the same files, and each
  checkout has its own terminals.
- **Projects without a remote.** A repository with commits but no remote runs
  tasks from start to finish, including AI Review and Human Review. Steps that
  need a remote, such as pushing and opening a pull request, are offered only
  where a supported remote exists.
- **Local completion.** In a project that cannot open pull requests, an approved
  task can be completed locally. Its Task Checkout is removed, the task is marked
  Done, and its branch is kept, unmerged and unpushed. Integrate locally moves a
  local branch to the exact commit you approved, after a confirmation that lists
  what will change, and it never pushes. Projects that can open pull requests
  keep them as the default way to finish a task.
- **Repository setup.** Settings > Repository shows whether a project can run
  tasks and, if it cannot, why. It can detect the default branch of `origin`, and
  it can initialize a folder that has no version control, with Git or with
  Jujutsu. Initializing never chooses a branch name for you, and it refuses if
  the folder changed after it was shown to you. A Jujutsu repository must be
  colocated with Git; one that is not is refused, with the command that fixes it.
- **Pull request review.** The PR review assistant lists every reviewer comment
  on a pull request with the agent's recommendation. For each comment, choose
  Fix, Skip or Question, edit the reasoning and the proposed change, and then
  apply the approved fixes in one pass. Replies can be posted back on the pull
  request.
- **Headless daemon.** The `slashitd` binary runs the control channel and the
  task queue without a window or webview. The Linux packages (`.deb`, `.rpm` and
  `.AppImage`) are meant to include it; the package contents are listed under the
  known gaps. Elsewhere, build it from source with
  `cargo build -p slashit-ui --bin slashitd --release`.
- **Control channel and CLI.** The `slashit` command-line client controls the
  running app from a terminal or a script. The `.deb` and `.rpm` packages are
  meant to install it at `/usr/bin/slashit`; the AppImage, macOS and Windows
  installers are not, so build it with `cargo build -p slashit --release` there.
  The channel uses a Unix domain socket on Linux and macOS and a named pipe on
  Windows, both protected by the operating system. A loopback TCP listener is
  available too, but it is off by default and requires a bearer token.
- **Window and tray.** Closing the main window hides it, and the app keeps
  running. A click on the system tray icon shows the window again.
- **Project storage.** Each project keeps its board outside the repository by
  default, or inside it at `.slashit/` so it can be committed and shared. The
  board can also be detected automatically. Settings > Storage previews a move,
  with file counts, sizes and any conflicts, and changes nothing until you
  confirm.
- **Update channels.** Settings > Application updates offers Stable (the default)
  and Prerelease. Stable offers stable releases only; Prerelease also offers
  prereleases. The installed build's channel is shown separately from the
  channel you select.
- **Feature flags.** Unfinished features can ship turned off. Flags are stored in
  `features.toml` in SlashIt's configuration directory, and the
  `SLASHIT_FEATURE_<NAME>` environment variable overrides them. `slashit
  features` shows each flag's value and which setting decided it.
- **Documentation and project files.** Design notes on storage locations, the
  IPC security model, the headless daemon and the release procedure are in
  `docs/`. A contribution guide, a code of conduct and a security policy are at
  the repository root.

Known gaps in this prerelease:

- No installer has been installed or launched on its target platform yet. That
  covers the `.deb`, `.rpm` and `.AppImage` on Linux, the `.msi` and NSIS `.exe`
  on Windows, and the `.dmg` on macOS. Upgrading over an earlier install has not
  been tested either.
- The Linux packages were checked only as built locally, with a disposable
  signing key and not the release key. The `.deb` and `.rpm` contain `slashit`,
  `slashit-ui` and `slashitd`. The `.AppImage` contains `slashitd` and
  `slashit-ui`, and not the `slashit` client. No package contains the test
  fixture binary. The macOS and Windows installers have not been checked for
  `slashitd`, and the packages from the release workflow have not been checked.
- The installers are not code-signed, so Windows SmartScreen and macOS Gatekeeper
  warn on first launch. The warnings have not been observed on real machines.
- The update path has not been run against a published release. The updater
  signing probe passed on the commit this tag names, so the production key
  matches the public key the application ships with. The download and the
  installation of a signed update have not been exercised against a published
  release. The Stable channel has nothing to offer until a stable release newer
  than 0.0.1 is published, so it cannot be tested live before then.
- A background job whose shell has already exited keeps running when its
  terminal closes or SlashIt quits. The quit and restart dialogs say so.
- The product acceptance checks use fake agent providers. A real provider has
  not been run against this build.

[0.0.5]: https://github.com/BarraDev/slashit/compare/v0.0.4...v0.0.5
[0.0.4]: https://github.com/BarraDev/slashit/compare/v0.0.3...v0.0.4
[0.0.3]: https://github.com/BarraDev/slashit/compare/v0.0.2...v0.0.3
[0.0.2]: https://github.com/BarraDev/slashit/compare/v0.0.1...v0.0.2
[0.0.1]: https://github.com/BarraDev/slashit/releases/tag/v0.0.1
[Unreleased]: https://github.com/BarraDev/slashit/compare/v0.0.5...HEAD
