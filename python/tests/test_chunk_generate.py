import io
import re
from pathlib import Path

import pytest

from arbor_worker.chunk_generate import ChunkCancelled, ChunkedResult, chunked_generate
from arbor_worker.page_markers import PageRange, parse_page_markers
from arbor_worker.errors import ChunkGenerateError, SynthesisError
from arbor_worker.part_notes import validate_part
from arbor_worker.provider.errors import ProviderCancelled
from arbor_worker.events import EventEmitter, parse_lines
from arbor_worker.provider.base import Model, ProviderRequest, ProviderResult

GOOD_MD = (
    "<!-- arbor-pages:1-5 -->\n"
    "# Lecture\n## Overview\nThis overview is definitely long enough to pass.\n"
    "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
    "<!-- /arbor-pages:1-5 -->\n"
)


_WINDOW_RE = re.compile(r"<!-- arbor-pages:(\d+)-(\d+) -->")
_ANY_MARKER_RE = re.compile(r"<!-- /?arbor-pages:\d+-\d+ -->\n?")


def marked_for_prompt(prompt: str, markdown: str) -> str:
    """The reply a well-behaved model gives: the notes inside the block the prompt asks for."""
    start, end = _WINDOW_RE.search(prompt).groups()
    body = _ANY_MARKER_RE.sub("", markdown).strip("\n")
    return f"<!-- arbor-pages:{start}-{end} -->\n{body}\n<!-- /arbor-pages:{start}-{end} -->\n"


class SeqProvider:
    """Returns a fixed markdown; optionally fails on the Nth call (1-based)."""

    name = "seq"

    def __init__(self, markdown=GOOD_MD, fail_on=None, fail_msg="boom"):
        self.markdown = markdown
        self.fail_on = fail_on
        self.fail_msg = fail_msg
        self.calls = []

    def is_available(self):
        return True

    def list_models(self):
        return [Model("m", "M")]

    def run(self, request: ProviderRequest) -> ProviderResult:
        self.calls.append(request)
        if self.fail_on is not None and len(self.calls) == self.fail_on:
            raise RuntimeError(self.fail_msg)
        return ProviderResult(markdown=self._reply(request))

    def _reply(self, request: ProviderRequest) -> str:
        return marked_for_prompt(request.prompt, self.markdown)


def _emitter():
    buf = io.StringIO()
    return EventEmitter(buf), buf


def _imgs(tmp_path, n):
    paths = []
    for i in range(n):
        p = tmp_path / f"page-{i + 1:05d}.png"
        p.write_bytes(b"img")
        paths.append(p)
    return paths


