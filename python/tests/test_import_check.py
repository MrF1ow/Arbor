"""The content check behind `classify-import` (RFC D9, D16, D17, I4).

Every case builds a small library by hand: a class folder, an `arbor-course.json` that
records a digested source with its page fingerprints, and the digest file. `.docx` files
keep the page counts large and the runs fast; one PDF case shows the same rules hold for
rendered pages.
"""

from __future__ import annotations

import json
import shutil
from dataclasses import replace
import sys
from pathlib import Path

import pytest
from docx import Document

from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.errors import ArborError
from arbor_worker.hashing import hash_file
from arbor_worker.import_check import ContentCheck, check_content, classify_import
from arbor_worker.page_fingerprints import EMPTY_TEXT_FINGERPRINT, PageFingerprintResult, fingerprint_source

from docx_helpers import make_docx

COURSE = "Bio"
PDF_TEXT = "Cell respiration lecture slide"
DIGEST = "digests/2026-01-01-0900.md"


def _pages(n: int, tag: str = "p") -> list[str]:
    return [f"{tag} {i}: " + "a different sentence about cells and energy. " * 3 for i in range(1, n + 1)]


def _library(tmp_path: Path) -> Path:
    root = tmp_path / "Knowledge"
    (root / COURSE).mkdir(parents=True)
    return root


def _register(
    root: Path,
    source: Path,
    rel: str,
    *,
    digested: set[int] | None = None,
    title: str = "Cell Respiration",
    digest_file: str = DIGEST,
    kind: str | None = None,
    stored_hash: str | None = None,
    delete_source: bool = False,
    with_state: bool = True,
) -> None:
    """Record `source` as digested under `Bio/<rel>`, with fingerprints for `digested` pages."""
    fp = fingerprint_source(source)
    wanted = set(range(1, len(fp.fingerprints) + 1)) if digested is None else digested
    fingerprints = [f if i in wanted else "" for i, f in enumerate(fp.fingerprints, start=1)]
    source_path = f"{COURSE}/{rel}"
    source_hash = stored_hash or hash_file(source)
    manifest = CourseManifest.load(root / COURSE)
    manifest.record(
        DigestRecord(
            source_path=source_path,
            source_hash=source_hash,
            page_count=len(fp.fingerprints),
            start_page=min(wanted),
            end_page=max(wanted),
            digest_file=digest_file,
            model_id="m",
            processing_path="text",
            generate_mode="single",
            chunk_count=None,
            digested_at="2026-01-01T09:00:00+00:00",
        )
    )
    if with_state:
        manifest.set_source(
            source_path,
            SourceFingerprintState(
                source_hash=source_hash,
                page_count=len(fp.fingerprints),
                fingerprint_kind=kind or fp.kind,
                page_fingerprints=fingerprints,
                updated_at="2026-01-01T09:00:00+00:00",
            ),
        )
    manifest.save()
    digest_abs = root / COURSE / digest_file
    digest_abs.parent.mkdir(parents=True, exist_ok=True)
    if not digest_abs.exists():
        digest_abs.write_text(f"<!-- arbor-pages:1-{len(fp.fingerprints)} -->\n# {title}\n\nNotes.\n")
    if delete_source:
        source.unlink()


def _incoming(tmp_path: Path, paragraphs: list[str], name: str = "notes.docx") -> Path:
    folder = tmp_path / "Downloads"
    folder.mkdir(exist_ok=True)
    return make_docx(folder / name, paragraphs)


def _one(root: Path, path: Path, subfolder: str | None = None) -> dict:
    results = classify_import(root, COURSE, [path], subfolder)
    assert len(results) == 1
    return results[0]


def _stored_docx(tmp_path: Path, root: Path, paragraphs: list[str], **register) -> Path:
    stored = make_docx(root / COURSE / "notes.docx", paragraphs)
    _register(root, stored, "notes.docx", **register)
    return stored


LECTURE = [{"digest_file": DIGEST, "title": "Cell Respiration"}]


def test_a_file_with_no_matching_name_is_not_a_clash(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    incoming = _incoming(tmp_path, _pages(4), name="other.docx")
    assert _one(root, incoming) == {
        "path": str(incoming),
        "name": "other.docx",
        "clash": False,
        "status": None,
        "old_pages": None,
        "new_pages": None,
        "lectures": [],
    }


def test_same_bytes_are_the_same_file_even_when_few_pages_were_digested(tmp_path: Path):
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3})
    incoming = _incoming(tmp_path, _pages(10))
    incoming.write_bytes(stored.read_bytes())
    assert _one(root, incoming) == {
        "path": str(incoming),
        "name": "notes.docx",
        "clash": True,
        "status": "same",
        "old_pages": 10,
        "new_pages": 10,
        "lectures": LECTURE,
    }


def test_a_re_export_with_the_same_text_and_new_bytes_contains_the_old_pages(tmp_path: Path):
    # C30: the text of a docx or deck can't show what else changed (a table, a chart), so
    # only the hash makes it `same`; the same text with other bytes is an update that has
    # nothing to patch.
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(10))
    incoming = _incoming(tmp_path, _pages(10))
    doc = Document(str(stored))
    doc.core_properties.author = "Google Drive export"
    doc.save(str(incoming))
    assert hash_file(incoming) != hash_file(stored)
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 10)


def test_a_re_export_of_a_partly_digested_file_still_has_pages_to_digest(tmp_path: Path):
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3, 8, 9, 10})
    incoming = _incoming(tmp_path, _pages(10))
    doc = Document(str(stored))
    doc.core_properties.author = "Google Drive export"
    doc.save(str(incoming))
    assert _one(root, incoming)["status"] == "contains_old"


