//! Export functions.
//!
//! `anki` reads `<root>/<course>/study/flashcards.json` and writes `<dir>/anki-export.tsv`
//! atomically (temp file + rename), replacing an existing file or symlink at the destination.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{call, paths, ANKI};
use crate::error::ApiError;
use crate::library_paths::resolve_in_root;
use crate::Core;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnkiArgs {
    pub root: String,
    pub course: String,
    pub dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnkiExport {
    pub path: PathBuf,
    pub count: usize,
}

fn sanitize_field(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
}

fn format_tags(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.as_str().to_string()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Export a class's flashcards as an Anki-importable TSV (`<dir>/anki-export.tsv`).
///
/// Format: one line per card, `front\tback\ttags` (tabs, carriage returns and newlines inside a
/// field become spaces), lines joined by `\n`, UTF-8. Viewers can export; `dir` must be an
/// absolute path (not checked against the library root). Writes to a temporary file in `dir` and
/// renames it over `anki-export.tsv`, replacing an existing file or symlink without following it.
pub fn anki(core: &Core, args: AnkiArgs) -> Result<AnkiExport, ApiError> {
    call(core, &ANKI, args, |_core, args| {
        paths::course(&args.course)?;
        if args.dir.is_empty() || args.dir.contains('\0') || !Path::new(&args.dir).is_absolute() {
            return Err(ApiError::invalid("Export folder must be an absolute path."));
        }
        let root = paths::existing_library(&args.root)?;

        let deck_path =
            match resolve_in_root(&root, format!("{}/study/flashcards.json", args.course)) {
                Ok(p) if p.is_file() => p,
                Ok(_) => return Err(ApiError::invalid("This class has no cards to export.")),
                Err(e) if e.kind == crate::ErrorKind::NotFound => {
                    return Err(ApiError::invalid("This class has no cards to export."))
                }
                Err(e) => return Err(e),
            };

        let raw = fs::read_to_string(&deck_path).map_err(|e| ApiError::io(e.to_string()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| ApiError::io(format!("invalid flashcards.json: {e}")))?;
        let cards = parsed
            .get("cards")
            .and_then(Value::as_array)
            .filter(|cards| !cards.is_empty())
            .ok_or_else(|| ApiError::invalid("This class has no cards to export."))?;

        let mut lines = Vec::with_capacity(cards.len());
        for card in cards {
            let front = card
                .get("front")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let back = card.get("back").and_then(Value::as_str).unwrap_or_default();
            let tags = format_tags(card.get("tags"));
            lines.push(format!(
                "{}\t{}\t{}",
                sanitize_field(front),
                sanitize_field(back),
                sanitize_field(&tags),
            ));
        }
        let body = lines.join("\n");

        let dir = Path::new(&args.dir);
        let dest = dir.join("anki-export.tsv");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut tmp_path = None;
        let mut file = None;
        for _ in 0..32 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".anki-export.{stamp}.{seq}.tmp"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    tmp_path = Some(candidate);
                    file = Some(f);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(ApiError::io(e.to_string())),
            }
        }
        let (tmp_path, mut file) = match (tmp_path, file) {
            (Some(p), Some(f)) => (p, f),
            _ => {
                return Err(ApiError::io(
                    "Could not create temporary file for Anki export.",
                ))
            }
        };

        let write_result = file
            .write_all(body.as_bytes())
            .and_then(|()| file.flush())
            .and_then(|()| {
                drop(file);
                fs::rename(&tmp_path, &dest)
            });
        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(ApiError::io(e.to_string()));
        }

        Ok(AnkiExport {
            path: dest,
            count: lines.len(),
        })
    })
}