def test_happy_path_synthesizes(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider()
    em, buf = _emitter()

    res = chunked_generate(
        prov,
        source_name="source.pdf",
        image_paths=images,
        model_id="m",
        cwd=tmp_path,
        cache_dir=cache,
        chunk_size=2,
        concurrency=2,
        emitter=em,
        course_dir="Bio/L1",
        cancel_requested=lambda: False,
    )
    assert isinstance(res, ChunkedResult)
    assert res.chunk_count == 3 and res.chunk_size == 2
    assert res.page_ranges == ["1-2", "3-4", "5-5"]
    assert res.markdown.startswith("<!-- arbor-pages:1-5 -->")
    assert "# Lecture" in res.markdown
    # 3 chunk calls + 1 synthesis call
    assert len(prov.calls) == 4
    # synthesis call carried no images
    assert prov.calls[-1].image_paths == []
    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert types.count("chunk_done") == 3
    assert "synthesis_done" in types


def test_chunk_failure_raises_and_preserves_ok(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider(fail_on=1)  # first chunk fails
    em, buf = _emitter()

    with pytest.raises(ChunkGenerateError):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: False,
        )
    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert "chunk_failed" in types
    assert "synthesis_started" not in types


def test_resume_reuses_ok_chunks(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)

    # First run: synthesis fails after all chunks succeed (call 4 fails).
    prov1 = SeqProvider(fail_on=4)
    em1, buf1 = _emitter()
    with pytest.raises(SynthesisError):
        chunked_generate(
            prov1, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em1, course_dir="Bio/L1", cancel_requested=lambda: False,
        )
    assert len(prov1.calls) == 4  # 3 chunks + failed synthesis
    types1 = [e["type"] for e in parse_lines(buf1.getvalue())]
    assert "synthesis_failed" in types1

    # Second run: chunks are cached; only synthesis should be called.
    prov2 = SeqProvider()
    em2, buf2 = _emitter()
    res = chunked_generate(
        prov2, source_name="source.pdf", image_paths=images, model_id="m",
        cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
        emitter=em2, course_dir="Bio/L1", cancel_requested=lambda: False,
    )
    assert res.markdown.startswith("<!-- arbor-pages:1-5 -->")
    assert "# Lecture" in res.markdown
    assert len(prov2.calls) == 1  # synthesis only
    assert prov2.calls[0].image_paths == []


def test_cancel_stops_new_chunks(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 6)  # 3 chunks of 2
    prov = SeqProvider()
    em, buf = _emitter()

    # Cancel immediately: no chunk should be submitted, run stops incomplete.
    with pytest.raises(ChunkCancelled):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: True,
        )
    assert prov.calls == []
    assert "synthesis_started" not in [e["type"] for e in parse_lines(buf.getvalue())]


def test_cancel_before_synthesis(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)

    # Complete all chunks; synthesis fails so digests remain on disk.
    prov1 = SeqProvider(fail_on=4)
    with pytest.raises(SynthesisError):
        chunked_generate(
            prov1, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=_emitter()[0], course_dir="Bio/L1", cancel_requested=lambda: False,
        )

    prov2 = SeqProvider()
    em2, buf2 = _emitter()
    with pytest.raises(ChunkCancelled, match="cancelled or stopped"):
        chunked_generate(
            prov2, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em2, course_dir="Bio/L1", cancel_requested=lambda: True,
        )
    assert prov2.calls == []
    types = [e["type"] for e in parse_lines(buf2.getvalue())]
    assert "synthesis_started" not in types


def test_chunk_failure_preserves_ok_digest_with_concurrency(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider(fail_on=3)  # third call fails (chunk 3 after two parallel ok)
    em, buf = _emitter()

    with pytest.raises(ChunkGenerateError):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=2,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: False,
        )
    assert (cache / "chunk-0001.md").is_file()
    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert "chunk_failed" in types
    assert "synthesis_started" not in types


