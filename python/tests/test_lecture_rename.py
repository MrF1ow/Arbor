from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from arbor_worker import source_flags

from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.hashing import hash_file
from arbor_worker.lecture_rename import (
    AutoNameIncomplete,
    LectureRenameError,
    apply_auto_names,
    normalize_title,
    rename_lecture,
    set_markdown_title,
    source_file_name,
    split_source,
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


# ---- P8: what a rename keeps true (RFC D10, D15, Q50, Q63, Q68) ----


def _tree(root: Path) -> dict[str, bytes]:
    """Every file under `root` but `.git`, by relative path, with its bytes. The flags lock file
    is left out: the protocol never deletes it, so any flow that took the lock leaves it."""
    return {
        str(p.relative_to(root)): p.read_bytes()
        for p in sorted(root.rglob("*"))
        if p.is_file()
        and ".git" not in p.relative_to(root).parts[:1]
        and p.name != source_flags.LOCK_FILENAME
    }


def _tree_but_flags(root: Path) -> dict[str, bytes]:
    """`_tree` without this machine's flags file, the one file a cleared flag changes."""
    flags = str(source_flags.flags_path(root).relative_to(root))
    return {path: data for path, data in _tree(root).items() if path != flags}


def _commit_fails(cmd, *args, **kwargs):
    """A git runner whose `git commit` is refused (a hook, a held index lock), the rest real."""
    if "commit" in cmd:
        return subprocess.CompletedProcess(cmd, 1, "", "hook refused the commit")
    return subprocess.run(cmd, *args, **kwargs)


def _lecture_library(git_repo: Path, git, make_pdf, *, source: str = "Bio/lec.pdf", title: str = "Old"):
    """A committed class whose one lecture (`digests/2026-08-12.md`) has a `lectures` entry that
    holds the digest's hash, as every Arbor writer of a digest file leaves it."""
    from arbor_worker.cache import ensure_gitignored
    from arbor_worker.sync import derived_gitignore_extras

    ensure_gitignored(git_repo, "_arbor_cache", derived_gitignore_extras("_arbor_cache"))
    (git_repo / source).parent.mkdir(parents=True, exist_ok=True)
    make_pdf(git_repo / source, pages=2)
    _digest(git_repo, source, "digests/2026-08-12.md", title)
    course_dir = git_repo / source.split("/")[0]
    manifest = CourseManifest.load(course_dir)
    manifest.set_lecture(
        "digests/2026-08-12.md",
        {"digest_sha": hash_file(course_dir / "digests/2026-08-12.md"), "parts": []},
    )
    manifest.save()
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "digest")


def _status(git_repo: Path, git) -> list[str]:
    return git(git_repo)("status", "--porcelain").splitlines()


def test_a_free_name_search_gives_the_plain_name_when_free_and_counts_up_when_taken(tmp_path: Path):
    # The earlier version listed the name beside an endless counter, so it never returned (and
    # filled the machine's memory); the name is looked up one candidate at a time.
    from arbor_worker.lecture_rename import _free_source_path

    (tmp_path / "Bio").mkdir()
    (tmp_path / "Bio" / "lec.pdf").write_bytes(b"x")

    def free(wanted: str, taken: set[str], *, plain_first: bool) -> str | None:
        return _free_source_path(tmp_path, "Bio/lec.pdf", wanted, taken, plain_first=plain_first)

    assert free("Cell.pdf", set(), plain_first=True) == "Bio/Cell.pdf"
    (tmp_path / "Bio" / "Cell.pdf").write_bytes(b"x")  # on disk
    assert free("Cell.pdf", set(), plain_first=True) == "Bio/Cell-2.pdf"
    assert free("Cell.pdf", {"Bio/cell-2.pdf"}, plain_first=True) == "Bio/Cell-3.pdf"  # in the manifest, any case
    assert free("lec.pdf", set(), plain_first=True) is None  # the source already has that name
    assert free("lec.pdf", set(), plain_first=False) == "Bio/lec-2.pdf"  # New lecture never keeps the plain name


@pytest.mark.parametrize("rename_source", [True, False])
def test_rename_leaves_digest_sha_equal_to_the_renamed_digests_hash(
    git_repo: Path, git, make_pdf, rename_source: bool
):
    _lecture_library(git_repo, git, make_pdf)
    old_sha = CourseManifest.load(git_repo / "Bio").get_lecture("digests/2026-08-12.md")["digest_sha"]

    rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle", rename_source=rename_source)

    digest = git_repo / "Bio" / "digests" / "2026-08-12.md"
    entry = CourseManifest.load(git_repo / "Bio").get_lecture("digests/2026-08-12.md")
    assert hash_file(digest) != old_sha  # the title is in the file now
    assert entry["digest_sha"] == hash_file(digest)  # so the next growth keeps its parts
    assert entry["parts"] == []
    assert _status(git_repo, git) == []  # the manifest went into the rename's commit


def test_rename_leaves_a_hand_edited_digest_stale_so_the_next_job_reseeds_its_parts(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf)
    digest = git_repo / "Bio" / "digests" / "2026-08-12.md"
    stored = CourseManifest.load(git_repo / "Bio").get_lecture("digests/2026-08-12.md")["digest_sha"]
    digest.write_text(digest.read_text() + "\nA line the user added by hand.\n")

    rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    entry = CourseManifest.load(git_repo / "Bio").get_lecture("digests/2026-08-12.md")
    assert entry["digest_sha"] == stored != hash_file(digest)


def test_rename_refuses_a_name_that_is_a_deleted_sources_path_in_the_manifest(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf)
    # `Taken.pdf` was digested and deleted (delete_sources_after_digest): no file, still a source.
    other = CourseManifest.load(git_repo / "Bio")
    other.record(
        DigestRecord(
            source_path="Bio/Taken.pdf", source_hash="h", page_count=1, start_page=1, end_page=1,
            digest_file="digests/2026-08-13.md", model_id="m", processing_path="pdf_images",
            generate_mode="single", chunk_count=None, digested_at="2026-08-13T00:00:00+00:00",
        )
    )
    other.set_source("Bio/Fingerprinted.pdf", SourceFingerprintState("h", 1, "pdf_image", ["f"], "t"))
    other.save()
    git(git_repo)("commit", "-q", "-am", "a deleted source")
    before, status = _tree(git_repo), _status(git_repo, git)

    for title in ("Taken", "Fingerprinted", "taken"):  # the last differs only in case (D16)
        with pytest.raises(LectureRenameError, match="already in that folder"):
            rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", title)

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert _tree(git_repo) == before and _status(git_repo, git) == status


def test_rename_moves_a_pending_flags_entry_to_the_new_path(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")

    result = rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert result["source_path"] == "Bio/Cardiac cycle.pdf"
    assert source_flags.read_all(git_repo) == {
        "Bio/Cardiac cycle.pdf": source_flags.SourceFlags(rebuild=True)
    }


def test_rename_of_a_source_with_no_flags_never_touches_the_flags_file(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)

    rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert not source_flags.flags_path(git_repo).exists()


def test_rename_whose_flags_cannot_move_changes_nothing(git_repo: Path, git, make_pdf, monkeypatch):
    from tests.test_source_flags import held_lock

    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    real_lock = source_flags._flags_lock
    # Every take of the flags lock gives up fast (the journal's too, which comes first).
    monkeypatch.setattr(source_flags, "_flags_lock", lambda path, _timeout: real_lock(path, 0.1))
    before, status = _tree(git_repo), _status(git_repo, git)

    with held_lock(git_repo):
        with pytest.raises(Exception, match="Couldn't update the library's flags. Try again."):
            rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert _tree(git_repo) == before and _status(git_repo, git) == status
    assert not (git_repo / ".arbor" / "courses.json").exists()


@pytest.mark.parametrize(
    "text",
    ["[]", "5", "null", '{"records": 5}', '{"records": [5]}', '{"sources": []}'],
)
def test_rename_refuses_a_course_manifest_of_the_wrong_shape_in_one_line(
    git_repo: Path, git, make_pdf, text: str
):
    # P7 C76/C77 twin: valid JSON that isn't a manifest used to end in a traceback.
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Bio" / "arbor-course.json").write_text(text)
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError) as refused:
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert str(refused.value) == "Couldn't read Bio/arbor-course.json: it isn't a course manifest."
    assert _tree(git_repo) == before


def test_rename_refuses_a_course_manifest_that_is_not_json_in_one_line(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Bio" / "arbor-course.json").write_text("{ torn")
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError) as refused:
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert str(refused.value).startswith("Couldn't read Bio/arbor-course.json: ")
    assert "\n" not in str(refused.value)
    assert _tree(git_repo) == before


@pytest.mark.parametrize("kind", ["absolute", "climbing"])
def test_rename_refuses_a_source_path_outside_the_library_before_touching_a_file(
    git_repo: Path, git, make_pdf, tmp_path: Path, kind: str
):
    # P7 C76/C77 twin: `/etc/hostname` in a manifest would have been renamed after the title.
    outside = tmp_path / "outside.pdf"
    make_pdf(outside, pages=1)
    outside_bytes = outside.read_bytes()
    _lecture_library(git_repo, git, make_pdf)
    manifest = CourseManifest.load(git_repo / "Bio")
    for rec in manifest.data["records"]:
        rec["source_path"] = str(outside) if kind == "absolute" else "../outside.pdf"
    manifest.save()
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError, match="isn't inside the library"):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    assert outside.read_bytes() == outside_bytes and not (tmp_path / "Cardiac cycle.pdf").exists()
    assert _tree(git_repo) == before
    assert not (git_repo / ".arbor" / "courses.json").exists()


def test_rename_whose_commit_fails_changes_nothing_and_says_so(git_repo: Path, git, make_pdf):
    # P4 C86: a failed commit used to leave the new file owed but the old path's deletion
    # staged and uncommitted for good, a half-done rename and a dirty tree that stops sync.
    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    before, status = _tree(git_repo), _status(git_repo, git)

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle", runner=_commit_fails)

    assert _tree(git_repo) == before
    assert _status(git_repo, git) == status  # nothing left staged either
    assert git(git_repo)("diff", "--cached", "--name-only") == ""
    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert source_flags.read_flags(git_repo, "Bio/lec.pdf").rebuild is True
    # No half of the rename is left for the next job's commit to pick up (the new file without
    # the old path's deletion, which `owed_paths` never takes while sources are kept).
    from arbor_worker.planning import owed_paths

    assert owed_paths(git_repo, "Bio", CourseManifest.load(git_repo / "Bio"), with_sources=True) == []
    # The same rename works once the commit does.
    assert rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")["source_renamed"]
    assert _status(git_repo, git) == []


# ---- P8: apply-auto-names (RFC D19, D22, I9, Q54, Q68, Q81, Q121) ----


def _add_deleted_source(git_repo: Path, git, source: str, digest_file: str = "digests/2026-08-13.md"):
    """A source the manifest names whose file is gone: digested, then deleted after digest."""
    course_dir = git_repo / source.split("/")[0]
    manifest = CourseManifest.load(course_dir)
    manifest.record(
        DigestRecord(
            source_path=source, source_hash="h", page_count=1, start_page=1, end_page=1,
            digest_file=digest_file, model_id="m", processing_path="pdf_images",
            generate_mode="single", chunk_count=None, digested_at="2026-08-13T00:00:00+00:00",
        )
    )
    manifest.save()
    git(git_repo)("commit", "-q", "-am", f"{source} was deleted after its digest")


def _head(git_repo: Path, git) -> str:
    return git(git_repo)("rev-parse", "HEAD").strip()


