from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

from arbor_worker.alignment import PageRange
from arbor_worker.auth import AuthResult, check_codex_auth
from arbor_worker.cache import ensure_gitignored
from arbor_worker.errors import ArborError
from arbor_worker.events import EventEmitter
from arbor_worker.gitstate import (
    GitStateError,
    clear_sync_owed,
    commit_and_note,
    path_has_pending_changes,
    repo_lock,
)
from arbor_worker.provider.base import ProviderRequest
from arbor_worker.provider.errors import ProviderCancelled, provider_failure_event_fields
from arbor_worker.provider.fake import FakeProvider
from arbor_worker.provider.registry import PROVIDERS, PROVIDER_ORDER, make_provider
from arbor_worker.settings import default_settings, load_models, load_settings
from arbor_worker.skills import SKILLS
from arbor_worker.skills.base import run_skill
from arbor_worker.skills.citations import CitationsSkill
from arbor_worker.skills.concepts import ConceptsSkill, merge_graphs
from arbor_worker.skills.diagrams import DiagramsSkill, cached_page_images, merge_figures
from arbor_worker.schemas.study.concepts import ConceptGraph
from arbor_worker.schemas.study.flashcards import FlashcardDeck
from arbor_worker.schemas.study.quiz import QuizPack
from arbor_worker.skills.flashcards import (
    FROM_TEXT_MAX_CHARS,
    FlashcardsSkill,
    digest_batches,
    filter_deck_by_digests,
    load_study_origins,
    merge_deck_by_id,
    merge_decks,
    merge_full_run_deck,
    parse_generate_digests_csv,
    study_artifact_lock,
    synthesis_digests_to_keep,
    thorough_prompts,
    write_study_artifact_json,
    write_study_origins,
)
from arbor_worker.skills.quiz import (
    QuizSkill,
    filter_pack_by_digests,
    merge_full_run_pack,
    merge_pack_by_id,
    merge_packs,
)
from arbor_worker.skills.manifest import (
    ManifestArtifact,
    load_manifest,
    write_manifest,
)

def cmd_check_auth(args) -> int:
    provider_id = getattr(args, "provider", "codex") or "codex"
    entry = PROVIDERS[provider_id]
    if provider_id == "codex":
        try:
            res = check_codex_auth()
        except Exception as exc:
            res = AuthResult(False, str(exc) or "Codex CLI check failed")
        docs_url = entry.docs_url
    elif provider_id == "fake":
        res = AuthResult(True, "")
        docs_url = entry.docs_url
    else:
        root = Path(".")
        provider = make_provider(provider_id, root)
        status = provider.status()
        res = AuthResult(status.available, status.reason)
        docs_url = entry.docs_url
    print(json.dumps({
        "authenticated": res.ok,
        "reason": res.reason,
        "docs_url": docs_url,
    }))
    return 0 if res.ok else 1


def cmd_usage(_args) -> int:
    from arbor_worker.usage import make_unavailable, read_provider_usage, utc_now_iso

    try:
        raw = sys.stdin.read()
        payload = json.loads(raw) if raw.strip() else {}
    except json.JSONDecodeError:
        payload = {}
    provider_id = payload.get("provider")
    if not isinstance(provider_id, str) or not provider_id.strip():
        provider_id = "codex"
    try:
        limits = read_provider_usage(provider_id.strip())
    except Exception:
        limits = make_unavailable(
            checked_at=utc_now_iso(),
            reason="probe_failed",
            message="Could not read usage limits.",
        )
    print(json.dumps(limits))
    return 0


def _models_json_override(root: Path, provider_id: str) -> bool:
    cfg = root / ".arbor" / "models.json"
    if not cfg.is_file():
        return False
    data = json.loads(cfg.read_text())
    providers_map = data.get("providers")
    if isinstance(providers_map, dict) and provider_id in providers_map:
        return True
    if provider_id == "codex" and "models" in data:
        return True
    return False


def _models_for_listing(root: Path, provider_id: str, provider) -> list:
    if provider_id in ("ollama", "lmstudio") and not _models_json_override(
        root, provider_id
    ):
        return provider.list_models()
    return load_models(root, provider_id)


def cmd_list_models(args) -> int:
    root = Path(getattr(args, "root", None) or ".")
    provider_id = getattr(args, "provider", "codex") or "codex"
    provider = make_provider(provider_id, root)
    models = _models_for_listing(root, provider_id, provider)
    print(json.dumps({"models": [{"id": m.id, "label": m.label} for m in models]}))
    return 0


def cmd_list_providers(args) -> int:
    root = Path(getattr(args, "root", None) or ".")
    payload = []
    for provider_id in PROVIDER_ORDER:
        entry = PROVIDERS[provider_id]
        provider = make_provider(provider_id, root)
        status = provider.status()
        models = _models_for_listing(root, provider_id, provider)
        payload.append(
            {
                "id": provider_id,
                "label": entry.label,
                "available": status.available,
                "reason": status.reason,
                "docs_url": entry.docs_url,
                "models": [{"id": m.id, "label": m.label} for m in models],
            }
        )
    print(json.dumps(payload))
    return 0


def _resolve_llm_provider(
    provider_id: str,
    root: Path,
    model_id: str | None,
    emitter: EventEmitter,
    *,
    fake_markdown: str | None = None,
    emit_missing_model_error: bool = True,
    source: str = "other",
):
    entry = PROVIDERS[provider_id]
    if provider_id != "fake" and not model_id:
        if emit_missing_model_error:
            emitter.error(message=f"--model is required with the {provider_id} provider")
        return None, 2
    if provider_id == "codex":
        auth = check_codex_auth()
        if not auth.ok:
            emitter.auth_failed(reason=auth.reason, docs_url=entry.docs_url)
            return None, 3
    elif provider_id != "fake":
        provider = make_provider(provider_id, root)
        status = provider.status()
        if not status.available:
            emitter.auth_failed(reason=status.reason, docs_url=entry.docs_url)
            return None, 3
    provider = make_provider(
        provider_id,
        root,
        fake_markdown=fake_markdown,
        source=source,
    )
    resolved_model = model_id or "fake-model"
    return (provider, resolved_model), None


def _load_courses(plan_path: str | None) -> list[str] | None:
    """The classes a plan file limits the run to; None (or empty) means the whole library."""
    if not plan_path:
        return None
    courses = json.loads(Path(plan_path).read_text()).get("courses")
    if not courses:
        return None
    return [str(c) for c in courses]


def _load_remote(plan_path: str | None) -> bool:
    """Whether the plan file says the job is for an SSH worker: a top-level `"remote": true`.

    Rust writes it beside `selections` and `courses` (D23, Q216); the worker skips the hold-back of
    a `different` file when it is set. Absent or anything but `true` is a local job.
    """
    if not plan_path:
        return False
    return json.loads(Path(plan_path).read_text()).get("remote") is True


def _load_selections(plan_path: str | None) -> dict[str, list[PageRange] | None]:
    if not plan_path:
        return {}
    data = json.loads(Path(plan_path).read_text())
    selections: dict[str, list[PageRange] | None] = {}
    for item in data.get("selections", []):
        if "ranges" not in item or item["ranges"] is None:
            selections[item["path"]] = None
            continue
        selections[item["path"]] = [_parse_range(pair) for pair in item["ranges"]]
    return selections


def _parse_range(raw) -> PageRange:
    if not isinstance(raw, (list, tuple)) or len(raw) != 2:
        raise ValueError(f"range must be [start, end], got {raw!r}")
    return PageRange(int(raw[0]), int(raw[1]))


def cmd_plan_update(args) -> int:
    from arbor_worker.gitstate import jobs_running, repo_lock
    from arbor_worker.lecture_rename import recover_moves
    from arbor_worker.library import LibraryError, assert_can_write
    from arbor_worker.planning import build_plan, plan_to_dict
    from arbor_worker.source_flags import pending_moves

    root = Path(args.root)
    settings = load_settings(root)
    # Asking for a plan settles the moves a killed worker left half done (RFC D19), unless a job
    # runs: it holds its classes' files, so a class with a move to settle is only held back. With
    # no job running it also commits what it settles, as every flow that moves a source does: the
    # desktop's jobs run one class at a time, so a job for another class would leave this class's
    # moved files uncommitted and sync would refuse the tree. The job check is made under the repo
    # lock, which a job takes before it starts.
    # A plan is still a read for a library the user cannot write (a viewer, or a read-only file
    # system, where not even the repo lock can be opened): nothing is settled there, and the class
    # with a move to settle is held out of the plan, as while a job runs.
    if pending_moves(root):
        try:
            assert_can_write(root)
            with repo_lock(root):
                if not jobs_running(root):
                    recover_moves(root)  # a class it cannot finish stays held out of the plan below
        except (LibraryError, OSError):
            pass
    print(json.dumps(plan_to_dict(build_plan(root, settings, recover=False))))
    return 0


