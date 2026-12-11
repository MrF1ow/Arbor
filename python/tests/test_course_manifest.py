import json
from pathlib import Path

from arbor_worker.course_manifest import (
    CourseManifest,
    DigestRecord,
    SourceFingerprintState,
)


def _record(**over) -> DigestRecord:
    base = dict(
        source_path="Bio/mega.pdf",
        source_hash="hash-1",
        page_count=150,
        start_page=1,
        end_page=150,
        digest_file="digests/2026-08-12.md",
        model_id="m",
        processing_path="pdf_images",
        generate_mode="single",
        chunk_count=None,
        digested_at="2026-08-12T00:00:00+00:00",
    )
    base.update(over)
    return DigestRecord(**base)


def test_missing_manifest_starts_empty(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    assert m.records() == []
    assert m.latest_for("Bio/mega.pdf") is None
    assert m.is_current("Bio/mega.pdf", "hash-1") is False


def test_record_save_and_reload(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.save()

    again = CourseManifest.load(tmp_path)
    assert again.is_current("Bio/mega.pdf", "hash-1") is True
    assert again.is_current("Bio/mega.pdf", "hash-2") is False
    assert again.latest_for("Bio/mega.pdf")["digest_file"] == "digests/2026-08-12.md"
    assert (tmp_path / CourseManifest.FILENAME).is_file()


def test_latest_for_uses_most_recent_record(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.record(
        _record(
            source_hash="hash-2",
            page_count=300,
            start_page=151,
            end_page=300,
            digest_file="digests/2026-09-01.md",
            digested_at="2026-09-01T00:00:00+00:00",
        )
    )
    latest = m.latest_for("Bio/mega.pdf")
    assert latest["start_page"] == 151
    assert m.is_current("Bio/mega.pdf", "hash-2") is True
    assert m.digest_files() == ["digests/2026-08-12.md", "digests/2026-09-01.md"]


def test_read_digests_returns_label_and_markdown(tmp_path: Path):
    (tmp_path / "digests").mkdir()
    (tmp_path / "digests" / "2026-08-12.md").write_text("# one\n")
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    assert m.read_digests() == [("2026-08-12.md", "# one\n")]


def test_read_digests_skips_missing_files(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    assert m.read_digests() == []


def test_v1_manifest_loads_with_empty_sources(tmp_path: Path):
    (tmp_path / CourseManifest.FILENAME).write_text(
        json.dumps({"version": 1, "records": []}) + "\n"
    )
    m = CourseManifest.load(tmp_path)
    assert m.data["version"] == 1
    assert m.sources() == {}
    assert m.get_source("Bio/mega.pdf") is None


def test_incomplete_fingerprints_are_not_current(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(page_count=4, start_page=3, end_page=4))
    m.set_source(
        "Bio/mega.pdf",
        SourceFingerprintState(
            source_hash="hash-1",
            page_count=4,
            fingerprint_kind="pdf_image",
            page_fingerprints=["", "", "fp3", "fp4"],
            updated_at="2026-08-12T00:00:00+00:00",
        ),
    )
    assert m.is_current("Bio/mega.pdf", "hash-1") is False


def test_complete_fingerprints_with_matching_hash_are_current(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(page_count=3))
    m.set_source(
        "Bio/mega.pdf",
        SourceFingerprintState(
            source_hash="hash-1",
            page_count=3,
            fingerprint_kind="pdf_image",
            page_fingerprints=["a", "b", "c"],
            updated_at="2026-08-12T00:00:00+00:00",
        ),
    )
    assert m.is_current("Bio/mega.pdf", "hash-1") is True


def test_v2_source_fingerprint_round_trip(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    state = SourceFingerprintState(
        source_hash="abc123",
        page_count=3,
        fingerprint_kind="pdf_image",
        page_fingerprints=["fp1", "fp2", "fp3"],
        updated_at="2026-08-12T00:00:00+00:00",
    )
    m.set_source("Bio/mega.pdf", state)
    m.save()

    again = CourseManifest.load(tmp_path)
    assert again.data["version"] == 2
    loaded = again.get_source("Bio/mega.pdf")
    assert loaded == state
    assert again.sources() == {"Bio/mega.pdf": state}


def test_record_with_page_markers_version(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(page_markers_version=1))
    m.save()
    again = CourseManifest.load(tmp_path)
    assert again.records()[0]["page_markers_version"] == 1


# ---- synthesis_pending: a cancel skipped the course notebook (council C4) ----


def test_manifest_without_the_flag_loads_as_not_pending_and_saves_unchanged(tmp_path: Path):
    old = {"version": 1, "records": [json.loads(json.dumps(_record().__dict__))]}
    (tmp_path / "arbor-course.json").write_text(json.dumps(old, indent=2) + "\n")

    m = CourseManifest.load(tmp_path)

    assert m.synthesis_pending() is False
    m.set_synthesis_pending(False)
    m.save()
    assert json.loads((tmp_path / "arbor-course.json").read_text()) == old


def test_synthesis_pending_round_trips_and_clears(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.set_synthesis_pending(True)
    m.save()

    again = CourseManifest.load(tmp_path)
    assert again.synthesis_pending() is True
    assert json.loads((tmp_path / "arbor-course.json").read_text())["synthesis_pending"] is True

    again.set_synthesis_pending(False)
    again.save()
    assert "synthesis_pending" not in json.loads((tmp_path / "arbor-course.json").read_text())
    assert CourseManifest.load(tmp_path).synthesis_pending() is False


def test_restore_puts_the_flag_back_with_the_rest_of_the_manifest(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    snap = m.snapshot()
    m.set_synthesis_pending(True)
    m.restore(snap)
    assert m.synthesis_pending() is False


def _lecture(**over) -> dict:
    base = {
        "digest_sha": "sha-1",
        "parts": [{"start": 1, "end": 10, "file": "parts/p1-10.md", "kind": "digest"}],
    }
    base.update(over)
    return base


def test_lectures_round_trip(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.set_lecture("digests/2026-08-12.md", _lecture())
    m.save()

    again = CourseManifest.load(tmp_path)
    assert again.lectures() == {"digests/2026-08-12.md": _lecture()}
    assert again.get_lecture("digests/2026-08-12.md") == _lecture()
    assert again.get_lecture("digests/other.md") is None
    assert json.loads((tmp_path / CourseManifest.FILENAME).read_text())["lectures"]


def test_manifest_without_lectures_loads_and_saves_as_before(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.set_source(
        "Bio/mega.pdf",
        SourceFingerprintState("hash-1", 1, "pdf_image", ["fp"], "2026-08-12T00:00:00+00:00"),
    )
    m.save()
    before = (tmp_path / CourseManifest.FILENAME).read_text()

    again = CourseManifest.load(tmp_path)
    assert again.lectures() == {}
    again.save()
    assert (tmp_path / CourseManifest.FILENAME).read_text() == before
    assert "lectures" not in json.loads(before)


def test_stale_lecture_entry_is_dropped_on_load(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.set_lecture("digests/2026-08-12.md", _lecture())
    m.set_lecture("digests/gone.md", _lecture(digest_sha="sha-2"))
    m.save()

    again = CourseManifest.load(tmp_path)
    assert list(again.lectures()) == ["digests/2026-08-12.md"]


def test_dropping_the_last_stale_lecture_leaves_no_lectures_key(tmp_path: Path):
    (tmp_path / CourseManifest.FILENAME).write_text(
        json.dumps({"version": 2, "records": [], "lectures": {"digests/gone.md": _lecture()}})
    )
    again = CourseManifest.load(tmp_path)
    again.save()
    assert "lectures" not in json.loads((tmp_path / CourseManifest.FILENAME).read_text())


def test_drop_lecture(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.set_lecture("digests/2026-08-12.md", _lecture())
    m.drop_lecture("digests/2026-08-12.md")
    m.drop_lecture("digests/never.md")
    m.save()
    assert "lectures" not in json.loads((tmp_path / CourseManifest.FILENAME).read_text())


def test_save_interrupted_before_the_rename_leaves_the_old_file_whole(tmp_path: Path, monkeypatch):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    m.save()
    before = (tmp_path / CourseManifest.FILENAME).read_text()

    m.record(_record(source_path="Bio/other.pdf", digest_file="digests/b.md"))

    def boom(src, dst):
        raise OSError("interrupted")

    monkeypatch.setattr("arbor_worker.course_manifest.os.replace", boom)
    try:
        m.save()
    except OSError:
        pass
    else:
        raise AssertionError("save should have raised")

    assert (tmp_path / CourseManifest.FILENAME).read_text() == before
    assert json.loads(before)["records"][0]["source_path"] == "Bio/mega.pdf"
    assert [p.name for p in tmp_path.iterdir()] == [CourseManifest.FILENAME]


def test_a_hand_edited_non_dict_lectures_value_loads_as_no_lectures(tmp_path: Path):
    # P1 F7: a `lectures` value that isn't a map (a hand edit, a bad merge) must not raise a
    # TypeError on every load; it reads as no lectures and the next save leaves no such key.
    for bad in (["digests/a.md"], "digests/a.md", 7, None, True):
        (tmp_path / CourseManifest.FILENAME).write_text(
            json.dumps({"version": 2, "records": [_record().__dict__], "lectures": bad})
        )
        again = CourseManifest.load(tmp_path)
        assert again.lectures() == {}
        assert again.get_lecture("digests/2026-08-12.md") is None
        again.set_lecture("digests/2026-08-12.md", _lecture())
        again.save()
        assert list(CourseManifest.load(tmp_path).lectures()) == ["digests/2026-08-12.md"]


def test_a_lectures_entry_that_is_not_a_dict_is_dropped_on_load(tmp_path: Path):
    (tmp_path / CourseManifest.FILENAME).write_text(
        json.dumps(
            {
                "version": 2,
                "records": [_record().__dict__, _record(digest_file="digests/b.md").__dict__],
                "lectures": {"digests/2026-08-12.md": _lecture(), "digests/b.md": "oops"},
            }
        )
    )
    again = CourseManifest.load(tmp_path)
    assert list(again.lectures()) == ["digests/2026-08-12.md"]
    assert again.get_lecture("digests/b.md") is None


def test_stamp_latest_puts_the_file_as_it_is_now_on_the_sources_latest_record(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(end_page=100, page_count=150, source_hash="old"))
    m.record(_record(source_path="Bio/other.pdf", source_hash="other"))
    m.record(_record(start_page=101, end_page=150, page_count=150, source_hash="old"))
    assert m.is_current("Bio/mega.pdf", "new") is False

    m.stamp_latest("Bio/mega.pdf", "new", 120)

    first, other, latest = m.records()
    assert (latest["source_hash"], latest["page_count"]) == ("new", 120)
    assert (first["source_hash"], first["page_count"]) == ("old", 150)  # only the latest
    assert other["source_hash"] == "other"
    assert m.is_current("Bio/mega.pdf", "new") is True


def test_stamp_latest_of_a_source_with_no_record_changes_nothing(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    before = m.snapshot()
    m.stamp_latest("Bio/never.pdf", "new", 3)
    assert m.snapshot() == before


# ---- P8: where a source is named, and moving it ----


def _fingerprints(pages: int = 2) -> SourceFingerprintState:
    return SourceFingerprintState("hash-1", pages, "pdf_image", [f"f{i}" for i in range(pages)], "2026-08-12T00:00:00+00:00")


def test_source_paths_lists_every_path_the_manifest_names(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(source_path="Bio/recorded.pdf"))
    m.record(_record(source_path="Bio/recorded.pdf", digest_file="digests/2026-08-13.md"))
    m.set_source("Bio/fingerprinted-only.pdf", _fingerprints())

    assert m.source_paths() == {"Bio/recorded.pdf", "Bio/fingerprinted-only.pdf"}
    assert CourseManifest.load(tmp_path / "nothing").source_paths() == set()


def test_move_source_rewrites_every_record_and_the_fingerprint_entry(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record(source_path="Bio/old.pdf"))
    m.record(_record(source_path="Bio/old.pdf", digest_file="digests/2026-08-13.md"))
    m.record(_record(source_path="Bio/other.pdf", digest_file="digests/2026-08-14.md"))
    m.set_source("Bio/old.pdf", _fingerprints())
    m.set_source("Bio/other.pdf", _fingerprints(3))

    m.move_source("Bio/old.pdf", "Bio/new.pdf")

    assert [r["source_path"] for r in m.records()] == ["Bio/new.pdf", "Bio/new.pdf", "Bio/other.pdf"]
    assert set(m.sources()) == {"Bio/new.pdf", "Bio/other.pdf"}
    assert m.get_source("Bio/new.pdf") == _fingerprints()
    assert m.source_paths() == {"Bio/new.pdf", "Bio/other.pdf"}


def test_move_source_of_a_path_the_manifest_does_not_name_changes_nothing(tmp_path: Path):
    m = CourseManifest.load(tmp_path)
    m.record(_record())
    before = m.snapshot()

    m.move_source("Bio/absent.pdf", "Bio/new.pdf")

    assert m.data == before
