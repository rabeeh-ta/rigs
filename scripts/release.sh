#!/bin/bash
# Cuts a release: bumps the version in Cargo.toml, commits, tags and pushes.
# GitHub Actions then builds, signs and publishes it (.github/workflows/release.yml).
# Usage: scripts/release.sh 0.2.0
set -euo pipefail
cd "$(dirname "$0")/.."

NEW="${1:-}"
if ! [[ "$NEW" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "usage: scripts/release.sh X.Y.Z" >&2
  exit 1
fi
if [ -n "$(git status --porcelain)" ]; then
  echo "Commit or stash your changes first." >&2
  exit 1
fi
if git rev-parse "v$NEW" >/dev/null 2>&1; then
  echo "Tag v$NEW already exists." >&2
  exit 1
fi

sed -i '' -E "1,/^version = \".*\"/s/^version = \".*\"/version = \"$NEW\"/" Cargo.toml
cargo update -p rigs --offline >/dev/null 2>&1 || cargo check -q >/dev/null
git add Cargo.toml Cargo.lock
git commit -q -m "Release $NEW"
git tag "v$NEW"
git push origin HEAD "v$NEW"
echo "Pushed v$NEW. Follow the build with: gh run watch"
