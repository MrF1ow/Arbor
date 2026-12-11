import io
import contextlib
import json as _json
from pathlib import Path

import pytest

from arbor_worker import cli


def run(argv):
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()


def test_version_flag():
    code, out, _ = run(["--version"])
    assert code == 0
    assert "0.6.2" in out


def test_subcommands_registered():
    parser = cli.build_parser()
    actions = [a for a in parser._actions if getattr(a, "choices", None)]
    choices = set()
    for a in actions:
        choices.update(a.choices.keys())
    assert {
        "check-auth",
        "list-models",
        "list-providers",
        "update",
        "plan-update",
        "generate",
        "classify-import",
        "replace-lecture",
        "apply-auto-names",
        "split-source",
    }.issubset(choices)
    assert "embed" not in choices
    assert "embed-search" not in choices


def test_list_models_default(tmp_path):
    code, out, _ = run(["list-models", "--root", str(tmp_path)])
    assert code == 0
    data = _json.loads(out)
    assert "models" in data and len(data["models"]) >= 1
    assert {"id", "label"} <= set(data["models"][0].keys())


def test_check_auth_prints_json_when_codex_probe_raises(monkeypatch):
    def boom():
        raise RuntimeError("sidecar exploded")

    monkeypatch.setattr("arbor_worker.commands.check_codex_auth", boom)
    code, out, _ = run(["check-auth"])
    data = _json.loads(out)
    assert code == 1
    assert data["authenticated"] is False
    assert "sidecar exploded" in data["reason"]
    assert "docs_url" in data


def _knowledge_repo_with_pdf(tmp_path, pages=1, name="Biology/mega.pdf"):
    import subprocess

    import fitz

    root = tmp_path / "K"
    root.mkdir()
    subprocess.run(["git", "-C", str(root), "init", "-q"], check=True)
    subprocess.run(["git", "-C", str(root), "config", "user.email", "t@a.b"], check=True)
    subprocess.run(["git", "-C", str(root), "config", "user.name", "T"], check=True)
    (root / ".gitignore").write_text("_arbor_cache/\n")
    subprocess.run(["git", "-C", str(root), "add", ".gitignore"], check=True)
    subprocess.run(["git", "-C", str(root), "commit", "-q", "-m", "init"], check=True)

    target = root / name
    target.parent.mkdir(parents=True, exist_ok=True)
    doc = fitz.open()
    for i in range(pages):
        doc.new_page().insert_text((72, 72), f"page {i + 1}")
    doc.save(str(target))
    doc.close()
    return root


def _marked_fake_md(start: int, end: int) -> str:
    body = (
        "# Lecture\n## Overview\nThis is a fake digest overview long enough to validate.\n"
        "## Key Concepts\n- concept\n## Important Details\n- detail\n"
        "## Questions to Review\n- question?\n"
    )
    return (
        f"<!-- arbor-pages:{start}-{end} -->\n"
        f"{body.rstrip()}\n"
        f"<!-- /arbor-pages:{start}-{end} -->\n"
    )


def test_plan_update_lists_pending_sources(tmp_path):
    root = _knowledge_repo_with_pdf(tmp_path, pages=3)
    code, out, _ = run(["plan-update", "--root", str(root)])
    assert code == 0
    data = _json.loads(out)
    assert data["pending"][0]["path"] == "Biology/mega.pdf"
    assert data["pending"][0]["page_count"] == 3
    assert data["pending"][0]["suggested_ranges"] == []
    assert data["pending"][0]["alignment_status"] == "ambiguous"
    assert "suggested_start_page" not in data["pending"][0]


def test_plan_update_names_courses_whose_notebook_a_cancel_left_unbuilt(tmp_path):
    from arbor_worker.course_manifest import CourseManifest

    root = tmp_path / "K"
    course = root / "Cardiology"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "2026-11-20.md").write_text("# Lecture\n## Overview\nBody.\n")
    manifest = CourseManifest.load(course)
    manifest.record(
        _digest_record_for_cli("Cardiology/a.pdf", "digests/2026-11-20.md")
    )
    manifest.set_synthesis_pending(True)
    manifest.save()

    code, out, _ = run(["plan-update", "--root", str(root)])

    assert code == 0
    data = _json.loads(out)
    assert data["pending"] == []
    assert data["synthesis_pending"] == ["Cardiology"]


def _digest_record_for_cli(source_path: str, digest_file: str):
    from arbor_worker.course_manifest import DigestRecord

    return DigestRecord(
        source_path=source_path,
        source_hash="h",
        page_count=1,
        start_page=1,
        end_page=1,
        digest_file=digest_file,
        model_id="m",
        processing_path="pdf_images",
        generate_mode="single",
        chunk_count=None,
        digested_at="2026-11-20T00:00:00+00:00",
    )


def test_update_with_plan_file_applies_ranges(tmp_path, monkeypatch):
    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(3, 4))
    root = _knowledge_repo_with_pdf(tmp_path, pages=4)
    plan_file = tmp_path / "plan.json"
    plan_file.write_text(
        _json.dumps({"selections": [{"path": "Biology/mega.pdf", "ranges": [[3, 4]]}]})
    )

    code, out, _ = run(
        [
            "update",
            "--root", str(root),
            "--model", "m",
            "--provider", "fake",
            "--plan", str(plan_file),
        ]
    )
    assert code == 0
    manifest = _json.loads((root / "Biology" / "arbor-course.json").read_text())
    assert manifest["records"][0]["start_page"] == 3
    assert manifest["records"][0]["end_page"] == 4
    assert (root / "Biology" / "course.md").is_file()


