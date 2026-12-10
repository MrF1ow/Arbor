from __future__ import annotations

import json
import os
import sys
import threading
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable, Iterable

from arbor_worker.cache import ensure_gitignored
from arbor_worker.gitstate import git_user_dirname
from arbor_worker.machine import machine_id
from arbor_worker.schemas.study.digest import normalize_study_digest

_RESERVED_COURSE_NAMES = frozenset({"local", "chat"})

DEFAULT_EASE = 2.5
SCHEMA_VERSION = 1
WRONG_RETRY_MINUTES = 10
APPLIED_WRITE_IDS_MAX = 500
MASTERED_INTERVAL_DAYS = 21


class StudyProgressError(Exception):
    """Corrupt progress file or invalid stored document."""


def validate_course_name(course: str) -> None:
    if not course or course in (".", "..") or "/" in course or "\\" in course:
        raise ValueError(f"invalid course name: {course!r}")
    if course.casefold() in _RESERVED_COURSE_NAMES:
        raise ValueError(
            f'invalid course name: {course!r} is a reserved name. '
            "Choose a different class name."
        )


def history_file_path(root: Path, course: str, mid: str) -> Path:
    validate_course_name(course)
    if not mid:
        raise ValueError("machine id must be non-empty")
    dirname = git_user_dirname(root)
    return root / ".arbor" / "users" / dirname / course / "history" / f"{mid}.jsonl"


def history_rel_path(root: Path, course: str) -> Path:
    mid = machine_id(root)
    return history_file_path(root, course, mid).relative_to(root)


def _format_history_ts(clock: datetime) -> str:
    return clock.astimezone(timezone.utc).replace(microsecond=0).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def _history_write_ids_in_file(path: Path) -> set[str]:
    if not path.is_file():
        return set()
    ids: set[str] = set()
    # History syncs from other machines; a torn multibyte tail must not stop
    # every grade, so undecodable bytes become U+FFFD and that line is skipped.
    text = path.read_text(encoding="utf-8", errors="replace")
    for line in text.splitlines():
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(row, dict):
            continue
        wid = row.get("write_id")
        if isinstance(wid, str) and wid:
            ids.add(wid)
    return ids


def _history_write_ids_for_course(root: Path, course: str) -> set[str]:
    validate_course_name(course)
    history_dir = (
        root / ".arbor" / "users" / git_user_dirname(root) / course / "history"
    )
    if not history_dir.is_dir():
        return set()
    ids: set[str] = set()
    for path in sorted(history_dir.glob("*.jsonl")):
        ids |= _history_write_ids_in_file(path)
    return ids


def _source_fields(entry: dict[str, Any]) -> tuple[str | None, str | None]:
    source = entry.get("source")
    if not isinstance(source, dict):
        return None, None
    digest = source.get("digest")
    digest_out = str(digest) if isinstance(digest, str) and digest.strip() else None
    heading = source.get("heading")
    if heading is not None and not isinstance(heading, str):
        heading = None
    heading_out = heading_key(heading)
    return digest_out, heading_out


def _append_history_row(path: Path, row: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    line = json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n"
    with open(path, "a+b") as fh:
        # A torn earlier append (no trailing newline) must not swallow this line.
        fh.seek(0, os.SEEK_END)
        if fh.tell() > 0:
            fh.seek(-1, os.SEEK_END)
            if fh.read(1) != b"\n":
                line = "\n" + line
        fh.write(line.encode("utf-8"))


def _append_history_line(
    root: Path,
    course: str,
    *,
    kind: str,
    entry_id: str,
    result: str,
    entry: dict[str, Any],
    clock: datetime,
    write_id: str | None,
) -> None:
    mid = machine_id(root)
    path = history_file_path(root, course, mid)
    if write_id and write_id in _history_write_ids_for_course(root, course):
        return
    digest, heading = _source_fields(entry)
    row = {
        "ts": _format_history_ts(clock),
        "kind": kind,
        "id": entry_id,
        "result": result,
        "digest": digest,
        "heading": heading,
        "write_id": write_id,
    }
    _append_history_row(path, row)


LECTURE_RESET_KIND = "lecture_reset"


def reset_lecture_history(
    root: Path,
    course: str,
    digest: str,
    *,
    now: datetime | None = None,
    card_ids: Iterable[str] = (),
    question_ids: Iterable[str] = (),
) -> None:
    """Append `{ts, kind: "lecture_reset", digest}` to this machine's history file.

    Replace uses it to take a lecture's old grades out of the stats without rewriting any
    history file: history files are one per machine and append-only so that sync never
    conflicts (RFC D4, Q53). `study_progress_stats` ignores a lecture's grade rows that
    are older, by `ts`, than its latest reset, whichever machine's file holds them.

    A grade row from before digests were recorded has `digest: null` and would never match
    the lecture, so the row also lists the ids of the cards and questions the Replace removed
    (`cards`, `questions`; left out when empty) and the stats hide an older grade of those ids.

    The same lists are the record of what a Replace removed: another user's progress file keeps
    entries for those ids, and the readers of weak topics, digest stats and recommendations
    find the lists in every user's history (`_load_replaced_items`) and skip those entries, while
    an entry for an item that only left the deck in a plain regenerate still counts (C58, C71).
    """
    validate_course_name(course)
    clock = now or parse_utc_now(None)
    path = history_file_path(root, course, machine_id(root))
    row: dict[str, Any] = {
        "ts": _format_history_ts(clock),
        "kind": LECTURE_RESET_KIND,
        "digest": digest_key(digest),
    }
    for field_name, ids in (("cards", card_ids), ("questions", question_ids)):
        unique = list(dict.fromkeys(ids))
        if unique:
            row[field_name] = unique
    _append_history_row(path, row)


def legacy_v41_progress_path(root: Path, course: str) -> Path:
    validate_course_name(course)
    return root / course / "study" / "progress.json"


def progress_path(root: Path, course: str) -> Path:
    validate_course_name(course)
    dirname = git_user_dirname(root)
    return root / ".arbor" / "users" / dirname / course / "progress.json"


def _migrate_v41_progress_unlocked(root: Path, course: str) -> None:
    new_path = progress_path(root, course)
    if new_path.is_file():
        return
    legacy = legacy_v41_progress_path(root, course)
    if not legacy.is_file():
        return
    new_path.parent.mkdir(parents=True, exist_ok=True)
    new_path.write_bytes(legacy.read_bytes())
    bak_path = legacy.parent / "progress.json.bak"
    if not bak_path.is_file():
        legacy.rename(bak_path)
    else:
        legacy.unlink()


def migrate_v41_progress(root: Path, course: str) -> None:
    validate_course_name(course)
    with progress_lock(root, course):
        _migrate_v41_progress_unlocked(root, course)


def legacy_flashcards_path(root: Path, course: str) -> Path:
    return root / ".arbor" / "progress" / f"{course}.flashcards.json"


def legacy_quiz_path(root: Path, course: str) -> Path:
    return root / ".arbor" / "progress" / f"{course}.quiz.json"


def parse_utc_now(raw: str | None) -> datetime:
    if raw is None:
        return datetime.now(timezone.utc).replace(microsecond=0)
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    dt = datetime.fromisoformat(text)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).replace(microsecond=0)