def test_synthesis_prompt_requires_markers_for_full_window(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider()
    em, _buf = _emitter()

    res = chunked_generate(
        prov,
        source_name="source.pdf",
        image_paths=images,
        model_id="m",
        cwd=tmp_path,
        cache_dir=cache,
        chunk_size=2,
        concurrency=1,
        emitter=em,
        course_dir="Bio/L1",
        cancel_requested=lambda: False,
    )
    synth_prompt = prov.calls[-1].prompt
    assert "<!-- arbor-pages:1-5 -->" in synth_prompt
    assert "<!-- /arbor-pages:1-5 -->" in synth_prompt
    parsed = parse_page_markers(res.markdown)
    assert parsed.status == "ok"
    assert [span.page_range for span in parsed.spans] == [PageRange(1, 5)]


def test_chunk_prompt_requires_markers_for_first_window(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider()
    chunked_generate(
        prov,
        source_name="source.pdf",
        image_paths=images,
        model_id="m",
        cwd=tmp_path,
        cache_dir=cache,
        chunk_size=2,
        concurrency=1,
        emitter=_emitter()[0],
        course_dir="Bio/L1",
        cancel_requested=lambda: False,
    )
    first_prompt = prov.calls[0].prompt
    assert "<!-- arbor-pages:1-2 -->" in first_prompt
    assert "<!-- /arbor-pages:1-2 -->" in first_prompt



def test_chunk_cancelled_is_a_chunk_generate_error():
    assert issubclass(ChunkCancelled, ChunkGenerateError)


def test_chunk_requests_carry_the_cancel_check(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 5)
    prov = SeqProvider()

    def flag():
        return False

    chunked_generate(
        prov, source_name="source.pdf", image_paths=images, model_id="m",
        cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
        emitter=_emitter()[0], course_dir="Bio/L1", cancel_requested=flag,
    )

    assert len(prov.calls) == 4  # 3 chunks + synthesis
    assert all(call.cancel_check is flag for call in prov.calls)


class CancelledOnCall(SeqProvider):
    def __init__(self, cancel_on: int):
        super().__init__()
        self.cancel_on = cancel_on

    def run(self, request):
        self.calls.append(request)
        if len(self.calls) == self.cancel_on:
            raise ProviderCancelled()
        return ProviderResult(markdown=self._reply(request))


def test_cancelled_provider_call_is_not_a_chunk_failure(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 6)  # 3 chunks of 2
    prov = CancelledOnCall(cancel_on=2)
    em, buf = _emitter()

    with pytest.raises(ChunkCancelled):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: False,
        )

    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert "chunk_failed" not in types
    assert types.count("chunk_done") == 1
    assert len(prov.calls) == 2  # chunk 3 was never started
    assert (cache / "chunk-0001.md").is_file()  # the finished chunk stays cached


def test_cancelled_synthesis_call_propagates_unwrapped(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    images = _imgs(tmp_path, 4)  # 2 chunks, then the synthesis call
    prov = CancelledOnCall(cancel_on=3)
    em, buf = _emitter()

    with pytest.raises(ProviderCancelled):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: False,
        )

    assert "synthesis_failed" not in [e["type"] for e in parse_lines(buf.getvalue())]


class UnmarkedChunks(SeqProvider):
    """Writes chunk notes without arbor-pages markers; synthesis still gets them right."""

    def _reply(self, request):
        if "PART of a graduate lecture" in request.prompt:
            return "## Overview\nA chunk note that is long enough but carries no markers at all.\n"
        return super()._reply(request)


class WrongRangeChunks(SeqProvider):
    def _reply(self, request):
        if "PART of a graduate lecture" in request.prompt:
            return (
                "<!-- arbor-pages:1-9 -->\n## Overview\nLong enough chunk note text here.\n"
                "<!-- /arbor-pages:1-9 -->\n"
            )
        return super()._reply(request)


def test_a_chunk_note_without_markers_fails_its_chunk(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    em, buf = _emitter()
    prov = UnmarkedChunks()

    with pytest.raises(ChunkGenerateError, match="markers"):
        chunked_generate(
            prov, source_name="source.pdf", image_paths=_imgs(tmp_path, 4), model_id="m",
            cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=em, course_dir="Bio/L1", cancel_requested=lambda: False,
        )

    types = [e["type"] for e in parse_lines(buf.getvalue())]
    assert "chunk_failed" in types
    assert "synthesis_started" not in types
    assert not (cache / "chunk-0001.md").exists()  # a rejected note is never cached


def test_a_chunk_note_whose_markers_miss_its_range_fails_its_chunk(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    with pytest.raises(ChunkGenerateError, match="1-2"):
        chunked_generate(
            WrongRangeChunks(), source_name="source.pdf", image_paths=_imgs(tmp_path, 4),
            model_id="m", cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
            emitter=_emitter()[0], course_dir="Bio/L1", cancel_requested=lambda: False,
        )


def test_chunk_notes_for_a_later_window_are_checked_against_absolute_pages(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    prov = SeqProvider()
    res = chunked_generate(
        prov, source_name="source.pdf", image_paths=_imgs(tmp_path, 4), model_id="m",
        cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
        emitter=_emitter()[0], course_dir="Bio/L1", cancel_requested=lambda: False,
        page_offset=10,
    )
    assert res.page_ranges == ["11-12", "13-14"]
    assert parse_page_markers(res.markdown).spans[0].page_range == PageRange(11, 14)


def _cached_chunk_run(tmp_path: Path, cache: Path, provider):
    return chunked_generate(
        provider, source_name="source.pdf", image_paths=_imgs(tmp_path, 4), model_id="m",
        cwd=tmp_path, cache_dir=cache, chunk_size=2, concurrency=1,
        emitter=_emitter()[0], course_dir="Bio/L1", cancel_requested=lambda: False,
    )


def _seed_chunk_cache(tmp_path: Path, cache: Path, notes: dict[str, str]):
    """A chunk cache an earlier run left: each chunk id marked ok with the given note."""
    from arbor_worker.chunk_manifest import ChunkManifest
    from arbor_worker.chunking import plan_chunks

    manifest = ChunkManifest.load_or_create(
        cache, plans=plan_chunks(_imgs(tmp_path, 4), 2), chunk_size=2, page_count=4, model_id="m"
    )
    for chunk_id, note in notes.items():
        (cache / f"chunk-{chunk_id}.md").write_text(note)
        manifest.mark_ok(chunk_id, f"chunk-{chunk_id}.md")


def test_a_cached_chunk_note_without_markers_is_run_again_not_reused(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    unmarked = "## Overview\nA note cached before chunk notes had to carry markers, long enough.\n"
    good_second = (
        "<!-- arbor-pages:3-4 -->\n## Overview\nThe cached second chunk is fine and long.\n"
        "<!-- /arbor-pages:3-4 -->\n"
    )
    _seed_chunk_cache(tmp_path, cache, {"0001": unmarked, "0002": good_second})
    prov = SeqProvider()

    res = _cached_chunk_run(tmp_path, cache, prov)

    chunk_calls = [c for c in prov.calls if "PART of a graduate lecture" in c.prompt]
    assert len(chunk_calls) == 1 and "pages 1-2" in chunk_calls[0].prompt  # only the bad one
    assert len(prov.calls) == 2  # that chunk + the synthesis
    validate_part((cache / "chunk-0001.md").read_text(), 1, 2)  # the cache now holds a valid note
    assert "cached second chunk" in prov.calls[-1].prompt  # the good cached note was reused
    assert "Old cached" not in prov.calls[-1].prompt and "cached before chunk notes" not in prov.calls[-1].prompt
    assert parse_page_markers(res.markdown).spans[0].page_range == PageRange(1, 4)


def test_a_cached_chunk_note_with_markers_for_the_wrong_pages_is_run_again(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    wrong = (
        "<!-- arbor-pages:1-9 -->\n## Overview\nA cached note with the wrong marker range.\n"
        "<!-- /arbor-pages:1-9 -->\n"
    )
    _seed_chunk_cache(tmp_path, cache, {"0001": wrong, "0002": wrong.replace("1-9", "3-4")})
    prov = SeqProvider()

    _cached_chunk_run(tmp_path, cache, prov)

    chunk_calls = [c for c in prov.calls if "PART of a graduate lecture" in c.prompt]
    assert [("pages 1-2" in c.prompt) for c in chunk_calls] == [True]


def test_valid_cached_chunk_notes_are_still_reused(tmp_path: Path):
    cache = tmp_path / "cache"
    cache.mkdir()
    note = lambda a, b: (  # noqa: E731
        f"<!-- arbor-pages:{a}-{b} -->\n## Overview\nA good cached note for {a}-{b}, long enough.\n"
        f"<!-- /arbor-pages:{a}-{b} -->\n"
    )
    _seed_chunk_cache(tmp_path, cache, {"0001": note(1, 2), "0002": note(3, 4)})
    prov = SeqProvider()

    _cached_chunk_run(tmp_path, cache, prov)

    assert len(prov.calls) == 1  # synthesis only
