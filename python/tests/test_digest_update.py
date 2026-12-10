from dataclasses import asdict
from pathlib import Path

import pytest

from arbor_worker.alignment import PageRange
from arbor_worker.course_manifest import DigestRecord
from arbor_worker.digest import DigestError, validate_digest
from arbor_worker.digest_update import (
    DigestAction,
    apply_digest_action,
    classify_digest_actions,
    merge_lecture_records,
    provider_windows,
)
from arbor_worker.page_markers import parse_page_markers
from arbor_worker.prepare import PrepareResult
from arbor_worker.provider.base import ProviderRequest
from arbor_worker.provider.fake import FakeProvider


def _record(**over) -> DigestRecord:
    base = dict(
        source_path="Biology/mega.pdf",
        source_hash="hash-1",
        page_count=150,
        start_page=1,
        end_page=10,
        digest_file="digests/2026-08-12.md",
        model_id="fake-model",
        processing_path="pdf_images",
        generate_mode="single",
        chunk_count=None,
        digested_at="2026-08-12T00:00:00+00:00",
        page_markers_version=1,
    )
    base.update(over)
    return DigestRecord(**base)


def _block(start: int, end: int, body: str) -> str:
    return f"<!-- arbor-pages:{start}-{end} -->\n{body}\n<!-- /arbor-pages:{start}-{end} -->"


def _complete_body(title: str = "Lecture") -> str:
    return (
        f"# {title}\n"
        "## Overview\nThis overview is definitely long enough to pass.\n"
        "## Key Concepts\n- a\n"
        "## Important Details\n- b\n"
        "## Questions to Review\n- c?\n"
    )


def _marked(start: int, end: int, title: str = "Lecture") -> str:
    return _block(start, end, _complete_body(title).rstrip("\n")) + "\n"


def _coverage_digest() -> str:
    return (
        "# Lecture\n"
        + _block(1, 3, "notes for pages 1-3")
        + "\n\n"
        + _block(4, 5, "old notes for pages 4-5")
        + "\n\n"
        + _block(6, 10, "notes for pages 6-10")
        + "\n"
    )


def _kinds(actions: list[DigestAction]) -> list[tuple[str, str | None, int, int]]:
    return [(a.kind, a.digest_file, a.page_range.start, a.page_range.end) for a in actions]


def _page_images(count: int) -> list[Path]:
    return [Path(f"p{i}.png") for i in range(1, count + 1)]


def _apply_patch_4_5(provider: FakeProvider, original: str) -> str:
    return apply_digest_action(
        DigestAction("patch", PageRange(4, 5), digest_file="digests/2026-08-12.md"),
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=PrepareResult("pdf_images", image_paths=_page_images(10)),
        existing_markdown=original,
        cwd=Path("."),
    )


def test_no_overlap_creates():
    actions = classify_digest_actions(
        PageRange(11, 20),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _marked(1, 10)},
    )
    assert _kinds(actions) == [("create", None, 11, 20)]


def test_partial_overlap_patches():
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _coverage_digest()},
    )
    assert _kinds(actions) == [("patch", "digests/2026-08-12.md", 4, 5)]


def test_full_coverage_change_regenerates():
    actions = classify_digest_actions(
        PageRange(1, 10),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _marked(1, 10)},
    )
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_missing_markers_regenerates():
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _complete_body()},
    )
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_malformed_markers_regenerate():
    malformed = "<!-- arbor-pages:1-10 -->\nbody without a close\n"
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": malformed},
    )
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_multi_digest_overlap_patches_each_sub_range():
    records = [
        _record(),
        _record(
            start_page=11,
            end_page=20,
            digest_file="digests/2026-08-13.md",
            digested_at="2026-08-13T00:00:00+00:00",
        ),
    ]
    actions = classify_digest_actions(
        PageRange(8, 12),
        records,
        markdown_by_file={
            "digests/2026-08-12.md": _marked(1, 10),
            "digests/2026-08-13.md": _marked(11, 20),
        },
    )
    assert _kinds(actions) == [
        ("patch", "digests/2026-08-12.md", 8, 10),
        ("patch", "digests/2026-08-13.md", 11, 12),
    ]


