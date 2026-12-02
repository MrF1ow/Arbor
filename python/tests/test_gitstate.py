import subprocess
from pathlib import Path

import pytest

from arbor_worker.gitstate import (
    FALLBACK_IDENTITY_NOTICE,
    GitStateError,
    commit_and_note,
    commit_batch,
)


def _isolated_git_env(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Path:
    home = tmp_path / "home"
    home.mkdir()
    xdg = tmp_path / "xdg"
    xdg.mkdir()
    global_cfg = tmp_path / "global.gitconfig"
    global_cfg.write_text("")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(xdg))
    monkeypatch.setenv("GIT_CONFIG_NOSYSTEM", "1")
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(global_cfg))
    _clear_git_identity_env(monkeypatch)
    return global_cfg


def _clear_git_identity_env(monkeypatch: pytest.MonkeyPatch) -> None:
    for key in (
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ):
        monkeypatch.delenv(key, raising=False)


def test_commit_batch_only_named_paths(git_repo: Path, make_pdf, git):
    g = git(git_repo)
    d = git_repo / "Bio"
    d.mkdir(parents=True)
    make_pdf(d / "source.pdf", pages=1)
    (d / "course.md").write_text("# digest\n")
    result = commit_batch(
        git_repo,
        [Path("Bio/source.pdf"), Path("Bio/course.md")],
        "digest: Bio",
    )
    assert result.rev
    assert result.notice is None
    assert g("log", "-1", "--pretty=%s").strip() == "digest: Bio"


def test_commit_batch_rejects_empty_path_list(git_repo: Path):
    with pytest.raises(GitStateError):
        commit_batch(git_repo, [], "digest: nothing")


def test_commit_batch_fallback_without_user_email(tmp_path: Path, monkeypatch):
    global_cfg = _isolated_git_env(monkeypatch, tmp_path)
    assert global_cfg.read_text() == ""

    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    result = commit_batch(root, [Path("note.txt")], "digest: fallback")

    assert result.notice == FALLBACK_IDENTITY_NOTICE
    author = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "Arbor <arbor@localhost>"
    email = subprocess.run(
        ["git", "-C", str(root), "config", "--get", "user.email"],
        capture_output=True,
        text=True,
    )
    assert email.returncode != 0 or not (email.stdout or "").strip()


