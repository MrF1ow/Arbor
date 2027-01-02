#!/usr/bin/env bash
# Captures PNG snapshots for every registered scene in arbor-rune.
# Usage: rune/scripts/snap-all.sh [output-dir]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/target/snaps}"
mkdir -p "$OUT"

cd "$ROOT"
cargo build --bin arbor-rune --features tooling
BIN="$ROOT/target/debug/arbor-rune"

SCENES=(
  "shell:1100x760:light"
  "shell-dark:1100x760:dark"
  "shell-narrow:640x720:light"
  "shell-narrow-dark:640x720:dark"
  "shell-log-open:1100x760:light"
  "shell-status-menu:1100x760:light"
  "search-open:1100x760:light"
  "search-open-dark:1100x760:dark"
  "start-error:1100x760:light"
  "today:1100x760:light"
  "today-dark:1100x760:dark"
  "today-library-menu:1100x760:light"
  "today-library-menu-dark:1100x760:dark"
  "first-run:1100x760:light"
  "first-run-dark:1100x760:dark"
  "settings-error:1100x760:light"
)

for entry in "${SCENES[@]}"; do
  IFS=':' read -r scene size theme <<< "$entry"
  echo "snapping $scene ($size, $theme) -> $OUT/$scene.png"
  "$BIN" --snap "$OUT/$scene.png" --scene "$scene" --size "$size" --theme "$theme"
done
