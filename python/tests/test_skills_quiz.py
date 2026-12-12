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


def _question(
    prompt: str,
    *,
    digest: str = "digests/2026-08-15.md",
    question_id: str | None = None,
    choices: list[str] | None = None,
    answer_index: int = 1,
    extra: dict | None = None,
) -> dict:
    question = {
        "type": "multiple_choice",
        "prompt": prompt,
        "choices": choices
        or ["Nucleus", "Cytoplasm", "Mitochondria", "Golgi"],
        "answer_index": answer_index,
        "explanation": f"Explanation for {prompt}",
        "source": {"digest": digest, "heading": "Cells"},
    }
    if question_id is not None:
        question["id"] = question_id
    if extra:
        question.update(extra)
    return question


def _pack(*questions: dict) -> dict:
    return {
        "schema_version": 1,
        "course": "Biology",
        "questions": list(questions),
    }


def _write_digests(root: Path) -> None:
    digest_dir = root / "Biology" / "digests"
    digest_dir.mkdir(parents=True)
    (digest_dir / "2026-08-15.md").write_text("# Cells\n\nCells divide.\n")
    (digest_dir / "2026-08-16.md").write_text("# Mitosis\n\nMitosis produces two cells.\n")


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
                "quiz",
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


def _valid_fake_pack(count: int = 10) -> str:
    return json.dumps(
        _pack(
            *[
                _question(f"Where does process {index} occur?", question_id="model-junk")
                for index in range(count)
            ]
        )
    )


def _skill():
    return SKILLS["quiz"]


def test_validate_assigns_stable_ids_and_ignores_model_ids():
    skill = _skill()

    first = skill.validate(
        _pack(_question("  Where   Does Glycolysis Occur?  ", question_id="junk"))
    )
    same = skill.validate(_pack(_question("where does glycolysis occur?")))
    different_digest = skill.validate(
        _pack(_question("where does glycolysis occur?", digest="digests/2026-08-16.md"))
    )

    assert first.questions[0].id.startswith("q_")
    assert len(first.questions[0].id) == 10
    assert first.questions[0].id != "junk"
    assert first.questions[0].id == same.questions[0].id
    assert first.questions[0].id != different_digest.questions[0].id


@pytest.mark.parametrize(
    "payload",
    [
        _pack(_question("")),
        _pack(_question("Where does glycolysis occur?", choices=["A", "B", "C"])),
        _pack(_question("Where does glycolysis occur?", answer_index=4)),
        _pack(_question("Where does glycolysis occur?", extra={"hint": "cytoplasm"})),
    ],
)
def test_validate_rejects_invalid_cards(payload: dict):
    with pytest.raises(ValidationError):
        _skill().validate(payload)


def test_validate_rejects_duplicate_normalized_prompts():
    with pytest.raises(ValueError, match="duplicate"):
        _skill().validate(
            _pack(
                _question("Where does glycolysis occur?"),
                _question("  where   DOES glycolysis occur?  "),
            )
        )


def test_generate_writes_quiz_manifest_and_commit(git_repo: Path, monkeypatch):
    _write_digests(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_pack())

    code, events = _run_generate(git_repo)

    assert code == 0
    artifact = json.loads((git_repo / "Biology" / "study" / "quiz.json").read_text())
    assert len(artifact["questions"]) >= 10
    assert all(question["id"].startswith("q_") for question in artifact["questions"])
    manifest = json.loads(
        (git_repo / "Biology" / "study" / "manifest.json").read_text()
    )
    assert manifest["artifacts"]["quiz"]["file"] == "quiz.json"
    subject = subprocess.run(
        ["git", "-C", str(git_repo), "log", "-1", "--pretty=%s"],
        capture_output=True,
        check=True,
        text=True,
    ).stdout.strip()
    assert subject == "study: Biology quiz"
    assert "skill_done" in [event["type"] for event in events]


def test_second_generate_skips_unchanged_digests(git_repo: Path, monkeypatch):
    _write_digests(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_pack())
    first_code, _ = _run_generate(git_repo)
    assert first_code == 0
    prior_head = _head(git_repo)

    code, events = _run_generate(git_repo)

    assert code == 0
    assert [event["type"] for event in events] == ["skill_stale_skipped"]
    assert _head(git_repo) == prior_head


def test_force_regenerates_with_stable_ids(git_repo: Path, monkeypatch):
    _write_digests(git_repo)
    monkeypatch.setenv("ARBOR_FAKE_MD", _valid_fake_pack())
    first_code, _ = _run_generate(git_repo)
    assert first_code == 0
    artifact_path = git_repo / "Biology" / "study" / "quiz.json"
    first_ids = [
        question["id"] for question in json.loads(artifact_path.read_text())["questions"]
    ]

    refreshed = _pack(
        *[_question(f"Where does process {index} occur?", question_id="different-junk")
          for index in range(10)],
        _question("Where does meiosis occur?"),
    )
    monkeypatch.setenv("ARBOR_FAKE_MD", json.dumps(refreshed))
    code, events = _run_generate(git_repo, "--force")
    second_ids = [
        question["id"] for question in json.loads(artifact_path.read_text())["questions"]
    ]

    assert code == 0
    assert "skill_done" in [event["type"] for event in events]
    assert second_ids[:10] == first_ids


