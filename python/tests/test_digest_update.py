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


def _three_blocks_each_long_enough_to_be_a_part() -> str:
    return "# Lecture\n" + "\n".join(
        [_marked(1, 3, "One"), _marked(4, 5, "Two"), _marked(6, 10, "Three")]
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
    # P6: the lecture the pages follow is extended, never a second one created beside it.
    assert _kinds(actions) == [("extend", "digests/2026-08-12.md", 11, 20)]


def test_partial_overlap_patches():
    actions = classify_digest_actions(
        PageRange(4, 4),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _coverage_digest()},
    )
    assert _kinds(actions) == [("patch", "digests/2026-08-12.md", 4, 4)]


def test_a_block_the_selection_covers_whole_is_regenerated_on_its_own():
    actions = classify_digest_actions(
        PageRange(4, 5),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _three_blocks_each_long_enough_to_be_a_part()},
    )
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 4, 5)]


def test_blocks_too_short_to_be_parts_are_one_part_so_a_selection_inside_it_patches():
    # The three blocks of `_coverage_digest` are stubs: none can be a part note of its own, and
    # they touch, so the digest is one part over pages 1-10 and a selection can only patch it.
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
    assert _kinds(actions) == [("extend", "digests/2026-08-12.md", 11, 20)]


def test_confirmed_range_extending_past_digest_patches_and_extends():
    actions = classify_digest_actions(
        PageRange(8, 15),
        [_record()],
        markdown_by_file={"digests/2026-08-12.md": _marked(1, 10)},
    )
    assert _kinds(actions) == [
        ("patch", "digests/2026-08-12.md", 8, 10),
        ("extend", "digests/2026-08-12.md", 11, 15),
    ]


def test_classify_reads_digest_from_course_dir(tmp_path: Path):
    course = tmp_path / "Biology"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "2026-08-12.md").write_text(_coverage_digest())
    actions = classify_digest_actions(
        PageRange(4, 4),
        [_record()],
        course_dir=course,
    )
    assert _kinds(actions) == [("patch", "digests/2026-08-12.md", 4, 4)]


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


def test_ranges_around_a_lecture_patch_it_and_extend_it_once_over_both_runs():
    # The old lecture holds 4-7. Pages 1-3 and 8-10 are new: one extend over both runs, not two.
    actions = classify_digest_actions(
        [PageRange(1, 3), PageRange(5, 6), PageRange(8, 10)],
        [_record(start_page=4, end_page=7)],
        markdown_by_file={"digests/2026-08-12.md": _marked(4, 7)},
    )
    assert _kinds(actions) == [
        ("patch", "digests/2026-08-12.md", 5, 6),
        ("extend", "digests/2026-08-12.md", 1, 10),
    ]
    extend = next(a for a in actions if a.kind == "extend")
    assert extend.page_runs == (PageRange(1, 3), PageRange(8, 10))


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
# Long enough to be a part note: what seeding would store (C97).
_LONG_MARKERLESS = (
    "# Lecture\n## Overview\nHand edited notes, long enough to pass.\n"
    "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
)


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


