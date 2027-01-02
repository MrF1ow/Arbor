//! The command line: no arguments opens the window; any argument has to be a headless run
//! (`--snap`, `--script`, `--tree` and the rest of Rune's headless set) or `--help`. Everything else is
//! refused with the usage and exit 2, before a window can open.
//!
//! The judge is Rune's own parser, not a copy of it: a copy drifts (a hand-made one let `out.png`
//! and `--theme dark` through to a real window). A build without Rune's `tooling` (a
//! release build made without `-F tooling`) has no parser to ask, and there every argument is refused.

use rune::tooling::{dev_tooling_enabled, flags, Args, FlagValue, StartError};
use std::ffi::OsString;

/// What an accepted argument list does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// No arguments: the window opens.
    Window,
    /// One of Rune's headless runs (`--snap`, `--script`, `--tree`, ...): no window opens.
    Headless,
    /// `--help` or `-h`: Rune prints its help and exits 0, with no window.
    Help,
}

/// The process arguments as text. One that isn't UTF-8 is refused like any other bad argument, with the
/// usage and exit 2, where `std::env::args` would panic on it.
pub fn arguments(raw: impl IntoIterator<Item = OsString>) -> Result<Vec<String>, String> {
    raw.into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|arg| format!("argument {arg:?} is not valid UTF-8"))
        })
        .collect()
}

/// Why `args` can't be run, as the text to print above the usage; `Ok` says what a run of them does, so
/// `rune::App` may be handed `args`.
pub fn check(args: &[String]) -> Result<Run, String> {
    check_with(args, dev_tooling_enabled())
}

/// `check`, with whether this build has Rune's tooling given, so the build without it can be tested.
fn check_with(args: &[String], tooling: bool) -> Result<Run, String> {
    let Some(first) = args.first() else {
        return Ok(Run::Window);
    };
    if !tooling {
        return Err(format!(
            "unknown argument {first}: this build has no agent tooling, so it takes no arguments"
        ));
    }
    match Args::try_parse_from(args.to_vec()) {
        Err(StartError::Help) => Ok(Run::Help),
        Err(error) => Err(error.message()),
        Ok((_, extra)) if !extra.is_empty() => Err(unknown(&extra[0])),
        Ok((parsed, _)) if !parsed.headless() => Err(format!(
            "{} would open a window; give one of Rune's headless flags (--snap, --script, --tree, ...)",
            args.join(" ")
        )),
        Ok(_) => Ok(Run::Headless),
    }
}

fn unknown(arg: &str) -> String {
    if arg.starts_with('-') {
        format!("unknown flag {arg}")
    } else {
        format!("unexpected argument {arg}")
    }
}

pub fn usage() -> String {
    let mut text = String::from("usage: arbor-rune [flags]\n\nflags:\n");
    for flag in flags() {
        let value = match flag.value {
            FlagValue::Required(v) => format!(" {v}"),
            FlagValue::Optional(v) => format!(" [{v}]"),
            _ => String::new(),
        };
        text.push_str(&format!("  {}{value}  {}\n", flag.name, flag.description));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// What `check` says to each argument list, judged by Rune's parser: `Ok(run)` for an accepted list,
    /// or `Err(text)` for a refusal whose message contains `text`.
    #[test]
    fn argument_lists_table() {
        let cases: Vec<(&[&str], Result<Run, &str>)> = vec![
            // accepted: no argument opens the window, and no window opens for any of the rest
            (&[], Ok(Run::Window)),
            (&["--snap", "a.png"], Ok(Run::Headless)),
            (&["--tree", "t.json"], Ok(Run::Headless)),
            (&["--script", "s.json"], Ok(Run::Headless)),
            (&["--snap", "a.png", "--theme", "dark"], Ok(Run::Headless)),
            (&["--snap", "-a.png"], Ok(Run::Headless)),
            (&["--list-scenes"], Ok(Run::Headless)),
            (&["--list-windows"], Ok(Run::Headless)),
            (&["--help"], Ok(Run::Help)),
            (&["-h"], Ok(Run::Help)),
            // `--help` ends the parse before the rest is read: Rune prints its help and no window opens
            (&["--snap=a.png", "--help"], Ok(Run::Help)),
            // Rune accepts `--flag=value` and `--rune-*` aliases, and rejects inline values on switches
            (&["--snap=a.png"], Ok(Run::Headless)),
            (&["--rune-snap", "a.png"], Ok(Run::Headless)),
            (&["--help=x"], Err("--help does not take a value")),
            // `--` ends Rune's flag parse and forwards the rest to `extra`, which Arbor refuses
            (&["--", "--snap", "a.png"], Err("unknown flag --snap")),
            // a following flag is not consumed as a required flag's value
            (&["--snap", "--tree", "t.json"], Err("--snap needs a value")),
            // a positional argument, and a Rune flag that doesn't make the run headless
            (&["out.png"], Err("unexpected argument out.png")),
            (
                &["--snap", "a.png", "b.png"],
                Err("unexpected argument b.png"),
            ),
            (&["--theme", "dark"], Err("would open a window")),
            (&["--native"], Err("would open a window")),
            (
                &["--script", "s.json", "--native"],
                Err("would open a window"),
            ),
            (&["--inspect-socket", "x.sock"], Err("would open a window")),
            (&["--keys"], Err("would open a window")),
            // a flag outside Rune's table, and a Rune flag without its value
            (&["--bogus"], Err("unknown flag --bogus")),
            (&["--import-helper"], Err("unknown flag --import-helper")),
            (&["--snap", "a.png", "-x"], Err("unknown flag -x")),
            (&["--snap"], Err("--snap needs a value")),
        ];
        let mut wrong = Vec::new();
        for (list, expect) in cases {
            let got = check_with(&args(list), true);
            match (&got, expect) {
                (Ok(run), Ok(want)) if *run == want => {}
                (Err(text), Err(want)) if text.contains(want) => {}
                _ => wrong.push(format!("{list:?}: wanted {expect:?}, got {got:?}")),
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A build without Rune's tooling takes no arguments at all, headless ones included.
    #[test]
    fn a_build_without_tooling_refuses_every_argument() {
        assert_eq!(check_with(&[], false), Ok(Run::Window));
        for list in [
            &["--snap", "a.png"][..],
            &["out.png"],
            &["--help"],
            &["--theme", "dark"],
        ] {
            let got = check_with(&args(list), false);
            assert!(
                got.as_ref()
                    .is_err_and(|text| text.contains("no agent tooling")),
                "{list:?}: {got:?}"
            );
        }
    }

    /// `--help` and `-h` end in Rune's help text, which `try_run` prints before any window opens.
    #[test]
    fn help_is_rune_s_own_before_any_window() {
        for flag in ["--help", "-h"] {
            let parsed = Args::try_parse_from(args(&[flag]));
            assert!(matches!(parsed, Err(StartError::Help)), "{flag}");
        }
    }

    /// An argument that isn't UTF-8 is refused with a message, not a panic; the rest read as they are.
    #[test]
    fn a_non_utf8_argument_is_refused_not_a_panic() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(b"\xff.png".to_vec());
        let text = arguments([OsString::from("--snap"), bad.clone()]).unwrap_err();
        assert!(text.contains("not valid UTF-8"), "{text}");
        assert!(text.contains("\\xFF.png"), "{text}");
        assert_eq!(arguments([bad]).map_err(|t| t.contains("UTF-8")), Err(true));
        assert_eq!(
            arguments(["--snap", "é.png"].map(OsString::from)),
            Ok(args(&["--snap", "é.png"]))
        );
        assert_eq!(arguments(Vec::new()), Ok(Vec::new()));
    }
}
