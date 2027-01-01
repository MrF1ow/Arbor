from __future__ import annotations

import errno
import fnmatch
import io
import json
import os
import re
import sqlite3
import subprocess
import sys
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import TYPE_CHECKING
from urllib.parse import urlparse

from arbor_worker.gitstate import (
    REAL_FILES,
    GitStateError,
    clear_sync_owed,
    commit_and_note,
    git_command,
    git_identity_args,
    git_user_dirname,
    jobs_running,
    mark_sync_owed,
    repo_lock,
)
from arbor_worker.events import EventEmitter

if TYPE_CHECKING:
    from arbor_worker.events import EventEmitter as EventEmitterType

DERIVED_GITIGNORE_ENTRIES: tuple[str, ...] = (
    "_arbor_cache/",
    ".arbor/progress/",
    ".arbor/*.db",
    ".arbor/*.db-*",
    ".arbor/vectors.sqlite",
    ".arbor/vectors.sqlite-*",
    ".arbor/chat/",
    ".arbor/users/*/chat/",
    ".arbor/users/*/local/",
    "progress.json.bak",
    ".arbor/sync-conflict.json",
)

BINARY_SUFFIXES = frozenset(
    {".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".db", ".sqlite", ".zip", ".pptx", ".docx"}
)

REMOTE_NAME = "arbor"
ORIGIN_NAME = "origin"
SYNC_CONFIG = ".arbor/sync.json"
CONFLICT_SESSION = ".arbor/sync-conflict.json"
USER_SYNC_STATE = "sync.json"
LOCAL_STATE_GIT_EXCLUDE = ".arbor/users/*/local/"

_CREDENTIAL_URL_MSG = (
    "Refusing a remote URL with an embedded password. Arbor does not store credentials."
)

_REDACT_PASSWORD = re.compile(
    r"([a-zA-Z][a-zA-Z0-9+.-]*://[^:/@\s]+):([^@\s/]+)@"
)


class GitSyncError(Exception):
    pass


class SyncConflictError(Exception):
    pass


@dataclass(frozen=True)
class SyncReport:
    ok: bool
    action: str
    commit: str | None = None
    files: list[str] | None = None
    head_changed: bool = False


def redact_git_text(text: str) -> str:
    return _REDACT_PASSWORD.sub(r"\1:***@", text)


def derived_gitignore_extras(cache_dir_name: str = "_arbor_cache") -> list[str]:
    cache_entry = f"{cache_dir_name}/"
    return [e for e in DERIVED_GITIGNORE_ENTRIES if e != cache_entry]


def _git(
    root: Path,
    args: list[str],
    *,
    runner=subprocess.run,
    identity: bool = False,
    check: bool = False,
) -> subprocess.CompletedProcess[str]:
    # Read-only callers run with --no-optional-locks (plan Q32); see git_command.
    argv = git_command(root, [])
    if identity:
        argv.extend(git_identity_args(root, runner))
    proc = runner([*argv, *args], capture_output=True, text=True)
    if check and proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or proc.stdout or "").strip()))
    return proc


def _git_paths(root: Path, args: list[str], runner=subprocess.run) -> list[str]:
    """The NUL-separated paths a `-z` git call prints; without -z git quotes non-ASCII names."""
    proc = runner(
        git_command(root, args),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="surrogateescape",
    )
    if proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or "").strip()))
    return [p for p in (proc.stdout or "").split("\0") if p]


@contextmanager
def _open_parent(root: Path, rel: str, *, create: bool = False) -> Iterator[tuple[int, str]]:
    """The folder that holds `rel`, opened one step at a time without following a link.

    Yields its descriptor and the last name of `rel`. `root` itself may be reached through a link.
    """
    *folders, name = PurePosixPath(rel).parts
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        for folder in folders:
            if create:
                try:
                    os.mkdir(folder, dir_fd=fd)
                except FileExistsError:
                    pass
            inner = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = inner
        yield fd, name
    finally:
        os.close(fd)


def _write_in_library(root: Path, rel: str, text: str, *, append: bool = False) -> None:
    """Write `rel` inside the library, refusing a link at the file or at any folder above it."""
    flags = os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | (os.O_APPEND if append else os.O_TRUNC)
    try:
        with _open_parent(root, rel, create=True) as (folder, name):
            with open(os.open(name, flags, 0o666, dir_fd=folder), "wb") as fh:
                fh.write(text.encode("utf-8"))
    except OSError as error:
        reason = error.strerror
        if error.errno in (errno.ELOOP, errno.ENOTDIR):
            reason = "the file or a folder above it is a link or not a folder"
        raise GitSyncError(f"Arbor can't write {rel} in this library: {reason}.") from error


def _remote_has_embedded_password(url: str) -> bool:
    if url.startswith("git@"):
        return False
    parsed = urlparse(url)
    return bool(parsed.password)


def _normalize_remote_url(url: str) -> str:
    normalized = url.strip()
    if normalized.endswith("/"):
        normalized = normalized[:-1]
    if normalized.endswith(".git"):
        normalized = normalized[:-4]
    return normalized