def test_a_grown_copy_of_a_file_digested_on_pages_1_to_3_and_8_to_10(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3, 8, 9, 10})
    incoming = _incoming(tmp_path, _pages(14))
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 14)
    assert result["lectures"] == LECTURE


def test_a_ten_page_file_cut_to_eight_pages_contains_the_old_pages(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10))
    incoming = _incoming(tmp_path, _pages(8))
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 8)


def test_the_same_cut_with_one_edit_is_a_different_file(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10))
    edited = _pages(8)
    edited[3] = "an edited page about something else entirely"
    result = _one(root, _incoming(tmp_path, edited))
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 10, 8)


def test_a_one_page_stub_of_a_hundred_page_file_is_a_different_file(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(100))
    result = _one(root, _incoming(tmp_path, _pages(1)))
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 100, 1)


def test_a_file_just_over_half_the_old_length_can_still_contain_it(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3, 4, 5})
    assert _one(root, _incoming(tmp_path, _pages(5)))["status"] == "contains_old"
    assert _one(root, _incoming(tmp_path, _pages(4)))["status"] == "different"


def test_three_pages_digested_do_not_make_a_four_page_stub_an_update(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(40), digested={1, 2, 3})
    assert _one(root, _incoming(tmp_path, _pages(4)))["status"] == "different"


def test_an_insert_in_the_middle_still_contains_the_old_pages(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10))
    inserted = _pages(10)
    inserted.insert(5, "a brand new page inserted in the middle of the file")
    result = _one(root, _incoming(tmp_path, inserted))
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 11)


def test_a_delete_in_front_of_the_digested_pages_still_contains_them(tmp_path: Path):
    # F34: the digested pages 8-10 now sit at 4-6, so none has its own page number inside
    # the 6-page file; the alignment route still finds them, as it does for a fully
    # digested file.
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={8, 9, 10})
    result = _one(root, _incoming(tmp_path, _pages(10)[4:]))
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 6)


def test_the_half_length_floor_still_holds_for_pages_found_by_alignment(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={8, 9, 10})
    result = _one(root, _incoming(tmp_path, _pages(10)[7:]))
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 10, 3)


def test_an_unrelated_file_against_a_source_digested_on_page_one_only_is_different(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1})
    result = _one(root, _incoming(tmp_path, _pages(20, tag="unrelated")))
    assert result["status"] == "different"


def test_an_unrelated_file_against_pages_one_to_three_of_ten_is_not_the_same_file(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3})
    result = _one(root, _incoming(tmp_path, _pages(10, tag="unrelated")))
    assert result["status"] == "different"


def test_fingerprints_of_another_kind_never_match(tmp_path: Path, make_pptx):
    root = _library(tmp_path)
    slides = [f"Slide {i}: " + "mitochondria produce ATP for eukaryotic cells. " * 6 for i in range(1, 5)]
    stored = make_pptx(root / COURSE / "deck.pptx", slides)
    _register(root, stored, "deck.pptx", kind="pptx_image", stored_hash="an-older-hash")
    incoming = make_pptx(tmp_path / "deck.pptx", slides)
    assert fingerprint_source(incoming).kind == "pptx_text"
    result = _one(root, incoming)
    assert (result["clash"], result["status"]) == (True, "different")


def test_a_name_on_disk_with_no_lecture_was_never_digested(tmp_path: Path):
    root = _library(tmp_path)
    make_docx(root / COURSE / "notes.docx", _pages(5))
    incoming = _incoming(tmp_path, _pages(7))
    assert _one(root, incoming) == {
        "path": str(incoming),
        "name": "notes.docx",
        "clash": True,
        "status": "not_digested",
        "old_pages": 0,
        "new_pages": 7,
        "lectures": [],
    }


def test_a_file_that_cannot_be_read_is_different_with_an_error(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6))
    incoming = tmp_path / "Downloads" / "notes.docx"
    incoming.parent.mkdir()
    incoming.write_bytes(b"this is not a zip file")
    result = _one(root, incoming)
    assert result["clash"] is True
    assert result["status"] == "different"
    assert result["old_pages"] == 6
    assert result["new_pages"] is None
    assert result["lectures"] == LECTURE
    assert isinstance(result["error"], str) and result["error"]


def test_a_source_whose_file_is_gone_still_clashes_and_is_checked_from_its_fingerprints(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), delete_source=True)
    assert not (root / COURSE / "notes.docx").exists()
    result = _one(root, _incoming(tmp_path, _pages(12)))
    assert (result["clash"], result["status"], result["old_pages"], result["new_pages"]) == (
        True,
        "contains_old",
        10,
        12,
    )
    assert result["lectures"] == LECTURE


def test_the_same_bytes_are_found_even_when_the_stored_file_is_gone(tmp_path: Path):
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(10))
    data = stored.read_bytes()
    stored.unlink()
    incoming = _incoming(tmp_path, _pages(2))
    incoming.write_bytes(data)
    result = _one(root, incoming)
    assert (result["clash"], result["status"], result["old_pages"], result["new_pages"]) == (True, "same", 10, 10)
    assert "error" not in result


def test_a_clash_is_per_folder(tmp_path: Path):
    root = _library(tmp_path)
    (root / COURSE / "week3").mkdir()
    stored = make_docx(root / COURSE / "week3" / "notes.docx", _pages(6))
    _register(root, stored, "week3/notes.docx")
    incoming = _incoming(tmp_path, _pages(6))
    assert _one(root, incoming)["clash"] is False
    assert _one(root, incoming, "week4")["clash"] is False
    in_week3 = _one(root, incoming, "week3")
    assert (in_week3["clash"], in_week3["status"]) == (True, "same")
    assert in_week3["lectures"] == LECTURE


