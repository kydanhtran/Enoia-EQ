#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")" && pwd)"
# usage: build_app.sh [output_dir]   (default: target/bundle.noindex)
OUT_DIR="${1:-$ROOT_DIR/target/bundle.noindex}"
APP_DIR="$OUT_DIR/Enoia EQ.app"
CONTENTS="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RES_DIR="$CONTENTS/Resources"

echo "1/4 Building Rust release binary..."
# Keep this computer's folder names out of the binary. The unit separator allows spaces in paths.
SEP="$(printf '\037')"
REMAP="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo${SEP}--remap-path-prefix=$ROOT_DIR=/enoia-eq"
export CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$SEP}$REMAP"
(cd "$ROOT_DIR" && cargo build --release)

VERSION="$(awk -F'"' '/^version/{print $2; exit}' "$ROOT_DIR/Cargo.toml")"

mkdir -p "$OUT_DIR"
rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RES_DIR/Licenses"
cp "${CARGO_TARGET_DIR:-$ROOT_DIR/target}/release/enoia-eq" "$MACOS_DIR/enoia-eq"

echo "2/4 Building AppIcon.icns and licences..."
iconutil -c icns "$ROOT_DIR/assets/icon/AppIcon.iconset" -o "$RES_DIR/AppIcon.icns"
cp "$ROOT_DIR"/assets/fonts/OFL*.txt "$RES_DIR/Licenses/"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/THIRD-PARTY.txt" "$ROOT_DIR"/LICENSES/*.txt "$RES_DIR/Licenses/"

echo "3/4 Writing Info.plist..."
cat > "$CONTENTS/Info.plist" << 'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Enoia EQ</string>
  <key>CFBundleExecutable</key>
  <string>enoia-eq</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>local.enoia.eq</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Enoia EQ</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>1.0.0</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.2</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAudioCaptureUsageDescription</key>
  <string>Enoia EQ needs to record system audio so it can apply the equalizer to your speakers and headphones in real time.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>Enoia EQ needs access to audio input if you choose an input as the source, so it can process the sound in real time.</string>
</dict>
</plist>
PLIST

plutil -replace CFBundleShortVersionString -string "$VERSION" "$CONTENTS/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$CONTENTS/Info.plist"

echo "4/4 Ad-hoc signing Enoia EQ.app..."
codesign --force --deep --sign - "$APP_DIR"
echo "Done: $APP_DIR"