def test_prefers_marker_ranges_over_record_end_page():
    # Record still has the phase-8 always-page_count end_page; markers declare 1-10.
    record = _record(end_page=150)
    actions = classify_digest_actions(
        PageRange(11, 20),
        [record],
        markdown_by_file={"digests/2026-08-12.md": _marked(1, 10)},
    )
    assert _kinds(actions) == [("create", None, 11, 20)]


def test_confirmed_range_extending_past_digest_patches_and_creates():
    actions = classify_digest_actions(
        PageRange(8, 15),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _marked(1, 10)},
    )
    assert _kinds(actions) == [
        ("patch", "digests/2026-08-12.md", 8, 10),
        ("create", None, 11, 15),
    ]


def test_classify_reads_digest_from_course_dir(tmp_path: Path):
    course = tmp_path / "Biology"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "2026-08-12.md").write_text(_coverage_digest())
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        course_dir=course,
    )
    assert _kinds(actions) == [("patch", "digests/2026-08-12.md", 4, 5)]


def test_missing_digest_file_regenerates(tmp_path: Path):
    course = tmp_path / "Biology"
    course.mkdir()
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        course_dir=course,
    )
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_create_apply_strips_preamble_before_validation():
    digest = _marked(11, 20, "New coverage")
    provider = FakeProvider(f"Sure, here are the notes:\n\n{digest}")
    prep = PrepareResult("pdf_images", image_paths=_page_images(20))
    action = DigestAction("create", PageRange(11, 20), digest_file=None)
    markdown = apply_digest_action(
        action,
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        cwd=Path("."),
    )
    assert "Sure" not in markdown
    assert markdown.lstrip().startswith("<!-- arbor-pages:")
    validate_digest(markdown)


def test_create_apply_uses_marked_digest_generation():
    provider = FakeProvider(_marked(11, 20, "New coverage"))
    prep = PrepareResult("pdf_images", image_paths=_page_images(20))
    action = DigestAction("create", PageRange(11, 20), digest_file=None)
    markdown = apply_digest_action(
        action,
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        cwd=Path("."),
    )
    validate_digest(markdown)
    parsed = parse_page_markers(markdown)
    assert parsed.status == "ok"
    assert [span.page_range.start for span in parsed.spans] == [11]
    assert provider.calls
    prompt = provider.calls[0].prompt
    assert "<!-- arbor-pages:11-20 -->" in prompt
    assert "<!-- /arbor-pages:11-20 -->" in prompt


def test_regenerate_apply_reuses_marked_digest_generation():
    provider = FakeProvider(_marked(1, 10, "Regenerated"))
    prep = PrepareResult("pdf_images", image_paths=_page_images(10))
    action = DigestAction("regenerate", PageRange(1, 10), digest_file="digests/2026-08-12.md")
    markdown = apply_digest_action(
        action,
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        existing_markdown=_complete_body("Old unmarked"),
        cwd=Path("."),
    )
    validate_digest(markdown)
    parsed = parse_page_markers(markdown)
    assert parsed.status == "ok"
    assert [(s.page_range.start, s.page_range.end) for s in parsed.spans] == [(1, 10)]
    assert "Regenerated" in markdown
    assert "Old unmarked" not in markdown
    prompt = provider.calls[0].prompt
    assert "<!-- arbor-pages:1-10 -->" in prompt


def test_patch_range_4_5_only_that_block_changes(tmp_path: Path):
    course = tmp_path / "Biology"
    digest_rel = "digests/2026-08-12.md"
    digest_path = course / digest_rel
    digest_path.parent.mkdir(parents=True)
    original = _coverage_digest()
    digest_path.write_text(original)

    patched_body = _complete_body("Patched").rstrip("\n")
    provider = FakeProvider(_marked(4, 5, "Patched"))
    prep = PrepareResult("pdf_images", image_paths=_page_images(10))
    action = DigestAction("patch", PageRange(4, 5), digest_file=digest_rel)
    updated = apply_digest_action(
        action,
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        existing_markdown=original,
        cwd=course,
    )
    digest_path.write_text(updated)

    text = digest_path.read_text()
    assert _block(1, 3, "notes for pages 1-3") in text
    assert _block(4, 5, patched_body) in text
    assert _block(6, 10, "notes for pages 6-10") in text
    assert "old notes for pages 4-5" not in text
    assert text.startswith("# Lecture\n")

    parsed = parse_page_markers(text)
    assert parsed.status == "ok"
    assert [span.body for span in parsed.spans] == [
        "notes for pages 1-3",
        patched_body,
        "notes for pages 6-10",
    ]

    assert len(provider.calls) == 1
    req = provider.calls[0]
    assert isinstance(req, ProviderRequest)
    assert "arbor-pages:4-5" in req.prompt
    assert "pages 4-5" in req.prompt.lower() or "4-5" in req.prompt
    for sibling in ("notes for pages 1-3", "notes for pages 6-10"):
        assert sibling not in req.prompt


