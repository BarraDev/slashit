# Arch Linux packaging

This recipe packages SlashIt for Arch Linux. It lives in this repository so that
the repository is the single source for it. The AUR is not used as a source of
truth.

**Status.** Nothing here is published. The package is not in the AUR, and no
`pacman -S` or AUR helper command is available yet. Build it locally as described
below. The `slashit-bin` recipe packages a pinned official `.deb` release asset
of SlashIt, which is an experimental prerelease; `pkgver` in its PKGBUILD is the
single source of the packaged version. Moving it to a newer release follows the
[release-day sequence](#release-day-sequence-slashit-bin).
Read [the installation guide](../../docs/installation.md) before you install it.

## Packages

| Directory | Package | Contents | Build input |
|---|---|---|---|
| `slashit-bin/` | `slashit-bin` | The upstream `SlashIt_X.Y.Z_amd64.deb` release asset, unpacked and installed without changes. | Pinned `.deb` URL and SHA-256 on GitHub Releases. Nothing is compiled. |
| `slashit-git/` | `slashit-git` | A development snapshot built from the head of the upstream default branch. | `git+https://github.com/BarraDev/slashit.git`, branch `main` (`#branch=main`; `SKIP` checksum, as for any VCS source). Compiled locally. |

`slashit-bin` and `slashit-git` both provide and conflict with the name
`slashit`, which is reserved for a future release source package. Do not install
more than one SlashIt package at a time.

### `slashit-git`

`slashit-git` is the VCS (development) package. Each build compiles whatever
`main` is at that moment, so it is not a release and carries no release
verification. `pkgver` is computed by `pkgver()` from `git describe` on the
newest `v*` tag, for example `X.Y.Z.r12.gabcdef0`.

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
clone goes to `SRCDEST`, so reuse the build directories below. Run
`makepkg -od` first if you only want to see the `pkgver` it will produce.

- The source tracks `main` explicitly (`#branch=main`), so the build fails if
  that branch disappears instead of following a renamed default branch.
- `main` pins trunk 0.22.0 (`.github/actions/install-trunk/action.yml`); the
  Arch `trunk` package may differ, and a large version gap is a build-behavior
  risk. The past validation build described below used trunk 0.21.14.
- The recipe uses the system `rust` toolchain, not the toolchain pinned by the
  repository, so the compiler can differ from the one CI uses.
- The recipe sets `!debug`, as `slashit-bin` does. The release profile builds
  without debug information, so makepkg's debug split would only produce an
  empty `slashit-git-debug` package whose build-id links point at nothing. This
  option was added after that validation build and has not been rebuilt.

Validation: a past build compiled the recipe's frontend, `slashit-ui`,
`slashitd` and `slashit`. Current limitations:

- The `trunk build --release` override was added after that build and has not
  been rebuilt, so the release-profile frontend is not verified by a build.
- `slashit-git` has not been installed with pacman or built in a clean chroot.
- A gap between the Arch `trunk` version and the one `main` pins may change
  build behavior, as noted above.

### Release source package

There is no release source package. Creating one is a separate decision. Its
precondition, a tagged release that contains the updater guard from PR #335
(commit `8d6979b`), has been met since `v0.0.4`. `slashit-git` is a development
snapshot and does not replace a release source package.

## Build locally with makepkg

Run every command as a normal user. Do not run `makepkg` as root, and do not
use `makepkg -i`; install with `pacman -U` only when you decide to.

Keep build output out of the repository by pointing the makepkg directories at a
build directory in your user cache:

```bash
export SLASHIT_PKG_BUILD="$HOME/.cache/slashit-arch-build"
mkdir -p "$SLASHIT_PKG_BUILD"/{build,srcdest,pkgdest,srcpkgdest}
cd packaging/arch/slashit-bin
BUILDDIR="$SLASHIT_PKG_BUILD/build" \
SRCDEST="$SLASHIT_PKG_BUILD/srcdest" \
PKGDEST="$SLASHIT_PKG_BUILD/pkgdest" \
SRCPKGDEST="$SLASHIT_PKG_BUILD/srcpkgdest" \
  makepkg -f --noconfirm &&
pkg="$(PKGDEST="$SLASHIT_PKG_BUILD/pkgdest" makepkg --packagelist)"
```

The last line stores the path of the built package in `pkg`. The commands below
use it, so run them in the same shell.

Regenerate `.SRCINFO` in either package directory after any change to the PKGBUILD, with
`makepkg --printsrcinfo > .SRCINFO`. The AUR reads `.SRCINFO`, not the PKGBUILD.

Check the recipe and inspect the package it produced:

```bash
namcap PKGBUILD
namcap "$pkg"
bsdtar -tvf "$pkg"
```

`namcap` reports the binaries as unstripped. That is intentional: the PKGBUILD
sets `!strip` so the installed files stay byte-identical to the release.

## Directories makepkg uses

| Variable | Default | Purpose |
|---|---|---|
| `BUILDDIR` | `$startdir` (the package directory) | Parent of `src/` and `pkg/`. Set it to a directory outside the repository. |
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
sudo pacman -U "$pkg"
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

The packaged `slashit-ui` carries the Debian bundle marker that the
upstream `.deb` build writes into the binary. The updater checks the marker
before the `APPIMAGE` variable, so an inherited `APPIMAGE` should not change the
classification, and the updater should refuse to update and leave the
package-managed files alone.

The packaged binary contains the updater guard added in PR #335: its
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

This sequence is part of the standard release lifecycle and extends
[`docs/releasing.md`](../../docs/releasing.md).

1. Tag and build as in `docs/releasing.md`; the release workflow leaves a draft.
2. **Prepare from the draft.** Download and verify the draft's `.deb` into an
   empty directory outside the repository, preview, then apply:
   ```bash
   release_dir="$HOME/.cache/slashit-arch-build/release-X.Y.Z"
   scripts/arch-release-deb.sh fetch X.Y.Z "$release_dir/draft" --draft
   scripts/sync-arch-package.sh --dry-run X.Y.Z --deb "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --apply   X.Y.Z --deb "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
   (cd packaging/arch/slashit-bin && makepkg --printsrcinfo | diff - .SRCINFO)
   ```
   Review the dependencies and the updater text as described under
   [Checks at every sync](#checks-at-every-sync). Then build as described above
   and run `namcap`. Keep the result as a local, unpushed change; a public recipe
   must not point at an unpublished asset.
3. Publish the release (maintainer decision, after macOS validation).
4. **Synchronize the public recipe.** Fetch the published asset into a new empty
   directory and require identical bytes to the draft:
   ```bash
   scripts/arch-release-deb.sh fetch X.Y.Z "$release_dir/public"
   cmp "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb" "$release_dir/public/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --check
   ```
   If the digests differ, re-apply from the published file. Then open the recipe
   PR against `main`.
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

### Checks at every sync

`sync-arch-package.sh` updates the version and checksum only. Check the following
by hand against the new `.deb`. First set `deb` to the file under check: the
draft `.deb` while preparing from the draft (step 2), and the published `.deb`
after fetching the public asset (step 4).

```bash
deb="$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
```

- **Dependencies.** Re-read the `Depends:` line of the new `.deb` (`fetch` prints
  it) and decide each entry of `depends` on that evidence. Do not copy the
  previous list without checking it.
- **Payload layout.** `package()` installs files from fixed paths. If a future
  `.deb` moves one of them, the build fails. This is intentional: update
  `package()` to match the new layout.
- **Updater guard.** The updater text in this README must not promise `pacman`
  advice unless the release tag contains commit `8d6979b` and the published
  `slashit-ui` contains the refusal text. Both checks only read:
  ```bash
  git merge-base --is-ancestor 8d6979b 'vX.Y.Z^{commit}'
  bsdtar -xOf "$deb" 'data.tar.*' |
    bsdtar -xOf - --include '*usr/bin/slashit-ui' |
    grep -a -c 'pacman on Arch Linux'
  ```
  The first command must exit with status 0 and the second must print a count of
  at least 1.
- **Debian bundle marker.** Verify it on the target binary before this README
  claims it is there:
  ```bash
  bsdtar -xOf "$deb" 'data.tar.*' |
    bsdtar -xOf - --include '*usr/bin/slashit-ui' |
    grep -a -c '__TAURI_BUNDLE_TYPE_VAR_DEB'
  ```

On 2026-12-19, the published 0.0.4 binary passed the updater guard check and the
`v0.0.3` tag did not contain the guard.

## Known gaps

- The 0.0.5 package was built from the official payload and installed with
  `pacman -U` on one Arch Linux host, replacing a 0.0.4 installation. The person
  running it confirmed desktop startup, navigation and restoration of the last
  location. This was an upgrade of an existing installation, not a clean
  installation. It does not test the in-app updater or any other platform.
- The updater refusal has not been run on an installed package.
- The package has not been built in a clean chroot.
- The icon directory `256x256@2` is non-standard. Whether icon lookup uses it has
  not been checked.

## Package names and distribution

- The package names are `slashit-bin` and `slashit`. `slashit` is reserved for a
  future source package.
- Recipes live under `packaging/arch/` in this repository. No Git submodules are
  used.
- Publishing to the AUR is not part of this repository's workflow.
- Maintainer: `Rui Andrada <shingonoide at gmail dot com>`.
