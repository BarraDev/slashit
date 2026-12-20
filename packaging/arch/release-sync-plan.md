# Arch recipe sync plan

This file lists what must change before `slashit-bin` packages a newer release,
where each value comes from, and what has already been checked. It is a plan.
The recipe is pinned to the latest published release (0.0.4) and moves only when the artifacts for the target release
exist. The exact sequence is in `README.md` (Release-day sequence).

## Status (2026-12-19)

- The recipe packages **0.0.3**: `slashit-bin/PKGBUILD` has `pkgver=0.0.3`, and
  its `sha256sums` entry is the digest it currently pins. That digest was not
  re-checked against the 0.0.3 asset in this change.
- The latest published release is **v0.0.4**, a prerelease published on
  2026-11-18 with 17 assets. Its `.deb` is not yet packaged by this recipe.
- **No v0.0.5 release exists.** There is no `v0.0.5` tag, no `v0.0.5` GitHub
  release, no `## [0.0.5]` section in `CHANGELOG.md`, no `0.0.5` line in
  `.github/release-channels.txt`, and `src-tauri/tauri.conf.json` still says
  `"version": "0.0.4"`. Every file this plan lists as a source for 0.0.5 is
  therefore still 0.0.4 or absent.
- **Gate:** the `sha256sums` value can be set only from a published
  `SlashIt_<version>_amd64.deb` asset of a real release. No checksum for 0.0.5
  is recorded or pre-computed here, and no placeholder is used.

## Prerequisites outside this recipe

These are release steps owned by the maintainer (see `docs/releasing.md`).
They must finish before any field below can change.

1. Write the `## [0.0.5]` CHANGELOG section and its link, and add a
   `0.0.5 prerelease` (or `stable`) line to `.github/release-channels.txt`.
2. Bump the version with `scripts/release-bump.sh --apply 0.0.5`, review the diff, and commit.
3. Tag `v0.0.5` and push the tag. Wait for the release workflow.
4. Validate macOS on the tagged commit, install and launch the artifacts, and
   publish the draft release. A draft is not an artifact a recipe can pin.

## Fields to change when the sync happens

`scripts/sync-arch-package.sh` automates the `PKGBUILD` and `.SRCINFO` rows of
the table below. After the release is published, run
`scripts/sync-arch-package.sh --apply X.Y.Z --deb <downloaded .deb>` (or pass the
SHA-256 instead of `--deb`). It sets `pkgver`, resets `pkgrel`, updates the
comment and `sha256sums`, rewrites the matching `.SRCINFO` lines and verifies the
two files agree. `--check` verifies agreement without changing anything. The
README, `docs/installation.md`, the `depends` review and the PR #335 guard checks
stay manual. `scripts/test-sync-arch-package.sh` tests the script.

Target version `X.Y.Z` is the tag without `v`, read from the published release.
Every value below comes from the source in the last column.

| File | Field | Current value | New value | Source |
|---|---|---|---|---|
| `slashit-bin/PKGBUILD` | `pkgver` | `0.0.3` | `X.Y.Z` | the published tag; equals `version` in `src-tauri/tauri.conf.json` at that tag |
| `slashit-bin/PKGBUILD` | `pkgrel` | `1` | `1` (reset for a new `pkgver`) | packaging convention |
| `slashit-bin/PKGBUILD` | comment on line 5 | `prerelease (v0.0.3, experimental)` | the target version and its channel | `.github/release-channels.txt` |
| `slashit-bin/PKGBUILD` | `sha256sums` | `a17357f7…daa15` (0.0.3) | SHA-256 of `SlashIt_X.Y.Z_amd64.deb` | the published asset, computed after download (see the checks below) |
| `slashit-bin/PKGBUILD` | `_deb`, `source` | derived from `pkgver` | no edit needed | `_deb="SlashIt_${pkgver}_amd64.deb"` |
| `slashit-bin/.SRCINFO` | `pkgver`, `source`, `sha256sums` lines | `0.0.3` in the `pkgver`, `source` (name and URL) and `sha256sums` lines | regenerated, not hand-edited | `makepkg --printsrcinfo > .SRCINFO` |
| `README.md` | status paragraph, package table, deferred paragraph, `namcap`/`bsdtar`/`pacman -U` paths (`slashit-bin-0.0.3-1-x86_64.pkg.tar.zst`) | 0.0.3 | target version | the same values as the PKGBUILD |
| `README.md` | "Updates and the updater on Arch" and "Known gaps" | state that the packaged 0.0.3 binary lacks the PR #335 guard | rewrite for the packaged version, after the check in the next section | the binary's strings |
| `../../docs/installation.md` | the Arch Linux subsection | "still packages the 0.0.3 `.deb`" | the target version | the PKGBUILD |

Fields that do **not** change without separate evidence:

