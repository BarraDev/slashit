# Arch Linux packaging

This recipe packages SlashIt for Arch Linux. It lives in this repository so that
the repository is the single source for it. The AUR is not used as a source of
truth.

**Status.** Nothing here is published. The package is not in the AUR, and no
`pacman -S` or AUR helper command is available yet. Build it locally as described
below. This recipe packages SlashIt 0.0.3, an experimental prerelease. The
latest published prerelease is 0.0.4, and this recipe does not package it yet;
the steps for moving it are in
[`release-sync-plan.md`](release-sync-plan.md). Read
[the installation guide](../../docs/installation.md) before you install it.

## Packages

| Directory | Package | Contents | Build input |
|---|---|---|---|
| `slashit-bin/` | `slashit-bin` | The upstream `SlashIt_0.0.3_amd64.deb` release asset, unpacked and installed without changes. | Pinned `.deb` URL and SHA-256 on GitHub Releases. Nothing is compiled. |

`slashit-bin` provides and conflicts with the name `slashit`, which is reserved
for a future source package. Do not install another SlashIt package alongside it.

### Deferred: source package

There is no source package in this repository yet. A source recipe built from the
`v0.0.3` tag would install the updater as it stands on that tag. That code
classifies any process started with an inherited `APPIMAGE` variable as an
AppImage. The tag does not contain the guard added in PR #335, so a source build
from it could replace a package-managed binary. Reconsider a source package only
after an official tagged release contains that guard. The `v0.0.4` tag does
contain it (commit `8d6979b`), and so does the published 0.0.4 `slashit-ui`, so
that condition is met for 0.0.4. No source package is created by this change.

## Build locally with makepkg

Run every command as a normal user. Do not run `makepkg` as root, and do not
use `makepkg -i`; install with `pacman -U` only when you decide to.

Keep build output out of the repository by setting the makepkg directories to a
scratch location:

```bash
export SLASHIT_SCRATCH="$HOME/.cache/agent-scratch/slashit-app/arch"
mkdir -p "$SLASHIT_SCRATCH"/{build,srcdest,pkgdest,srcpkgdest}
cd packaging/arch/slashit-bin
BUILDDIR="$SLASHIT_SCRATCH/build" \
SRCDEST="$SLASHIT_SCRATCH/srcdest" \
PKGDEST="$SLASHIT_SCRATCH/pkgdest" \
SRCPKGDEST="$SLASHIT_SCRATCH/srcpkgdest" \
  makepkg -f --noconfirm
```

Regenerate `.SRCINFO` after any change to the PKGBUILD, with
`makepkg --printsrcinfo > .SRCINFO`. The AUR reads `.SRCINFO`, not the PKGBUILD.

Check the recipe and inspect the package it produced:

```bash
namcap PKGBUILD
namcap "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.3-1-x86_64.pkg.tar.zst"
bsdtar -tvf "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.3-1-x86_64.pkg.tar.zst"
```

`namcap` reports the binaries as unstripped. That is intentional: the PKGBUILD
sets `!strip` so the installed files stay byte-identical to the release.

## Directories makepkg uses

| Variable | Default | Purpose |
|---|---|---|
| `BUILDDIR` | `$startdir` (the package directory) | Parent of `src/` and `pkg/`. Set it to scratch. |
| `srcdir` | `$BUILDDIR/<pkgbase>/src` | Where sources are extracted. |
| `pkgdir` | `$BUILDDIR/<pkgbase>/pkg` | The fake root the package is installed into. |
| `SRCDEST` | the package directory | Downloaded sources, reused between builds. |
| `PKGDEST` | the current directory | Where the finished `.pkg.tar.zst` is written. |
| `SRCPKGDEST` | the current directory | Where `--source` packages are written. |

`makepkg -c` (`--clean`) removes `srcdir` and `pkgdir` after a successful build.
It does not remove `SRCDEST` (the downloaded `.deb`) or the packages written to
`PKGDEST`. Delete those yourself when you no longer need them.

## Dependencies

`makepkg` comes from the `base-devel` group. Install it with
`sudo pacman -S --needed base-devel` if it is missing.

`slashit-bin` needs the runtime dependencies listed in its PKGBUILD:
`webkit2gtk-4.1`, `gtk3`, `libsoup3`, `libayatana-appindicator` and `dbus`.
pacman installs them when you install the package.

## Install and remove

After a local build, install the package file with pacman:

```bash
sudo pacman -U "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.3-1-x86_64.pkg.tar.zst"
```

Remove it with:

```bash
sudo pacman -R slashit-bin
```

Pacman removes only the files the package owns. Your SlashIt data directories
are not owned by the package, so removing it leaves them in place.

## Updates and the updater on Arch

SlashIt has a built-in updater. It checks which kind of install is running and
refuses to replace files it does not own. The refusal happens before any file is
changed. Source: `src-tauri/src/commands/updater.rs`, `install_kind` and
`unsupported_reason`.

`slashit-bin` is expected to carry the Debian bundle marker that the upstream
`.deb` build writes into the binary. The updater checks the marker before the
`APPIMAGE` variable, so an inherited `APPIMAGE` should not change the
classification, and the updater should refuse to update and leave the
package-managed files alone. This has not been verified on a packaged binary.

The packaged `v0.0.3` binary does not contain the updater guard added in PR #335.
Its refusal says "Update it with apt or dpkg", which is wrong on Arch. The
refusal names `pacman` only in builds from `main` after PR #335. Do not rely on
the updater's advice for `slashit-bin` until an official tagged release contains
that change.

On Arch, update by building a newer recipe and installing it with `pacman -U`.
The updater does not replace `/usr/bin/slashit-ui`.

## Known gaps

- The package was installed and removed with `pacman -U` and `pacman -R` in an
  Arch container. The CLI and daemon started against a live state directory.
  The desktop UI started under Xvfb, and its tray initialized. Window rendering
  and interaction were not checked.
- The updater refusal was not run on an installed package.
- The `v0.0.3` binary does not contain the PR #335 guard (see above).
- The icon directory `256x256@2` is non-standard. Whether icon lookup uses it was
  not checked.

## Owner decisions

These decisions were made by the owner and are recorded here so they stay with
the recipe.

- Package names `slashit-bin` and `slashit` are approved, conditional on AUR
  namespace and ownership verification. This PR ships only `slashit-bin`; the
  name `slashit` is reserved for a future source package.
- Recipes live under `packaging/arch/` in this repository. No Git submodules.
- Local packaging development and validation are authorized. Public AUR
  publication is not authorized. No publication credential is configured, no AUR
  repository is pushed, and no package is installed into the owner's normal
  environment without a separate authorization.
- Maintainer identity: `Rui Andrada <shingonoide at gmail dot com>`.
