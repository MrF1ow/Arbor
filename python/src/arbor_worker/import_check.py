"""The content check behind `classify-import` (RFC D9, D16, D17, I4).

An imported file clashes when its name equals the file name of a source in the same
class folder. For each clash the check compares the new file with what the manifest
stored about that source (its hash, page count and per-page fingerprints) and answers
`same`, `contains_old` or `different`; a name on disk that was never digested is
`not_digested`. It only reads: nothing here writes the library.

`check_content` is the pure comparison and is also what planning uses (D8, D12);
`classify_import` is the command's whole job.
"""

from __future__ import annotations

import shutil
from collections.abc import Callable, Sequence
from dataclasses import dataclass, replace
from fractions import Fraction
from pathlib import Path, PurePosixPath
from typing import Any, Literal

from arbor_worker.alignment import match_old_pages
from arbor_worker.course_manifest import CourseManifest, SourceFingerprintState
from arbor_worker.course_meta import CourseMetaError, _validate_path_component
from arbor_worker.errors import ArborError
from arbor_worker.hashing import hash_file
from arbor_worker.page_fingerprints import (
    PageFingerprintResult,
    fingerprint_source,
    uninformative_fingerprints,
)
from arbor_worker.prepare.pptx import slide_texts
from arbor_worker.probe import count_pages
from arbor_worker.settings import WorkerSettings
from arbor_worker.sources import classify

ContentStatus = Literal["same", "contains_old", "different"]

# D9, Q74: constants, not settings. A new file holds the old one only when it has at least
# half the old page count (`new_pages * 2 >= old_pages`) and at least 0.8 of the old file's
# digested pages are still there. Fractions keep the 0.8 cut-off exact.
MIN_LENGTH_RATIO = Fraction(1, 2)
MIN_MATCH_FRACTION = Fraction(4, 5)


class ImportCheckError(ArborError):
    code = "IMPORT_CHECK_INVALID"


@dataclass(frozen=True)
class ContentCheck:
    status: ContentStatus
    old_pages: int
    new_pages: int
    # The old pages are all there but an insert or a delete moved them (D12): the digest
    # for such a file is a whole-file rebuild, not a patch against the old numbering.
    shifted: bool = False


def check_content(
    stored: SourceFingerprintState,
    new_hash: str,
    read_pages: Callable[[], PageFingerprintResult],
    new_page_count: Callable[[], int] | None = None,
) -> ContentCheck:
    """Compare a new file with a stored source record (D9).

    `read_pages` fingerprints the new file. It is called only when the hash differs and
    something was digested to compare with, so an identical file is never read page by
    page and neither is one that has nothing to be compared with; what it raises is the
    caller's to handle. `new_page_count` is the cheap count that answer then needs
    (default: read the pages for it).

    `same` needs the hash to match, whatever the kind of fingerprint (C39): a page's text
    can't show a changed picture, and a scanned page is fingerprinted from its OCR text, so
    a file whose pages all match but whose hash differs is `contains_old`.
    """
    old_pages = stored.page_count
    if stored.source_hash == new_hash:
        return ContentCheck("same", old_pages, old_pages)

    # Q61, C33, C40: a page whose fingerprint says nothing counts as never digested.
    old = list(stored.page_fingerprints)[:old_pages]
    ignore = uninformative_fingerprints(stored.fingerprint_kind, old)
    if not any(fp and fp not in ignore for fp in old):
        # No page that says anything was digested (a manifest from before fingerprints, say),
        # so the hash was the only thing that could have said `same`; the pages have nothing
        # to add.
        count = new_page_count() if new_page_count else len(read_pages().fingerprints)
        return ContentCheck("different", old_pages, count)

    new = read_pages()
    new_pages = len(new.fingerprints)
    if new.kind != stored.fingerprint_kind:
        # Q12: fingerprints of different kinds are never equal, so nothing can be said.
        return ContentCheck("different", old_pages, new_pages)

    match = match_old_pages(old, new.fingerprints, ignore)
    # Only digested pages are compared; one never digested counts for or against nothing
    # (Q61). A stub of a long file never preselects Update, whatever it matches.
    if match.digested == 0 or new_pages < old_pages * MIN_LENGTH_RATIO:
        return ContentCheck("different", old_pages, new_pages)
    # The 0.8 route needs digested pages at their own numbers, so it needs `inside > 0`
    # (`in_place <= inside`); the alignment route below does not: a delete in front can
    # move every digested page past the new file's last page number.
    if match.inside > 0 and Fraction(match.in_place, match.digested) >= MIN_MATCH_FRACTION:
        return ContentCheck("contains_old", old_pages, new_pages)
    if match.found_in_order:
        return ContentCheck("contains_old", old_pages, new_pages, shifted=True)
    return ContentCheck("different", old_pages, new_pages)


