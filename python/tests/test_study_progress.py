from __future__ import annotations

import io
import json
import contextlib
import subprocess
import threading
import uuid
from datetime import datetime, timedelta
from pathlib import Path
from unittest.mock import patch

import pytest

from arbor_worker import cli
from arbor_worker.events import parse_lines
from arbor_worker.recommendations import _load_progress_doc
from tests.ui_overhaul_fixtures import build_ui_overhaul_root
from arbor_worker.study_progress import (
    StudyProgressError,
    parse_utc_now,
    progress_path,
    study_progress_digest_stats,
    study_progress_due,
    study_progress_grade,
    study_progress_quiz,
    study_progress_show,
    study_progress_weak,
)

CLOCK = parse_utc_now("2026-10-17T12:00:00Z")


def _course_dir(root: Path, course: str = "Biology") -> Path:
    path = root / course
    path.mkdir(parents=True, exist_ok=True)
    (path / "study").mkdir(exist_ok=True)
    return path


def _write_deck(root: Path, card_ids: list[str], sources: dict[str, dict] | None = None) -> None:
    cards = []
    for card_id in card_ids:
        src = (sources or {}).get(
            card_id,
            {"digest": "digests/a.md", "heading": "Cells"},
        )
        cards.append(
            {
                "id": card_id,
                "front": f"Q {card_id}",
                "back": f"A {card_id}",
                "source": src,
            }
        )
    payload = {"schema_version": 1, "course": "Biology", "cards": cards}
    (root / "Biology" / "study" / "flashcards.json").write_text(
        json.dumps(payload) + "\n",
        encoding="utf-8",
    )


def _run_cli(argv: list[str]) -> tuple[int, str, str]:
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()


def test_mastered_sm2_lite_new_and_repeat(git_repo: Path):
    _course_dir(git_repo)
    doc = study_progress_grade(
        git_repo, "Biology", "fc_new", "mastered", now=CLOCK,
        digest="digests/a.md", heading="Cells",
    )
    card = doc["cards"]["fc_new"]
    assert card["seen"] == 1
    assert card["correct"] == 1
    assert card["wrong"] == 0
    assert card["ease"] == 2.5
    assert card["interval_days"] == 1
    assert card["due_at"] == "2026-10-18T12:00:00Z"

    doc = study_progress_grade(
        git_repo, "Biology", "fc_new", "mastered", now=CLOCK,
    )
    card = doc["cards"]["fc_new"]
    assert card["interval_days"] == 2.5
    assert card["due_at"] == "2026-10-20T00:00:00Z"


def test_wrong_on_new_card(git_repo: Path):
    _course_dir(git_repo)
    doc = study_progress_grade(
        git_repo, "Biology", "fc_wrong", "wrong", now=CLOCK,
    )
    card = doc["cards"]["fc_wrong"]
    assert card["interval_days"] == 0
    assert card["ease"] == 2.5
    assert card["due_at"] == "2026-10-17T12:10:00Z"
    assert card["wrong"] == 1


def test_again_behavior(git_repo: Path):
    _course_dir(git_repo)
    doc = study_progress_grade(git_repo, "Biology", "fc_again", "again", now=CLOCK)
    assert doc["cards"]["fc_again"]["due_at"] is None
    assert doc["cards"]["fc_again"]["seen"] == 1

    study_progress_grade(
        git_repo, "Biology", "fc_again", "mastered", now=CLOCK,
        digest="d.md", heading="H",
    )
    before = json.loads(progress_path(git_repo, "Biology").read_text())["cards"]["fc_again"]
    doc = study_progress_grade(git_repo, "Biology", "fc_again", "again", now=CLOCK)
    after = doc["cards"]["fc_again"]
    assert after["due_at"] == before["due_at"]
    assert after["interval_days"] == before["interval_days"]
    assert after["seen"] == before["seen"] + 1


def test_mastered_uses_stored_ease(git_repo: Path):
    _course_dir(git_repo)
    path = progress_path(git_repo, "Biology")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "cards": {
                    "fc_ease": {
                        "seen": 2,
                        "correct": 2,
                        "wrong": 0,
                        "due_at": "2026-10-17T12:00:00Z",
                        "interval_days": 1,
                        "ease": 2.0,
                    }
                },
                "questions": {},
            }
        )
        + "\n",
        encoding="utf-8",
    )
    doc = study_progress_grade(git_repo, "Biology", "fc_ease", "mastered", now=CLOCK)
    assert doc["cards"]["fc_ease"]["interval_days"] == 2.0


def test_due_list_order_and_timing(git_repo: Path):
    _course_dir(git_repo)
    _write_deck(git_repo, ["fc_due", "fc_later", "fc_soon", "fc_none", "fc_noentry"])
    path = progress_path(git_repo, "Biology")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "cards": {
                    "fc_due": {
                        "seen": 1,
                        "correct": 1,
                        "wrong": 0,
                        "due_at": "2026-10-17T11:00:00Z",
                        "interval_days": 1,
                        "ease": 2.5,
                    },
                    "fc_later": {
                        "seen": 1,
                        "correct": 1,
                        "wrong": 0,
                        "due_at": "2026-10-18T12:00:00Z",
                        "interval_days": 1,
                        "ease": 2.5,
                    },
                    "fc_soon": {
                        "seen": 1,
                        "correct": 0,
                        "wrong": 1,
                        "due_at": "2026-10-17T12:10:00Z",
                        "interval_days": 0,
                        "ease": 2.5,
                    },
                    "fc_none": {
                        "seen": 0,
                        "correct": 0,
                        "wrong": 0,
                        "due_at": None,
                        "interval_days": 0,
                        "ease": 2.5,
                    },
                },
                "questions": {},
            }
        )
        + "\n",
        encoding="utf-8",
    )
    due = study_progress_due(git_repo, "Biology", now=CLOCK)
    assert due["due_ids"] == ["fc_due", "fc_none", "fc_noentry"]
    assert due["count"] == 3
    assert due["deck_count"] == 5

    later = CLOCK + timedelta(minutes=11)
    due_later = study_progress_due(git_repo, "Biology", now=later)
    assert due_later["due_ids"] == ["fc_due", "fc_soon", "fc_none", "fc_noentry"]


def test_migration_from_legacy(git_repo: Path, git):
    _course_dir(git_repo)
    legacy_dir = git_repo / ".arbor" / "progress"
    legacy_dir.mkdir(parents=True)
    flash_legacy = legacy_dir / "Biology.flashcards.json"
    quiz_legacy = legacy_dir / "Biology.quiz.json"
    flash_legacy.write_text(
        json.dumps({"fc_mig": {"seen": 3, "correct": 2, "wrong": 1}}) + "\n",
        encoding="utf-8",
    )
    quiz_legacy.write_text(
        json.dumps({"q_mig": {"seen": 1, "correct": 0, "wrong": 1}}) + "\n",
        encoding="utf-8",
    )
    flash_bytes_before = flash_legacy.read_bytes()
    quiz_bytes_before = quiz_legacy.read_bytes()

    _write_deck(
        git_repo,
        ["fc_mig"],
        {"fc_mig": {"digest": "digests/a.md", "heading": "Cells"}},
    )
    (git_repo / "Biology" / "study" / "quiz.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "questions": [
                    {
                        "id": "q_mig",
                        "type": "multiple_choice",
                        "prompt": "P?",
                        "choices": ["a", "b", "c", "d"],
                        "answer_index": 0,
                        "explanation": "because",
                        "source": {"digest": "digests/a.md", "heading": "Cells"},
                    }
                ],
            }
        )
        + "\n",
        encoding="utf-8",
    )

    doc = study_progress_show(git_repo, "Biology")
    progress = progress_path(git_repo, "Biology")
    assert progress.is_file()
    first_bytes = progress.read_bytes()
    card = doc["cards"]["fc_mig"]
    assert card["seen"] == 3 and card["correct"] == 2 and card["wrong"] == 1
    assert card["due_at"] is None and card["interval_days"] == 0 and card["ease"] == 2.5
    assert doc["questions"]["q_mig"]["wrong"] == 1

    doc2 = study_progress_show(git_repo, "Biology")
    assert progress.read_bytes() == first_bytes
    assert doc2 == doc
    assert flash_legacy.read_bytes() == flash_bytes_before
    assert quiz_legacy.read_bytes() == quiz_bytes_before

    graded = study_progress_grade(git_repo, "Biology", "fc_mig", "mastered", now=CLOCK)
    assert graded["cards"]["fc_mig"]["correct"] == 3
    assert graded["questions"]["q_mig"]["wrong"] == 1


def test_weak_topics_ranking(git_repo: Path):
    _course_dir(git_repo)
    (git_repo / "Biology" / "study" / "concepts.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "nodes": [
                    {
                        "id": "light",
                        "name": "Light reactions",
                        "summary": "Photosynthesis light stage.",
                        "kind": "concept",
                        "sources": [{"digest": "digests/a.md", "heading": "Light"}],
                    },
                    {
                        "id": "fig1",
                        "name": "Diagram",
                        "summary": "Skip figures.",
                        "kind": "figure",
                        "sources": [{"digest": "digests/a.md", "heading": "Light"}],
                    },
                ],
                "edges": [],
            }
        )
        + "\n",
        encoding="utf-8",
    )
    path = progress_path(git_repo, "Biology")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "cards": {
                    "c1": {
                        "seen": 2,
                        "correct": 0,
                        "wrong": 2,
                        "due_at": None,
                        "interval_days": 0,
                        "ease": 2.5,
                        "source": {"digest": "digests/a.md", "heading": "Light"},
                    },
                    "c2": {
                        "seen": 1,
                        "correct": 0,
                        "wrong": 1,
                        "due_at": None,
                        "interval_days": 0,
                        "ease": 2.5,
                        "source": {"digest": "digests/a.md", "heading": "Light"},
                    },
                    "c_ok": {
                        "seen": 2,
                        "correct": 2,
                        "wrong": 0,
                        "due_at": None,
                        "interval_days": 0,
                        "ease": 2.5,
                        "source": {"digest": "digests/a.md", "heading": "Perfect"},
                    },
                    "c_head": {
                        "seen": 2,
                        "correct": 0,
                        "wrong": 2,
                        "due_at": None,
                        "interval_days": 0,
                        "ease": 2.5,
                        "source": {"digest": "digests/b.md", "heading": "Orphan"},
                    },
                },
                "questions": {
                    "q1": {
                        "seen": 1,
                        "correct": 0,
                        "wrong": 1,
                        "source": {"digest": "digests/a.md", "heading": "Light"},
                    }
                },
            }
        )
        + "\n",
        encoding="utf-8",
    )
    for i in range(6):
        study_progress_quiz(
            git_repo,
            "Biology",
            f"extra_{i}",
            "wrong",
            digest="digests/z.md",
            heading=f"Topic{i}",
        )
        study_progress_quiz(
            git_repo,
            "Biology",
            f"extra_{i}",
            "correct",
            digest="digests/z.md",
            heading=f"Topic{i}",
        )

    payload = study_progress_weak(git_repo, "Biology")
    topics = payload["topics"]
    assert len(topics) == 5
    labels = [t["label"] for t in topics]
    assert "Light reactions" in labels
    assert "Orphan" in labels
    assert "Perfect" not in labels
    light = next(t for t in topics if t["concept_id"] == "light")
    assert light["kind"] == "concept"
    assert light["concept_id"] == "light"
    assert light["wrong"] == 4
    assert light["correct"] == 0
    assert light["wrong_rate"] == 1.0
    orphan = next(t for t in topics if t["label"] == "Orphan")
    assert orphan["kind"] == "heading"
    assert orphan["concept_id"] is None
    rates = [t["wrong_rate"] for t in topics]
    assert rates == sorted(rates, reverse=True)


