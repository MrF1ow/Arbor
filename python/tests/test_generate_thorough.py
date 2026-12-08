"""`generate --thorough`: the full class deck or quiz, one pass per lecture plus a synthesis pass."""

from __future__ import annotations

import contextlib
import io
from pathlib import Path

import pytest

from arbor_worker import cli
from arbor_worker import commands as worker_commands
from arbor_worker.events import parse_lines
from arbor_worker.provider.fake import FakeProvider
from tests.ui_overhaul_fixtures import (
    FAKE_FLASHCARDS_INTRO_JSON,
    FAKE_QUIZ_INTRO_JSON,
    build_ui_overhaul_root,
)

INTRO_TEXT = "Welcome to biology."
UNIT_2_TEXT = "Enzymes catalyze reactions."


def _run(
    root: Path,
    skill: str,
    *extra: str,
    monkeypatch: pytest.MonkeyPatch,
    fake_json: str,
) -> tuple[int, list[dict], FakeProvider]:
    recording = FakeProvider(fake_json)
    real_make = worker_commands.make_provider

    def patched_make(name, root_arg, runner=None, which=None, **kwargs):
        if name == "fake":
            return recording
        return real_make(name, root_arg, runner=runner, which=which, **kwargs)

    monkeypatch.setattr(worker_commands, "make_provider", patched_make)
    out = io.StringIO()
    argv = [
        "generate", "--root", str(root), "--course", "Bio",
        "--skill", skill, "--provider", "fake", *extra,
    ]
    with contextlib.redirect_stdout(out):
        code = cli.main(argv)
    return code, parse_lines(out.getvalue()), recording


def _failure(events: list[dict]) -> str:
    return next(e for e in events if e["type"] == "skill_failed")["message"]


@pytest.mark.parametrize(
    ("skill", "fake_json"),
    [("flashcards", FAKE_FLASHCARDS_INTRO_JSON), ("quiz", FAKE_QUIZ_INTRO_JSON)],
)
def test_thorough_runs_one_pass_per_lecture_then_a_synthesis_pass(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str, fake_json: str
):
    root = build_ui_overhaul_root(tmp_path).root

    code, events, recording = _run(
        root, skill, "--thorough", monkeypatch=monkeypatch, fake_json=fake_json
    )

    assert code == 0, events
    prompts = [call.prompt for call in recording.calls]
    assert len(prompts) == 3
    intro, unit_2, synthesis = prompts
    assert INTRO_TEXT in intro and UNIT_2_TEXT not in intro
    assert "Cite every item to digests/intro.md." in intro
    assert UNIT_2_TEXT in unit_2 and INTRO_TEXT not in unit_2
    assert "Cite every item to digests/unit-2.md." in unit_2
    assert INTRO_TEXT in synthesis and UNIT_2_TEXT in synthesis
    assert "connect ideas across lectures" in synthesis
    assert (root / "Bio" / "study" / f"{skill}.json").is_file()
    assert any(e["type"] == "skill_done" for e in events)


def test_thorough_single_lecture_class_skips_the_synthesis_pass(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    root = build_ui_overhaul_root(tmp_path).root
    (root / "Bio" / "digests" / "unit-2.md").unlink()

    code, events, recording = _run(
        root, "flashcards", "--thorough",
        monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON,
    )

    assert code == 0, events
    assert len(recording.calls) == 1
    assert "Cite every item to digests/intro.md." in recording.calls[0].prompt


def test_thorough_runs_even_when_the_artifact_is_current(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    root = build_ui_overhaul_root(tmp_path).root
    code, _, _ = _run(
        root, "flashcards", monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON
    )
    assert code == 0

    code, events, recording = _run(
        root, "flashcards", "--thorough",
        monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON,
    )

    assert code == 0
    assert [e["type"] for e in events if e["type"] == "skill_stale_skipped"] == []
    assert len(recording.calls) == 3


def test_thorough_with_full_digests_covers_only_those_lectures(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    root = build_ui_overhaul_root(tmp_path).root

    code, events, recording = _run(
        root, "flashcards", "--thorough", "--full", "--digests", "Bio/digests/intro.md",
        monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON,
    )

    assert code == 0, events
    assert len(recording.calls) == 1
    assert INTRO_TEXT in recording.calls[0].prompt


@pytest.mark.parametrize(
    ("skill", "extra", "message"),
    [
        ("concepts", (), "--thorough is only supported for flashcards and quiz"),
        (
            "flashcards",
            ("--digests", "Bio/digests/intro.md"),
            "--thorough covers the whole class; it cannot be scoped with --digests",
        ),
    ],
)
def test_thorough_rejects_unsupported_runs(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    skill: str,
    extra: tuple[str, ...],
    message: str,
):
    root = build_ui_overhaul_root(tmp_path).root

    code, events, recording = _run(
        root, skill, "--thorough", *extra,
        monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON,
    )

    assert code == 1
    assert _failure(events) == message
    assert recording.calls == []


def test_thorough_rejects_from_text(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    root = build_ui_overhaul_root(tmp_path).root
    text = tmp_path / "chat.txt"
    text.write_text("Chat text.", encoding="utf-8")

    code, events, recording = _run(
        root, "flashcards", "--thorough", "--from-text-file", str(text),
        "--digests", "Bio/digests/intro.md",
        monkeypatch=monkeypatch, fake_json=FAKE_FLASHCARDS_INTRO_JSON,
    )

    assert code == 1
    assert _failure(events) == "--from-text-file cannot be used with --thorough"
    assert recording.calls == []
