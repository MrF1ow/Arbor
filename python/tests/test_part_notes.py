import copy
import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

from arbor_worker.course_manifest import CourseManifest, DigestRecord
from arbor_worker.digest import DigestError
from arbor_worker.gitstate import commit_batch
from arbor_worker.hashing import hash_file
from arbor_worker.page_markers import PageRange, parse_page_markers
from arbor_worker.part_notes import (
    Part,
    PartError,
    StagedParts,
    build_digest,
    part_folder,
    read_parts,
    seed_blocks,
    seed_kind,
    validate_part,
)
from arbor_worker.provider.base import Model, ProviderRequest, ProviderResult
from arbor_worker.provider.errors import ProviderCancelled

DIGEST = "digests/lecture-1.md"


def _body(label: str = "x") -> str:
    return (
        f"# Lecture {label}\n"
        f"## Overview\nThe {label} overview is long enough to pass validation.\n"
        "## Key Concepts\n- a\n"
        "## Important Details\n- b\n"
        "## Questions to Review\n- c?\n"
    )


def _marked(start: int, end: int, label: str = "x") -> str:
    return f"<!-- arbor-pages:{start}-{end} -->\n{_body(label)}<!-- /arbor-pages:{start}-{end} -->\n"


class RecordingProvider:
    """Answers every call with one block over the window its prompt asks for."""

    name = "rec"

    def __init__(self, reply=None, error: Exception | None = None):
        self.calls: list[ProviderRequest] = []
        self.reply = reply
        self.error = error

    def is_available(self):
        return True

    def list_models(self):
        return [Model("m", "M")]

    def run(self, request: ProviderRequest) -> ProviderResult:
        self.calls.append(request)
        if self.error is not None:
            raise self.error
        if self.reply is not None:
            return ProviderResult(markdown=self.reply)
        import re

        start, end = re.search(r"<!-- arbor-pages:(\d+)-(\d+) -->", request.prompt).groups()
        return ProviderResult(markdown=_marked(int(start), int(end), "joined"))


def _lecture(course: Path, digest_file: str = DIGEST, *, spans=((1, 5),)) -> None:
    """A class folder with a lecture entry, a part file per span (in the given order) and the digest
    they were built into, whose hash is the entry's `digest_sha`."""
    manifest = CourseManifest.load(course)
    manifest.record(
        DigestRecord(
            source_path="src.pdf", source_hash="h", page_count=10, start_page=1, end_page=10,
            digest_file=digest_file, model_id="m", processing_path="pdf_images",
            generate_mode="single", chunk_count=None, digested_at="2026-12-09T00:00:00Z",
        )
    )
    stem = Path(digest_file).stem
    parts = []
    for start, end in spans:
        rel = f"digests/parts/{stem}/p{start}-{end}.md"
        (course / rel).parent.mkdir(parents=True, exist_ok=True)
        (course / rel).write_text(_marked(start, end, f"{start}-{end}"))
        parts.append({"start": start, "end": end, "file": rel, "kind": "chunk"})
    digest = course / digest_file
    digest.parent.mkdir(parents=True, exist_ok=True)
    digest.write_text(_marked(spans[0][0], spans[-1][1], "old digest"))
    manifest.set_lecture(digest_file, {"digest_sha": hash_file(digest), "parts": parts})
    manifest.save()


def _digest_sha(course: Path) -> str:
    """Hash of the lecture's digest file (written first when there is none), for `commit`."""
    path = course / DIGEST
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_marked(1, 99, "digest"))
    return hash_file(path)


# --- read_parts -------------------------------------------------------------------------


def test_read_parts_returns_parts_in_page_order_with_markdown(tmp_path: Path):
    _lecture(tmp_path, spans=((6, 10), (1, 5)))  # listed out of order on purpose
    parts = read_parts(tmp_path, DIGEST)
    assert [(p.start, p.end) for p in parts] == [(1, 5), (6, 10)]
    assert parts[0] == Part(
        start=1, end=5, file="digests/parts/lecture-1/p1-5.md", kind="chunk",
        markdown=_marked(1, 5, "1-5"),
    )


def test_read_parts_trusts_the_manifest_not_the_folder(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    stray = tmp_path / "digests/parts/lecture-1/p6-10.md"  # a crash left it unlisted
    stray.write_text(_marked(6, 10))
    assert [(p.start, p.end) for p in read_parts(tmp_path, DIGEST)] == [(1, 5)]


def test_read_parts_of_a_lecture_without_an_entry_is_empty(tmp_path: Path):
    assert read_parts(tmp_path, DIGEST) == []


@pytest.mark.parametrize(
    "key", ["../evil.md", "digests/../evil.md", "digests/sub/x.md", "digests/x.txt", "x.md", ""]
)
def test_a_digest_key_outside_the_digest_pattern_never_builds_a_path(tmp_path: Path, key: str):
    with pytest.raises(PartError):
        read_parts(tmp_path, key)
    with pytest.raises(PartError):
        StagedParts(tmp_path, key, CourseManifest.load(tmp_path))


# --- the staged write / commit protocol ---------------------------------------------------


def test_a_part_is_swapped_in_only_on_commit(tmp_path: Path):
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "digest", _marked(1, 5))

    folder = tmp_path / "digests/parts/lecture-1"
    assert not (folder / "p1-5.md").exists()
    assert (folder / "p1-5.md.tmp").is_file()
    assert read_parts(tmp_path, DIGEST) == []

    changed = staged.commit(manifest, _digest_sha(tmp_path))

    assert (folder / "p1-5.md").read_text() == _marked(1, 5)
    assert not (folder / "p1-5.md.tmp").exists()
    assert changed == ["digests/parts/lecture-1/p1-5.md"]
    assert manifest.get_lecture(DIGEST) == {
        "digest_sha": hash_file(tmp_path / DIGEST),
        "parts": [
            {"start": 1, "end": 5, "file": "digests/parts/lecture-1/p1-5.md", "kind": "digest"}
        ],
    }


def test_a_cancel_before_the_swap_leaves_only_temp_files_and_the_next_run_removes_them(
    tmp_path: Path,
):
    _lecture(tmp_path, spans=((1, 5),))
    folder = tmp_path / "digests/parts/lecture-1"
    before = json.loads((tmp_path / "arbor-course.json").read_text())

    cancelled = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    cancelled.write_part(6, 10, "chunk", _marked(6, 10))  # never committed
    assert sorted(p.name for p in folder.iterdir()) == ["p1-5.md", "p6-10.md.tmp"]
    assert json.loads((tmp_path / "arbor-course.json").read_text()) == before

    StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))  # the next run on this lecture
    assert sorted(p.name for p in folder.iterdir()) == ["p1-5.md"]


def test_discard_removes_the_temp_files(tmp_path: Path):
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.write_part(1, 5, "digest", _marked(1, 5))
    staged.discard()
    assert list((tmp_path / "digests/parts/lecture-1").glob("*")) == []


def test_a_crash_between_the_swap_and_the_manifest_save_leaves_files_the_next_run_overwrites(
    tmp_path: Path,
):
    _lecture(tmp_path, spans=((1, 5),))
    crashed_manifest = CourseManifest.load(tmp_path)
    first = StagedParts(tmp_path, DIGEST, crashed_manifest)
    first.write_part(6, 10, "chunk", _marked(6, 10, "crashed"))
    first.commit(crashed_manifest, _digest_sha(tmp_path))  # ...and the manifest is never saved

    assert (tmp_path / "digests/parts/lecture-1/p6-10.md").is_file()
    assert [(p.start, p.end) for p in read_parts(tmp_path, DIGEST)] == [(1, 5)]

    manifest = CourseManifest.load(tmp_path)
    second = StagedParts(tmp_path, DIGEST, manifest)
    second.write_part(6, 10, "chunk", _marked(6, 10, "retry"))
    second.commit(manifest, _digest_sha(tmp_path))
    manifest.save()

    parts = read_parts(tmp_path, DIGEST)
    assert [(p.start, p.end) for p in parts] == [(1, 5), (6, 10)]
    assert "retry" in parts[1].markdown and "crashed" not in parts[1].markdown


def test_staged_parts_show_the_pending_view_in_page_order(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.write_part(11, 12, "digest", _marked(11, 12))
    staged.write_part(6, 10, "chunk", _marked(6, 10))
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5), (6, 10), (11, 12)]


def test_rewriting_a_part_in_place_replaces_its_note_and_kind(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "digest", _marked(1, 5, "patched"))
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()

    (part,) = read_parts(tmp_path, DIGEST)
    assert part.kind == "digest" and "patched" in part.markdown