def _subject(git_repo: Path, git) -> str:
    return git(git_repo)("log", "-1", "--format=%s").strip()


def test_apply_auto_names_renames_a_flagged_source_to_its_lectures_title_name(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, source="Bio/Unit 2/03-lec.pdf", title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/Unit 2/03-lec.pdf", "auto_name")
    digest = git_repo / "Bio" / "digests" / "2026-08-12.md"
    digest_before = digest.read_bytes()
    lecture_before = CourseManifest.load(git_repo / "Bio").get_lecture("digests/2026-08-12.md")
    assert build_plan(git_repo, _settings()).pending == []

    moved = apply_auto_names(git_repo)

    new = "Bio/Unit 2/03-Cell Respiration.pdf"
    assert moved == [{"from": "Bio/Unit 2/03-lec.pdf", "to": new}]
    assert not (git_repo / "Bio/Unit 2/03-lec.pdf").exists() and (git_repo / new).is_file()
    manifest = CourseManifest.load(git_repo / "Bio")
    assert manifest.source_paths() == {new}
    assert [r["source_path"] for r in manifest.records()] == [new]
    assert digest.read_bytes() == digest_before  # the digest keeps its title and its dated name (D7)
    assert manifest.get_lecture("digests/2026-08-12.md") == lecture_before
    assert title_override(git_repo, "Bio", "digests/2026-08-12.md") is None  # no hand-set title (Q54)
    assert not (git_repo / ".arbor" / "courses.json").exists()
    assert source_flags.read_all(git_repo) == {}  # the flag is cleared
    assert _subject(git_repo, git) == f"lecture: name {new} after its title"
    assert _status(git_repo, git) == []
    assert build_plan(git_repo, _settings()).pending == []  # the renamed file is still current


def test_apply_auto_names_moves_the_sources_other_flags_with_the_file(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    for flag in ("auto_name", "rebuild"):
        source_flags.set_flag(git_repo, "Bio/lec.pdf", flag)

    apply_auto_names(git_repo)

    # Only `auto_name` is cleared; a pending rebuild follows the file to its new name (Q68).
    assert source_flags.read_all(git_repo) == {
        "Bio/Cell Respiration.pdf": source_flags.SourceFlags(rebuild=True)
    }


@pytest.mark.parametrize(
    ("taken", "expected"),
    [
        (["Bio/Cell Respiration.pdf"], "Bio/Cell Respiration-2.pdf"),  # a file on disk
        (["Bio/Cell Respiration.pdf", "Bio/Cell Respiration-2.pdf"], "Bio/Cell Respiration-3.pdf"),
        (["deleted:Bio/Cell Respiration.pdf"], "Bio/Cell Respiration-2.pdf"),  # a deleted source
        (["deleted:Bio/cell respiration.pdf"], "Bio/Cell Respiration-2.pdf"),  # whatever its case
        (["Bio/Cell Respiration.pdf", "deleted:Bio/Cell Respiration-2.pdf"], "Bio/Cell Respiration-3.pdf"),
    ],
)
def test_apply_auto_names_counts_up_past_a_name_on_disk_or_in_the_manifest(
    git_repo: Path, git, make_pdf, taken: list[str], expected: str
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    for number, name in enumerate(taken, start=3):
        if name.startswith("deleted:"):
            _add_deleted_source(git_repo, git, name.removeprefix("deleted:"), f"digests/2026-08-{10 + number}.md")
        else:
            make_pdf(git_repo / name, pages=1)
    git(git_repo)("add", "-A")
    git(git_repo)("commit", "-q", "-m", "names in use", "--allow-empty")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")

    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": expected}]

    assert (git_repo / expected).is_file()
    assert _status(git_repo, git) == []


def test_apply_auto_names_with_the_file_gone_moves_nothing_and_clears_the_flag(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    (git_repo / "Bio" / "lec.pdf").unlink()  # delete_sources_after_digest
    git(git_repo)("commit", "-q", "-am", "the source is deleted")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    before, head = _tree_but_flags(git_repo), _head(git_repo, git)

    assert apply_auto_names(git_repo) == []

    assert source_flags.read_all(git_repo) == {}
    assert _tree_but_flags(git_repo) == before and _head(git_repo, git) == head


def test_apply_auto_names_does_nothing_while_a_job_runs(git_repo: Path, git, make_pdf, monkeypatch):
    import arbor_worker.lecture_rename as mod

    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    monkeypatch.setattr(mod, "jobs_running", lambda root: True)
    before, head = _tree(git_repo), _head(git_repo, git)

    assert apply_auto_names(git_repo) == []

    assert source_flags.read_flags(git_repo, "Bio/lec.pdf").auto_name is True
    assert _tree(git_repo) == before and _head(git_repo, git) == head


@pytest.mark.parametrize("title", ["...", "///"])
def test_apply_auto_names_leaves_the_file_and_clears_the_flag_when_the_title_makes_no_name(
    git_repo: Path, git, make_pdf, title: str
):
    _lecture_library(git_repo, git, make_pdf, title=title)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    before, head = _tree_but_flags(git_repo), _head(git_repo, git)

    assert apply_auto_names(git_repo) == []

    assert (git_repo / "Bio" / "lec.pdf").is_file()
    assert source_flags.read_all(git_repo) == {}
    assert _tree_but_flags(git_repo) == before and _head(git_repo, git) == head


def test_apply_auto_names_leaves_a_source_already_named_after_its_title_and_clears_the_flag(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, source="Bio/Cell Respiration.pdf", title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/Cell Respiration.pdf", "auto_name")
    head = _head(git_repo, git)

    assert apply_auto_names(git_repo) == []

    assert (git_repo / "Bio" / "Cell Respiration.pdf").is_file()
    assert source_flags.read_all(git_repo) == {} and _head(git_repo, git) == head


def test_apply_auto_names_waits_for_a_source_that_has_no_lecture_yet(git_repo: Path, git, make_pdf):
    # Imported and flagged, not digested yet: the flag stays until there is a title to name it by.
    (git_repo / "Bio").mkdir()
    make_pdf(git_repo / "Bio" / "notes-2.pdf", pages=2)
    source_flags.set_flag(git_repo, "Bio/notes-2.pdf", "auto_name")
    before = _tree(git_repo)

    assert apply_auto_names(git_repo) == []

    assert source_flags.read_flags(git_repo, "Bio/notes-2.pdf").auto_name is True
    assert _tree(git_repo) == before


def test_apply_auto_names_leaves_a_held_back_source_as_the_user_left_it(git_repo: Path, git, make_pdf):
    # C134: a flagged source whose file the user overwrote with an unrelated one (uncommitted) is
    # held back by every job (`different`, no `rebuild`). Naming it after its old lecture's title
    # would commit the user's file as Arbor's `lecture: name ... after its title` and clear the
    # flag: no move, no commit, the flag kept, and neither a move nor a failure is reported.
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    make_pdf(git_repo / "Bio" / "lec.pdf", pages=2, text="Unrelated")
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.content_status, pending.rebuild) == ("different", False)
    head, before = _head(git_repo, git), _tree(git_repo)

    assert apply_auto_names(git_repo) == []

    assert _head(git_repo, git) == head
    assert _status(git_repo, git) == [" M Bio/lec.pdf"]
    assert _tree(git_repo) == before
    assert source_flags.read_flags(git_repo, "Bio/lec.pdf").auto_name is True


def test_apply_auto_names_still_names_a_flagged_source_that_is_not_held_back(
    git_repo: Path, git, make_pdf
):
    # C134: only the held-back source is skipped; its neighbour in the class, current and flagged,
    # is named after its title and committed alone: the overwritten file stays uncommitted.
    _two_flagged_sources(git_repo, git, make_pdf)
    make_pdf(git_repo / "Bio" / "a.pdf", pages=2, text="Unrelated")
    assert {p.path: p.content_status for p in build_plan(git_repo, _settings()).pending} == {
        "Bio/a.pdf": "different"
    }

    moved = apply_auto_names(git_repo)

    assert moved == [{"from": "Bio/b.pdf", "to": "Bio/Krebs Cycle.pdf"}]
    assert _subject(git_repo, git) == "lecture: name Bio/Krebs Cycle.pdf after its title"
    assert _status(git_repo, git) == [" M Bio/a.pdf"]
    assert source_flags.read_all(git_repo) == {"Bio/a.pdf": source_flags.SourceFlags(auto_name=True)}


def test_apply_auto_names_whose_source_cannot_be_checked_reports_it_and_names_the_rest(
    git_repo: Path, git, make_pdf
):
    # C134: deciding whether a source is held back must not stop the pass: a source it cannot
    # decide for (its file is no longer a readable PDF) is reported with its flag kept, the file
    # not moved, and the other flagged sources are named as before.
    _two_flagged_sources(git_repo, git, make_pdf)
    (git_repo / "Bio" / "a.pdf").write_bytes(b"this is not a pdf")

    with pytest.raises(AutoNameIncomplete) as incomplete:
        apply_auto_names(git_repo)

    assert incomplete.value.moved == [{"from": "Bio/b.pdf", "to": "Bio/Krebs Cycle.pdf"}]
    assert [path for path, _line in incomplete.value.failures] == ["Bio/a.pdf"]
    assert "Bio/a.pdf" in incomplete.value.failures[0][1]
    assert source_flags.read_flags(git_repo, "Bio/a.pdf").auto_name is True
    assert (git_repo / "Bio" / "a.pdf").read_bytes() == b"this is not a pdf"


def test_apply_auto_names_whose_commit_fails_changes_nothing_and_keeps_the_flag(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    before, status = _tree(git_repo), _status(git_repo, git)

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        apply_auto_names(git_repo, runner=_commit_fails)

    assert _tree(git_repo) == before and _status(git_repo, git) == status
    assert git(git_repo)("diff", "--cached", "--name-only") == ""
    assert source_flags.read_flags(git_repo, "Bio/lec.pdf").auto_name is True
    # The next idle retries, and it works.
    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": "Bio/Cell Respiration.pdf"}]


def test_apply_auto_names_whose_flags_are_locked_changes_nothing(git_repo: Path, git, make_pdf, monkeypatch):
    from tests.test_source_flags import held_lock

    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    real_lock = source_flags._flags_lock
    # Every take of the flags lock gives up fast (the journal's too, which comes first).
    monkeypatch.setattr(source_flags, "_flags_lock", lambda path, _timeout: real_lock(path, 0.1))
    before, status = _tree(git_repo), _status(git_repo, git)

    with held_lock(git_repo):
        with pytest.raises(Exception, match="Couldn't update the library's flags. Try again."):
            apply_auto_names(git_repo)

    assert _tree(git_repo) == before and _status(git_repo, git) == status


class _NoProvider:
    """A provider a job must never call."""

    name = "none"
    calls: list = []

    def run(self, request):
        raise AssertionError("a job that only keeps a lecture makes no provider call")


def test_a_flagged_source_whose_job_only_kept_a_lecture_is_renamed_like_any_flagged_source(git_repo: Path):
    import io

    from arbor_worker.events import EventEmitter
    from arbor_worker.pipeline import run_update
    from multi_lecture_fixture import build_multi_lecture_library

    # Lectures on 1-18 and 19-20, the file cut to 18 pages: the second lecture is kept (D6).
    lib = build_multi_lecture_library(git_repo, [(1, 18), (19, 20)])
    lib.cut(18)
    lib.commit("the file is cut")
    source_flags.set_flag(git_repo, lib.source_rel, "auto_name")

    res = run_update(git_repo, "m", _NoProvider(), EventEmitter(io.StringIO()), lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    # The job neither set nor cleared the flag (Q121), ...
    assert source_flags.read_flags(git_repo, lib.source_rel).auto_name is True
    # ... so it is renamed when the library goes idle, after the first lecture, the one whose
    # record comes first in the manifest, as for any flagged source with a lecture.
    assert apply_auto_names(git_repo) == [
        {"from": "Biology/a.pdf", "to": "Biology/Lecture 1.pdf"}
    ]
    assert source_flags.read_all(git_repo) == {}
    assert lib.manifest().source_paths() == {"Biology/Lecture 1.pdf"}
    assert build_plan(git_repo, lib.settings).pending == []


# ---- P8: split-source, New lecture (RFC D8, I8, Q65, Q66, Q89) ----


def test_split_source_moves_a_source_to_a_second_name_and_flags_it_auto_name(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, source="Bio/Unit 2/notes.pdf")
    source_flags.set_flag(git_repo, "Bio/Unit 2/notes.pdf", "rebuild")
    manifest_before = (git_repo / "Bio" / "arbor-course.json").read_bytes()
    pdf = (git_repo / "Bio/Unit 2/notes.pdf").read_bytes()

    result = split_source(git_repo, "Bio", "Bio/Unit 2/notes.pdf")

    new = "Bio/Unit 2/notes-2.pdf"
    assert result == {"from": "Bio/Unit 2/notes.pdf", "to": new}
    assert not (git_repo / "Bio/Unit 2/notes.pdf").exists() and (git_repo / new).read_bytes() == pdf
    # The old lecture is left as a lecture whose source is gone: its records are not touched.
    assert (git_repo / "Bio" / "arbor-course.json").read_bytes() == manifest_before
    assert source_flags.read_all(git_repo) == {new: source_flags.SourceFlags(auto_name=True, rebuild=True)}
    assert _subject(git_repo, git) == f"lecture: keep {new} as a new file"
    # One commit holds the move and nothing else.
    assert sorted(git(git_repo)("show", "--no-renames", "--name-only", "--format=", "HEAD").splitlines()) == sorted(
        ["Bio/Unit 2/notes.pdf", new]
    )
    assert _status(git_repo, git) == []


@pytest.mark.parametrize(
    ("taken", "expected"),
    [
        (["Bio/lec-2.pdf"], "Bio/lec-3.pdf"),  # a file on disk
        (["deleted:Bio/lec-2.pdf"], "Bio/lec-3.pdf"),  # a deleted keep-both source's manifest path (Q65)
        (["Bio/lec-2.pdf", "deleted:Bio/lec-3.pdf"], "Bio/lec-4.pdf"),
        (["deleted:Bio/LEC-2.pdf"], "Bio/lec-3.pdf"),  # whatever its case
    ],
)
def test_split_source_counts_up_past_a_name_on_disk_or_in_the_manifest(
    git_repo: Path, git, make_pdf, taken: list[str], expected: str
):
    _lecture_library(git_repo, git, make_pdf)
    for number, name in enumerate(taken, start=3):
        if name.startswith("deleted:"):
            _add_deleted_source(git_repo, git, name.removeprefix("deleted:"), f"digests/2026-08-{10 + number}.md")
        else:
            make_pdf(git_repo / name, pages=1)
    git(git_repo)("add", "-A")
    git(git_repo)("commit", "-q", "-m", "names in use", "--allow-empty")

    assert split_source(git_repo, "Bio", "Bio/lec.pdf") == {"from": "Bio/lec.pdf", "to": expected}

    assert _status(git_repo, git) == []
    assert source_flags.read_flags(git_repo, expected).auto_name is True


@pytest.mark.parametrize(
    "path",
    [
        "Bio/ghost.pdf",  # not a source of the class
        "Bio/unlisted.pdf",  # a file of the class on disk that no manifest entry names
        "Bio/lec.pdf/../lec.pdf",  # not a plain path
        "Bio/./lec.pdf",
        "Chem/x.pdf",  # another class
        "/etc/hostname",
        "../lec.pdf",
        "Bio",
        "",
    ],
)
def test_split_source_rejects_a_path_that_is_not_a_source_of_the_class(
    git_repo: Path, git, make_pdf, path: str
):
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Chem" / "x.pdf", pages=1)
    make_pdf(git_repo / "Bio" / "unlisted.pdf", pages=1)
    git(git_repo)("add", "-A")
    git(git_repo)("commit", "-q", "-m", "another class")
    before, status, head = _tree(git_repo), _status(git_repo, git), _head(git_repo, git)

    with pytest.raises(LectureRenameError) as refused:
        split_source(git_repo, "Bio", path)

    assert str(refused.value) == "Invalid path"
    assert _tree(git_repo) == before and _status(git_repo, git) == status and _head(git_repo, git) == head
    assert not source_flags.flags_path(git_repo).exists()


def test_split_source_rejects_a_source_whose_file_is_not_on_disk(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Bio" / "lec.pdf").unlink()
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError, match="^Invalid path$"):
        split_source(git_repo, "Bio", "Bio/lec.pdf")

    assert _tree(git_repo) == before


def test_split_source_whose_commit_fails_changes_nothing(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    before, status = _tree(git_repo), _status(git_repo, git)

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        split_source(git_repo, "Bio", "Bio/lec.pdf", runner=_commit_fails)

    assert _tree(git_repo) == before and _status(git_repo, git) == status
    assert git(git_repo)("diff", "--cached", "--name-only") == ""
    assert source_flags.read_all(git_repo) == {"Bio/lec.pdf": source_flags.SourceFlags(rebuild=True)}


def test_split_source_refuses_a_course_manifest_of_the_wrong_shape_in_one_line(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Bio" / "arbor-course.json").write_text("[]")
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError) as refused:
        split_source(git_repo, "Bio", "Bio/lec.pdf")

    assert str(refused.value) == "Couldn't read Bio/arbor-course.json: it isn't a course manifest."
    assert _tree(git_repo) == before


# ---- P8 fix round 1: what a rename checks, how it fails, what a crash leaves ----


def test_rename_refuses_a_name_a_file_in_the_folder_has_in_another_case(git_repo: Path, git, make_pdf):
    # F94: the clash check on disk is as blind to case as the manifest check and the auto-name's
    # free-name search (D16): "cell respiration.pdf" is "Cell Respiration.pdf" on a Mac or Windows.
    _lecture_library(git_repo, git, make_pdf, title="Old")
    make_pdf(git_repo / "Bio" / "cell respiration.pdf", pages=1)
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError, match='A file named "Cell Respiration.pdf" is already in that folder'):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cell Respiration")

    assert _tree(git_repo) == before


def test_rename_to_another_case_of_its_own_name_still_works(git_repo: Path, git, make_pdf):
    # The one file the case-blind check must not count is the lecture's own.
    _lecture_library(git_repo, git, make_pdf, title="Old")

    result = rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "LEC")

    assert result["source_path"] == "Bio/LEC.pdf"
    assert sorted(p.name for p in (git_repo / "Bio").glob("*.pdf")) == ["LEC.pdf"]


class _Killed(BaseException):
    """The worker process dies: not an error any `except` can catch and undo."""


def _killed_at(word: str):
    """A git runner that kills the worker on the git call that names `word` (`add`, `commit`)."""

    def runner(cmd, *args, **kwargs):
        if word in cmd:
            raise _Killed(word)
        return subprocess.run(cmd, *args, **kwargs)

    return runner


def _next_job(root: Path, provider=None):
    import io

    from arbor_worker.events import EventEmitter
    from arbor_worker.pipeline import run_update

    return run_update(root, "m", provider or _NoProvider(), EventEmitter(io.StringIO()), _settings())


def _tracked(git_repo: Path, git) -> set[str]:
    return set(git(git_repo)("ls-files").splitlines())


# -- F90: a worker killed between a move and its commit leaves the whole move owed --


@pytest.mark.parametrize("killed_at", ["add", "commit"])
def test_a_killed_split_source_is_committed_whole_by_the_next_job(
    git_repo: Path, git, make_pdf, killed_at: str
):
    from prompt_marked_fake import PromptMarkedFake

    _lecture_library(git_repo, git, make_pdf, source="Bio/notes.pdf")

    with pytest.raises(_Killed):
        split_source(git_repo, "Bio", "Bio/notes.pdf", runner=_killed_at(killed_at))
    assert (git_repo / "Bio" / "notes-2.pdf").is_file() and not (git_repo / "Bio" / "notes.pdf").exists()

    _next_job(
        git_repo,
        PromptMarkedFake(
            "# New\n## Overview\nThis overview is definitely long enough to pass.\n"
            "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
        ),
    )

    assert _status(git_repo, git) == []
    assert "Bio/notes.pdf" not in _tracked(git_repo, git)
    assert {"Bio/notes-2.pdf", "Bio/digests/2026-08-12.md"} <= _tracked(git_repo, git)


def test_a_source_the_user_deleted_stays_the_users_change_beside_a_killed_rename(
    git_repo: Path, git, make_pdf
):
    # The owed deletion is only the move's: another tracked source the user deleted by hand stays
    # an uncommitted change of theirs (P4's rule), even when the same class owes a commit.
    _lecture_library(git_repo, git, make_pdf, title="Old")
    make_pdf(git_repo / "Bio" / "other.pdf", pages=2, text="Other")
    _digest(git_repo, "Bio/other.pdf", "digests/2026-08-14.md", "Other")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "other")
    (git_repo / "Bio" / "other.pdf").unlink()

    with pytest.raises(_Killed):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cell Respiration", runner=_killed_at("add"))
    _next_job(git_repo)

    assert _status(git_repo, git) == [" D Bio/other.pdf"]


# -- F91: one source that can't be named does not stop the others --


def test_source_file_name_stays_inside_what_a_file_system_allows_in_bytes():
    title = "細胞" * 50  # 100 characters, 300 bytes
    name = source_file_name(title, "x.pdf")
    # Room is left for the `-2` ... `-9999` a taken name counts up through.
    assert name is not None and name.endswith(".pdf") and len(name.encode("utf-8")) + len("-9999") <= 255
    assert name.startswith("細胞細胞")
    # A name is cut between characters, never inside one.
    assert name.encode("utf-8").decode("utf-8") == name
    # An extension too long to leave room for a name gives no usable name (Q81).
    assert source_file_name("Cells", "x." + "e" * 250) is None


def test_apply_auto_names_names_a_source_whose_title_is_long_in_bytes(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf, source="Bio/a.pdf", title="細胞" * 50)
    make_pdf(git_repo / "Bio" / "b.pdf", pages=2, text="Other")
    _digest(git_repo, "Bio/b.pdf", "digests/2026-08-14.md", "Krebs Cycle")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "b")
    for path in ("Bio/a.pdf", "Bio/b.pdf"):
        source_flags.set_flag(git_repo, path, "auto_name")

    moved = apply_auto_names(git_repo)

    assert [m["from"] for m in moved] == ["Bio/a.pdf", "Bio/b.pdf"]
    assert (git_repo / "Bio" / "Krebs Cycle.pdf").is_file()
    assert source_flags.read_all(git_repo) == {}
    assert _status(git_repo, git) == []


def _commit_fails_naming(text: str):
    """A git runner that refuses the commit whose message holds `text`, the rest real."""

    def runner(cmd, *args, **kwargs):
        if "commit" in cmd and any(text in part for part in cmd):
            return subprocess.CompletedProcess(cmd, 1, "", f"hook refused {text}")
        return subprocess.run(cmd, *args, **kwargs)

    return runner


def _two_flagged_sources(git_repo: Path, git, make_pdf) -> None:
    _lecture_library(git_repo, git, make_pdf, source="Bio/a.pdf", title="Cell Respiration")
    make_pdf(git_repo / "Bio" / "b.pdf", pages=2, text="Other")
    _digest(git_repo, "Bio/b.pdf", "digests/2026-08-14.md", "Krebs Cycle")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "b")
    for path in ("Bio/a.pdf", "Bio/b.pdf"):
        source_flags.set_flag(git_repo, path, "auto_name")


def test_apply_auto_names_whose_journal_cannot_be_cleared_after_its_commit_still_reports_the_move(
    git_repo: Path, git, make_pdf, monkeypatch
):
    # The move is made and committed; only its journal record is left, and the next reader of it
    # (here the next idle) forgets it.
    from arbor_worker.source_flags import FlagsLockError

    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    real = source_flags.end_move

    def locked(root, move_id, *, restore_flags=False, **kwargs):
        if not restore_flags:
            raise FlagsLockError()
        return real(root, move_id, restore_flags=restore_flags, **kwargs)

    monkeypatch.setattr(source_flags, "end_move", locked)

    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": "Bio/Cell Respiration.pdf"}]
    assert _status(git_repo, git) == []
    assert [m["phase"] for m in source_flags.pending_moves(git_repo)] == ["applied"]
    monkeypatch.undo()
    assert source_flags.read_all(git_repo) == {}
    assert apply_auto_names(git_repo) == []
    assert source_flags.pending_moves(git_repo) == []


def test_a_source_that_fails_keeps_its_flag_and_is_reported_while_the_rest_are_named(
    git_repo: Path, git, make_pdf
):
    from arbor_worker.lecture_rename import AutoNameIncomplete

    _two_flagged_sources(git_repo, git, make_pdf)

    with pytest.raises(AutoNameIncomplete) as incomplete:
        apply_auto_names(git_repo, runner=_commit_fails_naming("Cell Respiration"))

    # The one after the failing one is named, and the caller is told what moved ...
    assert incomplete.value.moved == [{"from": "Bio/b.pdf", "to": "Bio/Krebs Cycle.pdf"}]
    assert (git_repo / "Bio" / "Krebs Cycle.pdf").is_file()
    # ... and which one failed, and why, in one line each.
    assert [path for path, _ in incomplete.value.failures] == ["Bio/a.pdf"]
    assert "hook refused Cell Respiration" in str(incomplete.value)
    assert isinstance(incomplete.value, LectureRenameError)
    # The failing source is exactly as it was, flag included; the next idle retries it.
    assert (git_repo / "Bio" / "a.pdf").is_file()
    assert source_flags.read_all(git_repo) == {"Bio/a.pdf": source_flags.SourceFlags(auto_name=True)}
    assert _status(git_repo, git) == []
    assert apply_auto_names(git_repo) == [{"from": "Bio/a.pdf", "to": "Bio/Cell Respiration.pdf"}]


# -- F92, F93: the flags a failed move puts back, and the ones it must not carry over --


def test_split_source_whose_commit_fails_keeps_an_auto_name_the_source_had(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf, source="Bio/notes.pdf")
    source_flags.set_flag(git_repo, "Bio/notes.pdf", "auto_name")
    source_flags.set_flag(git_repo, "Bio/notes-2.pdf", "replace_pending")  # left over at the free name
    flags_before = source_flags.flags_path(git_repo).read_text()

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        split_source(git_repo, "Bio", "Bio/notes.pdf", runner=_commit_fails)

    assert source_flags.flags_path(git_repo).read_text() == flags_before


def test_apply_auto_names_whose_commit_fails_leaves_the_flags_exactly_as_they_were(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    source_flags.set_flag(git_repo, "Bio/Cell Respiration.pdf", "replace_pending")  # left over
    flags_before = source_flags.flags_path(git_repo).read_text()

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        apply_auto_names(git_repo, runner=_commit_fails)

    assert source_flags.flags_path(git_repo).read_text() == flags_before


def test_rename_whose_commit_fails_leaves_the_flags_exactly_as_they_were(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    source_flags.set_flag(git_repo, "Bio/Cardiac cycle.pdf", "replace_pending")  # left over
    flags_before = source_flags.flags_path(git_repo).read_text()

    with pytest.raises(LectureRenameError, match="hook refused the commit"):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle", runner=_commit_fails)

    assert source_flags.flags_path(git_repo).read_text() == flags_before


def test_split_source_does_not_give_the_new_file_a_leftover_flags_entry(git_repo: Path, git, make_pdf):
    # An entry for `notes-2.pdf` that no file and no record holds (an import whose copy failed).
    _lecture_library(git_repo, git, make_pdf, source="Bio/notes.pdf")
    source_flags.set_flag(git_repo, "Bio/notes-2.pdf", "replace_pending")

    result = split_source(git_repo, "Bio", "Bio/notes.pdf")

    assert result["to"] == "Bio/notes-2.pdf"
    assert source_flags.read_all(git_repo) == {"Bio/notes-2.pdf": source_flags.SourceFlags(auto_name=True)}


def test_apply_auto_names_does_not_give_the_renamed_file_a_leftover_flags_entry(
    git_repo: Path, git, make_pdf
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    source_flags.set_flag(git_repo, "Bio/Cell Respiration.pdf", "replace_pending")

    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": "Bio/Cell Respiration.pdf"}]

    assert source_flags.read_all(git_repo) == {}


@pytest.mark.parametrize("old_has_flags", [True, False])
def test_rename_does_not_give_the_renamed_file_a_leftover_flags_entry(
    git_repo: Path, git, make_pdf, old_has_flags: bool
):
    _lecture_library(git_repo, git, make_pdf)
    if old_has_flags:
        source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    source_flags.set_flag(git_repo, "Bio/Cardiac cycle.pdf", "replace_pending")

    rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle")

    expected = {"Bio/Cardiac cycle.pdf": source_flags.SourceFlags(rebuild=True)} if old_has_flags else {}
    assert source_flags.read_all(git_repo) == expected


# -- F95: Rename lecture holds the library's git lock, and says when its undo can't unstage --


def _lock_probe(root: Path):
    """A git runner that notes, for each call, whether the library's git lock is held right now."""
    import fcntl
    import os

    calls: list[tuple[str, bool]] = []

    def held() -> bool:
        fd = os.open(root / ".git" / "arbor-locks" / "git.lock", os.O_CREAT | os.O_RDWR, 0o644)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        finally:
            os.close(fd)  # closing the descriptor frees a lock this probe took
        return False

    def runner(cmd, *args, **kwargs):
        verb = next((word for word in cmd if word in ("status", "add", "commit", "reset")), None)
        if verb is not None:
            calls.append((verb, held()))
        return _commit_fails(cmd, *args, **kwargs)

    runner.calls = calls  # type: ignore[attr-defined]
    return runner


def test_rename_lecture_holds_the_git_lock_from_its_check_to_its_undo(git_repo: Path, git, make_pdf):
    _lecture_library(git_repo, git, make_pdf)
    (git_repo / ".git" / "arbor-locks").mkdir(exist_ok=True)
    probe = _lock_probe(git_repo)

    with pytest.raises(LectureRenameError):
        rename_lecture(git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle", runner=probe)

    assert {verb for verb, _ in probe.calls} == {"status", "add", "commit", "reset"}
    assert all(held for _, held in probe.calls), probe.calls


def _commit_and_unstage_fail(cmd, *args, **kwargs):
    if "reset" in cmd:
        return subprocess.CompletedProcess(cmd, 128, "", "fatal: Unable to create index.lock")
    return _commit_fails(cmd, *args, **kwargs)


@pytest.mark.parametrize("flow", ["rename", "auto-name", "split"])
def test_a_move_whose_undo_cannot_unstage_says_so_and_still_puts_everything_back(
    git_repo: Path, git, make_pdf, flow: str
):
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    before = _tree(git_repo)
    moves = {
        "rename": lambda: rename_lecture(
            git_repo, "Bio", "digests/2026-08-12.md", "Cardiac cycle", runner=_commit_and_unstage_fail
        ),
        "auto-name": lambda: apply_auto_names(git_repo, runner=_commit_and_unstage_fail),
        "split": lambda: split_source(git_repo, "Bio", "Bio/lec.pdf", runner=_commit_and_unstage_fail),
    }

    with pytest.raises(LectureRenameError) as refused:
        moves[flow]()

    message = str(refused.value)
    assert "hook refused the commit" in message
    assert "Unable to create index.lock" in message and "unstage" in message
    assert _tree(git_repo) == before  # the files and flags are put back all the same


# ---- P8 fix 2: a worker killed at any step of a move (F97-F102) -------------------------------
#
# Rename lecture, the auto-name and New lecture are each a run of steps on several files: the
# source file, the digest's title, the manifest, the title override, the flags, the commit. A
# journal record written before the first step lets whatever runs next finish a half-done move
# from the record, so a kill between any two steps ends in one of two states: nothing was done,
# or the whole move is committed with its flags beside its file.

import dataclasses  # noqa: E402

from arbor_worker import lecture_rename  # noqa: E402

_KILL_POINTS = ["begin", "file", "moved", "digest", "manifest", "title", "flags", "applied", "add", "commit", "end"]
_DIGEST = "digests/2026-08-12.md"


def _kill_at(monkeypatch, point: str):
    """Arm a kill just before the step `point` of a move, and return the git runner to run the
    flow with. A kill is a BaseException: no `except Exception` runs, so nothing is undone."""
    if point in ("add", "commit"):
        return _killed_at(point)
    if point in ("moved", "applied"):  # the journal marks the move `moved`, then `applied`
        real_set_phase = source_flags.set_move_phase

        def set_phase(root, move_id, phase, **kwargs):
            if phase == point:
                raise _Killed(point)
            return real_set_phase(root, move_id, phase, **kwargs)

        monkeypatch.setattr(source_flags, "set_move_phase", set_phase)
        return subprocess.run
    owner, name = {
        "begin": (source_flags, "begin_move"),
        "file": (lecture_rename, "_step_file"),
        "digest": (lecture_rename, "_step_digest"),
        "manifest": (lecture_rename, "_step_manifest"),
        "title": (lecture_rename, "_step_title"),
        "flags": (lecture_rename, "_step_flags"),
        "applied": (source_flags, "set_move_phase"),
        "end": (source_flags, "end_move"),
    }[point]

    def killed(*args, **kwargs):
        raise _Killed(point)

    monkeypatch.setattr(owner, name, killed)
    return subprocess.run


@dataclasses.dataclass
class _Flow:
    """One of the three flows that move a source, set up, with where it ends."""

    run: object  # run(runner) -> whatever the flow returns
    start: str  # the source's path before the move
    moved_to: str  # ... and after it
    manifest_after: str  # the one source path the manifest names after the move
    flags_before: dict
    flags_after: dict
    retitled: bool  # whether the move sets the lecture's title


def _set_up(flow: str, git_repo: Path, git, make_pdf) -> _Flow:
    held = source_flags.SourceFlags(replace_pending=True)  # a flag no job acts on, to follow the file
    if flow == "rename":
        _lecture_library(git_repo, git, make_pdf, title="Old")
        source_flags.update_flags(git_repo, "Bio/lec.pdf", set=["replace_pending"])
        return _Flow(
            lambda runner: rename_lecture(git_repo, "Bio", _DIGEST, "Cell Respiration", runner=runner),
            "Bio/lec.pdf", "Bio/Cell Respiration.pdf", "Bio/Cell Respiration.pdf",
            {"Bio/lec.pdf": held}, {"Bio/Cell Respiration.pdf": held}, True,
        )  # fmt: skip
    if flow == "auto":
        _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
        source_flags.update_flags(git_repo, "Bio/lec.pdf", set=["auto_name", "replace_pending"])
        return _Flow(
            lambda runner: apply_auto_names(git_repo, runner=runner),
            "Bio/lec.pdf", "Bio/Cell Respiration.pdf", "Bio/Cell Respiration.pdf",
            {"Bio/lec.pdf": dataclasses.replace(held, auto_name=True)}, {"Bio/Cell Respiration.pdf": held}, False,
        )  # fmt: skip
    _lecture_library(git_repo, git, make_pdf, source="Bio/notes.pdf")
    source_flags.update_flags(git_repo, "Bio/notes.pdf", set=["replace_pending"])
    return _Flow(
        lambda runner: split_source(git_repo, "Bio", "Bio/notes.pdf", runner=runner),
        "Bio/notes.pdf", "Bio/notes-2.pdf", "Bio/notes.pdf",
        {"Bio/notes.pdf": held}, {"Bio/notes-2.pdf": dataclasses.replace(held, auto_name=True)}, False,
    )  # fmt: skip


def _assert_settled(git_repo: Path, git, flow: _Flow, *, done: bool) -> None:
    """The one state a killed move may end in once the next thing has run: nothing done, or the
    whole move committed, with one source and one lecture and the flags beside the file."""
    expected = flow.moved_to if done else flow.start
    bio = git_repo / "Bio"
    assert sorted(p.relative_to(git_repo).as_posix() for p in bio.glob("*.pdf")) == [expected]
    manifest = CourseManifest.load(bio)
    assert manifest.source_paths() == {flow.manifest_after if done else flow.start}
    assert {r["digest_file"] for r in manifest.records()} == {_DIGEST}
    assert source_flags.read_all(git_repo) == (flow.flags_after if done else flow.flags_before)
    assert _status(git_repo, git) == []
    tracked = _tracked(git_repo, git)
    assert expected in tracked and (flow.start in tracked) == (not done)
    if flow.retitled:
        title = "Cell Respiration" if done else None
        assert title_override(git_repo, "Bio", _DIGEST) == title
        assert (f"# {title or 'Old'}\n") in (bio / _DIGEST).read_text()
        assert (".arbor/courses.json" in tracked) == done
    lecture = manifest.get_lecture(_DIGEST)
    assert lecture["digest_sha"] == hash_file(bio / _DIGEST)  # the next job does not reseed it (Q63)
    # Once every reader has run the journal is empty, and with nothing in it nothing is held.
    build_plan(git_repo, _settings())
    assert source_flags.pending_moves(git_repo) == []


@pytest.mark.parametrize("next_up", ["job", "idle"])
@pytest.mark.parametrize("point", _KILL_POINTS)
@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_worker_killed_at_any_step_of_a_move_ends_with_nothing_done_or_the_whole_move_committed(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, point: str, next_up: str
):
    flow = _set_up(flow_name, git_repo, git, make_pdf)

    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, point))
    monkeypatch.undo()

    if next_up == "job":
        res = _next_job(git_repo)  # no provider: a second digest of the moved file would fail it
        assert (res.processed, res.failed) == (0, 0)
    else:
        apply_auto_names(git_repo)

    # A kill before the journal was written did nothing. The idle that follows names a flagged
    # source whatever happened before (it is the auto-name's own next run).
    done = point != "begin" or (flow_name == "auto" and next_up == "idle")
    _assert_settled(git_repo, git, flow, done=done)


@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_move_made_while_git_could_not_say_it_is_a_work_tree_is_committed_by_the_next_job(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str
):
    # A move that finds nothing to commit to is still a move: it stays in the journal for whatever
    # runs next in a work tree, or its deletion of the old path is owed by nobody (F90).
    flow = _set_up(flow_name, git_repo, git, make_pdf)
    monkeypatch.setattr(lecture_rename, "_is_git_work_tree", lambda *args, **kwargs: False)
    flow.run(subprocess.run)
    monkeypatch.undo()

    res = _next_job(git_repo)

    assert (res.processed, res.failed) == (0, 0)
    _assert_settled(git_repo, git, flow, done=True)


@pytest.mark.parametrize("point", ["begin", "file", "manifest", "flags", "applied", "add", "commit", "end"])
@pytest.mark.parametrize("flow_name", ["rename", "auto"])
def test_a_worker_killed_at_any_step_of_a_move_lets_the_next_rename_succeed(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, point: str
):
    # F97: the next Rename lecture used to commit only its own move, so the first move's deletion
    # of the old path was owed by nobody, and after a kill at `git add` it was refused outright.
    flow = _set_up(flow_name, git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, point))
    monkeypatch.undo()

    result = rename_lecture(git_repo, "Bio", _DIGEST, "Glycolysis")

    assert result["source_path"] == "Bio/Glycolysis.pdf"
    _next_job(git_repo)
    assert _status(git_repo, git) == []
    assert sorted(p.name for p in (git_repo / "Bio").glob("*.pdf")) == ["Glycolysis.pdf"]
    assert CourseManifest.load(git_repo / "Bio").source_paths() == {"Bio/Glycolysis.pdf"}
    assert _tracked(git_repo, git) >= {"Bio/Glycolysis.pdf", ".arbor/courses.json"}
    assert not {"Bio/lec.pdf", "Bio/Cell Respiration.pdf"} & _tracked(git_repo, git)
    # The flags follow the file through both moves. A kill before the journal was written did
    # nothing, so the auto-name's own flag is still there.
    flags = source_flags.SourceFlags(replace_pending=True, auto_name=flow_name == "auto" and point == "begin")
    assert source_flags.read_all(git_repo) == {"Bio/Glycolysis.pdf": flags}


@pytest.mark.parametrize("point", ["begin", "file", "manifest", "flags", "applied", "add", "commit", "end"])
def test_a_worker_killed_at_any_step_of_a_move_lets_the_next_split_succeed(
    git_repo: Path, git, make_pdf, monkeypatch, point: str
):
    flow = _set_up("split", git_repo, git, make_pdf)
    make_pdf(git_repo / "Bio" / "other.pdf", pages=2, text="Other")
    _digest(git_repo, "Bio/other.pdf", "digests/2026-08-14.md", "Other")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "other")
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, point))
    monkeypatch.undo()

    result = split_source(git_repo, "Bio", "Bio/other.pdf")

    assert result == {"from": "Bio/other.pdf", "to": "Bio/other-2.pdf"}
    assert _status(git_repo, git) == []
    done = point != "begin"
    assert sorted(p.name for p in (git_repo / "Bio").glob("*.pdf")) == [
        "notes-2.pdf" if done else "notes.pdf",
        "other-2.pdf",
    ]
    assert source_flags.pending_moves(git_repo) == []