def cmd_update(args) -> int:
    from arbor_worker.library import LibraryError, assert_can_write
    from arbor_worker.pipeline import run_update

    root = Path(args.root)
    settings = load_settings(root)
    emitter = EventEmitter(sys.stdout)

    try:
        assert_can_write(root)
    except LibraryError as error:
        emitter.error(message=str(error))
        emitter.run_done(processed=0, failed=0, skipped=0)
        return 1

    resolved, code = _resolve_llm_provider(
        args.provider, root, args.model, emitter, source="job"
    )
    if code is not None:
        return code
    provider, _model_id = resolved

    cancel_file = Path(args.cancel_file) if args.cancel_file else None
    try:
        result = run_update(
            root,
            args.model,
            provider,
            emitter,
            settings,
            selections=_load_selections(getattr(args, "plan", None)),
            courses=_load_courses(getattr(args, "plan", None)),
            cancel_file=cancel_file,
            commit=not args.no_commit,
            hold_back_different=not _load_remote(getattr(args, "plan", None)),
        )
    except Exception as e:
        emitter.error(message=str(e), **provider_failure_event_fields(e))
        emitter.run_done(processed=0, failed=0, skipped=0)
        return 1
    return 0 if result.failed == 0 else 1


def _validate_commit_written_path(root: Path, rel: str) -> Path:
    if not rel or rel.startswith("/") or rel.startswith("\\"):
        raise ValueError(f"invalid relative path: {rel!r}")
    parts = Path(rel).parts
    if ".." in parts:
        raise ValueError(f"path must not contain .. segments: {rel!r}")
    resolved = (root / rel).resolve()
    root_resolved = root.resolve()
    if resolved != root_resolved and root_resolved not in resolved.parents:
        raise ValueError(f"path escapes knowledge root: {rel!r}")
    return Path(rel)


def cmd_commit_written(args) -> int:
    from arbor_worker.sync import derived_gitignore_extras, maybe_sync_after_commit

    root = Path(args.root)
    emitter = EventEmitter(sys.stdout)
    try:
        rel_paths = [_validate_commit_written_path(root, rel) for rel in args.paths]
    except ValueError as error:
        emitter.error(message=str(error))
        return 1
    settings = load_settings(root)
    try:
        # A --no-commit job writes no .gitignore: it is written and committed here,
        # under the same lock as the commit, so concurrent jobs never race on it.
        with repo_lock(root):
            ensure_gitignored(
                root,
                settings.cache_dir_name,
                derived_gitignore_extras(settings.cache_dir_name),
            )
            gitignore = Path(".gitignore")
            if gitignore not in rel_paths:
                rel_paths.append(gitignore)
            commit_and_note(root, rel_paths, args.message, emitter)
    except GitStateError as error:
        emitter.error(message=str(error))
        return 1
    if not getattr(args, "no_sync", False):
        maybe_sync_after_commit(root, emitter)
    if args.index:
        courses = sorted({p.parts[0] for p in rel_paths if p.parts and p.parts[0] != ".gitignore"})
        if courses:
            _index_courses_or_warn(root, courses, emitter)
    return 0


def _index_courses_or_warn(root: Path, courses: list[str], emitter: EventEmitter) -> None:
    """The search index is derived data: a failure after a good commit is a warning."""
    from arbor_worker.indexer import index_courses

    try:
        index_courses(root, courses)
    except Exception as error:
        emitter.warning(code="index_failed", message=f"Search index not updated: {error}")


def _file_bytes(path: Path) -> bytes | None:
    if path.is_file():
        return path.read_bytes()
    return None


def _remember_file_bytes(store: dict[Path, bytes | None], path: Path) -> None:
    if path not in store:
        store[path] = _file_bytes(path)


def _commit_rels_with_byte_changes(
    root: Path,
    rels: list[Path],
    before: dict[Path, bytes | None],
) -> list[Path]:
    changed: list[Path] = []
    for rel in rels:
        path = root / rel
        if before.get(path) != _file_bytes(path):
            changed.append(rel)
    return changed


def _emit_generate_commit_paths(
    emitter: EventEmitter, paths: list[Path]
) -> None:
    emitter.emit("commit_paths", paths=[p.as_posix() for p in paths])


def _pass_item_ids(artifact) -> list[str]:
    """The item ids of one provider pass of a flashcards or quiz run."""
    items = artifact.cards if isinstance(artifact, FlashcardDeck) else artifact.questions
    return [item.id for item in items]


def _load_origins_for_run(
    emitter: EventEmitter, course: str, origins_path: Path, *, strict: bool
) -> dict[str, str]:
    """Scoped and from-text runs must merge, so unreadable origins stop them.

    A full run replaces the deck anyway: unreadable origins count as empty
    (every item is a full-run item) and the run says so.
    """
    try:
        return load_study_origins(origins_path)
    except (ValueError, OSError) as error:
        if strict:
            raise
        emitter.warning(
            code="study_file_unreadable",
            course=course,
            message=(
                f"study/origins.json is unreadable ({error}); "
                "treating every item as a full-run item and rewriting it"
            ),
        )
        return {}


def _load_existing_for_full_run(
    emitter: EventEmitter, course: str, artifact_path: Path, model: type
):
    """Read the current deck or pack for a full run; unreadable counts as none."""
    if not artifact_path.is_file():
        return None
    try:
        return model.model_validate_json(artifact_path.read_text(encoding="utf-8"))
    except (ValueError, OSError) as error:
        emitter.warning(
            code="study_file_unreadable",
            course=course,
            message=(
                f"study/{artifact_path.name} is unreadable ({error}); "
                "writing a fresh one"
            ),
        )
        return None


