//! The dialogs of P7 (U2.7, U2.15, U2.24, U2.25).

mod clash;
mod conflict;
mod lecture;
mod review;

pub use conflict::banners;

use rune::El;

use super::widgets::label;
use crate::state::State;
use crate::theme::Theme;

/// The open P7 dialog, if any.
pub fn overlay(state: &State, theme: &Theme) -> Option<El> {
    conflict::view(state, theme)
        .or_else(|| clash::view(state, theme))
        .or_else(|| review::view(state, theme))
        .or_else(|| lecture::build_full(state, theme))
        .or_else(|| lecture::rename(state, theme))
}

fn note(content: impl Into<String>, theme: &Theme) -> El {
    label(content, 12.0, 400.0, theme.muted_foreground).wrap()
}

fn problem(content: &str, theme: &Theme) -> El {
    label(content, 12.5, 500.0, theme.destructive).wrap()
}
