//! Application route model (RFC I10, D7: no browser history stack) and search-hit navigation
//! target resolution (ported from `desktop/src/domain/search-hit.ts`).

use arbor_core::api::chat::ChatFocus;
use arbor_core::search::SearchHit;

#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Route {
    #[default]
    Today,
    Welcome {
        add_class: bool,
        root: Option<String>,
    },
    Ask(AskParams),
    Jobs {
        job: Option<String>,
    },
    Settings(SettingsPage),
    Class {
        root: String,
        course: String,
        tab: ClassTab,
        tick: Vec<String>,
    },
}

/// What an Ask opens with: the newest chat when nothing is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AskParams {
    pub mode: Option<ChatMode>,
    /// A first message, sent on arrival.
    pub prompt: Option<String>,
    pub thread: Option<String>,
    /// The passage "Ask about this" carries; it goes with the next message only.
    pub focus: Option<ChatFocus>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsPage {
    #[default]
    General,
    Provider,
    Library,
    Sync,
    Shortcuts,
}

impl SettingsPage {
    pub const ALL: [Self; 5] = [
        Self::General,
        Self::Provider,
        Self::Library,
        Self::Sync,
        Self::Shortcuts,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Provider => "Provider",
            Self::Library => "Library",
            Self::Sync => "Sync",
            Self::Shortcuts => "Shortcuts",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassTab {
    Overview,
    Read {
        digest: Option<String>,
        heading: Option<String>,
        search: Option<String>,
    },
    Cards {
        card: Option<String>,
        new_deck: bool,
    },
    Quiz {
        question: Option<String>,
    },
    Map {
        concept: Option<String>,
    },
    Ask(AskParams),
}

impl ClassTab {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Read { .. } => "Read",
            Self::Cards { .. } => "Cards",
            Self::Quiz { .. } => "Quiz",
            Self::Map { .. } => "Map",
            Self::Ask(_) => "Ask",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatMode {
    #[default]
    Ask,
    Explain,
}

impl ChatMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Explain => "explain",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Explain => "Explain",
        }
    }

    pub fn parse(mode: &str) -> Option<Self> {
        match mode {
            "ask" => Some(Self::Ask),
            "explain" => Some(Self::Explain),
            _ => None,
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::Ask => Self::Explain,
            Self::Explain => Self::Ask,
        }
    }
}

/// Destination resolved from clicking or pressing Enter on a search hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTarget {
    pub route: Route,
    /// Present when the hit kind has no direct item destination, matching desktop's
    /// "Opened <course>" info toast.
    pub fallback_toast: Option<String>,
}

/// Resolves a `SearchHit` + its owning library `root` into the target `Route` (U2.26).
pub fn search_hit_target(root: &str, hit: &SearchHit, query: &str) -> SearchTarget {
    let course = hit.course.clone();
    let trimmed = query.trim();
    let search = (!trimmed.is_empty()).then(|| trimmed.to_string());
    match hit.kind.as_str() {
        "digest" => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course,
                tab: ClassTab::Read {
                    digest: Some(hit.path.clone()),
                    heading: None,
                    search,
                },
                tick: Vec::new(),
            },
            fallback_toast: None,
        },
        "card" => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course,
                tab: ClassTab::Cards {
                    card: hit.item_id.clone(),
                    new_deck: false,
                },
                tick: Vec::new(),
            },
            fallback_toast: None,
        },
        "question" => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course,
                tab: ClassTab::Quiz {
                    question: hit.item_id.clone(),
                },
                tick: Vec::new(),
            },
            fallback_toast: None,
        },
        "concept" => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course,
                tab: ClassTab::Map {
                    concept: hit.item_id.clone(),
                },
                tick: Vec::new(),
            },
            fallback_toast: None,
        },
        "overview" => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course,
                tab: ClassTab::Overview,
                tick: Vec::new(),
            },
            fallback_toast: None,
        },
        _ => SearchTarget {
            route: Route::Class {
                root: root.to_string(),
                course: course.clone(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            },
            fallback_toast: Some(format!("Opened {course}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(kind: &str, path: &str, item_id: Option<&str>) -> SearchHit {
        SearchHit {
            course: "Bio 101".into(),
            path: path.into(),
            kind: kind.into(),
            title: "Cell".into(),
            snippet: "mitochondria".into(),
            page_range: None,
            source_path: None,
            item_id: item_id.map(str::to_string),
        }
    }

    #[test]
    fn search_hit_targets_match_desktop_routes() {
        let t = search_hit_target(
            "/lib",
            &hit("digest", "Bio 101/digests/ch1.md", None),
            "cell",
        );
        assert_eq!(
            t.route,
            Route::Class {
                root: "/lib".into(),
                course: "Bio 101".into(),
                tab: ClassTab::Read {
                    digest: Some("Bio 101/digests/ch1.md".into()),
                    heading: None,
                    search: Some("cell".into()),
                },
                tick: Vec::new(),
            }
        );
        assert!(t.fallback_toast.is_none());

        let t = search_hit_target(
            "/lib",
            &hit("card", "Bio 101/study/cards.json#c1", Some("c1")),
            "cell",
        );
        assert_eq!(
            t.route,
            Route::Class {
                root: "/lib".into(),
                course: "Bio 101".into(),
                tab: ClassTab::Cards {
                    card: Some("c1".into()),
                    new_deck: false,
                },
                tick: Vec::new(),
            }
        );

        let t = search_hit_target(
            "/lib",
            &hit("concept", "Bio 101/study/concepts.json#k1", Some("k1")),
            "cell",
        );
        assert_eq!(
            t.route,
            Route::Class {
                root: "/lib".into(),
                course: "Bio 101".into(),
                tab: ClassTab::Map {
                    concept: Some("k1".into()),
                },
                tick: Vec::new(),
            }
        );

        let t = search_hit_target("/lib", &hit("other", "Bio 101/misc.md", None), "cell");
        assert_eq!(
            t.route,
            Route::Class {
                root: "/lib".into(),
                course: "Bio 101".into(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            }
        );
        assert_eq!(t.fallback_toast.as_deref(), Some("Opened Bio 101"));
    }
}