def test_a_part_overlapping_another_range_is_refused(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError, match="overlap"):
        staged.write_part(4, 8, "chunk", _marked(4, 8))


def test_write_part_refuses_a_note_whose_markers_miss_the_range(tmp_path: Path):
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError):
        staged.write_part(1, 5, "chunk", _marked(1, 4))
    assert list((tmp_path / "digests/parts/lecture-1").glob("*")) == []


def test_write_part_refuses_an_unknown_kind(tmp_path: Path):
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError, match="kind"):
        staged.write_part(1, 5, "summary", _marked(1, 5))


def test_drop_parts_removes_parts_inside_the_ranges_on_commit_and_reports_them(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10), (11, 15)))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.drop_parts([PageRange(6, 15)])

    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5)]
    assert (tmp_path / "digests/parts/lecture-1/p6-10.md").is_file()  # still there until commit

    changed = staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()
    staged.finish()

    assert sorted(changed) == [
        "digests/parts/lecture-1/p11-15.md",
        "digests/parts/lecture-1/p6-10.md",
    ]
    assert not (tmp_path / "digests/parts/lecture-1/p6-10.md").exists()
    assert not (tmp_path / "digests/parts/lecture-1/p11-15.md").exists()
    assert [p["start"] for p in manifest.get_lecture(DIGEST)["parts"]] == [1]


def test_drop_parts_leaves_a_part_the_range_only_cuts_through(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.drop_parts([PageRange(8, 12)])
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5), (6, 10)]


def test_dropping_every_part_drops_the_lecture_entry_and_the_folder(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.drop_parts([PageRange(1, 5)])
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()
    staged.finish()

    assert manifest.get_lecture(DIGEST) is None
    assert not (tmp_path / "digests/parts/lecture-1").exists()


def test_a_drop_then_a_write_of_the_same_range_is_one_changed_path(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.drop_parts([PageRange(1, 5)])
    staged.write_part(1, 5, "digest", _marked(1, 5, "again"))
    changed = staged.commit(manifest, _digest_sha(tmp_path))

    assert changed == ["digests/parts/lecture-1/p1-5.md"]
    assert "again" in (tmp_path / changed[0]).read_text()



# --- the manifest is saved before anything is deleted (P3 QA F16) -----------------------------


def _drop_whole_part_and_write_a_shorter_one(course: Path):
    """The lecture's one part 1-10 is replaced by a shorter 1-5 part."""
    _lecture(course, spans=((1, 10),))
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)
    staged.drop_parts([PageRange(1, 10)])
    staged.write_part(1, 5, "chunk", _marked(1, 5, "shorter"))
    return staged, manifest


def test_commit_does_not_delete_a_dropped_part_file_before_the_manifest_is_saved(tmp_path: Path):
    staged, manifest = _drop_whole_part_and_write_a_shorter_one(tmp_path)
    changed = staged.commit(manifest, _digest_sha(tmp_path))

    assert (tmp_path / "digests/parts/lecture-1/p1-10.md").is_file()  # still listed on disk
    assert sorted(changed) == [
        "digests/parts/lecture-1/p1-10.md",
        "digests/parts/lecture-1/p1-5.md",
    ]


def test_a_crash_after_commit_before_the_manifest_save_leaves_the_lecture_openable(tmp_path: Path):
    staged, manifest = _drop_whole_part_and_write_a_shorter_one(tmp_path)
    staged.commit(manifest, _digest_sha(tmp_path))  # the process dies here: no manifest.save(), no finish()

    assert [(p.start, p.end) for p in read_parts(tmp_path, DIGEST)] == [(1, 10)]
    reopened = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    assert [(p.start, p.end) for p in reopened.parts()] == [(1, 10)]


def test_a_crash_after_the_manifest_save_before_finish_leaves_the_lecture_openable(tmp_path: Path):
    staged, manifest = _drop_whole_part_and_write_a_shorter_one(tmp_path)
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()  # the process dies here: the dropped file is still on disk

    assert (tmp_path / "digests/parts/lecture-1/p1-10.md").is_file()
    assert [(p.start, p.end) for p in read_parts(tmp_path, DIGEST)] == [(1, 5)]
    reopened = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    assert [(p.start, p.end) for p in reopened.parts()] == [(1, 5)]


def test_finish_deletes_the_dropped_part_files_after_the_manifest_is_saved(tmp_path: Path):
    staged, manifest = _drop_whole_part_and_write_a_shorter_one(tmp_path)
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()
    staged.finish()

    folder = tmp_path / "digests/parts/lecture-1"
    assert sorted(p.name for p in folder.iterdir()) == ["p1-5.md"]
    staged.finish()  # a second call is harmless


def test_finish_removes_the_folder_when_the_lecture_has_no_parts_left(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.drop_parts([PageRange(1, 5)])
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()
    assert (tmp_path / "digests/parts/lecture-1").is_dir()
    staged.finish()
    assert not (tmp_path / "digests/parts/lecture-1").exists()


def test_a_listed_part_file_that_is_missing_makes_the_lecture_stale_and_it_reseeds(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    _digest_file(tmp_path, _marked(1, 10, "kept digest"))
    _stamp(tmp_path)
    (tmp_path / "digests/parts/lecture-1/p6-10.md").unlink()  # a half-finished sync or delete

    assert read_parts(tmp_path, DIGEST) == []  # stale: no usable parts, not an error
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    assert staged.parts() == []
    seeded = staged.seed_from_digest()
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()
    staged.finish()

    assert seeded is not None and (seeded.start, seeded.end, seeded.kind) == (1, 10, "digest")
    (part,) = read_parts(tmp_path, DIGEST)
    assert "kept digest" in part.markdown
    assert sorted(p.name for p in (tmp_path / "digests/parts/lecture-1").iterdir()) == ["p1-10.md"]
    provider = RecordingProvider()
    assert _build([part], provider) == part.markdown and provider.calls == []


# --- a part path is only ever built by Arbor, never taken from the manifest (P3 QA F17) -------


def test_a_part_file_that_is_not_text_makes_the_lecture_stale(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    (tmp_path / "digests/parts/lecture-1/p1-5.md").write_bytes(b"\xff\xfe\x00broken")
    assert read_parts(tmp_path, DIGEST) == []


def test_a_manifest_file_path_that_leaves_the_class_folder_is_never_read_or_deleted(tmp_path: Path):
    course = tmp_path / "class"
    course.mkdir()
    victim = tmp_path / "victim.txt"
    victim.write_text(_marked(1, 5, "victim"))
    _lecture(course, spans=((1, 5),))
    manifest = CourseManifest.load(course)
    entry = manifest.get_lecture(DIGEST)
    entry["parts"][0]["file"] = "../victim.txt"  # a synced manifest from another machine
    manifest.set_lecture(DIGEST, entry)
    manifest.save()

    assert read_parts(course, DIGEST) == []  # stale, and the victim was not read

    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "replacement"))
    changed = staged.commit(manifest, _digest_sha(course))
    manifest.save()
    staged.finish()

    assert victim.read_text() == _marked(1, 5, "victim")
    assert changed == ["digests/parts/lecture-1/p1-5.md"]
    (part,) = read_parts(course, DIGEST)
    assert "replacement" in part.markdown


@pytest.mark.parametrize(
    "field, value",
    [
        ("file", "../victim.txt"),
        ("file", "/etc/hostname"),
        ("file", "digests/parts/other/p1-5.md"),  # another lecture's folder
        ("file", "digests/parts/lecture-1/p2-5.md"),  # not the file its own range names
        ("kind", "summary"),
        ("kind", None),
        ("start", 0),
        ("start", 9),  # end before start
        ("start", "one"),
        ("end", None),
    ],
)
def test_an_unsound_manifest_entry_makes_the_lecture_stale_and_nothing_outside_is_touched(
    tmp_path: Path, field: str, value
):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    manifest = CourseManifest.load(tmp_path)
    entry = manifest.get_lecture(DIGEST)
    entry["parts"][0][field] = value
    manifest.set_lecture(DIGEST, entry)
    manifest.save()

    assert read_parts(tmp_path, DIGEST) == []
    assert StagedParts(tmp_path, DIGEST, manifest).parts() == []


def test_a_manifest_entry_with_a_missing_key_or_no_part_list_is_stale_not_an_error(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    entry = manifest.get_lecture(DIGEST)
    del entry["parts"][0]["kind"]
    manifest.set_lecture(DIGEST, entry)
    manifest.save()
    assert read_parts(tmp_path, DIGEST) == []

    manifest.set_lecture(DIGEST, {"digest_sha": "x", "parts": "nope"})
    manifest.save()
    assert read_parts(tmp_path, DIGEST) == []


# --- seed_from_digest -----------------------------------------------------------------------


def _digest_file(course: Path, markdown: str) -> None:
    path = course / DIGEST
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(markdown)


def _stamp(course: Path) -> str:
    """Record the digest file's hash as the lecture's `digest_sha`, as Arbor's writers do."""
    manifest = CourseManifest.load(course)
    entry = manifest.get_lecture(DIGEST)
    entry["digest_sha"] = hash_file(course / DIGEST)
    manifest.set_lecture(DIGEST, entry)
    manifest.save()
    return entry["digest_sha"]


def _record_only(course: Path, *, start=1, end=10) -> None:
    manifest = CourseManifest.load(course)
    manifest.record(
        DigestRecord(
            source_path="src.pdf", source_hash="h", page_count=end, start_page=start,
            end_page=end, digest_file=DIGEST, model_id="m", processing_path="pdf_images",
            generate_mode="single", chunk_count=None, digested_at="2026-12-09T00:00:00Z",
        )
    )
    manifest.save()


def test_seed_from_digest_stores_the_digest_as_its_first_digest_part(tmp_path: Path):
    _record_only(tmp_path)
    _digest_file(tmp_path, _marked(1, 10, "old"))
    manifest = CourseManifest.load(tmp_path)

    staged = StagedParts(tmp_path, DIGEST, manifest)
    seeded = staged.seed_from_digest()
    changed = staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()

    assert seeded is not None and (seeded.start, seeded.end, seeded.kind) == (1, 10, "digest")
    assert changed == ["digests/parts/lecture-1/p1-10.md"]
    (part,) = read_parts(tmp_path, DIGEST)
    assert part.kind == "digest" and part.markdown == _marked(1, 10, "old")
    assert manifest.get_lecture(DIGEST)["digest_sha"] == hash_file(tmp_path / DIGEST)


def test_seed_from_digest_takes_the_range_from_the_digest_markers(tmp_path: Path):
    _record_only(tmp_path, start=1, end=40)  # the records say more than the digest holds
    _digest_file(tmp_path, _marked(3, 8))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    seeded = staged.seed_from_digest()
    assert (seeded.start, seeded.end) == (3, 8)


def test_seed_from_digest_wraps_a_digest_with_no_markers_in_its_recorded_range(tmp_path: Path):
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, _body("legacy"))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    seeded = staged.seed_from_digest()
    assert (seeded.start, seeded.end) == (1, 10)
    validate_part(seeded.markdown, 1, 10)
    assert "Lecture legacy" in seeded.markdown


def test_seed_from_digest_refuses_a_digest_with_no_markers_and_no_record(tmp_path: Path):
    _digest_file(tmp_path, _body("legacy"))
    with pytest.raises(PartError):
        StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path)).seed_from_digest()


