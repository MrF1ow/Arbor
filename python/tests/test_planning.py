from pathlib import Path

import pytest

from arbor_worker.alignment import PageRange
from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.errors import PlanError
from arbor_worker.hashing import hash_file
from arbor_worker.page_fingerprints import fingerprint_source
from arbor_worker.planning import apply_selections, build_plan, plan_to_dict
from arbor_worker.settings import WorkerSettings, default_settings


def _fast_settings() -> WorkerSettings:
    settings = default_settings()
    object.__setattr__(settings, "pdf_render_dpi", 72)
    return settings


def _record_for(course_dir: Path, source_path: str, source_hash: str, page_count: int) -> None:
    m = CourseManifest.load(course_dir)
    m.record(
        DigestRecord(
            source_path=source_path,
            source_hash=source_hash,
            page_count=page_count,
            start_page=1,
            end_page=page_count,
            digest_file="digests/2026-08-12.md",
            model_id="m",
            processing_path="pdf_images",
            generate_mode="single",
            chunk_count=None,
            digested_at="2026-08-12T00:00:00+00:00",
        )
    )
    m.save()


def _store_fingerprints(
    course_dir: Path,
    source_path: str,
    abs_path: Path,
    settings: WorkerSettings,
) -> None:
    result = fingerprint_source(abs_path, settings)
    m = CourseManifest.load(course_dir)
    m.set_source(
        source_path,
        SourceFingerprintState(
            source_hash=hash_file(abs_path),
            page_count=len(result.fingerprints),
            fingerprint_kind=result.kind,
            page_fingerprints=result.fingerprints,
            updated_at="2026-08-12T00:00:00+00:00",
        ),
    )
    m.save()


def test_new_source_is_pending(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=3)

    plan = build_plan(tmp_path, default_settings())
    assert len(plan.pending) == 1
    p = plan.pending[0]
    assert p.path == "Biology/mega.pdf"
    assert p.course == "Biology"
    assert p.page_count == 3
    assert p.suggested_ranges == []
    assert p.alignment_status == "ambiguous"
    assert p.previously_digested is False


def test_unchanged_digested_source_is_not_pending(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=3)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", hash_file(pdf), 3)

    plan = build_plan(tmp_path, default_settings())
    assert plan.pending == []


def test_grown_source_without_fingerprints_suggests_tail_range(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=2)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", hash_file(pdf), 2)
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=5)

    plan = build_plan(tmp_path, default_settings())
    assert len(plan.pending) == 1
    p = plan.pending[0]
    assert p.page_count == 5
    assert p.suggested_ranges == [PageRange(3, 5)]
    assert p.alignment_status == "clean_append"
    assert p.previously_digested is True


def test_grown_source_with_stored_prefix_suggests_clean_append(tmp_path: Path, make_pdf):
    settings = _fast_settings()
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=2)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", hash_file(pdf), 2)
    _store_fingerprints(tmp_path / "Biology", "Biology/mega.pdf", pdf, settings)
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=5)

    plan = build_plan(tmp_path, settings)
    assert len(plan.pending) == 1
    p = plan.pending[0]
    assert p.page_count == 5
    assert p.suggested_ranges == [PageRange(3, 5)]
    assert p.alignment_status == "clean_append"
    assert p.previously_digested is True


def test_leftover_empty_fingerprints_suggest_uncovered_ranges(tmp_path: Path, make_pdf):
    settings = _fast_settings()
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=4)
    source_hash = hash_file(pdf)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", source_hash, 4)
    m = CourseManifest.load(tmp_path / "Biology")
    m.set_source(
        "Biology/mega.pdf",
        SourceFingerprintState(
            source_hash=source_hash,
            page_count=4,
            fingerprint_kind="pdf_image",
            page_fingerprints=["", "", "fp3", "fp4"],
            updated_at="2026-08-12T00:00:00+00:00",
        ),
    )
    m.save()

    plan = build_plan(tmp_path, settings)
    assert len(plan.pending) == 1
    p = plan.pending[0]
    assert p.suggested_ranges == [PageRange(1, 2)]
    assert p.alignment_status == "changed"
    assert p.previously_digested is True

    selected = apply_selections(plan, {"Biology/mega.pdf": None})
    assert selected[0].ranges == [PageRange(1, 2)]


def test_truncated_changed_empty_ranges_are_not_full_ingest(tmp_path: Path, make_pdf):
    settings = _fast_settings()
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=5)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", hash_file(pdf), 5)
    _store_fingerprints(tmp_path / "Biology", "Biology/mega.pdf", pdf, settings)
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=4)

    plan = build_plan(tmp_path, settings)
    assert len(plan.pending) == 1
    p = plan.pending[0]
    assert p.page_count == 4
    assert p.alignment_status == "changed"
    assert p.suggested_ranges == []
    assert p.previously_digested is True

    selected = apply_selections(plan, {"Biology/mega.pdf": None})
    assert selected[0].ranges == []

    selected_empty = apply_selections(plan, {"Biology/mega.pdf": []})
    assert selected_empty[0].ranges == []


def test_plan_to_dict_shape(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=2)

    data = plan_to_dict(build_plan(tmp_path, default_settings()))
    assert data["pending"][0] == {
        "path": "Biology/mega.pdf",
        "course": "Biology",
        "source_type": "pdf",
        "page_count": 2,
        "suggested_ranges": [],
        "alignment_status": "ambiguous",
        "previously_digested": False,
        "content_status": None,
        "shifted": False,
        "rebuild": False,
        "replace_pending": False,
        "lecture_count": 0,
    }


def test_plan_to_dict_encodes_ranges_as_start_end_pairs(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    pdf = make_pdf(tmp_path / "Biology" / "mega.pdf", pages=2)
    _record_for(tmp_path / "Biology", "Biology/mega.pdf", hash_file(pdf), 2)
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=5)

    data = plan_to_dict(build_plan(tmp_path, default_settings()))
    assert data["pending"][0]["suggested_ranges"] == [[3, 5]]
    assert data["pending"][0]["alignment_status"] == "clean_append"
    assert "suggested_start_page" not in data["pending"][0]


def test_no_selections_processes_everything_as_full_file(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=2)
    make_pdf(tmp_path / "Biology" / "b.pdf", pages=2)

    plan = build_plan(tmp_path, default_settings())
    selected = apply_selections(plan, {})
    assert [s.path for s in selected] == ["Biology/a.pdf", "Biology/b.pdf"]
    assert all(s.ranges == [PageRange(1, 2)] for s in selected)


def test_selections_filter_and_set_ranges(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=4)
    make_pdf(tmp_path / "Biology" / "b.pdf", pages=4)

    plan = build_plan(tmp_path, default_settings())
    selected = apply_selections(plan, {"Biology/b.pdf": [PageRange(3, 4)]})
    assert [(s.path, s.ranges) for s in selected] == [
        ("Biology/b.pdf", [PageRange(3, 4)])
    ]


def test_null_or_empty_ranges_mean_full_ingest(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=4)

    plan = build_plan(tmp_path, default_settings())
    selected = apply_selections(plan, {"Biology/a.pdf": None})
    assert selected[0].ranges == [PageRange(1, 4)]

    selected_empty = apply_selections(plan, {"Biology/a.pdf": []})
    assert selected_empty[0].ranges == [PageRange(1, 4)]


def test_ranges_that_share_a_page_become_one_run_and_touching_ones_stay_apart(
    tmp_path: Path, make_pdf
):
    # One source is one lecture and a page can be in one part only: ranges that share a page
    # are one run. Ranges that merely touch are read on their own, as two runs.
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=12)

    plan = build_plan(tmp_path, default_settings())
    selected = apply_selections(
        plan,
        {"Biology/a.pdf": [PageRange(8, 10), PageRange(1, 3), PageRange(3, 5), PageRange(11, 12)]},
    )
    assert selected[0].ranges == [PageRange(1, 5), PageRange(8, 10), PageRange(11, 12)]


def test_separate_selected_ranges_stay_separate_and_in_page_order(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=12)

    plan = build_plan(tmp_path, default_settings())
    selected = apply_selections(plan, {"Biology/a.pdf": [PageRange(8, 10), PageRange(1, 3)]})
    assert selected[0].ranges == [PageRange(1, 3), PageRange(8, 10)]


def test_an_inverted_range_among_several_still_raises(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=12)

    plan = build_plan(tmp_path, default_settings())
    with pytest.raises(PlanError):
        apply_selections(plan, {"Biology/a.pdf": [PageRange(1, 3), PageRange(10, 8)]})


def test_out_of_range_selection_raises(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=2)

    plan = build_plan(tmp_path, default_settings())
    with pytest.raises(PlanError):
        apply_selections(plan, {"Biology/a.pdf": [PageRange(3, 3)]})


def test_inverted_range_raises(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=4)

    plan = build_plan(tmp_path, default_settings())
    with pytest.raises(PlanError):
        apply_selections(plan, {"Biology/a.pdf": [PageRange(3, 1)]})


def test_unknown_selection_path_raises(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=2)

    plan = build_plan(tmp_path, default_settings())
    with pytest.raises(PlanError):
        apply_selections(plan, {"Biology/missing.pdf": [PageRange(1, 1)]})


# ---- courses whose notebook synthesis a cancel skipped (council C4) ----


def _course_with_digest(root: Path, name: str, *, pending: bool, digest: bool = True) -> None:
    course = root / name
    (course / "digests").mkdir(parents=True)
    if digest:
        (course / "digests" / "2026-11-20.md").write_text("# Lecture\n## Overview\nBody.\n")
    m = CourseManifest.load(course)
    m.record(
        DigestRecord(
            source_path=f"{name}/a.pdf",
            source_hash="h",
            page_count=1,
            start_page=1,
            end_page=1,
            digest_file="digests/2026-11-20.md",
            model_id="m",
            processing_path="pdf_images",
            generate_mode="single",
            chunk_count=None,
            digested_at="2026-11-20T00:00:00+00:00",
        )
    )
    m.set_synthesis_pending(pending)
    m.save()


def test_plan_lists_courses_whose_synthesis_is_pending_even_without_sources(tmp_path: Path):
    _course_with_digest(tmp_path, "Bio", pending=True)
    _course_with_digest(tmp_path, "Chem", pending=False)

    plan = build_plan(tmp_path, _fast_settings())

    assert plan.pending == []
    assert plan.synthesis_pending == ["Bio"]
    assert plan_to_dict(plan)["synthesis_pending"] == ["Bio"]


def test_plan_ignores_the_flag_on_a_course_with_no_digests_left(tmp_path: Path):
    _course_with_digest(tmp_path, "Bio", pending=True, digest=False)

    assert build_plan(tmp_path, _fast_settings()).synthesis_pending == []


def test_plan_without_any_flag_has_an_empty_synthesis_list(tmp_path: Path):
    assert plan_to_dict(build_plan(tmp_path, _fast_settings()))["synthesis_pending"] == []


