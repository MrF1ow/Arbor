from __future__ import annotations

import hashlib
import os
import re
import subprocess
from collections.abc import Callable
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from functools import cache as memoize
from pathlib import Path

from arbor_worker.alignment import PageRange
from arbor_worker.cache import CacheDir, LockCancelled, ensure_gitignored
from arbor_worker.chunk_generate import ChunkCancelled, chunked_generate
from arbor_worker.chunking import plan_chunks
from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.course_synthesis import build_course_index, build_course_toc, synthesize_course
from arbor_worker.digest import DigestError, validate_digest
from arbor_worker.digest_files import next_digest_path
from arbor_worker.digest_update import (
    DigestAction,
    apply_digest_action,
    classify_digest_actions,
    held_pages,
    interrupted_lectures,
    lecture_coverage,
    live_lectures,
    merge_lecture_records,
    provider_windows,
    source_lectures,
    superseded_lectures,
    supersede_records,
    trim_records,
)
from arbor_worker.errors import ArborError, CourseSynthesisError, PlanError, SynthesisError
from arbor_worker.events import EventEmitter
from arbor_worker.gitstate import GitStateError, commit_and_note, git_command, repo_lock
from arbor_worker.hashing import hash_file
from arbor_worker.page_fingerprints import fingerprint_source
from arbor_worker.page_markers import PAGE_MARKERS_VERSION
from arbor_worker.page_markers import PageRange as MarkerPageRange
from arbor_worker.part_notes import (
    PARTS_ROOT,
    PartError,
    StagedParts,
    build_digest,
    part_folder,
)
from arbor_worker.planning import (
    SelectedSource,
    apply_selections,
    build_plan,
    drop_already_digested,
    git_stdout,
    held_back_paths,
    owed_paths,
    scope_plan,
)
from arbor_worker.prepare import (
    PrepareError,
    PrepareResult,
    SourceChangedDuringPrepare,
    prepare_source,
)
from arbor_worker.provider.base import CliProvider
from arbor_worker.provider.errors import ProviderCancelled, provider_failure_event_fields
from arbor_worker.settings import WorkerSettings
from arbor_worker.skills.flashcards import carry_thorough_markers
from arbor_worker.source_flags import clear_flag, read_flags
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


class _SourceChanged(Exception):
    """The file is no longer the one the job planned and digests (C126, C135): the source is left
    as it was, pending, for the next plan to classify what is there now."""


def _is_the_planned_file(sel: SelectedSource, file_hash: str) -> bool:
    """Whether a file with this hash is the one the plan classified (`SelectedSource.source_hash`).
    A selection built without a hash has nothing to compare."""
    return not sel.source_hash or file_hash == sel.source_hash


def _changed_since_planned(root: Path, sel: SelectedSource) -> bool:
    """Whether the file is no longer the one the plan classified.

    A file that can't be read is not "changed": digesting it reports that, as it always did.
    """
    try:
        return not _is_the_planned_file(sel, hash_file(root / sel.path))
    except OSError:
        return False


def _replaced_since_digest(path: Path, digested_hash: str) -> bool:
    """Whether the file at `path` is no longer the one that was digested (its hash is not the one
    recorded for the source). A file that is gone or can't be read is not "replaced": the code
    that deletes or commits it says what that means."""
    try:
        return hash_file(path) != digested_hash
    except OSError:
        return False


def _changed_since_job(root: Path, rel: Path, guards: dict[Path, str | None]) -> bool:
    """Whether a path the job commits is no longer what the job left there: a source whose hash
    differs from the one it was digested (or kept) as, or a deleted source that is back. Paths
    with no guard (lectures, manifests) are the job's own and never count as changed."""
    if rel not in guards:
        return False
    expected = guards[rel]
    if expected is None:
        return os.path.lexists(root / rel)
    return _replaced_since_digest(root / rel, expected)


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


def _forget_unheld_pages(manifest: CourseManifest, source_path: str) -> None:
    """Clear the stored fingerprint of each page that no lecture of the source holds.

    A lecture removed beside one that has its digest file counts as deleted (Q161, Q173), so its
    pages are held by no lecture: they must read as pages nobody digested, offered again by the
    next review (Q114), and never as digested pages a later cut or edit is compared with (Q198).
    """
    stored = manifest.get_source(source_path)
    if stored is None:
        return
    held = held_pages(manifest.records(), source_path)
    fingerprints = [
        fp if page in held else "" for page, fp in enumerate(stored.page_fingerprints, start=1)
    ]
    if fingerprints != stored.page_fingerprints:
        manifest.set_source(source_path, replace(stored, page_fingerprints=fingerprints))