def _remote_get_url(root: Path, name: str, runner=subprocess.run) -> str | None:
    proc = _git(root, ["remote", "get-url", name], runner=runner)
    if proc.returncode != 0:
        return None
    url = (proc.stdout or "").strip()
    return url if url else None


def sync_remote_name(root: Path, runner=subprocess.run) -> str | None:
    arbor_url = _remote_get_url(root, REMOTE_NAME, runner)
    if arbor_url is None:
        return None
    origin_url = _remote_get_url(root, ORIGIN_NAME, runner)
    if origin_url is not None:
        if _normalize_remote_url(arbor_url) == _normalize_remote_url(origin_url):
            return ORIGIN_NAME
    return REMOTE_NAME


def remote_note(root: Path, runner=subprocess.run) -> str | None:
    arbor_url = _remote_get_url(root, REMOTE_NAME, runner)
    if arbor_url is None:
        return None
    origin_url = _remote_get_url(root, ORIGIN_NAME, runner)
    if origin_url is None:
        return None
    if _normalize_remote_url(arbor_url) == _normalize_remote_url(origin_url):
        return None
    return (
        "Arbor syncs the arbor remote; origin points at a different URL."
    )


def set_remote(root: Path, url: str, runner=subprocess.run) -> None:
    if _remote_has_embedded_password(url):
        raise GitSyncError(_CREDENTIAL_URL_MSG)
    proc = _git(root, ["remote"], runner=runner)
    if proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or "").strip()))
    remotes = (proc.stdout or "").splitlines()
    if REMOTE_NAME in remotes:
        proc = _git(root, ["remote", "set-url", REMOTE_NAME, url], runner=runner)
    else:
        proc = _git(root, ["remote", "add", REMOTE_NAME, url], runner=runner)
    if proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or "").strip()))


def remote_url(root: Path, runner=subprocess.run) -> str | None:
    remote = sync_remote_name(root, runner)
    if remote is None:
        return None
    return _remote_get_url(root, remote, runner)


def _read_shared(root: Path) -> bool:
    path = root / SYNC_CONFIG
    if not path.is_file():
        return False
    try:
        data = json.loads(path.read_text())
    except ValueError:  # not JSON, or not text
        return False
    return bool(data.get("shared")) if isinstance(data, dict) else False


def sync_pull_strategy(root: Path, runner=subprocess.run) -> str:
    from arbor_worker.library import is_shared_library

    if _read_shared(root) or is_shared_library(root):
        return "merge"
    return "rebase"


def is_shared(root: Path) -> bool:
    from arbor_worker.library import LIBRARY_REL

    return _read_shared(root) or (root / LIBRARY_REL).is_file()


def tracks_link(root: Path, rels: tuple[str, ...]) -> bool:
    """Whether git tracks a link at one of these paths, in any letter case."""
    spec = [f":(icase){rel}" for rel in rels]
    try:
        entries = _git_paths(root, ["ls-files", "-s", "-z", "--", *spec], subprocess.run)
    except (GitSyncError, OSError):
        return (root / ".git").exists()  # git can't tell: don't follow the link
    return any(
        entry.startswith("120000 ") and entry.split("\t", 1)[1].casefold() in rels
        for entry in entries
    )


def keep_links_as_files(root: Path, runner=subprocess.run) -> None:
    """In a shared library git keeps a link as a plain file that holds the link's target.

    `core.symlinks` does that for what git checks out from now on. Tracked links already on disk
    are turned into the same files here. A link git doesn't track is left alone.
    """
    root = Path(root)
    if not is_shared(root):
        return
    if _git(root, ["rev-parse", "--git-dir"], runner=runner).returncode != 0:
        return
    own = _git(root, ["config", "--local", "--type=bool", "core.symlinks"], runner=runner)
    if (own.stdout or "").strip() != "false":
        _git(root, ["config", "--local", "core.symlinks", "false"], runner=runner, check=True)
    for entry in _git_paths(root, ["ls-files", "-s", "-z"], runner):
        info, path = entry.split("\t", 1)
        if info.startswith("120000 ") and (root / path).is_symlink():
            _link_to_file(root, path)


def _link_to_file(root: Path, rel: str) -> None:
    try:
        with _open_parent(root, rel) as (folder, name):
            target = os.fsencode(os.readlink(name, dir_fd=folder))
            os.unlink(name, dir_fd=folder)
            flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
            with os.fdopen(os.open(name, flags, 0o644, dir_fd=folder), "wb") as file:
                file.write(target)
    except OSError as error:
        if error.errno in (errno.ELOOP, errno.ENOTDIR):
            return  # the user put a link in place of a folder above it: not git's file any more
        raise GitSyncError(f"Arbor can't keep {rel} as a plain file: {error.strerror}.") from error


def set_shared(root: Path, shared: bool) -> None:
    _write_in_library(root, SYNC_CONFIG, json.dumps({"shared": shared}, indent=2) + "\n")


