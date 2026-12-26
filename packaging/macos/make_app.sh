#!/bin/sh
# Builds mdrab and wraps it in a minimal .app bundle.
#
# Why a bundle: macOS ties the microphone permission prompt to an app's
# identity. A bare binary launched from a terminal would make the *terminal*
# the one asking for microphone access.
#
# Usage: packaging/macos/make_app.sh [output-directory]
#   (default: target/release, so the bundle lands at target/release/mdrab.app)
#
# The bundle is signed ad hoc, which is enough to run it. macOS may ask for
# microphone permission again after every rebuild, because an ad-hoc
# signature changes with the binary. To keep one stable identity, create a
# self-signed code-signing certificate in Keychain Access (any name) and set
# MDRAB_SIGN_IDENTITY to its name.

set -eu
cd "$(dirname "$0")/../.."

cargo build --release
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out="${1:-target/release}"
app="$out/mdrab.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/mdrab "$app/Contents/MacOS/mdrab"

# The SDKROOT business: see "Troubleshooting" in the README.
sed "s/VERSION/$version/g" > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>            <string>mdrab</string>
  <key>CFBundleDisplayName</key>     <string>mdrab</string>
  <key>CFBundleIdentifier</key>      <string>io.github.tairusen.mdrab</string>
  <key>CFBundleExecutable</key>      <string>mdrab</string>
  <key>CFBundlePackageType</key>     <string>APPL</string>
  <key>CFBundleShortVersionString</key> <string>VERSION</string>
  <key>CFBundleVersion</key>         <string>VERSION</string>
  <key>LSMinimumSystemVersion</key>  <string>12.0</string>
  <key>NSHighResolutionCapable</key> <true/>
  <key>NSMicrophoneUsageDescription</key>
  <string>mdrab sends audio from this computer's input devices to another computer.</string>
</dict>
</plist>
PLIST

if [ -n "${MDRAB_SIGN_IDENTITY:-}" ]; then
  codesign --force --sign "$MDRAB_SIGN_IDENTITY" "$app"
else
  codesign --force --sign - "$app"
fi

echo "Built $app"