def test_update_with_an_empty_selection_plan_rebuilds_a_pending_notebook(tmp_path, monkeypatch):
    # What the desktop's Update knowledge writes when no file is pending but a notebook is owed.
    from arbor_worker.course_manifest import CourseManifest

    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 1))
    root = _knowledge_repo_with_pdf(tmp_path, pages=1)
    code, _, _ = run(["update", "--root", str(root), "--model", "m", "--provider", "fake"])
    assert code == 0
    course = root / "Biology"
    manifest = CourseManifest.load(course)
    manifest.set_synthesis_pending(True)
    manifest.save()
    (course / "course.md").write_text("# Old notebook\n")
    plan_file = tmp_path / "plan.json"
    plan_file.write_text(_json.dumps({"selections": []}))

    code, out, _ = run(
        [
            "update",
            "--root", str(root),
            "--model", "m",
            "--provider", "fake",
            "--plan", str(plan_file),
        ]
    )

    assert code == 0
    types = [_json.loads(line)["type"] for line in out.splitlines() if line.strip()]
    assert "course_synthesis_done" in types and "nothing_to_process" not in types
    assert (course / "course.md").read_text() != "# Old notebook\n"
    assert "synthesis_pending" not in _json.loads((course / "arbor-course.json").read_text())


def test_update_without_plan_processes_everything(tmp_path, monkeypatch):
    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 2))
    root = _knowledge_repo_with_pdf(tmp_path, pages=2)
    code, _, _ = run(
        ["update", "--root", str(root), "--model", "m", "--provider", "fake"]
    )
    assert code == 0
    manifest = _json.loads((root / "Biology" / "arbor-course.json").read_text())
    assert manifest["records"][0]["start_page"] == 1
    assert manifest["records"][0]["end_page"] == 2
    assert manifest["version"] == 2


def test_update_codex_unauthenticated(tmp_path, monkeypatch):
    from arbor_worker.auth import AuthResult

    root = tmp_path / "K"
    root.mkdir()
    d = root / "Biology"
    d.mkdir(parents=True)
    (d / "source.pdf").write_bytes(b"not-a-real-pdf")

    monkeypatch.setattr(
        "arbor_worker.commands.check_codex_auth",
        lambda: AuthResult(False, "Not logged in"),
    )

    code, out, _ = run(["update", "--root", str(root), "--model", "m", "--provider", "codex"])
    assert code == 3
    events = [_json.loads(line) for line in out.splitlines() if line.strip()]
    assert [e["type"] for e in events] == ["auth_failed"]
    assert events[0]["reason"] == "Not logged in"
    assert not (d / "course.md").exists()


# --- parallel jobs: two worker processes in one library (plan P1) ---


def test_two_concurrent_no_commit_updates_then_serial_commit_written_leave_a_clean_tree(
    tmp_path, monkeypatch
):
    import os
    import subprocess
    import sys
    import threading
    import time

    import fitz

    root = _knowledge_repo_with_pdf(tmp_path, pages=1, name="Alpha/a1.pdf")
    for rel in ("Alpha/a2.pdf", "Beta/b1.pdf", "Beta/b2.pdf"):
        target = root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        doc = fitz.open()
        doc.new_page().insert_text((72, 72), rel)
        doc.save(str(target))
        doc.close()
    env = {
        **os.environ,
        "ARBOR_FAKE_MD": _marked_fake_md(1, 1),
        # Hold each process open at its class notebook, so both are in flight together.
        "ARBOR_FAKE_BLOCK_ON": "assembling the single study notebook",
    }

    class Worker:
        def __init__(self, course: str) -> None:
            self.course = course
            self.cancel = tmp_path / f"cancel-{course}.flag"
            plan = tmp_path / f"plan-{course}.json"
            plan.write_text(_json.dumps({"selections": [], "courses": [course]}))
            self.lines: list[str] = []
            self.proc = subprocess.Popen(
                [
                    sys.executable, "-m", "arbor_worker", "update",
                    "--root", str(root), "--model", "m", "--provider", "fake",
                    "--no-commit", "--plan", str(plan), "--cancel-file", str(self.cancel),
                ],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
            )
            self._reader = threading.Thread(target=self._read, daemon=True)
            self._reader.start()

        def _read(self) -> None:
            for line in self.proc.stdout:
                self.lines.append(line)

        def at_notebook(self) -> bool:
            return any('"course_synthesis_started"' in line for line in self.lines)

        def finish(self) -> list[dict]:
            self.cancel.write_text("stop")
            self.proc.wait(timeout=60)
            self._reader.join(timeout=10)
            assert self.proc.returncode == 0, self.proc.stderr.read()
            return [_json.loads(line) for line in self.lines if line.startswith("{")]

    workers = [Worker("Alpha"), Worker("Beta")]
    deadline = time.monotonic() + 60
    while not all(w.at_notebook() for w in workers):
        assert time.monotonic() < deadline, "both workers should reach their class notebook"
        time.sleep(0.05)
    assert all(w.proc.poll() is None for w in workers)  # both in flight at once

    results = {w.course: w.finish() for w in workers}

    for course, events in results.items():
        paths = next(e for e in events if e["type"] == "commit_paths")["paths"]
        assert all(p.startswith(f"{course}/") for p in paths)  # a job touches only its class
        code, out, err = run(
            ["commit-written", "--root", str(root), "--message", f"digest: {course}", "--no-sync", *paths]
        )
        assert code == 0, err

    def git(*args):
        return subprocess.check_output(["git", "-C", str(root), *args], text=True)

    assert git("status", "--porcelain") == ""
    subjects = git("log", "--pretty=%s").splitlines()
    assert "digest: Alpha" in subjects and "digest: Beta" in subjects
    tracked = git("ls-files").splitlines()
    for course, sources in (("Alpha", ("a1", "a2")), ("Beta", ("b1", "b2"))):
        assert f"{course}/arbor-course.json" in tracked
        # Part notes (`digests/parts/...`) are per-lecture files kept beside the digests; only
        # the digests themselves are counted, so this holds with or without them.
        digests = [
            p for p in tracked if p.startswith(f"{course}/digests/") and not p.startswith(f"{course}/digests/parts/")
        ]
        assert len(digests) == 2
        for name in sources:
            assert f"{course}/{name}.pdf" in tracked


