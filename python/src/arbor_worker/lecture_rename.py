"""Rename a lecture: its digest's `# title`, and its source file when the lecture owns it.

The digest file keeps its dated name, because reading state, card and quiz progress, chats,
citations and the concept map all key on `Course/digests/<stem>.md`. Only the title the app
shows and the source file a person sees in the class folder change.
"""

from __future__ import annotations

import json
import re
import subprocess
import unicodedata
from pathlib import Path
from typing import Any

from arbor_worker.course_manifest import CourseManifest
from arbor_worker.course_meta import (
    COURSES_REL,
    _COURSE_META_LOCK,
    _courses_path,
    _is_git_work_tree,
    _read_full_document,
    _validate_path_component,
    _write_courses_atomic,
)
from arbor_worker.gitstate import (
    GitStateError,
    commit_batch,
    jobs_running,
    path_has_pending_changes,
)
from arbor_worker.library import assert_can_write

TITLE_MAX = 120

_DIGEST_KEY_RE = re.compile(r"^digests/[a-zA-Z0-9][a-zA-Z0-9._-]*\.md$")
# Characters macOS, Windows or git choke on in a file name.
_FILENAME_BAD = re.compile(r'[<>:"/\\|?*\x00-\x1f\x7f]')
_LEADING_NUMBER = re.compile(r"^(\d+)([\s._-]*)")


class LectureRenameError(Exception):
    pass


def normalize_title(title: str) -> str:
    """Trim and collapse whitespace; reject an empty, overlong or control-character title."""
    if not isinstance(title, str):
        raise LectureRenameError("Invalid title")
    cleaned = " ".join(title.split())
    if not cleaned:
        raise LectureRenameError("The title can't be empty.")
    if len(cleaned) > TITLE_MAX:
        raise LectureRenameError(f"Keep the title under {TITLE_MAX} characters.")
    if any(unicodedata.category(ch) == "Cc" for ch in cleaned):
        raise LectureRenameError("Invalid title")
    return cleaned


def digest_key(course: str, digest: str) -> str:
    """`digests/x.md` from `digests/x.md` or `Course/digests/x.md`."""
    rest = digest[len(course) + 1 :] if digest.startswith(f"{course}/") else digest
    if not _DIGEST_KEY_RE.match(rest):
        raise LectureRenameError("Invalid lecture")
    return rest


def set_markdown_title(markdown: str, title: str) -> str:
    """Replace the first `# ` heading (after leading page-marker comments), or add one there."""
    lines = markdown.split("\n")
    for i, line in enumerate(lines):
        stripped = line.strip()
        if not stripped or stripped.startswith("<!--"):
            continue
        if stripped.startswith("# ") or stripped == "#":
            lines[i] = f"# {title}"
        else:
            lines.insert(i, f"# {title}")
        return "\n".join(lines)
    body = markdown.rstrip("\n")
    return (body + "\n" if body else "") + f"# {title}\n"


def source_file_name(title: str, old_name: str) -> str | None:
    """The new source file name for `title`, or None when the title makes no usable name.

    Keeps the old extension, and keeps a leading number (`03 `, `03-`, `3_`) so lectures stay in
    the order their files sort in.
    """
    old = Path(old_name)
    stem = _FILENAME_BAD.sub(" ", title)
    stem = " ".join(stem.split()).strip(" .")
    if not stem:
        return None
    match = _LEADING_NUMBER.match(old.stem)
    if match and not re.match(r"^\d", stem):
        number, sep = match.groups()
        stem = f"{number}{sep or ' '}{stem}"
    return f"{stem[:150].rstrip(' .')}{old.suffix}"


def _same_file(a: Path, b: Path) -> bool:
    try:
        return a.samefile(b)
    except OSError:
        return False