def test_seed_from_digest_wraps_a_digest_with_no_markers_over_records_that_touch(tmp_path: Path):
    _record_only(tmp_path, start=1, end=5)
    _record_only(tmp_path, start=6, end=10)
    _digest_file(tmp_path, _body("legacy"))

    seeded = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path)).seed_from_digest()

    assert (seeded.start, seeded.end) == (1, 10)


def test_seed_from_digest_refuses_a_digest_with_no_markers_whose_records_leave_a_gap(tmp_path: Path):
    # One part over 1-10 would claim pages 4-7, which nobody digested (RFC D11, C100).
    _record_only(tmp_path, start=1, end=3)
    _record_only(tmp_path, start=8, end=10)
    _digest_file(tmp_path, _body("legacy"))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))

    with pytest.raises(PartError, match="4-7"):
        staged.seed_from_digest()

    assert staged.parts() == []


@pytest.mark.parametrize("text", ["", "# My notes\nshort\n"], ids=["empty", "short"])
def test_seed_from_digest_refuses_a_digest_with_no_markers_too_short_for_a_part(
    tmp_path: Path, text: str
):
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, text)
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))

    with pytest.raises(PartError, match="1-10"):
        staged.seed_from_digest()

    assert staged.parts() == []


def test_seed_from_digest_does_nothing_when_the_lecture_already_has_parts(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    _digest_file(tmp_path, _marked(1, 5, "other"))
    _stamp(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    assert staged.seed_from_digest() is None
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5)]


def test_seed_from_digest_with_reseed_throws_the_old_parts_away(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    _digest_file(tmp_path, _marked(1, 10, "edited by hand"))
    _stamp(tmp_path)
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.seed_from_digest(reseed=True)
    changed = staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()

    assert sorted(changed) == [
        "digests/parts/lecture-1/p1-10.md",
        "digests/parts/lecture-1/p1-5.md",
        "digests/parts/lecture-1/p6-10.md",
    ]
    (part,) = read_parts(tmp_path, DIGEST)
    assert (part.start, part.end, part.kind) == (1, 10, "digest")


def test_seed_from_digest_without_a_digest_file_is_a_part_error(tmp_path: Path):
    with pytest.raises(PartError, match="digest"):
        StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path)).seed_from_digest()



# --- a seeded digest is always one block that builds (P3 QA F18) ------------------------------


def _seed_and_build(course: Path):
    """Seed the digest on disk, then build from the seeded parts: (parts, markdown, spans, calls)."""
    staged = StagedParts(course, DIGEST, CourseManifest.load(course))
    staged.seed_from_digest()
    provider = RecordingProvider()
    markdown = _build(staged.parts(), provider)
    spans = parse_page_markers(markdown)
    assert spans.status == "ok"
    return staged.parts(), markdown, spans.spans, provider.calls


def test_seeding_a_digest_of_two_touching_blocks_seeds_one_digest_part_per_block(tmp_path: Path):
    _record_only(tmp_path, start=1, end=20)
    _digest_file(tmp_path, _marked(1, 10, "alpha") + _marked(11, 20, "beta"))

    parts, markdown, spans, calls = _seed_and_build(tmp_path)

    assert [(p.start, p.end, p.kind) for p in parts] == [(1, 10, "digest"), (11, 20, "digest")]
    assert [p.markdown for p in parts] == [_marked(1, 10, "alpha"), _marked(11, 20, "beta")]
    assert all(p.markdown.count("# Lecture") == 1 for p in parts)  # one title per part, not two
    assert len(calls) == 1  # several digest parts are joined by the one synthesis call (D13)
    assert [s.page_range for s in spans] == [PageRange(1, 20)]


def test_a_part_seeded_from_one_block_of_a_legacy_digest_can_be_dropped_alone(tmp_path: Path):
    _record_only(tmp_path, start=1, end=20)
    _digest_file(tmp_path, _marked(1, 10, "alpha") + _marked(11, 20, "beta"))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.seed_from_digest()

    staged.drop_parts([PageRange(1, 10)])  # a patch of the first block's pages

    assert [(p.start, p.end) for p in staged.parts()] == [(11, 20)]  # the second block is untouched


def test_the_parts_seeded_from_a_legacy_digest_are_stored_listed_and_read_back(tmp_path: Path):
    _record_only(tmp_path, start=1, end=20)
    _digest_file(tmp_path, _marked(1, 10, "alpha") + _marked(11, 20, "beta"))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.seed_from_digest()
    changed = staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()

    assert changed == ["digests/parts/lecture-1/p1-10.md", "digests/parts/lecture-1/p11-20.md"]
    assert [(p.start, p.end, p.kind) for p in read_parts(tmp_path, DIGEST)] == [
        (1, 10, "digest"), (11, 20, "digest"),
    ]


def test_seeding_a_digest_with_a_gap_between_its_blocks_seeds_one_part_per_block(tmp_path: Path):
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, _marked(1, 4, "alpha") + _marked(7, 10, "beta"))

    parts, markdown, spans, calls = _seed_and_build(tmp_path)

    assert [(p.start, p.end, p.kind) for p in parts] == [(1, 4, "digest"), (7, 10, "digest")]
    assert len(calls) == 1
    assert [s.page_range for s in spans] == [PageRange(1, 10)]
    assert markdown.count("arbor-pages") == 2  # one open marker, one close marker


def test_seeding_gapped_blocks_needs_no_manifest_record(tmp_path: Path):
    _digest_file(tmp_path, _marked(1, 4, "alpha") + _marked(7, 10, "beta"))  # no record at all
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.seed_from_digest()
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 4), (7, 10)]