def test_names_are_compared_lowercased(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6))
    incoming = _incoming(tmp_path, _pages(6), name="NOTES.docx")
    result = _one(root, incoming)
    assert (result["clash"], result["name"]) == (True, "NOTES.docx")


def test_a_source_split_into_two_lectures_lists_both(tmp_path: Path):
    root = _library(tmp_path)
    stored = make_docx(root / COURSE / "notes.docx", _pages(10))
    _register(root, stored, "notes.docx", digested={1, 2, 3, 4, 5}, title="Glycolysis")
    _register(
        root,
        stored,
        "notes.docx",
        digested={6, 7, 8, 9, 10},
        title="Krebs Cycle",
        digest_file="digests/2026-01-02-0900.md",
    )
    result = _one(root, _incoming(tmp_path, _pages(10, tag="new")))
    assert [lecture["title"] for lecture in result["lectures"]] == ["Glycolysis", "Krebs Cycle"]
    assert [lecture["digest_file"] for lecture in result["lectures"]] == [
        "digests/2026-01-01-0900.md",
        "digests/2026-01-02-0900.md",
    ]


def test_a_lecture_without_a_heading_is_titled_by_its_file_name(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    (root / COURSE / DIGEST).write_text("No heading here.\n")
    result = _one(root, _incoming(tmp_path, _pages(4, tag="new")))
    assert result["lectures"] == [{"digest_file": DIGEST, "title": "2026-01-01-0900"}]


def test_a_manifest_without_fingerprints_compares_only_the_hash(tmp_path: Path):
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(6), with_state=False)
    incoming = _incoming(tmp_path, _pages(6))
    doc = Document(str(stored))
    doc.core_properties.author = "Google Drive export"
    doc.save(str(incoming))
    assert hash_file(incoming) != hash_file(stored)
    different = _one(root, incoming)
    assert (different["status"], different["old_pages"]) == ("different", 6)
    incoming.write_bytes(stored.read_bytes())
    assert _one(root, incoming)["status"] == "same"


def test_pdf_pages_are_compared_as_rendered_images(tmp_path: Path, make_pdf):
    root = _library(tmp_path)
    # Pages with enough text that no OCR re-render stands in for their picture (C43).
    stored = make_pdf(root / COURSE / "notes.pdf", pages=10, text=PDF_TEXT)
    _register(root, stored, "notes.pdf", digested={1, 2, 3, 8, 9, 10})
    (tmp_path / "grown").mkdir()
    (tmp_path / "other").mkdir()
    grown = make_pdf(tmp_path / "grown" / "notes.pdf", pages=14, text=PDF_TEXT)
    unrelated = make_pdf(tmp_path / "other" / "notes.pdf", pages=10, text="Unrelated pages about another subject")
    result = _one(root, grown)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 10, 14)
    assert _one(root, unrelated)["status"] == "different"


def test_classify_import_never_writes_the_library(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3})
    make_docx(root / COURSE / "loose.docx", _pages(3))

    def snapshot() -> dict[str, bytes]:
        return {str(p.relative_to(root)): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file()}

    before = snapshot()
    classify_import(
        root,
        COURSE,
        [_incoming(tmp_path, _pages(14)), _incoming(tmp_path, _pages(3), name="loose.docx")],
        None,
    )
    assert snapshot() == before


def test_results_come_back_in_the_order_the_paths_were_given(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    first = _incoming(tmp_path, _pages(4), name="zzz.docx")
    second = _incoming(tmp_path, _pages(4), name="notes.docx")
    results = classify_import(root, COURSE, [first, second], None)
    assert [r["name"] for r in results] == ["zzz.docx", "notes.docx"]
    assert [r["clash"] for r in results] == [False, True]


@pytest.mark.parametrize("subfolder", ["..", "a/b", "", ".hidden"])
def test_an_invalid_subfolder_is_refused(tmp_path: Path, subfolder: str):
    root = _library(tmp_path)
    with pytest.raises(ArborError, match="Invalid subfolder"):
        classify_import(root, COURSE, [_incoming(tmp_path, _pages(2))], subfolder)


@pytest.mark.parametrize(
    "subfolder", ["study", "digests", "_arbor_cache", "local", "chat", "Study", "DIGESTS", "_ARBOR_Cache", "Local", "CHAT"]
)
def test_a_subfolder_the_app_reserves_is_refused_whatever_its_case(tmp_path: Path, subfolder: str):
    # Rust's `validate_import_subfolder` refuses these (`is_reserved_course_name`), so the
    # check must not call such an import a clean no-clash.
    root = _library(tmp_path)
    with pytest.raises(ArborError, match="Invalid subfolder"):
        classify_import(root, COURSE, [_incoming(tmp_path, _pages(2))], subfolder)


def test_a_subfolder_that_only_looks_reserved_is_checked_as_usual(tmp_path: Path):
    # Rust lowercases ASCII only, so "ſtudy" (a long s) and "study2" are ordinary folders.
    root = _library(tmp_path)
    for subfolder in ("study2", "ſtudy", "locals"):
        result = _one(root, _incoming(tmp_path, _pages(2)), subfolder)
        assert result["clash"] is False


@pytest.mark.parametrize("course", [".", "..", "", "a/b", "a\\b", ".git", ".hidden"])
def test_an_invalid_course_name_is_refused(tmp_path: Path, course: str):
    root = _library(tmp_path)
    (root / ".git").mkdir()
    with pytest.raises(ArborError, match="Invalid course name"):
        classify_import(root, course, [_incoming(tmp_path, _pages(2))], None)


@pytest.mark.parametrize("course", ["Local", "Chat", "local", "chat"])
def test_a_legacy_class_named_like_a_reserved_scope_is_still_checked(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, course: str
):
    # Rust refuses these names only for NEW classes; an existing folder is still listed
    # and imported into, so the check must answer for it exactly as for class `Bio`.
    monkeypatch.setattr(sys.modules[__name__], "COURSE", course)
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(10), digested={1, 2, 3, 8, 9, 10})
    result = _one(root, _incoming(tmp_path, _pages(14)))
    assert (result["clash"], result["status"], result["old_pages"], result["new_pages"]) == (
        True,
        "contains_old",
        10,
        14,
    )
    assert result["lectures"] == LECTURE
    assert _one(root, _incoming(tmp_path, _pages(2), name="fresh.docx"))["clash"] is False


