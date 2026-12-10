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
