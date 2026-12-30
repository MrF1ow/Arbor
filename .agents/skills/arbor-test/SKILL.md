---
name: arbor-test
description: How to run, test and verify Arbor safely - start the desktop app and the Python worker, the checks CI runs, every surface a change shows up on, and what never to touch (the user's screen, real provider accounts, their settings). Use before running, testing or verifying Arbor, or a change to it.
watches:
  - desktop/package.json#scripts
  - desktop/vite.config.ts
  - desktop/src-tauri/tauri.conf.json
  - desktop/src-tauri/Cargo.toml
  - python/pyproject.toml
  - .github/workflows/test.yml
  - docs/superpowers/plans/2026-10-17-roadmap-completion/linux-live-run.md
updated: "48b81e34b224329c4cd4fa2410c9b4dcf74657c7"
---

# Run, test and verify Arbor

Four parts: `python/` (the `arbor-worker` CLI, uv), `desktop/` (React + Vite frontend, npm), `desktop/src-tauri/` (the Tauri v2 Rust shell that spawns the worker), and `rune/` (the Rust-only app being built; see "Rune app"). The rest of this file is for the first three.

## Run it
- Install: `cd desktop && npm ci` and `cd python && uv sync`. A fresh worktree has neither, so every desktop check fails until `npm ci` runs.
- Frontend only, no Tauri, mocked IPC: `cd desktop && npx vite --mode mock --port <free port> --strictPort`. Use a port other than 1420/1421 so you don't collide with another checkout.
- Full app: `cd desktop && npm run tauri dev`. It uses fixed ports 1420 and 1421 (`strictPort`), so only one checkout can run it at a time. Run it **only on a leased private display** (see Ways to hurt yourself).
- Worker: `cd python && uv run arbor-worker --help`. All commands print JSON/JSONL. Dev builds find `python/` by walking up from the crate; `ARBOR_REPO_DIR`, `ARBOR_PYTHON_DIR` and `ARBOR_WORKER_CMD` override that.
- Seed data: none in the repo. Make a scratch Knowledge root under your scratchpad or `/tmp`: `git init`, a commit, then `<Course>/<file>.pdf`.

## Test it
- Fast, changed files only: none. Run the full checks.
- Full suite (about 20 min in all, nearly all of it pytest), the same as `.github/workflows/test.yml`:
  - `cd desktop && timeout 600 npm test` (style check, node tests, vitest; ~50s)
  - `cd desktop && timeout 600 npm run lint` (eslint `--max-warnings 0`; ~10s)
  - `cd desktop && timeout 900 npm run build` (tsc + vite + bundle check; ~20s)
  - `cd python && timeout 1800 uv run pytest` (~17 min; the profile gate uses the same 1800s)
  - `mkdir -p desktop/dist && timeout 1800 cargo test --manifest-path desktop/src-tauri/Cargo.toml` (~1 min warm; first build much longer)
- Desktop tests are mostly source greps and miss type and runtime errors. Build and lint are not optional.
- Known local flake: `src/components/app/search-palette.test.tsx` ("anchors the palette below the header…") times out under load on this machine (`Unable to find role="dialog"`), and CI is green on the same commit. Rerun `npx vitest run src/components/app/search-palette.test.tsx` before blaming your change. Same for `src/routes/settings.test.tsx > settings > forces check_auth after a provider change`: it fails under load (full `npm test` while pytest runs) and passes alone.
- CI: `test.yml` (python, desktop, rust and rune jobs) on every PR and on main; `macos-dmg.yml` builds the DMG on main; `release-macos.yml` publishes a Release on a `v*` tag, plus the signed `.app.tar.gz` and `latest.json` the in-app updater reads (it needs the `TAURI_SIGNING_PRIVATE_KEY`/`_PASSWORD` secrets; `macos-dmg.yml` doesn't).

## Verify on the real thing
- UI, mocked: start mock mode (above) and load it in a headless browser; screenshot from there, never from the real outputs.
- UI, real app: Tauri on a private Xvfb display. Follow `docs/superpowers/plans/2026-10-17-roadmap-completion/linux-live-run.md`: `dbus-run-session`, `GDK_BACKEND=x11`, `WAYLAND_DISPLAY` and `HYPRLAND_INSTANCE_SIGNATURE` unset, scratch `HOME`/XDG/`GIT_CONFIG_GLOBAL`, screenshots with `magick import -display :<n>`, input with `DISPLAY=:<n> xdotool …` (the installed xdotool rejects `--display`; type paths with `--delay 150`, and into the file picker as `~/…`). Get the display number from `flow-run lease <run> display` (a flow lead puts it in your brief). A fresh worktree has no `desktop/src-tauri/target`, so the first `tauri dev` is a full Rust build of several minutes; under a scratch `HOME`, set `CARGO_HOME` to the real `~/.cargo` or cargo fetches every crate again. To read the app's hash URL (class pages carry `?root=<library>`), open Inspect Element from the webview's context menu and log `location.hash` in its console. Alt+Left is unbound in WebKitGTK and the app has no Back button: use the context menu's Back and Forward. Close the docked inspector before typing into the app: it keeps keyboard focus. The exam date is Arbor's own calendar popover (no native date input): picking a day saves at once, Clear removes the date, Escape closes without saving. There is no window manager on Xvfb, so `xdotool windowactivate` fails: click into the window instead.
- Skip the folder picker and provider setup: before launch, write `$XDG_CONFIG_HOME/com.arbor.app/settings.json` under the scratch XDG dir with `knowledge_roots` (`{"path", "kind": "personal"|"shared", "name"}` objects, not strings) and `active_root` set to the scratch Knowledge root, `provider_id` `claude` and a `model_id`. Per-user state (reading progress, chat threads) lives in `<root>/.arbor/users/<git user email dirname>/`, so to see a copied library's progress the scratch `GIT_CONFIG_GLOBAL` must carry the library owner's `user.email`. To test chat on old data, seed `<root>/.arbor/users/<git user dirname>/chat/<Course>/index.json` and its `<thread id>.jsonl` (shapes in `desktop/src-tauri/src/chat_threads.rs`).
- In-app updates (`src-tauri/src/app_update.rs`): dev and non-macOS builds report the updater disabled, so on Linux you can only see **Settings › General › About Arbor** say so; mock mode shows it with no version. The phases are covered by `src/domain/app-update.test.ts` and `src/components/settings/app-update-settings-group.test.tsx`. A real check, download and restart needs a release build on a Mac and two full (not pre-) releases, since the feed is `/releases/latest`. Never publish a release to test it without the user.
- Packaged build (Linux): `bash scripts/bundle-worker.sh` first, then `cd desktop && NO_STRIP=1 npx tauri build --bundles deb,appimage --config src-tauri/tauri.bundle.json`. Plain `npm run tauri build` bundles no worker. As of v0.6.0 the AppImage step fails in linuxdeploy on the PyInstaller onedir, and the deb puts the worker in `usr/lib/Arbor/arbor-worker/`, a path the app does not search. `dpkg-deb` is not installed here: extract with `bsdtar -xf <deb>` and `bsdtar -xf data.tar.*`.
- CLI/worker: `uv run arbor-worker update --root <scratch root> --provider fake --model m` with `ARBOR_FAKE_MD` set to a digest carrying page markers (copy `_marked_fake_md` from `python/tests/test_cli.py`); without markers the source fails at `generate`. Read the JSONL events and `git -C <root> log`. Under a scratch `HOME`, `uv run` starts with an empty uv cache and Python dir: set `UV_CACHE_DIR=~/.cache/uv UV_PYTHON_INSTALL_DIR=~/.local/share/uv/python` (the real paths) and use `uv run --no-sync`. Live variant: `env -u CLAUDECODE HOME=<scratch HOME> UV_CACHE_DIR=… UV_PYTHON_INSTALL_DIR=… uv run --no-sync arbor-worker update --root <scratch root> --provider claude --model claude-haiku-5-5`, with the scratch root a `git init` repo with an init commit, a `.gitignore` containing `_arbor_cache/`, and `<Course>/<file>.pdf`. Success shows `committed` and a `digest: <Course>` commit.
- Live provider runs: the Claude Code provider (the `claude` CLI, already signed in on the user's Claude plan). Under a scratch `HOME`, copy only `~/.claude/.credentials.json` into `<scratch HOME>/.claude/` (mode 600). Before starting the app, run the pre-check under exactly the env the app gets: the same scratch `HOME` and `PATH`, and `CLAUDECODE` unset (the worker CLI refuses the Claude provider when `CLAUDECODE=1`; the app scrubs it from every worker it spawns). Use the real CLI, `/usr/bin/claude`, and put its directory on the app's `PATH`: `claude` on the login `PATH` is the Omarchy account dispatcher, which sets `CLAUDE_CONFIG_DIR` to the real account. Send a stream-json user line with the page-image path's flags (it checks the flags, not an image):
  ```bash
  echo '{"type":"user","message":{"role":"user","content":[{"type":"text","text":"say ok"}]}}' \
    | env -u CLAUDECODE HOME=<scratch HOME> PATH=<app PATH> \
      /usr/bin/claude -p --model claude-sonnet-5-5 --input-format stream-json --output-format stream-json --verbose \
      --tools "" --no-session-persistence --setting-sources "" --strict-mcp-config
  ```
  The last line must be a `result` event with `is_error: false`. Delete the credentials copy at cleanup.

## Ways to hurt yourself
- **The user's screen is live.** They play games on it while agents work; one agent closed their fullscreen game by focusing an Arbor window. Never `hyprctl dispatch`, never send synthetic input to, focus, or `grim` the real outputs. No leased private display: stop and ask.
- **Provider accounts:** live runs use the Claude Code provider; never write the real `~/.claude` (use the scratch copy of the credentials). Codex has no subscription here, so test it with fakes only. Don't log the real `claude` CLI out; fake a signed-out state with a scratch `HOME` that has no `.credentials.json` (`claude auth status` then reports `loggedIn: false` and a run returns "Not logged in · Please run /login").
- **Real settings:** `~/.config/com.arbor.app/settings.json` and the OS keyring hold the user's data. Use a scratch `HOME`/XDG so a run can't write them, and check the file is byte-identical afterwards.
- **`~/.ssh` and system sshd:** remote-worker tests use a private sshd on localhost with a throwaway key; leave `~/.ssh` unchanged.
- **Teardown that kills your own shell:** `pkill -f`/`pgrep -f` patterns like `target/debug/desktop` match your own command line. Use `pgrep -x desktop` / `pgrep -x Xvfb` under `timeout 20`, and never kill a process group your shell is in.
- **Fixed ports 1420/1421:** another checkout's `tauri dev` may hold them.
- **Slow suites:** run everything under `timeout`, and look for orphaned `node --test` processes afterwards.
- **Marketplace pins:** a PR that moves a pin in `marketplace/index.json` must merge with a merge commit, or the pinned commit becomes unreachable.

## Rune app (`rune/`)
- Its own Cargo workspace; it never touches `desktop/` or `python/`. Checks, from `rune/`, run on the Mac with the GPU scene tests: `timeout 600 cargo fmt --check`, `timeout 1800 cargo clippy --workspace --all-targets -- -D warnings`, `timeout 2400 cargo test --workspace`. Run `uv sync --project python` first (CI does): four test programs (`python_real`, `search_real`, `job_runner_real`, `quit_real`) run the real Python worker. Tests that wait for macOS's file events or start new programs can be slow on a busy Mac; a run that hits its limit with no failed test is run again.
- CI's `rune` job (`macos-latest`) runs the same with `RUNE_ALLOW_NO_GPU=1`, and `rune/scripts/ci-test.sh` runs the tests one at a time and lists each GPU scene that skipped, by test program and test name, in the log and the job summary. The Mac run is the gate; a PR from a `rune/` phase merges only on the owner's word.
- Live runs are headless only, by the steps in `rune/LIVE-RUN.md`: scratch `HOME` and `GIT_CONFIG_GLOBAL`, a seeded `settings.json`, the built binary (`rune/scripts/bundle.sh`) run as `arbor-rune --script … --snap …`, and a teardown that kills only the PIDs the run started, then checks with `pgrep -x arbor-rune` that none is left. Never run `arbor-rune` without `--snap`, `--script` or `--tree`: it opens a window. No Xvfb, and nothing in `rune/` opens a window unless the owner asks.
- Claude Code has no login under a scratch `HOME` (it is in the Keychain), so a live run that needs the provider can't work there: use fakes. The doc's pre-check, `claude -p ok` on its own, uses the owner's normal login (its sections 3 and 4).

## Clean up
- Stop the app, Vite, Xvfb and the scratch env's `kache-engine daemon` (it outlives the app's process group) by PID, never by pattern. `setsid` forks, so `$!` is not the PID: take it from `pgrep -x`.
- Delete scratch Knowledge roots, scratch `HOME`/XDG dirs and `desktop/dist` if you made it only for `cargo test`.