def test_grade_only_touches_progress_json(git_repo: Path, git):
    _course_dir(git_repo)
    (git_repo / "Biology" / "course.md").write_text("# Biology\n")
    g = git(git_repo)
    g("add", "Biology/course.md")
    g("commit", "-q", "-m", "biology course")
    study_progress_grade(
        git_repo, "Biology", "fc_git", "mastered", now=CLOCK,
        digest="digests/a.md", heading="Cells",
    )
    status = g("status", "--porcelain", "-uall")
    assert "?? .arbor/users/test@arbor.local/Biology/progress.json" in status
    assert "?? .arbor/locks/" not in status
    assert g("log", "--oneline", "-1").strip().endswith("biology course")


def test_invalid_progress_not_overwritten(git_repo: Path):
    _course_dir(git_repo)
    path = progress_path(git_repo, "Biology")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('{"schema_version": 99, "course": "Biology", "cards": {}, "questions": {}}\n')
    with pytest.raises(StudyProgressError):
        study_progress_show(git_repo, "Biology")
    assert "99" in path.read_text()


def test_invalid_due_at_not_overwritten(git_repo: Path):
    _course_dir(git_repo)
    path = progress_path(git_repo, "Biology")
    path.parent.mkdir(parents=True, exist_ok=True)
    body = json.dumps(
        {
            "schema_version": 1,
            "course": "Biology",
            "cards": {
                "c1": {
                    "seen": 0,
                    "correct": 0,
                    "wrong": 0,
                    "due_at": "not-a-date",
                    "interval_days": 0,
                    "ease": 2.5,
                }
            },
            "questions": {},
        }
    )
    path.write_text(body + "\n", encoding="utf-8")
    original = path.read_bytes()
    with pytest.raises(StudyProgressError):
        study_progress_show(git_repo, "Biology")
    assert path.read_bytes() == original
    with pytest.raises(StudyProgressError):
        study_progress_due(git_repo, "Biology", now=CLOCK)
    assert path.read_bytes() == original


def test_due_without_progress_does_not_create_file(git_repo: Path):
    _course_dir(git_repo)
    _write_deck(git_repo, ["fc_a"])
    study_progress_due(git_repo, "Biology", now=CLOCK)
    assert not progress_path(git_repo, "Biology").exists()


def test_cli_study_progress_invalid_course_no_commit(git_repo: Path, git):
    g = git(git_repo)
    log_before = g("log", "--oneline")
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "../etc",
            "show",
        ]
    )
    assert code == 1
    assert "invalid course name" in err
    assert out == ""
    assert g("log", "--oneline") == log_before


def test_cli_study_progress_show(git_repo: Path):
    _course_dir(git_repo)
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "Biology",
            "show",
        ]
    )
    assert code == 0
    assert err == ""
    data = json.loads(out.strip())
    assert data["schema_version"] == 1
    assert data["course"] == "Biology"


def test_cli_study_progress_overview(git_repo: Path):
    _course_dir(git_repo)
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "Biology",
            "overview",
        ]
    )
    assert code == 0
    assert err == ""
    data = json.loads(out.strip())
    assert "due" in data
    assert "weak" in data
    assert "recommend" in data
    assert "due_ids" in data["due"]
    assert "topics" in data["weak"]
    assert "items" in data["recommend"]


def test_cli_study_progress_grade_commits_then_show_is_noop(git_repo: Path, git):
    _course_dir(git_repo)
    g = git(git_repo)
    init_count = len(g("log", "--oneline").splitlines())
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "Biology",
            "grade",
            "--id",
            "fc_cli",
            "--result",
            "mastered",
            "--digest",
            "digests/a.md",
            "--heading",
            "Cells",
        ]
    )
    assert code == 0
    assert err == ""
    json.loads(out.strip())
    assert g("log", "-1", "--format=%s").strip() == "study: Biology progress"
    assert (
        g("ls-files", ".arbor/users/test@arbor.local/Biology/progress.json").strip()
        == ".arbor/users/test@arbor.local/Biology/progress.json"
    )
    after_grade = len(g("log", "--oneline").splitlines())
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "Biology",
            "show",
        ]
    )
    assert code == 0
    assert err == ""
    json.loads(out.strip())
    assert len(g("log", "--oneline").splitlines()) == after_grade
    assert after_grade == init_count + 1


def test_quiz_updates_questions(git_repo: Path):
    _course_dir(git_repo)
    doc = study_progress_quiz(git_repo, "Biology", "q1", "wrong")
    assert doc["questions"]["q1"] == {"seen": 1, "correct": 0, "wrong": 1}


def test_grade_write_id_is_idempotent(git_repo: Path):
    _course_dir(git_repo)
    study_progress_grade(
        git_repo,
        "Biology",
        "fc_idem",
        "mastered",
        now=CLOCK,
        write_id="write-once",
    )
    study_progress_grade(
        git_repo,
        "Biology",
        "fc_idem",
        "mastered",
        now=CLOCK,
        write_id="write-once",
    )
    doc = study_progress_show(git_repo, "Biology")
    card = doc["cards"]["fc_idem"]
    assert card["seen"] == 1
    assert card["correct"] == 1


def test_cli_grade_commit_failure_still_exits_zero(git_repo: Path, monkeypatch):
    _course_dir(git_repo)
    from arbor_worker.gitstate import GitStateError

    def boom(*_args, **_kwargs):
        raise GitStateError("dirty tree")

    monkeypatch.setattr("arbor_worker.commands._commit_study_progress_if_dirty", boom)
    code, out, err = _run_cli(
        [
            "study-progress",
            "--root",
            str(git_repo),
            "--course",
            "Biology",
            "grade",
            "--id",
            "fc_commit",
            "--result",
            "again",
            "--write-id",
            "w-commit",
        ]
    )
    assert code == 0
    assert "warning:" in err
    json.loads(out.strip())
    doc = study_progress_show(git_repo, "Biology")
    assert doc["cards"]["fc_commit"]["seen"] == 1


@pytest.mark.parametrize(
    "load_progress",
    [
        lambda root: study_progress_show(root, "Biology"),
        lambda root: study_progress_due(root, "Biology", now=CLOCK),
        lambda root: study_progress_weak(root, "Biology"),
        lambda root: _load_progress_doc(root, "Biology"),
    ],
    ids=["show", "due", "weak", "recommendations_load"],
)
def test_legacy_migration_holds_lock_during_build(
    git_repo: Path,
    monkeypatch: pytest.MonkeyPatch,
    load_progress,
):
    from arbor_worker import study_progress as sp

    _course_dir(git_repo)
    legacy_dir = git_repo / ".arbor" / "progress"
    legacy_dir.mkdir(parents=True)
    (legacy_dir / "Biology.flashcards.json").write_text(
        json.dumps({"fc_mig": {"seen": 2, "correct": 1, "wrong": 1}}) + "\n",
        encoding="utf-8",
    )
    _write_deck(
        git_repo,
        ["fc_mig", "fc_new"],
        {"fc_mig": {"digest": "digests/a.md", "heading": "Cells"}},
    )
    assert not progress_path(git_repo, "Biology").is_file()

    in_legacy_build = threading.Event()
    finish_legacy_build = threading.Event()
    real_build = sp._build_from_legacy

    def blocking_build(root: Path, course: str):
        in_legacy_build.set()
        assert finish_legacy_build.wait(timeout=10)
        return real_build(root, course)

    monkeypatch.setattr(sp, "_build_from_legacy", blocking_build)

    load_errors: list[BaseException] = []
    grade_errors: list[BaseException] = []

    def run_load() -> None:
        try:
            load_progress(git_repo)
        except BaseException as error:
            load_errors.append(error)

    def run_grade() -> None:
        try:
            assert in_legacy_build.wait(timeout=10)
            study_progress_grade(git_repo, "Biology", "fc_new", "mastered", now=CLOCK)
        except BaseException as error:
            grade_errors.append(error)

    load_thread = threading.Thread(target=run_load)
    grade_thread = threading.Thread(target=run_grade)
    load_thread.start()
    grade_thread.start()
    assert in_legacy_build.wait(timeout=10)
    finish_legacy_build.set()
    load_thread.join(timeout=10)
    grade_thread.join(timeout=10)
    assert not load_errors
    assert not grade_errors

    doc = study_progress_show(git_repo, "Biology")
    assert doc["cards"]["fc_mig"]["seen"] == 2
    assert doc["cards"]["fc_new"]["seen"] == 1
    assert doc["cards"]["fc_new"]["correct"] == 1


