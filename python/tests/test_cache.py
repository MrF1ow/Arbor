from pathlib import Path

from arbor_worker.cache import CacheDir, ensure_gitignored


def test_for_hash_creates_dir(tmp_path: Path):
    c = CacheDir(tmp_path, "_arbor_cache")
    d = c.for_hash("abc123")
    assert d.is_dir()
    assert d == tmp_path / "_arbor_cache" / "abc123"


def test_marker_roundtrip(tmp_path: Path):
    c = CacheDir(tmp_path, "_arbor_cache")
    assert c.read_marker("h") is None
    c.write_marker("h", {"processing_path": "pdf_images", "page_count": 3})
    assert c.read_marker("h") == {"processing_path": "pdf_images", "page_count": 3}


def test_ensure_gitignored_appends_once(tmp_path: Path):
    ensure_gitignored(tmp_path, "_arbor_cache")
    ensure_gitignored(tmp_path, "_arbor_cache")
    content = (tmp_path / ".gitignore").read_text()
    assert content.count("_arbor_cache/") == 1


def test_ensure_gitignored_appends_extra_entries_once(tmp_path: Path):
    extras = [".arbor/progress/", ".arbor/vectors.sqlite"]

    ensure_gitignored(tmp_path, "_arbor_cache", extras)
    ensure_gitignored(tmp_path, "_arbor_cache", extras)

    content = (tmp_path / ".gitignore").read_text()
    assert content.count("_arbor_cache/") == 1
    assert content.count(".arbor/progress/") == 1
    assert content.count(".arbor/vectors.sqlite") == 1


# --- parallel jobs: one prepare or chunk run per hash at a time (plan P1, Q25, Q31) ---

import threading
import time

import pytest

from arbor_worker.prepare import prepare_source
from arbor_worker.settings import default_settings


def _finishes_within(seconds: float, fn) -> object:
    box: dict = {}

    def target() -> None:
        try:
            box["value"] = fn()
        except BaseException as exc:  # surfaced below
            box["error"] = exc

    thread = threading.Thread(target=target, daemon=True)
    thread.start()
    thread.join(seconds)
    assert not thread.is_alive(), "timed out: the cache lock deadlocked"
    if "error" in box:
        raise box["error"]
    return box.get("value")


def test_for_hash_and_write_marker_never_take_the_lock(tmp_path: Path):
    c = CacheDir(tmp_path, "_arbor_cache")

    def inside_the_lock() -> None:
        with c.lock("h"):
            c.for_hash("h")
            c.write_marker("h", {"processing_path": "pdf_images", "page_count": 1})
            assert c.read_marker("h") == {"processing_path": "pdf_images", "page_count": 1}

    _finishes_within(10, inside_the_lock)


def test_first_time_prepare_under_the_cache_lock_completes(tmp_path: Path, make_pdf):
    src = make_pdf(tmp_path / "s.pdf", pages=2)
    c = CacheDir(tmp_path / "root", "_arbor_cache")

    result = _finishes_within(
        30,
        lambda: prepare_source(src, "pdf", "hash1", c, default_settings()),
    )

    assert result.processing_path == "pdf_images" and len(result.image_paths) == 2
    assert c.read_marker("hash1")["page_count"] == 2
    assert (tmp_path / "root" / "_arbor_cache" / "hash1" / ".lock").is_file()


def test_two_concurrent_prepares_of_one_hash_do_not_interleave(
    tmp_path: Path, make_pdf, monkeypatch: pytest.MonkeyPatch
):
    import arbor_worker.prepare.pdf as pdf_mod

    src = make_pdf(tmp_path / "s.pdf", pages=1)
    c = CacheDir(tmp_path / "root", "_arbor_cache")
    real_render = pdf_mod.render_pdf_to_images
    log: list[str] = []

    def slow_render(*args, **kwargs):
        log.append("render start")
        time.sleep(0.4)
        images = real_render(*args, **kwargs)
        log.append("render end")
        return images

    monkeypatch.setattr(pdf_mod, "render_pdf_to_images", slow_render)

    def prepare() -> None:
        prepare_source(src, "pdf", "hash1", c, default_settings())
        log.append("prepared")

    threads = [threading.Thread(target=prepare) for _ in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)

    # The second prepare waited, then found the first one's finished cache: one
    # render only, and nothing started rendering while another render ran.
    assert log == ["render start", "render end", "prepared", "prepared"]