def format_due_at(dt: datetime) -> str:
    return dt.astimezone(timezone.utc).replace(microsecond=0).strftime("%Y-%m-%dT%H:%M:%SZ")


def digest_key(digest: str) -> str:
    normalized = digest.replace("\\", "/")
    if "digests/" in normalized:
        idx = normalized.index("digests/")
        return normalized[idx:]
    return normalize_study_digest(digest)


def heading_key(heading: str | None) -> str | None:
    if heading is None:
        return None
    stripped = heading.strip()
    return stripped if stripped else None


def _empty_document(course: str) -> dict[str, Any]:
    return {
        "schema_version": SCHEMA_VERSION,
        "course": course,
        "cards": {},
        "questions": {},
    }


def _serialize_document(doc: dict[str, Any]) -> str:
    return json.dumps(doc, ensure_ascii=False, separators=(",", ":"), sort_keys=True) + "\n"


def _write_atomic(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(
        f".{path.name}.tmp-{os.getpid()}-{threading.get_ident()}-{uuid.uuid4().hex[:8]}"
    )
    try:
        tmp.write_text(content, encoding="utf-8")
        tmp.replace(path)
    finally:
        if tmp.exists():
            tmp.unlink(missing_ok=True)


def applied_writes_path(root: Path, course: str) -> Path:
    validate_course_name(course)
    if (root / ".git").is_dir():
        locks_dir = root / ".git" / "arbor-locks"
    else:
        locks_dir = root / ".arbor" / "locks"
        ensure_gitignored(root, ".arbor/locks")
    locks_dir.mkdir(parents=True, exist_ok=True)
    return locks_dir / f"applied-{course}.json"


def _load_applied_write_ids(path: Path) -> list[str]:
    if not path.is_file():
        return []
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return []
    if not isinstance(raw, list):
        return []
    out: list[str] = []
    for item in raw:
        if isinstance(item, str) and item:
            out.append(item)
    return out


def _record_applied_write_id(path: Path, write_id: str) -> None:
    ids = _load_applied_write_ids(path)
    if write_id not in ids:
        ids.append(write_id)
    if len(ids) > APPLIED_WRITE_IDS_MAX:
        ids = ids[-APPLIED_WRITE_IDS_MAX:]
    _write_atomic(path, json.dumps(ids) + "\n")


@contextmanager
def progress_lock(root: Path, course: str):
    validate_course_name(course)
    if os.name == "nt":
        yield
        return
    try:
        import fcntl
    except ImportError:
        yield
        return
    # Inside .git when possible: never tracked, so the library stays clean.
    if (root / ".git").is_dir():
        locks_dir = root / ".git" / "arbor-locks"
    else:
        locks_dir = root / ".arbor" / "locks"
        ensure_gitignored(root, ".arbor/locks")
    locks_dir.mkdir(parents=True, exist_ok=True)
    lock_path = locks_dir / f"progress-{course}.lock"
    with open(lock_path, "a+b") as handle:
        fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


def _load_legacy_counts(path: Path) -> dict[str, dict[str, int]] | None:
    if not path.is_file():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        print(f"skip invalid progress file {path}: {error}", file=sys.stderr)
        return None
    if not isinstance(raw, dict):
        print(f"skip invalid progress file {path}: expected object", file=sys.stderr)
        return None
    out: dict[str, dict[str, int]] = {}
    for card_id, entry in raw.items():
        if not isinstance(card_id, str) or not card_id:
            continue
        if not isinstance(entry, dict):
            continue
        seen = entry.get("seen", 0)
        correct = entry.get("correct", 0)
        wrong = entry.get("wrong", 0)
        if not all(isinstance(v, int) and v >= 0 for v in (seen, correct, wrong)):
            continue
        out[card_id] = {"seen": seen, "correct": correct, "wrong": wrong}
    return out


def _source_from_artifact(entry: dict[str, Any]) -> dict[str, Any] | None:
    source = entry.get("source")
    if not isinstance(source, dict):
        return None
    digest = source.get("digest")
    if not isinstance(digest, str) or not digest.strip():
        return None
    heading = source.get("heading")
    if heading is not None and not isinstance(heading, str):
        heading = None
    return {"digest": normalize_study_digest(digest), "heading": heading}


class _ItemSources(dict):
    """The source of each card of a deck, or each question of a quiz, by id.

    `replaced` holds the ids a Replace removed from that deck or quiz (`_load_replaced_items`),
    so `_entry_source` can tell an item a Replace took out from one a plain regenerate left
    out, wherever the sources come from.
    """

    replaced: frozenset[str] = frozenset()


def _load_artifact_sources(root: Path, course: str) -> tuple[dict[str, dict], dict[str, dict]]:
    replaced = _load_replaced_items(root, course)
    card_sources = _ItemSources()
    quiz_sources = _ItemSources()
    card_sources.replaced = replaced.cards
    quiz_sources.replaced = replaced.questions
    deck_path = root / course / "study" / "flashcards.json"
    if deck_path.is_file():
        try:
            deck = json.loads(deck_path.read_text(encoding="utf-8"))
            if isinstance(deck, dict) and deck.get("schema_version") == 1:
                for card in deck.get("cards") or []:
                    if isinstance(card, dict) and isinstance(card.get("id"), str) and card["id"]:
                        src = _source_from_artifact(card)
                        if src:
                            card_sources[card["id"]] = src
        except (OSError, json.JSONDecodeError):
            pass
    quiz_path = root / course / "study" / "quiz.json"
    if quiz_path.is_file():
        try:
            pack = json.loads(quiz_path.read_text(encoding="utf-8"))
            if isinstance(pack, dict) and pack.get("schema_version") == 1:
                for question in pack.get("questions") or []:
                    if (
                        isinstance(question, dict)
                        and isinstance(question.get("id"), str)
                        and question["id"]
                    ):
                        src = _source_from_artifact(question)
                        if src:
                            quiz_sources[question["id"]] = src
        except (OSError, json.JSONDecodeError):
            pass
    return card_sources, quiz_sources


def _build_from_legacy(root: Path, course: str) -> dict[str, Any] | None:
    if legacy_v41_progress_path(root, course).is_file():
        return None
    legacy_cards = _load_legacy_counts(legacy_flashcards_path(root, course))
    legacy_questions = _load_legacy_counts(legacy_quiz_path(root, course))
    if not legacy_cards and not legacy_questions:
        return None
    card_sources, quiz_sources = _load_artifact_sources(root, course)
    doc = _empty_document(course)
    for card_id, counts in (legacy_cards or {}).items():
        entry: dict[str, Any] = {
            "seen": counts["seen"],
            "correct": counts["correct"],
            "wrong": counts["wrong"],
            "due_at": None,
            "interval_days": 0,
            "ease": DEFAULT_EASE,
        }
        if card_id in card_sources:
            entry["source"] = card_sources[card_id]
        doc["cards"][card_id] = entry
    for question_id, counts in (legacy_questions or {}).items():
        entry = {
            "seen": counts["seen"],
            "correct": counts["correct"],
            "wrong": counts["wrong"],
        }
        if question_id in quiz_sources:
            entry["source"] = quiz_sources[question_id]
        doc["questions"][question_id] = entry
    return doc


def _validate_card_entry(card_id: str, entry: Any) -> dict[str, Any]:
    if not isinstance(entry, dict):
        raise StudyProgressError(f"invalid card entry for {card_id!r}")
    for key in ("seen", "correct", "wrong"):
        val = entry.get(key)
        if not isinstance(val, int) or val < 0:
            raise StudyProgressError(f"invalid card counts for {card_id!r}")
    due_at = entry.get("due_at")
    if due_at is not None and not isinstance(due_at, str):
        raise StudyProgressError(f"invalid due_at for {card_id!r}")
    if isinstance(due_at, str) and due_at.strip():
        try:
            parse_utc_now(due_at)
        except ValueError:
            raise StudyProgressError(f"invalid due_at for {card_id!r}") from None
    interval_days = entry.get("interval_days")
    if not isinstance(interval_days, (int, float)):
        raise StudyProgressError(f"invalid interval_days for {card_id!r}")
    ease = entry.get("ease")
    if not isinstance(ease, (int, float)):
        raise StudyProgressError(f"invalid ease for {card_id!r}")
    out: dict[str, Any] = {
        "seen": entry["seen"],
        "correct": entry["correct"],
        "wrong": entry["wrong"],
        "due_at": due_at,
        "interval_days": interval_days,
        "ease": ease,
    }
    source = entry.get("source")
    if source is not None:
        if not isinstance(source, dict):
            raise StudyProgressError(f"invalid source for {card_id!r}")
        digest = source.get("digest")
        if not isinstance(digest, str) or not digest.strip():
            raise StudyProgressError(f"invalid source digest for {card_id!r}")
        heading = source.get("heading")
        if heading is not None and not isinstance(heading, str):
            raise StudyProgressError(f"invalid source heading for {card_id!r}")
        out["source"] = {"digest": digest, "heading": heading}
    return out


def _validate_question_entry(question_id: str, entry: Any) -> dict[str, Any]:
    if not isinstance(entry, dict):
        raise StudyProgressError(f"invalid question entry for {question_id!r}")
    for key in ("seen", "correct", "wrong"):
        val = entry.get(key)
        if not isinstance(val, int) or val < 0:
            raise StudyProgressError(f"invalid question counts for {question_id!r}")
    out: dict[str, Any] = {
        "seen": entry["seen"],
        "correct": entry["correct"],
        "wrong": entry["wrong"],
    }
    source = entry.get("source")
    if source is not None:
        if not isinstance(source, dict):
            raise StudyProgressError(f"invalid source for {question_id!r}")
        digest = source.get("digest")
        if not isinstance(digest, str) or not digest.strip():
            raise StudyProgressError(f"invalid source digest for {question_id!r}")
        heading = source.get("heading")
        if heading is not None and not isinstance(heading, str):
            raise StudyProgressError(f"invalid source heading for {question_id!r}")
        out["source"] = {"digest": digest, "heading": heading}
    return out


def _validate_document(raw: Any, course: str) -> dict[str, Any]:
    if not isinstance(raw, dict):
        raise StudyProgressError("progress file must be a JSON object")
    if raw.get("schema_version") != SCHEMA_VERSION:
        raise StudyProgressError("unsupported schema_version")
    if raw.get("course") != course:
        raise StudyProgressError("course mismatch in progress file")
    cards_raw = raw.get("cards")
    questions_raw = raw.get("questions")
    if not isinstance(cards_raw, dict) or not isinstance(questions_raw, dict):
        raise StudyProgressError("cards and questions must be objects")
    cards: dict[str, Any] = {}
    for card_id, entry in cards_raw.items():
        if not isinstance(card_id, str) or not card_id:
            raise StudyProgressError("invalid card id")
        cards[card_id] = _validate_card_entry(card_id, entry)
    questions: dict[str, Any] = {}
    for question_id, entry in questions_raw.items():
        if not isinstance(question_id, str) or not question_id:
            raise StudyProgressError("invalid question id")
        questions[question_id] = _validate_question_entry(question_id, entry)
    return {
        "schema_version": SCHEMA_VERSION,
        "course": course,
        "cards": cards,
        "questions": questions,
    }


def _read_document(path: Path, course: str) -> dict[str, Any]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise StudyProgressError(f"cannot read progress file: {error}") from error
    return _validate_document(raw, course)


def _load_progress_document(root: Path, course: str) -> dict[str, Any]:
    with progress_lock(root, course):
        _migrate_v41_progress_unlocked(root, course)
        path = progress_path(root, course)
        if path.is_file():
            return _read_document(path, course)
        migrated = _build_from_legacy(root, course)
        if migrated is not None:
            _write_atomic(path, _serialize_document(migrated))
            return migrated
        return _empty_document(course)


def _ensure_document(
    root: Path,
    course: str,
    *,
    write_migration: bool,
) -> dict[str, Any]:
    _migrate_v41_progress_unlocked(root, course)
    path = progress_path(root, course)
    if path.is_file():
        return _read_document(path, course)
    migrated = _build_from_legacy(root, course)
    if migrated is None:
        return _empty_document(course)
    if write_migration:
        _write_atomic(path, _serialize_document(migrated))
    return migrated


def _lookup_card_source(root: Path, course: str, card_id: str) -> dict[str, Any] | None:
    deck_path = root / course / "study" / "flashcards.json"
    if not deck_path.is_file():
        return None
    try:
        deck = json.loads(deck_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(deck, dict) or deck.get("schema_version") != 1:
        return None
    for card in deck.get("cards") or []:
        if isinstance(card, dict) and card.get("id") == card_id:
            return _source_from_artifact(card)
    return None


def _lookup_question_source(root: Path, course: str, question_id: str) -> dict[str, Any] | None:
    quiz_path = root / course / "study" / "quiz.json"
    if not quiz_path.is_file():
        return None
    try:
        pack = json.loads(quiz_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(pack, dict) or pack.get("schema_version") != 1:
        return None
    for question in pack.get("questions") or []:
        if isinstance(question, dict) and question.get("id") == question_id:
            return _source_from_artifact(question)
    return None


class _MISSING:
    pass


def _apply_source(
    entry: dict[str, Any],
    *,
    digest: str | None,
    heading: str | None | type[_MISSING],
    lookup: Callable[[], dict[str, Any] | None],
) -> None:
    if digest is not None:
        resolved_heading: str | None
        if heading is not _MISSING:
            resolved_heading = None if heading == "" else heading
        else:
            prior = entry.get("source")
            if isinstance(prior, dict) and "heading" in prior:
                resolved_heading = prior.get("heading")
            else:
                looked = lookup()
                resolved_heading = looked.get("heading") if looked else None
        entry["source"] = {
            "digest": normalize_study_digest(digest),
            "heading": resolved_heading,
        }
        return
    if heading is not _MISSING:
        src = entry.get("source")
        if not isinstance(src, dict):
            looked = lookup()
            if looked is None:
                return
            src = dict(looked)
            entry["source"] = src
        src["heading"] = None if heading == "" else heading
        return
    if "source" not in entry:
        looked = lookup()
        if looked:
            entry["source"] = looked


def _default_card_entry() -> dict[str, Any]:
    return {
        "seen": 0,
        "correct": 0,
        "wrong": 0,
        "due_at": None,
        "interval_days": 0,
        "ease": DEFAULT_EASE,
    }


def _default_question_entry() -> dict[str, Any]:
    return {"seen": 0, "correct": 0, "wrong": 0}


def _parse_due_at(value: str | None) -> datetime | None:
    if value is None:
        return None
    return parse_utc_now(value)


def _card_is_due(entry: dict[str, Any] | None, now: datetime) -> bool:
    if entry is None:
        return True
    due_at = entry.get("due_at")
    if due_at is None:
        return True
    due = _parse_due_at(due_at)
    if due is None:
        return True
    return due <= now


def _load_deck_ids(root: Path, course: str) -> list[str]:
    deck_path = root / course / "study" / "flashcards.json"
    if not deck_path.is_file():
        return []
    try:
        deck = json.loads(deck_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return []
    if not isinstance(deck, dict) or deck.get("schema_version") != 1:
        return []
    ids: list[str] = []
    for card in deck.get("cards") or []:
        if isinstance(card, dict) and isinstance(card.get("id"), str) and card["id"]:
            ids.append(card["id"])
    return ids


def _recorded_digest_key(entry: dict[str, Any]) -> str | None:
    source = entry.get("source")
    if not isinstance(source, dict):
        return None
    digest = source.get("digest")
    if not isinstance(digest, str) or not digest.strip():
        return None
    return digest_key(digest)


def remove_lecture_progress(
    root: Path,
    course: str,
    digest: str,
    *,
    card_ids: Iterable[str],
    question_ids: Iterable[str],
) -> int:
    """Remove this user's progress for one lecture; returns how many entries went.

    Takes `progress_lock` itself; a caller that already holds it (Replace does, to keep the
    lock order) calls `remove_lecture_progress_unlocked`.
    """
    validate_course_name(course)
    with progress_lock(root, course):
        return remove_lecture_progress_unlocked(
            root, course, digest, card_ids=card_ids, question_ids=question_ids
        )


def _lecture_progress_ids(
    doc: dict[str, Any], key: str, card_ids: Iterable[str], question_ids: Iterable[str]
) -> dict[str, list[str]]:
    """The ids of `doc`'s entries that go with the lecture: those named, and those whose own
    recorded source is the lecture (a card removed earlier)."""
    gone = {"cards": set(card_ids), "questions": set(question_ids)}
    return {
        section: [
            entry_id
            for entry_id, entry in doc[section].items()
            if entry_id in ids or _recorded_digest_key(entry) == key
        ]
        for section, ids in gone.items()
    }


def lecture_removed_ids_unlocked(
    root: Path,
    course: str,
    digest: str,
    *,
    card_ids: Iterable[str],
    question_ids: Iterable[str],
) -> tuple[list[str], list[str]]:
    """Every card and question id a Replace of the lecture removes: the ids named, and the ids of
    this user's progress entries that go with the lecture, which can belong to cards that left
    the deck earlier. This is what the `lecture_reset` row records (see `reset_lecture_history`),
    so another user's readers skip their own entries for the same ids. Reads only; the caller
    holds `progress_lock(root, course)`."""
    validate_course_name(course)
    card_ids, question_ids = list(card_ids), list(question_ids)
    doc = _ensure_document(root, course, write_migration=False)
    found = _lecture_progress_ids(doc, digest_key(digest), card_ids, question_ids)
    return (
        list(dict.fromkeys([*card_ids, *found["cards"]])),
        list(dict.fromkeys([*question_ids, *found["questions"]])),
    )


def remove_lecture_progress_unlocked(
    root: Path,
    course: str,
    digest: str,
    *,
    card_ids: Iterable[str],
    question_ids: Iterable[str],
) -> int:
    """`remove_lecture_progress` for a caller that holds `progress_lock(root, course)`: the
    lock is a flock on a second descriptor, which blocks forever in the same process.

    An entry goes when its id is one of the lecture's removed cards or questions, or when
    its own recorded source is the lecture (a card removed earlier). Other users' progress
    files are never opened: they keep entries for cards that no longer exist, and readers
    skip the ones a Replace removed (RFC D4, D18). Nothing is written when nothing matches.
    """
    validate_course_name(course)
    doc = _ensure_document(root, course, write_migration=False)
    found = _lecture_progress_ids(doc, digest_key(digest), card_ids, question_ids)
    removed = 0
    for section, entry_ids in found.items():
        for entry_id in entry_ids:
            del doc[section][entry_id]
            removed += 1
    if removed:
        _write_atomic(progress_path(root, course), _serialize_document(doc))
    return removed


def assert_progress_readable(root: Path, course: str) -> None:
    """Raise StudyProgressError when this user's progress can't be read.

    That is the per-user file, or, while there is none, the pre-per-user file at
    `<class>/study/progress.json`, which the next read moves under the user's folder and
    then reads: found damaged only after the move, it would leave the move done.

    Reads only: no legacy migration, no lock. A command that is about to change progress
    calls it first, so a damaged file refuses the command before anything is written.
    """
    validate_course_name(course)
    path = progress_path(root, course)
    if path.is_file():
        _read_document(path, course)
        return
    legacy = legacy_v41_progress_path(root, course)
    if legacy.is_file():
        _read_document(legacy, course)


def study_progress_show(root: Path, course: str) -> dict[str, Any]:
    validate_course_name(course)
    return _load_progress_document(root, course)


def study_progress_grade(
    root: Path,
    course: str,
    card_id: str,
    result: str,
    *,
    now: datetime | None = None,
    digest: str | None = None,
    heading: str | None | type[_MISSING] = _MISSING,
    write_id: str | None = None,
) -> dict[str, Any]:
    validate_course_name(course)
    if not card_id:
        raise ValueError("card id must be non-empty")
    if result not in {"again", "wrong", "mastered"}:
        raise ValueError(f"invalid grade result: {result!r}")
    with progress_lock(root, course):
        applied_path = applied_writes_path(root, course)
        if write_id and write_id in _load_applied_write_ids(applied_path):
            # Already applied. The lock is held, so use the unlocked loader:
            # flock on a second fd in the same process would block forever.
            doc = _ensure_document(root, course, write_migration=True)
            clock = now or parse_utc_now(None)
            entry = doc["cards"].get(card_id)
            if entry is not None:
                _append_history_line(
                    root,
                    course,
                    kind="card",
                    entry_id=card_id,
                    result=result,
                    entry=entry,
                    clock=clock,
                    write_id=write_id,
                )
            return doc
        clock = now or parse_utc_now(None)
        doc = _ensure_document(root, course, write_migration=True)
        cards = doc["cards"]
        entry = cards.get(card_id)
        if entry is None:
            entry = _default_card_entry()
            cards[card_id] = entry
        _apply_source(
            entry,
            digest=digest,
            heading=heading,
            lookup=lambda: _lookup_card_source(root, course, card_id),
        )
        if result == "again":
            entry["seen"] += 1
        elif result == "wrong":
            entry["seen"] += 1
            entry["wrong"] += 1
            entry["interval_days"] = 0
            entry["due_at"] = format_due_at(clock + timedelta(minutes=WRONG_RETRY_MINUTES))
        else:
            entry["seen"] += 1
            entry["correct"] += 1
            ease = float(entry["ease"])
            interval = float(entry["interval_days"])
            if interval <= 0:
                interval = 1.0
            else:
                interval = interval * ease
                if interval < 1:
                    interval = 1.0
            entry["interval_days"] = interval
            entry["due_at"] = format_due_at(clock + timedelta(days=interval))
        _append_history_line(
            root,
            course,
            kind="card",
            entry_id=card_id,
            result=result,
            entry=cards[card_id],
            clock=clock,
            write_id=write_id,
        )
        path = progress_path(root, course)
        _write_atomic(path, _serialize_document(doc))
        if write_id:
            _record_applied_write_id(applied_path, write_id)
        return doc


def study_progress_quiz(
    root: Path,
    course: str,
    question_id: str,
    result: str,
    *,
    now: datetime | None = None,
    digest: str | None = None,
    heading: str | None | type[_MISSING] = _MISSING,
    write_id: str | None = None,
) -> dict[str, Any]:
    validate_course_name(course)
    if not question_id:
        raise ValueError("question id must be non-empty")
    if result not in {"correct", "wrong"}:
        raise ValueError(f"invalid quiz result: {result!r}")
    clock = now or parse_utc_now(None)
    with progress_lock(root, course):
        applied_path = applied_writes_path(root, course)
        if write_id and write_id in _load_applied_write_ids(applied_path):
            # Already applied. The lock is held, so use the unlocked loader:
            # flock on a second fd in the same process would block forever.
            doc = _ensure_document(root, course, write_migration=True)
            entry = doc["questions"].get(question_id)
            if entry is not None:
                _append_history_line(
                    root,
                    course,
                    kind="question",
                    entry_id=question_id,
                    result=result,
                    entry=entry,
                    clock=clock,
                    write_id=write_id,
                )
            return doc
        doc = _ensure_document(root, course, write_migration=True)
        questions = doc["questions"]
        entry = questions.get(question_id)
        if entry is None:
            entry = _default_question_entry()
            questions[question_id] = entry
        _apply_source(
            entry,
            digest=digest,
            heading=heading,
            lookup=lambda: _lookup_question_source(root, course, question_id),
        )
        entry["seen"] += 1
        if result == "correct":
            entry["correct"] += 1
        else:
            entry["wrong"] += 1
        _append_history_line(
            root,
            course,
            kind="question",
            entry_id=question_id,
            result=result,
            entry=questions[question_id],
            clock=clock,
            write_id=write_id,
        )
        path = progress_path(root, course)
        _write_atomic(path, _serialize_document(doc))
        if write_id:
            _record_applied_write_id(applied_path, write_id)
        return doc


def empty_quiz_week_totals() -> dict[str, int]:
    """Quiz accuracy accumulator for a single week (correct + total)."""
    return {"correct": 0, "total": 0}


def _empty_stats_bucket() -> dict[str, dict[str, int]]:
    return empty_quiz_week_totals()


def _stats_shell() -> dict[str, Any]:
    empty = _empty_stats_bucket()
    return {
        "quiz": {"this_week": dict(empty), "last_week": dict(empty)},
        "cards": {"this_week": dict(empty), "last_week": dict(empty)},
    }


def _history_in_week(ts: datetime, start: datetime, end: datetime) -> bool:
    return start < ts <= end


def _history_rows(
    history_dir: Path, *, only_kind: str | None = None
) -> list[tuple[datetime, dict[str, Any]]]:
    """Every readable history row of every machine, with its parsed `ts`; with `only_kind`,
    only the rows of that kind (a line without the word is not even parsed)."""
    rows: list[tuple[datetime, dict[str, Any]]] = []
    for path in sorted(history_dir.glob("*.jsonl")):
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        if only_kind is not None and only_kind not in text:
            continue
        for line in text.splitlines():
            if not line.strip() or (only_kind is not None and only_kind not in line):
                continue
            try:
                row = json.loads(line)
            except (ValueError, RecursionError):
                continue  # not JSON, or nested too deep to parse (C82)
            if not isinstance(row, dict) or (only_kind is not None and row.get("kind") != only_kind):
                continue
            ts_raw = row.get("ts")
            if not isinstance(ts_raw, str):
                continue
            try:
                ts = parse_utc_now(ts_raw)
            except (ValueError, OverflowError):
                continue  # not a time, or one out of range once made UTC (C82)
            rows.append((ts, row))
    return rows


_RESET_ID_FIELDS = (("cards", "card"), ("questions", "question"))  # reset-row field -> grade-row kind


@dataclass(frozen=True)
class _LectureResets:
    """The latest reset of each lecture and of each removed card or question, across every
    machine's file (Q53)."""

    by_digest: dict[str, datetime]
    by_id: dict[tuple[str, str], datetime]  # (grade-row kind, id) -> ts

    def hides(self, ts: datetime, row: dict[str, Any]) -> bool:
        """True when this grade row is older than a reset that covers it: by the lecture it
        names, or, for an old-format row with no digest, by the id of a card or question
        the reset removed."""
        digest = row.get("digest")
        if isinstance(digest, str) and digest.strip():
            reset_at = self.by_digest.get(digest_key(digest))
            if reset_at is not None and ts < reset_at:
                return True
        entry_id = row.get("id")
        if isinstance(entry_id, str) and isinstance(row.get("kind"), str):
            reset_at = self.by_id.get((row["kind"], entry_id))
            if reset_at is not None and ts < reset_at:
                return True
        return False


def _lecture_resets(rows: list[tuple[datetime, dict[str, Any]]]) -> _LectureResets:
    resets = _LectureResets({}, {})
    for ts, row in rows:
        digest = row.get("digest")
        if row.get("kind") != LECTURE_RESET_KIND or not isinstance(digest, str) or not digest.strip():
            continue
        key = digest_key(digest)
        if key not in resets.by_digest or ts > resets.by_digest[key]:
            resets.by_digest[key] = ts
        for field_name, grade_kind in _RESET_ID_FIELDS:
            ids = row.get(field_name)
            for entry_id in ids if isinstance(ids, list) else []:
                if not isinstance(entry_id, str):
                    continue
                latest = resets.by_id.get((grade_kind, entry_id))
                if latest is None or ts > latest:
                    resets.by_id[(grade_kind, entry_id)] = ts
    return resets


@dataclass(frozen=True)
class _ReplacedItems:
    """The ids of the cards and questions a Replace removed from a class whose entries in the
    reading user's progress still date from before that Replace."""

    cards: frozenset[str] = frozenset()
    questions: frozenset[str] = frozenset()


def _load_replaced_items(root: Path, course: str) -> _ReplacedItems:
    """The ids a Replace of this class removed, whoever ran it, on whichever machine, that the
    reading user has not graded since.

    The record is the `cards` and `questions` lists of each `lecture_reset` row (see
    `reset_lecture_history`). Those rows sit in the history of the user who confirmed the
    Replace, one file per machine, so this reads every user's history folder of the class:
    another user's progress file keeps entries for the removed items, and their readers
    have to find the record too.

    The record expires for an id the reading user graded after the latest reset that names it
    (C80): a regenerated card can hash to a removed id, and its new grades are ordinary ones,
    which a later plain regenerate must not hide. Progress entries carry no time, so the
    reading user's own grade rows (every machine's file) date them.
    """
    users_dir = root / ".arbor" / "users"
    if not users_dir.is_dir():
        return _ReplacedItems()
    removed: dict[tuple[str, str], datetime] = {}  # (grade-row kind, id) -> latest reset
    for user_dir in sorted(users_dir.iterdir()):
        history_dir = user_dir / course / "history"
        if not history_dir.is_dir():
            continue
        resets = _lecture_resets(_history_rows(history_dir, only_kind=LECTURE_RESET_KIND))
        for key, ts in resets.by_id.items():
            if key not in removed or ts > removed[key]:
                removed[key] = ts
    if not removed:
        return _ReplacedItems()
    own_history = users_dir / git_user_dirname(root) / course / "history"
    graded: dict[tuple[str, str], datetime] = {}  # (kind, id) -> latest grade by this user
    if own_history.is_dir():
        for ts, row in _history_rows(own_history):
            kind, entry_id = row.get("kind"), row.get("id")
            if isinstance(kind, str) and isinstance(entry_id, str) and (kind, entry_id) in removed:
                if (kind, entry_id) not in graded or ts > graded[(kind, entry_id)]:
                    graded[(kind, entry_id)] = ts
    still_removed = {
        key for key, reset_at in removed.items() if not (key in graded and graded[key] > reset_at)
    }
    return _ReplacedItems(
        frozenset(i for kind, i in still_removed if kind == "card"),
        frozenset(i for kind, i in still_removed if kind == "question"),
    )


def study_progress_stats(
    root: Path,
    course: str,
    *,
    now: datetime | None = None,
) -> dict[str, Any]:
    validate_course_name(course)
    clock = now or parse_utc_now(None)
    this_start = clock - timedelta(days=7)
    last_start = clock - timedelta(days=14)
    last_end = this_start
    out = _stats_shell()
    history_dir = (
        root / ".arbor" / "users" / git_user_dirname(root) / course / "history"
    )
    if not history_dir.is_dir():
        return out
    rows = _history_rows(history_dir)
    resets = _lecture_resets(rows)
    for ts, row in rows:
        kind = row.get("kind")
        result = row.get("result")
        if not isinstance(kind, str) or not isinstance(result, str):
            continue
        if resets.hides(ts, row):
            continue  # graded before the lecture was replaced
        if _history_in_week(ts, this_start, clock):
            week_key = "this_week"
        elif _history_in_week(ts, last_start, last_end):
            week_key = "last_week"
        else:
            continue
        if kind == "question":
            bucket = out["quiz"][week_key]
            bucket["total"] += 1
            if result == "correct":
                bucket["correct"] += 1
        elif kind == "card":
            bucket = out["cards"][week_key]
            bucket["total"] += 1
            if result == "mastered":
                bucket["correct"] += 1
    return out


def study_progress_due(
    root: Path,
    course: str,
    *,
    now: datetime | None = None,
) -> dict[str, Any]:
    validate_course_name(course)
    clock = now or parse_utc_now(None)
    deck_ids = _load_deck_ids(root, course)
    doc = _load_progress_document(root, course)
    cards = doc["cards"]
    due_ids = [card_id for card_id in deck_ids if _card_is_due(cards.get(card_id), clock)]
    return {"due_ids": due_ids, "count": len(due_ids), "deck_count": len(deck_ids)}


def _entry_source(
    entry: dict[str, Any],
    artifact_sources: dict[str, dict],
    entry_id: str,
) -> dict[str, Any] | None:
    """Where a progress entry's card or question comes from: the source recorded in the entry,
    else the one in the deck or quiz.

    None when a Replace removed the item (its id is in `artifact_sources.replaced`, read from the
    `lecture_reset` rows, see `_load_replaced_items`) and the deck or quiz does not have it now.
    Replace removes only the
    confirming user's progress, so another user's file keeps entries for the removed cards and
    questions, and every reader that goes through here skips them (RFC D4, D18). An item that
    is merely gone from the deck, because a plain regenerate gave the lecture new ids, is not
    skipped: its entry counts through its recorded source, as before Replace existed. An id that
    is in the deck again (a regenerated card can hash to the same id) is read through the deck.
    """
    replaced = getattr(artifact_sources, "replaced", frozenset())
    if entry_id in replaced and entry_id not in artifact_sources:
        return None
    source = entry.get("source")
    if isinstance(source, dict) and source.get("digest"):
        return {
            "digest": normalize_study_digest(str(source["digest"])),
            "heading": source.get("heading"),
        }
    return artifact_sources.get(entry_id)


def _concept_matches(concept_sources: list[dict], digest: str, heading: str | None) -> bool:
    h = heading_key(heading)
    if h is None:
        return False
    key = digest_key(digest)
    for src in concept_sources:
        if not isinstance(src, dict):
            continue
        d = src.get("digest")
        if not isinstance(d, str):
            continue
        if digest_key(d) != key:
            continue
        if heading_key(src.get("heading")) == h:
            return True
    return False


def study_progress_weak(
    root: Path,
    course: str,
    *,
    limit: int | None = 5,
) -> dict[str, Any]:
    validate_course_name(course)
    doc = _load_progress_document(root, course)

    card_art, quiz_art = _load_artifact_sources(root, course)
    concepts_path = root / course / "study" / "concepts.json"
    concept_nodes: list[dict] = []
    if concepts_path.is_file():
        try:
            graph = json.loads(concepts_path.read_text(encoding="utf-8"))
            if isinstance(graph, dict) and graph.get("schema_version") == 1:
                for node in graph.get("nodes") or []:
                    if isinstance(node, dict) and node.get("kind") == "concept":
                        concept_nodes.append(node)
        except (OSError, json.JSONDecodeError):
            pass

    concept_stats: dict[str, dict[str, Any]] = {}
    heading_stats: dict[tuple[str, str], dict[str, Any]] = {}
    headings_with_concept: set[tuple[str, str]] = set()

    for node in concept_nodes:
        node_id = node.get("id")
        if not isinstance(node_id, str):
            continue
        concept_stats[node_id] = {
            "label": node.get("name") if isinstance(node.get("name"), str) else node_id,
            "concept_id": node_id,
            "wrong": 0,
            "correct": 0,
            "digest": None,
            "heading": None,
            "sources": node.get("sources") if isinstance(node.get("sources"), list) else [],
        }
        for src in concept_stats[node_id]["sources"]:
            if isinstance(src, dict) and isinstance(src.get("digest"), str):
                dkey = digest_key(src["digest"])
                hkey = heading_key(src.get("heading"))
                if hkey is not None:
                    headings_with_concept.add((dkey, hkey))

    def accumulate(entry_id: str, entry: dict[str, Any], artifact_sources: dict[str, dict]) -> None:
        correct = entry.get("correct", 0)
        wrong = entry.get("wrong", 0)
        if correct + wrong == 0:
            return
        source = _entry_source(entry, artifact_sources, entry_id)
        if source is None:
            return
        digest = source["digest"]
        heading = source.get("heading")
        h = heading_key(heading)
        if h is None:
            return
        dkey = digest_key(digest)
        matched_any = False
        for node in concept_nodes:
            node_id = node.get("id")
            if not isinstance(node_id, str):
                continue
            sources = node.get("sources") if isinstance(node.get("sources"), list) else []
            if not _concept_matches(sources, digest, heading):
                continue
            matched_any = True
            stats = concept_stats.setdefault(
                node_id,
                {
                    "label": node.get("name") if isinstance(node.get("name"), str) else node_id,
                    "concept_id": node_id,
                    "wrong": 0,
                    "correct": 0,
                    "digest": None,
                    "heading": None,
                    "sources": sources,
                },
            )
            stats["wrong"] += wrong
            stats["correct"] += correct
            if stats["digest"] is None:
                stats["digest"] = digest
                stats["heading"] = heading
        if not matched_any and (dkey, h) not in headings_with_concept:
            key = (dkey, h)
            row = heading_stats.setdefault(
                key,
                {
                    "label": h,
                    "concept_id": None,
                    "wrong": 0,
                    "correct": 0,
                    "digest": digest,
                    "heading": heading,
                },
            )
            row["wrong"] += wrong
            row["correct"] += correct

    for card_id, entry in doc["cards"].items():
        accumulate(card_id, entry, card_art)
    for question_id, entry in doc["questions"].items():
        accumulate(question_id, entry, quiz_art)

    topics: list[dict[str, Any]] = []
    for stats in concept_stats.values():
        wrong = stats["wrong"]
        correct = stats["correct"]
        if wrong <= 0:
            continue
        rate = wrong / (correct + wrong)
        digest_out = stats["digest"]
        heading_out = stats["heading"]
        if digest_out is None and stats["sources"]:
            first = stats["sources"][0]
            if isinstance(first, dict) and isinstance(first.get("digest"), str):
                digest_out = normalize_study_digest(first["digest"])
                heading_out = first.get("heading")
        topics.append(
            {
                "kind": "concept",
                "label": stats["label"],
                "concept_id": stats["concept_id"],
                "digest": digest_out,
                "heading": heading_out,
                "wrong": wrong,
                "correct": correct,
                "wrong_rate": rate,
            }
        )

    for (_dkey, _h), stats in heading_stats.items():
        wrong = stats["wrong"]
        correct = stats["correct"]
        if wrong <= 0:
            continue
        rate = wrong / (correct + wrong)
        topics.append(
            {
                "kind": "heading",
                "label": stats["label"],
                "concept_id": None,
                "digest": stats["digest"],
                "heading": stats["heading"],
                "wrong": wrong,
                "correct": correct,
                "wrong_rate": rate,
            }
        )

    topics.sort(key=lambda t: (-t["wrong_rate"], -t["wrong"], t["label"]))
    if limit is None:
        return {"topics": topics}
    return {"topics": topics[:limit]}


def _empty_digest_stats_bucket() -> dict[str, Any]:
    return {
        "cards": 0,
        "due": 0,
        "mastered": 0,
        "mastery": None,
        "quiz_correct": 0,
        "quiz_wrong": 0,
        "card_correct": 0,
        "card_wrong": 0,
    }


def _digest_keys_from_files(root: Path, course: str) -> list[str]:
    dig_dir = root / course / "digests"
    if not dig_dir.is_dir():
        return []
    return sorted(f"digests/{path.name}" for path in dig_dir.glob("*.md"))


def _card_is_mastered(entry: dict[str, Any]) -> bool:
    interval = entry.get("interval_days", 0)
    if isinstance(interval, bool):
        return False
    if not isinstance(interval, (int, float)):
        return False
    return float(interval) >= MASTERED_INTERVAL_DAYS


def _question_digest_key(
    entry: dict[str, Any],
    quiz_art: dict[str, dict],
    question_id: str,
) -> str | None:
    source = _entry_source(entry, quiz_art, question_id)
    if source is None:
        return None
    return digest_key(str(source["digest"]))


def _card_digest_key(
    entry: dict[str, Any],
    card_art: dict[str, dict],
    card_id: str,
) -> str | None:
    source = _entry_source(entry, card_art, card_id)
    if source is None:
        return None
    return digest_key(str(source["digest"]))


def _finalize_digest_mastery(buckets: dict[str, dict[str, Any]]) -> None:
    for bucket in buckets.values():
        cards = bucket["cards"]
        if cards == 0:
            bucket["mastery"] = None
        else:
            bucket["mastery"] = bucket["mastered"] / cards


def study_progress_digest_stats(
    root: Path,
    course: str,
    *,
    now: datetime | None = None,
) -> dict[str, Any]:
    validate_course_name(course)
    clock = now or parse_utc_now(None)
    doc = _load_progress_document(root, course)
    card_art, quiz_art = _load_artifact_sources(root, course)
    deck_ids = _load_deck_ids(root, course)
    cards_progress = doc["cards"]
    digests: dict[str, dict[str, Any]] = {
        key: _empty_digest_stats_bucket() for key in _digest_keys_from_files(root, course)
    }

    def touch(key: str) -> dict[str, Any]:
        if key not in digests:
            digests[key] = _empty_digest_stats_bucket()
        return digests[key]

    for card_id in deck_ids:
        source = card_art.get(card_id)
        if source is None:
            continue
        dkey = digest_key(str(source["digest"]))
        bucket = touch(dkey)
        bucket["cards"] += 1
        entry = cards_progress.get(card_id)
        prog = entry if isinstance(entry, dict) else None
        if prog is not None and _card_is_mastered(prog):
            bucket["mastered"] += 1
        if _card_is_due(prog, clock):
            bucket["due"] += 1
        if prog is not None:
            card_correct = prog.get("correct", 0)
            card_wrong = prog.get("wrong", 0)
            if isinstance(card_correct, int) and card_correct > 0:
                bucket["card_correct"] += card_correct
            if isinstance(card_wrong, int) and card_wrong > 0:
                bucket["card_wrong"] += card_wrong

    for question_id, entry in doc["questions"].items():
        if not isinstance(entry, dict):
            continue
        dkey = _question_digest_key(entry, quiz_art, question_id)
        if dkey is None:
            continue
        bucket = touch(dkey)
        correct = entry.get("correct", 0)
        wrong = entry.get("wrong", 0)
        if isinstance(correct, int) and correct > 0:
            bucket["quiz_correct"] += correct
        if isinstance(wrong, int) and wrong > 0:
            bucket["quiz_wrong"] += wrong

    _finalize_digest_mastery(digests)
    return {"digests": digests}


def study_progress_class_mastery(
    root: Path,
    course: str,
    *,
    now: datetime | None = None,
) -> tuple[int, float | None]:
    validate_course_name(course)
    _ = now  # mastery uses stored intervals only
    deck_ids = _load_deck_ids(root, course)
    if not deck_ids:
        return 0, None
    doc = _load_progress_document(root, course)
    cards = doc["cards"]
    mastered = 0
    for card_id in deck_ids:
        entry = cards.get(card_id)
        if isinstance(entry, dict) and _card_is_mastered(entry):
            mastered += 1
    return mastered, mastered / len(deck_ids)


def emit_json_line(value: Any) -> None:
    sys.stdout.write(json.dumps(value, ensure_ascii=False, separators=(",", ":")))
    sys.stdout.write("\n")