def test_plan_skips_a_class_whose_manifest_cannot_be_read(tmp_path: Path) -> None:
    gone = tmp_path / "Gone"
    (gone / "digests").mkdir(parents=True)
    (gone / "digests" / "2026-01-01.md").write_text("# Old\n")
    (gone / "arbor-course.json").write_text("<<<<<<< HEAD\n{}\n")
    plan = build_plan(tmp_path, WorkerSettings())
    assert plan.pending == []
    assert plan.synthesis_pending == []


# ---- council round 1: a class whose saved work git does not hold is work (C46) ----


def _digest_with_a_fake(root: Path, *, commit: bool) -> None:
    from prompt_marked_fake import PromptMarkedFake

    from arbor_worker.events import EventEmitter
    from arbor_worker.pipeline import run_update
    import io

    markdown = (
        "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
        "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
    )
    run_update(
        root, "m", PromptMarkedFake(markdown), EventEmitter(io.StringIO()), _fast_settings(),
        commit=commit,
    )


def test_plan_lists_a_class_whose_saved_work_git_does_not_hold(git_repo: Path, make_pdf):
    (git_repo / "Biology").mkdir()
    make_pdf(git_repo / "Biology" / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=False)  # a job that never got to commit

    plan = build_plan(git_repo, _fast_settings())

    assert plan.pending == [] and plan.synthesis_pending == []
    assert plan.commit_owed == ["Biology"]
    # The app starts an update for the classes this one key lists.
    assert plan_to_dict(plan)["synthesis_pending"] == ["Biology"]


def test_plan_lists_no_class_once_git_holds_its_work(git_repo: Path, make_pdf):
    (git_repo / "Biology").mkdir()
    make_pdf(git_repo / "Biology" / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=True)

    plan = build_plan(git_repo, _fast_settings())

    assert plan.commit_owed == [] and plan_to_dict(plan)["synthesis_pending"] == []


def test_plan_does_not_list_a_class_for_a_hand_edit_of_its_digest_or_notebook(
    git_repo: Path, make_pdf
):
    (git_repo / "Biology").mkdir()
    make_pdf(git_repo / "Biology" / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=True)
    digest = next((git_repo / "Biology" / "digests").glob("*.md"))
    digest.write_text(digest.read_text() + "\nMY NOTE\n")
    (git_repo / "Biology" / "course.md").write_text("# my notebook edit\n")

    assert build_plan(git_repo, _fast_settings()).commit_owed == []


def test_plan_lists_no_owed_commit_where_there_is_no_git(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "a.pdf", pages=2)
    _digest_with_a_fake(tmp_path, commit=False)

    assert build_plan(tmp_path, _fast_settings()).commit_owed == []


def test_a_job_scoped_to_one_class_leaves_another_classs_owed_commit_alone(
    git_repo: Path, make_pdf
):
    from arbor_worker.planning import scope_plan

    for name in ("Anatomy", "Biology"):
        (git_repo / name).mkdir()
        make_pdf(git_repo / name / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=False)

    plan = build_plan(git_repo, _fast_settings())
    assert plan.commit_owed == ["Anatomy", "Biology"]
    assert scope_plan(plan, ["Biology"]).commit_owed == ["Biology"]


def test_a_part_file_in_a_merge_conflict_is_never_owed(git_repo: Path, git):
    from arbor_worker.course_manifest import CourseManifest
    from arbor_worker.planning import owed_paths

    run = git(git_repo)
    part = git_repo / "Biology" / "digests" / "parts" / "2026-01-01" / "p1-2.md"
    part.parent.mkdir(parents=True)
    part.write_text("# part\nbase\n")
    run("add", "-A")
    run("commit", "-q", "-m", "a part")
    run("checkout", "-q", "-b", "other")
    part.write_text("# part\nfrom the other device\n")
    run("commit", "-qam", "other device")
    run("checkout", "-q", "-")
    part.write_text("# part\nfrom this device\n")
    run("commit", "-qam", "this device")
    with pytest.raises(Exception):
        run("merge", "other")  # conflicts: the part file is unmerged
    manifest = CourseManifest(git_repo / "Biology", {"version": 2, "records": []})
    manifest.set_lecture(
        "digests/2026-01-01.md",
        {"digest_sha": "x", "parts": [{"start": 1, "end": 2, "file": "digests/parts/2026-01-01/p1-2.md", "kind": "digest"}]},
    )

    assert "U" in run("status", "--porcelain").split("\n")[0][:2]
    assert owed_paths(git_repo, "Biology", manifest, with_sources=True) == []


# ---- council round 2: a deleted source and a cleared notebook flag are commits owed (C62, C68) ----


def _a_digested_and_committed_class(git_repo: Path, make_pdf) -> Path:
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=True)
    return course


def _owed(git_repo: Path, *, with_sources: bool, course_file: str | None = None) -> list[str]:
    from arbor_worker.planning import owed_paths

    manifest = CourseManifest.load(git_repo / "Biology")
    paths = owed_paths(git_repo, "Biology", manifest, with_sources=with_sources, course_file=course_file)
    return sorted(p.as_posix() for p in paths)


def _the_job_saved_its_manifest_and_its_commit_failed(course: Path) -> None:
    # Stands in for the manifest a delete-mode job saved after digesting the source, before the
    # commit that never happened: the manifest differs from HEAD's.
    path = course / CourseManifest.FILENAME
    path.write_text(path.read_text() + "\n")


