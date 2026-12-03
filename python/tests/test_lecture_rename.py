from __future__ import annotations

import json
from pathlib import Path

import pytest

from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.hashing import hash_file
from arbor_worker.lecture_rename import (
    LectureRenameError,
    normalize_title,
    rename_lecture,
    set_markdown_title,
    source_file_name,
    title_override,
)
from arbor_worker.page_fingerprints import fingerprint_source
from arbor_worker.planning import build_plan
from arbor_worker.settings import default_settings


def _settings():
    settings = default_settings()
    object.__setattr__(settings, "pdf_render_dpi", 72)
    return settings


def _digest(root: Path, source_rel: str, digest_file: str, title: str, *, fingerprints: bool = True):
    """A source that was digested into `digest_file`, the way an Update leaves it."""
    course = source_rel.split("/")[0]
    course_dir = root / course
    (course_dir / "digests").mkdir(parents=True, exist_ok=True)
    (course_dir / digest_file).write_text(
        f"<!-- arbor-pages:1-2 -->\n# {title}\n\n## Overview\nNotes.\n"
    )
    abs_source = root / source_rel
    m = CourseManifest.load(course_dir)
    m.record(
        DigestRecord(
            source_path=source_rel,
            source_hash=hash_file(abs_source),
            page_count=2,
            start_page=1,
            end_page=2,
            digest_file=digest_file,
            model_id="m",
            processing_path="pdf_images",
            generate_mode="single",
            chunk_count=None,
            digested_at="2026-08-12T00:00:00+00:00",
        )
    )
    if fingerprints:
        result = fingerprint_source(abs_source, _settings())
        m.set_source(
            source_rel,
            SourceFingerprintState(
                source_hash=hash_file(abs_source),
                page_count=len(result.fingerprints),
                fingerprint_kind=result.kind,
                page_fingerprints=result.fingerprints,
                updated_at="2026-08-12T00:00:00+00:00",
            ),
        )
    m.save()


def test_normalize_title():
    assert normalize_title("  Cardiac   cycle \n") == "Cardiac cycle"
    with pytest.raises(LectureRenameError):
        normalize_title("   ")
    with pytest.raises(LectureRenameError):
        normalize_title("x" * 121)


def test_set_markdown_title_keeps_page_markers():
    md = "<!-- arbor-pages:1-4 -->\n# Old\n## Overview\nBody\n"
    assert set_markdown_title(md, "New") == "<!-- arbor-pages:1-4 -->\n# New\n## Overview\nBody\n"
    assert set_markdown_title("## Overview\n", "New") == "# New\n## Overview\n"


def test_source_file_name_keeps_number_and_extension():
    assert source_file_name("Cardiac cycle", "03-cardio.pdf") == "03-Cardiac cycle.pdf"
    assert source_file_name("Cardiac cycle", "03 Cardio.pptx") == "03 Cardiac cycle.pptx"
    assert source_file_name("Cardiac cycle", "03.pdf") == "03 Cardiac cycle.pdf"
    assert source_file_name("3. Cardiac", "03-cardio.pdf") == "3. Cardiac.pdf"
    assert source_file_name("Cardiac cycle", "Lecture 3.pdf") == "Cardiac cycle.pdf"
    assert source_file_name("A/B: c?", "x.pdf") == "A B c.pdf"
    assert source_file_name("...", "x.pdf") is None


