# Arbor on Rune

The Rust-only Arbor app, built on the [Rune](https://github.com/anomalyco/rune) GPU UI framework. It is its own Cargo workspace and does not touch `desktop/` or `python/`.

| Path | Crate | What |
|---|---|---|
| `core/` | `arbor-core` | the backend (an empty crate for now) |
| `app/` | `arbor-rune` | the window and the binary |
| `tools/golden/` | `arbor-golden` | the golden-diff tool (a stub for now) |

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

- Every Rune crate comes from `https://github.com/anomalyco/rune` at one rev, `dd6fc49d`. Moving it is a PR of its own.
- A direct dependency has to be on `app/tests/approved-crates.txt` (`<name> <major>`) or come from that rev. `cargo test -p arbor-rune --test pins` refuses a second rev, an unlisted crate, a `[patch]` or `[replace]` section and any other git URL.
- Toolchain: Rust 1.99.1 (`rust-toolchain.toml`).
