//! The activity-log line of each worker event, ported from `desktop/src/domain/worker-events.ts`.

use arbor_core::events::WorkerEvent;

use crate::review::format_ranges;

fn kind_line(kind: &Option<String>) -> Option<&'static str> {
    match kind.as_deref() {
        Some("rate_limited") => {
            Some("The provider is rate limited (HTTP 429). Wait and try again.")
        }
        Some("quota") => Some("The provider usage limit was reached. Wait and try again."),
        _ => None,
    }
}

/// The message to show: a provider limit is said in plain words in place of the provider's own.
fn message<'a>(message: &'a Option<String>, kind: &Option<String>) -> &'a str {
    kind_line(kind).unwrap_or_else(|| message.as_deref().unwrap_or(""))
}

pub fn format_worker_event(ev: &WorkerEvent) -> String {
    use WorkerEvent as E;
    let s = |v: &Option<String>| v.clone().unwrap_or_default();
    let n = |v: &Option<u64>| v.unwrap_or(0);
    let count = |v: &Option<Vec<String>>| v.as_ref().map_or(0, Vec::len);
    let skill = |v: &Option<String>| v.clone().unwrap_or_else(|| "skill".into());
    match ev {
        E::RunStarted { model_id, .. } => format!("Run started (model {})", s(model_id)),
        E::Planned { total, .. } => format!("Planned {} source(s)", n(total)),
        E::NothingToProcess {
            already_digested, ..
        } => match already_digested.as_ref().filter(|d| !d.is_empty()) {
            Some(done) => format!(
                "Nothing to process: {} were already digested",
                done.join(", ")
            ),
            None => "Nothing to process. Files that wait for your choice, if any, are in the update review.".into(),
        },
        E::SkippedAlreadyDigested { paths, .. } => format!(
            "Skipped (already digested): {}",
            paths.as_deref().unwrap_or_default().join(", ")
        ),
        E::CommitPaths { paths, .. } => format!("Committing {} file(s)", count(paths)),
        E::SyncDeferred { message, .. } => message
            .clone()
            .unwrap_or_else(|| "Sync will run when this library's jobs finish.".into()),
        E::CourseStarted {
            course_dir,
            sources,
            ..
        } => format!("■ {} ({} source(s))", s(course_dir), n(sources)),
        E::CourseDone {
            course_dir,
            digests,
            ..
        } => format!("  {}: {} new digest(s)", s(course_dir), n(digests)),
        E::SourceStarted { source, ranges, .. } => {
            let ranges = format_ranges(ranges.as_deref().unwrap_or_default());
            let pages = if ranges.is_empty() { "all" } else { &ranges };
            format!("  • {} pages {pages}", s(source))
        }
        E::SourceDone { digest, .. } => format!("    ✓ {}", s(digest)),
        E::SourceFailed {
            source,
            message: m,
            kind,
            ..
        } => format!("    ✗ {}: {}", s(source), message(m, kind)),
        E::SourceDeleted { source, .. } => format!("    removed {}", s(source)),
        E::CourseSynthesisStarted { digest_count, .. } => format!(
            "  Synthesizing course.md from {} digest(s)…",
            n(digest_count)
        ),
        E::CourseSynthesisDone { .. } => "  ✓ course.md updated".into(),
        E::CourseSynthesisFailed {
            message: m, kind, ..
        } => format!("  ✗ course.md not updated: {}", message(m, kind)),
        E::Stage {
            stage,
            status,
            detail,
            ..
        } => {
            let detail = detail
                .as_ref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            format!("   {}: {}{detail}", s(stage), s(status))
        }
        E::Warning { message, .. } => format!("   ⚠ {}", s(message)),
        E::Cancelled { .. } => "Cancelled.".into(),
        E::Committed {
            commit, courses, ..
        } => format!(
            "Committed {}: {}",
            s(commit),
            courses.as_deref().unwrap_or_default().join(", ")
        ),
        E::SyncDone { action, commit, .. } => {
            let commit = commit
                .as_ref()
                .filter(|c| !c.is_empty())
                .map(|c| format!(": {c}"))
                .unwrap_or_default();
            format!("Synced ({}){commit}", action.as_deref().unwrap_or("ok"))
        }
        E::SyncConflict { message, .. } => format!("Sync conflict: {}", s(message)),
        E::RunDone {
            processed,
            failed,
            skipped,
            ..
        } => format!(
            "Done. processed={} failed={} skipped={}",
            n(processed),
            n(failed),
            n(skipped)
        ),
        E::AuthFailed { reason, .. } => format!("Provider is not authenticated: {}", s(reason)),
        E::Error {
            message: m, kind, ..
        } => format!("Error: {}", message(m, kind)),
        E::SkillStarted { skill: k, .. } => format!("Study {} started", skill(k)),
        E::SkillProgress {
            skill: k,
            attempt,
            attempts,
            message,
            ..
        } => {
            let of = |v: &Option<u64>| v.map_or("?".into(), |v| v.to_string());
            let tail = message
                .as_ref()
                .filter(|m| !m.is_empty())
                .map(|m| format!(": {m}"))
                .unwrap_or_default();
            format!("Study {} retry {}/{}{tail}", skill(k), of(attempt), of(attempts))
        }
        E::SkillDone { skill: k, file, .. } => format!(
            "Study {} wrote {}",
            skill(k),
            file.as_deref().unwrap_or("artifact")
        ),
        E::SkillFailed {
            skill: k,
            message: m,
            kind,
            ..
        } => match message(m, kind) {
            "" => format!("Study {} failed", skill(k)),
            text => format!("Study {} failed: {text}", skill(k)),
        },
        E::SkillStaleSkipped { skill: k, .. } => format!("Study {} unchanged", skill(k)),
        E::CitationFailed {
            path, id, reason, ..
        } => format!(
            "Citation failed {} {}: {}",
            path.as_deref().unwrap_or("artifact"),
            s(id),
            s(reason)
        ),
        E::WorkerExit { .. } => "Worker exited".into(),
        other => match other.raw_line() {
            Some(line) => line,
            None => typed_line(other),
        },
    }
}