def test_invalid_json_leaves_prior_quiz_untouched(git_repo: Path, monkeypatch):
    _write_digests(git_repo)
    artifact_path = git_repo / "Biology" / "study" / "quiz.json"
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
            return ProviderResult(markdown=_valid_fake_pack(2))

    monkeypatch.setattr(
        "arbor_worker.provider.registry.FakeProvider",
        lambda markdown, models=None, available=True: CountingProvider(),
    )

    code, _ = _run_generate(git_repo)

    assert code == 0
    assert len(requests) == 2
    artifact = json.loads((git_repo / "Biology" / "study" / "quiz.json").read_text())
    assert len(artifact["questions"]) == 2


# --- whole-class merge adopts a lecture's scoped questions -------------------------

_LEC_A = "digests/2026-08-15.md"
_LEC_B = "digests/2026-08-16.md"


def _merge_course(tmp_path: Path) -> Path:
    course_dir = tmp_path / "Biology"
    (course_dir / "digests").mkdir(parents=True)
    for name in ("2026-08-15.md", "2026-08-16.md"):
        (course_dir / "digests" / name).write_text("# Lecture\n\nBody.\n")
    return course_dir


def _qid(prompt: str, digest: str) -> str:
    return _skill().validate(_pack(_question(prompt, digest=digest))).questions[0].id


def _merge(existing_questions, origins, fresh_questions, course_dir):
    from arbor_worker.skills.quiz import merge_full_run_pack

    skill = _skill()
    existing = skill.validate(_pack(*existing_questions))
    fresh = skill.validate(_pack(*fresh_questions))
    return merge_full_run_pack(fresh, existing, origins, course_dir)


