#!/usr/bin/env bash
# Builds dist/Enoia-EQ-<version>.dmg: app + Applications shortcut + read-me.
# The file reaches dist/ only after it was verified from a mounted copy.
# usage: scripts/make_dmg.sh        (no windows are opened)
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="$(awk -F'"' '/^version/{print $2; exit}' "$ROOT_DIR/Cargo.toml")"
[ -n "$VERSION" ] || { echo "No version in Cargo.toml" >&2; exit 1; }

WORK="$(cd "$(mktemp -d /tmp/enoia-eq-dmg.XXXXXX)" && pwd -P)"
STAGE="$WORK/stage"
MNT="$WORK/mnt"
MOUNTED=0

cleanup() {
  local status=$?
  if [ "$MOUNTED" = 1 ]; then
    if hdiutil detach "$MNT" -quiet || hdiutil detach "$MNT" -force -quiet; then
      MOUNTED=0
    fi
  fi
  if [ "$MOUNTED" = 0 ]; then
    case "$WORK" in
      */enoia-eq-dmg.*) rm -rf "$WORK" ;;
    esac
  else
    echo "Could not detach $MNT; leaving $WORK in place." >&2
  fi
  exit "$status"
}
trap cleanup EXIT

fail() { echo "FAILED: $*" >&2; exit 1; }

echo "1/5 Building the app..."
"$ROOT_DIR/build_app.sh" "$STAGE"
ln -s /Applications "$STAGE/Applications"
cp "$ROOT_DIR/scripts/dmg-readme.txt" "$STAGE/Read Me.txt"

echo "2/5 Creating the disk image..."
hdiutil create -quiet -volname "Enoia EQ" -srcfolder "$STAGE" -fs HFS+ -format UDZO "$WORK/out.dmg"

echo "3/5 Verifying and mounting a read-only copy..."
hdiutil verify -quiet "$WORK/out.dmg"
mkdir "$MNT"
hdiutil attach -nobrowse -noautoopen -readonly -quiet -mountpoint "$MNT" "$WORK/out.dmg"
MOUNTED=1

echo "4/5 Checking the mounted copy..."
diff -r "$STAGE/Enoia EQ.app" "$MNT/Enoia EQ.app" || fail "app in the image differs from the built app"
codesign --verify --deep --strict "$MNT/Enoia EQ.app" || fail "code signature is not valid"
[ "$(readlink "$MNT/Applications")" = "/Applications" ] || fail "Applications is not a link to /Applications"
PLIST_VERSION="$(plutil -extract CFBundleShortVersionString raw -o - "$MNT/Enoia EQ.app/Contents/Info.plist")"
[ "$PLIST_VERSION" = "$VERSION" ] || fail "plist version $PLIST_VERSION is not $VERSION"
[ -f "$MNT/Read Me.txt" ] || fail "read-me is missing"
# every licence file that build_app.sh copies must be in the mounted app
for f in "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD-PARTY.txt" "$ROOT_DIR"/LICENSES/*.txt "$ROOT_DIR"/assets/fonts/OFL*.txt; do
  [ -f "$f" ] || fail "licence source $f is missing"
  [ -f "$MNT/Enoia EQ.app/Contents/Resources/Licenses/$(basename "$f")" ] || fail "$(basename "$f") is not in the app in the image"
done

if grep -aqF "$HOME/" "$MNT/Enoia EQ.app/Contents/MacOS/enoia-eq"; then fail "the binary contains paths from this computer"; fi

echo "5/5 Detaching and moving to dist/..."
hdiutil detach "$MNT" -quiet
MOUNTED=0
mkdir -p "$ROOT_DIR/dist"
DEST="$ROOT_DIR/dist/Enoia-EQ-$VERSION.dmg"
mv "$WORK/out.dmg" "$DEST"

echo "Done: $DEST"
echo "Size: $(du -h "$DEST" | cut -f1)"
shasum -a 256 "$DEST"
