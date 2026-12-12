from __future__ import annotations

import contextlib
import io
import json
import subprocess
from pathlib import Path

import pytest
from pydantic import ValidationError

from arbor_worker import cli
from arbor_worker.events import parse_lines
from arbor_worker.provider.base import ProviderResult
from arbor_worker.skills import SKILLS


def _card(
    front: str,
    *,
    digest: str = "digests/2026-08-15.md",
    card_id: str | None = None,
) -> dict:
    card = {
        "front": front,
        "back": f"Answer for {front}",
        "tags": ["biology"],
        "source": {"digest": digest, "heading": "Cells"},
    }
    if card_id is not None:
        card["id"] = card_id
    return card


def _deck(*cards: dict) -> dict:
    return {
        "schema_version": 1,
        "course": "Biology",
        "cards": list(cards),
    }


def _write_digest(root: Path) -> None:
    digest = root / "Biology" / "digests" / "2026-08-15.md"
    digest.parent.mkdir(parents=True)
    digest.write_text("# Cells\n\nCells divide.\n")


def _run_generate(root: Path, *extra: str) -> tuple[int, list[dict]]:
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = cli.main(
            [
                "generate",
                "--root",
                str(root),
                "--course",
                "Biology",
                "--skill",
                "flashcards",
                "--provider",
                "fake",
                *extra,
            ]
        )
    return code, parse_lines(out.getvalue())


def _head(root: Path) -> str:
    return subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        capture_output=True,
        check=True,
        text=True,
    ).stdout.strip()


def _valid_fake_deck() -> str:
    return json.dumps(
        _deck(
            _card("What is a cell?", card_id="model-junk"),
            _card("What does mitosis produce?"),
        )
    )


def _skill():
    return SKILLS["flashcards"]


def test_validate_assigns_stable_ids_and_ignores_model_ids():
    skill = _skill()

    first = skill.validate(_deck(_card("  What   Is A Cell?  ", card_id="junk")))
    same = skill.validate(_deck(_card("what is a cell?")))
    different_digest = skill.validate(
        _deck(_card("what is a cell?", digest="digests/2026-08-16.md"))
    )

    assert first.cards[0].id.startswith("fc_")
    assert len(first.cards[0].id) == 11
    assert first.cards[0].id != "junk"
    assert first.cards[0].id == same.cards[0].id
    assert first.cards[0].id != different_digest.cards[0].id


@pytest.mark.parametrize(
    "payload",
    [
        _deck(),
        _deck(_card("")),
        _deck(
            {
                "front": "What is a cell?",
                "back": "The basic unit of life.",
                "source": {},
            }
        ),
    ],
)
def test_validate_rejects_invalid_cards(payload: dict):
    with pytest.raises(ValidationError):
        _skill().validate(payload)


def test_generate_writes_flashcards_manifest_and_commit(git_repo: Path, monkeypatch):
    _write_digest(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_deck())

    code, events = _run_generate(git_repo)

    assert code == 0
    artifact = json.loads(
        (git_repo / "Biology" / "study" / "flashcards.json").read_text()
    )
    assert len(artifact["cards"]) == 2
    assert all(card["id"].startswith("fc_") for card in artifact["cards"])
    manifest = json.loads(
        (git_repo / "Biology" / "study" / "manifest.json").read_text()
    )
    assert manifest["artifacts"]["flashcards"]["file"] == "flashcards.json"
    subject = subprocess.run(
        ["git", "-C", str(git_repo), "log", "-1", "--pretty=%s"],
        capture_output=True,
        check=True,
        text=True,
    ).stdout.strip()
    assert subject == "study: Biology flashcards"
    assert "skill_done" in [event["type"] for event in events]


def test_second_generate_skips_unchanged_digests(git_repo: Path, monkeypatch):
    _write_digest(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_deck())
    first_code, _ = _run_generate(git_repo)
    assert first_code == 0
    prior_head = _head(git_repo)

    code, events = _run_generate(git_repo)

    assert code == 0
    assert [event["type"] for event in events] == ["skill_stale_skipped"]
    assert _head(git_repo) == prior_head