def test_seeding_a_digest_with_an_unclosed_marker_gives_one_block_that_builds(tmp_path: Path):
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, "<!-- arbor-pages:1-10 -->\n" + _body("broken"))

    (seeded,), markdown, spans, calls = _seed_and_build(tmp_path)

    assert (seeded.start, seeded.end, seeded.kind) == (1, 10, "digest")
    assert calls == []  # one digest part: no synthesis call
    assert [s.page_range for s in spans] == [PageRange(1, 10)]
    assert "broken" in markdown


def test_seeding_a_digest_whose_blocks_overlap_wraps_it_as_one_block_over_its_range(tmp_path: Path):
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, _marked(1, 6, "alpha") + _marked(5, 10, "beta"))

    (seeded,), markdown, spans, calls = _seed_and_build(tmp_path)

    assert (seeded.start, seeded.end, seeded.kind) == (1, 10, "digest")
    assert calls == []
    assert [s.page_range for s in spans] == [PageRange(1, 10)]
    assert "alpha" in markdown and "beta" in markdown


def test_seeding_a_digest_that_is_already_one_block_for_its_range_stores_it_unchanged(
    tmp_path: Path,
):
    _record_only(tmp_path, start=1, end=10)
    original = "<!-- note above the block -->\n" + _marked(1, 10, "tidy")
    _digest_file(tmp_path, original)

    (seeded,), markdown, _, calls = _seed_and_build(tmp_path)

    assert seeded.markdown == original and markdown == original
    assert calls == []


# --- validate_part ----------------------------------------------------------------------------


def test_validate_part_accepts_markers_that_cover_exactly_the_range():
    validate_part(_marked(3, 3), 3, 3)
    validate_part(_marked(4, 9), 4, 9)


def test_validate_part_accepts_adjacent_blocks_that_together_cover_the_range():
    two = _marked(1, 5) + _marked(6, 10)
    validate_part(two, 1, 10)


def test_a_digest_part_must_be_exactly_one_block():
    validate_part(_marked(1, 10), 1, 10, "digest")
    with pytest.raises(PartError, match="one block"):
        validate_part(_marked(1, 5) + _marked(6, 10), 1, 10, "digest")


def test_write_part_refuses_a_multi_block_digest_part(tmp_path: Path):
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError, match="one block"):
        staged.write_part(1, 10, "digest", _marked(1, 5) + _marked(6, 10))
    assert list((tmp_path / "digests/parts/lecture-1").glob("*")) == []


@pytest.mark.parametrize(
    "markdown, start, end",
    [
        (_body(), 1, 5),  # no markers at all
        (_marked(1, 4), 1, 5),  # too short
        (_marked(1, 6), 1, 5),  # too long
        (_marked(2, 5), 1, 5),  # starts late
        (_marked(1, 5) + _marked(7, 10), 1, 10),  # a gap
        ("<!-- arbor-pages:1-5 -->\n" + _body(), 1, 5),  # unclosed
        ("<!-- arbor-pages:1-5 -->\n   \n<!-- /arbor-pages:1-5 -->\n", 1, 5),  # nothing inside
    ],
)
def test_validate_part_rejects_markers_that_do_not_cover_exactly_the_range(
    markdown: str, start: int, end: int
):
    with pytest.raises(DigestError):
        validate_part(markdown, start, end)


# --- build_digest ---------------------------------------------------------------------------


def _part(start: int, end: int, kind: str, label: str = "x") -> Part:
    return Part(
        start=start, end=end, file=f"digests/parts/lecture-1/p{start}-{end}.md", kind=kind,
        markdown=_marked(start, end, label),
    )


def _build(parts, provider, cancel_check=None) -> str:
    return build_digest(
        parts, provider=provider, model_id="m", source_name="src.pdf", cwd=Path("."),
        cancel_check=cancel_check,
    )


def test_a_lecture_whose_only_part_is_a_digest_builds_with_no_provider_call():
    provider = RecordingProvider()
    part = _part(1, 10, "digest")
    assert _build([part], provider) == part.markdown
    assert provider.calls == []


def test_a_lone_chunk_part_is_still_synthesised():
    provider = RecordingProvider()
    out = _build([_part(1, 4, "chunk")], provider)
    assert len(provider.calls) == 1
    assert "arbor-pages:1-4" in out


def test_several_parts_build_with_one_synthesis_call_over_all_in_page_order():
    provider = RecordingProvider()
    parts = [_part(11, 12, "digest", "third"), _part(1, 5, "digest", "first"), _part(6, 10, "chunk", "second")]
    out = _build(parts, provider)

    assert len(provider.calls) == 1
    prompt = provider.calls[0].prompt
    assert prompt.index("first") < prompt.index("second") < prompt.index("third")
    assert prompt.count("-----BEGIN PART") == 3
    assert "Combine the part notes below into ONE coherent digest" in prompt
    assert "<!-- arbor-pages:1-12 -->" in prompt  # the whole lecture, first page to last
    assert provider.calls[0].image_paths == []
    assert "arbor-pages:1-12" in out


def test_a_digest_part_beside_another_part_is_synthesised_not_returned():
    provider = RecordingProvider()
    _build([_part(1, 5, "digest"), _part(6, 10, "digest")], provider)
    assert len(provider.calls) == 1


def test_the_build_passes_the_cancel_check_to_the_provider():
    provider = RecordingProvider()

    def flag():
        return False

    _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider, cancel_check=flag)
    assert provider.calls[0].cancel_check is flag


def test_a_synthesis_block_that_is_not_first_to_last_page_is_rejected():
    provider = RecordingProvider(reply=_marked(1, 8))
    with pytest.raises(DigestError, match="1-10"):
        _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider)


def test_a_synthesis_with_no_markers_is_rejected():
    provider = RecordingProvider(reply=_body("joined"))
    with pytest.raises(DigestError):
        _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider)


def test_a_synthesis_reply_with_leading_prose_is_cleaned_before_the_check():
    provider = RecordingProvider(reply="Here are your notes:\n\n" + _marked(1, 10, "joined"))
    out = _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider)
    assert out.startswith("<!-- arbor-pages:1-10 -->")


def test_a_cancelled_synthesis_propagates_unwrapped():
    provider = RecordingProvider(error=ProviderCancelled())
    with pytest.raises(ProviderCancelled):
        _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider)


def test_building_from_no_parts_is_an_error():
    with pytest.raises(PartError):
        _build([], RecordingProvider())


# --- every crash point leaves the whole old lecture or the whole new one (P3 QA2 F25) ---------


def _old_lecture_with_a_digest(course: Path) -> None:
    """Parts 1-5 and 6-10, and the digest they were built into, whose hash is the entry's sha."""
    _lecture(course, spans=((1, 5), (6, 10)))


def _rebuild(course: Path, dies_after: str) -> None:
    """A P4-shaped job: cut pages 6-10, patch part 1-5 in place, write the digest, commit, save, finish.

    `dies_after` names the step after which the process dies (nothing later runs).
    """
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)
    staged.drop_parts([PageRange(6, 10)])
    staged.write_part(1, 5, "chunk", _marked(1, 5, "new part"))
    if dies_after == "staging":
        return
    _digest_file(course, _marked(1, 5, "new digest"))
    if dies_after == "digest":
        return
    staged.commit(manifest, hash_file(course / DIGEST))
    if dies_after == "commit":
        return
    manifest.save()
    if dies_after == "save":
        return
    staged.finish()


def _next_run(course: Path) -> tuple[list[tuple[int, int, str]], str]:
    """What a new run opens: the lecture's parts (seeded from the digest when stale), and its digest."""
    staged = StagedParts(course, DIGEST, CourseManifest.load(course))
    if not staged.parts():
        staged.seed_from_digest()
    parts = [(p.start, p.end, p.markdown) for p in staged.parts()]
    return parts, (course / DIGEST).read_text()


def test_a_crash_before_the_digest_is_written_leaves_the_whole_old_lecture(tmp_path: Path):
    _old_lecture_with_a_digest(tmp_path)
    _rebuild(tmp_path, "staging")

    parts, digest = _next_run(tmp_path)
    assert [(s, e) for s, e, _ in parts] == [(1, 5), (6, 10)]
    assert all("new" not in text for _, _, text in parts) and "old digest" in digest