def test_a_markerless_lecture_the_selection_misses_takes_the_new_pages_in_its_one_regenerate():
    actions = classify_digest_actions(
        [PageRange(20, 22)],
        _multi_run_records(),
        markdown_by_file={"digests/2026-08-12.md": _MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    # P6: the pages go onto that lecture, not into a second one. Its text is too short to be
    # stored as a part (C97) and its records leave a gap (C100): no extend, one whole regenerate.
    assert _kinds(actions) == [("regenerate", "digests/2026-08-12.md", 1, 22)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10), PageRange(20, 22))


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


# --- P6: a grown, shortened or edited file updates its one lecture from the stored parts ---

from arbor_worker.digest_update import lecture_coverage  # noqa: E402

LECTURE = "digests/2026-08-12.md"
LECTURE_B = "digests/2026-08-13.md"


def _stored(*ranges: tuple[int, int], stem: str = "2026-08-12", sha: str = "sha") -> dict:
    """A manifest `lectures` entry that lists these part ranges."""
    return {
        "digest_sha": sha,
        "parts": [
            {"start": s, "end": e, "file": f"digests/parts/{stem}/p{s}-{e}.md", "kind": "digest"}
            for s, e in ranges
        ],
    }


def _runs(*ranges: tuple[int, int]) -> list[DigestRecord]:
    return [_record(start_page=s, end_page=e) for s, e in ranges]


def _classify(confirmed, *ranges: tuple[int, int], **kw):
    kw.setdefault("source_path", "Biology/mega.pdf")
    kw.setdefault("lectures", {LECTURE: _stored(*ranges)})
    return classify_digest_actions(confirmed, _runs(*ranges), **kw)


def test_uncovered_pages_extend_the_one_lecture_and_never_create_a_second():
    # The lecture holds 1-3 and 8-10; the selection is the gap between them.
    actions = _classify([PageRange(4, 7)], (1, 3), (8, 10))

    assert _kinds(actions) == [("extend", LECTURE, 4, 7)]


def test_an_edit_and_an_append_give_a_patch_and_an_extend_in_that_order():
    actions = _classify([PageRange(2, 3), PageRange(5, 6)], (1, 4), page_count=6)

    assert _kinds(actions) == [("patch", LECTURE, 2, 3), ("extend", LECTURE, 5, 6)]


def test_a_part_the_selection_covers_whole_is_regenerated_not_patched():
    actions = _classify([PageRange(1, 4)], (1, 4), (8, 10), page_count=10)

    assert _kinds(actions) == [("regenerate", LECTURE, 1, 4)]


def test_gap_pages_of_two_runs_are_one_extend_with_a_run_each():
    actions = _classify([PageRange(4, 5), PageRange(7, 8)], (1, 3), (9, 10))

    assert _kinds(actions) == [("extend", LECTURE, 4, 8)]
    assert actions[0].page_runs == (PageRange(4, 5), PageRange(7, 8))


def test_a_shorter_file_drops_the_parts_wholly_past_its_end():
    actions = _classify([], (1, 3), (4, 6), (7, 9), page_count=6)

    assert _kinds(actions) == [("drop", LECTURE, 7, 9)]
    assert actions[0].page_runs == (PageRange(7, 9),)


def test_a_part_the_new_end_cuts_through_is_regenerated_for_the_pages_it_has_left():
    # The 5-page digest of a file that now has 3 pages must not be patched over its old block.
    actions = _classify([PageRange(1, 3)], (1, 5), page_count=3)

    assert _kinds(actions) == [("regenerate", LECTURE, 1, 3)]


def test_a_shorter_file_with_no_selection_still_cuts_the_part_it_ends_inside():
    actions = _classify([], (1, 3), (4, 9), page_count=6)

    assert _kinds(actions) == [("regenerate", LECTURE, 4, 6)]


def test_a_shifted_file_gives_one_whole_lecture_regenerate():
    actions = _classify([PageRange(5, 5)], (1, 3), (4, 6), page_count=8, shifted=True)

    assert _kinds(actions) == [("regenerate", LECTURE, 1, 8)]
    assert actions[0].page_runs == (PageRange(1, 8),)


def test_a_rebuild_flag_gives_one_whole_file_regenerate_whatever_the_selection_says():
    for confirmed in ([], [PageRange(4, 4)], [PageRange(1, 6)]):
        actions = _classify(confirmed, (1, 3), page_count=6, rebuild=True)
        assert _kinds(actions) == [("regenerate", LECTURE, 1, 6)], confirmed


def test_a_replace_pending_source_gets_no_action():
    assert _classify([PageRange(1, 6)], (1, 3), page_count=6, replace_pending=True) == []
    assert classify_digest_actions([PageRange(1, 6)], [], replace_pending=True) == []


def test_a_source_with_two_old_lectures_extends_the_one_covering_the_highest_page():
    records = [
        _record(start_page=1, end_page=5, digest_file=LECTURE),
        _record(start_page=6, end_page=10, digest_file=LECTURE_B, digested_at="2026-08-13"),
    ]
    lectures = {LECTURE: _stored((1, 5)), LECTURE_B: _stored((6, 10), stem="2026-08-13")}

    actions = classify_digest_actions(
        [PageRange(11, 14)], records, source_path="Biology/mega.pdf", lectures=lectures,
        page_count=14,
    )

    assert _kinds(actions) == [("extend", LECTURE_B, 11, 14)]


def test_a_shifted_source_with_two_old_lectures_rebuilds_each_over_its_own_pages():
    records = [
        _record(start_page=1, end_page=5, digest_file=LECTURE),
        _record(start_page=6, end_page=10, digest_file=LECTURE_B, digested_at="2026-08-13"),
    ]
    lectures = {LECTURE: _stored((1, 5)), LECTURE_B: _stored((6, 10), stem="2026-08-13")}

    actions = classify_digest_actions(
        [PageRange(1, 8)], records, source_path="Biology/mega.pdf", lectures=lectures,
        page_count=8, rebuild=True,
    )

    # Neither lecture gets the whole file: each its own pages, cut to the new page count.
    assert _kinds(actions) == [("regenerate", LECTURE, 1, 5), ("regenerate", LECTURE_B, 6, 8)]


def test_a_markerless_lectures_regenerate_digests_its_stored_runs_never_the_hull():
    actions = classify_digest_actions(
        [PageRange(2, 2)],
        _runs((1, 3), (8, 10)),
        markdown_by_file={LECTURE: _MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    assert _kinds(actions) == [("regenerate", LECTURE, 1, 10)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10))


def test_a_markerless_lecture_also_digests_a_selected_page_between_its_runs():
    actions = classify_digest_actions(
        [PageRange(5, 5)],
        _runs((1, 3), (8, 10)),
        markdown_by_file={LECTURE: _MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    assert actions[0].page_runs == (PageRange(1, 3), PageRange(5, 5), PageRange(8, 10))


def test_a_markerless_lecture_the_selection_misses_is_extended_not_split_in_two():
    actions = classify_digest_actions(
        [PageRange(20, 22)],
        _runs((1, 10)),
        markdown_by_file={LECTURE: _LONG_MARKERLESS},
        source_path="Biology/mega.pdf",
    )

    assert _kinds(actions) == [("extend", LECTURE, 20, 22)]


def test_a_digest_changed_since_digest_sha_is_read_from_its_own_blocks(tmp_path: Path):
    course = tmp_path / "Biology"
    (course / "digests").mkdir(parents=True)
    # An older app extended the lecture and wrote one block over 1-10; the entry still lists
    # the two parts it had.
    (course / LECTURE).write_text(_marked(1, 10))
    entry = _stored((1, 3), (8, 10), sha="not-the-hash-of-the-file")
    records = _runs((1, 10))

    coverage = lecture_coverage(
        LECTURE, records=records, lectures={LECTURE: entry}, course_dir=course
    )

    assert coverage.seed == "reseed"
    assert coverage.parts == (PageRange(1, 10),)
    actions = classify_digest_actions(
        [PageRange(4, 7)], records, course_dir=course, source_path="Biology/mega.pdf",
        lectures={LECTURE: entry},
    )
    assert _kinds(actions) == [("patch", LECTURE, 4, 7)]  # one block 1-10 now: patched, not extended


def test_a_lecture_with_no_entry_is_seeded_from_the_blocks_of_its_digest():
    digest = _marked(1, 3) + "\n" + _marked(4, 5) + "\n" + _marked(6, 10)
    coverage = lecture_coverage(LECTURE, records=_runs((1, 10)), lectures={}, markdown=digest)

    assert coverage.seed == "seed"
    assert coverage.parts == (PageRange(1, 3), PageRange(4, 5), PageRange(6, 10))


_SHORT = "<!-- arbor-pages:6-6 -->\nshort\n<!-- /arbor-pages:6-6 -->\n"


def test_a_lecture_with_a_short_block_touching_the_others_is_seeded_as_one_part_over_all_of_them():
    digest = _marked(1, 5) + _SHORT

    coverage = lecture_coverage(LECTURE, records=_runs((1, 6)), lectures={}, markdown=digest)

    assert (coverage.state, coverage.seed) == ("seeded", "seed")
    assert coverage.parts == (PageRange(1, 6),)


def test_a_lecture_with_a_short_block_beside_a_gap_stays_unseedable():
    digest = _marked(1, 4) + _SHORT  # page 5 is held by no block

    coverage = lecture_coverage(LECTURE, records=_runs((1, 6)), lectures={}, markdown=digest)

    assert coverage.state == "unseedable"
    assert coverage.parts == (PageRange(1, 4), PageRange(6, 6))


def test_a_lecture_with_sound_stored_parts_needs_no_seed():
    coverage = lecture_coverage(
        LECTURE, records=_runs((1, 3), (8, 10)), lectures={LECTURE: _stored((1, 3), (8, 10))},
    )

    assert coverage.seed is None
    assert coverage.parts == (PageRange(1, 3), PageRange(8, 10))


def test_provider_windows_of_an_extend_or_a_run_regenerate_is_each_run():
    extend = DigestAction("extend", PageRange(4, 8), LECTURE, (PageRange(4, 5), PageRange(7, 8)))
    regen = DigestAction("regenerate", PageRange(1, 10), LECTURE, (PageRange(1, 3), PageRange(8, 10)))
    drop = DigestAction("drop", PageRange(7, 9), LECTURE, (PageRange(7, 9),))

    assert provider_windows(extend, None) == [PageRange(4, 5), PageRange(7, 8)]
    assert provider_windows(regen, None) == [PageRange(1, 3), PageRange(8, 10)]
    assert provider_windows(drop, None) == []


# ---- rev 2: a source with more than one lecture (D6, D11, I1, I3; Q97-Q225) ----
#
# These start from the hand-written state of `multi_lecture_fixture.py`: records, digests and
# fingerprints, no part notes.

from multi_lecture_fixture import (  # noqa: E402
    MultiLectureLibrary,
    build_multi_lecture_library,
    marked,
)


def _library(tmp_path: Path, lectures, **kw) -> MultiLectureLibrary:
    return build_multi_lecture_library(tmp_path, lectures, commit=False, **kw)


def _plan(lib: MultiLectureLibrary, confirmed=(), **kw) -> list[DigestAction]:
    kw.setdefault("page_count", lib.page_count)
    kw.setdefault("lectures", lib.manifest().lectures())
    return classify_digest_actions(
        list(confirmed), lib.records(), course_dir=lib.course, source_path=lib.source_rel, **kw
    )


def test_the_fixture_is_records_digests_and_fingerprints_with_no_part_notes(tmp_path: Path):
    lib = _library(tmp_path, [(1, 18), (19, 20)])

    manifest = lib.manifest()
    assert [(r["digest_file"], r["start_page"], r["end_page"]) for r in lib.records()] == [
        (lib.digest_files[0], 1, 18),
        (lib.digest_files[1], 19, 20),
    ]
    assert manifest.lectures() == {} and not (lib.course / "digests" / "parts").exists()
    stored = manifest.get_source(lib.source_rel)
    assert stored is not None and stored.page_count == 20 and all(stored.page_fingerprints)
    assert [(s.page_range.start, s.page_range.end) for s in parse_page_markers(
        (lib.course / lib.digest_files[1]).read_text()).spans] == [(19, 20)]


def test_a_lecture_left_with_no_page_is_kept_and_gets_no_action(tmp_path: Path):
    lib = _library(tmp_path, [(1, 18), (19, 20)])
    lib.cut(18)

    assert _plan(lib) == []


def test_a_kept_lecture_gets_no_action_beside_one_that_is_regenerated_for_a_selection(
    tmp_path: Path,
):
    lib = _library(tmp_path, [(1, 18), (19, 20)])
    lib.cut(18)
    first, _ = lib.digest_files

    # The selection covers the first lecture's one part whole; the second has no page left.
    actions = _plan(lib, [PageRange(1, 18)])

    assert _kinds(actions) == [("regenerate", first, 1, 18)]


@pytest.mark.parametrize("flag", ["rebuild", "shifted"])
def test_a_rebuild_keeps_a_lecture_left_with_no_page_too(tmp_path: Path, flag):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    lib.cut(5)
    first, _ = lib.digest_files

    actions = _plan(lib, [PageRange(1, 5)], **{flag: True})

    assert _kinds(actions) == [("regenerate", first, 1, 5)]


def test_a_one_lecture_source_with_no_digested_page_left_is_not_kept(tmp_path: Path):
    lib = _library(tmp_path, [(6, 10)])
    lib.cut(5)
    (digest,) = lib.digest_files

    # D6 is for a source with more than one lecture: this one's parts all go (and the job then
    # fails the source, as it did), where a kept lecture would get no action.
    assert _kinds(_plan(lib)) == [("drop", digest, 6, 10)]


def test_a_lecture_kept_for_having_no_page_is_read_from_every_block_of_its_digest(tmp_path: Path):
    # A lecture with no parts yet: seeding would store one part per block (Q107, Q153).
    lib = _library(tmp_path, [(1, 5), [(6, 8), (9, 10)]])
    lib.cut(5)

    assert _plan(lib) == []


def test_a_lecture_with_one_block_inside_the_file_is_not_kept(tmp_path: Path):
    lib = _library(tmp_path, [(1, 5), [(3, 4), (9, 10)]])
    lib.cut(6)
    first, second = lib.digest_files

    # Its block 3-4 is in the file: the second lecture is cut like any lecture (D12).
    assert _kinds(_plan(lib)) == [("drop", second, 9, 10)]


def test_new_pages_extend_the_lecture_covering_the_highest_page_among_those_with_a_page_left(
    tmp_path: Path,
):
    lib = _library(tmp_path, [(1, 3), (6, 8)])
    lib.cut(5)
    first, _ = lib.digest_files

    # The second lecture covers page 8 but has no page in a 5-page file: it is never the target.
    actions = _plan(lib, [PageRange(4, 5)])

    assert _kinds(actions) == [("extend", first, 4, 5)]


def test_the_extend_target_is_chosen_before_the_cut_trims_the_lectures(tmp_path: Path):
    # Lecture 1 reaches page 20 of the old file, lecture 2 only page 12; the cut to 14 pages leaves
    # lecture 1 its pages 1-3 alone. The target is the lecture that reached the highest page of
    # the file as it was (the stored coverage), not the one that is highest after the trim.
    lib = _library(tmp_path, [[(1, 3), (18, 20)], (4, 12)])
    lib.cut(14)
    first, second = lib.digest_files

    actions = _plan(lib, [PageRange(13, 14)])

    assert _kinds(actions) == [("drop", first, 18, 20), ("extend", first, 13, 14)]
    assert second not in {a.digest_file for a in actions}


@pytest.mark.parametrize("order", [0, 1])
def test_a_tie_for_the_highest_page_goes_to_the_first_lecture_in_the_manifest(
    tmp_path: Path, order
):
    runs = [[(1, 2), (11, 12)], [(5, 6), (11, 12)]]
    lib = _library(tmp_path, runs[order:] + runs[:order])
    lib.grow(14)
    first, _ = lib.digest_files

    actions = _plan(lib, [PageRange(13, 14)])

    assert _kinds(actions) == [("extend", first, 13, 14)]


def test_pages_before_the_top_lectures_first_run_extend_it_as_a_run_of_their_own(tmp_path: Path):
    lib = _library(tmp_path, [(1, 3), (8, 10)], pages=12)
    _, second = lib.digest_files

    # Pages 4-7 and 11-12 are held by no lecture: one extend of the top one, a run each.
    actions = _plan(lib, [PageRange(4, 7), PageRange(11, 12)])

    assert _kinds(actions) == [("extend", second, 4, 12)]
    assert actions[0].page_runs == (PageRange(4, 7), PageRange(11, 12))


def test_when_every_lecture_is_kept_pages_no_lecture_holds_give_one_create_and_no_other_action(
    tmp_path: Path,
):
    lib = _library(tmp_path, [(6, 8), (9, 10)])
    lib.cut(5)

    actions = _plan(lib, [PageRange(1, 2), PageRange(4, 5)])

    assert _kinds(actions) == [("create", None, 1, 5)]
    assert actions[0].page_runs == (PageRange(1, 2), PageRange(4, 5))


@pytest.mark.parametrize("flag", ["rebuild", "shifted"])
def test_a_rebuild_never_gets_the_create_for_a_source_whose_lectures_are_all_kept(
    tmp_path: Path, flag
):
    lib = _library(tmp_path, [(6, 8), (9, 10)])
    lib.cut(5)

    assert _plan(lib, [PageRange(1, 5)], **{flag: True}) == []


def test_a_one_lecture_source_never_gets_the_create_beside_its_lecture(tmp_path: Path):
    lib = _library(tmp_path, [(6, 10)])
    lib.cut(5)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(1, 5)])

    assert [a.kind for a in actions] == ["drop", "extend"] and {a.digest_file for a in actions} == {digest}


def test_a_regrowth_into_a_kept_lectures_pages_follows_d12(tmp_path: Path):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    lib.cut(5)
    assert _plan(lib) == []
    first, second = lib.digest_files
    lib.grow(6)  # the file reaches the kept lecture's first page again

    actions = _plan(lib)

    # It is no longer kept: its part 6-8 is cut through, so it is digested again for page 6.
    assert _kinds(actions) == [("regenerate", second, 6, 6)]


# -- a lecture whose digest file is gone (D11, Q154, Q157, Q193, Q202, Q213) --


def _gone(lib: MultiLectureLibrary, *indexes: int) -> None:
    for index in indexes:
        (lib.course / lib.digest_files[index]).unlink()


def test_new_pages_after_the_runs_of_a_gone_digest_join_its_one_regenerate(tmp_path: Path):
    lib = _library(tmp_path, [[(1, 3), (8, 10)]])
    _gone(lib, 0)
    lib.grow(12)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(11, 12)])

    # No extend: it has no digest to build from. Its own runs and the new pages, in one action.
    assert _kinds(actions) == [("regenerate", digest, 1, 12)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10), PageRange(11, 12))


