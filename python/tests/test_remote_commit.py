import io
import subprocess
from argparse import Namespace
from pathlib import Path

from prompt_marked_fake import PromptMarkedFake

from arbor_worker.commands import cmd_commit_written, cmd_generate
from arbor_worker.events import EventEmitter, parse_lines
from arbor_worker.pipeline import run_update
from arbor_worker.skills.citations import CitationsSkill

from test_pipeline import GOOD_MD, _settings


def _emitter():
    buf = io.StringIO()
    return EventEmitter(buf), buf


def _head(git_repo: Path) -> str:
    return subprocess.check_output(
        ["git", "-C", str(git_repo), "rev-parse", "HEAD"],
        text=True,
    ).strip()


def test_update_no_commit_then_commit_written(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=1)
    head_before = _head(git_repo)

    em, buf = _emitter()
    res = run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        em,
        _settings(),
        commit=False,
    )
    assert res.commit is None
    events = parse_lines(buf.getvalue())
    types = [e["type"] for e in events]
    assert "commit_paths" in types
    assert "committed" not in types
    assert _head(git_repo) == head_before

    commit_paths = next(e for e in events if e["type"] == "commit_paths")["paths"]
    assert any("digests/" in p for p in commit_paths)
    assert "Biology/course.md" in commit_paths
    assert "Biology/arbor-course.json" in commit_paths
    assert ".gitignore" not in commit_paths

    code = cmd_commit_written(
        Namespace(
            root=str(git_repo),
            message="digest: Biology",
            index=False,
            paths=commit_paths,
        )
    )
    assert code == 0
    assert _head(git_repo) != head_before


def test_commit_written_rejects_escape(git_repo: Path, make_pdf):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "mega.pdf", pages=1)
    head_before = _head(git_repo)

    run_update(
        git_repo,
        "m",
        PromptMarkedFake(GOOD_MD),
        EventEmitter(io.StringIO()),
        _settings(),
        commit=False,
    )

    code = cmd_commit_written(
        Namespace(
            root=str(git_repo),
            message="bad",
            index=False,
            paths=["../outside"],
        )
    )
    assert code == 1
    assert _head(git_repo) == head_before


def test_generate_no_commit_citations(git_repo: Path):
    course = git_repo / "Biology"
    digests = course / "digests"
    digests.mkdir(parents=True)
    (digests / "2026-01-01-note.md").write_text(
        "# Note\n## Overview\nLong enough overview text here.\n"
        "## Key Concepts\n- a\n## Important Details\n- b\n## Questions to Review\n- c?\n"
    )
    (course / "arbor-course.json").write_text('{"version":2,"records":[],"sources":{}}\n')
    head_before = _head(git_repo)

    args = Namespace(
        root=str(git_repo),
        course="Biology",
        skill=CitationsSkill.name,
        force=True,
        provider="fake",
        model=None,
        no_commit=True,
    )
    import io
    import sys

    buf = io.StringIO()
    prev = sys.stdout
    sys.stdout = buf
    try:
        code = cmd_generate(args)
    finally:
        sys.stdout = prev
    assert code == 0
    events = parse_lines(buf.getvalue())
    assert "commit_paths" in [e["type"] for e in events]
    assert "committed" not in [e["type"] for e in events]
    assert "skill_done" in [e["type"] for e in events]
    assert _head(git_repo) == head_before


# --- parallel jobs: the desktop commits what a --no-commit job wrote (plan P1, Q20, Q21) ---


def _attach_remote_with_sync_on(git_repo: Path, tmp_path: Path) -> Path:
    import json

    from arbor_worker.sync import set_remote

    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    set_remote(git_repo, str(bare))
    settings = git_repo / ".arbor" / "settings.json"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(json.dumps({"sync_after_commit": True}) + "\n")
    return bare


def _bare_subjects(bare: Path) -> list[str]:
    proc = subprocess.run(
        ["git", "-C", str(bare), "log", "--pretty=%s", "--all"],
        capture_output=True,
        text=True,
    )
    return proc.stdout.splitlines() if proc.returncode == 0 else []


def _commit_paths_of(buf: io.StringIO) -> list[str]:
    return next(e for e in parse_lines(buf.getvalue()) if e["type"] == "commit_paths")["paths"]


def test_partial_failure_then_commit_written_commits_the_good_digest(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "good.pdf", pages=1)
    make_pdf(course / "bad.pdf", pages=1)

    class FailBad(PromptMarkedFake):
        def run(self, request):
            if "bad.pdf" in request.prompt:
                self.calls.append(request)
                raise RuntimeError("provider exploded")
            return super().run(request)

    em, buf = _emitter()
    res = run_update(git_repo, "m", FailBad(GOOD_MD), em, _settings(), commit=False)
    assert res.failed == 1 and res.processed == 1
    paths = _commit_paths_of(buf)

    code = cmd_commit_written(
        Namespace(root=str(git_repo), message="digest: Biology", index=False, paths=paths)
    )

    assert code == 0
    shown = subprocess.check_output(
        ["git", "-C", str(git_repo), "show", "--name-only", "--pretty=format:", "HEAD"],
        text=True,
    ).splitlines()
    assert any(p.startswith("Biology/digests/") for p in shown)
    assert "Biology/good.pdf" in shown
    status = subprocess.check_output(
        ["git", "-C", str(git_repo), "status", "--porcelain"], text=True
    ).splitlines()
    assert status == ["?? Biology/bad.pdf"]


