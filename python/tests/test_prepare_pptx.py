from pathlib import Path

import pytest

from arbor_worker.cache import CacheDir
from arbor_worker.hashing import hash_file
from arbor_worker.settings import default_settings
from arbor_worker.prepare import prepare_source, PrepareError
from arbor_worker.prepare.pptx import extract_pptx_text


def _prep(source, source_type, tmp_path, *, force_images=False, **overrides):
    settings = default_settings()
    for k, v in overrides.items():
        object.__setattr__(settings, k, v)
    cache = CacheDir(tmp_path, settings.cache_dir_name)
    return prepare_source(
        source, source_type, hash_file(source), cache, settings, force_images=force_images
    )


def test_extract_text_from_pptx(make_pptx, tmp_path: Path):
    src = make_pptx(tmp_path / "s.pptx", ["Mitochondria is the powerhouse", "Cells divide"])
    text = extract_pptx_text(src)
    assert "Mitochondria" in text and "Cells divide" in text


def test_pptx_text_path_when_enough_text(make_pptx, tmp_path: Path):
    body = "The nervous system coordinates body activities. " * 10
    src = make_pptx(tmp_path / "s.pptx", [body])
    res = _prep(src, "pptx", tmp_path)
    assert res.processing_path == "pptx_text"
    assert res.text and "nervous system" in res.text
    assert res.image_paths == []


def test_pptx_force_images_skips_text_path(make_pptx, tmp_path: Path):
    body = "The nervous system coordinates body activities. " * 10
    src = make_pptx(tmp_path / "s.pptx", [body])
    try:
        res = _prep(src, "pptx", tmp_path, force_images=True)
    except PrepareError as e:
        assert "libreoffice" in str(e).lower() or "soffice" in str(e).lower()
        return
    assert res.processing_path != "pptx_text"
    assert res.text is None


def test_pptx_thin_text_triggers_fallback_or_clear_error(make_pptx, tmp_path: Path):
    src = make_pptx(tmp_path / "s.pptx", ["hi"])  # below threshold
    # If soffice is unavailable in CI, prepare must raise a clear PrepareError.
    try:
        res = _prep(src, "pptx", tmp_path, pptx_min_chars=200)
    except PrepareError as e:
        assert "libreoffice" in str(e).lower() or "soffice" in str(e).lower()
        return
    assert res.processing_path == "pptx_images_fallback"
    assert len(res.image_paths) >= 1


def test_pdf_routes_to_images(make_pdf, tmp_path: Path):
    src = make_pdf(tmp_path / "s.pdf", pages=2)
    res = _prep(src, "pdf", tmp_path)
    assert res.processing_path == "pdf_images"
    assert len(res.image_paths) == 2


def test_resume_reuses_cache(make_pdf, tmp_path: Path):
    src = make_pdf(tmp_path / "s.pdf", pages=2)
    r1 = _prep(src, "pdf", tmp_path)
    mtimes = {p: p.stat().st_mtime_ns for p in r1.image_paths}
    r2 = _prep(src, "pdf", tmp_path)
    assert r2.image_paths == r1.image_paths
    # not re-rendered
    assert all(p.stat().st_mtime_ns == mtimes[p] for p in r2.image_paths)


def test_pptx_text_path_gives_one_page_text_per_slide(make_pptx, tmp_path: Path):
    slides = [
        "The nervous system coordinates body activities. " * 4,
        "Mitochondria produce ATP for eukaryotic cells. " * 4,
        "Ribosomes build proteins from messenger RNA. " * 4,
    ]
    src = make_pptx(tmp_path / "s.pptx", slides)
    res = _prep(src, "pptx", tmp_path)
    assert res.processing_path == "pptx_text"
    assert res.page_texts == slides
    assert "\n".join(res.page_texts) == res.text
    # a resume from the cache gives the same slides
    again = _prep(src, "pptx", tmp_path)
    assert again.page_texts == res.page_texts


def _fake_soffice(monkeypatch, make_pdf, pages: int) -> list[Path]:
    converted: list[Path] = []

    def convert(source: Path, out_dir: Path, **kwargs) -> Path:
        converted.append(source)
        return make_pdf(out_dir / (source.stem + ".pdf"), pages=pages)

    monkeypatch.setattr("arbor_worker.prepare.pptx.convert_pptx_to_pdf", convert)
    return converted