def cmd_generate(args) -> int:
    from arbor_worker.library import LibraryError, assert_can_write

    root = Path(args.root)
    course_dir = root / args.course
    emitter = EventEmitter(sys.stdout)
    settings = load_settings(root)
    skill = SKILLS.get(args.skill)

    try:
        assert_can_write(root)
    except LibraryError as error:
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message=str(error),
        )
        return 1

    if not course_dir.is_dir():
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message=f"course directory does not exist: {course_dir}",
        )
        return 1
    if skill is None:
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message=f"unknown study skill: {args.skill}",
        )
        return 1

    digests_raw = getattr(args, "digests", None)
    full_limited = bool(getattr(args, "full", False))
    from_text_path = getattr(args, "from_text_file", None)
    from_text = from_text_path is not None
    thorough = bool(getattr(args, "thorough", False))
    if thorough:
        thorough_error = None
        if not isinstance(skill, (FlashcardsSkill, QuizSkill)):
            thorough_error = "--thorough is only supported for flashcards and quiz"
        elif from_text:
            thorough_error = "--from-text-file cannot be used with --thorough"
        elif digests_raw and not full_limited:
            thorough_error = (
                "--thorough covers the whole class; it cannot be scoped with --digests"
            )
        if thorough_error is not None:
            emitter.skill_failed(
                course=args.course, skill=args.skill, message=thorough_error
            )
            return 1
    if full_limited and not digests_raw:
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message="--full requires --digests",
        )
        return 1
    if from_text:
        if not digests_raw:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message="--from-text-file requires --digests",
            )
            return 1
        if full_limited:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message="--from-text-file cannot be used with --full",
            )
            return 1
        if not isinstance(skill, (FlashcardsSkill, QuizSkill)):
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message="--from-text-file is only supported for flashcards and quiz",
            )
            return 1
        try:
            with open(from_text_path, encoding="utf-8") as handle:
                source_text = handle.read(FROM_TEXT_MAX_CHARS + 1)
        except (OSError, UnicodeError) as error:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message=str(error),
            )
            return 1
        if not source_text.strip():
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message="from-text file is empty",
            )
            return 1
        if len(source_text) > FROM_TEXT_MAX_CHARS:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message=(
                    f"from-text exceeds {FROM_TEXT_MAX_CHARS} characters "
                    f"({len(source_text)} given)"
                ),
            )
            return 1
    if digests_raw and not isinstance(skill, (FlashcardsSkill, QuizSkill)):
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message="--digests is only supported for flashcards and quiz",
        )
        return 1

    scoped = digests_raw is not None and not full_limited
    digest_rels: list[str] | None = None
    if digests_raw:
        try:
            digest_rels = parse_generate_digests_csv(root, args.course, digests_raw)
        except ValueError as error:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message=str(error),
            )
            return 1
        digest_paths = sorted(course_dir / rel for rel in digest_rels)
    else:
        digest_paths = sorted((course_dir / "digests").glob("*.md"))
    if not digest_paths:
        emitter.skill_failed(
            course=args.course,
            skill=args.skill,
            message="course has no digests",
        )
        return 1

    source_hash = hashlib.sha256()
    digest_sections = []
    # (digests/x.md, text) per lecture, for a --thorough run's one pass per lecture.
    lecture_texts: list[tuple[str, str]] = []
    # sha256 of each lecture's bytes as read now, for marking and recognising thorough items.
    lecture_hashes: dict[str, str] = {}
    if from_text:
        content_sha256 = hashlib.sha256(source_text.encode("utf-8")).hexdigest()
        skill_inputs = [""]
    else:
        try:
            for digest_path in digest_paths:
                source_bytes = digest_path.read_bytes()
                source_hash.update(source_bytes)
                digest_sections.append(
                    f"# digests/{digest_path.name}\n\n{source_bytes.decode('utf-8')}"
                )
                lecture_texts.append(
                    (f"digests/{digest_path.name}", digest_sections[-1])
                )
                lecture_hashes[f"digests/{digest_path.name}"] = hashlib.sha256(
                    source_bytes
                ).hexdigest()
        except (OSError, UnicodeError) as error:
            emitter.skill_failed(
                course=args.course,
                skill=args.skill,
                message=str(error),
            )
            return 1
        content_sha256 = source_hash.hexdigest()
        digest_text = "\n\n".join(digest_sections)
        skill_inputs = (
            digest_batches(digest_sections)
            if isinstance(skill, (FlashcardsSkill, QuizSkill, ConceptsSkill))
            else [digest_text]
        )

    study_dir = course_dir / "study"
    if isinstance(skill, CitationsSkill):
        for name in ("flashcards.json", "quiz.json", "concepts.json"):
            extra = study_dir / name
            if extra.is_file():
                source_hash.update(extra.read_bytes())
        content_sha256 = source_hash.hexdigest()
    manifest_path = study_dir / "manifest.json"
    artifact_path = (
        study_dir / "concepts.json"
        if isinstance(skill, DiagramsSkill)
        else study_dir / f"{skill.name}.json"
    )
    image_paths = (
        cached_page_images(root, settings.cache_dir_name, course_dir)
        if isinstance(skill, DiagramsSkill)
        else []
    )
    if isinstance(skill, DiagramsSkill):
        for path in image_paths:
            stat = path.stat()
            source_hash.update(str(path.resolve()).encode())
            source_hash.update(stat.st_mtime_ns.to_bytes(8, "little"))
            source_hash.update(stat.st_size.to_bytes(8, "little"))
        content_sha256 = source_hash.hexdigest()
    try:
        manifest = load_manifest(manifest_path)
    except ValueError as error:
        emitter.skill_failed(
            course=args.course,
            skill=skill.name,
            message=str(error),
        )
        return 1

    if not scoped and not thorough:
        current = manifest.artifacts.get(skill.name)
        if (
            not args.force
            and current is not None
            and current.content_sha256 == content_sha256
        ):
            emitter.skill_stale_skipped(
                course=args.course,
                skill=skill.name,
                content_sha256=content_sha256,
            )
            return 0

    if isinstance(skill, CitationsSkill):
        emitter.skill_started(course=args.course, skill=skill.name)
        try:
            artifact = skill.verify(course_dir, args.course)
        except Exception as error:
            emitter.skill_failed(
                course=args.course,
                skill=skill.name,
                message=str(error),
            )
            return 1
        for failure in artifact.failures:
            emitter.citation_failed(
                path=failure.path,
                id=failure.id,
                reason=failure.reason,
            )
        study_dir.mkdir(parents=True, exist_ok=True)
        artifact_path.write_text(
            json.dumps(artifact.model_dump(mode="json"), indent=2) + "\n"
        )
        manifest.artifacts[skill.name] = ManifestArtifact(
            file=artifact_path.name,
            content_sha256=content_sha256,
            generated_at=datetime.now(timezone.utc),
        )
        write_manifest(manifest_path, manifest)
        from arbor_worker.sync import derived_gitignore_extras

        with repo_lock(root):
            ensure_gitignored(
                root,
                settings.cache_dir_name,
                derived_gitignore_extras(settings.cache_dir_name),
            )
        artifact_rel = artifact_path.relative_to(root)
        manifest_rel = manifest_path.relative_to(root)
        commit_rels = [manifest_rel, artifact_rel]
        if args.no_commit:
            _emit_generate_commit_paths(emitter, commit_rels)
        else:
            try:
                commit = commit_and_note(
                    root,
                    commit_rels,
                    f"study: {args.course} {skill.name}",
                    emitter,
                )
            except GitStateError as error:
                emitter.skill_failed(
                    course=args.course,
                    skill=skill.name,
                    message=str(error),
                )
                return 1
            emitter.committed(
                commit=commit,
                courses=[args.course],
                skill=skill.name,
            )
            from arbor_worker.sync import maybe_sync_after_commit

            maybe_sync_after_commit(root, emitter)
        emitter.skill_done(
            course=args.course,
            skill=skill.name,
            file=str(artifact_rel),
        )
        return 0

    if args.provider == "fake":
        fake_markdown = os.environ.get(
            "ARBOR_FAKE_MD",
            json.dumps(
                {
                    "skill": skill.name,
                    "course": args.course,
                    "ok": True,
                }
            ),
        )
        resolved, code = _resolve_llm_provider(
            args.provider,
            root,
            args.model,
            emitter,
            fake_markdown=fake_markdown,
            emit_missing_model_error=False,
            source="job",
        )
    else:
        resolved, code = _resolve_llm_provider(
            args.provider,
            root,
            args.model,
            emitter,
            emit_missing_model_error=False,
            source="job",
        )
    if code is not None:
        if code == 2:
            emitter.skill_failed(
                course=args.course,
                skill=skill.name,
                message=f"--model is required with the {args.provider} provider",
            )
        return code
    provider, model_id = resolved

    # A study job's per-job cancel file (plan Q16): checked before each provider
    # call and polled while one runs; a cancelled run writes nothing.
    cancel_file = Path(args.cancel_file) if getattr(args, "cancel_file", None) else None

    def cancel_requested() -> bool:
        return cancel_file is not None and cancel_file.exists()

    emitter.skill_started(course=args.course, skill=skill.name)

    def emit_retry(attempt: int, error: Exception) -> None:
        emitter.skill_progress(
            course=args.course,
            skill=skill.name,
            attempt=attempt,
            attempts=3,
            message=str(error),
        )

    try:
        def build_generate_prompt(skill_input: str) -> str:
            if from_text and isinstance(skill, (FlashcardsSkill, QuizSkill)):
                assert digest_rels is not None
                return skill.build_prompt_from_text(
                    course=args.course,
                    digest_rels=digest_rels,
                    text=source_text,
                )
            if isinstance(skill, DiagramsSkill):
                return skill.build_prompt(
                    course=args.course,
                    digest_text=skill_input,
                    image_paths=image_paths,
                )
            return skill.build_prompt(
                course=args.course,
                digest_text=skill_input,
            )

        # Set when a later pass of a thorough run fails after earlier ones finished.
        partial_failure: Exception | None = None
        if thorough:
            assert isinstance(skill, (FlashcardsSkill, QuizSkill))
            prompts = thorough_prompts(skill, args.course, lecture_texts)
        else:
            prompts = [build_generate_prompt(item) for item in skill_inputs]
        artifacts = []
        for prompt in prompts:
            if cancel_requested():
                raise ProviderCancelled()
            try:
                artifacts.append(
                    run_skill(
                        provider,
                        ProviderRequest(
                            prompt=prompt,
                            model_id=model_id,
                            cwd=root,
                            image_paths=image_paths,
                            cancel_check=cancel_requested if cancel_file is not None else None,
                        ),
                        skill,
                        on_retry=emit_retry,
                    )
                )
            except ProviderCancelled:
                raise
            except Exception as error:
                # A thorough run is many calls: keep what the finished passes made.
                if not thorough or not artifacts:
                    raise
                partial_failure = error
                break
        if isinstance(skill, FlashcardsSkill):
            artifact = merge_decks(artifacts)
        elif isinstance(skill, QuizSkill):
            artifact = merge_packs(artifacts)
        elif isinstance(skill, ConceptsSkill):
            artifact = merge_graphs(artifacts)
            if artifact_path.is_file():
                existing_graph = ConceptGraph.model_validate_json(
                    artifact_path.read_text()
                )
                figures = [
                    node for node in existing_graph.nodes if node.kind == "figure"
                ]
                if figures:
                    figure_ids = {node.id for node in figures}
                    known = {node.id for node in artifact.nodes} | figure_ids
                    figure_edges = [
                        edge
                        for edge in existing_graph.edges
                        if (edge.from_ in figure_ids or edge.to in figure_ids)
                        and edge.from_ in known
                        and edge.to in known
                    ]
                    artifact = merge_graphs(
                        [
                            artifact,
                            existing_graph.model_copy(
                                update={"nodes": figures, "edges": figure_edges}
                            ),
                        ]
                    )
        else:
            artifact = artifacts[0]
    except ProviderCancelled:
        emitter.cancelled(course=args.course, skill=skill.name)
        return 0
    except Exception as error:
        emitter.skill_failed(
            course=args.course,
            skill=skill.name,
            message=str(error),
            **provider_failure_event_fields(error),
        )
        return 1

    added_ids: list[str] = []
    origins_path = study_dir / "origins.json"
    allowed_digest_set = set(digest_rels) if digest_rels is not None else None
    # After a failed pass of a thorough run: the lectures with no finished pass keep what
    # they had, and the manifest is left alone because the artifact is not a full run.
    unfinished_digests: set[str] | None = None
    # After a failed pass: the old synthesis items of lectures that no finished synthesis
    # window replaces stay.
    keep_synthesis_digests: set[str] = set()
    synthesis_ids: set[str] = set()
    if thorough:
        lecture_pass_ids = {
            item_id
            for pass_artifact in artifacts[: len(lecture_texts)]
            for item_id in _pass_item_ids(pass_artifact)
        }
        synthesis_ids = {
            item_id
            for pass_artifact in artifacts[len(lecture_texts) :]
            for item_id in _pass_item_ids(pass_artifact)
        } - lecture_pass_ids
    if partial_failure is not None:
        finished = min(len(artifacts), len(lecture_texts))
        unfinished_digests = {rel for rel, _text in lecture_texts[finished:]}
        keep_synthesis_digests = synthesis_digests_to_keep(
            lecture_texts, max(0, len(artifacts) - len(lecture_texts))
        )
    write_before: dict[Path, bytes | None] = {}
    try:
        with study_artifact_lock(root, args.course):
            if isinstance(skill, FlashcardsSkill):
                origins = _load_origins_for_run(
                    emitter, args.course, origins_path, strict=scoped
                )
                if scoped:
                    existing = None
                    if artifact_path.is_file():
                        existing = FlashcardDeck.model_validate_json(
                            artifact_path.read_text()
                        )
                    fresh = filter_deck_by_digests(artifact, set(digest_rels or []))
                    artifact, added_ids = merge_deck_by_id(existing, fresh)
                    origin = "text" if from_text else "scoped"
                    for item_id in added_ids:
                        origins[item_id] = origin
                else:
                    existing = _load_existing_for_full_run(
                        emitter, args.course, artifact_path, FlashcardDeck
                    )
                    artifact, origins, added_ids = merge_full_run_deck(
                        artifact,
                        existing,
                        origins,
                        course_dir,
                        allowed_digest_set,
                        thorough=thorough,
                        preserve_digests=unfinished_digests,
                        lecture_hashes=lecture_hashes,
                        synthesis_ids=synthesis_ids,
                        keep_synthesis_digests=keep_synthesis_digests,
                    )
            elif isinstance(skill, QuizSkill):
                origins = _load_origins_for_run(
                    emitter, args.course, origins_path, strict=scoped
                )
                if scoped:
                    existing = None
                    if artifact_path.is_file():
                        existing = QuizPack.model_validate_json(
                            artifact_path.read_text()
                        )
                    fresh = filter_pack_by_digests(artifact, set(digest_rels or []))
                    artifact, added_ids = merge_pack_by_id(existing, fresh)
                    origin = "text" if from_text else "scoped"
                    for item_id in added_ids:
                        origins[item_id] = origin
                else:
                    existing = _load_existing_for_full_run(
                        emitter, args.course, artifact_path, QuizPack
                    )
                    artifact, origins, added_ids = merge_full_run_pack(
                        artifact,
                        existing,
                        origins,
                        course_dir,
                        allowed_digest_set,
                        thorough=thorough,
                        preserve_digests=unfinished_digests,
                        lecture_hashes=lecture_hashes,
                        synthesis_ids=synthesis_ids,
                        keep_synthesis_digests=keep_synthesis_digests,
                    )
            study_dir.mkdir(parents=True, exist_ok=True)
            if isinstance(skill, (FlashcardsSkill, QuizSkill)):
                _remember_file_bytes(write_before, origins_path)
                write_study_origins(origins_path, origins)
                _remember_file_bytes(write_before, artifact_path)
                artifact_text = (
                    json.dumps(
                        artifact.model_dump(mode="json", by_alias=True), indent=2
                    )
                    + "\n"
                )
                write_study_artifact_json(artifact_path, artifact_text)
    except (ValueError, OSError, json.JSONDecodeError) as error:
        emitter.skill_failed(
            course=args.course,
            skill=skill.name,
            message=str(error),
        )
        return 1

    study_dir.mkdir(parents=True, exist_ok=True)
    written_rels: list[Path] = []
    if isinstance(skill, DiagramsSkill):
        concepts_path = study_dir / "concepts.json"
        existing = None
        if concepts_path.is_file():
            existing = ConceptGraph.model_validate_json(concepts_path.read_text())
        merged = merge_figures(existing, artifact)
        if merged is not None and merged is not existing:
            _remember_file_bytes(write_before, concepts_path)
            concepts_path.write_text(
                json.dumps(merged.model_dump(mode="json", by_alias=True), indent=2)
                + "\n"
            )
            written_rels.append(concepts_path.relative_to(root))
        artifact_rel = concepts_path.relative_to(root)
        manifest.artifacts[skill.name] = ManifestArtifact(
            file="concepts.json",
            content_sha256=content_sha256,
            generated_at=datetime.now(timezone.utc),
        )
    elif isinstance(skill, (FlashcardsSkill, QuizSkill)):
        artifact_rel = artifact_path.relative_to(root)
        written_rels.append(artifact_rel)
        written_rels.append(origins_path.relative_to(root))
        if not scoped and partial_failure is None:
            manifest.artifacts[skill.name] = ManifestArtifact(
                file=artifact_path.name,
                content_sha256=content_sha256,
                generated_at=datetime.now(timezone.utc),
            )
    else:
        _remember_file_bytes(write_before, artifact_path)
        artifact_path.write_text(
            json.dumps(artifact.model_dump(mode="json", by_alias=True), indent=2) + "\n"
        )
        artifact_rel = artifact_path.relative_to(root)
        written_rels.append(artifact_rel)
        if not scoped:
            manifest.artifacts[skill.name] = ManifestArtifact(
                file=artifact_path.name,
                content_sha256=content_sha256,
                generated_at=datetime.now(timezone.utc),
            )
    if not scoped and partial_failure is None:
        _remember_file_bytes(write_before, manifest_path)
        write_manifest(manifest_path, manifest)
    from arbor_worker.sync import derived_gitignore_extras

    with repo_lock(root):
        ensure_gitignored(
            root,
            settings.cache_dir_name,
            derived_gitignore_extras(settings.cache_dir_name),
        )

    if scoped or partial_failure is not None:
        commit_rels = list(written_rels)
    else:
        manifest_rel = manifest_path.relative_to(root)
        commit_rels = [manifest_rel, *written_rels]
    byte_changed_rels = _commit_rels_with_byte_changes(root, commit_rels, write_before)
    if args.no_commit:
        _emit_generate_commit_paths(emitter, byte_changed_rels)
    else:
        dirty_rels = [
            rel for rel in commit_rels if path_has_pending_changes(root, rel)
        ]
        dirty_rels = [rel for rel in dirty_rels if rel in byte_changed_rels]
        if dirty_rels:
            commit_message = (
                f"study: {args.course} {skill.name} from chat"
                if from_text
                else f"study: {args.course} {skill.name}"
            )
            try:
                commit = commit_and_note(
                    root,
                    dirty_rels,
                    commit_message,
                    emitter,
                )
            except GitStateError as error:
                emitter.skill_failed(
                    course=args.course,
                    skill=skill.name,
                    message=str(error),
                )
                return 1
            emitter.committed(
                commit=commit,
                courses=[args.course],
                skill=skill.name,
            )
            from arbor_worker.sync import maybe_sync_after_commit

            maybe_sync_after_commit(root, emitter)

    skill_done_kwargs: dict = {
        "course": args.course,
        "skill": skill.name,
        "file": str(artifact_rel),
    }
    if isinstance(skill, (FlashcardsSkill, QuizSkill)):
        skill_done_kwargs["added_ids"] = added_ids
    if skill.name in {"flashcards", "quiz", "concepts"}:
        try:
            from arbor_worker.indexer import index_courses

            index_courses(root, [args.course])
        except Exception as error:
            emitter.warning(
                code="index_failed",
                course=args.course,
                skill=skill.name,
                message=str(error),
            )
    if partial_failure is not None:
        total = len(prompts)
        emitter.skill_failed(
            course=args.course,
            skill=skill.name,
            message=(
                f"{partial_failure} ({len(artifacts)} of {total} passes completed; "
                "their items were saved)"
            ),
            **provider_failure_event_fields(partial_failure),
        )
        return 1
    emitter.skill_done(**skill_done_kwargs)
    return 0