def test_a_worker_killed_while_saving_the_manifest_does_not_make_the_moved_file_a_second_lecture(
    git_repo: Path, git, make_pdf, monkeypatch
):
    # F99: the file had moved and the manifest still named the old path, so the next job digested
    # the same file again as a lecture of its own, a provider call and a second lecture.
    _lecture_library(git_repo, git, make_pdf, title="Cell Respiration")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")

    def killed(self):
        raise _Killed("save")

    monkeypatch.setattr(CourseManifest, "save", killed)
    with pytest.raises(_Killed):
        apply_auto_names(git_repo)
    monkeypatch.undo()
    assert (git_repo / "Bio" / "Cell Respiration.pdf").is_file()  # the file moved, the manifest did not

    res = _next_job(git_repo)  # a provider call fails the job: there is nothing to digest

    assert (res.processed, res.failed) == (0, 0)
    manifest = CourseManifest.load(git_repo / "Bio")
    assert {r["digest_file"] for r in manifest.records()} == {_DIGEST}
    assert manifest.source_paths() == {"Bio/Cell Respiration.pdf"}
    assert _status(git_repo, git) == []


@pytest.mark.parametrize("point", ["file", "digest", "manifest", "title", "flags"])
@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_worker_killed_around_the_flags_move_keeps_the_sources_flags_with_the_file(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, point: str
):
    # F98: a kill that left the flags on a path no file has (the file moved, the flags did not yet)
    # let `drop_stale` delete the entry, and the source was never named. The move is in the
    # journal, so its paths are spared until the next flow finishes it.
    flow = _set_up(flow_name, git_repo, git, make_pdf)
    source_flags.update_flags(git_repo, flow.start, set=["rebuild"])
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, point))
    monkeypatch.undo()

    assert source_flags.drop_stale(git_repo) == []  # between the kill and the next flow
    apply_auto_names(git_repo)
    apply_auto_names(git_repo)
    source_flags.drop_stale(git_repo)

    (file,) = [p.relative_to(git_repo).as_posix() for p in (git_repo / "Bio").glob("*.pdf")]
    assert source_flags.read_flags(git_repo, file).rebuild is True
    assert set(source_flags.read_all(git_repo)) == {file}