@pytest.mark.parametrize("dies_after", ["digest", "commit"])
def test_a_crash_after_the_digest_is_written_before_the_manifest_is_saved_reseeds_from_the_new_digest(
    tmp_path: Path, dies_after: str
):
    _old_lecture_with_a_digest(tmp_path)
    _rebuild(tmp_path, dies_after)
    if dies_after == "commit":  # the rewritten part 1-5 is already swapped in over the listed file
        assert "new part" in (tmp_path / "digests/parts/lecture-1/p1-5.md").read_text()

    assert read_parts(tmp_path, DIGEST) == []  # never old 6-10 beside a patched 1-5
    parts, digest = _next_run(tmp_path)
    assert parts == [(1, 5, _marked(1, 5, "new digest"))] and "new digest" in digest

    manifest = CourseManifest.load(tmp_path)  # and that next run finishes the job
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.seed_from_digest()
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()
    staged.finish()
    (part,) = read_parts(tmp_path, DIGEST)
    assert (part.start, part.end, part.kind, part.markdown) == (1, 5, "digest", _marked(1, 5, "new digest"))
    assert sorted(f.name for f in (tmp_path / "digests/parts/lecture-1").iterdir()) == ["p1-5.md"]


@pytest.mark.parametrize("dies_after", ["save", "finish"])
def test_a_crash_after_the_manifest_save_leaves_the_whole_new_lecture(tmp_path: Path, dies_after: str):
    _old_lecture_with_a_digest(tmp_path)
    _rebuild(tmp_path, dies_after)

    parts, digest = _next_run(tmp_path)
    assert parts == [(1, 5, _marked(1, 5, "new part"))] and "new digest" in digest


def test_parts_built_into_a_digest_that_has_since_changed_are_stale_and_seed_again(tmp_path: Path):
    _old_lecture_with_a_digest(tmp_path)
    assert len(read_parts(tmp_path, DIGEST)) == 2

    _digest_file(tmp_path, _marked(1, 10, "edited by hand"))  # an older app, or an edit (Q52)

    assert read_parts(tmp_path, DIGEST) == []
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    seeded = staged.seed_from_digest()  # no reseed flag needed: the entry is already stale
    changed = staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()
    staged.finish()

    assert seeded is not None and (seeded.start, seeded.end, seeded.kind) == (1, 10, "digest")
    assert "edited by hand" in seeded.markdown
    assert sorted(changed) == [
        "digests/parts/lecture-1/p1-10.md",
        "digests/parts/lecture-1/p1-5.md",
        "digests/parts/lecture-1/p6-10.md",
    ]
    assert sorted(f.name for f in (tmp_path / "digests/parts/lecture-1").iterdir()) == ["p1-10.md"]


def test_commit_refuses_a_digest_sha_that_is_not_the_digest_files_hash(tmp_path: Path):
    _old_lecture_with_a_digest(tmp_path)
    before = CourseManifest.load(tmp_path).get_lecture(DIGEST)
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "new part"))

    with pytest.raises(PartError, match="digest"):  # the digest must be written first
        staged.commit(manifest, "hash-of-a-digest-not-written-yet")

    assert manifest.get_lecture(DIGEST) == before
    assert "new part" not in (tmp_path / "digests/parts/lecture-1/p1-5.md").read_text()


def test_commit_refuses_to_store_parts_before_their_digest_is_written(tmp_path: Path):
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5))

    with pytest.raises(PartError, match="digest"):
        staged.commit(manifest, "hash-of-a-digest-not-written-yet")

    assert manifest.get_lecture(DIGEST) is None
    assert not (tmp_path / "digests/parts/lecture-1/p1-5.md").exists()


# --- a part folder that is a symlink is never read, deleted or written through (P3 QA2 F24) ----


def _linked(tmp_path: Path, what: str) -> tuple[Path, Path]:
    """A class folder whose `what` (the lecture's part folder, or `digests/parts`) is a symlink to a
    folder outside it that holds the lecture's real parts and a user's temp file. Returns
    (class folder, the outside folder that holds the part files)."""
    course = tmp_path / "class"
    course.mkdir()
    _lecture(course, spans=((1, 5),))
    outside = tmp_path / "outside"
    link = course / ("digests/parts/lecture-1" if what == "folder" else "digests/parts")
    shutil.move(str(link), str(outside))
    link.symlink_to(outside)
    folder = outside if what == "folder" else outside / "lecture-1"
    (folder / "keep.md.tmp").write_text("a user's file")
    return course, folder


def _listing(folder: Path) -> dict[str, str]:
    return {f.name: f.read_text() for f in sorted(folder.iterdir())}


@pytest.mark.parametrize("what", ["folder", "parts-root"])
def test_a_symlinked_part_folder_is_never_read_deleted_or_written_through(tmp_path: Path, what: str):
    course, outside = _linked(tmp_path, what)
    before = _listing(outside)

    assert read_parts(course, DIGEST) == []  # stale: nothing was read through the link
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)  # and the user's temp file was not removed
    assert staged.parts() == []
    with pytest.raises(PartError, match="symlink"):
        staged.write_part(6, 10, "chunk", _marked(6, 10))
    _digest_file(course, _marked(1, 10, "digest"))
    with pytest.raises(PartError, match="symlink"):
        staged.seed_from_digest()

    staged.commit(manifest, hash_file(course / DIGEST))  # nothing staged, nothing listed
    manifest.save()
    staged.finish()
    staged.discard()
    assert _listing(outside) == before


def test_a_part_file_that_is_a_symlink_is_not_read_and_its_target_is_left_alone(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    target = tmp_path / "elsewhere.md"
    target.write_text(_marked(1, 5, "elsewhere"))
    part = tmp_path / "digests/parts/lecture-1/p1-5.md"
    part.unlink()
    part.symlink_to(target)

    assert read_parts(tmp_path, DIGEST) == []

    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "replacement"))
    staged.commit(manifest, _digest_sha(tmp_path))
    manifest.save()

    assert target.read_text() == _marked(1, 5, "elsewhere")
    assert not part.is_symlink() and "replacement" in part.read_text()


# --- an unreadable part is an error, not a stale entry (P3 QA2 F26) ---------------------------


def test_an_unreadable_part_raises_and_no_readable_sibling_is_deleted(tmp_path: Path, monkeypatch):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    folder = tmp_path / "digests/parts/lecture-1"
    real_read_text = Path.read_text

    def read_text(self, *args, **kwargs):
        if self.name == "p6-10.md":
            raise PermissionError(13, "Permission denied")
        return real_read_text(self, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", read_text)

    with pytest.raises(PartError, match="p6-10"):
        read_parts(tmp_path, DIGEST)
    with pytest.raises(PartError, match="p6-10"):
        StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    assert sorted(f.name for f in folder.iterdir()) == ["p1-5.md", "p6-10.md"]


# --- a malformed synced record is a PartError (P3 QA2 F27) ------------------------------------

_GONE = object()


@pytest.mark.parametrize(
    "field, value",
    [
        ("start_page", _GONE),
        ("start_page", None),
        ("start_page", "first"),
        ("start_page", 0),
        ("end_page", _GONE),
        ("end_page", None),
    ],
)
def test_a_malformed_manifest_record_is_a_part_error_when_seeding_a_digest_with_no_markers(
    tmp_path: Path, field: str, value
):
    _record_only(tmp_path)
    manifest = CourseManifest.load(tmp_path)
    if value is _GONE:
        del manifest.data["records"][0][field]
    else:
        manifest.data["records"][0][field] = value
    manifest.save()
    _digest_file(tmp_path, _body("legacy"))

    with pytest.raises(PartError, match="record"):
        StagedParts(tmp_path, DIGEST, manifest).seed_from_digest()


# --- a commit that fails part way can be retried (P3 QA2 F28) ---------------------------------


def test_a_commit_that_fails_part_way_can_be_called_again(tmp_path: Path, monkeypatch):
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5))
    staged.write_part(6, 10, "chunk", _marked(6, 10))
    staged.write_part(11, 15, "chunk", _marked(11, 15))
    folder = tmp_path / "digests/parts/lecture-1"

    real_replace = os.replace
    calls = {"n": 0}

    def flaky(src, dst):
        calls["n"] += 1
        if calls["n"] == 2:
            raise OSError(5, "Input/output error")
        return real_replace(src, dst)

    monkeypatch.setattr("arbor_worker.part_notes.os.replace", flaky)
    with pytest.raises(PartError, match="Could not store"):
        staged.commit(manifest, _digest_sha(tmp_path))
    assert manifest.get_lecture(DIGEST) is None  # the entry is only set once every file is in

    changed = staged.commit(manifest, _digest_sha(tmp_path))  # the retry swaps in only what is left

    assert sorted(changed) == [  # all three, the one swapped before the failure included
        "digests/parts/lecture-1/p1-5.md",
        "digests/parts/lecture-1/p11-15.md",
        "digests/parts/lecture-1/p6-10.md",
    ]
    assert sorted(f.name for f in folder.iterdir()) == ["p1-5.md", "p11-15.md", "p6-10.md"]
    assert [p["start"] for p in manifest.get_lecture(DIGEST)["parts"]] == [1, 6, 11]


