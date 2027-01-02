//! The class workspace: lecture column, class tabs, selection tray, voice prompt and the narrow
//! sheet (U1.6, U2.10 to U2.14).

use rune::{col, el, icon, row, Cursor, Cx, El, ScrollSpec, Tx};

use super::widgets::{button, checkbox, chip, label, tag, Tone};
use super::{ask, map, overview, read, route_placeholder};
use crate::icons;
use crate::lectures::{
    count_lectures, filter_lectures, scope_label, to_course_digest, LectureBadge, LectureFilter,
    LectureRow, UnitRows,
};
use crate::route::ClassTab;
use crate::state::State;
use crate::state_class::LECTURE_COLUMN_WIDTH;
use crate::state_jobs::FullRunKind;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL};
use crate::today_model::{course_display_name, digest_slug_from_path, format_exam_date};

const TRAY_ROOM: f32 = 80.0;
/// Mastery from here up reads as good.
const GOOD_MASTERY: u32 = 85;

/// The class whose workspace is drawn.
struct Class<'a> {
    state: &'a State,
    theme: &'a Theme,
    root: &'a str,
    course: &'a str,
    tab: &'a ClassTab,
    rows: Option<Vec<UnitRows>>,
    ticked: Vec<String>,
}

pub fn view(
    state: &State,
    cx: &mut Cx<State>,
    theme: &Theme,
    root: &str,
    course: &str,
    tab: &ClassTab,
) -> El {
    let class = Class {
        state,
        theme,
        root,
        course,
        tab,
        rows: state.lecture_rows(root, course),
        ticked: state.ticked(root, course),
    };
    if let ClassTab::Ask(_) = tab {
        return ask::workspace(state, theme, class.ask_header());
    }
    let practice = matches!(tab, ClassTab::Cards { .. } | ClassTab::Quiz { .. });
    let narrow = state.workspace_narrow(tab);
    let sheet = narrow && !practice && state.workspace.sheet_open;
    let tray = !class.ticked.is_empty() && !practice && !sheet;
    let body = match tab {
        ClassTab::Read { digest, .. } => {
            read::view(state, cx, theme, root, course, digest.as_deref())
        }
        ClassTab::Overview => overview::view(state, theme, root, course),
        ClassTab::Cards { .. } => crate::ui::cards::view(state, theme, root, course),
        ClassTab::Quiz { .. } => crate::ui::quiz::view(state, theme, root, course),
        ClassTab::Map { concept } => map::view(state, cx, theme, root, course, concept.as_deref()),
        _ => route_placeholder(state, theme),
    };
    let mut main = col().key("workspace-main").grow(1.0).w(0.0).h_full();
    if tray {
        main = main.pb(TRAY_ROOM);
    }
    if practice {
        main = main.child(class.practice_header());
    } else {
        main = main.child(class.bar(narrow));
    }
    main = main.child(col().w_full().h(0.0).grow(1.0).child(body));
    let mut panes = row().w_full().h_full();
    if !practice && !narrow {
        panes = panes.child(class.column(false, tray));
    }
    let mut layers = el()
        .key("class-workspace")
        .w_full()
        .h(0.0)
        .grow(1.0)
        .child(panes.child(main));
    if tray {
        layers = layers.child(class.tray());
    }
    if sheet {
        layers = layers
            .child(
                el().key("lecture-sheet-backdrop")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h_full()
                    .fill(theme.backdrop)
                    .on_press(|s: &mut State| s.workspace.sheet_open = false),
            )
            .child(
                col()
                    .key("lecture-sheet")
                    .absolute(0.0, 0.0)
                    .h_full()
                    .child(class.column(true, false)),
            );
    }
    layers
}

