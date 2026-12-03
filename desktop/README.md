# Arbor Desktop

Tauri v2 shell for Arbor (package **0.6.2**). Drives the `arbor-worker` CLI (see `../python`).

## 0.6 UI

The React entry is `index.html` → `src/main.tsx`. The previous vanilla UI remains at **`/legacy.html`** in dev for side-by-side comparison (it is not part of the production bundle).

Quality checks from `desktop/`:

```bash
npm test          # node regression tests + vitest unit tests
npm run lint
npm run build
```

The UI is the Version 3 shell plus the Version 4 tutor. First delivery was **v0.2.1**. Package **0.2.2** adds the study loop. Package **0.2.3** is the Mac-batch fix release. Version 3 completed at **0.3.0** after the 2026-10-17 Linux live run. Package **0.3.1** adds the worker `chat` command without a Chat tab. Package **0.3.2** adds the Chat tab. Package **0.3.3** adds review scheduling and weak topics. Package **0.3.4** adds study plans, recommendations, and make-card-from-selection. Package **0.3.5** adds Ollama, LM Studio, OpenAI API, and Anthropic API with OS keyring storage for API keys. Version 4 closed after the 2026-10-18 Linux live run (prior package in CHANGELOG). Package **0.4.1** adds Settings → Sync (git remote sync). Package **0.4.2** adds shared libraries and team workspaces. Package **0.4.3** added Settings → Skills (skill packages and the in-repo marketplace). Package **0.4.4** adds library roles and a shared provider profile. Package **0.4.5** adds Settings → Workers (SSH remote workers; local commit). Package **0.5.0** closes Version 5 after the collaboration live run. Mac proof does not block the tag. That 0.5 UI had a sidebar library, a course workspace with Notes / Flashcards / Quiz / Graph / Chat tabs, an in-app digest preview, and a collapsed bottom inspector for Update and job logs. Package **0.6.0** is Version 6, the new UI: Today as the home screen, a top bar with search and a library status pill, a class sidebar, and a class workspace with a lecture column and Overview / Read / Map / Practice / Ask tabs, plus rebuilt Jobs, Search and Settings.

Design spec: [`docs/superpowers/specs/2026-08-22-v3-desktop-shell-design.md`](../docs/superpowers/specs/2026-08-22-v3-desktop-shell-design.md). Reference mockup: [`docs/mockups/v3-shell.html`](../docs/mockups/v3-shell.html).

## Prerequisites

- Rust + cargo, Node 20+, npm
- `uv` on PATH and the worker installed: `cd ../python && uv sync`
- One provider: Codex CLI, Claude Code, Grok CLI, [Ollama](http://127.0.0.1:11434), [LM Studio](http://127.0.0.1:1234/v1), OpenAI API, or Anthropic API. CLI tools must be installed and signed in. API keys are entered in Settings and stored in the OS keyring (not in `settings.json`)
- Linux only: webkit2gtk + libsoup dev packages
- Optional (PPTX image fallback): LibreOffice (`soffice`)

## Run in dev

```bash
cd desktop && npm install && npm run tauri dev
```

Dev builds walk up from `desktop/src-tauri` to the repo root (the folder that contains `python/`). `ARBOR_REPO_DIR` still overrides that if you need to point at a different checkout.

`ARBOR_WORKER_CMD` (space-separated) fully overrides how the worker is launched when no
sidecar binary sits next to the app executable. `ARBOR_PYTHON_DIR` overrides just the uv
project dir. A packaged Mac build launches `arbor-worker` from the Tauri sidecar instead of `uv`.

The DMG is produced by `.github/workflows/macos-dmg.yml` (artifact on `main`) and
`.github/workflows/release-macos.yml` (GitHub Release on a `v*` tag).
`scripts/bundle-worker.sh` builds the sidecar. `src-tauri/tauri.bundle.json` is a merge
config used only for that build so `tauri dev` still uses `uv`.

### In-app updates

Release builds check
`https://github.com/MrF1ow/Arbor/releases/latest/download/latest.json` 15 seconds after
launch and then hourly (`src-tauri/src/app_update.rs`, `src/stores/app-update-store.ts`).
An update shows as a top-bar button and under **Settings › General › About Arbor**; the user
downloads it, and **Restart to update** swaps the app and relaunches. Restart is refused while
jobs run, wait or a library syncs. Dev builds and non-macOS builds don't update.

`release-macos.yml` builds with `src-tauri/tauri.updater.json` on top of the bundle config,
which adds the signed `Arbor_<version>_aarch64.app.tar.gz`, then uploads `latest.json`
(`scripts/write-update-feed.py`) after the release's other assets. The bundle is signed with
the updater key whose public half is `plugins.updater.pubkey` in `tauri.conf.json`; the
private key and its password are the repo secrets `TAURI_SIGNING_PRIVATE_KEY` and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. Losing the private key means installed apps can't
take another update without a manual reinstall, so keep a backup. `/releases/latest` skips
prereleases, so only a full release reaches installed apps.

## Linux graphics (Wayland / NVIDIA)

If the app prints `Gdk-Message: Error 71 (Protocol error) dispatching to Wayland
display` and exits, Arbor applies NVIDIA-specific workarounds automatically at
startup (see `src-tauri/src/linux_graphics.rs`).

If it still fails, try one of these **before** `npm run tauri dev`:

```bash
# Broader WebKit fix (slower rendering, works on many Wayland setups)
export WEBKIT_DISABLE_DMABUF_RENDERER=1

# Or force X11 via XWayland (Hyprland / Omarchy)
export GDK_BACKEND=x11
```

See [Tauri Linux graphics debugging](https://v2.tauri.app/develop/debug/linux-graphics/).

## Manual test checklist (real Codex)

1. **Welcome:** launch with no saved folder → welcome screen; Choose Knowledge folder works.
2. **Auth blocks work:** with Codex logged out, sidebar badge is red and **Update knowledge** stays disabled.
3. **Auth passes:** `codex login`, refocus the window → badge turns green, button enables.
4. **Library:** course folders appear in the sidebar; selecting one opens Notes with digest index.
5. **Preview:** click a digest → markdown renders in the reading pane; page-marker chip shows when present.
6. **Review panel:** put a PDF at `Biology/mega.pdf`, click **Update knowledge** in the inspector → review table appears.
7. **Full ingest:** Confirm with ranges empty → digest, `course.md`, `arbor-course.json`, and `digest:` commit.
8. **Idempotency:** Update again with no changes → "Nothing to process" in the inspector log.
9. **Search:** ⌕ in the course header → hit opens Notes on the matching digest.
10. **Folder watch:** drop a new PDF, wait ~3 seconds → review panel in the inspector.
11. **Jobs place:** sidebar **Jobs** lists recent runs with expandable log.
12. **Settings place:** toggles write `.arbor/settings.json`; reindex succeeds.
13. **Modes:** empty Generate when no deck. Flip then Again / Wrong / Mastered when a deck exists. Quiz Submit. Graph tab.
14. **Cancel:** Cancel during a run stops after the current range; log shows "Cancelled".