def test_a_digested_source_gone_from_disk_is_owed_when_the_setting_deletes_sources(
    git_repo: Path, make_pdf
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").unlink()
    _the_job_saved_its_manifest_and_its_commit_failed(course)

    assert _owed(git_repo, with_sources=False) == ["Biology/a.pdf"]
    # With the setting off a missing source is the user's own change, digested or not.
    assert _owed(git_repo, with_sources=True) == []


def test_a_digested_source_whose_deletion_is_staged_is_owed_when_the_setting_deletes_sources(
    git_repo: Path, make_pdf
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    _git(git_repo, "rm", "-q", "Biology/a.pdf")
    _the_job_saved_its_manifest_and_its_commit_failed(course)

    assert _owed(git_repo, with_sources=False) == ["Biology/a.pdf"]


def test_a_digested_source_the_user_deletes_while_the_manifest_is_committed_is_never_owed(
    git_repo: Path, make_pdf
):
    # A source digested before the setting was turned on is one only the user deletes (C88):
    # with the manifest as HEAD holds it, no job of Arbor's left work, so nothing is owed.
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").unlink()

    assert _owed(git_repo, with_sources=False) == []


def test_a_deleted_source_the_manifest_never_digested_is_never_owed(git_repo: Path, make_pdf):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    make_pdf(course / "late.pdf", pages=2, text="Late")
    _git(git_repo, "add", "-A")
    _git(git_repo, "commit", "-q", "-m", "the user adds a file")
    (course / "late.pdf").unlink()

    assert _owed(git_repo, with_sources=False) == []


def test_a_deleted_source_whose_committed_bytes_were_never_digested_is_never_owed(
    git_repo: Path, make_pdf
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=2, text="A newer file under the same name")
    _git(git_repo, "add", "-A")
    _git(git_repo, "commit", "-q", "-m", "the user replaces a.pdf")
    (course / "a.pdf").unlink()

    assert _owed(git_repo, with_sources=False) == []


def test_a_source_deleted_after_it_was_digested_but_never_committed_is_not_owed(
    git_repo: Path, make_pdf
):
    # git never held it: there is no deletion to commit.
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    _digest_with_a_fake(git_repo, commit=False)
    (course / "a.pdf").unlink()

    assert "Biology/a.pdf" not in _owed(git_repo, with_sources=False)


def _clear_the_notebook_flag_after_it_was_committed_owed(git_repo: Path, course: Path) -> None:
    manifest = CourseManifest.load(course)
    manifest.set_synthesis_pending(True)  # a cancelled job left the notebook owed, committed
    manifest.save()
    _git(git_repo, "commit", "-qam", "the notebook is owed")
    manifest.set_synthesis_pending(False)  # the next job built it ...
    manifest.save()
    (course / "course.md").write_text("# Biology\n\nthe rebuilt notebook\n")  # ... and was killed


def test_a_manifest_whose_notebook_flag_was_cleared_but_not_committed_is_owed(
    git_repo: Path, make_pdf
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    _clear_the_notebook_flag_after_it_was_committed_owed(git_repo, course)

    assert _owed(git_repo, with_sources=True) == ["Biology/arbor-course.json"]
    assert _owed(git_repo, with_sources=True, course_file="course.md") == [
        "Biology/arbor-course.json",
        "Biology/course.md",
    ]
    assert build_plan(git_repo, _fast_settings()).commit_owed == ["Biology"]


def test_a_manifest_changed_without_a_flag_cleared_since_head_is_not_owed(git_repo: Path, make_pdf):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    manifest = CourseManifest.load(course)
    manifest.data["a_hand_added_key"] = True  # the committed flag was not set: nothing was owed
    manifest.save()
    (course / "course.md").write_text("# my own notebook edit\n")

    assert _owed(git_repo, with_sources=True, course_file="course.md") == []
    assert build_plan(git_repo, _fast_settings()).commit_owed == []


def test_a_manifest_that_still_owes_its_notebook_is_not_a_commit_owed(git_repo: Path, make_pdf):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    manifest = CourseManifest.load(course)
    manifest.set_synthesis_pending(True)
    manifest.save()
    _git(git_repo, "commit", "-qam", "the notebook is owed")
    manifest.data["a_hand_added_key"] = True
    manifest.save()

    plan = build_plan(git_repo, _fast_settings())

    assert plan.synthesis_pending == ["Biology"] and plan.commit_owed == []


def _git(root: Path, *args: str) -> str:
    import subprocess

    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=True
    ).stdout


# --- P6: the content check, the shift and the local flags in the plan (RFC I1, I3, D8, D12) ---

from arbor_worker.source_flags import set_flag  # noqa: E402


def _pdf_of(path: Path, texts: list[str]) -> Path:
    import fitz

    doc = fitz.open()
    for text in texts:
        doc.new_page().insert_text((72, 72), text)
    doc.save(str(path))
    doc.close()
    return path


def _digested_pdf(root: Path, texts: list[str], settings: WorkerSettings) -> Path:
    course = root / "Biology"
    course.mkdir(exist_ok=True)
    pdf = _pdf_of(course / "mega.pdf", texts)
    _record_for(course, "Biology/mega.pdf", hash_file(pdf), len(texts))
    _store_fingerprints(course, "Biology/mega.pdf", pdf, settings)
    return pdf


def test_a_grown_file_is_contains_old_and_not_shifted(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["Slide 1", "Slide 2", "Slide 3"], settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["Slide 1", "Slide 2", "Slide 3", "Slide 4"])

    [p] = build_plan(git_repo, settings).pending

    assert (p.content_status, p.shifted) == ("contains_old", False)
    assert p.suggested_ranges == [PageRange(4, 4)]


def test_an_insert_in_the_middle_is_shifted_and_suggests_the_whole_file(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["One", "Two", "Three", "Four", "Five"], settings)
    _pdf_of(
        git_repo / "Biology" / "mega.pdf", ["One", "Two", "Inserted", "Three", "Four", "Five"]
    )

    [p] = build_plan(git_repo, settings).pending

    assert (p.content_status, p.shifted) == ("contains_old", True)
    assert p.suggested_ranges == [PageRange(1, 6)]  # the digest runs over the whole file (D12)


def test_an_unrelated_file_under_the_same_name_is_different(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["One", "Two", "Three"], settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["Alpha", "Beta", "Gamma", "Delta"])

    [p] = build_plan(git_repo, settings).pending

    assert (p.content_status, p.shifted) == ("different", False)


def test_a_source_that_was_never_digested_has_no_content_status(git_repo: Path):
    (git_repo / "Biology").mkdir()
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["One", "Two"])

    [p] = build_plan(git_repo, _fast_settings()).pending

    assert p.content_status is None and p.shifted is False


def test_a_source_with_a_record_and_no_stored_fingerprints_is_different_when_its_file_changed(
    git_repo: Path, make_pdf
):
    # C125: a manifest from before fingerprints names the source in a record only. Nothing can be
    # compared page by page, so a file with another hash is `different`, as the import check says.
    course = git_repo / "Biology"
    course.mkdir()
    pdf = make_pdf(course / "mega.pdf", pages=2)
    _record_for(course, "Biology/mega.pdf", hash_file(pdf), 2)
    make_pdf(course / "mega.pdf", pages=5)

    [p] = build_plan(git_repo, _fast_settings()).pending

    assert p.content_status == "different"


def test_a_rebuild_flag_makes_a_current_source_pending_with_the_whole_file(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["One", "Two", "Three"], settings)
    assert build_plan(git_repo, settings).pending == []
    set_flag(git_repo, "Biology/mega.pdf", "rebuild")

    [p] = build_plan(git_repo, settings).pending

    assert p.rebuild is True and p.replace_pending is False
    assert p.suggested_ranges == [PageRange(1, 3)]
    assert p.digested_pages == frozenset()  # a queued job must not skip it as already digested
    [sel] = apply_selections(build_plan(git_repo, settings), {})
    assert sel.rebuild is True and sel.ranges == [PageRange(1, 3)]


def test_a_replace_pending_flag_is_reported_and_carried_to_the_selection(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["One", "Two", "Three"], settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["Alpha", "Beta", "Gamma"])
    set_flag(git_repo, "Biology/mega.pdf", "replace_pending")

    plan = build_plan(git_repo, settings)

    assert [p.replace_pending for p in plan.pending] == [True]
    assert apply_selections(plan, {})[0].replace_pending is True


def test_plan_to_dict_carries_the_content_check_the_shift_and_the_flags(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["One", "Two", "Three", "Four", "Five"], settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["One", "Inserted", "Two", "Three", "Four", "Five"])
    set_flag(git_repo, "Biology/mega.pdf", "rebuild")

    [item] = plan_to_dict(build_plan(git_repo, settings))["pending"]

    assert item["content_status"] == "contains_old"
    assert (item["shifted"], item["rebuild"], item["replace_pending"]) == (True, True, False)


def test_the_flags_default_to_false_and_the_status_to_none_in_the_dict(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=2)

    [item] = plan_to_dict(build_plan(tmp_path, default_settings()))["pending"]

    assert item["content_status"] is None
    assert (item["shifted"], item["rebuild"], item["replace_pending"]) == (False, False, False)


def test_a_pure_cut_to_under_four_fifths_of_the_pages_is_a_delete_only_plan(git_repo: Path):
    settings = _fast_settings()
    texts = [f"Page {name}" for name in "ABCDEFGHIJ"]
    _digested_pdf(git_repo, texts, settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", texts[:4])  # every page left is one it holds

    [p] = build_plan(git_repo, settings).pending

    # Not "ambiguous": nothing is unclear, the lecture only loses the parts past page 4.
    assert (p.alignment_status, p.suggested_ranges, p.shifted) == ("changed", [], False)


def test_a_cut_file_whose_pages_were_also_edited_is_still_ambiguous(git_repo: Path):
    settings = _fast_settings()
    texts = [f"Page {name}" for name in "ABCDEFGHIJ"]
    _digested_pdf(git_repo, texts, settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", [texts[0], "Edited", texts[2], texts[3]])

    [p] = build_plan(git_repo, settings).pending

    assert p.alignment_status == "ambiguous"


# -- P6 fix round 1: a pure cut of a partly digested file --


def _partly_digested_pdf(
    root: Path, texts: list[str], digested: range, settings: WorkerSettings
) -> Path:
    """A source digested on some pages only: the fingerprints of pages nobody digested are empty."""
    pdf = _digested_pdf(root, texts, settings)
    course = root / "Biology"
    manifest = CourseManifest.load(course)
    state = manifest.get_source("Biology/mega.pdf")
    manifest.set_source(
        "Biology/mega.pdf",
        SourceFingerprintState(
            source_hash=state.source_hash,
            page_count=state.page_count,
            fingerprint_kind=state.fingerprint_kind,
            page_fingerprints=[
                fp if page in digested else "" for page, fp in enumerate(state.page_fingerprints, 1)
            ],
            updated_at=state.updated_at,
        ),
    )
    manifest.save()
    return pdf


_TEN = [f"Page {name}" for name in "ABCDEFGHIJ"]


def test_a_cut_to_a_page_nobody_digested_is_a_delete_only_plan(git_repo: Path):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 9), settings)  # digested 1-8 of 10
    _pdf_of(git_repo / "Biology" / "mega.pdf", _TEN[:9])  # cut to 9: page 9 was never digested

    [p] = build_plan(git_repo, settings).pending

    # The never-digested stored page 9 doesn't count against the cut (D9): no page is offered.
    assert (p.alignment_status, p.suggested_ranges, p.shifted) == ("changed", [], False)
    assert p.content_status == "contains_old"


def test_a_pure_cut_of_a_file_digested_on_its_first_pages_only_is_a_delete_only_plan(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 4), settings)  # digested 1-3 of 10
    _pdf_of(git_repo / "Biology" / "mega.pdf", _TEN[:5])  # cut to 5

    [p] = build_plan(git_repo, settings).pending

    assert (p.alignment_status, p.suggested_ranges, p.shifted) == ("changed", [], False)
    assert p.content_status == "contains_old"


def test_a_cut_of_a_partly_digested_file_that_edits_a_digested_page_is_not_a_pure_cut(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 4), settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", [_TEN[0], "Edited", _TEN[2], _TEN[3], _TEN[4]])

    [p] = build_plan(git_repo, settings).pending

    assert p.alignment_status == "ambiguous"


def test_a_cut_that_keeps_no_digested_page_is_not_a_pure_cut(git_repo: Path):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(7, 11), settings)  # digested 7-10 of 10
    _pdf_of(git_repo / "Biology" / "mega.pdf", _TEN[:5])  # every digested page is cut away

    [p] = build_plan(git_repo, settings).pending

    # A delete-only plan would drop every part of the lecture: the file is something else.
    assert p.suggested_ranges != [] or p.alignment_status != "changed"


def test_a_delete_only_plan_for_a_source_with_no_digest_digests_the_whole_file(git_repo: Path):
    settings = _fast_settings()
    pdf = _digested_pdf(git_repo, _TEN, settings)
    manifest = CourseManifest.load(git_repo / "Biology")
    manifest.data["records"] = []  # fingerprints, but no lecture holds the file
    manifest.save()
    _pdf_of(pdf, _TEN[:4])

    [sel] = apply_selections(build_plan(git_repo, settings), {})

    assert sel.ranges == [PageRange(1, 4)]


# -- P6 fix round 2: a change to a partly digested file compares the digested pages only (F78) --

_TWELVE = _TEN + ["Page K", "Page L"]


def test_an_append_to_a_partly_digested_file_suggests_only_the_pages_past_its_old_end(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 4), settings)  # digested 1-3 of 10
    _pdf_of(git_repo / "Biology" / "mega.pdf", _TWELVE)

    [p] = build_plan(git_repo, settings).pending

    # Pages 4-10 were never digested and count for or against nothing (D9): the plan is a clean
    # append, not an `ambiguous` file digested again whole.
    assert (p.alignment_status, p.suggested_ranges, p.shifted) == (
        "clean_append", [PageRange(11, 12)], False
    )
    assert p.content_status == "contains_old"


def test_an_edit_of_a_digested_page_of_a_partly_digested_file_suggests_only_that_page(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 9), settings)  # digested 1-8 of 10
    edited = list(_TEN)
    edited[1] = "Page B was rewritten"
    _pdf_of(git_repo / "Biology" / "mega.pdf", edited)

    [p] = build_plan(git_repo, settings).pending

    # Pages 9-10 were never digested: they are not offered because a digested page changed.
    assert (p.alignment_status, p.suggested_ranges, p.shifted) == ("changed", [PageRange(2, 2)], False)
    assert p.content_status == "contains_old"


def test_an_edit_and_an_append_to_a_partly_digested_file_suggest_both(git_repo: Path):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 9), settings)
    grown = list(_TWELVE)
    grown[1] = "Page B was rewritten"
    _pdf_of(git_repo / "Biology" / "mega.pdf", grown)

    [p] = build_plan(git_repo, settings).pending

    assert (p.alignment_status, p.suggested_ranges, p.shifted) == (
        "changed", [PageRange(2, 2), PageRange(11, 12)], False
    )


def test_an_insert_among_the_digested_pages_of_a_partly_digested_file_is_still_shifted(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 4), settings)
    _pdf_of(git_repo / "Biology" / "mega.pdf", [_TEN[0], "Inserted", *_TEN[1:]])

    [p] = build_plan(git_repo, settings).pending

    assert (p.content_status, p.shifted) == ("contains_old", True)
    assert p.suggested_ranges == [PageRange(1, 11)]


def test_a_delete_among_the_digested_pages_of_a_partly_digested_file_is_still_shifted(
    git_repo: Path,
):
    settings = _fast_settings()
    _partly_digested_pdf(git_repo, _TEN, range(1, 6), settings)  # digested 1-5 of 10
    _pdf_of(git_repo / "Biology" / "mega.pdf", [_TEN[0], *_TEN[2:]])  # page 2 deleted

    [p] = build_plan(git_repo, settings).pending

    assert (p.content_status, p.shifted) == ("contains_old", True)
    assert p.suggested_ranges == [PageRange(1, 9)]


def test_a_fully_digested_file_is_aligned_as_before(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, _TEN, settings)
    edited = list(_TEN)
    edited[4] = "Page E was rewritten"
    _pdf_of(git_repo / "Biology" / "mega.pdf", edited + ["Page K"])

    [p] = build_plan(git_repo, settings).pending

    assert (p.alignment_status, p.suggested_ranges) == ("changed", [PageRange(5, 5), PageRange(11, 11)])