def _is_derived_tracked(rel: str) -> bool:
    if rel == ".arbor/library.json":
        return False
    parts = PurePosixPath(rel).parts
    if len(parts) >= 5 and parts[0] == ".arbor" and parts[1] == "users":
        if parts[3] == "chat":
            return True
        if parts[3] == "local":
            return True
        if parts[-1] == "progress.json":
            return False
    if PurePosixPath(rel).name == "progress.json.bak":
        return True
    if rel.startswith("_arbor_cache/"):
        return True
    if rel.startswith(".arbor/chat/"):
        return True
    if rel.startswith(".arbor/progress/"):
        return True
    for pattern in (
        ".arbor/*.db",
        ".arbor/*.db-*",
        ".arbor/vectors.sqlite",
        ".arbor/vectors.sqlite-*",
    ):
        if fnmatch.fnmatch(rel, pattern):
            return True
    return False


def _append_gitignore_entries(root: Path) -> bool:
    gi = root / ".gitignore"
    existing = gi.read_text().splitlines() if gi.is_file() else []
    missing = [e for e in DERIVED_GITIGNORE_ENTRIES if e not in existing]
    if not missing or gi.is_symlink():  # a link here is the user's own: leave it alone
        return False
    gap = "\n" if existing and existing[-1].strip() != "" else ""
    _write_in_library(root, ".gitignore", gap + "\n".join(missing) + "\n", append=True)
    return True


def migrate_derived_files(
    root: Path,
    runner=subprocess.run,
    emitter: EventEmitterType | None = None,
) -> None:
    root = Path(root)
    from arbor_worker.indexer import INDEX_FILES
    from arbor_worker.library import LibraryError, current_role

    try:
        if current_role(root, runner) == "viewer":
            return
    except LibraryError:
        pass
    gi_changed = _append_gitignore_entries(root)
    status = _git(root, ["status", "--porcelain", "--", ".gitignore"], runner=runner)
    if (status.stdout or "").strip():
        gi_changed = True
    tracked = _git_paths(root, ["ls-files", "-z"], runner)
    # An index link stays tracked: that is how `open_db` knows it isn't the user's own.
    to_untrack = [
        p
        for p in tracked
        if _is_derived_tracked(p)
        and not (p in INDEX_FILES and (root / p).is_symlink() and tracks_link(root, (p,)))
    ]
    index_changed = False
    if to_untrack:
        rm = _git(
            root,
            ["rm", "-r", "--cached", "--ignore-unmatch", "--", *to_untrack],
            runner=runner,
        )
        if rm.returncode != 0:
            raise GitSyncError(redact_git_text((rm.stderr or "").strip()))
        index_changed = True
    if not gi_changed and not index_changed:
        return
    rel_paths: list[Path] = []
    if gi_changed:
        rel_paths.append(Path(".gitignore"))
    out = emitter or EventEmitter(io.StringIO())
    if rel_paths:
        commit_and_note(
            root,
            rel_paths,
            "chore: ignore derived Arbor files",
            out,
            runner=runner,
        )
    else:
        identity = git_identity_args(root, runner)
        commit = runner(
            [
                "git",
                "-C",
                str(root),
                *identity,
                "commit",
                "-m",
                "chore: ignore derived Arbor files",
            ],
            capture_output=True,
            text=True,
        )
        if commit.returncode != 0:
            raise GitSyncError(redact_git_text((commit.stderr or "").strip()))


def _rebase_in_progress(root: Path, runner=subprocess.run) -> bool:
    return (root / ".git" / "rebase-merge").is_dir() or (
        root / ".git" / "rebase-apply"
    ).is_dir()


def _merge_in_progress(root: Path) -> bool:
    return (root / ".git" / "MERGE_HEAD").is_file()


def _abort_integration(root: Path, strategy: str, runner=subprocess.run) -> None:
    if strategy == "rebase" and _rebase_in_progress(root, runner):
        _git(root, ["rebase", "--abort"], runner=runner)
    elif strategy == "merge" and _merge_in_progress(root):
        _git(root, ["merge", "--abort"], runner=runner)


def _abort_any_in_progress(root: Path, runner=subprocess.run) -> None:
    if _rebase_in_progress(root, runner):
        _git(root, ["rebase", "--abort"], runner=runner)
    if _merge_in_progress(root):
        _git(root, ["merge", "--abort"], runner=runner)


def _cleanup_incomplete_integration(root: Path, runner=subprocess.run) -> None:
    """Abort a stuck rebase/merge without masking an exception already in flight."""
    for _ in range(3):
        if not (_rebase_in_progress(root, runner) or _merge_in_progress(root)):
            return
        try:
            _abort_any_in_progress(root, runner)
        except Exception:
            pass
    if _rebase_in_progress(root, runner) or _merge_in_progress(root):
        if sys.exc_info()[0] is None:
            raise GitSyncError("Sync left an incomplete rebase or merge; aborted.")


def _current_branch(root: Path, runner=subprocess.run) -> str:
    proc = _git(root, ["symbolic-ref", "--short", "HEAD"], runner=runner)
    if proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or "").strip()))
    return (proc.stdout or "").strip()


def _short_head(root: Path, runner=subprocess.run) -> str:
    proc = _git(root, ["rev-parse", "--short", "HEAD"], runner=runner)
    if proc.returncode != 0:
        raise GitSyncError(redact_git_text((proc.stderr or "").strip()))
    return (proc.stdout or "").strip()


def _ref_exists(root: Path, ref: str, runner=subprocess.run) -> bool:
    proc = _git(root, ["rev-parse", "--verify", ref], runner=runner)
    return proc.returncode == 0