def cmd_reindex(args) -> int:
    from arbor_worker.indexer import reindex_root
    from arbor_worker.sync import GitSyncError

    try:
        totals = reindex_root(Path(args.root))
    except GitSyncError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps({"indexed_courses": totals, "documents": sum(totals.values())}))
    return 0


def _commit_study_file_if_dirty(
    root: Path,
    rel_path: Path,
    message: str,
    emitter: EventEmitter,
) -> None:
    if path_has_pending_changes(root, rel_path):
        commit_and_note(root, [rel_path], message, emitter)
        from arbor_worker.sync import maybe_sync_after_commit

        maybe_sync_after_commit(root, emitter)


def _restore_viewer_legacy_progress(root: Path, legacy_rel: Path) -> None:
    """A viewer cannot commit the shared legacy file's removal: put it back.

    Migration already copied it to the viewer's own progress.json, which then
    wins, so restoring the tracked copy only keeps the working tree clean (a
    dirty tracked deletion would block a later rebase pull).
    """
    import subprocess

    subprocess.run(
        ["git", "-C", str(root), "checkout", "--", str(legacy_rel)],
        capture_output=True,
        text=True,
    )


def _commit_study_progress_if_dirty(
    root: Path,
    course: str,
    message: str,
    emitter: EventEmitter,
) -> None:
    from arbor_worker.library import current_role
    from arbor_worker.machine import existing_machine_id
    from arbor_worker.study_progress import history_file_path, progress_path

    progress_rel = progress_path(root, course).relative_to(root)
    legacy_rel = Path(course) / "study" / "progress.json"
    rel_paths: list[Path] = []
    if path_has_pending_changes(root, progress_rel):
        rel_paths.append(progress_rel)
    role = current_role(root)
    if path_has_pending_changes(root, legacy_rel):
        if role != "viewer":
            rel_paths.append(legacy_rel)
        else:
            _restore_viewer_legacy_progress(root, legacy_rel)
    mid = existing_machine_id(root)
    if mid is not None:
        history_rel = history_file_path(root, course, mid).relative_to(root)
        if path_has_pending_changes(root, history_rel):
            rel_paths.append(history_rel)
    if mid is not None:
        from arbor_worker.study_plan import plan_state_file_path

        plan_rel = plan_state_file_path(root, course, mid).relative_to(root)
        if path_has_pending_changes(root, plan_rel):
            rel_paths.append(plan_rel)
    if not rel_paths:
        return
    commit_and_note(root, rel_paths, message, emitter)
    from arbor_worker.sync import maybe_sync_after_commit

    maybe_sync_after_commit(root, emitter)


