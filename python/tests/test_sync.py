from __future__ import annotations

import io
import json
import shutil
import sqlite3
import subprocess
from pathlib import Path

import pytest

from arbor_worker import cli
from arbor_worker.gitstate import commit_batch
from arbor_worker.indexer import open_db, reindex_root
from arbor_worker.library import LibraryError, join_library
from arbor_worker import sync as sync_mod
from arbor_worker.sync import (
    GitSyncError,
    SyncConflictError,
    _is_derived_tracked,
    continue_sync,
    migrate_derived_files,
    read_last_synced_at,
    redact_git_text,
    remote_note,
    remote_url,
    resolve_conflict,
    set_remote,
    set_shared,
    sync_remote_name,
    sync_root,
)


def _run_git(root: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", "-C", str(root), *args],
        capture_output=True,
        text=True,
        check=check,
    )


def _init_clone(bare: Path, dest: Path) -> None:
    subprocess.run(["git", "clone", "-q", str(bare), str(dest)], check=True)
    _run_git(dest, "config", "user.email", "sync@test.local")
    _run_git(dest, "config", "user.name", "Sync Test")
    set_remote(dest, str(bare))


def _bare_and_clones(tmp_path: Path) -> tuple[Path, Path, Path]:
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    a = tmp_path / "a"
    b = tmp_path / "b"
    subprocess.run(["git", "clone", "-q", str(bare), str(a)], check=True)
    _run_git(a, "config", "user.email", "a@test.local")
    _run_git(a, "config", "user.name", "A")
    _run_git(a, "commit", "--allow-empty", "-m", "init")
    _run_git(a, "push", "-u", "origin", "HEAD")
    branch = _run_git(a, "symbolic-ref", "--short", "HEAD").stdout.strip()
    _run_git(a, "branch", "-M", branch)
    set_remote(a, str(bare))
    _init_clone(bare, b)
    return bare, a, b


def _commit_all(root: Path, message: str) -> None:
    _run_git(root, "add", "-A")
    _run_git(root, "commit", "-m", message)


def _git_push_targets(args: list[str]) -> list[str]:
    if not args or args[0] != "push":
        return []
    remotes: list[str] = []
    for arg in args[1:]:
        if arg in ("-u", "--set-upstream", "HEAD"):
            continue
        if arg.startswith("-"):
            continue
        remotes.append(arg)
        break
    return remotes


def test_clean_push(tmp_path: Path):
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")
    set_remote(root, str(bare))
    (root / "note.md").write_text("# Hello\n")
    _commit_all(root, "add note")
    report = sync_root(root)
    assert report.ok and report.action == "pushed"
    log = _run_git(bare, "log", "--oneline").stdout
    assert "add note" in log


