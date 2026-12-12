"""A hand-written library whose one source file holds more than one lecture (RFC Q138, Q174, Q205).

The new pipeline can't make two lectures from one file, so the D6 cases start from the state an
older app left: manifest records, digest files and page fingerprints, and no part notes (no
`lectures` key, no `digests/parts`). `test_digest_update.py` (actions), `test_pipeline.py` (jobs)
and `test_planning.py` (plan items) all start from `build_multi_lecture_library`.

    lib = build_multi_lecture_library(git_repo, [(1, 18), (19, 20)])   # lectures on 1-18 and 19-20
    lib.cut(18)                                                         # the file is now 18 pages
    lib.digest_files                                                    # ('digests/2026-08-10.md', ...)

A lecture is one digest file; give it several runs by passing a list for it:
`[[(1, 3), (8, 10)], (11, 12)]` is a lecture of two blocks beside one of a single block.
"""

from __future__ import annotations

import dataclasses
import subprocess
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Sequence

from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.hashing import hash_file
from arbor_worker.page_fingerprints import fingerprint_source
from arbor_worker.settings import WorkerSettings, default_settings

BODY = (
    "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
    "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
)

Run = tuple[int, int]


def fixture_settings() -> WorkerSettings:
    return dataclasses.replace(default_settings(), pdf_render_dpi=72)


def write_pdf(path: Path, pages: int, edited: Sequence[int] = ()) -> Path:
    """A PDF whose page n always says the same, so a cut keeps the fingerprints of the pages left.

    A page named in `edited` says something else too: its fingerprint no longer matches.
    """
    import fitz

    doc = fitz.open()
    for n in range(1, pages + 1):
        text = f"Lecture page {n}: topic number {n * 7}"
        doc.new_page().insert_text((72, 72), text + (" EDITED version of this page" if n in edited else ""))
    doc.save(str(path))
    doc.close()
    return path


def marked(start: int, end: int, title: str = "Lecture") -> str:
    """One complete `arbor-pages` block, long enough to be a part note."""
    body = BODY.replace("# Lecture", f"# {title}", 1).rstrip("\n")
    return f"<!-- arbor-pages:{start}-{end} -->\n{body}\n<!-- /arbor-pages:{start}-{end} -->\n"


@dataclass(frozen=True)
class MultiLectureLibrary:
    root: Path
    course_name: str
    source_name: str
    digest_files: tuple[str, ...]  # one per lecture, in manifest order
    lectures: tuple[tuple[Run, ...], ...]  # each lecture's runs of pages
    settings: WorkerSettings

    @property
    def course(self) -> Path:
        return self.root / self.course_name

    @property
    def source(self) -> Path:
        return self.course / self.source_name

    @property
    def source_rel(self) -> str:
        return f"{self.course_name}/{self.source_name}"

    @property
    def page_count(self) -> int:
        """The pages the file has now."""
        import fitz

        with fitz.open(str(self.source)) as doc:
            return doc.page_count

    def manifest(self) -> CourseManifest:
        return CourseManifest.load(self.course)

    def records(self) -> list[dict]:
        return self.manifest().records()

    def cut(self, pages: int) -> None:
        """The file as a shorter upload: the pages it keeps are the same pages."""
        write_pdf(self.source, pages)

    def grow(self, pages: int) -> None:
        write_pdf(self.source, pages)

    def edit(self, *pages: int) -> None:
        """The file with the pages it has, those pages edited."""
        write_pdf(self.source, self.page_count, edited=pages)

    def commit(self, message: str = "a change") -> None:
        _git(self.root, "add", "-A")
        _git(self.root, "commit", "-q", "-m", message)


def _git(root: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=True
    )
    return proc.stdout


def build_multi_lecture_library(
    root: Path,
    lectures: Sequence[Run | Sequence[Run]],
    *,
    course: str = "Biology",
    source: str = "a.pdf",
    pages: int | None = None,
    settings: WorkerSettings | None = None,
    commit: bool = True,
) -> MultiLectureLibrary:
    """The class `course` holding `source` of `pages` pages (default: the last page any lecture has)
    and one lecture per entry of `lectures`, as an older app left them.

    Each run of a lecture is a record and a block of its digest; every page of every run has a
    fingerprint (the file's own), every other page an empty one. Nothing is stored as part notes.
    """
    settings = settings or fixture_settings()
    shaped: tuple[tuple[Run, ...], ...] = tuple(
        (tuple(entry),) if len(entry) == 2 and isinstance(entry[0], int) else tuple(entry)  # type: ignore[arg-type]
        for entry in lectures
    )
    total = pages if pages is not None else max(end for runs in shaped for _, end in runs)
    course_dir = root / course
    (course_dir / "digests").mkdir(parents=True)
    pdf = write_pdf(course_dir / source, total)
    source_hash = hash_file(pdf)
    fingerprints = fingerprint_source(pdf, settings)

    manifest = CourseManifest.load(course_dir)
    digested: set[int] = set()
    digest_files: list[str] = []
    started = datetime(2026, 8, 10, tzinfo=timezone.utc)
    for index, runs in enumerate(shaped):
        day = started + timedelta(days=index)
        digest_file = f"digests/{day:%Y-%m-%d}.md"
        digest_files.append(digest_file)
        (course_dir / digest_file).write_text(
            "".join(marked(start, end, f"Lecture {index + 1}") for start, end in runs)
        )
        for start, end in runs:
            digested.update(range(start, end + 1))
            manifest.record(
                DigestRecord(
                    source_path=f"{course}/{source}",
                    source_hash=source_hash,
                    page_count=total,
                    start_page=start,
                    end_page=end,
                    digest_file=digest_file,
                    model_id="m",
                    processing_path="pdf_images",
                    generate_mode="single",
                    chunk_count=None,
                    digested_at=day.isoformat(),
                    page_markers_version=1,
                )
            )
    manifest.set_source(
        f"{course}/{source}",
        SourceFingerprintState(
            source_hash=source_hash,
            page_count=total,
            fingerprint_kind=fingerprints.kind,
            page_fingerprints=[
                fp if page in digested else "" for page, fp in enumerate(fingerprints.fingerprints, 1)
            ],
            updated_at=started.isoformat(),
        ),
    )
    manifest.save()
    library = MultiLectureLibrary(
        root=root,
        course_name=course,
        source_name=source,
        digest_files=tuple(digest_files),
        lectures=shaped,
        settings=settings,
    )
    if commit:
        library.commit("two lectures of one file")
    return library
