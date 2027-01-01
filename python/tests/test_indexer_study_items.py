from __future__ import annotations

import contextlib
import io
import json
import sqlite3
import subprocess
import threading
from pathlib import Path

import pytest

from arbor_worker import cli
from arbor_worker.chat import _fts_match_expr, _fts_search
from arbor_worker.events import parse_lines
from arbor_worker.indexer import index_course, open_db, reindex_root
from arbor_worker.sync import GitSyncError
from tests.ui_overhaul_fixtures import FAKE_FLASHCARDS_INTRO_JSON, build_ui_overhaul_root


def _search_hits(
    root: Path,
    query: str,
    *,
    course: str | None = None,
    kinds: tuple[str, ...] | None = None,
    limit: int = 25,
):
    # The index test keeps its own AND query: every word of the query must match.
    words = [word.replace('"', "") for word in query.split()]
    assert words
    match_expr = _fts_match_expr(" ".join(f'"{word}"' for word in words))
    clauses = ["search_index MATCH ?"]
    params: list[object] = [match_expr]
    if course is not None:
        clauses.append("course = ?")
        params.append(course)
    if kinds:
        placeholders = ",".join("?" for _ in kinds)
        clauses.append(f"kind IN ({placeholders})")
        params.extend(kinds)
    params.append(limit)
    conn = open_db(root)
    try:
        return conn.execute(
            f"""
            SELECT course, path, kind, title
            FROM search_index
            WHERE {' AND '.join(clauses)}
            ORDER BY rank
            LIMIT ?
            """,
            tuple(params),
        ).fetchall()
    finally:
        conn.close()


def _card_source() -> dict:
    return {"digest": "digests/intro.md", "heading": "Intro"}


def test_reindex_indexes_card_with_fragment_path(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    study = course / "study"
    study.mkdir(parents=True)
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "intro.md").write_text("# Intro\n\nWelcome.\n")
    (study / "flashcards.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Bio",
                "cards": [
                    {
                        "id": "fc_frontonly",
                        "front": "Zorbamax",
                        "back": "Rare word back",
                        "source": _card_source(),
                    }
                ],
            }
        )
        + "\n"
    )
    reindex_root(root)
    rows = _search_hits(root, "Zorbamax", course="Bio")
    card_rows = [r for r in rows if r[2] == "card"]
    assert len(card_rows) == 1
    assert card_rows[0][1] == "Bio/study/flashcards.json#fc_frontonly"
    assert card_rows[0][3] == "Zorbamax"


