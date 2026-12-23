//! How a `--snap` run is judged in `snap.rs`.

use std::path::Path;
use std::process::Output;

#[derive(Debug, PartialEq)]
pub enum Settled {
    Drawn,
    Skipped,
}

/// Rune's line when a headless run found no adapter and painted on its CPU painter instead.
pub const CPU_FALLBACK: &str = "falling back to CpuPainter";

/// What a `--snap` run came to. A run that drew has to leave a PNG. A run that couldn't, because the
/// host has no GPU adapter, is skipped with Rune's skip line only when `allow` (`RUNE_ALLOW_NO_GPU=1`)
/// says so; any other failure, or the same one without `allow`, panics. A run that exits 0 but says it
/// fell back to the CPU painter did not draw on the GPU, so it panics too: that is no smoke test
/// of the GPU path, and D32 wants exit 1 there.
pub fn settle(run: &Output, png: &Path, allow: bool) -> Settled {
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
        .trim()
        .strip_prefix("arbor-rune: ")
        .unwrap_or(stderr.trim());
    rune::gpu::skip_test_without_gpu_with(allow, error);
    Settled::Skipped
}