def test_a_sources_entry_missing_a_key_is_reported_in_one_line(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    manifest_path = root / COURSE / CourseManifest.FILENAME
    data = json.loads(manifest_path.read_text())
    del data["sources"][f"{COURSE}/notes.docx"]["fingerprint_kind"]
    manifest_path.write_text(json.dumps(data))
    with pytest.raises(ArborError) as raised:
        classify_import(root, COURSE, [_incoming(tmp_path, _pages(4))], None)
    message = str(raised.value)
    assert "\n" not in message
    assert f"{COURSE}/{CourseManifest.FILENAME}" in message and "fingerprint_kind" in message


def test_a_path_that_is_not_a_file_is_refused(tmp_path: Path):
    root = _library(tmp_path)
    with pytest.raises(ArborError, match="Invalid path"):
        classify_import(root, COURSE, [tmp_path / "missing.docx"], None)
    with pytest.raises(ArborError, match="Invalid path"):
        classify_import(root, COURSE, [tmp_path], None)


def test_a_missing_class_is_refused(tmp_path: Path):
    root = _library(tmp_path)
    with pytest.raises(ArborError, match="Class not found"):
        classify_import(root, "Chemistry", [_incoming(tmp_path, _pages(2))], None)


def test_check_content_reports_a_shift_only_when_pages_moved():
    def state(fps: list[str]) -> SourceFingerprintState:
        return SourceFingerprintState("old", len(fps), "docx_text", fps, "t")

    def read(fps: list[str]):
        return lambda: PageFingerprintResult("docx_text", fps)

    old = [f"h{i}" for i in range(10)]
    grown = check_content(state(old), "new", read(old + ["h10", "h11"]))
    assert grown == ContentCheck("contains_old", 10, 12, shifted=False)
    moved = check_content(state(old), "new", read(old[:5] + ["x"] + old[5:]))
    assert moved == ContentCheck("contains_old", 10, 11, shifted=True)
    unrelated = check_content(state(old), "new", read([f"u{i}" for i in range(10)]))
    assert unrelated == ContentCheck("different", 10, 10, shifted=False)


def test_check_content_does_not_read_the_pages_when_the_hash_matches():
    stored = SourceFingerprintState("same-hash", 7, "docx_text", ["a"] * 7, "t")

    def read():
        raise AssertionError("the hash already says it is the same file")

    assert check_content(stored, "same-hash", read) == ContentCheck("same", 7, 7, shifted=False)


def test_check_content_finds_digested_pages_that_a_delete_moved_out_of_their_numbers():
    old = [f"h{i}" for i in range(10)]
    stored = SourceFingerprintState("old", 10, "docx_text", ["", "", "", "", "", "", "", *old[7:]], "t")
    cut = check_content(stored, "new", lambda: PageFingerprintResult("docx_text", old[4:]))
    assert cut == ContentCheck("contains_old", 10, 6, shifted=True)
    stub = check_content(stored, "new", lambda: PageFingerprintResult("docx_text", old[7:]))
    assert stub == ContentCheck("different", 10, 3, shifted=False)


def test_check_content_does_not_read_the_pages_when_nothing_was_digested():
    stored = SourceFingerprintState("old", 10, "docx_text", [], "t")

    def read():
        raise AssertionError("with no digested page there is nothing to compare the pages with")

    assert check_content(stored, "new", read, lambda: 7) == ContentCheck("different", 10, 7, shifted=False)
    blank = SourceFingerprintState("old", 10, "docx_text", [""] * 10, "t")
    assert check_content(blank, "new", read, lambda: 12) == ContentCheck("different", 10, 12, shifted=False)


def test_a_manifest_without_fingerprints_never_fingerprints_the_incoming_file(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6), with_state=False)
    incoming = _incoming(tmp_path, _pages(9))

    def refuse(*args, **kwargs):
        raise AssertionError("the incoming file was fingerprinted")

    monkeypatch.setattr("arbor_worker.import_check.fingerprint_source", refuse)
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 6, 9)
    assert "error" not in result


def test_a_manifest_without_fingerprints_still_reports_an_unreadable_file(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6), with_state=False)
    incoming = tmp_path / "Downloads" / "notes.docx"
    incoming.parent.mkdir()
    incoming.write_bytes(b"this is not a zip file")
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 6, None)
    assert isinstance(result["error"], str) and result["error"]