def _rev_list_count(root: Path, range_spec: str, runner=subprocess.run) -> int:
    proc = _git(root, ["rev-list", "--count", range_spec], runner=runner)
    if proc.returncode != 0:
        return 0
    return int((proc.stdout or "0").strip() or "0")


def _unmerged_paths(root: Path, runner=subprocess.run) -> list[str]:
    try:
        return _git_paths(root, ["diff", "--name-only", "-z", "--diff-filter=U"], runner)
    except GitSyncError:
        return []


def _stage_bytes(root: Path, path: str, stage: int, runner=subprocess.run) -> bytes | None:
    proc = runner(
        git_command(root, ["show", f":{stage}:{path}"]),
        capture_output=True,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout


def _is_binary_path(path: str, mine: bytes | None, theirs: bytes | None) -> bool:
    suffix = PurePosixPath(path).suffix.lower()
    if suffix in BINARY_SUFFIXES:
        return True
    for blob in (mine, theirs):
        if blob is not None and b"\x00" in blob:
            return True
    return False


def _side_labels(strategy: str) -> tuple[str, str]:
    if strategy == "rebase":
        return ("theirs", "mine")
    return ("mine", "theirs")


def _same_sides(old: dict, new: dict) -> bool:
    return (
        not old.get("binary")
        and not new.get("binary")
        and old.get("mine") == new.get("mine")
        and old.get("theirs") == new.get("theirs")
    )


def _read_sides(root: Path, path: str, strategy: str, runner=subprocess.run) -> dict:
    stage_mine, stage_theirs = (2, 3) if strategy == "merge" else (3, 2)
    mine_b = _stage_bytes(root, path, stage_mine, runner)
    theirs_b = _stage_bytes(root, path, stage_theirs, runner)
    binary = _is_binary_path(path, mine_b, theirs_b)
    entry: dict = {"path": path, "binary": binary}
    if not binary:
        entry["mine"] = mine_b.decode("utf-8") if mine_b is not None else None
        entry["theirs"] = theirs_b.decode("utf-8") if theirs_b is not None else None
    return entry


def _chosen_for_now(
    root: Path, strategy: str, entry: dict | None, runner=subprocess.run
) -> bool:
    """Whether `entry` holds a choice made for the two sides git has in conflict now."""
    if entry is None or not entry.get("choice"):
        return False
    return _same_sides(entry, _read_sides(root, entry["path"], strategy, runner))


def _capture_conflict_session(
    root: Path,
    *,
    strategy: str,
    upstream_ref: str,
    branch: str,
    paths: list[str],
    runner=subprocess.run,
    prior: dict | None = None,
) -> dict:
    """The session for the files in conflict now. A choice in `prior` is kept when the file's
    two sides are still the ones it was made for."""
    files: list[dict] = []
    prior_by_path = {}
    if prior:
        for entry in prior.get("files") or []:
            if isinstance(entry, dict) and entry.get("path"):
                prior_by_path[entry["path"]] = entry
    for path in paths:
        entry = _read_sides(root, path, strategy, runner)
        old = prior_by_path.get(path)
        if old and old.get("choice") and _same_sides(old, entry):
            entry["choice"] = old["choice"]
            if old.get("choice") == "edit" and "edit_content" in old:
                entry["edit_content"] = old["edit_content"]
        files.append(entry)
    return {
        "strategy": strategy,
        "upstream": upstream_ref,
        "branch": branch,
        "files": files,
    }


def _write_conflict_session(root: Path, session: dict) -> None:
    _write_in_library(root, CONFLICT_SESSION, json.dumps(session, indent=2) + "\n")


def _unusable_session(reason: str) -> SyncConflictError:
    return SyncConflictError(
        f"The saved sync conflict can't be used: {reason}. Abort the sync, then sync again."
    )


def _tracked_sessions(root: Path, runner=subprocess.run) -> list[str]:
    """Tracked paths that are the session file, also where the disk ignores letter case."""

    def is_session(path: str) -> bool:
        if path == CONFLICT_SESSION:
            return True
        if path.casefold() != CONFLICT_SESSION:
            return False
        try:
            return os.path.samestat((root / path).lstat(), (root / CONFLICT_SESSION).lstat())
        except OSError:
            return False

    return [p for p in _git_paths(root, ["ls-files", "-z"], runner) if is_session(p)]


def _is_session_entry(entry: object) -> bool:
    if not isinstance(entry, dict):
        return False
    path = entry.get("path")
    if not isinstance(path, str) or not path or "\0" in path:
        return False
    parts = PurePosixPath(path).parts
    if not parts or path.startswith("/") or ".." in parts or parts[0].casefold() == ".git":
        return False
    return (
        isinstance(entry.get("binary", False), bool)
        and entry.get("choice") in (None, "mine", "theirs", "edit")
        and all(
            isinstance(entry.get(key), (str, type(None)))
            for key in ("mine", "theirs", "edit_content")
        )
    )


def _load_conflict_session(root: Path, runner=subprocess.run) -> dict | None:
    """The open conflict session, or None. Only one this library's own sync wrote, for the branch
    that is checked out, is returned; any other raises SyncConflictError.
    """
    try:
        with _open_parent(root, CONFLICT_SESSION) as (folder, name):
            with open(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=folder), "rb") as fh:
                raw = fh.read()
    except FileNotFoundError:
        return None
    except OSError as error:
        raise _unusable_session("its file is a link or can't be read") from error
    try:
        session = json.loads(raw)
    except (ValueError, RecursionError) as error:
        raise _unusable_session("its file is damaged") from error
    if (
        not isinstance(session, dict)
        or session.get("strategy") not in ("rebase", "merge")
        or not isinstance(session.get("files"), list)
        or not all(_is_session_entry(entry) for entry in session["files"])
    ):
        raise _unusable_session("its file is damaged")
    if _tracked_sessions(root, runner):
        raise _unusable_session("its file came with the library's history")
    branch = _current_branch(root, runner)
    upstream = f"{sync_remote_name(root, runner)}/{branch}"
    if session.get("branch") != branch or session.get("upstream") != upstream:
        raise _unusable_session("it belongs to another branch or remote")
    if not _ref_exists(root, f"refs/remotes/{upstream}", runner):
        raise _unusable_session(f"{upstream} is gone")
    return session