def test_concurrent_grades_persist_all_entries(git_repo: Path):
    _course_dir(git_repo)
    card_ids = [f"fc_{slot}_{index}" for slot in range(2) for index in range(20)]
    _write_deck(git_repo, card_ids)

    def grade_batch(slot: int) -> None:
        for index in range(20):
            study_progress_grade(
                git_repo,
                "Biology",
                f"fc_{slot}_{index}",
                "mastered",
                now=CLOCK,
            )

    threads = [threading.Thread(target=grade_batch, args=(slot,)) for slot in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    doc = study_progress_show(git_repo, "Biology")
    assert len(doc["cards"]) == 40


def test_write_atomic_temp_names_unique(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
    from arbor_worker import study_progress as sp

    counter = {"n": 0}
    captured: list[str] = []
    real_write_text = Path.write_text

    def fake_uuid4():
        counter["n"] += 1
        return type("U", (), {"hex": f"{counter['n']:08x}{'0' * 24}"})()

    def write_text(self, *args, **kwargs):
        if ".tmp-" in self.name:
            captured.append(self.name)
        return real_write_text(self, *args, **kwargs)

    monkeypatch.setattr(sp.uuid, "uuid4", fake_uuid4)
    monkeypatch.setattr(Path, "write_text", write_text)
    target = tmp_path / "progress.json"
    sp._write_atomic(target, '{"a":1}\n')
    sp._write_atomic(target, '{"a":2}\n')
    assert len(captured) == 2
    assert captured[0] != captured[1]
    assert str(threading.get_ident()) in captured[0]
    assert "00000001" in captured[0]
    assert "00000002" in captured[1]


def test_digest_stats_carry_card_correct_and_card_wrong(tmp_path: Path):
    """Each digest row counts the graded cards' right and wrong answers beside the quiz counts."""
    root = build_ui_overhaul_root(tmp_path).root

    digests = study_progress_digest_stats(root, "Bio", now=parse_utc_now("2026-11-10T12:00:00Z"))[
        "digests"
    ]

    # Fixture progress: fc_due (intro) 0 right 1 wrong; fc_mastered (unit-2) 3 right 0 wrong.
    assert (digests["digests/intro.md"]["card_correct"], digests["digests/intro.md"]["card_wrong"]) == (0, 1)
    assert (
        digests["digests/unit-2.md"]["card_correct"],
        digests["digests/unit-2.md"]["card_wrong"],
    ) == (3, 0)
    for row in digests.values():
        assert {"quiz_correct", "quiz_wrong", "card_correct", "card_wrong"} <= set(row)


# --- Replace removes the confirming user's progress for the lecture (RFC D4, D18) -----------


def _seed_progress(root: Path, course: str = "Biology") -> None:
    """Grades for lecture a (two cards, one question) and lecture b (one card, one question)."""
    from arbor_worker.study_progress import study_progress_quiz

    study_progress_grade(root, course, "fc_a1", "mastered", now=CLOCK, digest="digests/a.md")
    study_progress_grade(root, course, "fc_a2", "wrong", now=CLOCK, digest="Biology/digests/a.md")
    study_progress_quiz(root, course, "q_a1", "correct", now=CLOCK, digest="digests/a.md")
    study_progress_grade(root, course, "fc_b1", "mastered", now=CLOCK, digest="digests/b.md")
    study_progress_quiz(root, course, "q_b1", "wrong", now=CLOCK, digest="digests/b.md")


def test_remove_lecture_progress_drops_its_cards_and_questions_and_counts_them(git_repo):
    from arbor_worker.study_progress import remove_lecture_progress

    _seed_progress(git_repo)

    removed = remove_lecture_progress(
        git_repo, "Biology", "digests/a.md", card_ids={"fc_a1"}, question_ids={"q_a1"}
    )

    assert removed == 3  # fc_a1 and q_a1 by id, fc_a2 by its recorded source
    doc = study_progress_show(git_repo, "Biology")
    assert sorted(doc["cards"]) == ["fc_b1"]
    assert sorted(doc["questions"]) == ["q_b1"]


def test_remove_lecture_progress_finds_an_entry_by_id_when_it_has_no_source(git_repo):
    from arbor_worker.study_progress import remove_lecture_progress

    study_progress_grade(git_repo, "Biology", "fc_bare", "mastered", now=CLOCK)  # no digest given
    assert "source" not in study_progress_show(git_repo, "Biology")["cards"]["fc_bare"]

    removed = remove_lecture_progress(
        git_repo, "Biology", "digests/a.md", card_ids={"fc_bare"}, question_ids=set()
    )

    assert removed == 1
    assert study_progress_show(git_repo, "Biology")["cards"] == {}


def test_remove_lecture_progress_keeps_entries_of_other_lectures_and_unattributable_ones(git_repo):
    from arbor_worker.study_progress import remove_lecture_progress

    study_progress_grade(git_repo, "Biology", "fc_other", "mastered", now=CLOCK, digest="digests/b.md")
    study_progress_grade(git_repo, "Biology", "fc_bare", "mastered", now=CLOCK)

    removed = remove_lecture_progress(
        git_repo, "Biology", "digests/a.md", card_ids=set(), question_ids=set()
    )

    assert removed == 0
    assert sorted(study_progress_show(git_repo, "Biology")["cards"]) == ["fc_bare", "fc_other"]


def test_remove_lecture_progress_writes_nothing_when_nothing_matches(git_repo):
    from arbor_worker.study_progress import remove_lecture_progress

    path = progress_path(git_repo, "Biology")
    assert remove_lecture_progress(git_repo, "Biology", "digests/a.md", card_ids=set(), question_ids=set()) == 0
    assert not path.exists()  # no progress file is made just to say nothing was there

    study_progress_grade(git_repo, "Biology", "fc_b1", "mastered", now=CLOCK, digest="digests/b.md")
    before = path.read_bytes()
    assert remove_lecture_progress(git_repo, "Biology", "digests/a.md", card_ids=set(), question_ids=set()) == 0
    assert path.read_bytes() == before


def test_remove_lecture_progress_leaves_a_document_the_app_can_still_read(git_repo):
    from arbor_worker.study_progress import remove_lecture_progress

    study_progress_grade(git_repo, "Biology", "fc_a1", "mastered", now=CLOCK, digest="digests/a.md")

    remove_lecture_progress(git_repo, "Biology", "digests/a.md", card_ids={"fc_a1"}, question_ids=set())

    doc = study_progress_show(git_repo, "Biology")
    assert doc["cards"] == {} and doc["questions"] == {} and doc["course"] == "Biology"


def test_remove_lecture_progress_touches_only_the_confirming_users_file(git_repo):
    from arbor_worker.gitstate import git_user_dirname
    from arbor_worker.study_progress import remove_lecture_progress

    _seed_progress(git_repo)
    theirs = git_repo / ".arbor" / "users" / "someone@else.test" / "Biology" / "progress.json"
    theirs.parent.mkdir(parents=True)
    theirs.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "cards": {
                    "fc_a1": {
                        "seen": 4, "correct": 4, "wrong": 0, "due_at": None,
                        "interval_days": 9.0, "ease": 2.5,
                        "source": {"digest": "digests/a.md", "heading": None},
                    }
                },
                "questions": {},
            }
        )
        + "\n"
    )
    before = theirs.read_bytes()
    assert git_user_dirname(git_repo) != "someone@else.test"

    remove_lecture_progress(git_repo, "Biology", "digests/a.md", card_ids={"fc_a1"}, question_ids=set())

    assert theirs.read_bytes() == before


def test_a_progress_entry_for_a_card_that_no_longer_exists_is_skipped_by_readers(git_repo):
    """Other people's entries for a removed card stay in their file; readers must look cards up
    by id and skip the missing ones (RFC Risks)."""
    study_progress_grade(git_repo, "Biology", "fc_gone", "mastered", now=CLOCK, digest="digests/a.md")
    _course_dir(git_repo)
    _write_deck(git_repo, ["fc_left"])

    due = study_progress_due(git_repo, "Biology", now=CLOCK)

    assert due["deck_count"] == 1
    assert due["due_ids"] == ["fc_left"]


# --- the `replace-lecture` command (RFC I5, D4, D18) ---------------------------------------

REPLACE_COURSE = "Bio"
REPLACE_A = "digests/2026-01-01-0900.md"  # the lecture being replaced, from Bio/notes.pdf
REPLACE_B = "digests/2026-01-02-0900.md"  # another lecture of the same class, from Bio/other.pdf
REPLACE_SOURCE = "Bio/notes.pdf"
OTHER_MACHINE = "11111111-2222-4333-8444-555555555555"


def _run_git(root: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=True
    )


class ReplaceLibrary:
    def __init__(self, root: Path):
        self.root = root
        self.course = REPLACE_COURSE

    def git(self, *args: str) -> str:
        return _run_git(self.root, *args).stdout

    def head(self) -> str:
        return self.git("rev-parse", "HEAD").strip()

    def status(self) -> str:
        return self.git("status", "--porcelain")

    def study(self, name: str) -> Path:
        return self.root / self.course / "study" / name

    def read_json(self, path: Path):
        return json.loads(path.read_text(encoding="utf-8"))


def tree_snapshot(root: Path, *, include_git: bool = False) -> dict[str, bytes]:
    """Every file under `root`, by relative path; `.git` only when asked for."""
    return {
        str(path.relative_to(root)): path.read_bytes()
        for path in sorted(root.rglob("*"))
        if path.is_file() and (include_git or ".git" not in path.relative_to(root).parts[:1])
    }


def _card(card_id: str, digest: str, heading: str = "Cells") -> dict:
    return {
        "id": card_id,
        "front": f"Front {card_id}",
        "back": f"Back {card_id}",
        "tags": [],
        "source": {"digest": digest, "heading": heading},
    }


def _question(question_id: str, digest: str) -> dict:
    return {
        "id": question_id,
        "type": "multiple_choice",
        "prompt": f"Prompt {question_id}?",
        "choices": ["a", "b", "c", "d"],
        "answer_index": 0,
        "explanation": "Because.",
        "source": {"digest": digest, "heading": "Cells"},
    }


def _concept(node_id: str, *digests: str) -> dict:
    return {
        "id": node_id,
        "name": node_id.title(),
        "summary": f"{node_id} summary.",
        "kind": "concept",
        "sources": [{"digest": d, "heading": "Cells"} for d in digests],
    }


def _edge(a: str, b: str, *digests: str) -> dict:
    return {
        "from": a,
        "to": b,
        "relation": "leads to",
        "sources": [{"digest": d, "heading": "Cells"} for d in digests],
    }