def test_a_lecture_whose_digest_file_was_deleted_is_not_listed(tmp_path: Path):
    # Risks: "Delete the extra lecture's file first" must leave the old split source with
    # one lecture, so the dialog can offer Replace.
    root = _library(tmp_path)
    stored = make_docx(root / COURSE / "notes.docx", _pages(10))
    _register(root, stored, "notes.docx", digested={1, 2, 3, 4, 5}, title="Glycolysis")
    _register(
        root,
        stored,
        "notes.docx",
        digested={6, 7, 8, 9, 10},
        title="Krebs Cycle",
        digest_file="digests/2026-01-02-0900.md",
    )
    (root / COURSE / "digests/2026-01-02-0900.md").unlink()
    result = _one(root, _incoming(tmp_path, _pages(10, tag="new")))
    assert result["lectures"] == [{"digest_file": DIGEST, "title": "Glycolysis"}]


@pytest.mark.parametrize("record", ["junk", {"source_path": 5, "digest_file": DIGEST}, {"digest_file": 7}])
def test_a_malformed_record_is_reported_in_one_line(tmp_path: Path, record):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    manifest_path = root / COURSE / CourseManifest.FILENAME
    data = json.loads(manifest_path.read_text())
    data["records"].append(record)
    manifest_path.write_text(json.dumps(data))
    with pytest.raises(ArborError) as raised:
        classify_import(root, COURSE, [_incoming(tmp_path, _pages(4))], None)
    message = str(raised.value)
    assert "\n" not in message and f"{COURSE}/{CourseManifest.FILENAME}" in message


def test_a_lecture_without_a_heading_is_titled_like_the_app_lists_it(tmp_path: Path):
    # Rust list_digests falls back to date_from_stem: "2026-01-01T0900" → "2026-01-01 · 09:00".
    root = _library(tmp_path)
    stamped = "digests/2026-01-01T0900.md"
    stored = make_docx(root / COURSE / "notes.docx", _pages(4))
    _register(root, stored, "notes.docx", digest_file=stamped)
    (root / COURSE / stamped).write_text("No heading here.\n")
    result = _one(root, _incoming(tmp_path, _pages(4, tag="new")))
    assert result["lectures"] == [{"digest_file": stamped, "title": "2026-01-01 · 09:00"}]


# ---- council round 1 (C30-C37) ------------------------------------------------------


def _state(fingerprints: list[str], kind: str = "docx_text", pages: int | None = None):
    return SourceFingerprintState("old-hash", pages or len(fingerprints), kind, fingerprints, "t")


@pytest.mark.parametrize("kind", ["pdf_image", "pptx_image", "pptx_text", "docx_text"])
def test_a_different_hash_is_never_the_same_file_whatever_the_fingerprint_kind(kind: str):
    # C30, C39 / D9: a page's text can't show a changed picture, and a scanned page's
    # fingerprint can't show an edit its OCR text hides; only the file's hash says `same`.
    fingerprints = [f"page-{i}" for i in range(6)]
    result = check_content(_state(fingerprints, kind), "new-hash", lambda: PageFingerprintResult(kind, fingerprints))
    assert result == ContentCheck("contains_old", 6, 6, shifted=False)


def test_a_deck_with_a_new_picture_and_the_same_text_contains_the_old_slides(tmp_path: Path, make_pptx):
    from PIL import Image
    from pptx import Presentation
    from pptx.util import Inches

    root = _library(tmp_path)
    slides = [f"Slide {i}: " + "mitochondria produce ATP for eukaryotic cells. " * 6 for i in range(1, 5)]
    stored = make_pptx(root / COURSE / "deck.pptx", slides)
    _register(root, stored, "deck.pptx")
    incoming = make_pptx(tmp_path / "deck.pptx", slides)
    chart = tmp_path / "chart.png"
    Image.new("RGB", (200, 120), "blue").save(chart)
    deck = Presentation(str(incoming))
    deck.slides[2].shapes.add_picture(str(chart), Inches(1), Inches(3))
    deck.save(str(incoming))
    assert hash_file(incoming) != hash_file(stored)
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 4, 4)


def test_a_pdf_with_the_same_pages_and_new_bytes_contains_the_old_pages(tmp_path: Path, make_pdf):
    root = _library(tmp_path)
    stored = make_pdf(root / COURSE / "notes.pdf", pages=5, text=PDF_TEXT)
    _register(root, stored, "notes.pdf")
    (tmp_path / "again").mkdir()
    incoming = tmp_path / "again" / "notes.pdf"
    incoming.write_bytes(stored.read_bytes() + b"\n%% a re-export adds a trailing comment\n")
    assert hash_file(incoming) != hash_file(stored)
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("contains_old", 5, 5)
    again = tmp_path / "same-bytes" / "notes.pdf"
    again.parent.mkdir()
    again.write_bytes(stored.read_bytes())
    assert _one(root, again)["status"] == "same"


def _chart_pdf(path: Path, bars_on_page_2: list[int]) -> Path:
    # Pages that are one picture with no extractable text, as a scan or a chart export is.
    import fitz

    labels = ["Figure 1 Glycolysis", "Figure 2 Krebs cycle", "Figure 3 Electron chain"]
    out = fitz.open()
    for index, label in enumerate(labels):
        drawing = fitz.open()
        sheet = drawing.new_page()
        sheet.insert_text((72, 120), label, fontsize=28)
        heights = bars_on_page_2 if index == 1 else [100, 200, 150]
        for k, height in enumerate(heights):
            sheet.draw_rect(
                fitz.Rect(100 + 120 * k, 700 - height, 180 + 120 * k, 700), color=(0, 0, 0), fill=(0.2, 0.4, 0.8)
            )
        page = out.new_page()
        page.insert_image(page.rect, pixmap=sheet.get_pixmap(dpi=150))
    out.save(str(path))
    out.close()
    return path