def _write_markdown(path: Path, markdown: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(markdown if markdown.endswith("\n") else markdown + "\n")


class _Cancelled(Exception):
    pass


class _SourceUndo:
    """What one source wrote, so a cancel puts all of it back (plan Q21, Q30).

    Files the source created are deleted, digests it rewrote in place get their
    old bytes back, and the manifest returns to its state before the source.

    A lecture's part notes go back too. The source's manifest is unsaved until the whole source
    has succeeded, so the order matters (see part_notes): every lecture the source touched
    `rollback()`s its parts and entry first, the last step first, and only then do the old digest
    bytes go back. A crash between leaves a digest that doesn't match the saved entry's
    `digest_sha`, which the next run reseeds from, rather than old parts under a new entry.
    """

    def __init__(self, manifest: CourseManifest):
        self._manifest = manifest
        self._snapshot = manifest.snapshot()
        self._created: list[tuple[Path, bool]] = []
        self._rewritten: dict[Path, bytes] = {}
        self._staged: list[StagedParts] = []
        self._new_dirs: list[Path] = []

    def write(self, path: Path, markdown: str) -> None:
        if path in self._rewritten or any(path == created for created, _ in self._created):
            pass
        elif path.is_file():
            self._rewritten[path] = path.read_bytes()
        else:
            self._created.append((path, path.parent.is_dir()))
        _write_markdown(path, markdown)

    def previous_bytes(self, path: Path) -> bytes | None:
        """What a file this source rewrote held before; None for one it created or never wrote."""
        return self._rewritten.get(path)

    def guard_dirs(self, *folders: Path) -> None:
        """Folders that don't exist yet: removed again, if empty, when the source is undone."""
        self._new_dirs.extend(f for f in folders if not f.exists())

    def track(self, staged: StagedParts) -> None:
        """A lecture's staged parts, undone with the source whether or not they were committed."""
        self._staged.append(staged)

    def rollback(self) -> list[str]:
        """Put everything back. Returns what could not be undone; the rest is undone anyway."""
        problems: list[str] = []
        for staged in reversed(self._staged):
            try:
                staged.rollback()
            except PartError as exc:
                problems.append(str(exc))
        if problems:
            # A part note that couldn't be put back would sit under the old entry once the old
            # digest is back, and the next build would use it unnoticed (the mix part_notes
            # forbids). Leaving the rewritten digest in place makes it differ from the old
            # entry's `digest_sha`, so the next run reseeds that lecture from it instead.
            problems.append("The rewritten digest was left in place; its lecture is rebuilt next run.")
        else:
            for path, data in self._rewritten.items():
                path.write_bytes(data)
        for path, parent_existed in reversed(self._created):
            path.unlink(missing_ok=True)
            if not parent_existed:
                try:
                    path.parent.rmdir()
                except OSError:
                    pass
        for folder in reversed(self._new_dirs):
            try:
                folder.rmdir()
            except OSError:
                pass
        self._manifest.restore(self._snapshot)
        return problems


@dataclass(frozen=True)
class _Generated:
    """One page run, digested."""

    markdown: str
    mode: str  # "single" or "chunked"
    chunk_count: int | None
    processing_path: str
    # A chunked run: the chunk notes, (first page, last page, notes), in page order.
    chunk_notes: tuple[tuple[int, int, str], ...] = ()


@dataclass
class _SourceWork:
    """What digesting one source produced, for the caller to save and commit."""

    source_hash: str
    digest_rels: list[str] = field(default_factory=list)
    successful_pages: set[int] = field(default_factory=set)
    # Lectures whose parts are committed in memory: `finish()` each once the manifest is saved.
    staged: list[StagedParts] = field(default_factory=list)
    # Part files written or dropped, relative to the class folder, for the job's git commit.
    part_paths: list[str] = field(default_factory=list)
    # The file was cut and no lecture holds a page past its new end: nothing to digest or drop,
    # so the shorter file is only stamped on the source (Q87) and the caller saves that.
    settled: bool = False
    # Lectures this job rewrote in place (the file grew, was edited, cut or shifted by an insert,
    # or was rebuilt by Keep progress or Update on a `different` file), except a `different`
    # file digested with no `rebuild` flag: the sha256 of each digest before the job -> after it.
    # Thorough items made for the lecture are still its own, so their markers move to the new
    # hash (D4, Outcome 2).
    regrown: dict[str, str] = field(default_factory=dict)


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
) -> _SourceWork:
    """Digest one source into its lecture(s): the manifest and the files are written, not saved.

    A source with no lecture gets one (a `create` over all its selected page runs); a lecture it
    already has is patched or regenerated in place. Every lecture's part notes are staged with
    the job's one `manifest` and committed here; the caller saves the manifest and then calls
    `finish()` on `staged`.
    """
    from arbor_worker.lecture_rename import set_markdown_title, title_override

    cancel_check = _cancel_check(cancel_file)
    abs_source = root / sel.path
    course_rel = sel.course
    work = _SourceWork(source_hash=hash_file(abs_source))
    source_hash = work.source_hash
    # The hash the job digests and records must be the planned one: a file replaced between the
    # turn's check and this hash is not the file the ranges were chosen for (C135).
    if not _is_the_planned_file(sel, source_hash):
        raise _SourceChanged()

    rebuilding = sel.rebuild or sel.shifted
    # The lectures the job acts on are counted by digest files on disk (Q161).
    coverages = source_lectures(
        manifest.records(),
        course_dir=course_abs,
        source_path=sel.path,
        lectures=manifest.lectures(),
    )

    def remove_lecture(digest_rel: str) -> None:
        """A lecture whose digest file is gone beside one that has it: its records, its entry and
        its part files go with this job's commit (D6, Q161, Q173, Q180), and the pages only it
        held are pages no lecture holds. Outside a rebuild nothing is shown (the user deleted the
        file); a rebuild says how many parts it discards (I3, Q36)."""
        staged = StagedParts(course_abs, digest_rel, manifest)
        undo.track(staged)
        had = len(staged.parts())
        staged.drop_parts([PageRange(1, 10**9)])
        if rebuilding and had:
            emitter.parts_dropped(course_dir=course_rel, digest_file=digest_rel, count=had)
        work.part_paths.extend(staged.commit(manifest, ""))
        work.staged.append(staged)
        manifest.data["records"] = [
            r
            for r in manifest.records()
            if not (r.get("source_path") == sel.path and r.get("digest_file") == digest_rel)
        ]
        _forget_unheld_pages(manifest, sel.path)

    actions = classify_digest_actions(
        sel.ranges,
        manifest.records(),
        course_dir=course_abs,
        source_path=sel.path,
        lectures=manifest.lectures(),
        page_count=sel.page_count,
        shifted=sel.shifted,
        rebuild=sel.rebuild,
        replace_pending=sel.replace_pending,
    )
    # Lectures a killed job left half cut, which no action reaches: stored again and their
    # records cut to the file, after the actions (C99).
    repairs = (
        []
        if sel.replace_pending
        else interrupted_lectures(
            coverages,
            actions,
            [r for r in manifest.records() if r.get("source_path") == sel.path],
            page_count=sel.page_count,
            rebuilding=rebuilding,
        )
    )
    if not actions and not repairs and not sel.replace_pending:  # held back by Replace: never stamped
        # A delete-only plan (a cut) that leaves every part where it is: pages nobody digested
        # went. There is nothing to digest or drop, so the file is not rendered and no provider
        # is called; the shorter file is stamped on the source's latest record, as for a job
        # that only drops parts, and the source is current (Q87). A rebuild still removes the
        # lectures whose digest file is gone, in its commit (I1, Q173): the flag it clears has done
        # its work, and the pages those lectures held are offered again. A plain cut leaves them
        # for the next job that acts on the source (Q180).
        if rebuilding:
            for gone in superseded_lectures(coverages, rebuilding=True):
                remove_lecture(gone)
        manifest.stamp_latest(sel.path, source_hash, sel.page_count)
        work.settled = True
        return work

    emitter.stage(course_dir=course_rel, source=sel.path, stage="prepare", status="start")
    try:
        prep: PrepareResult = prepare_source(
            abs_source,
            sel.source_type,
            source_hash,
            cache,
            settings,
            on_warning=lambda m: emitter.warning(course_dir=course_rel, message=m),
            cancel_check=cancel_check,
            verify_hash=True,
        )
    except LockCancelled as exc:
        # Cancelled while waiting behind another job on the same file: nothing written.
        raise _Cancelled() from exc
    except SourceChangedDuringPrepare as exc:
        # Replaced while its pages were rendered: what was cached of it is already gone (C144).
        raise _SourceChanged() from exc
    if hash_file(abs_source) != source_hash:
        # The pages were rendered from a file that is no longer the one checked: nothing has been
        # written to a lecture or the manifest yet, and no page has gone to the model (C135).
        raise _SourceChanged()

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
                verify_hash=True,
            )
            # A block recorded past the end of a shortened deck is cut to the slides left.
            return replace(slides, clamp_window=True)
        except SourceChangedDuringPrepare as exc:
            raise _SourceChanged() from exc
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

    def generate(action: DigestAction, existing: str | None) -> _Generated:
        """Digest one page run (one provider call, or chunked) or patch one block."""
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
            windowed = window_prep(action_prep, action.page_range.start, action.page_range.end)
        if windowed is not None and len(windowed.image_paths) > settings.pdf_chunk_threshold_pages:
            chunk_cache = cache.for_hash(
                f"{source_hash}-p{action.page_range.start}-{action.page_range.end}"
            )
            chunked = chunked_generate(
                provider,
                source_name=abs_source.name,
                image_paths=windowed.image_paths,
                model_id=model_id,
                cwd=course_abs,
                cache_dir=chunk_cache,
                chunk_size=settings.pdf_chunk_size_pages,
                concurrency=settings.pdf_chunk_concurrency,
                emitter=emitter,
                course_dir=course_rel,
                cancel_requested=lambda: _cancel_requested(cancel_file),
                page_offset=action.page_range.start - 1,
                total_pages=sel.page_count,
            )
            validate_digest(
                chunked.markdown,
                page_range=MarkerPageRange(action.page_range.start, action.page_range.end),
            )
            # The chunk notes the run just stored are the lecture's part notes (D13).
            notes = tuple(
                (
                    plan.page_start,
                    plan.page_end,
                    (chunk_cache / f"chunk-{plan.chunk_id}.md").read_text(),
                )
                for plan in plan_chunks(
                    windowed.image_paths,
                    settings.pdf_chunk_size_pages,
                    page_offset=action.page_range.start - 1,
                )
            )
            return _Generated(
                chunked.markdown, "chunked", chunked.chunk_count,
                action_prep.processing_path, notes,
            )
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
        return _Generated(markdown, "single", None, action_prep.processing_path)

    def build(parts) -> str:
        """The lecture's digest from its parts: a lone digest part is the digest, else one synthesis."""
        synthesises = not (len(parts) == 1 and parts[0].kind == "digest")
        if synthesises:
            emitter.synthesis_started(
                course_dir=course_rel, chunk_count=len(parts), part_count=len(parts)
            )
        try:
            markdown = build_digest(
                parts,
                provider=provider,
                model_id=model_id,
                source_name=abs_source.name,
                cwd=course_abs,
                cancel_check=cancel_check,
            )
        except ProviderCancelled:
            raise
        except Exception as e:
            if not synthesises:
                raise
            emitter.synthesis_failed(
                course_dir=course_rel,
                code=SynthesisError.code,
                message=str(e),
                **provider_failure_event_fields(e),
            )
            raise SynthesisError(f"Synthesis failed: {e}") from e
        if synthesises:
            emitter.synthesis_done(course_dir=course_rel)
        return markdown

    def record(run: PageRange, digest_rel: str, gen: _Generated, now: datetime) -> None:
        manifest.record(
            DigestRecord(
                source_path=sel.path,
                source_hash=source_hash,
                page_count=sel.page_count,
                start_page=run.start,
                end_page=run.end,
                digest_file=digest_rel,
                model_id=model_id,
                processing_path=gen.processing_path,
                generate_mode=gen.mode,
                chunk_count=gen.chunk_count,
                digested_at=now.isoformat(),
                page_markers_version=PAGE_MARKERS_VERSION,
            )
        )

    def with_title(markdown: str, digest_rel: str) -> str:
        # A lecture someone renamed keeps that title whenever its digest is written (D15).
        renamed = title_override(root, course_rel, digest_rel)
        return set_markdown_title(markdown, renamed) if renamed else markdown

    def commit_lecture(staged: StagedParts, digest_abs: Path) -> None:
        # The digest is written (title and all) before this: the hash must be of the final file.
        work.part_paths.extend(staged.commit(manifest, hash_file(digest_abs)))
        work.staged.append(staged)

    def stage_run(staged: StagedParts, run: PageRange, gen: _Generated) -> None:
        """A digested page run as the lecture's part notes: its chunk notes, or one digest part."""
        if gen.chunk_notes:
            for start, end, note in gen.chunk_notes:
                staged.write_part(start, end, "chunk", note)
        else:
            staged.write_part(run.start, run.end, "digest", gen.markdown)

    def act(staged: StagedParts, digest_rel: str, action: DigestAction) -> list[tuple[PageRange, _Generated]]:
        """Run one action on the lecture's staged parts (and its records); the runs it digested."""
        digested: list[tuple[PageRange, _Generated]] = []
        if action.kind == "drop":
            staged.drop_parts(action.page_runs)
            emitter.parts_dropped(
                course_dir=course_rel, digest_file=digest_rel, count=len(action.page_runs)
            )
            return digested
        if action.kind == "patch":
            part = next(
                (p for p in staged.parts() if p.start <= action.page_range.end and action.page_range.start <= p.end),
                None,
            )
            if part is None:
                raise PartError(f"No part note of {digest_rel} holds pages {action.page_range.start}-{action.page_range.end}")
            gen = generate(action, part.markdown)
            staged.write_part(part.start, part.end, part.kind, gen.markdown)
            record(action.page_range, digest_rel, gen, datetime.now(timezone.utc))
            work.successful_pages.update(_pages_in(action.page_range))
            return digested
        if action.kind == "regenerate":
            # Every part the pages touch goes (a part the new end cuts through too), and each
            # run is digested afresh. A run is one provider call, or chunked (Q85).
            for part in staged.parts():
                if any(part.start <= run.end and run.start <= part.end for run in action.page_runs):
                    staged.drop_parts([PageRange(part.start, part.end)])
            for run in action.page_runs:
                manifest.data["records"] = supersede_records(manifest.records(), digest_rel, run)
        for run in action.page_runs:
            if _cancel_requested(cancel_file):
                raise _Cancelled()
            gen = generate(DigestAction("create", run), None)
            stage_run(staged, run, gen)
            digested.append((run, gen))
            record(run, digest_rel, gen, datetime.now(timezone.utc))
            work.successful_pages.update(_pages_in(run))
        return digested

    def run_actions(
        digest_rel: str, actions: list[DigestAction], run: Callable[[DigestAction], object]
    ) -> None:
        """Each action of a lecture with its stage events, a cancel or a failure ending the source."""
        for action in actions:
            if _cancel_requested(cancel_file):
                raise _Cancelled()
            emitter.stage(
                course_dir=course_rel, source=sel.path, stage="generate", status="start",
                action=action.kind, page_start=action.page_range.start, page_end=action.page_range.end,
            )
            try:
                run(action)
            except (ProviderCancelled, ChunkCancelled, LockCancelled) as exc:
                raise _Cancelled() from exc
            except Exception:
                emitter.stage(
                    course_dir=course_rel, source=sel.path, stage="generate", status="fail",
                )
                raise
            emitter.stage(
                course_dir=course_rel, source=sel.path, stage="generate", status="ok",
                action=action.kind, digest=digest_rel,
            )

    def rebuild_lecture(
        digest_rel: str | None, group: list[DigestAction], *, rebuilding: bool, whole: bool
    ) -> str:
        """One lecture's actions on its part notes, then one build from them (D13, Q78).

        `rebuilding` is a rebuild or a shifted file: the lecture's parts all go first and it is
        never seeded (Q158). `whole` is a rebuild of a source with one lecture, which also
        replaces every record of it; with more than one lecture each lecture's records are
        replaced over the runs it regenerates.
        """
        creating = digest_rel is None
        if creating:
            digests_dir = course_abs / settings.digests_dirname
            undo.guard_dirs(digests_dir, course_abs / PARTS_ROOT)
            digest_abs = next_digest_path(course_abs, settings.digests_dirname, datetime.now(timezone.utc))
            digest_rel = digest_abs.relative_to(course_abs).as_posix()
            undo.guard_dirs(course_abs / part_folder(digest_rel))
        else:
            digest_abs = course_abs / digest_rel
        staged = StagedParts(course_abs, digest_rel, manifest)
        undo.track(staged)
        if not creating:
            if rebuilding:
                # A rebuild: every part goes first, then the pages again (I1). It is never seeded.
                had = len(staged.parts())
                staged.drop_parts([PageRange(1, 10**9)])
                if had:
                    emitter.parts_dropped(course_dir=course_rel, digest_file=digest_rel, count=had)
                if whole:
                    manifest.data["records"] = supersede_records(
                        manifest.records(), digest_rel, PageRange(1, 10**9)
                    )
            else:
                coverage = lecture_coverage(
                    digest_rel,
                    records=[r for r in manifest.records() if r.get("source_path") == sel.path],
                    lectures=manifest.lectures(),
                    course_dir=course_abs,
                )
                if coverage.gone and staged.parts():
                    # Its digest file is gone: the parts it left behind are no base for it. Its
                    # action is a regenerate over every page it holds, cut to the new end (D11,
                    # Q154), so they all go first; those past the new end are a cut's drop (D13).
                    stale = staged.parts()
                    past = [
                        p for p in stale if sel.page_count is not None and p.start > sel.page_count
                    ]
                    staged.drop_parts([PageRange(1, 10**9)])
                    if past:
                        emitter.parts_dropped(
                            course_dir=course_rel, digest_file=digest_rel, count=len(past)
                        )
                if not staged.parts() and (
                    coverage.state == "seeded"
                    or (
                        coverage.state == "markerless"
                        and not coverage.gone
                        and not any(a.kind == "regenerate" for a in group)
                    )
                ):
                    # No usable parts yet (a lecture from before part notes, or a digest changed
                    # outside Arbor): store its digest as its parts first, before any action (D11,
                    # Q52, Q143). A first seed emits nothing; only parts thrown away on a changed
                    # digest do (Q178), a digest with no markers included (C98). One that can't be
                    # stored (a text too short, a gap between its records' runs) is never extended:
                    # the planner regenerates it whole, so it doesn't reach here (C97, C100).
                    staged.seed_from_digest(reseed=coverage.seed == "reseed")
                    if coverage.seed == "reseed":
                        emitter.parts_reseeded(course_dir=course_rel, digest_file=digest_rel)

        generated: list[tuple[PageRange, _Generated]] = []

        def step(action: DigestAction) -> None:
            generated.extend(act(staged, digest_rel, action))

        run_actions(digest_rel, group, step)
        parts = staged.parts()
        if not parts:
            raise DigestError(
                f"Nothing of {digest_rel} is left in {abs_source.name}: no page of it can be kept"
            )
        if (
            len(generated) == 1
            and generated[0][1].chunk_notes
            and [(p.start, p.end) for p in parts]
            == [(start, end) for start, end, _ in generated[0][1].chunk_notes]
        ):
            # The chunk run already joined its chunk notes, and they are all the lecture has:
            # that digest is the build, so it is not synthesised a second time.
            markdown = generated[0][1].markdown
        else:
            markdown = build(parts)
        undo.write(digest_abs, with_title(markdown, digest_rel))
        commit_lecture(staged, digest_abs)
        manifest.data["records"] = trim_records(
            merge_lecture_records(manifest.records(), digest_rel),
            digest_rel,
            sel.page_count,
        )
        return digest_rel

    def repair_lecture(digest_rel: str) -> None:
        """A lecture a killed job left half cut (C99, C102): its cut digest is stored as its parts,
        the entry and the records that still name the pages the job cut are brought up to it, and
        the digest goes in this job's commit. The digest itself is not rewritten. A lecture with
        no entry (from before part notes) is stored for the first time, which says nothing
        (Q178); one whose entry went stale threw its stored parts away."""
        reseed = any(c.digest_file == digest_rel and c.seed == "reseed" for c in coverages)
        staged = StagedParts(course_abs, digest_rel, manifest)
        undo.track(staged)
        staged.seed_from_digest(reseed=reseed)
        if reseed:
            emitter.parts_reseeded(course_dir=course_rel, digest_file=digest_rel)
        commit_lecture(staged, course_abs / digest_rel)
        manifest.data["records"] = trim_records(manifest.records(), digest_rel, sel.page_count)

    legacy: list[str] = []

    def rewrite_in_place(digest_rel: str, group: list[DigestAction]) -> str:
        """A lecture whose digest can't be stored as part notes (a block too short to be one with
        a gap beside it, or a digest too short whole), patched where it is, as before part
        notes; its parts are stored again after, when the new digest allows (see below). An
        extend or a cut of such a lecture is a whole regenerate instead (Q201), which goes
        through `rebuild_lecture`."""
        digest_abs = course_abs / digest_rel

        def one(action: DigestAction) -> None:
            existing = digest_abs.read_text() if digest_abs.is_file() else None
            gen = generate(action, existing)
            undo.write(digest_abs, gen.markdown)
            record(action.page_range, digest_rel, gen, datetime.now(timezone.utc))
            manifest.data["records"] = merge_lecture_records(manifest.records(), digest_rel)
            work.successful_pages.update(_pages_in(action.page_range))

        run_actions(digest_rel, group, one)
        if digest_rel not in legacy:
            legacy.append(digest_rel)
        return digest_rel

    if _cancel_requested(cancel_file):
        raise _Cancelled()
    # A rebuild of a source with one lecture on disk gives it the whole file.
    whole_lecture = rebuilding and len(live_lectures(coverages, rebuilding=True)) == 1
    for gone in superseded_lectures(coverages, rebuilding=rebuilding):
        remove_lecture(gone)
    lecture_files = list(dict.fromkeys(a.digest_file for a in actions))
    for digest_file in lecture_files:
        group = [a for a in actions if a.digest_file == digest_file]
        if digest_file is not None and not rebuilding:
            coverage = lecture_coverage(
                digest_file,
                records=[r for r in manifest.records() if r.get("source_path") == sel.path],
                lectures=manifest.lectures(),
                course_dir=course_abs,
            )
            if coverage.state == "unseedable" and all(a.kind == "patch" for a in group):
                digest_rel = rewrite_in_place(digest_file, group)
                if digest_rel not in work.digest_rels:
                    work.digest_rels.append(digest_rel)
                continue
        digest_rel = rebuild_lecture(
            digest_file, group, rebuilding=rebuilding and digest_file is not None, whole=whole_lecture
        )
        if digest_rel not in work.digest_rels:
            work.digest_rels.append(digest_rel)
    for digest_rel in repairs:
        repair_lecture(digest_rel)
        if digest_rel not in work.digest_rels:
            work.digest_rels.append(digest_rel)

    if work.digest_rels and not work.successful_pages and not any(
        a.kind != "drop" for a in actions
    ):
        # A job that only dropped parts digested no page: the shorter file is stamped on the
        # source's latest record, so the source is no longer pending (Q87, course_manifest.is_current).
        manifest.stamp_latest(sel.path, source_hash, sel.page_count)

    def retitle(digest_rel: str) -> None:
        """The hand-set title goes on a digest rewritten in place (D15), once its parts are seeded."""
        digest_abs = course_abs / digest_rel
        text = digest_abs.read_text()
        titled = with_title(text, digest_rel)
        if titled != text:
            undo.write(digest_abs, titled)

    # A lecture rewritten in place has parts that no longer match it: store the new digest as its
    # parts when it allows (D11), so its entry names the hash of the file as it is now. The
    # digest on disk is still the provider's text here, so the part note keeps the provider's
    # title; the title is set on the file next, and its hash is taken after that.
    for digest_rel in legacy:
        staged = StagedParts(course_abs, digest_rel, manifest)
        undo.track(staged)
        # Stored parts that this seed replaces are thrown away on a changed digest (I3, Q178); a
        # lecture with no entry is a first seed, which says nothing.
        had_parts = manifest.get_lecture(digest_rel) is not None
        try:
            staged.seed_from_digest(reseed=True)
        except PartError as exc:
            # A block still too short to be a part note: keep the digest, forget the stale parts
            # and their files, which go in this job's commit.
            staged.discard()
            staged.drop_parts([PageRange(1, 10**9)])
            work.part_paths.extend(staged.commit(manifest, ""))
            work.staged.append(staged)
            if had_parts:
                emitter.parts_reseeded(course_dir=course_rel, digest_file=digest_rel)
            emitter.warning(
                course_dir=course_rel,
                message=f"{digest_rel}: its part notes were dropped ({exc})",
            )
            retitle(digest_rel)
            continue
        if had_parts:
            emitter.parts_reseeded(course_dir=course_rel, digest_file=digest_rel)
        retitle(digest_rel)
        commit_lecture(staged, course_abs / digest_rel)

    if sel.rebuild or sel.content_status != "different":
        # A lecture the file grew, an edit patched, a cut shortened or an insert shifted, or a
        # rebuild rewrote in its place, is the same lecture with a new digest: its hashes are
        # kept for the caller, which moves its thorough markers (`_carry_thorough_items`). A
        # `rebuild` carries too: Keep progress and Update on a `different` file (D3) promise
        # that the lecture's cards and progress stay, and Replace removed the lecture's items
        # from `study/origins.json` when it was confirmed, so there is nothing of it to move. The
        # one rewrite that does not carry is a `different` file with no flag: only a job for an
        # SSH worker digests it (D23), and it does what 0.6.2 did.
        for digest_rel in work.digest_rels:
            before = undo.previous_bytes(course_abs / digest_rel)
            if before is None:
                continue  # a new lecture: no item was made for it yet
            after = (course_abs / digest_rel).read_bytes()
            if before != after:
                work.regrown[hashlib.sha256(before).hexdigest()] = hashlib.sha256(after).hexdigest()
    return work


