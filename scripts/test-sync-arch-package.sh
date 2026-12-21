#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Tests scripts/sync-arch-package.sh against a copy of the real recipe.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/packaging/arch"
cp -R "$here/packaging/arch/slashit-bin" "$tmp/packaging/arch/"
s="$here/scripts/sync-arch-package.sh"
sha="$(printf 'x%.0s' 1 | sha256sum | cut -d' ' -f1)"
fail() { echo "FAIL: $*" >&2; exit 1; }
# mkdeb <out> <version> <arch>: minimal .deb with control data and the payload.
mkdeb() {
  local w; w="$(mktemp -d -p "$tmp")"
  mkdir -p "$w/c" "$w/d/usr/bin" "$w/d/usr/share/applications" "$w/d/usr/share/doc/slash-it"
  printf 'Package: slash-it\nVersion: %s\nArchitecture: %s\nDepends: libgtk-3-0\n' "$2" "$3" >"$w/c/control"
  printf 'pacman on Arch Linux' >"$w/d/usr/bin/slashit-ui"
  : >"$w/d/usr/bin/slashitd"; : >"$w/d/usr/bin/slashit"
  : >"$w/d/usr/share/applications/SlashIt.desktop"; : >"$w/d/usr/share/doc/slash-it/copyright"
  tar -czf "$w/control.tar.gz" -C "$w/c" ./control
  tar -czf "$w/data.tar.gz" -C "$w/d" .
  printf '2.0\n' >"$w/debian-binary"
  (cd "$w" && ar rc "$1" debian-binary control.tar.gz data.tar.gz)
}

"$s" --check "$tmp" >/dev/null || fail "pristine recipe should agree"
"$s" --apply 0.0.5 "$sha" "$tmp" >/dev/null || fail "apply"
grep -q "^pkgver=0.0.5$" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "pkgver"
grep -q "v0.0.5, experimental" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "comment"
grep -q "sha256sums = $sha" "$tmp/packaging/arch/slashit-bin/.SRCINFO" || fail "srcinfo sha"
grep -q "download/v0.0.5/SlashIt_0.0.5_amd64.deb" "$tmp/packaging/arch/slashit-bin/.SRCINFO" || fail "srcinfo source"
"$s" --check "$tmp" >/dev/null || fail "check after apply"

mkdeb "$tmp/a.deb" 0.0.6 amd64
mkdeb "$tmp/oldver.deb" 0.0.5 amd64
mkdeb "$tmp/arm.deb" 0.0.6 arm64
before="$(cat "$tmp/packaging/arch/slashit-bin/PKGBUILD")"
"$s" --dry-run 0.0.6 --deb "$tmp/a.deb" "$tmp" >/dev/null || fail "dry-run"
[ "$before" = "$(cat "$tmp/packaging/arch/slashit-bin/PKGBUILD")" ] || fail "dry-run wrote"
"$s" --apply 0.0.6 --deb "$tmp/oldver.deb" "$tmp" 2>/dev/null && fail "wrong-version deb accepted"
"$s" --apply 0.0.6 --deb "$tmp/arm.deb" "$tmp" 2>/dev/null && fail "wrong-arch deb accepted"
[ "$before" = "$(cat "$tmp/packaging/arch/slashit-bin/PKGBUILD")" ] || fail "refused apply wrote"
"$s" --apply 0.0.6 --deb "$tmp/a.deb" "$tmp" >/dev/null || fail "apply --deb"
grep -q "$(sha256sum "$tmp/a.deb" | cut -d' ' -f1)" "$tmp/packaging/arch/slashit-bin/PKGBUILD" || fail "deb sha"

"$s" --apply 1.2 "$sha" "$tmp" 2>/dev/null && fail "bad version accepted"
"$s" --apply 0.0.7 abc "$tmp" 2>/dev/null && fail "bad sha accepted"
sed -i 's/^pkgrel=.*/pkgrel=2/' "$tmp/packaging/arch/slashit-bin/PKGBUILD"
"$s" --check "$tmp" 2>/dev/null && fail "drift not detected"