@pytest.mark.skipif(shutil.which("tesseract") is None, reason="a low-text page is fingerprinted from its OCR text")
def test_a_pdf_whose_chart_changed_but_whose_scanned_text_did_not_is_not_the_same_file(tmp_path: Path):
    # C39, C43: prepare/pdf.py swaps a page with under 20 characters of text for a re-render
    # of its OCR text, so the changed bars hash like the old ones. Such a page says nothing
    # about its picture, so it never matches: the file is neither the same nor an update.
    root = _library(tmp_path)
    stored = _chart_pdf(root / COURSE / "lec.pdf", [100, 200, 150])
    _register(root, stored, "lec.pdf")
    (tmp_path / "new").mkdir()
    incoming = _chart_pdf(tmp_path / "new" / "lec.pdf", [300, 50, 250])
    assert hash_file(incoming) != hash_file(stored)
    assert fingerprint_source(incoming).fingerprints == fingerprint_source(stored).fingerprints
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 3, 3)


@pytest.mark.skipif(shutil.which("tesseract") is None, reason="a low-text page is fingerprinted from its OCR text")
def test_figures_with_the_same_captions_are_not_an_update_of_another_figures_file(tmp_path: Path):
    # C43: eight different charts captioned like the old file's must not preselect Update.
    root = _library(tmp_path)
    stored = _chart_pdf(root / COURSE / "figures.pdf", [100, 200, 150])
    _register(root, stored, "figures.pdf")
    (tmp_path / "lecture4").mkdir()
    incoming = _chart_pdf(tmp_path / "lecture4" / "figures.pdf", [20, 380, 90])
    assert _one(root, incoming)["status"] == "different"


def test_pages_of_a_deleted_split_lecture_no_longer_count_as_digested(tmp_path: Path):
    # C44, D6: lecture A holds pages 1-2, lecture B (3-10) was deleted by hand. A file with
    # B's pages and none of A's is no update of A.
    root = _library(tmp_path)
    stored = make_docx(root / COURSE / "notes.docx", _pages(10))
    _register(root, stored, "notes.docx", digested={1, 2}, title="Lecture A")
    _register(
        root, stored, "notes.docx", digested=set(range(3, 11)), title="Lecture B",
        digest_file="digests/2026-01-02-0900.md",
    )
    manifest = CourseManifest.load(root / COURSE)
    full = fingerprint_source(stored).fingerprints
    state = manifest.get_source(f"{COURSE}/notes.docx")
    manifest.set_source(f"{COURSE}/notes.docx", replace(state, page_fingerprints=full))
    manifest.save()
    (root / COURSE / "digests/2026-01-02-0900.md").unlink()
    pages = _pages(10)
    incoming = _incoming(tmp_path, pages[2:] + ["new page one " * 5, "new page two " * 5])
    result = _one(root, incoming)
    assert result["lectures"] == [{"digest_file": DIGEST, "title": "Lecture A"}]
    assert result["status"] == "different"
    # With A's pages kept, the same kind of file is still an update of A.
    (tmp_path / "kept").mkdir()
    kept = make_docx(tmp_path / "kept" / "notes.docx", pages[:2] + pages[3:] + ["new page " * 5])
    assert _one(root, kept)["status"] == "contains_old"


def _picture_only_deck(path: Path, make_pptx, first: str) -> Path:
    # One slide with text and four with none: each of the four hashes the empty text.
    return make_pptx(path, [first, "", "", "", ""])


def test_picture_only_slides_do_not_make_a_different_deck_an_update(tmp_path: Path, make_pptx):
    # C33: sha256("") is what every picture-only slide fingerprints to; it says nothing.
    root = _library(tmp_path)
    old_text = "Photosynthesis converts light energy into chemical energy stored in glucose. " * 3
    new_text = "The French Revolution began in 1789 and reshaped European politics and society. " * 3
    stored = _picture_only_deck(root / COURSE / "deck.pptx", make_pptx, old_text)
    _register(root, stored, "deck.pptx")
    incoming = _picture_only_deck(tmp_path / "deck.pptx", make_pptx, new_text)
    assert fingerprint_source(incoming).kind == "pptx_text"
    result = _one(root, incoming)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 5, 5)


def test_a_deck_digested_only_on_picture_only_slides_is_the_same_file_by_hash_alone(tmp_path: Path, make_pptx):
    root = _library(tmp_path)
    text = "Photosynthesis converts light energy into chemical energy stored in glucose. " * 3
    stored = _picture_only_deck(root / COURSE / "deck.pptx", make_pptx, text)
    _register(root, stored, "deck.pptx", digested={2, 3, 4, 5})
    other = _picture_only_deck(tmp_path / "deck.pptx", make_pptx, text + "plus an edit")
    assert _one(root, other)["status"] == "different"
    again = tmp_path / "again" / "deck.pptx"
    again.parent.mkdir()
    again.write_bytes(stored.read_bytes())
    assert _one(root, again)["status"] == "same"


def test_check_content_counts_a_text_fingerprint_of_nothing_as_never_digested():
    nothing = EMPTY_TEXT_FINGERPRINT
    stored = _state(["a", nothing, nothing, nothing, nothing])
    # Four of five pages "match", but only page 1 was digested and it differs.
    other = check_content(stored, "new", lambda: PageFingerprintResult("docx_text", ["b", nothing, nothing, nothing, nothing]))
    assert other == ContentCheck("different", 5, 5, shifted=False)
    # The same file with a longer ending still holds the one digested page.
    grown = check_content(stored, "new", lambda: PageFingerprintResult("docx_text", ["a", nothing, nothing, nothing, nothing, "z"]))
    assert grown == ContentCheck("contains_old", 5, 6, shifted=False)
    # Nothing but empty pages digested: no page is left to compare, so only the hash can say same.
    blank = _state([nothing] * 5)

    def read():
        raise AssertionError("no page was digested; nothing to compare the pages with")

    assert check_content(blank, "new", read, lambda: 5) == ContentCheck("different", 5, 5, shifted=False)
    assert check_content(blank, "old-hash", read) == ContentCheck("same", 5, 5, shifted=False)