def classify_import(
    root: Path,
    course: str,
    paths: Sequence[str | Path],
    subfolder: str | None = None,
    settings: WorkerSettings | None = None,
) -> list[dict[str, Any]]:
    """The I4 answer for each picked file, in the order given.

    `{path, name, clash, status, old_pages, new_pages, lectures}`, plus `error` when the
    file could not be read (Q20). With `clash` false the status and both page counts are
    None and `lectures` is empty.
    """
    root = Path(root)
    folder = _import_folder(root, course, subfolder)
    # C37: a row's path is the string it was given, so a caller can match rows to its picks.
    picked = [(p if isinstance(p, str) else str(p), Path(p)) for p in paths]
    for given, path in picked:
        if not path.is_file():
            raise ImportCheckError(f"Invalid path: {given}")

    course_dir = root / course
    manifest = _load_manifest(course_dir, course)
    stored_names = _stored_sources(manifest, folder)

    return [
        _classify_one(root, course_dir, manifest, stored_names, folder, given, path, settings)
        for given, path in picked
    ]


def _load_manifest(course_dir: Path, course: str) -> CourseManifest:
    """The class manifest, or one line saying why it can't be read (never a traceback)."""
    where = f"{course}/{CourseManifest.FILENAME}"
    try:
        manifest = CourseManifest.load(course_dir)
        # Parse every `sources` entry now, so a malformed one fails here, once, and not
        # in the middle of a file's check.
        manifest.sources()
        _check_records(manifest.records())
    except KeyError as error:
        raise ImportCheckError(f"Couldn't read {where}: a source entry is missing {error}") from error
    except (OSError, ValueError, TypeError, AttributeError) as error:
        raise ImportCheckError(f"Couldn't read {where}: {error}") from error
    return manifest


def _check_records(records: list[Any]) -> None:
    """Every record is an object whose `source_path` and `digest_file`, when set, are text.

    Where a source has no `sources` entry, its latest record's `source_hash` and
    `page_count` stand in for it (C35), so those must be text and a whole number when there.
    """
    for record in records:
        if not isinstance(record, dict):
            raise ValueError(f"a record is not an object: {record!r}")
        for key in ("source_path", "digest_file"):
            value = record.get(key)
            if value is not None and not isinstance(value, str):
                raise ValueError(f"a record's {key} is not text: {value!r}")
        if "source_hash" in record and not isinstance(record["source_hash"], str):
            raise ValueError(f"a record's source_hash is not text: {record['source_hash']!r}")
        count = record.get("page_count", 0)
        if isinstance(count, bool) or not isinstance(count, int):
            raise ValueError(f"a record's page_count is not a whole number: {count!r}")


def _is_reserved_folder_name(name: str) -> bool:
    """Rust's `is_reserved_course_name`: the folders Arbor owns plus the Local and Chat
    scopes. It lowercases ASCII only, so this does too (no casefold)."""
    lower = "".join(c.lower() if c.isascii() else c for c in name)
    return lower in ("_arbor_cache", "study", "digests", "local", "chat") or name.startswith(".")


def _import_folder(root: Path, course: str, subfolder: str | None) -> str:
    """The class folder an import lands in, relative to the library root (Q60).

    The class name follows `import_sources` (a path component that is a folder), not the
    rule for naming a new class: a legacy class called `Local` or `Chat` is still listed
    and still imported into. Dot names are never classes.
    """
    try:
        _validate_path_component(course, "course name")
    except CourseMetaError as error:
        raise ImportCheckError(str(error)) from error
    if course.startswith("."):
        raise ImportCheckError("Invalid course name")
    if not (root / course).is_dir():
        raise ImportCheckError(f"Class not found: {course}")
    if subfolder is None:
        return course
    try:
        _validate_path_component(subfolder, "subfolder")
    except CourseMetaError as error:
        raise ImportCheckError(str(error)) from error
    if _is_reserved_folder_name(subfolder):  # Rust's validate_import_subfolder
        raise ImportCheckError("Invalid subfolder")
    return f"{course}/{subfolder}"


def _name_key(name: str) -> str:
    return name.lower()  # D16, Q49: compared lowercased; the filesystem settles the rest