def test_force_regenerates_with_stable_ids(git_repo: Path, monkeypatch):
    _write_digest(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_deck())
    first_code, _ = _run_generate(git_repo)
    assert first_code == 0
    artifact_path = git_repo / "Biology" / "study" / "flashcards.json"
    first_ids = [card["id"] for card in json.loads(artifact_path.read_text())["cards"]]

    refreshed = _deck(
        _card("What is a cell?", card_id="different-junk"),
        _card("What does mitosis produce?"),
        _card("What is meiosis?"),
    )
    monkeypatch.setenv("ARBOR_FAKE_MD", json.dumps(refreshed))
    code, events = _run_generate(git_repo, "--force")
    second_ids = [card["id"] for card in json.loads(artifact_path.read_text())["cards"]]

    assert code == 0
    assert "skill_done" in [event["type"] for event in events]
    assert second_ids[:2] == first_ids


def test_invalid_json_leaves_prior_flashcards_untouched(
    git_repo: Path, monkeypatch
):
    _write_digest(git_repo)
    artifact_path = git_repo / "Biology" / "study" / "flashcards.json"
    artifact_path.parent.mkdir()
    artifact_path.write_bytes(b'{"prior":true}\n')
    prior = artifact_path.read_bytes()
    monkeypatch.setenv("ARBOR_FAKE_MD", "not json")

    code, events = _run_generate(git_repo)

    assert code == 1
    assert [event["type"] for event in events].count("skill_progress") == 2
    assert events[-1]["type"] == "skill_failed"
    assert artifact_path.read_bytes() == prior


def test_generate_splits_oversized_input_per_digest_and_deduplicates(
    git_repo: Path, monkeypatch
):
    first = git_repo / "Biology" / "digests" / "2026-08-15.md"
    first.parent.mkdir(parents=True)
    first.write_text("a" * 100_001)
    (first.parent / "2026-08-16.md").write_text("# Mitosis\n")
    requests = []

    class CountingProvider:
        name = "counting"

        def run(self, request):
            requests.append(request)
            return ProviderResult(markdown=_valid_fake_deck())

    monkeypatch.setattr(
        "arbor_worker.provider.registry.FakeProvider",
        lambda markdown, models=None, available=True: CountingProvider(),
    )

    code, _ = _run_generate(git_repo)

    assert code == 0
    assert len(requests) == 2
    artifact = json.loads(
        (git_repo / "Biology" / "study" / "flashcards.json").read_text()
    )
    assert len(artifact["cards"]) == 2


# --- whole-class merge adopts a lecture's scoped cards -----------------------------

_LEC_A = "digests/2026-08-15.md"
_LEC_B = "digests/2026-08-16.md"


def _merge_course(tmp_path: Path) -> Path:
    course_dir = tmp_path / "Biology"
    (course_dir / "digests").mkdir(parents=True)
    for name in ("2026-08-15.md", "2026-08-16.md"):
        (course_dir / "digests" / name).write_text("# Lecture\n\nBody.\n")
    return course_dir


def _merge(existing_cards, origins, fresh_cards, course_dir):
    from arbor_worker.skills.flashcards import merge_full_run_deck

    skill = _skill()
    existing = skill.validate(_deck(*existing_cards))
    fresh = skill.validate(_deck(*fresh_cards))
    return existing, merge_full_run_deck(fresh, existing, origins, course_dir)