def _carry_thorough_items(
    root: Path, course_rel: str, work: _SourceWork, emitter: EventEmitter
) -> list[Path]:
    """Keep the thorough items of the lectures a source's job rewrote in place (D4, Outcome 2).

    Called once the source is saved: the digest on disk is the one the manifest names. A failure
    is a warning, not a failed source: its digest is done, and only a later normal run replaces
    those items with ordinary ones, as it did before. Returns the file to put in the job's commit.
    """
    try:
        if carry_thorough_markers(root, course_rel, work.regrown):
            return [Path(course_rel) / "study" / "origins.json"]
    except (OSError, ValueError) as error:
        emitter.warning(
            course_dir=course_rel,
            message=f"Cards and questions of a grown lecture may be remade: {error}",
        )
    return []


# A manifest key kept only while a source is digested and saved but not yet deleted
# (`delete_sources_after_digest`): {source path: the hash of the file that was digested}. A kill in
# that window leaves the source on disk with every record saved, so no later plan finds it
# pending; the key is how the next job in the class knows it, and only it, is still to go.
DELETE_PENDING_KEY = "delete_pending"


def _owe_source_deletion(manifest: CourseManifest, source_path: str, source_hash: str) -> None:
    manifest.data.setdefault(DELETE_PENDING_KEY, {})[source_path] = source_hash


