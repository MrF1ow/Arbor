from datetime import datetime, timezone
from pathlib import Path

from arbor_worker.digest_files import next_digest_path

NOW = datetime(2026, 8, 12, 14, 30, tzinfo=timezone.utc)


def test_first_digest_uses_date(tmp_path: Path):
    path = next_digest_path(tmp_path, "digests", NOW)
    assert path == tmp_path / "digests" / "2026-08-12.md"
    assert path.parent.is_dir()


def test_second_same_day_uses_timestamp(tmp_path: Path):
    first = next_digest_path(tmp_path, "digests", NOW)
    first.write_text("one\n")
    second = next_digest_path(tmp_path, "digests", NOW)
    assert second.name == "2026-08-12T1430.md"


def test_third_same_minute_gets_suffix(tmp_path: Path):
    next_digest_path(tmp_path, "digests", NOW).write_text("one\n")
    next_digest_path(tmp_path, "digests", NOW).write_text("two\n")
    third = next_digest_path(tmp_path, "digests", NOW)
    assert third.name == "2026-08-12T1430-2.md"


# --- P4: a lecture's part notes live in digests/parts/<stem>/, so the stem must be free there too ---


def test_a_stem_whose_part_folder_exists_is_taken(tmp_path: Path):
    # A lecture's parts outlive its digest file (a deleted lecture, a crash): a new lecture must
    # not reuse the stem and adopt another lecture's part files.
    (tmp_path / "digests" / "parts" / "2026-08-12").mkdir(parents=True)
    path = next_digest_path(tmp_path, "digests", NOW)
    assert path.name == "2026-08-12T1430.md"


def test_stamped_and_suffixed_stems_skip_existing_part_folders_too(tmp_path: Path):
    parts = tmp_path / "digests" / "parts"
    (parts / "2026-08-12").mkdir(parents=True)
    (parts / "2026-08-12T1430").mkdir()
    path = next_digest_path(tmp_path, "digests", NOW)
    assert path.name == "2026-08-12T1430-2.md"


def test_a_part_folder_that_is_a_file_or_symlink_still_counts_as_taken(tmp_path: Path):
    parts = tmp_path / "digests" / "parts"
    parts.mkdir(parents=True)
    (parts / "2026-08-12").write_text("not a folder")
    (parts / "2026-08-12T1430").symlink_to(tmp_path)
    path = next_digest_path(tmp_path, "digests", NOW)
    assert path.name == "2026-08-12T1430-2.md"