def test_new_pages_before_and_between_the_runs_of_a_gone_digest_join_it_too(tmp_path: Path):
    lib = _library(tmp_path, [[(4, 5), (9, 10)]], pages=12)
    _gone(lib, 0)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(1, 2), PageRange(6, 7), PageRange(12, 12)])

    assert _kinds(actions) == [("regenerate", digest, 1, 12)]
    assert actions[0].page_runs == (
        PageRange(1, 2), PageRange(4, 5), PageRange(6, 7), PageRange(9, 10), PageRange(12, 12),
    )


def test_a_gone_digests_regenerate_is_cut_to_the_new_end(tmp_path: Path):
    lib = _library(tmp_path, [[(1, 3), (8, 10)]])
    _gone(lib, 0)
    lib.cut(9)
    (digest,) = lib.digest_files

    actions = _plan(lib)

    assert _kinds(actions) == [("regenerate", digest, 1, 9)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 9))


def test_a_gone_digest_the_job_does_not_reach_is_left_alone(tmp_path: Path):
    lib = _library(tmp_path, [[(1, 3), (8, 10)]])
    _gone(lib, 0)

    assert _plan(lib) == []


def test_a_gone_digests_stored_parts_name_its_pages_before_its_records_do(tmp_path: Path):
    lib = _library(tmp_path, [(1, 10)])
    _gone(lib, 0)
    (digest,) = lib.digest_files
    lectures = {digest: _stored((1, 3), (8, 10), stem=Path(digest).stem)}

    actions = _plan(lib, [PageRange(1, 1)], lectures=lectures)

    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10))


