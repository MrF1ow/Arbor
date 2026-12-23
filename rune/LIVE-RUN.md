# Running the Rune app by hand, safely

How to run `arbor-rune` on a Mac without touching your settings, your libraries, your git identity or your Keychain. The app only ever runs under a scratch `HOME`, and the scratch folder is deleted at the end.

One command here uses your normal `HOME`: the Claude Code pre-check in section 4, which is `claude` on its own, without the app.

**Not solved yet:** Claude Code isn't signed in under the scratch `HOME` (section 3), so a live run whose app has to reach the Claude Code provider doesn't work. Test those paths with fakes (`ARBOR_FAKE_*`).

Never run `arbor-rune` (the bundled one included) without `--snap`, `--script` or `--tree`: without one it opens a window on your screen. Never `open` the app. A live run is headless.

Run every command here from the root of the repo.

Build the app first, in your normal shell, where cargo and the toolchain work:

```sh
rune/scripts/bundle.sh          # rune/target/bundle/Arbor.app
# or, for a quick debug binary: cd rune && cargo build -p arbor-rune -F tooling
```

Under a scratch `HOME` cargo can't find its toolchain, so a live run uses the built binary: `rune/target/bundle/Arbor.app/Contents/MacOS/arbor-rune`, or `rune/target/debug/arbor-rune`.

## 1. The scratch folder

```sh
SCRATCH=$(mktemp -d)                      # everything below lives in here and goes at teardown
LIVE_HOME="$SCRATCH/home"
APP_PIDS=()                               # the PIDs this run starts, for the teardown (an array: zsh doesn't split a string)
mkdir -m 700 "$LIVE_HOME" "$SCRATCH/library" "$SCRATCH/out"

# a git identity of its own: the library's per-user folder is named after the git email
export GIT_CONFIG_GLOBAL="$SCRATCH/gitconfig"
git config --file "$GIT_CONFIG_GLOBAL" user.name  "Live Run"
git config --file "$GIT_CONFIG_GLOBAL" user.email "live-run@example.invalid"

# a library: a git repo with an init commit, a .gitignore with _arbor_cache/, and <Course>/<file>.pdf
git -C "$SCRATCH/library" init -q
printf '_arbor_cache/\n' > "$SCRATCH/library/.gitignore"
mkdir "$SCRATCH/library/Course"        # put a small PDF in it
git -C "$SCRATCH/library" add -A
git -C "$SCRATCH/library" commit -q -m init
```

Seed the settings so the app starts on that library and skips the folder picker and the provider setup. The file goes where the app reads it, under the scratch `HOME`:

```sh
SETTINGS_DIR="$LIVE_HOME/Library/Application Support/com.arbor.app"
mkdir -p "$SETTINGS_DIR"
cat > "$SETTINGS_DIR/settings.json" <<EOF
{
  "knowledge_roots": [{"path": "$SCRATCH/library", "kind": "personal", "name": "Live run"}],
  "active_root": "$SCRATCH/library",
  "provider_id": "claude",
  "model_id": "claude-sonnet-5-5"
}
EOF
```

`knowledge_roots` holds objects, not strings. If you want to check afterwards that nothing reached your real settings, take `shasum -a 256` of `~/Library/Application Support/com.arbor.app/settings.json` (if it exists) before and after: it must not change.

A live run can't reach your real keys: under a scratch `HOME` macOS finds no login Keychain. A live-run script also never saves or clears a key.

## 2. The environment every command here gets

Run `arbor-rune` under a clean environment, not your session's. Variables such as `ANTHROPIC_*`, `CLAUDE_*` and `CLAUDECODE` can make Claude Code work without any sign-in, or act as part of the session you are in, and then a run proves nothing about the login.

```sh
LIVE=(false)                                     # until the next lines set it, a command under it just fails
CLAUDE=$(command -v claude)                      # must be the claude CLI itself, not a wrapper that picks an account
CLAUDE_DIR=$(dirname "${CLAUDE:?claude is not installed: stop here, the live run is not possible}")
LIVE=(env -i HOME="$LIVE_HOME" PATH="${CLAUDE_DIR:?}:/usr/bin:/bin:/usr/sbin:/sbin" USER="$(id -un)"
  TERM=xterm-256color LANG=en_US.UTF-8 GIT_CONFIG_GLOBAL="$GIT_CONFIG_GLOBAL")
```