- `depends` (`webkit2gtk-4.1`, `gtk3`, `libsoup3`, `libayatana-appindicator`,
  `dbus`). The 0.0.4 `.deb` declares `libwebkit2gtk-4.1-0`, `libgtk-3-0` and
  `libayatana-appindicator3-1`. It does not declare `libsoup3` or `dbus`. Re-read
  the new `.deb`'s `Depends:` at sync time and decide each entry on that evidence.
- `provides`, `conflicts`, `arch`, `license`, `url`, `pkgdesc`, `options`.
- The `package()` function. It installs `usr/bin/slashit-ui`, `usr/bin/slashitd`,
  `usr/bin/slashit`, `usr/share/applications/SlashIt.desktop`, three icon
  sizes, and `usr/share/doc/slash-it/copyright`. If a new `.deb` moves any of
  these, `install` fails, so the build reports the change rather than hiding it.

## Re-check of the PR #335 updater guard for the target build

PR #335 is commit `8d6979b`. It changed the `.deb` refusal in
`src-tauri/src/commands/updater.rs` so that it names `pacman` on Arch Linux. The
packaged binary carries the guard only if it was built from a commit that
contains `8d6979b`.

Checked on 2026-12-19 (read-only):

| Check | Result |
|---|---|
| `8d6979b` is an ancestor of `HEAD` of this worktree | yes |
| `8d6979b` is an ancestor of `v0.0.4` (commit `cbee93a…`) | yes |
| `8d6979b` is an ancestor of `v0.0.3` (commit `e04cc7a…`) | no |
| `slashit-ui` extracted from the published 0.0.4 `.deb` contains the `.deb` refusal text ("installed from a .deb package. Update it with the package manager") | yes (1 match) |
| The same binary contains "pacman on Arch Linux" | yes (1 match) |
| `slashitd` from the same `.deb` contains either string | no (expected: the refusal lives in the desktop app) |

This is what makes the 0.0.3 recipe's README statements true: the 0.0.3 binary
lacks the guard, and the 0.0.4 binary has it.

**For the target version, the sync is blocked until both of these hold:**

1. `git merge-base --is-ancestor 8d6979b vX.Y.Z^{commit}` succeeds, where
   `vX.Y.Z` is the published tag. It must be checked against the tag, not
   against `main`.
2. `slashit-ui` extracted from the published `SlashIt_X.Y.Z_amd64.deb` contains
   "pacman on Arch Linux". Use `bsdtar -xOf` to read `data.tar.*`, extract only
   `./usr/bin/slashit-ui` into an empty directory, and search it with
   `grep -a -c`. Do not run it.

If (2) fails, do not conclude from that alone that the tag lacks the guard:
check (2) reads the published `.deb` binary, not the tag. Check (1)'s ancestry
result is the tag-side evidence. Either way the sync stays blocked, and the
recipe's updater text must not promise pacman advice until both hold.

The README claim that `slashit-bin` carries the Debian bundle marker, which the
updater checks before `APPIMAGE`, has not been verified on any artifact here. It
must be checked again on the target binary before the README makes it.

## Checks to run at sync time (not run in this change)

Nothing in this list has been run. Each command needs the published 0.0.5 (or
later) artifact, which does not exist yet.

```bash
# 1. Read the release. It must be published, not a draft.
gh release view "vX.Y.Z" -R BarraDev/slashit --json isDraft,isPrerelease,assets

# 2. Download the .deb into an empty scratch directory outside the repository.
gh release download "vX.Y.Z" -R BarraDev/slashit -p "SlashIt_X.Y.Z_amd64.deb" -D "$SCRATCH_EMPTY_DIR"

# 3. Hash it. Compare with the digest GitHub lists for the asset.
sha256sum "$SCRATCH_EMPTY_DIR/SlashIt_X.Y.Z_amd64.deb"

# 4. Read the control data and the payload without installing anything.
bsdtar -xOf "$SCRATCH_EMPTY_DIR/SlashIt_X.Y.Z_amd64.deb" control.tar.gz  # or control.tar.zst
bsdtar -tf  "$SCRATCH_EMPTY_DIR/SlashIt_X.Y.Z_amd64.deb"

# 5. After editing the PKGBUILD, regenerate and build as the README describes.
makepkg --printsrcinfo > .SRCINFO
makepkg -f --noconfirm   # with the scratch directories from the README
namcap PKGBUILD
```

`makepkg --printsrcinfo` and `namcap` are validated only after a real sync. Until
then, neither is run and no `.SRCINFO` is regenerated.

## Out of scope

- Publishing to the AUR. It is not authorized (see the owner decisions in the
  README).
- A source package (`slashit`). The guard condition is met for the `v0.0.4`
  tag, but creating a source recipe is a separate decision.
- Installing a package into the owner's environment.
