//! Global keyboard shortcuts and modal/typing guards (RFC B40, UI inventory U3.1, U3.6.4, U3.6.6).

use rune::{Key, KeyEvent};

use crate::theme::{LOG_RESIZE_STEP, LOG_RESIZE_STEP_FAST};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellShortcut {
    ToggleSidebar,
    ToggleLog,
    ToggleSearch,
    OpenSettings,
    ClassTabOverview,
    ClassTabCards,
    ClassTabQuiz,
    ClassTabMap,
    OpenAsk,
    Escape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortcutContext {
    pub modal_open: bool,
    pub typing: bool,
    pub in_class: bool,
}

/// Resolves a key press into a `ShellShortcut`, honoring B40 modal and text-input rules:
/// - While any modal/dialog is open, only `Escape` fires (plus `⌘K` when the search palette itself
///   is the open modal so `⌘K` toggles it closed).
/// - While typing in a text field, only `⌘K` and `Escape` fire; plain keys and other shortcuts do
///   not steal input.
/// - `⌘1`–`⌘4` fire only inside a class; `⌘5` opens Ask both inside and outside a class.
pub fn resolve_global_shortcut(
    ev: &KeyEvent,
    ctx: ShortcutContext,
    search_open: bool,
) -> Option<ShellShortcut> {
    if ev.key == Key::Escape {
        return Some(ShellShortcut::Escape);
    }

    if ev.mods.alt || ev.mods.shift {
        return None;
    }

    if let Key::Command(ch) = ev.key {
        let lower = ch.to_ascii_lowercase();
        if lower == 'k' {
            if !ctx.modal_open || search_open {
                return Some(ShellShortcut::ToggleSearch);
            }
            return None;
        }
        if ctx.modal_open || ctx.typing {
            return None;
        }
        return match lower {
            'b' => Some(ShellShortcut::ToggleSidebar),
            '`' => Some(ShellShortcut::ToggleLog),
            ',' => Some(ShellShortcut::OpenSettings),
            '1' if ctx.in_class => Some(ShellShortcut::ClassTabOverview),
            '2' if ctx.in_class => Some(ShellShortcut::ClassTabCards),
            '3' if ctx.in_class => Some(ShellShortcut::ClassTabQuiz),
            '4' if ctx.in_class => Some(ShellShortcut::ClassTabMap),
            '5' => Some(ShellShortcut::OpenAsk),
            _ => None,
        };
    }

    None
}

/// Resolves `↑`/`↓` on the log drawer resize handle into a signed height delta (U3.6.4).
/// Positive grows the drawer upward (`Up`), negative shrinks it (`Down`).
pub fn resolve_log_handle_delta(ev: &KeyEvent) -> Option<f32> {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return None;
    }
    let step = if ev.mods.shift {
        LOG_RESIZE_STEP_FAST
    } else {
        LOG_RESIZE_STEP
    };
    match ev.key {
        Key::Up => Some(step),
        Key::Down => Some(-step),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKey {
    Up,
    Down,
    Enter,
    Escape,
}

/// Resolves navigation keys inside the search palette (U3.6.6).
pub fn resolve_search_key(ev: &KeyEvent) -> Option<SearchKey> {
    match ev.key {
        Key::Up => Some(SearchKey::Up),
        Key::Down => Some(SearchKey::Down),
        Key::Enter => Some(SearchKey::Enter),
        Key::Escape => Some(SearchKey::Escape),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardsKey {
    Flip,
    Previous,
    Next,
    Grade(crate::study::FlashcardGrade),
}

/// Resolves keyboard shortcuts on the Cards screen (U3.2).
///
/// Space flips; Left/Right navigate; 1/2/3 grade Again/Wrong/Mastered once flipped.
/// Suppressed whenever a modal is open, a text input is focused, or cmd/ctrl/alt is held.
pub fn resolve_cards_key(ev: &KeyEvent, ctx: ShortcutContext, flipped: bool) -> Option<CardsKey> {
    if ctx.modal_open || ctx.typing || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return None;
    }
    use crate::study::FlashcardGrade;
    match &ev.key {
        Key::Text(s) if s == " " => Some(CardsKey::Flip),
        Key::Left => Some(CardsKey::Previous),
        Key::Right => Some(CardsKey::Next),
        Key::Text(s) if s == "1" && flipped => Some(CardsKey::Grade(FlashcardGrade::Again)),
        Key::Text(s) if s == "2" && flipped => Some(CardsKey::Grade(FlashcardGrade::Wrong)),
        Key::Text(s) if s == "3" && flipped => Some(CardsKey::Grade(FlashcardGrade::Mastered)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKey {
    Previous,
    Next,
}

/// Resolves keyboard shortcuts on the Knowledge Map screen (U3.4).
///
/// Up/Down move between concepts in node order. Suppressed whenever a modal is open, a text input
/// is focused, or cmd/ctrl/alt is held.
pub fn resolve_map_key(ev: &KeyEvent, ctx: ShortcutContext) -> Option<MapKey> {
    if ctx.modal_open || ctx.typing || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return None;
    }
    match ev.key {
        Key::Up => Some(MapKey::Previous),
        Key::Down => Some(MapKey::Next),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuizKey {
    Select(usize),
    Enter,
    Previous,
    Next,
}

/// Resolves keyboard shortcuts on the Quiz screen (U3.3).
///
/// 1–4 pick choices before submitting; Enter submits or moves to the next question;
/// Left/Right navigate. Suppressed when a modal is open, a text input is focused, or
/// cmd/ctrl/alt is held.
pub fn resolve_quiz_key(ev: &KeyEvent, ctx: ShortcutContext, submitted: bool) -> Option<QuizKey> {
    if ctx.modal_open || ctx.typing || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return None;
    }
    match &ev.key {
        Key::Text(s) if s == "1" && !submitted => Some(QuizKey::Select(0)),
        Key::Text(s) if s == "2" && !submitted => Some(QuizKey::Select(1)),
        Key::Text(s) if s == "3" && !submitted => Some(QuizKey::Select(2)),
        Key::Text(s) if s == "4" && !submitted => Some(QuizKey::Select(3)),
        Key::Enter => Some(QuizKey::Enter),
        Key::Left => Some(QuizKey::Previous),
        Key::Right => Some(QuizKey::Next),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rune::Mods;

    use super::*;

    fn key(k: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key: k, mods }
    }

    fn cmd_key(ch: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(ch),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        }
    }

    #[test]
    fn global_shortcuts_match_u3_1() {
        let in_class = ShortcutContext {
            modal_open: false,
            typing: false,
            in_class: true,
        };
        assert_eq!(
            resolve_global_shortcut(&cmd_key('b'), in_class, false),
            Some(ShellShortcut::ToggleSidebar)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('`'), in_class, false),
            Some(ShellShortcut::ToggleLog)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('k'), in_class, false),
            Some(ShellShortcut::ToggleSearch)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key(','), in_class, false),
            Some(ShellShortcut::OpenSettings)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('1'), in_class, false),
            Some(ShellShortcut::ClassTabOverview)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('2'), in_class, false),
            Some(ShellShortcut::ClassTabCards)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('3'), in_class, false),
            Some(ShellShortcut::ClassTabQuiz)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('4'), in_class, false),
            Some(ShellShortcut::ClassTabMap)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('5'), in_class, false),
            Some(ShellShortcut::OpenAsk)
        );

        let outside = ShortcutContext {
            in_class: false,
            ..in_class
        };
        assert_eq!(resolve_global_shortcut(&cmd_key('1'), outside, false), None);
        assert_eq!(
            resolve_global_shortcut(&cmd_key('5'), outside, false),
            Some(ShellShortcut::OpenAsk)
        );
    }

    #[test]
    fn typing_and_modal_guards_follow_b40() {
        let typing = ShortcutContext {
            modal_open: false,
            typing: true,
            in_class: true,
        };
        assert_eq!(
            resolve_global_shortcut(&key(Key::Text("b".into()), Mods::default()), typing, false),
            None
        );
        assert_eq!(resolve_global_shortcut(&cmd_key('`'), typing, false), None);
        assert_eq!(resolve_global_shortcut(&cmd_key(','), typing, false), None);
        assert_eq!(
            resolve_global_shortcut(&cmd_key('k'), typing, false),
            Some(ShellShortcut::ToggleSearch)
        );

        let modal = ShortcutContext {
            modal_open: true,
            typing: false,
            in_class: true,
        };
        assert_eq!(resolve_global_shortcut(&cmd_key('b'), modal, false), None);
        assert_eq!(resolve_global_shortcut(&cmd_key('k'), modal, false), None);
        assert_eq!(
            resolve_global_shortcut(&key(Key::Escape, Mods::default()), modal, false),
            Some(ShellShortcut::Escape)
        );
        assert_eq!(
            resolve_global_shortcut(&cmd_key('k'), modal, true),
            Some(ShellShortcut::ToggleSearch)
        );
    }

    #[test]
    fn log_handle_arrow_steps_match_u3_6_4() {
        assert_eq!(
            resolve_log_handle_delta(&key(Key::Up, Mods::default())),
            Some(16.0)
        );
        assert_eq!(
            resolve_log_handle_delta(&key(Key::Down, Mods::default())),
            Some(-16.0)
        );
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        assert_eq!(resolve_log_handle_delta(&key(Key::Up, shift)), Some(40.0));
        assert_eq!(
            resolve_log_handle_delta(&key(Key::Down, shift)),
            Some(-40.0)
        );
    }
}