def cmd_study_progress(args) -> int:
    from arbor_worker.library import LibraryError
    from arbor_worker.study_progress import (
        StudyProgressError,
        emit_json_line,
        parse_utc_now,
        study_progress_due,
        study_progress_grade,
        study_progress_quiz,
        study_progress_show,
        study_progress_stats,
        study_progress_weak,
    )

    action = getattr(args, "study_action", None)
    if action is None:
        print("study-progress requires a subcommand", file=sys.stderr)
        return 2
    root = Path(args.root)
    course = args.course
    emitter = EventEmitter(sys.stderr)

    def finish(doc: dict) -> int:
        try:
            _commit_study_progress_if_dirty(
                root,
                course,
                f"study: {course} progress",
                emitter,
            )
        except (GitStateError, LibraryError) as error:
            print(str(error), file=sys.stderr)
            return 1
        emit_json_line(doc)
        return 0

    def finish_mutation(doc: dict) -> int:
        try:
            _commit_study_progress_if_dirty(
                root,
                course,
                f"study: {course} progress",
                emitter,
            )
        except GitStateError as error:
            print(f"warning: {error}", file=sys.stderr)
        emit_json_line(doc)
        return 0

    try:
        if action == "show":
            return finish(study_progress_show(root, course))
        if action == "weak":
            return finish(study_progress_weak(root, course))
        if action == "stats":
            now = parse_utc_now(args.now) if getattr(args, "now", None) else None
            return finish(study_progress_stats(root, course, now=now))
        if action == "digest-stats":
            from arbor_worker.study_progress import study_progress_digest_stats

            now = parse_utc_now(args.now) if getattr(args, "now", None) else None
            return finish(study_progress_digest_stats(root, course, now=now))
        if action == "due":
            now = parse_utc_now(args.now) if args.now else None
            return finish(study_progress_due(root, course, now=now))
        if action == "grade":
            now = parse_utc_now(args.now) if args.now else None
            doc = study_progress_grade(
                root,
                course,
                args.card_id,
                args.result,
                now=now,
                digest=args.digest,
                heading=args.heading,
                write_id=getattr(args, "write_id", None),
            )
            return finish_mutation(doc)
        if action == "quiz":
            now = parse_utc_now(args.now) if args.now else None
            doc = study_progress_quiz(
                root,
                course,
                args.question_id,
                args.result,
                now=now,
                digest=args.digest,
                heading=args.heading,
                write_id=getattr(args, "write_id", None),
            )
            return finish_mutation(doc)
        if action == "recommend":
            from arbor_worker.recommendations import study_recommendations

            now = parse_utc_now(args.now) if getattr(args, "now", None) else None
            return finish(study_recommendations(root, course, now=now))
        if action == "overview":
            from arbor_worker.recommendations import study_recommendations

            now = parse_utc_now(args.now) if getattr(args, "now", None) else None
            due_doc = study_progress_due(root, course, now=now)
            weak_doc = study_progress_weak(root, course)
            recommend_doc = study_recommendations(root, course, now=now)
            return finish(
                {
                    "due": due_doc,
                    "weak": weak_doc,
                    "recommend": recommend_doc,
                }
            )
    except ValueError as error:
        message = str(error)
        print(message, file=sys.stderr)
        if message.startswith("invalid course name:"):
            return 1
        return 2
    except OSError as error:
        print(f"study-progress failed: {error}", file=sys.stderr)
        return 1
    except StudyProgressError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(f"unknown study-progress action: {action}", file=sys.stderr)
    return 2


def cmd_study_today(args) -> int:
    from arbor_worker.library import LibraryError
    from arbor_worker.study_progress import emit_json_line, parse_utc_now
    from arbor_worker.today import list_knowledge_courses, study_today

    root = Path(args.root)
    try:
        now = parse_utc_now(args.now) if getattr(args, "now", None) else None
    except ValueError:
        print(
            f"study-today failed: --now is not an ISO-8601 instant: {args.now!r}",
            file=sys.stderr,
        )
        return 1
    emitter = EventEmitter(sys.stderr)
    try:
        payload = study_today(root, now=now)
    except OSError as error:
        print(f"study-today failed: {error}", file=sys.stderr)
        return 1
    for course in list_knowledge_courses(root):
        try:
            _commit_study_progress_if_dirty(
                root,
                course,
                f"study: {course} progress",
                emitter,
            )
        except (GitStateError, LibraryError) as error:
            print(f"warning: {error}", file=sys.stderr)
    emit_json_line(payload)
    return 0