def _forget_source_deletion(manifest: CourseManifest, source_path: str) -> bool:
    """Drop one entry (and the key once it is empty). True when there was one."""
    owed = manifest.data.get(DELETE_PENDING_KEY)
    if not isinstance(owed, dict) or source_path not in owed:
        return False
    del owed[source_path]
    if not owed:
        del manifest.data[DELETE_PENDING_KEY]
    return True


def _delete_left_sources(
    root: Path,
    course_rel: str,
    manifest: CourseManifest,
    settings: WorkerSettings,
    emitter: EventEmitter,
) -> list[Path]:
    """Finish the deletions an earlier job digested and saved but was killed before completing.

    Only a source still the file that was digested (its hash is the recorded one), whose records
    are complete (`is_current`), and that lies inside the class folder, is deleted: a file
    someone put there since is new work and is never deleted here. A source already gone (the
    kill came after the deletion) has its deletion left to commit. With the setting off again
    nothing is deleted, and the entries are dropped. Returns the paths gone (relative to the
    library root), for the commit; the manifest is saved when anything in it changed.
    """
    owed = manifest.data.get(DELETE_PENDING_KEY)
    if owed is None:
        return []
    if not isinstance(owed, dict):
        del manifest.data[DELETE_PENDING_KEY]
        manifest.save()
        return []
    gone: list[Path] = []
    class_folder = (root / course_rel).resolve()
    for source_path, recorded_hash in list(owed.items()):
        source = root / source_path
        keep_entry = False
        try:
            if settings.delete_sources_after_digest and class_folder in source.resolve().parents:
                if not os.path.lexists(source):
                    gone.append(Path(source_path))
                elif (
                    source.is_file()
                    and not source.is_symlink()
                    and recorded_hash == hash_file(source)
                    and manifest.is_current(source_path, recorded_hash)
                ):
                    source.unlink()
                    emitter.source_deleted(course_dir=course_rel, source=source_path)
                    gone.append(Path(source_path))
        except OSError:
            keep_entry = True  # try again next job
        if not keep_entry:
            _forget_source_deletion(manifest, source_path)
    manifest.save()
    return gone