def _unlink_in_library(root: Path, rel: str) -> None:
    try:
        with _open_parent(root, rel) as (folder, name):
            os.unlink(name, dir_fd=folder)
    except OSError:
        pass


def _clear_conflict_session(root: Path) -> None:
    _unlink_in_library(root, CONFLICT_SESSION)


def _drop_tracked_session(root: Path, runner=subprocess.run) -> None:
    """Take a conflict session out of the library's history: it belongs to one machine.

    The desktop shows a library that holds the file as in conflict, so it is removed from disk
    too. A viewer can't push a commit, so there git is only told to overlook the missing file.
    """
    paths = _tracked_sessions(root, runner)
    if paths:
        committed = _git_paths(
            root, ["ls-tree", "-r", "-z", "--name-only", "HEAD", "--", *paths], runner
        )
        for path in set(paths) - set(committed):  # only staged: nothing to commit
            _git(root, ["update-index", "--force-remove", "--", path], runner=runner, check=True)
            _unlink_in_library(root, path)
        paths = committed
    if not paths:
        return
    viewer = _sync_user_is_viewer(root, runner)
    flag = "--skip-worktree" if viewer else "--no-skip-worktree"
    _git(root, ["update-index", flag, "--", *paths], runner=runner, check=True)
    for path in paths:
        _unlink_in_library(root, path)
    if not viewer:
        _git(
            root,
            ["commit", "-m", "chore: ignore derived Arbor files", "--", *paths],
            runner=runner,
            identity=True,
            check=True,
        )


def _rebuild_after_sync(root: Path) -> None:
    """The search index is derived data: a failure after a good sync is a warning."""
    from arbor_worker.indexer import reindex_root

    try:
        reindex_root(root)
    except (GitSyncError, OSError, sqlite3.Error) as error:
        print(f"Search index not updated: {error}", file=sys.stderr)


def _sync_user_is_viewer(root: Path, runner=subprocess.run) -> bool:
    from arbor_worker.library import LibraryError, current_role

    try:
        return current_role(root, runner) == "viewer"
    except LibraryError:
        return False


def _refuse_viewer_push() -> None:
    from arbor_worker.library import VIEWER_WRITE_DENIED

    raise GitSyncError(VIEWER_WRITE_DENIED)


def ensure_local_state_excluded(root: Path, runner=subprocess.run) -> None:
    """Append per-user local state to .git/info/exclude when missing (idempotent, best-effort)."""
    try:
        proc = _git(root, ["rev-parse", "--git-path", "info/exclude"], runner=runner)
        if proc.returncode != 0:
            return
        rel = (proc.stdout or "").strip()
        if not rel:
            return
        exclude_path = Path(rel)
        if not exclude_path.is_absolute():
            exclude_path = root / exclude_path
        exclude_path.parent.mkdir(parents=True, exist_ok=True)
        existing: list[str] = []
        if exclude_path.is_file():
            existing = exclude_path.read_text(encoding="utf-8").splitlines()
        if LOCAL_STATE_GIT_EXCLUDE in existing:
            return
        with open(exclude_path, "a", encoding="utf-8") as fh:
            if existing and existing[-1].strip():
                fh.write("\n")
            fh.write(LOCAL_STATE_GIT_EXCLUDE + "\n")
    except OSError:
        pass


def _user_local_sync_path(root: Path, runner=subprocess.run) -> Path:
    user_dir = git_user_dirname(root, runner)
    return root / ".arbor" / "users" / user_dir / "local" / USER_SYNC_STATE


def read_last_synced_at(root: Path, runner=subprocess.run) -> str | None:
    path = _user_local_sync_path(root, runner)
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(data, dict):
        return None
    value = data.get("last_synced_at")
    if not isinstance(value, str) or not value:
        return None
    return value


