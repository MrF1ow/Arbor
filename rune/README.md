# Arbor on Rune

The Rust-only Arbor app, built on the [Rune](https://github.com/anomalyco/rune) GPU UI framework. It is its own Cargo workspace and does not touch `desktop/` or `python/`.

| Path | Crate | What |
|---|---|---|
| `core/` | `arbor-core` | the backend: settings, jobs, folder watch, Python bridge, quit (see below) |
| `app/` | `arbor-rune` | the window and the binary |
| `tools/golden/` | `arbor-golden` | the golden-diff tool (a stub for now) |

## The backend (`core/`)

`arbor-core` is everything the app needs besides drawing. Its parts: the settings store, the job hub and runner, the folder watch of the active library, the bridge to the Python worker, the search database, chat threads, reading state and usage log, the queue of grades not saved yet, dictation (macOS), the log, and the quit that ends children without losing a grade or a commit. [`Core::start`](core/src/backend/mod.rs) makes it all from a `CoreConfig` the app hands it; Core never looks for a home folder itself.

What the screens call is [`core/src/api/`](core/src/api/mod.rs): one typed function for each command, in groups (library, digests, courses, study, jobs, sync, chat, dictation, settings, search, providers). Behind them Core does what the Tauri app did in its frontend: it starts the Update and study jobs and the follow-up flashcards and quiz, takes imports and picked files, syncs and resolves conflicts, makes and joins shared libraries, queues grades and saves them later, runs chats and names the sources of a library after their lectures. When a library leaves the settings, it drops what it held for that library.

The app side (`app/src/backend/`, `app/src/cache.rs`) is a `Backend` trait with one method for each of those functions, a `CoreBackend` that calls Core and a `FakeBackend` for tests, and a query cache that drops an answer that arrives after a newer one was asked for. No screen uses them yet and nothing starts Core: the window is still empty.

It reads and writes the same `settings.json` and the same libraries as the Tauri app in `desktop/`, so the two can be used on one machine; its tests compare the files it writes with ones the Tauri app (v0.6.3) made, byte for byte. Until the Python commands are ported, it runs the worker as `uv run --project python arbor-worker`.

Its tests (`core/tests/`, plus unit tests in `core/src/`) use only scratch folders and stand-ins: each test program starts with `HOME` pointing at an empty folder of its own, the provider tools `claude`, `codex` and `grok` are stand-in scripts that are never the real ones, and keys are made-up values in an in-memory store, never the Keychain. Run `uv sync --project python` first. Sixteen test programs run the real Python worker: the twelve `*_real` ones (`python_real`, `python_remote_guard_real`, `search_real`, `job_runner_real`, `quit_real` and `api_{import,jobs,lecture_names,lectures,shared,study,sync}_real`), `lecture_names`, `repo_locks` and `role`, and one test of `isolation`. Without that sync the bridge runs it itself on the first call, with 300 seconds allowed, so the first of those tests is slow and fails with "The Python worker is needed until the port finishes: …" if `uv` is missing or the sync fails (offline, for one). Other tests don't use `uv`, or use a stand-in for it. Some tests wait for macOS's file events or start many new programs, and are slow on a busy Mac.

## Checks

```sh
cd rune
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`cargo run -p arbor-rune -- --snap target/out.png` draws the window headless to a PNG; keep snaps out of the repo. A release build takes these flags only when it is built with `-F tooling`; without it, it refuses every argument. On a host with no GPU adapter set `RUNE_ALLOW_NO_GPU=1` and the smoke test skips with Rune's skip line.

## Build and run by hand

`scripts/bundle.sh` builds `target/bundle/Arbor.app` (release, with `-F tooling`). [LIVE-RUN.md](LIVE-RUN.md) says how to run it headless under a scratch `HOME`; never run `arbor-rune` without `--snap`, `--script` or `--tree`, because it then opens a window.

## Pins

- Every Rune crate comes from `https://github.com/anomalyco/rune` at one rev, `c20a856f`. Moving it is a PR of its own.
- A direct dependency has to be on `app/tests/approved-crates.txt` (`<name> <major>`) or come from that rev. `cargo test -p arbor-rune --test pins` refuses a second rev, an unlisted crate, a `[patch]` or `[replace]` section and any other git URL.
- Toolchain: Rust 1.99.1 (`rust-toolchain.toml`).