/// The type of an event with no wording of its own, as the worker spells it, and its message.
fn typed_line(ev: &WorkerEvent) -> String {
    let debug = format!("{ev:?}");
    let variant = debug.split([' ', '(']).next().unwrap_or_default();
    let mut name = String::new();
    for c in variant.chars() {
        if c.is_uppercase() && !name.is_empty() {
            name.push('_');
        }
        name.extend(c.to_lowercase());
    }
    match ev {
        WorkerEvent::ChunkFailed {
            message: m, kind, ..
        }
        | WorkerEvent::SynthesisFailed {
            message: m, kind, ..
        } => format!("{name}: {}", message(m, kind)),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(value: serde_json::Value) -> String {
        format_worker_event(&WorkerEvent::from_value(value))
    }

    #[test]
    fn worker_events_read_as_lines_not_as_debug_output() {
        assert_eq!(
            line(json!({"type": "planned", "total": 2})),
            "Planned 2 source(s)"
        );
        assert_eq!(
            line(json!({"type": "source_started", "source": "a.pdf", "ranges": [[1, 3], [8, 8]]})),
            "  • a.pdf pages 1-3, 8"
        );
        assert_eq!(
            line(json!({"type": "source_started", "source": "a.pdf"})),
            "  • a.pdf pages all"
        );
        assert_eq!(
            line(json!({"type": "chunk_failed", "message": "no"})),
            "chunk_failed: no"
        );
    }

    #[test]
    fn a_provider_limit_replaces_the_provider_s_own_words() {
        assert_eq!(
            line(json!({"type": "error", "message": "429 {..}", "kind": "rate_limited"})),
            "Error: The provider is rate limited (HTTP 429). Wait and try again."
        );
    }
}