def test_a_lecture_whose_digest_is_gone_beside_one_that_has_its_file_counts_as_deleted(
    tmp_path: Path,
):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    _gone(lib, 1)
    lib.grow(10)
    first, _ = lib.digest_files

    # The gone lecture holds the highest page, but it is no extend target and is not regenerated.
    actions = _plan(lib, [PageRange(9, 10)])

    assert _kinds(actions) == [("extend", first, 9, 10)]


def test_a_gone_lecture_beside_one_with_its_file_is_cut_with_nothing_done_to_it(tmp_path: Path):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    _gone(lib, 1)
    lib.cut(7)

    assert _plan(lib) == []


def test_a_rebuild_gives_the_whole_file_to_the_lecture_that_has_its_digest(tmp_path: Path):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    _gone(lib, 1)
    lib.grow(10)
    first, _ = lib.digest_files

    actions = _plan(lib, [PageRange(1, 10)], rebuild=True)

    assert _kinds(actions) == [("regenerate", first, 1, 10)]
    assert actions[0].page_runs == (PageRange(1, 10),)


def test_a_rebuild_with_no_digest_on_disk_gives_the_whole_file_to_the_first_record(tmp_path: Path):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    _gone(lib, 0, 1)
    first, _ = lib.digest_files

    actions = _plan(lib, [PageRange(1, 8)], rebuild=True)

    assert _kinds(actions) == [("regenerate", first, 1, 8)]


