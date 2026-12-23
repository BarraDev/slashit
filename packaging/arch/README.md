# Arch Linux packaging

This recipe packages SlashIt for Arch Linux. It lives in this repository so that
the repository is the single source for it. The AUR is not used as a source of
truth.

**Status.** Nothing here is published. The package is not in the AUR, and no
`pacman -S` or AUR helper command is available yet. Build it locally as described
below. This recipe packages SlashIt 0.0.5, an experimental prerelease, the latest
published one. Moving it to a newer release follows the release-day sequence
below. Read
[the installation guide](../../docs/installation.md) before you install it.

## Packages

| Directory | Package | Contents | Build input |
|---|---|---|---|
| `slashit-bin/` | `slashit-bin` | The upstream `SlashIt_0.0.5_amd64.deb` release asset, unpacked and installed without changes. | Pinned `.deb` URL and SHA-256 on GitHub Releases. Nothing is compiled. |
| `slashit-git/` | `slashit-git` | A development snapshot built from the head of the upstream default branch. | `git+https://github.com/BarraDev/slashit.git`, branch `main` (`#branch=main`; `SKIP` checksum, as for any VCS source). Compiled locally. |

`slashit-bin` and `slashit-git` both provide and conflict with the name
`slashit`, which is reserved for a future release source package. Do not install
more than one SlashIt package at a time.

### `slashit-git`

`slashit-git` is the VCS (development) package. Each build compiles whatever
`main` is at that moment, so it is not a release and carries no release
verification. `pkgver` is computed by `pkgver()` from `git describe` on the
newest `v*` tag, for example `0.0.4.r12.gabcdef0`.

- It needs `git`, `rust`, `rust-wasm`, `trunk` and `cargo-tauri` to build. The
  build runs `cargo tauri build --no-bundle -- --locked` with `beforeBuildCommand`
  overridden to `trunk build --release`, and embeds the frontend, then `cargo build --release --locked -p slashit` for
  the command-line client. Trunk downloads its pinned Tailwind CLI and
  `wasm-bindgen` during the build, so the build needs network access.
- It installs `slashit-ui`, `slashitd`, `slashit`, a desktop entry, three icon
  sizes and `LICENSE`, the same layout as `slashit-bin`.
- The build is not bundled, so the binary carries no bundle marker. The in-app
  updater classifies it as unpackaged and refuses to replace it. Update by
  rebuilding the package.
- The source follows `main`, so builds are not reproducible and the git source is
  not checksummed (`SKIP`, as for any VCS source). Use `slashit-bin` if you want a published artifact.

Build it the same way as `slashit-bin`, from `packaging/arch/slashit-git`. The
clone goes to `SRCDEST`, so reuse the scratch directories below. Run
`makepkg -od` first if you only want to see the `pkgver` it will produce.

- The source tracks `main` explicitly (`#branch=main`), so the build fails if
  that branch disappears instead of following a renamed default branch.
- `main` pins trunk 0.22.0 (`.github/actions/install-trunk/action.yml`); the
  Arch `trunk` package may differ, and a large version gap is a build-behavior
  risk. The validation build below used trunk 0.21.14.
- The recipe uses the system `rust` toolchain, not the toolchain pinned by the
  repository, so the compiler can differ from the one CI uses.
- The recipe sets `!debug`, as `slashit-bin` does. The release profile builds
  without debug information, so makepkg's debug split would only produce an
  empty `slashit-git-debug` package whose build-id links point at nothing. This
  option was added after the validation build below and has not been rebuilt.

Validation: a real `makepkg -fd` build (dependency check skipped because the
host provides `trunk`, the `cargo tauri` CLI and the wasm target through mise and rustup
rather than pacman packages) compiled the frontend, `slashit-ui`, `slashitd` and
`slashit`. The r93 run produced
`slashit-git-0.0.4.r93.g8053ef3-1-x86_64.pkg.tar.zst` (23,989,098 bytes),
SHA-256 `c04538ddde55ac46f3acdd317874f0d6eb307361f9b448bad7363b5d985ee741`. Its
listing holds three binaries (`slashit-ui`, `slashitd`, `slashit`),
`SlashIt.desktop`, three icon sizes and `LICENSE`. An earlier r90 build started
under Xvfb, and `slashit --version` and `slashitd --help` ran. The r93 build log
showed the frontend compiled in the dev profile, because `tauri.conf.json` runs a
plain `trunk build`. The recipe now overrides that to `trunk build --release`;
that change was not rebuilt, so the release-profile frontend is not yet
verified by a build. The package has not been installed with pacman or built in
a clean chroot.

### Deferred: release source package

