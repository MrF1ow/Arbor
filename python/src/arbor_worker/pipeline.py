from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from functools import cache as memoize
from pathlib import Path

from arbor_worker.alignment import PageRange
from arbor_worker.cache import CacheDir, LockCancelled, ensure_gitignored
from arbor_worker.chunk_generate import ChunkCancelled, chunked_generate
from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.course_synthesis import build_course_index, build_course_toc, synthesize_course
from arbor_worker.digest import validate_digest
from arbor_worker.digest_files import next_digest_path
from arbor_worker.digest_update import (
    apply_digest_action,
    classify_digest_actions,
    provider_windows,
)
from arbor_worker.errors import CourseSynthesisError, PlanError
from arbor_worker.events import EventEmitter
from arbor_worker.gitstate import GitStateError, commit_and_note
from arbor_worker.hashing import hash_file
from arbor_worker.page_fingerprints import fingerprint_source
from arbor_worker.page_markers import PAGE_MARKERS_VERSION
from arbor_worker.page_markers import PageRange as MarkerPageRange
from arbor_worker.planning import (
    SelectedSource,
    apply_selections,
    build_plan,
    drop_already_digested,
    scope_plan,
)
from arbor_worker.prepare import prepare_source, PrepareError, PrepareResult
from arbor_worker.provider.base import CliProvider
from arbor_worker.provider.errors import ProviderCancelled, provider_failure_event_fields
from arbor_worker.settings import WorkerSettings
from arbor_worker.windowing import window_needs_images, window_prep


@dataclass
class SourceOutcome:
    course: str
    source: str
    ok: bool
    stage_failed: str | None = None
    message: str | None = None
    digest_file: str | None = None


@dataclass
class RunResult:
    processed: int
    failed: int
    skipped: int
    commit: str | None
    outcomes: list[SourceOutcome] = field(default_factory=list)


def _cancel_requested(cancel_file: Path | None) -> bool:
    return cancel_file is not None and cancel_file.exists()


def _cancel_check(cancel_file: Path | None) -> Callable[[], bool] | None:
    """What a provider call polls to stop early; None when the run cannot be cancelled."""
    if cancel_file is None:
        return None
    return lambda: _cancel_requested(cancel_file)


def _range_pairs(ranges: list[PageRange]) -> list[list[int]]:
    return [[r.start, r.end] for r in ranges]


def _pages_in(page_range: PageRange) -> set[int]:
    return set(range(page_range.start, page_range.end + 1))


def _merge_fingerprints(
    previous: SourceFingerprintState | None,
    current_fps: list[str],
    page_count: int,
    successful_pages: set[int],
) -> list[str]:
    out = [""] * page_count
    if previous is not None:
        for i, fp in enumerate(previous.page_fingerprints):
            if i < page_count:
                out[i] = fp
    for page in successful_pages:
        idx = page - 1
        if 0 <= idx < len(current_fps):
            out[idx] = current_fps[idx]
    return out