def test_new_pages_with_no_digest_on_disk_join_the_regenerate_of_the_lecture_covering_the_highest_page(
    tmp_path: Path,
):
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    _gone(lib, 0, 1)
    lib.grow(10)
    _, second = lib.digest_files

    actions = _plan(lib, [PageRange(9, 10)])

    # M: the highest page its runs hold decides it, as it does with digests on disk.
    assert _kinds(actions) == [("regenerate", second, 6, 10)]
    assert actions[0].page_runs == (PageRange(6, 8), PageRange(9, 10))


# -- a digest that can't be stored as part notes (D11, Q187, Q194, Q201, Q214, Q217, Q222) --

_SHORT_BLOCK = "<!-- arbor-pages:6-6 -->\nshort\n<!-- /arbor-pages:6-6 -->\n"


def _unseedable(tmp_path: Path, *, extra_lecture: bool = False) -> MultiLectureLibrary:
    """Pages 1-4 hold a real block, page 6 a block too short to be a part, page 5 none."""
    lectures: list = [[(1, 4), (6, 6)]]
    if extra_lecture:
        lectures.append((8, 10))
    lib = _library(tmp_path, lectures)
    (lib.course / lib.digest_files[0]).write_text(marked(1, 4) + _SHORT_BLOCK)
    return lib