def replace_library(
    tmp_path: Path,
    *,
    lecture_a_only: bool = False,
    commit: bool = True,
) -> ReplaceLibrary:
    """A committed library whose class `Bio` has two lectures (A from notes.pdf, B from
    other.pdf), cards, questions, a concept map, this user's progress and history, another
    user's progress, another machine's history, a title for each lecture, the search index,
    and `replace_pending` set on A's source.

    With `lecture_a_only` the study files hold only lecture A's items, so Replace empties them.
    """
    from arbor_worker.cache import ensure_gitignored
    from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
    from arbor_worker.indexer import index_courses
    from arbor_worker.skills.manifest import ManifestArtifact, StudyManifest, write_manifest
    from arbor_worker.source_flags import set_flag
    from arbor_worker.study_progress import study_progress_grade, study_progress_quiz
    from arbor_worker.sync import derived_gitignore_extras

    root = tmp_path / "Knowledge"
    root.mkdir()
    _run_git(root, "init", "-q")
    _run_git(root, "config", "user.email", "test@arbor.local")
    _run_git(root, "config", "user.name", "Arbor Test")
    ensure_gitignored(root, "_arbor_cache", derived_gitignore_extras("_arbor_cache"))
    _run_git(root, "add", ".gitignore")
    _run_git(root, "commit", "-q", "-m", "init")

    course_dir = root / REPLACE_COURSE
    (course_dir / "digests").mkdir(parents=True)
    (course_dir / "study").mkdir()
    (course_dir / "notes.pdf").write_bytes(b"%PDF-1.4 notes")
    (course_dir / "other.pdf").write_bytes(b"%PDF-1.4 other")
    (course_dir / REPLACE_A).write_text("<!-- arbor-pages:1-2 -->\n# Mitosis\n\nCells divide.\n")
    (course_dir / REPLACE_B).write_text("<!-- arbor-pages:1-2 -->\n# Meiosis\n\nGametes.\n")

    manifest = CourseManifest.load(course_dir)
    for digest, source in ((REPLACE_A, "Bio/notes.pdf"), (REPLACE_B, "Bio/other.pdf")):
        manifest.record(
            DigestRecord(
                source_path=source, source_hash=f"hash-{digest}", page_count=2, start_page=1,
                end_page=2, digest_file=digest, model_id="m", processing_path="pdf_images",
                generate_mode="single", chunk_count=None, digested_at="2026-01-01T09:00:00+00:00",
            )
        )
        manifest.set_source(
            source,
            SourceFingerprintState(f"hash-{digest}", 2, "pdf_image", ["f1", "f2"], "2026-01-01T09:00:00+00:00"),
        )
        manifest.set_lecture(
            digest, {"digest_sha": "sha", "parts": [{"start": 1, "end": 2, "file": "p1-2.md", "kind": "digest"}]}
        )
    manifest.save()

    a_spellings = [REPLACE_A, "Bio/" + REPLACE_A]
    cards = [_card("fc_a1", a_spellings[0]), _card("fc_a2", a_spellings[1])]
    questions = [_question("q_a1", REPLACE_A)]
    nodes = [_concept("alpha", REPLACE_A)]
    edges: list[dict] = []
    if not lecture_a_only:
        cards.append(_card("fc_b1", REPLACE_B))
        questions.append(_question("q_b1", REPLACE_B))
        nodes += [_concept("shared", REPLACE_A, REPLACE_B), _concept("beta", REPLACE_B)]
        edges = [_edge("shared", "alpha", REPLACE_B), _edge("shared", "beta", REPLACE_A, REPLACE_B)]
    else:
        nodes += [_concept("shared", REPLACE_A)]
    artifacts = {
        "flashcards": {"schema_version": 1, "course": REPLACE_COURSE, "cards": cards},
        "quiz": {"schema_version": 1, "course": REPLACE_COURSE, "questions": questions},
        "concepts": {"schema_version": 1, "course": REPLACE_COURSE, "nodes": nodes, "edges": edges},
    }
    for name, payload in artifacts.items():
        (course_dir / "study" / f"{name}.json").write_text(json.dumps(payload, indent=2) + "\n")
    stamp = datetime.fromisoformat("2026-01-03T10:00:00+00:00")
    write_manifest(
        course_dir / "study" / "manifest.json",
        StudyManifest(
            artifacts={
                "flashcards": ManifestArtifact(file="flashcards.json", content_sha256="s1", generated_at=stamp),
                "quiz": ManifestArtifact(file="quiz.json", content_sha256="s2", generated_at=stamp),
                "concepts": ManifestArtifact(file="concepts.json", content_sha256="s3", generated_at=stamp),
                "diagrams": ManifestArtifact(file="concepts.json", content_sha256="s4", generated_at=stamp),
            }
        ),
    )
    origins = {"fc_a1": "full", "fc_a2": "scoped", "q_a1": "full"}
    if not lecture_a_only:
        origins |= {"fc_b1": "full", "q_b1": "full"}
    (course_dir / "study" / "origins.json").write_text(
        json.dumps({"version": 1, "items": origins}, indent=2) + "\n"
    )
    courses_json = root / ".arbor" / "courses.json"
    courses_json.parent.mkdir(exist_ok=True)
    courses_json.write_text(
        json.dumps(
            {"version": 1, "courses": {REPLACE_COURSE: {"titles": {REPLACE_A: "My mitosis", REPLACE_B: "My meiosis"}}}},
            indent=2,
        )
        + "\n"
    )

    # Another class citing a lecture with the same file name must be left alone.
    chem = root / "Chem"
    (chem / "study").mkdir(parents=True)
    (chem / "study" / "flashcards.json").write_text(
        json.dumps({"schema_version": 1, "course": "Chem", "cards": [_card("fc_chem", REPLACE_A)]}, indent=2) + "\n"
    )

    grade_at = parse_utc_now("2026-11-01T12:00:00Z")
    study_progress_grade(root, REPLACE_COURSE, "fc_a1", "mastered", now=grade_at, digest=a_spellings[0])
    study_progress_grade(root, REPLACE_COURSE, "fc_a2", "wrong", now=grade_at, digest=a_spellings[1])
    study_progress_quiz(root, REPLACE_COURSE, "q_a1", "correct", now=grade_at, digest=REPLACE_A)
    if not lecture_a_only:
        study_progress_grade(root, REPLACE_COURSE, "fc_b1", "mastered", now=grade_at, digest=REPLACE_B)
        study_progress_quiz(root, REPLACE_COURSE, "q_b1", "wrong", now=grade_at, digest=REPLACE_B)
    study_progress_grade(root, "Chem", "fc_chem", "mastered", now=grade_at, digest=REPLACE_A)

    theirs = root / ".arbor" / "users" / "someone@else.test" / REPLACE_COURSE
    theirs.mkdir(parents=True)
    (theirs / "progress.json").write_text(
        json.dumps(
            {
                "schema_version": 1, "course": REPLACE_COURSE,
                "cards": {"fc_a1": {"seen": 3, "correct": 3, "wrong": 0, "due_at": None, "interval_days": 6.0,
                                    "ease": 2.5, "source": {"digest": REPLACE_A, "heading": None}}},
                "questions": {},
            },
            sort_keys=True,
        )
        + "\n"
    )
    machine_history = (
        root / ".arbor" / "users" / "test@arbor.local" / REPLACE_COURSE / "history" / f"{OTHER_MACHINE}.jsonl"
    )
    machine_history.parent.mkdir(parents=True, exist_ok=True)
    machine_history.write_text(
        json.dumps({"ts": "2026-10-30T09:00:00Z", "kind": "card", "id": "fc_a1", "result": "mastered",
                    "digest": REPLACE_A, "heading": None, "write_id": None}, separators=(",", ":"))
        + "\n"
    )

    index_courses(root, [REPLACE_COURSE, "Chem"])
    if commit:
        _run_git(root, "add", "-A")
        _run_git(root, "commit", "-q", "-m", "library")
    set_flag(root, REPLACE_SOURCE, "replace_pending")
    return ReplaceLibrary(root)


def _replace(lib: ReplaceLibrary, digest: str = REPLACE_A, course: str | None = None):
    return _run_cli_main(
        ["replace-lecture", "--root", str(lib.root), "--course", course or lib.course, "--digest", digest]
    )


def _run_cli_main(argv: list[str]) -> tuple[int, str, str]:
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()


def _search_paths(root: Path, query: str, *, course: str = "Bio") -> list[str]:
    from arbor_worker.indexer import open_db

    conn = open_db(root)
    try:
        return [
            r[0]
            for r in conn.execute(
                "SELECT path FROM search_index WHERE search_index MATCH ? AND course = ?",
                (query, course),
            )
        ]
    finally:
        conn.close()


def test_replace_lecture_prints_the_digest_file_and_what_it_removed(tmp_path):
    lib = replace_library(tmp_path)

    code, out, err = _replace(lib)

    assert code == 0, err
    assert json.loads(out) == {
        "digest_file": REPLACE_A,
        "removed": {"cards": 2, "questions": 1, "nodes": 1, "progress": 3},
    }
    assert out.strip().count("\n") == 0  # one JSON line on stdout


def test_replace_lecture_accepts_the_digest_with_its_class_in_front(tmp_path):
    lib = replace_library(tmp_path)

    code, out, err = _replace(lib, "Bio/" + REPLACE_A)

    assert code == 0, err
    assert json.loads(out)["digest_file"] == REPLACE_A


def test_replace_lecture_removes_only_that_lectures_cards_questions_and_progress(tmp_path):
    lib = replace_library(tmp_path)
    chem_before = tree_snapshot(lib.root / "Chem")
    theirs = lib.root / ".arbor" / "users" / "someone@else.test" / "Bio" / "progress.json"
    theirs_before = theirs.read_bytes()
    untouched = {
        p: (lib.root / p).read_bytes()
        for p in (
            "Bio/arbor-course.json", "Bio/" + REPLACE_A, "Bio/" + REPLACE_B,
            "Bio/notes.pdf", "Bio/other.pdf",
        )
    }

    code, _, err = _replace(lib)

    assert code == 0, err
    deck = lib.read_json(lib.study("flashcards.json"))
    assert [c["id"] for c in deck["cards"]] == ["fc_b1"]
    quiz = lib.read_json(lib.study("quiz.json"))
    assert [q["id"] for q in quiz["questions"]] == ["q_b1"]
    doc = study_progress_show(lib.root, "Bio")
    assert sorted(doc["cards"]) == ["fc_b1"]
    assert sorted(doc["questions"]) == ["q_b1"]
    assert lib.read_json(lib.study("origins.json"))["items"] == {"fc_b1": "full", "q_b1": "full"}
    assert tree_snapshot(lib.root / "Chem") == chem_before  # another class citing the same name
    assert theirs.read_bytes() == theirs_before  # another user's progress
    for rel, data in untouched.items():
        assert (lib.root / rel).read_bytes() == data, rel  # the digests, sources and manifest


def test_replace_lecture_keeps_a_shared_concept_and_drops_the_lecture_from_its_sources(tmp_path):
    lib = replace_library(tmp_path)

    code, _, err = _replace(lib)

    assert code == 0, err
    graph = lib.read_json(lib.study("concepts.json"))
    by_id = {n["id"]: n for n in graph["nodes"]}
    assert sorted(by_id) == ["beta", "shared"]  # alpha only had the replaced lecture
    assert [s["digest"] for s in by_id["shared"]["sources"]] == [REPLACE_B]
    assert [(e["from"], e["to"]) for e in graph["edges"]] == [("shared", "beta")]
    assert [s["digest"] for s in graph["edges"][0]["sources"]] == [REPLACE_B]


def test_replace_lecture_removes_the_title_override_of_that_lecture_only(tmp_path):
    lib = replace_library(tmp_path)

    code, _, err = _replace(lib)

    assert code == 0, err
    titles = lib.read_json(lib.root / ".arbor" / "courses.json")["courses"]["Bio"]["titles"]
    assert titles == {REPLACE_B: "My meiosis"}