# -- P6 fix round 2: a re-saved file whose pages all match has nothing to digest (F80) --


def _resaved(pdf: Path, title: str) -> None:
    """The same pages in a file of other bytes (new metadata, as an export makes)."""
    import fitz

    with fitz.open(str(pdf)) as doc:
        doc.set_metadata({"title": title})
        doc.save(str(pdf.with_name("resaved.tmp")))
    pdf.with_name("resaved.tmp").replace(pdf)


def test_a_resaved_file_whose_pages_all_match_is_a_delete_only_plan(git_repo: Path):
    settings = _fast_settings()
    pdf = _digested_pdf(git_repo, _TEN, settings)
    before = hash_file(pdf)
    _resaved(pdf, "re-exported")
    assert hash_file(pdf) != before

    [p] = build_plan(git_repo, settings).pending
    [sel] = apply_selections(build_plan(git_repo, settings), {})

    assert (p.alignment_status, p.suggested_ranges, p.content_status) == ("identical", [], "contains_old")
    assert sel.ranges == []  # nothing to digest: the job only stamps the new file


def test_a_resaved_partly_digested_file_is_a_delete_only_plan_too(git_repo: Path):
    settings = _fast_settings()
    pdf = _partly_digested_pdf(git_repo, _TEN, range(1, 4), settings)
    _resaved(pdf, "re-exported")

    [p] = build_plan(git_repo, settings).pending
    [sel] = apply_selections(build_plan(git_repo, settings), {})

    assert p.suggested_ranges == [] and p.content_status == "contains_old"
    assert sel.ranges == []


# --- P6 rev 2: the content check of a source with several lectures, or none left on disk ---

import dataclasses  # noqa: E402

from multi_lecture_fixture import build_multi_lecture_library, write_pdf  # noqa: E402

from arbor_worker.import_check import classify_import  # noqa: E402


def test_a_source_whose_digest_files_are_gone_still_gets_a_content_status_from_its_stored_fingerprints(
    git_repo: Path,
):
    # Q131, Q145: the check reads the `sources` entry, never the digest files.
    lib = build_multi_lecture_library(git_repo, [(1, 6)])
    (lib.course / lib.digest_files[0]).unlink()
    lib.grow(8)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "contains_old"


def test_a_stored_entry_with_no_fingerprints_has_a_content_status(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 6)])
    manifest = lib.manifest()
    entry = manifest.get_source(lib.source_rel)
    manifest.set_source(lib.source_rel, dataclasses.replace(entry, page_fingerprints=[]))
    manifest.save()
    lib.grow(8)

    [p] = build_plan(git_repo, lib.settings).pending

    # Nothing was fingerprinted, so nothing can be compared: `different`, as the import check says.
    assert p.content_status == "different"


def test_a_pure_cut_of_a_two_lecture_file_to_half_its_pages_reads_contains_old(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    lib.cut(10)  # 10 of 20 pages: under the 0.8 match test, but a cut that loses nothing it kept

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "contains_old"
    assert (p.alignment_status, p.suggested_ranges, p.shifted) == ("changed", [], False)


def test_a_one_page_stub_of_a_thirty_page_file_stays_different(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 30)])
    lib.cut(1)  # page 1 is a page the lecture holds, but a stub is under half its length

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "different"


def test_a_pure_cut_that_keeps_only_pages_that_say_nothing_stays_different(git_repo: Path):
    settings = _fast_settings()
    _digested_pdf(git_repo, ["Divider"] * 10, settings)  # one fingerprint ten times matches any file
    _pdf_of(git_repo / "Biology" / "mega.pdf", ["Divider"] * 8)

    [p] = build_plan(git_repo, settings).pending

    assert p.content_status == "different"


def test_a_pure_cut_that_leaves_only_the_second_lectures_pages_still_reads_contains_old(
    git_repo: Path,
):
    # The check reads the file's fingerprints, not a lecture's: the first record in the manifest
    # has no page left here and the cut is still a cut of what was digested.
    lib = build_multi_lecture_library(git_repo, [(11, 20), (1, 5)])
    lib.cut(10)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "contains_old"


def test_a_fourteen_page_file_cut_to_ten_in_place_is_contains_old_but_re_imported_is_different(
    git_repo: Path, tmp_path: Path
):
    # Q208: the plan item's rule is looser than D9's 0.8 match test, which the import check keeps.
    lib = build_multi_lecture_library(git_repo, [(1, 14)])
    lib.cut(10)
    upload = write_pdf(tmp_path / "a.pdf", 10)  # the same ten pages, uploaded under the same name

    [p] = build_plan(git_repo, lib.settings).pending
    [row] = classify_import(git_repo, "Biology", [str(upload)], settings=lib.settings)

    assert p.content_status == "contains_old"
    assert (row["clash"], row["status"]) == (True, "different")


def test_a_cut_to_the_pages_of_a_lecture_whose_digest_is_gone_reads_different(git_repo: Path):
    # QA F84: lectures on 1-10 and 11-20, the first one's digest file deleted, the file cut to 10.
    # The worker counts the lectures by digest files on disk (Q161), so the source has one lecture
    # with no page left, and the plan item reads `different` (Q198), not `contains_old`.
    lib = build_multi_lecture_library(git_repo, [(1, 10), (11, 20)])
    (lib.course / lib.digest_files[0]).unlink()
    lib.cut(10)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "different"


def test_a_cut_to_the_pages_of_a_lecture_that_has_its_digest_still_reads_contains_old(git_repo: Path):
    # The other side of F84: the second lecture's digest is gone, the first keeps its pages.
    lib = build_multi_lecture_library(git_repo, [(1, 10), (11, 20)])
    (lib.course / lib.digest_files[1]).unlink()
    lib.cut(10)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.content_status == "contains_old"


# --- P6 council round 1, fix 1: a lecture whose digest file is gone holds no digested page ---


def _stamped_after_a_cut_job(lib, pages: int) -> None:
    """The state a job that only cut the file leaves (D13): the shorter file's hash and page count
    on the source's entry and latest record, its fingerprints cut to the pages left."""
    manifest = lib.manifest()
    entry = manifest.get_source(lib.source_rel)
    new_hash = hash_file(lib.source)
    manifest.set_source(
        lib.source_rel,
        dataclasses.replace(
            entry,
            source_hash=new_hash,
            page_count=pages,
            page_fingerprints=entry.page_fingerprints[:pages],
        ),
    )
    manifest.stamp_latest(lib.source_rel, new_hash, pages)
    manifest.save()
    lib.commit("a job cut the file")


def test_an_edited_file_whose_first_lectures_digest_is_gone_reads_different_like_the_import_check(
    git_repo: Path, tmp_path: Path
):
    # C90: lectures on 1-18 and 19-20, cut to 18 (the second is kept), then the first lecture's
    # digest is deleted and page 3 edited. The first lecture counts as deleted (Q161, Q180), so
    # the 17 pages that still match are no digested pages: only 19-20 are, and the file has
    # neither (Q198). The import dialog says `different`; so does the plan item.
    lib = build_multi_lecture_library(git_repo, [(1, 18), (19, 20)])
    lib.cut(18)
    _stamped_after_a_cut_job(lib, 18)
    (lib.course / lib.digest_files[0]).unlink()
    lib.edit(3)
    lib.commit("the first digest is deleted and page 3 edited")
    upload = tmp_path / "a.pdf"
    upload.write_bytes(lib.source.read_bytes())

    [p] = build_plan(git_repo, lib.settings).pending
    [row] = classify_import(git_repo, "Biology", [str(upload)], settings=lib.settings)

    assert row["status"] == "different"
    assert p.content_status == "different"


# --- P13: a plan item says how many lectures its source has (I3, Q116, Q146, Q161) ---


def test_a_source_with_one_lecture_on_disk_has_a_lecture_count_of_one(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 6)])
    lib.grow(8)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.lecture_count == 1


