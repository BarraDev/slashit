# Installing SlashIt

SlashIt 0.0.5 is an **experimental prerelease**. It is not production-ready.
Read the [troubleshooting and limitations](#troubleshooting-and-limitations)
before you install it. If SlashIt is already installed,
[back up your data](#back-up) first. SlashIt has not been verified on every
platform or for every feature, such as the embedded terminal and media playback.

The release notes in [`CHANGELOG.md`](../CHANGELOG.md) list what changed.

## Requirements

- A supported platform: x86_64 (amd64) Linux, Windows x64, or macOS on x64 or
  Apple silicon (arm64), as listed [below](#choose-an-installer). ARM Linux needs
  a [source build](../README.md#build-from-source). There is no Windows ARM64
  build.
- `git`. Jujutsu (`jj`) is not needed: its support is experimental and off by
  default (the `experimental_jj` feature flag, Settings > Jujutsu).
- To run a Task: Claude Code or OpenCode.
- For the GitHub Issues and pull-request features: the GitHub CLI, `gh`.

## Choose an installer

Download the file for your system from
[GitHub Releases](https://github.com/BarraDev/slashit/releases).

| Platform | File | Architecture | CLI (`slashit`) | Daemon (`slashitd`) |
|---|---|---|---|---|
| Linux | `SlashIt_0.0.5_amd64.AppImage` | x86_64 | No | Yes |
| Linux (Debian, Ubuntu) | `SlashIt_0.0.5_amd64.deb` | x86_64 | Yes | Yes |
| Linux (Fedora, RHEL-like) | `SlashIt-0.0.5-1.x86_64.rpm` | x86_64 | Yes | Yes |
| Windows | `SlashIt_0.0.5_x64-setup.exe` (NSIS) | x64 | No | Yes |
| Windows | `SlashIt_0.0.5_x64_en-US.msi` | x64 | No | Yes |
| macOS, Apple silicon | `SlashIt_0.0.5_aarch64.dmg` | arm64 | No | Yes |
| macOS, Intel | `SlashIt_0.0.5_x64.dmg` | x86_64 | No | Yes |

On Arch Linux, build a local package from the `.deb`. See
[Arch Linux](#arch-linux).

The release also contains `.sig` files, `latest.json` and `.app.tar.gz` files.
These are for the updater. Do not install them.

## Install on Linux

### AppImage

```bash
chmod +x SlashIt_0.0.5_amd64.AppImage
./SlashIt_0.0.5_amd64.AppImage
```

If it does not start, see
[The AppImage may fail to start](#the-linux-appimage-may-fail-to-start). For the
command-line client, use the `.deb` or `.rpm`, or build it from source.

### Debian and Ubuntu (`.deb`)

```bash
sudo apt install ./SlashIt_0.0.5_amd64.deb
slashit --version
```

The package is named `slash-it`, not `slashit`. It installs:

- `/usr/bin/slashit-ui` (the desktop app)
- `/usr/bin/slashit` (the command-line client)
- `/usr/bin/slashitd` (the headless daemon)
- a `SlashIt` desktop entry, icons and the license

It depends on `libwebkit2gtk-4.1-0`, `libgtk-3-0` and
`libayatana-appindicator3-1`. It has no install or removal scripts. These
commands have not been run on a Debian or Ubuntu system.

### Fedora and RHEL-like systems (`.rpm`)

```bash
sudo dnf install ./SlashIt-0.0.5-1.x86_64.rpm
slashit --version
```

The published `.rpm` payload contains the same programs as the `.deb`. Its system
dependencies were not checked, and installation and these commands are untested.

### Arch Linux

The `slashit-bin` recipe repackages the official `.deb` release payload, with its
files unchanged, for local installation through pacman. You build it yourself from
the recipe in [`packaging/arch/`](../packaging/arch/README.md). Neither recipe is
published to the AUR, so there is no `pacman -S` or AUR-helper command.

Follow the README's
[Prerequisites](../packaging/arch/README.md#prerequisites), then
[Build locally with makepkg](../packaging/arch/README.md#build-locally-with-makepkg)
and then [Install and remove](../packaging/arch/README.md#install-and-remove).

## Install on Windows

Run `SlashIt_0.0.5_x64-setup.exe` or `SlashIt_0.0.5_x64_en-US.msi`.

The installers are not code-signed, so SmartScreen shows "Windows protected your
PC" on first run. Choose "More info", then "Run anyway". This has not been tested
on a Windows machine.

## Install on macOS

Open the disk image for your processor, drag SlashIt to Applications, and start
it.

The app is not notarized, so Gatekeeper refuses the first launch. On recent macOS
versions, open System Settings, go to Privacy & Security, and choose Open Anyway
for SlashIt. Control-click and Open may not bypass the check. This has not been
tested on a Mac.

If macOS says the app is damaged, that is a different message, and this page does
not cover it. Do not turn off Gatekeeper or other system-wide protections.

## Update

[Back up your data](#back-up) before you update.

| Installed from | How to update |
|---|---|
| `.deb` or `.rpm` | Install the newer package from the release page. The in-app updater does not replace these installs. |
| Arch package | Build the newer recipe and install it with `pacman -U`. |
| AppImage, Windows, macOS | Use the in-app updater, or install the newer file by hand. |

The in-app updater is on by default. It lists published releases and skips
drafts. It downloads over HTTPS only and verifies each update's signature before
installing it. That signature does not code-sign the installers, so it does not
remove the Windows or macOS warnings. See [`releasing.md`](releasing.md),
section 7.

A new install uses the **Stable** update channel, which does not offer
prereleases. No stable release exists yet, so select the **Prerelease** channel in
Settings if you want to be offered later versions.

To turn the updater off, set `auto_update = false` in `features.toml` in
SlashIt's configuration directory and restart SlashIt.

## Uninstall

[Back up your data](#back-up) first if you want to keep your boards.

| Installed from | How to remove | Status |
|---|---|---|
| AppImage | Delete the file. | Your data stays. |
| `.deb` | `sudo apt remove slash-it` | Command not tested. The package has no removal scripts. |
| `.rpm` | `sudo dnf remove slash-it` | Not tested. |
| Arch package | `sudo pacman -R slashit-bin` | Removes only the package's files. |
| Windows | Settings > Apps | Not tested. It may or may not keep your data. |
| macOS | Delete SlashIt from Applications. | Not tested. It may or may not keep your data. |

## Troubleshooting and limitations

### The Linux AppImage may fail to start

On some Linux systems the operating system ends SlashIt during startup (a
SIGKILL). The AppImage bundles its own copy of WebKitGTK, and that copy's
realtime scheduling watchdog is the established trigger. This is tracked in
[issue #269](https://github.com/BarraDev/slashit/issues/269), which remains open.

SlashIt has a temporary startup mitigation. When the loaded WebKitGTK is older
than 2.54.1, or its version cannot be read, SlashIt lowers the soft
realtime-priority limit of its own process before the window opens. A startup
attempt with the 0.0.5 AppImage on one host was aborted without a conclusive
result, so its startup is not validated.

- If startup fails, start SlashIt again. That may succeed.
- If SlashIt never starts, the in-app updater cannot run either. Install a newer
  release by hand from the release page.
- Terminals and agent processes that SlashIt starts inherit the lower soft limit.
  A plain `chrt -f` is refused while it is in place. A process can raise its soft
  limit back to the inherited hard limit without privilege, and software that
  needs realtime scheduling may need to do so.
- The `.deb` and `.rpm` packages use your system's WebKitGTK. The same version
  check decides whether the mitigation applies.

### Git over HTTPS from the AppImage

The AppImage does not pass its bundled library paths to the host `git` and its
helpers. Without this, a push could fail with a symbol lookup error and no pull
request was created. Tests cover the behavior, but it has not been confirmed in a
packaged AppImage.

### Reporting a problem

Open an issue at <https://github.com/BarraDev/slashit/issues>. Include your
platform, the installer you used, and the first lines of any error message.

## Your data

SlashIt keeps its state in these directories:

| Platform | Configuration | Data |
|---|---|---|
| Linux | `~/.config/slashit-app/` | `~/.local/share/slashit-app/` |
| macOS | `~/Library/Application Support/com.barradev.slashit-app/` | same as configuration |
| Windows | `%APPDATA%\barradev\slashit-app\config\` | `%APPDATA%\barradev\slashit-app\data\` |

Projects can keep their board inside the repository, in `.slashit/`. Uninstalling
SlashIt does not affect that folder. See
[`architecture/state-locations.md`](architecture/state-locations.md).

### Back up

Quit SlashIt and `slashitd`. Then copy these together, to a place outside the
directories themselves:

- the configuration and data directories above, including the `worktrees/`
  folder under the data directory, which can hold uncommitted work;
- the `.slashit/` folder of each Project that keeps its board in its repository;
- the Git state of each Project's repository, which holds the Task branches and
  the `refs/slashit/` references. Restoring the directories without it can leave
  worktree references inconsistent.

Record a checksum of the copy.

To restore, stop SlashIt and `slashitd` and restore everything together. Work
created after the backup, including new Tasks, is lost from SlashIt's state.
Changes made on GitHub, such as pull requests and comments, are not restored by
any file copy.

### Downgrading to 0.0.5

0.0.5 reads the boards this version writes. One kind of Task stays blocked there:
a Task whose review fix commit this version found again after its record was
lost, and that is not verified on the pull request yet. Only a person may publish
such a commit, and 0.0.5 has no way to ask for that. So 0.0.5 shows the Task under
"Fix unresolved", names the commit, and refuses Resolve with "the Task's branch or
checkout no longer matches the unresolved fix". While that stands, it applies,
pushes and publishes nothing for the Task, and does not finish or remove it.
Approvals and history stay as they are. Other Tasks work normally.

To release the Task, open it in this version again and use Publish to PR. The
block ends when PR Comment Review, opened after that, finds the commit in the
head of the Task's linked pull request. Finding it only on a branch of `origin`
is not enough. A Task whose commit was published but not read again yet is still
blocked in 0.0.5.

Amending or rebasing the commit away does not end the block. The Task branch can be
put back on the commit while only 0.0.5 runs, and 0.0.5 would then push it. This
version keeps working on such a Task; to work on it in 0.0.5, use the procedure
below.

To keep working on such a Task in 0.0.5 instead, roll back the board and the Git
state together:

1. Note the commit that "Fix unresolved" names.
2. Quit SlashIt and `slashitd`.
3. Restore the backup taken before the first launch of this version, all of it, as
   described under [Back up](#back-up). The board and each repository's Git state
   must come from the same backup. Never restore only one of them: an older board
   does not name the commit, so with the Task branch still where this version left
   it, 0.0.5 can push that commit.
4. Before starting 0.0.5, run `git rev-parse --is-shallow-repository` in the
   repository. If it prints `true`, run `git fetch --unshallow`, then check again: in
   a shallow clone, Git can miss a commit that the branch does hold. If the fetch
   fails, or the check does not print `false`, keep Auto-push off for that Task and
   do not rely on the next step to show that the commit is absent.
5. Run `git merge-base --is-ancestor <commit> <task-branch>` there. If it succeeds,
   the commit was already on the Task branch when the backup was made. 0.0.5 then has
   nothing that holds it back, so review that history first, and keep Auto-push off
   for that Task until you have. Only when the history is complete does an unknown
   commit, or a command that fails without a message, mean that the branch does not
   hold it.

Do not edit the board by hand to remove the block, for the same reason. This
procedure has not been tested with a 0.0.5 binary.

The block covers commits this version has already found again. If SlashIt was
stopped while it was committing review fixes, do this for that Task in this version
before downgrading. Opening PR Comment Review alone is not enough: the commit is not
looked for while the Task has an unresolved fix record.

1. Keep Auto-push off for the Task.
2. If the Task shows "Fixes made, not committed", do not press Resolve. Use Apply in
   PR Comment Review, which commits the fixes without making them again.
3. If the Task shows "Fix unresolved", check in its checkout whether the commit was
   made. If the fixes are still uncommitted, Apply is refused: commit them yourself
   on the Task branch, or remove them. When the checkout is clean and you have
   checked its latest commits, press Resolve.
4. Open PR Comment Review again after that, and wait for it to finish reading.
5. Confirm that each committed fix names its commit, for example "Committed in
   1a2b3c4, not verified on the PR", or "✓ Fixed in 1a2b3c4 · ✓ Replied" once its
   reply is posted. A replied fix that shows only "✓ Fixed · ✓ Replied" has no
   recorded commit: look for it with `git log` on the Task branch. Also confirm that
   the message "The fixes could not be checked on the pull request now" does not
   appear. A failed save is reported there.
   If that message appears, close the review and open it again. While it stays, or a
   fix shows "Fixed, commit unknown", do not downgrade: 0.0.5 may have nothing that
   stops it from pushing the commit.

Nothing here limits a `git push` you run yourself.

### Downgrading to 0.0.4

A Project's board is one file, and 0.0.5 can write Task fields that 0.0.4 does not
declare. That happens only when a Task uses one of them, for example a saved
pull-request description, an agent review or delivery request, continuation
instructions, or a candidate-recovery, supersession or delivery-disposition
record. A board without them loads in 0.0.4 without loss.

Once any Task of a board uses one of them, 0.0.4 refuses that Project's whole
board at startup: it loads none of its Tasks and saves nothing to it. The file is
left unchanged, and reinstalling 0.0.5 reads it again. Other Projects load
normally. 0.0.4 ignores Project settings that 0.0.5 added, such as the
Coordinator model or the pull-request auto-push default.

Downgrading is therefore a manual procedure, not a supported rollback. To go back
to 0.0.4 with a board it refuses, restore a backup taken before the first 0.0.5
launch. Restoring that backup does **not** preserve work created after the
upgrade: Tasks, Runs, reviews and any other change made with 0.0.5 are not in it.
The restore procedure has not been tested with a 0.0.4 binary.

An older build also keeps a Task's Activity above 200 entries as it is until it
records a new entry. Then it removes the oldest tool entries first. It removes
lifecycle milestones only when no tool entry is left.