def test_an_unseedable_lectures_extend_is_one_whole_regenerate_over_its_records_pages(
    tmp_path: Path,
):
    lib = _unseedable(tmp_path)
    lib.grow(8)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(7, 8)])

    assert _kinds(actions) == [("regenerate", digest, 1, 8)]
    assert actions[0].page_runs == (PageRange(1, 4), PageRange(6, 6), PageRange(7, 8))


def test_an_unseedable_lectures_cut_is_one_whole_regenerate_to_the_new_end(tmp_path: Path):
    lib = _unseedable(tmp_path)
    lib.cut(3)
    (digest,) = lib.digest_files

    actions = _plan(lib)

    assert _kinds(actions) == [("regenerate", digest, 1, 3)]
    assert actions[0].page_runs == (PageRange(1, 3),)


def test_an_unseedable_lectures_patch_rewrites_it_in_place(tmp_path: Path):
    lib = _unseedable(tmp_path)
    (digest,) = lib.digest_files

    assert _kinds(_plan(lib, [PageRange(2, 2)])) == [("patch", digest, 2, 2)]


def test_an_unseedable_lectures_block_the_selection_covers_whole_is_patched_where_it_is(
    tmp_path: Path,
):
    lib = _unseedable(tmp_path)
    (digest,) = lib.digest_files

    # Q222: a regenerate of one block is a patch of it; only an extend or a cut regenerates.
    assert _kinds(_plan(lib, [PageRange(1, 4)])) == [("patch", digest, 1, 4)]


def test_a_patch_in_the_same_job_as_an_extend_is_folded_into_the_one_regenerate(tmp_path: Path):
    lib = _unseedable(tmp_path)
    lib.grow(8)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(2, 2), PageRange(7, 8)])

    assert _kinds(actions) == [("regenerate", digest, 1, 8)]


def test_a_digest_too_short_to_be_a_part_is_unseedable_whatever_its_blocks(tmp_path: Path):
    lib = _library(tmp_path, [(1, 3)])
    (digest,) = lib.digest_files
    (lib.course / digest).write_text("<!-- arbor-pages:1-3 -->\nshort\n<!-- /arbor-pages:1-3 -->\n")
    lib.grow(5)

    coverage = lecture_coverage(
        digest, records=lib.records(), lectures={}, course_dir=lib.course
    )
    actions = _plan(lib, [PageRange(4, 5)])

    assert coverage.state == "unseedable"
    assert _kinds(actions) == [("regenerate", digest, 1, 5)]


def test_an_unseedable_lecture_is_regenerated_whole_beside_a_second_lecture(tmp_path: Path):
    lib = _unseedable(tmp_path, extra_lecture=True)
    first, second = lib.digest_files
    lib.grow(12)

    # The second lecture covers the highest page, so the new pages extend that one; the first is
    # only cut-through free here and gets no action.
    assert _kinds(_plan(lib, [PageRange(11, 12)])) == [("extend", second, 11, 12)]
    # Cut to 7 pages: the first lecture's 6-6 block stays, the second has no page left.
    lib.cut(7)
    assert _plan(lib) == []
    # Cut to 5: the unseedable lecture's block 6-6 goes, so it is regenerated whole over 1-4,
    # and the second lecture, with no page left, is kept.
    lib.cut(5)
    actions = _plan(lib)
    assert _kinds(actions) == [("regenerate", first, 1, 4)]


def test_an_unseedable_lecture_with_no_page_left_is_read_from_its_blocks(tmp_path: Path):
    lib = _unseedable(tmp_path, extra_lecture=True)
    first, second = lib.digest_files
    (lib.course / second).write_text(marked(8, 10))
    lib.cut(5)
    # The first lecture's blocks 1-4 and 6-6: not every one starts past the end, so it isn't kept.
    assert _kinds(_plan(lib)) == [("regenerate", first, 1, 4)]
    lib.cut(3)
    assert _kinds(_plan(lib)) == [("regenerate", first, 1, 3)]