def test_a_source_with_two_lectures_on_disk_has_a_lecture_count_of_two(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    lib.grow(22)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.lecture_count == 2


def test_a_lecture_of_several_runs_counts_once(git_repo: Path):
    # Two records name the first lecture's digest file; the count is of digest files.
    lib = build_multi_lecture_library(git_repo, [[(1, 3), (8, 10)], (11, 12)])
    lib.grow(14)
    assert len(lib.records()) == 3

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.lecture_count == 2


def test_a_lecture_whose_digest_file_is_gone_is_not_counted(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    (lib.course / lib.digest_files[1]).unlink()
    lib.grow(22)

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.lecture_count == 1


def test_a_source_with_no_lecture_on_disk_has_a_lecture_count_of_zero(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    for digest_file in lib.digest_files:
        (lib.course / digest_file).unlink()
    lib.grow(22)
    assert len(lib.records()) == 2  # the records still name both lectures

    [p] = build_plan(git_repo, lib.settings).pending

    assert p.lecture_count == 0


def test_a_source_with_no_records_has_a_lecture_count_of_zero(tmp_path: Path, make_pdf):
    (tmp_path / "Biology").mkdir()
    make_pdf(tmp_path / "Biology" / "mega.pdf", pages=3)

    [p] = build_plan(tmp_path, default_settings()).pending

    assert p.lecture_count == 0


def test_a_sources_lecture_count_leaves_out_the_lectures_of_another_source_in_its_class(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    lib.grow(22)
    other = lib.course / "b.pdf"
    write_pdf(other, 3)
    _record_for(lib.course, "Biology/b.pdf", hash_file(other), 3)
    (lib.course / "digests" / "2026-08-12.md").write_text("# Other\n")
    write_pdf(other, 5)
    lib.commit("a second source")

    counts = {p.path: p.lecture_count for p in build_plan(git_repo, lib.settings).pending}

    assert counts == {"Biology/a.pdf": 2, "Biology/b.pdf": 1}


def test_plan_update_prints_the_lecture_count_beside_the_other_plan_item_fields(
    git_repo: Path, capsys: pytest.CaptureFixture[str]
):
    import json

    from arbor_worker import cli

    lib = build_multi_lecture_library(git_repo, [(1, 12), (13, 20)])
    lib.grow(22)

    assert cli.main(["plan-update", "--root", str(git_repo)]) == 0
    [item] = json.loads(capsys.readouterr().out)["pending"]

    assert item["lecture_count"] == 2
    assert {"content_status", "shifted", "rebuild", "replace_pending"} <= set(item)


# ---- P8 fix 2: a move Arbor journaled and was killed before committing is owed whole ----------


def _journaled(
    git_repo: Path,
    kind: str,
    old: str | None,
    new: str | None,
    paths: list[str],
    *,
    applied: bool = True,
    digest: str | None = None,
) -> dict:
    """What a flow leaves when its worker is killed: its record in the journal."""
    from arbor_worker import source_flags

    move = {"kind": kind, "course": "Biology", "old": old, "new": new, "paths": paths, "message": "lecture: move"}
    if digest is not None:
        move["digest"] = digest
    record = source_flags.begin_move(git_repo, move)
    if applied:
        source_flags.set_move_phase(git_repo, record["id"], "applied")
    return record


def _arbor_moved(course: Path, old: str, new: str) -> None:
    """The steps of a rename or auto-name that were done: the file moved and the manifest pointing at it."""
    (course / old).rename(course / new)
    manifest = CourseManifest.load(course)
    manifest.move_source(f"Biology/{old}", f"Biology/{new}")
    manifest.save()


@pytest.mark.parametrize("with_sources", [True, False])
@pytest.mark.parametrize("staged", [False, True])
def test_a_move_arbor_journaled_and_did_not_commit_is_owed_with_its_old_paths_deletion(
    git_repo: Path, make_pdf, with_sources: bool, staged: bool
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    _arbor_moved(course, "a.pdf", "Moved.pdf")
    _journaled(git_repo, "auto_name", "Biology/a.pdf", "Biology/Moved.pdf",
               ["Biology/arbor-course.json", "Biology/a.pdf", "Biology/Moved.pdf"])  # fmt: skip
    if staged:  # killed between `git add` and `git commit`
        _git(git_repo, "add", "-A")

    assert _owed(git_repo, with_sources=with_sources) == ["Biology/Moved.pdf", "Biology/a.pdf"]
    assert build_plan(git_repo, _fast_settings()).commit_owed == ["Biology"]


@pytest.mark.parametrize("with_sources", [True, False])
def test_a_split_arbor_journaled_and_did_not_commit_is_owed_with_its_old_paths_deletion(
    git_repo: Path, make_pdf, with_sources: bool
):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").rename(course / "a-2.pdf")
    _journaled(git_repo, "split", "Biology/a.pdf", "Biology/a-2.pdf", ["Biology/a.pdf", "Biology/a-2.pdf"])

    assert _owed(git_repo, with_sources=with_sources) == ["Biology/a-2.pdf", "Biology/a.pdf"]


def test_the_title_overrides_file_is_owed_with_a_rename_that_was_not_committed(git_repo: Path, make_pdf):
    import json

    course = _a_digested_and_committed_class(git_repo, make_pdf)
    path = git_repo / ".arbor" / "courses.json"
    path.parent.mkdir(exist_ok=True)
    path.write_text(json.dumps({"version": 1, "courses": {"Biology": {"titles": {"digests/2026-08-12.md": "Heart"}}}}))
    _journaled(git_repo, "rename", None, None,
               ["Biology/digests/2026-08-12.md", ".arbor/courses.json", "Biology/arbor-course.json"],
               digest="digests/2026-08-12.md")  # fmt: skip

    assert _owed(git_repo, with_sources=True) == [".arbor/courses.json"]
    assert build_plan(git_repo, _fast_settings()).commit_owed == ["Biology"]
    assert course.is_dir()


def test_a_move_is_owed_even_when_its_classs_manifest_names_nothing(git_repo: Path):
    import json

    (git_repo / "Biology").mkdir()
    path = git_repo / ".arbor" / "courses.json"
    path.parent.mkdir(exist_ok=True)
    path.write_text(json.dumps({"version": 1, "courses": {"Biology": {"titles": {"digests/x.md": "Heart"}}}}))
    _journaled(git_repo, "rename", None, None, [".arbor/courses.json", "Biology/arbor-course.json"])

    assert _owed(git_repo, with_sources=True) == [".arbor/courses.json"]


def test_a_source_the_user_deleted_by_hand_stays_the_users_change_beside_a_copy_with_the_same_bytes(
    git_repo: Path, make_pdf
):
    # F102: the guess that took this deletion for Arbor's looked at a flagged file with the old file's
    # bytes beside it. Only a move Arbor journaled is Arbor's, whatever is beside the deletion.
    import shutil

    from arbor_worker.source_flags import set_flag

    course = _a_digested_and_committed_class(git_repo, make_pdf)
    shutil.copy(course / "a.pdf", course / "notes-2.pdf")  # a keep-both import of the same bytes
    set_flag(git_repo, "Biology/notes-2.pdf", "auto_name")
    (course / "a.pdf").unlink()  # the user's own deletion

    assert _owed(git_repo, with_sources=True) == []
    assert _owed(git_repo, with_sources=False) == []


def test_a_source_the_user_renamed_by_hand_stays_the_users_change(git_repo: Path, make_pdf):
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").rename(course / "Mine.pdf")

    assert _owed(git_repo, with_sources=True) == []
    assert _owed(git_repo, with_sources=False) == []


def test_a_deleted_source_that_is_not_the_one_arbor_moved_stays_the_users_change(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "c.pdf", pages=2, text="Other")
    _digest_with_a_fake(git_repo, commit=True)
    (course / "a.pdf").unlink()  # the user's deletion
    _arbor_moved(course, "c.pdf", "Moved.pdf")  # Arbor's move, of another file
    _journaled(git_repo, "auto_name", "Biology/c.pdf", "Biology/Moved.pdf",
               ["Biology/arbor-course.json", "Biology/c.pdf", "Biology/Moved.pdf"])  # fmt: skip

    assert _owed(git_repo, with_sources=True) == ["Biology/Moved.pdf", "Biology/c.pdf"]


def test_a_move_that_is_not_applied_yet_is_not_owed_and_its_class_is_held_out_of_the_plan(
    git_repo: Path, make_pdf
):
    # A move with steps left is half done: its files are not a state to commit, nor to digest.
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").rename(course / "a-2.pdf")  # the file moved, the manifest still names a.pdf
    _journaled(git_repo, "auto_name", "Biology/a.pdf", "Biology/a-2.pdf",
               ["Biology/arbor-course.json", "Biology/a.pdf", "Biology/a-2.pdf"], applied=False)  # fmt: skip

    assert _owed(git_repo, with_sources=True) == []
    plan = build_plan(git_repo, _fast_settings(), recover=False)
    assert plan.pending == [] and plan.current == [] and plan.commit_owed == []


def test_a_move_with_nothing_of_it_uncommitted_is_owed_nothing_and_is_forgotten_by_the_next_plan(
    git_repo: Path, make_pdf
):
    from arbor_worker import source_flags

    _a_digested_and_committed_class(git_repo, make_pdf)
    _journaled(git_repo, "auto_name", "Biology/a.pdf", "Biology/a.pdf", ["Biology/a.pdf"])  # all committed

    assert _owed(git_repo, with_sources=True) == []
    assert build_plan(git_repo, _fast_settings()).commit_owed == []
    assert source_flags.pending_moves(git_repo) == []


def test_a_move_of_another_class_is_not_this_classs_commit(git_repo: Path, make_pdf):
    from arbor_worker import source_flags

    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").rename(course / "a-2.pdf")
    source_flags.begin_move(
        git_repo,
        {"kind": "split", "course": "Chemistry", "old": "Biology/a.pdf", "new": "Biology/a-2.pdf",
         "paths": ["Biology/a.pdf", "Biology/a-2.pdf"], "message": "m"},
    )  # fmt: skip
    for move in source_flags.pending_moves(git_repo):
        source_flags.set_move_phase(git_repo, move["id"], "applied")

    assert _owed(git_repo, with_sources=True) == []


def test_plan_update_does_not_settle_a_move_while_a_job_runs(git_repo: Path, make_pdf, monkeypatch, capsys):
    import json

    from arbor_worker import cli, source_flags

    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "a.pdf").rename(course / "a-2.pdf")  # a split's file move, nothing else done
    _journaled(git_repo, "split", "Biology/a.pdf", "Biology/a-2.pdf",
               ["Biology/a.pdf", "Biology/a-2.pdf"], applied=False)  # fmt: skip
    monkeypatch.setattr("arbor_worker.gitstate.jobs_running", lambda root: True)

    assert cli.main(["plan-update", "--root", str(git_repo)]) == 0
    assert json.loads(capsys.readouterr().out)["pending"] == []
    assert [m["phase"] for m in source_flags.pending_moves(git_repo)] == ["planned"]  # left for the job

    monkeypatch.undo()
    assert cli.main(["plan-update", "--root", str(git_repo)]) == 0
    capsys.readouterr()
    # With no job running the review settles the move and commits it (C110): a job for another
    # class would otherwise leave this class's moved files uncommitted.
    assert source_flags.pending_moves(git_repo) == []
    assert _git(git_repo, "status", "--porcelain").strip() == ""
    assert _git(git_repo, "log", "-1", "--format=%s").strip() == "lecture: move"


def test_a_job_scoped_to_one_class_leaves_another_classs_killed_move_to_that_class(
    git_repo: Path, make_pdf
):
    """QA F103: a job for one class never moves another class's files (Q14): the move a killed
    worker left in Biology waits for a job (or a plan) that covers Biology."""
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    record = _journaled(git_repo, "auto_name", "Biology/a.pdf", "Biology/Moved.pdf",
                        ["Biology/arbor-course.json", "Biology/a.pdf", "Biology/Moved.pdf"],
                        applied=False)  # fmt: skip

    plan = build_plan(git_repo, _fast_settings(), courses=["Chemistry"])

    assert (course / "a.pdf").is_file() and not (course / "Moved.pdf").exists()
    assert [m["phase"] for m in source_flags_pending(git_repo)] == ["planned"]
    assert all(p.course != "Biology" for p in plan.pending)

    build_plan(git_repo, _fast_settings(), courses=["Biology"])

    assert (course / "Moved.pdf").is_file() and not (course / "a.pdf").exists()
    assert [(m["id"], m["phase"]) for m in source_flags_pending(git_repo)] == [(record["id"], "applied")]


def source_flags_pending(root: Path) -> list[dict]:
    from arbor_worker import source_flags

    return source_flags.pending_moves(root)


def test_a_change_made_after_a_commit_took_a_moves_paths_is_not_owed_by_its_lingering_record(
    git_repo: Path, make_pdf
):
    """C105: a record owns its paths only until a commit has taken them. A job that committed the
    move without ending its record leaves it behind; a hand deletion of the renamed source after
    that is the user's own change."""
    from arbor_worker import source_flags

    course = _a_digested_and_committed_class(git_repo, make_pdf)
    _arbor_moved(course, "a.pdf", "Moved.pdf")
    paths = ["Biology/arbor-course.json", "Biology/a.pdf", "Biology/Moved.pdf"]
    record = _journaled(git_repo, "auto_name", "Biology/a.pdf", "Biology/Moved.pdf", paths, applied=False)
    head = _git(git_repo, "rev-parse", "HEAD").strip()
    source_flags.set_move_phase(git_repo, record["id"], "applied", applied_head=head)
    assert _owed(git_repo, with_sources=True) == ["Biology/Moved.pdf", "Biology/a.pdf"]

    _git(git_repo, "add", "-A")
    _git(git_repo, "commit", "-q", "-m", "digest: Biology")  # the job's commit lands the move
    (course / "Moved.pdf").unlink()  # the user's own change, later

    assert _owed(git_repo, with_sources=True) == []


# --- P14: a job never digests a different file the user hasn't chosen to rebuild (D8, Q185, Q188, Q190) ---

import io  # noqa: E402

from multi_lecture_fixture import BODY  # noqa: E402
from prompt_marked_fake import PromptMarkedFake  # noqa: E402

from arbor_worker.events import EventEmitter, parse_lines  # noqa: E402
from arbor_worker.page_markers import parse_page_markers  # noqa: E402
from arbor_worker import pipeline  # noqa: E402
from arbor_worker.pipeline import run_update  # noqa: E402
from arbor_worker.source_flags import read_flags  # noqa: E402

NOTHING_HAPPENED = ["run_started", "nothing_to_process", "run_done"]


def _job(root: Path, settings: WorkerSettings, provider=None, **kwargs):
    """One job with a fake provider: (result, provider, the types of the events it emitted)."""
    result, provider, events = _job_events(root, settings, provider, **kwargs)
    return result, provider, [e["type"] for e in events]


def _job_events(root: Path, settings: WorkerSettings, provider=None, **kwargs):
    """One job with a fake provider: (result, provider, every event it emitted)."""
    provider = provider or PromptMarkedFake(BODY)
    out = io.StringIO()
    result = run_update(root, "m", provider, EventEmitter(out), settings, **kwargs)
    return result, provider, parse_lines(out.getvalue())


def _tree(root: Path) -> dict[str, bytes]:
    """Every file of the library but git's own and the cache: what a job that did nothing leaves."""
    return {
        p.relative_to(root).as_posix(): p.read_bytes()
        for p in sorted(root.rglob("*"))
        if p.is_file() and ".git" not in p.relative_to(root).parts and "_arbor_cache" not in p.parts
    }


def _blocks_of(path: Path) -> list[tuple[int, int]]:
    return [(s.page_range.start, s.page_range.end) for s in parse_page_markers(path.read_text()).spans]


def _a_different_file_in_place(git_repo: Path, *, lectures=((1, 6),), pages: int = 8):
    """A digested class whose source was then overwritten, outside Arbor, by an unrelated file."""
    lib = build_multi_lecture_library(git_repo, list(lectures))
    _pdf_of(lib.source, [f"Unrelated page {n}" for n in range(pages)])
    lib.commit("the file was overwritten with an unrelated one")
    [p] = build_plan(git_repo, lib.settings).pending
    assert p.content_status == "different" and not p.rebuild
    return lib


def _still_pending_as_different(lib) -> None:
    [p] = build_plan(lib.root, lib.settings).pending
    assert (p.path, p.content_status, p.rebuild) == (lib.source_rel, "different", False)


def test_a_job_with_no_selection_leaves_a_different_source_pending_and_ends_done(git_repo: Path):
    # The folder watch plans with no selections (Q176, Q179): nothing is asked, nothing is digested.
    lib = _a_different_file_in_place(git_repo)
    before = _tree(git_repo)

    result, provider, types = _job(git_repo, lib.settings)

    assert (result.processed, result.failed) == (0, 0) and provider.calls == []
    assert types == NOTHING_HAPPENED  # no source event, no error, no warning (Q190)
    assert _tree(git_repo) == before
    _still_pending_as_different(lib)


@pytest.mark.parametrize(
    "ranges",
    [[PageRange(1, 3)], None, [PageRange(1, 99)]],
    ids=["some-pages", "the-whole-file", "pages-past-the-end"],
)
def test_a_job_whose_selection_names_a_different_source_leaves_it_pending_with_no_event_or_error(
    git_repo: Path, ranges
):
    # A review's Confirm sends one selection per pending item (Q185); even a range the file
    # doesn't have is not an error, since the item is never looked at.
    lib = _a_different_file_in_place(git_repo)
    before = _tree(git_repo)

    result, provider, types = _job(
        git_repo, lib.settings, selections={lib.source_rel: ranges}, courses=["Biology"]
    )

    assert (result.processed, result.failed) == (0, 0) and provider.calls == []
    assert types == NOTHING_HAPPENED
    assert _tree(git_repo) == before
    _still_pending_as_different(lib)


@pytest.mark.parametrize(
    ("named", "digested"),
    [("no-one", 1), ("both", 1), ("only-the-different-one", 0)],
)
def test_a_job_ends_done_on_the_items_that_are_not_held_back(git_repo: Path, make_pdf, named, digested):
    lib = _a_different_file_in_place(git_repo)
    make_pdf(lib.course / "b.pdf", pages=2)  # a new source in the same class
    lib.commit("a new source")
    selections = {
        "no-one": {},
        "both": {lib.source_rel: None, "Biology/b.pdf": None},
        # The user asked for the held file alone: nothing else is picked up in its place.
        "only-the-different-one": {lib.source_rel: None},
    }[named]
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()

    result, _, types = _job(git_repo, lib.settings, selections=selections)

    assert (result.processed, result.failed) == (digested, 0)
    assert "source_failed" not in types and "error" not in types
    assert (lib.course / lib.digest_files[0]).read_bytes() == old_digest
    # The held-back file stays pending; the new one is, only if the job didn't take it.
    still_pending = sorted(p.path for p in build_plan(git_repo, lib.settings).pending)
    assert still_pending == sorted([lib.source_rel] + ([] if digested else ["Biology/b.pdf"]))


@pytest.mark.parametrize("selected", [False, True], ids=["no-selection", "selection-names-it"])
def test_a_job_digests_a_different_source_flagged_rebuild(git_repo: Path, selected):
    lib = _a_different_file_in_place(git_repo)
    set_flag(git_repo, lib.source_rel, "rebuild")
    selections = {lib.source_rel: None} if selected else None

    result, provider, types = _job(git_repo, lib.settings, selections=selections)

    assert (result.processed, result.failed) == (1, 0) and len(provider.calls) == 1
    assert _blocks_of(lib.course / lib.digest_files[0]) == [(1, 8)]  # the new file's pages
    assert build_plan(git_repo, lib.settings).pending == []


def test_a_job_digests_a_different_source_when_it_is_not_to_hold_it_back(git_repo: Path):
    # An SSH worker has no way to set a rebuild flag, so nothing is held back there (Q188).
    lib = _a_different_file_in_place(git_repo)

    result, _, _ = _job(git_repo, lib.settings, hold_back_different=False)

    assert (result.processed, result.failed) == (1, 0)
    assert build_plan(git_repo, lib.settings).pending == []


def test_a_job_digests_a_pure_cut_that_keeps_at_least_half_the_old_pages(git_repo: Path):
    # Q195, Q200: lectures on 1-5 and 6-8 cut to 5 pages read `contains_old`, so the job takes
    # them as an update: the second lecture has no page left and stays as it was (Q97).
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    lib.cut(5)
    lib.commit("the file was cut")
    [p] = build_plan(git_repo, lib.settings).pending
    assert p.content_status == "contains_old"
    second = (lib.course / lib.digest_files[1]).read_bytes()

    result, _, types = _job(git_repo, lib.settings)

    assert (result.processed, result.failed) == (1, 0) and "source_done" in types
    assert (lib.course / lib.digest_files[1]).read_bytes() == second
    assert build_plan(git_repo, lib.settings).pending == []


def test_a_job_leaves_out_a_one_page_stub_of_a_thirty_page_file(git_repo: Path):
    # Q200: page 1 is a page the lecture holds, but a stub is under half its length.
    lib = build_multi_lecture_library(git_repo, [(1, 30)])
    lib.cut(1)
    lib.commit("the file was cut to one page")
    before = _tree(git_repo)

    result, provider, types = _job(git_repo, lib.settings)

    assert (result.processed, result.failed) == (0, 0) and provider.calls == []
    assert types == NOTHING_HAPPENED
    assert _tree(git_repo) == before
    _still_pending_as_different(lib)


def test_a_job_leaves_out_a_one_lecture_source_with_no_digested_page_left(git_repo: Path):
    # Q198: a lecture digested on pages 6-10 of a file cut to its first five. The file is long
    # enough, but nothing the lecture holds is left in it: `different`, so it waits for the user.
    lib = build_multi_lecture_library(git_repo, [(6, 10)])
    lib.cut(5)
    lib.commit("the file was cut to pages the lecture doesn't hold")
    before = _tree(git_repo)

    result, provider, types = _job(git_repo, lib.settings)

    assert (result.processed, result.failed) == (0, 0) and provider.calls == []
    assert types == NOTHING_HAPPENED
    assert _tree(git_repo) == before
    _still_pending_as_different(lib)


# --- P14 council round 1: C125 (a manifest from before fingerprints), C126 (a file overwritten mid-job) ---

import json  # noqa: E402
import shutil  # noqa: E402
import subprocess  # noqa: E402

from arbor_worker.planning import held_back_paths  # noqa: E402


def _a_legacy_library(git_repo: Path):
    """A digested class as an app before v0.0.2 left it: records and a digest, `version: 1`, no `sources`."""
    lib = build_multi_lecture_library(git_repo, [(1, 6)], pages=6)
    path = lib.course / CourseManifest.FILENAME
    data = json.loads(path.read_text())
    data.pop("sources")
    data["version"] = 1
    path.write_text(json.dumps(data, indent=2))
    lib.commit("a manifest from before page fingerprints")
    assert lib.manifest().get_source(lib.source_rel) is None  # the record is all it knows of the file
    return lib


def test_a_job_leaves_a_legacy_lecture_overwritten_in_place_pending(git_repo: Path):
    # C125: with no page fingerprints to compare, an unrelated file copied over the source is
    # `different` (the import check says so too), so a local job leaves it for the user's choice.
    lib = _a_legacy_library(git_repo)
    _pdf_of(lib.source, [f"Unrelated page {n}" for n in range(6)])
    lib.commit("overwritten in place")
    [p] = build_plan(git_repo, lib.settings).pending
    assert (p.content_status, p.previously_digested, p.rebuild) == ("different", True, False)
    before = _tree(git_repo)

    result, provider, types = _job(git_repo, lib.settings)

    assert (result.processed, result.failed) == (0, 0) and provider.calls == []
    assert types == NOTHING_HAPPENED
    assert _tree(git_repo) == before  # the lecture's digest is as it was
    _still_pending_as_different(lib)


@pytest.mark.parametrize("change", ["unrelated", "appended", "one-page-edited"])
def test_the_plan_reads_a_legacy_source_as_the_import_check_does(git_repo: Path, tmp_path: Path, change):
    # C125: both answer from the latest record's hash and page count (C35), so whatever the change,
    # a file with another hash is `different`; no change reads `contains_old` for such a source.
    lib = _a_legacy_library(git_repo)
    changed = tmp_path / "elsewhere" / lib.source_name
    changed.parent.mkdir()
    if change == "unrelated":
        _pdf_of(changed, [f"Unrelated page {n}" for n in range(6)])
    elif change == "appended":
        write_pdf(changed, 8)
    else:
        write_pdf(changed, 6, edited=[2])
    [row] = classify_import(git_repo, "Biology", [str(changed)], settings=lib.settings)

    shutil.copy(changed, lib.source)
    lib.commit("the same change, in place")
    [p] = build_plan(git_repo, lib.settings).pending

    assert row["status"] == p.content_status == "different"
    assert held_back_paths(build_plan(git_repo, lib.settings)) == {lib.source_rel}


def test_an_unchanged_legacy_source_is_current_and_reads_same_when_it_is_listed(git_repo: Path):
    # C125: only a file with the record's own hash is `same`. Unchanged, the source isn't pending;
    # a rebuild flag lists it anyway, and it is not held back.
    lib = _a_legacy_library(git_repo)
    plan = build_plan(git_repo, lib.settings)
    assert plan.pending == [] and plan.current == [lib.source_rel]

    set_flag(git_repo, lib.source_rel, "rebuild")
    plan = build_plan(git_repo, lib.settings)
    [p] = plan.pending

    assert (p.content_status, p.rebuild) == ("same", True)
    assert held_back_paths(plan) == frozenset()
    result, _, _ = _job(git_repo, lib.settings)
    assert (result.processed, result.failed) == (1, 0)


class _OverwriteOnFirstCall(PromptMarkedFake):
    """While the job digests its first source, the user copies an unrelated file over `target`."""

    def __init__(self, body: str, target: Path, pages: int):
        super().__init__(body)
        self.target, self.pages, self.overwritten = target, pages, False

    def run(self, request):
        if not self.overwritten:
            self.overwritten = True
            _pdf_of(self.target, [f"Unrelated page {n}" for n in range(self.pages)])
        return super().run(request)


def _an_edit_and_a_new_source(git_repo: Path, make_pdf):
    """`b.pdf` is new and sorts first; `z.pdf` has an edited page 2 (`contains_old`, a patch)."""
    lib = build_multi_lecture_library(git_repo, [(1, 10)], source="z.pdf")
    lib.edit(2)
    make_pdf(lib.course / "b.pdf", pages=2)
    lib.commit("an edit and a new source")
    by_path = {p.path: p for p in build_plan(git_repo, lib.settings).pending}
    assert by_path["Biology/z.pdf"].content_status == "contains_old"
    assert by_path["Biology/b.pdf"].content_status is None
    return lib


def _committed_paths(root: Path) -> list[str]:
    shown = subprocess.run(
        ["git", "-C", str(root), "show", "--name-only", "--format=", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    )
    return shown.stdout.split()


def test_a_source_overwritten_before_its_turn_is_left_pending_and_untouched(git_repo: Path, make_pdf):
    # C126: z.pdf was a patch of page 2 when the job planned it; an unrelated file lands on it
    # while b.pdf is digested. The hold-back was decided from the plan, so it is the job that
    # sees the file is no longer the one it classified: it leaves it alone, with no event.
    lib = _an_edit_and_a_new_source(git_repo, make_pdf)
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    provider = _OverwriteOnFirstCall(BODY, lib.source, pages=10)

    result, _, events = _job_events(git_repo, lib.settings, provider)

    assert provider.overwritten
    assert (result.processed, result.failed, result.skipped) == (1, 0, 1)
    assert events[-1]["type"] == "run_done" and events[-1]["processed"] == 1
    assert not [e for e in events if e["type"] in ("source_failed", "error", "warning")]
    assert _sources_announced(events) == ["Biology/b.pdf", "Biology/b.pdf"]
    assert (lib.course / lib.digest_files[0]).read_bytes() == old_digest
    committed = _committed_paths(git_repo)
    assert "Biology/z.pdf" not in committed and any(f.startswith("Biology/digests/") for f in committed)
    [p] = build_plan(git_repo, lib.settings).pending
    assert (p.path, p.content_status, p.rebuild) == (lib.source_rel, "different", False)


def _sources_announced(events: list[dict]) -> list[str]:
    return [e["source"] for e in events if e["type"] in ("source_started", "source_done")]


class _GrowOnFirstCall(PromptMarkedFake):
    """While the job digests its first source, the user replaces `target` with a longer file whose
    first pages are the same pages (what a later upload of the same lecture looks like)."""

    def __init__(self, body: str, target: Path, pages: int):
        super().__init__(body)
        self.target, self.pages, self.grown = target, pages, False

    def run(self, request):
        if not self.grown:
            self.grown = True
            write_pdf(self.target, self.pages)
        return super().run(request)


class _OverwriteOnSecondCall(PromptMarkedFake):
    """While the job digests its second call, the user copies an unrelated file over `target`."""

    def __init__(self, body: str, target: Path, pages: int):
        super().__init__(body)
        self.target, self.pages, self.overwritten = target, pages, False

    def run(self, request):
        if self.calls and not self.overwritten:
            self.overwritten = True
            _pdf_of(self.target, [f"Unrelated page {n}" for n in range(self.pages)])
        return super().run(request)


def test_a_rebuild_source_replaced_after_the_plan_is_left_pending_with_its_flag_kept(
    git_repo: Path, make_pdf
):
    # C133: a `rebuild` flag chooses to rebuild the file the plan saw, not whatever lands on its
    # path next. z.pdf (10 pages, one lecture) is replaced by a 20-page file while b.pdf is
    # digested: the plan's ranges and page count are the old file's, so the job leaves it alone,
    # with the flag kept, and the next plan offers all 20 pages.
    lib = build_multi_lecture_library(git_repo, [(1, 10)], source="z.pdf")
    make_pdf(lib.course / "b.pdf", pages=2)
    lib.commit("a new source")
    set_flag(git_repo, lib.source_rel, "rebuild")
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    stored = lib.manifest().get_source(lib.source_rel)
    provider = _GrowOnFirstCall(BODY, lib.source, pages=20)

    result, _, events = _job_events(git_repo, lib.settings, provider)

    assert provider.grown
    assert (result.processed, result.failed, result.skipped) == (1, 0, 1)
    assert not [e for e in events if e["type"] in ("source_failed", "error", "warning")]
    assert _sources_announced(events) == ["Biology/b.pdf", "Biology/b.pdf"]  # z.pdf: no event at all
    assert (lib.course / lib.digest_files[0]).read_bytes() == old_digest
    assert lib.manifest().get_source(lib.source_rel) == stored
    assert "Biology/z.pdf" not in _committed_paths(git_repo)
    assert read_flags(git_repo, lib.source_rel).rebuild
    plan = build_plan(git_repo, lib.settings)
    by_path = {p.path: p for p in plan.pending}
    assert lib.source_rel not in plan.current
    assert (by_path[lib.source_rel].page_count, by_path[lib.source_rel].rebuild) == (20, True)
    assert by_path[lib.source_rel].suggested_ranges == [PageRange(1, 20)]


def test_a_job_that_holds_nothing_back_still_leaves_a_source_replaced_after_the_plan(
    git_repo: Path, make_pdf
):
    # C133: the changed-since-planned check is about the plan being stale, not about the hold-back,
    # so an SSH job (`hold_back_different=False`, Q188) leaves such a source too.
    lib = _an_edit_and_a_new_source(git_repo, make_pdf)
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    provider = _OverwriteOnFirstCall(BODY, lib.source, pages=10)

    result, _, events = _job_events(git_repo, lib.settings, provider, hold_back_different=False)

    assert provider.overwritten
    assert (result.processed, result.failed, result.skipped) == (1, 0, 1)
    assert not [e for e in events if e["type"] in ("source_failed", "error", "warning")]
    assert _sources_announced(events) == ["Biology/b.pdf", "Biology/b.pdf"]  # z.pdf: no event at all
    assert (lib.course / lib.digest_files[0]).read_bytes() == old_digest
    assert "Biology/z.pdf" not in _committed_paths(git_repo)
    [p] = build_plan(git_repo, lib.settings).pending
    assert (p.path, p.content_status) == (lib.source_rel, "different")


class _OverwriteOnSourceStarted(EventEmitter):
    """The user copies an unrelated file over `target` the moment the job announces a source."""

    def __init__(self, out, target: Path, pages: int):
        super().__init__(out)
        self.target, self.pages, self.overwritten = target, pages, False

    def source_started(self, **fields):
        if not self.overwritten:
            self.overwritten = True
            _pdf_of(self.target, [f"Unrelated page {n}" for n in range(self.pages)])
        super().source_started(**fields)


def _a_patch_of_page_two(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 10)], source="z.pdf")
    lib.edit(2)
    lib.commit("an edit")
    [p] = build_plan(git_repo, lib.settings).pending
    assert p.content_status == "contains_old"
    return lib


def _left_as_it_was(git_repo: Path, lib, old_digest: bytes, head: str, stored) -> None:
    assert (lib.course / lib.digest_files[0]).read_bytes() == old_digest
    assert lib.manifest().get_source(lib.source_rel) == stored
    assert _git(git_repo, "rev-parse", "HEAD").strip() == head
    [p] = build_plan(git_repo, lib.settings).pending
    assert (p.path, p.content_status, p.rebuild) == (lib.source_rel, "different", False)


def test_a_source_overwritten_as_the_job_starts_on_it_is_left_pending_and_untouched(git_repo: Path):
    # C135: the file is hashed once more as its digest starts, and that hash has to be the
    # planned one: an overwrite between the turn's check and that hash is not digested either.
    lib = _a_patch_of_page_two(git_repo)
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    stored = lib.manifest().get_source(lib.source_rel)
    head = _git(git_repo, "rev-parse", "HEAD").strip()
    out = io.StringIO()
    emitter = _OverwriteOnSourceStarted(out, lib.source, pages=10)

    result = run_update(git_repo, "m", PromptMarkedFake(BODY), emitter, lib.settings)

    assert emitter.overwritten
    assert (result.processed, result.failed, result.skipped) == (0, 0, 1)
    assert not [e for e in parse_lines(out.getvalue()) if e["type"] in ("source_failed", "error")]
    _left_as_it_was(git_repo, lib, old_digest, head, stored)


def test_a_source_overwritten_while_its_pages_are_prepared_is_left_pending_and_untouched(
    git_repo: Path, monkeypatch
):
    # C135: the file is overwritten after the turn's check passed, while its pages are rendered:
    # the pages digested would be another file's, so none are written or committed.
    lib = _a_patch_of_page_two(git_repo)
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    stored = lib.manifest().get_source(lib.source_rel)
    head = _git(git_repo, "rev-parse", "HEAD").strip()
    real = pipeline.prepare_source

    def overwrite_then_prepare(abs_source, *args, **kwargs):
        _pdf_of(Path(abs_source), [f"Unrelated page {n}" for n in range(10)])
        return real(abs_source, *args, **kwargs)

    monkeypatch.setattr(pipeline, "prepare_source", overwrite_then_prepare)
    provider = PromptMarkedFake(BODY)

    result, _, events = _job_events(git_repo, lib.settings, provider)

    assert (result.processed, result.failed, result.skipped) == (0, 0, 1)
    assert provider.calls == []  # not a page was sent to the model
    assert not [e for e in events if e["type"] in ("source_failed", "error")]
    _left_as_it_was(git_repo, lib, old_digest, head, stored)


def test_a_source_overwritten_during_its_own_digest_is_undone_and_left_pending(git_repo: Path):
    # C135: replaced while the model works, so the lecture was built from the old pages but the
    # file on disk is another one: the manifest must not store the planned hash with the new
    # file's fingerprints (the next plan would read it as current, or `same`). The source is
    # undone, as a failed one is, and stays pending.
    lib = _a_patch_of_page_two(git_repo)
    old_digest = (lib.course / lib.digest_files[0]).read_bytes()
    stored = lib.manifest().get_source(lib.source_rel)
    head = _git(git_repo, "rev-parse", "HEAD").strip()
    provider = _OverwriteOnFirstCall(BODY, lib.source, pages=10)

    result, _, events = _job_events(git_repo, lib.settings, provider)

    assert provider.overwritten
    assert (result.processed, result.failed, result.skipped) == (0, 0, 1)
    assert not [e for e in events if e["type"] in ("source_failed", "error")]
    _left_as_it_was(git_repo, lib, old_digest, head, stored)
    assert (lib.source_rel not in build_plan(git_repo, lib.settings).current)


@pytest.mark.parametrize("delete_after_digest", [False, True])
def test_a_digested_source_overwritten_before_the_class_is_committed_is_neither_committed_nor_deleted(
    git_repo: Path, make_pdf, delete_after_digest
):
    # C135: the window after a source's last check is the rest of its class: z.pdf is digested
    # first, and its file is replaced while b.pdf (sorted after it) is. The commit and the
    # "delete after digest" step name the file the job digested, so a file with another hash is
    # left exactly as the user left it, with no deletion and no commit of its bytes.
    lib = build_multi_lecture_library(git_repo, [(1, 10)], source="a.pdf")
    lib.edit(2)
    make_pdf(lib.course / "z.pdf", pages=2)
    lib.commit("an edit and a new source")
    settings = dataclasses.replace(lib.settings, delete_sources_after_digest=delete_after_digest)
    provider = _OverwriteOnSecondCall(BODY, lib.source, pages=10)

    result, _, _ = _job_events(git_repo, settings, provider)

    assert provider.overwritten
    assert result.processed == 2
    assert lib.source.is_file()  # never deleted: it is not the file that was digested
    assert "Biology/a.pdf" not in _committed_paths(git_repo)
    assert _git(git_repo, "status", "--porcelain", "--", "Biology/a.pdf").startswith(" M")


# --- C142 / C143 / C144: a source replaced later in the job, or while it is prepared ---


def test_settled_cut_source_overwritten_while_a_later_source_digests_stays_uncommitted(
    git_repo: Path, make_pdf
):
    # a.pdf, cut to its first lecture, settles with no model call; z.pdf (after it) needs the
    # model, and while it is digested the user copies another file over a.pdf (C142).
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)], source="a.pdf")
    lib.cut(5)
    make_pdf(lib.course / "z.pdf", pages=2)
    provider = _OverwriteOnFirstCall(BODY, lib.source, pages=5)

    result, _, _ = _job_events(git_repo, lib.settings, provider)

    assert provider.overwritten
    assert result.processed == 2
    assert "Biology/a.pdf" not in _committed_paths(git_repo)
    assert _git(git_repo, "status", "--porcelain", "--", "Biology/a.pdf").startswith(" M")


