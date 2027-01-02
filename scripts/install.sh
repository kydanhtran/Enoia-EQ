#!/bin/bash
# Installs the latest release of Enoia EQ into /Applications, or updates it. Presets and settings are kept.
# A file fetched by curl carries no "downloaded from the internet" mark, so macOS opens the app without a warning.
# usage: curl -fsSL https://raw.githubusercontent.com/kydanhtran/Enoia-EQ/main/scripts/install.sh | bash
# ENOIA_NO_OPEN=1 leaves the app closed afterwards.
set -euo pipefail

main() {
  fail() { echo "Not installed: $*" >&2; exit 1; }
  [ "$(uname -s)" = Darwin ] || fail "this needs a Mac."
  [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] || fail "this needs a Mac with Apple silicon."
  local os; os="$(sw_vers -productVersion)"
  [ "$(printf '14.2\n%s\n' "$os" | sort -t. -k1,1n -k2,2n | head -1)" = 14.2 ] || fail "this needs macOS 14.2 or later, this Mac has $os."
  [ -w /Applications ] || fail "this account may not write to /Applications. Use an administrator account."

  WORK="$(mktemp -d /tmp/enoia-eq-install.XXXXXX)"
  APP="/Applications/Enoia EQ.app"
  NEW="/Applications/.Enoia EQ.new.app"
  trap 'hdiutil detach "$WORK/mnt" -force -quiet 2>/dev/null || true; rm -rf "$WORK" "$NEW"' EXIT

  echo "Downloading the latest Enoia EQ..."
  # the page of the latest release ends in its version; GitHub's API would refuse busy networks
  local repo=https://github.com/kydanhtran/Enoia-EQ page version
  page="$(curl -fsSL -o /dev/null -w '%{url_effective}' "$repo/releases/latest")" || fail "GitHub did not answer. Try again later."
  version="${page##*/v}"
  [[ "$version" =~ ^[0-9]+(\.[0-9]+)+$ ]] || fail "no release was found."
  curl -fL --progress-bar -o "$WORK/app.dmg" "$repo/releases/download/v$version/Enoia-EQ-$version.dmg" || fail "the download stopped. Try again."
  hdiutil verify -quiet "$WORK/app.dmg" || fail "the download is damaged. Try again."

  mkdir "$WORK/mnt"
  hdiutil attach -nobrowse -noautoopen -readonly -quiet -mountpoint "$WORK/mnt" "$WORK/app.dmg"
  rm -rf "$NEW"
  ditto "$WORK/mnt/Enoia EQ.app" "$NEW"
  codesign --verify --deep --strict "$NEW" || fail "the app is damaged."

  # quit a running copy, then swap: the old app stays until the new one is complete
  if pgrep -xq enoia-eq; then
    pkill -x enoia-eq || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do pgrep -xq enoia-eq || break; sleep 0.5; done
  fi
  if [ -e "$APP" ]; then mv "$APP" "$WORK/old.app" || fail "macOS did not let the old version go. Allow your terminal in System Settings > Privacy & Security > App Management, then try again."; fi
  mv "$NEW" "$APP" || { [ ! -e "$WORK/old.app" ] || mv "$WORK/old.app" "$APP"; fail "the app could not be put in /Applications."; }

  echo "Enoia EQ $(plutil -extract CFBundleShortVersionString raw -o - "$APP/Contents/Info.plist") is in Applications."
  [ "${ENOIA_NO_OPEN:-}" = 1 ] || open "$APP"
}

main # the last line: a download cut short runs nothing
