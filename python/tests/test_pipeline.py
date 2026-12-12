import dataclasses
import io
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from arbor_worker.alignment import PageRange
from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.digest_update import DigestAction
from arbor_worker.events import EventEmitter, parse_lines
from arbor_worker.pipeline import run_update
from arbor_worker.planning import build_plan
from arbor_worker.provider.base import ProviderError
from arbor_worker.provider.fake import FakeProvider
from arbor_worker.settings import default_settings
from arbor_worker.source_flags import set_flag, update_flags
from prompt_marked_fake import PromptMarkedFake
from ui_overhaul_fixtures import build_ui_overhaul_update_root, update_fake_digest_markdown

GOOD_MD = (
    "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
    "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
)


def _emitter():
    buf = io.StringIO()
    return EventEmitter(buf), buf


def _chunk_settings(threshold=2, size=2, concurrency=1):
    return dataclasses.replace(
        default_settings(),
        pdf_chunk_threshold_pages=threshold,
        pdf_chunk_size_pages=size,
        pdf_chunk_concurrency=concurrency,
        pdf_render_dpi=72,
    )


def _settings():
    return dataclasses.replace(default_settings(), pdf_render_dpi=72)


def run_update_unheld(*args, **kwargs):
    """`run_update` for a file the worker would hold back: one changed wholesale, or cut to a stub.

    The tests that call this drive the digest pipeline (patch, extend, regenerate, undo, kill
    repair) with a file whose content check reads `different`, which a job leaves for the user's
    choice (D8, Q185). That rule is tested in `test_planning.py` and `test_cli.py`; here the
    job digests the file as one for an SSH worker does (D23, Q188).
    """
    return run_update(*args, hold_back_different=False, **kwargs)


def _manifest(course_dir: Path) -> dict:
    return json.loads((course_dir / "arbor-course.json").read_text())


def test_nothing_to_process(git_repo: Path):
    em, buf = _emitter()
    res = run_update(git_repo, "m", FakeProvider(GOOD_MD), em, _settings())
    assert res.processed == 0
    assert "nothing_to_process" in [e["type"] for e in parse_lines(buf.getvalue())]


def test_processes_source_into_dated_digest_and_course_index(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=1)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "gpt-5.6-sol", prov, em, _settings())

    assert res.processed == 1 and res.failed == 0
    digests = sorted((course / "digests").glob("*.md"))
    assert len(digests) == 1
    digest_text = digests[0].read_text()
    assert "<!-- arbor-pages:1-1 -->" in digest_text
    course_md = (course / "course.md").read_text()
    assert course_md.startswith("# Biology")
    assert f"[{digests[0].name}](digests/{digests[0].name})" in course_md
    assert not any("assembling the single study notebook" in c.prompt for c in prov.calls)
    record = _manifest(course)["records"][0]
    assert record["source_path"] == "Biology/mega.pdf"
    assert record["model_id"] == "gpt-5.6-sol"
    assert record["processing_path"] == "pdf_images"
    assert record["start_page"] == 1
    assert record["end_page"] == 1
    assert record["page_markers_version"] == 1
    manifest = _manifest(course)
    assert manifest["version"] == 2
    source_state = manifest["sources"]["Biology/mega.pdf"]
    assert source_state["page_count"] == 1
    assert len(source_state["page_fingerprints"]) == 1
    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert "course_started" in types and "source_done" in types
    assert "course_synthesis_done" in types and "committed" in types


def test_second_run_is_idempotent(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=1)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    em, buf = _emitter()
    res = run_update(git_repo, "m", FakeProvider(GOOD_MD), em, _settings())
    assert res.processed == 0
    assert "nothing_to_process" in [e["type"] for e in parse_lines(buf.getvalue())]
    assert len(list((course / "digests").glob("*.md"))) == 1


def test_confirmed_range_limits_pages_and_stores_window_end(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo,
        "m",
        prov,
        EventEmitter(io.StringIO()),
        _settings(),
        selections={"Biology/mega.pdf": [PageRange(3, 4)]},
    )

    assert res.processed == 1
    digest_call = next(c for c in prov.calls if c.image_paths)
    assert len(digest_call.image_paths) == 2
    assert "arbor-pages:3-4" in digest_call.prompt
    record = _manifest(course)["records"][0]
    assert record["start_page"] == 3
    assert record["end_page"] == 4
    assert "<!-- arbor-pages:3-4 -->" in (course / record["digest_file"]).read_text()


def test_partial_ingest_leaves_uncovered_pages_pending(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        EventEmitter(io.StringIO()),
        _settings(),
        selections={"Biology/mega.pdf": [PageRange(3, 4)]},
    )

    fps = _manifest(course)["sources"]["Biology/mega.pdf"]["page_fingerprints"]
    assert fps[0] == "" and fps[1] == ""
    assert fps[2] and fps[3]

    plan = build_plan(git_repo, _settings())
    assert len(plan.pending) == 1
    assert plan.pending[0].suggested_ranges == [PageRange(1, 2)]
    assert plan.pending[0].alignment_status == "changed"


def test_grown_source_only_digests_the_tail(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    stem = Path(digest_file).stem
    first_part = course / "digests" / "parts" / stem / "p1-2.md"
    first_text = first_part.read_text()

    make_pdf(course / "mega.pdf", pages=5)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(
        git_repo,
        "m",
        prov,
        em,
        _settings(),
        selections={"Biology/mega.pdf": [PageRange(3, 5)]},
    )

    assert res.processed == 1
    # Only the new pages go to the provider; the lecture is one digest over all five (P6).
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [3]
    assert _generate_actions(buf) == ["extend"]
    # Q36: the synthesis event names the parts it joins (the old part and the tail).
    [started] = [e for e in parse_lines(buf.getvalue()) if e["type"] == "synthesis_started"]
    assert started["part_count"] == 2
    assert [p.name for p in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _blocks(course / digest_file) == [(1, 5)]
    records = _manifest(course)["records"]
    assert [(r["start_page"], r["end_page"]) for r in records] == [(1, 2), (3, 5)]
    # The synthesis is given the stored parts: the first part as it was, then the tail.
    [synthesis] = _synthesis_prompts(prov)
    assert first_text in synthesis.prompt
    assert synthesis.prompt.index(first_text) < synthesis.prompt.index("arbor-pages:3-5")
    assert _part_files(course, digest_file) == ["p1-2.md", "p3-5.md"]
    assert first_part.read_text() == first_text
    changed = _git_out(git_repo, "show", "--name-only", "--format=", "HEAD").split()
    assert f"Biology/digests/parts/{stem}/p1-2.md" not in changed  # byte for byte what it was
    assert f"Biology/digests/parts/{stem}/p3-5.md" in changed

    # A second growth is given the first part unchanged, and the tail as it was stored.
    tail_text = (course / "digests" / "parts" / stem / "p3-5.md").read_text()
    make_pdf(course / "mega.pdf", pages=7)
    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(6, 7)]},
    )

    assert res.processed == 1
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [2]
    [synthesis] = _synthesis_prompts(prov)
    assert first_text in synthesis.prompt and tail_text in synthesis.prompt
    assert first_part.read_text() == first_text
    assert _blocks(course / digest_file) == [(1, 7)]
    assert _part_files(course, digest_file) == ["p1-2.md", "p3-5.md", "p6-7.md"]
    assert len(list((course / "digests").glob("*.md"))) == 1


def test_a_shorter_reupload_with_no_selection_digests_the_pages_it_still_has(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "mega.pdf", pages=4)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections={"Biology/mega.pdf": []},
    )

    # The one part ran past the new end: it is digested again for the four pages left.
    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [4]
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 4)]
    assert _blocks(course / digest_file) == [(1, 4)]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == [(1, 4)]
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert build_plan(git_repo, _settings()).pending == []


def test_a_shorter_reupload_that_only_loses_a_part_is_a_drop_and_no_longer_pending(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 4), PageRange(5, 5)]},
    )
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 4), (5, 5)]
    make_pdf(course / "mega.pdf", pages=4)
    assert [p.path for p in build_plan(git_repo, _settings()).pending] == ["Biology/mega.pdf"]
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings(), selections={"Biology/mega.pdf": []})

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["drop"]
    assert not any(c.image_paths for c in prov.calls)
    events = parse_lines(buf.getvalue())
    assert [e["count"] for e in events if e["type"] == "parts_dropped"] == [1]
    _, entry = _lecture_of(course)
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 4)]
    assert _part_files(course, digest_file) == ["p1-4.md"]
    assert _blocks(course / digest_file) == [(1, 4)]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == [(1, 4)]
    assert build_plan(git_repo, _settings()).pending == []
    assert _status(git_repo) == []


def test_new_source_empty_ranges_mean_full_ingest(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=3)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo,
        "m",
        prov,
        EventEmitter(io.StringIO()),
        _settings(),
        selections={"Biology/mega.pdf": []},
    )

    assert res.processed == 1
    digest_call = next(c for c in prov.calls if c.image_paths)
    assert len(digest_call.image_paths) == 3
    record = _manifest(course)["records"][0]
    assert record["start_page"] == 1
    assert record["end_page"] == 3


def test_two_digests_call_provider_for_course_rollup(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings())

    assert res.processed == 2
    assert any("assembling the single study notebook" in c.prompt for c in prov.calls)
    assert (course / "course.md").read_text().startswith("# Lecture")


def test_generate_failure_writes_no_digest_and_no_commit(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=1)
    em, buf = _emitter()

    res = run_update(git_repo, "m", FakeProvider("too short"), em, _settings())

    assert res.processed == 0 and res.failed == 1
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))
    assert not (course / "course.md").exists()
    assert not (course / "arbor-course.json").exists()
    events = parse_lines(buf.getvalue())
    assert any(e["type"] == "source_failed" for e in events)
    assert not any(e["type"] == "committed" for e in events)


