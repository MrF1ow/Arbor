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

pub static CHEVRON_RIGHT: Icon = Icon {
    name: "arbor-chevron-right",
    view: 24.0,
    body: r#"<path d="m9 18 6-6-6-6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static MORE: Icon = Icon {
    name: "arbor-more",
    view: 24.0,
    body: r#"<circle cx="5" cy="12" r="1.6" fill="currentColor"/><circle cx="12" cy="12" r="1.6" fill="currentColor"/><circle cx="19" cy="12" r="1.6" fill="currentColor"/>"#,
};

pub static COPY: Icon = Icon {
    name: "arbor-copy",
    view: 24.0,
    body: r#"<rect width="13" height="13" x="8" y="8" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M16 8V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h3" stroke="currentColor" stroke-width="1.8" fill="none"/>"#,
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

pub static PLUS: Icon = Icon {
    name: "arbor-plus",
    view: 24.0,
    body: r#"<path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static MINUS: Icon = Icon {
    name: "arbor-minus",
    view: 24.0,
    body: r#"<path d="M5 12h14" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static IMAGE_PLUS: Icon = Icon {
    name: "arbor-image-plus",
    view: 24.0,
    body: r#"<path d="M21 12v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h7" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><line x1="16" x2="22" y1="5" y2="5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="19" x2="19" y1="2" y2="8" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><circle cx="9" cy="9" r="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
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

pub static FOLDER_OPEN: Icon = Icon {
    name: "arbor-folder-open",
    view: 24.0,
    body: r#"<path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static USERS: Icon = Icon {
    name: "arbor-users",
    view: 24.0,
    body: r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><circle cx="9" cy="7" r="4" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M22 21v-2a4 4 0 0 0-3-3.87" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="M16 3.13a4 4 0 0 1 0 7.75" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static TRASH: Icon = Icon {
    name: "arbor-trash",
    view: 24.0,
    body: r#"<path d="M3 6h18" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static ARROW_RIGHT: Icon = Icon {
    name: "arbor-arrow-right",
    view: 24.0,
    body: r#"<path d="M5 12h14" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="m12 5 7 7-7 7" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static CALENDAR: Icon = Icon {
    name: "arbor-calendar",
    view: 24.0,
    body: r#"<rect width="18" height="18" x="3" y="4" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M16 2v4M8 2v4M3 10h18" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static FLASK_CONICAL: Icon = Icon {
    name: "arbor-flask-conical",
    view: 24.0,
    body: r#"<path d="M10 2v7.527a2 2 0 0 1-.211.896L4.72 20.55a1 1 0 0 0 .9 1.45h12.76a1 1 0 0 0 .9-1.45l-5.069-10.127A2 2 0 0 1 14 9.527V2" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M8.5 2h7" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="M7 16h10" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static ATOM: Icon = Icon {
    name: "arbor-atom",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="1.5" fill="currentColor"/><ellipse cx="12" cy="12" rx="9" ry="4" stroke="currentColor" stroke-width="1.6" fill="none"/><ellipse cx="12" cy="12" rx="4" ry="9" stroke="currentColor" stroke-width="1.6" fill="none"/>"#,
};

pub static DNA: Icon = Icon {
    name: "arbor-dna",
    view: 24.0,
    body: r#"<path d="M6 3c0 6 12 6 12 12s-12 6-12 6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/><path d="M18 3c0 6-12 6-12 12s12 6 12 6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"#,
};

pub static LEAF: Icon = Icon {
    name: "arbor-leaf",
    view: 24.0,
    body: r#"<path d="M11 20A7 7 0 0 1 9.8 6.1C15.5 5 17 4.48 19 2c1 2 2 4.18 2 8 0 5.5-4.78 10-10 10Z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><path d="M2 21c0-3 1.85-5.36 5.08-6C9.5 14.52 12 13 13 12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"#,
};

pub static BRAIN: Icon = Icon {
    name: "arbor-brain",
    view: 24.0,
    body: r#"<path d="M12 5a3 3 0 1 0-5.997.125 4 4 0 0 0-2.526 5.77 4 4 0 0 0 .556 6.588A4 4 0 1 0 12 18Z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/><path d="M12 5a3 3 0 1 1 5.997.125 4 4 0 0 1 2.526 5.77 4 4 0 0 1-.556 6.588A4 4 0 1 1 12 18Z" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static GLOBE: Icon = Icon {
    name: "arbor-globe",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="9" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M3 12h18" stroke="currentColor" stroke-width="1.6"/><ellipse cx="12" cy="12" rx="4" ry="9" stroke="currentColor" stroke-width="1.6" fill="none"/>"#,
};

pub static CALCULATOR: Icon = Icon {
    name: "arbor-calculator",
    view: 24.0,
    body: r#"<rect width="16" height="20" x="4" y="2" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><line x1="8" x2="16" y1="6" y2="6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="8" x2="10" y1="12" y2="12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="14" x2="16" y1="12" y2="12" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="8" x2="10" y1="16" y2="16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="14" x2="16" y1="16" y2="16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static CODE: Icon = Icon {
    name: "arbor-code",
    view: 24.0,
    body: r#"<polyline points="16 18 22 12 16 6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><polyline points="8 6 2 12 8 18" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static CPU: Icon = Icon {
    name: "arbor-cpu",
    view: 24.0,
    body: r#"<rect width="12" height="12" x="6" y="6" rx="2" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M9 2v4M15 2v4M9 18v4M15 18v4M2 9h4M2 15h4M18 9h4M18 15h4" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

pub static DATABASE: Icon = Icon {
    name: "arbor-database",
    view: 24.0,
    body: r#"<ellipse cx="12" cy="5" rx="8" ry="3" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M4 5v14c0 1.66 3.58 3 8 3s8-1.34 8-3V5" stroke="currentColor" stroke-width="1.8" fill="none"/><path d="M4 12c0 1.66 3.58 3 8 3s8-1.34 8-3" stroke="currentColor" stroke-width="1.8" fill="none"/>"#,
};

pub static CHART_LINE: Icon = Icon {
    name: "arbor-chart-line",
    view: 24.0,
    body: r#"<path d="M3 3v18h18" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="m7 15 4-4 3 3 6-6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static LANDMARK: Icon = Icon {
    name: "arbor-landmark",
    view: 24.0,
    body: r#"<line x1="3" x2="21" y1="22" y2="22" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="6" x2="6" y1="18" y2="11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="10" x2="10" y1="18" y2="11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="14" x2="14" y1="18" y2="11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><line x1="18" x2="18" y1="18" y2="11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><polygon points="12 2 20 7 4 7" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" fill="none"/>"#,
};

pub static SCROLL: Icon = Icon {
    name: "arbor-scroll",
    view: 24.0,
    body: r#"<path d="M8 21h12a2 2 0 0 0 2-2v-2H10v2a2 2 0 1 1-4 0V5a2 2 0 1 0-4 0v3h4" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M19 17V5a2 2 0 0 0-2-2H4" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"#,
};

pub static MUSIC: Icon = Icon {
    name: "arbor-music",
    view: 24.0,
    body: r#"<path d="M9 18V5l12-2v13" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><circle cx="6" cy="18" r="3" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="18" cy="16" r="3" stroke="currentColor" stroke-width="1.8" fill="none"/>"#,
};

pub static PALETTE: Icon = Icon {
    name: "arbor-palette",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="9" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="9" cy="10" r="1" fill="currentColor"/><circle cx="14" cy="9" r="1" fill="currentColor"/><circle cx="16" cy="13" r="1" fill="currentColor"/>"#,
};

pub static SCALE: Icon = Icon {
    name: "arbor-scale",
    view: 24.0,
    body: r#"<path d="M12 3v18M5 21h14M4 8h16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="m6 8-2 5h4l-2-5ZM18 8l-2 5h4l-2-5Z" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round" fill="none"/>"#,
};

pub static MIC: Icon = Icon {
    name: "arbor-mic",
    view: 24.0,
    body: r#"<path d="M12 19v3" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M19 10v2a7 7 0 0 1-14 0v-2" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M9 5a3 3 0 0 1 6 0v7a3 3 0 0 1-6 0z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static STOP: Icon = Icon {
    name: "arbor-square",
    view: 24.0,
    body: r#"<path d="M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static LOADER: Icon = Icon {
    name: "arbor-loader",
    view: 24.0,
    body: r#"<path d="M21 12a9 9 0 1 1-6.219-8.56" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static GRADUATION_CAP: Icon = Icon {
    name: "arbor-graduation-cap",
    view: 24.0,
    body: r#"<path d="M21.42 10.922a1 1 0 0 0-.019-1.838L12.83 5.18a2 2 0 0 0-1.66 0L2.6 9.08a1 1 0 0 0 0 1.832l8.57 3.908a2 2 0 0 0 1.66 0z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M22 10v6" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M6 12.5V16a6 3 0 0 0 12 0v-3.5" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static LIST_COLLAPSE: Icon = Icon {
    name: "arbor-list-collapse",
    view: 24.0,
    body: r#"<path d="M10 12h11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M10 18h11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M10 6h11" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="m3 10 3-3-3-3" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="m3 20 3-3-3-3" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

pub static INFO: Icon = Icon {
    name: "arbor-info",
    view: 24.0,
    body: r#"<path d="M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M12 16v-4" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/><path d="M12 8h.01" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

/// Resolves a stored course icon key to a static `Icon`.
pub fn course_icon(key: &str) -> &'static Icon {
    match key {
        "flask-conical" => &FLASK_CONICAL,
        "atom" => &ATOM,
        "dna" => &DNA,
        "leaf" => &LEAF,
        "brain" => &BRAIN,
        "globe" => &GLOBE,
        "calculator" => &CALCULATOR,
        "code" => &CODE,
        "cpu" => &CPU,
        "database" => &DATABASE,
        "chart-line" => &CHART_LINE,
        "landmark" => &LANDMARK,
        "scroll" => &SCROLL,
        "music" => &MUSIC,
        "palette" => &PALETTE,
        "scale" => &SCALE,
        "briefcase" => &BRIEFCASE,
        _ => &BOOK_OPEN,
    }
}
