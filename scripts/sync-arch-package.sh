#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Keeps packaging/arch/slashit-bin/PKGBUILD and .SRCINFO in step with a release.
#
#   scripts/sync-arch-package.sh --check [repo-root]
#       Read-only. Exits 0 when PKGBUILD and .SRCINFO agree on pkgver, pkgrel,
#       source and sha256sums, 1 otherwise.
#   scripts/sync-arch-package.sh --apply <X.Y.Z> <sha256> [repo-root]
#       Sets pkgver, resets pkgrel to 1, updates the release comment and
#       sha256sums in the PKGBUILD, and rewrites the matching .SRCINFO lines.
#   scripts/sync-arch-package.sh --apply <X.Y.Z> --deb <file> [repo-root]
#       Same, with the digest computed from a downloaded .deb. The .deb's control
#       data must say Version X.Y.Z and Architecture amd64, or nothing changes.
#   scripts/sync-arch-package.sh --dry-run <same arguments as --apply>
#       Applies to a scratch copy, prints the diff, leaves the repository alone.
#
# The digest must come from the published release asset; there is no default and
# no placeholder. This script never downloads, builds, commits or publishes.
set -euo pipefail

die() { echo "sync-arch-package: $*" >&2; exit 1; }

field() { # <file> <key>: first "key=value" (PKGBUILD) value, quotes stripped
  sed -n "s/^$2=//p" "$1" | head -n1 | tr -d "'\""
}
srcinfo() { # <file> <key>: first "key = value" value
  sed -n "s/^[[:space:]]*$2 = //p" "$1" | head -n1
}

mode="${1:-}"
[ -n "$mode" ] || die "usage: --check [root] | --apply <X.Y.Z> <sha256|--deb file> [root]"
shift

case "$mode" in
  --check) root="${1:-.}" ;;
  --apply|--dry-run)
    [ $# -ge 2 ] || die "--apply needs a version and a sha256 or --deb <file>"
    version="$1"; shift
    if [ "$1" = "--deb" ]; then
      [ $# -ge 2 ] || die "--deb needs a file"
      [ -f "$2" ] || die "no such file: $2"
      control="$(bsdtar -xOf "$2" 'control.tar.*' | bsdtar -xOf - ./control)" \
        || die "cannot read control data from $2"
      [ "$(sed -n 's/^Version: //p' <<<"$control")" = "$version" ] \
        || die "$2 is not version $version"
      [ "$(sed -n 's/^Architecture: //p' <<<"$control")" = "amd64" ] \
        || die "$2 is not an amd64 package"
      sha="$(sha256sum "$2" | cut -d' ' -f1)"; shift 2
    else
      sha="$1"; shift
    fi
    root="${1:-.}"
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be X.Y.Z: $version"
    [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || die "sha256 must be 64 lowercase hex digits"
    ;;
  *) die "unknown mode: $mode" ;;
esac

if [ "$mode" = "--dry-run" ]; then
  orig="$root/packaging/arch/slashit-bin"
  scratch="$(mktemp -d)"; trap 'rm -rf "$scratch"' EXIT
  mkdir -p "$scratch/packaging/arch"
  cp -R "$orig" "$scratch/packaging/arch/"
  root="$scratch"; mode="--apply"
fi
dir="$root/packaging/arch/slashit-bin"
pkgbuild="$dir/PKGBUILD"
info="$dir/.SRCINFO"
[ -f "$pkgbuild" ] && [ -f "$info" ] || die "missing PKGBUILD or .SRCINFO under $dir"

if [ "$mode" = "--apply" ]; then
  sed -i -E \
    -e "s/^pkgver=.*/pkgver=$version/" \
    -e "s/^pkgrel=.*/pkgrel=1/" \
    -e "s/^(# This is a prerelease \(v)[0-9.]+/\1$version/" \
    -e "s/^sha256sums=\(.*\)/sha256sums=('$sha')/" \
    "$pkgbuild"
  sed -i -E \
    -e "s/^(\tpkgver = ).*/\1$version/" \
    -e "s/^(\tpkgrel = ).*/\11/" \
    -e "s#^(\tsource = )SlashIt_[^:]*::.*#\1SlashIt_${version}_amd64.deb::https://github.com/BarraDev/slashit/releases/download/v${version}/SlashIt_${version}_amd64.deb#" \
    -e "s/^(\tsha256sums = ).*/\1$sha/" \
    "$info"
fi

# Verify in both modes, so --apply cannot leave the two files disagreeing.
v="$(field "$pkgbuild" pkgver)"; r="$(field "$pkgbuild" pkgrel)"
s="$(sed -n "s/^sha256sums=(\(.*\))/\1/p" "$pkgbuild" | tr -d "'\"")"
want_src="SlashIt_${v}_amd64.deb::https://github.com/BarraDev/slashit/releases/download/v${v}/SlashIt_${v}_amd64.deb"
bad=0
[ "$(srcinfo "$info" pkgver)" = "$v" ] || { echo "pkgver differs" >&2; bad=1; }
[ "$(srcinfo "$info" pkgrel)" = "$r" ] || { echo "pkgrel differs" >&2; bad=1; }
[ "$(srcinfo "$info" source)" = "$want_src" ] || { echo "source differs" >&2; bad=1; }
[ "$(srcinfo "$info" sha256sums)" = "$s" ] || { echo "sha256sums differs" >&2; bad=1; }
[ "$bad" = 0 ] || die "PKGBUILD and .SRCINFO disagree"
echo "slashit-bin $v-$r: PKGBUILD and .SRCINFO agree"
[ -z "${orig:-}" ] || diff -ru "$orig" "$dir" || true
