#!/bin/bash
# Builds Rigs in release mode and assembles dist/Rigs.app.
# Usage: scripts/bundle.sh [--install]   (--install copies it to /Applications)
#
# Signing: ad-hoc by default. Set SIGN_IDENTITY (a certificate SHA-1 or name,
# and optionally SIGN_KEYCHAIN) to sign with a real certificate; CI does this
# with the Rigs certificate so the in-app updater accepts the build.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
APP=dist/Rigs.app

cargo build --release

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/rigs "$APP/Contents/MacOS/Rigs"

if [ ! -f assets/Rigs.icns ]; then
  tmp=$(mktemp -d)
  swift scripts/make-icon.swift "$tmp/Rigs.iconset" >/dev/null
  iconutil -c icns "$tmp/Rigs.iconset" -o assets/Rigs.icns
  rm -rf "$tmp"
fi
cp assets/Rigs.icns "$APP/Contents/Resources/Rigs.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Rigs</string>
  <key>CFBundleDisplayName</key><string>Rigs</string>
  <key>CFBundleIdentifier</key><string>dev.rigs.app</string>
  <key>CFBundleExecutable</key><string>Rigs</string>
  <key>CFBundleIconFile</key><string>Rigs</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>NSHumanReadableCopyright</key><string>Rigs</string>
</dict>
</plist>
PLIST

if [ -n "${SIGN_IDENTITY:-}" ]; then
  codesign --force --deep --timestamp=none --sign "$SIGN_IDENTITY" ${SIGN_KEYCHAIN:+--keychain "$SIGN_KEYCHAIN"} "$APP"
else
  # Ad-hoc sign so macOS keeps Keychain access stable between launches.
  codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
fi

echo "Built $APP ($VERSION)"
if [ "${1:-}" = "--install" ]; then
  rm -rf /Applications/Rigs.app
  cp -R "$APP" /Applications/Rigs.app
  echo "Installed to /Applications/Rigs.app"
fi