def test_patch_provider_output_with_markers_replaces_inner_only():
    original = _coverage_digest()
    provider = FakeProvider(_marked(4, 5, "Model wrapped 4-5"))
    prep = PrepareResult("pdf_images", image_paths=_page_images(10))
    updated = apply_digest_action(
        DigestAction("patch", PageRange(4, 5), digest_file="digests/2026-08-12.md"),
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        existing_markdown=original,
        cwd=Path("."),
    )
    assert _block(4, 5, _complete_body("Model wrapped 4-5").rstrip("\n")) in updated
    assert updated.count("<!-- arbor-pages:4-5 -->") == 1
    assert "old notes for pages 4-5" not in updated
    assert _block(1, 3, "notes for pages 1-3") in updated


def test_patch_rejects_frac_in_provider_output():
    original = _coverage_digest()
    bad = (
        "<!-- arbor-pages:4-5 -->\n"
        "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
        "## Key Concepts\n- a\n## Important Details\n- \\frac{1}{2}\n"
        "## Questions to Review\n- c?\n"
        "<!-- /arbor-pages:4-5 -->\n"
    )
    with pytest.raises(DigestError, match="LaTeX"):
        _apply_patch_4_5(FakeProvider(bad), original)


def test_patch_malformed_provider_output_raises_instead_of_poisoning():
    original = _coverage_digest()
    unclosed = "<!-- arbor-pages:4-5 -->\npatched notes without a close\n"
    mismatched = "<!-- arbor-pages:4-5 -->\npatched notes\n<!-- /arbor-pages:4-6 -->"
    for poison in (unclosed, mismatched):
        with pytest.raises(DigestError):
            _apply_patch_4_5(FakeProvider(poison), original)
        parsed = parse_page_markers(original)
        assert parsed.status == "ok"
        assert [span.body for span in parsed.spans] == [
            "notes for pages 1-3",
            "old notes for pages 4-5",
            "notes for pages 6-10",
        ]


def test_patch_wrong_range_wrappers_raises():
    original = _coverage_digest()
    with pytest.raises(DigestError):
        _apply_patch_4_5(FakeProvider(_block(1, 10, "full lecture dumped into 4-5")), original)


def test_patch_overlap_runs_provider_on_owning_span_images():
    original = _marked(1, 4)
    provider = FakeProvider(_marked(1, 4, "Patched span"))
    updated = apply_digest_action(
        DigestAction("patch", PageRange(2, 3), digest_file="digests/2026-08-12.md"),
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=PrepareResult("pdf_images", image_paths=_page_images(4)),
        existing_markdown=original,
        cwd=Path("."),
    )
    parsed = parse_page_markers(updated)
    assert parsed.status == "ok"
    assert [(s.page_range.start, s.page_range.end) for s in parsed.spans] == [(1, 4)]
    assert "Patched span" in updated
    assert len(provider.calls) == 1
    req = provider.calls[0]
    assert len(req.image_paths) == 4
    assert "arbor-pages:1-4" in req.prompt
    assert "arbor-pages:2-3" not in req.prompt


def test_digest_action_is_discriminated_union():
    create = DigestAction("create", PageRange(11, 20))
    patch = DigestAction("patch", PageRange(4, 5), digest_file="digests/a.md")
    regen = DigestAction("regenerate", PageRange(1, 10), digest_file="digests/a.md")
    assert create.kind == "create"
    assert patch.kind == "patch"
    assert regen.kind == "regenerate"
    assert create.digest_file is None
    assert isinstance(patch.page_range, PageRange)


def _flag():
    return False


