#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Obtains and verifies the release .deb that slashit-bin repackages. Read-only
# towards the repository and the system: no sudo, no install, no publication.
#
#   scripts/arch-release-deb.sh fetch <X.Y.Z> <empty-dir> [--draft]
#       Downloads SlashIt_<X.Y.Z>_amd64.deb with authenticated `gh api` from the
#       published release (default) or from the release DRAFT (--draft). Refuses
#       when the release or the asset is not exactly one match, when the draft
#       state is not the one asked for, when size or GitHub's digest differ from
#       the bytes, or when the .deb's control data names another version or
#       architecture. Prints the path, size and SHA-256 of what it verified.
#   scripts/arch-release-deb.sh completed [repo-root]
#       Release-completion check. Exits 1 only when a PUBLISHED release exists
#       whose version is higher than the recipe's pkgver. Unreleased versions
#       and drafts never fail it.
#
# SLASHIT_REPO overrides the repository (default BarraDev/slashit).
set -euo pipefail

repo="${SLASHIT_REPO:-BarraDev/slashit}"
die() { echo "arch-release-deb: $*" >&2; exit 1; }
semver() { [[ "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be X.Y.Z: $1"; }

releases() { gh api --paginate "repos/$repo/releases?per_page=100" | jq -s 'add // []'; }

mode="${1:-}"
[ -n "$mode" ] || die "usage: fetch <X.Y.Z> <empty-dir> [--draft] | completed [repo-root]"
shift

case "$mode" in
  completed)
    root="${1:-.}"
    pkgbuild="$root/packaging/arch/slashit-bin/PKGBUILD"
    [ -f "$pkgbuild" ] || die "missing $pkgbuild"
    have="$(sed -n 's/^pkgver=//p' "$pkgbuild" | head -n1 | tr -d "'\"")"
    semver "$have"
    published="$(releases | jq -r '.[] | select(.draft == false) | .tag_name' \
      | sed -n 's/^v\([0-9]*\.[0-9]*\.[0-9]*\)$/\1/p')"
    [ -n "$published" ] || { echo "no published release; nothing to check"; exit 0; }
    top="$(printf '%s\n' "$published" "$have" | sort -V | tail -n1)"
    [ "$top" = "$have" ] || die "published release $top exists but the recipe carries $have; run the release-day sync (packaging/arch/README.md)"
    echo "recipe $have is not behind any published release"
    ;;
  fetch)
    [ $# -ge 2 ] || die "fetch needs <X.Y.Z> <empty-dir> [--draft]"
    version="$1"; out="$2"; want_draft=false
    shift 2
    if [ "${1:-}" = "--draft" ]; then want_draft=true; shift; fi
    [ $# -eq 0 ] || die "unexpected argument: $1"
    semver "$version"
    mkdir -p "$out"
    [ -z "$(ls -A "$out")" ] || die "output directory must be empty: $out"

    name="SlashIt_${version}_amd64.deb"
    all="$(releases)"
    rel="$(jq -c --arg t "v$version" '[.[] | select(.tag_name == $t)]' <<<"$all")"
    [ "$(jq length <<<"$rel")" = 1 ] || die "expected exactly one release tagged v$version, found $(jq length <<<"$rel")"
    [ "$(jq -r '.[0].draft' <<<"$rel")" = "$want_draft" ] \
      || die "release v$version has draft=$(jq -r '.[0].draft' <<<"$rel"), expected draft=$want_draft"
    asset="$(jq -c --arg n "$name" '[.[0].assets[] | select(.name == $n)]' <<<"$rel")"
    [ "$(jq length <<<"$asset")" = 1 ] || die "expected exactly one asset named $name, found $(jq length <<<"$asset")"
    id="$(jq -r '.[0].id' <<<"$asset")"
    size="$(jq -r '.[0].size' <<<"$asset")"
    digest="$(jq -r '.[0].digest // empty' <<<"$asset")"

    file="$out/$name"
    gh api -H "Accept: application/octet-stream" "repos/$repo/releases/assets/$id" >"$file"
    [ "$(stat -c %s "$file")" = "$size" ] || die "downloaded size differs from the release asset size ($size)"
    sha="$(sha256sum "$file" | cut -d' ' -f1)"
    if [ -n "$digest" ]; then
      [ "sha256:$sha" = "$digest" ] || die "SHA-256 of the download differs from the release digest $digest"
    else
      echo "arch-release-deb: note: GitHub lists no digest for this asset; the hash is of the bytes downloaded" >&2
    fi

    # Identity: the .deb's own control data must match the requested target.
    control="$(bsdtar -xOf "$file" 'control.tar.*' | bsdtar -xOf - ./control)" \
      || die "cannot read control data from $name"
    cv="$(sed -n 's/^Version: //p' <<<"$control")"
    ca="$(sed -n 's/^Architecture: //p' <<<"$control")"
    [ "$cv" = "$version" ] || die "control Version is '$cv', expected $version"
    [ "$ca" = "amd64" ] || die "control Architecture is '$ca', expected amd64"

    # Payload the PKGBUILD installs, and the updater guard (PR #335) in the UI binary.
    listing="$(bsdtar -xOf "$file" 'data.tar.*' | bsdtar -tf - | sed 's|^\./||')"
    for f in usr/bin/slashit-ui usr/bin/slashitd usr/bin/slashit \
      usr/share/applications/SlashIt.desktop usr/share/doc/slash-it/copyright; do
      grep -qx "$f" <<<"$listing" || die "payload lacks $f"
    done
    guard="$(bsdtar -xOf "$file" 'data.tar.*' | bsdtar -xOf - --include "*usr/bin/slashit-ui" | grep -a -c 'pacman on Arch Linux' || true)"
    [ "$guard" -ge 1 ] || die "slashit-ui lacks the 'pacman on Arch Linux' updater refusal"

    echo "release:   v$version (draft=$want_draft)"
    echo "depends:   $(sed -n 's/^Depends: //p' <<<"$control")"
    echo "file:      $file"
    echo "size:      $size"
    echo "sha256:    $sha"
    ;;
  *) die "unknown mode: $mode" ;;
esac
