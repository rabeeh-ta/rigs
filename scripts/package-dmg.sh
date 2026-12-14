#!/bin/bash
# Packages dist/Rigs.app (from scripts/bundle.sh) into the installer disk image
# with the drag-to-Applications window and the "Open Anyway" instructions.
# Usage: scripts/package-dmg.sh dist/Rigs-0.2.0-macos-arm64.dmg
set -euo pipefail
cd "$(dirname "$0")/.."

OUT="${1:?usage: scripts/package-dmg.sh OUTPUT.dmg}"
[ -d dist/Rigs.app ] || { echo "Build dist/Rigs.app first (scripts/bundle.sh)." >&2; exit 1; }
if ! python3 -c 'import sys; sys.exit(sys.version_info < (3, 10))'; then
  echo "Packaging needs Python 3.10 or later for dmgbuild." >&2
  exit 1
fi
tools="$(mktemp -d)"
trap 'rm -rf "$tools"' EXIT
python3 -m venv "$tools/venv"
"$tools/venv/bin/pip" install --quiet --disable-pip-version-check dmgbuild==1.6.7
rm -f "$OUT"
"$tools/venv/bin/dmgbuild" -s scripts/dmg-settings.py -D app=dist/Rigs.app "Rigs" "$OUT"
hdiutil verify "$OUT" >/dev/null
echo "Wrote $OUT"
