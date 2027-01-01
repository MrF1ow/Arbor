from __future__ import annotations

import fcntl
import os
import subprocess
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Protocol

if TYPE_CHECKING:
    from arbor_worker.events import EventEmitter

FALLBACK_IDENTITY_NOTICE = (
    "No git user.email is configured. Committed as Arbor <arbor@localhost>."
)

class GitStateError(Exception):
    pass


@dataclass(frozen=True)
class CommitResult:
    rev: str
    notice: str | None


class _Runner(Protocol):
    def __call__(
        self,
        args: list[str],
        *,
        capture_output: bool,
        text: bool,
    ) -> subprocess.CompletedProcess: ...


def git_command(root: Path, args: list[str]) -> list[str]:
    """argv for a git call that does not write the repo behind the committers' backs.

    --no-optional-locks is GIT_OPTIONAL_LOCKS=0: `git status` and friends stop
    taking .git/index.lock to refresh the index, so a reader never makes a
    concurrent commit fail (plan Q32). Writers (add, commit, rebase) take their
    locks regardless.
    """
    return ["git", "--no-optional-locks", "-C", str(root), *args]


def _git(root: Path, args: list[str], runner: _Runner) -> subprocess.CompletedProcess:
    return runner(
        git_command(root, args),
        capture_output=True,
        text=True,
    )


# --- one lock for every committer and sync in a repo (plan Q23, Q31) ---------------

LOCKS_DIRNAME = "arbor-locks"
REPO_LOCK_NAME = "git.lock"
JOBS_RUNNING_MARKER = "jobs-running"
SYNC_OWED_MARKER = "sync-owed"


def _git_dir(root: Path) -> Path | None:
    dot_git = Path(root) / ".git"
    if dot_git.is_dir():
        return dot_git
    if dot_git.is_file():
        # A worktree or submodule checkout: ".git" is a pointer file.
        text = dot_git.read_text(errors="replace").strip()
        if text.startswith("gitdir:"):
            target = Path(text.split(":", 1)[1].strip())
            return target if target.is_absolute() else (Path(root) / target).resolve()
    return None


def locks_dir(root: Path, *, create: bool = False) -> Path | None:
    git_dir = _git_dir(root)
    if git_dir is None:
        return None
    d = git_dir / LOCKS_DIRNAME
    if create:
        d.mkdir(parents=True, exist_ok=True)
    return d


class _RepoLockState:
    def __init__(self) -> None:
        self.mutex = threading.RLock()
        self.depth = 0
        self.fd: int | None = None


_REPO_LOCKS: dict[str, _RepoLockState] = {}
_REPO_LOCKS_GUARD = threading.Lock()


@contextmanager
def repo_lock(root: Path) -> Iterator[None]:
    """Serialise every commit and sync of one repo, across threads and processes.

    A blocking flock on .git/arbor-locks/git.lock does the cross-process part; a
    per-repo RLock plus a depth counter makes it re-entrant, so sync_root ->
    migrate_derived_files -> commit_batch takes the same lock twice without
    deadlocking. A root with no .git directory is only locked within the process.
    """
    root = Path(root)
    key = str(root.resolve())
    with _REPO_LOCKS_GUARD:
        state = _REPO_LOCKS.setdefault(key, _RepoLockState())
    state.mutex.acquire()
    try:
        if state.depth == 0:
            locks = locks_dir(root, create=True)
            if locks is not None:
                fd = os.open(locks / REPO_LOCK_NAME, os.O_CREAT | os.O_RDWR, 0o644)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX)
                except BaseException:
                    os.close(fd)
                    raise
                state.fd = fd
        state.depth += 1
    except BaseException:
        state.mutex.release()
        raise
    try:
        yield
    finally:
        state.depth -= 1
        if state.depth == 0 and state.fd is not None:
            try:
                fcntl.flock(state.fd, fcntl.LOCK_UN)
            finally:
                os.close(state.fd)
                state.fd = None
        state.mutex.release()


def _pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def jobs_running(root: Path) -> bool:
    """True while Arbor's scheduler has a job running in this library.

    The desktop writes its own PID into .git/arbor-locks/jobs-running when the
    library's first job starts and removes it when the last one ends. A marker
    left by a crashed app names a dead PID and counts as absent (plan Q34).
    """
    locks = locks_dir(root)
    if locks is None:
        return False
    try:
        text = (locks / JOBS_RUNNING_MARKER).read_text().strip()
        return _pid_alive(int(text))
    except (OSError, ValueError):
        return False


def mark_sync_owed(root: Path) -> None:
    locks = locks_dir(root, create=True)
    if locks is not None:
        (locks / SYNC_OWED_MARKER).write_text("1\n")


def clear_sync_owed(root: Path) -> None:
    locks = locks_dir(root)
    if locks is not None:
        (locks / SYNC_OWED_MARKER).unlink(missing_ok=True)


def _env_author_email_set() -> bool:
    return bool((os.environ.get("GIT_AUTHOR_EMAIL") or "").strip())


def _env_committer_email_set() -> bool:
    return bool((os.environ.get("GIT_COMMITTER_EMAIL") or "").strip())


