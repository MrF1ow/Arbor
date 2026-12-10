from pathlib import Path

from arbor_worker.indexer import index_course, open_db, reindex_root
from tests.docx_helpers import make_docx


def test_reindex_finds_digest_text(tmp_path: Path):
    course = tmp_path / "Biology"
    digests = course / "digests"
    digests.mkdir(parents=True)
    digest = digests / "2026-08-19.md"
    digest.write_text("# Mitochondria\n\nPowerhouse of the cell.\n")
    totals = reindex_root(tmp_path)
    assert totals["Biology"] == 1
    conn = open_db(tmp_path)
    row = conn.execute(
        "SELECT title FROM search_index WHERE search_index MATCH 'mitochondria'"
    ).fetchone()
    conn.close()
    assert row is not None
    assert row[0] == "Mitochondria"


def test_index_course_after_write(tmp_path: Path):
    course = tmp_path / "Chem"
    digests = course / "digests"
    digests.mkdir(parents=True)
    (digests / "2026-08-20.md").write_text("# Bonds\n\nIonic and covalent.\n")
    count = index_course(tmp_path, "Chem")
    assert count == 1


def test_open_db_uses_wal_and_a_busy_timeout(tmp_path: Path):
    from arbor_worker.indexer import open_db

    conn = open_db(tmp_path)
    try:
        assert conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
        assert conn.execute("PRAGMA busy_timeout").fetchone()[0] == 5000
    finally:
        conn.close()


def test_a_card_deleted_from_the_deck_is_gone_from_the_search_after_the_class_is_indexed_again(
    tmp_path: Path,
):
    import json

    from arbor_worker.indexer import index_courses

    study = tmp_path / "Bio" / "study"
    study.mkdir(parents=True)
    deck = {
        "schema_version": 1,
        "course": "Bio",
        "cards": [
            {"id": "fc_gone", "front": "Gone mitosis", "back": "B", "tags": [],
             "source": {"digest": "digests/a.md", "heading": "Cells"}},
            {"id": "fc_stays", "front": "Stays meiosis", "back": "B", "tags": [],
             "source": {"digest": "digests/b.md", "heading": "Cells"}},
        ],
    }
    (study / "flashcards.json").write_text(json.dumps(deck))
    index_courses(tmp_path, ["Bio"])
    conn = open_db(tmp_path)
    assert conn.execute("SELECT count(*) FROM search_index WHERE kind = 'card'").fetchone()[0] == 2
    conn.close()

    deck["cards"] = deck["cards"][1:]
    (study / "flashcards.json").write_text(json.dumps(deck))
    index_courses(tmp_path, ["Bio"])

    conn = open_db(tmp_path)
    paths = [r[0] for r in conn.execute("SELECT path FROM search_index WHERE kind = 'card'")]
    conn.close()
    assert paths == ["Bio/study/flashcards.json#fc_stays"]


def test_a_deck_quiz_and_map_that_are_deleted_leave_no_study_rows_in_the_search(tmp_path: Path):
    import json

    from arbor_worker.indexer import index_courses

    study = tmp_path / "Bio" / "study"
    study.mkdir(parents=True)
    source = {"digest": "digests/a.md", "heading": "Cells"}
    (study / "flashcards.json").write_text(json.dumps({
        "schema_version": 1, "course": "Bio",
        "cards": [{"id": "fc_1", "front": "F", "back": "B", "tags": [], "source": source}],
    }))
    (study / "quiz.json").write_text(json.dumps({
        "schema_version": 1, "course": "Bio",
        "questions": [{"id": "q_1", "type": "multiple_choice", "prompt": "P?", "choices": ["a", "b", "c", "d"],
                       "answer_index": 0, "explanation": "E", "source": source}],
    }))
    (study / "concepts.json").write_text(json.dumps({
        "schema_version": 1, "course": "Bio",
        "nodes": [{"id": "n", "name": "N", "summary": "S", "kind": "concept", "sources": [source]}],
        "edges": [],
    }))
    index_courses(tmp_path, ["Bio"])
    for name in ("flashcards.json", "quiz.json", "concepts.json"):
        (study / name).unlink()

    index_courses(tmp_path, ["Bio"])

    conn = open_db(tmp_path)
    left = conn.execute("SELECT count(*) FROM search_index WHERE kind IN ('card', 'question', 'concept')").fetchone()[0]
    conn.close()
    assert left == 0


def test_replace_lecture_leaves_no_row_of_the_lecture_in_the_search_index(tmp_path: Path):
    """The command's own reindex, at the seam a person uses: a search for the removed cards."""
    from tests.test_study_progress import REPLACE_A, replace_library, _run_cli_main

    lib = replace_library(tmp_path)
    conn = open_db(lib.root)
    before = {r[0] for r in conn.execute("SELECT path FROM search_index WHERE course = 'Bio' AND kind != 'digest'")}
    conn.close()
    assert "Bio/study/flashcards.json#fc_a1" in before and "Bio/study/quiz.json#q_a1" in before

    code, _, err = _run_cli_main(
        ["replace-lecture", "--root", str(lib.root), "--course", "Bio", "--digest", REPLACE_A]
    )

    assert code == 0, err
    conn = open_db(lib.root)
    after = {r[0] for r in conn.execute("SELECT path FROM search_index WHERE course = 'Bio' AND kind != 'digest'")}
    chem = {r[0] for r in conn.execute("SELECT path FROM search_index WHERE course = 'Chem'")}
    conn.close()
    assert after == {
        "Bio/study/flashcards.json#fc_b1",
        "Bio/study/quiz.json#q_b1",
        "Bio/study/concepts.json#shared",
        "Bio/study/concepts.json#beta",
    }
    assert chem == {"Chem/study/flashcards.json#fc_chem"}