def test_chat_fts_ignores_many_matching_card_rows(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Biology"
    digests = course / "digests"
    study = course / "study"
    digests.mkdir(parents=True)
    study.mkdir(parents=True)
    (course / "course.md").write_text("# Biology\n\nOverview.\n")
    (digests / "lecture.md").write_text(
        "# Lecture\n\n## Pigments\n\nChlorophyll absorbs light.\n"
    )
    cards = []
    for i in range(10):
        cards.append(
            {
                "id": f"fc_noise_{i}",
                "front": f"Chlorophyll card {i}",
                "back": "Answer",
                "source": {"digest": "digests/lecture.md", "heading": "Pigments"},
            }
        )
    (study / "flashcards.json").write_text(
        json.dumps({"schema_version": 1, "course": "Biology", "cards": cards}) + "\n"
    )
    index_course(root, "Biology")
    hits = _fts_search(root, "Biology", "Chlorophyll", 8)
    assert hits
    assert all("digests/" in h["path"] for h in hits)


def test_chat_fts_prefers_digest_over_concept_rows_for_concept(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Biology"
    digests = course / "digests"
    study = course / "study"
    digests.mkdir(parents=True)
    study.mkdir(parents=True)
    (digests / "lecture.md").write_text(
        "# Lecture\n\n## Overview\nThis section discusses concept formation.\n"
    )
    nodes = []
    for i in range(30):
        nodes.append(
            {
                "id": f"c_{i}",
                "name": f"Concept label {i}",
                "summary": f"Noise concept {i}",
                "kind": "concept",
                "sources": [{"digest": "digests/lecture.md"}],
            }
        )
    (study / "concepts.json").write_text(
        json.dumps(
            {"schema_version": 1, "course": "Biology", "nodes": nodes, "edges": []}
        )
        + "\n"
    )
    index_course(root, "Biology")
    hits = _fts_search(root, "Biology", "concept", 8)
    assert hits
    assert any("digests/lecture.md" in h["path"] for h in hits)
    assert not any("/study/" in h["path"] for h in hits)


def test_search_hits_include_concept_rows(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Biology"
    study = course / "study"
    study.mkdir(parents=True)
    (course / "digests").mkdir(parents=True)
    (study / "concepts.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Biology",
                "nodes": [
                    {
                        "id": "c_findme",
                        "name": "Photosynthesis",
                        "summary": "Light reactions",
                        "kind": "concept",
                        "sources": [{"digest": "digests/intro.md"}],
                    }
                ],
                "edges": [],
            }
        )
        + "\n"
    )
    index_course(root, "Biology")
    rows = _search_hits(root, "Photosynthesis", course="Biology", kinds=("concept",))
    assert len(rows) == 1
    assert rows[0][1].endswith("#c_findme")


def test_reindex_drops_removed_cards(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    study = course / "study"
    study.mkdir(parents=True)
    deck = {
        "schema_version": 1,
        "course": "Bio",
        "cards": [
            {
                "id": "fc_keep",
                "front": "Keep",
                "back": "Stay",
                "source": _card_source(),
            },
            {
                "id": "fc_drop",
                "front": "Dropunique",
                "back": "Gone",
                "source": _card_source(),
            },
        ],
    }
    (study / "flashcards.json").write_text(json.dumps(deck) + "\n")
    index_course(root, "Bio")
    deck["cards"] = [c for c in deck["cards"] if c["id"] != "fc_drop"]
    (study / "flashcards.json").write_text(json.dumps(deck) + "\n")
    index_course(root, "Bio")
    conn = open_db(root)
    try:
        drop_rows = conn.execute(
            "SELECT path FROM search_index WHERE path = ?",
            ("Bio/study/flashcards.json#fc_drop",),
        ).fetchall()
        keep_rows = conn.execute(
            "SELECT path FROM search_index WHERE path = ?",
            ("Bio/study/flashcards.json#fc_keep",),
        ).fetchall()
    finally:
        conn.close()
    assert drop_rows == []
    assert len(keep_rows) == 1


def test_generate_reindexes_without_separate_reindex(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    fx = build_ui_overhaul_root(tmp_path)
    root = fx.root
    conn = open_db(root)
    conn.execute("DELETE FROM search_index")
    conn.commit()
    conn.close()
    monkeypatch.setenv("ARBOR_FAKE_MD", FAKE_FLASHCARDS_INTRO_JSON)
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = cli.main(
            [
                "generate",
                "--root",
                str(root),
                "--course",
                "Bio",
                "--skill",
                "flashcards",
                "--provider",
                "fake",
            ]
        )
    assert code == 0
    rows = _search_hits(root, "life", course="Bio", kinds=("card",))
    assert rows, parse_lines(out.getvalue())


def test_column_filter_ignores_course_path_kind_metadata(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    study = course / "study"
    study.mkdir(parents=True)
    (study / "flashcards.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Bio",
                "cards": [
                    {
                        "id": "fc_meta",
                        "front": "Unrelated front",
                        "back": "Unrelated back",
                        "source": _card_source(),
                    }
                ],
            }
        )
        + "\n"
    )
    index_course(root, "Bio")
    assert _search_hits(root, "Bio", course="Bio") == []
    assert _search_hits(root, "card", course="Bio") == []


def test_invalid_study_json_does_not_break_index(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    digests = course / "digests"
    study = course / "study"
    digests.mkdir(parents=True)
    study.mkdir(parents=True)
    (digests / "intro.md").write_text("# Intro\n\nHello.\n")
    (study / "flashcards.json").write_text("{not json\n")
    count = index_course(root, "Bio")
    assert count == 1
    conn = open_db(root)
    try:
        rows = conn.execute(
            "SELECT kind FROM search_index WHERE course = 'Bio'"
        ).fetchall()
    finally:
        conn.close()
    assert rows == [("digest",)]


def test_concept_figures_are_not_indexed(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    study = course / "study"
    study.mkdir(parents=True)
    (study / "concepts.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Bio",
                "nodes": [
                    {
                        "id": "fig_1",
                        "name": "Figurename",
                        "summary": "Diagram",
                        "kind": "figure",
                        "sources": [],
                    }
                ],
                "edges": [],
            }
        )
        + "\n"
    )
    index_course(root, "Bio")
    rows = _search_hits(root, "Figurename", course="Bio")
    assert rows == []


def _write_one_concept_class(root: Path, course_name: str, concept_name: str) -> None:
    course = root / course_name
    (course / "digests").mkdir(parents=True)
    (course / "study").mkdir(parents=True)
    (course / "study" / "concepts.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": course_name,
                "nodes": [
                    {
                        "id": "c_one",
                        "name": concept_name,
                        "summary": "Plain summary",
                        "kind": "concept",
                        "sources": [],
                    }
                ],
                "edges": [],
            }
        )
        + "\n"
    )


