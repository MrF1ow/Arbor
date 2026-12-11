from __future__ import annotations

from dataclasses import dataclass, field, replace
from pathlib import Path


class PrepareError(Exception):
    pass


class SourceChangedDuringPrepare(Exception):
    """The file was replaced while it was being prepared: what this call wrote to the cache is
    the other file's, and was removed (C144). Not a PrepareError: the source is not broken, it
    is left pending for the next Update."""


@dataclass(frozen=True)
class PrepareResult:
    processing_path: str  # "pdf_images" | "pptx_text" | "pptx_images_fallback"
    image_paths: list[Path] = field(default_factory=list)
    text: str | None = None
    detail: dict = field(default_factory=dict)
    # The text of each page of a docx / text pptx, in file order: the same pages
    # page_fingerprints hashes. A window of the file is cut from these.
    page_texts: list[str] | None = None
    # Slides rendered for a thin window of a text deck: a window running past the last
    # rendered page is cut to the pages there are, as a text window is. An image-only
    # source keeps the strict cut.
    clamp_window: bool = False


from arbor_worker.cache import CacheDir
from arbor_worker.settings import WorkerSettings


def _nonspace_len(text: str) -> int:
    return len("".join(text.split()))


def prepare_source(
    source: Path,
    source_type: str,
    source_hash: str,
    cache: CacheDir,
    settings: WorkerSettings,
    *,
    on_warning=None,
    runner=None,
    which=None,
    force_images: bool = False,
    cancel_check=None,
    verify_hash: bool = False,
) -> "PrepareResult":
    """Prepare a source into _arbor_cache/<hash>/, once per hash at a time.

    With verify_hash, `source_hash` is the file's real hash: a file that no longer has it after a
    prepare that wrote the cache raises SourceChangedDuringPrepare, with that cache removed.

    The same file in two classes shares one cache directory, so a second job
    waits for the first, then resumes from its finished cache. While it waits,
    cancel_check is polled and a cancel raises cache.LockCancelled.
    """
    with cache.lock(source_hash, cancel_check):
        before = _cache_snapshot(cache.base / source_hash)
        prep = _prepare_source_locked(
            source,
            source_type,
            source_hash,
            cache,
            settings,
            on_warning=on_warning,
            runner=runner,
            which=which,
            force_images=force_images,
        )
        if (
            verify_hash
            and _cache_snapshot(cache.base / source_hash) != before
            and not _still_hashes_to(
                source, source_hash
            )
        ):
            # What was just written under <hash> is another file's pages with a valid marker:
            # kept, the same file in another class or a later job would read them as its own.
            # Removed under the lock, so no other job sees it; a cache this call only read is
            # left alone (C144).
            _clear_cache_dir(cache.base / source_hash)
            raise SourceChangedDuringPrepare(str(source))
    return _with_page_texts(prep, source)


def _cache_snapshot(d: Path) -> dict[str, tuple[int, int]]:
    """Every file under a hash's cache dir with its size and mtime: whether a prepare wrote."""
    out: dict[str, tuple[int, int]] = {}
    if not d.is_dir():
        return out
    for p in d.rglob("*"):
        if p.is_file() and p.name != ".lock":
            st = p.stat()
            out[str(p.relative_to(d))] = (st.st_size, st.st_mtime_ns)
    return out


def _still_hashes_to(source: Path, source_hash: str) -> bool:
    from arbor_worker.hashing import hash_file

    try:
        return hash_file(source) == source_hash
    except OSError:
        # Gone or unreadable: not "replaced"; the caller says what that means.
        return True


def _clear_cache_dir(d: Path) -> None:
    """Everything under a hash's cache dir but its lock file (held by the caller)."""
    import shutil

    for p in d.iterdir():
        if p.name == ".lock":
            continue
        if p.is_dir() and not p.is_symlink():
            shutil.rmtree(p, ignore_errors=True)
        else:
            p.unlink(missing_ok=True)


def _with_page_texts(prep: "PrepareResult", source: Path) -> "PrepareResult":
    """Attach the per-page text a docx / text pptx window is cut from."""
    if prep.text is None:
        return prep
    if prep.processing_path == "docx_text":
        from arbor_worker.prepare.docx import docx_pages

        return replace(prep, page_texts=docx_pages(prep.text))
    if prep.processing_path == "pptx_text":
        from arbor_worker.prepare.pptx import slide_texts

        return replace(prep, page_texts=slide_texts(source))
    return prep