def test_one_failure_keeps_other_digest(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "good.pdf", pages=1)
    make_pdf(course / "bad.pdf", pages=1)

    class FailSecond(PromptMarkedFake):
        def run(self, request):
            if "bad.pdf" in request.prompt:
                self.calls.append(request)
                raise RuntimeError("provider exploded")
            return super().run(request)

    res = run_update(git_repo, "m", FailSecond(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.failed == 1
    assert len(list((course / "digests").glob("*.md"))) == 1
    sources = [r["source_path"] for r in _manifest(course)["records"]]
    assert sources == ["Biology/good.pdf"]


def test_large_window_uses_chunked_generate_with_absolute_pages(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    em, buf = _emitter()
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo,
        "m",
        prov,
        em,
        _chunk_settings(),
        selections={"Biology/mega.pdf": [PageRange(2, 5)]},
    )

    assert res.processed == 1
    events = parse_lines(buf.getvalue())
    chunk_starts = [e for e in events if e["type"] == "chunk_started"]
    assert chunk_starts
    assert chunk_starts[0]["page_start"] == 2
    assert _manifest(course)["records"][0]["generate_mode"] == "chunked"
    assert _manifest(course)["records"][0]["end_page"] == 5


def test_cancel_stops_before_next_source(git_repo: Path, make_pdf, tmp_path: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    cancel.write_text("stop")
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), cancel_file=cancel
    )

    assert res.processed == 0
    assert any(e["type"] == "cancelled" for e in parse_lines(buf.getvalue()))


def test_delete_sources_keeps_fingerprints(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    pdf = make_pdf(course / "mega.pdf", pages=1)
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings
    )

    assert res.processed == 1 and res.failed == 0
    assert not pdf.exists()
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert (course / "course.md").is_file()
    manifest = _manifest(course)
    assert manifest["version"] == 2
    assert manifest["sources"]["Biology/mega.pdf"]["page_fingerprints"]


def test_course_synthesis_failure_saves_records_and_toc(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)

    class SynthesisFailProvider(PromptMarkedFake):
        def run(self, request):
            if "assembling the single study notebook" in request.prompt:
                self.calls.append(request)
                raise RuntimeError("synthesis exploded")
            return super().run(request)

    em, buf = _emitter()
    res = run_update(git_repo, "m", SynthesisFailProvider(GOOD_MD), em, _settings())

    assert res.processed == 2
    digest_names = sorted(p.name for p in (course / "digests").glob("*.md"))
    assert len(digest_names) == 2
    assert (course / "arbor-course.json").is_file()
    course_md = (course / "course.md").read_text()
    assert course_md.startswith("# Biology")
    assert "## Digests" in course_md
    for name in digest_names:
        assert f"[{name}](digests/{name})" in course_md
    events = parse_lines(buf.getvalue())
    assert any(e["type"] == "course_synthesis_failed" for e in events)
    assert not any(e["type"] == "course_synthesis_done" for e in events)
    assert any(e["type"] == "committed" for e in events)

    plan = build_plan(git_repo, _settings())
    assert plan.pending == []


def test_overlapping_update_patches_one_digest_with_owning_span_images(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings()
    )
    digests = list((course / "digests").glob("*.md"))
    assert len(digests) == 1
    assert "<!-- arbor-pages:1-4 -->" in digests[0].read_text()

    make_pdf(course / "mega.pdf", pages=4, text="Changed")
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update_unheld(
        git_repo,
        "m",
        prov,
        em,
        _settings(),
        selections={"Biology/mega.pdf": [PageRange(2, 3)]},
    )

    assert res.processed == 1
    assert len(list((course / "digests").glob("*.md"))) == 1
    digest_text = next((course / "digests").glob("*.md")).read_text()
    assert "<!-- arbor-pages:1-4 -->" in digest_text
    events = parse_lines(buf.getvalue())
    generate_starts = [
        e for e in events
        if e["type"] == "stage" and e.get("stage") == "generate" and e.get("status") == "start"
    ]
    assert any(e.get("action") == "patch" for e in generate_starts)
    assert not any(e.get("action") in ("create", "regenerate") for e in generate_starts)
    digest_call = next(c for c in prov.calls if c.image_paths)
    assert "arbor-pages:1-4" in digest_call.prompt
    assert len(digest_call.image_paths) == 4


def test_planned_event_before_sources_with_index_and_total(
    tmp_path: Path, make_pdf, monkeypatch
):
    fixture = build_ui_overhaul_update_root(tmp_path, make_pdf)
    monkeypatch.setenv("ARBOR_FAKE_MD", update_fake_digest_markdown(1, 1))

    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "arbor_worker",
            "update",
            "--root",
            str(fixture.root),
            "--model",
            "m",
            "--provider",
            "fake",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    events = parse_lines(proc.stdout)

    planned = next(e for e in events if e["type"] == "planned")
    assert planned["total"] == 2
    planned_idx = events.index(planned)
    first_source_idx = next(i for i, e in enumerate(events) if e["type"] == "source_started")
    assert planned_idx < first_source_idx

    started = [e for e in events if e["type"] == "source_started"]
    assert len(started) == 2
    assert [e["index"] for e in started] == [1, 2]
    assert started[0]["total"] == 2
    assert started[1]["total"] == 2


# ---- Cancel: stops the running call, commits finished sources, rolls back the rest ----
# (plan I11, I14; Q21-Q24, Q29, Q30, Q35, Q37)

import threading
import time

SYNTHESIS_MARK = "assembling the single study notebook"
SEEDED_COURSE_MD = "# Biology\n\n## Overview\nSeeded course notebook, hand written, long enough.\n"
OTHER_MD = GOOD_MD.replace("definitely long enough", "freshly regenerated and long enough")


def _git_out(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=True
    ).stdout


def _status(root: Path) -> list[str]:
    return _git_out(root, "status", "--porcelain", "-uall").splitlines()


def _event_types(buf: io.StringIO) -> list[str]:
    return [e["type"] for e in parse_lines(buf.getvalue())]


def _seed_digested_class(git_repo: Path, make_pdf) -> Path:
    """Biology with one digested source (old.pdf) and a committed, hand-edited course.md."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "old.pdf", pages=1)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    (course / "course.md").write_text(SEEDED_COURSE_MD)
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "seed course")
    return course


class CancelAfterFirstDigest(PromptMarkedFake):
    """Writes the cancel flag once the first source digest has been produced."""

    def __init__(self, markdown: str, cancel_file: Path):
        super().__init__(markdown)
        self._cancel_file = cancel_file
        self._tripped = False

    def run(self, request):
        result = super().run(request)
        if SYNTHESIS_MARK not in request.prompt and not self._tripped:
            self._tripped = True
            self._cancel_file.write_text("stop")
        return result


def _cancel_when_blocked(provider: PromptMarkedFake, cancel_file: Path, after: float = 0.2):
    def watch():
        if provider.blocked.wait(15):
            time.sleep(after)
            cancel_file.write_text("stop")

    thread = threading.Thread(target=watch, daemon=True)
    thread.start()
    return thread


def test_cancel_after_first_source_commits_it_and_leaves_course_md(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = _seed_digested_class(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(GOOD_MD, cancel)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings(), cancel_file=cancel)

    assert res.processed == 1 and res.failed == 0
    assert not any(SYNTHESIS_MARK in c.prompt for c in prov.calls)
    assert (course / "course.md").read_text() == SEEDED_COURSE_MD
    assert len(list((course / "digests").glob("*.md"))) == 2
    assert len(_manifest(course)["records"]) == 2
    types = _event_types(buf)
    assert types.index("cancelled") < types.index("committed") < types.index("run_done")
    assert "course_synthesis_started" not in types
    assert _git_out(git_repo, "log", "-1", "--format=%s").strip() == "digest: Biology"
    committed = _git_out(git_repo, "show", "--name-only", "--format=", "HEAD").split()
    digest_files = [p for p in committed if "/digests/" in p and "/digests/parts/" not in p]
    part_files = [p for p in committed if "/digests/parts/" in p]
    assert len(digest_files) == 1
    assert len(part_files) == 1  # its part note is committed with it
    assert "Biology/course.md" not in committed
    assert "Biology/arbor-course.json" in committed
    status = _status(git_repo)
    assert status == ["?? Biology/b.pdf"]


def test_cancel_with_no_course_md_writes_the_digest_list(git_repo: Path, make_pdf, tmp_path: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(GOOD_MD, cancel)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(), cancel_file=cancel)

    assert res.processed == 1
    digest = next((course / "digests").glob("*.md"))
    course_md = (course / "course.md").read_text()
    assert course_md.startswith("# Biology")
    assert f"[{digest.name}](digests/{digest.name})" in course_md
    assert not any(SYNTHESIS_MARK in c.prompt for c in prov.calls)
    assert "Biology/course.md" in _git_out(git_repo, "show", "--name-only", "--format=", "HEAD")


def test_cancel_during_first_source_commits_nothing(git_repo: Path, make_pdf, tmp_path: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: True)
    _cancel_when_blocked(prov, cancel)
    em, buf = _emitter()
    head = _git_out(git_repo, "rev-parse", "HEAD")

    res = run_update(git_repo, "m", prov, em, _settings(), cancel_file=cancel)

    types = _event_types(buf)
    assert res.processed == 0 and "cancelled" in types
    assert "source_failed" not in types and "committed" not in types
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))
    assert not (course / "arbor-course.json").exists()
    assert not (course / "course.md").exists()


def test_blocked_provider_is_cancelled_within_the_limit_and_finished_source_stays(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: "b.pdf" in r.prompt)
    _cancel_when_blocked(prov, cancel, after=0.3)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings(), cancel_file=cancel)

    # blocked.wait() returns as the provider blocks; the cancel lands 0.3 s later.
    types = _event_types(buf)
    assert res.processed == 1 and "cancelled" in types and "source_failed" not in types
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert [r["source_path"] for r in _manifest(course)["records"]] == ["Biology/a.pdf"]
    assert _git_out(git_repo, "log", "-1", "--format=%s").strip() == "digest: Biology"
    assert _status(git_repo) == ["?? Biology/b.pdf"]


def test_blocked_call_ends_within_2_5_seconds_of_the_cancel(git_repo: Path, make_pdf, tmp_path: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: True)
    flipped: list[float] = []

    def watch():
        prov.blocked.wait(15)
        flipped.append(time.monotonic())
        cancel.write_text("stop")

    threading.Thread(target=watch, daemon=True).start()

    run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(), cancel_file=cancel)

    assert time.monotonic() - flipped[0] < 2.5


def test_cancel_during_course_synthesis_keeps_course_md(git_repo: Path, make_pdf, tmp_path: Path):
    course = _seed_digested_class(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: SYNTHESIS_MARK in r.prompt)
    _cancel_when_blocked(prov, cancel)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings(), cancel_file=cancel)

    types = _event_types(buf)
    assert res.processed == 2
    assert "cancelled" in types and "course_synthesis_failed" not in types
    assert "course_synthesis_done" not in types
    assert (course / "course.md").read_text() == SEEDED_COURSE_MD
    assert len(_manifest(course)["records"]) == 3
    assert types.index("cancelled") < types.index("committed")
    status = _status(git_repo)
    assert status == []


def test_cancel_during_a_chunked_digest_is_cancelled_not_failed(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: True)
    _cancel_when_blocked(prov, cancel)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _chunk_settings(), cancel_file=cancel)

    types = _event_types(buf)
    assert res.processed == 0 and res.failed == 0
    assert "cancelled" in types
    assert "source_failed" not in types and "chunk_failed" not in types
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))


def test_cancel_between_chunk_calls_is_cancelled_not_failed(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(GOOD_MD, cancel)  # non-blocking; cancels after chunk 1
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _chunk_settings(), cancel_file=cancel)

    types = _event_types(buf)
    assert res.failed == 0 and "cancelled" in types
    assert "source_failed" not in types
    assert types.count("chunk_done") == 1
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))


def test_multi_range_source_cancelled_after_first_range_leaves_no_file(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(GOOD_MD, cancel)
    em, buf = _emitter()

    res = run_update(
        git_repo,
        "m",
        prov,
        em,
        _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 2), PageRange(4, 5)]},
        cancel_file=cancel,
    )

    assert res.processed == 0
    assert "cancelled" in _event_types(buf)
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))
    assert not (course / "arbor-course.json").exists()
    assert not (course / "course.md").exists()
    assert _status(git_repo) == ["?? Biology/a.pdf"]


def test_cancel_after_a_regenerate_restores_the_rewritten_digest(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest = next((course / "digests").glob("*.md"))
    original = digest.read_bytes()
    manifest_before = (course / "arbor-course.json").read_bytes()
    head = _git_out(git_repo, "rev-parse", "HEAD")

    make_pdf(course / "a.pdf", pages=4)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(OTHER_MD, cancel)
    em, buf = _emitter()

    res = run_update(
        git_repo,
        "m",
        prov,
        em,
        _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 4)]},
        cancel_file=cancel,
    )

    starts = [e for e in parse_lines(buf.getvalue()) if e["type"] == "stage" and e.get("stage") == "generate" and e.get("status") == "start"]
    assert [e["action"] for e in starts] == ["regenerate"]
    assert res.processed == 0
    assert "cancelled" in _event_types(buf)
    assert digest.read_bytes() == original
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert (course / "arbor-course.json").read_bytes() == manifest_before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert _status(git_repo) == [" M Biology/a.pdf"]


# ---- An ordinary failure rolls the source back like a cancel does (council C1) ----


class FailOnSecondCallFor(PromptMarkedFake):
    """Digests every call, but raises ProviderError on the second one naming `needle`."""

    def __init__(self, markdown: str, needle: str):
        super().__init__(markdown)
        self._needle = needle
        self._seen = 0

    def run(self, request):
        if self._needle in request.prompt and SYNTHESIS_MARK not in request.prompt:
            self._seen += 1
            if self._seen == 2:
                self.calls.append(request)
                raise ProviderError("provider fell over on the second range")
        return super().run(request)


def test_failed_multi_range_source_leaves_no_digest_no_record_and_is_retried(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    head = _git_out(git_repo, "rev-parse", "HEAD")
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", FailOnSecondCallFor(GOOD_MD, "a.pdf"), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 2), PageRange(4, 5)]},
    )

    assert res.processed == 0 and res.failed == 1
    assert "source_failed" in _event_types(buf)
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))
    assert not (course / "arbor-course.json").exists()
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert _status(git_repo) == ["?? Biology/a.pdf"]

    retry = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert retry.processed == 1 and retry.failed == 0
    assert len(list((course / "digests").glob("*.md"))) == 1


def test_failed_source_next_to_a_good_one_keeps_only_the_good_records(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a_good.pdf", pages=1)
    make_pdf(course / "b_bad.pdf", pages=6)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", FailOnSecondCallFor(GOOD_MD, "b_bad.pdf"), em, _settings(),
        selections={
            "Biology/a_good.pdf": None,
            "Biology/b_bad.pdf": [PageRange(1, 2), PageRange(4, 5)],
        },
    )

    assert res.processed == 1 and res.failed == 1
    assert [r["source_path"] for r in _manifest(course)["records"]] == ["Biology/a_good.pdf"]
    assert "Biology/b_bad.pdf" not in _manifest(course).get("sources", {})
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert _status(git_repo) == ["?? Biology/b_bad.pdf"]

    retry = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert retry.processed == 1 and retry.failed == 0
    assert len(list((course / "digests").glob("*.md"))) == 2
    assert sorted(r["source_path"] for r in _manifest(course)["records"]) == [
        "Biology/a_good.pdf", "Biology/b_bad.pdf",
    ]


# ---- A cancel that skipped course synthesis is redone by the next Update (council C4) ----


def _flag_in_head(root: Path) -> bool:
    committed = json.loads(_git_out(root, "show", "HEAD:Biology/arbor-course.json"))
    return committed.get("synthesis_pending", False)


def _synthesis_calls(prov) -> int:
    return sum(SYNTHESIS_MARK in c.prompt for c in prov.calls)


def _cancel_during_synthesis(git_repo: Path, make_pdf, tmp_path: Path, settings=None) -> Path:
    course = _seed_digested_class(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: SYNTHESIS_MARK in r.prompt)
    _cancel_when_blocked(prov, cancel)
    run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), settings or _settings(),
        cancel_file=cancel,
    )
    cancel.unlink()
    return course


def test_cancel_during_synthesis_then_update_again_rebuilds_the_notebook(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = _cancel_during_synthesis(git_repo, make_pdf, tmp_path)
    assert (course / "course.md").read_text() == SEEDED_COURSE_MD
    assert _flag_in_head(git_repo) is True
    assert _status(git_repo) == []

    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", prov, em, _settings(), cancel_file=tmp_path / "cancel.flag")

    types = _event_types(buf)
    assert _synthesis_calls(prov) == 1
    assert "nothing_to_process" not in types and "course_synthesis_done" in types
    assert res.failed == 0 and res.commit is not None
    assert (course / "course.md").read_text().startswith("# Lecture")
    assert "synthesis_pending" not in _manifest(course)
    assert _status(git_repo) == []
    assert "Biology/course.md" in _git_out(git_repo, "show", "--name-only", "--format=", "HEAD")

    third = PromptMarkedFake(GOOD_MD)
    em3, buf3 = _emitter()
    run_update(git_repo, "m", third, em3, _settings())
    assert "nothing_to_process" in _event_types(buf3) and third.calls == []


def test_cancel_between_sources_flags_the_course_and_the_next_update_synthesizes(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = _seed_digested_class(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=1)
    make_pdf(course / "b.pdf", pages=1)
    cancel = tmp_path / "cancel.flag"
    run_update(
        git_repo, "m", CancelAfterFirstDigest(GOOD_MD, cancel), EventEmitter(io.StringIO()),
        _settings(), cancel_file=cancel,
    )
    cancel.unlink()
    assert _flag_in_head(git_repo) is True
    # The user drops the unprocessed file: nothing is left to digest, only the notebook.
    (course / "b.pdf").unlink()

    prov = PromptMarkedFake(GOOD_MD)
    run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings())

    assert _synthesis_calls(prov) == 1
    assert (course / "course.md").read_text() != SEEDED_COURSE_MD
    assert "synthesis_pending" not in _manifest(course)


def test_pending_synthesis_is_redone_after_sources_were_deleted_on_digest(
    git_repo: Path, make_pdf, tmp_path: Path
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = _cancel_during_synthesis(git_repo, make_pdf, tmp_path, settings)
    (course / "old.pdf").unlink()  # the seed helper keeps its source; a.pdf was deleted on digest
    assert not list(course.glob("*.pdf"))
    assert build_plan(git_repo, settings).pending == []

    prov = PromptMarkedFake(GOOD_MD)
    run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), settings)

    assert _synthesis_calls(prov) == 1
    assert (course / "course.md").read_text().startswith("# Lecture")


def test_failed_redo_keeps_the_old_notebook_and_stays_pending(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = _cancel_during_synthesis(git_repo, make_pdf, tmp_path)
    head = _git_out(git_repo, "rev-parse", "HEAD")

    em, buf = _emitter()
    run_update(git_repo, "m", FakeProvider("too short"), em, _settings())

    assert "course_synthesis_failed" in _event_types(buf)
    assert (course / "course.md").read_text() == SEEDED_COURSE_MD
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert _manifest(course)["synthesis_pending"] is True

    prov = PromptMarkedFake(GOOD_MD)
    run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings())
    assert _synthesis_calls(prov) == 1
    assert "synthesis_pending" not in _manifest(course)


def test_cancelled_redo_changes_nothing_and_stays_pending(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = _cancel_during_synthesis(git_repo, make_pdf, tmp_path)
    head = _git_out(git_repo, "rev-parse", "HEAD")
    cancel = tmp_path / "cancel.flag"
    prov = PromptMarkedFake(GOOD_MD, block_when=lambda r: SYNTHESIS_MARK in r.prompt)
    _cancel_when_blocked(prov, cancel)
    em, buf = _emitter()

    run_update(git_repo, "m", prov, em, _settings(), cancel_file=cancel)

    assert "cancelled" in _event_types(buf) and "committed" not in _event_types(buf)
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert (course / "course.md").read_text() == SEEDED_COURSE_MD
    assert _manifest(course)["synthesis_pending"] is True


def _digest_record(**over) -> DigestRecord:
    base = dict(
        source_path="Bio/mega.pdf",
        source_hash="hash-1",
        page_count=2,
        start_page=1,
        end_page=2,
        digest_file="digests/2026-08-12.md",
        model_id="m",
        processing_path="pdf_images",
        generate_mode="single",
        chunk_count=None,
        digested_at="2026-08-12T00:00:00+00:00",
    )
    base.update(over)
    return DigestRecord(**base)


def test_manifest_restore_returns_it_to_its_snapshot(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_digest_record())
    snap = m.snapshot()

    m.record(_digest_record(digest_file="digests/2026-08-13.md"))
    m.set_source(
        "Bio/mega.pdf",
        SourceFingerprintState(
            source_hash="hash-1",
            page_count=2,
            fingerprint_kind="pdf_image",
            page_fingerprints=["a", "b"],
            updated_at="2026-08-12T00:00:00+00:00",
        ),
    )
    m.restore(snap)

    assert [r["digest_file"] for r in m.records()] == ["digests/2026-08-12.md"]
    assert m.sources() == {}
    assert m.data.get("version") == 1


def test_manifest_snapshot_is_independent_of_later_changes(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    snap = m.snapshot()
    m.record(_digest_record())
    assert snap["records"] == []
    m.restore(snap)
    m.record(_digest_record(digest_file="digests/other.md"))
    assert snap["records"] == []


# --- parallel jobs: a job touches only its own classes (plan P1, Q14, Q15, Q22) ---


def _two_classes_digested(git_repo: Path, make_pdf) -> tuple[Path, Path]:
    bio, chem = git_repo / "Biology", git_repo / "Chemistry"
    bio.mkdir()
    chem.mkdir()
    make_pdf(bio / "a.pdf", pages=1)
    make_pdf(chem / "c.pdf", pages=1)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings()
    )
    return bio, chem


def _owe_notebook(course: Path, text: str = "# Old notebook\n") -> None:
    manifest = CourseManifest.load(course)
    manifest.set_synthesis_pending(True)
    manifest.save()
    (course / "course.md").write_text(text)


def test_courses_scope_leaves_an_unselected_classs_pending_notebook_untouched(
    git_repo: Path, make_pdf
):
    bio, chem = _two_classes_digested(git_repo, make_pdf)
    _owe_notebook(chem, "# Chemistry notebook as it was\n")
    make_pdf(bio / "b.pdf", pages=1)
    chem_manifest_before = (chem / "arbor-course.json").read_text()
    em, buf = _emitter()

    res = run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        em,
        _settings(),
        courses=["Biology"],
        commit=False,
    )

    assert res.processed == 1
    assert (chem / "course.md").read_text() == "# Chemistry notebook as it was\n"
    assert (chem / "arbor-course.json").read_text() == chem_manifest_before
    assert CourseManifest.load(chem).synthesis_pending() is True
    paths = next(e for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths")["paths"]
    assert paths and all(p.startswith("Biology/") or p == ".gitignore" for p in paths)
    assert not any(p.startswith("Chemistry/") for p in paths)


def test_without_courses_a_run_still_rebuilds_every_owed_notebook(git_repo: Path, make_pdf):
    _, chem = _two_classes_digested(git_repo, make_pdf)
    _owe_notebook(chem)

    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings()
    )

    assert CourseManifest.load(chem).synthesis_pending() is False
    assert (chem / "course.md").read_text() != "# Old notebook\n"


def test_courses_with_no_selections_digest_every_pending_source_in_those_classes_only(
    git_repo: Path, make_pdf
):
    bio, chem = git_repo / "Biology", git_repo / "Chemistry"
    bio.mkdir()
    chem.mkdir()
    make_pdf(bio / "a.pdf", pages=1)
    make_pdf(bio / "b.pdf", pages=1)
    make_pdf(chem / "c.pdf", pages=1)

    res = run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        EventEmitter(io.StringIO()),
        _settings(),
        selections={},
        courses=["Biology"],
    )

    assert res.processed == 2
    assert len(list((bio / "digests").glob("*.md"))) == 2
    assert not (chem / "digests").exists()
    assert [p.path for p in build_plan(git_repo, _settings()).pending] == ["Chemistry/c.pdf"]


def test_courses_scope_rebuilds_an_owed_notebook_with_no_files(git_repo: Path, make_pdf):
    bio, chem = _two_classes_digested(git_repo, make_pdf)
    _owe_notebook(bio)
    _owe_notebook(chem, "# Chemistry notebook as it was\n")

    res = run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        EventEmitter(io.StringIO()),
        _settings(),
        selections={},
        courses=["Biology"],
    )

    assert res.processed == 0
    assert CourseManifest.load(bio).synthesis_pending() is False
    assert (chem / "course.md").read_text() == "# Chemistry notebook as it was\n"


def test_already_digested_selection_is_skipped_and_ends_nothing_to_process(
    git_repo: Path, make_pdf
):
    _two_classes_digested(git_repo, make_pdf)
    head = subprocess.check_output(["git", "-C", str(git_repo), "rev-parse", "HEAD"], text=True)
    em, buf = _emitter()
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo,
        "m",
        prov,
        em,
        _settings(),
        selections={"Biology/a.pdf": None},
        courses=["Biology"],
    )

    events = parse_lines(buf.getvalue())
    types = [e["type"] for e in events]
    assert res.processed == 0 and res.failed == 0
    skipped = next(e for e in events if e["type"] == "skipped_already_digested")
    assert skipped["paths"] == ["Biology/a.pdf"]
    assert "nothing_to_process" in types
    assert "error" not in types
    assert prov.calls == []
    assert subprocess.check_output(
        ["git", "-C", str(git_repo), "rev-parse", "HEAD"], text=True
    ) == head


def test_selection_mixing_digested_and_pending_files_digests_only_the_pending_one(
    git_repo: Path, make_pdf
):
    bio, _ = _two_classes_digested(git_repo, make_pdf)
    make_pdf(bio / "b.pdf", pages=1)
    em, buf = _emitter()

    res = run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        em,
        _settings(),
        selections={"Biology/a.pdf": None, "Biology/b.pdf": None},
        courses=["Biology"],
    )

    events = parse_lines(buf.getvalue())
    assert res.processed == 1
    assert next(e for e in events if e["type"] == "skipped_already_digested")["paths"] == [
        "Biology/a.pdf"
    ]
    assert "nothing_to_process" not in [e["type"] for e in events]
    assert [r["source_path"] for r in _manifest(bio)["records"]].count("Biology/b.pdf") == 1


def test_a_selected_file_that_is_neither_pending_nor_digested_still_fails(
    git_repo: Path, make_pdf
):
    _two_classes_digested(git_repo, make_pdf)
    em, buf = _emitter()

    run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        em,
        _settings(),
        selections={"Biology/a.pdf": None, "Biology/ghost.pdf": None},
        courses=["Biology"],
    )

    errors = [e for e in parse_lines(buf.getvalue()) if e["type"] == "error"]
    assert errors and "Unknown source(s) in selection: Biology/ghost.pdf" in errors[0]["message"]


def test_update_no_commit_writes_no_gitignore_and_no_index(git_repo: Path, make_pdf):
    bio = git_repo / "Biology"
    bio.mkdir()
    make_pdf(bio / "a.pdf", pages=1)
    gitignore_before = (git_repo / ".gitignore").read_text()

    run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        EventEmitter(io.StringIO()),
        _settings(),
        commit=False,
    )

    assert (git_repo / ".gitignore").read_text() == gitignore_before
    assert not (git_repo / ".arbor" / "arbor.db").exists()


def test_index_failure_after_a_good_commit_is_a_warning(git_repo: Path, make_pdf, monkeypatch):
    bio = git_repo / "Biology"
    bio.mkdir()
    make_pdf(bio / "a.pdf", pages=1)

    def boom(root, courses):
        raise RuntimeError("database is locked")

    monkeypatch.setattr("arbor_worker.indexer.index_courses", boom)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    events = parse_lines(buf.getvalue())
    assert res.commit is not None and res.processed == 1
    assert "committed" in [e["type"] for e in events]
    warning = next(e for e in events if e["type"] == "warning" and e.get("code") == "index_failed")
    assert "database is locked" in warning["message"]
    assert not any(e["type"] == "error" for e in events)


# ---- QA F10: a queued job skips a page range an earlier job already digested (plan Q22) ----


def _digest_range_of_a_two_page_pdf(git_repo: Path, make_pdf) -> tuple[Path, dict]:
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    selection = {"Biology/a.pdf": [PageRange(1, 1)]}
    first = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections=selection, courses=["Biology"],
    )
    assert first.processed == 1
    return course, selection


def test_a_queued_selection_of_a_range_an_earlier_job_just_digested_is_skipped(
    git_repo: Path, make_pdf
):
    course, selection = _digest_range_of_a_two_page_pdf(git_repo, make_pdf)
    digests_before = {p.name: p.read_bytes() for p in (course / "digests").glob("*.md")}
    manifest_before = (course / "arbor-course.json").read_bytes()
    em, buf = _emitter()
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections=selection, courses=["Biology"]
    )

    events = parse_lines(buf.getvalue())
    types = [e["type"] for e in events]
    assert res.processed == 0 and res.failed == 0
    assert next(e for e in events if e["type"] == "skipped_already_digested")["paths"] == [
        "Biology/a.pdf"
    ]
    assert "nothing_to_process" in types and "error" not in types
    assert prov.calls == []
    assert {p.name: p.read_bytes() for p in (course / "digests").glob("*.md")} == digests_before
    assert (course / "arbor-course.json").read_bytes() == manifest_before


def test_a_selection_reaching_a_page_no_job_digested_is_not_skipped(git_repo: Path, make_pdf):
    _digest_range_of_a_two_page_pdf(git_repo, make_pdf)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 2)]}, courses=["Biology"],
    )

    types = _event_types(buf)
    assert res.processed == 1
    assert "skipped_already_digested" not in types and "nothing_to_process" not in types


def test_a_selection_of_pages_digested_from_an_older_file_still_regenerates(
    git_repo: Path, make_pdf
):
    course, selection = _digest_range_of_a_two_page_pdf(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=3)  # the file changed since page 1 was digested
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections=selection, courses=["Biology"],
    )

    starts = [
        e for e in parse_lines(buf.getvalue())
        if e["type"] == "stage" and e.get("stage") == "generate" and e.get("status") == "start"
    ]
    assert res.processed == 1
    assert [e["action"] for e in starts] == ["regenerate"]
    assert "skipped_already_digested" not in _event_types(buf)


def test_an_invalid_range_is_rejected_not_skipped_as_already_digested(git_repo: Path, make_pdf):
    _digest_range_of_a_two_page_pdf(git_repo, make_pdf)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 1)]}, courses=["Biology"],
    )

    events = parse_lines(buf.getvalue())
    assert res.processed == 0
    assert "skipped_already_digested" not in [e["type"] for e in events]
    assert "out of range" in next(e for e in events if e["type"] == "error")["message"]


def test_regenerated_digest_keeps_a_renamed_lecture_title(git_repo: Path, make_pdf):
    from arbor_worker.lecture_rename import rename_lecture

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest = next((course / "digests").glob("*.md"))
    renamed = rename_lecture(git_repo, "Biology", f"digests/{digest.name}", "Cell membranes")
    assert renamed["source_path"] == "Biology/Cell membranes.pdf"

    make_pdf(course / "Cell membranes.pdf", pages=2, text="Changed")
    em, buf = _emitter()
    res = run_update_unheld(
        git_repo,
        "m",
        PromptMarkedFake(OTHER_MD),
        em,
        _settings(),
        selections={"Biology/Cell membranes.pdf": [PageRange(1, 2)]},
    )

    starts = [
        e for e in parse_lines(buf.getvalue())
        if e["type"] == "stage" and e.get("stage") == "generate" and e.get("status") == "start"
    ]
    assert [e["action"] for e in starts] == ["regenerate"]
    assert res.processed == 1
    assert list((course / "digests").glob("*.md")) == [digest]
    text = digest.read_text()
    assert "# Cell membranes\n" in text
    assert "freshly regenerated" in text


# --- P2: a .docx / text .pptx range is digested from its own text only ---

from docx_helpers import make_docx

_PARAS = [f"Paragraph number {n} talks about topic {n}." for n in range(1, 6)]
_SLIDES = [
    f"Slide {n} covers subject {n} in enough detail to count as real text. " * 3
    for n in range(1, 5)
]


def _source_text(prompt: str) -> str:
    return prompt.split("-----BEGIN SOURCE TEXT-----")[1].split("-----END SOURCE TEXT-----")[0]


def _no_slide_rendering(monkeypatch) -> None:
    def refuse(*args, **kwargs):
        raise AssertionError("a text-rich range must not render slide images")

    monkeypatch.setattr("arbor_worker.prepare.pptx.convert_pptx_to_pdf", refuse)


def _render_slides_as_pages(monkeypatch, make_pdf, pages: int) -> list[Path]:
    """Stand in for LibreOffice: every conversion writes a `pages`-page PDF."""
    converted: list[Path] = []

    def convert(source: Path, out_dir: Path, **kwargs) -> Path:
        converted.append(source)
        return make_pdf(out_dir / (source.stem + ".pdf"), pages=pages)

    monkeypatch.setattr("arbor_worker.prepare.pptx.convert_pptx_to_pdf", convert)
    return converted


def _run_range(git_repo: Path, name: str, page_range: PageRange | None):
    prov = PromptMarkedFake(GOOD_MD)
    res = run_update_unheld(
        git_repo,
        "m",
        prov,
        EventEmitter(io.StringIO()),
        _settings(),
        selections={f"Biology/{name}": [page_range] if page_range else None},
    )
    assert res.processed == 1, res.outcomes
    return next(c for c in prov.calls if "BEGIN SOURCE TEXT" in c.prompt)


def test_docx_range_4_5_prompts_with_paragraphs_4_and_5_only(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)

    call = _run_range(git_repo, "notes.docx", PageRange(4, 5))

    assert _source_text(call.prompt).strip() == "\n\n".join(_PARAS[3:5])
    assert "arbor-pages:4-5" in call.prompt
    record = _manifest(course)["records"][0]
    assert (record["start_page"], record["end_page"]) == (4, 5)


def test_pptx_range_2_3_prompts_with_slides_2_and_3_text_only(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", _SLIDES)
    _no_slide_rendering(monkeypatch)

    call = _run_range(git_repo, "deck.pptx", PageRange(2, 3))

    text = _source_text(call.prompt)
    assert "Slide 2 covers" in text and "Slide 3 covers" in text
    assert "Slide 1 covers" not in text and "Slide 4 covers" not in text
    assert not call.image_paths
    assert "arbor-pages:2-3" in call.prompt
    record = _manifest(course)["records"][0]
    assert record["processing_path"] == "pptx_text"


def test_docx_range_at_the_last_page_prompts_with_that_page_only(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)

    call = _run_range(git_repo, "notes.docx", PageRange(5, 5))

    assert _source_text(call.prompt).strip() == _PARAS[4]


def test_whole_file_docx_range_prompts_with_the_whole_text(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)

    call = _run_range(git_repo, "notes.docx", PageRange(1, 5))

    assert _source_text(call.prompt).strip() == "\n\n".join(_PARAS)


def test_whole_file_pptx_range_prompts_with_the_whole_text(git_repo: Path, make_pptx):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", _SLIDES)

    call = _run_range(git_repo, "deck.pptx", None)

    text = _source_text(call.prompt)
    assert all(f"Slide {n} covers" in text for n in range(1, 5))


_RICH = "Slide covers a subject in enough detail to count as real slide text. " * 4


def _deck_with_thin_middle(course: Path, make_pptx, middle: str) -> None:
    make_pptx(course / "deck.pptx", [_RICH, middle, "", _RICH.replace("Slide", "Last slide")])


@pytest.mark.parametrize("middle", ["", "Short note"])
def test_pptx_range_with_too_little_text_is_digested_from_its_slide_images(
    git_repo: Path, make_pptx, make_pdf, monkeypatch, middle: str
):
    course = git_repo / "Biology"
    course.mkdir()
    _deck_with_thin_middle(course, make_pptx, middle)
    converted = _render_slides_as_pages(monkeypatch, make_pdf, pages=4)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(2, 3)]},
    )

    assert res.processed == 1, res.outcomes
    call = next(c for c in prov.calls if "arbor-pages:2-3" in c.prompt)
    assert [p.name for p in call.image_paths] == ["page-00002.png", "page-00003.png"]
    assert "BEGIN SOURCE TEXT" not in call.prompt
    assert len(converted) == 1
    record = _manifest(course)["records"][0]
    assert (record["start_page"], record["end_page"]) == (2, 3)
    assert record["processing_path"] == "pptx_images_fallback"


def test_a_rich_range_and_a_thin_range_of_one_pptx_each_take_their_own_path(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    _deck_with_thin_middle(course, make_pptx, "")
    converted = _render_slides_as_pages(monkeypatch, make_pdf, pages=4)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(1, 1), PageRange(2, 3)]},
    )

    assert res.processed == 1, res.outcomes
    first = next(c for c in prov.calls if "arbor-pages:1-1" in c.prompt)
    thin = next(c for c in prov.calls if "arbor-pages:2-3" in c.prompt)
    assert not first.image_paths and "BEGIN SOURCE TEXT" in first.prompt
    assert len(thin.image_paths) == 2 and "BEGIN SOURCE TEXT" not in thin.prompt
    assert len(converted) == 1


def test_a_rich_range_after_a_thin_range_of_the_same_deck_still_prompts_with_its_text(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, "", "", _RICH, _RICH.replace("Slide", "Last slide")])
    converted = _render_slides_as_pages(monkeypatch, make_pdf, pages=5)

    # Run 1: the thin range 2-3 forces the slide images to be rendered and cached.
    thin = PromptMarkedFake(GOOD_MD)
    run_update(
        git_repo, "m", thin, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(2, 3)]},
    )
    assert len(next(c for c in thin.calls if "arbor-pages:2-3" in c.prompt).image_paths) == 2

    # Run 2: a rich range of the same bytes is still read from its own slide text.
    rich = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", rich, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(5, 5)]},
    )

    assert res.processed == 1, res.outcomes
    call = next(c for c in rich.calls if "arbor-pages:5-5" in c.prompt)
    assert not call.image_paths
    assert _source_text(call.prompt).strip() == _RICH.replace("Slide", "Last slide").strip()
    assert [r["processing_path"] for r in _manifest(course)["records"]] == [
        "pptx_images_fallback", "pptx_text",
    ]
    assert len(converted) == 1  # the cached render is reused, not redone


def test_a_thin_range_after_a_rich_range_of_the_same_deck_reuses_the_cached_render(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, "", "", _RICH, "", ""])
    converted = _render_slides_as_pages(monkeypatch, make_pdf, pages=6)

    for rng in (PageRange(2, 3), PageRange(1, 1), PageRange(5, 6)):
        prov = PromptMarkedFake(GOOD_MD)
        run_update(
            git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
            selections={"Biology/deck.pptx": [rng]},
        )

    assert len(converted) == 1


def test_patching_a_thin_pptx_block_reads_the_block_from_images(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    import shutil

    course = git_repo / "Biology"
    course.mkdir()
    _deck_with_thin_middle(course, make_pptx, "")
    _render_slides_as_pages(monkeypatch, make_pdf, pages=4)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(2, 3)]},
    )
    # A cleared cache (it is git-ignored) makes the next run prepare the deck from its text.
    shutil.rmtree(git_repo / "_arbor_cache")

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(3, 4)]},
    )

    assert res.processed == 1, res.outcomes
    patch = next(c for c in prov.calls if "arbor-pages:2-3" in c.prompt)
    assert [p.name for p in patch.image_paths] == ["page-00002.png", "page-00003.png"]
    assert "BEGIN SOURCE TEXT" not in patch.prompt
    create = next(c for c in prov.calls if "arbor-pages:4-4" in c.prompt)
    assert not create.image_paths
    assert _source_text(create.prompt).strip() == _RICH.replace("Slide", "Last slide").strip()


def test_patch_prompts_with_the_owning_block_pages_only(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    paras = list(_PARAS)
    make_docx(course / "notes.docx", paras)
    _run_range(git_repo, "notes.docx", PageRange(3, 5))
    paras[3] = "Paragraph number 4 was edited and now talks about something else."
    make_docx(course / "notes.docx", paras)

    call = _run_range(git_repo, "notes.docx", PageRange(4, 5))

    assert "arbor-pages:3-5" in call.prompt
    assert _source_text(call.prompt).strip() == "\n\n".join(paras[2:5])


def test_regenerating_past_a_shortened_docx_uses_the_pages_it_still_has(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)
    _run_range(git_repo, "notes.docx", PageRange(1, 5))
    record = _manifest(course)["records"][0]
    (course / record["digest_file"]).write_text("# hand edited, markers gone\n")
    make_docx(course / "notes.docx", _PARAS[:3])

    call = _run_range(git_repo, "notes.docx", PageRange(1, 3))

    assert _source_text(call.prompt).strip() == "\n\n".join(_PARAS[:3])
    # The digest recorded 5 pages and the file has 3: it is digested for the pages it has left.
    assert "arbor-pages:1-3" in call.prompt and "arbor-pages:1-5" not in call.prompt


# --- P2 council fixes: no LibreOffice, an older app's cache, hidden slides ---


def _without_soffice(monkeypatch) -> None:
    monkeypatch.setattr("arbor_worker.prepare.pptx.find_soffice", lambda which=None: None)


def test_a_thin_new_slide_without_libreoffice_reads_its_text_and_warns(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, _RICH, _RICH])
    _without_soffice(monkeypatch)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": None},
    )

    # The deck grows by a thin "Q&A" slide; the new page is digested without slide images.
    make_pptx(course / "deck.pptx", [_RICH, _RICH, _RICH, "Q&A"])
    prov = PromptMarkedFake(GOOD_MD)
    emitter, buf = _emitter()
    res = run_update_unheld(
        git_repo, "m", prov, emitter, _settings(),
        selections={"Biology/deck.pptx": [PageRange(4, 4)]},
    )

    assert res.processed == 1, res.outcomes
    call = next(c for c in prov.calls if "arbor-pages:4-4" in c.prompt)
    assert not call.image_paths
    assert _source_text(call.prompt).strip() == "Q&A"
    warnings = [e for e in parse_lines(buf.getvalue()) if e["type"] == "warning"]
    assert len(warnings) == 1
    assert "soffice" in warnings[0]["message"].lower() and "deck.pptx" in warnings[0]["message"]
    assert [r["processing_path"] for r in _manifest(course)["records"]] == [
        "pptx_text", "pptx_text",
    ]


def test_a_thin_deck_without_libreoffice_still_fails_the_source(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", ["hi", "ok"])
    _without_soffice(monkeypatch)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": None},
    )

    assert res.processed == 0
    assert "soffice" in str(res.outcomes).lower()


def test_a_text_rich_deck_cached_as_images_by_an_older_app_is_read_from_its_text(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    from arbor_worker.cache import CacheDir
    from arbor_worker.hashing import hash_file
    from arbor_worker.prepare import prepare_source

    course = git_repo / "Biology"
    course.mkdir()
    slides = [_RICH.replace("Slide", f"Slide {n}", 1) for n in range(1, 5)]
    deck = make_pptx(course / "deck.pptx", slides)
    # The older app rendered the slides for a partial range and wrote no extract.txt.
    _render_slides_as_pages(monkeypatch, make_pdf, pages=4)
    settings = _settings()
    cache = CacheDir(git_repo, settings.cache_dir_name)
    prepare_source(deck, "pptx", hash_file(deck), cache, settings, force_images=True)
    assert not (cache.for_hash(hash_file(deck)) / "extract.txt").exists()
    _no_slide_rendering(monkeypatch)

    call = _run_range(git_repo, "deck.pptx", PageRange(4, 4))

    assert not call.image_paths
    assert _source_text(call.prompt).strip() == slides[3].strip()
    assert _manifest(course)["records"][0]["processing_path"] == "pptx_text"


@pytest.mark.skipif(
    shutil.which("soffice") is None and shutil.which("libreoffice") is None,
    reason="renders the deck with the real LibreOffice",
)
def test_a_hidden_slide_keeps_its_number_in_a_thin_window(git_repo: Path, make_pptx):
    import fitz
    from pptx import Presentation

    course = git_repo / "Biology"
    course.mkdir()
    deck = make_pptx(course / "deck.pptx", [_RICH, _RICH, "Thin three", "Thin four"])
    prs = Presentation(str(deck))
    prs.slides[1]._element.set("show", "0")  # LibreOffice leaves a hidden slide out of its PDF
    prs.save(str(deck))

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(4, 4)]},
    )

    assert res.processed == 1, res.outcomes
    call = next(c for c in prov.calls if "arbor-pages:4-4" in c.prompt)
    # Slide 4 is page 4 of the render, not "past the last page", and not slide 5's image.
    assert [p.name for p in call.image_paths] == ["page-00004.png"]
    (pdf,) = (git_repo / "_arbor_cache").rglob("deck.pdf")
    with fitz.open(str(pdf)) as doc:
        assert [page.get_text().strip() for page in doc][2:] == ["Thin three", "Thin four"]
        assert doc.page_count == 4
    shown = Presentation(str(deck)).slides[1]._element.get("show")
    assert shown == "0"  # the user's deck keeps its hidden slide


# --- P2 council round 2: a stale render, a failed render, a slide with no text ---


def _silent_soffice(monkeypatch, tmp_path: Path) -> None:
    """A soffice that is installed but exits 0 without writing a PDF (another instance owns the profile)."""
    script = tmp_path / "soffice"
    script.write_text("#!/bin/sh\nexit 0\n")
    script.chmod(0o755)
    monkeypatch.setattr("arbor_worker.prepare.pptx.find_soffice", lambda which=None: str(script))


def test_a_thin_range_of_a_deck_an_older_app_rendered_without_its_hidden_slide_is_rendered_again(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    from arbor_worker.cache import CacheDir
    from arbor_worker.hashing import hash_file
    from arbor_worker.prepare import prepare_source

    course = git_repo / "Biology"
    course.mkdir()
    deck = make_pptx(course / "deck.pptx", [_RICH, _RICH, "Thin three", "Thin four"])
    # The older app's PDF left slide 2 (hidden) out: 3 pages for 4 slides.
    _render_slides_as_pages(monkeypatch, make_pdf, pages=3)
    settings = _settings()
    cache = CacheDir(git_repo, settings.cache_dir_name)
    prepare_source(deck, "pptx", hash_file(deck), cache, settings, force_images=True)
    renders = _render_slides_as_pages(monkeypatch, make_pdf, pages=4)

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), settings,
        selections={"Biology/deck.pptx": [PageRange(4, 4)]},
    )

    # Slide 4 is page 4 of a fresh render, not "past the last page (3)".
    assert res.processed == 1, res.outcomes
    call = next(c for c in prov.calls if "arbor-pages:4-4" in c.prompt)
    assert [p.name for p in call.image_paths] == ["page-00004.png"]
    assert len(renders) == 1


@pytest.mark.parametrize("broken", ["no_soffice", "no_pdf"])
def test_a_slide_with_no_text_whose_render_fails_fails_the_source(
    git_repo: Path, make_pptx, monkeypatch, tmp_path: Path, broken: str
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, _RICH, "", ""])  # slides 3-4 are pictures only
    if broken == "no_soffice":
        _without_soffice(monkeypatch)
        expected = "soffice"
    else:
        _silent_soffice(monkeypatch, tmp_path)
        expected = "did not produce a pdf"

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(3, 4)]},
    )

    # No lecture is written from an empty prompt, and the render's own error says why.
    assert res.processed == 0 and res.failed == 1
    assert expected in str(res.outcomes).lower()
    assert prov.calls == []
    assert not list((course / "digests").glob("*.md"))


def test_a_thin_slide_whose_render_fails_with_libreoffice_installed_reads_its_text_and_warns(
    git_repo: Path, make_pptx, monkeypatch, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, _RICH, _RICH])
    _silent_soffice(monkeypatch, tmp_path)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": None},
    )

    # The deck grows by a thin "Q&A" slide; soffice runs but writes no PDF for it.
    make_pptx(course / "deck.pptx", [_RICH, _RICH, _RICH, "Q&A"])
    prov = PromptMarkedFake(GOOD_MD)
    emitter, buf = _emitter()
    res = run_update_unheld(
        git_repo, "m", prov, emitter, _settings(),
        selections={"Biology/deck.pptx": [PageRange(4, 4)]},
    )

    assert res.processed == 1, res.outcomes
    call = next(c for c in prov.calls if "arbor-pages:4-4" in c.prompt)
    assert not call.image_paths
    assert _source_text(call.prompt).strip() == "Q&A"
    warnings = [e for e in parse_lines(buf.getvalue()) if e["type"] == "warning"]
    assert len(warnings) == 1
    message = warnings[0]["message"].lower()
    assert "deck.pptx" in message and "did not produce a pdf" in message
    assert [r["processing_path"] for r in _manifest(course)["records"]] == [
        "pptx_text", "pptx_text",
    ]


# --- P2 council round 3: a shortened deck, the lock, the fallback warning ---

_THIN = [f"Thin {n}" for n in range(5, 11)]


def test_a_thin_block_past_the_end_of_a_shortened_deck_is_read_from_the_slides_it_has(
    git_repo: Path, make_pptx, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH] * 4 + _THIN)  # slides 5-10 hold almost no text
    _render_slides_as_pages(monkeypatch, make_pdf, pages=10)
    # One source is one lecture now, so two selected ranges no longer leave a digest of their own
    # per range: digest the thin slides alone to have a digest whose block is 5-10.
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(5, 10)]},
    )
    # The file is saved again with only 6 slides; its digest still records block 5-10.
    make_pptx(course / "deck.pptx", [_RICH] * 4 + _THIN[:2])
    _render_slides_as_pages(monkeypatch, make_pdf, pages=6)

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(1, 6)]},
    )

    assert res.processed == 1 and res.failed == 0, res.outcomes
    # The block recorded as 5-10 is digested again for the slides the deck has left: 5-6.
    call = next(c for c in prov.calls if "arbor-pages:5-6" in c.prompt)
    assert [p.name for p in call.image_paths] == ["page-00005.png", "page-00006.png"]
    assert "BEGIN SOURCE TEXT" not in call.prompt


def _deck_with_two_thin_notes(course: Path, make_pptx) -> None:
    make_pptx(course / "deck.pptx", [_RICH, "Short note", _RICH, "Another note"])


def _failing_slide_render(monkeypatch) -> list[Path]:
    """LibreOffice is installed but every conversion fails; the attempts are listed."""
    from arbor_worker.prepare import PrepareError

    attempts: list[Path] = []

    def convert(source: Path, out_dir: Path, **kwargs) -> Path:
        attempts.append(source)
        raise PrepareError("LibreOffice conversion failed: boom")

    monkeypatch.setattr("arbor_worker.prepare.pptx.convert_pptx_to_pdf", convert)
    return attempts


def test_a_failed_slide_render_is_not_tried_again_for_the_next_thin_range(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    _deck_with_two_thin_notes(course, make_pptx)
    attempts = _failing_slide_render(monkeypatch)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(2, 2), PageRange(4, 4)]},
    )

    assert res.processed == 1, res.outcomes
    assert len(attempts) == 1  # LibreOffice ran once for the source, not once per thin range


def test_two_thin_ranges_read_from_text_warn_once_for_the_source(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    _deck_with_two_thin_notes(course, make_pptx)
    _failing_slide_render(monkeypatch)
    prov = PromptMarkedFake(GOOD_MD)
    emitter, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, emitter, _settings(),
        selections={"Biology/deck.pptx": [PageRange(2, 2), PageRange(4, 4)]},
    )

    assert res.processed == 1, res.outcomes
    texts = [_source_text(c.prompt).strip() for c in prov.calls if "BEGIN SOURCE TEXT" in c.prompt]
    assert texts == ["Short note", "Another note"]
    warnings = [e for e in parse_lines(buf.getvalue()) if e["type"] == "warning"]
    assert len(warnings) == 1
    assert "deck.pptx" in warnings[0]["message"] and "boom" in warnings[0]["message"]


def test_a_cancel_while_waiting_to_render_the_slides_is_cancelled_not_failed(
    git_repo: Path, make_pptx, monkeypatch, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", [_RICH, _RICH, "Thin three"])
    _no_slide_rendering(monkeypatch)
    cancel = tmp_path / "cancel.flag"
    from arbor_worker.pipeline import prepare_source as real_prepare

    def prepare(source, source_type, source_hash, cache, *args, **kwargs):
        if kwargs.get("force_images"):
            # Another job on this file holds its cache lock while the user cancels this one.
            with cache.lock(source_hash):
                cancel.write_text("stop")
                return real_prepare(source, source_type, source_hash, cache, *args, **kwargs)
        return real_prepare(source, source_type, source_hash, cache, *args, **kwargs)

    monkeypatch.setattr("arbor_worker.pipeline.prepare_source", prepare)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(),
        selections={"Biology/deck.pptx": [PageRange(3, 3)]},
        cancel_file=cancel,
    )

    types = _event_types(buf)
    assert res.processed == 0 and res.failed == 0, res.outcomes
    assert "cancelled" in types and "source_failed" not in types
    assert prov.calls == []
    assert not (course / "digests").exists() or not list((course / "digests").glob("*.md"))


# --- P4: one source is one lecture, built from parts ---

from datetime import datetime, timezone

from arbor_worker.hashing import hash_file
from arbor_worker.page_markers import parse_page_markers
from arbor_worker.part_notes import PartError, StagedParts, read_parts
from arbor_worker.provider.base import ProviderResult

BEGIN_PART = "-----BEGIN PART 1-----"


def _lectures(course: Path) -> dict:
    return _manifest(course).get("lectures", {})


def _lecture_of(course: Path) -> tuple[str, dict]:
    lectures = _lectures(course)
    assert len(lectures) == 1, lectures
    return next(iter(lectures.items()))


def _blocks(path: Path) -> list[tuple[int, int]]:
    spans = parse_page_markers(path.read_text()).spans
    return [(s.page_range.start, s.page_range.end) for s in spans]


def _part_files(course: Path, digest_file: str) -> list[str]:
    folder = course / "digests" / "parts" / Path(digest_file).stem
    return sorted(p.name for p in folder.iterdir()) if folder.is_dir() else []


def _synthesis_prompts(prov) -> list:
    return [c for c in prov.calls if BEGIN_PART in c.prompt]


def _generate_actions(buf: io.StringIO) -> list[str]:
    return [
        e["action"]
        for e in parse_lines(buf.getvalue())
        if e["type"] == "stage" and e.get("stage") == "generate" and e.get("status") == "start"
    ]


def _wrong_block(markdown: str = GOOD_MD, start: int = 2, end: int = 9) -> str:
    return f"<!-- arbor-pages:{start}-{end} -->\n{markdown}<!-- /arbor-pages:{start}-{end} -->\n"


class WrongBlockSynthesis(PromptMarkedFake):
    """Digests every window well, but answers a synthesis with a block that isn't first-to-last."""

    def run(self, request):
        if BEGIN_PART in request.prompt:
            self.calls.append(request)
            return ProviderResult(markdown=_wrong_block())
        return super().run(request)


def test_a_selection_of_two_ranges_gives_one_digest_built_from_two_parts(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=12)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )

    assert res.processed == 1 and res.failed == 0
    digests = sorted((course / "digests").glob("*.md"))
    assert len(digests) == 1
    assert _blocks(digests[0]) == [(1, 10)]
    assert _generate_actions(buf) == ["create"]
    digest_file, entry = _lecture_of(course)
    assert digest_file == f"digests/{digests[0].name}"
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [
        (1, 3, "digest"), (8, 10, "digest"),
    ]
    assert _part_files(course, digest_file) == ["p1-3.md", "p8-10.md"]
    assert entry["digest_sha"] == hash_file(digests[0])
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [3, 3]
    synthesis = _synthesis_prompts(prov)
    assert len(synthesis) == 1
    assert "arbor-pages:1-3" in synthesis[0].prompt and "arbor-pages:8-10" in synthesis[0].prompt
    records = _manifest(course)["records"]
    assert [(r["start_page"], r["end_page"]) for r in records] == [(1, 3), (8, 10)]
    assert {r["digest_file"] for r in records} == {digest_file}
    fps = _manifest(course)["sources"]["Biology/mega.pdf"]["page_fingerprints"]
    assert [bool(f) for f in fps] == [True] * 3 + [False] * 4 + [True] * 3 + [False] * 2
    committed = _git_out(git_repo, "show", "--name-only", "--format=", "HEAD").split()
    stem = Path(digest_file).stem
    assert f"Biology/digests/parts/{stem}/p1-3.md" in committed
    assert f"Biology/digests/parts/{stem}/p8-10.md" in committed
    assert f"Biology/{digest_file}" in committed
    assert _status(git_repo) == []