def _remove_stray_temp_parts(course_abs: Path) -> None:
    """Remove the `*.md.tmp` files under the class's `digests/parts/`, and any folder that empties.

    A part note is staged as a temp file and renamed into place. A job killed in between leaves
    the temp file, in a folder no later job stages into (its lecture was never saved), for good.
    Only those files and the folders they leave empty go.
    """
    parts_root = course_abs / PARTS_ROOT
    for folder, _subfolders, names in os.walk(parts_root, topdown=False):
        folder_path = Path(folder)
        removed = False
        for name in names:
            if name.endswith(".md.tmp"):
                try:
                    (folder_path / name).unlink()
                    removed = True
                except OSError:
                    continue
        if removed and folder_path != parts_root:
            try:
                folder_path.rmdir()  # only if it is empty now
            except OSError:
                pass


# The temp name CourseManifest.save writes before it renames over the manifest
# (course_manifest.py: `.{FILENAME}.tmp-{pid}-{uuid4().hex[:8]}`): nothing else has this shape.
_MANIFEST_TEMP = re.compile(rf"\.{re.escape(CourseManifest.FILENAME)}\.tmp-(\d+)-[0-9a-f]{{8}}")


def _process_is_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)  # signal 0 only asks whether the process exists
    except ProcessLookupError:
        return False
    except (PermissionError, OverflowError, OSError):
        return True  # another user's process (or a pid we cannot ask about): assume it is live
    return True