def test_a_digest_that_is_not_utf8_stops_the_plan_naming_the_file_and_never_reads_as_gone(
    tmp_path: Path,
):
    # C94: a hand edit saved as Windows-1252 is not text this module can read. It is neither a
    # lecture whose file is gone nor one with no markers (either would remove or rewrite it): the
    # plan stops and names the file.
    lib = _library(tmp_path, [(1, 5), (6, 8)])
    digest = lib.course / lib.digest_files[0]
    digest.write_bytes(digest.read_bytes() + "\n## Notes\ncafé\n".encode("cp1252"))
    lib.grow(10)

    with pytest.raises(DigestError, match=rf"{lib.digest_files[0]} is not UTF-8.*save it as UTF-8"):
        _plan(lib, [PageRange(9, 10)])


# -- P6 council round 2: when a digest with no usable markers can be stored as a part (C97, C98, C100) --


def _markerless(tmp_path: Path, lectures, text: str, *, index: int = -1, **kw) -> MultiLectureLibrary:
    """A library whose lecture `index` had its digest hand edited into `text` with no markers."""
    lib = _library(tmp_path, lectures, **kw)
    (lib.course / lib.digest_files[index]).write_text(text)
    return lib


@pytest.mark.parametrize("text", ["# My notes\nshort\n", ""], ids=["short", "empty"])
def test_a_markerless_digest_too_short_to_be_a_part_is_regenerated_whole_on_an_extend(
    tmp_path: Path, text: str
):
    lib = _markerless(tmp_path, [(1, 10)], text)
    lib.grow(12)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(11, 12)])

    # Nothing can be stored from it, so there is no digest to extend: its records' pages and the
    # new ones, in one regenerate at its own path (Q194, Q214).
    assert _kinds(actions) == [("regenerate", digest, 1, 12)]
    assert actions[0].page_runs == (PageRange(1, 10), PageRange(11, 12))


def test_a_markerless_digest_too_short_to_be_a_part_is_regenerated_whole_beside_a_second_lecture(
    tmp_path: Path,
):
    lib = _markerless(tmp_path, [(1, 5), (6, 10)], "# My notes\nshort\n")
    lib.grow(12)
    _, second = lib.digest_files

    actions = _plan(lib, [PageRange(11, 12)])

    assert _kinds(actions) == [("regenerate", second, 6, 12)]
    assert actions[0].page_runs == (PageRange(6, 10), PageRange(11, 12))


def test_a_markerless_digest_that_can_be_stored_is_still_extended(tmp_path: Path):
    lib = _markerless(tmp_path, [(1, 10)], _LONG_MARKERLESS)
    lib.grow(12)
    (digest,) = lib.digest_files

    assert _kinds(_plan(lib, [PageRange(11, 12)])) == [("extend", digest, 11, 12)]


def test_a_markerless_digest_whose_records_touch_is_still_stored_over_them_and_extended(
    tmp_path: Path,
):
    lib = _markerless(tmp_path, [[(1, 5), (6, 10)]], _LONG_MARKERLESS)
    lib.grow(12)
    (digest,) = lib.digest_files

    assert _kinds(_plan(lib, [PageRange(11, 12)])) == [("extend", digest, 11, 12)]


def test_a_markerless_lecture_whose_records_leave_a_gap_is_regenerated_over_its_runs_on_an_extend(
    tmp_path: Path,
):
    lib = _markerless(tmp_path, [[(1, 3), (8, 10)]], _LONG_MARKERLESS)
    lib.grow(12)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(11, 12)])

    # Never one part over the hull 1-10, which would hold pages 4-7 nobody digested (C100).
    assert _kinds(actions) == [("regenerate", digest, 1, 12)]
    assert actions[0].page_runs == (PageRange(1, 3), PageRange(8, 10), PageRange(11, 12))


def _gap_beside_a_lecture(tmp_path: Path) -> MultiLectureLibrary:
    """A markerless lecture on 1-5 and 11-15 beside a second one on 6-10, which holds its gap."""
    return _markerless(tmp_path, [[(1, 5), (11, 15)], (6, 10)], _LONG_MARKERLESS, index=0)


def test_a_markerless_lecture_is_left_alone_when_the_selection_is_a_page_another_lecture_holds_in_its_gap(
    tmp_path: Path,
):
    lib = _gap_beside_a_lecture(tmp_path)
    _, second = lib.digest_files

    # C103: page 7 lies in the first lecture's hull but is the second lecture's page.
    assert _kinds(_plan(lib, [PageRange(7, 7)])) == [("patch", second, 7, 7)]


def test_a_markerless_lecture_that_is_regenerated_takes_only_the_selected_pages_no_other_lecture_holds(
    tmp_path: Path,
):
    lib = _gap_beside_a_lecture(tmp_path)
    first, second = lib.digest_files

    # The selection 4-8 touches the first lecture's run 4-5 and the second lecture's pages 6-8.
    actions = _plan(lib, [PageRange(4, 8)])

    assert _kinds(actions) == [("regenerate", first, 1, 15), ("patch", second, 6, 8)]
    assert actions[0].page_runs == (PageRange(1, 5), PageRange(11, 15))  # not 6-8


