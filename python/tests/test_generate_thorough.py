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


# ---- a thorough run after "Generate for these lectures", and a run that fails part-way ----

import json  # noqa: E402

from arbor_worker.provider.base import ProviderError, ProviderResult  # noqa: E402

INTRO = "digests/intro.md"
UNIT_2 = "digests/unit-2.md"


def _items(skill: str, entries: list[tuple[str, str]]) -> str:
    """A fake provider reply: (front or prompt, digest) pairs as a deck or a quiz."""
    if skill == "flashcards":
        return json.dumps(
            {
                "schema_version": 1,
                "course": "Bio",
                "cards": [
                    {"front": text, "back": "b", "tags": ["t"],
                     "source": {"digest": digest, "heading": "H"}}
                    for text, digest in entries
                ],
            }
        )
    return json.dumps(
        {
            "schema_version": 1,
            "course": "Bio",
            "questions": [
                {"type": "multiple_choice", "prompt": text, "choices": ["a", "b", "c", "d"],
                 "answer_index": 0, "explanation": "e",
                 "source": {"digest": digest, "heading": "H"}}
                for text, digest in entries
            ],
        }
    )


def _texts(root: Path, skill: str) -> list[str]:
    payload = json.loads((root / "Bio" / "study" / f"{skill}.json").read_text())
    key, field = ("cards", "front") if skill == "flashcards" else ("questions", "prompt")
    return [item[field] for item in payload[key]]


def _ids(root: Path, skill: str) -> dict[str, str]:
    payload = json.loads((root / "Bio" / "study" / f"{skill}.json").read_text())
    key, field = ("cards", "front") if skill == "flashcards" else ("questions", "prompt")
    return {item[field]: item["id"] for item in payload[key]}


class _Routed(FakeProvider):
    """Answers each call by its prompt; a route may raise ProviderError to fail that call."""

    def __init__(self, route):
        super().__init__("{}")
        self.route = route

    def run(self, request):
        self.calls.append(request)
        return ProviderResult(markdown=self.route(request.prompt))


def _which_pass(prompt: str) -> str:
    if "connect ideas across lectures" in prompt:
        return "synthesis"
    return "intro" if f"Cite every item to {INTRO}." in prompt else "unit2"