class _OverwriteWhenClassStarts(EventEmitter):
    """The user copies another file over `target` once the job starts class `when`."""

    def __init__(self, out, target: Path, when: str):
        super().__init__(out)
        self.target, self.when, self.overwritten = target, when, False

    def course_started(self, **fields):
        super().course_started(**fields)
        if fields.get("course_dir") == self.when and not self.overwritten:
            self.overwritten = True
            _pdf_of(self.target, [f"Unrelated page {n}" for n in range(3)])


@pytest.mark.parametrize("delete_after_digest", [False, True])
@pytest.mark.parametrize("commit", [True, False])
def test_source_overwritten_while_a_later_class_runs_stays_uncommitted(
    git_repo: Path, make_pdf, delete_after_digest, commit
):
    # Bio/a.pdf is digested (and, with the setting, deleted) when its class ends; the user puts
    # another file there while Chem runs. The commit, and the paths an SSH run hands to Rust,
    # leave it out (C143).
    settings = dataclasses.replace(
        _fast_settings(), delete_sources_after_digest=delete_after_digest
    )
    (git_repo / "Bio").mkdir()
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Bio" / "a.pdf", pages=2)
    make_pdf(git_repo / "Chem" / "b.pdf", pages=2)
    _git(git_repo, "add", "-A")
    _git(git_repo, "commit", "-q", "-m", "uploads")
    head_before = _git(git_repo, "rev-parse", "HEAD").strip()
    out = io.StringIO()
    emitter = _OverwriteWhenClassStarts(out, git_repo / "Bio" / "a.pdf", "Chem")

    result = run_update(
        git_repo, "m", PromptMarkedFake(BODY), emitter, settings, commit=commit
    )

    assert emitter.overwritten
    assert result.processed == 2
    if commit:
        assert _git(git_repo, "rev-parse", "HEAD").strip() != head_before
        assert "Bio/a.pdf" not in _committed_paths(git_repo)
    else:
        handed = [e for e in parse_lines(out.getvalue()) if e["type"] == "commit_paths"]
        assert len(handed) == 1
        assert "Bio/a.pdf" not in handed[0]["paths"]
        assert any(p.startswith("Chem/") for p in handed[0]["paths"])
    assert _git(git_repo, "status", "--porcelain", "--", "Bio/a.pdf").startswith(" M")


