//! Vector icons for the Arbor shell, adapted from Lucide Icons (ISC License).
//!
//! Copyright (c) for portions of Lucide are held by Cole Bemis 2013-2022 as part of Feather (MIT).
//! All other copyright (c) for Lucide are held by Lucide Contributors 2022 (ISC).

use rune::Icon;

pub static PANEL_LEFT: Icon = Icon {
    name: "arbor-panel-left",
    view: 24.0,
    body: r#"<rect width="18" height="18" x="3" y="3" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M9 3v18" stroke="currentColor" stroke-width="1.8"/>"#,
};

pub static SEARCH: Icon = Icon {
    name: "arbor-search",
    view: 24.0,
    body: r#"<circle cx="11" cy="11" r="8" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="m21 21-4.3-4.3" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static SETTINGS: Icon = Icon {
    name: "arbor-settings",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="3" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static CHEVRON_DOWN: Icon = Icon {
    name: "arbor-chevron-down",
    view: 24.0,
    body: r#"<path d="m6 9 6 6 6-6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static CHEVRON_LEFT: Icon = Icon {
    name: "arbor-chevron-left",
    view: 24.0,
    body: r#"<path d="m15 18-6-6 6-6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static TERMINAL: Icon = Icon {
    name: "arbor-terminal",
    view: 24.0,
    body: r#"<polyline points="4 17 10 11 4 5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><line x1="12" x2="20" y1="19" y2="19" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static ERASER: Icon = Icon {
    name: "arbor-eraser",
    view: 24.0,
    body: r#"<path d="m7 21-4.3-4.3c-1-1-1-2.5 0-3.4l9.6-9.6c1-1 2.5-1 3.4 0l5.6 5.6c1 1 1 2.5 0 3.4L13 21" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M22 21H7" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="m5 11 9 9" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static CLOSE: Icon = Icon {
    name: "arbor-close",
    view: 24.0,
    body: r#"<path d="M18 6 6 18M6 6l12 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

pub static REFRESH: Icon = Icon {
    name: "arbor-refresh",
    view: 24.0,
    body: r#"<path d="M21 12a9 9 0 1 1-2.64-6.36" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/><polyline points="21 3 21 9 15 9" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static ALERT_CIRCLE: Icon = Icon {
    name: "arbor-alert-circle",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="10" stroke="currentColor" stroke-width="1.8" fill="none"/><line x1="12" x2="12" y1="8" y2="12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="12" x2="12.01" y1="16" y2="16" stroke="currentColor" stroke-width="2" stroke-linecap="round"/>"#,
};

pub static CHECK: Icon = Icon {
    name: "arbor-check",
    view: 24.0,
    body: r#"<polyline points="20 6 9 17 4 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static BOOK_OPEN: Icon = Icon {
    name: "arbor-book-open",
    view: 24.0,
    body: r#"<path d="M2 3h6a4 4 0 0 1 4 4v14a3 3 0 0 0-3-3H2z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><path d="M22 3h-6a4 4 0 0 0-4 4v14a3 3 0 0 1 3-3h7z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static MESSAGE_SQUARE: Icon = Icon {
    name: "arbor-message-square",
    view: 24.0,
    body: r#"<path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static SUN: Icon = Icon {
    name: "arbor-sun",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="4" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

#[allow(dead_code)]
pub static PLUS: Icon = Icon {
    name: "arbor-plus",
    view: 24.0,
    body: r#"<path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static BRIEFCASE: Icon = Icon {
    name: "arbor-briefcase",
    view: 24.0,
    body: r#"<rect width="20" height="14" x="2" y="7" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M16 21V5a2 2 0 0 0-2-2h-4a2 2 0 0 0-2 2v16" stroke="currentColor" stroke-width="1.8"/>"#,
};

pub static FILE_TEXT: Icon = Icon {
    name: "arbor-file-text",
    view: 24.0,
    body: r#"<path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><polyline points="14 2 14 8 20 8" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><line x1="16" x2="8" y1="13" y2="13" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="16" x2="8" y1="17" y2="17" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static LAYERS: Icon = Icon {
    name: "arbor-layers",
    view: 24.0,
    body: r#"<polygon points="12 2 2 7 12 12 22 7 12 2" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><polyline points="2 17 12 22 22 17" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><polyline points="2 12 12 17 22 12" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static SPARKLES: Icon = Icon {
    name: "arbor-sparkles",
    view: 24.0,
    body: r#"<path d="m12 3-1.9 5.8a2 2 0 0 1-1.3 1.3L3 12l5.8 1.9a2 2 0 0 1 1.3 1.3L12 21l1.9-5.8a2 2 0 0 1 1.3-1.3L21 12l-5.8-1.9a2 2 0 0 1-1.3-1.3Z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};
