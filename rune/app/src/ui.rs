//! The window: 1100×760, titled "Arbor", centred, with nothing in it yet. Rune's standard App, Edit and
//! Window menus come with it; the Window menu's Close (⌘W) closes the window, and closing the last window
//! quits, because the app does not ask Rune to `keep_running`.

use crate::cli::Run;
use rune::{col, tok, App, AppSpec, CpuFirst, Cx, El};

#[derive(Default)]
pub struct State;

fn view(_: &State, _: &mut Cx<State>) -> El {
    col().w_full().h_full().fill(tok::theme(true).bg)
}

pub fn spec() -> AppSpec<State> {
    AppSpec::new("Arbor", (1100.0, 760.0), State::default, view)
}

/// The app for a checked run. A headless run (`--snap`, `--script`, `--tree`) gets `CpuFirst::Off`:
/// under Rune's default (`Auto`) a host with no adapter falls back to its CPU painter, prints a line,
/// and still exits 0 with a PNG, where a headless run with no adapter should exit 1 with Rune's error
/// and no PNG. The window keeps Rune's default start, which opens on the CPU painter and hands over to
/// the GPU in the background. `RUNE_CPU_FIRST` still overrides either.
pub fn app(run: Run) -> App<State> {
    let app = App::new(spec()).centered();
    match run {
        Run::Headless => app.cpu_first(CpuFirst::Off),
        Run::Window | Run::Help => app,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_titled_arbor_sized_1100_by_760_and_centred() {
        assert_eq!(spec().title, "Arbor");
        assert_eq!(spec().size, (1100.0, 760.0));
        for run in [Run::Window, Run::Headless, Run::Help] {
            assert!(app(run).placement.centered, "{run:?}");
        }
    }

    /// Closing the window (⌘W, Rune's Window menu Close) quits the app: nothing keeps it running.
    #[test]
    fn closing_the_window_quits_the_app() {
        for run in [Run::Window, Run::Headless, Run::Help] {
            assert!(!app(run).keep_running, "{run:?}");
        }
    }

    #[test]
    fn a_headless_run_stays_on_the_gpu() {
        assert_eq!(app(Run::Headless).cpu_first, CpuFirst::Off);
    }

    #[test]
    fn the_window_keeps_rune_s_default_cpu_first_start() {
        assert_eq!(app(Run::Window).cpu_first, CpuFirst::default());
        assert_ne!(app(Run::Window).cpu_first, CpuFirst::Off);
        assert_eq!(app(Run::Help).cpu_first, CpuFirst::default());
    }
}
