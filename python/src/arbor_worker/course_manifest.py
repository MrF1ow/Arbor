from __future__ import annotations

import copy
import json
import os
import uuid
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Literal

FingerprintKind = Literal["pdf_image", "pptx_text", "pptx_image", "docx_text"]


@dataclass(frozen=True)
class SourceFingerprintState:
    source_hash: str
    page_count: int
    fingerprint_kind: FingerprintKind
    page_fingerprints: list[str]
    updated_at: str


@dataclass(frozen=True)
class DigestRecord:
    source_path: str
    source_hash: str
    page_count: int
    start_page: int
    end_page: int
    digest_file: str
    model_id: str
    processing_path: str
    generate_mode: str
    chunk_count: int | None
    digested_at: str
    page_markers_version: int | None = None


class CourseManifest:
    FILENAME = "arbor-course.json"

    def __init__(self, course_dir: Path, data: dict):
        self.course_dir = Path(course_dir)
        self.data = data

    @property
    def path(self) -> Path:
        return self.course_dir / self.FILENAME

    @classmethod
    def load(cls, course_dir: Path) -> "CourseManifest":
        course_dir = Path(course_dir)
        path = course_dir / cls.FILENAME
        if path.is_file():
            manifest = cls(course_dir, json.loads(path.read_text()))
            manifest._drop_stale_lectures()
            return manifest
        return cls(course_dir, {"version": 1, "records": []})

    def save(self) -> None:
        """Write the manifest atomically: a temp file in the same directory, then a rename.

        A crash or error before the rename leaves the previous file whole, and the
        manifest carries the only list of a lecture's parts.
        """
        self.course_dir.mkdir(parents=True, exist_ok=True)
        tmp = self.path.with_name(f".{self.FILENAME}.tmp-{os.getpid()}-{uuid.uuid4().hex[:8]}")
        try:
            tmp.write_text(json.dumps(self.data, indent=2) + "\n")
            os.replace(tmp, self.path)
        finally:
            tmp.unlink(missing_ok=True)

    def snapshot(self) -> dict:
        """A deep copy of the manifest data, for restore() after a cancelled source."""
        return copy.deepcopy(self.data)

    def restore(self, snapshot: dict) -> None:
        self.data = copy.deepcopy(snapshot)

    def synthesis_pending(self) -> bool:
        """True when a cancel skipped the course notebook after new digests landed.

        The next Update rebuilds course.md from every digest and clears the flag.
        Manifests written before the flag existed simply lack the key.
        """
        return bool(self.data.get("synthesis_pending", False))

    def set_synthesis_pending(self, pending: bool) -> None:
        if pending:
            self.data["synthesis_pending"] = True
        else:
            self.data.pop("synthesis_pending", None)

    def records(self) -> list[dict]:
        return list(self.data.get("records", []))

    def record(self, rec: DigestRecord) -> None:
        self.data.setdefault("version", 1)
        self.data.setdefault("records", []).append(asdict(rec))

    def latest_for(self, source_path: str) -> dict | None:
        matches = [r for r in self.records() if r.get("source_path") == source_path]
        if not matches:
            return None
        return matches[-1]

    def source_paths(self) -> set[str]:
        """Every source path the manifest names: a record's `source_path` or a `sources` key.

        A source whose file was deleted after its digest is still named here, so its path is
        not free for another file to take.
        """
        paths = {r["source_path"] for r in self.records() if isinstance(r.get("source_path"), str)}
        paths.update(self.data.get("sources", {}))
        return paths

    def move_source(self, old_path: str, new_path: str) -> None:
        """Point every record, and the `sources` entry, of `old_path` at `new_path`.

        Nothing happens when the manifest does not name `old_path`.
        """
        for rec in self.data.get("records", []):
            if rec.get("source_path") == old_path:
                rec["source_path"] = new_path
        sources = self.data.get("sources")
        if isinstance(sources, dict) and old_path in sources:
            sources[new_path] = sources.pop(old_path)

    def stamp_latest(self, source_path: str, source_hash: str, page_count: int) -> None:
        """Put the file as it is now on the source's latest record (a job that only dropped parts).

        A shorter file digests no page, so no record carries its hash; without this the source
        would stay pending (`is_current` reads the latest record). Nothing happens when the
        source has no record.
        """
        records = self.data.get("records", [])
        for rec in reversed(records):
            if rec.get("source_path") == source_path:
                rec["source_hash"] = source_hash
                rec["page_count"] = page_count
                return

    def is_current(self, source_path: str, source_hash: str) -> bool:
        latest = self.latest_for(source_path)
        if latest is None or latest.get("source_hash") != source_hash:
            return False
        stored = self.get_source(source_path)
        if stored is None:
            return True
        if stored.source_hash != source_hash:
            return False
        fps = list(stored.page_fingerprints)
        if len(fps) < stored.page_count:
            return False
        return all(fps[i] for i in range(stored.page_count))

    def lectures(self) -> dict[str, dict]:
        """The `lectures` map: {digest_file: {digest_sha, parts: [{start, end, file, kind}]}}.

        Manifests written before lectures existed lack the key and give {}.
        """
        return copy.deepcopy(self.data.get("lectures", {}))

    def get_lecture(self, digest_file: str) -> dict | None:
        entry = self.data.get("lectures", {}).get(digest_file)
        return copy.deepcopy(entry) if entry is not None else None

    def set_lecture(self, digest_file: str, entry: dict) -> None:
        self.data["version"] = 2
        self.data.setdefault("lectures", {})[digest_file] = copy.deepcopy(entry)

    def drop_lecture(self, digest_file: str) -> None:
        self.data.get("lectures", {}).pop(digest_file, None)
        self._forget_empty_lectures()

    def _drop_stale_lectures(self) -> None:
        """Drop a `lectures` entry whose digest file has no record (I1).

        A `lectures` value that isn't a map (a hand edit, a bad merge), and an entry that isn't
        one, are dropped the same way: they would otherwise raise on every load.
        """
        lectures = self.data.get("lectures")
        if "lectures" in self.data and not isinstance(lectures, dict):
            del self.data["lectures"]
            return
        if not lectures:
            self._forget_empty_lectures()
            return
        known = {r.get("digest_file") for r in self.data.get("records", [])}
        for digest_file in [d for d, e in lectures.items() if d not in known or not isinstance(e, dict)]:
            del lectures[digest_file]
        self._forget_empty_lectures()

    def _forget_empty_lectures(self) -> None:
        # An empty map is never written, so a manifest with no lectures is byte-identical
        # to one written before the key existed.
        if "lectures" in self.data and not self.data["lectures"]:
            del self.data["lectures"]

    def digest_files(self) -> list[str]:
        seen: list[str] = []
        for rec in sorted(self.records(), key=lambda r: (r.get("digested_at", ""), r.get("digest_file", ""))):
            name = rec.get("digest_file")
            if name and name not in seen:
                seen.append(name)
        return seen

    def read_digests(self) -> list[tuple[str, str]]:
        out: list[tuple[str, str]] = []
        for rel in self.digest_files():
            path = self.course_dir / rel
            if path.is_file():
                out.append((Path(rel).name, path.read_text()))
        return out

    def sources(self) -> dict[str, SourceFingerprintState]:
        raw = self.data.get("sources", {})
        out: dict[str, SourceFingerprintState] = {}
        for rel_path, entry in raw.items():
            out[rel_path] = SourceFingerprintState(
                source_hash=entry["source_hash"],
                page_count=int(entry["page_count"]),
                fingerprint_kind=entry["fingerprint_kind"],
                page_fingerprints=list(entry["page_fingerprints"]),
                updated_at=entry["updated_at"],
            )
        return out

    def get_source(self, rel_path: str) -> SourceFingerprintState | None:
        return self.sources().get(rel_path)

    def set_source(self, rel_path: str, state: SourceFingerprintState) -> None:
        self.data["version"] = 2
        self.data.setdefault("sources", {})[rel_path] = asdict(state)