Every command below except the pre-check starts with `"${LIVE[@]}"`: the command under the scratch environment. Its `PATH` holds the whole folder `claude` is in, other tools there included. It is an array, not a function, so a command started with `&` is the process itself and `$!` is its PID. If the `CLAUDE_DIR` line printed its message, `claude` is missing: stop.

## 3. Claude Code has no login under the scratch `HOME`

Claude Code on a Mac keeps its login in the login Keychain, and a scratch `HOME` can't see that Keychain. There is no credentials file to copy, and no secret is ever copied out of the Keychain. So Claude Code isn't signed in there:

```sh
"${LIVE[@]}" claude auth status                              # "loggedIn": false
```

That is expected. It means the app can start and draw in a live run, but anything that asks Claude Code for an answer fails with "Not logged in". Don't get around it by running the app under your normal `HOME`.

## 4. The pre-check

This shows that the `claude` CLI on this Mac is installed, signed in and answering. It uses your normal login, by the owner's choice, because that login is in the Keychain, which a scratch `HOME` can't see. It runs `claude` alone, never the app, in an empty folder and without your session's variables:

```sh
mkdir "$SCRATCH/pre-check"
(cd "$SCRATCH/pre-check" && env -i HOME="$HOME" PATH="${CLAUDE_DIR:?}:/usr/bin:/bin:/usr/sbin:/sbin" USER="$(id -un)" \
  TERM=xterm-256color LANG=en_US.UTF-8 claude -p ok --output-format json </dev/null) | grep -o '"is_error":[a-z]*'
```

It must print `"is_error":false`. It makes one short request on your Claude plan and leaves Claude Code's own record of the session in your Claude Code files (`~/.claude` and `~/.claude.json`): leave both alone, and don't open or edit them. If it prints `true` or nothing, Claude Code isn't usable on this Mac.

A pass says nothing about the scratch `HOME`: the app still can't use Claude Code there.

## 5. A headless run

```sh
cat > "$SCRATCH/script.json" <<'EOF'
[{"t": 0.1, "type": "mark", "name": "ready"}]
EOF
"${LIVE[@]}" rune/target/bundle/Arbor.app/Contents/MacOS/arbor-rune \
  --script "$SCRATCH/script.json" --at 0.2 --snap "$SCRATCH/out/ready.png" &
APP_PIDS+=("$!")
wait "$!"
```

`--script` replays timestamped input events with no window; `--snap` writes the frame at `--at` seconds to a PNG; `--tree out.json` dumps the element tree. `arbor-rune --help` lists the rest of Rune's headless flags, and any other flag exits 2 with the usage. Keep PNGs in `$SCRATCH/out`, not in the repo.

Every process a run starts goes into the `APP_PIDS` array, so the teardown knows what is yours. It is an array because zsh, the Mac's default shell, doesn't split a string variable into words.

## 6. Teardown

Stop only the processes the run started, by PID. Never `pkill -f` or `pgrep -f`, and never kill a process group your own shell may be in.

```sh
for pid in ${APP_PIDS[@]+"${APP_PIDS[@]}"}; do kill "$pid" 2>/dev/null; done
sleep 1
for pid in ${APP_PIDS[@]+"${APP_PIDS[@]}"}; do kill -0 "$pid" 2>/dev/null && echo "still running: $pid"; done
timeout 20 pgrep -x arbor-rune          # none of the PIDs this run started may be listed
```

`pgrep -x arbor-rune` lists every `arbor-rune` on the machine, yours or not. A PID in `APP_PIDS` that it still lists is a failure (kill it with `kill -9 <pid>`, then look again); one that isn't in `APP_PIDS` isn't yours to touch.

Then delete the whole scratch folder and check it is gone:

```sh
rm -rf "$SCRATCH"
test ! -e "$SCRATCH" && echo "scratch folder gone"
unset GIT_CONFIG_GLOBAL
```

## Ways to hurt yourself

- **Opening a window.** `arbor-rune` with no `--snap`, `--script` or `--tree` opens one. So does `open Arbor.app`.
- **Your real Claude Code login.** The pre-check is the only command that uses it. Never open, edit or clean up `~/.claude` or `~/.claude.json`, never run `claude auth logout`, never read or copy the Keychain item or a credentials file.
- **Your real settings and libraries.** The scratch `HOME` is the only thing that keeps a run off `~/Library/Application Support/com.arbor.app`: never run `arbor-rune` outside `"${LIVE[@]}"`.