There is no release source package in this repository yet. A release source recipe built from the
`v0.0.3` tag would install the updater as it stands on that tag. That code
classifies any process started with an inherited `APPIMAGE` variable as an
AppImage. The tag does not contain the guard added in PR #335, so a source build
from it could replace a package-managed binary. Reconsider a source package only
after an official tagged release contains that guard. The `v0.0.4` tag does
contain it (commit `8d6979b`), and so does the published 0.0.4 `slashit-ui`, so
that condition is met for 0.0.4. `slashit-git` is a development snapshot and does not replace a release source
package.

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

Regenerate `.SRCINFO` in either package directory after any change to the PKGBUILD, with
`makepkg --printsrcinfo > .SRCINFO`. The AUR reads `.SRCINFO`, not the PKGBUILD.

Check the recipe and inspect the package it produced:

```bash
namcap PKGBUILD
namcap "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.5-1-x86_64.pkg.tar.zst"
bsdtar -tvf "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.5-1-x86_64.pkg.tar.zst"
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
sudo pacman -U "$SLASHIT_SCRATCH/pkgdest/slashit-bin-0.0.5-1-x86_64.pkg.tar.zst"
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

The packaged `v0.0.5` `slashit-ui` carries the Debian bundle marker that the
upstream `.deb` build writes into the binary. The updater checks the marker
before the `APPIMAGE` variable, so an inherited `APPIMAGE` should not change the
classification, and the updater should refuse to update and leave the
package-managed files alone. The marker was read from the binary; the updater
was not run.

The packaged `v0.0.5` binary contains the updater guard added in PR #335: its
`.deb` refusal names `pacman` on Arch Linux. `scripts/arch-release-deb.sh fetch`
refuses any `.deb` whose `slashit-ui` lacks that text. The guard is in the
desktop app only; `slashitd` does not carry it. The updater skips draft
releases (`update_feed::select`), so a draft never reaches a user.

On Arch, update by building a newer recipe and installing it with `pacman -U`.
The updater does not replace `/usr/bin/slashit-ui`.

## Release-day sequence (slashit-bin)

The recipe pins the SHA-256 of the released `.deb`, so it can be finalized only
from that artifact. It is never part of the commit that produces the binary, and
the recipe commit made after the tag is never a tag target. Every step is local
and read-only towards the system: no sudo, no `pacman -U`, no AUR push, no tag or
release creation. `gh` must be authenticated with read access to releases.

1. Tag and build as in `docs/releasing.md`; the release workflow leaves a draft.
2. **Prepare from the draft.** Download and verify the draft's `.deb` into an
   empty scratch directory outside the repository, preview, then apply:
   ```bash
   scripts/arch-release-deb.sh fetch X.Y.Z "$SCRATCH/draft" --draft
   scripts/sync-arch-package.sh --dry-run X.Y.Z --deb "$SCRATCH/draft/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --apply   X.Y.Z --deb "$SCRATCH/draft/SlashIt_X.Y.Z_amd64.deb"
   (cd packaging/arch/slashit-bin && makepkg --printsrcinfo | diff - .SRCINFO)
   ```
   Then build with the scratch directories above and run `namcap`. Keep the
   result as a local, unpushed change; a public recipe must not point at an
   unpublished asset.
3. Publish the release (maintainer decision, after macOS validation).
4. **Synchronize the public recipe.** Fetch the published asset into a new empty
   directory and require identical bytes to the draft:
   ```bash
   scripts/arch-release-deb.sh fetch X.Y.Z "$SCRATCH/public"
   cmp "$SCRATCH/draft/SlashIt_X.Y.Z_amd64.deb" "$SCRATCH/public/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --check
   ```
   If the digests differ, re-apply from the published file. Then update the
   README and `docs/installation.md` versions and open the recipe PR against
   `main`.
5. `scripts/arch-release-deb.sh completed` (the scheduled "Arch recipe release
   check" workflow, `.github/workflows/arch-recipe-release.yml`) fails only while
   a published release is newer than the recipe's `pkgver`. It does not run on
   push or pull request, so unreleased versions never turn main CI red.

Guards: `fetch` refuses zero or several matching releases or assets, a draft
state other than the one requested, a size or GitHub digest that differs from
the bytes, a control `Version` other than `X.Y.Z`, an architecture other than
`amd64`, a payload missing a file the PKGBUILD installs, and a `slashit-ui`
without the Arch updater refusal. `sync-arch-package.sh --deb` repeats the
version and architecture check, and there is no default checksum. Run
`scripts/test-sync-arch-package.sh` to exercise these guards against a fake `gh`.

## Known gaps

- The 0.0.3 package was installed and removed with `pacman -U` and `pacman -R`
  in an Arch container; the 0.0.5 package has not been installed. With 0.0.3,
  the CLI and daemon started against a live state directory. The desktop UI
  started under Xvfb, and its tray initialized. Window rendering and interaction
  were not checked.
- The updater refusal was not run on an installed package.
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