def test_update_plan_with_courses_and_an_already_digested_file_ends_nothing_to_process(
    tmp_path, monkeypatch
):
    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 1))
    root = _knowledge_repo_with_pdf(tmp_path, pages=1)
    code, _, _ = run(["update", "--root", str(root), "--model", "m", "--provider", "fake"])
    assert code == 0
    plan_file = tmp_path / "plan.json"
    plan_file.write_text(
        _json.dumps(
            {"selections": [{"path": "Biology/mega.pdf", "ranges": None}], "courses": ["Biology"]}
        )
    )

    code, out, _ = run(
        [
            "update", "--root", str(root), "--model", "m", "--provider", "fake",
            "--plan", str(plan_file), "--no-commit",
        ]
    )

    events = [_json.loads(line) for line in out.splitlines() if line.startswith("{")]
    types = [e["type"] for e in events]
    assert code == 0
    assert next(e for e in events if e["type"] == "skipped_already_digested")["paths"] == [
        "Biology/mega.pdf"
    ]
    assert "nothing_to_process" in types and "commit_paths" not in types


def test_update_cancel_stops_a_job_waiting_on_another_jobs_cache_lock(tmp_path):
    """QA F7 (plan Q16): Cancel on a job queued behind another job's prepare of the
    same file ends that job at once, without waiting for the lock and writing nothing."""
    import fcntl
    import os
    import subprocess
    import sys
    import threading
    import time

    from arbor_worker.hashing import hash_file

    root = _knowledge_repo_with_pdf(tmp_path, pages=1, name="Beta/shared.pdf")
    lock_dir = root / "_arbor_cache" / hash_file(root / "Beta/shared.pdf")
    lock_dir.mkdir(parents=True)
    held = os.open(lock_dir / ".lock", os.O_CREAT | os.O_RDWR)
    fcntl.flock(held, fcntl.LOCK_EX)  # job A is preparing this file in another class
    cancel = tmp_path / "cancel.flag"
    plan = tmp_path / "plan.json"
    plan.write_text(_json.dumps({"selections": [], "courses": ["Beta"]}))
    proc = subprocess.Popen(
        [
            sys.executable, "-m", "arbor_worker", "update", "--root", str(root), "--model", "m",
            "--provider", "fake", "--no-commit", "--plan", str(plan), "--cancel-file", str(cancel),
        ],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        env={**os.environ, "ARBOR_FAKE_MD": _marked_fake_md(1, 1)},
    )
    lines: list[str] = []
    reader = threading.Thread(target=lambda: lines.extend(proc.stdout), daemon=True)
    reader.start()
    try:
        deadline = time.monotonic() + 30
        while not any('"prepare"' in line for line in lines):
            assert time.monotonic() < deadline, "job B should reach its prepare stage"
            time.sleep(0.05)
        time.sleep(0.3)  # B is now waiting on the lock job A holds

        cancel.write_text("stop")  # the user presses Cancel on job B
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            raise AssertionError("a cancelled job kept waiting on another job's cache lock")
        reader.join(10)

        types = [_json.loads(line)["type"] for line in lines if line.startswith("{")]
        assert proc.returncode == 0, proc.stderr.read()
        assert "cancelled" in types and "source_done" not in types
        assert not (lock_dir / "prepare.json").exists()  # it wrote nothing
        assert not (root / "Beta" / "digests").exists()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(held)