# --- rollback after commit (QA F29), symlinked digest (F31), one block (F33) ----------------


def _patch_extend_drop_and_commit(course: Path, manifest: CourseManifest) -> StagedParts:
    """Patch 1-5, extend with 11-15 and drop 6-10, with the new digest written first."""
    staged = StagedParts(course, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "PATCHED"))
    staged.drop_parts([PageRange(6, 10)])
    staged.write_part(6, 8, "chunk", _marked(6, 8, "SHORTER"))
    staged.write_part(11, 15, "chunk", _marked(11, 15, "EXTENDED"))
    (course / DIGEST).write_text(_marked(1, 15, "new digest"))
    staged.commit(manifest, hash_file(course / DIGEST))
    return staged


def _on_disk(course: Path) -> dict[str, str]:
    folder = course / "digests/parts/lecture-1"
    return {p.name: p.read_text() for p in sorted(folder.iterdir())} if folder.is_dir() else {}


def test_rollback_after_commit_and_finish_puts_back_the_whole_old_lecture(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    old_files, old_digest = _on_disk(tmp_path), (tmp_path / DIGEST).read_bytes()
    manifest = CourseManifest.load(tmp_path)
    staged = _patch_extend_drop_and_commit(tmp_path, manifest)
    manifest.save()
    staged.finish()

    # The pipeline's per-source undo: a later step failed, so the old digest goes back.
    (tmp_path / DIGEST).write_bytes(old_digest)
    staged.rollback()
    manifest.save()

    assert _on_disk(tmp_path) == old_files
    got = [(p.start, p.end, p.markdown) for p in read_parts(tmp_path, DIGEST)]
    assert got == [(1, 5, _marked(1, 5, "1-5")), (6, 10, _marked(6, 10, "6-10"))]


def test_rollback_before_the_manifest_save_restores_the_in_memory_entry(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    before = manifest.get_lecture(DIGEST)
    data_before = copy.deepcopy(manifest.data)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(6, 10, "chunk", _marked(6, 10))
    (tmp_path / DIGEST).write_text(_marked(1, 10, "new digest"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))

    staged.rollback()

    assert manifest.get_lecture(DIGEST) == before
    assert manifest.data == data_before
    assert not (tmp_path / "digests/parts/lecture-1/p6-10.md").exists()
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5)]


def test_rollback_of_a_new_lecture_drops_its_entry_and_files(tmp_path: Path):
    (tmp_path / "digests").mkdir()
    (tmp_path / DIGEST).write_text(_marked(1, 5, "first"))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "digest", _marked(1, 5, "first"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))

    staged.rollback()

    assert manifest.get_lecture(DIGEST) is None
    assert _on_disk(tmp_path) == {}


def test_discard_after_commit_rolls_it_back(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    old_files = _on_disk(tmp_path)
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "PATCHED"))
    (tmp_path / DIGEST).write_text(_marked(1, 5, "new digest"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))

    staged.discard()

    assert _on_disk(tmp_path) == old_files


def test_rollback_with_nothing_committed_and_twice_is_harmless(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    old_files = _on_disk(tmp_path)
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.rollback()
    staged.write_part(6, 10, "chunk", _marked(6, 10))
    (tmp_path / DIGEST).write_text(_marked(1, 10, "new"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    staged.rollback()
    staged.rollback()
    assert _on_disk(tmp_path) == old_files


def test_a_symlinked_digest_file_is_never_read_into_a_part(tmp_path: Path):
    course = tmp_path / "class"
    course.mkdir()
    secret = tmp_path / "secret.txt"
    secret.write_text(_marked(1, 5, "SECRET"))
    (course / "digests").mkdir()
    (course / DIGEST).symlink_to(secret)
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)

    with pytest.raises(PartError, match="symlink"):
        staged.seed_from_digest()
    staged.write_part(1, 5, "digest", _marked(1, 5))
    with pytest.raises(PartError, match="does not hash"):
        staged.commit(manifest, hash_file(secret))
    assert not (course / "digests/parts/lecture-1/p1-5.md").exists()


def test_a_synthesis_with_an_extra_block_past_the_lecture_is_rejected():
    provider = RecordingProvider(reply=_marked(1, 10, "joined") + _marked(11, 15, "extra"))
    with pytest.raises(DigestError):
        _build([_part(1, 5, "chunk"), _part(6, 10, "chunk")], provider)


# --- council round 1 (C13, C14, C16, C17, C18) ------------------------------------------------


def _rebuild_and_commit(course: Path, staged: StagedParts, manifest: CourseManifest) -> list[str]:
    """Build the digest from the staged parts, write it, commit and finish (no manifest save)."""
    markdown = _build(staged.parts(), RecordingProvider())
    (course / DIGEST).write_text(markdown)
    changed = staged.commit(manifest, hash_file(course / DIGEST))
    staged.finish()
    return changed


def test_a_second_staged_parts_in_one_job_sees_the_first_ones_unsaved_commit(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    manifest = CourseManifest.load(tmp_path)  # the job's one manifest, saved once at the end

    first = StagedParts(tmp_path, DIGEST, manifest)
    first.write_part(11, 15, "chunk", _marked(11, 15, "chunk 11-15"))
    _rebuild_and_commit(tmp_path, first, manifest)

    second = StagedParts(tmp_path, DIGEST, manifest)  # same job, the manifest is not saved yet
    assert [(p.start, p.end, p.kind) for p in second.parts()] == [
        (1, 5, "chunk"), (6, 10, "chunk"), (11, 15, "chunk"),
    ]
    assert second.seed_from_digest() is None  # not stale: nothing reseeded, nothing collapsed
    second.write_part(16, 20, "chunk", _marked(16, 20, "chunk 16-20"))
    _rebuild_and_commit(tmp_path, second, manifest)
    manifest.save()

    assert [(p.start, p.end, p.kind) for p in read_parts(tmp_path, DIGEST)] == [
        (1, 5, "chunk"), (6, 10, "chunk"), (11, 15, "chunk"), (16, 20, "chunk"),
    ]


def test_commit_does_not_report_a_dropped_part_file_that_is_not_on_disk(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    (tmp_path / "digests/parts/lecture-1/p6-10.md").unlink()  # listed, but gone: the entry is stale
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.seed_from_digest(reseed=True)

    changed = _rebuild_and_commit(tmp_path, staged, manifest)

    assert changed == ["digests/parts/lecture-1/p1-10.md", "digests/parts/lecture-1/p1-5.md"]


def _git(root: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True, text=True)


def test_every_changed_path_commit_returns_can_be_staged_by_the_jobs_git_add(tmp_path: Path):
    course = tmp_path / "Bio"
    course.mkdir()
    _lecture(course, spans=((1, 5), (6, 10)))
    _git(tmp_path, "init", "-q")
    _git(tmp_path, "config", "user.email", "t@example.com")
    _git(tmp_path, "config", "user.name", "t")
    _git(tmp_path, "add", "-A")
    _git(tmp_path, "commit", "-qm", "lecture")
    _git(tmp_path, "rm", "-q", "Bio/digests/parts/lecture-1/p6-10.md")  # a removal committed by hand
    _git(tmp_path, "commit", "-qm", "rm part")
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)
    staged.seed_from_digest(reseed=True)  # stale: p1-5 is dropped, p6-10 is listed but gone
    changed = _rebuild_and_commit(course, staged, manifest)
    manifest.save()

    paths = [Path("Bio") / rel for rel in changed] + [Path("Bio") / DIGEST, Path("Bio/arbor-course.json")]
    commit_batch(tmp_path, paths, "job")  # raises GitStateError when `git add` rejects a path

    tracked = subprocess.run(
        ["git", "-C", str(tmp_path), "ls-files"], capture_output=True, text=True, check=True
    ).stdout.split()
    assert "Bio/digests/parts/lecture-1/p1-10.md" in tracked
    assert "Bio/digests/parts/lecture-1/p1-5.md" not in tracked  # its deletion was staged


def test_a_part_file_left_by_a_crash_for_a_range_no_later_run_lists_is_removed(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    unsaved = CourseManifest.load(tmp_path)
    crashed = StagedParts(tmp_path, DIGEST, unsaved)
    crashed.write_part(11, 14, "chunk", _marked(11, 14))
    (tmp_path / DIGEST).write_text(_marked(1, 14, "new digest"))
    crashed.commit(unsaved, hash_file(tmp_path / DIGEST))  # the process dies before the save

    manifest = CourseManifest.load(tmp_path)  # the next run: the saved manifest, as it was
    reopened = StagedParts(tmp_path, DIGEST, manifest)
    assert reopened.parts() == []  # stale: the digest changed under the saved entry
    reopened.seed_from_digest(reseed=True)
    changed = _rebuild_and_commit(tmp_path, reopened, manifest)
    manifest.save()

    folder = tmp_path / "digests/parts/lecture-1"
    assert sorted(p.name for p in folder.iterdir()) == ["p1-14.md"]  # no p1-5, p6-10 or p11-14 left
    assert "digests/parts/lecture-1/p11-14.md" in changed


def test_a_part_file_nobody_lists_is_put_back_by_rollback(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    stray = tmp_path / "digests/parts/lecture-1/p11-14.md"
    stray.write_text(_marked(11, 14, "stray"))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "PATCHED"))
    _rebuild_and_commit(tmp_path, staged, manifest)
    assert not stray.exists()

    staged.rollback()

    assert stray.read_text() == _marked(11, 14, "stray")


def test_an_entry_listing_overlapping_or_duplicate_ranges_is_stale(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 6), (4, 10)))  # write_part refuses an overlap, a synced manifest may not
    assert read_parts(tmp_path, DIGEST) == []
    assert StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path)).parts() == []

    manifest = CourseManifest.load(tmp_path)
    entry = manifest.get_lecture(DIGEST)
    entry["parts"] = [entry["parts"][1], entry["parts"][1]]  # the same range twice
    manifest.set_lecture(DIGEST, entry)
    manifest.save()
    assert read_parts(tmp_path, DIGEST) == []