def test_two_concurrent_chunk_runs_of_one_hash_share_the_finished_chunks(tmp_path: Path):
    import io

    from arbor_worker.chunk_generate import chunked_generate
    from arbor_worker.events import EventEmitter
    from arbor_worker.provider.base import ProviderResult

    from test_chunk_generate import SeqProvider, _imgs

    class SlowProvider(SeqProvider):
        def run(self, request):
            self.calls.append(request)
            time.sleep(0.05)
            return ProviderResult(markdown=self._reply(request))

    cache_dir = tmp_path / "cache"
    cache_dir.mkdir()
    images = _imgs(tmp_path, 5)
    provider = SlowProvider()

    def run_once() -> None:
        chunked_generate(
            provider, source_name="source.pdf", image_paths=images, model_id="m",
            cwd=tmp_path, cache_dir=cache_dir, chunk_size=2, concurrency=1,
            emitter=EventEmitter(io.StringIO()), course_dir="Bio/L1",
            cancel_requested=lambda: False,
        )

    threads = [threading.Thread(target=run_once) for _ in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)

    # Run 1: 3 chunks + 1 synthesis. Run 2 (after it): chunks cached, synthesis only.
    assert len(provider.calls) == 5


# --- a job waiting on the cache lock still honours its own cancel (QA F7, plan Q16) ---


def test_a_waiter_gives_up_when_cancelled_and_never_takes_the_lock(tmp_path: Path):
    from arbor_worker.cache import LockCancelled

    c = CacheDir(tmp_path, "_arbor_cache")
    cancelled = threading.Event()

    def waiter() -> str:
        try:
            with c.lock("h", cancel_check=cancelled.is_set):
                return "acquired"
        except LockCancelled:
            return "cancelled"

    with c.lock("h"):  # another job is preparing this file and keeps the lock
        box: dict = {}
        thread = threading.Thread(target=lambda: box.update(result=waiter()), daemon=True)
        thread.start()
        time.sleep(0.3)
        assert thread.is_alive(), "the waiter should be blocked behind the holder"

        cancelled.set()  # the user presses Cancel on the waiting job
        thread.join(10)

        assert not thread.is_alive(), "a cancelled waiter must stop waiting for the lock"
        assert box["result"] == "cancelled"

    # The cancelled waiter left nothing held: the lock is free for the next job.
    def take_and_release() -> None:
        with c.lock("h"):
            pass

    _finishes_within(10, take_and_release)


def test_a_waiter_with_a_cancel_check_takes_the_lock_once_it_frees(tmp_path: Path):
    c = CacheDir(tmp_path, "_arbor_cache")
    box: dict = {}

    def waiter() -> None:
        with c.lock("h", cancel_check=lambda: False):
            box["acquired"] = True

    with c.lock("h"):
        thread = threading.Thread(target=waiter, daemon=True)
        thread.start()
        time.sleep(0.3)
        assert "acquired" not in box  # still waiting behind the holder

    thread.join(10)
    assert box == {"acquired": True}


def test_a_chunk_run_waiting_on_the_lock_stops_when_cancelled(tmp_path: Path):
    import io

    from arbor_worker.cache import lock_dir
    from arbor_worker.chunk_generate import ChunkCancelled, chunked_generate
    from arbor_worker.events import EventEmitter

    from test_chunk_generate import SeqProvider, _imgs

    cache_dir = tmp_path / "cache"
    cache_dir.mkdir()
    images = _imgs(tmp_path, 4)
    provider = SeqProvider()
    cancelled = threading.Event()

    box: dict = {}

    def target() -> None:
        try:
            chunked_generate(
                provider, source_name="source.pdf", image_paths=images, model_id="m",
                cwd=tmp_path, cache_dir=cache_dir, chunk_size=2, concurrency=1,
                emitter=EventEmitter(io.StringIO()), course_dir="Bio/L1",
                cancel_requested=cancelled.is_set,
            )
            box["result"] = "completed"
        except ChunkCancelled:
            box["result"] = "cancelled"

    with lock_dir(cache_dir):  # another job is chunking this window
        thread = threading.Thread(target=target, daemon=True)
        thread.start()
        time.sleep(0.3)
        cancelled.set()
        thread.join(10)

        assert not thread.is_alive(), "a cancelled chunk run must stop waiting for the lock"
        assert box["result"] == "cancelled"
        assert provider.calls == []  # it never reached a provider call