def test_a_move_whose_new_name_was_taken_while_the_worker_was_dead_is_dropped_and_nothing_is_done(
    git_repo: Path, git, make_pdf, monkeypatch
):
    flow = _set_up("auto", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    (git_repo / "Bio" / "Cell Respiration.pdf").write_bytes(b"the user's own file")
    before = _tree(git_repo)

    # The recovery leaves both files alone and forgets the move; the flagged source is then named
    # by the same run, past the name the user took.
    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": "Bio/Cell Respiration-2.pdf"}]

    assert (git_repo / "Bio" / "Cell Respiration.pdf").read_bytes() == b"the user's own file"
    assert (git_repo / "Bio" / "Cell Respiration-2.pdf").is_file() and not (git_repo / "Bio" / "lec.pdf").exists()
    assert source_flags.read_all(git_repo) == {
        "Bio/Cell Respiration-2.pdf": source_flags.SourceFlags(replace_pending=True)
    }
    assert before != _tree(git_repo)
    assert source_flags.pending_moves(git_repo) == []


def test_a_renames_source_name_taken_while_the_worker_was_dead_leaves_the_lecture_as_it_was(
    git_repo: Path, git, make_pdf, monkeypatch
):
    # The file is the first step: its name taken means none of the others ran, or the digest
    # would be retitled and the manifest saved for a file that never moved.
    flow = _set_up("rename", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    taken = git_repo / "Bio" / "Cell Respiration.pdf"
    taken.write_bytes(b"the user's own file")

    assert lecture_rename.recover_moves(git_repo, commit=False) == []  # what a job's plan does

    assert taken.read_bytes() == b"the user's own file" and (git_repo / "Bio" / "lec.pdf").is_file()
    assert "# Old\n" in (git_repo / "Bio" / _DIGEST).read_text()
    assert CourseManifest.load(git_repo / "Bio").source_paths() == {"Bio/lec.pdf"}
    assert title_override(git_repo, "Bio", _DIGEST) is None
    assert source_flags.read_all(git_repo) == flow.flags_before
    assert source_flags.pending_moves(git_repo) == []


def test_a_move_dropped_because_its_new_name_was_taken_leaves_the_flags_as_they_are(
    git_repo: Path, git, make_pdf, monkeypatch
):
    # C118 changed this: the entry a past file left at the name goes back only where nothing is at
    # the name (see the class-gone test below); a file that has taken the name is not that file,
    # and must not inherit its flags.
    flow = _set_up("auto", git_repo, git, make_pdf)
    leftover = "Bio/Cell Respiration.pdf"  # a past file's flags, nothing holds the name yet
    source_flags.set_flag(git_repo, leftover, "rebuild")
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    assert leftover not in source_flags.read_all(git_repo)  # the move dropped it when it began
    (git_repo / leftover).write_bytes(b"the user's own file")

    assert lecture_rename.recover_moves(git_repo, commit=False) == []  # what a job's plan does

    assert source_flags.read_all(git_repo) == flow.flags_before  # the flags of the file the move was for
    assert source_flags.pending_moves(git_repo) == []


def test_a_move_of_a_class_that_is_gone_is_dropped_with_the_flags_put_back(
    git_repo: Path, git, make_pdf, monkeypatch
):
    import shutil

    flow = _set_up("auto", git_repo, git, make_pdf)
    leftover = "Bio/Cell Respiration.pdf"  # a past file's flags: nothing holds the name, so they go back
    source_flags.set_flag(git_repo, leftover, "rebuild")
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    shutil.rmtree(git_repo / "Bio")

    assert apply_auto_names(git_repo) == []

    assert source_flags.pending_moves(git_repo) == []
    assert source_flags.read_all(git_repo) == {**flow.flags_before, leftover: source_flags.SourceFlags(rebuild=True)}


def test_a_flow_that_cannot_finish_an_earlier_move_refuses_in_one_line_and_changes_nothing(
    git_repo: Path, git, make_pdf, monkeypatch
):
    flow = _set_up("rename", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "add"))
    monkeypatch.undo()
    before, status = _tree(git_repo), _status(git_repo, git)

    with pytest.raises(LectureRenameError, match="hook refused the commit") as refused:
        rename_lecture(git_repo, "Bio", _DIGEST, "Glycolysis", runner=_commit_fails)

    assert "\n" not in str(refused.value) and "earlier" in str(refused.value)
    assert _tree(git_repo) == before and _status(git_repo, git) == status
    assert [m["phase"] for m in source_flags.pending_moves(git_repo)] == ["applied"]
    # With a git that commits, the same call finishes the earlier move first, then its own.
    assert rename_lecture(git_repo, "Bio", _DIGEST, "Glycolysis")["source_renamed"]
    assert _status(git_repo, git) == []


def test_an_auto_name_that_cannot_finish_an_earlier_move_reports_it_and_names_the_rest(
    git_repo: Path, git, make_pdf, monkeypatch
):
    from arbor_worker.lecture_rename import AutoNameIncomplete

    flow = _set_up("rename", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "add"))
    monkeypatch.undo()

    with pytest.raises(AutoNameIncomplete) as incomplete:
        apply_auto_names(git_repo, runner=_commit_fails)

    assert incomplete.value.moved == []
    [(label, why)] = incomplete.value.failures
    assert label == "Bio/lec.pdf" and "hook refused the commit" in why
    assert apply_auto_names(git_repo) == []
    assert _status(git_repo, git) == []