def test_multi_word_query_ignores_metadata_in_either_order(tmp_path: Path):
    root = tmp_path / "Knowledge"
    _write_one_concept_class(root, "Helix", "Light reactions")
    index_course(root, "Helix")
    # "concept" is only the kind, "Helix" only the course, "study" only in the path.
    for query in (
        "light concept",
        "concept light",
        "light Helix",
        "Helix light",
        "light study",
        "study light",
    ):
        assert _search_hits(root, query) == [], query
    assert len(_search_hits(root, "light reactions")) == 1


def test_chat_fts_query_of_only_metadata_words_returns_nothing(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Helix"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "lecture.md").write_text(
        "# Lecture\n\n## Overview\nPlain words only.\n"
    )
    index_course(root, "Helix")
    # "digest" is the kind, "Helix" the course, "digests" part of the path.
    assert _fts_search(root, "Helix", "digest", 8) == []
    assert _fts_search(root, "Helix", "digest Helix", 8) == []
    assert _fts_search(root, "Helix", "Helix digests", 8) == []


def test_chat_fts_body_word_with_metadata_words_matches_only_body_rows(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Helix"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "lecture.md").write_text(
        "# Lecture\n\n## Overview\nPlain words only.\n"
    )
    (course / "digests" / "other.md").write_text(
        "# Other\n\n## Overview\nNothing relevant here.\n"
    )
    index_course(root, "Helix")
    for question in ("plain digest", "digest plain", "plain Helix", "Helix plain"):
        hits = _fts_search(root, "Helix", question, 8)
        assert [hit["path"] for hit in hits] == ["Helix/digests/lecture.md"], question


def test_corrupt_manifest_does_not_abort_reindex(tmp_path: Path):
    root = tmp_path / "Knowledge"
    for name in ("Broken", "Fine"):
        digests = root / name / "digests"
        digests.mkdir(parents=True)
        (digests / "intro.md").write_text(f"# Intro {name}\n\nSomething.\n")
    (root / "Broken" / "study").mkdir()
    (root / "Broken" / "study" / "flashcards.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Broken",
                "cards": [
                    {
                        "id": "fc_b",
                        "front": "Brokenfront",
                        "back": "b",
                        "source": {"digest": "digests/intro.md", "heading": "Intro"},
                    }
                ],
            }
        )
        + "\n"
    )
    (root / "Broken" / "arbor-course.json").write_text(
        "<<<<<<< HEAD\n{not json\n=======\n>>>>>>> branch\n"
    )
    reindex_root(root)
    conn = open_db(root)
    try:
        courses = {r[0] for r in conn.execute("SELECT DISTINCT course FROM search_index")}
    finally:
        conn.close()
    assert courses == {"Broken", "Fine"}
    assert _search_hits(root, "Brokenfront", course="Broken", kinds=("card",))


def test_card_row_carries_source_path_and_page_range(tmp_path: Path):
    root = tmp_path / "Knowledge"
    course = root / "Bio"
    (course / "digests").mkdir(parents=True)
    (course / "study").mkdir(parents=True)
    (course / "digests" / "intro.md").write_text(
        "# Intro\n\n<!-- arbor-pages:3-5 -->\nBody.\n"
    )
    (course / "arbor-course.json").write_text(
        json.dumps(
            {
                "version": 1,
                "records": [
                    {"digest_file": "digests/intro.md", "source_path": "Bio/intro.pdf"}
                ],
            }
        )
    )
    (course / "study" / "flashcards.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "course": "Bio",
                "cards": [
                    {"id": "fc_src", "front": "Srcfront", "back": "b", "source": _card_source()}
                ],
            }
        )
        + "\n"
    )
    index_course(root, "Bio")
    conn = open_db(root)
    try:
        row = conn.execute(
            "SELECT page_range, source_path FROM search_index WHERE kind = 'card'"
        ).fetchone()
    finally:
        conn.close()
    assert row == ("3-5", "Bio/intro.pdf")