def test_commit_batch_keeps_env_git_identity_without_config_email(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    global_cfg = _isolated_git_env(monkeypatch, tmp_path)
    assert global_cfg.read_text() == ""

    monkeypatch.setenv("GIT_AUTHOR_NAME", "CI Bot")
    monkeypatch.setenv("GIT_AUTHOR_EMAIL", "ci@example.test")
    monkeypatch.setenv("GIT_COMMITTER_NAME", "CI Bot")
    monkeypatch.setenv("GIT_COMMITTER_EMAIL", "ci@example.test")

    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    result = commit_batch(root, [Path("note.txt")], "digest: env identity")

    assert result.notice is None
    author = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "CI Bot <ci@example.test>"


def test_commit_batch_keeps_configured_local_email(
    git_repo: Path, monkeypatch: pytest.MonkeyPatch
):
    _clear_git_identity_env(monkeypatch)
    (git_repo / "extra.txt").write_text("x\n")
    result = commit_batch(git_repo, [Path("extra.txt")], "digest: local identity")
    assert result.notice is None
    author = subprocess.run(
        ["git", "-C", str(git_repo), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "Arbor Test <test@arbor.local>"


def test_commit_batch_keeps_effective_global_email(tmp_path: Path, monkeypatch):
    global_cfg = _isolated_git_env(monkeypatch, tmp_path)
    global_cfg.write_text(
        "[user]\n\tname = Global Arbor\n\temail = global@arbor.test\n"
    )

    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    result = commit_batch(root, [Path("note.txt")], "digest: global")

    assert result.notice is None
    author = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "Global Arbor <global@arbor.test>"


class _RecordingEmitter:
    def __init__(self) -> None:
        self.warnings: list[dict] = []

    def warning(self, **fields):
        self.warnings.append(fields)


def test_commit_batch_does_not_commit_hand_staged_files(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    _isolated_git_env(monkeypatch, tmp_path)
    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    subprocess.run(
        ["git", "-C", str(root), "config", "user.name", "Path Test"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(root), "config", "user.email", "path@test.local"],
        check=True,
    )
    (root / "initial.txt").write_text("init\n")
    subprocess.run(["git", "-C", str(root), "add", "initial.txt"], check=True)
    subprocess.run(["git", "-C", str(root), "commit", "-m", "init"], check=True)

    (root / "unrelated.txt").write_text("staged only\n")
    subprocess.run(["git", "-C", str(root), "add", "unrelated.txt"], check=True)
    (root / "note.txt").write_text("job\n")

    commit_batch(root, [Path("note.txt")], "digest: note")

    head_files = subprocess.run(
        ["git", "-C", str(root), "show", "--name-only", "--pretty=format:", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert "note.txt" in head_files
    assert "unrelated.txt" not in head_files

    staged = subprocess.run(
        ["git", "-C", str(root), "diff", "--cached", "--name-only"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert "unrelated.txt" in staged

    tree_files = subprocess.run(
        ["git", "-C", str(root), "ls-tree", "-r", "--name-only", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert "unrelated.txt" not in tree_files


def test_commit_batch_fallback_committer_when_only_author_env_set(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    _isolated_git_env(monkeypatch, tmp_path)
    monkeypatch.setenv("GIT_AUTHOR_NAME", "Author Only")
    monkeypatch.setenv("GIT_AUTHOR_EMAIL", "author@example.test")

    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    result = commit_batch(root, [Path("note.txt")], "digest: author only env")

    assert result.notice == FALLBACK_IDENTITY_NOTICE
    author = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "Author Only <author@example.test>"
    committer = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%cn <%ce>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert committer == "Arbor <arbor@localhost>"


def test_commit_batch_fallback_author_when_only_committer_env_set(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    _isolated_git_env(monkeypatch, tmp_path)
    monkeypatch.setenv("GIT_COMMITTER_NAME", "Committer Only")
    monkeypatch.setenv("GIT_COMMITTER_EMAIL", "committer@example.test")

    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    result = commit_batch(root, [Path("note.txt")], "digest: committer only env")

    assert result.notice == FALLBACK_IDENTITY_NOTICE
    author = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%an <%ae>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert author == "Arbor <arbor@localhost>"
    committer = subprocess.run(
        ["git", "-C", str(root), "log", "-1", "--format=%cn <%ce>"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    assert committer == "Committer Only <committer@example.test>"


def test_commit_and_note_emits_warning_when_fallback_used(tmp_path: Path, monkeypatch):
    _isolated_git_env(monkeypatch, tmp_path)
    root = tmp_path / "repo"
    root.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    (root / "note.txt").write_text("hello\n")

    emitter = _RecordingEmitter()
    rev = commit_and_note(root, [Path("note.txt")], "digest: warn", emitter)

    assert rev
    assert emitter.warnings == [{"message": FALLBACK_IDENTITY_NOTICE}]


# --- parallel jobs: one lock for every committer (plan P1, Q23, Q31, Q32) ---

_COMMIT_WORKER = """
import json, sys
from pathlib import Path
from arbor_worker.gitstate import commit_batch

root, tag, count = Path(sys.argv[1]), sys.argv[2], int(sys.argv[3])
failures = []
for i in range(count):
    rel = Path(f"{tag}-{i}.txt")
    (root / rel).write_text(f"{tag} {i}\\n")
    try:
        commit_batch(root, [rel], f"digest: {tag} {i}")
    except Exception as exc:  # the test counts every failure
        failures.append(str(exc))
print(json.dumps({"failures": failures}))
"""


def _run_commit_workers(root: Path, tags: list[str], count: int) -> list[str]:
    import json
    import sys

    procs = [
        subprocess.Popen(
            [sys.executable, "-c", _COMMIT_WORKER, str(root), tag, str(count)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for tag in tags
    ]
    failures: list[str] = []
    for proc in procs:
        out, err = proc.communicate(timeout=240)
        assert proc.returncode == 0, err
        failures.extend(json.loads(out.strip().splitlines()[-1])["failures"])
    return failures


def test_thirty_commit_batches_from_two_processes_all_succeed(git_repo: Path):
    failures = _run_commit_workers(git_repo, ["a", "b"], 15)

    assert failures == []
    log = subprocess.run(
        ["git", "-C", str(git_repo), "log", "--format=%s"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert len(log) == 31  # init + 30 digests
    status = subprocess.run(
        ["git", "-C", str(git_repo), "status", "--porcelain"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert status == ""


def test_forty_commit_batches_with_a_concurrent_git_status_reader_all_succeed(
    git_repo: Path,
):
    import threading

    from arbor_worker.gitstate import path_has_pending_changes

    stop = threading.Event()
    reader_errors: list[str] = []

    def read_status() -> None:
        while not stop.is_set():
            try:
                path_has_pending_changes(git_repo, Path("."))
            except GitStateError as exc:
                reader_errors.append(str(exc))

    reader = threading.Thread(target=read_status)
    reader.start()
    try:
        failures = _run_commit_workers(git_repo, ["w"], 40)
    finally:
        stop.set()
        reader.join(timeout=30)

    assert failures == []
    assert reader_errors == []


def test_repo_lock_is_reentrant_within_a_process(git_repo: Path):
    from arbor_worker.gitstate import repo_lock

    with repo_lock(git_repo):
        with repo_lock(git_repo):
            (git_repo / "nested.txt").write_text("x\n")
            commit_batch(git_repo, [Path("nested.txt")], "digest: nested")

    assert (git_repo / ".git" / "arbor-locks" / "git.lock").is_file()


def test_repo_lock_blocks_another_process_until_released(git_repo: Path):
    import sys
    import time

    from arbor_worker.gitstate import repo_lock

    script = (
        "import sys, time\n"
        "from pathlib import Path\n"
        "from arbor_worker.gitstate import repo_lock\n"
        "t = time.monotonic()\n"
        "with repo_lock(Path(sys.argv[1])):\n"
        "    print(round(time.monotonic() - t, 2))\n"
    )
    with repo_lock(git_repo):
        proc = subprocess.Popen(
            [sys.executable, "-c", script, str(git_repo)],
            stdout=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.6)
        assert proc.poll() is None
    out, _ = proc.communicate(timeout=30)
    assert float(out.strip()) >= 0.5