def _stored_sources(manifest: CourseManifest, folder: str) -> dict[str, list[str]]:
    """The manifest's sources in `folder`, by lowercased file name (D16).

    A source is in the manifest when it has a `sources` entry or a record, whether or not
    its file is still on disk. Names that differ only by case are kept apart.
    """
    keys = set(manifest.data.get("sources", {}))
    keys.update(r["source_path"] for r in manifest.records() if r.get("source_path"))
    found: dict[str, list[str]] = {}
    for key in sorted(keys):
        where = PurePosixPath(key)
        if where.parent.as_posix() == folder:
            found.setdefault(_name_key(where.name), []).append(key)
    return found


def _classify_one(
    root: Path,
    course_dir: Path,
    manifest: CourseManifest,
    stored_names: dict[str, list[str]],
    folder: str,
    given: str,
    path: Path,
    settings: WorkerSettings | None,
) -> dict[str, Any]:
    name = path.name
    result: dict[str, Any] = {
        "path": given,
        "name": name,
        "clash": False,
        "status": None,
        "old_pages": None,
        "new_pages": None,
        "lectures": [],
    }
    if _is_inside(path, root / folder):
        # C31: import_sources leaves such a file where it is; a clash would have it copied
        # onto itself.
        return result
    candidates = stored_names.get(_name_key(name), [])
    if candidates:
        source = _prefer_exact(candidates, f"{folder}/{name}")
        result["clash"] = True
        lectures = _lectures(course_dir, manifest, source)
        if lectures:
            result["lectures"] = lectures
            present = {lecture["digest_file"] for lecture in lectures}
            _check_stored(result, manifest, source, path, settings, present)
        else:
            # C32, D21: a source whose lectures are all gone has nothing to replace or update.
            _never_digested(result, path)
    elif _on_disk(root / folder, name):
        result["clash"] = True
        _never_digested(result, path)
    return result


def _is_inside(path: Path, folder: Path) -> bool:
    """Rust's `path_is_under`: both resolved, links included, and the path starts with the
    folder; a path or folder that can't be resolved is not inside."""
    try:
        return path.resolve(strict=True).is_relative_to(folder.resolve(strict=True))
    except (OSError, RuntimeError):
        return False


def _never_digested(result: dict[str, Any], path: Path) -> None:
    result["status"] = "not_digested"
    result["old_pages"] = 0
    _count_new_pages(result, path)


def _prefer_exact(candidates: list[str], exact: str) -> str:
    return exact if exact in candidates else candidates[0]


def _on_disk(folder: Path, name: str) -> bool:
    """A source file of this name in `folder` that the manifest knows nothing about (D21)."""
    if classify(Path(name)) is None:
        return False
    if Path(folder, name).is_file():
        return True
    key = _name_key(name)
    try:
        return any(entry.is_file() and _name_key(entry.name) == key for entry in folder.iterdir())
    except OSError:
        return False


def _page_count(path: Path) -> int:
    source_type = classify(path)
    if source_type is None:
        raise ImportCheckError(f"Unsupported file type: {path.suffix}")
    return count_pages(path, source_type)


def _count_new_pages(result: dict[str, Any], path: Path) -> None:
    try:
        result["new_pages"] = _page_count(path)
    except Exception as error:  # a file that can't be opened is the user's to see (Q20)
        _unreadable(result, error)


def _check_stored(
    result: dict[str, Any],
    manifest: CourseManifest,
    source: str,
    path: Path,
    settings: WorkerSettings | None,
    present: set[str] | None = None,
) -> None:
    stored = manifest.get_source(source)
    if stored is None:
        # A manifest from before fingerprints: only the latest record's hash and page
        # count are known, so only an identical file can be called the same.
        latest = manifest.latest_for(source) or {}
        stored = SourceFingerprintState(
            source_hash=latest.get("source_hash", ""),
            page_count=latest.get("page_count", 0),
            fingerprint_kind="pdf_image",
            page_fingerprints=[],
            updated_at="",
        )
    result["old_pages"] = stored.page_count
    stored = _only_pages_of_present_lectures(manifest, source, stored, present)
    try:
        check = check_content(
            stored,
            hash_file(path),
            lambda: _without_ocr_pages(path, fingerprint_source(path, settings)),
            lambda: _page_count(path),
        )
    except Exception as error:  # Q20: unreadable means different, with the reason
        _unreadable(result, error)
        return
    result["status"] = check.status
    result["new_pages"] = check.new_pages