def test_the_empty_text_fingerprint_is_only_ignored_for_text_kinds():
    # An image page never hashes to this, so one that does is a page like any other: the
    # same fingerprints give a different answer for a text kind (C33) and an image kind.
    stored = ["a", EMPTY_TEXT_FINGERPRINT, "b", "c", "d"]
    edited = ["x", EMPTY_TEXT_FINGERPRINT, "b", "c", "d"]
    image = check_content(_state(stored, "pdf_image"), "new", lambda: PageFingerprintResult("pdf_image", edited))
    assert image == ContentCheck("contains_old", 5, 5, shifted=False)  # 4 of 5 digested pages kept
    text = check_content(_state(stored, "docx_text"), "new", lambda: PageFingerprintResult("docx_text", edited))
    assert text == ContentCheck("different", 5, 5, shifted=False)  # 3 of the 4 that say anything


# ---- council round 2 (C39-C42) ------------------------------------------------------


@pytest.mark.parametrize("kind", ["pdf_image", "pptx_image", "pptx_text", "docx_text"])
def test_pages_that_repeat_in_the_stored_file_count_as_never_digested(kind: str):
    # C40 / Q61: eight blank renders (or one divider slide used eight times) match any
    # file that has blank pages, so they say nothing about whether it is an update.
    stored = ["alpha", "beta"] + ["blank"] * 8
    unrelated = ["totally", "different"] + ["blank"] * 8
    result = check_content(_state(stored, kind), "new", lambda: PageFingerprintResult(kind, unrelated))
    assert result == ContentCheck("different", 10, 10, shifted=False)
    grown = check_content(_state(stored, kind), "new", lambda: PageFingerprintResult(kind, stored + ["omega"]))
    assert grown == ContentCheck("contains_old", 10, 11, shifted=False)


def test_a_repeated_page_does_not_hide_the_pages_that_do_match():
    # The informative pages a, b and c are all still there; the divider between them is
    # ignored on both sides, so inserting a page in the middle is still found.
    stored = ["a", "div", "b", "div", "c"]
    grown = check_content(_state(stored), "new", lambda: PageFingerprintResult("docx_text", ["a", "div", "b", "x", "div", "c"]))
    assert grown == ContentCheck("contains_old", 5, 6, shifted=True)


@pytest.mark.parametrize("kind", ["pdf_image", "pptx_image", "docx_text"])
def test_a_file_whose_stored_pages_all_repeat_is_the_same_by_hash_only(kind: str):
    # C40: nothing informative is left, so the pages are not read and only the hash can say same.
    stored = _state(["blank"] * 5, kind)

    def read():
        raise AssertionError("no page says anything; nothing to compare the pages with")

    assert check_content(stored, "new", read, lambda: 5) == ContentCheck("different", 5, 5, shifted=False)
    assert check_content(stored, "old-hash", read) == ContentCheck("same", 5, 5, shifted=False)


def _pdf_of_texts(path: Path, texts: list[str]) -> Path:
    import fitz

    doc = fitz.open()
    for text in texts:
        page = doc.new_page()
        if text:
            page.insert_text((72, 72), text, fontsize=20)
    doc.save(str(path))
    doc.close()
    return path


def test_blank_pdf_pages_do_not_make_an_unrelated_pdf_an_update(tmp_path: Path):
    # C40: ten rendered pages of which eight are blank, against another ten with eight blank.
    root = _library(tmp_path)
    stored = _pdf_of_texts(root / COURSE / "n.pdf", [""] * 8 + ["alpha", "beta"])
    _register(root, stored, "n.pdf")
    (tmp_path / "new").mkdir()
    unrelated = _pdf_of_texts(tmp_path / "new" / "n.pdf", [""] * 8 + ["totally", "different"])
    result = _one(root, unrelated)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 10, 10)


def test_an_all_blank_pdf_is_the_same_by_hash_and_different_otherwise(tmp_path: Path):
    root = _library(tmp_path)
    stored = _pdf_of_texts(root / COURSE / "n.pdf", [""] * 3)
    _register(root, stored, "n.pdf")
    (tmp_path / "new").mkdir()
    other = tmp_path / "new" / "n.pdf"
    other.write_bytes(stored.read_bytes() + b"\n%junk")
    assert hash_file(other) != hash_file(stored)
    assert (_one(root, other)["status"], _one(root, other)["new_pages"]) == ("different", 3)
    other.write_bytes(stored.read_bytes())
    assert _one(root, other)["status"] == "same"


@pytest.mark.parametrize(
    ("digest", "title"),
    [
        ("# Cell\u2028Respiration\n\nNotes.\n", "Cell\u2028Respiration"),
        ("# Cell\x85Respiration\n", "Cell\x85Respiration"),
        ("# Cell\x0cRespiration\n", "Cell\x0cRespiration"),
        ("# Cell Respiration\r\nNotes.\r\n", "Cell Respiration"),
        ("<!-- arbor-pages:1-4 -->\r\n\r\n# Cell Respiration\r\n", "Cell Respiration"),
        ("# Cell\rRespiration\n", "Cell\rRespiration"),
        ("\u2028# Cell Respiration\n", "Cell Respiration"),
        ("\x1c\n# Cell Respiration\n", "2026-01-01-0900"),
    ],
)
def test_a_lecture_title_is_read_the_way_the_app_reads_it(tmp_path: Path, digest: str, title: str):
    # C42: Rust markdown_title walks `str::lines()` (a line ends at "\n" only) and trims
    # Unicode White_Space; Python's splitlines() also splits on U+2028, U+0085 and form feed.
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    (root / COURSE / DIGEST).write_bytes(digest.encode())
    result = _one(root, _incoming(tmp_path, _pages(4, tag="new")))
    assert result["lectures"] == [{"digest_file": DIGEST, "title": title}]