def _remove_stray_manifest_temps(course_abs: Path) -> None:
    """Remove the temp manifests a kill inside `CourseManifest.save` left in the class folder.

    The save writes a temp file and renames it; a kill in between leaves the temp file, which no
    later save reuses (its name has the dead process's id). Only that name, only in the class
    folder itself, and not one whose process is still running (a save of another process, e.g. a
    rename, may be between its write and its rename).
    """
    try:
        names = os.listdir(course_abs)
    except OSError:
        return
    for name in names:
        found = _MANIFEST_TEMP.fullmatch(name)
        if found is None:
            continue
        pid = int(found.group(1))
        if pid != os.getpid() and _process_is_alive(pid):
            continue
        try:
            (course_abs / name).unlink()
        except OSError:
            continue


def _clear_rebuild_flag(root: Path, source_path: str, emitter: EventEmitter, course_rel: str) -> None:
    """The rebuild is done: its flag goes (I1). The digest and the manifest are saved already, so
    a flag that can't be cleared is only a warning: the next job rebuilds the file once more."""
    try:
        clear_flag(root, source_path, "rebuild")
    except ArborError as exc:
        emitter.warning(
            course_dir=course_rel,
            message=f"{source_path}: it was rebuilt but its rebuild flag could not be cleared ({exc})",
        )


def _save_settled_source(manifest: CourseManifest, sel: SelectedSource, source_hash: str) -> None:
    """Save a cut that left every part in place: the file's new hash and page count, nothing else.

    The source's stored fingerprints are cut to the pages it has now (the pages digested stay
    as they were; pages nobody digested stay empty, so they are still offered). The class's
    notebook is not owed: no digest changed.
    """
    previous = manifest.get_source(sel.path)
    if previous is not None:
        manifest.set_source(
            sel.path,
            SourceFingerprintState(
                source_hash=source_hash,
                page_count=sel.page_count,
                fingerprint_kind=previous.fingerprint_kind,
                page_fingerprints=_merge_fingerprints(previous, [], sel.page_count, set()),
                updated_at=datetime.now(timezone.utc).isoformat(),
            ),
        )
    manifest.save()


def _undo_source(undo: _SourceUndo, emitter: EventEmitter, course_rel: str) -> None:
    for problem in undo.rollback():
        emitter.warning(
            course_dir=course_rel, message=f"A source could not be undone completely: {problem}"
        )


def _git_names(root: Path, args: list[str]) -> set[str] | None:
    """The NUL-separated names a read-only git call prints; None when git could not answer."""
    out = git_stdout(root, args)
    if out is None:
        return None
    return {name for name in out.split("\0") if name}


def _without_unknown_paths(root: Path, commit_paths: list[Path], maybe_gone: set[Path]) -> list[Path]:
    """The commit paths git can add: each one in `maybe_gone` that is no file now is checked.

    `git add -- <path>` stages the deletion of a file git holds in both HEAD and the index, so
    that path stays. Three other states of a missing path would make `git add` or the
    `git commit -- <path>` after it fail the whole commit, every later job's too:
    - Held by HEAD but not by the index (`D `): a commit that failed after its `git add` left the
      deletion staged. It is unstaged (`git reset`), which leaves the plain deletion `git add`
      accepts, and the path stays to be committed.
    - Held by the index but not by HEAD (`AD`): a part staged by a commit that failed, then dropped.
      There is nothing to commit; the stale entry is unstaged and the path is left out.
    - Held by neither (a part written and dropped in one job, a crash leftover): left out.
    When git cannot say what it holds, or the index cannot be written, nothing is changed: a
    deletion is never hidden, and the commit that follows reports git's own error.
    """
    paths = list(dict.fromkeys(commit_paths))
    missing = [p for p in paths if p in maybe_gone and not os.path.lexists(root / p)]
    if not missing:
        return paths
    names = [p.as_posix() for p in missing]
    in_index = _git_names(root, ["ls-files", "-z", "--", *names])
    if in_index is None:
        return paths
    if git_stdout(root, ["rev-parse", "--verify", "-q", "HEAD"]) is None:
        in_head: set[str] | None = set()  # an unborn HEAD holds nothing
    else:
        in_head = _git_names(root, ["ls-tree", "-r", "-z", "--name-only", "HEAD", "--", *names])
    if in_head is None:
        return paths
    unstage = [n for n in names if (n in in_head) != (n in in_index)]
    if unstage:
        with repo_lock(root):
            reset = subprocess.run(
                git_command(root, ["reset", "-q", "--", *unstage]), capture_output=True, text=True
            )
        if reset.returncode != 0:
            return paths
    skip = {p for p in missing if p.as_posix() not in in_head}
    return [p for p in paths if p not in skip]