# -- F100: a source with more than one lecture is named after the lecture whose record is first --


def test_a_source_with_two_lectures_is_named_after_the_lecture_whose_record_comes_first(
    git_repo: Path, git, make_pdf
):
    # Q142: a case the RFC does not state follows the code as built. `apply_auto_names` takes the
    # first lecture in the manifest's record order, not the oldest or the newest by date, and
    # moves the one source once.
    _lecture_library(git_repo, git, make_pdf, title="Second")
    _digest(git_repo, "Bio/lec.pdf", "digests/2026-08-01.md", "First", fingerprints=False)  # dated earlier
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "two lectures")
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    assert [r["digest_file"] for r in CourseManifest.load(git_repo / "Bio").records()] == [
        "digests/2026-08-12.md",
        "digests/2026-08-01.md",
    ]

    assert apply_auto_names(git_repo) == [{"from": "Bio/lec.pdf", "to": "Bio/Second.pdf"}]

    assert source_flags.read_all(git_repo) == {}
    assert CourseManifest.load(git_repo / "Bio").source_paths() == {"Bio/Second.pdf"}
    assert _status(git_repo, git) == []


# -- F101: a flagged source whose class can't be read is reported, not skipped for good --


def test_a_flagged_source_in_a_class_whose_manifest_cannot_be_read_is_reported_and_the_rest_named(
    git_repo: Path, git, make_pdf
):
    from arbor_worker.lecture_rename import AutoNameIncomplete

    _lecture_library(git_repo, git, make_pdf, source="Bio/lec.pdf", title="Cell Respiration")
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Chem" / "x.pdf", pages=2)
    _digest(git_repo, "Chem/x.pdf", "digests/2026-08-12.md", "Acids", fingerprints=False)
    (git_repo / "Bio" / "arbor-course.json").write_text("[]")
    git(git_repo)("add", "-A")
    git(git_repo)("commit", "-q", "-m", "one broken manifest")
    for source in ("Bio/lec.pdf", "Chem/x.pdf"):
        source_flags.set_flag(git_repo, source, "auto_name")

    with pytest.raises(AutoNameIncomplete) as incomplete:
        apply_auto_names(git_repo)

    assert incomplete.value.moved == [{"from": "Chem/x.pdf", "to": "Chem/Acids.pdf"}]
    [(path, why)] = incomplete.value.failures
    assert path == "Bio/lec.pdf" and "isn't a course manifest" in why and "\n" not in why
    assert source_flags.read_all(git_repo) == {"Bio/lec.pdf": source_flags.SourceFlags(auto_name=True)}