def test_replace_lecture_drops_the_courses_titles_key_when_no_override_is_left(tmp_path):
    lib = replace_library(tmp_path)
    path = lib.root / ".arbor" / "courses.json"
    doc = lib.read_json(path)
    del doc["courses"]["Bio"]["titles"][REPLACE_B]
    path.write_text(json.dumps(doc, indent=2) + "\n")
    _run_git(lib.root, "commit", "-q", "-am", "one title")

    code, _, err = _replace(lib)

    assert code == 0, err
    assert "titles" not in lib.read_json(path)["courses"]["Bio"]


def test_replace_lecture_leaves_the_courses_file_alone_when_the_lecture_had_no_title(tmp_path):
    lib = replace_library(tmp_path)
    path = lib.root / ".arbor" / "courses.json"
    doc = lib.read_json(path)
    del doc["courses"]["Bio"]["titles"][REPLACE_A]
    path.write_text(json.dumps(doc, indent=2) + "\n")
    _run_git(lib.root, "commit", "-q", "-am", "no title for A")
    before = path.read_bytes()

    code, _, err = _replace(lib)

    assert code == 0, err
    assert path.read_bytes() == before


def test_replace_lecture_clears_replace_pending_sets_rebuild_and_leaves_the_tree_clean(tmp_path):
    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)
    before_head = lib.head()
    assert read_flags(lib.root, REPLACE_SOURCE).replace_pending is True

    code, _, err = _replace(lib)

    assert code == 0, err
    flags = read_flags(lib.root, REPLACE_SOURCE)
    assert (flags.replace_pending, flags.rebuild) == (False, True)
    assert lib.status() == ""
    assert lib.head() != before_head
    assert lib.git("log", "-1", "--format=%s").strip() == f"lecture: replace Bio/{REPLACE_A}"
    assert lib.git("log", "-1", "--format=%an").strip() == "Arbor Test"


def test_replace_lecture_commits_only_the_paths_it_changed(tmp_path):
    lib = replace_library(tmp_path)

    code, _, err = _replace(lib)

    assert code == 0, err
    user = "test@arbor.local"
    changed = set(lib.git("show", "--name-only", "--format=", "HEAD").split())
    from arbor_worker.machine import existing_machine_id

    mid = existing_machine_id(lib.root)
    assert changed == {
        ".arbor/courses.json",
        f".arbor/users/{user}/Bio/progress.json",
        f".arbor/users/{user}/Bio/history/{mid}.jsonl",
        "Bio/study/flashcards.json",
        "Bio/study/quiz.json",
        "Bio/study/concepts.json",
        "Bio/study/manifest.json",
        "Bio/study/origins.json",
    }


def test_replace_lecture_does_not_sweep_in_an_unrelated_uncommitted_file(tmp_path):
    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "scratch.md").write_text("mine\n")

    code, _, err = _replace(lib)

    assert code == 0, err
    assert "Bio/scratch.md" not in lib.git("show", "--name-only", "--format=", "HEAD").split()
    assert lib.status().strip() == "?? Bio/scratch.md"


def test_replace_lecture_keeps_the_manifest_entries_of_the_files_it_rewrote(tmp_path):
    lib = replace_library(tmp_path)

    code, _, err = _replace(lib)

    assert code == 0, err
    entries = lib.read_json(lib.study("manifest.json"))["artifacts"]
    assert {name: e["file"] for name, e in entries.items()} == {
        "flashcards": "flashcards.json", "quiz": "quiz.json",
        "concepts": "concepts.json", "diagrams": "concepts.json",
    }
    assert all(e["content_sha256"] not in ("s1", "s2", "s3", "s4") for e in entries.values())


def test_replace_lecture_deletes_a_deck_quiz_and_map_it_empties_with_their_manifest_entries(tmp_path):
    lib = replace_library(tmp_path, lecture_a_only=True)

    code, out, err = _replace(lib)

    assert code == 0, err
    assert json.loads(out)["removed"] == {"cards": 2, "questions": 1, "nodes": 2, "progress": 3}
    for name in ("flashcards.json", "quiz.json", "concepts.json"):
        assert not lib.study(name).exists(), name
    assert lib.read_json(lib.study("manifest.json"))["artifacts"] == {}
    assert lib.read_json(lib.study("origins.json"))["items"] == {}
    assert lib.status() == ""
    deleted = lib.git("show", "--name-status", "--format=", "HEAD")
    assert "D\tBio/study/flashcards.json" in deleted


def test_after_the_last_card_goes_generate_runs_and_search_finds_no_removed_card(tmp_path, monkeypatch):
    lib = replace_library(tmp_path, lecture_a_only=True)
    assert any("flashcards.json#fc_a1" in p for p in _search_paths(lib.root, "Front"))
    assert _replace(lib)[0] == 0
    assert _search_paths(lib.root, "Front OR Prompt OR Alpha OR Shared") == []

    fresh = {
        "schema_version": 1,
        "course": "Bio",
        "cards": [{"front": "New front", "back": "New back", "tags": [], "source": {"digest": REPLACE_A, "heading": "Cells"}}],
    }
    monkeypatch.setenv("ARBOR_FAKE_MD", json.dumps(fresh))
    code, out, err = _run_cli_main(
        ["generate", "--root", str(lib.root), "--course", "Bio", "--skill", "flashcards", "--provider", "fake"]
    )

    assert code == 0, err
    types = [e["type"] for e in parse_lines(out)]
    assert "skill_stale_skipped" not in types and "skill_done" in types
    assert [c["front"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]] == ["New front"]


def test_a_card_can_be_added_by_hand_after_the_deck_was_deleted(tmp_path):
    lib = replace_library(tmp_path, lecture_a_only=True)
    assert _replace(lib)[0] == 0

    code, out, err = _run_cli_main(
        ["append-card", "--root", str(lib.root), "--course", "Bio", "--front", "F?", "--back", "B",
         "--digest", REPLACE_A]
    )

    assert code == 0, err
    assert [c["front"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]] == ["F?"]


def test_search_finds_no_card_question_or_concept_of_the_replaced_lecture(tmp_path):
    lib = replace_library(tmp_path)
    assert _search_paths(lib.root, "fc_a1 OR Front")  # the cards were indexed

    assert _replace(lib)[0] == 0

    paths = _search_paths(lib.root, "Front OR Prompt OR Alpha OR Shared OR Beta")
    assert sorted(paths) == [
        "Bio/study/concepts.json#beta",
        "Bio/study/concepts.json#shared",
        "Bio/study/flashcards.json#fc_b1",
        "Bio/study/quiz.json#q_b1",
    ]
    assert _search_paths(lib.root, "Front", course="Chem") == ["Chem/study/flashcards.json#fc_chem"]


# A refusal changes nothing on disk: the tree is byte-identical and nothing was committed.


def _assert_refused(lib: ReplaceLibrary, digest: str, message: str, *, course: str | None = None) -> None:
    from arbor_worker.source_flags import read_flags

    tree, head = tree_snapshot(lib.root, include_git=True), lib.head()
    flags = read_flags(lib.root, REPLACE_SOURCE)

    code, out, err = _replace(lib, digest, course)

    assert code == 1, (out, err)
    assert out == ""
    assert message in err
    assert err.strip().count("\n") == 0  # one line
    assert tree_snapshot(lib.root, include_git=True) == tree
    assert lib.head() == head
    assert read_flags(lib.root, REPLACE_SOURCE) == flags


def test_replace_lecture_refuses_when_the_source_file_is_not_on_disk(tmp_path):
    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "notes.pdf").unlink()
    _run_git(lib.root, "commit", "-q", "-am", "source deleted")

    _assert_refused(lib, REPLACE_A, "source file")


def test_replace_lecture_refuses_a_source_that_has_two_lectures(tmp_path):
    from arbor_worker.course_manifest import CourseManifest, DigestRecord

    lib = replace_library(tmp_path)
    second = "digests/2026-01-03-0900.md"
    (lib.root / "Bio" / second).write_text("# Split\n")
    manifest = CourseManifest.load(lib.root / "Bio")
    manifest.record(
        DigestRecord(
            source_path=REPLACE_SOURCE, source_hash="h", page_count=4, start_page=3, end_page=4,
            digest_file=second, model_id="m", processing_path="pdf_images", generate_mode="single",
            chunk_count=None, digested_at="2026-01-03T09:00:00+00:00",
        )
    )
    manifest.save()
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "split lecture")

    _assert_refused(lib, REPLACE_A, "This file has more than one lecture. Delete the extra lecture's file first")
    _assert_refused(lib, second, "This file has more than one lecture")


def test_replace_lecture_runs_again_once_the_extra_lectures_file_is_deleted(tmp_path):
    from arbor_worker.course_manifest import CourseManifest, DigestRecord

    lib = replace_library(tmp_path)
    second = "digests/2026-01-03-0900.md"
    manifest = CourseManifest.load(lib.root / "Bio")
    manifest.record(
        DigestRecord(
            source_path=REPLACE_SOURCE, source_hash="h", page_count=4, start_page=3, end_page=4,
            digest_file=second, model_id="m", processing_path="pdf_images", generate_mode="single",
            chunk_count=None, digested_at="2026-01-03T09:00:00+00:00",
        )
    )
    manifest.save()
    # The extra lecture's digest file never existed (or was deleted): only files count as lectures.
    assert not (lib.root / "Bio" / second).exists()

    code, _, err = _replace(lib)

    assert code == 0, err


def test_replace_lecture_refuses_a_digest_that_does_not_exist(tmp_path):
    lib = replace_library(tmp_path)

    _assert_refused(lib, "digests/2099-01-01-0000.md", "Lecture not found: Bio/digests/2099-01-01-0000.md")


def test_replace_lecture_refuses_a_digest_that_no_source_produced(tmp_path):
    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "digests" / "typed-by-hand.md").write_text("# Mine\n")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "hand-made digest")

    _assert_refused(lib, "digests/typed-by-hand.md", "source file")


@pytest.mark.parametrize("digest", ["../secrets.md", "digests/../../x.md", "notes.pdf", "digests/a/b.md", ""])
def test_replace_lecture_refuses_a_digest_name_that_is_not_a_lecture(tmp_path, digest):
    lib = replace_library(tmp_path)

    _assert_refused(lib, digest, "Invalid lecture")


def test_replace_lecture_refuses_an_unknown_class_and_a_class_name_with_a_path(tmp_path):
    lib = replace_library(tmp_path)

    _assert_refused(lib, REPLACE_A, "Lecture not found: Nope/" + REPLACE_A, course="Nope")
    _assert_refused(lib, REPLACE_A, "Invalid course name", course="../Bio")


def test_replace_lecture_refuses_a_study_file_it_cannot_read_and_changes_nothing(tmp_path):
    lib = replace_library(tmp_path)
    lib.study("flashcards.json").write_text("{ not json")
    _run_git(lib.root, "commit", "-q", "-am", "broken deck")

    _assert_refused(lib, REPLACE_A, "flashcards.json")