# Release fetch and completion check, against a fake `gh`.
bin="$tmp/bin"; mkdir -p "$bin"
cat >"$bin/gh" <<'G'
#!/usr/bin/env bash
case "$*" in
  *releases/assets/*) cat "$FAKE_DIR/asset-${!###*/}" ;;
  *) cat "$FAKE_DIR/releases.json" ;;
esac
G
chmod +x "$bin/gh"
export FAKE_DIR="$tmp/fake"; mkdir -p "$FAKE_DIR"
a="$here/scripts/arch-release-deb.sh"
rel() { # <draft> <deb-asset-name> [extra assets json]
  local d; d="$(sha256sum "$tmp/a.deb" | cut -d' ' -f1)"
  cp "$tmp/a.deb" "$FAKE_DIR/asset-7"
  printf '[{"tag_name":"v0.0.6","draft":%s,"assets":[{"id":7,"name":"%s","size":%s,"digest":"sha256:%s"}%s]}]' \
    "$1" "$2" "$(stat -c %s "$tmp/a.deb")" "$d" "${3:-}" >"$FAKE_DIR/releases.json"
}
export PATH="$bin:$PATH"
rel false SlashIt_0.0.6_amd64.deb
"$a" fetch 0.0.6 "$tmp/o1" >/dev/null || fail "fetch published"
cmp "$tmp/o1/SlashIt_0.0.6_amd64.deb" "$tmp/a.deb" || fail "fetched bytes"
"$a" fetch 0.0.6 "$tmp/o2" --draft 2>/dev/null && fail "published accepted as draft"
rel true SlashIt_0.0.6_amd64.deb
"$a" fetch 0.0.6 "$tmp/o3" --draft >/dev/null || fail "fetch draft"
"$a" fetch 0.0.6 "$tmp/o4" 2>/dev/null && fail "draft accepted as published"
"$a" fetch 0.0.7 "$tmp/o5" 2>/dev/null && fail "missing release accepted"
"$a" fetch 0.0.5 "$tmp/o5" 2>/dev/null && fail "wrong tag accepted"
rel false SlashIt_0.0.6_amd64.deb ',{"id":8,"name":"SlashIt_0.0.6_amd64.deb","size":1,"digest":null}'
"$a" fetch 0.0.6 "$tmp/o6" 2>/dev/null && fail "ambiguous assets accepted"
rel false SlashIt_0.0.6_arm64.deb
"$a" fetch 0.0.6 "$tmp/o7" 2>/dev/null && fail "missing asset accepted"
rel false SlashIt_0.0.6_amd64.deb
# Replace the whole recorded digest with a fixed wrong value, then prove it changed:
# rewriting one hex digit is a no-op whenever the real digest already starts with it.
real="$(sha256sum "$tmp/a.deb" | cut -d' ' -f1)"
wrong="$(printf '0%.0s' {1..64})"; [ "$real" != "$wrong" ] || wrong="$(printf 'f%.0s' {1..64})"
sed -i -E "s/sha256:[0-9a-f]{64}/sha256:$wrong/" "$FAKE_DIR/releases.json"
grep -q "\"digest\":\"sha256:$wrong\"" "$FAKE_DIR/releases.json" || fail "digest corruption not applied"
grep -q "$real" "$FAKE_DIR/releases.json" && fail "corrupted digest still equals the original"
"$a" fetch 0.0.6 "$tmp/o8" 2>/dev/null && fail "digest mismatch accepted"
mkdeb "$tmp/a.deb" 0.0.5 amd64; rel false SlashIt_0.0.6_amd64.deb
"$a" fetch 0.0.6 "$tmp/o9" 2>/dev/null && fail "deb of another version accepted"

printf '[{"tag_name":"v0.0.9","draft":true,"assets":[]},{"tag_name":"v0.0.6","draft":false,"assets":[]}]' >"$FAKE_DIR/releases.json"
"$a" completed "$tmp" >/dev/null 2>&1 || fail "draft-only lead must not fail (recipe at 0.0.6)"
printf '[{"tag_name":"v0.0.7","draft":false,"assets":[]}]' >"$FAKE_DIR/releases.json"
"$a" completed "$tmp" >/dev/null 2>&1 && fail "published release ahead of recipe not detected"
echo "ok"