@pytest.mark.parametrize("second", [p for p in _KILL_POINTS if p != "begin"])
@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_recovery_that_is_killed_too_is_finished_by_the_next_one(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, second: str
):
    # Every step looks at the disk and does only what is not done yet, so a recovery is as safe to
    # kill, and to run again, as the move it finishes.
    flow = _set_up(flow_name, git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    with pytest.raises(_Killed):
        apply_auto_names(git_repo, runner=_kill_at(monkeypatch, second))
    monkeypatch.undo()

    res = _next_job(git_repo)

    assert (res.processed, res.failed) == (0, 0)
    _assert_settled(git_repo, git, flow, done=True)


@pytest.mark.parametrize("step", ["file", "digest", "manifest", "title", "flags", "applied"])
@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_step_that_fails_while_the_worker_lives_undoes_the_whole_move(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, step: str
):
    from arbor_worker.lecture_rename import AutoNameIncomplete

    flow = _set_up(flow_name, git_repo, git, make_pdf)
    before, status = _tree(git_repo), _status(git_repo, git)

    def disk_full(*args, **kwargs):
        raise OSError("No space left on device")

    owner, name = (
        (source_flags, "set_move_phase") if step == "applied" else (lecture_rename, f"_step_{step}")
    )
    monkeypatch.setattr(owner, name, disk_full)

    with pytest.raises((OSError, AutoNameIncomplete), match="No space left on device"):
        flow.run(subprocess.run)
    monkeypatch.undo()

    assert _tree(git_repo) == before and _status(git_repo, git) == status
    assert source_flags.pending_moves(git_repo) == []
    assert git(git_repo)("diff", "--cached", "--name-only") == ""


def test_a_journal_record_that_cannot_be_finished_is_reported_in_one_line_not_as_a_traceback(
    git_repo: Path, git, make_pdf
):
    from arbor_worker.lecture_rename import AutoNameIncomplete

    _lecture_library(git_repo, git, make_pdf, title="Old")
    source_flags.moves_path(git_repo).parent.mkdir(parents=True)
    source_flags.moves_path(git_repo).write_text(
        json.dumps({"moves": [{"id": "x", "course": "Bio", "phase": "planned"}, "junk", 5]})
    )
    before = _tree(git_repo)

    with pytest.raises(LectureRenameError, match="Couldn't finish an earlier change") as refused:
        rename_lecture(git_repo, "Bio", _DIGEST, "Glycolysis")
    with pytest.raises(AutoNameIncomplete, match="Couldn't finish an earlier change"):
        apply_auto_names(git_repo)

    assert "\n" not in str(refused.value) and "Traceback" not in str(refused.value)
    assert _tree(git_repo) == before  # nothing of the rename was done


def test_a_replace_finishes_a_killed_rename_first_so_the_old_title_is_not_pinned_back(
    git_repo: Path, git, make_pdf, monkeypatch
):
    """QA F106 (D15, D19): a Replace resets the lecture's title; a rename killed before it must not
    pin its title back on the new lecture afterwards."""
    from arbor_worker.commands import replace_lecture

    flow = _set_up("rename", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "applied"))  # every step done, the record still `planned`
    monkeypatch.undo()
    assert source_flags.pending_moves(git_repo)

    replace_lecture(git_repo, "Bio", _DIGEST)
    build_plan(git_repo, _settings())  # the next reader of the journal

    assert source_flags.pending_moves(git_repo) == []
    assert title_override(git_repo, "Bio", _DIGEST) is None
    assert source_flags.read_all(git_repo)["Bio/Cell Respiration.pdf"].rebuild


def test_a_journal_record_naming_a_path_outside_the_library_is_refused_and_nothing_moves(
    git_repo: Path, git, make_pdf
):
    """QA F108: the journal is a file like any other; a path in it that leaves the library is
    never moved, written or committed."""
    from arbor_worker.lecture_rename import recover_moves

    _lecture_library(git_repo, git, make_pdf)
    outside = git_repo.parent / "outside.pdf"
    outside.write_bytes(b"not the library's")
    source_flags.begin_move(
        git_repo,
        {"kind": "auto_name", "course": "Bio", "old": "../outside.pdf", "new": "Bio/Moved.pdf",
         "paths": ["../outside.pdf", "Bio/Moved.pdf"], "message": "lecture: move"},
    )  # fmt: skip
    before = _tree(git_repo)

    failures = recover_moves(git_repo)

    assert [line for _, line in failures] == [
        "Couldn't finish an earlier change to ../outside.pdf: a path outside the library: ../outside.pdf"
    ]
    assert outside.read_bytes() == b"not the library's"
    assert _tree(git_repo) == before


# ---- P8 council fix 1 (C105, C106, C108, C110) -------------------------------------------------


def _next_job_in(root: Path, courses: list[str]):
    """A job scoped to `courses`, as the desktop starts them: one class at a time."""
    import io

    from arbor_worker.events import EventEmitter
    from arbor_worker.pipeline import run_update

    out = io.StringIO()
    return run_update(root, "m", _NoProvider(), EventEmitter(out), _settings(), courses=courses)


def _unquoted_status(git_repo: Path, git) -> list[str]:
    return [line.replace('"', "") for line in _status(git_repo, git)]


@pytest.mark.parametrize("next_reader", ["job", "idle", "plan"])
@pytest.mark.parametrize("flow_name", ["rename", "auto"])
def test_a_change_the_user_makes_after_a_job_committed_a_recovered_move_stays_the_users_own(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str, next_reader: str
):
    """C105: a job's plan finishes a killed move without committing it, and the job's own commit
    lands it. The record must not outlive that commit: it owns every path in it, so a hand
    deletion of the renamed source days later would be committed under Arbor's message."""
    flow = _set_up(flow_name, git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "digest" if flow_name == "rename" else "commit"))
    monkeypatch.undo()
    _next_job(git_repo)  # its plan finishes the move, its commit lands it
    assert _status(git_repo, git) == []
    log = git(git_repo)("log", "--oneline").splitlines()

    (git_repo / flow.moved_to).unlink()  # days later: the user's own change
    assert _unquoted_status(git_repo, git) == [f" D {flow.moved_to}"]

    if next_reader == "job":
        _next_job(git_repo)
    elif next_reader == "idle":
        apply_auto_names(git_repo)
    else:
        build_plan(git_repo, _settings())

    assert _unquoted_status(git_repo, git) == [f" D {flow.moved_to}"]  # still theirs, never committed
    assert git(git_repo)("log", "--oneline").splitlines() == log
    assert flow.moved_to in git(git_repo)("ls-tree", "-r", "--name-only", "HEAD").splitlines()
    assert source_flags.pending_moves(git_repo) == []  # the record ended once its paths had landed