def test_replace_lecture_refuses_a_progress_file_it_cannot_read_and_changes_nothing(tmp_path):
    lib = replace_library(tmp_path)
    progress_path(lib.root, "Bio").write_text("{ not json")
    _run_git(lib.root, "commit", "-q", "-am", "broken progress")

    _assert_refused(lib, REPLACE_A, "progress")


@pytest.mark.parametrize("damaged", ["{not json", "[1, 2]", ""])
def test_replace_lecture_refuses_a_damaged_flags_file_and_changes_nothing(tmp_path, damaged):
    """The flags are the last thing Replace writes, but a damaged file has to be found
    first: found last, the cards, questions and progress would already be gone and committed."""
    from arbor_worker.source_flags import flags_path

    lib = replace_library(tmp_path)
    flags_path(lib.root).write_text(damaged)

    _assert_refused(lib, REPLACE_A, "flags file")


def test_a_study_plan_toggle_during_a_replace_does_not_deadlock(tmp_path, monkeypatch):
    """`study-plan toggle` takes the progress lock and then commits, which takes the library's
    git lock. Replace has to take the two in that order too: neither has a timeout, so one
    holding the git lock and waiting for the progress lock would wait on a toggle that waits
    on it, with the library's git lock held. Both are the real commands; a hook holds Replace
    still, under its locks, until the toggle is under the progress lock or two seconds pass."""
    import time

    from arbor_worker import commands, study_plan, study_progress
    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)
    lib.study("plan.md").write_text("# Study plan\n\n- [ ] Review the deck\n")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "plan")
    task = study_plan.parse_plan_tasks(lib.study("plan.md").read_text())[0]["id"]

    replace_started, toggle_under_progress_lock = threading.Event(), threading.Event()
    real_reset, real_toggle = study_progress.reset_lecture_history, study_plan.study_plan_toggle

    def reset_slowly(*args, **kwargs):
        replace_started.set()
        # Taken in the toggle's order, Replace holds the progress lock, so the toggle is still
        # waiting for it and never signals: this gives up and Replace carries on.
        toggle_under_progress_lock.wait(timeout=2)
        return real_reset(*args, **kwargs)

    def toggle_and_say_so(*args, **kwargs):
        toggle_under_progress_lock.set()
        return real_toggle(*args, **kwargs)

    monkeypatch.setattr(study_progress, "reset_lecture_history", reset_slowly)
    monkeypatch.setattr(study_plan, "study_plan_toggle", toggle_and_say_so)
    outcome: dict[str, object] = {}

    def run(name, call):
        try:
            outcome[name] = call()
        except BaseException as error:  # noqa: BLE001 - reported by the assertions below
            outcome[name] = error

    argv = ["study-plan", "--root", str(lib.root), "--course", "Bio", "toggle", "--task", task, "--done", "true"]
    replacer = threading.Thread(
        target=run, args=("replace", lambda: commands.replace_lecture(lib.root, "Bio", REPLACE_A)), daemon=True
    )
    toggler = threading.Thread(target=run, args=("toggle", lambda: cli.main(argv)), daemon=True)
    replacer.start()
    assert replace_started.wait(timeout=10)
    toggler.start()
    deadline = time.monotonic() + 20
    for thread in (replacer, toggler):
        thread.join(max(0.0, deadline - time.monotonic()))

    assert not replacer.is_alive() and not toggler.is_alive(), "deadlock: both commands are still waiting"
    assert outcome["toggle"] == 0
    assert outcome["replace"]["digest_file"] == REPLACE_A
    assert read_flags(lib.root, REPLACE_SOURCE).rebuild is True
    assert lib.status() == ""


def test_a_viewer_cannot_replace_a_lecture(tmp_path):
    lib = replace_library(tmp_path, commit=False)
    (lib.root / ".arbor" / "library.json").write_text(
        json.dumps(
            {
                "name": "Shared",
                "created_by": "owner@arbor.local",
                "members": [
                    {"email": "owner@arbor.local", "role": "owner"},
                    {"email": "test@arbor.local", "role": "viewer"},
                ],
            }
        )
        + "\n"
    )
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "library")

    _assert_refused(lib, REPLACE_A, "viewer")


def test_replace_lecture_is_safe_to_run_twice(tmp_path):
    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)
    assert _replace(lib)[0] == 0
    def settled() -> dict[str, bytes]:  # a second run appends a reset row and refreshes the index
        return {p: b for p, b in tree_snapshot(lib.root).items() if "history" not in p and "arbor.db" not in p}

    after_first = settled()

    code, out, err = _replace(lib)

    assert code == 0, err
    assert json.loads(out)["removed"] == {"cards": 0, "questions": 0, "nodes": 0, "progress": 0}
    assert settled() == after_first
    assert read_flags(lib.root, REPLACE_SOURCE).rebuild is True
    assert lib.status() == ""


def test_replace_lecture_finishes_a_run_that_stopped_before_its_commit(tmp_path, monkeypatch):
    """The flags swap comes after the commit: a commit that fails leaves `replace_pending`
    set, so the update review still offers to finish, and running again commits the rest."""
    from arbor_worker.gitstate import GitStateError
    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)

    def broken_commit(*args, **kwargs):
        raise GitStateError("git commit failed: no space left on device")

    monkeypatch.setattr("arbor_worker.gitstate.commit_batch", broken_commit)
    code, _, err = _replace(lib)
    assert code == 1 and "git commit failed" in err
    flags = read_flags(lib.root, REPLACE_SOURCE)
    assert (flags.replace_pending, flags.rebuild) == (True, False)
    assert lib.status() != ""  # the removals are on disk, not yet committed
    monkeypatch.undo()

    code, _, err = _replace(lib)

    assert code == 0, err
    flags = read_flags(lib.root, REPLACE_SOURCE)
    assert (flags.replace_pending, flags.rebuild) == (False, True)
    assert lib.status() == ""
    assert [c["id"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]] == ["fc_b1"]


def test_replace_lecture_works_in_a_library_that_is_not_a_git_repo(tmp_path):
    import shutil

    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)
    shutil.rmtree(lib.root / ".git")

    code, out, err = _replace(lib)

    assert code == 0, err
    assert json.loads(out)["removed"]["cards"] == 2
    assert read_flags(lib.root, REPLACE_SOURCE).rebuild is True


def test_replace_lecture_commits_the_old_progress_file_it_moves_aside(tmp_path):
    """A library still holding progress at `<class>/study/progress.json` (before it moved
    under the user's folder): reading it moves it, so that move is committed too."""
    import shutil

    lib = replace_library(tmp_path)
    new = progress_path(lib.root, "Bio")
    legacy = lib.root / "Bio" / "study" / "progress.json"
    shutil.move(new, legacy)
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "progress at the old place")

    code, out, err = _replace(lib)

    assert code == 0, err
    assert json.loads(out)["removed"]["progress"] == 3
    assert not legacy.exists()
    assert sorted(study_progress_show(lib.root, "Bio")["cards"]) == ["fc_b1"]
    assert lib.status() == ""


# --- council round 1 on Replace --------------------------------------------------------------


def _digests_hash(course_dir: Path) -> str:
    """sha256 over every `digests/*.md` in name order: what generate stores as an entry's
    `content_sha256` in `study/manifest.json` and what the desktop compares it with."""
    import hashlib

    digest = hashlib.sha256()
    for path in sorted((course_dir / "digests").glob("*.md")):
        digest.update(path.read_bytes())
    return digest.hexdigest()


def _desktop_says_stale(course_dir: Path, skill: str) -> bool:
    """`study_artifact_stale` in desktop/src-tauri/src/commands.rs, rule for rule: no manifest
    or no entry for the skill is not stale; otherwise it is stale when the digests' hash
    differs from the entry's."""
    manifest = course_dir / "study" / "manifest.json"
    if not manifest.is_file():
        return False
    entry = json.loads(manifest.read_text())["artifacts"].get(skill)
    return entry is not None and _digests_hash(course_dir) != entry["content_sha256"]


def _leave_the_study_files_generated(lib: ReplaceLibrary) -> None:
    """Give every manifest entry the hash a generate run has just stored for the digests."""
    path = lib.study("manifest.json")
    doc = lib.read_json(path)
    for entry in doc["artifacts"].values():
        entry["content_sha256"] = _digests_hash(lib.root / "Bio")
    path.write_text(json.dumps(doc, indent=2) + "\n")
    _run_git(lib.root, "commit", "-q", "-am", "generated")


STUDY_SKILLS = ("flashcards", "quiz", "concepts", "diagrams")  # diagrams writes concepts.json


def test_after_a_replace_every_study_file_it_left_reads_as_stale_and_generate_runs(tmp_path, monkeypatch):
    """The desktop's "Digests updated since last generation." banner (`study_artifact_stale`)
    is silent for a skill with no manifest entry, and generate skips a skill whose entry's hash
    matches. A file Replace rewrote has to be neither: its entry stays, with a hash that matches
    no digests."""
    lib = replace_library(tmp_path)
    course_dir = lib.root / "Bio"
    _leave_the_study_files_generated(lib)
    assert [_desktop_says_stale(course_dir, s) for s in STUDY_SKILLS] == [False] * 4

    assert _replace(lib)[0] == 0

    assert [_desktop_says_stale(course_dir, s) for s in STUDY_SKILLS] == [True] * 4
    fresh = {
        "schema_version": 1,
        "course": "Bio",
        "cards": [{"front": "New front", "back": "New back", "tags": [], "source": {"digest": REPLACE_A, "heading": "Cells"}}],
    }
    monkeypatch.setenv("ARBOR_FAKE_MD", json.dumps(fresh))
    code, out, err = _run_cli_main(
        ["generate", "--root", str(lib.root), "--course", "Bio", "--skill", "flashcards", "--provider", "fake"]
    )
    assert code == 0, err
    types = [e["type"] for e in parse_lines(out)]
    assert "skill_stale_skipped" not in types and "skill_done" in types
    # The rebuild then writes the lecture's new digest: every skill is stale against it.
    (course_dir / REPLACE_A).write_text("<!-- arbor-pages:1-3 -->\n# Photosynthesis\n\nNew file.\n")
    assert [_desktop_says_stale(course_dir, s) for s in STUDY_SKILLS] == [True] * 4


def test_replace_lecture_drops_the_manifest_entry_of_a_file_it_deleted_and_keeps_the_others(tmp_path):
    lib = replace_library(tmp_path)
    deck = lib.read_json(lib.study("flashcards.json"))
    deck["cards"] = [c for c in deck["cards"] if c["id"] in ("fc_a1", "fc_a2")]  # only lecture A's
    lib.study("flashcards.json").write_text(json.dumps(deck, indent=2) + "\n")
    _run_git(lib.root, "commit", "-q", "-am", "deck of lecture A only")

    code, _, err = _replace(lib)

    assert code == 0, err
    assert not lib.study("flashcards.json").exists()
    entries = lib.read_json(lib.study("manifest.json"))["artifacts"]
    assert sorted(entries) == ["concepts", "diagrams", "quiz"]
    assert entries["quiz"]["file"] == "quiz.json"
    assert lib.status() == ""