@pytest.mark.parametrize("key", ["digests/a.md\n", "digests/a.md\r\n", "digests/a.md ", "\ndigests/a.md"])
def test_a_digest_key_with_trailing_or_leading_whitespace_never_builds_a_path(tmp_path: Path, key: str):
    with pytest.raises(PartError):
        read_parts(tmp_path, key)
    with pytest.raises(PartError):
        StagedParts(tmp_path, key, CourseManifest.load(tmp_path))
    with pytest.raises(PartError):
        part_folder(key)


def test_read_parts_reads_the_manifest_it_is_given_not_the_saved_file(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.write_part(6, 10, "chunk", _marked(6, 10))
    _rebuild_and_commit(tmp_path, staged, manifest)  # committed, not saved

    assert [(p.start, p.end) for p in read_parts(tmp_path, DIGEST, manifest)] == [(1, 5), (6, 10)]
    assert read_parts(tmp_path, DIGEST) == []  # the saved file still has the old digest_sha: stale


def test_commit_refuses_a_manifest_other_than_the_one_the_staged_parts_were_given(tmp_path: Path):
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.write_part(1, 5, "digest", _marked(1, 5))
    with pytest.raises(PartError, match="manifest"):
        staged.commit(CourseManifest.load(tmp_path), _digest_sha(tmp_path))
    assert not (tmp_path / "digests/parts/lecture-1/p1-5.md").exists()


# --- C21-C24: rollback restores the manifest whole, the undo order, parts validated on read ----------


def test_rollback_of_a_lecture_with_no_entry_before_restores_the_manifest_data_whole(tmp_path: Path):
    _record_only(tmp_path, start=1, end=5)  # a pre-RFC manifest: version 1, no `lectures` key
    _digest_file(tmp_path, _marked(1, 5, "first"))
    manifest = CourseManifest.load(tmp_path)
    before = copy.deepcopy(manifest.data)
    assert before["version"] == 1 and "lectures" not in before
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.seed_from_digest()
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    assert manifest.data["version"] == 2

    staged.rollback()

    assert manifest.data == before


class _Crash(BaseException):
    """The process dies here: not an Exception, so no `except OSError` in the code eats it."""


def _crash_on_replace_number(monkeypatch, n: int) -> None:
    """Let `os.replace` succeed n times, then die on the next call."""
    real, calls = os.replace, []

    def replace(src, dst):
        calls.append(src)
        if len(calls) > n:
            raise _Crash()
        real(src, dst)

    monkeypatch.setattr(os, "replace", replace)


def _whole(course: Path) -> list[tuple[int, int, str]]:
    return [(p.start, p.end, p.markdown) for p in read_parts(course, DIGEST)]


_OLD_LECTURE = [(s, e, _marked(s, e, f"{s}-{e}")) for s, e in ((1, 5), (6, 10), (11, 15))]
_MIXED_LECTURE = [  # the old entry over a new 1-5 and 11-15, and an old 6-10
    (1, 5, _marked(1, 5, "NEW 1-5")), (6, 10, _marked(6, 10, "6-10")),
    (11, 15, _marked(11, 15, "NEW 11-15")),
]


def _committed_patch(course: Path, *, save: bool) -> tuple[CourseManifest, StagedParts, bytes]:
    """Parts 1-5, 6-10 and 11-15; 1-5 and 11-15 rewritten in place, the new digest written and
    committed. Returns the job's manifest (saved when `save`), the staged parts and the old digest."""
    _lecture(course, spans=((1, 5), (6, 10), (11, 15)))
    old_digest = (course / DIGEST).read_bytes()
    manifest = CourseManifest.load(course)
    staged = StagedParts(course, DIGEST, manifest)
    staged.write_part(1, 5, "chunk", _marked(1, 5, "NEW 1-5"))
    staged.write_part(11, 15, "chunk", _marked(11, 15, "NEW 11-15"))
    (course / DIGEST).write_text(_marked(1, 15, "new digest"))
    staged.commit(manifest, hash_file(course / DIGEST))
    if save:
        manifest.save()
    return manifest, staged, old_digest


@pytest.mark.parametrize(
    "crash_after, lecture",
    [
        ("nothing", "stale"),
        ("one part file put back", "stale"),
        ("every part file put back", "stale"),
        ("old digest put back", "old"),
    ],
)
def test_an_undo_that_rolls_back_the_parts_before_the_old_digest_never_leaves_a_mix(
    tmp_path: Path, monkeypatch, crash_after: str, lecture: str
):
    """The manifest is unsaved: the saved entry is the old one. Parts first, digest last (C23)."""
    manifest, staged, old_digest = _committed_patch(tmp_path, save=False)
    if crash_after == "one part file put back":
        _crash_on_replace_number(monkeypatch, 1)
        with pytest.raises(_Crash):
            staged.rollback()
        monkeypatch.undo()
        folder = tmp_path / "digests/parts/lecture-1"  # the files really are mixed on disk
        assert "NEW" not in (folder / "p1-5.md").read_text()
        assert "NEW 11-15" in (folder / "p11-15.md").read_text()
    elif crash_after != "nothing":
        staged.rollback()
        if crash_after == "old digest put back":
            (tmp_path / DIGEST).write_bytes(old_digest)

    got = _whole(tmp_path)
    assert got == (_OLD_LECTURE if lecture == "old" else [])  # never a mix
    if lecture == "stale":  # the next run reseeds from the new digest: the whole new lecture
        parts, digest = _next_run(tmp_path)
        assert parts == [(1, 15, _marked(1, 15, "new digest"))] and "new digest" in digest


def test_an_undo_that_puts_the_old_digest_back_before_the_parts_leaves_a_mix(tmp_path: Path):
    """Why the order matters: the old digest makes the saved old entry current again (C23)."""
    _manifest, _staged, old_digest = _committed_patch(tmp_path, save=False)

    (tmp_path / DIGEST).write_bytes(old_digest)  # the wrong order; the process dies here

    assert _whole(tmp_path) == _MIXED_LECTURE


@pytest.mark.parametrize(
    "crash_after, lecture",
    [
        ("nothing", "new"),
        ("old digest put back", "stale"),
        ("every part file put back", "stale"),
        ("manifest saved", "old"),
    ],
)
def test_an_undo_after_the_manifest_was_saved_puts_the_old_digest_back_first(
    tmp_path: Path, crash_after: str, lecture: str
):
    """The saved entry names the new digest: digest first, then the parts, then the manifest."""
    manifest, staged, old_digest = _committed_patch(tmp_path, save=True)
    new_lecture = _whole(tmp_path)
    assert [text for _, _, text in new_lecture][0] == _marked(1, 5, "NEW 1-5")
    if crash_after != "nothing":
        (tmp_path / DIGEST).write_bytes(old_digest)
        if crash_after != "old digest put back":
            staged.rollback()
            if crash_after == "manifest saved":
                manifest.save()

    expected = {"new": new_lecture, "stale": [], "old": _OLD_LECTURE}[lecture]
    assert _whole(tmp_path) == expected


def test_an_undo_after_the_manifest_was_saved_that_rolls_back_the_parts_first_leaves_a_mix(
    tmp_path: Path,
):
    _manifest, staged, _old_digest = _committed_patch(tmp_path, save=True)

    staged.rollback()  # the wrong order; the process dies before the old digest goes back

    got = _whole(tmp_path)  # the saved entry still names the new digest, which is still on disk
    assert got == _OLD_LECTURE and "new digest" in (tmp_path / DIGEST).read_text()


@pytest.mark.parametrize(
    "edited",
    [
        pytest.param(_body("edited by hand"), id="no markers"),
        pytest.param(_marked(1, 4, "markers for other pages"), id="markers for another range"),
        pytest.param("<!-- arbor-pages:1-5 -->\nshort\n<!-- /arbor-pages:1-5 -->\n", id="too short"),
    ],
)
def test_a_listed_part_that_fails_validation_makes_the_lecture_stale_and_it_reseeds(
    tmp_path: Path, edited: str
):
    _lecture(tmp_path, spans=((1, 5),))  # the digest is untouched: its hash still matches
    (tmp_path / "digests/parts/lecture-1/p1-5.md").write_text(edited)

    assert read_parts(tmp_path, DIGEST) == []
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    assert staged.parts() == []
    seeded = staged.seed_from_digest()
    assert (seeded.start, seeded.end, seeded.kind) == (1, 5, "digest")
    provider = RecordingProvider()
    assert _build(staged.parts(), provider) == (tmp_path / DIGEST).read_text()
    assert provider.calls == []  # one digest part: no synthesis call

    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()
    staged.finish()
    (part,) = read_parts(tmp_path, DIGEST)  # the bad file was replaced in place
    assert (part.kind, part.markdown) == ("digest", _marked(1, 5, "old digest"))


def test_a_listed_digest_part_that_holds_two_blocks_makes_the_lecture_stale(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 10),))
    (tmp_path / "digests/parts/lecture-1/p1-10.md").write_text(
        _marked(1, 5, "alpha") + _marked(6, 10, "beta")
    )
    manifest = CourseManifest.load(tmp_path)
    entry = manifest.get_lecture(DIGEST)
    entry["parts"][0]["kind"] = "digest"  # a digest part is exactly one block
    manifest.set_lecture(DIGEST, entry)
    manifest.save()

    assert read_parts(tmp_path, DIGEST) == []