def _effective_user_email(root: Path, runner: _Runner) -> str | None:
    proc = _git(root, ["config", "--get", "user.email"], runner)
    if proc.returncode != 0:
        return None
    email = (proc.stdout or "").strip()
    return email if email else None


def effective_git_email(root: Path, runner: _Runner = subprocess.run) -> str:
    return _effective_user_email(root, runner) or "arbor@localhost"


def _is_safe_user_dir_component(email: str) -> bool:
    if not email or email in (".", ".."):
        return False
    if "/" in email or "\\" in email or ".." in email:
        return False
    return True


def git_user_dirname(root: Path, runner: _Runner = subprocess.run) -> str:
    email = _effective_user_email(root, runner)
    if email is None or not _is_safe_user_dir_component(email):
        return "arbor@localhost"
    return email


def git_identity_args(root: Path, runner: _Runner = subprocess.run) -> list[str]:
    config_email = _effective_user_email(root, runner)
    author_covered = bool(config_email) or _env_author_email_set()
    committer_covered = bool(config_email) or _env_committer_email_set()
    if author_covered and committer_covered:
        return []
    return ["-c", "user.name=Arbor", "-c", "user.email=arbor@localhost"]


def _is_safe_course_component(course: str) -> bool:
    return bool(course) and course not in (".", "..") and "/" not in course and "\\" not in course


def _is_viewer_own_progress_path(user_dir: str, rel_path: Path) -> bool:
    parts = rel_path.parts
    if len(parts) not in (5, 6):
        return False
    if parts[0] != ".arbor" or parts[1] != "users":
        return False
    if parts[2].casefold() != user_dir.casefold():
        return False
    course = parts[3]
    if not _is_safe_course_component(course):
        return False
    if course.casefold() in {"local", "chat"}:
        return False
    if len(parts) == 5:
        return parts[4] == "progress.json"
    if parts[4] not in {"history", "plan_state"}:
        return False
    name = parts[5]
    if name in (".", "..") or "/" in name or "\\" in name:
        return False
    return name.endswith(".jsonl")


# A shared library keeps links as plain files (core.symlinks=false), and git would then record a
# file written over one as a link still. With this it records what is on disk: a file.
REAL_FILES = ("-c", "core.symlinks=true")


def _commit_scope(root: Path, paths: list[str], runner) -> tuple[tuple[str, ...], list[str]]:
    """Git options and paths for a commit in which only links that were written over change type."""
    tree = _git(root, ["ls-tree", "-r", "-z", "HEAD", "--", *paths], runner)
    entries = [entry for entry in (tree.stdout or "").split("\0") if entry.startswith("120000 ")]
    links = [entry.split("\t", 1)[1] for entry in entries]
    if not links:
        return (), paths
    diff = _git(root, ["diff", "--name-only", "-z", "HEAD", "--", *links], runner)
    written = (diff.stdout or "").split("\0")
    same = [f":(exclude,literal){link}" for link in links if link not in written]
    return (REAL_FILES, [*paths, *same]) if len(same) < len(links) else ((), paths)


def commit_batch(
    root: Path,
    rel_paths: list[Path],
    message: str,
    runner=subprocess.run,
) -> CommitResult:
    if not rel_paths:
        raise GitStateError("Nothing to commit")
    from arbor_worker.library import LibraryError, VIEWER_WRITE_DENIED, current_role

    role = current_role(root, runner)
    if role == "viewer":
        user_dir = git_user_dirname(root, runner)
        for rel in rel_paths:
            if not _is_viewer_own_progress_path(user_dir, rel):
                raise LibraryError(VIEWER_WRITE_DENIED)
    with repo_lock(root):
        options, path_args = _commit_scope(root, [str(p) for p in rel_paths], runner)
        add = _git(root, [*options, "add", "--", *path_args], runner)
        if add.returncode != 0:
            raise GitStateError(f"git add failed: {(add.stderr or '').strip()}")
        notice: str | None = None
        identity = git_identity_args(root, runner)
        if identity:
            notice = FALLBACK_IDENTITY_NOTICE
        commit = runner(
            [
                "git",
                "-C",
                str(root),
                *identity,
                *options,
                "commit",
                "-m",
                message,
                "--",
                *path_args,
            ],
            capture_output=True,
            text=True,
        )
        if commit.returncode != 0:
            raise GitStateError(f"git commit failed: {(commit.stderr or '').strip()}")
        rev = _git(root, ["rev-parse", "--short", "HEAD"], runner)
    return CommitResult(rev=rev.stdout.strip(), notice=notice)


def commit_and_note(
    root: Path,
    rel_paths: list[Path],
    message: str,
    emitter: EventEmitter,
    runner=subprocess.run,
) -> str:
    result = commit_batch(root, rel_paths, message, runner=runner)
    if result.notice is not None:
        emitter.warning(message=result.notice)
    return result.rev


def path_has_pending_changes(
    root: Path,
    rel_path: Path,
    runner: _Runner = subprocess.run,
) -> bool:
    proc = _git(root, ["status", "--porcelain", "--", str(rel_path)], runner)
    if proc.returncode != 0:
        raise GitStateError(f"git status failed: {(proc.stderr or '').strip()}")
    return bool((proc.stdout or "").strip())