def test_write_manifest_leaves_the_old_file_whole_when_the_write_cannot_finish(tmp_path, monkeypatch):
    """The manifest is written by generate and by Replace: a run killed inside the write must
    not leave an empty `study/manifest.json`, which every later generate and Replace refuses."""
    import os

    from arbor_worker.skills.manifest import load_manifest, write_manifest

    lib = replace_library(tmp_path)
    path = lib.study("manifest.json")
    before = path.read_bytes()
    manifest = load_manifest(path)
    manifest.artifacts.pop("quiz")
    real_replace = os.replace

    def fail_on_manifest(src, dst, *args, **kwargs):
        if Path(dst).name == "manifest.json":
            raise OSError(28, "No space left on device")
        return real_replace(src, dst, *args, **kwargs)

    monkeypatch.setattr(os, "replace", fail_on_manifest)
    with pytest.raises(OSError):
        write_manifest(path, manifest)
    monkeypatch.undo()

    assert path.read_bytes() == before
    assert sorted(p.name for p in path.parent.iterdir() if "manifest" in p.name) == ["manifest.json"]
    write_manifest(path, manifest)
    assert "quiz" not in load_manifest(path).artifacts


def test_replace_lecture_whose_manifest_write_fails_leaves_the_manifest_whole_and_runs_again(tmp_path, monkeypatch):
    import os

    lib = replace_library(tmp_path)
    before = lib.study("manifest.json").read_bytes()
    real_replace = os.replace

    def fail_on_manifest(src, dst, *args, **kwargs):
        if Path(dst).name == "manifest.json":
            raise OSError(28, "No space left on device")
        return real_replace(src, dst, *args, **kwargs)

    monkeypatch.setattr(os, "replace", fail_on_manifest)
    code, _, err = _replace(lib)
    monkeypatch.undo()

    assert code == 1 and "No space left" in err
    assert lib.study("manifest.json").read_bytes() == before
    code, out, err = _replace(lib)
    assert code == 0, err
    assert lib.status() == ""
    assert [c["id"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]] == ["fc_b1"]


def test_a_card_appended_during_a_replace_is_kept_with_its_origin(tmp_path, monkeypatch):
    """`append-card` is a UI command, not a job: nothing keeps it out while Replace runs. A
    hook adds a card in Replace's window between planning the new deck and writing it, then
    waits until the card is on disk or half a second has passed; the card must survive."""
    import time

    from arbor_worker import commands, study_progress
    from arbor_worker.append_card import append_flashcard

    lib = replace_library(tmp_path)
    appended: dict[str, object] = {}
    real_remove = study_progress.remove_lecture_progress_unlocked

    def append_while_replace_runs(*args, **kwargs):
        def append() -> None:
            appended["card"] = append_flashcard(lib.root, "Bio", "New front?", "New back.", REPLACE_B)

        thread = threading.Thread(target=append, daemon=True)
        appended["thread"] = thread
        thread.start()
        deadline = time.monotonic() + 0.5
        while time.monotonic() < deadline and "New front?" not in lib.study("flashcards.json").read_text():
            time.sleep(0.02)
        return real_remove(*args, **kwargs)

    monkeypatch.setattr(study_progress, "remove_lecture_progress_unlocked", append_while_replace_runs)

    commands.replace_lecture(lib.root, "Bio", REPLACE_A)
    appended["thread"].join(timeout=10)

    assert not appended["thread"].is_alive() and "card" in appended
    fronts = [c["front"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]]
    assert fronts == ["Front fc_b1", "New front?"]
    assert lib.read_json(lib.study("origins.json"))["items"][appended["card"]["id"]] == "manual"


def _give_someone_else_progress(lib: ReplaceLibrary) -> None:
    """Add to `someone@else.test`'s committed progress a grade for a card and a question of each
    lecture, as it stood before lecture A was replaced."""
    theirs = lib.root / ".arbor" / "users" / "someone@else.test" / "Bio" / "progress.json"
    doc = json.loads(theirs.read_text())

    def entry(digest: str, wrong: int) -> dict:
        return {
            "seen": wrong, "correct": 0, "wrong": wrong, "due_at": None, "interval_days": 0,
            "ease": 2.5, "source": {"digest": digest, "heading": "Cells"},
        }

    doc["cards"] |= {"fc_a2": entry(REPLACE_A, 4), "fc_b1": entry(REPLACE_B, 2)}
    doc["questions"] |= {"q_a1": entry(REPLACE_A, 3), "q_b1": entry(REPLACE_B, 2)}
    theirs.write_text(json.dumps(doc, sort_keys=True) + "\n")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "their progress")


def test_another_users_progress_for_a_removed_card_or_question_is_ignored_by_every_reader(tmp_path):
    """Replace removes only the confirming user's progress (D18); someone else's entries for
    the removed cards and questions stay in their file, and what reads them looks each item up
    in the current deck and quiz: they feed no weak topic, no digest stats, no reviewed lecture.
    Their entries for the lecture that stayed still count."""
    from arbor_worker.recommendations import _load_progress_doc, _reviewed_digest_keys
    from arbor_worker.study_progress import digest_key

    lib = replace_library(tmp_path)
    _give_someone_else_progress(lib)
    assert _replace(lib)[0] == 0
    _run_git(lib.root, "config", "user.email", "someone@else.test")  # the library is now read as them

    weak = study_progress_weak(lib.root, "Bio", limit=None)["topics"]
    stats = study_progress_digest_stats(lib.root, "Bio", now=CLOCK)["digests"]
    reviewed = _reviewed_digest_keys(lib.root, "Bio", _load_progress_doc(lib.root, "Bio"))

    assert weak and {t["digest"] for t in weak} == {REPLACE_B}
    assert (stats[REPLACE_A]["quiz_wrong"], stats[REPLACE_A]["card_wrong"]) == (0, 0)
    assert (stats[REPLACE_B]["quiz_wrong"], stats[REPLACE_B]["card_wrong"]) == (2, 2)
    assert reviewed == {digest_key(REPLACE_B)}


def test_replace_lecture_refuses_a_damaged_old_progress_file_and_changes_nothing(tmp_path):
    """A library still holding progress at `<class>/study/progress.json`: reading it moves it
    under the user's folder first, so a damaged one has to be found before that."""
    import shutil

    lib = replace_library(tmp_path)
    legacy = lib.root / "Bio" / "study" / "progress.json"
    shutil.move(progress_path(lib.root, "Bio"), legacy)
    legacy.write_text("{ damaged")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "progress at the old place, damaged")

    _assert_refused(lib, REPLACE_A, "progress")

    assert legacy.read_text() == "{ damaged"
    assert not progress_path(lib.root, "Bio").exists()


@pytest.mark.parametrize("hold", ["MERGE_HEAD", "rebase-merge", "rebase-apply"])
def test_replace_lecture_refuses_while_a_merge_or_rebase_is_open_and_changes_nothing(tmp_path, hold):
    """A sync that stopped on a conflict leaves a merge or rebase open, and a commit of chosen
    paths is refused during one: so Replace says so before it writes, not after."""
    lib = replace_library(tmp_path)
    if hold == "MERGE_HEAD":
        (lib.root / ".git" / hold).write_text(lib.head() + "\n")
    else:
        (lib.root / ".git" / hold).mkdir()

    _assert_refused(lib, REPLACE_A, "unfinished merge or rebase")


# --- council round 2: C71 (regenerate keeps grades), C72 (git preflight), C76, C77 ----------


def _regenerate(lib: ReplaceLibrary, cards: list[dict], questions: list[dict]) -> None:
    """What "Make cards" and "Make quiz" leave behind: a new deck and quiz for the class."""
    for name, field_name, items in (
        ("flashcards.json", "cards", cards),
        ("quiz.json", "questions", questions),
    ):
        payload = {"schema_version": 1, "course": REPLACE_COURSE, field_name: items}
        lib.study(name).write_text(json.dumps(payload, indent=2) + "\n")


def _what_readers_count(root: Path) -> dict:
    """Weak topics, per-lecture quiz grades, per-lecture card grades and reviewed lectures, as the
    readers give them. Digest stats count a card's grades through the cards of the deck, and a
    question's through the progress file: so after a regenerate the card counts are of the new
    cards, as they were before Replace existed."""
    from arbor_worker.recommendations import _load_progress_doc, _reviewed_digest_keys

    stats = study_progress_digest_stats(root, "Bio", now=CLOCK)["digests"]
    return {
        "weak": study_progress_weak(root, "Bio", limit=None)["topics"],
        "quiz": {d: (row["quiz_correct"], row["quiz_wrong"]) for d, row in stats.items()},
        "cards": {d: (row["card_correct"], row["card_wrong"]) for d, row in stats.items()},
        "reviewed": _reviewed_digest_keys(root, "Bio", _load_progress_doc(root, "Bio")),
    }


def test_a_plain_regenerate_keeps_earlier_grades_in_weak_topics_digest_stats_and_recommendations(tmp_path):
    """"Make cards" again, without a Replace, words the items differently and gives them new ids.
    The grades of the old ones stay in the progress file with their source, and the readers go
    on counting them, as they did before Replace existed."""
    lib = replace_library(tmp_path)
    before = _what_readers_count(lib.root)
    assert before["weak"] and before["reviewed"]

    _regenerate(
        lib,
        [_card("fc_a9", REPLACE_A), _card("fc_b9", REPLACE_B)],
        [_question("q_a9", REPLACE_A), _question("q_b9", REPLACE_B)],
    )

    after = _what_readers_count(lib.root)
    assert after["weak"] == before["weak"]
    assert after["quiz"] == before["quiz"] == {REPLACE_A: (1, 0), REPLACE_B: (0, 1)}
    assert after["reviewed"] == before["reviewed"]


def test_after_a_replace_and_a_regenerate_another_users_old_grades_count_only_for_the_other_lecture(tmp_path):
    """Their entries for the cards and questions the Replace removed are skipped wherever the
    deck stands now, because the Replace recorded those ids where every user's readers find
    them; their entries for a lecture that merely got a new deck still count."""
    from arbor_worker.study_progress import digest_key

    lib = replace_library(tmp_path)
    _give_someone_else_progress(lib)
    assert _replace(lib)[0] == 0
    _regenerate(
        lib,
        [_card("fc_a9", REPLACE_A), _card("fc_b9", REPLACE_B)],
        [_question("q_a9", REPLACE_A), _question("q_b9", REPLACE_B)],
    )
    _run_git(lib.root, "config", "user.email", "someone@else.test")  # the library is now read as them

    counted = _what_readers_count(lib.root)

    assert counted["weak"] and {t["digest"] for t in counted["weak"]} == {REPLACE_B}
    assert counted["quiz"][REPLACE_A] == (0, 0)
    assert counted["quiz"][REPLACE_B] == (0, 2)
    assert counted["reviewed"] == {digest_key(REPLACE_B)}


