from __future__ import annotations

import os
from datetime import datetime
from pathlib import Path

from arbor_worker.part_notes import PARTS_ROOT


def _taken(course_dir: Path, out_dir: Path, stem: str) -> bool:
    """True when `<stem>.md` exists, or its part notes folder does.

    A lecture's part notes live in `digests/parts/<stem>/` and outlive its digest file (a deleted
    lecture, a crash), so a new lecture must not take over a stem whose folder is still there:
    it would adopt another lecture's part files. A symlink counts as taken: nothing is read
    through it.
    """
    return os.path.lexists(out_dir / f"{stem}.md") or os.path.lexists(
        course_dir / PARTS_ROOT / stem
    )


def next_digest_path(course_dir: Path, digests_dirname: str, now: datetime) -> Path:
    course_dir = Path(course_dir)
    out_dir = course_dir / digests_dirname
    out_dir.mkdir(parents=True, exist_ok=True)

    dated = now.strftime("%Y-%m-%d")
    if not _taken(course_dir, out_dir, dated):
        return out_dir / f"{dated}.md"

    stamped = now.strftime("%Y-%m-%dT%H%M")
    if not _taken(course_dir, out_dir, stamped):
        return out_dir / f"{stamped}.md"

    suffix = 2
    while True:
        candidate = f"{stamped}-{suffix}"
        if not _taken(course_dir, out_dir, candidate):
            return out_dir / f"{candidate}.md"
        suffix += 1
