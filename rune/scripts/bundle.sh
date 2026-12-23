#!/bin/bash
# Builds rune/target/bundle/Arbor.app: an ad-hoc signed, arm64 app bundle of arbor-rune (id
# com.arbor.rune) made by the pinned Rune's own `rune bundle`. It never installs the app; it runs from
# where it is built. The pin and the version come from rune/Cargo.toml, so neither is written twice.
#
# Any current folder works, and so does a checkout path with spaces, but not a symlink to the script.
# Every failure names its step and exits 1. macOS only (it needs /usr/bin/lockf and codesign), and
# bash 3.2 is enough.
set -u
unset CDPATH   # an exported one would make the `cd` below print a path and look in another checkout

bundle_id="com.arbor.rune"
app_name="Arbor"
mic_text="Arbor uses the microphone when you dictate a chat message."
speech_text="Arbor uses speech recognition to turn dictation into text."
target_triple="aarch64-apple-darwin"

fail() {
  echo "bundle.sh: $1" >&2
  exit 1
}

here=$(cd -- "$(dirname -- "$0")" && pwd) || fail "cannot find the folder this script is in"
root=$(dirname -- "$here")
out="$root/target/bundle"

# The script works out its checkout from where it sits, so a symlink to it would point it at the
# symlink's folder: stop before anything is written there.
{ [ -f "$root/Cargo.toml" ] && [ -d "$root/app" ]; } \
  || fail "this is not a rune/ checkout ($root has no Cargo.toml and app/); run $0 from its own place, not through a symlink"

# One run at a time. The lock is on a file under target/bundle, held on descriptor 8 by this script
# itself: every program it starts inherits the descriptor, so the lock lasts until the last of them
# ends, even if this script is killed first. (Not 9: a `cargo` wrapper that serialises builds, as some setups put on PATH, opens that one.)
mkdir -p -- "$out" || fail "cannot create $out"
exec 8>>"$out/.lock" || fail "cannot open the lock file $out/.lock"
/usr/bin/lockf -s -t 0 8
code=$?
if [ "$code" -eq 75 ]; then
  echo "bundle.sh is already running." >&2
  exit 1
elif [ "$code" -ne 0 ]; then
  fail "cannot lock $out/.lock (lockf exit $code)"
fi

cd -- "$root" || fail "cannot enter $root"

# `rune bundle` runs the `cargo` it finds on PATH unless CARGO says otherwise. An inherited CARGO
# (a cargo that started this script sets it to the real binary) would skip any wrapper around `cargo`
# on PATH (one that serialises builds, say), so the `cargo` this script calls and the one `rune bundle`
# calls are the same.
unset CARGO

command -v cargo >/dev/null 2>&1 || fail "cargo is not on PATH; install Rust first (https://rustup.rs)"

