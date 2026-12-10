from __future__ import annotations

from dataclasses import replace
from pathlib import Path

from arbor_worker.prepare import PrepareResult

# How a text source joins its pages, as its whole text is joined (extract_docx_text,
# extract_pptx_text), so a window over every page equals the whole text.
_PAGE_JOINERS = {"docx_text": "\n\n", "pptx_text": "\n"}


def clip_window(
    image_paths: list[Path], start_page: int, end_page: int, *, clamp: bool = False
) -> list[Path]:
    """The images of pages start_page..end_page; clamp cuts a window past the last page.

    Like clip_text, a clamped window that starts past the last page is still an error.
    """
    if start_page < 1:
        raise ValueError("start_page must be >= 1")
    if end_page < start_page:
        raise ValueError("end_page must be >= start_page")
    ordered = list(image_paths)
    if clamp:
        if start_page > len(ordered):
            raise ValueError(f"start_page {start_page} is past the last page ({len(ordered)})")
        end_page = min(end_page, len(ordered))
    if end_page > len(ordered):
        raise ValueError(f"end_page {end_page} is past the last page ({len(ordered)})")
    clipped = ordered[start_page - 1 : end_page]
    if not clipped:
        raise ValueError(f"start_page {start_page} is past the last page ({len(ordered)})")
    return clipped


def clip_images(image_paths: list[Path], start_page: int) -> list[Path]:
    if start_page < 1:
        raise ValueError("start_page must be >= 1")
    ordered = list(image_paths)
    if start_page > len(ordered):
        raise ValueError(f"start_page {start_page} is past the last page ({len(ordered)})")
    return clip_window(ordered, start_page, len(ordered))


def clip_text(page_texts: list[str], start_page: int, end_page: int, joiner: str) -> str:
    """The text of pages start_page..end_page (1-based, inclusive), blank pages skipped.

    A window running past the file's last page is cut to the pages it has, so a digest
    recorded for more pages than a shortened file still holds can be rebuilt; a window
    that starts past the end has nothing to read and is an error.
    """
    if start_page < 1:
        raise ValueError("start_page must be >= 1")
    if end_page < start_page:
        raise ValueError("end_page must be >= start_page")
    if start_page > len(page_texts):
        raise ValueError(f"start_page {start_page} is past the last page ({len(page_texts)})")
    return joiner.join(t for t in page_texts[start_page - 1 : end_page] if t.strip())


def window_prep(prep: PrepareResult, start_page: int, end_page: int) -> PrepareResult:
    """The prepared source cut to pages start_page..end_page: images or text, by what it holds."""
    if prep.text is None:
        if not prep.image_paths:
            return prep
        images = clip_window(prep.image_paths, start_page, end_page, clamp=prep.clamp_window)
        return replace(prep, image_paths=images)
    joiner = _PAGE_JOINERS.get(prep.processing_path)
    if prep.page_texts is None or joiner is None:
        return prep
    return replace(prep, text=clip_text(prep.page_texts, start_page, end_page, joiner))


def window_needs_images(
    prep: PrepareResult, start_page: int, end_page: int, min_chars: int
) -> bool:
    """True when a text .pptx window holds fewer than min_chars non-space characters.

    A deck that thin is read from its slide images, and so is a window of one: sending
    the model almost no text would save an empty lecture.
    """
    if prep.processing_path != "pptx_text":
        return False
    text = window_prep(prep, start_page, end_page).text or ""
    return len("".join(text.split())) < min_chars