def test_merge_scoped_question_suppresses_reworded_fresh_and_becomes_full(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    scoped_id = _qid("Where does glycolysis occur?", _LEC_A)
    merged, origins, added = _merge(
        [_question("Where does glycolysis occur?", digest=_LEC_A)],
        {scoped_id: "scoped"},
        [_question("Which site hosts glycolysis?", digest=_LEC_A)],
        course_dir,
    )
    assert [q.id for q in merged.questions] == [scoped_id]
    assert origins[scoped_id] == "full"
    assert added == []


def test_merge_course_prefixed_scoped_citation_suppresses_unprefixed_fresh(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    prefixed = f"Biology/{_LEC_A}"
    scoped_id = _qid("Where does glycolysis occur?", prefixed)
    merged, origins, added = _merge(
        [_question("Where does glycolysis occur?", digest=prefixed)],
        {scoped_id: "scoped"},
        [_question("Which site hosts glycolysis?", digest=_LEC_A)],
        course_dir,
    )
    assert [q.id for q in merged.questions] == [scoped_id]
    assert origins[scoped_id] == "full"
    assert added == []


@pytest.mark.parametrize("origin", ["manual", "text"])
def test_merge_manual_and_text_questions_do_not_suppress_fresh(
    tmp_path: Path, origin: str
):
    course_dir = _merge_course(tmp_path)
    kept_id = _qid("Kept note?", _LEC_A)
    fresh_id = _qid("Fresh question?", _LEC_A)
    merged, origins, added = _merge(
        [_question("Kept note?", digest=_LEC_A)],
        {kept_id: origin},
        [_question("Fresh question?", digest=_LEC_A)],
        course_dir,
    )
    assert {q.id for q in merged.questions} == {kept_id, fresh_id}
    assert origins[kept_id] == origin
    assert origins[fresh_id] == "full"
    assert added == [fresh_id]


def test_merge_scoped_question_leaves_other_lectures_fresh_added(tmp_path: Path):
    course_dir = _merge_course(tmp_path)
    scoped_id = _qid("Where does glycolysis occur?", _LEC_A)
    other_id = _qid("What does mitosis produce?", _LEC_B)
    merged, origins, added = _merge(
        [_question("Where does glycolysis occur?", digest=_LEC_A)],
        {scoped_id: "scoped"},
        [
            _question("Which site hosts glycolysis?", digest=_LEC_A),
            _question("What does mitosis produce?", digest=_LEC_B),
        ],
        course_dir,
    )
    assert [q.id for q in merged.questions] == [scoped_id, other_id]
    assert origins[scoped_id] == "full"
    assert origins[other_id] == "full"
    assert added == [other_id]


def test_merge_covered_lecture_still_takes_fresh_questions_already_in_pack(
    tmp_path: Path,
):
    course_dir = _merge_course(tmp_path)
    stable_id = _qid("Where does glycolysis occur?", _LEC_A)
    scoped_id = _qid("What makes ATP?", _LEC_A)
    merged, origins, added = _merge(
        [
            _question("Where does glycolysis occur?", digest=_LEC_A),
            _question("What makes ATP?", digest=_LEC_A),
        ],
        {scoped_id: "scoped"},
        [
            _question("Where does glycolysis occur?", digest=_LEC_A),
            _question("Which site hosts glycolysis?", digest=_LEC_A),
        ],
        course_dir,
    )
    assert {q.id for q in merged.questions} == {stable_id, scoped_id}
    assert origins[scoped_id] == "full"
    assert origins[stable_id] == "full"
    assert added == []


# --- a lecture rewritten in place carries its thorough markers to its new hash ---------


def _sha(path: Path) -> str:
    import hashlib

    return hashlib.sha256(path.read_bytes()).hexdigest()


def _write_pack(course_dir: Path, *questions: dict) -> list[str]:
    """`study/quiz.json` holding these questions, as a run leaves it; returns their ids."""
    pack = _skill().validate(_pack(*questions))
    (course_dir / "study").mkdir(exist_ok=True)
    (course_dir / "study" / "quiz.json").write_text(pack.model_dump_json(by_alias=True))
    return [question.id for question in pack.questions]


def test_carried_markers_keep_the_thorough_question_and_its_id_through_a_normal_merge(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import (
        carry_thorough_markers,
        load_study_origins,
        thorough_origin,
        write_study_origins,
    )
    from arbor_worker.skills.quiz import merge_full_run_pack

    course_dir = _merge_course(tmp_path)
    digest = course_dir / "digests" / "2026-08-15.md"
    (course_dir / "digests" / "2026-08-16.md").write_text("# Mitosis\n\nCells divide.\n")
    old_sha = _sha(digest)
    thorough = _question("Where does glycolysis occur?", digest=_LEC_A)
    synthesis = _question("How do glycolysis and the Krebs cycle connect?", digest=_LEC_A)
    thorough_id = _qid(thorough["prompt"], _LEC_A)
    synthesis_id = _qid(synthesis["prompt"], _LEC_A)
    path = course_dir / "study" / "origins.json"
    write_study_origins(
        path,
        {
            thorough_id: thorough_origin("thorough", old_sha),
            synthesis_id: thorough_origin("synthesis", old_sha),
        },
    )
    digest.write_text(digest.read_text() + "\nThe pages the file grew by.\n")  # rewritten in place
    new_sha = _sha(digest)

    assert carry_thorough_markers(tmp_path, "Biology", {old_sha: new_sha}) is True

    origins = load_study_origins(path)
    assert origins == {
        thorough_id: thorough_origin("thorough", new_sha),
        synthesis_id: thorough_origin("synthesis", new_sha),
    }
    skill = _skill()
    merged, _, added = merge_full_run_pack(
        skill.validate(_pack(_question("Which site hosts glycolysis?", digest=_LEC_A))),
        skill.validate(_pack(thorough, synthesis)),
        origins,
        course_dir,
        lecture_hashes={_LEC_A: new_sha},
    )
    assert [q.id for q in merged.questions] == [thorough_id, synthesis_id]
    assert added == []


def test_carrying_markers_leaves_the_questions_of_another_lecture_with_the_same_hash(
    tmp_path: Path,
):
    from arbor_worker.skills.flashcards import (
        carry_thorough_markers,
        load_study_origins,
        thorough_origin,
        write_study_origins,
    )

    course_dir = _merge_course(tmp_path)
    digest_a = course_dir / "digests" / "2026-08-15.md"
    digest_b = course_dir / "digests" / "2026-08-16.md"
    digest_b.write_bytes(digest_a.read_bytes())  # byte-identical digests share one hash
    shared_sha = _sha(digest_a)
    question_a = _question("Where does glycolysis occur?", digest=_LEC_A)
    question_b = _question("Where does the Krebs cycle occur?", digest=_LEC_B)
    id_a, id_b = _write_pack(course_dir, question_a, question_b)
    path = course_dir / "study" / "origins.json"
    write_study_origins(
        path,
        {
            id_a: thorough_origin("thorough", shared_sha),
            id_b: thorough_origin("thorough", shared_sha),
        },
    )
    digest_a.write_text(digest_a.read_text() + "\nThe pages the file grew by.\n")
    grown_sha = _sha(digest_a)

    assert carry_thorough_markers(tmp_path, "Biology", {shared_sha: grown_sha}) is True

    assert load_study_origins(path) == {
        id_a: thorough_origin("thorough", grown_sha),
        id_b: thorough_origin("thorough", shared_sha),
    }