def test_a_single_range_is_one_digest_part_and_no_synthesis_call(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(2, 3)]},
    )

    assert res.processed == 1
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [(2, 3, "digest")]
    assert len(prov.calls) == 1
    assert _synthesis_prompts(prov) == []
    part = (course / "digests" / "parts" / Path(digest_file).stem / "p2-3.md").read_text()
    assert part == (course / digest_file).read_text()


def test_a_chunked_pdf_gives_one_digest_from_its_chunk_parts_and_one_synthesis(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=6)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _chunk_settings(threshold=2, size=2))

    assert res.processed == 1 and res.failed == 0
    digest = next((course / "digests").glob("*.md"))
    assert _blocks(digest) == [(1, 6)]
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [
        (1, 2, "chunk"), (3, 4, "chunk"), (5, 6, "chunk"),
    ]
    assert _part_files(course, digest_file) == ["p1-2.md", "p3-4.md", "p5-6.md"]
    assert len(_synthesis_prompts(prov)) == 1
    assert "-----BEGIN PART 3-----" in _synthesis_prompts(prov)[0].prompt
    assert len(prov.calls) == 4  # three chunks, one synthesis: never a second one for the build
    [record] = _manifest(course)["records"]
    assert (record["generate_mode"], record["chunk_count"]) == ("chunked", 3)
    assert (record["start_page"], record["end_page"]) == (1, 6)
    assert entry["digest_sha"] == hash_file(digest)
    assert len([e for e in parse_lines(buf.getvalue()) if e["type"] == "chunk_started"]) == 3


def test_a_chunked_range_and_a_single_range_of_one_source_are_one_digest_of_all_parts(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=10)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _chunk_settings(threshold=2, size=2),
        selections={"Biology/mega.pdf": [PageRange(1, 2), PageRange(4, 9)]},
    )

    assert res.processed == 1 and res.failed == 0
    digest = next((course / "digests").glob("*.md"))
    assert len(list((course / "digests").glob("*.md"))) == 1
    assert _blocks(digest) == [(1, 9)]
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [
        (1, 2, "digest"), (4, 5, "chunk"), (6, 7, "chunk"), (8, 9, "chunk"),
    ]
    last_build = _synthesis_prompts(prov)[-1].prompt
    assert "-----BEGIN PART 4-----" in last_build and "arbor-pages:1-9" in last_build


def test_a_docx_selection_of_two_ranges_prompts_each_range_with_its_own_text(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/notes.docx": [PageRange(1, 2), PageRange(4, 5)]},
    )

    assert res.processed == 1
    texts = [_source_text(c.prompt).strip() for c in prov.calls if "BEGIN SOURCE TEXT" in c.prompt]
    assert texts == ["\n\n".join(_PARAS[0:2]), "\n\n".join(_PARAS[3:5])]
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 2), (4, 5)]
    assert _blocks(course / digest_file) == [(1, 5)]


def test_two_sources_of_one_job_each_keep_their_own_lecture_entry(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=3)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings()
    )

    assert res.processed == 2
    lectures = _lectures(course)
    assert len(lectures) == 2
    for digest_file, entry in lectures.items():
        assert entry["digest_sha"] == hash_file(course / digest_file)
        assert read_parts(course, digest_file)  # current, not stale


# ---- a hand-set title, and every writer's hash ----


def _set_title_override(root: Path, course: str, digest_file: str, title: str) -> None:
    (root / ".arbor").mkdir(exist_ok=True)
    (root / ".arbor" / "courses.json").write_text(
        json.dumps({"courses": {course: {"titles": {digest_file: title}}}})
    )


def test_a_hand_set_title_survives_a_synthesised_build_and_its_hash_is_stored(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=12)
    today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
    _set_title_override(git_repo, "Biology", f"digests/{today}.md", "Cell respiration")

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )

    assert res.processed == 1
    digest_file, entry = _lecture_of(course)
    assert digest_file == f"digests/{today}.md"
    digest = course / digest_file
    assert "# Cell respiration\n" in digest.read_text()
    assert "# Lecture\n" not in digest.read_text()
    # The title was written BEFORE the hash was taken, so the lecture is current, not stale.
    assert entry["digest_sha"] == hash_file(digest)
    assert [(p.start, p.end) for p in read_parts(course, digest_file)] == [(1, 3), (8, 10)]
    # Part notes keep the provider's title (D15).
    assert all("Cell respiration" not in p.markdown for p in read_parts(course, digest_file))


def test_a_regenerated_lecture_keeps_its_title_and_stays_current(git_repo: Path, make_pdf):
    from arbor_worker.lecture_rename import rename_lecture

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest = next((course / "digests").glob("*.md"))
    rename_lecture(git_repo, "Biology", f"digests/{digest.name}", "Cell membranes")
    make_pdf(course / "Cell membranes.pdf", pages=2, text="Changed")

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/Cell membranes.pdf": [PageRange(1, 2)]},
    )

    assert res.processed == 1
    digest_file, entry = _lecture_of(course)
    assert "# Cell membranes\n" in digest.read_text()
    assert entry["digest_sha"] == hash_file(digest)
    [part] = read_parts(course, digest_file)
    assert (part.start, part.end) == (1, 2)
    # The file has the hand-set title; the part note keeps the provider's (D15).
    assert "# Lecture\n" in part.markdown and "freshly regenerated" in part.markdown
    assert "Cell membranes" not in part.markdown


def test_a_patched_lecture_has_its_hand_set_title_and_a_part_note_with_the_providers(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    _set_title_override(git_repo, "Biology", digest_file, "Cell respiration")
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    em, buf = _emitter()

    run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 3)]},
    )

    assert _generate_actions(buf) == ["patch"]
    digest = course / digest_file
    assert "# Cell respiration\n" in digest.read_text()
    _, entry = _lecture_of(course)
    assert entry["digest_sha"] == hash_file(digest)  # the hash of the file with its title
    [part] = read_parts(course, digest_file)  # not stale
    assert (part.start, part.end) == (1, 4)
    assert "Cell respiration" not in part.markdown and "freshly regenerated" in part.markdown


def test_every_digest_writer_stores_its_hash_as_digest_sha(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)

    def current_entry() -> dict:
        digest_file, entry = _lecture_of(course)
        assert entry["digest_sha"] == hash_file(course / digest_file)
        assert read_parts(course, digest_file), "the parts must not be stale"
        return entry

    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    current_entry()  # the first build

    make_pdf(course / "a.pdf", pages=4, text="Changed")
    em, buf = _emitter()
    run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 3)]},
    )
    assert _generate_actions(buf) == ["patch"]
    entry = current_entry()  # a patch rewrote the digest in place
    [part] = read_parts(course, _lecture_of(course)[0])
    assert (part.start, part.end) == (1, 4) and "freshly regenerated" in part.markdown
    assert len(entry["parts"]) == 1

    make_pdf(course / "a.pdf", pages=4, text="Again")
    em, buf = _emitter()
    run_update_unheld(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 4)]},
    )
    assert _generate_actions(buf) == ["regenerate"]
    current_entry()  # and so did a regenerate


def test_a_whole_redigest_leaves_one_set_of_records_for_the_lecture(git_repo: Path, make_pdf):
    # Carried note: a regenerate used to leave the old records next to the new ones.
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=3)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 1), PageRange(3, 3)]},
    )
    assert len(_manifest(course)["records"]) == 2

    make_pdf(course / "a.pdf", pages=3, text="Changed")
    em, buf = _emitter()
    run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3)]},
    )

    # Both old runs are digested again and the page between them is added: one record each.
    assert _generate_actions(buf) == ["regenerate", "regenerate", "extend"]
    records = _manifest(course)["records"]
    assert sorted((r["start_page"], r["end_page"]) for r in records) == [(1, 1), (2, 2), (3, 3)]
    assert len(records) == 3  # not the old two beside the new three


def test_a_rebuild_leaves_one_record_for_the_whole_file(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=3)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 1), PageRange(3, 3)]},
    )
    assert len(_manifest(course)["records"]) == 2
    set_flag(git_repo, "Biology/a.pdf", "rebuild")
    em, buf = _emitter()

    run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings())

    assert _generate_actions(buf) == ["regenerate"]
    digest_file, entry = _lecture_of(course)
    records = _manifest(course)["records"]
    assert [(r["start_page"], r["end_page"]) for r in records] == [(1, 3)]
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 3)]
    assert _part_files(course, digest_file) == ["p1-3.md"]


# ---- a synthesis whose block isn't first-to-last, and the undo order ----


def test_a_synthesis_with_the_wrong_block_is_rejected_and_the_source_is_retried(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=12)
    head = _git_out(git_repo, "rev-parse", "HEAD")
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", WrongBlockSynthesis(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )

    assert res.processed == 0 and res.failed == 1
    failed = next(e for e in parse_lines(buf.getvalue()) if e["type"] == "source_failed")
    assert "do not cover 1-10" in failed["message"]
    assert not list((course / "digests").rglob("*.*")) if (course / "digests").exists() else True
    assert not (course / "arbor-course.json").exists()
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert _status(git_repo) == ["?? Biology/a.pdf"]

    retry = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings()
    )
    assert retry.processed == 1 and retry.failed == 0


def _tree_bytes(folder: Path) -> dict[str, bytes]:
    return {
        p.relative_to(folder).as_posix(): p.read_bytes()
        for p in sorted(folder.rglob("*"))
        if p.is_file()
    }


def test_a_rejected_synthesis_next_to_a_good_lecture_leaves_that_lecture_byte_identical(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "b.pdf", pages=12)
    before = _tree_bytes(course)
    manifest_before = (course / "arbor-course.json").read_bytes()

    res = run_update(
        git_repo, "m", WrongBlockSynthesis(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/b.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )

    assert res.failed == 1
    after = _tree_bytes(course)
    assert after.pop("b.pdf") == before.pop("b.pdf")
    assert after == before  # old digest, old parts, course.md, manifest: not one byte moved
    assert (course / "arbor-course.json").read_bytes() == manifest_before


def test_a_failure_after_a_patch_puts_back_the_old_digest_its_parts_and_the_manifest(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "s.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "s.pdf", pages=7, text="Changed")
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    head = _git_out(git_repo, "rev-parse", "HEAD")

    class FailTheCreate(PromptMarkedFake):
        def run(self, request):
            if "arbor-pages:5-7" in request.prompt:
                self.calls.append(request)
                raise ProviderError("provider fell over on the new pages")
            return super().run(request)

    em, buf = _emitter()
    res = run_update_unheld(
        git_repo, "m", FailTheCreate(OTHER_MD), em, _settings(),
        selections={"Biology/s.pdf": [PageRange(2, 3), PageRange(5, 7)]},
    )

    assert _generate_actions(buf) == ["patch", "extend"]
    assert res.processed == 0 and res.failed == 1
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head


def _fail_fingerprinting_after_the_commit(monkeypatch) -> None:
    def explode(*args, **kwargs):
        raise RuntimeError("fingerprinting failed")

    monkeypatch.setattr("arbor_worker.pipeline.fingerprint_source", explode)


def test_the_undo_rolls_the_parts_back_before_it_puts_the_old_digest_back(
    git_repo: Path, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "s.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    digest = course / digest_file
    old_digest = digest.read_bytes()
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    make_pdf(course / "s.pdf", pages=4, text="Changed")

    seen: list[tuple[bool, bytes]] = []
    real_rollback = StagedParts.rollback

    def spy(self):
        # The manifest is unsaved: the new digest must still be on disk when the parts go back.
        seen.append((self.digest_file == digest_file, digest.read_bytes()))
        return real_rollback(self)

    monkeypatch.setattr(StagedParts, "rollback", spy)
    _fail_fingerprinting_after_the_commit(monkeypatch)

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/s.pdf": [PageRange(2, 3)]},
    )

    assert res.failed == 1
    committed_step = [data for ours, data in seen if ours]
    assert committed_step and all(data != old_digest for data in committed_step)
    assert digest.read_bytes() == old_digest
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before


def test_a_part_note_that_cannot_be_put_back_leaves_the_new_digest_so_the_lecture_reseeds(
    git_repo: Path, make_pdf, monkeypatch
):
    # F55: putting the old digest back over a part note that stayed new would mix them under
    # the old entry. The new digest stays, differs from the old entry's digest_sha, and the
    # lecture is reseeded from it next run.
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "s.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    digest = course / digest_file
    old_digest = digest.read_bytes()
    make_pdf(course / "s.pdf", pages=4, text="Changed")

    def broken_rollback(self):
        raise PartError("Could not put part note back: No space left on device")

    monkeypatch.setattr(StagedParts, "rollback", broken_rollback)
    _fail_fingerprinting_after_the_commit(monkeypatch)
    out = io.StringIO()
    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(out), _settings(),
        selections={"Biology/s.pdf": [PageRange(2, 3)]},
    )

    assert res.failed == 1
    assert digest.read_bytes() != old_digest
    entry = CourseManifest.load(course).get_lecture(digest_file)
    assert entry is None or entry.get("digest_sha") != hash_file(digest)
    assert "rebuilt next run" in out.getvalue()


def test_a_failed_commit_leaves_no_digest_no_parts_and_no_entry(
    git_repo: Path, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    real_commit = StagedParts.commit

    def commit_then_fail(self, manifest, digest_sha):
        real_commit(self, manifest, digest_sha)
        raise PartError("disk full")

    monkeypatch.setattr(StagedParts, "commit", commit_then_fail)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    assert res.failed == 1 and res.processed == 0
    assert not list((course / "digests").rglob("*.*")) if (course / "digests").exists() else True
    assert not (course / "digests" / "parts").exists()
    assert not (course / "arbor-course.json").exists()
    assert _status(git_repo) == ["?? Biology/a.pdf"]


def test_a_cancelled_first_digest_leaves_no_part_folder_behind(
    git_repo: Path, make_pdf, tmp_path: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    cancel = tmp_path / "cancel.flag"
    prov = CancelAfterFirstDigest(GOOD_MD, cancel)

    run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 2), PageRange(4, 5)]},
        cancel_file=cancel,
    )

    assert not (course / "digests").exists()
    assert _status(git_repo) == ["?? Biology/a.pdf"]


# ---- the manifest is saved with each source, not once at the end of the class ----


def test_a_kill_after_one_source_keeps_its_lecture_current(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2)

    class Killed(BaseException):
        pass

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise Killed()
            return super().run(request)

    with pytest.raises(Killed):
        run_update(git_repo, "m", KillOnB(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    # Nothing but the manifest file on disk tells the next run about a.pdf's lecture.
    saved = CourseManifest.load(course)
    digest_file, entry = _lecture_of(course)
    assert [r["source_path"] for r in saved.records()] == ["Biology/a.pdf"]
    assert saved.get_source("Biology/a.pdf") is not None
    assert entry["digest_sha"] == hash_file(course / digest_file)
    assert read_parts(course, digest_file, saved)  # not stale: it would otherwise reseed


# ---- commit paths ----


def test_part_files_are_in_the_no_commit_paths_event_too(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=12)
    em, buf = _emitter()

    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(8, 10)]},
        commit=False,
    )

    paths = next(e for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths")["paths"]
    digest_file, _ = _lecture_of(course)
    stem = Path(digest_file).stem
    assert f"Biology/digests/parts/{stem}/p1-3.md" in paths
    assert f"Biology/digests/parts/{stem}/p8-10.md" in paths


def test_a_stray_part_file_that_is_gone_and_never_tracked_does_not_fail_the_commit(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    # A crash left a part file no manifest entry lists, and git has never seen it.
    stray = course / "digests" / "parts" / Path(digest_file).stem / "p20-25.md"
    stray.write_text("# a crash leftover\n")
    temp = stray.with_name("p9-9.md.tmp")  # and a half-written part of a cancelled run
    temp.write_text("half a part")
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 4)]},
    )

    types = _event_types(buf)
    assert res.processed == 1 and res.commit is not None
    assert "error" not in types and "committed" in types
    assert not stray.exists()  # the commit deleted it with the lecture's other unlisted files
    assert not temp.exists()  # the lecture's next run removes a temp file; it is never committed
    assert _status(git_repo) == []


def test_a_dropped_part_file_that_git_tracks_is_committed_as_deleted(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    tracked = course / "digests" / "parts" / Path(digest_file).stem / "p20-25.md"
    tracked.write_text("# an old part\n")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "an old part")
    make_pdf(course / "a.pdf", pages=4, text="Changed")

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 4)]},
    )

    assert res.processed == 1
    assert not tracked.exists()
    assert f"Biology/digests/parts/{Path(digest_file).stem}/p20-25.md" in _git_out(
        git_repo, "show", "--name-only", "--format=", "HEAD"
    )
    assert _status(git_repo) == []