def test_a_dropped_move_leaves_the_flags_written_after_the_kill_as_they_are(
    git_repo: Path, git, make_pdf, monkeypatch
):
    """C106: a New lecture killed before its file moved is dropped when its new name is taken.
    The move never changed the flags, so what the app and the user wrote since stays: the
    keep-both import's `auto_name` on the new name, and the Replace flag on the old path."""
    _lecture_library(git_repo, git, make_pdf, source="Bio/notes.pdf")
    source_flags.set_flag(git_repo, "Bio/notes.pdf", "rebuild")
    with pytest.raises(_Killed):
        split_source(git_repo, "Bio", "Bio/notes.pdf", runner=_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    # The user keeps working: a Replace flags the source and takes `rebuild` off, and a keep-both
    # import lands a file at the very name the move had picked, flagged `auto_name`.
    source_flags.update_flags(git_repo, "Bio/notes.pdf", set=["replace_pending"], clear=["rebuild"])
    make_pdf(git_repo / "Bio" / "notes-2.pdf", pages=1, text="the user's upload")
    source_flags.set_flag(git_repo, "Bio/notes-2.pdf", "auto_name")

    assert lecture_rename.recover_moves(git_repo, commit=False) == []

    assert source_flags.read_all(git_repo) == {
        "Bio/notes.pdf": source_flags.SourceFlags(replace_pending=True),
        "Bio/notes-2.pdf": source_flags.SourceFlags(auto_name=True),
    }
    assert source_flags.pending_moves(git_repo) == []


def test_a_dropped_move_does_not_put_a_leftover_entry_over_one_written_since(
    git_repo: Path, git, make_pdf, monkeypatch
):
    """C106: `begin_move` drops a leftover entry at the new name, and a dropped move puts it back
    only where nothing has been written since."""
    flow = _set_up("auto", git_repo, git, make_pdf)
    leftover = "Bio/Cell Respiration.pdf"
    source_flags.set_flag(git_repo, leftover, "rebuild")
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    (git_repo / leftover).write_bytes(b"the user's own file")
    source_flags.set_flag(git_repo, leftover, "auto_name")  # the import flagged it

    assert lecture_rename.recover_moves(git_repo, commit=False) == []

    assert source_flags.read_all(git_repo) == {
        **flow.flags_before,
        leftover: source_flags.SourceFlags(auto_name=True),
    }


@pytest.mark.parametrize("kind", ["climbing", "absolute", "another class"])
def test_a_journal_record_whose_digest_leaves_its_class_is_refused_and_the_file_is_untouched(
    git_repo: Path, git, make_pdf, kind: str
):
    """C108: the check of the paths a record names covers its `digest` too, joined under its
    class: a rewrite of the digest's title is the only thing a record does to a file there."""
    _lecture_library(git_repo, git, make_pdf, title="Old")
    (git_repo / "Chem" / "digests").mkdir(parents=True)
    victims = {
        "climbing": (git_repo.parent / "victim.md", "../../victim.md"),
        "absolute": (git_repo.parent / "victim-abs.md", str(git_repo.parent / "victim-abs.md")),
        "another class": (git_repo / "Chem" / "digests" / "x.md", "../Chem/digests/x.md"),
    }
    victim, digest = victims[kind]
    victim.write_text("# Mine\n\nprivate notes\n")
    source_flags.begin_move(
        git_repo,
        {"kind": "rename", "course": "Bio", "old": None, "new": None, "digest": digest, "title": "Overwritten",
         "digest_sha": "x", "paths": [], "message": "m", "what": "w"},
    )  # fmt: skip

    failures = lecture_rename.recover_moves(git_repo)

    assert failures == [
        (digest, f"Couldn't finish an earlier change to {digest}: a digest outside its class: {digest}")
    ]
    assert victim.read_text() == "# Mine\n\nprivate notes\n"


def test_plan_update_commits_the_move_it_settles_so_a_job_for_another_class_leaves_the_tree_clean(
    git_repo: Path, git, make_pdf, monkeypatch
):
    """C110: the desktop's Update review asks for a plan while no job runs, and its jobs run one
    class at a time. The review settles Bio's killed rename; a job for Chem must not be what
    leaves Bio's files moved and uncommitted (sync's rebase refuses a dirty tree)."""
    from arbor_worker.cli import main

    flow = _set_up("rename", git_repo, git, make_pdf)
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Chem" / "c.pdf", pages=2, text="Chem")
    _digest(git_repo, "Chem/c.pdf", "digests/2026-08-20.md", "Chem one")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "chem")
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()

    assert main(["plan-update", "--root", str(git_repo)]) == 0

    assert _status(git_repo, git) == []  # the review committed the move it finished
    assert git(git_repo)("log", "-1", "--format=%s").strip() == (
        f"lecture: rename Bio/{_DIGEST} to Cell Respiration"
    )
    assert source_flags.pending_moves(git_repo) == []
    _next_job_in(git_repo, ["Chem"])
    assert _status(git_repo, git) == []
    assert flow.moved_to in _tracked(git_repo, git) and flow.start not in _tracked(git_repo, git)


# ---- P8 council fix 2 (C111, C112, C113, C114, C115, C118) -------------------------------------


def _kill_before_the_commit(monkeypatch) -> None:
    """The worker dies once every step of a move is applied, before it stages or commits anything."""

    def killed(*args, **kwargs):
        raise _Killed("commit")

    monkeypatch.setattr(lecture_rename, "_commit_or_undo", killed)


def _head_names(git_repo: Path, git) -> set[str]:
    """Every file the commit HEAD holds."""
    return set(git(git_repo)("ls-tree", "-r", "--name-only", "HEAD").splitlines())


def _is_ancestor(git_repo: Path, rev: str) -> bool:
    return subprocess.run(["git", "-C", str(git_repo), "merge-base", "--is-ancestor", rev, "HEAD"]).returncode == 0


def _publish_to_a_remote(git_repo: Path, git, tmp_path: Path) -> tuple[Path, str]:
    """Give `git_repo` an `origin` it has pushed its first commit to; returns it and the branch."""
    remote = tmp_path / "remote.git"
    subprocess.run(["git", "init", "-q", "--bare", str(remote)], check=True)
    git(git_repo)("remote", "add", "origin", str(remote))
    git(git_repo)("push", "-q", "-u", "origin", "HEAD")
    return remote, git(git_repo)("rev-parse", "--abbrev-ref", "HEAD").strip()


def _another_clone_pushes(remote: Path, branch: str, tmp_path: Path) -> None:
    other = tmp_path / "other"
    subprocess.run(["git", "clone", "-q", "--branch", branch, str(remote), str(other)], check=True)
    for key, value in (("user.email", "o@x.y"), ("user.name", "Other")):
        subprocess.run(["git", "-C", str(other), "config", key, value], check=True)
    (other / "note.txt").write_text("hi\n")
    subprocess.run(["git", "-C", str(other), "add", "."], check=True)
    subprocess.run(["git", "-C", str(other), "commit", "-q", "-m", "note"], check=True)
    subprocess.run(["git", "-C", str(other), "push", "-q", "origin", f"HEAD:{branch}"], check=True)


@pytest.mark.parametrize("reader", ["plan-update", "job"])
@pytest.mark.parametrize("rewrite", ["amend", "pull-rebase"])
def test_a_commit_rewritten_after_a_move_was_applied_is_not_a_commit_that_took_the_moves_paths(
    git_repo: Path, git, make_pdf, monkeypatch, tmp_path: Path, rewrite: str, reader: str
):
    """C111: a record remembers the revision it was applied at, and a path a later commit took is
    no longer owed. A `git pull --rebase` (with `rebase.autoStash`) or an amend rewrites that
    revision's commit; the rewritten commit holds the old file, so it must not count as a commit
    that took the rename: the old path's deletion would be owed by nobody."""
    from arbor_worker.cli import main

    if rewrite == "pull-rebase":
        remote, branch = _publish_to_a_remote(git_repo, git, tmp_path)
    flow = _set_up("rename", git_repo, git, make_pdf)  # a local commit, not pushed
    _kill_before_the_commit(monkeypatch)
    with pytest.raises(_Killed):
        flow.run(subprocess.run)  # every step done, the commit never made
    monkeypatch.undo()
    [record] = source_flags.pending_moves(git_repo)
    assert record["phase"] == "applied"

    if rewrite == "amend":
        git(git_repo)("commit", "--amend", "-q", "--only", "--allow-empty", "-m", "digest, reworded")
    else:
        _another_clone_pushes(remote, branch, tmp_path)
        subprocess.run(
            ["git", "-C", str(git_repo), "-c", "rebase.autoStash=true", "pull", "--rebase", "-q", "origin", branch],
            check=True,
            capture_output=True,
        )
    assert not _is_ancestor(git_repo, record["applied_head"])  # the rewrite did what this test says
    assert _status(git_repo, git) != []  # the rename is still uncommitted

    if reader == "plan-update":
        assert main(["plan-update", "--root", str(git_repo)]) == 0
    else:
        _next_job_in(git_repo, ["Bio"])
    _next_job_in(git_repo, ["Bio"])

    assert _status(git_repo, git) == []
    names = _head_names(git_repo, git)
    assert flow.moved_to in names and flow.start not in names  # HEAD holds one file for the lecture
    assert ".arbor/courses.json" in names
    build_plan(git_repo, _settings())  # the next reader ends the record
    assert source_flags.pending_moves(git_repo) == []


