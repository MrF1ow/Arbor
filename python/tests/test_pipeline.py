import dataclasses
import io
import json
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
    assert sum(1 for p in committed if "/digests/" in p) == 1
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
    run_update(
        git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings(),
        selections={"Biology/deck.pptx": [PageRange(1, 4), PageRange(5, 10)]},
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