def _only_pages_of_present_lectures(
    manifest: CourseManifest,
    source: str,
    stored: SourceFingerprintState,
    present: set[str] | None,
) -> SourceFingerprintState:
    """C44: when some of an old split source's lectures are gone (D6, Risks: delete the extra
    lecture's file first), only the pages of the lectures still there count as digested."""
    if present is None:
        return stored
    records = [r for r in manifest.records() if r.get("source_path") == source]
    if all(r.get("digest_file") in present for r in records):
        return stored
    kept: set[int] = set()
    for record in records:
        start, end = record.get("start_page"), record.get("end_page")
        if record.get("digest_file") in present and isinstance(start, int) and isinstance(end, int):
            kept.update(range(start, end + 1))
    fingerprints = [
        fp if page in kept else "" for page, fp in enumerate(stored.page_fingerprints, start=1)
    ]
    return replace(stored, page_fingerprints=fingerprints)


# render_pdf_to_images swaps a page with under this much text for a re-render of its OCR
# text when tesseract is installed, so that page's fingerprint is its words, not its picture.
_OCR_TEXT_LIMIT = 20


def _without_ocr_pages(path: Path, result: PageFingerprintResult) -> PageFingerprintResult:
    """C43: a page fingerprinted from its OCR text (a figure with a short caption, a scan)
    can match a different page with the same words, so in the new file it matches nothing.
    That only ever turns an update into `different`, never the other way."""
    if result.kind not in ("pdf_image", "pptx_image") or not shutil.which("tesseract"):
        return result
    texts = _page_texts(path, result.kind)
    if len(texts) != len(result.fingerprints):
        # Can't tell which pages went through OCR: none of them is trusted.
        return replace(result, fingerprints=["" for _ in result.fingerprints])
    fingerprints = [
        "" if len(text.strip()) < _OCR_TEXT_LIMIT else fp
        for fp, text in zip(result.fingerprints, texts, strict=True)
    ]
    return replace(result, fingerprints=fingerprints)


def _page_texts(path: Path, kind: str) -> list[str]:
    if kind == "pptx_image":
        return slide_texts(path)
    import fitz

    with fitz.open(str(path)) as doc:
        return [page.get_text() for page in doc]


def _unreadable(result: dict[str, Any], error: Exception) -> None:
    """Q20: a file that can't be read is `different` with the reason, so its row offers
    Keep both or skip and never an overwrite with it."""
    result["status"] = "different"
    result["new_pages"] = None
    result["error"] = str(error) or error.__class__.__name__


def _lectures(course_dir: Path, manifest: CourseManifest, source: str) -> list[dict[str, str]]:
    """The lectures a source has: one digest file each, two for an old split source (D6)."""
    digest_files: list[str] = []
    for record in manifest.records():
        digest_file = record.get("digest_file")
        if record.get("source_path") == source and digest_file and digest_file not in digest_files:
            digest_files.append(digest_file)
    # A lecture whose digest file is gone is no lecture: the Risks advice to delete an old
    # split source's extra lecture first must leave one, so Replace can be offered.
    present = [d for d in digest_files if (course_dir / d).is_file()]
    return [
        {"digest_file": d, "title": _lecture_title(course_dir / d, _date_from_stem(Path(d).stem))}
        for d in present
    ]


def _date_from_stem(stem: str) -> str:
    """Rust's `date_from_stem`, the title the app lists a headingless digest under:
    `2026-01-01T0900` → `2026-01-01 · 09:00`; any other stem as it is."""
    day, sep, clock = stem.partition("T")
    if sep and len(clock) >= 4 and all(c in "0123456789" for c in clock[:4]):
        return f"{day} · {clock[:2]}:{clock[2:4]}"
    return stem


# The characters Rust's `char::is_whitespace` (the Unicode White_Space property) accepts.
_RUST_WHITESPACE = "\t\n\x0b\x0c\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"


def _lecture_title(digest: Path, fallback: str) -> str:
    """The `# ` heading the app lists the lecture under, as the desktop reads it."""
    try:
        # Bytes, not `read_text`: Rust's `read_to_string` keeps a lone "\r" as it is, and text
        # mode would turn it into a line break.
        text = digest.read_bytes().decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return fallback
    # C42: Rust's `str::lines()` ends a line at "\n" only and `trim()` strips White_Space;
    # Python's `splitlines()` also splits at U+2028, U+0085 and form feed, and `strip()`
    # also strips \x1c-\x1f.
    for line in text.split("\n"):
        line = line.strip(_RUST_WHITESPACE)
        if not line or line.startswith("<!--"):
            continue
        title = line[2:].strip(_RUST_WHITESPACE) if line.startswith("# ") else ""
        return title or fallback
    return fallback