@pytest.mark.parametrize("digested", [False, True])
def test_a_file_picked_from_inside_the_class_folder_is_not_a_clash(tmp_path: Path, digested: bool):
    # C31: Rust import_sources skips such a file (path_is_under); acting on a clash would
    # copy the file onto itself and empty it.
    root = _library(tmp_path)
    inside = make_docx(root / COURSE / "notes.docx", _pages(5))
    if digested:
        _register(root, inside, "notes.docx")
    result = _one(root, inside)
    assert result == {
        "path": str(inside),
        "name": "notes.docx",
        "clash": False,
        "status": None,
        "old_pages": None,
        "new_pages": None,
        "lectures": [],
    }


def test_a_file_in_a_folder_below_the_import_folder_is_not_a_clash_either(tmp_path: Path):
    root = _library(tmp_path)
    (root / COURSE / "week3").mkdir()
    deeper = make_docx(root / COURSE / "week3" / "notes.docx", _pages(5))
    sibling = make_docx(root / COURSE / "notes.docx", _pages(5))
    _register(root, sibling, "notes.docx")
    assert _one(root, deeper)["clash"] is False


def test_a_file_from_another_folder_of_the_class_still_clashes_with_the_import_folder(tmp_path: Path):
    root = _library(tmp_path)
    (root / COURSE / "week3").mkdir()
    stored = make_docx(root / COURSE / "week3" / "notes.docx", _pages(5))
    _register(root, stored, "week3/notes.docx")
    picked = make_docx(root / COURSE / "notes.docx", _pages(7))  # in Bio, not in Bio/week3
    result = _one(root, picked, "week3")
    assert (result["clash"], result["status"]) == (True, "contains_old")


def test_a_file_reached_through_a_link_into_the_class_folder_is_not_a_clash(tmp_path: Path):
    root = _library(tmp_path)
    inside = make_docx(root / COURSE / "notes.docx", _pages(5))
    _register(root, inside, "notes.docx")
    link = tmp_path / "link"
    link.symlink_to(root / COURSE, target_is_directory=True)
    assert _one(root, link / "notes.docx")["clash"] is False


def test_a_source_with_no_lecture_left_was_never_digested(tmp_path: Path):
    # C32 / D21: the lecture's digest file was deleted by hand, so the name clashes but
    # there is nothing to replace, not a status computed against a lecture that is gone.
    root = _library(tmp_path)
    stored = _stored_docx(tmp_path, root, _pages(6))
    (root / COURSE / DIGEST).unlink()
    incoming = _incoming(tmp_path, _pages(8))
    incoming.write_bytes(stored.read_bytes())
    assert _one(root, incoming) == {
        "path": str(incoming),
        "name": "notes.docx",
        "clash": True,
        "status": "not_digested",
        "old_pages": 0,
        "new_pages": 6,
        "lectures": [],
    }
    grown = _one(root, _incoming(tmp_path, _pages(9), name="notes.docx"))
    assert (grown["status"], grown["old_pages"], grown["new_pages"], grown["lectures"]) == ("not_digested", 0, 9, [])


def test_a_source_with_no_lecture_left_and_an_unreadable_file_reports_the_error(tmp_path: Path):
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6))
    (root / COURSE / DIGEST).unlink()
    broken = tmp_path / "Downloads" / "notes.docx"
    broken.parent.mkdir()
    broken.write_bytes(b"not a zip")
    result = _one(root, broken)
    assert (result["status"], result["old_pages"], result["new_pages"]) == ("different", 0, None)
    assert isinstance(result["error"], str) and result["error"]


@pytest.mark.parametrize(
    "overrides",
    [{"page_count": None}, {"page_count": "six"}, {"page_count": True}, {"source_hash": None}, {"source_hash": 7}],
)
def test_a_record_with_a_bad_page_count_or_hash_is_reported_in_one_line(tmp_path: Path, overrides: dict):
    # C35: with no `sources` entry the latest record's hash and page count are all there is.
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(6), with_state=False)
    manifest_path = root / COURSE / CourseManifest.FILENAME
    data = json.loads(manifest_path.read_text())
    data["records"][0].update(overrides)
    manifest_path.write_text(json.dumps(data))
    with pytest.raises(ArborError) as raised:
        classify_import(root, COURSE, [_incoming(tmp_path, _pages(6))], None)
    message = str(raised.value)
    assert "\n" not in message and message.startswith(f"Couldn't read {COURSE}/{CourseManifest.FILENAME}:")


@pytest.mark.parametrize("spelling", ["{dir}//{name}", "{dir}/./{name}", "{dir}/sub/../{name}"])
def test_the_row_path_is_the_string_that_was_given(tmp_path: Path, spelling: str):
    # C37: a caller matching rows to its picks compares the strings.
    root = _library(tmp_path)
    _stored_docx(tmp_path, root, _pages(4))
    incoming = _incoming(tmp_path, _pages(4))
    (incoming.parent / "sub").mkdir()
    given = spelling.format(dir=incoming.parent, name=incoming.name)
    rows = classify_import(root, COURSE, [given], None)
    assert [(r["path"], r["name"], r["clash"]) for r in rows] == [(given, "notes.docx", True)]