# --- council round 3 nits (C26, C27, C29) -------------------------------------------------


def test_a_range_dropped_then_written_again_by_one_staged_parts_is_not_deleted_by_finish(
    tmp_path: Path,
):
    _lecture(tmp_path, spans=((1, 5), (6, 10)))
    manifest = CourseManifest.load(tmp_path)
    staged = StagedParts(tmp_path, DIGEST, manifest)
    staged.drop_parts([PageRange(6, 10)])
    (tmp_path / DIGEST).write_text(_marked(1, 5, "step one"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    staged.write_part(6, 10, "chunk", _marked(6, 10, "again"))
    (tmp_path / DIGEST).write_text(_marked(1, 10, "step two"))
    staged.commit(manifest, hash_file(tmp_path / DIGEST))
    manifest.save()
    staged.finish()

    got = [(p.start, p.end, p.markdown) for p in read_parts(tmp_path, DIGEST)]
    assert got == [(1, 5, _marked(1, 5, "1-5")), (6, 10, _marked(6, 10, "again"))]


def test_a_folder_named_like_a_temp_file_does_not_stop_the_lecture(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    odd = tmp_path / "digests/parts/lecture-1/p20-21.md.tmp"
    odd.mkdir()
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    assert odd.is_dir()
    assert [(p.start, p.end) for p in staged.parts()] == [(1, 5)]
    with pytest.raises(PartError):
        staged.write_part(20, 21, "chunk", _marked(20, 21))


def test_a_reversed_range_is_a_part_error(tmp_path: Path):
    _lecture(tmp_path, spans=((1, 5),))
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError):
        staged.write_part(5, 1, "chunk", _marked(1, 5))


def test_seeding_from_a_digest_that_is_not_text_is_a_part_error(tmp_path: Path):
    (tmp_path / "digests").mkdir()
    (tmp_path / DIGEST).write_bytes(b"\xff\xfe not utf-8 \xff")
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    with pytest.raises(PartError, match="not text"):
        staged.seed_from_digest()


# --- seed_blocks: what seeding stores, read before a job has opened the lecture --------------


def test_seed_blocks_of_a_one_block_digest_is_the_digest_whole():
    markdown = "A note above it.\n\n" + _marked(1, 10, "old")
    assert seed_blocks(markdown) == [(PageRange(1, 10), markdown)]


def test_seed_blocks_of_a_digest_of_several_blocks_is_one_part_per_block_in_page_order():
    markdown = _marked(8, 10, "b") + _marked(1, 3, "a")
    blocks = seed_blocks(markdown)
    assert [pages for pages, _ in blocks] == [PageRange(1, 3), PageRange(8, 10)]
    for pages, block in blocks:
        validate_part(block, pages.start, pages.end, "digest")


def test_seed_blocks_is_none_when_the_markers_are_no_use():
    assert seed_blocks(_body("no markers")) is None
    assert seed_blocks("<!-- arbor-pages:1-3 -->\n" + _body("never closed")) is None


_SHORT_4_5 = "<!-- arbor-pages:4-5 -->\nshort\n<!-- /arbor-pages:4-5 -->\n"


def test_seed_blocks_of_touching_blocks_one_too_short_is_the_whole_digest_as_one_part():
    markdown = "# Hand title\n\nA hand note.\n\n" + _marked(1, 3, "a") + _SHORT_4_5

    [(pages, block)] = seed_blocks(markdown)

    # The short block can't be a part of its own: the digest as it is, title, note and both
    # blocks, is one part over the pages the blocks cover together. A patch then owns one block.
    assert pages == PageRange(1, 5)
    assert block == markdown
    validate_part(block, 1, 5, "chunk")
    assert seed_kind(block) == "chunk"
    assert [(s.page_range.start, s.page_range.end) for s in parse_page_markers(block).spans] == [(1, 3), (4, 5)]


def test_seed_kind_is_digest_for_one_block_and_chunk_for_several():
    assert seed_kind(_marked(1, 3, "a")) == "digest"
    assert seed_kind(_marked(1, 3, "a") + _marked(4, 5, "b")) == "chunk"


def test_seed_blocks_refuses_a_block_too_short_to_be_a_part_note_when_a_gap_lies_beside_it():
    # Joining 1-3 and 6-7 would claim pages 4-5, which nobody digested.
    with pytest.raises(PartError):
        seed_blocks(_marked(1, 3, "a") + "<!-- arbor-pages:6-7 -->\nshort\n<!-- /arbor-pages:6-7 -->\n")


def test_seed_blocks_refuses_a_digest_that_is_too_short_even_as_one_block():
    with pytest.raises(PartError):
        seed_blocks(
            "<!-- arbor-pages:1-3 -->\nshort\n<!-- /arbor-pages:1-3 -->\n"
            "<!-- arbor-pages:4-5 -->\nalso short\n<!-- /arbor-pages:4-5 -->\n"
        )


def test_seed_blocks_is_what_seed_from_digest_stores(tmp_path: Path):
    markdown = _marked(1, 3, "a") + _marked(8, 10, "b")
    _record_only(tmp_path, start=1, end=10)
    _digest_file(tmp_path, markdown)
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))
    staged.seed_from_digest()
    assert [(p.start, p.end, p.markdown) for p in staged.parts()] == [
        (pages.start, pages.end, block) for pages, block in seed_blocks(markdown)
    ]


def test_seed_from_digest_stores_touching_blocks_one_too_short_as_one_part(tmp_path: Path):
    markdown = _marked(1, 3, "a") + _SHORT_4_5
    _record_only(tmp_path, start=1, end=5)
    _digest_file(tmp_path, markdown)
    staged = StagedParts(tmp_path, DIGEST, CourseManifest.load(tmp_path))

    staged.seed_from_digest()

    [part] = staged.parts()
    assert (part.start, part.end, part.kind) == (1, 5, "chunk")
    assert part.markdown == markdown  # both blocks, as the digest holds them