def _run_with(root, skill, provider, *extra, monkeypatch):
    real_make = worker_commands.make_provider

    def patched_make(name, root_arg, runner=None, which=None, **kwargs):
        if name == "fake":
            return provider
        return real_make(name, root_arg, runner=runner, which=which, **kwargs)

    monkeypatch.setattr(worker_commands, "make_provider", patched_make)
    out = io.StringIO()
    argv = ["generate", "--root", str(root), "--course", "Bio",
            "--skill", skill, "--provider", "fake", *extra]
    with contextlib.redirect_stdout(out):
        code = cli.main(argv)
    return code, parse_lines(out.getvalue())


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_run_keeps_scoped_items_and_adds_that_lectures_thorough_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    scoped = _Routed(lambda p: _items(skill, [("Scoped intro?", INTRO)]))
    code, events = _run_with(
        root, skill, scoped, "--digests", "Bio/digests/intro.md", "--force",
        monkeypatch=monkeypatch,
    )
    assert code == 0, events
    scoped_id = _ids(root, skill)["Scoped intro?"]

    def route(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "intro":
            # The second reply repeats the scoped front under another case and spacing.
            return _items(skill, [(f"Thorough intro {i}?", INTRO) for i in range(3)]
                          + [("  SCOPED intro?", INTRO)])
        if which == "unit2":
            return _items(skill, [("Thorough unit2?", UNIT_2)])
        # Synthesis cites the scoped lecture, and repeats the scoped front.
        return _items(skill, [("Synthesis intro?", INTRO), ("scoped INTRO?", UNIT_2)])

    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 0, events
    texts = _texts(root, skill)
    assert sorted(texts) == sorted(
        ["Scoped intro?", "Thorough intro 0?", "Thorough intro 1?", "Thorough intro 2?",
         "Thorough unit2?", "Synthesis intro?"]
    )
    assert _ids(root, skill)["Scoped intro?"] == scoped_id
    origins = json.loads((root / "Bio" / "study" / "origins.json").read_text())["items"]
    # An adopted scoped item is marked like the run's own items for its lecture, so a
    # later plain refresh keeps it while the lecture is unchanged.
    assert origins[scoped_id].startswith("thorough:")
    assert set(origins) == set(_ids(root, skill).values())


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_failure_on_the_synthesis_pass_still_writes_the_completed_lecture_passes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root

    def route(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "synthesis":
            raise ProviderError("usage limit reached")
        digest = INTRO if which == "intro" else UNIT_2
        return _items(skill, [(f"{which} item {i}?", digest) for i in range(2)])

    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    assert sorted(_texts(root, skill)) == [
        "intro item 0?", "intro item 1?", "unit2 item 0?", "unit2 item 1?",
    ]
    failed = [e for e in events if e["type"] == "skill_failed"]
    assert len(failed) == 1
    assert "usage limit reached" in failed[0]["message"]
    assert "2 of 3 passes completed" in failed[0]["message"]
    assert not any(e["type"] == "skill_done" for e in events)


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_failure_on_a_lecture_pass_leaves_that_lectures_existing_items_unchanged(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root

    def first(prompt: str) -> str:
        which = _which_pass(prompt)
        digest = UNIT_2 if which == "unit2" else INTRO
        return _items(skill, [(f"old {which}?", digest)])

    code, events = _run_with(
        root, skill, _Routed(first), "--thorough", "--force", monkeypatch=monkeypatch
    )
    assert code == 0, events
    assert sorted(_texts(root, skill)) == ["old intro?", "old synthesis?", "old unit2?"]
    old_unit2 = _ids(root, skill)["old unit2?"]

    def second(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "unit2":
            raise ProviderError("usage limit reached")
        return _items(skill, [("new intro?", INTRO)])

    code, events = _run_with(
        root, skill, _Routed(second), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    texts = _texts(root, skill)
    assert "new intro?" in texts and "old intro?" not in texts
    assert "old unit2?" in texts
    assert _ids(root, skill)["old unit2?"] == old_unit2
    failed = next(e for e in events if e["type"] == "skill_failed")
    assert "1 of 3 passes completed" in failed["message"]


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_failure_before_any_pass_completes_writes_nothing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    artifact = root / "Bio" / "study" / f"{skill}.json"
    before = artifact.read_bytes() if artifact.exists() else None

    def route(prompt: str) -> str:
        raise ProviderError("usage limit reached")

    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    assert "usage limit reached" in _failure(events)
    assert (artifact.read_bytes() if artifact.exists() else None) == before


# ---- a normal refresh after Build full keeps the thorough items of unchanged lectures ----

UNIT_3 = "digests/unit-3.md"


def _build_full(root: Path, skill: str, monkeypatch: pytest.MonkeyPatch) -> None:
    """A thorough run: three items per lecture and one synthesis item per lecture."""

    def route(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "synthesis":
            return _items(skill, [("Syn intro?", INTRO), ("Syn unit2?", UNIT_2)])
        digest = INTRO if which == "intro" else UNIT_2
        return _items(skill, [(f"Full {which} {i}?", digest) for i in range(3)])

    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )
    assert code == 0, events
    assert len(_texts(root, skill)) == 8


def _quick_refresh(
    root: Path, skill: str, monkeypatch: pytest.MonkeyPatch, *extra: str
) -> tuple[int, list[dict], _Routed]:
    """A normal whole-class refresh: one call that returns a small set per lecture."""
    provider = _Routed(
        lambda p: _items(
            skill,
            [("Quick intro?", INTRO), ("Quick unit2?", UNIT_2), ("Quick unit3?", UNIT_3)],
        )
    )
    code, events = _run_with(root, skill, provider, *extra, monkeypatch=monkeypatch)
    return code, events, provider


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_plain_refresh_after_build_full_keeps_the_thorough_items_of_unchanged_lectures(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    _build_full(root, skill, monkeypatch)
    before = _ids(root, skill)
    # One lecture changes and one arrives; the intro is untouched.
    (root / "Bio" / "digests" / "unit-2.md").write_text("# Unit 2\n\nEnzymes, revised.\n")
    (root / "Bio" / "digests" / "unit-3.md").write_text("# Unit 3\n\nGenetics.\n")

    code, events, provider = _quick_refresh(root, skill, monkeypatch)

    assert code == 0, events
    assert len(provider.calls) == 1
    texts = _texts(root, skill)
    assert sorted(texts) == sorted(
        ["Full intro 0?", "Full intro 1?", "Full intro 2?", "Syn intro?",
         "Quick unit2?", "Quick unit3?"]
    )
    after = _ids(root, skill)
    for kept in ("Full intro 0?", "Full intro 1?", "Full intro 2?", "Syn intro?"):
        assert after[kept] == before[kept]
    origins = json.loads((root / "Bio" / "study" / "origins.json").read_text())["items"]
    assert set(origins) == set(after.values())

    # The deck stays thorough on the next refresh too, with nothing changed since.
    code, events, _ = _quick_refresh(root, skill, monkeypatch, "--force")
    assert code == 0, events
    assert sorted(_texts(root, skill)) == sorted(texts)


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_plain_refresh_after_build_full_drops_synthesis_items_of_a_changed_lecture_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    _build_full(root, skill, monkeypatch)
    (root / "Bio" / "digests" / "intro.md").write_text("# Intro\n\nWelcome, revised.\n")

    code, events, _ = _quick_refresh(root, skill, monkeypatch)

    assert code == 0, events
    texts = _texts(root, skill)
    assert "Syn intro?" not in texts and "Full intro 0?" not in texts
    assert "Quick intro?" in texts
    assert "Syn unit2?" in texts
    assert {"Full unit2 0?", "Full unit2 1?", "Full unit2 2?"} <= set(texts)
    assert "Quick unit2?" not in texts


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_plain_refresh_of_a_deck_without_thorough_items_replaces_it_as_before(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    first = _Routed(lambda p: _items(skill, [("First intro?", INTRO), ("First unit2?", UNIT_2)]))
    code, events = _run_with(root, skill, first, "--force", monkeypatch=monkeypatch)
    assert code == 0, events

    second = _Routed(lambda p: _items(skill, [("Quick intro?", INTRO), ("Quick unit2?", UNIT_2)]))
    code, events = _run_with(root, skill, second, "--force", monkeypatch=monkeypatch)

    assert code == 0, events
    assert len(second.calls) == 1
    assert sorted(_texts(root, skill)) == ["Quick intro?", "Quick unit2?"]


# ---- a thorough run that fails before its synthesis pass keeps the old synthesis items ----


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_run_whose_synthesis_pass_fails_keeps_the_existing_synthesis_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    _build_full(root, skill, monkeypatch)
    old_syn = _ids(root, skill)["Syn intro?"]

    def second(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "synthesis":
            raise ProviderError("usage limit reached")
        return _items(skill, [(f"New {which}?", INTRO if which == "intro" else UNIT_2)])

    code, events = _run_with(
        root, skill, _Routed(second), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    assert sorted(_texts(root, skill)) == ["New intro?", "New unit2?", "Syn intro?", "Syn unit2?"]
    assert _ids(root, skill)["Syn intro?"] == old_syn
    assert "2 of 3 passes completed" in _failure(events)


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_run_whose_lecture_pass_fails_keeps_the_existing_synthesis_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    _build_full(root, skill, monkeypatch)

    def second(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "unit2":
            raise ProviderError("usage limit reached")
        return _items(skill, [("New intro?", INTRO)])

    code, events = _run_with(
        root, skill, _Routed(second), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    texts = _texts(root, skill)
    assert "Syn intro?" in texts and "Syn unit2?" in texts
    assert "New intro?" in texts and "Full intro 0?" not in texts
    assert {"Full unit2 0?", "Full unit2 1?", "Full unit2 2?"} <= set(texts)


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_run_that_completes_its_synthesis_pass_replaces_the_old_synthesis_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    _build_full(root, skill, monkeypatch)

    def second(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "synthesis":
            return _items(skill, [("New syn?", INTRO)])
        return _items(skill, [(f"New {which}?", INTRO if which == "intro" else UNIT_2)])

    code, events = _run_with(
        root, skill, _Routed(second), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 0, events
    assert sorted(_texts(root, skill)) == ["New intro?", "New syn?", "New unit2?"]


# ---- a scoped item a thorough run adopts survives later plain refreshes ----


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_scoped_item_adopted_by_build_full_survives_a_plain_refresh_with_its_id(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = build_ui_overhaul_root(tmp_path).root
    code, events = _run_with(
        root, skill, _Routed(lambda p: _items(skill, [("Scoped intro?", INTRO)])),
        "--digests", "Bio/digests/intro.md", "--force", monkeypatch=monkeypatch,
    )
    assert code == 0, events
    scoped_id = _ids(root, skill)["Scoped intro?"]

    def route(prompt: str) -> str:
        which = _which_pass(prompt)
        if which == "intro":
            # The intro pass repeats the scoped front, so the scoped item is the one kept.
            return _items(skill, [("Full intro 0?", INTRO), ("Scoped intro?", INTRO)])
        if which == "unit2":
            return _items(skill, [("Full unit2 0?", UNIT_2)])
        return _items(skill, [("Syn?", INTRO)])

    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )
    assert code == 0, events
    assert _ids(root, skill)["Scoped intro?"] == scoped_id

    code, events, _provider = _quick_refresh(root, skill, monkeypatch, "--force")

    assert code == 0, events
    assert _ids(root, skill)["Scoped intro?"] == scoped_id
    # The build-full items of unchanged lectures stay; only the lecture the run never
    # covered (unit-3) takes the quick refresh's item.
    assert sorted(_texts(root, skill)) == [
        "Full intro 0?", "Full unit2 0?", "Quick unit3?", "Scoped intro?", "Syn?",
    ]

    # ...and the next plain refresh still keeps it.
    code, events, _provider = _quick_refresh(root, skill, monkeypatch, "--force")
    assert code == 0, events
    assert _ids(root, skill)["Scoped intro?"] == scoped_id


# ---- chained synthesis windows: only a finished window replaces the old items it covers ----

_CHAIN_DIGESTS = {"intro": INTRO, "unit2": UNIT_2, "unit3": UNIT_3}


def _chain_root(tmp_path: Path) -> Path:
    """Three lectures of 60k characters: windows [intro, unit-2] and [unit-2, unit-3]."""
    root = build_ui_overhaul_root(tmp_path).root
    big = "x " * 30_000
    digests = root / "Bio" / "digests"
    (digests / "intro.md").write_text("# Intro\n\n" + big)
    (digests / "unit-2.md").write_text("# Unit 2\n\n" + big)
    (digests / "unit-3.md").write_text("# Unit 3\n\n" + big)
    return root


def _chain_lecture(prompt: str) -> str | None:
    for name, rel in _CHAIN_DIGESTS.items():
        if f"Cite every item to {rel}." in prompt:
            return name
    return None


def _chain_route(skill: str, prefix: str, synthesis_windows: list[object]):
    """Lecture passes answer ``<prefix> <lecture>?``; the nth synthesis call replays
    ``synthesis_windows[n]``: a list of (front, digest) pairs, or an exception to raise."""
    calls = {"n": 0}

    def route(prompt: str) -> str:
        name = _chain_lecture(prompt)
        if name is not None:
            return _items(skill, [(f"{prefix} {name}?", _CHAIN_DIGESTS[name])])
        reply = synthesis_windows[calls["n"]]
        calls["n"] += 1
        if isinstance(reply, Exception):
            raise reply
        return _items(skill, reply)

    return route, calls


def _build_chained_full(root: Path, skill: str, monkeypatch: pytest.MonkeyPatch) -> None:
    route, calls = _chain_route(
        skill,
        "Full",
        [
            [("Old syn A?", INTRO), ("Old syn C?", UNIT_2)],
            [("Old syn B?", UNIT_3)],
        ],
    )
    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )
    assert code == 0, events
    assert calls["n"] == 2


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_failed_second_synthesis_window_keeps_the_old_synthesis_items_it_would_have_replaced(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = _chain_root(tmp_path)
    _build_chained_full(root, skill, monkeypatch)
    old_ids = _ids(root, skill)

    route, _calls = _chain_route(
        skill,
        "New",
        [[("New syn A?", INTRO)], ProviderError("usage limit reached")],
    )
    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 1
    assert "4 of 5 passes completed" in _failure(events)
    # Only intro is covered by the finished window alone: its old synthesis item is replaced.
    # unit-3 is only in the failed window and unit-2 is also in it: those old items stay.
    assert sorted(_texts(root, skill)) == [
        "New intro?", "New syn A?", "New unit2?", "New unit3?",
        "Old syn B?", "Old syn C?",
    ]
    assert _ids(root, skill)["Old syn B?"] == old_ids["Old syn B?"]
    assert _ids(root, skill)["Old syn C?"] == old_ids["Old syn C?"]


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_thorough_run_that_completes_every_chained_synthesis_window_replaces_all_old_synthesis_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, skill: str
):
    root = _chain_root(tmp_path)
    _build_chained_full(root, skill, monkeypatch)

    route, _calls = _chain_route(
        skill, "New", [[("New syn A?", INTRO)], [("New syn B?", UNIT_3)]]
    )
    code, events = _run_with(
        root, skill, _Routed(route), "--thorough", "--force", monkeypatch=monkeypatch
    )

    assert code == 0, events
    assert sorted(_texts(root, skill)) == [
        "New intro?", "New syn A?", "New syn B?", "New unit2?", "New unit3?",
    ]


# ---- a lecture that grew or was rebuilt, and the next normal refresh (RFC Outcome 2, D4) ----

import dataclasses  # noqa: E402

from arbor_worker.alignment import PageRange  # noqa: E402
from arbor_worker.events import EventEmitter  # noqa: E402
from arbor_worker.pipeline import run_update  # noqa: E402
from arbor_worker.settings import default_settings  # noqa: E402
from arbor_worker.source_flags import set_flag, update_flags  # noqa: E402
from tests.prompt_marked_fake import PromptMarkedFake  # noqa: E402

DIGEST_MD = (
    "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
    "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
)


def _update(root: Path, digest_md: str = DIGEST_MD, **kwargs):
    """One digest job, as the Update button runs it, on the fake provider."""
    settings = dataclasses.replace(default_settings(), pdf_render_dpi=72)
    return run_update(
        root, "m", PromptMarkedFake(digest_md), EventEmitter(io.StringIO()), settings, **kwargs
    )


def _the_digest(root: Path) -> str:
    [digest] = sorted((root / "Bio" / "digests").glob("*.md"))
    return f"digests/{digest.name}"


def _thorough_lecture(
    git_repo: Path, make_pdf, skill: str, monkeypatch
) -> tuple[str, dict[str, str]]:
    """A two-page PDF digested into one lecture, then a Build full run over it: two thorough
    items. Returns the lecture's digest path and the items' ids by text."""
    course = git_repo / "Bio"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=2)
    assert _update(git_repo).processed == 1
    digest = _the_digest(git_repo)
    route = _Routed(
        lambda prompt: _items(skill, [("Thorough one?", digest), ("Thorough two?", digest)])
    )
    code, events = _run_with(
        git_repo, skill, route, "--thorough", "--force", monkeypatch=monkeypatch
    )
    assert code == 0, events
    ids = _ids(git_repo, skill)
    assert sorted(ids) == ["Thorough one?", "Thorough two?"]
    return digest, ids


def _normal_refresh(root: Path, skill: str, digest: str, monkeypatch) -> None:
    """The refresh auto-generate starts after an Update: a whole-class run, not thorough."""
    route = _Routed(lambda prompt: _items(skill, [("Ordinary?", digest)]))
    code, events = _run_with(root, skill, route, monkeypatch=monkeypatch)
    assert code == 0, events


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_a_lecture_that_grew_keeps_its_thorough_items_through_the_next_normal_refresh(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch, skill: str
):
    digest, before = _thorough_lecture(git_repo, make_pdf, skill, monkeypatch)

    make_pdf(git_repo / "Bio" / "mega.pdf", pages=5)
    grown = _update(
        git_repo, DIGEST_MD + "\nThe new pages.\n",
        selections={"Bio/mega.pdf": [PageRange(3, 5)]},
    )
    assert grown.processed == 1
    assert _the_digest(git_repo) == digest  # the grown file still gives the one lecture
    _normal_refresh(git_repo, skill, digest, monkeypatch)

    after = _ids(git_repo, skill)
    assert after["Thorough one?"] == before["Thorough one?"]
    assert after["Thorough two?"] == before["Thorough two?"]


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_a_replaced_lecture_loses_its_thorough_items(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch, skill: str
):
    from arbor_worker.commands import replace_lecture

    digest, before = _thorough_lecture(git_repo, make_pdf, skill, monkeypatch)

    replace_lecture(git_repo, "Bio", digest)  # confirms Replace: removes the lecture's items
    make_pdf(git_repo / "Bio" / "mega.pdf", pages=2, text="The new file")
    assert _update(git_repo, DIGEST_MD + "\nThe new file.\n").processed == 1  # Replace's rebuild
    _normal_refresh(git_repo, skill, digest, monkeypatch)

    assert _ids(git_repo, skill).keys() == {"Ordinary?"}
    assert not set(before.values()) & set(_ids(git_repo, skill).values())


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_update_on_a_different_file_keeps_its_lectures_thorough_items(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch, skill: str
):
    """Update chosen for a file that looks different is sent as `rebuild`; its lecture is rebuilt
    in place and "its cards and progress stay" (D3), thorough ones too."""
    digest, before = _thorough_lecture(git_repo, make_pdf, skill, monkeypatch)

    make_pdf(git_repo / "Bio" / "mega.pdf", pages=2, text="A different file")
    set_flag(git_repo, "Bio/mega.pdf", "rebuild")
    assert _update(git_repo, DIGEST_MD + "\nA different file.\n").processed == 1
    assert _the_digest(git_repo) == digest  # rebuilt in the lecture's place
    _normal_refresh(git_repo, skill, digest, monkeypatch)

    after = _ids(git_repo, skill)
    assert after["Thorough one?"] == before["Thorough one?"]
    assert after["Thorough two?"] == before["Thorough two?"]


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_keep_progress_on_an_unfinished_replace_keeps_its_lectures_thorough_items(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch, skill: str
):
    """"Keep progress" swaps `replace_pending` for `rebuild` with the lecture's items untouched
    (the Replace was never confirmed), and its rebuild keeps them, as the dialog says."""
    digest, before = _thorough_lecture(git_repo, make_pdf, skill, monkeypatch)

    make_pdf(git_repo / "Bio" / "mega.pdf", pages=5)
    update_flags(git_repo, "Bio/mega.pdf", set=["replace_pending"])  # the upload chose Replace
    update_flags(git_repo, "Bio/mega.pdf", set=["rebuild"], clear=["replace_pending"])  # Keep progress
    assert _update(git_repo, DIGEST_MD + "\nThe new pages.\n").processed == 1
    assert _the_digest(git_repo) == digest
    _normal_refresh(git_repo, skill, digest, monkeypatch)

    after = _ids(git_repo, skill)
    assert after["Thorough one?"] == before["Thorough one?"]
    assert after["Thorough two?"] == before["Thorough two?"]


@pytest.mark.parametrize("skill", ["flashcards", "quiz"])
def test_a_different_file_digested_over_ssh_loses_its_thorough_items(
    git_repo: Path, make_pdf, monkeypatch: pytest.MonkeyPatch, skill: str
):
    """An SSH job holds a different file back from no one (D23): it is digested with no
    `rebuild` flag, and its lecture starts again as it did in 0.6.2."""
    digest, before = _thorough_lecture(git_repo, make_pdf, skill, monkeypatch)

    make_pdf(git_repo / "Bio" / "mega.pdf", pages=2, text="A different file")
    assert _update(
        git_repo, DIGEST_MD + "\nA different file.\n", hold_back_different=False
    ).processed == 1
    _normal_refresh(git_repo, skill, digest, monkeypatch)

    assert _ids(git_repo, skill).keys() == {"Ordinary?"}
    assert not set(before.values()) & set(_ids(git_repo, skill).values())