@pytest.mark.parametrize("name", ["arbor.db", "arbor.db-wal", "arbor.db-shm", "arbor.db-journal"])
def test_a_shared_library_never_opens_the_index_through_a_link(tmp_path: Path, name: str):
    (tmp_path / ".arbor").mkdir()
    (tmp_path / ".arbor/library.json").write_text("{}")
    outside = tmp_path / "outside"
    (tmp_path / ".arbor" / name).symlink_to(outside)
    assert _fts_search(tmp_path, None, "leaf", 5) == []
    with pytest.raises(GitSyncError, match="is a link"):
        open_db(tmp_path)
    assert not outside.exists()


@pytest.mark.parametrize("name", ["arbor.db", "arbor.db-wal", "arbor.db-shm", "arbor.db-journal"])
def test_a_plain_file_kept_for_a_link_does_not_stop_the_index(tmp_path: Path, name: str):
    (tmp_path / ".arbor").mkdir()
    (tmp_path / ".arbor" / name).write_text("../elsewhere/arbor.db")
    conn = open_db(tmp_path)
    conn.execute("INSERT INTO search_index (course, body) VALUES ('c', 'leaf')")
    conn.commit()
    conn.close()
    found = open_db(tmp_path).execute("SELECT course FROM search_index").fetchall()
    assert found == [("c",)]


@pytest.mark.parametrize("in_git", [True, False])
@pytest.mark.parametrize("rel", [".arbor", ".arbor/arbor.db"])
def test_the_user_s_own_link_to_the_index_works_when_not_shared(
    tmp_path: Path, rel: str, in_git: bool
):
    root = tmp_path / "library"
    (root / "course/digests").mkdir(parents=True)
    (root / "course/digests/leaf.md").write_text("# Leaf\n\nquuxword\n")
    disk = tmp_path / "disk"
    disk.mkdir()
    if rel == ".arbor":
        (root / rel).symlink_to(disk)
    else:
        (root / ".arbor").mkdir()
        (root / rel).symlink_to(disk / "arbor.db")
    if in_git:
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "course"], check=True)
    assert cli.main(["reindex", "--root", str(root)]) == 0
    assert len(_fts_search(root, None, "quuxword", 5)) == 1
    assert (root / rel).is_symlink()

    for name in ("arbor.db", "arbor.db-wal", "arbor.db-shm"):
        (disk / name).unlink(missing_ok=True)
    (disk / "arbor.db").write_text("my notes\n" * 50)
    with pytest.raises(sqlite3.DatabaseError, match="not a database"):
        reindex_root(root)
    assert (root / rel).is_symlink()
    assert [path.name for path in disk.iterdir()] == ["arbor.db"]
    assert (disk / "arbor.db").read_text() == "my notes\n" * 50


def test_the_user_s_own_link_works_without_git_or_with_unreadable_settings(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    disk = tmp_path / "disk"
    disk.mkdir()
    (disk / "sync.json").write_bytes(b"\xff\xfe")
    root = tmp_path / "library"
    root.mkdir()
    (root / ".arbor").symlink_to(disk)
    monkeypatch.setenv("PATH", str(tmp_path))
    open_db(root).close()
    assert _fts_search(root, None, "leaf", 5) == []
    (root / ".git").mkdir()  # a repo, but git can't say what it tracks
    with pytest.raises(GitSyncError, match="is a link"):
        open_db(root)


def test_reindex_says_when_the_library_folder_is_a_link(tmp_path: Path, capsys):
    root = tmp_path / "library"
    root.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    (root / ".arbor").symlink_to(outside)
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "add", ".arbor"], check=True)
    assert cli.main(["reindex", "--root", str(root)]) == 1
    assert "is a link" in capsys.readouterr().err
    assert _fts_search(root, None, "leaf", 5) == []
    assert list(outside.iterdir()) == []


def test_opening_a_new_index_waits_for_another_process_that_creates_it(tmp_path: Path):
    (tmp_path / ".arbor").mkdir()
    other = sqlite3.connect(tmp_path / ".arbor/arbor.db", check_same_thread=False)
    other.execute("BEGIN IMMEDIATE")
    other.execute("CREATE TABLE jobs (id)")
    timer = threading.Timer(0.2, other.commit)
    timer.start()
    open_db(tmp_path).close()
    timer.join()
    other.close()
