# Arch Linux packaging

Recipes that build SlashIt packages for Arch Linux. Neither package is published
to the AUR, so there is no `pacman -S` or AUR-helper command. You build them
locally from this repository.

SlashIt is an experimental prerelease. Read the
[installation guide](../../docs/installation.md) before you install it.

- To install SlashIt, follow [Using the packages](#using-the-packages).
- To update or release the recipes, see
  [Maintaining the recipes](#maintaining-the-recipes).

## Using the packages

### Choose a package

| Package | Choose it for | What it installs | Build input |
|---|---|---|---|
| `slashit-bin` | A published release. | The official `SlashIt_X.Y.Z_amd64.deb` files, unchanged. Nothing is compiled. | Pinned URL and SHA-256 on GitHub Releases. `pkgver` in the [PKGBUILD](slashit-bin/PKGBUILD) is the packaged version. |
| `slashit-git` | A development snapshot of `main`. It is not a release and has no release verification. | The same layout, compiled on your machine. | The `main` branch, unchecksummed (`SKIP`, as for any VCS source), so builds are not reproducible. |

Both provide and conflict with `slashit`, so install only one.

### Prerequisites

- `base-devel`, which provides `makepkg`:
  `sudo pacman -S --needed base-devel`.
- Runtime dependencies, listed in each PKGBUILD. Both recipes need the same ones.
  makepkg checks them before building and refuses to start when one is missing,
  so on a clean host install them first:
  ```bash
  sudo pacman -S --needed webkit2gtk-4.1 gtk3 libsoup3 libayatana-appindicator dbus
  ```
  Alternatively, build with `makepkg -sf --noconfirm`: `-s` makes makepkg install
  missing dependencies with pacman, using `sudo`.
- For `slashit-git` only: `git`, `rust`, `rust-wasm`, `trunk` and `cargo-tauri`,
  which makepkg also checks, plus network access during the build.

### Build locally with makepkg

Run every command as a normal user, adding `sudo` only where a command shows it.
Do not run `makepkg` as root or with `-i`.

Start at the root of a clone of this repository. These commands keep downloads and
build output in your user cache:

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

`pkg` now holds the path of the built package. Run the next commands in the same
shell. You can delete the build directory once you no longer need the package.

For `slashit-git`, use `cd packaging/arch/slashit-git` instead. makepkg rewrites
`pkgver` in that PKGBUILD from `git describe` (for example
`X.Y.Z.r12.gabcdef0`). The build downloads Trunk's pinned Tailwind CLI and
`wasm-bindgen`. Run `makepkg -od` first if you only want to see the version.

### Install and remove

```bash
sudo pacman -U "$pkg"
```

`pacman -U` installs from the sync repositories any runtime dependency that is
still missing at install time, for example on a machine other than the one that
built the package.

To remove it, use the name of the package you installed:

```bash
sudo pacman -R slashit-bin
```

pacman removes only the files the package owns. Your SlashIt data directories
stay in place.

### Upgrade

Update your clone, build again, and install the new package with `pacman -U`.
[Back up your data](../../docs/installation.md#back-up) first.

The in-app updater is designed not to replace pacman-owned files. It refuses
before changing anything:

- `slashit-bin` is recognized as a `.deb` install, and the message names `pacman`.
- `slashit-git` is recognized as an unpackaged binary.

This refusal has not been run on an installed package.

### What was verified

The 0.0.5 `slashit-bin` package was built from the official payload and installed
with `pacman -U` on one Arch Linux host, replacing 0.0.4. The person running it
confirmed desktop startup, navigation and restoration of the last location. This
was an upgrade, not a clean installation. It did not test the in-app updater.

## Maintaining the recipes

### Package names and distribution

- The package names are `slashit-bin` and `slashit-git`. The name `slashit` is
  reserved for a future release source package.
- There is no release source package. Creating one is a separate decision. Its
  precondition, a tagged release with the updater guard from PR #335 (commit
  `8d6979b`), has been met since `v0.0.4`.
- Recipes live under `packaging/arch/`, without Git submodules. Publishing to the
  AUR is not part of this repository's workflow.
- Maintainer: `Rui Andrada <shingonoide at gmail dot com>`.

### Recipe changes

- After any PKGBUILD change, run `makepkg --printsrcinfo > .SRCINFO` in that
  package directory. The AUR format reads `.SRCINFO`, not the PKGBUILD.
- `slashit-bin` sets `!strip` so installed files stay byte-identical to the
  release. `namcap` therefore reports unstripped binaries. It also warns about
  dependencies (implicitly satisfied ones, an unused `ld-linux`, and
  `libayatana-appindicator` as possibly unneeded); review any new warning.
- Both recipes set `!debug`. The release binaries have no debug information, so a
  debug package would be empty.
- `slashit-git` runs `cargo tauri build --no-bundle -- --locked`, with
  `beforeBuildCommand` overridden to `trunk build --release`, then
  `cargo build --release --locked -p slashit` for the CLI. The result has no
  bundle marker, which is why the updater treats it as unpackaged.

### Release-day sequence (slashit-bin)

The recipe pins the SHA-256 of the released `.deb`, so it can be finalized only
from that file. The recipe change is never part of the tagged commit. Nothing here
uses sudo, installs a package, pushes to the AUR, or creates a tag or release.

This sequence is part of the standard release lifecycle and extends
[`docs/releasing.md`](../../docs/releasing.md). You need `gh`, authenticated with
read access to releases, `jq` and `namcap`. Run it from the repository root, in
one shell. Replace `X.Y.Z` with the release version.

1. Tag and build as in `docs/releasing.md`. The release workflow leaves a draft.
2. **Prepare from the draft.** Fetch and verify the draft `.deb` into an empty
   directory, then preview and apply the change:
   ```bash
   release_dir="$HOME/.cache/slashit-arch-build/release-X.Y.Z"
   scripts/arch-release-deb.sh fetch X.Y.Z "$release_dir/draft" --draft
   scripts/sync-arch-package.sh --dry-run X.Y.Z --deb "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --apply   X.Y.Z --deb "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
   (cd packaging/arch/slashit-bin && makepkg --printsrcinfo | diff - .SRCINFO)
   ```
   Run the [checks at every sync](#checks-at-every-sync).

   makepkg cannot download a draft asset, so place the draft file where it looks
   for sources:
   ```bash
   mkdir -p "$HOME/.cache/slashit-arch-build/srcdest"
   cp "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb" "$HOME/.cache/slashit-arch-build/srcdest/"
   ```
   [Build the package](#build-locally-with-makepkg), inspect it, and return to the
   repository root:
   ```bash
   namcap PKGBUILD
   namcap "$pkg"
   bsdtar -tvf "$pkg"
   cd ../../..
   ```
   Keep the recipe change local and unpushed. A public recipe must not point at an
   unpublished asset.
3. Publish the release, after macOS validation. This is the maintainer's decision.
4. **Synchronize the public recipe.** Fetch the published asset into a new empty
   directory and require identical bytes to the draft:
   ```bash
   scripts/arch-release-deb.sh fetch X.Y.Z "$release_dir/public"
   cmp "$release_dir/draft/SlashIt_X.Y.Z_amd64.deb" "$release_dir/public/SlashIt_X.Y.Z_amd64.deb"
   scripts/sync-arch-package.sh --check
   ```
   If the files differ, apply again from the published one and repeat the checks.
   Then open the recipe pull request against `main`.
5. The scheduled "Arch recipe release check" workflow
   (`.github/workflows/arch-recipe-release.yml`) runs
   `scripts/arch-release-deb.sh completed`. It fails only while a published
   release is newer than the recipe's `pkgver`, and does not run on pushes or pull
   requests.

### Verification and safeguards

`arch-release-deb.sh fetch` refuses:

- zero or several matching releases or assets;
- a draft state other than the one requested;
- a size or GitHub digest that differs from the downloaded bytes;
- a control `Version` other than the one requested, or an architecture other than
  `amd64`;
- a payload missing a required program, the desktop entry or the license;
- a `slashit-ui` without the Arch updater refusal text.

`sync-arch-package.sh --deb` repeats the version and architecture check, and there
is no default checksum. `scripts/test-sync-arch-package.sh` exercises these guards
against a fake `gh`.

#### Checks at every sync

`sync-arch-package.sh` updates the version and checksum only. Check the rest by
hand against the new `.deb`. Set `deb` to the draft file while preparing from the
draft (step 2), or to the published file after fetching it (step 4):

```bash
deb="$release_dir/draft/SlashIt_X.Y.Z_amd64.deb"
```

- **Dependencies.** Re-read the `Depends:` line of the new `.deb` (`fetch` prints
  it) and decide each entry of `depends` on that evidence. Do not copy the
  previous list without checking it.
- **Payload layout.** `package()` installs files from fixed paths. If a future
  `.deb` moves one of them, the build fails. This is intentional: update
  `package()` to match the new layout.
- **Updater guard.** This README must not promise `pacman` advice unless the
  release tag contains commit `8d6979b` and the published `slashit-ui` contains
  the refusal text:
  ```bash
  git merge-base --is-ancestor 8d6979b 'vX.Y.Z^{commit}'
  bsdtar -xOf "$deb" 'data.tar.*' |
    bsdtar -xOf - --include '*usr/bin/slashit-ui' |
    grep -a -c 'pacman on Arch Linux'
  ```
  The first command must exit with status 0 and the second must print a count of
  at least 1. The guard is in the desktop app only, not in `slashitd`.
- **Debian bundle marker.** The updater uses it to classify the install, and
  checks it before the `APPIMAGE` variable. Verify it on the target binary before
  this README claims that behavior:
  ```bash
  bsdtar -xOf "$deb" 'data.tar.*' |
    bsdtar -xOf - --include '*usr/bin/slashit-ui' |
    grep -a -c '__TAURI_BUNDLE_TYPE_VAR_DEB'
  ```

The updater code is in `src-tauri/src/commands/updater.rs` (`install_kind` and
`unsupported_reason`). On 2026-12-19, the published 0.0.4 binary passed the guard
check and the `v0.0.3` tag did not contain the guard.

### Current limitations

- No package has been built in a clean chroot.
- `slashit-git` has not been installed with pacman. A past validation build
  compiled its programs, but the `trunk build --release` override and `!debug`
  were added later and have not been rebuilt.
- `main` pins trunk 0.22.0 (`.github/actions/install-trunk/action.yml`). The Arch
  `trunk` package may differ, and a large gap may change build behavior. That past
  build used 0.21.14.
- `slashit-git` uses the system `rust` toolchain, not the one the repository pins.
- The icon directory `256x256@2` is non-standard. Whether icon lookup uses it has
  not been checked.