def test_a_crash_leftover_temp_file_is_never_committed_even_when_sources_are_deleted(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    leftover = course / "digests" / "parts" / "2020-01-01" / "p1-2.md.tmp"
    leftover.parent.mkdir(parents=True)
    leftover.write_text("half a part note")
    elsewhere = course / "digests" / "2020-01-01.md.tmp"  # not a part folder: the job leaves it
    elsewhere.write_text("half a digest")
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings
    )

    assert res.processed == 1 and res.commit is not None
    committed = _git_out(git_repo, "show", "--name-only", "--format=", "HEAD").split()
    assert not any(p.endswith(".md.tmp") for p in committed)
    assert not leftover.exists() and not leftover.parent.exists()  # a stray part is removed
    assert _status(git_repo) == ["?? Biology/digests/2020-01-01.md.tmp"]


def test_a_tracked_source_deleted_after_its_digest_is_committed_as_deleted(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "add the source")
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings
    )

    assert res.processed == 1
    changes = _git_out(git_repo, "show", "--name-status", "--format=", "HEAD").splitlines()
    assert "D\tBiology/a.pdf" in changes
    assert _status(git_repo) == []


def test_a_patch_of_a_lecture_with_a_block_too_short_to_be_a_part_still_succeeds(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    # An older app's digest of two blocks with page 3 between them held by none, one of them too
    # short to be stored as a part note (and the gap forbids joining it to the other).
    (course / digest_file).write_text(
        "<!-- arbor-pages:1-2 -->\ntiny\n<!-- /arbor-pages:1-2 -->\n\n"
        f"<!-- arbor-pages:4-4 -->\n{GOOD_MD}<!-- /arbor-pages:4-4 -->\n"
    )
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(4, 4)]},
    )

    assert _generate_actions(buf) == ["patch"]
    assert res.processed == 1 and res.failed == 0
    assert "freshly regenerated" in (course / digest_file).read_text()
    # The stale parts are forgotten, not kept under a hash that doesn't match: a later growth
    # seeds the lecture from its digest again.
    assert _lectures(course) == {}
    assert any(
        e["type"] == "warning" and "part notes were dropped" in e["message"]
        for e in parse_lines(buf.getvalue())
    )


def test_a_one_page_file_is_one_part_and_no_synthesis_call(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [(1, 1, "digest")]
    assert _part_files(course, digest_file) == ["p1-1.md"]
    assert len(prov.calls) == 1


def test_a_kill_between_the_part_swap_and_the_manifest_save_leaves_files_the_next_run_ignores(
    git_repo: Path, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=12)
    selection = {"Biology/a.pdf": [PageRange(1, 3), PageRange(8, 10)]}

    class Killed(BaseException):
        pass

    real_save = CourseManifest.save

    def killed(self):
        raise Killed()

    monkeypatch.setattr(CourseManifest, "save", killed)
    with pytest.raises(Killed):
        run_update(
            git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
            selections=selection,
        )
    monkeypatch.setattr(CourseManifest, "save", real_save)
    orphan = _tree_bytes(course / "digests")
    assert not (course / "arbor-course.json").exists()
    assert any("/parts/" in name or name.startswith("parts/") for name in orphan)

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections=selection,
    )

    assert res.processed == 1 and res.failed == 0
    digest_file, entry = _lecture_of(course)
    assert f"digests/{Path(digest_file).name}" == digest_file
    assert f"digests/parts/{Path(digest_file).stem}/" not in " ".join(orphan)  # a fresh stem
    assert [(p.start, p.end) for p in read_parts(course, digest_file)] == [(1, 3), (8, 10)]
    after = _tree_bytes(course / "digests")
    assert all(after[name] == data for name, data in orphan.items())  # the orphan stays as it was


# ---- a kill after a source's save: the next job commits what the dead one left (F42) ----


class _Killed(BaseException):
    """What a quit or crash looks like to the job: nothing catches it, nothing is undone."""


def _assert_class_is_whole_in_git(root: Path, course: str) -> None:
    """The class is clean, and the committed manifest names no lecture git doesn't hold."""
    assert [line for line in _status(root) if f" {course}/" in line] == []
    tracked = set(_git_out(root, "ls-files", course).split("\n"))
    committed = json.loads(_git_out(root, "show", f"HEAD:{course}/arbor-course.json"))
    assert committed.get("lectures"), "the committed manifest must name its lectures"
    for rec in committed["records"]:
        assert f"{course}/{rec['digest_file']}" in tracked
        assert f"{course}/{rec['source_path'].split('/', 1)[1]}" in tracked
    for digest_file, entry in committed["lectures"].items():
        assert f"{course}/{digest_file}" in tracked
        for part in entry["parts"]:
            assert f"{course}/{part['file']}" in tracked


