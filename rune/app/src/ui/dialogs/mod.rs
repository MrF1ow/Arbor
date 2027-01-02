//! The dialogs of P7 (U2.7, U2.15, U2.24, U2.25).

mod clash;

use rune::El;

use super::widgets::label;
use crate::state::State;
use crate::theme::Theme;

/// The open P7 dialog, if any.
pub fn overlay(state: &State, theme: &Theme) -> Option<El> {
    clash::view(state, theme)
}

fn note(content: impl Into<String>, theme: &Theme) -> El {
    label(content, 12.0, 400.0, theme.muted_foreground)
}