def test_a_text_deck_stays_on_text_after_a_forced_render_of_its_slides(
    make_pptx, make_pdf, monkeypatch, tmp_path: Path
):
    slides = [
        "The nervous system coordinates body activities. " * 4,
        "",
        "Ribosomes build proteins from messenger RNA. " * 4,
    ]
    src = make_pptx(tmp_path / "s.pptx", slides)
    converted = _fake_soffice(monkeypatch, make_pdf, pages=3)
    assert _prep(src, "pptx", tmp_path).processing_path == "pptx_text"

    # A thin window renders the slides; that rewrites the cache marker to the image path.
    rendered = _prep(src, "pptx", tmp_path, force_images=True)
    assert rendered.processing_path == "pptx_images_fallback" and len(rendered.image_paths) == 3

    # A later non-forced run of the same bytes still reads the deck from its text ...
    again = _prep(src, "pptx", tmp_path)
    assert again.processing_path == "pptx_text"
    assert again.page_texts == slides and again.image_paths == []
    # ... and a later forced run reuses the cached render.
    assert _prep(src, "pptx", tmp_path, force_images=True).image_paths == rendered.image_paths
    assert len(converted) == 1


def test_a_thin_deck_resumes_from_its_images(make_pptx, make_pdf, monkeypatch, tmp_path: Path):
    src = make_pptx(tmp_path / "s.pptx", ["hi", "", "ok"])
    converted = _fake_soffice(monkeypatch, make_pdf, pages=3)

    first = _prep(src, "pptx", tmp_path)
    again = _prep(src, "pptx", tmp_path)

    assert first.processing_path == again.processing_path == "pptx_images_fallback"
    assert again.image_paths == first.image_paths and again.text is None
    assert len(converted) == 1


def _slide_shows(deck: Path) -> list[str | None]:
    from pptx import Presentation

    return [s._element.get("show") for s in Presentation(str(deck)).slides]


def _hide(deck: Path, *numbers: int) -> None:
    from pptx import Presentation

    prs = Presentation(str(deck))
    for n in numbers:
        prs.slides[n - 1]._element.set("show", "0")
    prs.save(str(deck))


def _recording_runner(make_pdf, pages: int):
    """A stand-in for the soffice process: records what it was asked to convert."""
    seen: list[dict] = []

    def runner(cmd, **kwargs):
        deck = Path(cmd[-1])
        seen.append({"deck": deck, "shows": _slide_shows(deck), "existed": deck.is_file()})
        make_pdf(Path(cmd[cmd.index("--outdir") + 1]) / (deck.stem + ".pdf"), pages=pages)

        class Done:
            returncode = 0
            stderr = ""

        return Done()

    return runner, seen


def test_the_renderer_is_given_every_slide_even_a_hidden_one(
    make_pptx, make_pdf, tmp_path: Path
):
    from arbor_worker.prepare.pptx import convert_pptx_to_pdf

    src = make_pptx(tmp_path / "s.pptx", ["one", "two", "three", "four"])
    _hide(src, 2)
    runner, seen = _recording_runner(make_pdf, pages=4)
    out = tmp_path / "out"
    out.mkdir()

    pdf = convert_pptx_to_pdf(src, out, runner=runner, which=lambda name: "/fake/soffice")

    assert pdf == out / "s.pdf"
    (call,) = seen
    assert call["shows"] == [None, None, None, None]  # LibreOffice would drop a hidden slide
    assert call["deck"] != src
    assert _slide_shows(src) == [None, "0", None, None]  # the user's deck is left as it was
    assert not call["deck"].exists()  # the temporary copy is gone
    assert sorted(p.name for p in out.iterdir()) == ["s.pdf"]


def test_a_deck_with_no_hidden_slide_is_rendered_as_it_is(make_pptx, make_pdf, tmp_path: Path):
    from arbor_worker.prepare.pptx import convert_pptx_to_pdf

    src = make_pptx(tmp_path / "s.pptx", ["one", "two"])
    runner, seen = _recording_runner(make_pdf, pages=2)
    out = tmp_path / "out"
    out.mkdir()

    convert_pptx_to_pdf(src, out, runner=runner, which=lambda name: "/fake/soffice")

    assert [c["deck"] for c in seen] == [src]