@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_source_the_user_deletes_before_a_killed_move_reached_its_file_stays_the_users_deletion(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str
):
    """C112: the file is the first step of a move. A record whose old path has no file and whose
    new path has none either never moved it: the move is dropped, and the deletion is the user's
    own uncommitted change, not Arbor's commit of a move that never happened."""
    from arbor_worker.cli import main

    flow = _set_up(flow_name, git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    (git_repo / flow.start).unlink()  # the user's own deletion
    log = git(git_repo)("log", "--oneline").splitlines()

    assert main(["plan-update", "--root", str(git_repo)]) == 0

    assert _status(git_repo, git) == [f" D {flow.start}"]
    assert git(git_repo)("log", "--oneline").splitlines() == log
    assert not (git_repo / flow.moved_to).exists()
    assert CourseManifest.load(git_repo / "Bio").source_paths() == {flow.start}  # not pointed at a ghost
    assert source_flags.read_all(git_repo) == flow.flags_before  # no `auto_name` on a file never made
    assert title_override(git_repo, "Bio", _DIGEST) is None
    assert source_flags.pending_moves(git_repo) == []


@pytest.mark.parametrize("reader", ["plan-update", "job"])
def test_a_hand_edit_of_the_digest_after_a_killed_rename_is_not_committed_as_the_renames(
    git_repo: Path, git, make_pdf, monkeypatch, reader: str
):
    """C113: the rename's record owes its digest only while the digest is what the move made it
    (its hash is the one the manifest holds for the lecture, as `owed_paths` decides). A hand edit
    made since is the user's own, left uncommitted, and still read once by the next job."""
    from arbor_worker.cli import main

    flow = _set_up("rename", git_repo, git, make_pdf)
    _kill_before_the_commit(monkeypatch)
    with pytest.raises(_Killed):
        flow.run(subprocess.run)
    monkeypatch.undo()
    digest = git_repo / "Bio" / _DIGEST
    digest.write_text(digest.read_text() + "\nMY OWN NOTE\n")

    if reader == "plan-update":
        assert main(["plan-update", "--root", str(git_repo)]) == 0
    else:
        _next_job_in(git_repo, ["Bio"])

    assert "MY OWN NOTE" not in git(git_repo)("show", f"HEAD:Bio/{_DIGEST}")
    assert _status(git_repo, git) == [f" M Bio/{_DIGEST}"]  # still the user's, uncommitted
    names = _head_names(git_repo, git)
    assert flow.moved_to in names and flow.start not in names  # the rest of the rename is committed
    assert ".arbor/courses.json" in names
    assert "MY OWN NOTE" in digest.read_text()


def _a_record_of_bio(**changes) -> dict:
    """The record a New lecture of `Bio/lec.pdf` journals, with `changes` made to it by hand."""
    record = {
        "kind": "split", "course": "Bio", "old": "Bio/lec.pdf", "new": "Bio/lec-2.pdf",
        "flags_set": ["auto_name"], "paths": ["Bio/lec.pdf", "Bio/lec-2.pdf"],
        "message": "lecture: keep Bio/lec-2.pdf as a new file", "what": "the move",
    }  # fmt: skip
    return {**record, **changes}


@pytest.mark.parametrize(
    ("changes", "bad"),
    [
        ({"old": "Chem/mine.pdf", "new": "Bio/mine.pdf", "paths": ["Chem/mine.pdf", "Bio/mine.pdf"]}, "Chem/mine.pdf"),
        ({"new": "Chem/lec-2.pdf"}, "Chem/lec-2.pdf"),
        ({"paths": ["Bio/lec.pdf", "Chem/mine.pdf"]}, "Chem/mine.pdf"),
        ({"old": "Bio/../Chem/mine.pdf"}, "Bio/../Chem/mine.pdf"),
        ({"paths": ["Bio/lec.pdf", ".arbor/courses.json"]}, ".arbor/courses.json"),  # only a rename's
        ({"paths": ["Bio"]}, "Bio"),  # the class folder is not a file of it
    ],
    ids=["old", "new", "paths", "climbing", "courses file of a split", "the class folder"],
)
def test_a_journal_record_naming_a_file_outside_its_class_is_refused_and_the_other_class_is_untouched(
    git_repo: Path, git, make_pdf, changes: dict, bad: str
):
    """C114: the check of a record's paths is of the record's class, not only of the library: a
    hand-edited record of Bio that names a file of Chem must not move or commit it."""
    from arbor_worker.cli import main

    _lecture_library(git_repo, git, make_pdf, title="Old")
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Chem" / "mine.pdf", pages=2, text="Mine")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "user")
    record = _a_record_of_bio(**changes)
    source_flags.begin_move(git_repo, record)
    before, log = _tree(git_repo), git(git_repo)("log", "--oneline").splitlines()
    label = record["old"]

    failures = lecture_rename.recover_moves(git_repo)

    assert failures == [(label, f"Couldn't finish an earlier change to {label}: a path outside its class: {bad}")]
    assert main(["plan-update", "--root", str(git_repo)]) == 0  # the review reports nothing, and moves nothing
    assert _tree(git_repo) == before
    assert git(git_repo)("log", "--oneline").splitlines() == log
    assert _status(git_repo, git) == []
    assert [m["id"] for m in source_flags.pending_moves(git_repo)] != []  # left for a fix


@pytest.mark.parametrize("course", [".", "Bio/Chem", ""])
def test_a_journal_record_of_a_class_that_is_not_one_folder_of_the_library_is_refused(
    git_repo: Path, git, make_pdf, course: str
):
    """C114: the record's own class is one plain folder of the library; `.` would make every file
    of the library 'inside the class'."""
    _lecture_library(git_repo, git, make_pdf, title="Old")
    source_flags.begin_move(git_repo, _a_record_of_bio(course=course))
    before = _tree(git_repo)

    failures = lecture_rename.recover_moves(git_repo)

    assert [line for _, line in failures] == [
        f"Couldn't finish an earlier change to Bio/lec.pdf: a class that is not a folder of the library: {course!r}"
    ]
    assert _tree(git_repo) == before


@pytest.mark.parametrize("how", ["viewer", "read-only"])
def test_plan_update_changes_nothing_in_a_library_the_user_cannot_write_and_still_prints_the_plan(
    git_repo: Path, git, make_pdf, monkeypatch, capsys, how: str
):
    """C115: a plan is a read, and it settles a killed move only where the user may write: a
    viewer, or a library on a read-only file system, gets the plan with the class held back."""
    import os

    from arbor_worker.cli import main

    flow = _set_up("split", git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    make_pdf(git_repo / "Bio" / "fresh.pdf", pages=2, text="Fresh")  # would be pending, were Bio not held
    if how == "viewer":
        (git_repo / ".arbor").mkdir(exist_ok=True)
        (git_repo / ".arbor" / "library.json").write_text(json.dumps({
            "name": "S", "created_by": "o@x.y",
            "members": [{"email": "o@x.y", "role": "owner"}, {"email": "test@arbor.local", "role": "viewer"}],
        }))  # fmt: skip
    before, record = _tree(git_repo), source_flags.pending_moves(git_repo)
    log, status = git(git_repo)("log", "--oneline").splitlines(), _status(git_repo, git)
    capsys.readouterr()

    try:
        if how == "read-only":
            subprocess.run(["chmod", "-R", "a-w", str(git_repo)], check=True)
        code = main(["plan-update", "--root", str(git_repo)])
    finally:
        subprocess.run(["chmod", "-R", "u+w", str(git_repo)], check=True)

    plan = json.loads(capsys.readouterr().out)
    assert code == 0
    assert [item["path"] for item in plan["pending"]] == []  # Bio is held until its move is settled
    assert _tree(git_repo) == before
    assert source_flags.pending_moves(git_repo) == record
    assert git(git_repo)("log", "--oneline").splitlines() == log
    assert _status(git_repo, git) == status
    assert os.path.isfile(git_repo / flow.start) and not (git_repo / flow.moved_to).exists()


def test_a_dropped_move_does_not_put_a_leftover_entry_onto_a_file_that_took_its_name(
    git_repo: Path, git, make_pdf, monkeypatch
):
    """C118: `begin_move` drops a leftover entry at the free name a move picked, and a dropped
    move gives it back only where no file is: another file that has taken the name since must not
    inherit the old file's flags (an `auto_name` in them would rename the user's upload)."""
    _lecture_library(git_repo, git, make_pdf, title="Old")
    source_flags.set_flag(git_repo, "Bio/lec-2.pdf", "auto_name")  # what a file of that name left
    with pytest.raises(_Killed):
        split_source(git_repo, "Bio", "Bio/lec.pdf", runner=_kill_at(monkeypatch, "file"))
    monkeypatch.undo()
    make_pdf(git_repo / "Bio" / "lec-2.pdf", pages=3, text="A different upload")  # takes the name

    assert lecture_rename.recover_moves(git_repo, commit=False) == []

    assert source_flags.read_all(git_repo) == {}
    assert source_flags.pending_moves(git_repo) == []


# ---- P8 council round 3 (C119, C120, C121), the lead's audit ----------------------------------


@pytest.mark.parametrize("scope", [None, ["Bio"]])
@pytest.mark.parametrize("named", ["Chem/mine.md", "Bio/my-notes.md", ".arbor/courses.json"])
def test_a_job_never_commits_a_users_file_an_applied_record_names_that_is_not_its_moves_own(
    git_repo: Path, git, make_pdf, named: str, scope
):
    """C119, C121: a job reads a record through `owed_paths` as recovery does through
    `_recover_one`, so it makes the same check: a hand-edited applied record of Bio that lists
    another class's file, a file of Bio no move writes, or (not being a rename) the title file,
    owes nothing, and the user's uncommitted edit there stays theirs."""
    _lecture_library(git_repo, git, make_pdf, title="Old")
    (git_repo / "Chem").mkdir()
    (git_repo / ".arbor").mkdir(exist_ok=True)
    for rel in ("Chem/mine.md", "Bio/my-notes.md", ".arbor/courses.json"):
        (git_repo / rel).write_text("{}\n" if rel.endswith(".json") else "mine\n")
    git(git_repo)("add", ".")
    git(git_repo)("commit", "-q", "-m", "user")
    record = source_flags.begin_move(git_repo, _a_record_of_bio(paths=["Bio/lec.pdf", "Bio/lec-2.pdf", named]))
    head = git(git_repo)("rev-parse", "HEAD").strip()
    source_flags.set_move_phase(git_repo, record["id"], "applied", applied_head=head)
    (git_repo / named).write_text('{"mine": 1}\n' if named.endswith(".json") else "mine, edited\n")
    log = git(git_repo)("log", "--oneline").splitlines()

    if scope is None:
        _next_job(git_repo)
    else:
        _next_job_in(git_repo, scope)

    assert git(git_repo)("log", "--oneline").splitlines() == log
    assert _status(git_repo, git) == [f" M {named}"]


def test_a_journal_record_whose_digest_is_not_a_lectures_is_refused_and_the_file_is_untouched(
    git_repo: Path, git, make_pdf
):
    """C121: the digest a record rewrites is a lecture's (`digests/<name>.md`), never another file
    of the class the user keeps there."""
    _lecture_library(git_repo, git, make_pdf, title="Old")
    notes = git_repo / "Bio" / "notes.md"
    notes.write_text("# Mine\n\nprivate notes\n")
    source_flags.begin_move(
        git_repo,
        {"kind": "rename", "course": "Bio", "old": None, "new": None, "digest": "notes.md", "title": "Overwritten",
         "digest_sha": "x", "paths": ["Bio/notes.md"], "message": "m", "what": "w"},
    )  # fmt: skip

    failures = lecture_rename.recover_moves(git_repo)

    assert [line for _, line in failures] == [
        "Couldn't finish an earlier change to notes.md: a digest that is not a lecture's: notes.md"
    ]
    assert notes.read_text() == "# Mine\n\nprivate notes\n"


@pytest.mark.parametrize("flow_name", ["rename", "auto", "split"])
def test_a_moved_file_the_user_deletes_before_the_killed_move_is_finished_still_finishes_the_move(
    git_repo: Path, git, make_pdf, monkeypatch, flow_name: str
):
    """C120: the journal says when a move's file has moved (`moved`). A move killed after that,
    whose moved file the user then deletes, is finished around the deletion: the old path's
    deletion and the rest of the move are committed, and no change is left with no owner."""
    from arbor_worker.cli import main

    flow = _set_up(flow_name, git_repo, git, make_pdf)
    with pytest.raises(_Killed):
        flow.run(_kill_at(monkeypatch, "digest"))  # the file has moved; nothing after it was done
    monkeypatch.undo()
    assert [m["phase"] for m in source_flags.pending_moves(git_repo)] == ["moved"]
    (git_repo / flow.moved_to).unlink()  # the user's own deletion of the moved file

    assert main(["plan-update", "--root", str(git_repo)]) == 0
    _next_job_in(git_repo, ["Bio"])

    assert _status(git_repo, git) == []
    names = _head_names(git_repo, git)
    assert flow.start not in names  # the old path's deletion was committed with the move
    assert CourseManifest.load(git_repo / "Bio").source_paths() == {flow.manifest_after}
    assert source_flags.pending_moves(git_repo) == []
