from pathlib import Path

import pytest

from arbor_worker.windowing import clip_images, clip_window


def _imgs(n: int) -> list[Path]:
    return [Path(f"page-{i + 1:05d}.png") for i in range(n)]


def test_clip_from_first_page_returns_all():
    assert clip_images(_imgs(3), 1) == _imgs(3)


def test_clip_drops_leading_pages():
    clipped = clip_images(_imgs(5), 4)
    assert [p.name for p in clipped] == ["page-00004.png", "page-00005.png"]


def test_clip_rejects_zero_or_negative():
    with pytest.raises(ValueError):
        clip_images(_imgs(3), 0)


def test_clip_rejects_window_past_last_page():
    with pytest.raises(ValueError):
        clip_images(_imgs(3), 4)


def test_clip_window_inclusive_end():
    clipped = clip_window(_imgs(5), 2, 4)
    assert [p.name for p in clipped] == ["page-00002.png", "page-00003.png", "page-00004.png"]


def test_clip_window_single_page():
    clipped = clip_window(_imgs(5), 3, 3)
    assert [p.name for p in clipped] == ["page-00003.png"]


def test_clip_window_rejects_end_before_start():
    with pytest.raises(ValueError):
        clip_window(_imgs(5), 4, 2)


def test_clip_window_rejects_end_past_last_page():
    with pytest.raises(ValueError):
        clip_window(_imgs(3), 2, 4)


# --- text windows: a .docx / text .pptx range prompts with its own pages only ---

from arbor_worker.prepare import PrepareResult
from arbor_worker.windowing import clip_text, window_needs_images, window_prep


def test_clip_text_joins_the_pages_of_the_range_with_the_joiner():
    pages = ["p1", "p2", "p3", "p4", "p5"]
    assert clip_text(pages, 4, 5, "\n\n") == "p4\n\np5"
    assert clip_text(pages, 2, 3, "\n") == "p2\np3"


def test_clip_text_skips_blank_pages_like_the_whole_text_does():
    assert clip_text(["a", "", "c"], 1, 3, "\n") == "a\nc"


def test_clip_text_rejects_bad_ranges():
    with pytest.raises(ValueError):
        clip_text(["a", "b"], 0, 1, "\n")
    with pytest.raises(ValueError):
        clip_text(["a", "b"], 2, 1, "\n")


def test_clip_text_clamps_the_end_to_the_pages_the_file_has():
    assert clip_text(["a", "b", "c"], 2, 5, "\n") == "b\nc"
    assert clip_text(["a", "b", "c"], 1, 9, "\n\n") == "a\n\nb\n\nc"


def test_clip_text_rejects_a_window_wholly_past_the_end():
    with pytest.raises(ValueError, match="past the last page"):
        clip_text(["a", "b", "c"], 4, 5, "\n")


def test_window_prep_cuts_a_docx_prep_to_its_pages():
    prep = PrepareResult("docx_text", text="a\n\nb\n\nc", page_texts=["a", "b", "c"])
    assert window_prep(prep, 2, 3).text == "b\n\nc"


def test_window_prep_cuts_a_pptx_text_prep_to_its_slides():
    prep = PrepareResult("pptx_text", text="a1\na2\nb\nc", page_texts=["a1\na2", "b", "c"])
    assert window_prep(prep, 1, 2).text == "a1\na2\nb"


def test_window_prep_keeps_a_text_prep_without_page_texts_whole():
    prep = PrepareResult("pptx_text", text="all of it")
    assert window_prep(prep, 2, 3) is prep


def test_window_prep_whole_file_range_gives_the_whole_text():
    prep = PrepareResult("docx_text", text="a\n\nb\n\nc", page_texts=["a", "b", "c"])
    assert window_prep(prep, 1, 3).text == prep.text


def test_window_prep_cuts_images_as_before():
    prep = PrepareResult("pdf_images", image_paths=_imgs(5))
    assert [p.name for p in window_prep(prep, 4, 5).image_paths] == [
        "page-00004.png",
        "page-00005.png",
    ]


def test_window_prep_clamps_a_text_window_to_a_shortened_file():
    prep = PrepareResult("docx_text", text="a\n\nb\n\nc", page_texts=["a", "b", "c"])
    assert window_prep(prep, 2, 5).text == "b\n\nc"


def test_window_prep_keeps_image_windows_strict_past_the_end():
    prep = PrepareResult("pdf_images", image_paths=_imgs(3))
    with pytest.raises(ValueError):
        window_prep(prep, 2, 5)


def test_window_prep_clamps_the_slides_rendered_for_a_text_deck_to_the_pages_they_have():
    prep = PrepareResult("pptx_images_fallback", image_paths=_imgs(6), clamp_window=True)
    assert [p.name for p in window_prep(prep, 5, 10).image_paths] == [
        "page-00005.png",
        "page-00006.png",
    ]
    assert window_prep(prep, 2, 3).image_paths == _imgs(6)[1:3]


def test_window_prep_rejects_a_clamped_image_window_that_starts_past_the_end():
    prep = PrepareResult("pptx_images_fallback", image_paths=_imgs(6), clamp_window=True)
    with pytest.raises(ValueError, match="start_page 7 is past the last page"):
        window_prep(prep, 7, 10)


def test_window_prep_leaves_a_prep_without_text_or_images_alone():
    prep = PrepareResult("pdf_images")
    assert window_prep(prep, 1, 3) is prep


_SLIDES = ["x" * 300, "", "y" * 5, "z" * 300]


def _slides_prep() -> PrepareResult:
    return PrepareResult("pptx_text", text="\n".join(_SLIDES), page_texts=_SLIDES)


def test_window_needs_images_when_a_pptx_window_has_no_text():
    assert window_needs_images(_slides_prep(), 2, 2, 200)


def test_window_needs_images_when_a_pptx_window_is_below_the_minimum():
    assert window_needs_images(_slides_prep(), 2, 3, 200)


def test_window_does_not_need_images_at_the_minimum_or_above():
    assert not window_needs_images(_slides_prep(), 1, 1, 300)
    assert window_needs_images(_slides_prep(), 1, 1, 301)
    assert not window_needs_images(_slides_prep(), 1, 4, 200)


def test_window_needs_images_counts_non_space_characters():
    prep = PrepareResult("pptx_text", text="a  b\n c", page_texts=["a  b\n c"])
    assert window_needs_images(prep, 1, 1, 4)
    assert not window_needs_images(prep, 1, 1, 3)


def test_window_needs_images_is_false_for_docx_and_image_preps():
    assert not window_needs_images(PrepareResult("docx_text", text="hi", page_texts=["hi"]), 1, 1, 200)
    assert not window_needs_images(PrepareResult("pdf_images", image_paths=_imgs(2)), 1, 2, 200)
    assert not window_needs_images(PrepareResult("pptx_images_fallback", image_paths=_imgs(2)), 1, 2, 200)