def _cmd_study_plan_tasks(args) -> int:
    """`study-plan toggle` / `status`: per-user, so viewers may use them and no provider is resolved."""
    from arbor_worker.library import LibraryError
    from arbor_worker.study_plan import study_plan_status, study_plan_toggle
    from arbor_worker.study_progress import emit_json_line, progress_lock, validate_course_name

    root = Path(args.root)
    generate_only = [
        flag
        for flag, value in (
            ("--provider", args.provider),
            ("--model", args.model),
            ("--exam-date", args.exam_date),
        )
        if value is not None
    ]
    if generate_only:
        print(
            f"study-plan {args.plan_action} does not take {', '.join(generate_only)}",
            file=sys.stderr,
        )
        return 1
    try:
        validate_course_name(args.course)
        if args.plan_action == "status":
            doc = study_plan_status(root, args.course)
        else:
            # One lock around read-merge-append and the commit, so parallel
            # toggles neither lose an update nor fight over git's index.lock.
            with progress_lock(root, args.course):
                doc = study_plan_toggle(root, args.course, args.task, args.done == "true")
                # The toggle is recorded; a failed commit (e.g. another job
                # holds git's index.lock) only delays it, like a grade's.
                try:
                    _commit_study_progress_if_dirty(
                        root,
                        args.course,
                        f"study: {args.course} plan progress",
                        EventEmitter(sys.stderr),
                    )
                except (GitStateError, LibraryError) as error:
                    print(f"warning: {error}", file=sys.stderr)
    except (ValueError, GitStateError, LibraryError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    emit_json_line(doc)
    return 0


def cmd_study_plan(args) -> int:
    from arbor_worker.library import LibraryError, assert_can_write
    from arbor_worker.study_progress import emit_json_line
    from arbor_worker.study_plan import generate_study_plan

    if getattr(args, "plan_action", None) is not None:
        return _cmd_study_plan_tasks(args)
    if args.provider is None:
        args.provider = "codex"
    root = Path(args.root)
    try:
        assert_can_write(root)
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    emitter = EventEmitter(sys.stderr)
    if args.provider == "fake":
        fake_markdown = os.environ.get(
            "ARBOR_FAKE_MD",
            json.dumps(
                {
                    "skill": "study_plan",
                    "course": args.course,
                    "ok": True,
                }
            ),
        )
        resolved, code = _resolve_llm_provider(
            args.provider,
            root,
            args.model,
            emitter,
            fake_markdown=fake_markdown,
            emit_missing_model_error=False,
            source="study_plan",
        )
    else:
        resolved, code = _resolve_llm_provider(
            args.provider,
            root,
            args.model,
            emitter,
            emit_missing_model_error=False,
            source="study_plan",
        )
    if code is not None:
        if code == 2:
            print(
                f"--model is required with the {args.provider} provider",
                file=sys.stderr,
            )
        return code
    from arbor_worker.course_meta import (
        CourseMetaError,
        apply_course_meta_fields,
        read_course_exam_date,
    )

    provider, model_id = resolved
    course_dir = root / args.course
    if not course_dir.is_dir():
        print(f"course directory does not exist: {course_dir}", file=sys.stderr)
        return 1
    exam_date = args.exam_date
    if exam_date is None:
        exam_date = read_course_exam_date(root, args.course)
    else:
        from arbor_worker.study_plan import _validate_exam_date

        # Validate before storing: "" would clear a stored date and then fail.
        try:
            _validate_exam_date(exam_date)
        except ValueError as error:
            print(str(error), file=sys.stderr)
            return 1
        try:
            apply_course_meta_fields(root, args.course, {"exam_date": exam_date})
        except (CourseMetaError, LibraryError) as error:
            print(str(error), file=sys.stderr)
            return 1
    try:
        result = generate_study_plan(
            root,
            args.course,
            provider,
            model_id,
            exam_date=exam_date,
        )
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    plan_rel = Path(result["path"])
    try:
        _commit_study_file_if_dirty(
            root,
            plan_rel,
            f"study: {args.course} plan",
            emitter,
        )
    except GitStateError as error:
        print(str(error), file=sys.stderr)
        return 1
    emit_json_line(result)
    return 0


def cmd_append_card(args) -> int:
    from arbor_worker.append_card import append_flashcard
    from arbor_worker.library import LibraryError, assert_can_write
    from arbor_worker.study_progress import emit_json_line

    root = Path(args.root)
    emitter = EventEmitter(sys.stderr)
    try:
        assert_can_write(root)
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    try:
        card = append_flashcard(
            root,
            args.course,
            args.front,
            args.back,
            args.digest,
            heading=args.heading,
            page=args.page,
        )
    except (ValueError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    deck_rel = Path(args.course) / "study" / "flashcards.json"
    origins_rel = Path(args.course) / "study" / "origins.json"
    try:
        dirty_rels = [
            rel
            for rel in (deck_rel, origins_rel)
            if path_has_pending_changes(root, rel)
        ]
        if dirty_rels:
            commit_and_note(
                root,
                dirty_rels,
                f"study: {args.course} flashcard",
                emitter,
            )
            from arbor_worker.sync import maybe_sync_after_commit

            maybe_sync_after_commit(root, emitter)
    except GitStateError as error:
        print(str(error), file=sys.stderr)
        return 1
    emit_json_line(card)
    return 0


def cmd_chat(_args) -> int:
    from arbor_worker.chat import answer
    from arbor_worker.provider.base import ProviderError
    from arbor_worker.provider.registry import make_provider

    emitter = EventEmitter(sys.stdout)
    try:
        payload = json.load(sys.stdin)
        root = Path(payload["root"])
        # No course (absent or null) asks the whole library.
        course = payload.get("course")
        if course is not None and not isinstance(course, str):
            raise ValueError("invalid course")
        question = payload["question"]
        mode = payload["mode"]
        provider_name = payload["provider"]
        model = payload["model"]
        history = payload.get("history", [])
        budget_chars = int(payload.get("budget_chars", 12_000))
        if mode not in {"ask", "explain"}:
            raise ValueError(f"invalid mode: {mode!r}")
        digests_raw = payload.get("digests")
        if course is None and (digests_raw or payload.get("focus") is not None):
            raise ValueError("a library-wide ask takes no lectures or passage; ask the class")
        digests: list[str] | None = None
        if digests_raw is not None:
            if not isinstance(digests_raw, list):
                raise ValueError("invalid digests")
            if digests_raw:
                if not all(isinstance(item, str) for item in digests_raw):
                    raise ValueError("invalid digests")
                from arbor_worker.chat import resolve_chat_digest_paths

                digests = resolve_chat_digest_paths(root, course, digests_raw)
        focus_raw = payload.get("focus")
        focus = None
        if focus_raw is not None:
            from arbor_worker.chat import parse_chat_focus

            focus = parse_chat_focus(root, course, focus_raw)
        provider = make_provider(provider_name, root, source="chat")
        answer(
            root,
            course,
            history,
            question,
            mode,
            provider,
            model,
            budget_chars=budget_chars,
            digests=digests,
            focus=focus,
            emitter=emitter,
        )
    except ProviderError as error:
        emitter.error(message=str(error), **provider_failure_event_fields(error))
        return 1
    except (KeyError, TypeError, ValueError, FileNotFoundError) as error:
        emitter.error(message=str(error))
        return 1
    except Exception as error:
        emitter.error(message=str(error))
        return 1
    return 0


def _sync_report_json(report) -> dict:
    payload: dict = {"ok": report.ok, "action": report.action}
    if report.commit is not None:
        payload["commit"] = report.commit
    if report.files is not None:
        payload["files"] = report.files
    if report.head_changed:
        payload["head_changed"] = True
    return payload


def cmd_sync(args) -> int:
    from arbor_worker.sync import (
        GitSyncError,
        keep_links_as_files,
        remote_url,
        set_remote,
        set_shared,
        sync_root,
    )

    root = Path(args.root)
    if args.set_remote is not None:
        try:
            set_remote(root, args.set_remote)
        except GitSyncError as error:
            print(str(error), file=sys.stderr)
            return 1
        print(json.dumps({"remote": remote_url(root)}))
        return 0
    if args.shared is not None:
        try:
            set_shared(root, args.shared)
            keep_links_as_files(root)
        except GitSyncError as error:
            print(str(error), file=sys.stderr)
            return 1
        print(json.dumps({"shared": args.shared}))
        return 0
    if args.show:
        from arbor_worker import sync as sync_mod

        print(
            json.dumps(
                {
                    "remote": remote_url(root),
                    "shared": sync_mod._read_shared(root),
                    "sync_remote": sync_mod.sync_remote_name(root),
                    "remote_note": sync_mod.remote_note(root),
                    "last_synced_at": sync_mod.read_last_synced_at(root),
                }
            )
        )
        return 0
    if getattr(args, "if_enabled", False):
        return _cmd_sync_if_enabled(root)
    try:
        report = sync_root(root)
    except GitSyncError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(_sync_report_json(report)))
    return 2 if not report.ok and report.action == "conflict" else 0


def _cmd_sync_if_enabled(root: Path) -> int:
    """`sync --if-enabled`: the desktop's owed sync, with maybe_sync_after_commit's rules.

    Off or no remote is a no-op success that also forgets a sync-owed marker an
    earlier deferral left, since there is nothing to sync any more; a conflict emits
    sync_conflict and exits 2; any other failure exits 1 (the desktop shows it as a
    sync warning, not a job failure). It never defers for running jobs: the desktop
    calls it once the library is idle.
    """
    from arbor_worker.sync import sync_after_commit

    result = sync_after_commit(root, EventEmitter(sys.stdout), defer_while_jobs_run=False)
    if result.status in ("off", "no_remote"):
        clear_sync_owed(root)
        print(json.dumps({"ok": True, "action": "skipped", "reason": result.status}))
        return 0
    if result.status == "conflict":
        return 2
    if result.status == "failed":
        print(result.message, file=sys.stderr)
        return 1
    print(json.dumps(_sync_report_json(result.report)))
    return 0


def cmd_sync_abort(args) -> int:
    from arbor_worker.sync import GitSyncError, abort_sync

    root = Path(args.root)
    try:
        had_conflict = abort_sync(root)
    except GitSyncError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps({"ok": True, "action": "aborted", "had_conflict": had_conflict}))
    return 0


def cmd_sync_resolve(args) -> int:
    from arbor_worker.sync import GitSyncError, SyncConflictError, resolve_conflict

    root = Path(args.root)
    content = args.content
    if args.side == "edit" and content is None:
        content = sys.stdin.read()
    try:
        resolve_conflict(root, args.path, args.side, content=content)
    except (SyncConflictError, GitSyncError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps({"ok": True, "path": args.path}))
    return 0


def cmd_sync_continue(args) -> int:
    from arbor_worker.sync import GitSyncError, SyncConflictError, continue_sync

    root = Path(args.root)
    try:
        report = continue_sync(root)
    except SyncConflictError as error:
        print(str(error), file=sys.stderr)
        return 1
    except GitSyncError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(_sync_report_json(report)))
    if not report.ok and report.action == "conflict":
        return 2
    return 0