def test_merge_scoped_card_suppresses_reworded_fresh_card_and_becomes_full(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    scoped = _card("What is a cell?", digest=_LEC_A)
    existing, (merged, origins, added) = _merge(
        [scoped],
        {_skill().validate(_deck(scoped)).cards[0].id: "scoped"},
        [_card("Define a cell.", digest=_LEC_A)],
        course_dir,
    )
    scoped_id = existing.cards[0].id
    assert [c.id for c in merged.cards] == [scoped_id]
    assert origins[scoped_id] == "full"
    assert added == []


def test_merge_course_prefixed_scoped_citation_suppresses_unprefixed_fresh_card(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    scoped = _card("What is a cell?", digest=f"Biology/{_LEC_A}")
    scoped_id = _skill().validate(_deck(scoped)).cards[0].id
    _, (merged, origins, added) = _merge(
        [scoped],
        {scoped_id: "scoped"},
        [_card("Define a cell.", digest=_LEC_A)],
        course_dir,
    )
    assert [c.id for c in merged.cards] == [scoped_id]
    assert origins[scoped_id] == "full"
    assert added == []


@pytest.mark.parametrize("origin", ["manual", "text"])
def test_merge_manual_and_text_cards_do_not_suppress_fresh_cards(
    tmp_path: Path, origin: str
):
    course_dir = _merge_course(tmp_path)
    kept = _card("Kept note?", digest=_LEC_A)
    kept_id = _skill().validate(_deck(kept)).cards[0].id
    fresh = _card("Fresh card?", digest=_LEC_A)
    fresh_id = _skill().validate(_deck(fresh)).cards[0].id
    _, (merged, origins, added) = _merge(
        [kept], {kept_id: origin}, [fresh], course_dir
    )
    assert {c.id for c in merged.cards} == {kept_id, fresh_id}
    assert origins[kept_id] == origin
    assert origins[fresh_id] == "full"
    assert added == [fresh_id]


def test_merge_scoped_card_leaves_other_lectures_fresh_cards_added(tmp_path: Path):
    course_dir = _merge_course(tmp_path)
    scoped = _card("What is a cell?", digest=_LEC_A)
    scoped_id = _skill().validate(_deck(scoped)).cards[0].id
    other = _card("What is mitosis?", digest=_LEC_B)
    other_id = _skill().validate(_deck(other)).cards[0].id
    _, (merged, origins, added) = _merge(
        [scoped],
        {scoped_id: "scoped"},
        [_card("Define a cell.", digest=_LEC_A), other],
        course_dir,
    )
    assert [c.id for c in merged.cards] == [scoped_id, other_id]
    assert origins[scoped_id] == "full"
    assert origins[other_id] == "full"
    assert added == [other_id]


def test_merge_covered_lecture_still_takes_fresh_cards_already_in_deck(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    stable = _card("What is a cell?", digest=_LEC_A)
    scoped = _card("Define a cell.", digest=_LEC_A)
    skill = _skill()
    stable_id, scoped_id = (
        c.id for c in skill.validate(_deck(stable, scoped)).cards
    )
    reworded = _card("Reworded cell?", digest=_LEC_A)
    _, (merged, origins, added) = _merge(
        [stable, scoped],
        {scoped_id: "scoped"},
        [stable, reworded],
        course_dir,
    )
    # The stable full card keeps its id (and review progress); the scoped card is
    # adopted; the reworded fresh card is a new near-duplicate and is dropped.
    assert {c.id for c in merged.cards} == {stable_id, scoped_id}
    assert origins[scoped_id] == "full"
    assert origins[stable_id] == "full"
    assert added == []


def test_synthesis_windows_group_neighbouring_lectures_within_the_budget():
    from arbor_worker.skills.flashcards import synthesis_windows

    lectures = [("digests/a.md", "aaaa"), ("digests/b.md", "bbbb"), ("digests/c.md", "cccc")]

    assert synthesis_windows(lectures, character_budget=100) == ["aaaa\n\nbbbb\n\ncccc"]
    # a+b fit 9 characters; c does not, so the next window starts at b to link b and c.
    assert synthesis_windows(lectures, character_budget=9) == [
        "aaaa\n\nbbbb",
        "bbbb\n\ncccc",
    ]
    # No two lectures fit 4 characters: each pair gets a window of trimmed lectures.
    assert synthesis_windows(lectures, character_budget=4) == ["aa\n\nbb", "bb\n\ncc"]


def test_synthesis_windows_link_every_pair_of_neighbouring_large_lectures():
    from arbor_worker.skills.flashcards import CHARACTER_BUDGET, synthesis_windows

    def lectures(count: int) -> list[tuple[str, str]]:
        # Each lecture is over half the budget, so no two fit whole.
        return [
            (f"digests/{n}.md", f"# digests/{n}.md\n\n" + str(n) * 60_000)
            for n in range(count)
        ]

    assert synthesis_windows(lectures(1)) == []
    for count in (2, 3):
        windows = synthesis_windows(lectures(count))
        assert windows, count
        for window in windows:
            assert len(window) <= CHARACTER_BUDGET + 2
        for n in range(count - 1):
            assert any(
                f"digests/{n}.md" in window and f"digests/{n + 1}.md" in window
                for window in windows
            ), (count, n)


def test_synthesis_windows_chain_each_window_from_the_previous_windows_last_lecture():
    from arbor_worker.skills.flashcards import synthesis_windows

    lectures = [(f"digests/{n}.md", f"<{n}>" * 10) for n in range(5)]  # 30 characters each

    windows = synthesis_windows(lectures, character_budget=70)

    assert windows == [
        "\n\n".join(text for _rel, text in lectures[0:2]),
        "\n\n".join(text for _rel, text in lectures[1:3]),
        "\n\n".join(text for _rel, text in lectures[2:4]),
        "\n\n".join(text for _rel, text in lectures[3:5]),
    ]


# --- a lecture rewritten in place carries its thorough markers to its new hash ---------


def _sha(path: Path) -> str:
    import hashlib

    return hashlib.sha256(path.read_bytes()).hexdigest()


def _write_origins(course_dir: Path, items: dict[str, str]) -> Path:
    from arbor_worker.skills.flashcards import write_study_origins

    path = course_dir / "study" / "origins.json"
    write_study_origins(path, items)
    return path


def _write_deck(course_dir: Path, *cards: dict) -> list[str]:
    """`study/flashcards.json` holding these cards, as a run leaves it; returns their ids."""
    deck = _skill().validate(_deck(*cards))
    (course_dir / "study").mkdir(exist_ok=True)
    (course_dir / "study" / "flashcards.json").write_text(deck.model_dump_json(by_alias=True))
    return [card.id for card in deck.cards]


def test_carried_markers_keep_the_thorough_card_and_its_id_through_a_normal_merge(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import (
        carry_thorough_markers,
        load_study_origins,
        merge_full_run_deck,
        thorough_origin,
    )

    course_dir = _merge_course(tmp_path)
    digest = course_dir / "digests" / "2026-08-15.md"
    other_digest = course_dir / "digests" / "2026-08-16.md"
    other_digest.write_text("# Mitosis\n\nCells divide.\n")  # its own text, so its own hash
    old_sha = _sha(digest)
    thorough = _card("What is a cell?", digest=_LEC_A)
    synthesis = _card("How do cells and mitosis connect?", digest=_LEC_A)
    other = _card("What is mitosis?", digest=_LEC_B)
    ids = [c.id for c in _skill().validate(_deck(thorough, synthesis, other)).cards]
    path = _write_origins(
        course_dir,
        {
            ids[0]: thorough_origin("thorough", old_sha),
            ids[1]: thorough_origin("synthesis", old_sha),
            ids[2]: thorough_origin("thorough", _sha(other_digest)),
        },
    )
    digest.write_text(digest.read_text() + "\nThe pages the file grew by.\n")  # rewritten in place
    new_sha = _sha(digest)

    assert carry_thorough_markers(tmp_path, "Biology", {old_sha: new_sha}) is True

    origins = load_study_origins(path)
    assert origins[ids[0]] == thorough_origin("thorough", new_sha)
    assert origins[ids[1]] == thorough_origin("synthesis", new_sha)
    assert origins[ids[2]] == thorough_origin("thorough", _sha(other_digest))
    existing = _skill().validate(_deck(thorough, synthesis, other))
    fresh = _skill().validate(_deck(_card("Define a cell.", digest=_LEC_A)))
    merged, _, added = merge_full_run_deck(
        fresh, existing, origins, course_dir,
        lecture_hashes={_LEC_A: new_sha, _LEC_B: _sha(other_digest)},
    )
    assert [c.id for c in merged.cards] == ids
    assert added == []


def test_a_marker_that_names_another_hash_is_not_carried(tmp_path: Path):
    from arbor_worker.skills.flashcards import carry_thorough_markers

    course_dir = _merge_course(tmp_path)
    path = _write_origins(
        course_dir, {"fc_11111111": f"thorough:{'a' * 64}", "fc_22222222": "full"}
    )
    before = path.read_bytes()

    assert carry_thorough_markers(tmp_path, "Biology", {"b" * 64: "c" * 64}) is False

    assert path.read_bytes() == before


def test_carrying_markers_with_no_origins_file_writes_nothing(tmp_path: Path):
    from arbor_worker.skills.flashcards import carry_thorough_markers

    course_dir = _merge_course(tmp_path)

    assert carry_thorough_markers(tmp_path, "Biology", {"a" * 64: "b" * 64}) is False

    assert not (course_dir / "study").exists()


def test_carrying_markers_leaves_an_unreadable_origins_file_as_it_was(tmp_path: Path):
    from arbor_worker.skills.flashcards import carry_thorough_markers

    course_dir = _merge_course(tmp_path)
    path = course_dir / "study" / "origins.json"
    path.parent.mkdir()
    path.write_text("{not json")

    with pytest.raises(ValueError):
        carry_thorough_markers(tmp_path, "Biology", {"a" * 64: "b" * 64})

    assert path.read_text() == "{not json"


def test_carrying_markers_moves_only_the_rewritten_lectures_items(tmp_path: Path):
    """Two lectures with byte-identical digests share one hash: growing A moves A's markers and
    leaves B's, whose digest was not rewritten, on the hash B still has."""
    from arbor_worker.skills.flashcards import (
        carry_thorough_markers,
        load_study_origins,
        merge_full_run_deck,
        thorough_origin,
    )

    course_dir = _merge_course(tmp_path)
    digest_a = course_dir / "digests" / "2026-08-15.md"
    digest_b = course_dir / "digests" / "2026-08-16.md"
    digest_b.write_bytes(digest_a.read_bytes())
    shared_sha = _sha(digest_a)
    card_a = _card("What is a cell?", digest=_LEC_A)
    card_b = _card("What is mitosis?", digest=_LEC_B)
    id_a, id_b = _write_deck(course_dir, card_a, card_b)
    path = _write_origins(
        course_dir,
        {
            id_a: thorough_origin("thorough", shared_sha),
            id_b: thorough_origin("thorough", shared_sha),
        },
    )
    digest_a.write_text(digest_a.read_text() + "\nThe pages the file grew by.\n")
    grown_sha = _sha(digest_a)

    assert carry_thorough_markers(tmp_path, "Biology", {shared_sha: grown_sha}) is True

    origins = load_study_origins(path)
    assert origins == {
        id_a: thorough_origin("thorough", grown_sha),
        id_b: thorough_origin("thorough", shared_sha),
    }
    merged, _, added = merge_full_run_deck(
        _skill().validate(_deck(_card("Define a cell.", digest=_LEC_A))),
        _skill().validate(_deck(card_a, card_b)),
        origins,
        course_dir,
        lecture_hashes={_LEC_A: grown_sha, _LEC_B: shared_sha},
    )
    assert [c.id for c in merged.cards] == [id_a, id_b]
    assert added == []


def test_a_marker_no_deck_places_is_not_carried_while_another_lecture_has_its_hash(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import carry_thorough_markers

    course_dir = _merge_course(tmp_path)
    digest_a = course_dir / "digests" / "2026-08-15.md"
    shared_sha = _sha(digest_a)  # the other lecture's digest has the same bytes
    path = _write_origins(course_dir, {"fc_11111111": f"thorough:{shared_sha}"})
    before = path.read_bytes()
    digest_a.write_text(digest_a.read_text() + "\nThe pages the file grew by.\n")

    assert carry_thorough_markers(tmp_path, "Biology", {shared_sha: _sha(digest_a)}) is False

    assert path.read_bytes() == before


def test_carrying_markers_reads_no_deck_while_no_other_lecture_has_the_old_hash(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import carry_thorough_markers, load_study_origins

    course_dir = _merge_course(tmp_path)
    digest_a = course_dir / "digests" / "2026-08-15.md"
    old_sha = _sha(digest_a)
    (course_dir / "digests" / "2026-08-16.md").write_text("# Mitosis\n\nCells divide.\n")
    path = _write_origins(course_dir, {"fc_11111111": f"thorough:{old_sha}"})
    (course_dir / "study" / "flashcards.json").write_text("{not json")
    digest_a.write_text(digest_a.read_text() + "\nThe pages the file grew by.\n")
    new_sha = _sha(digest_a)

    assert carry_thorough_markers(tmp_path, "Biology", {old_sha: new_sha}) is True

    assert load_study_origins(path) == {"fc_11111111": f"thorough:{new_sha}"}


def test_carrying_markers_leaves_origins_as_they_were_when_the_deck_is_unreadable(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import carry_thorough_markers

    course_dir = _merge_course(tmp_path)
    digest_a = course_dir / "digests" / "2026-08-15.md"
    shared_sha = _sha(digest_a)  # the other lecture's digest has the same bytes
    path = _write_origins(course_dir, {"fc_11111111": f"thorough:{shared_sha}"})
    before = path.read_bytes()
    (course_dir / "study" / "flashcards.json").write_text("{not json")
    digest_a.write_text(digest_a.read_text() + "\nThe pages the file grew by.\n")

    with pytest.raises(ValueError):
        carry_thorough_markers(tmp_path, "Biology", {shared_sha: _sha(digest_a)})

    assert path.read_bytes() == before
