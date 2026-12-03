import io
import contextlib
import json as _json
from pathlib import Path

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
        assert len([p for p in tracked if p.startswith(f"{course}/digests/")]) == 2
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