def _take_owed(
    root: Path,
    course_rel: str,
    manifest: CourseManifest,
    settings: WorkerSettings,
    commit_paths: list[Path],
    maybe_gone: set[Path],
    done_courses: list[str],
) -> bool:
    """Put what the class still owes git, and the manifest that names it, into the job's commit.

    True when the class owed anything. The paths may include a part or a digested source that is
    gone from disk: they are checked at commit time (see _without_unknown_paths).
    """
    owed = owed_paths(
        root,
        course_rel,
        manifest,
        with_sources=not settings.delete_sources_after_digest,
        course_file=settings.course_file_name,
    )
    if not owed:
        return False
    commit_paths.append(Path(course_rel) / CourseManifest.FILENAME)
    commit_paths.extend(owed)
    maybe_gone.update(owed)
    if course_rel not in done_courses:
        done_courses.append(course_rel)
    return True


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
    hold_back_different: bool = True,
) -> RunResult:
    """Digest pending sources.

    ``courses`` limits the run to those classes: only their sources are
    considered and only their owed notebooks are rebuilt, so concurrent jobs on
    different classes never touch each other's files. With ``courses`` and no
    ``selections`` every pending source in those classes is digested. Without
    ``courses`` the whole library is in scope, as before.

    A source whose file no longer matches its lecture (``content_status`` ``different``) and that
    isn't flagged ``rebuild`` is never digested here, whatever ``selections`` name: it stays
    pending for the user's choice in the update review, with no event and no error (D8, Q185,
    Q190). ``hold_back_different=False`` is a job for an SSH worker (the plan file's
    ``"remote": true``), which has no way to flag a rebuild: nothing is held back then (D23, Q188).

    A file replaced after the plan is left alone too, for every source of every job (a ``rebuild``
    source and ``hold_back_different=False`` included): the plan's classification, ranges and page
    count are the old file's. The file's hash is checked at the source's turn, as its digest
    starts, after its pages are prepared, and once more before anything is recorded; a source that
    fails any of them is undone, left pending with its flags kept, and counted in ``skipped``. The
    class's commit and the deletion after a digest name only a file that still has the hash
    that was digested (C126, C133, C135).
    """
    root = Path(root)
    emitter.run_started(root=str(root), model_id=model_id, provider=provider.name)

    plan = build_plan(root, settings, courses=courses)
    if courses:
        plan = scope_plan(plan, courses)
    requested = dict(selections or {})
    remaining, already_digested = drop_already_digested(plan, requested)
    if already_digested:
        emitter.emit("skipped_already_digested", paths=already_digested)
    # A held-back file named in the selections drops out before its ranges are looked at, so even
    # a range the file doesn't have is no error. What was asked for stays asked for: a selection
    # that named only held-back files leaves `remaining` empty, which is "nothing", not "everything".
    held = held_back_paths(plan) if hold_back_different else frozenset()
    remaining = {path: ranges for path, ranges in remaining.items() if path not in held}
    try:
        # Every requested file already digested: nothing was asked for that still
        # needs doing, which is not the same as "no selection" (= everything).
        selected = [] if requested and not remaining else apply_selections(plan, remaining)
    except PlanError as e:
        emitter.error(message=str(e))
        emitter.run_done(processed=0, failed=0, skipped=0)
        return RunResult(0, 0, 0, None, [])

    # A source with no page to digest still runs when it has pages (a shorter file may only drop
    # parts); one held back by an unfinished Replace is left alone (I1), and so is a different
    # file nobody chose to rebuild (a job with no selections reaches it here); a file with no
    # pages at all is skipped, as before.
    selected = [
        sel
        for sel in selected
        if sel.path not in held and not sel.replace_pending and (sel.ranges or sel.page_count >= 1)
    ]
    if not selected and not plan.synthesis_pending and not plan.commit_owed:
        emitter.nothing_to_process(already_digested=already_digested)
        emitter.run_done(processed=0, failed=0, skipped=0)
        return RunResult(0, 0, 0, None, [])

    cache = CacheDir(root, settings.cache_dir_name)
    outcomes: list[SourceOutcome] = []
    commit_paths: list[Path] = []
    # Every source path the job puts in its commit, with the hash it must still have then (None:
    # it was deleted and must still be gone). Checked once more right before the commit (C142,
    # C143): a class or source later in the job can take long enough for the user to replace it.
    source_guards: dict[Path, str | None] = {}
    # Paths that may be gone from disk and unknown to git by commit time (see _without_unknown_paths).
    maybe_gone: set[Path] = set()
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
    # A course whose notebook a cancel skipped is rebuilt even with no source to digest, and
    # one whose saved work git does not hold is committed.
    for course_rel in [*plan.synthesis_pending, *plan.commit_owed]:
        by_course.setdefault(course_rel, [])

    source_index = 0
    for course_rel, course_sels in by_course.items():
        if cancelled:
            break
        course_abs = root / course_rel
        manifest = CourseManifest.load(course_abs)
        # Whether the class owed its notebook before this job: kept if the notebook fails again.
        notebook_owed_before = manifest.synthesis_pending()
        emitter.course_started(course_dir=course_rel, sources=len(course_sels))
        _remove_stray_temp_parts(course_abs)
        _remove_stray_manifest_temps(course_abs)
        new_digests: list[str] = []
        new_parts: list[Path] = []
        digested_sources: list[tuple[Path, str]] = []
        left_sources = _delete_left_sources(root, course_rel, manifest, settings, emitter)
        if left_sources:
            # The deletion is committed with the class, also when nothing else is left to do, and
            # with whatever the class still owes: the manifest that goes in names those files.
            commit_paths.extend([Path(course_rel) / CourseManifest.FILENAME, *left_sources])
            source_guards.update({Path(p): None for p in left_sources})
            maybe_gone.update(left_sources)
            if course_rel not in done_courses:
                done_courses.append(course_rel)
            _take_owed(root, course_rel, manifest, settings, commit_paths, maybe_gone, done_courses)
            # A source whose owed deletion has just finished was digested by the dead job, and its
            # file is gone: it is no work for this job, and a `rebuild` flag it kept (the kill came
            # before the job cleared it) would rebuild a later upload of the same name (C101).
            finished = {path.as_posix() for path in left_sources}
            course_sels = [s for s in course_sels if s.path not in finished]
            for source_path in sorted(finished):
                if read_flags(root, source_path).rebuild:
                    _clear_rebuild_flag(root, source_path, emitter, course_rel)

        for sel in course_sels:
            if _cancel_requested(cancel_file):
                cancelled = True
                emitter.cancelled(after_sources=len(outcomes))
                break
            if _changed_since_planned(root, sel):
                # The plan was taken at the job's start; the file was replaced since, so what it
                # classified, and the ranges and page count it chose, are another file's. This is
                # about the plan being stale, not about the hold-back: a `rebuild` source and an
                # SSH job's source are left too. Left as it is, with no event, its flags kept: it
                # stays pending, and the next plan classifies the file that is there now (C126,
                # C133).
                skipped += 1
                continue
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
                work = _digest_one_source(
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
                if work.settled:
                    _save_settled_source(manifest, sel, work.source_hash)
                    commit_paths.append(Path(course_rel) / CourseManifest.FILENAME)
                    if not settings.delete_sources_after_digest:
                        # Never deleted: nothing of it was digested in this job.
                        commit_paths.append(Path(sel.path))
                        source_guards[Path(sel.path)] = work.source_hash
                    if course_rel not in done_courses:
                        done_courses.append(course_rel)
                    if sel.rebuild:
                        # The job succeeded with every lecture kept or unchanged: the flag has
                        # done its work, or planning would list the source forever (Q135).
                        _clear_rebuild_flag(root, sel.path, emitter, course_rel)
                elif work.digest_rels:
                    fp = fingerprint_source(root / sel.path, settings)
                    if _replaced_since_digest(root / sel.path, work.source_hash):
                        # Replaced while the model worked: the lecture was built from the old pages
                        # and these fingerprints are the new file's, so the hash recorded below
                        # would name a file the fingerprints are not of. Undone, as a failed source
                        # is, and left pending; nothing was saved yet (C135).
                        raise _SourceChanged()
                    fingerprints = _merge_fingerprints(
                        manifest.get_source(sel.path),
                        fp.fingerprints,
                        sel.page_count,
                        work.successful_pages,
                    )
                    manifest.set_source(
                        sel.path,
                        SourceFingerprintState(
                            source_hash=work.source_hash,
                            page_count=sel.page_count,
                            fingerprint_kind=fp.kind,
                            page_fingerprints=fingerprints,
                            updated_at=datetime.now(timezone.utc).isoformat(),
                        ),
                    )
                    # Saved with each source, not once per class: a kill later in the job must
                    # find this source's lecture entries next to their digests (the saved entry's
                    # `digest_sha` matches), or each of them reseeds from its digest and loses
                    # its parts. The source's fingerprints go in the same save, so a source is
                    # never recorded without them.
                    # The job's git commit and the class's notebook come later, and a kill before
                    # them leaves this source digested and saved but not committed. The class
                    # owes its notebook from this save on, so the next job, even one with no page
                    # left to digest, builds it and commits what is owed (see owed_paths).
                    manifest.set_synthesis_pending(True)
                    if settings.delete_sources_after_digest:
                        # Saved with the records: a kill before the deletion below leaves this
                        # entry for the next job in the class to finish (see _delete_left_sources).
                        _owe_source_deletion(manifest, sel.path, work.source_hash)
                    manifest.save()
                    if sel.rebuild:
                        _clear_rebuild_flag(root, sel.path, emitter, course_rel)
            except _Cancelled:
                _undo_source(undo, emitter, course_rel)
                cancelled = True
                emitter.cancelled(after_sources=len(outcomes))
                break
            except _SourceChanged:
                _undo_source(undo, emitter, course_rel)
                skipped += 1
                continue
            except Exception as e:
                # A failed source leaves nothing behind, like a cancelled one:
                # its files, its manifest records and git all match the failure,
                # so the next Update retries it from the start.
                _undo_source(undo, emitter, course_rel)
                failed += 1
                emitter.source_failed(
                    course_dir=course_rel,
                    source=sel.path,
                    message=str(e),
                    **provider_failure_event_fields(e),
                )
                outcomes.append(SourceOutcome(course_rel, sel.path, False, "generate", str(e)))
                continue

            if work.settled:
                # A rebuild that kept every lecture on disk removed those whose file is gone:
                # the manifest no longer lists their parts, so now they can go, in this commit.
                for staged in work.staged:
                    try:
                        staged.finish()
                    except PartError as e:
                        emitter.warning(course_dir=course_rel, message=str(e))
                removed_parts = [Path(course_rel) / rel for rel in work.part_paths]
                commit_paths.extend(removed_parts)
                maybe_gone.update(removed_parts)
                digest = (manifest.latest_for(sel.path) or {}).get("digest_file")
                processed += 1
                emitter.source_done(course_dir=course_rel, source=sel.path, digest=digest)
                outcomes.append(SourceOutcome(course_rel, sel.path, True, digest_file=digest))
                continue

            if not work.digest_rels:
                continue

            # The manifest no longer lists the parts a lecture dropped: now they can go.
            for staged in work.staged:
                try:
                    staged.finish()
                except PartError as e:
                    emitter.warning(course_dir=course_rel, message=str(e))
            part_paths = [Path(course_rel) / rel for rel in work.part_paths]
            new_parts.extend(part_paths)
            maybe_gone.update(part_paths)
            commit_paths.extend(_carry_thorough_items(root, course_rel, work, emitter))
            digest_rels = work.digest_rels

            processed += 1
            new_digests.extend(digest_rels)
            digested_sources.append((root / sel.path, work.source_hash))
            emitter.source_done(
                course_dir=course_rel, source=sel.path, digest=digest_rels[-1]
            )
            outcomes.append(
                SourceOutcome(course_rel, sel.path, True, digest_file=digest_rels[-1])
            )

        redo_only = not new_digests
        if redo_only and not manifest.synthesis_pending():
            # No file to digest and no notebook owed. A class that a dead job saved and never
            # committed is committed now, with no provider call.
            _take_owed(root, course_rel, manifest, settings, commit_paths, maybe_gone, done_courses)
            emitter.course_done(course_dir=course_rel, digests=0)
            continue

        if not cancelled and _cancel_requested(cancel_file):
            cancelled = True
            emitter.cancelled(after_sources=len(outcomes))
        if redo_only and cancelled:
            # Nothing new was digested and the notebook is still owed: no change to save. What a
            # dead job left uncommitted is still committed (no provider call is needed for it).
            _take_owed(root, course_rel, manifest, settings, commit_paths, maybe_gone, done_courses)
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
            notebook_owed_after = True
        elif synthesis_ok:
            notebook_owed_after = False
        else:
            # The notebook failed: the table of contents stands in, and the class owes what
            # it owed before the job (a source's save marked it owed for the kill window only).
            notebook_owed_after = notebook_owed_before
        if redo_only and course_markdown is None and not synthesis_ok:
            # The notebook call failed and the class has one: nothing to write. What a dead job
            # left uncommitted is committed anyway; the class still owes its notebook.
            _take_owed(root, course_rel, manifest, settings, commit_paths, maybe_gone, done_courses)
            emitter.course_done(course_dir=course_rel, digests=0)
            continue

        # The flag stays set until the notebook is on disk: a kill between this save and the
        # write below leaves the next job a notebook to build, not a class that thinks it has one.
        manifest.set_synthesis_pending(True)
        manifest.save()
        for digest_rel in new_digests:
            commit_paths.append(Path(course_rel) / digest_rel)
        commit_paths.extend(new_parts)  # part notes are committed with their digest
        commit_paths.append(Path(course_rel) / CourseManifest.FILENAME)
        # The manifest is committed with the files it names, also those an earlier job saved
        # and was killed before it committed. The notebook is named below, once it is written.
        owed = owed_paths(
            root, course_rel, manifest, with_sources=not settings.delete_sources_after_digest
        )
        commit_paths.extend(owed)
        maybe_gone.update(owed)
        if course_rel not in done_courses:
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
        if not notebook_owed_after:
            # The notebook is down (or the class owed none): now the class may stop owing it.
            manifest.set_synthesis_pending(False)
            manifest.save()
        if synthesis_ok:
            emitter.course_synthesis_done(course_dir=course_rel)

        # Last guard on the file: only the file that was digested is deleted or committed. One
        # replaced since its last check (another source of the class took the time) is the user's
        # own new file: left exactly as they left it, and its owed deletion dropped (C135).
        if settings.delete_sources_after_digest:
            for src_abs, digested_hash in digested_sources:
                if _replaced_since_digest(src_abs, digested_hash):
                    _forget_source_deletion(manifest, str(src_abs.relative_to(root)))
                    continue
                try:
                    src_abs.unlink()
                except FileNotFoundError:
                    _forget_source_deletion(manifest, str(src_abs.relative_to(root)))
                    continue
                except OSError:
                    continue
                _forget_source_deletion(manifest, str(src_abs.relative_to(root)))
                emitter.source_deleted(
                    course_dir=course_rel, source=str(src_abs.relative_to(root))
                )
                # Named one by one, never the whole class folder: that would also commit any
                # `*.md.tmp` a crashed run left in a part folder. A source git never saw has no
                # deletion to stage.
                commit_paths.append(src_abs.relative_to(root))
                maybe_gone.add(src_abs.relative_to(root))
                source_guards[src_abs.relative_to(root)] = None
            # The entries for the sources just deleted go with the commit, not into it.
            manifest.save()
        else:
            for src_abs, digested_hash in digested_sources:
                if src_abs.is_file() and not _replaced_since_digest(src_abs, digested_hash):
                    commit_paths.append(src_abs.relative_to(root))
                    source_guards[src_abs.relative_to(root)] = digested_hash

        emitter.course_done(course_dir=course_rel, digests=len(new_digests))

    commit_paths = _without_unknown_paths(root, commit_paths, maybe_gone)
    # Last look before git sees them (and before the SSH run hands them to Rust): a source the
    # user replaced, or put back after the job deleted it, is theirs and stays out of the commit.
    commit_paths = [p for p in commit_paths if not _changed_since_job(root, p, source_guards)]
    commit_rev: str | None = None
    if commit_paths:
        if commit:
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