def test_a_markerless_lecture_takes_a_selected_page_in_its_gap_that_no_lecture_holds(
    tmp_path: Path,
):
    lib = _markerless(tmp_path, [[(1, 5), (11, 15)]], _LONG_MARKERLESS)
    (digest,) = lib.digest_files

    actions = _plan(lib, [PageRange(7, 7)])

    assert _kinds(actions) == [("regenerate", digest, 1, 15)]
    assert actions[0].page_runs == (PageRange(1, 5), PageRange(7, 7), PageRange(11, 15))


def test_a_markerless_lecture_says_whether_it_is_stored_first_or_again_and_whether_it_can_be(
    tmp_path: Path,
):
    lib = _markerless(tmp_path, [[(1, 5), (6, 10)]], _LONG_MARKERLESS)
    (digest,) = lib.digest_files
    entry = _stored((1, 5), (6, 10), stem=Path(digest).stem)

    first = lecture_coverage(digest, records=lib.records(), lectures={}, course_dir=lib.course)
    again = lecture_coverage(
        digest, records=lib.records(), lectures={digest: entry}, course_dir=lib.course
    )
    (lib.course / digest).write_text("short")
    too_short = lecture_coverage(digest, records=lib.records(), lectures={}, course_dir=lib.course)
    (lib.course / digest).unlink()
    gone = lecture_coverage(digest, records=lib.records(), lectures={}, course_dir=lib.course)

    assert (first.state, first.seed, first.seedable) == ("markerless", "seed", True)
    assert (again.state, again.seed, again.seedable) == ("markerless", "reseed", True)
    assert (too_short.state, too_short.seed, too_short.seedable) == ("markerless", "seed", False)
    assert (gone.state, gone.seed, gone.gone) == ("markerless", None, True)


# -- P6 council round 2: a lecture a killed job left half cut (C99) --


def _half_cut(tmp_path: Path, *, cut: int = 12) -> tuple[MultiLectureLibrary, dict]:
    """Two lectures of an 18-page file cut to `cut` pages, after a job that was killed.

    The killed job had already rewritten the first lecture's digest (one block over 1-4, parts
    15-16 gone); its saved entry and records are still the old ones.
    """
    lib = _library(tmp_path, [[(1, 2), (3, 4), (15, 16)], [(5, 6), (7, 8), (17, 18)]])
    first, _ = lib.digest_files
    (lib.course / first).write_text(marked(1, 4))
    lib.cut(cut)
    entry = _stored((1, 2), (3, 4), (15, 16), stem=Path(first).stem, sha="the digest before the cut")
    return lib, {first: entry}


def _interrupted(lib: MultiLectureLibrary, lectures: dict, **kw) -> list[str]:
    from arbor_worker.digest_update import interrupted_lectures, source_lectures

    page_count = lib.page_count
    actions = classify_digest_actions(
        [], lib.records(), course_dir=lib.course, source_path=lib.source_rel, lectures=lectures,
        page_count=page_count,
    )
    coverages = source_lectures(
        lib.records(), course_dir=lib.course, source_path=lib.source_rel, lectures=lectures
    )
    return interrupted_lectures(
        coverages, actions, lib.records(), page_count=page_count, rebuilding=False, **kw
    )


def test_a_lecture_with_a_page_left_whose_entry_and_records_a_killed_cut_left_is_to_be_repaired(
    tmp_path: Path,
):
    lib, lectures = _half_cut(tmp_path)

    # The second lecture's 17-18 is dropped by an action; the first has none: its digest is cut
    # (blocks 1-4) but its entry names 15-16 and its records reach past page 12.
    assert _interrupted(lib, lectures) == [lib.digest_files[0]]


def test_a_lecture_a_job_acts_on_is_not_left_to_the_repair(tmp_path: Path):
    lib, lectures = _half_cut(tmp_path)
    first, _ = lib.digest_files
    (lib.course / first).write_text(marked(1, 4) + marked(15, 16))  # still holds a cut page

    assert _interrupted(lib, lectures) == []  # it has a drop: the action trims it


def test_a_lecture_with_no_entry_whose_digest_a_killed_cut_left_cut_is_to_be_repaired(
    tmp_path: Path,
):
    # C102: a library from before part notes has no entry at all, and the killed job's first
    # seed was never saved either: the cut digest and the records past the file are all it left.
    lib, _ = _half_cut(tmp_path)

    assert _interrupted(lib, {}) == [lib.digest_files[0]]


def test_a_lecture_with_records_inside_the_file_is_left_alone(tmp_path: Path):
    lib, lectures = _half_cut(tmp_path)

    lib.grow(18)
    assert _interrupted(lib, lectures) == []  # every record is inside the file
    assert _interrupted(lib, {}) == []  # with no entry too


def test_a_kept_lecture_is_never_repaired(tmp_path: Path):
    lib, lectures = _half_cut(tmp_path, cut=4)
    first, second = lib.digest_files
    # Its entry is as stale as the first lecture's, and its records reach past the file too.
    lectures[second] = _stored(
        (5, 6), (7, 8), (17, 18), stem=Path(second).stem, sha="the digest before the cut"
    )

    # The second lecture holds pages 5-8 and 17-18 only: no page left, kept as it is (D6).
    assert _interrupted(lib, lectures) == [first]