def test_a_change_during_prepare_leaves_nothing_cached_under_the_planned_hash(
    git_repo: Path, make_pdf, monkeypatch
):
    # The same PDF is new in two classes, sharing one cache dir. Bio's copy is replaced while it
    # is prepared: the pages rendered then are the other file's and must not stay cached under
    # the planned hash, or Chem's copy would be digested from them (C144).
    from arbor_worker import prepare as prepare_mod
    from arbor_worker.prepare.pdf import render_pdf_to_images

    (git_repo / "Bio").mkdir()
    (git_repo / "Chem").mkdir()
    make_pdf(git_repo / "Bio" / "x.pdf", pages=4)
    (git_repo / "Chem" / "x.pdf").write_bytes((git_repo / "Bio" / "x.pdf").read_bytes())
    planned = hash_file(git_repo / "Chem" / "x.pdf")
    settings = _fast_settings()
    real_locked = prepare_mod._prepare_source_locked
    state = {"done": False}

    def overwrite_then_prepare(source, *args, **kwargs):
        if not state["done"] and Path(source).parts[-2] == "Bio":
            state["done"] = True
            _pdf_of(Path(source), [f"UNRELATED {n}" for n in range(4)])
        return real_locked(source, *args, **kwargs)

    monkeypatch.setattr(prepare_mod, "_prepare_source_locked", overwrite_then_prepare)

    result, _, events = _job_events(git_repo, settings, PromptMarkedFake(BODY))

    assert state["done"]
    assert result.processed == 1 and result.skipped == 1 and result.failed == 0
    cached = sorted((git_repo / settings.cache_dir_name / planned).glob("page-*.png"))
    real_dir = git_repo.parent / "real"
    real_dir.mkdir()
    real_pages = render_pdf_to_images(
        git_repo / "Chem" / "x.pdf", real_dir, dpi=settings.pdf_render_dpi
    )
    assert cached and len(cached) == len(real_pages)
    assert all(a.read_bytes() == b.read_bytes() for a, b in zip(cached, real_pages))
    # Bio's copy is left pending, as the user's new file.
    assert "Bio/x.pdf" in [p.path for p in build_plan(git_repo, settings).pending]