def test_update_cli_exits_one_after_a_partial_failure_but_still_emits_commit_paths(
    git_repo: Path, make_pdf, monkeypatch
):
    import contextlib

    from arbor_worker import cli

    from test_cli import _marked_fake_md

    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "good.pdf", pages=1)
    make_pdf(course / "bad.pdf", pages=2)  # the fake digest only marks page 1: invalid for 2 pages
    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 1))
    out = io.StringIO()

    with contextlib.redirect_stdout(out):
        code = cli.main(
            ["update", "--root", str(git_repo), "--model", "m", "--provider", "fake", "--no-commit"]
        )

    events = parse_lines(out.getvalue())
    assert code == 1
    assert "commit_paths" in [e["type"] for e in events]


def test_commit_written_no_sync_commits_without_syncing(
    git_repo: Path, make_pdf, tmp_path: Path
):
    bare = _attach_remote_with_sync_on(git_repo, tmp_path)
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), commit=False)

    code = cmd_commit_written(
        Namespace(
            root=str(git_repo),
            message="digest: Biology",
            index=False,
            no_sync=True,
            paths=_commit_paths_of(buf),
        )
    )

    assert code == 0
    assert _head(git_repo)
    assert _bare_subjects(bare) == []  # committed, nothing pushed

    (git_repo / "extra.md").write_text("more\n")
    code = cmd_commit_written(
        Namespace(
            root=str(git_repo),
            message="notes: extra",
            index=False,
            no_sync=False,
            paths=["extra.md"],
        )
    )
    assert code == 0
    subjects = _bare_subjects(bare)
    assert "notes: extra" in subjects and "digest: Biology" in subjects


def test_commit_written_writes_and_commits_the_derived_gitignore_entries(
    git_repo: Path, make_pdf
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), commit=False)
    assert ".arbor/*.db" not in (git_repo / ".gitignore").read_text()

    code = cmd_commit_written(
        Namespace(
            root=str(git_repo),
            message="digest: Biology",
            index=False,
            no_sync=True,
            paths=_commit_paths_of(buf),
        )
    )

    assert code == 0
    assert ".arbor/*.db" in (git_repo / ".gitignore").read_text()
    shown = subprocess.check_output(
        ["git", "-C", str(git_repo), "show", "--name-only", "--pretty=format:", "HEAD"],
        text=True,
    ).splitlines()
    assert ".gitignore" in shown
    assert subprocess.check_output(
        ["git", "-C", str(git_repo), "status", "--porcelain"], text=True
    ) == ""


def test_commit_written_index_failure_after_a_good_commit_is_a_warning(
    git_repo: Path, make_pdf, monkeypatch
):
    course = git_repo / "Biology"
    course.mkdir()
    make_pdf(course / "a.pdf", pages=1)
    em, buf = _emitter()
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), em, _settings(), commit=False)
    head_before = _head(git_repo)

    def boom(root, courses):
        raise RuntimeError("database is locked")

    monkeypatch.setattr("arbor_worker.indexer.index_courses", boom)
    out = io.StringIO()
    import contextlib

    with contextlib.redirect_stdout(out):
        code = cmd_commit_written(
            Namespace(
                root=str(git_repo),
                message="digest: Biology",
                index=True,
                no_sync=True,
                paths=_commit_paths_of(buf),
            )
        )

    events = parse_lines(out.getvalue())
    assert code == 0
    assert _head(git_repo) != head_before
    assert any(e["type"] == "warning" and e.get("code") == "index_failed" for e in events)
    assert not any(e["type"] == "error" for e in events)


# --- P14: a remote job's plan file says `remote`, so a different file is digested and handed back ---


def test_a_remote_update_digests_a_different_file_and_names_its_files_for_the_commit(
    git_repo: Path, tmp_path: Path, monkeypatch
):
    import contextlib
    import json

    import fitz

    from arbor_worker import cli

    from test_cli import _marked_fake_md

    course = git_repo / "Biology"
    course.mkdir()
    pdf = course / "mega.pdf"

    def write_pdf(texts):
        doc = fitz.open()
        for text in texts:
            doc.new_page().insert_text((72, 72), text)
        doc.save(str(pdf))
        doc.close()

    monkeypatch.setenv("ARBOR_FAKE_MD", _marked_fake_md(1, 3))
    write_pdf(["One", "Two", "Three"])
    run_update(git_repo, "m", PromptMarkedFake(GOOD_MD), EventEmitter(io.StringIO()), _settings())
    write_pdf(["Alpha", "Beta", "Gamma"])  # overwritten outside Arbor: a different file
    plan = tmp_path / "plan.json"
    plan.write_text(json.dumps({"selections": [], "courses": ["Biology"], "remote": True}))
    out = io.StringIO()

    with contextlib.redirect_stdout(out):
        code = cli.main(
            [
                "update", "--root", str(git_repo), "--model", "m", "--provider", "fake",
                "--plan", str(plan), "--no-commit",
            ]
        )

    events = parse_lines(out.getvalue())
    assert code == 0 and "source_done" in [e["type"] for e in events]
    paths = next(e for e in events if e["type"] == "commit_paths")["paths"]
    assert "Biology/arbor-course.json" in paths and "Biology/mega.pdf" in paths