def _write_markdown(path: Path, markdown: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(markdown if markdown.endswith("\n") else markdown + "\n")


class _Cancelled(Exception):
    pass


class _SourceUndo:
    """What one source wrote, so a cancel puts all of it back (plan Q21, Q30).

    Files the source created are deleted, digests it rewrote in place get their
    old bytes back, and the manifest returns to its state before the source.
    """

    def __init__(self, manifest: CourseManifest):
        self._manifest = manifest
        self._snapshot = manifest.snapshot()
        self._created: list[tuple[Path, bool]] = []
        self._rewritten: dict[Path, bytes] = {}

    def write(self, path: Path, markdown: str) -> None:
        if path in self._rewritten or any(path == created for created, _ in self._created):
            pass
        elif path.is_file():
            self._rewritten[path] = path.read_bytes()
        else:
            self._created.append((path, path.parent.is_dir()))
        _write_markdown(path, markdown)

    def rollback(self) -> None:
        for path, data in self._rewritten.items():
            path.write_bytes(data)
        for path, parent_existed in reversed(self._created):
            path.unlink(missing_ok=True)
            if not parent_existed:
                try:
                    path.parent.rmdir()
                except OSError:
                    pass
        self._manifest.restore(self._snapshot)


def _digest_one_source(
    *,
    root: Path,
    sel: SelectedSource,
    provider: CliProvider,
    model_id: str,
    emitter: EventEmitter,
    settings: WorkerSettings,
    cache: CacheDir,
    cancel_file: Path | None,
    manifest: CourseManifest,
    course_abs: Path,
    undo: _SourceUndo,
) -> tuple[list[str], set[int], str]:
    cancel_check = _cancel_check(cancel_file)
    abs_source = root / sel.path
    course_rel = sel.course
    successful_pages: set[int] = set()
    digest_rels: list[str] = []

    emitter.stage(course_dir=course_rel, source=sel.path, stage="prepare", status="start")
    source_hash = hash_file(abs_source)
    try:
        prep: PrepareResult = prepare_source(
            abs_source,
            sel.source_type,
            source_hash,
            cache,
            settings,
            on_warning=lambda m: emitter.warning(course_dir=course_rel, message=m),
            cancel_check=cancel_check,
        )
    except LockCancelled as exc:
        # Cancelled while waiting behind another job on the same file: nothing written.
        raise _Cancelled() from exc

    @memoize
    def render_slides() -> PrepareResult | PrepareError:
        # The deck's slides rendered as images, once per source and only when a window of a
        # text .pptx has too little text to read (see window_needs_images). The render can
        # fail (no LibreOffice, no PDF out of it): the failure is returned, not raised, so it
        # is kept for the source and the caller can still read a window that has text.
        try:
            slides = prepare_source(
                abs_source,
                sel.source_type,
                source_hash,
                cache,
                settings,
                on_warning=lambda m: emitter.warning(course_dir=course_rel, message=m),
                force_images=True,
                cancel_check=cancel_check,
            )
            # A block recorded past the end of a shortened deck is cut to the slides left.
            return replace(slides, clamp_window=True)
        except PrepareError as exc:
            return exc

    text_fallback_warned = False

    def prep_for(windows_needing_images: list[PageRange]) -> PrepareResult:
        """The slide images for thin windows; the windows' own text when they cannot be rendered.

        A thin window with some text is read from that text, with a warning that says why.
        A window with none (a slide that is only a picture) would send the model an empty
        prompt and save a lecture of nothing: that fails the source with the render error.
        """
        nonlocal text_fallback_warned
        rendered = render_slides()
        if isinstance(rendered, PrepareResult):
            return rendered
        failure = rendered
        if any(
            not (window_prep(prep, w.start, w.end).text or "").strip()
            for w in windows_needing_images
        ):
            raise failure
        if not text_fallback_warned:
            text_fallback_warned = True
            emitter.warning(
                course_dir=course_rel,
                message=(
                    f"{abs_source.name}: slides with little text could not be rendered as "
                    f"images ({failure}); they are read from their text"
                ),
            )
        return prep

    emitter.stage(
        course_dir=course_rel, source=sel.path, stage="prepare",
        status="ok", detail=prep.processing_path,
    )

    for page_range in sel.ranges:
        if _cancel_requested(cancel_file):
            raise _Cancelled()
        actions = classify_digest_actions(
            page_range,
            manifest.records(),
            course_dir=course_abs,
            source_path=sel.path,
        )
        for action in actions:
            if _cancel_requested(cancel_file):
                raise _Cancelled()
            emitter.stage(
                course_dir=course_rel,
                source=sel.path,
                stage="generate",
                status="start",
                action=action.kind,
                page_start=action.page_range.start,
                page_end=action.page_range.end,
            )
            existing = None
            digest_abs = None
            if action.digest_file:
                digest_abs = course_abs / action.digest_file
                if digest_abs.is_file():
                    existing = digest_abs.read_text()
            try:
                action_prep = prep
                thin_windows = [
                    w
                    for w in provider_windows(action, existing)
                    if window_needs_images(prep, w.start, w.end, settings.pptx_min_chars)
                ]
                if thin_windows:
                    action_prep = prep_for(thin_windows)
                windowed = None
                if action.kind in ("create", "regenerate") and action_prep.text is None:
                    windowed = window_prep(
                        action_prep, action.page_range.start, action.page_range.end
                    )
                if (
                    windowed is not None
                    and len(windowed.image_paths) > settings.pdf_chunk_threshold_pages
                ):
                    chunked = chunked_generate(
                        provider,
                        source_name=abs_source.name,
                        image_paths=windowed.image_paths,
                        model_id=model_id,
                        cwd=course_abs,
                        cache_dir=cache.for_hash(
                            f"{source_hash}-p{action.page_range.start}-{action.page_range.end}"
                        ),
                        chunk_size=settings.pdf_chunk_size_pages,
                        concurrency=settings.pdf_chunk_concurrency,
                        emitter=emitter,
                        course_dir=course_rel,
                        cancel_requested=lambda: _cancel_requested(cancel_file),
                        page_offset=action.page_range.start - 1,
                        total_pages=sel.page_count,
                    )
                    markdown = chunked.markdown
                    validate_digest(
                        markdown,
                        page_range=MarkerPageRange(
                            action.page_range.start, action.page_range.end
                        ),
                    )
                    generate_mode = "chunked"
                    chunk_count = chunked.chunk_count
                else:
                    markdown = apply_digest_action(
                        action,
                        provider=provider,
                        model_id=model_id,
                        source_name=abs_source.name,
                        prep=action_prep,
                        existing_markdown=existing,
                        cwd=course_abs,
                        cancel_check=cancel_check,
                    )
                    generate_mode = "single"
                    chunk_count = None
            except (ProviderCancelled, ChunkCancelled, LockCancelled) as exc:
                raise _Cancelled() from exc
            except Exception:
                emitter.stage(
                    course_dir=course_rel, source=sel.path,
                    stage="generate", status="fail",
                )
                raise

            if action.kind != "create" and action.digest_file:
                # A lecture someone renamed keeps that title when its digest is rebuilt.
                from arbor_worker.lecture_rename import set_markdown_title, title_override

                renamed = title_override(root, course_rel, action.digest_file)
                if renamed:
                    markdown = set_markdown_title(markdown, renamed)
            now = datetime.now(timezone.utc)
            if action.kind == "create" or digest_abs is None:
                digest_abs = next_digest_path(course_abs, settings.digests_dirname, now)
            undo.write(digest_abs, markdown)
            digest_rel = str(digest_abs.relative_to(course_abs))
            manifest.record(
                DigestRecord(
                    source_path=sel.path,
                    source_hash=source_hash,
                    page_count=sel.page_count,
                    start_page=action.page_range.start,
                    end_page=action.page_range.end,
                    digest_file=digest_rel,
                    model_id=model_id,
                    processing_path=action_prep.processing_path,
                    generate_mode=generate_mode,
                    chunk_count=chunk_count,
                    digested_at=now.isoformat(),
                    page_markers_version=PAGE_MARKERS_VERSION,
                )
            )
            digest_rels.append(digest_rel)
            successful_pages.update(_pages_in(action.page_range))
            emitter.stage(
                course_dir=course_rel, source=sel.path, stage="generate", status="ok",
                action=action.kind, digest=digest_rel,
            )

    return digest_rels, successful_pages, source_hash


def run_update(
    root: Path,
    model_id: str,
    provider: CliProvider,
    emitter: EventEmitter,
    settings: WorkerSettings,
    *,
    selections: dict[str, list[PageRange] | None] | None = None,
    courses: list[str] | None = None,
    cancel_file: Path | None = None,
    commit: bool = True,
) -> RunResult:
    """Digest pending sources.

    ``courses`` limits the run to those classes: only their sources are
    considered and only their owed notebooks are rebuilt, so concurrent jobs on
    different classes never touch each other's files. With ``courses`` and no
    ``selections`` every pending source in those classes is digested. Without
    ``courses`` the whole library is in scope, as before.
    """
    root = Path(root)
    emitter.run_started(root=str(root), model_id=model_id, provider=provider.name)

    plan = build_plan(root, settings)
    if courses:
        plan = scope_plan(plan, courses)
    requested = dict(selections or {})
    remaining, already_digested = drop_already_digested(plan, requested)
    if already_digested:
        emitter.emit("skipped_already_digested", paths=already_digested)
    try:
        # Every requested file already digested: nothing was asked for that still
        # needs doing, which is not the same as "no selection" (= everything).
        selected = [] if requested and not remaining else apply_selections(plan, remaining)
    except PlanError as e:
        emitter.error(message=str(e))
        emitter.run_done(processed=0, failed=0, skipped=0)
        return RunResult(0, 0, 0, None, [])

    selected = [sel for sel in selected if sel.ranges]
    if not selected and not plan.synthesis_pending:
        emitter.nothing_to_process(already_digested=already_digested)
        emitter.run_done(processed=0, failed=0, skipped=0)
        return RunResult(0, 0, 0, None, [])

    cache = CacheDir(root, settings.cache_dir_name)
    outcomes: list[SourceOutcome] = []
    commit_paths: list[Path] = []
    done_courses: list[str] = []
    processed = failed = 0
    skipped = len(plan.pending) - len(selected)
    cancelled = False

    total_sources = len(selected)
    if selected:
        emitter.planned(total=total_sources)

    by_course: dict[str, list[SelectedSource]] = {}
    for sel in selected:
        by_course.setdefault(sel.course, []).append(sel)
    # A course whose notebook a cancel skipped is rebuilt even with no source to digest.
    for course_rel in plan.synthesis_pending:
        by_course.setdefault(course_rel, [])

    source_index = 0
    for course_rel, course_sels in by_course.items():
        if cancelled:
            break
        course_abs = root / course_rel
        manifest = CourseManifest.load(course_abs)
        emitter.course_started(course_dir=course_rel, sources=len(course_sels))
        new_digests: list[str] = []
        digested_sources: list[Path] = []

        for sel in course_sels:
            if _cancel_requested(cancel_file):
                cancelled = True
                emitter.cancelled(after_sources=len(outcomes))
                break
            source_index += 1
            undo = _SourceUndo(manifest)
            emitter.source_started(
                course_dir=course_rel,
                source=sel.path,
                ranges=_range_pairs(sel.ranges),
                index=source_index,
                total=total_sources,
            )
            try:
                digest_rels, successful_pages, source_hash = _digest_one_source(
                    root=root,
                    sel=sel,
                    provider=provider,
                    model_id=model_id,
                    emitter=emitter,
                    settings=settings,
                    cache=cache,
                    cancel_file=cancel_file,
                    manifest=manifest,
                    course_abs=course_abs,
                    undo=undo,
                )
            except _Cancelled:
                undo.rollback()
                cancelled = True
                emitter.cancelled(after_sources=len(outcomes))
                break
            except Exception as e:
                # A failed source leaves nothing behind, like a cancelled one:
                # its files, its manifest records and git all match the failure,
                # so the next Update retries it from the start.
                undo.rollback()
                failed += 1
                emitter.source_failed(
                    course_dir=course_rel,
                    source=sel.path,
                    message=str(e),
                    **provider_failure_event_fields(e),
                )
                outcomes.append(SourceOutcome(course_rel, sel.path, False, "generate", str(e)))
                continue

            if not digest_rels:
                continue

            fp = fingerprint_source(root / sel.path, settings)
            fingerprints = _merge_fingerprints(
                manifest.get_source(sel.path),
                fp.fingerprints,
                sel.page_count,
                successful_pages,
            )
            manifest.set_source(
                sel.path,
                SourceFingerprintState(
                    source_hash=source_hash,
                    page_count=sel.page_count,
                    fingerprint_kind=fp.kind,
                    page_fingerprints=fingerprints,
                    updated_at=datetime.now(timezone.utc).isoformat(),
                ),
            )

            processed += 1
            new_digests.extend(digest_rels)
            digested_sources.append(root / sel.path)
            emitter.source_done(
                course_dir=course_rel, source=sel.path, digest=digest_rels[-1]
            )
            outcomes.append(
                SourceOutcome(course_rel, sel.path, True, digest_file=digest_rels[-1])
            )

        redo_only = not new_digests
        if redo_only and not manifest.synthesis_pending():
            emitter.course_done(course_dir=course_rel, digests=0)
            continue

        if not cancelled and _cancel_requested(cancel_file):
            cancelled = True
            emitter.cancelled(after_sources=len(outcomes))
        if redo_only and cancelled:
            # Nothing new was digested and the notebook is still owed: no change to save.
            emitter.course_done(course_dir=course_rel, digests=0)
            continue

        # A cancelled run never synthesises: the finished digests are saved and
        # committed, and an existing course.md stays as it was (Q23). The manifest
        # records that the notebook is owed, so the next Update builds it.
        synthesis_ok = not cancelled
        course_markdown: str | None = None
        if not cancelled:
            emitter.course_synthesis_started(
                course_dir=course_rel, digest_count=len(manifest.digest_files())
            )
            try:
                digests = manifest.read_digests()
                if len(digests) < 2:
                    course_markdown = build_course_index(course_rel, digests)
                else:
                    course_markdown = synthesize_course(
                        provider,
                        course_name=course_rel,
                        digests=digests,
                        model_id=model_id,
                        cwd=course_abs,
                        cancel_check=_cancel_check(cancel_file),
                    )
            except ProviderCancelled:
                cancelled = True
                synthesis_ok = False
                emitter.cancelled(after_sources=len(outcomes))
            except CourseSynthesisError as e:
                synthesis_ok = False
                emitter.course_synthesis_failed(
                    course_dir=course_rel,
                    code=CourseSynthesisError.code,
                    message=str(e),
                    **provider_failure_event_fields(e),
                )
                course_markdown = build_course_toc(course_rel, manifest.read_digests())
                if redo_only and (course_abs / settings.course_file_name).exists():
                    # Nothing new to list: the old notebook beats a bare digest list.
                    course_markdown = None

        if cancelled:
            manifest.set_synthesis_pending(True)
        elif synthesis_ok:
            manifest.set_synthesis_pending(False)
        if redo_only and course_markdown is None and not synthesis_ok:
            emitter.course_done(course_dir=course_rel, digests=0)
            continue

        manifest.save()
        for digest_rel in new_digests:
            commit_paths.append(Path(course_rel) / digest_rel)
        commit_paths.append(Path(course_rel) / CourseManifest.FILENAME)
        done_courses.append(course_rel)

        course_file = course_abs / settings.course_file_name
        if cancelled:
            course_markdown = (
                None
                if course_file.exists()
                else build_course_toc(course_rel, manifest.read_digests())
            )
        if course_markdown is not None:
            course_file.write_text(
                course_markdown if course_markdown.endswith("\n") else course_markdown + "\n"
            )
            commit_paths.append(Path(course_rel) / settings.course_file_name)
        if synthesis_ok:
            emitter.course_synthesis_done(course_dir=course_rel)

        if settings.delete_sources_after_digest:
            for src_abs in digested_sources:
                try:
                    src_abs.unlink()
                except OSError:
                    continue
                emitter.source_deleted(
                    course_dir=course_rel, source=str(src_abs.relative_to(root))
                )
            commit_paths.append(Path(course_rel))
        else:
            for src_abs in digested_sources:
                if src_abs.is_file():
                    commit_paths.append(src_abs.relative_to(root))

        emitter.course_done(course_dir=course_rel, digests=len(new_digests))

    commit_rev: str | None = None
    if commit_paths:
        if commit:
            from arbor_worker.gitstate import repo_lock
            from arbor_worker.sync import derived_gitignore_extras, maybe_sync_after_commit

            with repo_lock(root):
                ensure_gitignored(
                    root,
                    settings.cache_dir_name,
                    derived_gitignore_extras(settings.cache_dir_name),
                )
            commit_paths.append(Path(".gitignore"))
            message = "digest: " + ", ".join(done_courses)
            try:
                commit_rev = commit_and_note(root, commit_paths, message, emitter)
                emitter.committed(commit=commit_rev, courses=done_courses)
                maybe_sync_after_commit(root, emitter)
            except GitStateError as e:
                emitter.error(message=str(e))
                emitter.run_done(processed=processed, failed=failed, skipped=skipped)
                return RunResult(processed, failed, skipped, None, outcomes)
            if done_courses:
                # The search index is derived data: after a good commit a failure
                # here is a warning, not a failed run.
                try:
                    from arbor_worker.indexer import index_courses

                    index_courses(root, done_courses)
                except Exception as e:
                    emitter.warning(
                        code="index_failed",
                        message=f"Search index not updated: {e}",
                    )
        else:
            # Rust commits what this run wrote (`commit-written`), which also
            # writes .gitignore and the index; this run touches neither.
            rel_paths = [p.as_posix() for p in commit_paths]
            emitter.emit("commit_paths", paths=rel_paths)

    emitter.run_done(processed=processed, failed=failed, skipped=skipped)
    return RunResult(processed, failed, skipped, commit_rev, outcomes)