# ---- the markers a grown lecture carried are committed with the digest that made them (D4) ----


def _a_class_with_study_items_committed(git_repo: Path, make_pdf) -> Path:
    course = _a_digested_and_committed_class(git_repo, make_pdf)
    (course / "study").mkdir()
    (course / "study" / "origins.json").write_text('{"version": 1, "items": {}}\n')
    _git(git_repo, "add", "-A")
    _git(git_repo, "commit", "-q", "-m", "study items")
    return course


def _the_digest_a_killed_job_rewrote(course: Path) -> None:
    """A lecture grown in place, saved (the manifest names the digest's new hash) and not committed."""
    from arbor_worker.hashing import hash_file

    manifest = CourseManifest.load(course)
    [digest_rel] = manifest.lectures()
    digest = course / digest_rel
    digest.write_text(digest.read_text() + "\nThe pages the file grew by.\n")
    entry = manifest.get_lecture(digest_rel)
    entry["digest_sha"] = hash_file(digest)
    manifest.set_lecture(digest_rel, entry)
    manifest.save()


def test_a_modified_study_origins_file_is_owed_with_the_digest_a_killed_job_left(
    git_repo: Path, make_pdf
):
    """A grown lecture's job writes `study/origins.json` (the carried markers) once the source is
    saved, and commits at its end: a job killed between leaves it modified beside the saved
    digest, and the next job's commit takes both."""
    course = _a_class_with_study_items_committed(git_repo, make_pdf)
    (course / "study" / "origins.json").write_text('{"version": 1, "items": {"fc_1": "full"}}\n')
    _the_digest_a_killed_job_rewrote(course)

    owed = _owed(git_repo, with_sources=True)

    assert "Biology/study/origins.json" in owed
    assert any(path.startswith("Biology/digests/") for path in owed)


def test_a_modified_study_origins_file_is_not_owed_with_work_that_is_no_digest(
    git_repo: Path, make_pdf
):
    course = _a_class_with_study_items_committed(git_repo, make_pdf)
    (course / "study" / "origins.json").write_text('{"version": 1, "items": {"fc_1": "full"}}\n')
    (course / "a.pdf").unlink()
    _the_job_saved_its_manifest_and_its_commit_failed(course)

    assert _owed(git_repo, with_sources=False) == ["Biology/a.pdf"]


def test_a_modified_study_origins_file_alone_is_no_commit_owed(git_repo: Path, make_pdf):
    """The study runs write it and commit it themselves: with no digest of a job's owed, a change
    to it is not this job's to take."""
    course = _a_class_with_study_items_committed(git_repo, make_pdf)
    (course / "study" / "origins.json").write_text('{"version": 1, "items": {"fc_1": "full"}}\n')

    assert _owed(git_repo, with_sources=False) == []
    assert build_plan(git_repo, _fast_settings()).commit_owed == []
