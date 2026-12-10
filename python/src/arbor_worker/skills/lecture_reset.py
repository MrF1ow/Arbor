"""Take one lecture out of a class's study files (RFC D4, D18, Q29, Q40, Q56).

Replace removes the cards and quiz questions whose source is the lecture, and the lecture
from every concept-map node and edge. This module plans that against the files on disk
without writing (`plan_study_removal`), so a refusal changes nothing, then applies it.
`lecture_study_removal` does both under the class's study lock: the plan is the text that is
written, so nothing another command writes in between (a card added by hand) is overwritten.

A deck, quiz or map left with nothing in it is deleted as a file, because the schemas
refuse an empty one. A `study/manifest.json` entry names the file it was generated into
and holds a hash of the digests, which a Replace does not change until the rebuild. An entry
of a deleted file goes. An entry of a file that stays is kept, with a hash that matches no
digests: left as it was, "Make cards" would be skipped as up to date, and with the entry
gone the desktop's "Digests updated since last generation." banner (`study_artifact_stale`),
which says nothing for a skill with no entry, would never show.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import TypeVar

from pydantic import BaseModel, ValidationError

from arbor_worker.errors import ArborError
from arbor_worker.schemas.study.concepts import ConceptGraph
from arbor_worker.schemas.study.flashcards import FlashcardDeck
from arbor_worker.schemas.study.quiz import QuizPack
from arbor_worker.skills.concepts import remove_lecture_from_graph
from arbor_worker.skills.flashcards import (
    load_study_origins,
    remove_lecture_cards,
    study_artifact_lock,
    write_study_artifact_json,
    write_study_origins,
)
from arbor_worker.skills.manifest import ManifestArtifact, StudyManifest, load_manifest, write_manifest
from arbor_worker.skills.quiz import remove_lecture_questions

STUDY_FILE_UNREADABLE = "STUDY_FILE_UNREADABLE"

# The hash of a manifest entry whose file Replace rewrote. A sha256 is 64 hex digits, so this
# is never the hash of any digests: the desktop reads the skill as stale and generate runs.
REPLACED_CONTENT_HASH = "lecture-replaced"

_Model = TypeVar("_Model", bound=BaseModel)


class StudyFileError(ArborError):
    code = STUDY_FILE_UNREADABLE


@dataclass
class StudyRemoval:
    """What Replace takes out of a class's study files, planned and not yet written."""

    course: str
    cards: list[str] = field(default_factory=list)
    questions: list[str] = field(default_factory=list)
    nodes: int = 0
    edges: int = 0
    _steps: list[Callable[[], None]] = field(default_factory=list, repr=False)

    def apply(self) -> None:
        """Write the plan. The caller holds the class's study lock (`lecture_study_removal`).
        The manifest entries go first: if a later step fails, "Make cards" runs again rather
        than being skipped as up to date, and Replace can be run again."""
        for step in self._steps:
            step()


@contextmanager
def lecture_study_removal(
    root: Path, course_dir: Path, course: str, digest_key: str
) -> Iterator[StudyRemoval]:
    """Plan taking the lecture out of the class's study files and hold `study_artifact_lock`
    until the caller leaves the block: call `apply()` inside it. Planned before the lock, the
    new deck would be written over a card `append-card` added in between, and its origin."""
    with study_artifact_lock(root, course):
        yield plan_study_removal(course_dir, course, digest_key)


def plan_study_removal(course_dir: Path, course: str, digest_key: str) -> StudyRemoval:
    """Plan taking the lecture `digest_key` (`digests/x.md`) out of `<course_dir>/study/`.

    Reads only. Raises StudyFileError when a study file it has to change can't be read.
    """
    study = course_dir / "study"
    plan = StudyRemoval(course=course)
    changed_files: set[str] = set()
    deleted_files: set[str] = set()
    artifact_steps: list[Callable[[], None]] = []

    def stage(path: Path, remaining: BaseModel | None, dump: Callable[[BaseModel], str]) -> None:
        changed_files.add(path.name)
        if remaining is None:
            deleted_files.add(path.name)
            artifact_steps.append(path.unlink)
        else:
            text = dump(remaining)
            artifact_steps.append(lambda: write_study_artifact_json(path, text))

    def dump_json(model: BaseModel) -> str:
        return json.dumps(model.model_dump(mode="json", by_alias=True), indent=2) + "\n"

    deck_path = study / "flashcards.json"
    if deck_path.is_file():
        deck = _load_model(FlashcardDeck, deck_path, course)
        remaining_deck, plan.cards = remove_lecture_cards(deck, course, digest_key)
        if plan.cards:
            stage(deck_path, remaining_deck, dump_json)

    quiz_path = study / "quiz.json"
    if quiz_path.is_file():
        pack = _load_model(QuizPack, quiz_path, course)
        remaining_pack, plan.questions = remove_lecture_questions(pack, course, digest_key)
        if plan.questions:
            stage(quiz_path, remaining_pack, dump_json)

    concepts_path = study / "concepts.json"
    if concepts_path.is_file():
        graph = _load_model(ConceptGraph, concepts_path, course)
        removal = remove_lecture_from_graph(graph, course, digest_key)
        plan.nodes, plan.edges = removal.nodes, removal.edges
        if removal.changed:
            stage(concepts_path, removal.graph, dump_json)

    manifest_step = _plan_manifest(study / "manifest.json", changed_files, deleted_files, course)
    origins_step = _plan_origins(study / "origins.json", {*plan.cards, *plan.questions})
    plan._steps = [s for s in (manifest_step, origins_step) if s is not None] + artifact_steps
    return plan


def _plan_manifest(
    path: Path, changed_files: set[str], deleted_files: set[str], course: str
) -> Callable[[], None] | None:
    if not changed_files or not path.is_file():
        return None
    try:
        manifest = load_manifest(path)
    except (OSError, ValueError) as error:
        raise StudyFileError(_unreadable(course, path, error)) from error
    artifacts: dict[str, ManifestArtifact] = {}
    for name, artifact in manifest.artifacts.items():
        if artifact.file in deleted_files:
            continue
        if artifact.file in changed_files:
            artifact = artifact.model_copy(update={"content_sha256": REPLACED_CONTENT_HASH})
        artifacts[name] = artifact
    if artifacts == manifest.artifacts:
        return None
    left = StudyManifest(version=manifest.version, artifacts=artifacts)
    return lambda: write_manifest(path, left)


def _plan_origins(path: Path, ids: set[str]) -> Callable[[], None] | None:
    if not ids or not path.is_file():
        return None
    try:
        items = load_study_origins(path)
    except (OSError, ValueError):
        return None  # a damaged origins file is left for the next generate run to report
    left = {item_id: origin for item_id, origin in items.items() if item_id not in ids}
    if len(left) == len(items):
        return None
    return lambda: write_study_origins(path, left)


def _load_model(model: type[_Model], path: Path, course: str) -> _Model:
    try:
        return model.model_validate_json(path.read_text(encoding="utf-8"))
    except (OSError, ValueError, ValidationError) as error:
        raise StudyFileError(_unreadable(course, path, error)) from error


def _unreadable(course: str, path: Path, error: Exception) -> str:
    reason = " ".join(str(error).split())[:120]
    return f"Couldn't read {course}/study/{path.name}: {reason}. Fix or delete it, then try again."