def test_create_and_regenerate_requests_carry_the_cancel_check():
    for kind, digest_file in (("create", None), ("regenerate", "digests/2026-08-12.md")):
        provider = FakeProvider(_marked(1, 10, "Fresh"))
        prep = PrepareResult("pdf_images", image_paths=_page_images(10))
        apply_digest_action(
            DigestAction(kind, PageRange(1, 10), digest_file=digest_file),
            provider=provider,
            model_id="fake-model",
            source_name="mega.pdf",
            prep=prep,
            cwd=Path("."),
            cancel_check=_flag,
        )
        assert provider.calls[0].cancel_check is _flag


def test_patch_request_carries_the_cancel_check():
    provider = FakeProvider(_marked(4, 5, "Patched"))
    prep = PrepareResult("pdf_images", image_paths=_page_images(10))
    apply_digest_action(
        DigestAction("patch", PageRange(4, 5), digest_file="digests/2026-08-12.md"),
        provider=provider,
        model_id="fake-model",
        source_name="mega.pdf",
        prep=prep,
        existing_markdown=_coverage_digest(),
        cwd=Path("."),
        cancel_check=_flag,
    )
    assert provider.calls
    assert all(call.cancel_check is _flag for call in provider.calls)


# --- text sources: every action kind prompts with the window's own pages ---

_PAGES = [f"Paragraph {n} talks about topic {n}." for n in range(1, 6)]


def _docx_prep() -> PrepareResult:
    return PrepareResult("docx_text", text="\n\n".join(_PAGES), page_texts=list(_PAGES))


def _source_text(prompt: str) -> str:
    return prompt.split("-----BEGIN SOURCE TEXT-----")[1].split("-----END SOURCE TEXT-----")[0]


def test_patch_on_a_docx_prompts_with_the_owning_block_pages_only():
    original = _marked(3, 5)
    provider = FakeProvider(_marked(3, 5, "Patched"))
    apply_digest_action(
        DigestAction("patch", PageRange(4, 5), digest_file="digests/2026-08-12.md"),
        provider=provider,
        model_id="fake-model",
        source_name="notes.docx",
        prep=_docx_prep(),
        existing_markdown=original,
        cwd=Path("."),
    )
    (req,) = provider.calls
    assert "arbor-pages:3-5" in req.prompt
    assert _source_text(req.prompt).strip() == "\n\n".join(_PAGES[2:5])


def test_create_on_a_docx_prompts_with_its_own_pages_only():
    provider = FakeProvider(_marked(2, 3, "Fresh"))
    apply_digest_action(
        DigestAction("create", PageRange(2, 3)),
        provider=provider,
        model_id="fake-model",
        source_name="notes.docx",
        prep=_docx_prep(),
        cwd=Path("."),
    )
    (req,) = provider.calls
    assert _source_text(req.prompt).strip() == "\n\n".join(_PAGES[1:3])


def test_provider_windows_of_create_and_regenerate_is_the_action_range():
    assert provider_windows(DigestAction("create", PageRange(4, 6)), None) == [PageRange(4, 6)]
    regen = DigestAction("regenerate", PageRange(1, 5), digest_file="digests/a.md")
    assert provider_windows(regen, "# whatever") == [PageRange(1, 5)]


def test_provider_windows_of_a_patch_is_each_owning_block_not_the_action_range():
    existing = _coverage_digest()  # blocks 1-3, 4-5, 6-10
    patch = DigestAction("patch", PageRange(5, 6), digest_file="digests/a.md")
    assert provider_windows(patch, existing) == [PageRange(4, 5), PageRange(6, 10)]


def test_provider_windows_of_a_patch_without_usable_markdown_is_empty():
    patch = DigestAction("patch", PageRange(5, 6), digest_file="digests/a.md")
    assert provider_windows(patch, None) == []
    assert provider_windows(patch, "<!-- arbor-pages:1-2 -->\nno close") == []


# --- P4: one source is one lecture; a selection of several ranges is one create ---

from arbor_worker.digest_update import merge_ranges, supersede_records


def test_two_ranges_with_no_lecture_give_one_create():
    actions = classify_digest_actions([PageRange(1, 3), PageRange(8, 10)], [])
    assert _kinds(actions) == [("create", None, 1, 10)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10))


def test_a_plain_create_is_one_run_of_its_own_range():
    actions = classify_digest_actions(PageRange(11, 20), [])
    assert actions[0].page_runs == (PageRange(11, 20),)