def cmd_library_create(args) -> int:
    from arbor_worker.library import LibraryError, create_shared_library
    from arbor_worker.sync import GitSyncError

    root = Path(args.root)
    try:
        doc = create_shared_library(root, name=args.name)
    except (LibraryError, GitSyncError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(doc))
    return 0


def cmd_library_join(args) -> int:
    from arbor_worker.library import LibraryError, join_library

    try:
        result = join_library(args.url, Path(args.dest))
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def cmd_library_show(args) -> int:
    from arbor_worker.library import LibraryError, current_role, load_library

    root = Path(args.root)
    try:
        doc = load_library(root)
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    if doc is None:
        print(json.dumps({"present": False}))
        return 0
    role = current_role(root)
    payload = {
        "present": True,
        "name": doc["name"],
        "created_by": doc["created_by"],
        "members": doc["members"],
        "provider": doc.get("provider"),
        "role": role,
    }
    print(json.dumps(payload))
    return 0


def cmd_library_members(args) -> int:
    from arbor_worker.library import LibraryError, set_library_members

    root = Path(args.root)
    try:
        members = json.loads(args.members)
    except json.JSONDecodeError:
        print("Invalid --members JSON", file=sys.stderr)
        return 1
    if not isinstance(members, list):
        print("Invalid --members JSON", file=sys.stderr)
        return 1
    try:
        doc = set_library_members(root, members)
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(doc))
    return 0


def cmd_library_provider(args) -> int:
    from arbor_worker.library import LibraryError, set_library_provider

    root = Path(args.root)
    if args.clear and (args.id is not None or args.model is not None):
        print("--clear is mutually exclusive with --id and --model", file=sys.stderr)
        return 1
    if not args.clear:
        if not args.id or not args.model:
            print("--id and --model are required unless --clear", file=sys.stderr)
            return 1
    try:
        if args.clear:
            doc = set_library_provider(root, None)
        else:
            doc = set_library_provider(root, {"id": args.id, "model": args.model})
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(doc))
    return 0


def cmd_course_meta(args) -> int:
    from arbor_worker.course_meta import CourseMetaError, apply_course_meta_fields
    from arbor_worker.library import LibraryError

    if args.course_meta_action != "set":
        print("Unknown course-meta action", file=sys.stderr)
        return 1
    root = Path(args.root)
    try:
        fields = json.loads(args.fields)
    except json.JSONDecodeError:
        print("Invalid --fields JSON", file=sys.stderr)
        return 1
    if not isinstance(fields, dict):
        print("Invalid --fields JSON", file=sys.stderr)
        return 1
    allowed = {"icon", "color", "exam_date", "units"}
    unknown = [k for k in fields if k not in allowed]
    if unknown:
        print(f"Unknown field(s) in --fields: {', '.join(unknown)}", file=sys.stderr)
        return 1
    if "icon" in fields and fields["icon"] is not None and not isinstance(fields["icon"], str):
        print("Invalid icon in --fields", file=sys.stderr)
        return 1
    if "color" in fields and fields["color"] is not None and not isinstance(fields["color"], str):
        print("Invalid color in --fields", file=sys.stderr)
        return 1
    if "exam_date" in fields and fields["exam_date"] is not None and not isinstance(
        fields["exam_date"], str
    ):
        print("Invalid exam_date in --fields", file=sys.stderr)
        return 1
    if "units" in fields and fields["units"] is not None and not isinstance(fields["units"], dict):
        print("Invalid units in --fields", file=sys.stderr)
        return 1
    try:
        courses = apply_course_meta_fields(root, args.course, fields)
    except (CourseMetaError, LibraryError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(courses))
    return 0


def _lecture_command_errors() -> tuple[type[Exception], ...]:
    """What `rename-lecture`, `apply-auto-names` and `split-source` refuse with: each ends in one
    line on stderr and exit 1, never a traceback."""
    from arbor_worker.lecture_rename import LECTURE_COMMAND_ERRORS

    return LECTURE_COMMAND_ERRORS