impl Class<'_> {
    fn open(&self, tab: ClassTab) -> impl Fn(&mut State) + 'static {
        let (root, course) = (self.root.to_string(), self.course.to_string());
        move |s| {
            s.workspace.sheet_open = false;
            s.open_class_tab(&root, &course, tab.clone());
        }
    }

    fn clear(&self) -> impl Fn(&mut State) + 'static {
        let (root, course) = (self.root.to_string(), self.course.to_string());
        move |s| s.set_ticked(&root, &course, Vec::new())
    }

    fn mode_tab(
        &self,
        key: &str,
        caption: &str,
        on: bool,
        press: Option<impl Fn(&mut State) + 'static>,
    ) -> El {
        let t = self.theme;
        let (weight, ink) = if on {
            (600.0, t.foreground)
        } else {
            (400.0, t.muted_foreground)
        };
        let el = row()
            .key(key.to_string())
            .h(28.0)
            .px(12.0)
            .items_center()
            .radius(RADIUS_MD)
            .fill(if on { t.card } else { t.muted })
            .child(label(caption, 13.0, weight, ink));
        match press {
            Some(press) => el.cursor(Cursor::Pointer).on_press(press),
            None => el.opacity(0.5),
        }
    }

    fn group(&self) -> El {
        row()
            .gap(2.0)
            .padding(2.0)
            .items_center()
            .radius(RADIUS_LG)
            .fill(self.theme.muted)
    }

    fn tabs(&self) -> El {
        let read = match self.tab {
            ClassTab::Read {
                digest: Some(digest),
                ..
            } => Some(digest.clone()),
            _ => self.state.read_target(self.root, self.course),
        };
        let read = read.map(|digest| {
            self.open(ClassTab::Read {
                digest: Some(digest),
                heading: None,
                search: None,
            })
        });
        let (root, course) = (self.root.to_string(), self.course.to_string());
        let ask = move |s: &mut State| s.open_class_ask(&root, &course);
        let practice = matches!(self.tab, ClassTab::Cards { .. } | ClassTab::Quiz { .. });
        let map = matches!(self.tab, ClassTab::Map { .. });
        let asking = matches!(self.tab, ClassTab::Ask(_));
        let reading = matches!(self.tab, ClassTab::Read { .. });
        self.group()
            .key("class-tabs")
            .child(self.mode_tab("class-tab-read", "Read", reading, read))
            .child(self.mode_tab(
                "class-tab-practice",
                "Practice",
                practice,
                Some(self.open(cards())),
            ))
            .child(self.mode_tab(
                "class-tab-map",
                "Map",
                map,
                Some(self.open(ClassTab::Map { concept: None })),
            ))
            .child(self.mode_tab("class-tab-ask", "Ask", asking, Some(ask)))
    }

    fn voice_prompt(&self) -> El {
        let (root, course) = (self.root.to_string(), self.course.to_string());
        if self.state.voice_scope(&root, &course).is_empty() {
            return row();
        }
        let ready = !self.state.workspace.voice_busy;
        let press = move |s: &mut State, _: &mut Tx| s.copy_voice_prompt(&root, &course);
        button(
            self.theme,
            "voice-prompt",
            "Voice prompt",
            Tone::Ghost,
            ready,
            press,
        )
    }

    /// The bar over Overview, Read and Map.
    fn bar(&self, narrow: bool) -> El {
        let tight = self.state.content_tight();
        let mut bar = row()
            .key("class-bar")
            .w_full()
            .px(if narrow || tight { 16.0 } else { 40.0 })
            .pt(16.0)
            .gap(8.0)
            .items_center();
        if narrow {
            let show = |s: &mut State, _: &mut Tx| s.workspace.sheet_open = true;
            bar = bar.child(button(
                self.theme,
                "show-lectures",
                "Lectures",
                Tone::Outline,
                true,
                show,
            ));
        }
        bar = bar.child(self.tabs()).child(row().grow(1.0));
        if *self.tab == ClassTab::Overview && !narrow && !tight {
            let n = self.rows.iter().flatten().map(|g| g.lectures.len()).sum();
            let muted = self.theme.muted_foreground;
            bar = bar.child(label(lectures(n), 12.0, 400.0, muted));
        } else if matches!(self.tab, ClassTab::Map { .. }) && !narrow && !tight {
            if let Some(summary) = self.state.map_bar_summary(self.root, self.course) {
                let muted = self.theme.muted_foreground;
                bar = bar.child(label(summary, 12.0, 400.0, muted));
            }
        }
        bar.child(self.voice_prompt())
    }

    fn header(&self) -> El {
        row()
            .key("class-header")
            .w_full()
            .h(56.0)
            .px(24.0)
            .gap(12.0)
            .items_center()
            .border_sides([0.0, 0.0, 1.0, 0.0], self.theme.border)
    }

    fn ask_header(&self) -> El {
        let t = self.theme;
        let mut header = self.header();
        if let Some(show) = ask::show_chats(self.state, t) {
            header = header.child(show);
        }
        // the select names the class too, so the title goes first when they can't both fit
        if self.state.ask_header_roomy() {
            let title = course_display_name(self.course);
            header = header.child(label(title, 18.0, 600.0, t.foreground).truncate());
        }
        header
            .child(self.tabs())
            .child(row().grow(1.0))
            .child(self.voice_prompt())
            .child(ask::course_select(self.state, t))
    }

    /// Practice has no lecture column, so its header carries the title and the scope.
    fn practice_header(&self) -> El {
        let t = self.theme;
        let quiz = matches!(self.tab, ClassTab::Quiz { .. });
        let sub = self
            .group()
            .key("practice-tabs")
            .child(self.mode_tab("practice-cards", "Cards", !quiz, Some(self.open(cards()))))
            .child(self.mode_tab(
                "practice-quiz",
                "Quiz",
                quiz,
                Some(self.open(ClassTab::Quiz { question: None })),
            ));
        let title = course_display_name(self.course);
        let mut header = self
            .header()
            .child(label(title, 18.0, 600.0, t.foreground).truncate())
            .child(self.tabs())
            .child(sub)
            .child(row().grow(1.0));
        if !self.state.read_is_viewer(self.root) {
            let (kind, caption) = if quiz {
                (FullRunKind::Quiz, "Build full quiz…")
            } else {
                (FullRunKind::Deck, "Build full deck…")
            };
            let (root, course) = (self.root.to_string(), self.course.to_string());
            let press = move |s: &mut State, _: &mut Tx| s.open_build_full(&root, &course, kind);
            header = header.child(button(t, "build-full", caption, Tone::Ghost, true, press));
        }
        header = header.child(self.voice_prompt());
        if let Some(scope) = scope_label(self.rows.as_deref().unwrap_or(&[]), &self.ticked) {
            header = header
                .child(label("Studying", 12.0, 400.0, t.muted_foreground))
                .child(chip(
                    t,
                    "scope-chip",
                    format!("{scope} ×"),
                    true,
                    self.clear(),
                ));
        }
        header
    }

    fn column(&self, in_sheet: bool, tray: bool) -> El {
        let t = self.theme;
        let (root, course) = (self.root.to_string(), self.course.to_string());
        let viewer = self.state.read_is_viewer(self.root);
        let add = button(
            t,
            "add-files",
            if self.state.adding_files {
                "Adding…"
            } else {
                "+ Add files"
            },
            Tone::Outline,
            !viewer && !self.state.adding_files,
            move |s, tx| s.pick_files(&root, &course, tx),
        );
        let title = label(course_display_name(self.course), 18.0, 600.0, t.foreground);
        let rows = self.rows.as_deref().unwrap_or(&[]);
        let filter = self.state.lecture_filter(self.root, self.course);
        let mut chips = row().gap(6.0).flex_wrap();
        for each in LectureFilter::ALL {
            let (root, course) = (self.root.to_string(), self.course.to_string());
            let caption = format!("{} {}", each.label(), count_lectures(rows, each));
            let key = format!("lecture-filter-{}", each.label().to_lowercase());
            chips = chips.child(chip(t, key, caption, each == filter, move |s| {
                s.set_lecture_filter(&root, &course, each)
            }));
        }
        let head = col()
            .px(14.0)
            .pt(16.0)
            .pb(10.0)
            .gap(10.0)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(title.truncate().w(0.0).grow(1.0))
                    .child(add),
            )
            .child(chips);
        let on = *self.tab == ClassTab::Overview;
        let about = match self.state.exam_date(self.root, self.course) {
            Some(date) => format!(
                "Course map · study plan · exam {}",
                format_exam_date(&date.to_string())
            ),
            None => "Course map · study plan".into(),
        };
        let ink = if on { t.foreground } else { t.muted_foreground };
        let mut list = col()
            .key(if in_sheet {
                "lecture-column-sheet"
            } else {
                "lecture-column"
            })
            .w(LECTURE_COLUMN_WIDTH)
            .h_full()
            .fill(t.background)
            .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
            .scroll(ScrollSpec::default())
            .child(head)
            .child(self.eyebrow("Overview"))
            .child(
                self.line("overview-row", on)
                    .on_press(self.open(ClassTab::Overview))
                    .child(label(about, 13.0, 400.0, ink).truncate().w(0.0).grow(1.0))
                    .child(icon(&icons::CHEVRON_RIGHT, 13.0).color(t.faint_foreground)),
            );
        if self.rows.is_none() {
            let wait = label("Loading lectures…", 13.0, 400.0, t.muted_foreground);
            list = list.child(row().px(14.0).pt(12.0).child(wait));
        }
        for group in filter_lectures(rows, filter) {
            list = list.child(self.eyebrow(&group.unit));
            for lecture in &group.lectures {
                list = list.child(self.lecture(lecture, viewer));
            }
        }
        if tray {
            list = list.pb(TRAY_ROOM);
        }
        list
    }

    fn eyebrow(&self, caption: &str) -> El {
        let words = label(caption, 11.0, 600.0, self.theme.faint_foreground);
        row().px(14.0).pt(12.0).pb(2.0).child(words)
    }

    fn line(&self, key: impl Into<String>, on: bool) -> El {
        let t = self.theme;
        row()
            .key(key.into())
            .w_full()
            .px(14.0)
            .py(8.0)
            .gap(10.0)
            .items_center()
            .fill(if on { t.selected } else { t.background })
            .hover(t.muted)
            .cursor(Cursor::Pointer)
            .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
    }

    fn lecture(&self, lecture: &LectureRow, viewer: bool) -> El {
        let t = self.theme;
        let slug = digest_slug_from_path(&lecture.digest);
        let active = matches!(self.tab, ClassTab::Read { digest: Some(d), .. }
            if to_course_digest(self.course, d) == lecture.digest);
        let (root, course) = (self.root.to_string(), self.course.to_string());
        let digest = lecture.digest.clone();
        let tick = checkbox(
            t,
            format!("lecture-tick-{slug}"),
            self.ticked.contains(&lecture.digest),
            move |s| s.toggle_ticked(&root, &course, &digest),
        );
        let weight = if active { 600.0 } else { 400.0 };
        let title = label(lecture.title.clone(), 13.0, weight, t.foreground);
        let mut line = self
            .line(format!("lecture-row-{slug}"), active)
            .on_press(self.open(ClassTab::Read {
                digest: Some(lecture.digest.clone()),
                heading: None,
                search: None,
            }))
            .child(tick)
            .child(title.truncate().w(0.0).grow(1.0));
        if let Some((caption, fill, ink)) = self.badge(lecture) {
            line = line.child(tag(caption, fill, ink));
        }
        if viewer {
            return line;
        }
        if self.state.workspace.row_menu.as_ref() == Some(&lecture.digest) {
            let (root, course) = (self.root.to_string(), self.course.to_string());
            let (digest, title) = (lecture.digest.clone(), lecture.title.clone());
            let key = format!("lecture-rename-{slug}");
            return line.child(button(
                t,
                key,
                "Rename",
                Tone::Outline,
                true,
                move |s, _| s.open_rename(&root, &course, &digest, &title),
            ));
        }
        let digest = lecture.digest.clone();
        line.child(
            row()
                .key(format!("lecture-menu-{slug}"))
                .size(20.0, 20.0)
                .center()
                .radius(RADIUS_MD)
                .hover(t.selected)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| s.workspace.row_menu = Some(digest.clone()))
                .child(icon(&icons::MORE, 14.0).color(t.muted_foreground)),
        )
    }

    fn badge(&self, lecture: &LectureRow) -> Option<(String, rune::Color, rune::Color)> {
        let t = self.theme;
        let weak = (t.destructive_surface, t.destructive);
        let plain = (t.muted, t.muted_foreground);
        let (caption, (fill, ink)) = match &lecture.badge {
            Some(LectureBadge::Mastery {
                percent,
                weak: true,
            }) => (format!("{percent}%"), weak),
            Some(LectureBadge::Mastery { percent, .. }) if *percent >= GOOD_MASTERY => {
                (format!("{percent}%"), (t.accent, t.accent_foreground))
            }
            Some(LectureBadge::Mastery { percent, .. }) => (format!("{percent}%"), plain),
            _ if lecture.weak => ("Weak".into(), weak),
            Some(LectureBadge::New) => ("New".into(), plain),
            Some(LectureBadge::Unread) => ("Unread".into(), plain),
            None => return None,
        };
        Some((caption, fill, ink))
    }

    fn tray(&self) -> El {
        let t = self.theme;
        let n = self.ticked.len();
        let go = |key: &str, caption: &str, tone: Tone, tab: ClassTab| {
            let open = self.open(tab);
            button(t, key, caption, tone, true, move |s, _| open(s))
        };
        let (root, course) = (self.root.to_string(), self.course.to_string());
        let ask = move |s: &mut State, _: &mut Tx| s.open_class_ask(&root, &course);
        let clear = label("Clear", 13.0, 400.0, t.text_inverse).opacity(0.7);
        let bar = row()
            .key("selection-tray")
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .items_center()
            .radius(RADIUS_LG)
            .fill(t.surface_inverse)
            .child(label(
                format!("{} selected", lectures(n)),
                13.0,
                600.0,
                t.text_inverse,
            ))
            .child(go("tray-cards", "Flashcards", Tone::Primary, cards()))
            .child(go(
                "tray-quiz",
                "Quiz me",
                Tone::Outline,
                ClassTab::Quiz { question: None },
            ))
            .child(button(
                t,
                "tray-ask",
                "Ask about these",
                Tone::Outline,
                true,
                ask,
            ))
            .child(go(
                "tray-map",
                "Show on map",
                Tone::Outline,
                ClassTab::Map { concept: None },
            ))
            .child(
                row()
                    .key("tray-clear")
                    .h(29.0)
                    .px(10.0)
                    .items_center()
                    .radius(RADIUS_PILL)
                    .cursor(Cursor::Pointer)
                    .on_press(self.clear())
                    .child(clear),
            );
        // the full-size layer has no handler, so presses beside the tray reach the page
        col()
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .justify_end()
            .items_center()
            .pb(35.0)
            .child(bar)
    }
}

fn cards() -> ClassTab {
    ClassTab::Cards {
        card: None,
        new_deck: false,
    }
}

pub fn lectures(n: usize) -> String {
    format!("{n} {}", if n == 1 { "lecture" } else { "lectures" })
}