def test_ranges_around_a_lecture_patch_it_and_still_give_only_one_create():
    # The old lecture holds 4-7. Pages 1-3 and 8-10 are new: one create over both runs, not two.
    actions = classify_digest_actions(
        [PageRange(1, 3), PageRange(5, 6), PageRange(8, 10)],
        [_record(start_page=4, end_page=7)],
        markdown_by_file={"digests/2026-08-12.md": _marked(4, 7)},
    )
    assert _kinds(actions) == [
        ("create", None, 1, 10),
        ("patch", "digests/2026-08-12.md", 5, 6),
    ]
    create = next(a for a in actions if a.kind == "create")
    assert create.page_runs == (PageRange(1, 3), PageRange(8, 10))


def test_overlapping_confirmed_ranges_never_give_two_actions_for_one_page():
    actions = classify_digest_actions([PageRange(1, 5), PageRange(3, 8)], [])
    assert _kinds(actions) == [("create", None, 1, 8)]
    assert actions[0].page_runs == (PageRange(1, 8),)


def test_touching_confirmed_ranges_stay_two_runs_of_one_create():
    actions = classify_digest_actions([PageRange(1, 3), PageRange(4, 6)], [])
    assert _kinds(actions) == [("create", None, 1, 6)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(4, 6))


def test_merge_ranges_joins_ranges_that_share_a_page_and_keeps_touching_ones_apart():
    assert merge_ranges(
        [PageRange(8, 10), PageRange(1, 3), PageRange(3, 5), PageRange(4, 4), PageRange(6, 7)]
    ) == [PageRange(1, 5), PageRange(6, 7), PageRange(8, 10)]
    assert merge_ranges([]) == []


def test_provider_windows_of_a_create_is_each_run_not_the_bounds():
    action = DigestAction(
        "create", PageRange(1, 10), runs=(PageRange(1, 3), PageRange(8, 10))
    )
    assert provider_windows(action, None) == [PageRange(1, 3), PageRange(8, 10)]


def _records_of(*specs: tuple[str, int, int]) -> list[dict]:
    return [
        {"digest_file": digest, "start_page": start, "end_page": end, "source_path": "a.pdf"}
        for digest, start, end in specs
    ]


def test_a_regenerated_lecture_supersedes_the_records_inside_its_range():
    # Carried note: a whole re-digest left the old records next to the new ones.
    records = _records_of(
        ("digests/a.md", 1, 1), ("digests/a.md", 3, 3), ("digests/b.md", 1, 3)
    )
    kept = supersede_records(records, "digests/a.md", PageRange(1, 3))
    assert [(r["digest_file"], r["start_page"], r["end_page"]) for r in kept] == [
        ("digests/b.md", 1, 3)
    ]


def test_superseding_keeps_records_of_the_lecture_outside_the_range():
    records = _records_of(("digests/a.md", 1, 3), ("digests/a.md", 8, 10))
    kept = supersede_records(records, "digests/a.md", PageRange(1, 3))
    assert [(r["start_page"], r["end_page"]) for r in kept] == [(8, 10)]
    assert records == _records_of(("digests/a.md", 1, 3), ("digests/a.md", 8, 10))  # not mutated


# --- P4 fix 2 (F52): a digest with no usable markers is matched by every page its lecture holds ---

_MARKERLESS = "# Lecture\n\nhand edited, no markers at all\n"


def _multi_run_records() -> list[DigestRecord]:
    # What a create over the selection 1-3 and 8-10 stores: one record per run, one digest.
    return [
        _record(start_page=1, end_page=3),
        _record(start_page=8, end_page=10),
    ]