def test_a_queued_update_for_a_range_just_digested_makes_no_second_commit(tmp_path, monkeypatch):
    """QA F10 (plan Q22): the same page range selected twice digests and commits once."""
    import subprocess

    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 1))
    root = _knowledge_repo_with_pdf(tmp_path, pages=2, name="Alpha/two.pdf")
    plan = tmp_path / "plan.json"
    plan.write_text(
        _json.dumps(
            {"selections": [{"path": "Alpha/two.pdf", "ranges": [[1, 1]]}], "courses": ["Alpha"]}
        )
    )
    argv = ["update", "--root", str(root), "--model", "m", "--provider", "fake", "--plan", str(plan)]

    def commit_subjects() -> list[str]:
        return subprocess.check_output(
            ["git", "-C", str(root), "log", "--pretty=%s"], text=True
        ).splitlines()

    code, _, _ = run(argv)  # job A
    assert code == 0
    commits_after_a = commit_subjects()

    code, out, _ = run(argv)  # job B, queued behind A with the same selection

    events = [_json.loads(line) for line in out.splitlines() if line.startswith("{")]
    types = [e["type"] for e in events]
    assert code == 0
    assert next(e for e in events if e["type"] == "skipped_already_digested")["paths"] == [
        "Alpha/two.pdf"
    ]
    assert "nothing_to_process" in types and "commit_paths" not in types
    assert commit_subjects() == commits_after_a


def _library_with_digested_docx(tmp_path, paragraphs, course="Bio"):
    """A class (`Bio` unless named) holding a digested `notes.docx`, recorded the way an update records it."""
    from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
    from arbor_worker.hashing import hash_file
    from arbor_worker.page_fingerprints import fingerprint_source
    from docx_helpers import make_docx

    root = tmp_path / "Knowledge"
    (root / course / "digests").mkdir(parents=True)
    stored = make_docx(root / course / "notes.docx", paragraphs)
    fp = fingerprint_source(stored)
    manifest = CourseManifest.load(root / course)
    manifest.record(
        DigestRecord(
            source_path=f"{course}/notes.docx",
            source_hash=hash_file(stored),
            page_count=len(fp.fingerprints),
            start_page=1,
            end_page=len(fp.fingerprints),
            digest_file="digests/2026-01-01-0900.md",
            model_id="m",
            processing_path="text",
            generate_mode="single",
            chunk_count=None,
            digested_at="2026-01-01T09:00:00+00:00",
        )
    )
    manifest.set_source(
        f"{course}/notes.docx",
        SourceFingerprintState(
            hash_file(stored), len(fp.fingerprints), fp.kind, fp.fingerprints, "2026-01-01T09:00:00+00:00"
        ),
    )
    manifest.save()
    (root / course / "digests" / "2026-01-01-0900.md").write_text("# Cell Respiration\n\nNotes.\n")
    return root


def _files_file(tmp_path, paths):
    listing = tmp_path / "files.json"
    listing.write_text(_json.dumps([str(p) for p in paths]))
    return listing


def test_classify_import_prints_the_check_for_each_file(tmp_path):
    from docx_helpers import make_docx

    paragraphs = [f"Page {i} about cells and energy." for i in range(1, 7)]
    root = _library_with_digested_docx(tmp_path, paragraphs)
    (tmp_path / "in").mkdir()
    grown = make_docx(tmp_path / "in" / "notes.docx", paragraphs + ["Page 7 is new.", "Page 8 is new."])
    other = make_docx(tmp_path / "in" / "other.docx", paragraphs)
    listing = _files_file(tmp_path, [grown, other])

    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )

    assert code == 0, err
    assert _json.loads(out) == [
        {
            "path": str(grown),
            "name": "notes.docx",
            "clash": True,
            "status": "contains_old",
            "old_pages": 6,
            "new_pages": 8,
            "lectures": [{"digest_file": "digests/2026-01-01-0900.md", "title": "Cell Respiration"}],
        },
        {
            "path": str(other),
            "name": "other.docx",
            "clash": False,
            "status": None,
            "old_pages": None,
            "new_pages": None,
            "lectures": [],
        },
    ]


def test_classify_import_takes_a_subfolder(tmp_path):
    from docx_helpers import make_docx

    paragraphs = [f"Page {i} about cells." for i in range(1, 4)]
    root = _library_with_digested_docx(tmp_path, paragraphs)
    (tmp_path / "in").mkdir()
    incoming = make_docx(tmp_path / "in" / "notes.docx", paragraphs)
    listing = _files_file(tmp_path, [incoming])
    base = ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]

    code, out, _ = run(base)
    assert code == 0 and _json.loads(out)[0]["clash"] is True

    code, out, _ = run([*base, "--subfolder", "week3"])
    assert code == 0 and _json.loads(out)[0]["clash"] is False


def test_classify_import_refuses_a_path_that_is_not_a_file(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    listing = _files_file(tmp_path, [tmp_path / "missing.docx"])

    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )

    assert code == 1
    assert out == ""
    assert "Invalid path" in err