def test_a_kill_after_the_first_source_is_finished_and_committed_by_the_next_job(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2)

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillOnB(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    # a.pdf's lecture is saved in the manifest and nowhere in git, and the class owes a notebook.
    assert CourseManifest.load(course).synthesis_pending()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.failed == 0 and res.commit is not None
    assert [o.source for o in res.outcomes] == ["Biology/b.pdf"]
    assert (course / "course.md").is_file()
    assert not CourseManifest.load(course).synthesis_pending()
    assert len(_lectures(course)) == 2
    _assert_class_is_whole_in_git(git_repo, "Biology")


def test_a_kill_during_the_course_synthesis_is_finished_by_a_job_with_nothing_to_digest(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2)

    class KillThirdCall(PromptMarkedFake):
        calls_made = 0

        def run(self, request):
            KillThirdCall.calls_made += 1
            if KillThirdCall.calls_made == 3:  # a.pdf, b.pdf, then the course synthesis
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillThirdCall(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    assert not (course / "course.md").exists()

    em, buf = _emitter()
    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    assert res.processed == 0 and res.failed == 0 and res.commit is not None
    assert "nothing_to_process" not in _event_types(buf)
    assert (course / "course.md").is_file()
    assert not CourseManifest.load(course).synthesis_pending()
    _assert_class_is_whole_in_git(git_repo, "Biology")


def test_an_owed_commit_leaves_out_temp_files_and_parts_no_lecture_lists(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2)

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillOnB(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    folder = course / "digests" / "parts" / Path(digest_file).stem
    (folder / "p1-2.md.tmp").write_text("half a part note")  # a crash leftover
    (folder / "p9-9.md").write_text("# a part no lecture lists\n")

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    committed = _git_out(git_repo, "ls-files", "Biology").split("\n")
    assert f"Biology/digests/parts/{Path(digest_file).stem}/p1-2.md" in committed  # the listed part
    # The stray temp part is removed by the job; the part no lecture lists stays, uncommitted.
    assert not (folder / "p1-2.md.tmp").exists()
    assert _status(git_repo) == [f"?? Biology/digests/parts/{Path(digest_file).stem}/p9-9.md"]


def test_an_owed_commit_never_commits_a_source_the_class_deletes_after_digesting(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2)
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillOnB(GOOD_MD), EventEmitter(io.StringIO()), settings)

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)

    assert res.processed == 1 and res.commit is not None
    # a.pdf's lecture is committed whole. Its source, which the setting deletes, was left by the
    # dead job: this job deletes it too (C50), and git never held it.
    assert not (course / "a.pdf").exists() and not (course / "b.pdf").exists()
    assert _status(git_repo) == []
    assert not any(name.endswith(".pdf") for name in _git_out(git_repo, "ls-files").split("\n"))
    committed = json.loads(_git_out(git_repo, "show", "HEAD:Biology/arbor-course.json"))
    tracked = set(_git_out(git_repo, "ls-files", "Biology").split("\n"))
    for digest_file, entry in committed["lectures"].items():
        assert f"Biology/{digest_file}" in tracked
        assert all(f"Biology/{part['file']}" in tracked for part in entry["parts"])


def test_a_kill_after_a_rebuild_commits_the_part_files_it_dropped_as_deleted(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_part = course / "digests" / "parts" / Path(digest_file).stem / "p20-25.md"
    old_part.write_text("# a part an earlier version of the lecture had\n")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "an old part")
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    make_pdf(course / "b.pdf", pages=2)

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update_unheld(git_repo, "m", KillOnB(OTHER_MD), EventEmitter(io.StringIO()), _settings())
    # a.pdf's rebuild dropped the old part from disk; git still holds it.
    assert not old_part.exists()
    assert any(line.startswith(" D") and "p20-25.md" in line for line in _status(git_repo))

    res = run_update_unheld(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    assert _status(git_repo) == []


# ---- the commit list when git cannot be asked what it tracks (F45) ----


def test_a_git_that_cannot_list_its_files_never_hides_a_tracked_deletion(tmp_path: Path):
    from arbor_worker.pipeline import _without_unknown_paths

    not_a_repo = tmp_path / "Knowledge"
    not_a_repo.mkdir()
    gone = Path("Biology/digests/parts/x/p1-2.md")
    kept = [Path("Biology/arbor-course.json"), gone]

    # `git ls-files` fails here: the path stays in the list, and git's own error is the answer.
    assert _without_unknown_paths(not_a_repo, kept, {gone}) == kept


def test_a_missing_git_binary_never_hides_a_tracked_deletion(tmp_path: Path, monkeypatch):
    from arbor_worker import pipeline

    def no_git(*args, **kwargs):
        raise FileNotFoundError("git")

    monkeypatch.setattr(subprocess, "run", no_git)
    gone = Path("Biology/digests/parts/x/p1-2.md")

    assert pipeline._without_unknown_paths(tmp_path, [gone], {gone}) == [gone]


def test_a_path_gone_and_unknown_to_a_working_git_is_still_left_out(git_repo: Path):
    from arbor_worker.pipeline import _without_unknown_paths

    tracked = Path("Biology/digests/parts/x/p1-2.md")
    stray = Path("Biology/digests/parts/x/p3-4.md")
    (git_repo / tracked.parent).mkdir(parents=True)
    (git_repo / tracked).write_text("# a part\n")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "a part")
    (git_repo / tracked).unlink()

    out = _without_unknown_paths(git_repo, [tracked, stray], {tracked, stray})

    assert out == [tracked]  # the tracked deletion is staged; the stray git never saw is not


# ---- fix round 2: a multi-run lecture whose digest lost its markers (F52) ----


def _a_markerless_multi_run_lecture(git_repo: Path, make_pdf) -> tuple[Path, str]:
    """A source of 10 pages digested as 1-3 and 8-10, then its digest hand edited to no markers."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "x.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/x.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 3), (8, 10)]
    (course / digest_file).write_text(GOOD_MD + "\nMy hand-written notes on slides 1-3.\n")
    _git_out(git_repo, "commit", "-qam", "a hand edit that dropped the page markers")
    make_pdf(course / "x.pdf", pages=10, text="Changed")  # the deck changed: its hash is new
    return course, digest_file


@pytest.mark.parametrize(
    "selection, runs",
    [
        ([PageRange(1, 3)], [(1, 3), (8, 10)]),
        ([PageRange(8, 10)], [(1, 3), (8, 10)]),
        ([PageRange(1, 10)], [(1, 10)]),
        ([PageRange(5, 5)], [(1, 3), (5, 5), (8, 10)]),
    ],
    ids=["first-run", "last-run", "everything", "a-page-between-the-runs"],
)
def test_a_markerless_multi_run_lecture_is_regenerated_over_its_own_runs_never_the_hull(
    git_repo: Path, make_pdf, selection, runs
):
    course, digest_file = _a_markerless_multi_run_lecture(git_repo, make_pdf)
    em, buf = _emitter()
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update_unheld(git_repo, "m", prov, em, _settings(), selections={"Biology/x.pdf": selection})

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]  # no create beside the lecture
    assert sorted(p.name for p in (course / "digests").glob("*.md")) == [Path(digest_file).name]
    kept_file, entry = _lecture_of(course)
    assert kept_file == digest_file
    # Each stored run is digested on its own: the pages between them are never invented.
    assert [(p["start"], p["end"]) for p in entry["parts"]] == runs
    assert _blocks(course / digest_file) == [(1, 10)]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == runs
    assert _part_files(course, digest_file) == [f"p{a}-{b}.md" for a, b in runs]
    digested = sorted(len(c.image_paths) for c in prov.calls if c.image_paths)
    assert digested == sorted(b - a + 1 for a, b in runs)
    assert _status(git_repo) == []


def test_a_markerless_lecture_whose_entry_is_gone_is_matched_by_all_its_records(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_markerless_multi_run_lecture(git_repo, make_pdf)
    manifest = json.loads((course / "arbor-course.json").read_text())
    del manifest["lectures"]  # an older app's manifest: records only
    (course / "arbor-course.json").write_text(json.dumps(manifest))
    _git_out(git_repo, "commit", "-qam", "an older manifest")
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/x.pdf": [PageRange(1, 3)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    assert sorted(p.name for p in (course / "digests").glob("*.md")) == [Path(digest_file).name]
    # Its records say 1-3 and 8-10: those two runs are digested again, not the pages between.
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == [(1, 3), (8, 10)]


# ---- fix round 2: an owed commit never takes a hand edit (F51) ----


def test_an_owed_commit_leaves_a_hand_edit_of_another_lectures_digest_uncommitted(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    a_digest, _ = _lecture_of(course)
    (course / a_digest).write_text((course / a_digest).read_text() + "\nMY DRAFT NOTE, not ready\n")
    make_pdf(course / "b.pdf", pages=2, text="Other")

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    assert "MY DRAFT NOTE" not in _git_out(git_repo, "show", f"HEAD:Biology/{a_digest}")
    assert _status(git_repo) == [f" M Biology/{a_digest}"]  # still the user's, still uncommitted


def test_an_owed_commit_takes_the_lecture_the_job_wrote_and_leaves_the_hand_edit_beside_it(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "c.pdf", pages=2, text="Old")
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    c_digest, _ = _lecture_of(course)
    (course / c_digest).write_text((course / c_digest).read_text() + "\nMY DRAFT NOTE\n")
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2, text="Other")

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillOnB(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    assert len(_lectures(course)) == 3
    # a.pdf's lecture (untracked, named by the manifest) and b.pdf's are committed whole.
    assert _status(git_repo) == [f" M Biology/{c_digest}"]
    committed = json.loads(_git_out(git_repo, "show", "HEAD:Biology/arbor-course.json"))
    tracked = set(_git_out(git_repo, "ls-files", "Biology").split("\n"))
    for digest_file, entry in committed["lectures"].items():
        assert f"Biology/{digest_file}" in tracked
        assert all(f"Biology/{part['file']}" in tracked for part in entry["parts"])
    assert "MY DRAFT NOTE" not in _git_out(git_repo, "show", f"HEAD:Biology/{c_digest}")


# ---- council round 1: a commit a dead job still owed (C46) ----


def _finish_nothing_left(git_repo: Path) -> None:
    """A job now has nothing to do: the plan finds no pending file, no owed notebook, no owed commit."""
    em, buf = _emitter()
    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())
    assert res.processed == 0 and res.commit is None
    assert "nothing_to_process" in _event_types(buf)


def test_a_kill_in_a_second_class_leaves_the_first_class_to_the_next_job_to_commit(
    git_repo: Path, make_pdf
):
    anatomy = git_repo / "Anatomy"
    anatomy.mkdir()
    make_pdf(anatomy / "x.pdf", pages=2)
    biology = git_repo / "Biology"
    biology.mkdir()
    make_pdf(biology / "y.pdf", pages=2)

    class KillOnBiology(PromptMarkedFake):
        def run(self, request):
            if "y.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(git_repo, "m", KillOnBiology(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    # Anatomy is finished and saved, and no longer owes its notebook: git holds none of it.
    assert not CourseManifest.load(anatomy).synthesis_pending()
    assert _git_out(git_repo, "ls-files", "Anatomy") == ""

    provider = PromptMarkedFake(GOOD_MD)
    res = run_update(git_repo, "m", provider, EventEmitter(io.StringIO()), _settings())

    assert res.commit is not None and res.failed == 0
    assert [o.source for o in res.outcomes] == ["Biology/y.pdf"]
    assert not any("x.pdf" in call.prompt for call in provider.calls)  # no new call for Anatomy
    _assert_class_is_whole_in_git(git_repo, "Anatomy")
    _assert_class_is_whole_in_git(git_repo, "Biology")
    assert _status(git_repo) == []
    assert "Anatomy/course.md" in _git_out(git_repo, "ls-files", "Anatomy")
    _finish_nothing_left(git_repo)


def test_a_failed_git_commit_is_finished_by_the_next_job_with_no_provider_call(
    git_repo: Path, make_pdf, monkeypatch
):
    from arbor_worker import pipeline
    from arbor_worker.gitstate import GitStateError

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    real_commit = pipeline.commit_and_note

    def index_lock_held(*args, **kwargs):
        raise GitStateError("git commit failed: index.lock exists")

    monkeypatch.setattr(pipeline, "commit_and_note", index_lock_held)
    first = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    monkeypatch.setattr(pipeline, "commit_and_note", real_commit)
    assert first.processed == 1 and first.commit is None
    assert _git_out(git_repo, "ls-files", "Biology") == ""

    provider = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", provider, em, _settings())

    assert res.commit is not None and res.processed == 0 and res.failed == 0
    assert provider.calls == []
    assert "nothing_to_process" not in _event_types(buf)
    _assert_class_is_whole_in_git(git_repo, "Biology")
    assert _status(git_repo) == []
    _finish_nothing_left(git_repo)


def test_a_no_commit_job_names_the_paths_a_dead_one_left_uncommitted(git_repo: Path, make_pdf):
    # The app runs every job with --no-commit and commits what the job names itself.
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        commit=False,
    )
    digest_file, entry = _lecture_of(course)

    provider = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", provider, em, _settings(), commit=False)

    assert res.commit is None and provider.calls == []
    named = [e["paths"] for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths"]
    assert len(named) == 1
    assert {
        "Biology/arbor-course.json",
        f"Biology/{digest_file}",
        "Biology/a.pdf",
        *(f"Biology/{part['file']}" for part in entry["parts"]),
    } <= set(named[0])


def test_a_class_with_a_hand_edited_digest_and_nothing_else_owed_is_no_work(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text((course / digest_file).read_text() + "\nMY NOTE\n")
    (course / "course.md").write_text("# my own notebook edit\n")

    _finish_nothing_left(git_repo)
    assert sorted(_status(git_repo)) == [" M Biology/course.md", f" M Biology/{digest_file}"]


# ---- council round 1: a source a kill left behind (C50) ----


def _kill_before_the_source_is_deleted(git_repo: Path, make_pdf, monkeypatch, settings, *, tracked):
    """Biology/a.pdf digested and saved, the job killed before it deleted the source."""
    from arbor_worker import pipeline

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    if tracked:
        _git_out(git_repo, "add", "-A")
        _git_out(git_repo, "commit", "-q", "-m", "import a.pdf")

    def killed(*args, **kwargs):
        raise _Killed()

    with monkeypatch.context() as patch:
        patch.setattr(pipeline, "build_course_index", killed)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)
    assert (course / "a.pdf").is_file()
    return course


@pytest.mark.parametrize("tracked", [False, True], ids=["untracked source", "tracked source"])
def test_a_source_a_kill_left_behind_is_deleted_by_the_next_job(
    git_repo: Path, make_pdf, monkeypatch, tracked
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = _kill_before_the_source_is_deleted(
        git_repo, make_pdf, monkeypatch, settings, tracked=tracked
    )

    provider = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", provider, em, settings)

    assert not (course / "a.pdf").exists()
    assert provider.calls == []  # deleting what is digested reads nothing again
    assert "source_deleted" in _event_types(buf) and res.commit is not None
    assert "Biology/a.pdf" not in _git_out(git_repo, "ls-files").split("\n")
    assert _status(git_repo) == []
    assert (course / "course.md").is_file()
    # Nothing of the bookkeeping stays in the manifest the job commits.
    assert set(_manifest(course)) <= {"version", "records", "lectures", "sources"}
    _finish_nothing_left(git_repo)


def test_a_changed_file_under_the_name_of_a_source_left_behind_is_not_deleted(
    git_repo: Path, make_pdf, monkeypatch
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = _kill_before_the_source_is_deleted(
        git_repo, make_pdf, monkeypatch, settings, tracked=False
    )
    make_pdf(course / "a.pdf", pages=2, text="Changed")  # someone put a new file there

    class Down(PromptMarkedFake):
        def run(self, request):
            raise ProviderError("provider down")

    em, buf = _emitter()
    res = run_update_unheld(git_repo, "m", Down(GOOD_MD), em, settings)

    # It is new work, not the digested file: nothing deleted it, and its own digest failed.
    assert res.failed == 1
    assert (course / "a.pdf").is_file()
    assert "source_deleted" not in _event_types(buf)
    assert set(_manifest(course)) <= {"version", "records", "lectures", "sources"}


def test_a_source_a_kill_deleted_but_never_committed_is_committed_as_deleted_by_the_next_job(
    git_repo: Path, make_pdf, monkeypatch
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "import a.pdf")

    def killed(*args, **kwargs):
        raise _Killed()

    with monkeypatch.context() as patch:  # the kill comes right after the file is deleted
        patch.setattr(EventEmitter, "source_deleted", killed)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)
    assert not (course / "a.pdf").exists()
    assert " D Biology/a.pdf" in _status(git_repo)

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)

    assert res.commit is not None
    assert _status(git_repo) == []
    assert "Biology/a.pdf" not in _git_out(git_repo, "ls-files").split("\n")
    assert set(_manifest(course)) <= {"version", "records", "lectures", "sources"}


def test_a_source_left_behind_stays_when_the_setting_is_turned_off_again(
    git_repo: Path, make_pdf, monkeypatch
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = _kill_before_the_source_is_deleted(
        git_repo, make_pdf, monkeypatch, settings, tracked=False
    )

    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    assert (course / "a.pdf").is_file()
    assert "source_deleted" not in _event_types(buf)
    assert set(_manifest(course)) <= {"version", "records", "lectures", "sources"}
    # Turning it on again later does not delete a file nothing was owed for.
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)
    assert (course / "a.pdf").is_file()


def test_a_source_digested_before_the_setting_was_turned_on_is_never_deleted(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "old.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "new.pdf", pages=2, text="Other")
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)

    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)

    assert (course / "old.pdf").is_file() and not (course / "new.pdf").exists()


# ---- council round 1: a temp part a kill left behind (C52) ----


def test_a_job_removes_the_temp_part_a_killed_create_left_and_its_empty_folder(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=10)
    selections = {"Biology/a.pdf": [PageRange(1, 3), PageRange(8, 10)]}

    class KillOnTheSecondRun(PromptMarkedFake):
        calls_made = 0

        def run(self, request):
            KillOnTheSecondRun.calls_made += 1
            if KillOnTheSecondRun.calls_made == 2:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(
            git_repo, "m", KillOnTheSecondRun(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
            selections=selections,
        )
    assert [p.name for p in course.rglob("*.md.tmp")] == ["p1-3.md.tmp"]

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections=selections,
    )

    assert res.processed == 1 and res.commit is not None
    assert list(course.rglob("*.md.tmp")) == []
    digest_file, _ = _lecture_of(course)
    assert _part_files(course, digest_file) == ["p1-3.md", "p8-10.md"]
    assert _status(git_repo) == []


def test_a_job_removes_only_stray_temp_parts_of_the_classes_it_runs(git_repo: Path, make_pdf):
    biology = git_repo / "Biology"
    biology.mkdir()
    make_pdf(biology / "a.pdf", pages=2)
    parts = biology / "digests" / "parts"
    (parts / "ghost").mkdir(parents=True)
    (parts / "ghost" / "p1-2.md.tmp").write_text("half a note")  # the folder's only file
    (parts / "kept").mkdir()
    (parts / "kept" / "p1-2.md").write_text("# a part no lecture lists\n")
    (parts / "kept" / "p3-4.md.tmp").write_text("half a note")
    (biology / "notes.md.tmp").write_text("not under digests/parts")
    (biology / "digests" / "draft.md.tmp").write_text("not under digests/parts either")
    (parts / "kept" / "p5-6.txt").write_text("not a .md.tmp")
    anatomy = git_repo / "Anatomy"
    (anatomy / "digests" / "parts" / "ghost").mkdir(parents=True)
    (anatomy / "digests" / "parts" / "ghost" / "p1-2.md.tmp").write_text("another class's")
    (anatomy / "arbor-course.json").write_text('{"version": 1, "records": []}\n')

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        courses=["Biology"],
    )

    assert res.processed == 1
    stem = Path(_lecture_of(biology)[0]).stem
    assert sorted(p.relative_to(parts).as_posix() for p in parts.rglob("*") if p.is_file()) == sorted(
        ["kept/p1-2.md", "kept/p5-6.txt", f"{stem}/p1-2.md"]
    )
    assert not (parts / "ghost").exists()  # the folder the stray was alone in
    assert (biology / "notes.md.tmp").is_file() and (biology / "digests" / "draft.md.tmp").is_file()
    assert (anatomy / "digests" / "parts" / "ghost" / "p1-2.md.tmp").is_file()


# ---- council round 1: one set of records per lecture after a patch (C53) ----


def _records_of(course: Path) -> list[tuple[str, int, int]]:
    return [(r["source_path"], r["start_page"], r["end_page"]) for r in _manifest(course)["records"]]


def test_a_patch_leaves_one_record_for_its_lecture_with_the_new_file_hash(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=10)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    first_digested_at = _manifest(course)["records"][0]["digested_at"]

    for change in ("Second", "Third"):  # two patches on the same page
        make_pdf(course / "a.pdf", pages=10, text=change)
        em, buf = _emitter()
        run_update_unheld(
            git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
            selections={"Biology/a.pdf": [PageRange(2, 2)]},
        )
        assert _generate_actions(buf) == ["patch"]
        assert _records_of(course) == [("Biology/a.pdf", 1, 10)]

    (record,) = _manifest(course)["records"]
    assert record["source_hash"] == hash_file(course / "a.pdf")  # the file as it is now
    assert record["digested_at"] == first_digested_at  # the class's lecture order stays
    _finish_nothing_left(git_repo)


def test_a_patch_of_one_run_of_a_two_run_lecture_leaves_one_record_per_run(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )
    assert _records_of(course) == [("Biology/a.pdf", 1, 3), ("Biology/a.pdf", 8, 10)]

    make_pdf(course / "a.pdf", pages=10, text="Changed")
    run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(9, 9)]},
    )

    assert _records_of(course) == [("Biology/a.pdf", 1, 3), ("Biology/a.pdf", 8, 10)]
    assert _manifest(course)["records"][-1]["source_hash"] == hash_file(course / "a.pdf")


def test_a_patch_in_one_lecture_leaves_another_sources_records_alone(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=10)
    make_pdf(course / "b.pdf", pages=4, text="Other")
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    before_b = [r for r in _manifest(course)["records"] if r["source_path"] == "Biology/b.pdf"]

    make_pdf(course / "a.pdf", pages=10, text="Changed")
    run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 2)]},
    )

    assert sorted(_records_of(course)) == [("Biology/a.pdf", 1, 10), ("Biology/b.pdf", 1, 4)]
    assert [r for r in _manifest(course)["records"] if r["source_path"] == "Biology/b.pdf"] == before_b


# ---- council round 2: a commit that failed after `git add` (C61) ----


def _fail_every_commit(git_repo: Path) -> Path:
    """A pre-commit hook that rejects every commit (a failing hook, gpg signing): `git add` ran."""
    hook = git_repo / ".git" / "hooks" / "pre-commit"
    hook.write_text("#!/bin/sh\nexit 1\n")
    hook.chmod(0o755)
    return hook


def _a_part_the_job_dropped_while_its_commit_failed(git_repo: Path, make_pdf) -> tuple[Path, Path]:
    """Biology/a.pdf digested; a committed part nothing lists; a re-digest drops it, commit fails.

    The failed commit leaves the part's deletion staged (`D `): gone from disk and from the index.
    """
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old = course / "digests" / "parts" / Path(digest_file).stem / "p20-25.md"
    old.write_text("# an old part\n")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "an old part")
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    hook = _fail_every_commit(git_repo)
    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 4)]},
    )
    assert res.processed == 1 and res.commit is None
    assert not old.exists()
    assert any(line.startswith("D ") and "p20-25.md" in line for line in _status(git_repo))
    hook.unlink()
    return course, old


def test_a_deletion_a_failed_commit_left_staged_is_committed_by_the_next_job(
    git_repo: Path, make_pdf
):
    course, old = _a_part_the_job_dropped_while_its_commit_failed(git_repo, make_pdf)

    em, buf = _emitter()
    provider = PromptMarkedFake(GOOD_MD)
    res = run_update_unheld(git_repo, "m", provider, em, _settings())

    assert [e for e in parse_lines(buf.getvalue()) if e["type"] == "error"] == []
    assert res.commit is not None and provider.calls == []
    assert _status(git_repo) == []
    assert old.relative_to(git_repo).as_posix() not in _git_out(git_repo, "ls-files").split("\n")
    _assert_class_is_whole_in_git(git_repo, "Biology")
    _finish_nothing_left(git_repo)


def test_a_deletion_a_failed_commit_left_staged_does_not_stop_another_classs_new_work(
    git_repo: Path, make_pdf
):
    _a_part_the_job_dropped_while_its_commit_failed(git_repo, make_pdf)
    anatomy = git_repo / "Anatomy"
    anatomy.mkdir()
    make_pdf(anatomy / "x.pdf", pages=2)

    res = run_update_unheld(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    _assert_class_is_whole_in_git(git_repo, "Anatomy")
    _assert_class_is_whole_in_git(git_repo, "Biology")
    assert _status(git_repo) == []


def test_a_no_commit_job_names_a_staged_deletion_in_a_form_git_add_accepts(
    git_repo: Path, make_pdf
):
    # The app commits what the job names: the worker unstages the deletion first, or `git add`
    # on a path that is neither on disk nor in the index fails the app's whole commit too.
    course, old = _a_part_the_job_dropped_while_its_commit_failed(git_repo, make_pdf)

    em, buf = _emitter()
    res = run_update_unheld(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), commit=False)

    (named,) = [e["paths"] for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths"]
    rel = old.relative_to(git_repo).as_posix()
    assert rel in named and res.commit is None
    _git_out(git_repo, "add", "--", *named)  # raises when git rejects a path
    _git_out(git_repo, "commit", "-q", "-m", "what the job named", "--", *named)
    assert _status(git_repo) == []




def test_a_staged_deletion_is_unstaged_so_git_add_accepts_it(git_repo: Path):
    from arbor_worker.pipeline import _without_unknown_paths

    gone = Path("Biology/digests/parts/x/p1-2.md")
    (git_repo / gone.parent).mkdir(parents=True)
    (git_repo / gone).write_text("# a part\n")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "a part")
    _git_out(git_repo, "rm", "-q", gone.as_posix())
    assert _status(git_repo) == [f"D  {gone.as_posix()}"]

    out = _without_unknown_paths(git_repo, [gone], {gone})

    assert out == [gone]
    _git_out(git_repo, "add", "--", gone.as_posix())  # failed with "did not match any files"
    assert _status(git_repo) == [f"D  {gone.as_posix()}"]


def test_a_part_staged_and_then_dropped_leaves_the_commit_and_the_index_clean(git_repo: Path):
    from arbor_worker.pipeline import _without_unknown_paths

    stray = Path("Biology/digests/parts/x/p1-2.md")
    other = Path("Biology/arbor-course.json")
    (git_repo / stray.parent).mkdir(parents=True)
    (git_repo / stray).write_text("# a part\n")
    (git_repo / other).write_text("{}\n")
    _git_out(git_repo, "add", "-A")  # a commit failed after this add ...
    (git_repo / stray).unlink()  # ... and a later job dropped the part
    assert f"AD {stray.as_posix()}" in _status(git_repo)

    out = _without_unknown_paths(git_repo, [other, stray], {stray})

    assert out == [other]  # nothing to commit for it: `git commit -- <stray>` would fail the commit
    assert not any(stray.as_posix() in line for line in _status(git_repo))


@pytest.mark.parametrize(
    "base, change, expect_owed",
    [
        ("new", lambda root, rel: None, True),
        ("new", lambda root, rel: _git_out(root, "add", "--", rel), True),
        (
            "new",
            lambda root, rel: (_git_out(root, "add", "--", rel), (root / rel).write_text("# more\n")),
            True,
        ),
        ("new", lambda root, rel: _git_out(root, "add", "-N", "--", rel), True),
        (
            "new",
            lambda root, rel: (_git_out(root, "add", "--", rel), (root / rel).unlink()),
            False,
        ),
        ("old", lambda root, rel: (root / rel).write_text("# changed\n"), True),
        (
            "old",
            lambda root, rel: (
                (root / rel).write_text("# changed\n"),
                _git_out(root, "add", "--", rel),
            ),
            True,
        ),
        (
            "old",
            lambda root, rel: (
                (root / rel).write_text("# changed\n"),
                _git_out(root, "add", "--", rel),
                (root / rel).write_text("# changed again\n"),
            ),
            True,
        ),
        ("old", lambda root, rel: (root / rel).unlink(), True),
        ("old", lambda root, rel: _git_out(root, "rm", "-q", "--", rel), True),
        (
            "old",
            lambda root, rel: (
                (root / rel).write_text("# changed\n"),
                _git_out(root, "add", "--", rel),
                (root / rel).unlink(),
            ),
            True,
        ),
        ("old", lambda root, rel: _git_out(root, "rm", "-q", "--cached", "--", rel), True),
        (
            "old",
            lambda root, rel: (
                _git_out(root, "rm", "-q", "--cached", "--", rel),
                (root / rel).write_text("# came back different\n"),
            ),
            True,
        ),
    ],
    ids=[
        "untracked", "staged add", "staged add then edited", "intent to add", "staged add then gone",
        "edited", "staged edit", "staged edit then edited", "gone", "staged deletion",
        "staged edit then gone", "deleted from the index only", "deleted from the index, back on disk",
    ],
)
def test_every_part_state_owed_paths_names_can_be_added_and_committed(
    git_repo: Path, make_pdf, base, change, expect_owed
):
    from arbor_worker.gitstate import commit_batch
    from arbor_worker.pipeline import _without_unknown_paths
    from arbor_worker.planning import owed_paths

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        commit=(base == "old"),
    )
    digest_file, entry = _lecture_of(course)
    part = f"Biology/{entry['parts'][0]['file']}"
    if base == "old":
        assert _status(git_repo) == []
    change(git_repo, part)
    manifest = CourseManifest.load(course)

    owed = owed_paths(git_repo, "Biology", manifest, with_sources=True)

    assert (Path(part) in owed) == expect_owed
    (git_repo / "Biology" / "extra.txt").write_text("something else changed\n")
    paths = _without_unknown_paths(git_repo, [Path("Biology/extra.txt"), *owed], set(owed))
    commit_batch(git_repo, paths, "digest: Biology")  # raises when git add or git commit fails
    if expect_owed:
        assert not [line for line in _status(git_repo) if part in line]
        if (git_repo / part).exists():
            assert _git_out(git_repo, "show", f"HEAD:{part}") == (git_repo / part).read_text()
        else:
            assert part not in _git_out(git_repo, "ls-tree", "-r", "--name-only", "HEAD").split("\n")


# ---- council round 2: a source a job deleted, whose commit never happened (C62) ----


def _delete_settings():
    return dataclasses.replace(_settings(), delete_sources_after_digest=True)


def test_a_source_deleted_by_a_job_whose_commit_failed_is_committed_as_deleted_by_the_next_job(
    git_repo: Path, make_pdf, monkeypatch
):
    from arbor_worker import pipeline
    from arbor_worker.gitstate import GitStateError

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "import a.pdf")
    real_commit = pipeline.commit_and_note

    def index_lock_held(*args, **kwargs):
        raise GitStateError("git commit failed: index.lock exists")

    monkeypatch.setattr(pipeline, "commit_and_note", index_lock_held)
    first = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _delete_settings())
    monkeypatch.setattr(pipeline, "commit_and_note", real_commit)
    assert first.processed == 1 and first.commit is None
    assert " D Biology/a.pdf" in _status(git_repo)

    provider = PromptMarkedFake(GOOD_MD)
    res = run_update(git_repo, "m", provider, EventEmitter(io.StringIO()), _delete_settings())

    assert res.commit is not None and provider.calls == []
    assert _status(git_repo) == []
    assert "Biology/a.pdf" not in _git_out(git_repo, "ls-tree", "-r", "--name-only", "HEAD").split("\n")
    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _delete_settings())
    assert "nothing_to_process" in _event_types(buf)


@pytest.mark.parametrize("commit", [True, False], ids=["the worker commits", "the app commits"])
def test_a_source_deleted_in_a_class_whose_next_class_was_killed_is_committed_by_the_next_job(
    git_repo: Path, make_pdf, commit
):
    for name, source in (("Anatomy", "x.pdf"), ("Biology", "y.pdf")):
        (git_repo / name).mkdir()
        make_pdf(git_repo / name / source, pages=2)
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "import the sources")

    class KillOnBiology(PromptMarkedFake):
        def run(self, request):
            if "y.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update(
            git_repo, "m", KillOnBiology(GOOD_MD), EventEmitter(io.StringIO()), _delete_settings(),
            commit=commit,
        )
    assert not (git_repo / "Anatomy" / "x.pdf").exists()  # deleted, and never committed as deleted

    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _delete_settings(), commit=commit)

    if not commit:
        # The app commits what the job names, deletions included.
        (named,) = [e["paths"] for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths"]
        assert "Anatomy/x.pdf" in named and "Biology/y.pdf" in named
        _git_out(git_repo, "add", "--", *named)
        _git_out(git_repo, "commit", "-q", "-m", "what the job named", "--", *named)
    assert _status(git_repo) == []
    tree = _git_out(git_repo, "ls-tree", "-r", "--name-only", "HEAD").split("\n")
    assert "Anatomy/x.pdf" not in tree and "Biology/y.pdf" not in tree
    anatomy_digest, entry = _lecture_of(git_repo / "Anatomy")
    assert {"Anatomy/course.md", f"Anatomy/{anatomy_digest}"} <= set(tree)
    assert all(f"Anatomy/{part['file']}" in tree for part in entry["parts"])


def test_a_deleted_file_nothing_digested_is_left_alone_while_a_dead_jobs_commit_is_finished(
    git_repo: Path, make_pdf, monkeypatch
):
    from arbor_worker import pipeline
    from arbor_worker.gitstate import GitStateError

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "late.pdf", pages=2, text="Late")
    _git_out(git_repo, "add", "-A")
    _git_out(git_repo, "commit", "-q", "-m", "import")
    (course / "late.pdf").unlink()  # the user's own deletion, before any digest knows the file
    real_commit = pipeline.commit_and_note

    def index_lock_held(*args, **kwargs):
        raise GitStateError("git commit failed: index.lock exists")

    monkeypatch.setattr(pipeline, "commit_and_note", index_lock_held)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _delete_settings())
    monkeypatch.setattr(pipeline, "commit_and_note", real_commit)

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _delete_settings())

    assert res.commit is not None
    assert _status(git_repo) == [" D Biology/late.pdf"]  # still the user's to commit
    assert "Biology/a.pdf" not in _git_out(git_repo, "ls-tree", "-r", "--name-only", "HEAD").split("\n")


# ---- council round 2: the notebook a kill left unbuilt, or built and never committed (C67, C68) ----


def test_a_kill_between_the_class_save_and_the_notebook_write_leaves_the_notebook_owed(
    git_repo: Path, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    real_write = Path.write_text

    def killed_writing_the_notebook(self, *args, **kwargs):
        if self.name == "course.md":
            raise _Killed()
        return real_write(self, *args, **kwargs)

    with monkeypatch.context() as patch:
        patch.setattr(Path, "write_text", killed_writing_the_notebook)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    assert not (course / "course.md").exists()
    assert CourseManifest.load(course).synthesis_pending()  # the class still owes its notebook

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.commit is not None
    assert (course / "course.md").is_file() and not CourseManifest.load(course).synthesis_pending()
    assert _status(git_repo) == []
    assert "Biology/course.md" in _git_out(git_repo, "ls-files", "Biology").split("\n")
    _assert_class_is_whole_in_git(git_repo, "Biology")
    _finish_nothing_left(git_repo)


def test_a_notebook_only_job_whose_commit_failed_is_committed_by_the_next_job(
    git_repo: Path, make_pdf, monkeypatch
):
    from arbor_worker import pipeline
    from arbor_worker.gitstate import GitStateError

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    manifest = CourseManifest.load(course)
    manifest.set_synthesis_pending(True)  # a cancelled job left the notebook owed (committed)
    manifest.save()
    _git_out(git_repo, "commit", "-qam", "the notebook is owed")
    real_commit = pipeline.commit_and_note

    def index_lock_held(*args, **kwargs):
        raise GitStateError("git commit failed: index.lock exists")

    monkeypatch.setattr(pipeline, "commit_and_note", index_lock_held)
    first = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    monkeypatch.setattr(pipeline, "commit_and_note", real_commit)
    assert first.commit is None and not CourseManifest.load(course).synthesis_pending()
    assert " M Biology/arbor-course.json" in _status(git_repo)

    provider = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", provider, em, _settings())

    assert res.commit is not None and provider.calls == []
    assert "nothing_to_process" not in _event_types(buf)
    assert _status(git_repo) == []
    committed = json.loads(_git_out(git_repo, "show", "HEAD:Biology/arbor-course.json"))
    assert "synthesis_pending" not in committed
    _finish_nothing_left(git_repo)


def test_a_notebook_only_job_that_never_committed_does_not_commit_a_hand_edit_of_the_notebook(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    (course / "course.md").write_text("# my own notebook edit\n")

    _finish_nothing_left(git_repo)
    assert _status(git_repo) == [" M Biology/course.md"]


# ---- council round 2: the owed commit does not wait for the notebook call (C69) ----


def test_a_class_owing_a_commit_is_committed_when_its_notebook_call_fails(
    git_repo: Path, make_pdf, monkeypatch
):
    from arbor_worker import pipeline
    from arbor_worker.errors import CourseSynthesisError

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    make_pdf(course / "b.pdf", pages=2, text="Other")
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "c.pdf", pages=2, text="Third")

    def killed(*args, **kwargs):
        raise _Killed()

    with monkeypatch.context() as patch:  # c.pdf is digested and saved, the notebook never built
        patch.setattr(pipeline, "synthesize_course", killed)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    assert any("digests" in line for line in _status(git_repo) if line.startswith("??"))

    def provider_down(*args, **kwargs):
        raise CourseSynthesisError("provider down")

    provider = PromptMarkedFake(GOOD_MD)
    with monkeypatch.context() as patch:
        patch.setattr(pipeline, "synthesize_course", provider_down)
        res = run_update(git_repo, "m", provider, EventEmitter(io.StringIO()), _settings())

    assert res.commit is not None and provider.calls == []
    assert _status(git_repo) == []
    assert CourseManifest.load(course).synthesis_pending()  # the notebook is still owed
    _assert_class_is_whole_in_git(git_repo, "Biology")

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())  # a good job
    assert res.commit is not None and not CourseManifest.load(course).synthesis_pending()
    assert _status(git_repo) == []


def test_a_cancelled_job_still_commits_what_a_dead_job_left_owed(
    git_repo: Path, make_pdf, monkeypatch, tmp_path
):
    from arbor_worker import pipeline

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)

    def killed(*args, **kwargs):
        raise _Killed()

    with monkeypatch.context() as patch:  # a.pdf is digested and saved, the notebook never built
        patch.setattr(pipeline, "build_course_index", killed)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    assert CourseManifest.load(course).synthesis_pending()
    cancel_file = tmp_path / "cancel"
    cancel_file.write_text("")

    provider = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", provider, em, _settings(), cancel_file=cancel_file)

    # A cancel stops the notebook; the commit the dead job owed needs no provider call.
    assert "cancelled" in _event_types(buf) and provider.calls == []
    assert res.commit is not None and _status(git_repo) == []
    assert CourseManifest.load(course).synthesis_pending()  # still owed for the next job
    _assert_class_is_whole_in_git(git_repo, "Biology")


# ---- council round 2: a temp manifest a kill left behind (C70) ----


def _kill_inside_the_manifest_save(git_repo: Path, make_pdf, monkeypatch) -> Path:
    from arbor_worker import course_manifest

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=2)
    real_replace = os.replace
    real_unlink = Path.unlink

    def killed_at_the_rename(src, dst, *args, **kwargs):
        if str(dst).endswith("arbor-course.json"):
            raise _Killed()
        return real_replace(src, dst, *args, **kwargs)

    def a_sigkill_runs_no_finally(self, *args, **kwargs):
        if ".arbor-course.json.tmp-" in self.name:
            return None
        return real_unlink(self, *args, **kwargs)

    with monkeypatch.context() as patch:
        patch.setattr(course_manifest.os, "replace", killed_at_the_rename)
        patch.setattr(Path, "unlink", a_sigkill_runs_no_finally)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    assert len(list(course.glob(".arbor-course.json.tmp-*"))) == 1
    return course


def test_a_job_removes_the_temp_manifest_a_kill_inside_the_save_left_behind(
    git_repo: Path, make_pdf, monkeypatch
):
    course = _kill_inside_the_manifest_save(git_repo, make_pdf, monkeypatch)

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.processed == 1 and res.commit is not None
    assert list(course.glob(".arbor-course.json.tmp-*")) == []
    # (The digest the killed job wrote before its first save is an orphan no manifest names:
    # not this finding's, and left to the user as before.)
    assert not any("arbor-course.json.tmp" in line for line in _status(git_repo))
    assert "Biology/arbor-course.json" in _git_out(git_repo, "ls-files", "Biology").split("\n")


def test_a_job_removes_only_the_temp_manifests_of_the_classes_it_runs_and_only_that_name(
    git_repo: Path, make_pdf
):
    biology = git_repo / "Biology"
    biology.mkdir()
    make_pdf(biology / "a.pdf", pages=2)
    anatomy = git_repo / "Anatomy"
    anatomy.mkdir()
    (anatomy / "arbor-course.json").write_text('{"version": 1, "records": []}\n')
    ours = ".arbor-course.json.tmp-99999999-cafebabe"  # CourseManifest.save's temp name (a dead pid)
    decoys = [
        ".arbor-course.json.tmp-notours",
        ".arbor-course.json.tmp-99999999-CAFEBABE",
        ".arbor-course.json.tmp-99999999",
        ".arbor-course.json.tmp-99999999-cafebabe.bak",
        "arbor-course.json.tmp-99999999-cafebabe",
        ".arbor-course.json.bak",
        ".other.json.tmp-99999999-cafebabe",
    ]
    for name in [ours, *decoys]:
        (biology / name).write_text("{}")
    (anatomy / ours).write_text("{}")  # another class's: this job never visits it
    (biology / "digests").mkdir()
    (biology / "digests" / ours).write_text("{}")  # not in the class folder itself

    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        courses=["Biology"],
    )

    assert not (biology / ours).exists()
    assert all((biology / name).is_file() for name in decoys)
    assert (anatomy / ours).is_file() and (biology / "digests" / ours).is_file()


def test_a_job_leaves_a_temp_manifest_whose_process_is_still_running(git_repo: Path, make_pdf):
    # Another process's save (a rename) may be between its write and its rename.
    biology = git_repo / "Biology"
    biology.mkdir()
    make_pdf(biology / "a.pdf", pages=2)
    live = f".arbor-course.json.tmp-{os.getppid()}-cafebabe"
    (biology / live).write_text("{}")

    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        courses=["Biology"],
    )

    assert (biology / live).is_file()


# ---- council round 3: a file whose name is not UTF-8 never fails a job (C85) ----


def test_a_class_holding_a_file_whose_name_is_not_utf8_is_digested_and_committed(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    # An old zip's latin-1 name: git status prints its bytes as they are.
    with open(os.path.join(bytes(course), b"caf\xe9.txt"), "wb") as handle:
        handle.write(b"x")
    make_pdf(course / "a.pdf", pages=2)

    result = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), _emitter()[0], _settings())

    assert result.processed == 1 and result.commit
    assert all("a.pdf" not in line and "digests" not in line for line in _status(git_repo))


# --- P6: a grown, shortened or edited file updates its one lecture from the stored parts ---

from arbor_worker.digest import validate_digest  # noqa: E402
from arbor_worker.page_markers import PageRange as MarkerRange  # noqa: E402
from arbor_worker.source_flags import read_flags  # noqa: E402


def _passes_validate_digest(text: str, start: int, end: int) -> None:
    validate_digest(text, page_range=MarkerRange(start, end))


def _pdf_pages(path: Path, texts: list[str]) -> Path:
    import fitz

    doc = fitz.open()
    for text in texts:
        doc.new_page().insert_text((72, 72), text)
    doc.save(str(path))
    doc.close()
    return path


def _parts_of(course: Path, digest_file: str | None = None) -> list[tuple[int, int]]:
    if digest_file is None:
        digest_file, entry = _lecture_of(course)
    else:
        entry = _lectures(course)[digest_file]
    return [(p["start"], p["end"]) for p in entry["parts"]]


def _record_pages(course: Path) -> list[tuple[int, int]]:
    return [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]]


def _event(buf: io.StringIO, kind: str) -> list[dict]:
    return [e for e in parse_lines(buf.getvalue()) if e["type"] == kind]


def _commit_all(root: Path, message: str = "a change") -> None:
    _git_out(root, "add", "-A")
    _git_out(root, "commit", "-q", "-m", message)


def _as_an_older_app_left_it(git_repo: Path, course: Path) -> None:
    """No `lectures` entry and no part folder: a library from before part notes."""
    manifest = _manifest(course)
    manifest.pop("lectures")
    (course / "arbor-course.json").write_text(json.dumps(manifest, indent=2))
    shutil.rmtree(course / "digests" / "parts")
    _commit_all(git_repo, "an older app's library")


# -- #163: a shorter re-upload is digested for the pages it has --


def test_issue_163_a_shorter_reupload_is_digested_for_the_pages_it_has(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=9)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    assert _blocks(course / digest_file) == [(1, 9)]  # the digest marks page 9
    make_pdf(course / "mega.pdf", pages=8)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 8)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _event(buf, "source_failed") == []
    text = (course / digest_file).read_text()
    assert _blocks(course / digest_file) == [(1, 8)] and "arbor-pages:1-9" not in text
    _passes_validate_digest(text, 1, 8)
    assert _parts_of(course) == [(1, 8)]
    assert _record_pages(course) == [(1, 8)]
    assert _manifest(course)["sources"]["Biology/mega.pdf"]["page_count"] == 8


@pytest.mark.parametrize("planned", [False, True], ids=["selected", "planned"])
def test_issue_163_a_library_with_a_marker_past_the_end_and_no_part_notes_is_repaired(
    git_repo: Path, make_pdf, planned
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=9)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    _as_an_older_app_left_it(git_repo, course)
    make_pdf(course / "mega.pdf", pages=8)
    kwargs = {} if planned else {"selections": {"Biology/mega.pdf": [PageRange(1, 8)]}}
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), **kwargs)

    assert res.processed == 1 and res.failed == 0
    assert _event(buf, "source_failed") == []
    text = (course / digest_file).read_text()
    assert _blocks(course / digest_file) == [(1, 8)]
    _passes_validate_digest(text, 1, 8)
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _lecture_of(course)[0] == digest_file and _parts_of(course) == [(1, 8)]
    assert _record_pages(course) == [(1, 8)]


def test_a_shorter_reupload_regenerates_only_the_part_it_cuts(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=9)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3), PageRange(4, 9)]},
    )
    digest_file, _ = _lecture_of(course)
    first = course / "digests" / "parts" / Path(digest_file).stem / "p1-3.md"
    first_bytes = first.read_bytes()
    make_pdf(course / "mega.pdf", pages=8)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings(), selections={"Biology/mega.pdf": []})

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [5]  # pages 4-8
    assert first.read_bytes() == first_bytes
    assert _parts_of(course) == [(1, 3), (4, 8)]
    assert _blocks(course / digest_file) == [(1, 8)]
    assert _record_pages(course) == [(1, 3), (4, 8)]
    [synthesis] = _synthesis_prompts(prov)
    assert first_bytes.decode() in synthesis.prompt


# -- edits, appends and shifts: one lecture, built from its stored parts --


def test_an_edit_and_an_append_give_a_patch_and_an_extend(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    make_pdf(course / "mega.pdf", pages=7, text="Changed")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(),
        selections={"Biology/mega.pdf": [PageRange(2, 3), PageRange(5, 7)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["patch", "extend"]
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _parts_of(course) == [(1, 4), (5, 7)]
    assert _blocks(course / digest_file) == [(1, 7)]
    assert _record_pages(course) == [(1, 4), (5, 7)]
    patched = course / "digests" / "parts" / Path(digest_file).stem / "p1-4.md"
    assert "freshly regenerated" in patched.read_text()
    [synthesis] = _synthesis_prompts(prov)
    assert patched.read_text() in synthesis.prompt


def test_a_shifted_file_is_one_whole_lecture_regenerate(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    _pdf_pages(course / "mega.pdf", ["One", "Two", "Three", "Four", "Five"])
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    _pdf_pages(course / "mega.pdf", ["One", "Two", "Inserted", "Three", "Four", "Five"])
    [item] = build_plan(git_repo, _settings()).pending
    assert item.shifted and item.suggested_ranges == [PageRange(1, 6)]
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [6]
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _parts_of(course) == [(1, 6)] and _blocks(course / digest_file) == [(1, 6)]
    assert _record_pages(course) == [(1, 6)]
    assert build_plan(git_repo, _settings()).pending == []


def test_a_source_with_two_old_lectures_extends_the_one_covering_the_highest_page(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3)]},
    )
    first, _ = _lecture_of(course)
    # An older app digested pages 4-6 of the same file into a lecture of its own.
    second = "digests/an-older-lecture.md"
    (course / second).write_text(f"<!-- arbor-pages:4-6 -->\n{GOOD_MD}<!-- /arbor-pages:4-6 -->\n")
    manifest = CourseManifest.load(course)
    manifest.record(
        _digest_record(
            source_path="Biology/a.pdf", source_hash=hash_file(course / "a.pdf"), page_count=6,
            start_page=4, end_page=6, digest_file=second,
        )
    )
    manifest.save()
    _commit_all(git_repo, "two lectures of one file")
    first_bytes = (course / first).read_bytes()
    make_pdf(course / "a.pdf", pages=8)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(7, 8)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["extend"]
    assert (course / first).read_bytes() == first_bytes
    assert _blocks(course / second) == [(4, 8)]
    assert _parts_of(course, second) == [(4, 6), (7, 8)]
    assert sorted(d.name for d in (course / "digests").glob("*.md")) == sorted(
        [Path(first).name, Path(second).name]
    )


def test_a_digest_edited_since_it_was_built_reseeds_its_parts_before_the_lecture_grows(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(5, 6)]},
    )
    digest_file, _ = _lecture_of(course)
    assert _parts_of(course) == [(1, 3), (5, 6)]
    path = course / digest_file
    path.write_text(path.read_text().replace("\n- a\n", "\n- my own hand edit\n"))
    _commit_all(git_repo, "a hand edit of the digest")
    make_pdf(course / "a.pdf", pages=8)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections={"Biology/a.pdf": [PageRange(7, 8)]}
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["extend"]
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == [digest_file]
    assert _parts_of(course) == [(1, 6), (7, 8)]
    assert _part_files(course, digest_file) == ["p1-6.md", "p7-8.md"]
    stem = course / "digests" / "parts" / Path(digest_file).stem
    assert "my own hand edit" in (stem / "p1-6.md").read_text()
    [synthesis] = _synthesis_prompts(prov)
    assert "my own hand edit" in synthesis.prompt


# -- the local flags: rebuild and replace_pending --


@pytest.mark.parametrize("replaced", [False, True], ids=["same-file", "replaced-file"])
def test_a_source_flagged_rebuild_drops_its_parts_and_builds_one_lecture_from_the_whole_file(
    git_repo: Path, make_pdf, replaced
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(5, 6)]},
    )
    digest_file, _ = _lecture_of(course)
    assert _part_files(course, digest_file) == ["p1-3.md", "p5-6.md"]
    if replaced:  # a different file under the same name: the content check says "different"
        make_pdf(course / "a.pdf", pages=6, text="Alpha")
    set_flag(git_repo, "Biology/a.pdf", "rebuild")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    [dropped] = _event(buf, "parts_dropped")
    assert (dropped["digest_file"], dropped["count"]) == (digest_file, 2)
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [6]  # the whole file
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _lecture_of(course)[0] == digest_file and _parts_of(course) == [(1, 6)]
    assert _part_files(course, digest_file) == ["p1-6.md"]
    assert _blocks(course / digest_file) == [(1, 6)]
    assert _record_pages(course) == [(1, 6)]
    assert read_flags(git_repo, "Biology/a.pdf").rebuild is False
    assert build_plan(git_repo, _settings()).pending == []
    assert _status(git_repo) == []


def test_a_source_flagged_replace_pending_is_left_alone_with_no_provider_call(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    set_flag(git_repo, "Biology/a.pdf", "replace_pending")
    prov = PromptMarkedFake(OTHER_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), _settings())

    assert (res.processed, res.failed) == (0, 0)
    assert prov.calls == []
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before


# -- a chunked file cut short, and a re-upload that merges while the source is deleted --


def test_a_50_page_pdf_cut_to_25_pages_is_synthesised_from_its_one_chunk_part(
    git_repo: Path, make_pdf
):
    settings = _chunk_settings(threshold=30, size=25)
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=50)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)
    digest_file, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [
        (1, 25, "chunk"), (26, 50, "chunk"),
    ]
    stem = course / "digests" / "parts" / Path(digest_file).stem
    kept = (stem / "p1-25.md").read_bytes()
    make_pdf(course / "mega.pdf", pages=25)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, settings, selections={"Biology/mega.pdf": []})

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["drop"]
    [synthesis] = prov.calls  # no page is digested again: one synthesis over the one chunk part
    assert BEGIN_PART in synthesis.prompt and "-----BEGIN PART 2-----" not in synthesis.prompt
    _, entry = _lecture_of(course)
    assert [(p["start"], p["end"], p["kind"]) for p in entry["parts"]] == [(1, 25, "chunk")]
    assert _part_files(course, digest_file) == ["p1-25.md"]
    assert (stem / "p1-25.md").read_bytes() == kept
    text = (course / digest_file).read_text()
    _passes_validate_digest(text, 1, 25)
    assert _blocks(course / digest_file) == [(1, 25)]
    assert entry["digest_sha"] == hash_file(course / digest_file)
    assert _record_pages(course) == [(1, 25)]
    assert build_plan(git_repo, settings).pending == []


def test_a_grown_reupload_merges_into_its_lecture_with_the_source_deleted_after_the_digest(
    git_repo: Path, make_pdf
):
    settings = dataclasses.replace(_settings(), delete_sources_after_digest=True)
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=3)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), settings)
    digest_file, _ = _lecture_of(course)
    assert not (course / "mega.pdf").exists()
    make_pdf(course / "mega.pdf", pages=5)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, settings)

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["extend"]
    assert not (course / "mega.pdf").exists()
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _parts_of(course) == [(1, 3), (4, 5)] and _blocks(course / digest_file) == [(1, 5)]
    assert _record_pages(course) == [(1, 3), (4, 5)]
    assert _status(git_repo) == []


def test_a_failed_build_after_a_regenerate_leaves_lecture_parts_and_manifest_byte_identical(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3), PageRange(5, 6)]},
    )
    make_pdf(course / "a.pdf", pages=6, text="Changed")
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    head = _git_out(git_repo, "rev-parse", "HEAD")

    class FailTheBuild(PromptMarkedFake):
        def run(self, request):
            if BEGIN_PART in request.prompt:
                self.calls.append(request)
                raise ProviderError("the build fell over")
            return super().run(request)

    em, buf = _emitter()
    res = run_update_unheld(
        git_repo, "m", FailTheBuild(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3)]},
    )

    assert _generate_actions(buf) == ["regenerate"]  # the action ran; the build after it failed
    assert res.processed == 0 and res.failed == 1
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head


def test_a_failed_extend_after_a_patch_leaves_lecture_parts_and_manifest_byte_identical(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "a.pdf", pages=8, text="Changed")  # page 2 edited, pages 7-8 new
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    head = _git_out(git_repo, "rev-parse", "HEAD")

    class FailTheExtend(PromptMarkedFake):
        def run(self, request):
            if "arbor-pages:7-8" in request.prompt:
                self.calls.append(request)
                raise ProviderError("the extend fell over")
            return super().run(request)

    em, buf = _emitter()
    res = run_update_unheld(
        git_repo, "m", FailTheExtend(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 2), PageRange(7, 8)]},
    )

    # The patch had already run on the staged part when the extend failed.
    assert _generate_actions(buf)[:2] == ["patch", "extend"]
    assert res.processed == 0 and res.failed == 1
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    assert _status(git_repo) == [" M Biology/a.pdf"]  # only the file the user changed


def test_a_plan_that_would_drop_every_part_fails_the_source_and_leaves_the_lecture_as_it_was(
    git_repo: Path, make_pdf, monkeypatch
):
    # Q84: a drop of everything can't come from a plan outside a rebuild; if one ever did, the
    # lecture is not emptied: the source fails and nothing moves.
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(8, 10)]},
    )
    digest_file, _ = _lecture_of(course)
    make_pdf(course / "a.pdf", pages=5)
    before = _tree_bytes(course / "digests")
    manifest_before = (course / "arbor-course.json").read_bytes()
    drop_all = DigestAction("drop", PageRange(8, 10), digest_file, (PageRange(8, 10),))
    monkeypatch.setattr("arbor_worker.pipeline.classify_digest_actions", lambda *a, **k: [drop_all])

    em, buf = _emitter()
    res = run_update_unheld(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    assert res.processed == 0 and res.failed == 1
    assert "no page of it can be kept" in res.outcomes[0].message
    assert _tree_bytes(course / "digests") == before
    assert (course / "arbor-course.json").read_bytes() == manifest_before


# -- coverage from the parts: a gap is an extend, never a second lecture --


def test_pages_between_two_parts_are_one_extend_and_never_a_second_lecture(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=12)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )
    digest_file, _ = _lecture_of(course)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections={"Biology/mega.pdf": [PageRange(4, 7)]}
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["extend"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [4]
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _parts_of(course) == [(1, 3), (4, 7), (8, 10)]
    assert _blocks(course / digest_file) == [(1, 10)]
    assert sorted(_record_pages(course)) == [(1, 3), (4, 7), (8, 10)]


def test_a_selection_around_an_existing_part_regenerates_it_and_extends_the_rest(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(4, 5)]},
    )
    digest_file, _ = _lecture_of(course)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 10)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate", "extend"]  # never a second `create`
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _parts_of(course) == [(1, 3), (4, 5), (6, 10)]
    assert _blocks(course / digest_file) == [(1, 10)]


def test_a_selection_over_a_lecture_part_keeps_a_hand_edit_of_a_part_the_selection_misses(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=12)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )
    digest_file, _ = _lecture_of(course)
    stem = course / "digests" / "parts" / Path(digest_file).stem
    edited = (stem / "p1-3.md").read_text() + "\nMY HAND EDIT of the first part.\n"
    (stem / "p1-3.md").write_text(edited)  # uncommitted: the owner's own change
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(4, 7)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert (stem / "p1-3.md").read_text() == edited  # not one byte moved
    [synthesis] = _synthesis_prompts(prov)
    assert "MY HAND EDIT of the first part." in synthesis.prompt
    assert _parts_of(course) == [(1, 3), (4, 7), (8, 10)]


# -- seeding: a lecture from before part notes keeps its work when a job is killed --


def test_a_lecture_with_no_entry_is_seeded_before_its_first_patch_is_saved_so_a_kill_leaves_it_owed(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    _as_an_older_app_left_it(git_repo, course)
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    make_pdf(course / "b.pdf", pages=2)

    class KillOnB(PromptMarkedFake):
        def run(self, request):
            if "b.pdf" in request.prompt:
                raise _Killed()
            return super().run(request)

    with pytest.raises(_Killed):
        run_update_unheld(
            git_repo, "m", KillOnB(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
            selections={"Biology/a.pdf": [PageRange(2, 2)], "Biology/b.pdf": [PageRange(1, 2)]},
        )

    # a.pdf was saved before the kill: its lecture has an entry and a part, and is owed a commit.
    assert "freshly regenerated" in (course / digest_file).read_text()
    assert _parts_of(course, digest_file) == [(1, 4)]
    assert _part_files(course, digest_file) == ["p1-4.md"]
    assert any(digest_file in line for line in _status(git_repo))

    res = run_update_unheld(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

    assert res.failed == 0 and res.commit is not None
    assert _status(git_repo) == []
    shown = _git_out(git_repo, "show", f"HEAD:Biology/{digest_file}")
    assert "freshly regenerated" in shown
    committed = json.loads(_git_out(git_repo, "show", "HEAD:Biology/arbor-course.json"))
    assert [(p["start"], p["end"]) for p in committed["lectures"][digest_file]["parts"]] == [(1, 4)]
    stem = Path(digest_file).stem
    assert _git_out(git_repo, "show", f"HEAD:Biology/digests/parts/{stem}/p1-4.md")


# -- a regenerate of a multi-run lecture reads only its stored runs --


def test_a_regenerate_of_a_multi_run_lecture_never_digests_the_pages_between_its_runs(
    git_repo: Path
):
    course = git_repo / "Biology"
    course.mkdir()
    texts = [f"Slide {n}" for n in range(1, 11)]
    _pdf_pages(course / "x.pdf", texts)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/x.pdf": [PageRange(1, 3), PageRange(8, 10)]},
    )
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text(GOOD_MD + "\nMy hand-written notes.\n")
    _commit_all(git_repo, "a hand edit that dropped the page markers")
    _pdf_pages(course / "x.pdf", [texts[0], "New 2", *texts[2:]])  # slide 2 changed
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(
        git_repo, "m", prov, EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/x.pdf": [PageRange(2, 2)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert sorted(len(c.image_paths) for c in prov.calls if c.image_paths) == [3, 3]
    assert _parts_of(course) == [(1, 3), (8, 10)]
    digested = [i + 1 for i, f in enumerate(_manifest(course)["sources"]["Biology/x.pdf"]["page_fingerprints"]) if f]
    assert digested == [1, 2, 3, 8, 9, 10]


# -- a docx or a text deck patched through its part is prompted with the windowed text only --


def test_a_patched_docx_is_prompted_with_its_own_block_text_only(git_repo: Path):
    course = git_repo / "Biology"
    course.mkdir()
    make_docx(course / "notes.docx", _PARAS)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/notes.docx": [PageRange(1, 2), PageRange(4, 5)]},
    )
    edited = [*_PARAS[:4], "Paragraph number 5 was rewritten completely."]
    make_docx(course / "notes.docx", edited)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(), selections={"Biology/notes.docx": [PageRange(5, 5)]}
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["patch"]
    texts = [_source_text(c.prompt).strip() for c in prov.calls if "BEGIN SOURCE TEXT" in c.prompt]
    assert texts == ["\n\n".join(edited[3:5])]  # the part 4-5, never the first two paragraphs
    assert _parts_of(course) == [(1, 2), (4, 5)]
    digest_file, _ = _lecture_of(course)
    assert _blocks(course / digest_file) == [(1, 5)]


def test_a_patched_text_deck_is_prompted_with_its_own_block_text_only(
    git_repo: Path, make_pptx, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pptx(course / "deck.pptx", _SLIDES)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(1, 2), PageRange(3, 4)]},
    )
    edited = [*_SLIDES[:3], _SLIDES[3].replace("subject", "matter")]
    make_pptx(course / "deck.pptx", edited)
    _no_slide_rendering(monkeypatch)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(), selections={"Biology/deck.pptx": [PageRange(4, 4)]}
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["patch"]
    texts = [_source_text(c.prompt) for c in prov.calls if "BEGIN SOURCE TEXT" in c.prompt]
    assert len(texts) == 1
    assert edited[2].strip() in texts[0] and edited[3].strip() in texts[0]
    assert edited[0].strip() not in texts[0] and edited[1].strip() not in texts[0]


# -- P6 fix round 1: a delete-only job ends its source, a cut of a partly digested file --


def _each_started_source_ends(buf: io.StringIO) -> list[tuple[str, str]]:
    """The source events in order; every `source_started` is followed by its done or failed."""
    seen: list[tuple[str, str]] = []
    open_source: str | None = None
    for e in parse_lines(buf.getvalue()):
        if e["type"] == "source_started":
            assert open_source is None, f"{open_source} started and never ended"
            open_source = e["source"]
        elif e["type"] in ("source_done", "source_failed"):
            assert open_source == e["source"], f"{e['type']} for {e['source']}, open: {open_source}"
            open_source = None
        else:
            continue
        seen.append((e["type"], e["source"]))
    assert open_source is None, f"{open_source} started and never ended"
    return seen


def _a_10_page_file_digested_on_pages_1_to_8(git_repo: Path, make_pdf) -> Path:
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 8)]},
    )
    return course


def test_a_cut_of_only_never_digested_pages_ends_its_source_in_one_job_with_no_render_or_call(
    git_repo: Path, make_pdf, monkeypatch
):
    course = _a_10_page_file_digested_on_pages_1_to_8(git_repo, make_pdf)
    digest_file, entry = _lecture_of(course)
    lecture_before = _tree_bytes(course / "digests")
    make_pdf(course / "mega.pdf", pages=8)
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.alignment_status, pending.suggested_ranges) == ("changed", [])
    monkeypatch.setattr(
        "arbor_worker.pipeline.prepare_source",
        lambda *a, **k: pytest.fail("a job with nothing to digest must not render the file"),
    )
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and _generate_actions(buf) == []
    assert _each_started_source_ends(buf) == [
        ("source_started", "Biology/mega.pdf"), ("source_done", "Biology/mega.pdf"),
    ]
    # Q87: the source is current with the new hash and page count, after this one job.
    new_hash = hash_file(course / "mega.pdf")
    manifest = _manifest(course)
    assert [(r["source_hash"], r["page_count"]) for r in manifest["records"]] == [(new_hash, 8)]
    assert (manifest["sources"]["Biology/mega.pdf"]["source_hash"], manifest["sources"]["Biology/mega.pdf"]["page_count"]) == (new_hash, 8)
    assert len(manifest["sources"]["Biology/mega.pdf"]["page_fingerprints"]) == 8
    assert build_plan(git_repo, _settings()).pending == []
    # The lecture, its parts and its notebook were not touched, and the job is committed.
    assert _tree_bytes(course / "digests") == lecture_before
    assert _lecture_of(course) == (digest_file, entry)
    assert _status(git_repo) == []
    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())
    assert "nothing_to_process" in _event_types(buf) and _each_started_source_ends(buf) == []


def test_a_cut_that_only_drops_a_part_ends_its_source_in_one_job_with_balanced_events(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 4), PageRange(5, 5)]},
    )
    make_pdf(course / "mega.pdf", pages=4)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _each_started_source_ends(buf) == [
        ("source_started", "Biology/mega.pdf"), ("source_done", "Biology/mega.pdf"),
    ]
    assert [(r["source_hash"], r["page_count"]) for r in _manifest(course)["records"]] == [
        (hash_file(course / "mega.pdf"), 4)
    ]
    assert build_plan(git_repo, _settings()).pending == []
    assert _status(git_repo) == []


def test_a_cut_to_a_page_nobody_digested_digests_no_unchanged_page_and_adds_no_page(
    git_repo: Path, make_pdf, monkeypatch
):
    course = _a_10_page_file_digested_on_pages_1_to_8(git_repo, make_pdf)
    digest_file, entry = _lecture_of(course)
    lecture_before = _tree_bytes(course / "digests")
    make_pdf(course / "mega.pdf", pages=9)
    monkeypatch.setattr(
        "arbor_worker.pipeline.prepare_source",
        lambda *a, **k: pytest.fail("a cut with nothing to digest must not render the file"),
    )
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())  # no selection

    # Pages 1-8 are as they were and page 9 was never chosen: no provider call at all.
    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and _generate_actions(buf) == []
    assert _tree_bytes(course / "digests") == lecture_before
    assert _lecture_of(course) == (digest_file, entry) and _parts_of(course) == [(1, 8)]
    assert [(r["start_page"], r["end_page"], r["page_count"]) for r in _manifest(course)["records"]] == [(1, 8, 9)]
    # Page 9 is offered like any page nobody digested (it is not part of the cut), not digested.
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.suggested_ranges, pending.content_status) == ([PageRange(9, 9)], "same")
    assert _status(git_repo) == []


def test_a_cut_of_a_file_digested_on_its_first_pages_only_is_a_pure_cut_with_no_call(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(1, 3)]},
    )
    lecture_before = _tree_bytes(course / "digests")
    make_pdf(course / "mega.pdf", pages=5)
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.alignment_status, pending.suggested_ranges) == ("changed", [])
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and _generate_actions(buf) == []
    assert _tree_bytes(course / "digests") == lecture_before
    assert [(r["start_page"], r["end_page"], r["page_count"]) for r in _manifest(course)["records"]] == [(1, 3, 5)]
    [pending] = build_plan(git_repo, _settings()).pending
    assert pending.suggested_ranges == [PageRange(4, 5)]


def test_a_cut_through_a_digested_part_of_a_partly_digested_file_digests_only_that_part(
    git_repo: Path, make_pdf
):
    course = _a_10_page_file_digested_on_pages_1_to_8(git_repo, make_pdf)
    make_pdf(course / "mega.pdf", pages=6)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [6]
    assert _parts_of(course) == [(1, 6)]
    assert build_plan(git_repo, _settings()).pending == []


# -- an old lecture with a block too short to be a part note grows and is cut like any lecture --

_SHORT_TAIL = "short"


def _a_6_page_lecture_whose_last_block_is_too_short(git_repo: Path, make_pdf) -> tuple[Path, str]:
    """An older app's lecture: no `lectures` entry, no part notes, a digest of two touching
    blocks (1-5 and 6-6) of which the second is too short to be a part note (a hand edit)."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 6)]},
    )
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text(
        f"<!-- arbor-pages:1-5 -->\n{GOOD_MD}<!-- /arbor-pages:1-5 -->\n"
        f"<!-- arbor-pages:6-6 -->\n{_SHORT_TAIL}\n<!-- /arbor-pages:6-6 -->\n"
    )
    _as_an_older_app_left_it(git_repo, course)
    return course, digest_file


