"""Ask across the whole library: no course means every class's notes compete."""

from __future__ import annotations

import io
import json
import sys
from pathlib import Path

import pytest

from arbor_worker import cli
from arbor_worker.chat import _system_prompt, answer
from arbor_worker.events import parse_lines
from arbor_worker.indexer import index_course
from arbor_worker.provider.base import ProviderRequest, ProviderResult
from arbor_worker.provider.fake import FakeProvider


class RecordingFake(FakeProvider):
    def __init__(self, markdown: str):
        super().__init__(markdown=markdown)

    def run(self, request: ProviderRequest) -> ProviderResult:
        self.calls.append(request)
        return ProviderResult(markdown=self._markdown)


def _course(root: Path, name: str, overview: str, heading: str, body: str) -> None:
    course = root / name
    (course / "digests").mkdir(parents=True)
    (course / "course.md").write_text(f"# {name}\n\n{overview}\n")
    (course / "digests" / "lecture.md").write_text(f"# Lecture\n\n## {heading}\n\n{body}\n")
    (course / "arbor-course.json").write_text(
        json.dumps(
            {
                "version": 1,
                "records": [
                    {
                        "source_path": f"sources/{name.lower()}.pdf",
                        "source_hash": "abc",
                        "page_count": 1,
                        "start_page": 1,
                        "end_page": 1,
                        "digest_file": "digests/lecture.md",
                        "model_id": "fake-model",
                        "processing_path": f"sources/{name.lower()}.pdf",
                        "generate_mode": "full",
                        "chunk_count": 1,
                        "digested_at": "2026-10-17T00:00:00Z",
                    }
                ],
            }
        )
    )
    index_course(root, name)


@pytest.fixture
def library_root(tmp_path: Path) -> Path:
    root = tmp_path / "Knowledge"
    root.mkdir()
    _course(root, "Biology", "Cells and plants.", "Pigments", "Chlorophyll absorbs blue light.")
    _course(root, "History", "Empires and wars.", "Rome", "Augustus founded the principate.")
    return root


def test_library_ask_finds_notes_in_every_class(library_root: Path):
    fake = RecordingFake("Both [1] [2].\n\nsupported: true")
    result = answer(
        library_root,
        None,
        [],
        "chlorophyll augustus",
        "ask",
        fake,
        "fake-model",
    )
    paths = {chunk.digest_path for chunk in result.retrieved}
    assert "Biology/digests/lecture.md" in paths
    assert "History/digests/lecture.md" in paths
    by_path = {chunk.digest_path: chunk for chunk in result.retrieved}
    # Each lecture's source file comes from its own class's manifest.
    assert by_path["Biology/digests/lecture.md"].source_file == "sources/biology.pdf"
    assert by_path["History/digests/lecture.md"].source_file == "sources/history.pdf"
    request = fake.calls[0]
    assert "whole library" in request.system
    assert "one course" not in request.system


def test_library_ask_falls_back_to_every_class_overview(library_root: Path):
    fake = RecordingFake("Two classes [1] [2].\n\nsupported: true")
    result = answer(
        library_root, None, [], "zzqqnothingmatches", "ask", fake, "fake-model"
    )
    paths = [chunk.digest_path for chunk in result.retrieved]
    assert paths == ["Biology/course.md", "History/course.md"]
    assert [c["digest_path"] for c in result.citations] == paths


def test_library_ask_does_not_repeat_an_overview_the_search_hit(library_root: Path):
    fake = RecordingFake("Empires [1].\n\nsupported: true")
    result = answer(library_root, None, [], "empires", "ask", fake, "fake-model")
    paths = [chunk.digest_path for chunk in result.retrieved]
    assert paths.count("History/course.md") == 1
    assert "Biology/course.md" in paths


def test_course_ask_still_stays_inside_its_class(library_root: Path):
    fake = RecordingFake("Answer [1].\n\nsupported: true")
    result = answer(
        library_root, "Biology", [], "chlorophyll augustus", "ask", fake, "fake-model"
    )
    assert all(chunk.digest_path.startswith("Biology/") for chunk in result.retrieved)
    assert "one course" in fake.calls[0].system


def test_library_ask_rejects_lectures_and_passages(library_root: Path):
    fake = RecordingFake("x\n\nsupported: false")
    with pytest.raises(ValueError):
        answer(
            library_root,
            None,
            [],
            "q",
            "ask",
            fake,
            "fake-model",
            digests=["Biology/digests/lecture.md"],
        )


def test_system_prompt_library_variant_keeps_the_rules():
    library = _system_prompt("ask", library=True)
    assert "untrusted reference material" in library
    assert "supported: true" in library
    assert "different courses" in library
    assert "different courses" not in _system_prompt("ask")


def test_chat_cli_without_course_asks_the_library(monkeypatch, library_root: Path):
    payload = {
        "root": str(library_root),
        "question": "augustus",
        "mode": "ask",
        "provider": "fake",
        "model": "fake-model",
        "history": [],
    }
    monkeypatch.setattr(sys, "stdin", io.StringIO(json.dumps(payload)))
    out = io.StringIO()
    monkeypatch.setattr(sys, "stdout", out)
    code = cli.main(["chat"])
    events = parse_lines(out.getvalue())
    retrieved = next(event for event in events if event["type"] == "chat_retrieved")
    assert code == 0, events
    assert any(
        chunk["digest_path"] == "History/digests/lecture.md" for chunk in retrieved["chunks"]
    )


def test_chat_cli_library_ask_with_focus_is_an_error(monkeypatch, library_root: Path):
    payload = {
        "root": str(library_root),
        "course": None,
        "question": "q",
        "mode": "ask",
        "provider": "fake",
        "model": "fake-model",
        "history": [],
        "focus": {"digest": "Biology/digests/lecture.md", "text": "x"},
    }
    monkeypatch.setattr(sys, "stdin", io.StringIO(json.dumps(payload)))
    out = io.StringIO()
    monkeypatch.setattr(sys, "stdout", out)
    assert cli.main(["chat"]) == 1
    assert any(event["type"] == "error" for event in parse_lines(out.getvalue()))
