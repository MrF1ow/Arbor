//! How a `--snap` run is judged in `snap.rs`.

use std::path::Path;
use std::process::Output;

#[derive(Debug, PartialEq)]
pub enum Settled {
    Drawn,
    /// The run found no GPU adapter, and `allow` lets that skip. Judging prints nothing: only the
    /// real snap test then calls Rune's `skip_test_without_gpu_with`, which prints the skip line the
    /// CI job lists. The error is what it prints.
    NoAdapter(String),
}

/// Rune's line when a headless run found no adapter and painted on its CPU painter instead.
pub const CPU_FALLBACK: &str = "falling back to CpuPainter";

/// What a `--snap` run came to. A run that drew has to leave a PNG. A run that couldn't, because the
/// host has no GPU adapter, comes to `NoAdapter` only when `allow` (`RUNE_ALLOW_NO_GPU=1`) says so;
/// any other failure, or the same one without `allow`, panics. It prints nothing itself. A run that
/// exits 0 but says it fell back to the CPU painter did not draw on the GPU, so it panics too: that is
/// no smoke test of the GPU path, and a headless run with no adapter should fail with exit 1 there.
pub fn judge(run: &Output, png: &Path, allow: bool) -> Settled {
    assert!(
        !String::from_utf8_lossy(&run.stderr).contains(CPU_FALLBACK),
        "the snap fell back to the CPU painter instead of failing: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    if run.status.success() {
        let bytes = std::fs::read(png).expect("a snap that exits 0 writes its PNG");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "the snap is a PNG");
        return Settled::Drawn;
    }
    assert!(!png.exists(), "a snap that fails writes no PNG");
    let stderr = String::from_utf8_lossy(&run.stderr);
    let error = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("arbor-rune: "))
        .unwrap_or(stderr.trim());
    // the same test Rune's `skip_test_without_gpu_with` applies, without its skip line
    if allow && rune::gpu::is_missing_adapter_error(error) {
        return Settled::NoAdapter(error.to_string());
    }
    panic!("{error}");
}