def test_classify_import_refuses_a_files_file_that_is_not_a_list_of_paths(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    base = ["classify-import", "--root", str(root), "--course", "Bio"]
    for text in ("not json", '{"a": 1}', "[1, 2]"):
        listing = tmp_path / "files.json"
        listing.write_text(text)
        code, out, err = run([*base, "--files-file", str(listing)])
        assert (code, out) == (1, "")
        assert "files list" in err
    code, out, err = run([*base, "--files-file", str(tmp_path / "gone.json")])
    assert (code, out) == (1, "")
    assert "files list" in err


def test_classify_import_refuses_a_missing_class(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    listing = _files_file(tmp_path, [])
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Chemistry", "--files-file", str(listing)]
    )
    assert (code, out) == (1, "")
    assert "Class not found" in err


def test_classify_import_with_no_files_prints_an_empty_list(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    listing = _files_file(tmp_path, [])
    code, out, _ = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert code == 0
    assert _json.loads(out) == []


def test_classify_import_refuses_a_course_name_that_is_not_a_class_folder(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    listing = _files_file(tmp_path, [])
    for course in (".", ".."):
        code, out, err = run(
            ["classify-import", "--root", str(root), "--course", course, "--files-file", str(listing)]
        )
        assert (code, out) == (1, "")
        assert "Invalid course name" in err


def test_classify_import_reads_the_libraries_settings(tmp_path, monkeypatch):
    from arbor_worker import commands, import_check
    from arbor_worker.settings import WorkerSettings

    root = _library_with_digested_docx(tmp_path, ["One page."])
    listing = _files_file(tmp_path, [])
    loaded = WorkerSettings(pdf_render_dpi=96)
    seen = {}

    def fake_classify(root_arg, course, paths, subfolder=None, settings=None):
        seen["settings"] = settings
        return []

    monkeypatch.setattr(commands, "load_settings", lambda r: loaded if Path(r) == root else None)
    monkeypatch.setattr(import_check, "classify_import", fake_classify)
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert code == 0, err
    assert seen["settings"] is loaded


def test_classify_import_refuses_unreadable_settings(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    (root / ".arbor").mkdir()
    (root / ".arbor" / "settings.json").write_text("{not json")
    listing = _files_file(tmp_path, [])
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert (code, out) == (1, "")
    assert "settings" in err


@pytest.mark.parametrize("text", ["[]", '"text"', "7", "null"])
def test_classify_import_refuses_settings_that_are_not_an_object_in_one_line(tmp_path, text):
    # C36: a settings file that parses but isn't an object is as unreadable as one that doesn't parse.
    root = _library_with_digested_docx(tmp_path, ["One page."])
    (root / ".arbor").mkdir()
    (root / ".arbor" / "settings.json").write_text(text)
    listing = _files_file(tmp_path, [])
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert (code, out) == (1, "")
    assert "Traceback" not in err and len(err.strip().splitlines()) == 1
    assert err.startswith("Couldn't read the library's settings:")


def test_classify_import_reports_a_record_without_a_page_count_in_one_line(tmp_path):
    # C35
    root = _library_with_digested_docx(tmp_path, ["One page."])
    manifest_path = root / "Bio" / "arbor-course.json"
    data = _json.loads(manifest_path.read_text())
    del data["sources"]
    data["records"][0]["page_count"] = None
    manifest_path.write_text(_json.dumps(data))
    listing = _files_file(tmp_path, [])
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert (code, out) == (1, "")
    assert "Traceback" not in err and len(err.strip().splitlines()) == 1
    assert err.startswith("Couldn't read Bio/arbor-course.json:")


def test_classify_import_echoes_each_path_as_it_was_given(tmp_path):
    # C37
    from docx_helpers import make_docx

    root = _library_with_digested_docx(tmp_path, ["One page."])
    (tmp_path / "in").mkdir()
    make_docx(tmp_path / "in" / "notes.docx", ["One page."])
    given = f"{tmp_path}//in/./notes.docx"
    listing = tmp_path / "files.json"
    listing.write_text(_json.dumps([given]))
    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )
    assert code == 0, err
    assert [row["path"] for row in _json.loads(out)] == [given]


def test_classify_import_checks_a_legacy_class_named_like_a_reserved_scope(tmp_path):
    from docx_helpers import make_docx

    paragraphs = [f"Page {i} about cells and energy." for i in range(1, 7)]
    (tmp_path / "in").mkdir()
    grown = make_docx(tmp_path / "in" / "notes.docx", paragraphs + ["Page 7 is new.", "Page 8 is new."])
    listing = _files_file(tmp_path, [grown])
    results = {}
    for course in ("Fine", "Local", "Chat"):
        root = _library_with_digested_docx(tmp_path / course, paragraphs, course=course)
        code, out, err = run(
            ["classify-import", "--root", str(root), "--course", course, "--files-file", str(listing)]
        )
        assert code == 0, (course, err)
        results[course] = _json.loads(out)
    assert results["Fine"][0]["status"] == "contains_old"
    assert results["Local"] == results["Fine"] == results["Chat"]


def test_classify_import_refuses_dot_class_names_and_reserved_subfolders(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    (root / ".git").mkdir()
    listing = _files_file(tmp_path, [])
    base = ["classify-import", "--root", str(root), "--files-file", str(listing)]
    code, out, err = run([*base, "--course", ".git"])
    assert (code, out) == (1, "")
    assert "Invalid course name" in err
    for subfolder in ("study", "Digests", "_arbor_cache", "local", "CHAT"):
        code, out, err = run([*base, "--course", "Bio", "--subfolder", subfolder])
        assert (code, out) == (1, ""), subfolder
        assert "Invalid subfolder" in err


def test_classify_import_reports_a_malformed_manifest_in_one_line(tmp_path):
    root = _library_with_digested_docx(tmp_path, ["One page."])
    manifest_path = root / "Bio" / "arbor-course.json"
    data = _json.loads(manifest_path.read_text())
    del data["sources"]["Bio/notes.docx"]["fingerprint_kind"]
    manifest_path.write_text(_json.dumps(data))
    listing = _files_file(tmp_path, [])

    code, out, err = run(
        ["classify-import", "--root", str(root), "--course", "Bio", "--files-file", str(listing)]
    )

    assert (code, out) == (1, "")
    assert "Traceback" not in err and len(err.strip().splitlines()) == 1
    assert "Bio/arbor-course.json" in err and "fingerprint_kind" in err


def test_replace_lecture_prints_one_json_line_with_what_it_removed(tmp_path):
    from tests.test_study_progress import REPLACE_A, replace_library

    lib = replace_library(tmp_path)

    code, out, err = run(
        ["replace-lecture", "--root", str(lib.root), "--course", "Bio", "--digest", REPLACE_A]
    )

    assert code == 0, err
    assert err == ""
    assert out.endswith("\n") and out.count("\n") == 1
    assert _json.loads(out) == {
        "digest_file": REPLACE_A,
        "removed": {"cards": 2, "questions": 1, "nodes": 1, "progress": 3},
    }


def test_replace_lecture_reports_a_refusal_as_one_line_on_stderr_and_exit_1(tmp_path):
    from tests.test_study_progress import REPLACE_A, replace_library, tree_snapshot

    lib = replace_library(tmp_path)
    (lib.root / "Bio" / "notes.pdf").unlink()
    tree = tree_snapshot(lib.root)

    code, out, err = run(
        ["replace-lecture", "--root", str(lib.root), "--course", "Bio", "--digest", REPLACE_A]
    )

    assert (code, out) == (1, "")
    assert err == "The lecture's source file isn't in the library. Import the new file before replacing the lecture.\n"
    assert tree_snapshot(lib.root) == tree


def test_replace_lecture_needs_its_three_arguments(tmp_path):
    code, out, err = run(["replace-lecture", "--root", str(tmp_path), "--course", "Bio"])

    assert (code, out) == (2, "")
    assert "--digest" in err


def test_replace_lecture_refuses_a_missing_library_folder(tmp_path):
    code, out, err = run(
        ["replace-lecture", "--root", str(tmp_path / "nope"), "--course", "Bio",
         "--digest", "digests/2026-01-01-0900.md"]
    )

    assert (code, out) == (1, "")
    assert err == "Lecture not found: Bio/digests/2026-01-01-0900.md\n"
    assert not (tmp_path / "nope").exists()


# ---- P8: apply-auto-names, split-source and the rename's one-line refusals ----


def _flagged_library(git_repo, git, make_pdf, *, title="Cell Respiration"):
    """A committed class whose one digested source, `Bio/lec.pdf`, is flagged `auto_name`."""
    from arbor_worker import source_flags
    from tests.test_lecture_rename import _lecture_library

    _lecture_library(git_repo, git, make_pdf, title=title)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "auto_name")
    return git_repo


def _refuse_every_commit(root: Path) -> None:
    """A pre-commit hook that says no, as a company hook or a held index would."""
    hook = root / ".git" / "hooks" / "pre-commit"
    hook.parent.mkdir(exist_ok=True)
    hook.write_text("#!/bin/sh\necho 'the hook says no' >&2\nexit 1\n")
    hook.chmod(0o755)


def test_apply_auto_names_prints_each_rename_as_one_json_line(git_repo, git, make_pdf):
    _flagged_library(git_repo, git, make_pdf)

    code, out, err = run(["apply-auto-names", "--root", str(git_repo)])

    assert (code, err) == (0, "")
    assert out == '[{"from": "Bio/lec.pdf", "to": "Bio/Cell Respiration.pdf"}]\n'
    assert (git_repo / "Bio" / "Cell Respiration.pdf").is_file()
    assert git(git_repo)("status", "--porcelain") == ""


def test_apply_auto_names_with_nothing_flagged_prints_an_empty_list(git_repo):
    code, out, err = run(["apply-auto-names", "--root", str(git_repo)])

    assert (code, out, err) == (0, "[]\n", "")


def test_apply_auto_names_does_nothing_while_a_job_runs(git_repo, git, make_pdf):
    import os

    from tests.test_lecture_rename import _tree

    _flagged_library(git_repo, git, make_pdf)
    marker = git_repo / ".git" / "arbor-locks" / "jobs-running"
    marker.parent.mkdir(exist_ok=True)
    marker.write_text(f"{os.getpid()}\n")  # the desktop writes its own PID there
    before = _tree(git_repo)

    code, out, err = run(["apply-auto-names", "--root", str(git_repo)])

    assert (code, out, err) == (0, "[]\n", "")
    assert _tree(git_repo) == before


def test_apply_auto_names_reports_a_refused_commit_as_one_line_and_changes_nothing(git_repo, git, make_pdf):
    from tests.test_lecture_rename import _tree

    _flagged_library(git_repo, git, make_pdf)
    _refuse_every_commit(git_repo)
    before = _tree(git_repo)

    code, out, err = run(["apply-auto-names", "--root", str(git_repo)])

    assert (code, out) == (1, "")
    assert len(err.strip().splitlines()) == 1 and "the hook says no" in err
    assert _tree(git_repo) == before


def test_apply_auto_names_needs_its_root(tmp_path):
    code, out, err = run(["apply-auto-names"])

    assert (code, out) == (2, "")
    assert "--root" in err


def test_split_source_prints_the_move_as_one_json_line(git_repo, git, make_pdf):
    from tests.test_lecture_rename import _lecture_library

    _lecture_library(git_repo, git, make_pdf)

    code, out, err = run(["split-source", "--root", str(git_repo), "--course", "Bio", "--path", "Bio/lec.pdf"])

    assert (code, err) == (0, "")
    assert out == '{"from": "Bio/lec.pdf", "to": "Bio/lec-2.pdf"}\n'
    assert (git_repo / "Bio" / "lec-2.pdf").is_file() and not (git_repo / "Bio" / "lec.pdf").exists()
    assert git(git_repo)("status", "--porcelain") == ""


@pytest.mark.parametrize("path", ["Bio/other.pdf", "Bio/../lec.pdf", "/etc/hostname", "Chem/lec.pdf"])
def test_split_source_refuses_a_path_that_is_not_a_source_in_one_line_and_changes_nothing(
    git_repo, git, make_pdf, path
):
    from tests.test_lecture_rename import _lecture_library, _tree

    _lecture_library(git_repo, git, make_pdf)
    before = _tree(git_repo)

    code, out, err = run(["split-source", "--root", str(git_repo), "--course", "Bio", "--path", path])

    assert (code, out, err) == (1, "", "Invalid path\n")
    assert _tree(git_repo) == before


def test_split_source_reports_a_refused_commit_as_one_line_and_changes_nothing(git_repo, git, make_pdf):
    from tests.test_lecture_rename import _lecture_library, _tree

    _lecture_library(git_repo, git, make_pdf)
    _refuse_every_commit(git_repo)
    before = _tree(git_repo)

    code, out, err = run(["split-source", "--root", str(git_repo), "--course", "Bio", "--path", "Bio/lec.pdf"])

    assert (code, out) == (1, "")
    assert len(err.strip().splitlines()) == 1 and "the hook says no" in err
    # Every file of the library is as it was, bar the machine-local flags file the undo leaves
    # empty (and its lock file, which the flags protocol never deletes).
    assert {p: b for p, b in _tree(git_repo).items() if not p.startswith(".arbor/")} == before
    assert git(git_repo)("status", "--porcelain") == ""


def test_split_source_needs_its_three_arguments(tmp_path):
    code, out, err = run(["split-source", "--root", str(tmp_path), "--course", "Bio"])

    assert (code, out) == (2, "")
    assert "--path" in err


def test_rename_lecture_reports_a_course_manifest_of_the_wrong_shape_in_one_line(git_repo, git, make_pdf):
    from tests.test_lecture_rename import _lecture_library, _tree

    _lecture_library(git_repo, git, make_pdf)
    (git_repo / "Bio" / "arbor-course.json").write_text("[]")
    before = _tree(git_repo)

    code, out, err = run(
        ["rename-lecture", "--root", str(git_repo), "--course", "Bio",
         "--digest", "digests/2026-08-12.md", "--title", "Cardiac cycle"]
    )

    assert (code, out) == (1, "")
    assert err == "Couldn't read Bio/arbor-course.json: it isn't a course manifest.\n"
    assert _tree(git_repo) == before


def test_rename_lecture_reports_a_locked_flags_file_in_one_line_and_changes_nothing(
    git_repo, git, make_pdf, monkeypatch
):
    from arbor_worker import source_flags
    from tests.test_lecture_rename import _lecture_library, _tree
    from tests.test_source_flags import held_lock

    _lecture_library(git_repo, git, make_pdf)
    source_flags.set_flag(git_repo, "Bio/lec.pdf", "rebuild")
    real_lock = source_flags._flags_lock
    # Every take of the flags lock gives up fast (the journal's too, which comes first).
    monkeypatch.setattr(source_flags, "_flags_lock", lambda path, _timeout: real_lock(path, 0.1))
    before = _tree(git_repo)

    with held_lock(git_repo):
        code, out, err = run(
            ["rename-lecture", "--root", str(git_repo), "--course", "Bio",
             "--digest", "digests/2026-08-12.md", "--title", "Cardiac cycle"]
        )

    assert (code, out) == (1, "")
    assert err == "Couldn't update the library's flags. Try again.\n"
    assert _tree(git_repo) == before


def test_apply_auto_names_prints_what_it_named_and_reports_each_source_it_could_not(git_repo, git, make_pdf):
    from tests.test_lecture_rename import _tree, _two_flagged_sources

    _two_flagged_sources(git_repo, git, make_pdf)  # Bio/a.pdf (Cell Respiration), Bio/b.pdf (Krebs Cycle)
    hook = git_repo / ".git" / "hooks" / "commit-msg"
    hook.parent.mkdir(exist_ok=True)
    hook.write_text('#!/bin/sh\ngrep -q "Cell Respiration" "$1" && { echo "the hook says no" >&2; exit 1; }\nexit 0\n')
    hook.chmod(0o755)
    before = _tree(git_repo)

    code, out, err = run(["apply-auto-names", "--root", str(git_repo)])

    # The source after the failing one is named, and the answer says so on stdout ...
    assert code == 1
    assert out == '[{"from": "Bio/b.pdf", "to": "Bio/Krebs Cycle.pdf"}]\n'
    assert (git_repo / "Bio" / "Krebs Cycle.pdf").is_file()
    # ... while the failing one is named on stderr, one line each, and is exactly as it was.
    lines = err.strip().splitlines()
    assert len(lines) == 1 and lines[0].startswith("Couldn't name Bio/a.pdf after its title:")
    assert "the hook says no" in lines[0]
    assert (git_repo / "Bio" / "a.pdf").read_bytes() == before["Bio/a.pdf"]
    assert git(git_repo)("status", "--porcelain") == ""


# --- P14: the plan file's `remote` key and the hold-back of a different file (RFC D8, D23, Q188, Q216) ---


def _rewrite_pdf(path, texts):
    import fitz

    doc = fitz.open()
    for text in texts:
        doc.new_page().insert_text((72, 72), text)
    doc.save(str(path))
    doc.close()


def _digested_then_overwritten_with_an_unrelated_file(tmp_path, monkeypatch):
    """A digested 3-page `Biology/mega.pdf` that was then overwritten by an unrelated 3-page file."""
    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 3))
    root = _knowledge_repo_with_pdf(tmp_path, pages=3)
    code, _, _ = run(["update", "--root", str(root), "--model", "m", "--provider", "fake"])
    assert code == 0
    _rewrite_pdf(root / "Biology" / "mega.pdf", ["Alpha", "Beta", "Gamma"])
    return root


def _update_with_plan(root, tmp_path, plan):
    plan_file = tmp_path / "plan.json"
    plan_file.write_text(_json.dumps(plan))
    code, out, _ = run(
        [
            "update", "--root", str(root), "--model", "m", "--provider", "fake",
            "--plan", str(plan_file), "--no-commit",
        ]
    )
    return code, [_json.loads(line)["type"] for line in out.splitlines() if line.startswith("{")]


def _stored_hash(root):
    manifest = _json.loads((root / "Biology" / "arbor-course.json").read_text())
    return manifest["sources"]["Biology/mega.pdf"]["source_hash"]


@pytest.mark.parametrize(
    "extra",
    [{}, {"remote": False}],
    ids=["no-remote-key", "remote-false"],
)
def test_an_update_plan_without_remote_leaves_a_different_file_pending(tmp_path, monkeypatch, extra):
    root = _digested_then_overwritten_with_an_unrelated_file(tmp_path, monkeypatch)
    before = _stored_hash(root)
    plan = {"selections": [{"path": "Biology/mega.pdf", "ranges": None}], "courses": ["Biology"], **extra}

    code, types = _update_with_plan(root, tmp_path, plan)

    assert code == 0
    assert types == ["run_started", "nothing_to_process", "run_done"]
    assert _stored_hash(root) == before
    code, out, _ = run(["plan-update", "--root", str(root)])
    [item] = _json.loads(out)["pending"]
    assert (item["path"], item["content_status"], item["rebuild"]) == (
        "Biology/mega.pdf", "different", False,
    )


def test_an_update_plan_with_remote_true_digests_a_different_file(tmp_path, monkeypatch):
    from arbor_worker.hashing import hash_file

    root = _digested_then_overwritten_with_an_unrelated_file(tmp_path, monkeypatch)
    # `remote` is a top-level boolean beside `selections` and `courses` (Q216).
    plan = {
        "selections": [{"path": "Biology/mega.pdf", "ranges": None}],
        "courses": ["Biology"],
        "remote": True,
    }

    code, types = _update_with_plan(root, tmp_path, plan)

    assert code == 0 and "source_done" in types
    assert _stored_hash(root) == hash_file(root / "Biology" / "mega.pdf")


def test_an_update_plan_with_remote_true_and_no_selections_digests_a_different_file(
    tmp_path, monkeypatch
):
    from arbor_worker.hashing import hash_file

    root = _digested_then_overwritten_with_an_unrelated_file(tmp_path, monkeypatch)

    code, types = _update_with_plan(root, tmp_path, {"selections": [], "remote": True})

    assert code == 0 and "source_done" in types
    assert _stored_hash(root) == hash_file(root / "Biology" / "mega.pdf")


def test_an_update_with_no_plan_file_leaves_a_different_file_pending(tmp_path, monkeypatch):
    root = _digested_then_overwritten_with_an_unrelated_file(tmp_path, monkeypatch)
    before = _stored_hash(root)

    code, out, _ = run(["update", "--root", str(root), "--model", "m", "--provider", "fake"])

    assert code == 0
    assert [_json.loads(l)["type"] for l in out.splitlines() if l.startswith("{")] == [
        "run_started", "nothing_to_process", "run_done",
    ]
    assert _stored_hash(root) == before