def cmd_rename_lecture(args) -> int:
    from arbor_worker.lecture_rename import rename_lecture

    try:
        result = rename_lecture(
            Path(args.root),
            args.course,
            args.digest,
            args.title,
            rename_source=not args.keep_source_name,
        )
    except _lecture_command_errors() as error:
        print(" ".join(str(error).split()), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def cmd_apply_auto_names(args) -> int:
    """`apply-auto-names`: name each flagged source after its lecture's title and print the
    moves as `[{from, to}]` (RFC I9). Prints `[]` when nothing moved, a job runs included.

    A source that can't be named doesn't stop the others. When any fails the exit code is 1, one
    line on stderr says why for each of them, and the moves made are still printed (when there are
    any): those sources keep their flag, so the next idle tries them again."""
    from arbor_worker.lecture_rename import AutoNameIncomplete, apply_auto_names

    try:
        result = apply_auto_names(Path(args.root))
    except AutoNameIncomplete as incomplete:
        if incomplete.moved:
            print(json.dumps(incomplete.moved))
        for _path, line in incomplete.failures:
            print(line, file=sys.stderr)
        return 1
    except _lecture_command_errors() as error:
        print(" ".join(str(error).split()), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def cmd_split_source(args) -> int:
    """`split-source`: New lecture. Move a source of the class to `<name>-2.<ext>` and print
    `{from, to}` (RFC I8). The desktop runs it as a library-wide job, so no job check here."""
    from arbor_worker.lecture_rename import split_source

    try:
        result = split_source(Path(args.root), args.course, args.path)
    except _lecture_command_errors() as error:
        print(" ".join(str(error).split()), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


# Every study file a Replace can change. The commit looks at all of them, not only at the ones
# this run changed: a run that stopped before its commit already changed some, so a second
# run's plan has nothing left to write there while they are still uncommitted.
REPLACE_STUDY_FILES = ("flashcards.json", "quiz.json", "concepts.json", "manifest.json", "origins.json")


class LectureReplaceError(ArborError):
    """`replace-lecture` refused: the lecture, its source or its files can't be replaced."""

    code = "LECTURE_REPLACE_REFUSED"


def _plan_replace(root: Path, course: str, key: str):
    """Everything `replace_lecture` checks, and the study removal it plans. Reads only, so a
    refusal changes nothing on disk."""
    from arbor_worker.course_manifest import CourseManifest
    from arbor_worker.lecture_rename import is_inside_library
    from arbor_worker.skills.lecture_reset import plan_study_removal
    from arbor_worker.source_flags import _read_raw, flags_path
    from arbor_worker.study_progress import assert_progress_readable
    from arbor_worker.sync import _merge_in_progress, _rebase_in_progress

    course_dir = root / course
    if not (course_dir / key).is_file():
        raise LectureReplaceError(f"Lecture not found: {course}/{key}")
    not_a_manifest = f"Couldn't read {course}/arbor-course.json: it isn't a course manifest."
    try:
        manifest = CourseManifest.load(course_dir)
        all_records = manifest.records()
    except (OSError, ValueError) as error:
        raise LectureReplaceError(f"Couldn't read {course}/arbor-course.json: {' '.join(str(error).split())}")
    except (TypeError, AttributeError):  # valid JSON of another shape: [], {"records": 5}
        raise LectureReplaceError(not_a_manifest)
    if not all(isinstance(r, dict) for r in all_records):
        raise LectureReplaceError(not_a_manifest)
    records = [r for r in all_records if r.get("digest_file") == key]
    source_rel = records[-1].get("source_path") if records else None
    if not isinstance(source_rel, str) or not source_rel:
        raise LectureReplaceError("This lecture has no source file to rebuild it from.")
    # Only digest files on disk are lectures: deleting the extra lecture's file lifts this.
    lectures = {
        r.get("digest_file")
        for r in all_records
        if r.get("source_path") == source_rel
        and isinstance(r.get("digest_file"), str)
        and (course_dir / r["digest_file"]).is_file()
    }
    if lectures - {key}:
        raise LectureReplaceError(
            "This file has more than one lecture. Delete the extra lecture's file first"
        )
    if not is_inside_library(root, source_rel):
        # The manifest is a file anyone can edit: a path that points elsewhere must not stand
        # in for the lecture's source, and no flag is keyed by it.
        raise LectureReplaceError("The lecture's source file isn't inside the library.")
    if not (root / source_rel).is_file():
        # Replace only runs once the new file is in place (Q42): without it there is
        # nothing to rebuild from, and the cards would be removed for good.
        raise LectureReplaceError(
            "The lecture's source file isn't in the library. Import the new file before replacing the lecture."
        )
    # Git refuses the commit that ends a Replace in each of these states, after the removals are
    # written: a sync that stopped on a conflict leaves a merge or rebase open (the library is on
    # hold), a cherry-pick or revert can be left open, and a crashed git leaves its index lock.
    git_dir = root / ".git"
    if _merge_in_progress(root) or _rebase_in_progress(root):
        raise LectureReplaceError(
            "The library has an unfinished merge or rebase. Finish or abort it, then replace the lecture."
        )
    if (git_dir / "CHERRY_PICK_HEAD").exists() or (git_dir / "REVERT_HEAD").exists():
        raise LectureReplaceError(
            "The library has an unfinished cherry-pick or revert. Finish or abort it, then replace the lecture."
        )
    if (git_dir / "index.lock").exists():
        raise LectureReplaceError(
            "Another git command is running, or one stopped and left .git/index.lock. "
            "Wait for it, or remove that file if none is running, then replace the lecture."
        )
    assert_progress_readable(root, course)
    # The flags change last, after the removals are committed: a damaged file found then
    # would leave the cards gone and the rebuild never flagged. `update_flags` refuses a
    # damaged file the same way, so check it now, while a refusal still changes nothing.
    _read_raw(flags_path(root), strict=True)
    return source_rel, plan_study_removal(course_dir, course, key)


def replace_lecture(
    root: Path,
    course: str,
    digest: str,
    *,
    now=None,
    runner=subprocess.run,
) -> dict:
    """Reset one lecture so it can be rebuilt from a new file (RFC I5, D4, D18).

    Removes the lecture's cards, quiz questions and concept-map entries, this user's progress
    for them and the lecture's hand-set title; appends a `lecture_reset` row to this machine's
    history; commits what changed as `lecture: replace <class>/<digest>`; then swaps the
    source's `replace_pending` flag for `rebuild`. The flags change last, so a run that fails
    leaves `replace_pending` set and can simply be run again. The digest, its parts and the
    manifest are not touched: the rebuild replaces them.

    Whether a job runs is the caller's check (the desktop registers this command as a
    library-wide job), so it is not looked at here.

    Lock order, which every taker of two of these locks must keep: `progress_lock` (this
    class), then `repo_lock` (the library's git lock), then `study_artifact_lock`, with the
    flags file's own lock last and held only inside `update_flags`. `study-plan toggle` holds
    `progress_lock` while its commit takes `repo_lock`; none of these locks has a timeout, so
    taking `repo_lock` first and `progress_lock` second would deadlock against a toggle.
    The study lock is held from the second plan of the new deck, quiz and map to the commit,
    so a card `append-card` adds meanwhile waits for it and lands on the new deck (it holds
    that lock for its own writes only, and commits after releasing it, so it never waits for
    `repo_lock` while holding it).
    """
    from arbor_worker.course_meta import (
        COURSES_REL,
        _COURSE_META_LOCK,
        _courses_path,
        _is_git_work_tree,
        _read_full_document,
        _validate_path_component,
        _write_courses_atomic,
    )
    from arbor_worker.gitstate import commit_batch
    from arbor_worker.lecture_rename import _finish_earlier_moves, digest_key
    from arbor_worker.library import assert_can_write
    from arbor_worker.machine import machine_id
    from arbor_worker.skills.lecture_reset import lecture_study_removal
    from arbor_worker.source_flags import update_flags
    from arbor_worker.study_progress import (
        history_file_path,
        lecture_removed_ids_unlocked,
        progress_lock,
        progress_path,
        remove_lecture_progress_unlocked,
        reset_lecture_history,
    )

    root = Path(root)
    _validate_path_component(course, "course name")
    key = digest_key(course, digest)
    assert_can_write(root, runner)
    _plan_replace(root, course, key)  # refuse before taking any lock

    with progress_lock(root, course), repo_lock(root):
        # A move a killed worker left in this class is finished first (D15, D19): left for later,
        # it would pin its old title back on the lecture this Replace resets.
        _finish_earlier_moves(root, course, runner)
        source_rel, planned = _plan_replace(root, course, key)  # again: a sync may have run since
        # The row names every id the Replace removes, this user's old progress entries too: it is
        # what other users' readers use to skip their own entries for the same items.
        removed_cards, removed_questions = lecture_removed_ids_unlocked(
            root, course, key, card_ids=planned.cards, question_ids=planned.questions
        )
        reset_lecture_history(
            root, course, key, now=now, card_ids=removed_cards, question_ids=removed_questions
        )
        progress = remove_lecture_progress_unlocked(
            root, course, key, card_ids=planned.cards, question_ids=planned.questions
        )
        # Planned again, and written, under one hold of the study lock (see the lock order
        # above): a card `append-card` added since `planned` is in this plan, not overwritten.
        with lecture_study_removal(root, root / course, course, key) as study:
            study.apply()
            with _COURSE_META_LOCK:
                courses_path = _courses_path(root)
                doc = _read_full_document(courses_path)
                entry = doc["courses"].get(course)
                titles = entry.get("titles") if isinstance(entry, dict) else None
                if isinstance(titles, dict) and key in titles:
                    titles = {k: v for k, v in titles.items() if k != key}
                    entry = {k: v for k, v in entry.items() if k != "titles"}
                    if titles:
                        entry["titles"] = titles
                    doc["courses"][course] = entry
                    _write_courses_atomic(courses_path, doc)
            try:
                from arbor_worker.indexer import index_courses

                index_courses(root, [course])
            except Exception:  # noqa: BLE001 - the search index is a cache; the rebuild's update refreshes it
                pass
            if _is_git_work_tree(root, runner):
                candidates = [
                    COURSES_REL,
                    progress_path(root, course).relative_to(root),
                    Path(course) / "study" / "progress.json",  # the pre-per-user file, moved aside on first read
                    history_file_path(root, course, machine_id(root)).relative_to(root),
                    *(Path(course) / "study" / name for name in REPLACE_STUDY_FILES),
                ]
                # Only paths git sees a change in: an untracked file or an ignored one would
                # make `git add` fail, and a path this run left alone has nothing to commit.
                changed = [p for p in candidates if path_has_pending_changes(root, p, runner=runner)]
                if changed:
                    commit_batch(root, changed, f"lecture: replace {course}/{key}", runner=runner)
        update_flags(root, source_rel, set=["rebuild"], clear=["replace_pending"])
    return {
        "digest_file": key,
        "removed": {
            "cards": len(study.cards),
            "questions": len(study.questions),
            "nodes": study.nodes,
            "progress": progress,
        },
    }


def cmd_replace_lecture(args) -> int:
    from arbor_worker.course_meta import CourseMetaError
    from arbor_worker.lecture_rename import LectureRenameError
    from arbor_worker.library import LibraryError
    from arbor_worker.study_progress import StudyProgressError, parse_utc_now

    try:
        now = parse_utc_now(args.now) if getattr(args, "now", None) else None
        result = replace_lecture(Path(args.root), args.course, args.digest, now=now)
    except (
        ArborError,
        LectureRenameError,
        CourseMetaError,
        LibraryError,
        GitStateError,
        StudyProgressError,
        OSError,
        ValueError,
    ) as error:
        print(" ".join(str(error).split()), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def cmd_classify_import(args) -> int:
    """Print the I4 content check for each file in `--files-file`. Reads only (D17)."""
    from arbor_worker.errors import ArborError
    from arbor_worker.import_check import classify_import

    try:
        paths = json.loads(Path(args.files_file).read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        print(f"Couldn't read the files list: {error}", file=sys.stderr)
        return 1
    if not isinstance(paths, list) or not all(isinstance(p, str) for p in paths):
        print("The files list must be a JSON array of paths.", file=sys.stderr)
        return 1
    root = Path(args.root)
    try:
        settings = load_settings(root)
    except (OSError, ValueError) as error:
        print(f"Couldn't read the library's settings: {error}", file=sys.stderr)
        return 1
    except AttributeError:  # valid JSON that is not an object has no keys to read
        print("Couldn't read the library's settings: settings.json is not a JSON object", file=sys.stderr)
        return 1
    try:
        result = classify_import(root, args.course, paths, args.subfolder, settings)
    except (ArborError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def cmd_library_migrate(args) -> int:
    from arbor_worker.gitstate import commit_batch
    from arbor_worker.library import (
        LIBRARY_REL,
        LibraryError,
        assert_can_write,
        library_needs_member_migration,
        load_library,
        migrate_library_file,
    )

    root = Path(args.root)
    path = root / LIBRARY_REL
    if not path.is_file():
        print("No shared library at this folder.", file=sys.stderr)
        return 1
    needs = library_needs_member_migration(root)
    if needs:
        try:
            assert_can_write(root)
        except LibraryError as error:
            print(str(error), file=sys.stderr)
            return 1
        before = path.read_bytes()
        try:
            doc = migrate_library_file(root)
        except LibraryError as error:
            print(str(error), file=sys.stderr)
            return 1
        after = path.read_bytes()
        if before != after:
            commit_batch(root, [Path(LIBRARY_REL)], "library: migrate members")
        print(json.dumps(doc))
        return 0
    try:
        doc = load_library(root)
    except LibraryError as error:
        print(str(error), file=sys.stderr)
        return 1
    if doc is None:
        print("No shared library at this folder.", file=sys.stderr)
        return 1
    print(json.dumps(doc))
    return 0
