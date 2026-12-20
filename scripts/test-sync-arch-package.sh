#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Tests scripts/sync-arch-package.sh against a copy of the real recipe.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/packaging/arch"
cp -r "$here/packaging/arch/slashit-bin" "$tmp/packaging/arch/"
s="$here/scripts/sync-arch-package.sh"
sha="$(printf 'x%.0s' 1 | sha256sum | cut -d' ' -f1)"
fail() { echo "FAIL: $*" >&2; exit 1; }

"$s" --check "$tmp" >/dev/null || fail "pristine recipe should agree"
"$s" --apply 0.0.5 "$sha" "$tmp" >/dev/null || fail "apply"
grep -q "^pkgver=0.0.5$" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "pkgver"
grep -q "v0.0.5, experimental" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "comment"
grep -q "sha256sums = $sha" "$tmp/packaging/arch/slashit-bin/.SRCINFO" || fail "srcinfo sha"
grep -q "download/v0.0.5/SlashIt_0.0.5_amd64.deb" "$tmp/packaging/arch/slashit-bin/.SRCINFO" || fail "srcinfo source"
"$s" --check "$tmp" >/dev/null || fail "check after apply"

printf 'data' > "$tmp/a.deb"
"$s" --apply 0.0.6 --deb "$tmp/a.deb" "$tmp" >/dev/null || fail "apply --deb"
grep -q "$(sha256sum "$tmp/a.deb" | cut -d' ' -f1)" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "deb sha"

"$s" --apply 1.2 "$sha" "$tmp" 2>/dev/null && fail "bad version accepted"
"$s" --apply 0.0.7 abc "$tmp" 2>/dev/null && fail "bad sha accepted"
sed -i 's/^pkgrel=.*/pkgrel=2/' "$tmp/packaging/arch/slashit-bin/PKGBUILD"
"$s" --check "$tmp" 2>/dev/null && fail "drift not detected"
echo "ok"