def test_a_rich_deck_cached_as_images_without_extract_resumes_from_its_text(
    make_pptx, make_pdf, monkeypatch, tmp_path: Path
):
    slides = [f"Slide {n} covers a subject in enough detail. " * 4 for n in range(1, 4)]
    src = make_pptx(tmp_path / "s.pptx", slides)
    converted = _fake_soffice(monkeypatch, make_pdf, pages=3)
    # An older app rendered the slides for a partial range and never wrote extract.txt.
    rendered = _prep(src, "pptx", tmp_path, force_images=True)
    cache_dir = rendered.image_paths[0].parent
    assert not (cache_dir / "extract.txt").exists()

    res = _prep(src, "pptx", tmp_path)

    assert res.processing_path == "pptx_text"
    assert res.page_texts == slides and res.image_paths == []
    assert (cache_dir / "extract.txt").read_text() == "\n".join(slides)
    # the cached render is still there for a later thin window
    assert _prep(src, "pptx", tmp_path, force_images=True).image_paths == rendered.image_paths
    assert len(converted) == 1


def test_converting_without_libreoffice_raises_the_missing_libreoffice_error(
    make_pptx, tmp_path: Path
):
    from arbor_worker.prepare.pptx import LibreOfficeMissing, convert_pptx_to_pdf

    src = make_pptx(tmp_path / "s.pptx", ["one"])

    with pytest.raises(LibreOfficeMissing, match="soffice"):
        convert_pptx_to_pdf(src, tmp_path, which=lambda name: None)
    assert issubclass(LibreOfficeMissing, PrepareError)


def _set_show(deck: Path, number: int, value: str) -> None:
    from pptx import Presentation

    prs = Presentation(str(deck))
    prs.slides[number - 1]._element.set("show", value)
    prs.save(str(deck))


@pytest.mark.parametrize("value", ["0", "false"])
def test_a_slide_hidden_with_either_false_boolean_is_shown_in_the_render_copy(
    make_pptx, tmp_path: Path, value: str
):
    from arbor_worker.prepare.pptx import _unhidden_copy

    src = make_pptx(tmp_path / "s.pptx", ["one", "two", "three"])
    _set_show(src, 2, value)  # show="0" and show="false" are the same xsd:boolean
    scratch = tmp_path / "scratch"
    scratch.mkdir()

    copy = _unhidden_copy(src, scratch)

    assert copy is not None and _slide_shows(copy) == [None, None, None]
    assert _slide_shows(src) == [None, value, None]  # the user's deck is left as it was


@pytest.mark.parametrize("value", ["1", "true"])
def test_a_slide_shown_with_a_true_boolean_needs_no_copy(make_pptx, tmp_path: Path, value: str):
    from arbor_worker.prepare.pptx import _unhidden_copy

    src = make_pptx(tmp_path / "s.pptx", ["one", "two"])
    _set_show(src, 2, value)

    assert _unhidden_copy(src, tmp_path) is None


@pytest.mark.parametrize("force_images", [False, True])
def test_a_cached_render_with_fewer_pages_than_slides_is_rendered_again(
    make_pptx, make_pdf, monkeypatch, tmp_path: Path, force_images: bool
):
    src = make_pptx(tmp_path / "s.pptx", ["hi", "", "ok", "yo"])  # 4 thin slides
    # An older app's LibreOffice left a hidden slide out of the PDF: 3 pages for 4 slides.
    _fake_soffice(monkeypatch, make_pdf, pages=3)
    shifted = _prep(src, "pptx", tmp_path, force_images=True)
    assert len(shifted.image_paths) == 3
    renders = _fake_soffice(monkeypatch, make_pdf, pages=4)

    res = _prep(src, "pptx", tmp_path, force_images=force_images)

    assert res.processing_path == "pptx_images_fallback" and res.text is None
    assert [p.name for p in res.image_paths] == [f"page-{n:05d}.png" for n in range(1, 5)]
    assert len(renders) == 1
    # The render now has a page per slide, so the next run resumes from it.
    assert _prep(src, "pptx", tmp_path, force_images=force_images).image_paths == res.image_paths
    assert len(renders) == 1


def test_a_stale_pdf_is_not_taken_for_a_new_conversion(make_pptx, make_pdf, tmp_path: Path):
    from arbor_worker.prepare.pptx import convert_pptx_to_pdf

    src = make_pptx(tmp_path / "s.pptx", ["one", "two"])
    out = tmp_path / "out"
    out.mkdir()
    make_pdf(out / "s.pdf", pages=1)  # what an earlier conversion left behind

    def silent_runner(cmd, **kwargs):  # soffice exits 0 and writes nothing
        class Done:
            returncode = 0
            stderr = ""

        return Done()

    with pytest.raises(PrepareError, match="did not produce"):
        convert_pptx_to_pdf(src, out, runner=silent_runner, which=lambda name: "/fake/soffice")