def _resume_pptx_text(source: Path, extract: Path, settings: WorkerSettings) -> "PrepareResult | None":
    """The deck read from its text, when its text is rich enough; None for a thin deck.

    extract.txt is written only for a deck whose whole text is rich enough, so it, not the
    marker, says the deck reads from text: a thin window of such a deck renders its slides
    and rewrites the marker to pptx_images_fallback, and a later rich window of the same
    deck must still be read from its text. A cache an older app left (images for a partial
    range, no extract.txt) is told apart by the deck's own text, which is cheap to read.
    """
    if extract.is_file():
        text = extract.read_text()
    else:
        from arbor_worker.prepare.pptx import extract_pptx_text

        text = extract_pptx_text(source)
        if _nonspace_len(text) < settings.pptx_min_chars:
            return None
        extract.write_text(text)
    return PrepareResult("pptx_text", text=text, detail={"char_count": _nonspace_len(text)})


def _prepare_source_locked(
    source: Path,
    source_type: str,
    source_hash: str,
    cache: CacheDir,
    settings: WorkerSettings,
    *,
    on_warning=None,
    runner=None,
    which=None,
    force_images: bool = False,
) -> "PrepareResult":
    import shutil as _shutil
    import subprocess as _subprocess

    from arbor_worker.prepare.docx import extract_docx_text
    from arbor_worker.prepare.pdf import render_pdf_to_images
    from arbor_worker.prepare.pptx import (
        convert_pptx_to_pdf,
        extract_pptx_text,
        slide_count,
    )

    runner = runner or _subprocess.run
    which = which or _shutil.which

    out_dir = cache.for_hash(source_hash)
    marker = cache.read_marker(source_hash)

    # Resume from cache if artifacts still exist.
    if marker is not None:
        path = marker.get("processing_path")
        extract = out_dir / "extract.txt"
        if path == "docx_text":
            if extract.is_file():
                return PrepareResult("docx_text", text=extract.read_text(), detail=marker)
        else:
            if source_type == "pptx" and not force_images:
                resumed = _resume_pptx_text(source, extract, settings)
                if resumed is not None:
                    return resumed
            if path != "pptx_text":
                images = sorted(out_dir.glob("page-*.png"))
                if images and source_type == "pptx" and len(images) != slide_count(source):
                    # An older app's render left a hidden slide out of its PDF, so page N
                    # is not slide N: render the deck again rather than read shifted pages.
                    for stale in images:
                        stale.unlink()
                elif images:
                    return PrepareResult(path, image_paths=images, detail=marker)

    if source_type == "pdf":
        images = render_pdf_to_images(source, out_dir, dpi=settings.pdf_render_dpi)
        if on_warning and len(images) > settings.pdf_warn_pages:
            on_warning(f"{source.name}: {len(images)} pages; this may use significant quota")
        cache.write_marker(source_hash, {"processing_path": "pdf_images", "page_count": len(images)})
        return PrepareResult("pdf_images", image_paths=images, detail={"page_count": len(images)})

    if source_type == "pptx":
        if not force_images:
            text = extract_pptx_text(source)
            if _nonspace_len(text) >= settings.pptx_min_chars:
                (out_dir / "extract.txt").write_text(text)
                cache.write_marker(source_hash, {"processing_path": "pptx_text", "char_count": _nonspace_len(text)})
                return PrepareResult("pptx_text", text=text, detail={"char_count": _nonspace_len(text)})
        # Fallback: convert to PDF then render.
        pdf = convert_pptx_to_pdf(source, out_dir, runner=runner, which=which)
        images = render_pdf_to_images(pdf, out_dir, dpi=settings.pdf_render_dpi)
        if on_warning and len(images) > settings.pdf_warn_pages:
            on_warning(f"{source.name}: {len(images)} pages; this may use significant quota")
        cache.write_marker(source_hash, {"processing_path": "pptx_images_fallback", "page_count": len(images)})
        return PrepareResult("pptx_images_fallback", image_paths=images, detail={"page_count": len(images)})

    if source_type == "docx":
        text = extract_docx_text(source)
        if not text.strip():
            raise PrepareError(f"Word document has no extractable text: {source.name}")
        (out_dir / "extract.txt").write_text(text)
        cache.write_marker(source_hash, {"processing_path": "docx_text", "char_count": _nonspace_len(text)})
        return PrepareResult("docx_text", text=text, detail={"char_count": _nonspace_len(text)})

    raise PrepareError(f"Unsupported source type: {source_type}")