def test_rename_moves_source_and_nothing_is_pending_after(git_repo: Path, git, make_pdf):
    unit = git_repo / "Bio" / "Unit 2"
    unit.mkdir(parents=True)
    make_pdf(unit / "03-lec.pdf", pages=2)
    _digest(git_repo, "Bio/Unit 2/03-lec.pdf", "digests/2026-08-12.md", "Lecture three")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "digest")
    assert build_plan(git_repo, _settings()).pending == []

    result = rename_lecture(git_repo, "Bio", "Bio/digests/2026-08-12.md", "Cardiac cycle")

    assert result["title"] == "Cardiac cycle"
    assert result["source_renamed"] is True
    assert result["source_path"] == "Bio/Unit 2/03-Cardiac cycle.pdf"
    assert result["commit"]
    assert not (unit / "03-lec.pdf").exists()
    assert (unit / "03-Cardiac cycle.pdf").is_file()
    digest = (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()
    assert digest.startswith("<!-- arbor-pages:1-2 -->\n# Cardiac cycle\n")
    manifest = json.loads((git_repo / "Bio" / "arbor-course.json").read_text())
    assert manifest["records"][0]["source_path"] == "Bio/Unit 2/03-Cardiac cycle.pdf"
    assert list(manifest["sources"]) == ["Bio/Unit 2/03-Cardiac cycle.pdf"]
    assert title_override(git_repo, "Bio", "digests/2026-08-12.md") == "Cardiac cycle"
    # The renamed file is still current: an Update has nothing to re-digest.
    assert build_plan(git_repo, _settings()).pending == []
    # Everything landed in one commit (the search index db is gitignored in a real library).
    status = git(git_repo)("status", "--porcelain").splitlines()
    assert [line for line in status if "arbor.db" not in line] == []
    assert "Bio/Unit 2/03-Cardiac cycle.pdf" in git(git_repo)("ls-files", "Bio")


def test_shared_source_keeps_its_name(git_repo: Path, make_pdf):
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "mega.pdf", pages=2)
    _digest(git_repo, "Bio/mega.pdf", "digests/2026-08-12.md", "Part one", fingerprints=False)
    _digest(git_repo, "Bio/mega.pdf", "digests/2026-08-13.md", "Part two", fingerprints=False)

    result = rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Glycolysis")

    assert result["source_renamed"] is False
    assert (git_repo / "Bio" / "mega.pdf").is_file()
    assert "# Glycolysis\n" in (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()
    assert "# Part two\n" in (git_repo / "Bio" / "digests" / "2026-08-13.md").read_text()


def test_missing_source_renames_title_only(git_repo: Path, make_pdf):
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)
    (git_repo / "Bio" / "lec.pdf").unlink()  # delete_sources_after_digest

    result = rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "New")

    assert result["source_renamed"] is False
    assert result["source_path"] == "Bio/lec.pdf"
    assert "# New\n" in (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()


def test_name_clash_changes_nothing(git_repo: Path, make_pdf):
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    make_pdf(git_repo / "Bio" / "Taken.pdf", pages=1)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)
    before = (git_repo / "Bio" / "arbor-course.json").read_text()

    with pytest.raises(LectureRenameError, match="already in that folder"):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Taken")

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert "# Old\n" in (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()
    assert (git_repo / "Bio" / "arbor-course.json").read_text() == before
    assert not (git_repo / ".arbor" / "courses.json").exists()


def test_failed_manifest_write_rolls_everything_back(git_repo: Path, make_pdf, monkeypatch):
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)

    calls = {"n": 0}
    real_save = CourseManifest.save

    def flaky_save(self):
        calls["n"] += 1
        if calls["n"] == 1:
            raise OSError("disk full")
        real_save(self)

    monkeypatch.setattr(CourseManifest, "save", flaky_save)
    with pytest.raises(OSError):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "New")

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert not (git_repo / "Bio" / "New.pdf").exists()
    assert "# Old\n" in (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()
    manifest = json.loads((git_repo / "Bio" / "arbor-course.json").read_text())
    assert manifest["records"][0]["source_path"] == "Bio/lec.pdf"


def test_keep_source_name(git_repo: Path, make_pdf):
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)

    result = rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "New", rename_source=False)

    assert result["source_renamed"] is False
    assert (git_repo / "Bio" / "lec.pdf").is_file()


def test_rejects_bad_digest_and_course(git_repo: Path):
    with pytest.raises(LectureRenameError):
        rename_lecture(git_repo, "Bio", "../secrets.md", "x")
    with pytest.raises(Exception):
        rename_lecture(git_repo, "../Bio", "digests/a.md", "x")
    with pytest.raises(LectureRenameError, match="not found"):
        rename_lecture(git_repo, "Bio", "digests/nope.md", "x")


def test_keeps_other_course_meta(git_repo: Path, make_pdf):
    (git_repo / ".arbor").mkdir()
    (git_repo / ".arbor" / "courses.json").write_text(
        json.dumps({"version": 1, "courses": {"Bio": {"icon": "leaf", "units": {"digests/2026-08-12.md": "U"}}}})
    )
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)

    rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "New")

    entry = json.loads((git_repo / ".arbor" / "courses.json").read_text())["courses"]["Bio"]
    assert entry["icon"] == "leaf"
    assert entry["units"] == {"digests/2026-08-12.md": "U"}
    assert entry["titles"] == {"digests/2026-08-12.md": "New"}


def test_refused_while_a_job_runs(git_repo: Path, make_pdf, monkeypatch):
    import arbor_worker.lecture_rename as mod

    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2)
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-12.md", "Old", fingerprints=False)
    monkeypatch.setattr(mod, "jobs_running", lambda root: True)

    with pytest.raises(LectureRenameError, match="job is running"):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "New")

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert "# Old\n" in (git_repo / "Bio" / "digests" / "2026-08-12.md").read_text()