def write_last_synced_at(root: Path, runner=subprocess.run) -> str:
    ts = (
        datetime.now(timezone.utc)
        .replace(microsecond=0)
        .isoformat()
        .replace("+00:00", "Z")
    )
    ensure_local_state_excluded(root, runner=runner)
    rel = _user_local_sync_path(root, runner).relative_to(root).as_posix()
    _write_in_library(root, rel, json.dumps({"last_synced_at": ts}, indent=2) + "\n")
    return ts


def _record_sync_success(root: Path, report: SyncReport, runner=subprocess.run) -> None:
    if not report.ok:
        return
    clear_sync_owed(root)
    _clear_conflict_session(root)  # all commits are integrated, so no conflict is left
    try:
        write_last_synced_at(root, runner=runner)
    except (OSError, GitSyncError):
        pass


def sync_root(root: Path, runner=subprocess.run) -> SyncReport:
    root = Path(root)
    with repo_lock(root):
        return _sync_root_locked(root, runner)


def _sync_root_locked(root: Path, runner=subprocess.run) -> SyncReport:
    from arbor_worker.indexer import INDEX_FILES

    if remote_url(root, runner) is None:
        raise GitSyncError("No arbor remote is configured for this Knowledge root.")

    keep_links_as_files(root, runner)
    migrate_derived_files(root, runner=runner)
    _drop_tracked_session(root, runner)
    pre_fetch_head_proc = _git(root, ["rev-parse", "HEAD"], runner=runner)
    pre_fetch_head = (pre_fetch_head_proc.stdout or "").strip()

    sync_remote = sync_remote_name(root, runner)
    assert sync_remote is not None

    fetch = _git(root, ["fetch", sync_remote], runner=runner)
    if fetch.returncode != 0:
        raise GitSyncError(redact_git_text((fetch.stderr or "").strip()))

    branch = _current_branch(root, runner)
    upstream_ref = f"{sync_remote}/{branch}"

    viewer = _sync_user_is_viewer(root, runner)

    if not _ref_exists(root, upstream_ref, runner):
        if viewer:
            _refuse_viewer_push()
        push = _git(root, ["push", "-u", sync_remote, "HEAD"], runner=runner)
        if push.returncode != 0:
            raise GitSyncError(redact_git_text((push.stderr or "").strip()))
        report = SyncReport(ok=True, action="pushed", commit=_short_head(root, runner))
        _record_sync_success(root, report, runner=runner)
        return report

    behind = _rev_list_count(root, f"HEAD..{upstream_ref}", runner)
    ahead = _rev_list_count(root, f"{upstream_ref}..HEAD", runner)

    if behind == 0:
        if ahead == 0:
            report = SyncReport(
                ok=True, action="up_to_date", commit=_short_head(root, runner)
            )
            _record_sync_success(root, report, runner=runner)
            return report
        if viewer:
            _refuse_viewer_push()
        push = _git(root, ["push", sync_remote, "HEAD"], runner=runner)
        if push.returncode != 0:
            raise GitSyncError(redact_git_text((push.stderr or "").strip()))
        report = SyncReport(ok=True, action="pushed", commit=_short_head(root, runner))
        _record_sync_success(root, report, runner=runner)
        return report

    strategy = sync_pull_strategy(root, runner)
    # Read before git runs: a conflict below keeps the choices made in the open session.
    try:
        prior = _load_conflict_session(root, runner)
    except SyncConflictError:
        prior = None
    # A viewer's library can still track the index. Git would stop on the one Arbor rebuilt
    # there, but not on a missing file, and the index is rebuilt after the sync.
    for path in _git_paths(root, ["ls-files", "-z", "--", *INDEX_FILES], runner):
        if not (root / path).is_symlink():
            _unlink_in_library(root, path)
    try:
        if strategy == "merge":
            merge = _git(
                root,
                ["merge", upstream_ref, "-m", f"sync: merge {upstream_ref}"],
                runner=runner,
                identity=True,
            )
            if merge.returncode != 0:
                paths = _unmerged_paths(root, runner)
                if paths:
                    session = _capture_conflict_session(
                        root,
                        strategy=strategy,
                        upstream_ref=upstream_ref,
                        branch=branch,
                        paths=paths,
                        runner=runner,
                        prior=prior,
                    )
                    # Abort first: git puts the library's own files back, the session's included.
                    _abort_integration(root, strategy, runner)
                    _write_conflict_session(root, session)
                    return SyncReport(
                        ok=False,
                        action="conflict",
                        files=paths,
                    )
                _abort_integration(root, strategy, runner)
                raise GitSyncError(redact_git_text((merge.stderr or "").strip()))
        else:
            rebase = _git(
                root,
                ["rebase", upstream_ref],
                runner=runner,
                identity=True,
            )
            if rebase.returncode != 0:
                paths = _unmerged_paths(root, runner)
                if paths:
                    session = _capture_conflict_session(
                        root,
                        strategy=strategy,
                        upstream_ref=upstream_ref,
                        branch=branch,
                        paths=paths,
                        runner=runner,
                        prior=prior,
                    )
                    # Abort first: git puts the library's own files back, the session's included.
                    _abort_integration(root, strategy, runner)
                    _write_conflict_session(root, session)
                    return SyncReport(
                        ok=False,
                        action="conflict",
                        files=paths,
                    )
                _abort_integration(root, strategy, runner)
                raise GitSyncError(redact_git_text((rebase.stderr or "").strip()))
    finally:
        _cleanup_incomplete_integration(root, runner)

    keep_links_as_files(root, runner)  # a library.json may just have arrived
    _drop_tracked_session(root, runner)
    if not viewer:
        push = _git(root, ["push", sync_remote, "HEAD"], runner=runner)
        if push.returncode != 0:
            raise GitSyncError(redact_git_text((push.stderr or "").strip()))

    post_head_proc = _git(root, ["rev-parse", "HEAD"], runner=runner)
    post_head = (post_head_proc.stdout or "").strip()
    head_changed = post_head != pre_fetch_head
    if head_changed:
        _rebuild_after_sync(root)

    report = SyncReport(
        ok=True,
        action="integrated",
        commit=_short_head(root, runner),
        head_changed=head_changed,
    )
    _record_sync_success(root, report, runner=runner)
    return report


