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
from arbor_worker.events import EventEmitter, parse_lines
from arbor_worker.pipeline import run_update
from arbor_worker.planning import build_plan
from arbor_worker.provider.base import ProviderError
from arbor_worker.provider.fake import FakeProvider
from arbor_worker.settings import default_settings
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

    make_pdf(course / "mega.pdf", pages=5)
    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo,
        "m",
        prov,
        EventEmitter(io.StringIO()),
        _settings(),
        selections={"Biology/mega.pdf": [PageRange(3, 5)]},
    )

    assert res.processed == 1
    digest_call = next(c for c in prov.calls if c.image_paths)
    assert len(digest_call.image_paths) == 3
    assert len(list((course / "digests").glob("*.md"))) == 2
    assert len(_manifest(course)["records"]) == 2
    tail = _manifest(course)["records"][-1]
    assert tail["start_page"] == 3
    assert tail["end_page"] == 5


def test_truncation_empty_ranges_do_no_work(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=5)
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    make_pdf(course / "mega.pdf", pages=4)

    prov = PromptMarkedFake(GOOD_MD)
    res = run_update(
        git_repo,
        "m",
        prov,
        EventEmitter(io.StringIO()),
        _settings(),
        selections={"Biology/mega.pdf": []},
    )

    assert res.processed == 0 and res.failed == 0
    assert not any(c.image_paths for c in prov.calls)
    assert len(list((course / "digests").glob("*.md"))) == 1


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
    res = run_update(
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
    res = run_update(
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
    res = run_update(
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
    assert "arbor-pages:1-5" in call.prompt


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
    res = run_update(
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
    res = run_update(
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
    call = next(c for c in prov.calls if "arbor-pages:5-10" in c.prompt)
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

    res = run_update(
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

    run_update(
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
    run_update(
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
    run_update(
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
    run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(1, 3)]},
    )

    assert _generate_actions(buf) == ["regenerate"]
    records = _manifest(course)["records"]
    assert [(r["start_page"], r["end_page"]) for r in records] == [(1, 3)]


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
    res = run_update(
        git_repo, "m", FailTheCreate(OTHER_MD), em, _settings(),
        selections={"Biology/s.pdf": [PageRange(2, 3), PageRange(5, 7)]},
    )

    assert _generate_actions(buf) == ["patch", "create"]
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

    res = run_update(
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
    res = run_update(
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

    res = run_update(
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

    res = run_update(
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
    # An older app's digest of two blocks, one of them too short to be stored as a part note.
    (course / digest_file).write_text(
        "<!-- arbor-pages:1-2 -->\ntiny\n<!-- /arbor-pages:1-2 -->\n\n"
        f"<!-- arbor-pages:3-4 -->\n{GOOD_MD}<!-- /arbor-pages:3-4 -->\n"
    )
    make_pdf(course / "a.pdf", pages=4, text="Changed")
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(OTHER_MD), em, _settings(),
        selections={"Biology/a.pdf": [PageRange(3, 4)]},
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
        run_update(git_repo, "m", KillOnB(OTHER_MD), EventEmitter(io.StringIO()), _settings())
    # a.pdf's rebuild dropped the old part from disk; git still holds it.
    assert not old_part.exists()
    assert any(line.startswith(" D") and "p20-25.md" in line for line in _status(git_repo))

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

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
    "selection",
    [[PageRange(1, 3)], [PageRange(8, 10)], [PageRange(1, 10)], [PageRange(5, 5)]],
    ids=["first-run", "last-run", "everything", "a-page-between-the-runs"],
)
def test_a_markerless_multi_run_lecture_is_rebuilt_whole_and_never_gets_a_second_lecture(
    git_repo: Path, make_pdf, selection
):
    course, digest_file = _a_markerless_multi_run_lecture(git_repo, make_pdf)
    em, buf = _emitter()

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/x.pdf": selection},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]  # no create beside the lecture
    assert sorted(p.name for p in (course / "digests").glob("*.md")) == [Path(digest_file).name]
    kept_file, entry = _lecture_of(course)
    assert kept_file == digest_file
    # The rebuild covers every page the lecture held, so no stored part was dropped unseen.
    assert [(p["start"], p["end"]) for p in entry["parts"]] == [(1, 10)]
    assert _blocks(course / digest_file) == [(1, 10)]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == [(1, 10)]
    assert _part_files(course, digest_file) == ["p1-10.md"]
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

    res = run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(),
        selections={"Biology/x.pdf": [PageRange(1, 3)]},
    )

    assert res.processed == 1 and res.failed == 0
    assert _generate_actions(buf) == ["regenerate"]
    assert sorted(p.name for p in (course / "digests").glob("*.md")) == [Path(digest_file).name]
    assert [(r["start_page"], r["end_page"]) for r in _manifest(course)["records"]] == [(1, 10)]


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
    res = run_update(git_repo, "m", Down(GOOD_MD), em, settings)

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
        run_update(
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
    run_update(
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
    res = run_update(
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
    res = run_update(git_repo, "m", provider, em, _settings())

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

    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())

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
    res = run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), commit=False)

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