@pytest.mark.parametrize(
    "confirmed",
    [[PageRange(1, 3)], [PageRange(8, 10)], [PageRange(1, 10)], [PageRange(5, 5)]],
)
def test_a_markerless_multi_run_lecture_is_regenerated_whole_never_split_into_a_second_lecture(
    confirmed,
):
    actions = classify_digest_actions(
        confirmed,
        _multi_run_records(),
        markdown_by_file={"digests/2026-08-12.md": _MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    # One regenerate over every page the lecture holds: no create, and no stored part left out.
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_a_gone_multi_run_digest_is_regenerated_whole_too():
    actions = classify_digest_actions(
        [PageRange(1, 3)],
        _multi_run_records(),
        markdown_by_file=None,
        course_dir=Path("/nonexistent-course-dir"),
        source_path="Biology/mega.pdf",
    )

    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_a_markerless_lecture_is_left_alone_when_the_selection_misses_all_its_pages():
    actions = classify_digest_actions(
        [PageRange(20, 22)],
        _multi_run_records(),
        markdown_by_file={"digests/2026-08-12.md": _MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    assert _kinds(actions) == [("create", None, 20, 22)]


def test_a_markerless_lectures_stored_part_ranges_beat_its_records():
    # The records name only the last run; the lecture's entry lists both parts.
    lectures = {
        "digests/2026-08-12.md": {
            "digest_sha": "old",
            "parts": [
                {"start": 1, "end": 3, "file": "digests/parts/2026-08-12/p1-3.md", "kind": "digest"},
                {"start": 8, "end": 10, "file": "digests/parts/2026-08-12/p8-10.md", "kind": "digest"},
            ],
        }
    }

    actions = classify_digest_actions(
        [PageRange(1, 3)],
        [_record(start_page=8, end_page=10)],
        markdown_by_file={"digests/2026-08-12.md": _MARKERLESS},
        source_path="Biology/mega.pdf",
        lectures=lectures,
    )

    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


def test_an_entry_the_manifest_could_not_have_written_falls_back_to_the_records():
    lectures = {
        "digests/2026-08-12.md": {
            "digest_sha": "old",
            "parts": [{"start": "1", "end": 3, "file": "x", "kind": "digest"}, "junk"],
        }
    }

    actions = classify_digest_actions(
        [PageRange(1, 3)],
        _multi_run_records(),
        markdown_by_file={"digests/2026-08-12.md": _MARKERLESS},
        source_path="Biology/mega.pdf",
        lectures=lectures,
    )

    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 10)]


# ---- council round 1: one set of records per lecture (C53) ----


def _rec(start: int, end: int, **over) -> dict:
    return asdict(_record(start_page=start, end_page=end, **over))


def test_a_patch_record_joins_the_record_that_holds_its_pages():
    old = _rec(1, 10, source_hash="old", digested_at="2026-01-01T00:00:00+00:00")
    patch = _rec(2, 2, source_hash="new", digested_at="2026-03-01T00:00:00+00:00", model_id="m2")

    merged = merge_lecture_records([old, patch], "digests/2026-08-12.md")

    assert [(r["start_page"], r["end_page"]) for r in merged] == [(1, 10)]
    assert merged[0]["source_hash"] == "new" and merged[0]["model_id"] == "m2"
    # The lecture keeps its place among the class's lectures.
    assert merged[0]["digested_at"] == "2026-01-01T00:00:00+00:00"


def test_records_that_share_a_page_become_one_run_of_all_their_pages():
    records = [_rec(1, 3), _rec(3, 5), _rec(5, 7), _rec(9, 10)]

    merged = merge_lecture_records(records, "digests/2026-08-12.md")

    assert [(r["start_page"], r["end_page"]) for r in merged] == [(1, 7), (9, 10)]


def test_records_that_only_touch_stay_two_runs():
    merged = merge_lecture_records([_rec(1, 3), _rec(4, 6)], "digests/2026-08-12.md")

    assert [(r["start_page"], r["end_page"]) for r in merged] == [(1, 3), (4, 6)]


def test_records_of_another_source_or_another_digest_are_not_merged():
    mine_old, mine_patch = _rec(1, 10), _rec(2, 2)
    other_source = _rec(2, 2, source_path="Biology/other.pdf")
    other_digest = _rec(2, 2, digest_file="digests/2026-08-13.md")

    merged = merge_lecture_records(
        [other_digest, mine_old, other_source, mine_patch], "digests/2026-08-12.md"
    )

    assert merged[:2] == [other_digest, other_source]
    assert [(r["source_path"], r["digest_file"], r["start_page"], r["end_page"]) for r in merged[2:]] == [
        ("Biology/mega.pdf", "digests/2026-08-12.md", 1, 10)
    ]


def test_merging_records_leaves_its_input_alone_and_skips_a_record_it_cannot_read():
    records = [_rec(1, 10), {"digest_file": "digests/2026-08-12.md", "source_path": "Biology/mega.pdf"}, _rec(2, 2)]
    before = [dict(r) for r in records]

    merged = merge_lecture_records(records, "digests/2026-08-12.md")

    assert records == before
    assert len(merged) == 2 and merged[0] == records[1]