version=$(awk '/^\[/ { in_package = ($0 == "[workspace.package]") }
  in_package && /^version[ \t]*=/ { sub(/^[^"]*"/, ""); sub(/".*$/, ""); print; exit }' Cargo.toml 2>/dev/null)
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
  || fail "cannot read the workspace version from $root/Cargo.toml"

pin_line=$(awk '/^\[/ { in_deps = ($0 == "[workspace.dependencies]") }
  in_deps && /^rune[ \t]*=/ { print; exit }' Cargo.toml 2>/dev/null)
rune_git=$(printf '%s\n' "$pin_line" | sed -n 's/.*git = "\([^"]*\)".*/\1/p')
rune_rev=$(printf '%s\n' "$pin_line" | sed -n 's/.*rev = "\([^"]*\)".*/\1/p')
case "$rune_git" in
  https://*) ;;
  *) fail "cannot read the Rune git URL from $root/Cargo.toml" ;;
esac
printf '%s\n' "$rune_rev" | grep -Eq '^[0-9a-f]{7,40}$' \
  || fail "cannot read the Rune rev from $root/Cargo.toml"

icon="$root/app/assets/icon.icns"
[ -f "$icon" ] || fail "the icon is missing: $icon"

app="$out/$app_name.app"
old="$out/$app_name.app.old"
staging="$out/.tmp"

# A run killed between its two moves leaves the last good app as Arbor.app.old and no Arbor.app:
# put it back before anything else, so the app is whole again whatever this run then does.
if [ ! -d "$app" ] && [ -d "$old" ]; then
  mv -- "$old" "$app" || fail "cannot restore the last good app from $old"
fi
rm -rf -- "$old" "$staging"

# Whatever ends this run, the last good app is in its place (a TERM, HUP or INT between the two moves
# puts it back; only a KILL can't, and the next run does it above).
finish() {
  if [ ! -d "$app" ] && [ -d "$old" ]; then
    mv -- "$old" "$app"
  fi
  rm -rf -- "$staging"
}
trap finish EXIT
trap 'exit 1' HUP INT TERM

# The pinned rune-cli, installed once per rev. The stamp is written after the install finished, so
# an interrupted install runs again.
tools="$root/target/tools"
stamp="$tools/.rune-cli-rev"
want="$rune_git $rune_rev"
if [ ! -x "$tools/bin/rune" ] || [ "$(cat "$stamp" 2>/dev/null)" != "$want" ]; then
  echo "bundle.sh: installing rune-cli at $rune_rev"
  cargo install --git "$rune_git" --rev "$rune_rev" rune-cli --root "$tools" \
    || fail "cargo install of rune-cli failed (its error is above)"
  [ -x "$tools/bin/rune" ] || fail "cargo install finished but $tools/bin/rune is missing"
  printf '%s\n' "$want" > "$stamp" || fail "cannot write $stamp"
else
  echo "bundle.sh: rune-cli at $rune_rev is already installed"
fi

# Built into a temp folder: without -o, `rune bundle` deletes the old app before it starts. Its own
# --target-dir decides where it builds and where it packs from, so CARGO_TARGET_DIR or a cargo config's
# build.target-dir can't send the build one place and the packing another.
mkdir -p -- "$staging" || fail "cannot create $staging"
echo "bundle.sh: building $app_name.app $version (release, $target_triple)"
"$tools/bin/rune" bundle -p arbor-rune --bin arbor-rune \
  --id "$bundle_id" --name "$app_name" --version "$version" \
  --target "$target_triple" --icon "$icon" --sign-identity - -F tooling --target-dir "$root/target" \
  --mic="$mic_text" --usage "NSSpeechRecognitionUsageDescription=$speech_text" \
  -o "$staging" \
  || fail "rune bundle failed (its error is above); the last good $app_name.app is untouched"

built="$staging/$app_name.app"
[ -x "$built/Contents/MacOS/arbor-rune" ] \
  || fail "rune bundle finished but $built/Contents/MacOS/arbor-rune is missing; the last good $app_name.app is untouched"

# The signing step is inside `rune bundle`; check its result before the app goes anywhere.
codesign --verify --deep --strict "$built" \
  || fail "the signature of the new $app_name.app does not verify (codesign's error is above); the last good $app_name.app is untouched"

# Swap in two moves: the old app steps aside, the new one steps in, the old one goes. A run killed
# between the moves leaves Arbor.app.old (the last good app) and .tmp/Arbor.app (the new one) and no
# Arbor.app; the next run puts Arbor.app.old back before it does anything. `mv` would put the new app
# inside an Arbor.app that turned up meanwhile, so that case stops here.
if [ -d "$app" ]; then
  mv -- "$app" "$old" || fail "cannot move the old $app_name.app aside"
fi
[ ! -e "$app" ] || fail "$app_name.app turned up while the new one was going in; leaving it alone, run again"
mv -- "$built" "$app" || fail "cannot move the new $app_name.app into place"
rm -rf -- "$old"

echo "bundle.sh: built $app"
