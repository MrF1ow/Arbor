from pathlib import Path

from arbor_worker.prepare.docx import docx_page_count, extract_docx_text
from arbor_worker.probe import count_pages
from arbor_worker.sources import classify
from tests.docx_helpers import make_docx


def test_classify_docx():
    assert classify(Path("notes.docx")) == "docx"


def test_extract_docx_text(tmp_path: Path):
    src = make_docx(tmp_path / "a.docx", ["Hello world", "Second paragraph"])
    text = extract_docx_text(src)
    assert "Hello world" in text
    assert "Second paragraph" in text


def test_docx_page_count(tmp_path: Path):
    src = make_docx(tmp_path / "a.docx", ["One", "Two", "Three"])
    assert docx_page_count(src) == 3
    assert count_pages(src, "docx") == 3


def test_prepare_docx_gives_one_page_text_per_blank_line_block(tmp_path: Path):
    from arbor_worker.cache import CacheDir
    from arbor_worker.hashing import hash_file
    from arbor_worker.prepare import prepare_source
    from arbor_worker.settings import default_settings

    src = make_docx(tmp_path / "a.docx", ["One", "Two", "Three"])
    settings = default_settings()
    cache = CacheDir(tmp_path, settings.cache_dir_name)
    prep = prepare_source(src, "docx", hash_file(src), cache, settings)
    assert prep.page_texts == ["One", "Two", "Three"]
    assert "\n\n".join(prep.page_texts) == prep.text
    # a resume from the cache gives the same pages
    again = prepare_source(src, "docx", hash_file(src), cache, settings)
    assert again.page_texts == ["One", "Two", "Three"]