def test_a_card_the_new_deck_gives_a_removed_cards_id_counts_again_for_the_user_who_grades_it(tmp_path):
    """The record names ids, and a regenerated card can hash to the same id: while it is in the
    deck, its entry is read through the deck and counts. — passes before: the gate keyed on the
    deck alone, so this pins the other half of the rule."""
    lib = replace_library(tmp_path)
    assert _replace(lib)[0] == 0
    _regenerate(lib, [_card("fc_a1", REPLACE_A)], [_question("q_b1", REPLACE_B)])

    study_progress_grade(lib.root, "Bio", "fc_a1", "wrong", now=CLOCK, digest=REPLACE_A)

    counted = _what_readers_count(lib.root)
    assert counted["cards"][REPLACE_A] == (0, 1)
    assert REPLACE_A in {t["digest"] for t in counted["weak"]}


def test_a_grade_of_a_returning_id_made_after_the_replace_still_counts_after_a_plain_regenerate(tmp_path):
    """The record of what a Replace removed expires for an id the reader graded after it (C80):
    the rebuild gives a card the removed id again, the user grades it, and a later plain
    regenerate rewords it away. Its grade counts like that of a card no Replace ever named."""
    lib = replace_library(tmp_path)
    assert _replace(lib)[0] == 0
    after_replace = parse_utc_now(None) + timedelta(minutes=5)
    _regenerate(
        lib,
        [_card("fc_a1", REPLACE_A), _card("fc_a7", REPLACE_A), _card("fc_b1", REPLACE_B)],
        [_question("q_b1", REPLACE_B)],
    )
    study_progress_grade(lib.root, "Bio", "fc_a1", "wrong", now=after_replace, digest=REPLACE_A)
    study_progress_grade(lib.root, "Bio", "fc_a7", "wrong", now=after_replace, digest=REPLACE_A)

    _regenerate(lib, [_card("fc_a8", REPLACE_A), _card("fc_b1", REPLACE_B)], [_question("q_b1", REPLACE_B)])

    weak = study_progress_weak(lib.root, "Bio", limit=None)["topics"]
    assert sum(t.get("wrong", 0) for t in weak if t["digest"] == REPLACE_A) == 2


def test_a_returning_id_graded_only_before_the_replace_stays_skipped_after_a_plain_regenerate(tmp_path):
    """Another user's entry from before the Replace is not revived by the id coming back and
    leaving again: only a grade after the reset dates an entry past it."""
    lib = replace_library(tmp_path)
    theirs = lib.root / ".arbor" / "users" / "someone@else.test" / "Bio" / "progress.json"
    doc = json.loads(theirs.read_text())
    doc["cards"]["fc_a1"] = {
        "seen": 3, "correct": 0, "wrong": 3, "due_at": None, "interval_days": 0, "ease": 2.5,
        "source": {"digest": REPLACE_A, "heading": "Cells"},
    }
    theirs.write_text(json.dumps(doc, sort_keys=True) + "\n")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "their old grade")
    assert _replace(lib)[0] == 0
    _regenerate(lib, [_card("fc_a1", REPLACE_A), _card("fc_b1", REPLACE_B)], [_question("q_b1", REPLACE_B)])
    _regenerate(lib, [_card("fc_a8", REPLACE_A), _card("fc_b1", REPLACE_B)], [_question("q_b1", REPLACE_B)])
    _run_git(lib.root, "config", "user.email", "someone@else.test")

    assert REPLACE_A not in {t["digest"] for t in _what_readers_count(lib.root)["weak"]}


@pytest.mark.parametrize(
    "line",
    [
        '{"ts": "9999-12-31T23:59:59-05:00", "kind": "lecture_reset", "digest": "digests/2026-01-01-0900.md"}',
        '{"kind": "lecture_reset", "x": ' + "[" * 100000 + "]" * 100000 + "}",
    ],
    ids=["ts-out-of-range", "nested-too-deep"],
)
def test_a_bad_history_row_of_another_user_never_breaks_the_readers(tmp_path, line):
    """Readers now open every user's history of the class (C82): a row that can't be read is
    skipped, as a line that isn't JSON always was."""
    lib = replace_library(tmp_path)
    peer = lib.root / ".arbor" / "users" / "peer@else.test" / "Bio" / "history"
    peer.mkdir(parents=True)
    (peer / "m1.jsonl").write_text(line + "\n")

    counted = _what_readers_count(lib.root)

    assert REPLACE_A in {t["digest"] for t in counted["weak"]}
    assert study_progress_digest_stats(lib.root, "Bio") is not None


def test_replace_records_the_ids_of_progress_it_removed_by_source_for_other_users_readers(tmp_path):
    """An entry of this user's whose card has long left the deck is removed by its recorded
    source; the record names it too, so another user's entry for the same old id is skipped."""
    lib = replace_library(tmp_path)
    study_progress_grade(lib.root, "Bio", "fc_a_old", "wrong", now=CLOCK, digest=REPLACE_A)
    theirs = lib.root / ".arbor" / "users" / "someone@else.test" / "Bio" / "progress.json"
    doc = json.loads(theirs.read_text())
    doc["cards"]["fc_a_old"] = {
        "seen": 3, "correct": 0, "wrong": 3, "due_at": None, "interval_days": 0, "ease": 2.5,
        "source": {"digest": REPLACE_A, "heading": "Cells"},
    }
    theirs.write_text(json.dumps(doc, sort_keys=True) + "\n")
    _run_git(lib.root, "add", "-A")
    _run_git(lib.root, "commit", "-q", "-m", "their old grade")
    assert _replace(lib)[0] == 0
    _run_git(lib.root, "config", "user.email", "someone@else.test")

    assert REPLACE_A not in {t["digest"] for t in _what_readers_count(lib.root)["weak"]}


@pytest.mark.parametrize(
    ("hold", "message"),
    [
        ("index.lock", ".git/index.lock"),
        ("CHERRY_PICK_HEAD", "unfinished cherry-pick or revert"),
        ("REVERT_HEAD", "unfinished cherry-pick or revert"),
    ],
)
def test_replace_lecture_refuses_up_front_when_git_cannot_stage_or_commit_and_changes_nothing(
    tmp_path, hold, message
):
    """A stale index lock, or a cherry-pick or revert left open, makes git refuse the commit:
    Replace would have written its removals by then. Refused before any write."""
    lib = replace_library(tmp_path)
    path = lib.root / ".git" / hold
    path.write_text("" if hold == "index.lock" else lib.head() + "\n")

    _assert_refused(lib, REPLACE_A, message)


def test_replace_lecture_whose_commit_git_refuses_after_the_preflight_runs_again_and_finishes(tmp_path):
    """A failure the preflight can't foresee (a pre-commit hook that says no, a full disk) leaves
    the removals written and `replace_pending` set; once git agrees, running again commits them
    and swaps the flags. — passes before: it pins how a rerun converges, which this change keeps."""
    from arbor_worker.source_flags import read_flags

    lib = replace_library(tmp_path)
    hook = lib.root / ".git" / "hooks" / "pre-commit"
    hook.parent.mkdir(exist_ok=True)
    hook.write_text("#!/bin/sh\necho 'hook says no' >&2\nexit 1\n")
    hook.chmod(0o755)

    code, _, err = _replace(lib)

    assert code == 1 and "git commit failed" in err
    flags = read_flags(lib.root, REPLACE_SOURCE)
    assert (flags.replace_pending, flags.rebuild) == (True, False)
    assert lib.status() != ""
    hook.unlink()

    code, _, err = _replace(lib)

    assert code == 0, err
    flags = read_flags(lib.root, REPLACE_SOURCE)
    assert (flags.replace_pending, flags.rebuild) == (False, True)
    assert lib.status() == ""
    assert [c["id"] for c in lib.read_json(lib.study("flashcards.json"))["cards"]] == ["fc_b1"]


@pytest.mark.parametrize(
    "document",
    ["[]", '"text"', '{"records": 5}', '{"records": [1]}', '{"records": {"a": 1}}'],
)
def test_replace_lecture_refuses_a_course_manifest_of_the_wrong_shape_in_one_line(tmp_path, document):
    """Valid JSON that isn't a manifest used to end in a traceback (TypeError, AttributeError)."""
    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "arbor-course.json").write_text(document)
    _run_git(lib.root, "commit", "-q", "-am", "manifest of the wrong shape")

    _assert_refused(lib, REPLACE_A, "arbor-course.json")


def test_replace_lecture_on_a_manifest_whose_lectures_is_not_a_map_refuses_for_no_source_in_one_line(
    tmp_path,
):
    """A hand-edited `lectures` value is no longer a wrong-shape manifest: it loads as no lectures
    (P1 F7), so the refusal is the ordinary one, a lecture with no record and so no source."""
    from arbor_worker.course_manifest import CourseManifest

    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "arbor-course.json").write_text('{"records": [], "lectures": 5}')
    _run_git(lib.root, "commit", "-q", "-am", "a lectures value that is not a map")
    assert CourseManifest.load(lib.root / "Bio").lectures() == {}  # it loads, with no traceback

    _assert_refused(lib, REPLACE_A, "no source file")


def _point_source_at(lib: ReplaceLibrary, source_path: str) -> None:
    manifest_path = lib.root / "Bio" / "arbor-course.json"
    manifest = json.loads(manifest_path.read_text())
    for record in manifest["records"]:
        if record["digest_file"] == REPLACE_A:
            record["source_path"] = source_path
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    _run_git(lib.root, "commit", "-q", "-am", "source path edited by hand")


@pytest.mark.parametrize("how", ["absolute", "parent", "inside-then-out"])
def test_replace_lecture_refuses_a_source_path_that_leaves_the_library_and_changes_nothing(tmp_path, how):
    """The path is read from a manifest anyone can edit: a file that exists outside the library
    must not stand in for the lecture's source, and no flag is keyed by such a path."""
    lib = replace_library(tmp_path)
    outside = tmp_path / "outside.pdf"
    outside.write_bytes(b"%PDF-1.4 outside")
    _point_source_at(
        lib, {"absolute": str(outside), "parent": "../outside.pdf", "inside-then-out": "Bio/../../outside.pdf"}[how]
    )

    _assert_refused(lib, REPLACE_A, "isn't inside the library")

    assert outside.read_bytes() == b"%PDF-1.4 outside"