def test_fast_forward_pull_reindexes(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    unique = "QuuxFastForwardWord"
    digest = a / "Biology" / "digests" / "leaf.md"
    digest.parent.mkdir(parents=True)
    digest.write_text(f"# Leaf\n\n{unique}\n")
    _commit_all(a, "digest on A")
    sync_root(a)
    report = sync_root(b)
    assert report.ok and report.action == "integrated"
    assert (b / "Biology" / "digests" / "leaf.md").read_text().count(unique) == 1
    conn = open_db(b)
    row = conn.execute(
        "SELECT title FROM search_index WHERE search_index MATCH ?",
        (unique.lower(),),
    ).fetchone()
    conn.close()
    assert row is not None


def test_diverged_rebase_keeps_both_files(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    (a / "only-a.md").write_text("a\n")
    _commit_all(a, "a file")
    sync_root(a)
    (b / "only-b.md").write_text("b\n")
    _commit_all(b, "b file")
    report = sync_root(b)
    assert report.ok and report.action == "integrated"
    assert (b / "only-a.md").is_file()
    assert (b / "only-b.md").is_file()
    merges = _run_git(b, "log", "--merges", "--oneline").stdout.strip()
    assert merges == ""
    sync_root(b)
    subject = _run_git(bare, "log", "-1", "--pretty=%s").stdout.strip()
    assert subject == "b file"


def test_text_conflict_resolve_mine_then_continue(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    for root in (a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text("line one\n")
        _commit_all(root, "leaf")
        migrate_derived_files(root)
    sync_root(a)
    (a / path).write_text("from A\n")
    _commit_all(a, "A edit")
    sync_root(a)
    (b / path).write_text("from B\n")
    _commit_all(b, "B edit")
    pre_b = _run_git(b, "rev-parse", "HEAD").stdout.strip()
    report = sync_root(b)
    assert not report.ok and report.action == "conflict"
    assert path.as_posix() in (report.files or [])
    assert _run_git(b, "rev-parse", "HEAD").stdout.strip() == pre_b
    assert not (b / ".git" / "rebase-merge").exists()
    assert not (b / ".git" / "MERGE_HEAD").exists()
    assert "<<<<<<" not in (b / path).read_text()
    resolve_conflict(b, path.as_posix(), "mine")
    cont = continue_sync(b)
    assert cont.ok
    sync_root(a)
    assert (a / path).read_text() == "from B\n"


def test_text_conflict_theirs_produces_a_text(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    for root in (a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text("shared\n")
        _commit_all(root, "leaf")
    sync_root(a)
    (a / path).write_text("from A\n")
    _commit_all(a, "A edit")
    sync_root(a)
    (b / path).write_text("from B\n")
    _commit_all(b, "B edit")
    sync_root(b)
    resolve_conflict(b, path.as_posix(), "theirs")
    continue_sync(b)
    assert (b / path).read_text() == "from A\n"


def test_binary_conflict_not_resolvable(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/figure.png")
    for root in (a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_bytes(b"\x00png-a")
        _commit_all(root, "fig")
        migrate_derived_files(root)
    sync_root(a)
    (a / path).write_bytes(b"\x00png-A2")
    _commit_all(a, "A fig")
    sync_root(a)
    (b / path).write_bytes(b"\x00png-B2")
    _commit_all(b, "B fig")
    pre_b = _run_git(b, "rev-parse", "HEAD").stdout.strip()
    report = sync_root(b)
    assert path.as_posix() in (report.files or [])
    with pytest.raises(SyncConflictError, match="binary"):
        resolve_conflict(b, path.as_posix(), "mine")
    with pytest.raises(SyncConflictError, match="binary"):
        continue_sync(b)
    assert _run_git(b, "rev-parse", "HEAD").stdout.strip() == pre_b
    assert not (b / ".git" / "rebase-merge").exists()


def test_migrate_derived_files_untracks_and_commits(tmp_path: Path):
    root = tmp_path / "repo"
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    _run_git(root, "config", "user.email", "m@test.local")
    _run_git(root, "config", "user.name", "M")
    paths = [
        Path("_arbor_cache/x"),
        Path(".arbor/arbor.db"),
        Path(".arbor/vectors.sqlite"),
        Path(".arbor/chat/Biology.jsonl"),
    ]
    for rel in paths:
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(b"data")
        _run_git(root, "add", str(rel))
    _run_git(root, "commit", "-m", "track derived")
    migrate_derived_files(root)
    for rel in paths:
        assert (root / rel).is_file()
    tracked = _run_git(root, "ls-files").stdout.splitlines()
    for rel in paths:
        assert rel.as_posix() not in tracked
    gi = (root / ".gitignore").read_text()
    for entry in (
        "_arbor_cache/",
        ".arbor/progress/",
        ".arbor/*.db",
        ".arbor/chat/",
        ".arbor/users/*/chat/",
        ".arbor/users/*/local/",
        "progress.json.bak",
        ".arbor/sync-conflict.json",
    ):
        assert entry in gi
    subject = _run_git(root, "log", "-1", "--pretty=%s").stdout.strip()
    assert subject == "chore: ignore derived Arbor files"


def _indexed_bodies(root: Path, term: str) -> list[str]:
    conn = open_db(root)
    try:
        rows = conn.execute(
            "select body from search_index where search_index match ?",
            (f'"{term}"',),
        ).fetchall()
    finally:
        conn.close()
    return [row[0] for row in rows]


def test_reindex_after_first_pull_builds_the_index_without_vectors(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    unique_term = "FirstPullIndexTerm99"
    (a / path).parent.mkdir(parents=True)
    (a / path).write_text(f"# T\n\n{unique_term}\n")
    _commit_all(a, "digest on A")
    sync_root(a)
    report = sync_root(b)
    assert report.ok
    assert any(unique_term in body for body in _indexed_bodies(b, unique_term))
    assert not (b / ".arbor" / "vectors.sqlite").exists()


def test_reindex_after_upstream_digest_change(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    new_term = "IndexRebuildTerm88"
    (b / path).parent.mkdir(parents=True)
    (b / path).write_text(f"# T\n\n{new_term}\n")
    _commit_all(b, "digest")
    sync_root(b)
    sync_root(a)
    updated = f"{new_term} updated on A"
    (a / path).write_text(f"# T\n\n{updated}\n")
    _commit_all(a, "change digest")
    sync_root(a)
    report = sync_root(b)
    assert report.ok and report.action == "integrated"
    assert any(updated in body for body in _indexed_bodies(b, new_term))


def test_set_remote_rejects_embedded_password(tmp_path: Path):
    root = tmp_path / "r"
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    with pytest.raises(GitSyncError, match="embedded password"):
        set_remote(root, "https://user:s3cret@example.com/know.git")
    cfg = (root / ".git" / "config").read_text()
    assert "s3cret" not in cfg


def test_redact_git_text():
    raw = "fatal: Authentication failed for 'https://user:s3cret@example.com/know.git/'"
    out = redact_git_text(raw)
    assert "s3cret" not in out
    assert "fatal: Authentication failed" in out
    assert "https://user:***@example.com/know.git/" in out


def test_shared_root_merge(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    set_shared(b, True)
    _commit_all(b, "track shared")
    (a / "a-only.md").write_text("a\n")
    _commit_all(a, "a")
    sync_root(a)
    (b / "b-only.md").write_text("b\n")
    _commit_all(b, "b")
    report = sync_root(b)
    assert report.ok
    merges = _run_git(b, "log", "--merges", "--oneline").stdout.strip()
    assert merges != ""


def test_sync_after_commit_append_card(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "know"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "k@test.local")
    _run_git(root, "config", "user.name", "K")
    _run_git(root, "commit", "--allow-empty", "-m", "init")
    _run_git(root, "push", "-u", "origin", "HEAD")
    set_remote(root, str(bare))
    course = root / "Biology"
    (course / "digests").mkdir(parents=True)
    (course / "digests" / "a.md").write_text("# A\n")
    _commit_all(root, "course")
    sync_root(root)
    settings = root / ".arbor" / "settings.json"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(json.dumps({"sync_after_commit": True}) + "\n")
    argv = [
        "append-card",
        "--root",
        str(root),
        "--course",
        "Biology",
        "--front",
        "Q?",
        "--back",
        "A",
        "--digest",
        "digests/a.md",
    ]
    err = io.StringIO()
    import contextlib
    import sys

    with contextlib.redirect_stderr(err):
        code = cli.main(argv)
    assert code == 0
    log = _run_git(bare, "log", "--oneline").stdout
    assert "study: Biology flashcard" in log

    settings.write_text(json.dumps({"sync_after_commit": False}) + "\n")
    argv2 = [
        "append-card",
        "--root",
        str(root),
        "--course",
        "Biology",
        "--front",
        "Q2?",
        "--back",
        "A2",
        "--digest",
        "digests/a.md",
    ]
    before = _run_git(bare, "rev-parse", "HEAD").stdout.strip()
    with contextlib.redirect_stderr(io.StringIO()):
        cli.main(argv2)
    after = _run_git(bare, "rev-parse", "HEAD").stdout.strip()
    assert before == after


def test_rebase_failure_keeps_original_error_when_abort_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    bare, a, b = _bare_and_clones(tmp_path)
    original_git = sync_mod._git
    real_abort = sync_mod._abort_any_in_progress
    original_message = "ORIGINAL_REBASE_FAILURE_XYZZY"
    abort_calls = {"n": 0}

    def fake_git(root: Path, args, *, runner=subprocess.run, identity=False, check=False):
        if (
            len(args) == 2
            and args[0] == "rebase"
            and args[1].split("/", 1)[0] in ("arbor", "origin")
        ):
            rebase_dir = root / ".git" / "rebase-merge"
            rebase_dir.mkdir(parents=True, exist_ok=True)
            return subprocess.CompletedProcess(
                args,
                1,
                stdout="",
                stderr=original_message,
            )
        return original_git(root, args, runner=runner, identity=identity, check=check)

    def flaky_abort(root: Path, runner=subprocess.run) -> None:
        abort_calls["n"] += 1
        if abort_calls["n"] == 1:
            raise GitSyncError("abort runner failed")
        for name in ("rebase-merge", "rebase-apply"):
            stale = root / ".git" / name
            if stale.is_dir():
                import shutil

                shutil.rmtree(stale)
        real_abort(root, runner)

    (a / "only-a.md").write_text("a\n")
    _commit_all(a, "a only")
    sync_root(a)
    (b / "only-b.md").write_text("b\n")
    _commit_all(b, "b only")

    monkeypatch.setattr(sync_mod, "_git", fake_git)
    monkeypatch.setattr(sync_mod, "_abort_any_in_progress", flaky_abort)

    with pytest.raises(GitSyncError, match=original_message):
        sync_root(b)

    assert abort_calls["n"] >= 1
    assert not (b / ".git" / "rebase-merge").exists()
    assert not (b / ".git" / "rebase-apply").exists()


def test_same_url_origin_is_the_sync_remote(tmp_path: Path, monkeypatch):
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")
    set_remote(root, str(bare))

    assert sync_remote_name(root) == "origin"
    assert remote_note(root) is None

    invocations: list[list[str]] = []
    real_git = sync_mod._git

    def spy_git(root_path, args, **kwargs):
        invocations.append(list(args))
        return real_git(root_path, args, **kwargs)

    monkeypatch.setattr(sync_mod, "_git", spy_git)

    (root / "note.md").write_text("# Hello\n")
    _commit_all(root, "add note")
    report = sync_root(root)
    assert report.ok and report.action == "pushed"

    assert any(a[:2] == ["fetch", "origin"] for a in invocations)
    assert any("origin" in _git_push_targets(a) for a in invocations)
    assert not any(a[:2] == ["fetch", "arbor"] for a in invocations)
    assert not any("arbor" in _git_push_targets(a) for a in invocations)
    log = _run_git(bare, "log", "--oneline").stdout
    assert "add note" in log


def test_different_origin_url_syncs_arbor_and_notes(tmp_path: Path, monkeypatch):
    bare_a = tmp_path / "remote-a.git"
    bare_b = tmp_path / "remote-b.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare_a)], check=True)
    subprocess.run(["git", "init", "--bare", "-q", str(bare_b)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare_a), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")
    set_remote(root, str(bare_b))

    assert sync_remote_name(root) == "arbor"
    note = remote_note(root)
    assert note is not None
    assert "arbor" in note
    assert "origin" in note

    import contextlib

    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        code = cli.main(["sync", "--root", str(root), "--show"])
    assert code == 0
    data = json.loads(buf.getvalue().strip())
    assert data["sync_remote"] == "arbor"
    assert data["remote_note"]

    invocations: list[list[str]] = []
    real_git = sync_mod._git

    def spy_git(root_path, args, **kwargs):
        invocations.append(list(args))
        return real_git(root_path, args, **kwargs)

    monkeypatch.setattr(sync_mod, "_git", spy_git)

    (root / "note.md").write_text("# On B\n")
    _commit_all(root, "push to b")
    report = sync_root(root)
    assert report.ok and report.action == "pushed"

    assert any(a[:2] == ["fetch", "arbor"] for a in invocations)
    assert any("arbor" in _git_push_targets(a) for a in invocations)
    assert not any(a[:2] == ["fetch", "origin"] for a in invocations)
    assert not any("origin" in _git_push_targets(a) for a in invocations)
    log_b = _run_git(bare_b, "log", "--oneline").stdout
    assert "push to b" in log_b
    log_a = _run_git(bare_a, "log", "--oneline", check=False)
    assert log_a.returncode != 0 or "push to b" not in (log_a.stdout or "")


def test_origin_alone_is_not_an_arbor_remote(tmp_path: Path):
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")

    assert sync_remote_name(root) is None
    assert remote_url(root) is None
    assert remote_note(root) is None


def test_normalize_remote_url_treats_git_suffix_as_equal(tmp_path: Path):
    root = tmp_path / "repo"
    subprocess.run(["git", "init", "-q", str(root)], check=True)
    _run_git(root, "remote", "add", "origin", "https://example.com/lib")
    _run_git(root, "remote", "add", "arbor", "https://example.com/lib.git")
    assert sync_remote_name(root) == "origin"
    assert remote_note(root) is None


def test_courses_json_is_not_derived_tracked():
    assert _is_derived_tracked(".arbor/courses.json") is False


def test_sync_show(tmp_path: Path):
    import contextlib

    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")
    set_remote(root, str(bare))
    set_shared(root, True)
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        code = cli.main(["sync", "--root", str(root), "--show"])
    assert code == 0
    data = json.loads(buf.getvalue().strip())
    assert data["remote"] == str(bare)
    assert data["shared"] is True
    assert data["last_synced_at"] is None


def test_last_synced_at_after_sync_and_continue(tmp_path: Path):
    import contextlib

    def _show_last_synced(root: Path) -> str | None:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            code = cli.main(["sync", "--root", str(root), "--show"])
        assert code == 0
        return json.loads(buf.getvalue().strip()).get("last_synced_at")

    bare, _a, b = _bare_and_clones(tmp_path)
    assert _show_last_synced(b) is None
    assert read_last_synced_at(b) is None

    (b / "note.md").write_text("# Note\n")
    _commit_all(b, "local note")
    sync_root(b)
    assert _run_git(b, "status", "--porcelain").stdout.strip() == ""
    ts_after_sync = _show_last_synced(b)
    assert ts_after_sync is not None
    assert ts_after_sync.endswith("Z")

    path = Path("Biology/digests/leaf.md")
    for root in (_a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text("line one\n")
        _commit_all(root, "leaf")
        migrate_derived_files(root)
    sync_root(_a)
    (_a / path).write_text("from A\n")
    _commit_all(_a, "A edit")
    sync_root(_a)
    (b / path).write_text("from B\n")
    _commit_all(b, "B edit")
    report = sync_root(b)
    assert not report.ok and report.action == "conflict"
    resolve_conflict(b, path.as_posix(), "mine")
    continue_sync(b)
    assert _run_git(b, "status", "--porcelain").stdout.strip() == ""
    ts_after_continue = _show_last_synced(b)
    assert ts_after_continue is not None
    assert ts_after_continue.endswith("Z")


def test_sync_ok_when_local_sync_state_not_writable(tmp_path: Path):
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    root = tmp_path / "solo"
    subprocess.run(["git", "clone", "-q", str(bare), str(root)], check=True)
    _run_git(root, "config", "user.email", "solo@test.local")
    _run_git(root, "config", "user.name", "Solo")
    set_remote(root, str(bare))
    (root / "note.md").write_text("# Hello\n")
    _commit_all(root, "add note")
    users = root / ".arbor" / "users"
    users.mkdir(parents=True)
    users.chmod(0o555)
    try:
        report = sync_root(root)
        assert report.ok and report.action == "pushed"
        assert read_last_synced_at(root) is None
    finally:
        users.chmod(0o755)


def test_viewer_sync_local_state_untracked_not_shown(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    import json as json_mod

    from arbor_worker.library import LIBRARY_REL, migrate_library_file

    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    owner = tmp_path / "owner"
    subprocess.run(["git", "clone", "-q", str(bare), str(owner)], check=True)
    _run_git(owner, "config", "user.email", "owner@test.local")
    _run_git(owner, "config", "user.name", "Owner")
    doc = {
        "name": "Lib",
        "created_by": "owner@test.local",
        "members": [
            {"email": "owner@test.local", "role": "owner"},
            {"email": "viewer@test.local", "role": "viewer"},
        ],
    }
    (owner / ".arbor").mkdir(parents=True)
    (owner / LIBRARY_REL).write_text(json_mod.dumps(doc, indent=2) + "\n", encoding="utf-8")
    migrate_library_file(owner)
    set_shared(owner, True)
    set_remote(owner, str(bare))
    _commit_all(owner, "init")
    _run_git(owner, "push", "-u", "origin", "HEAD")
    sync_root(owner)
    owner_gi = owner / ".gitignore"
    if owner_gi.is_file():
        lines = [
            ln
            for ln in owner_gi.read_text(encoding="utf-8").splitlines()
            if ln.strip() != ".arbor/users/*/local/"
        ]
        owner_gi.write_text("\n".join(lines) + ("\n" if lines else ""), encoding="utf-8")
        _run_git(owner, "add", ".gitignore")
        _run_git(owner, "commit", "-m", "drop local sync from gitignore")
        _run_git(owner, "push")

    viewer = tmp_path / "viewer"
    subprocess.run(["git", "clone", "-q", str(bare), str(viewer)], check=True)
    _run_git(viewer, "config", "user.email", "viewer@test.local")
    _run_git(viewer, "config", "user.name", "Viewer")
    set_remote(viewer, str(bare))
    gi = viewer / ".gitignore"

    monkeypatch.setenv("GIT_AUTHOR_EMAIL", "viewer@test.local")
    monkeypatch.setenv("GIT_COMMITTER_EMAIL", "viewer@test.local")
    ignore_before_sync = gi.read_text(encoding="utf-8") if gi.is_file() else ""
    report = sync_root(viewer)
    assert report.ok and report.action == "up_to_date"
    assert _run_git(viewer, "status", "--porcelain").stdout.strip() == ""
    ignore_after_sync = gi.read_text(encoding="utf-8") if gi.is_file() else ""
    assert ignore_after_sync == ignore_before_sync


# --- parallel jobs: deferred sync, sync --if-enabled, sync-abort (plan P1) ---


def _enable_sync_after_commit(root: Path, enabled: bool = True) -> None:
    settings = root / ".arbor" / "settings.json"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(json.dumps({"sync_after_commit": enabled}) + "\n")


def _worker_cli(argv: list[str]) -> tuple[int, str, str]:
    import contextlib

    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()


def _events(text: str) -> list[dict]:
    return [json.loads(line) for line in text.splitlines() if line.startswith("{")]


def _bare_head(bare: Path) -> str:
    return _run_git(bare, "rev-parse", "HEAD").stdout.strip()


def _write_jobs_running(root: Path, pid: int) -> Path:
    locks = root / ".git" / "arbor-locks"
    locks.mkdir(parents=True, exist_ok=True)
    marker = locks / "jobs-running"
    marker.write_text(f"{pid}\n")
    return marker


def _dead_pid() -> int:
    proc = subprocess.Popen(["true"])
    proc.wait()
    return proc.pid


def test_sync_if_enabled_is_a_noop_when_sync_after_commit_is_off(tmp_path: Path):
    bare, a, _ = _bare_and_clones(tmp_path)
    (a / "note.md").write_text("local\n")
    _commit_all(a, "local only")
    before = _bare_head(bare)

    code, out, err = _worker_cli(["sync", "--root", str(a), "--if-enabled"])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1])["action"] == "skipped"
    assert _bare_head(bare) == before


def test_sync_if_enabled_is_a_noop_without_a_remote(git_repo: Path):
    _enable_sync_after_commit(git_repo)

    code, out, err = _worker_cli(["sync", "--root", str(git_repo), "--if-enabled"])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1])["action"] == "skipped"


def test_sync_if_enabled_pushes_when_enabled(tmp_path: Path):
    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "note.md").write_text("local\n")
    _commit_all(a, "local commit")

    code, out, err = _worker_cli(["sync", "--root", str(a), "--if-enabled"])

    assert code == 0, err
    assert "local commit" in _run_git(bare, "log", "--pretty=%s").stdout


def test_sync_if_enabled_conflict_emits_sync_conflict_and_exits_two(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    for root in (a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text("line one\n")
        _commit_all(root, "leaf")
        migrate_derived_files(root)
    sync_root(a)
    (a / path).write_text("from A\n")
    _commit_all(a, "A edit")
    sync_root(a)
    (b / path).write_text("from B\n")
    _commit_all(b, "B edit")
    _enable_sync_after_commit(b)

    code, out, _ = _worker_cli(["sync", "--root", str(b), "--if-enabled"])

    assert code == 2
    conflict = [e for e in _events(out) if e["type"] == "sync_conflict"]
    assert conflict and path.as_posix() in conflict[0]["files"]
    assert (b / ".arbor" / "sync-conflict.json").is_file()


def test_sync_if_enabled_completes_on_a_library_with_a_legacy_gitignore(tmp_path: Path):
    # sync_root -> migrate_derived_files -> commit_batch takes the repo lock twice;
    # a non re-entrant lock would hang here until the timeout.
    import sys

    bare, a, _ = _bare_and_clones(tmp_path)
    (a / ".gitignore").write_text("_arbor_cache/\n")
    _commit_all(a, "legacy gitignore")
    _enable_sync_after_commit(a)

    proc = subprocess.run(
        [sys.executable, "-m", "arbor_worker", "sync", "--root", str(a), "--if-enabled"],
        capture_output=True,
        text=True,
        timeout=60,
    )

    assert proc.returncode == 0, proc.stderr
    log = _run_git(bare, "log", "--pretty=%s").stdout
    assert "chore: ignore derived Arbor files" in log
    assert ".arbor/*.db" in (a / ".gitignore").read_text()


def _emitter_buf() -> tuple[object, io.StringIO]:
    from arbor_worker.events import EventEmitter

    buf = io.StringIO()
    return EventEmitter(buf), buf


def test_maybe_sync_defers_and_marks_sync_owed_with_a_live_jobs_marker(tmp_path: Path):
    import os

    from arbor_worker.sync import maybe_sync_after_commit

    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "note.md").write_text("local\n")
    _commit_all(a, "grading commit")
    _write_jobs_running(a, os.getpid())
    before = _bare_head(bare)
    emitter, buf = _emitter_buf()

    maybe_sync_after_commit(a, emitter)

    assert [e["type"] for e in _events(buf.getvalue())] == ["sync_deferred"]
    assert (a / ".git" / "arbor-locks" / "sync-owed").is_file()
    assert _bare_head(bare) == before


def test_maybe_sync_ignores_a_jobs_marker_with_a_dead_pid(tmp_path: Path):
    from arbor_worker.sync import maybe_sync_after_commit

    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "note.md").write_text("local\n")
    _commit_all(a, "after a crash")
    _write_jobs_running(a, _dead_pid())
    emitter, buf = _emitter_buf()

    maybe_sync_after_commit(a, emitter)

    assert "sync_deferred" not in [e["type"] for e in _events(buf.getvalue())]
    assert not (a / ".git" / "arbor-locks" / "sync-owed").exists()
    assert "after a crash" in _run_git(bare, "log", "--pretty=%s").stdout


def test_maybe_sync_pushes_with_a_dirty_tracked_file_and_no_marker(tmp_path: Path):
    from arbor_worker.sync import maybe_sync_after_commit

    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "tracked.md").write_text("v1\n")
    _commit_all(a, "tracked")
    (a / "tracked.md").write_text("v2 edited by the user\n")  # dirty, uncommitted
    (a / "other.md").write_text("grading\n")
    _run_git(a, "add", "other.md")
    _run_git(a, "commit", "-m", "grading commit", "--", "other.md")
    emitter, buf = _emitter_buf()

    maybe_sync_after_commit(a, emitter)

    types = [e["type"] for e in _events(buf.getvalue())]
    assert "sync_deferred" not in types and "error" not in types
    assert "grading commit" in _run_git(bare, "log", "--pretty=%s").stdout


def test_a_successful_sync_removes_the_sync_owed_marker(tmp_path: Path):
    bare, a, _ = _bare_and_clones(tmp_path)
    locks = a / ".git" / "arbor-locks"
    locks.mkdir(parents=True, exist_ok=True)
    (locks / "sync-owed").write_text("1\n")

    report = sync_root(a)

    assert report.ok
    assert not (locks / "sync-owed").exists()


def test_sync_abort_clears_the_conflict_session_and_keeps_local_commits(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    path = Path("Biology/digests/leaf.md")
    for root in (a, b):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text("line one\n")
        _commit_all(root, "leaf")
        migrate_derived_files(root)
    sync_root(a)
    (a / path).write_text("from A\n")
    _commit_all(a, "A edit")
    sync_root(a)
    (b / path).write_text("from B\n")
    _commit_all(b, "B edit")
    assert sync_root(b).action == "conflict"
    session = b / ".arbor" / "sync-conflict.json"
    assert session.is_file()
    locks = b / ".git" / "arbor-locks"
    locks.mkdir(parents=True, exist_ok=True)
    (locks / "sync-owed").write_text("1\n")
    local_head = _run_git(b, "rev-parse", "HEAD").stdout.strip()

    code, out, err = _worker_cli(["sync-abort", "--root", str(b)])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1])["ok"] is True
    assert not session.exists()
    assert not (locks / "sync-owed").exists()
    assert _run_git(b, "rev-parse", "HEAD").stdout.strip() == local_head
    assert (b / path).read_text() == "from B\n"
    assert not (b / ".git" / "rebase-merge").exists()


def test_sync_abort_without_a_conflict_is_a_noop(git_repo: Path):
    code, out, err = _worker_cli(["sync-abort", "--root", str(git_repo)])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1])["ok"] is True


def test_sync_git_reads_run_with_no_optional_locks(git_repo: Path):
    seen: list[list[str]] = []

    def spy(argv, **kwargs):
        seen.append(list(argv))
        return subprocess.run(argv, **kwargs)

    sync_mod._git(git_repo, ["status", "--porcelain"], runner=spy)
    sync_mod._git(git_repo, ["ls-files"], runner=spy)

    assert seen and all("--no-optional-locks" in argv for argv in seen)


# --- QA F8/F9: the owed-sync marker never strands a commit or outlives its sync ---


@pytest.mark.parametrize("last_job_finishes", ["before_the_marker_write", "after_the_marker_write"])
def test_a_deferred_commit_is_not_stranded_when_the_last_job_finishes_mid_decision(
    tmp_path: Path, monkeypatch, last_job_finishes: str
):
    import os

    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "grade.md").write_text("ui commit\n")
    _commit_all(a, "ui: grading commit")
    jobs_marker = _write_jobs_running(a, os.getpid())
    owed = a / ".git" / "arbor-locks" / "sync-owed"
    real_mark = sync_mod.mark_sync_owed

    def mark_while_the_last_job_finishes(root: Path) -> None:
        # The desktop's last job ends: it removes jobs-running, then looks at sync-owed.
        if last_job_finishes == "before_the_marker_write":
            jobs_marker.unlink()
        real_mark(root)
        if last_job_finishes == "after_the_marker_write":
            jobs_marker.unlink()

    monkeypatch.setattr(sync_mod, "mark_sync_owed", mark_while_the_last_job_finishes)
    emitter, _buf = _emitter_buf()

    result = sync_mod.sync_after_commit(a, emitter)

    # No job is left to run the owed sync, so the commit must be pushed now.
    assert result.status == "synced"
    assert "ui: grading commit" in _run_git(bare, "log", "--pretty=%s").stdout
    assert not owed.exists()


# --- council C1: the jobs-running check and the sync share one repo_lock hold ---

_COMMITTER_AT_THE_DOOR = """
import sys
from pathlib import Path

from arbor_worker import sync as sync_mod
from arbor_worker.events import EventEmitter

real_remote_url = sync_mod.remote_url


def remote_url_then_announce(root, *args, **kwargs):
    url = real_remote_url(root, *args, **kwargs)
    print("at-the-door", flush=True)
    return url


# remote_url is the last thing sync_after_commit does before it decides about the jobs marker
sync_mod.remote_url = remote_url_then_announce
result = sync_mod.sync_after_commit(Path(sys.argv[1]), EventEmitter(sys.stderr))
print(result.status, flush=True)
"""


def test_a_committer_waiting_on_the_repo_lock_sees_a_job_marker_written_meanwhile(
    tmp_path: Path,
):
    import os
    import sys
    import time

    from arbor_worker.gitstate import repo_lock

    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a)
    (a / "grade.md").write_text("ui commit\n")
    _commit_all(a, "ui: grading commit")
    before = _bare_head(bare)
    owed = a / ".git" / "arbor-locks" / "sync-owed"

    # A sync of this library is running (it holds git.lock). A UI committer finishes its
    # commit and reaches sync_after_commit; it has to wait for that sync.
    with repo_lock(a):
        child = subprocess.Popen(
            [sys.executable, "-c", _COMMITTER_AT_THE_DOOR, str(a)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert child.stdout.readline().strip() == "at-the-door"
        time.sleep(0.5)  # the committer is now parked on the lock (or past the marker check)
        # The desktop starts a job: Rust writes jobs-running, then waits for git.lock.
        _write_jobs_running(a, os.getpid())

    out, err = child.communicate(timeout=60)

    # The marker was written before the committer's check ran, so it must defer: it may not
    # rebase the library under the job that is starting.
    assert out.strip().splitlines()[-1] == "deferred", err
    assert owed.is_file()
    assert _bare_head(bare) == before


def test_sync_if_enabled_clears_a_stale_sync_owed_marker_when_sync_is_off(tmp_path: Path):
    bare, a, _ = _bare_and_clones(tmp_path)
    _enable_sync_after_commit(a, False)
    owed = a / ".git" / "arbor-locks" / "sync-owed"
    owed.parent.mkdir(parents=True, exist_ok=True)
    owed.write_text("1\n")  # left by a deferral, before the user turned sync off

    code, out, err = _worker_cli(["sync", "--root", str(a), "--if-enabled"])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1]) == {
        "ok": True, "action": "skipped", "reason": "off",
    }
    assert not owed.exists()


def test_sync_if_enabled_clears_a_stale_sync_owed_marker_without_a_remote(git_repo: Path):
    _enable_sync_after_commit(git_repo)  # sync on, but this library has no remote
    owed = git_repo / ".git" / "arbor-locks" / "sync-owed"
    owed.parent.mkdir(parents=True, exist_ok=True)
    owed.write_text("1\n")  # left by a deferral, before the remote was removed

    code, out, err = _worker_cli(["sync", "--root", str(git_repo), "--if-enabled"])

    assert code == 0, err
    assert json.loads(out.strip().splitlines()[-1]) == {
        "ok": True, "action": "skipped", "reason": "no_remote",
    }
    assert not owed.exists()


# --- the saved conflict session, paths inside the library, and kept choices --------------

SESSION = ".arbor/sync-conflict.json"


def _diverge(a: Path, b: Path, rel: str, base: str = "base\n") -> None:
    """A pushed version of `rel` in `a` that conflicts with an unpushed one in `b`."""
    (a / rel).parent.mkdir(parents=True, exist_ok=True)
    (a / rel).write_text(base)
    _commit_all(a, f"base {rel}")
    sync_root(a)
    sync_root(b)
    (a / rel).write_text("theirs\n")
    _commit_all(a, f"theirs {rel}")
    sync_root(a)
    (b / rel).write_text("mine\n")
    _commit_all(b, f"mine {rel}")


def _session(root: Path) -> dict:
    return json.loads((root / SESSION).read_text())


def _push_session(root: Path, session: dict) -> None:
    (root / SESSION).parent.mkdir(exist_ok=True)
    (root / SESSION).write_text(json.dumps(session))
    _run_git(root, "add", "-f", SESSION)
    _run_git(root, "commit", "-m", "a session")
    _run_git(root, "push", "origin", "HEAD")


@pytest.mark.parametrize(
    "change",
    [
        {"upstream": "--no-stat"},
        {"upstream": "arbor/other"},
        {"upstream": "HEAD"},
        {"upstream": None},
        {"branch": "other"},
        {"branch": "other", "upstream": "origin/other"},
        {"strategy": "other"},
        {"files": "leaf.md"},
        {"files": [{"path": "../leaf.md", "choice": "mine", "mine": "x"}]},
        {"files": [{"path": "/leaf.md", "choice": "mine", "mine": "x"}]},
        {"files": [{"path": ".git/leaf", "choice": "mine", "mine": "x"}]},
        {"files": [{"path": "leaf.md", "choice": "other", "mine": "x"}]},
        {"files": [{"path": "leaf.md", "choice": "mine", "mine": 1}]},
    ],
)
def test_a_session_that_does_not_fit_the_library_is_refused_and_can_be_aborted(
    tmp_path: Path, change: dict, monkeypatch: pytest.MonkeyPatch
):
    bare, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    _run_git(a, "push", "origin", "HEAD:refs/heads/other")
    assert sync_root(b).action == "conflict"
    resolve_conflict(b, "leaf.md", "mine")
    (b / SESSION).write_text(json.dumps({**_session(b), **change}))
    head = _run_git(b, "rev-parse", "HEAD").stdout
    integrations: list[list[str]] = []
    real_git = sync_mod._git

    def spy(root, args, **kwargs):
        if args[0] in ("rebase", "merge"):
            integrations.append(args)
        return real_git(root, args, **kwargs)

    monkeypatch.setattr(sync_mod, "_git", spy)
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        continue_sync(b)
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        resolve_conflict(b, "leaf.md", "theirs")
    assert integrations == []
    assert _run_git(b, "rev-parse", "HEAD").stdout == head
    assert sync_mod.abort_sync(b) is True
    assert not (b / SESSION).exists()
    assert sync_root(b).action == "conflict"


def test_a_session_that_is_not_json_is_refused(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    sync_root(b)
    (b / SESSION).write_text("{")
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        continue_sync(b)
    assert sync_mod.abort_sync(b) is True


def test_a_session_whose_remote_branch_is_gone_is_refused(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    sync_root(b)
    resolve_conflict(b, "leaf.md", "mine")
    _run_git(b, "update-ref", "-d", f"refs/remotes/{_session(b)['upstream']}")
    with pytest.raises(SyncConflictError, match="is gone"):
        continue_sync(b)


@pytest.mark.parametrize("name", [SESSION, ".arbor/Sync-Conflict.json"])
def test_a_session_git_tracks_is_refused_and_abort_leaves_a_clean_library(
    tmp_path: Path, name: str
):
    _, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    sync_root(b)
    resolve_conflict(b, "leaf.md", "mine")
    if name != SESSION:
        if (b / name).exists() and (b / name).samefile(b / SESSION):
            # Case-insensitive disk: rename in place so git records `name`'s case.
            (b / SESSION).rename(b / name)
        else:
            # One file under two names, as on a disk that ignores letter case.
            (b / name).unlink(missing_ok=True)
            (b / name).hardlink_to(b / SESSION)
    _run_git(b, "add", "-f", name)
    _run_git(b, "commit", "-m", "a session")
    assert name in _run_git(b, "ls-files").stdout.splitlines()
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        continue_sync(b)
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        resolve_conflict(b, "leaf.md", "theirs")
    assert sync_mod.abort_sync(b) is True
    assert not (b / SESSION).exists()
    assert not (b / name).exists()
    assert _run_git(b, "status", "--porcelain").stdout == ""


def test_a_sync_keeps_a_file_whose_name_differs_from_the_session_in_case(tmp_path: Path):
    bare, a, _ = _bare_and_clones(tmp_path)
    other = a / ".arbor/Sync-Conflict.json"
    other.parent.mkdir()
    if (a / ".ARBOR").exists():
        pytest.skip("this disk ignores letter case")
    other.write_text("notes\n")
    _commit_all(a, "notes")
    assert sync_root(a).action == "pushed"
    assert other.read_text() == "notes\n"
    assert _run_git(bare, "show", "HEAD:.arbor/Sync-Conflict.json").stdout == "notes\n"


def test_abort_says_when_the_session_is_behind_a_link(tmp_path: Path):
    _, _, b = _bare_and_clones(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "sync-conflict.json").write_text("keep\n")
    (b / ".arbor").symlink_to(outside)
    code, _, err = _worker_cli(["sync-abort", "--root", str(b)])
    assert code == 1 and "a folder above it is a link" in err
    assert (outside / "sync-conflict.json").read_text() == "keep\n"


def test_a_staged_session_does_not_stop_a_sync(tmp_path: Path):
    _, a, _ = _bare_and_clones(tmp_path)
    sync_root(a)
    (a / SESSION).write_text("{}")
    _run_git(a, "add", "-f", SESSION)
    assert sync_root(a).action == "up_to_date"
    assert not (a / SESSION).exists()
    assert _run_git(a, "status", "--porcelain").stdout == ""


def test_a_sync_that_integrates_closes_the_open_conflict(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    assert sync_root(b).action == "conflict"
    (a / "leaf.md").write_text("base\n")
    _commit_all(a, "back to base")
    sync_root(a)
    assert sync_root(b).action == "integrated"
    assert (b / "leaf.md").read_text() == "mine\n"
    assert not (b / SESSION).exists()


def test_a_pulled_session_does_not_open_a_conflict(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    sync_root(b)
    sync_root(a)
    _push_session(a, {"strategy": "rebase", "upstream": "x", "branch": "x", "files": []})
    (a / "note.md").write_text("note\n")
    _commit_all(a, "note")
    _run_git(a, "push", "origin", "HEAD")
    assert sync_root(b).action == "integrated"
    assert (b / "note.md").read_text() == "note\n"
    assert not (b / SESSION).exists()
    assert _run_git(b, "status", "--porcelain").stdout == ""
    assert SESSION not in _run_git(bare, "ls-tree", "-r", "--name-only", "HEAD").stdout


def test_a_pulled_session_does_not_open_a_conflict_for_a_viewer(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    (a / ".arbor").mkdir(exist_ok=True)
    (a / ".arbor/library.json").write_text(
        json.dumps(
            {
                "name": "L",
                "created_by": "a@test.local",
                "members": [
                    {"email": "a@test.local", "role": "owner"},
                    {"email": "sync@test.local", "role": "viewer"},
                ],
            }
        )
    )
    _commit_all(a, "library")
    sync_root(a)
    sync_root(b)
    for upstream in ("x", "y"):
        _push_session(a, {"strategy": "merge", "upstream": upstream, "branch": "x", "files": []})
        head = _bare_head(bare)
        assert sync_root(b).action == "integrated"
        assert not (b / SESSION).exists()
        assert _run_git(b, "status", "--porcelain").stdout == ""
        assert _run_git(b, "rev-parse", "HEAD").stdout.strip() == head
    assert sync_root(b).action == "up_to_date"


def test_a_conflict_keeps_its_own_session_when_the_pull_brings_one(tmp_path: Path):
    bare, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    _push_session(a, {"strategy": "rebase", "upstream": "x", "branch": "x", "files": []})
    assert sync_root(b).action == "conflict"
    assert [f["path"] for f in _session(b)["files"]] == ["leaf.md"]
    resolve_conflict(b, "leaf.md", "mine")
    assert continue_sync(b).action == "integrated"
    assert (b / "leaf.md").read_text() == "mine\n"
    assert not (b / SESSION).exists()
    assert _run_git(b, "status", "--porcelain").stdout == ""
    assert SESSION not in _run_git(bare, "ls-tree", "-r", "--name-only", "HEAD").stdout


@pytest.mark.parametrize("shared", [False, True])
def test_continue_on_a_branch_with_a_slash_and_a_file_deleted_on_their_side(
    tmp_path: Path, shared: bool
):
    bare, a, b = _bare_and_clones(tmp_path)
    for root in (a, b):
        _run_git(root, "checkout", "-q", "-b", "feat/x")
        set_shared(root, shared)
    (a / "leaf.md").write_text("base\n")
    _run_git(a, "add", "leaf.md")
    _run_git(a, "commit", "-m", "base")
    sync_root(a)
    sync_root(b)
    _run_git(a, "rm", "-q", "leaf.md")
    _run_git(a, "commit", "-m", "delete")
    sync_root(a)
    (b / "leaf.md").write_text("mine\n")
    _run_git(b, "add", "leaf.md")
    _run_git(b, "commit", "-m", "edit")
    assert sync_root(b).action == "conflict"
    session = _session(b)
    assert session["upstream"] == "origin/feat/x"
    assert session["strategy"] == ("merge" if shared else "rebase")
    assert session["files"][0]["theirs"] is None
    resolve_conflict(b, "leaf.md", "mine")
    assert continue_sync(b).action == "integrated"
    assert _run_git(bare, "show", "feat/x:leaf.md").stdout == "mine\n"


@pytest.mark.parametrize("linked", ["file", "dangling", "folder"])
def test_library_state_is_not_written_through_a_link(tmp_path: Path, linked: str):
    _, _, b = _bare_and_clones(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "sync.json").write_text("keep\n")
    (outside / "sync-conflict.json").write_text("keep\n")
    before = sorted(p.name for p in outside.iterdir())
    local = b / ".arbor/users/sync@test.local/local"
    if linked == "folder":
        (b / ".arbor").symlink_to(outside)
    else:
        local.mkdir(parents=True)
        end = "" if linked == "file" else "-new"
        (b / ".arbor/sync.json").symlink_to(outside / f"sync.json{end}")
        (b / SESSION).symlink_to(outside / f"sync-conflict.json{end}")
        (local / "sync.json").symlink_to(outside / f"sync.json{end}")
    with pytest.raises(GitSyncError, match=r"\.arbor/sync\.json"):
        set_shared(b, True)
    with pytest.raises(GitSyncError, match=r"sync\.json"):
        sync_mod.write_last_synced_at(b)
    with pytest.raises(GitSyncError, match=r"sync-conflict\.json"):
        sync_mod._write_conflict_session(b, {})
    with pytest.raises(SyncConflictError, match="saved sync conflict can't be used"):
        continue_sync(b)
    code, _, err = _worker_cli(["sync", "--root", str(b), "--shared"])
    assert code == 1 and ".arbor/sync.json" in err
    if linked != "folder":
        sync_mod.abort_sync(b)
    assert sorted(p.name for p in outside.iterdir()) == before
    assert (outside / "sync.json").read_text() == "keep\n"
    assert (outside / "sync-conflict.json").read_text() == "keep\n"


def test_a_sync_after_a_pulled_link_succeeds_without_writing_through_it(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    sync_root(b)
    sync_root(a)
    outside = tmp_path / "outside"
    outside.mkdir()
    (a / ".arbor/users").mkdir(parents=True, exist_ok=True)
    shutil.rmtree(b / ".arbor/users/sync@test.local")
    (a / ".arbor/users/sync@test.local").symlink_to(outside)
    _run_git(a, "add", "-f", ".arbor/users/sync@test.local")
    _run_git(a, "commit", "-m", "a link")
    _run_git(a, "push", "origin", "HEAD")
    assert sync_root(b).ok
    assert (b / ".arbor/users/sync@test.local").is_symlink()
    assert list(outside.iterdir()) == []


@pytest.mark.parametrize("linked", ["file", "folder"])
def test_a_choice_is_not_written_through_a_link(tmp_path: Path, linked: str):
    _, _, b = _bare_and_clones(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "leaf.md").write_text("keep\n")
    if linked == "folder":
        (b / "course").symlink_to(outside)
    else:
        (b / "course").mkdir()
        (b / "course/leaf.md").symlink_to(outside / "leaf.md")
    with pytest.raises(GitSyncError, match="course/leaf.md"):
        sync_mod._apply_file_choice(
            b, {"path": "course/leaf.md", "choice": "mine", "mine": "new\n"}
        )
    assert (outside / "leaf.md").read_text() == "keep\n"


def test_a_library_reached_through_a_link_syncs_and_resolves(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    link = tmp_path / "link"
    link.symlink_to(b)
    _diverge(a, link, "course/leaf.md")
    assert sync_root(link).action == "conflict"
    resolve_conflict(link, "course/leaf.md", "mine")
    assert continue_sync(link).action == "integrated"
    assert (b / "course/leaf.md").read_text() == "mine\n"
    assert read_last_synced_at(link) is not None


def test_a_conflict_in_a_file_with_a_non_ascii_name_can_be_continued(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    rel = "course/digests/é ü.md"
    _diverge(a, b, rel)
    assert sync_root(b).files == [rel]
    resolve_conflict(b, rel, "mine")
    assert continue_sync(b).action == "integrated"
    assert (b / rel).read_text() == "mine\n"


def test_a_derived_file_with_a_non_ascii_name_is_untracked(git_repo: Path):
    chat = git_repo / ".arbor/chat/é.json"
    chat.parent.mkdir(parents=True)
    chat.write_text("{}")
    _commit_all(git_repo, "chat")
    migrate_derived_files(git_repo)
    assert ".arbor/chat" not in _run_git(git_repo, "ls-files").stdout
    assert chat.is_file()


@pytest.mark.parametrize("shared", [False, True])
def test_a_sync_during_an_open_conflict_keeps_choices_for_unchanged_files(
    tmp_path: Path, shared: bool
):
    _, a, b = _bare_and_clones(tmp_path)
    for name in ("one.md", "two.md", "three.md"):
        (a / name).write_text("base\n")
    _commit_all(a, "base")
    sync_root(a)
    sync_root(b)
    for root, text in ((a, "theirs\n"), (b, "mine\n")):
        set_shared(root, shared)
        for name in ("one.md", "two.md", "three.md"):
            (root / name).write_text(text)
        _run_git(root, "commit", "-am", text.strip())
    sync_root(a)
    _enable_sync_after_commit(b)
    assert sync_root(b).action == "conflict"
    resolve_conflict(b, "one.md", "theirs")
    resolve_conflict(b, "two.md", "mine")
    resolve_conflict(b, "three.md", "edit", content="both\n")
    (a / "two.md").write_text("theirs, newer\n")
    _run_git(a, "commit", "-am", "newer")
    sync_root(a)
    (b / "grade.md").write_text("grade\n")
    _run_git(b, "add", "grade.md")
    _run_git(b, "commit", "-m", "grade")
    emitter, _ = _emitter_buf()
    assert sync_mod.sync_after_commit(b, emitter).status == "conflict"
    files = {f["path"]: f for f in _session(b)["files"]}
    assert files["one.md"]["choice"] == "theirs"
    assert files["three.md"]["choice"] == "edit"
    assert files["three.md"]["edit_content"] == "both\n"
    assert "choice" not in files["two.md"]
    assert files["two.md"]["theirs"] == "theirs, newer\n"
    resolve_conflict(b, "two.md", "theirs")
    assert continue_sync(b).action == "integrated"
    assert (b / "one.md").read_text() == "theirs\n"
    assert (b / "two.md").read_text() == "theirs, newer\n"
    assert (b / "three.md").read_text() == "both\n"


def test_continue_asks_again_for_a_file_that_changed_since_the_choice(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    _diverge(a, b, "leaf.md")
    sync_root(b)
    resolve_conflict(b, "leaf.md", "theirs")
    (a / "leaf.md").write_text("theirs, newer\n")
    _commit_all(a, "newer")
    sync_root(a)
    _run_git(b, "fetch", "origin")
    assert continue_sync(b).action == "conflict"
    entry = _session(b)["files"][0]
    assert "choice" not in entry
    assert entry["theirs"] == "theirs, newer\n"


INDEX = ".arbor/arbor.db"
DIGEST = "course/digests/leaf.md"


def _shared_library(tmp_path: Path, role: str = "editor") -> tuple[Path, Path]:
    """A library on a remote, with a digest and a second course, and its owner's copy."""
    bare = tmp_path / "remote.git"
    _run_git(tmp_path, "init", "--bare", "-b", "main", str(bare))
    owner = tmp_path / "owner"
    _run_git(tmp_path, "clone", str(bare), str(owner))
    _run_git(owner, "config", "user.email", "a@test.local")
    _run_git(owner, "config", "user.name", "A")
    (owner / ".arbor").mkdir()
    (owner / "biology").mkdir()
    (owner / "biology/course.md").write_text("biology\n")
    (owner / DIGEST).parent.mkdir(parents=True)
    (owner / DIGEST).write_text("# Leaf\n\nquuxword\n")
    members = [
        {"email": "a@test.local", "role": "owner"},
        {"email": "sync@test.local", "role": role},
    ]
    (owner / ".arbor/library.json").write_text(
        json.dumps({"name": "L", "created_by": "a@test.local", "members": members})
    )
    _commit_all(owner, "library")
    _run_git(owner, "push", "origin", "HEAD")
    return bare, owner


def _join(bare: Path, dest: Path) -> Path:
    join_library(str(bare), dest)
    _run_git(dest, "config", "user.email", "sync@test.local")
    _run_git(dest, "config", "user.name", "Sync Test")
    return dest


def _push_link(owner: Path, rel: str, target: Path) -> None:
    _run_git(owner, "pull", "--no-rebase", "--no-edit", "origin", "HEAD")
    path = owner / rel
    if path.is_dir():
        shutil.rmtree(path)
    else:
        path.unlink(missing_ok=True)
    path.symlink_to(target)
    _run_git(owner, "add", "-f", rel)
    _run_git(owner, "commit", "-m", "link")
    _run_git(owner, "push", "origin", "HEAD")


def _tree_mode(root: Path, rel: str) -> str:
    return _run_git(root, "ls-tree", "HEAD", "--", rel).stdout.split(" ")[0]


@pytest.mark.parametrize("who", ["editor", "viewer", "new member", "had the link"])
@pytest.mark.parametrize("rel", [INDEX, DIGEST, "biology"])
def test_a_shared_library_keeps_a_pulled_link_as_a_plain_file(tmp_path: Path, rel: str, who: str):
    bare, owner = _shared_library(tmp_path, "viewer" if who == "viewer" else "editor")
    outside = tmp_path / "outside"
    outside.mkdir()
    target = outside if rel == "biology" else outside / "new"
    member = tmp_path / "member"
    if who != "new member":
        _join(bare, member)
        sync_root(member)
    _push_link(owner, rel, target)
    if who == "new member":
        _join(bare, member)
    elif who == "had the link":
        _run_git(member, "config", "--unset", "core.symlinks")
        _run_git(member, "fetch", "origin")
        _run_git(member, "merge", "--no-edit", "origin/main")
        assert (member / rel).is_symlink()
    for _ in range(2):
        assert sync_root(member).ok
    assert sync_root(member).action == "up_to_date"
    assert (member / rel).is_file() and not (member / rel).is_symlink()
    if rel != INDEX:
        assert (member / rel).read_text() == str(target)
        assert _run_git(member, "status", "--porcelain", "--", rel).stdout == ""
    reindex_root(member)
    assert _indexed_bodies(member, "quuxword") == (
        [] if rel == DIGEST else ["# Leaf\n\nquuxword"]
    )
    assert list(outside.iterdir()) == []

    # The link goes away again, and the next sync follows.
    _run_git(owner, "pull", "--no-rebase", "--no-edit", "origin", "main")
    (owner / rel).unlink(missing_ok=True)
    _run_git(owner, "rm", "-q", "--cached", "--ignore-unmatch", rel)
    (owner / "note.md").write_text("note\n")
    _run_git(owner, "add", "note.md")
    _run_git(owner, "commit", "-m", "no link")
    _run_git(owner, "push", "origin", "HEAD")
    assert sync_root(member).action == "integrated"
    assert (member / "note.md").is_file()
    assert (member / rel).exists() == (rel == INDEX)


@pytest.mark.parametrize("role", ["editor", "viewer"])
def test_a_link_in_place_of_the_arbor_folder_is_not_pulled(tmp_path: Path, role: str):
    bare, owner = _shared_library(tmp_path, role)
    member = _join(bare, tmp_path / "member")
    sync_root(member)
    outside = tmp_path / "outside"
    outside.mkdir()
    _push_link(owner, ".arbor", outside)
    with pytest.raises(GitSyncError, match=r"would lose untracked files in them:\n\t\.arbor"):
        sync_root(member)
    assert (member / ".arbor/library.json").is_file()
    with pytest.raises(LibraryError, match="Missing or invalid library.json"):
        _join(bare, tmp_path / "new")
    assert not (tmp_path / "new").exists()
    assert list(outside.iterdir()) == []
    _run_git(owner, "revert", "--no-edit", "HEAD")
    _run_git(owner, "push", "origin", "HEAD")
    assert sync_root(member).action == "integrated"


def test_a_library_whose_arbor_folder_already_is_a_link_is_not_written_through_it(tmp_path: Path):
    bare, owner = _shared_library(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    _push_link(owner, ".arbor", outside)
    member = tmp_path / "member"
    _init_clone(bare, member)
    assert (member / ".arbor").is_symlink()
    assert sync_root(member).action in ("pushed", "up_to_date")
    with pytest.raises(GitSyncError, match="is a link"):
        reindex_root(member)
    assert list(outside.iterdir()) == []


def test_a_link_changed_or_made_by_the_user_is_not_lost(tmp_path: Path):
    bare, owner = _shared_library(tmp_path)
    _push_link(owner, DIGEST, tmp_path / "first")
    member = tmp_path / "member"
    _init_clone(bare, member)
    (member / DIGEST).unlink()
    (member / DIGEST).symlink_to(tmp_path / "second")
    (member / "mine").symlink_to(tmp_path)
    sync_root(member)
    assert not (member / DIGEST).is_symlink()
    assert (member / DIGEST).read_text() == str(tmp_path / "second")
    assert (member / "mine").is_symlink()


def test_a_folder_the_user_replaced_by_a_link_does_not_stop_a_sync(tmp_path: Path):
    bare, owner = _shared_library(tmp_path)
    _push_link(owner, DIGEST, tmp_path / "first")
    member = _join(bare, tmp_path / "member")
    elsewhere = tmp_path / "elsewhere"
    (member / "course").rename(elsewhere)
    (member / "course").symlink_to(elsewhere)
    (elsewhere / "digests/leaf.md").unlink()
    (elsewhere / "digests/leaf.md").symlink_to(tmp_path / "second")
    assert sync_root(member).ok
    assert (member / "course").is_symlink()
    assert (elsewhere / "digests/leaf.md").is_symlink()


def test_a_library_that_is_not_shared_keeps_its_links(tmp_path: Path):
    _, a, b = _bare_and_clones(tmp_path)
    (a / "link.md").symlink_to("leaf.md")
    _commit_all(a, "link")
    sync_root(a)
    sync_root(b)
    assert (a / "link.md").is_symlink() and (b / "link.md").is_symlink()
    assert _run_git(b, "config", "--local", "--get-regexp", "core").stdout.count("symlinks") == 0
    assert cli.main(["sync", "--root", str(b), "--shared"]) == 0
    assert (b / "link.md").read_text() == "leaf.md" and not (b / "link.md").is_symlink()


def test_a_file_written_over_a_kept_link_is_committed_as_a_file(tmp_path: Path):
    bare, owner = _shared_library(tmp_path)
    _push_link(owner, DIGEST, tmp_path / "outside")
    member = _join(bare, tmp_path / "member")
    text = "# Leaf\n\n" + "word " * 2000
    (member / DIGEST).write_text(text)
    commit_batch(member, [Path(DIGEST)], "digest: leaf")
    assert _tree_mode(member, DIGEST) == "100644"
    sync_root(member)
    # A member without the setting gets the text, not a link made of it.
    _run_git(owner, "pull", "--no-rebase", "origin", "main")
    assert (owner / DIGEST).read_text() == text and not (owner / DIGEST).is_symlink()


@pytest.mark.parametrize("paths", [[DIGEST, "link.md"], ["link.md", "note.md"], ["."]])
def test_a_kept_link_that_did_not_change_is_committed_as_a_link(tmp_path: Path, paths: list[str]):
    bare, owner = _shared_library(tmp_path)
    _push_link(owner, "link.md", tmp_path / "one")
    _push_link(owner, DIGEST, tmp_path / "two")
    member = _join(bare, tmp_path / "member")
    (member / DIGEST).write_text("# Leaf\n")
    (member / "note.md").write_text("note\n")
    commit_batch(member, [Path(path) for path in paths], "digest: leaf")
    assert _tree_mode(member, "link.md") == "120000"
    assert _tree_mode(member, DIGEST) == ("100644" if paths[0] != "link.md" else "120000")
    assert _tree_mode(member, "note.md") == ("" if paths[0] == DIGEST else "100644")


def test_a_pulled_index_link_stays_refused_when_not_shared(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
):
    _, a, b = _bare_and_clones(tmp_path)
    sync_root(a)
    sync_root(b)
    outside = tmp_path / "outside.db"
    (b / INDEX).unlink(missing_ok=True)
    _push_link(a, INDEX, outside)
    assert sync_root(b).action == "integrated"
    assert "is a link" in capsys.readouterr().err
    for _ in range(2):
        sync_root(b)
        with pytest.raises(GitSyncError, match="is a link"):
            reindex_root(b)
    assert not outside.exists()
    (b / INDEX).unlink()
    reindex_root(b)
    sync_root(b)
    assert _run_git(b, "ls-files", "--", INDEX).stdout == ""
    assert sync_root(b).ok


@pytest.mark.parametrize("dropped", [False, True])
def test_a_library_with_a_pulled_index_link_keeps_syncing_when_not_shared(
    tmp_path: Path, dropped: bool
):
    _, a, b = _bare_and_clones(tmp_path)
    sync_root(a)
    sync_root(b)
    (b / INDEX).unlink(missing_ok=True)
    _push_link(a, INDEX, tmp_path / "outside.db")
    sync_root(b)
    if dropped:
        _run_git(a, "rm", "-q", "--cached", INDEX)
    (a / "note.md").write_text("note\n")
    _run_git(a, "add", "note.md")
    _run_git(a, "commit", "-m", "note")
    _run_git(a, "push", "origin", "HEAD")
    assert sync_root(b).action == "integrated"
    assert (b / "note.md").is_file()
    assert (b / INDEX).is_symlink() != dropped
    assert not (tmp_path / "outside.db").exists()


@pytest.mark.parametrize("upstream_dropped_it", [True, False])
def test_the_user_s_own_link_over_a_tracked_index_does_not_stop_a_sync(
    tmp_path: Path, upstream_dropped_it: bool
):
    _, a, b = _bare_and_clones(tmp_path)
    sync_root(a)
    open_db(a).close()
    _run_git(a, "add", "-f", INDEX)
    _run_git(a, "commit", "-m", "index")
    _run_git(a, "push", "origin", "HEAD")
    _run_git(b, "fetch", "-q", "origin")
    _run_git(b, "reset", "-q", "--hard", "@{upstream}")
    (b / INDEX).rename(tmp_path / "own.db")
    (b / INDEX).symlink_to(tmp_path / "own.db")
    (a / "note.md").write_text("note\n")
    if upstream_dropped_it:
        _run_git(a, "rm", "-q", "--cached", INDEX)
    _run_git(a, "add", "note.md")
    _run_git(a, "commit", "-m", "note")
    _run_git(a, "push", "origin", "HEAD")
    assert sync_root(b).action == "integrated"
    assert _run_git(b, "ls-files", "--", INDEX).stdout == ""
    reindex_root(b)
    # While upstream tracks a file there, git itself puts it in place of the link.
    assert (b / INDEX).is_symlink() == upstream_dropped_it


def test_a_linked_gitignore_does_not_stop_a_sync(tmp_path: Path):
    _, a, _ = _bare_and_clones(tmp_path)
    (a / "ignore.txt").write_text("mine\n")
    (a / ".gitignore").unlink(missing_ok=True)
    (a / ".gitignore").symlink_to("ignore.txt")
    _commit_all(a, "ignore")
    assert sync_root(a).ok
    assert (a / ".gitignore").is_symlink()
    assert (a / "ignore.txt").read_text() == "mine\n"


def test_a_choice_for_a_kept_link_is_committed_as_a_file(tmp_path: Path):
    bare, owner = _shared_library(tmp_path)
    member = _join(bare, tmp_path / "member")
    sync_root(member)
    _push_link(owner, DIGEST, tmp_path / "outside")
    (member / DIGEST).write_text("# Leaf\n\nmine\n")
    commit_batch(member, [Path(DIGEST)], "digest: leaf")
    report = sync_root(member)
    assert report.action == "conflict"
    for path in report.files:
        resolve_conflict(member, path, "edit", "# Leaf\n\nboth\n")
    assert continue_sync(member).action == "integrated"
    assert (member / DIGEST).read_text() == "# Leaf\n\nboth\n"
    assert _tree_mode(member, DIGEST) == "100644"
    assert not (tmp_path / "outside").exists()


def test_a_sync_integrates_when_the_index_cannot_be_rebuilt(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
):
    _, a, b = _bare_and_clones(tmp_path)
    sync_root(a)
    sync_root(b)
    (b / INDEX).unlink(missing_ok=True)
    (b / INDEX).mkdir()
    (a / "note.md").write_text("note\n")
    _commit_all(a, "note")
    sync_root(a)
    assert sync_root(b).action == "integrated"
    assert "Search index not updated" in capsys.readouterr().err