def test_an_old_lecture_with_a_block_too_short_to_be_a_part_note_grows_by_extending(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_whose_last_block_is_too_short(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=8)
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _event(buf, "source_failed") == []
    assert _generate_actions(buf) == ["extend"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [2]  # the tail only
    # Nothing is lost: the whole old digest, short block included, is the lecture's first part
    # and goes to the synthesis with the new pages.
    [synthesis] = _synthesis_prompts(prov)
    assert _SHORT_TAIL in synthesis.prompt and "This overview is definitely long enough" in synthesis.prompt
    assert _parts_of(course) == [(1, 6), (7, 8)]
    assert _blocks(course / digest_file) == [(1, 8)]
    assert _record_pages(course) == [(1, 6), (7, 8)]
    assert build_plan(git_repo, _settings()).pending == []


def test_an_old_lecture_with_a_block_too_short_to_be_a_part_note_is_cut_like_any_lecture(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_whose_last_block_is_too_short(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=5)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [5]
    assert _parts_of(course) == [(1, 5)] and _blocks(course / digest_file) == [(1, 5)]
    assert _record_pages(course) == [(1, 5)]
    assert build_plan(git_repo, _settings()).pending == []


def _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo: Path, make_pdf) -> tuple[Path, str]:
    """Blocks 1-4 and 6-6 of a 6-page file, the second too short to be a part note, page 5 in none."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 6)]},
    )
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text(
        f"<!-- arbor-pages:1-4 -->\n{GOOD_MD}<!-- /arbor-pages:1-4 -->\n"
        f"<!-- arbor-pages:6-6 -->\n{_SHORT_TAIL}\n<!-- /arbor-pages:6-6 -->\n"
    )
    _as_an_older_app_left_it(git_repo, course)
    return course, digest_file


def test_an_old_lecture_with_a_short_block_and_a_gap_beside_it_is_regenerated_whole_on_an_extend(
    git_repo: Path, make_pdf
):
    # Q187, Q194, Q201: this used to fail the source, naming Replace.
    course, digest_file = _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=8)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _event(buf, "source_failed") == []
    assert _generate_actions(buf) == ["regenerate"]
    # The pages its records name (1-6) and the new ones (7-8), at its own digest path.
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [6, 2]
    assert [d.name for d in (course / "digests").glob("*.md")] == [Path(digest_file).name]
    assert _blocks(course / digest_file) == [(1, 8)]
    assert _parts_of(course) == [(1, 6), (7, 8)]
    assert _record_pages(course) == [(1, 6), (7, 8)]
    assert build_plan(git_repo, _settings()).pending == []


def test_an_old_lecture_with_a_short_block_and_a_gap_beside_it_is_regenerated_whole_on_a_cut(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=3)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [3]
    assert _blocks(course / digest_file) == [(1, 3)] and _parts_of(course) == [(1, 3)]
    assert _record_pages(course) == [(1, 3)]


def test_a_patch_and_an_extend_of_a_lecture_that_cannot_be_stored_are_one_regenerate(
    git_repo: Path, make_pdf
):
    # Q217: the patch is folded into the one whole regenerate.
    course, digest_file = _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=8, text="Changed")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(),
        selections={"Biology/a.pdf": [PageRange(2, 2), PageRange(7, 8)]},
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [6, 2]
    assert _blocks(course / digest_file) == [(1, 8)]


def test_a_patch_of_a_lecture_that_cannot_be_stored_rewrites_it_where_it_is(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=6, text="Changed")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(), selections={"Biology/a.pdf": [PageRange(2, 2)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [4]  # block 1-4 only
    text = (course / digest_file).read_text()
    assert "freshly regenerated" in text and _SHORT_TAIL in text  # block 1-4 new, block 6-6 kept
    assert _blocks(course / digest_file) == [(1, 4), (6, 6)]


# -- P6 fix round 2: a change to a partly digested file digests only what the plan suggests (F78) --

_PAGES_10 = [f"Page {name} has its own distinct text" for name in "ABCDEFGHIJ"]
_PAGES_12 = _PAGES_10 + ["Page K has its own distinct text", "Page L has its own distinct text"]


def _a_10_page_file_digested_on_pages(git_repo: Path, first: int, last: int) -> Path:
    course = git_repo / "Biology"
    course.mkdir()
    _pdf_pages(course / "a.pdf", _PAGES_10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(first, last)]},
    )
    return course


def test_a_pure_append_to_a_file_digested_on_its_first_pages_extends_and_leaves_them_alone(
    git_repo: Path,
):
    course = _a_10_page_file_digested_on_pages(git_repo, 1, 3)
    digest_file, _ = _lecture_of(course)
    part_1_3 = course / "digests" / "parts" / Path(digest_file).stem / "p1-3.md"
    before = part_1_3.read_bytes()
    _pdf_pages(course / "a.pdf", _PAGES_12)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    # Only the two new pages are digested: not the stored part, not the pages nobody chose.
    assert _generate_actions(buf) == ["extend"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [2]
    assert _parts_of(course) == [(1, 3), (11, 12)]
    assert part_1_3.read_bytes() == before
    # Pages 4-10 stay what they were: undigested, and offered as ever.
    [pending] = build_plan(git_repo, _settings()).pending
    assert pending.suggested_ranges == [PageRange(4, 10)]


def test_an_edit_of_a_digested_page_of_a_partly_digested_file_patches_the_part_holding_it(
    git_repo: Path,
):
    course = _a_10_page_file_digested_on_pages(git_repo, 1, 8)
    edited = list(_PAGES_10)
    edited[1] = "Page B was rewritten completely"
    _pdf_pages(course / "a.pdf", edited)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    # The same as for a fully digested file: one patch of the part holding page 2, no
    # regenerate of unchanged parts, and no page of 9-10, which nobody digested.
    assert _generate_actions(buf) == ["patch"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [8]
    assert _parts_of(course) == [(1, 8)]
    assert "freshly regenerated" in "".join(
        p.read_text() for p in (course / "digests" / "parts").rglob("p1-8.md")
    )


def test_an_edit_and_an_append_to_a_partly_digested_file_patch_and_extend(git_repo: Path):
    course = _a_10_page_file_digested_on_pages(git_repo, 1, 8)
    grown = list(_PAGES_12)
    grown[1] = "Page B was rewritten completely"
    _pdf_pages(course / "a.pdf", grown)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch", "extend"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [8, 2]
    assert _parts_of(course) == [(1, 8), (11, 12)]
    assert build_plan(git_repo, _settings()).pending[0].suggested_ranges == [PageRange(9, 10)]


def test_a_grown_file_digested_on_part_of_its_pages_is_never_a_whole_file_regenerate(
    git_repo: Path,
):
    course = _a_10_page_file_digested_on_pages(git_repo, 1, 3)
    _pdf_pages(course / "a.pdf", _PAGES_12)
    [pending] = build_plan(git_repo, _settings()).pending

    assert (pending.alignment_status, pending.shifted) == ("clean_append", False)
    assert pending.suggested_ranges == [PageRange(11, 12)]


# -- P6 fix round 2: a re-saved file whose pages all match is settled, not regenerated (F80) --


def _resaved_with_new_metadata(pdf: Path, title: str = "re-exported") -> None:
    import fitz

    with fitz.open(str(pdf)) as doc:
        doc.set_metadata({"title": title})
        doc.save(str(pdf.with_name("resaved.tmp")))
    pdf.with_name("resaved.tmp").replace(pdf)


def test_a_resaved_file_whose_pages_all_match_is_settled_with_no_render_or_call(
    git_repo: Path, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    _pdf_pages(course / "a.pdf", _PAGES_10)
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 10)]},
    )
    lecture_before = _tree_bytes(course / "digests")
    entry_before = _lecture_of(course)
    _resaved_with_new_metadata(course / "a.pdf")
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.alignment_status, pending.suggested_ranges) == ("identical", [])
    monkeypatch.setattr(
        "arbor_worker.pipeline.prepare_source",
        lambda *a, **k: pytest.fail("a re-saved file with nothing to digest must not be rendered"),
    )
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and _generate_actions(buf) == []
    assert _each_started_source_ends(buf) == [
        ("source_started", "Biology/a.pdf"), ("source_done", "Biology/a.pdf"),
    ]
    # The lecture, its parts and its records' pages are as they were; the new file is stamped.
    assert _tree_bytes(course / "digests") == lecture_before
    assert _lecture_of(course) == entry_before
    new_hash = hash_file(course / "a.pdf")
    manifest = _manifest(course)
    assert [(r["source_hash"], r["page_count"]) for r in manifest["records"]] == [(new_hash, 10)]
    assert manifest["sources"]["Biology/a.pdf"]["source_hash"] == new_hash
    assert build_plan(git_repo, _settings()).pending == []
    assert _status(git_repo) == []


def test_a_resaved_partly_digested_file_is_settled_and_still_offers_the_undigested_pages(
    git_repo: Path,
):
    course = _a_10_page_file_digested_on_pages(git_repo, 1, 3)
    lecture_before = _tree_bytes(course / "digests")
    _resaved_with_new_metadata(course / "a.pdf")
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and _generate_actions(buf) == []
    assert _tree_bytes(course / "digests") == lecture_before
    [pending] = build_plan(git_repo, _settings()).pending
    assert (pending.content_status, pending.suggested_ranges) == ("same", [PageRange(4, 10)])


# -- P6 fix round 2: a lecture with a short block touching the others keeps its hand text (F79) --

_HAND_TITLE = "# My hand title"
_HAND_NOTE = "A note the student wrote above the blocks."
_KEEPME = "short hand note KEEPME"


def _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(
    git_repo: Path, make_pdf
) -> tuple[Path, str]:
    """An older app's lecture a student edited: a title and a note above two touching blocks,
    1-5 and 6-6, of which the second is too short to be a part note. No `lectures` entry."""
    course = git_repo / "Biology"
    course.mkdir()
    _pdf_pages(course / "a.pdf", _PAGES_10[:6])
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 6)]},
    )
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text(
        f"{_HAND_TITLE}\n\n{_HAND_NOTE}\n\n"
        f"<!-- arbor-pages:1-5 -->\n{GOOD_MD}<!-- /arbor-pages:1-5 -->\n"
        f"<!-- arbor-pages:6-6 -->\n{_KEEPME}\n<!-- /arbor-pages:6-6 -->\n"
    )
    _as_an_older_app_left_it(git_repo, course)
    return course, digest_file


def _the_one_part(course: Path, digest_file: str) -> str:
    return (course / "digests" / "parts" / Path(digest_file).stem / "p1-6.md").read_text()


def test_a_patch_of_a_lecture_with_a_short_block_touching_the_others_keeps_the_short_block_and_note(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(git_repo, make_pdf)
    edited = list(_PAGES_10[:6])
    edited[2] = "Page C was rewritten completely"
    _pdf_pages(course / "a.pdf", edited)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections={"Biology/a.pdf": [PageRange(3, 3)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _event(buf, "source_failed") == []
    assert _generate_actions(buf) == ["patch"]
    # Only the block holding page 3 is digested again (pages 1-5), not the short block beside it.
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [5]
    # What the selection never touched is still in the part: the short block and the note.
    part = _the_one_part(course, digest_file)
    assert _KEEPME in part and _HAND_NOTE in part and _HAND_TITLE in part
    assert "freshly regenerated" in part  # block 1-5 is the new one
    assert "This overview is definitely long enough" not in part
    assert _parts_of(course, digest_file) == [(1, 6)]
    # The digest is built from that part: the synthesis was given all of it.
    [synthesis] = _synthesis_prompts(prov)
    assert _KEEPME in synthesis.prompt and _HAND_NOTE in synthesis.prompt
    _passes_validate_digest((course / digest_file).read_text(), 1, 6)
    assert build_plan(git_repo, _settings()).pending == []


def test_a_lecture_with_a_short_block_touching_the_others_grows_after_a_patch(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(git_repo, make_pdf)
    edited = list(_PAGES_10[:6])
    edited[2] = "Page C was rewritten completely"
    _pdf_pages(course / "a.pdf", edited)
    run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(3, 3)]},
    )
    _pdf_pages(course / "a.pdf", edited + _PAGES_10[6:8])
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["extend"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [2]
    assert _parts_of(course, digest_file) == [(1, 6), (7, 8)]
    assert _KEEPME in _the_one_part(course, digest_file)
    [synthesis] = _synthesis_prompts(prov)
    assert _KEEPME in synthesis.prompt and _HAND_NOTE in synthesis.prompt
    _passes_validate_digest((course / digest_file).read_text(), 1, 8)


def test_a_lecture_with_a_short_block_touching_the_others_is_cut_after_a_patch(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(git_repo, make_pdf)
    edited = list(_PAGES_10[:6])
    edited[2] = "Page C was rewritten completely"
    _pdf_pages(course / "a.pdf", edited)
    run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/a.pdf": [PageRange(3, 3)]},
    )
    _pdf_pages(course / "a.pdf", edited[:4])
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [4]
    assert _parts_of(course, digest_file) == [(1, 4)]
    _passes_validate_digest((course / digest_file).read_text(), 1, 4)
    assert build_plan(git_repo, _settings()).pending == []


def test_a_lecture_with_a_short_block_touching_the_others_grows_with_every_text_in_its_first_part(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(git_repo, make_pdf)
    _pdf_pages(course / "a.pdf", _PAGES_10[:8])
    prov = PromptMarkedFake(OTHER_MD)

    res = run_update(git_repo, "m", prov, _emitter()[0], _settings())

    assert (res.processed, res.failed) == (1, 0)
    # The part is the digest as the student left it: title, note, both blocks.
    part = _the_one_part(course, digest_file)
    assert _HAND_TITLE in part and _HAND_NOTE in part and _KEEPME in part
    assert [(s.page_range.start, s.page_range.end) for s in parse_page_markers(part).spans] == [(1, 5), (6, 6)]
    [synthesis] = _synthesis_prompts(prov)
    assert _KEEPME in synthesis.prompt and _HAND_NOTE in synthesis.prompt


def test_a_patch_of_the_short_block_itself_rewrites_that_block_and_keeps_the_rest(
    git_repo: Path, make_pdf
):
    course, digest_file = _a_6_page_lecture_with_a_hand_note_and_a_short_last_block(git_repo, make_pdf)
    edited = list(_PAGES_10[:6])
    edited[5] = "Page F was rewritten completely"
    _pdf_pages(course / "a.pdf", edited)
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, _settings(), selections={"Biology/a.pdf": [PageRange(6, 6)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [1]  # page 6 alone
    part = _the_one_part(course, digest_file)
    assert _KEEPME not in part and "freshly regenerated" in part
    assert _HAND_NOTE in part and "This overview is definitely long enough" in part  # block 1-5


# -- rev 2: one file that holds more than one lecture (D6, D11, D13, I1) --
#
# The fixture writes what an older app left: records, digests and fingerprints, no part notes.

import re  # noqa: E402

from multi_lecture_fixture import build_multi_lecture_library, marked  # noqa: E402

from arbor_worker.source_flags import read_all  # noqa: E402


def _the_file_is_cut_and_committed(git_repo: Path, lectures, cut: int):
    lib = build_multi_lecture_library(git_repo, lectures)
    lib.cut(cut)
    lib.commit("the file is cut")
    return lib


def _stored_as_parts(lib, index: int) -> None:
    """Give lecture `index` its part notes, as an earlier job of the new app would have."""
    manifest = lib.manifest()
    digest = lib.digest_files[index]
    staged = StagedParts(lib.course, digest, manifest)
    staged.seed_from_digest()
    staged.commit(manifest, hash_file(lib.course / digest))
    manifest.save()
    staged.finish()
    lib.commit("parts stored")


def test_a_cut_that_leaves_the_last_lecture_no_page_keeps_it_and_only_stamps_the_file(
    git_repo: Path,
):
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 18), (19, 20)], 18)
    digests_before = _tree_bytes(lib.course / "digests")
    records_before = lib.records()
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == []
    assert _tree_bytes(lib.course / "digests") == digests_before  # digests and no part files
    assert _event(buf, "parts_dropped") == [] and _event(buf, "parts_reseeded") == []
    # D13's stamp: the new hash and page count on the source's latest record and nowhere else.
    stamped = [dict(r) for r in records_before]
    stamped[-1].update(source_hash=hash_file(lib.source), page_count=18)
    assert lib.records() == stamped
    entry = lib.manifest().get_source(lib.source_rel)
    assert (entry.source_hash, entry.page_count) == (hash_file(lib.source), 18)
    assert build_plan(git_repo, lib.settings).pending == []


def test_a_rebuild_of_a_cut_file_regenerates_the_lecture_with_pages_and_keeps_the_other(
    git_repo: Path,
):
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 5), (6, 8)], 5)
    set_flag(git_repo, lib.source_rel, "rebuild")
    second = (lib.course / lib.digest_files[1]).read_bytes()
    second_record = lib.records()[1]
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [5]
    first = lib.course / lib.digest_files[0]
    assert _blocks(first) == [(1, 5)] and "freshly regenerated" in first.read_text()
    assert (lib.course / lib.digest_files[1]).read_bytes() == second
    assert second_record in lib.records()  # not even its stamp: the regenerate is the latest record
    assert read_all(git_repo).get(lib.source_rel) is None  # the flag is cleared
    assert build_plan(git_repo, lib.settings).pending == []
    assert (_event(buf, "parts_dropped"), _event(buf, "parts_reseeded")) == ([], [])


def test_pages_no_lecture_holds_are_one_create_when_every_lecture_is_kept(git_repo: Path):
    lib = _the_file_is_cut_and_committed(git_repo, [(11, 14), (15, 20)], 10)
    before = _tree_bytes(lib.course / "digests")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, lib.settings, selections={lib.source_rel: [PageRange(1, 10)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["create"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [10]
    after = _tree_bytes(lib.course / "digests")
    new_digests = sorted(n for n in set(after) - set(before) if "/" not in n)
    assert len(new_digests) == 1 and re.fullmatch(r"\d{4}-\d{2}-\d{2}(-\d+)?\.md", new_digests[0])
    assert all(after[name] == data for name, data in before.items())  # the kept lectures: untouched
    assert sorted(_record_pages(lib.course)) == [(1, 10), (11, 14), (15, 20)]


def test_new_pages_extend_the_lecture_with_a_page_left_and_not_a_kept_one(git_repo: Path):
    # Lecture 2 holds pages 16-20, past the new end 14: it is kept. Lecture 1 has pages left.
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 10), (16, 20)], 14)
    kept = (lib.course / lib.digest_files[1]).read_bytes()
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, lib.settings, selections={lib.source_rel: [PageRange(11, 14)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["extend"]
    first = lib.course / lib.digest_files[0]
    assert _blocks(first) == [(1, 14)]
    assert _parts_of(lib.course, lib.digest_files[0]) == [(1, 10), (11, 14)]
    assert (lib.course / lib.digest_files[1]).read_bytes() == kept
    assert not (lib.course / "digests" / "parts" / Path(lib.digest_files[1]).stem).exists()


def test_a_job_with_nothing_to_digest_or_drop_keeps_its_source_with_delete_after_digest_on(
    git_repo: Path,
):
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 18), (19, 20)], 18)
    settings = dataclasses.replace(lib.settings, delete_sources_after_digest=True)
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), settings)

    assert (res.processed, res.failed) == (1, 0)
    assert prov.calls == [] and lib.source.is_file()


def test_a_job_with_a_drop_deletes_its_source_with_delete_after_digest_on(git_repo: Path):
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 5), [(6, 8), (9, 10)]], 8)
    settings = dataclasses.replace(lib.settings, delete_sources_after_digest=True)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["drop"]
    assert not lib.source.exists()


def test_a_lecture_with_no_parts_is_seeded_before_a_cut_and_the_first_seed_emits_nothing(
    git_repo: Path,
):
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 5), [(6, 8), (9, 10)]], 8)
    em, buf = _emitter()

    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, lib.settings)

    # Seeded as its two blocks, then the one past the new end dropped: the drop is the only event.
    assert _parts_of(lib.course, lib.digest_files[1]) == [(6, 8)]
    assert [e["count"] for e in _event(buf, "parts_dropped")] == [1]
    assert _event(buf, "parts_reseeded") == []
    assert _blocks(lib.course / lib.digest_files[1]) == [(6, 8)]
    assert not (lib.course / "digests" / "parts" / Path(lib.digest_files[0]).stem).exists()


def test_a_rebuild_is_never_seeded_so_it_drops_nothing_for_a_lecture_with_no_parts(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    set_flag(git_repo, lib.source_rel, "rebuild")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate", "regenerate"]
    assert (_event(buf, "parts_dropped"), _event(buf, "parts_reseeded")) == ([], [])
    assert [_parts_of(lib.course, d) for d in lib.digest_files] == [[(1, 5)], [(6, 8)]]
    assert read_all(git_repo).get(lib.source_rel) is None


def test_a_rebuild_drops_the_parts_a_lecture_has_and_says_how_many(git_repo: Path):
    lib = build_multi_lecture_library(git_repo, [(1, 5), [(6, 7), (8, 8)]])
    _stored_as_parts(lib, 1)
    set_flag(git_repo, lib.source_rel, "rebuild")
    em, buf = _emitter()

    run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert [(e["digest_file"], e["count"]) for e in _event(buf, "parts_dropped")] == [
        (lib.digest_files[1], 2)
    ]
    assert _parts_of(lib.course, lib.digest_files[1]) == [(6, 7), (8, 8)]  # its own two runs again


def test_a_failure_in_the_second_lecture_of_a_rebuild_leaves_every_lecture_as_it_was(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    set_flag(git_repo, lib.source_rel, "rebuild")
    before = _tree_bytes(lib.course)
    head = _git_out(git_repo, "rev-parse", "HEAD")

    class FailOnTheSecondLecture(PromptMarkedFake):
        def run(self, request):
            if "arbor-pages:6-8" in request.prompt:
                self.calls.append(request)
                raise ProviderError("provider fell over on the second lecture")
            return super().run(request)

    em, buf = _emitter()
    res = run_update(git_repo, "m", FailOnTheSecondLecture(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (0, 1)
    assert _generate_actions(buf) == ["regenerate", "regenerate"]  # the first one did run
    assert _tree_bytes(lib.course) == before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head
    [failed] = _event(buf, "source_failed")
    assert failed["source"] == lib.source_rel and "second lecture" in failed["message"]
    assert read_all(git_repo)[lib.source_rel].rebuild is True


def test_a_lecture_whose_digest_is_gone_is_regenerated_whole_over_its_pages_and_the_new_ones(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(3, 6)])
    (lib.course / lib.digest_files[0]).unlink()
    lib.grow(10)
    lib.commit("the digest is deleted and the file grew")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, lib.settings, selections={lib.source_rel: [PageRange(9, 10)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    digest = lib.course / lib.digest_files[0]  # back at the path the records name
    assert digest.is_file() and [d.name for d in (lib.course / "digests").glob("*.md")] == [digest.name]
    assert sorted(_record_pages(lib.course)) == [(3, 6), (9, 10)]
    assert _blocks(digest) == [(3, 10)]  # one block over the lecture's pages, as a build writes it


def test_a_gone_digest_is_regenerated_over_the_pages_selected_before_its_records_too(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(5, 8)])
    (lib.course / lib.digest_files[0]).unlink()
    lib.commit("the digest is deleted")

    run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), lib.settings,
        selections={lib.source_rel: [PageRange(1, 2)]},
    )

    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 8)]


def test_a_gone_digest_beside_one_that_has_its_file_is_removed_with_its_records_and_parts(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    _stored_as_parts(lib, 1)
    gone = lib.digest_files[1]
    parts_folder = lib.course / "digests" / "parts" / Path(gone).stem
    assert parts_folder.is_dir()
    (lib.course / gone).unlink()
    lib.grow(10)
    lib.commit("the second lecture's file is deleted and the file grew")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, lib.settings, selections={lib.source_rel: [PageRange(9, 10)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["extend"]  # the lecture that is there, never the gone one
    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 10)]
    assert not (lib.course / gone).exists() and not parts_folder.exists()
    assert gone not in lib.manifest().lectures()
    assert sorted(_record_pages(lib.course)) == [(1, 5), (9, 10)]
    assert _git_out(git_repo, "status", "--porcelain") == ""  # the removal is in the job's commit
    assert _event(buf, "parts_dropped") == []  # nothing is shown for a lecture the user deleted


def test_a_rebuild_with_one_lecture_on_disk_gives_it_the_whole_file_at_its_recorded_path(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    (lib.course / lib.digest_files[1]).unlink()
    set_flag(git_repo, lib.source_rel, "rebuild")
    lib.commit("the second lecture's file is deleted")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert [len(c.image_paths) for c in prov.calls if c.image_paths] == [8]
    assert [d.name for d in (lib.course / "digests").glob("*.md")] == [Path(lib.digest_files[0]).name]
    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 8)]
    assert _record_pages(lib.course) == [(1, 8)]
    assert read_all(git_repo).get(lib.source_rel) is None


def test_a_rebuild_with_no_digest_file_on_disk_gives_the_whole_file_to_the_first_record(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    for digest in lib.digest_files:
        (lib.course / digest).unlink()
    set_flag(git_repo, lib.source_rel, "rebuild")
    lib.commit("both files are deleted")

    res = run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), lib.settings
    )

    assert (res.processed, res.failed) == (1, 0)
    assert [d.name for d in (lib.course / "digests").glob("*.md")] == [Path(lib.digest_files[0]).name]
    assert _record_pages(lib.course) == [(1, 8)]


def test_a_rebuild_of_two_lectures_extends_the_highest_one_and_leaves_a_gap_for_the_next_review(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (7, 8)], pages=10)
    set_flag(git_repo, lib.source_rel, "rebuild")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate", "regenerate", "extend"]
    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 5)]
    assert _blocks(lib.course / lib.digest_files[1]) == [(7, 10)]
    assert [p.suggested_ranges for p in build_plan(git_repo, lib.settings).pending] == [
        [PageRange(6, 6)]
    ]  # page 6 was in no lecture: it is offered again


def _a_lecture_with_a_short_block_beside_another(git_repo: Path):
    """Lecture 1 holds pages 1-3 and 9-10, the last block too short to be a part note, with the
    pages between them in lecture 2: an older app's digest the new app can't store as parts."""
    lib = build_multi_lecture_library(git_repo, [[(1, 3), (9, 10)], (4, 8)])
    (lib.course / lib.digest_files[0]).write_text(
        marked(1, 3) + "<!-- arbor-pages:9-10 -->\nshort\n<!-- /arbor-pages:9-10 -->\n"
    )
    return lib


def test_an_extend_of_a_lecture_that_cannot_be_stored_regenerates_it_whole_beside_another(
    git_repo: Path,
):
    lib = _a_lecture_with_a_short_block_beside_another(git_repo)
    lib.grow(12)
    lib.commit("the file grew")
    other = (lib.course / lib.digest_files[1]).read_bytes()
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", prov, em, lib.settings, selections={lib.source_rel: [PageRange(11, 12)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert sorted(_record_pages(lib.course)) == [(1, 3), (4, 8), (9, 10), (11, 12)]
    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 12)]
    assert (lib.course / lib.digest_files[1]).read_bytes() == other


def test_a_job_that_only_stamps_the_file_leaves_the_records_of_a_gone_lecture_for_the_next_job(
    git_repo: Path,
):
    # Q180: a gone lecture's records and part files go "in the next job's commit": the next job
    # that acts on the source. A stamp-only job moves nothing else.
    lib = build_multi_lecture_library(git_repo, [(1, 10), (11, 14), (15, 20)])
    _stored_as_parts(lib, 2)
    gone = lib.digest_files[2]
    (lib.course / gone).unlink()
    lib.cut(10)
    lib.commit("the third lecture's file is deleted and the file is cut")
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), lib.settings)

    assert (res.processed, res.failed) == (1, 0) and prov.calls == []
    assert sorted(_record_pages(lib.course)) == [(1, 10), (11, 14), (15, 20)]
    assert gone in lib.manifest().lectures()
    assert (lib.course / "digests" / "parts" / Path(gone).stem).is_dir()


def test_a_kept_lecture_is_no_longer_kept_once_the_file_regrows_to_its_pages(git_repo: Path):
    # Q181: the file is cut to 5 pages (lecture 2, on 6-8, is kept) and then regrows to 6: it
    # reaches the lecture, so its notes for 7-8 go as a direct cut to 6 would drop them.
    lib = _the_file_is_cut_and_committed(git_repo, [(1, 5), (6, 8)], 5)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), lib.settings)
    lib.grow(6)
    lib.commit("the file regrew to six pages")
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings,
        selections={lib.source_rel: [PageRange(6, 6)]},
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _parts_of(lib.course, lib.digest_files[1]) == [(6, 6)]
    assert _blocks(lib.course / lib.digest_files[1]) == [(6, 6)]
    assert _blocks(lib.course / lib.digest_files[0]) == [(1, 5)]


def _a_lecture_whose_whole_digest_is_too_short_to_be_a_part(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=6)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    (course / digest_file).write_text("<!-- arbor-pages:1-6 -->\n" + _SHORT_TAIL + "\n<!-- /arbor-pages:1-6 -->\n")
    _as_an_older_app_left_it(git_repo, course)
    return course, digest_file


def test_a_whole_digest_too_short_for_a_part_is_regenerated_whole_on_an_extend(
    git_repo: Path, make_pdf
):
    # Q214: nothing of it can be stored, the same as blocks that don't touch.
    course, digest_file = _a_lecture_whose_whole_digest_is_too_short_to_be_a_part(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=8)
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings())

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert _blocks(course / digest_file) == [(1, 8)] and _parts_of(course) == [(1, 6), (7, 8)]


def test_a_regenerate_of_a_whole_block_of_a_lecture_that_cannot_be_stored_is_a_patch_in_place(
    git_repo: Path, make_pdf
):
    # Q222: the user re-chooses block 1-4 whole; it is rewritten where it is, block 6-6 kept.
    course, digest_file = _a_lecture_with_a_short_block_and_a_gap_beside_it(git_repo, make_pdf)
    make_pdf(course / "a.pdf", pages=6, text="Changed")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update_unheld(
        git_repo, "m", prov, em, _settings(), selections={"Biology/a.pdf": [PageRange(1, 4)]}
    )

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert _blocks(course / digest_file) == [(1, 4), (6, 6)]
    assert "freshly regenerated" in (course / digest_file).read_text()


def test_a_rebuild_of_a_file_whose_lectures_are_all_kept_settles_and_clears_the_flag(
    git_repo: Path,
):
    # Q135: the job succeeded with nothing to do, so the flag has done its work. The pages no
    # lecture holds are offered again by the next review, as any other pages nobody digested.
    lib = _the_file_is_cut_and_committed(git_repo, [(11, 14), (15, 20)], 10)
    set_flag(git_repo, lib.source_rel, "rebuild")
    before = _tree_bytes(lib.course / "digests")
    prov = PromptMarkedFake(GOOD_MD)

    res = run_update(git_repo, "m", prov, EventEmitter(io.StringIO()), lib.settings)

    assert (res.processed, res.failed) == (1, 0) and prov.calls == []
    assert _tree_bytes(lib.course / "digests") == before
    assert read_all(git_repo).get(lib.source_rel) is None
    [pending] = build_plan(git_repo, lib.settings).pending
    assert (pending.rebuild, pending.suggested_ranges) == (False, [PageRange(1, 10)])


def test_a_cut_of_a_lecture_whose_digest_is_gone_drops_its_stored_parts_past_the_new_end(git_repo: Path):
    # QA F83: a one-lecture source whose digest file is gone but whose parts are stored, cut to
    # 10 pages, is regenerated whole to the new end (D11), and the parts past it go (D13).
    lib = build_multi_lecture_library(git_repo, [[(1, 10), (11, 20)]])
    _stored_as_parts(lib, 0)
    (lib.course / lib.digest_files[0]).unlink()
    lib.cut(10)
    lib.commit("digest deleted, file cut to 10")
    provider = PromptMarkedFake(OTHER_MD)
    emitter, buf = _emitter()

    result = run_update(git_repo, "m", provider, emitter, lib.settings)

    assert (result.processed, result.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    digest = lib.course / lib.digest_files[0]
    assert _blocks(digest) == [(1, 10)]
    parts = _manifest(lib.course)["lectures"][lib.digest_files[0]]["parts"]
    assert [(p["start"], p["end"]) for p in parts] == [(1, 10)]
    part_dir = lib.course / "digests" / "parts" / Path(lib.digest_files[0]).stem
    assert sorted(p.name for p in part_dir.iterdir()) == ["p1-10.md"]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(lib.course)["records"]] == [(1, 10)]
    assert [e["count"] for e in _event(buf, "parts_dropped")] == [1]


def test_a_rebuild_that_removes_a_gone_lecture_says_how_many_parts_it_discards(git_repo: Path):
    # QA F85: a rebuild discards the stored parts of a lecture whose digest file is gone, and
    # `parts_dropped` says so (I3, Q36); outside a rebuild the removal shows nothing.
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8)])
    _stored_as_parts(lib, 1)
    for digest_file in lib.digest_files:
        (lib.course / digest_file).unlink()
    lib.commit("both digests deleted")
    set_flag(git_repo, lib.source_rel, "rebuild")
    emitter, buf = _emitter()

    result = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), emitter, lib.settings)

    assert (result.processed, result.failed) == (1, 0)
    dropped = _event(buf, "parts_dropped")
    assert [(e["digest_file"], e["count"]) for e in dropped] == [(lib.digest_files[1], 1)]
    assert lib.digest_files[1] not in (_manifest(lib.course).get("lectures") or {})


# ---- P6 council round 1, fix 1: a gone lecture's pages, a settled rebuild, a digest that isn't text ----


def test_a_rebuild_whose_lectures_on_disk_are_all_kept_removes_a_gone_lecture_and_offers_its_pages_again(
    git_repo: Path,
):
    # C91 (Q161, Q173, Q198): lectures on 1-5, 6-8 and 9-10, the first one's digest deleted, the file
    # cut to 5 pages and flagged `rebuild`. The two lectures on disk are left with no page, so they
    # are kept and nothing is digested; the job still removes the gone one with its records,
    # entry and part files in its commit, and the pages it held are held by no lecture.
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 8), (9, 10)])
    _stored_as_parts(lib, 0)
    gone = lib.digest_files[0]
    (lib.course / gone).unlink()
    lib.cut(5)
    set_flag(git_repo, lib.source_rel, "rebuild")
    lib.commit("the first digest is deleted, the file is cut and flagged")
    kept = {f: (lib.course / f).read_bytes() for f in lib.digest_files[1:]}
    prov = PromptMarkedFake(GOOD_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0) and prov.calls == []
    assert res.commit is not None and _git_out(git_repo, "status", "--porcelain") == ""
    assert sorted(_record_pages(lib.course)) == [(6, 8), (9, 10)]
    assert gone not in (_manifest(lib.course).get("lectures") or {})
    assert not (lib.course / "digests" / "parts" / Path(gone).stem).exists()
    assert {f: (lib.course / f).read_bytes() for f in lib.digest_files[1:]} == kept
    assert read_all(git_repo).get(lib.source_rel) is None  # the flag is cleared
    assert [(e["digest_file"], e["count"]) for e in _event(buf, "parts_dropped")] == [(gone, 1)]
    [pending] = build_plan(git_repo, lib.settings).pending
    assert (pending.rebuild, pending.suggested_ranges) == (False, [PageRange(1, 5)])

    # The next job takes those pages as a new lecture, since every lecture of the source is kept.
    em, buf = _emitter()
    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["create"]
    assert build_plan(git_repo, lib.settings).pending == []


def test_removing_a_gone_lecture_leaves_its_pages_no_digested_pages_for_a_later_cut(
    git_repo: Path,
):
    # C93 (Q161, Q198): lectures on 1-4 and 5-7, the first one's digest deleted, page 6 edited. The
    # job patches the lecture on disk and removes the gone one; the pages it held are then held by
    # no lecture, so they are offered again and a file cut to them reads `different`, not
    # `contains_old` (it would then fail every job: nothing of the lecture on disk is in it).
    lib = build_multi_lecture_library(git_repo, [(1, 4), (5, 7)])
    (lib.course / lib.digest_files[0]).unlink()
    lib.edit(6)
    lib.commit("the first digest is deleted and page 6 edited")

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), lib.settings
    )

    assert (res.processed, res.failed) == (1, 0)
    assert sorted(_record_pages(lib.course)) == [(5, 7)]
    [pending] = build_plan(git_repo, lib.settings).pending
    assert pending.suggested_ranges == [PageRange(1, 4)]  # held by no lecture now

    lib.cut(4)
    lib.commit("the file is cut to the removed lecture's pages")

    [pending] = build_plan(git_repo, lib.settings).pending
    assert pending.content_status == "different"


def _a_digest_saved_as_windows_1252(lib) -> None:
    digest = lib.course / lib.digest_files[0]
    digest.write_bytes(digest.read_bytes() + "\n## Notes\ncafé “smart quotes”\n".encode("cp1252"))


def test_a_digest_that_is_not_utf8_fails_the_source_naming_the_file_and_changes_nothing(
    git_repo: Path,
):
    # C94: the codec error doesn't say which file it is; and the lecture is never read as gone or
    # without markers, which would rewrite or remove it.
    lib = build_multi_lecture_library(git_repo, [(1, 5)])
    _a_digest_saved_as_windows_1252(lib)
    lib.grow(8)
    lib.commit("a hand edit saved as Windows-1252, and the file grew")
    before = _tree_bytes(lib.course)
    head = _git_out(git_repo, "rev-parse", "HEAD")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (0, 1) and prov.calls == []
    [failed] = _event(buf, "source_failed")
    assert lib.digest_files[0] in failed["message"] and "UTF-8" in failed["message"]
    assert _tree_bytes(lib.course) == before
    assert _git_out(git_repo, "rev-parse", "HEAD") == head


def _a_lecture_whose_digest_was_hand_edited_into_blocks_that_cannot_be_parts(git_repo: Path):
    """Lecture 1-4 and 6-6 with part notes stored; then its digest is edited so the second block is
    too short to be a part beside a gap: the entry is stale and nothing can be stored from it."""
    lib = build_multi_lecture_library(git_repo, [[(1, 4), (6, 6)]], pages=6)
    _stored_as_parts(lib, 0)
    digest = lib.course / lib.digest_files[0]
    digest.write_text(marked(1, 4) + "<!-- arbor-pages:6-6 -->\nshort\n<!-- /arbor-pages:6-6 -->\n")
    return lib


def test_a_digest_that_still_cannot_be_stored_after_a_patch_reseeds_nothing_and_removes_its_old_parts(
    git_repo: Path,
):
    # C95 (I3, Q178): the patch of block 1-4 rewrites the digest in place; block 6-6 is still too
    # short to be a part beside a gap, so nothing can be stored. The old parts are thrown away
    # on a changed digest: `parts_reseeded` says so and their files go in the job's commit.
    lib = _a_lecture_whose_digest_was_hand_edited_into_blocks_that_cannot_be_parts(git_repo)
    lib.edit(2)
    lib.commit("the digest is hand edited and page 2 edited")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == [lib.digest_files[0]]
    assert _event(buf, "parts_dropped") == []
    assert not (lib.course / "digests" / "parts" / Path(lib.digest_files[0]).stem).exists()
    assert lib.digest_files[0] not in (_manifest(lib.course).get("lectures") or {})
    assert _git_out(git_repo, "status", "--porcelain") == ""


def test_a_patched_digest_that_can_be_stored_again_replaces_its_stale_parts_and_says_so(
    git_repo: Path,
):
    # The other outcome of the same loop: the patch fixes the short block, so the digest is stored
    # as parts again and the old ones, stale on the changed digest, are thrown away (I3).
    lib = _a_lecture_whose_digest_was_hand_edited_into_blocks_that_cannot_be_parts(git_repo)
    lib.edit(6)
    lib.commit("the digest is hand edited and page 6 edited")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == [lib.digest_files[0]]
    assert _parts_of(lib.course, lib.digest_files[0]) == [(1, 4), (6, 6)]
    assert _git_out(git_repo, "status", "--porcelain") == ""


def test_a_lecture_with_no_stored_parts_that_still_cannot_be_stored_after_a_patch_emits_no_reseed(
    git_repo: Path,
):
    # Q178: nothing is thrown away on a first seed, so the failed store says nothing but its warning.
    lib = build_multi_lecture_library(git_repo, [[(1, 4), (6, 6)]], pages=6)
    digest = lib.course / lib.digest_files[0]
    digest.write_text(marked(1, 4) + "<!-- arbor-pages:6-6 -->\nshort\n<!-- /arbor-pages:6-6 -->\n")
    lib.edit(2)
    lib.commit("an older app's lecture with a short block, and page 2 edited")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _event(buf, "parts_reseeded") == [] and _event(buf, "parts_dropped") == []
    [warning] = _event(buf, "warning")
    assert warning["message"].startswith(f"{lib.digest_files[0]}: its part notes were dropped (")
    assert not (lib.course / "digests" / "parts").exists()
    assert _manifest(lib.course).get("lectures") is None


# ---- P6 council round 2: C97 to C101 ----


_NO_MARKERS = re.compile(r"<!-- /?arbor-pages:[^>]*-->\n")


def _strip_the_markers(path: Path) -> None:
    """A hand edit that dropped every `arbor-pages` marker and kept the notes."""
    path.write_text(_NO_MARKERS.sub("", path.read_text()))


@pytest.mark.parametrize("text", ["# My notes\nshort\n", ""], ids=["short", "empty"])
def test_a_markerless_digest_too_short_for_a_part_is_regenerated_whole_when_the_file_grows(
    git_repo: Path, text: str
):
    # C97: nothing can be stored from it, so the job didn't fail before its first provider call.
    lib = build_multi_lecture_library(git_repo, [(1, 10)])
    digest = lib.course / lib.digest_files[0]
    digest.write_text(text)
    lib.grow(12)
    lib.commit("hand edited to no markers, and the file grew")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert _blocks(digest) == [(1, 12)]  # at the recorded path, one block over every page
    assert _parts_of(lib.course, lib.digest_files[0]) == [(1, 10), (11, 12)]
    assert _record_pages(lib.course) == [(1, 10), (11, 12)]
    assert (_event(buf, "parts_reseeded"), _event(buf, "parts_dropped")) == ([], [])
    assert _status(git_repo) == []


def test_a_markerless_digest_too_short_for_a_part_beside_another_lecture_is_regenerated_whole(
    git_repo: Path,
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 10)])
    first, second = lib.digest_files
    (lib.course / second).write_text("# My notes\nshort\n")
    lib.grow(12)
    lib.commit("the second lecture hand edited to no markers, and the file grew")
    first_before = (lib.course / first).read_bytes()
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert _blocks(lib.course / second) == [(6, 12)]
    assert _parts_of(lib.course, second) == [(6, 10), (11, 12)]
    assert (lib.course / first).read_bytes() == first_before  # the first lecture is not opened
    assert not (lib.course / "digests" / "parts" / Path(first).stem).exists()
    assert sorted(_record_pages(lib.course)) == [(1, 5), (6, 10), (11, 12)]
    assert _status(git_repo) == []


@pytest.mark.parametrize("stored", [False, True], ids=["first seed", "stale entry"])
def test_a_markerless_digest_says_parts_reseeded_only_when_it_threw_stored_parts_away(
    git_repo: Path, stored: bool
):
    # C98 and Q178: a hand edit that stripped the markers is stored again on a digest_sha mismatch.
    lib = build_multi_lecture_library(git_repo, [[(1, 5), (6, 10)]])
    if stored:
        _stored_as_parts(lib, 0)
    _strip_the_markers(lib.course / lib.digest_files[0])
    lib.grow(12)
    lib.commit("the markers were stripped by hand, and the file grew")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["extend"]
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == (
        [lib.digest_files[0]] if stored else []
    )
    assert _event(buf, "parts_dropped") == []
    assert _parts_of(lib.course, lib.digest_files[0]) == [(1, 10), (11, 12)]


def test_a_markerless_lecture_with_a_gap_between_its_runs_never_holds_the_pages_between_them(
    git_repo: Path,
):
    # C100: stored as one part over 1-10 it would hold pages 4-7, and a cut through it would read them.
    lib = build_multi_lecture_library(git_repo, [[(1, 3), (8, 10)]])
    first = lib.digest_files[0]
    _strip_the_markers(lib.course / first)
    lib.grow(12)
    lib.commit("the markers were stripped by hand, and the file grew")
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["regenerate"]
    assert _parts_of(lib.course, first) == [(1, 3), (8, 10), (11, 12)]
    assert sorted(_record_pages(lib.course)) == [(1, 3), (8, 10), (11, 12)]
    fingerprints = lib.manifest().get_source(lib.source_rel).page_fingerprints
    assert [bool(fp) for fp in fingerprints] == [True] * 3 + [False] * 4 + [True] * 5
    assert _status(git_repo) == []

    lib.cut(6)
    lib.commit("cut to 6 pages")
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["drop"] and prov.calls == []  # no page of 4-6 is read
    assert _parts_of(lib.course, first) == [(1, 3)]
    fingerprints = lib.manifest().get_source(lib.source_rel).page_fingerprints
    assert [bool(fp) for fp in fingerprints] == [True] * 3 + [False] * 3  # and none is marked digested


class _KilledOnCall(PromptMarkedFake):
    """A provider whose `n`th call is the job dying."""

    def __init__(self, markdown: str, n: int):
        super().__init__(markdown)
        self.n = n

    def run(self, request):
        if len(self.calls) + 1 == self.n:
            self.calls.append(request)
            raise _Killed()
        return super().run(request)


def test_a_kill_between_two_lectures_of_a_cut_is_repaired_by_the_next_job(git_repo: Path):
    # C99: the first lecture's digest was cut on disk, the manifest never saved.
    lib = build_multi_lecture_library(
        git_repo, [[(1, 2), (3, 4), (15, 16)], [(5, 6), (7, 8), (17, 18)]]
    )
    first, second = lib.digest_files
    _stored_as_parts(lib, 0)
    _stored_as_parts(lib, 1)
    lib.cut(12)
    lib.commit("the file is cut")
    with pytest.raises(_Killed):  # the second provider call is the second lecture's synthesis
        run_update(git_repo, "m", _KilledOnCall(OTHER_MD, 2), EventEmitter(io.StringIO()), lib.settings)
    assert _blocks(lib.course / first) == [(1, 4)]
    assert (lib.course / "digests" / "parts" / Path(first).stem / "p15-16.md").is_file()

    em, buf = _emitter()
    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert [(r["start_page"], r["end_page"]) for r in lib.records() if r["digest_file"] == first] == [
        (1, 2), (3, 4),
    ]
    assert _parts_of(lib.course, first) == [(1, 4)]  # stored again from its cut digest
    assert _lectures(lib.course)[first]["digest_sha"] == hash_file(lib.course / first)
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == [first]
    assert _parts_of(lib.course, second) == [(5, 6), (7, 8)]
    assert _part_files(lib.course, first) == ["p1-4.md"]
    assert _status(git_repo) == []
    # What the cut left is only the pages no lecture holds (9-12), offered as an ordinary row.
    [pending] = build_plan(git_repo, lib.settings).pending
    assert pending.suggested_ranges == [PageRange(9, 12)]


def test_a_kill_after_the_one_lecture_with_a_page_left_was_cut_is_repaired_with_nothing_else_to_do(
    git_repo: Path, monkeypatch
):
    lib = build_multi_lecture_library(git_repo, [(1, 5), (6, 7)])
    first, second = lib.digest_files
    _stored_as_parts(lib, 0)
    _stored_as_parts(lib, 1)
    lib.cut(1)
    lib.commit("the file is cut to one page")
    real_commit = StagedParts.commit

    def killed_after_the_commit(self, *args, **kwargs):
        real_commit(self, *args, **kwargs)
        raise _Killed()

    with monkeypatch.context() as patch:
        patch.setattr(StagedParts, "commit", killed_after_the_commit)
        with pytest.raises(_Killed):
            run_update_unheld(git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), lib.settings)
    second_before = _tree_bytes(lib.course / "digests" / "parts" / Path(second).stem)

    em, buf = _emitter()
    res = run_update_unheld(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == []  # no action: the repair is the job
    assert [(r["start_page"], r["end_page"]) for r in lib.records() if r["digest_file"] == first] == [(1, 1)]
    assert _parts_of(lib.course, first) == [(1, 1)]
    assert [e["digest_file"] for e in _event(buf, "parts_reseeded")] == [first]
    # The lecture with no page left is kept: its records, parts and digest are as they were.
    assert [(r["start_page"], r["end_page"]) for r in lib.records() if r["digest_file"] == second] == [(6, 7)]
    assert _tree_bytes(lib.course / "digests" / "parts" / Path(second).stem) == second_before
    assert _status(git_repo) == []


# ---- P6 council round 3: C102, C103 ----


def test_a_kill_between_two_lectures_of_a_cut_with_no_part_notes_is_repaired_by_the_next_job(
    git_repo: Path,
):
    # C102: a library from before part notes has no `lectures` entry, so what the dead job seeded
    # and committed was never saved; the repair is the same, and a first seed says nothing (Q178).
    lib = build_multi_lecture_library(
        git_repo, [[(1, 2), (3, 4), (15, 16)], [(5, 6), (7, 8), (17, 18)]]
    )
    first, second = lib.digest_files
    lib.cut(12)
    lib.commit("the file is cut")
    with pytest.raises(_Killed):  # the second provider call is the second lecture's synthesis
        run_update(git_repo, "m", _KilledOnCall(OTHER_MD, 2), EventEmitter(io.StringIO()), lib.settings)
    assert _blocks(lib.course / first) == [(1, 4)]
    assert _lectures(lib.course) == {}
    assert _status(git_repo) != []

    em, buf = _emitter()
    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert [(r["start_page"], r["end_page"]) for r in lib.records() if r["digest_file"] == first] == [
        (1, 2), (3, 4),
    ]
    assert _parts_of(lib.course, first) == [(1, 4)]  # stored from its cut digest
    assert _lectures(lib.course)[first]["digest_sha"] == hash_file(lib.course / first)
    assert _part_files(lib.course, first) == ["p1-4.md"]
    assert _parts_of(lib.course, second) == [(5, 6), (7, 8)]
    assert _event(buf, "parts_reseeded") == []  # a first seed says nothing (Q178)
    assert [e["digest_file"] for e in _event(buf, "parts_dropped")] == [second]  # its cut's drop
    assert _status(git_repo) == []
    # No two lectures claim a page: what the cut left is only 9-12, no lecture's.
    [pending] = build_plan(git_repo, lib.settings).pending
    assert pending.suggested_ranges == [PageRange(9, 12)]


def test_a_kill_after_the_only_lecture_of_a_cut_was_written_with_no_part_notes_is_repaired(
    git_repo: Path, monkeypatch
):
    # C102, one lecture: its cut digest and parts were committed, the manifest never saved.
    lib = build_multi_lecture_library(git_repo, [[(1, 5), (6, 10)]])
    (first,) = lib.digest_files
    lib.cut(7)
    lib.commit("the file is cut")
    real_commit = StagedParts.commit

    def killed_after_the_commit(self, *args, **kwargs):
        real_commit(self, *args, **kwargs)
        raise _Killed()

    with monkeypatch.context() as patch:
        patch.setattr(StagedParts, "commit", killed_after_the_commit)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), lib.settings)
    assert _blocks(lib.course / first) == [(1, 7)]  # the synthesis joined the cut parts
    assert _lectures(lib.course) == {} and (6, 10) in _record_pages(lib.course)

    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()
    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == [] and prov.calls == []  # the repair is the job
    assert _record_pages(lib.course) == [(1, 5), (6, 7)]
    assert _parts_of(lib.course, first) == [(1, 7)]  # stored from its cut digest
    assert _lectures(lib.course)[first]["digest_sha"] == hash_file(lib.course / first)
    assert (_event(buf, "parts_reseeded"), _event(buf, "parts_dropped")) == ([], [])
    assert _status(git_repo) == []
    assert build_plan(git_repo, lib.settings).pending == []


def test_a_lecture_with_no_part_notes_that_is_kept_keeps_its_records_beside_a_repaired_one(
    git_repo: Path,
):
    # C102 and D6: only a lecture with a page left is repaired; one with none stays as it is.
    lib = build_multi_lecture_library(git_repo, [[(1, 5), (6, 12)], (13, 14)])
    first, second = lib.digest_files
    (lib.course / first).write_text(marked(1, 5) + marked(6, 8))  # cut by a job that died
    lib.cut(8)
    lib.commit("the first lecture was cut, the second is past the end")
    second_before = (lib.course / second).read_bytes()
    em, buf = _emitter()

    res = run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert sorted(_record_pages(lib.course)) == [(1, 5), (6, 8), (13, 14)]
    assert _parts_of(lib.course, first) == [(1, 5), (6, 8)]
    assert second not in _lectures(lib.course)  # not stored: it is kept as it is
    assert (lib.course / second).read_bytes() == second_before
    assert _event(buf, "parts_reseeded") == []
    assert _status(git_repo) == []


def test_a_markerless_lecture_is_left_alone_when_the_edit_is_a_page_another_lecture_holds_in_its_gap(
    git_repo: Path,
):
    # C103: A holds 1-5 and 11-15 with no markers, B holds 6-10; only B's page 7 is edited.
    lib = build_multi_lecture_library(git_repo, [[(1, 5), (11, 15)], (6, 10)])
    first, second = lib.digest_files
    _strip_the_markers(lib.course / first)
    lib.edit(7)
    lib.commit("page 7 was edited")
    first_before = (lib.course / first).read_bytes()
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, lib.settings)

    assert (res.processed, res.failed) == (1, 0)
    assert _generate_actions(buf) == ["patch"]
    assert (lib.course / first).read_bytes() == first_before  # not re-digested
    assert [(r["start_page"], r["end_page"]) for r in lib.records() if r["digest_file"] == first] == [
        (1, 5), (11, 15),
    ]  # page 7 is not added to it
    assert first not in _lectures(lib.course)  # it was never opened, so nothing was stored
    assert _status(git_repo) == []


@pytest.mark.parametrize("deleted_by_the_dead_job", [False, True], ids=["file left", "file deleted"])
def test_a_kill_after_a_rebuild_was_saved_with_delete_after_digest_is_finished_by_the_next_job(
    git_repo: Path, monkeypatch, deleted_by_the_dead_job: bool
):
    # C101: the owed deletion is the whole job; nothing is rebuilt a second time.
    lib = build_multi_lecture_library(git_repo, [(1, 5)])
    _stored_as_parts(lib, 0)
    settings = dataclasses.replace(lib.settings, delete_sources_after_digest=True)
    set_flag(git_repo, lib.source_rel, "rebuild")
    real_save = CourseManifest.save
    saves = []

    def killed_after_the_first_save(self, *args, **kwargs):
        real_save(self, *args, **kwargs)
        saves.append(1)
        if len(saves) == 1:
            raise _Killed()

    with monkeypatch.context() as patch:
        patch.setattr(CourseManifest, "save", killed_after_the_first_save)
        with pytest.raises(_Killed):
            run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), settings)
    assert lib.source.is_file() and read_all(git_repo)[lib.source_rel].rebuild is True
    if deleted_by_the_dead_job:
        lib.source.unlink()
    prov = PromptMarkedFake(OTHER_MD)
    em, buf = _emitter()

    res = run_update(git_repo, "m", prov, em, settings)

    assert res.failed == 0 and _event(buf, "source_failed") == []
    assert not lib.source.exists() and read_all(git_repo).get(lib.source_rel) is None
    assert _generate_actions(buf) == [] and prov.calls == []
    assert _status(git_repo) == []


# -- a lecture a job rewrites in place keeps the thorough items made for it (D4, Outcome 2) --

import hashlib  # noqa: E402

_OTHER_LECTURE_SHA = "f" * 64


def _sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _origins_of(course: Path) -> dict[str, str]:
    return json.loads((course / "study" / "origins.json").read_text())["items"]


def _mark_study_items(root: Path, course: Path, digest_file: str) -> str:
    """`study/origins.json` as a Build full run leaves it, committed: a thorough and a synthesis
    item of the lecture, a quiz item, an ordinary item, and an item of some other lecture. Returns
    the lecture's sha256, which the markers name."""
    sha = _sha(course / digest_file)
    items = {
        "fc_a1a1a1a1": f"thorough:{sha}",
        "fc_b2b2b2b2": f"synthesis:{sha}",
        "q_c3c3c3c3": f"thorough:{sha}",
        "fc_d4d4d4d4": "full",
        "fc_e5e5e5e5": f"thorough:{_OTHER_LECTURE_SHA}",
    }
    path = course / "study" / "origins.json"
    path.parent.mkdir(exist_ok=True)
    path.write_text(json.dumps({"version": 1, "items": items}, indent=2) + "\n")
    _git_out(root, "add", "-A")
    _git_out(root, "commit", "-q", "-m", "study items")
    return sha


@pytest.mark.parametrize("kind", ["grow", "edit", "insert"])
def test_a_lecture_rewritten_in_place_moves_its_thorough_markers_to_its_new_hash(
    git_repo: Path, make_pdf, kind: str
):
    course = git_repo / "Biology"
    course.mkdir()
    if kind in ("edit", "insert"):
        _pdf_pages(course / "mega.pdf", ["One", "Two", "Three", "Four", "Five"])
    else:
        make_pdf(course / "mega.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    if kind == "grow":
        make_pdf(course / "mega.pdf", pages=7)
        res = run_update(
            git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
            selections={"Biology/mega.pdf": [PageRange(5, 7)]},
        )
    elif kind == "edit":
        # One page of five is edited: the file still holds the old one, so a job digests it (an
        # all-new file would be `different`, which a local job holds back for the user).
        _pdf_pages(course / "mega.pdf", ["One", "Two", "Three, edited", "Four", "Five"])
        assert build_plan(git_repo, _settings()).pending[0].content_status == "contains_old"
        res = run_update(
            git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
            selections={"Biology/mega.pdf": [PageRange(3, 3)]},
        )
    else:
        _pdf_pages(course / "mega.pdf", ["One", "Two", "Inserted", "Three", "Four", "Five"])
        res = run_update(
            git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings()
        )

    assert res.processed == 1 and res.failed == 0
    new_sha = _sha(course / digest_file)
    assert new_sha != old_sha
    # The lecture's own items follow its digest; the ordinary item and the other lecture's stay.
    assert _origins_of(course) == {
        "fc_a1a1a1a1": f"thorough:{new_sha}",
        "fc_b2b2b2b2": f"synthesis:{new_sha}",
        "q_c3c3c3c3": f"thorough:{new_sha}",
        "fc_d4d4d4d4": "full",
        "fc_e5e5e5e5": f"thorough:{_OTHER_LECTURE_SHA}",
    }
    assert "Biology/study/origins.json" in _git_out(
        git_repo, "show", "--name-only", "--format=", "HEAD"
    ).split()
    assert _status(git_repo) == []


def test_update_on_a_different_file_moves_its_lectures_thorough_markers_to_its_new_hash(
    git_repo: Path, make_pdf
):
    """Update chosen for a file that looks different is sent as `rebuild` (D3): the lecture is
    rebuilt in its place and its cards and progress stay, so its thorough items follow the new
    digest. (Replace removed its items when it was confirmed, so there is nothing to carry.)"""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    make_pdf(course / "mega.pdf", pages=4, text="Another file")
    assert build_plan(git_repo, _settings()).pending[0].content_status == "different"
    set_flag(git_repo, "Biology/mega.pdf", "rebuild")

    res = run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings()
    )

    assert res.processed == 1 and res.failed == 0
    new_sha = _sha(course / digest_file)
    assert new_sha != old_sha  # the digest was rewritten
    assert _origins_of(course) == {
        "fc_a1a1a1a1": f"thorough:{new_sha}",
        "fc_b2b2b2b2": f"synthesis:{new_sha}",
        "q_c3c3c3c3": f"thorough:{new_sha}",
        "fc_d4d4d4d4": "full",
        "fc_e5e5e5e5": f"thorough:{_OTHER_LECTURE_SHA}",
    }
    assert _status(git_repo) == []


def test_keep_progress_moves_its_lectures_thorough_markers_to_the_rebuilt_digest(
    git_repo: Path, make_pdf
):
    """"Keep progress" on a Replace that was never confirmed leaves `rebuild` set and the
    lecture's items in place: "Keep progress rebuilds it and keeps its progress"."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    make_pdf(course / "mega.pdf", pages=7)
    update_flags(git_repo, "Biology/mega.pdf", set=["replace_pending"])
    update_flags(git_repo, "Biology/mega.pdf", set=["rebuild"], clear=["replace_pending"])

    res = run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings()
    )

    assert res.processed == 1 and res.failed == 0
    new_sha = _sha(course / digest_file)
    assert new_sha != old_sha
    assert _origins_of(course) == {
        "fc_a1a1a1a1": f"thorough:{new_sha}",
        "fc_b2b2b2b2": f"synthesis:{new_sha}",
        "q_c3c3c3c3": f"thorough:{new_sha}",
        "fc_d4d4d4d4": "full",
        "fc_e5e5e5e5": f"thorough:{_OTHER_LECTURE_SHA}",
    }
    assert _status(git_repo) == []


def test_a_growth_that_fails_leaves_the_thorough_markers_as_they_were(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    before = (course / "study" / "origins.json").read_bytes()
    make_pdf(course / "mega.pdf", pages=5)

    res = run_update(
        git_repo, "m", FakeProvider("too short"), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/mega.pdf": [PageRange(3, 5)]},
    )

    assert res.processed == 0 and res.failed == 1
    assert _sha(course / digest_file) == old_sha  # undone
    assert (course / "study" / "origins.json").read_bytes() == before
    assert _status(git_repo) == [" M Biology/mega.pdf"]


def test_a_different_file_digested_over_ssh_leaves_its_thorough_markers_on_the_digest_it_replaced(
    git_repo: Path, make_pdf
):
    """An SSH job holds nothing back (D23), so a file that looks different is digested with no
    `rebuild` flag. It is another file all the same: its lecture starts again, as in 0.6.2, and
    the items made for the old one are not carried onto it."""
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=4)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    before = (course / "study" / "origins.json").read_bytes()
    make_pdf(course / "mega.pdf", pages=4, text="A totally different file")
    assert build_plan(git_repo, _settings()).pending[0].content_status == "different"

    res = run_update_unheld(
        git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings()
    )

    assert res.processed == 1 and res.failed == 0
    assert _sha(course / digest_file) != old_sha  # the digest was rewritten
    assert (course / "study" / "origins.json").read_bytes() == before
    assert _status(git_repo) == []


def test_a_kill_after_a_lecture_grew_leaves_its_carried_markers_to_the_next_update(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch
):
    """The carry writes `study/origins.json` once the source is saved, long before the job's
    commit (the notebook call is in between). A job killed there leaves the grown digest and the
    carried markers uncommitted: the next Update commits both, so no machine is left with the
    grown digest beside markers that name the old one."""
    import arbor_worker.pipeline as pipeline

    class Killed(BaseException):
        pass

    def killed(*args, **kwargs):
        raise Killed()

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=2)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    digest_file, _ = _lecture_of(course)
    old_sha = _mark_study_items(git_repo, course, digest_file)
    make_pdf(course / "mega.pdf", pages=5)
    monkeypatch.setattr(pipeline, "build_course_index", killed)
    with pytest.raises(Killed):
        run_update(
            git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings(),
            selections={"Biology/mega.pdf": [PageRange(3, 5)]},
        )
    monkeypatch.undo()
    new_sha = _sha(course / digest_file)
    assert new_sha != old_sha
    assert _origins_of(course)["fc_a1a1a1a1"] == f"thorough:{new_sha}"  # carried before the kill
    assert " M Biology/study/origins.json" in _status(git_repo)  # and not committed

    run_update(git_repo, "m", PromptMarkedFake(OTHER_MD), EventEmitter(io.StringIO()), _settings())

    committed = json.loads(_git_out(git_repo, "show", "HEAD:Biology/study/origins.json"))["items"]
    assert committed["fc_a1a1a1a1"] == f"thorough:{new_sha}"
    assert _git_out(git_repo, "show", f"HEAD:Biology/{digest_file}") == (course / digest_file).read_text()
    assert _status(git_repo) == []
