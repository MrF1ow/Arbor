#!/bin/bash
# The test step of the CI `rune` job: `cargo test --workspace` in rune/, then a list of the GPU scenes
# that skipped because the runner has no Metal adapter. A scene skips under RUNE_ALLOW_NO_GPU=1 with
# Rune's one line, `skipped: <error> (RUNE_ALLOW_NO_GPU=1)`. A passing test's output is hidden unless
# --nocapture asks for it, so the line shows only then. Tests run one at a time (--test-threads=1):
# Rust writes a stderr line in several pieces, so two tests running together could split a skip line
# in two. One at a time, libtest prints `test <name> ... ` first and the test's own output follows it,
# so each skip is listed with the test program and the test's name. Cargo's colours are off for the
# same reason: colour codes would sit in front of the "Running" line the list reads. The list goes to
# the log, and to $GITHUB_STEP_SUMMARY when that is set. --no-fail-fast runs every test program even
# when one fails, so one run shows every failure; cargo then still exits with an error. The exit code
# is cargo's own: a failed, timed-out (124) or killed (128+signal) cargo is never turned green by the
# pipe below. Bash 3.2 is enough.
set -u
unset CDPATH

here=$(cd -- "$(dirname -- "$0")" && pwd) || { echo "ci-test.sh: cannot find the folder this script is in" >&2; exit 1; }
cd -- "$(dirname -- "$here")" || { echo "ci-test.sh: cannot enter rune/" >&2; exit 1; }

log=$(mktemp "${TMPDIR:-/tmp}/rune-ci-test.XXXXXX") || { echo "ci-test.sh: cannot make a log file" >&2; exit 1; }
trap 'rm -f -- "$log"' EXIT
trap 'exit 1' HUP INT TERM

CARGO_TERM_COLOR=never cargo test --workspace --no-fail-fast -- --nocapture --test-threads=1 2>&1 | tee "$log"
code=${PIPESTATUS[0]}

# each skip line, with the test program cargo was running and the test that printed it
skips=$(awk '
  /^ +(Running|Doc-tests) / { bin = $0; sub(/^ +(Running|Doc-tests) /, "", bin); name = "?" }
  {
    line = $0
    if (line ~ /^test /) {
      i = index(line, " ... ")
      if (i > 0) { name = substr(line, 6, i - 6); line = substr(line, i + 5) }
    }
    i = index(line, "skipped: ")
    if (i > 0 && line ~ /\(RUNE_ALLOW_NO_GPU=1\)$/) print bin ": " name ": " substr(line, i)
  }
' "$log" | sort | uniq -c | sed 's/^ *\([0-9][0-9]*\) /  \1 x /')

if [ -n "$skips" ]; then
  report=$(printf 'GPU scenes skipped (RUNE_ALLOW_NO_GPU=1):\n%s' "$skips")
else
  report="No GPU scene was skipped."
fi
printf '\n%s\n' "$report"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  printf '```\n%s\n```\n' "$report" >> "$GITHUB_STEP_SUMMARY"
fi

exit "$code"