def resolve_conflict(
    root: Path,
    path: str,
    side: str,
    content: str | None = None,
) -> None:
    root = Path(root)
    with repo_lock(root):
        session = _load_conflict_session(root)
        if not session:
            raise SyncConflictError("No sync conflict session is open.")
        files = session.get("files") or []
        entry = next((f for f in files if f.get("path") == path), None)
        if entry is None:
            raise SyncConflictError(f"Unknown conflict path: {path}")
        if entry.get("binary"):
            raise SyncConflictError(f"Arbor does not resolve binary conflicts: {path}")
        if side not in ("mine", "theirs", "edit"):
            raise SyncConflictError(f"Invalid side: {side}")
        if side == "edit":
            if content is None:
                raise SyncConflictError("--content is required for side edit")
            entry["choice"] = "edit"
            entry["edit_content"] = content
        else:
            entry["choice"] = side
            entry.pop("edit_content", None)
        _write_conflict_session(root, session)


def _apply_file_choice(
    root: Path,
    entry: dict,
    runner=subprocess.run,
) -> None:
    path = entry["path"]
    choice = entry.get("choice")
    if not choice:
        raise SyncConflictError(f"No resolution for {path}")
    if entry.get("binary"):
        raise SyncConflictError(f"Arbor does not resolve binary conflicts: {path}")
    if choice == "edit":
        text = entry.get("edit_content")
        if text is None:
            raise SyncConflictError(f"No edit content for {path}")
    elif choice == "mine":
        text = entry.get("mine")
        if text is None:
            raise SyncConflictError(f"Missing mine side for {path}")
    elif choice == "theirs":
        text = entry.get("theirs")
        if text is None:
            raise SyncConflictError(f"Missing theirs side for {path}")
    else:
        raise SyncConflictError(f"Invalid choice for {path}")
    _write_in_library(root, path, text)
    add = _git(root, [*REAL_FILES, "add", "--", path], runner=runner)
    if add.returncode != 0:
        raise GitSyncError(redact_git_text((add.stderr or "").strip()))


def _continue_rebase_or_merge(root: Path, strategy: str, runner=subprocess.run) -> None:
    if strategy == "rebase":
        cont = _git(
            root,
            ["-c", "core.editor=true", "rebase", "--continue"],
            runner=runner,
            identity=True,
        )
        if cont.returncode != 0:
            raise GitSyncError(redact_git_text((cont.stderr or "").strip()))
    else:
        commit = _git(
            root,
            ["commit", "--no-edit"],
            runner=runner,
            identity=True,
        )
        if commit.returncode != 0:
            raise GitSyncError(redact_git_text((commit.stderr or "").strip()))


def continue_sync(root: Path, runner=subprocess.run) -> SyncReport:
    root = Path(root)
    with repo_lock(root):
        return _continue_sync_locked(root, runner)


def abort_sync(root: Path, runner=subprocess.run) -> bool:
    """Give up on a sync conflict: leave no rebase or merge half done and drop the
    conflict session. Local commits stay; a sync that was owed is forgotten.
    Returns whether a conflict session was open (plan Q40).
    """
    root = Path(root)
    with repo_lock(root):
        had_session = (root / CONFLICT_SESSION).is_file()
        _abort_any_in_progress(root, runner)
        try:
            _drop_tracked_session(root, runner)
        except GitSyncError:
            pass
        _clear_conflict_session(root)
        clear_sync_owed(root)
        if (root / CONFLICT_SESSION).is_file():
            raise GitSyncError(
                f"Arbor can't remove {CONFLICT_SESSION}: a folder above it is a link, "
                "or the file is protected."
            )
    return had_session