def rename_lecture(
    root: Path,
    course: str,
    digest: str,
    title: str,
    *,
    rename_source: bool = True,
    runner=subprocess.run,
) -> dict[str, Any]:
    root = Path(root)
    _validate_path_component(course, "course name")
    key = digest_key(course, digest)
    new_title = normalize_title(title)
    assert_can_write(root, runner)
    if jobs_running(root):
        # A running Update saves its in-memory manifest when it ends, which would put the old
        # source name back and make the renamed file look new.
        raise LectureRenameError("A job is running in this library. Rename the lecture when it finishes.")

    course_dir = root / course
    digest_abs = course_dir / key
    if not digest_abs.is_file():
        raise LectureRenameError(f"Lecture not found: {course}/{key}")

    with _COURSE_META_LOCK:
        old_markdown = digest_abs.read_text(encoding="utf-8")
        new_markdown = set_markdown_title(old_markdown, new_title)

        manifest = CourseManifest.load(course_dir)
        manifest_before = manifest.snapshot()
        manifest_existed = manifest.path.is_file()
        records = [r for r in manifest.records() if r.get("digest_file") == key]
        source_rel = records[-1].get("source_path") if records else None

        # Plan the source move. Skip it, keeping the title change, when the file is gone
        # (deleted after digest), when other lectures came from the same file, or when the
        # name would not change.
        source_new_rel: str | None = None
        if rename_source and isinstance(source_rel, str) and source_rel:
            source_abs = root / source_rel
            sharing = {
                r.get("digest_file")
                for r in manifest.records()
                if r.get("source_path") == source_rel
            }
            new_name = source_file_name(new_title, source_abs.name)
            if source_abs.is_file() and sharing == {key} and new_name and new_name != source_abs.name:
                target = source_abs.with_name(new_name)
                if target.exists() and not _same_file(target, source_abs):
                    raise LectureRenameError(
                        f'A file named "{new_name}" is already in that folder. Pick another title.'
                    )
                source_new_rel = Path(source_rel).with_name(new_name).as_posix()

        courses_path = _courses_path(root)
        courses_before = courses_path.read_bytes() if courses_path.is_file() else None
        doc = _read_full_document(courses_path)
        entry = doc["courses"].get(course)
        entry = dict(entry) if isinstance(entry, dict) else {}
        titles = entry.get("titles")
        titles = dict(titles) if isinstance(titles, dict) else {}
        titles[key] = new_title
        entry["titles"] = titles
        doc["courses"][course] = entry

        moved = False
        try:
            digest_abs.write_text(new_markdown, encoding="utf-8")
            if source_new_rel is not None:
                (root / source_rel).rename(root / source_new_rel)
                moved = True
                _move_source_in_manifest(manifest, source_rel, source_new_rel)
                manifest.save()
            _write_courses_atomic(courses_path, doc)
        except Exception:
            digest_abs.write_text(old_markdown, encoding="utf-8")
            if moved:
                (root / source_new_rel).rename(root / source_rel)
                if manifest_existed:
                    manifest.restore(manifest_before)
                    manifest.save()
            if courses_before is None:
                courses_path.unlink(missing_ok=True)
            else:
                courses_path.write_bytes(courses_before)
            raise

        commit: str | None = None
        warning: str | None = None
        if _is_git_work_tree(root, runner):
            course_path = Path(course)
            candidates = [course_path / key, COURSES_REL]
            if source_new_rel is not None:
                candidates += [
                    course_path / CourseManifest.FILENAME,
                    Path(source_rel),
                    Path(source_new_rel),
                ]
            # Only paths git sees a change in: an untracked old source or an ignored new one
            # would make `git add` fail.
            changed = [p for p in candidates if path_has_pending_changes(root, p, runner=runner)]
            if changed:
                # The rename is done on disk either way; a failed commit is picked up by the
                # next update's commit instead of being reported as a failed rename.
                try:
                    result = commit_batch(
                        root,
                        changed,
                        f"lecture: rename {course}/{key} to {new_title}",
                        runner=runner,
                    )
                    commit = result.rev
                except GitStateError as error:
                    warning = str(error)

    try:
        from arbor_worker.indexer import index_courses

        index_courses(root, [course])
    except Exception:  # noqa: BLE001 - the search index is a cache; the next update rebuilds it
        pass

    return {
        "digest": f"{course}/{key}",
        "title": new_title,
        "source_path": source_new_rel or source_rel,
        "source_renamed": source_new_rel is not None,
        "commit": commit,
        "warning": warning,
    }


def _move_source_in_manifest(manifest: CourseManifest, old_rel: str, new_rel: str) -> None:
    for rec in manifest.data.get("records", []):
        if rec.get("source_path") == old_rel:
            rec["source_path"] = new_rel
    sources = manifest.data.get("sources")
    if isinstance(sources, dict) and old_rel in sources:
        sources[new_rel] = sources.pop(old_rel)


def title_override(root: Path, course: str, key: str) -> str | None:
    """The title a person gave `digests/x.md`, so a regenerated digest keeps it."""
    path = _courses_path(Path(root))
    if not path.is_file():
        return None
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    entry = doc.get("courses", {}).get(course) if isinstance(doc, dict) else None
    titles = entry.get("titles") if isinstance(entry, dict) else None
    value = titles.get(key) if isinstance(titles, dict) else None
    return value if isinstance(value, str) and value.strip() else None