def _continue_sync_locked(root: Path, runner=subprocess.run) -> SyncReport:
    keep_links_as_files(root, runner)
    session = _load_conflict_session(root, runner)
    if not session:
        raise GitSyncError("No sync conflict session is open.")

    files = session.get("files") or []
    for entry in files:
        if entry.get("binary"):
            raise SyncConflictError(
                f"Arbor does not resolve binary conflicts: {entry['path']}"
            )
        if not entry.get("choice"):
            raise SyncConflictError(f"No resolution for {entry['path']}")

    strategy = session["strategy"]
    upstream_ref = session["upstream"]
    branch = session["branch"]
    pre_continue_head_proc = _git(root, ["rev-parse", "HEAD"], runner=runner)
    pre_continue_head = (pre_continue_head_proc.stdout or "").strip()

    try:
        if strategy == "merge":
            merge = _git(
                root,
                ["merge", upstream_ref, "-m", f"sync: merge {upstream_ref}"],
                runner=runner,
                identity=True,
            )
            if merge.returncode != 0 and not _unmerged_paths(root, runner):
                raise GitSyncError(redact_git_text((merge.stderr or "").strip()))
        else:
            rebase = _git(
                root,
                ["rebase", upstream_ref],
                runner=runner,
                identity=True,
            )
            if rebase.returncode != 0 and not _unmerged_paths(root, runner):
                raise GitSyncError(redact_git_text((rebase.stderr or "").strip()))

        while _rebase_in_progress(root, runner) or _merge_in_progress(root):
            paths = _unmerged_paths(root, runner)
            if paths:
                by_path = {f["path"]: f for f in files}
                for path in paths:
                    entry = by_path.get(path)
                    if not _chosen_for_now(root, strategy, entry, runner):
                        new_session = _capture_conflict_session(
                            root,
                            strategy=strategy,
                            upstream_ref=upstream_ref,
                            branch=branch,
                            paths=paths,
                            runner=runner,
                            prior=session,
                        )
                        _abort_integration(root, strategy, runner)
                        _write_conflict_session(root, new_session)
                        return SyncReport(ok=False, action="conflict", files=paths)
                    _apply_file_choice(root, entry, runner)
            _continue_rebase_or_merge(root, strategy, runner)

    finally:
        _cleanup_incomplete_integration(root, runner)

    keep_links_as_files(root, runner)  # a library.json may just have arrived
    _drop_tracked_session(root, runner)
    sync_remote = sync_remote_name(root, runner)
    assert sync_remote is not None
    if not _sync_user_is_viewer(root, runner):
        push = _git(root, ["push", sync_remote, "HEAD"], runner=runner)
        if push.returncode != 0:
            raise GitSyncError(redact_git_text((push.stderr or "").strip()))

    post_head_proc = _git(root, ["rev-parse", "HEAD"], runner=runner)
    post_head = (post_head_proc.stdout or "").strip()
    head_changed = post_head != pre_continue_head
    if head_changed:
        _rebuild_after_sync(root)

    _clear_conflict_session(root)
    report = SyncReport(
        ok=True,
        action="integrated",
        commit=_short_head(root, runner),
        head_changed=head_changed,
    )
    _record_sync_success(root, report, runner=runner)
    return report


@dataclass(frozen=True)
class AfterCommitSync:
    # off | no_remote | deferred | synced | conflict | failed
    status: str
    report: SyncReport | None = None
    message: str | None = None


def sync_after_commit(
    root: Path,
    emitter: EventEmitterType,
    *,
    defer_while_jobs_run: bool = True,
) -> AfterCommitSync:
    """Sync when the library asks for it after every commit (settings.sync_after_commit).

    While the desktop has a job running in this library a sync would rebase under
    that job, so it is deferred: sync_deferred is emitted and .git/arbor-locks/
    sync-owed records that a sync is owed, which the desktop runs once the
    library's last job ends (plan Q23, Q33, Q42). The desktop's own owed sync
    passes defer_while_jobs_run=False.

    The jobs-running check, the owed marker and the sync itself all happen under one
    repo_lock hold. The desktop writes jobs-running and then waits for that same lock
    before it starts a job, so either this sync finishes before the job starts, or the
    check here sees the marker and defers (council C1).
    """
    from arbor_worker.settings import load_settings

    settings = load_settings(root)
    if not settings.sync_after_commit:
        return AfterCommitSync("off")
    if remote_url(root) is None:
        return AfterCommitSync("no_remote")
    with repo_lock(root):
        if defer_while_jobs_run and jobs_running(root):
            # Write the marker first, then look at the jobs marker again: the desktop's
            # last job removes jobs-running and then reads sync-owed, so one of the two
            # sides always sees the other. If the jobs are gone by now, nobody is left
            # to run the owed sync, so sync here (a success removes sync-owed).
            mark_sync_owed(root)
            deferred = jobs_running(root)
        else:
            deferred = False
        if not deferred:
            try:
                report = sync_root(root)
            except (GitSyncError, GitStateError) as error:
                return AfterCommitSync("failed", message=str(error))
    if deferred:
        emitter.emit(
            "sync_deferred",
            message="Sync will run when this library's jobs finish.",
        )
        return AfterCommitSync("deferred")
    if not report.ok and report.action == "conflict" and report.files:
        names = ", ".join(report.files)
        emitter.emit(
            "sync_conflict",
            files=report.files,
            message=f"Sync conflict in: {names}",
        )
        return AfterCommitSync("conflict", report=report)
    if report.ok and report.head_changed:
        emitter.emit(
            "sync_done",
            action=report.action,
            commit=report.commit,
        )
    return AfterCommitSync("synced", report=report)


def maybe_sync_after_commit(root: Path, emitter: EventEmitterType) -> None:
    result = sync_after_commit(root, emitter)
    if result.status == "failed":
        emitter.error(message=result.message)
