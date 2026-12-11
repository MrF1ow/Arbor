from __future__ import annotations

import argparse
import sys

from arbor_worker import __version__


def build_parser() -> argparse.ArgumentParser:
    from arbor_worker.provider.registry import provider_choices
    from arbor_worker.study_progress import _MISSING
    parser = argparse.ArgumentParser(prog="arbor-worker")
    parser.add_argument("--version", action="version", version=__version__)
    sub = parser.add_subparsers(dest="command")

    ca = sub.add_parser("check-auth", help="Check provider CLI authentication.")
    ca.add_argument(
        "--provider",
        default="codex",
        choices=provider_choices(),
        help="Provider to check (default: codex).",
    )
    sub.add_parser("usage", help="Read provider usage limits (JSON provider on stdin).")
    lm = sub.add_parser("list-models", help="List selectable models as JSON.")
    lm.add_argument("--root", default=None, help="Knowledge root to read .arbor/models.json from.")
    lm.add_argument(
        "--provider",
        default="codex",
        choices=provider_choices(),
        help="Provider whose models to list (default: codex).",
    )
    lp = sub.add_parser("list-providers", help="List CLI providers and model catalogs as JSON.")
    lp.add_argument("--root", default=None, help="Knowledge root to read .arbor/models.json from.")

    pu = sub.add_parser("plan-update", help="List sources that would be processed, as JSON.")
    pu.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    up = sub.add_parser("update", help="Process new/changed sources under a Knowledge root.")
    up.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    up.add_argument("--model", required=True, help="Model id passed to the provider.")
    up.add_argument("--provider", default="codex", choices=provider_choices())
    up.add_argument("--cancel-file", default=None, help="If this file appears, stop at the next range or action boundary.")
    up.add_argument(
        "--plan",
        default=None,
        help=(
            'JSON file with {"selections": [{"path", "ranges"}], "courses": ["Class"]}. '
            "courses limits the run to those classes; empty selections then mean every pending source in them."
        ),
    )
    up.add_argument(
        "--no-commit",
        action="store_true",
        help="Write outputs but defer git commit (emit commit_paths instead).",
    )

    gen = sub.add_parser("generate", help="Generate study artifacts for a course.")
    gen.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    gen.add_argument("--course", required=True, help="Course directory name.")
    gen.add_argument("--skill", required=True, help="Study skill to generate.")
    gen.add_argument("--force", action="store_true", help="Regenerate a current artifact.")
    gen.add_argument("--provider", default="codex", choices=provider_choices())
    gen.add_argument("--model", default=None, help="Model id passed to the provider.")
    gen.add_argument(
        "--no-commit",
        action="store_true",
        help="Write study files but defer git commit (emit commit_paths instead).",
    )
    gen.add_argument(
        "--digests",
        default=None,
        help="Comma-separated Course/digests/*.md paths for scoped generation.",
    )
    gen.add_argument(
        "--full",
        action="store_true",
        help="With --digests, run a full regeneration limited to those lectures.",
    )
    gen.add_argument(
        "--thorough",
        action="store_true",
        help=(
            "Flashcards or quiz for the whole class that cover every topic: one pass "
            "per lecture plus a cross-lecture synthesis pass. Always regenerates."
        ),
    )
    gen.add_argument(
        "--cancel-file",
        default=None,
        dest="cancel_file",
        help="If this file appears, stop before the next provider call and write nothing.",
    )
    gen.add_argument(
        "--from-text-file",
        default=None,
        dest="from_text_file",
        help="Generate flashcards or quiz from chat text (requires --digests).",
    )

    cw = sub.add_parser(
        "commit-written",
        help="Commit paths written by a prior --no-commit worker run.",
    )
    cw.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    cw.add_argument("--message", required=True, help="Git commit message.")
    cw.add_argument(
        "--index",
        action="store_true",
        help="Reindex search for each distinct course in the path list.",
    )
    cw.add_argument(
        "--no-sync",
        action="store_true",
        dest="no_sync",
        help="Commit only: the desktop runs one `sync --if-enabled` when the library's jobs end.",
    )
    cw.add_argument(
        "paths",
        nargs="+",
        metavar="REL",
        help="Repo-relative paths to commit.",
    )

    ri = sub.add_parser("reindex", help="Rebuild the search index under a Knowledge root.")
    ri.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    sub.add_parser("chat", help="Grounded course Q&A (JSON on stdin, NDJSON on stdout).")

    sp = sub.add_parser("study-progress", help="Course review progress (JSON on stdout).")
    sp.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    sp.add_argument("--course", required=True, help="Course directory name.")
    sp_sub = sp.add_subparsers(dest="study_action")

    sp_sub.add_parser("show", help="Print progress.json (migrate legacy if needed).")
    sp_sub.add_parser("weak", help="Print weak topic aggregates.")

    sp_due = sp_sub.add_parser("due", help="Print due flashcard ids for the deck.")
    sp_due.add_argument("--now", default=None, help="UTC instant (ISO-8601).")

    sp_grade = sp_sub.add_parser("grade", help="Record a flashcard review result.")
    sp_grade.add_argument("--id", required=True, dest="card_id", help="Flashcard id.")
    sp_grade.add_argument(
        "--result",
        required=True,
        choices=["again", "wrong", "mastered"],
    )
    sp_grade.add_argument("--now", default=None, help="UTC instant (ISO-8601).")
    sp_grade.add_argument("--digest", default=None, help="Source digest path.")
    sp_grade.add_argument(
        "--heading",
        default=_MISSING,
        nargs="?",
        const="",
        help="Source heading.",
    )
    sp_grade.add_argument(
        "--write-id",
        default=None,
        dest="write_id",
        help="Idempotency token for retried grade writes.",
    )

    sp_quiz = sp_sub.add_parser("quiz", help="Record a quiz answer result.")
    sp_quiz.add_argument("--id", required=True, dest="question_id", help="Question id.")
    sp_quiz.add_argument("--result", required=True, choices=["correct", "wrong"])
    sp_quiz.add_argument("--now", default=None, help="UTC instant (ISO-8601).")
    sp_quiz.add_argument("--digest", default=None, help="Source digest path.")
    sp_quiz.add_argument(
        "--heading",
        default=_MISSING,
        nargs="?",
        const="",
        help="Source heading.",
    )
    sp_quiz.add_argument(
        "--write-id",
        default=None,
        dest="write_id",
        help="Idempotency token for retried quiz writes.",
    )

    sp_sub.add_parser("recommend", help="Print deterministic study recommendations.")
    sp_sub.add_parser(
        "overview",
        help="Print due, weak topics, and recommendations in one JSON object.",
    )

    sp_stats = sp_sub.add_parser("stats", help="Print quiz and card accuracy by week.")
    sp_stats.add_argument("--now", default=None, help="UTC instant (ISO-8601).")

    sp_digest = sp_sub.add_parser(
        "digest-stats",
        help="Print per-lecture card and quiz aggregates.",
    )
    sp_digest.add_argument("--now", default=None, help="UTC instant (ISO-8601).")

    today = sub.add_parser("study-today", help="Cross-class Today summary (JSON on stdout).")
    today.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    today.add_argument("--now", default=None, help="UTC instant (ISO-8601).")

    plan = sub.add_parser("study-plan", help="Generate study/plan.md for a course.")
    plan.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    plan.add_argument("--course", required=True, help="Course directory name.")
    plan.add_argument(
        "--provider",
        default=None,
        choices=provider_choices(),
        help="Provider for generating a plan (default: codex). Not valid with toggle/status.",
    )
    plan.add_argument("--model", default=None, help="Model id passed to the provider.")
    plan.add_argument("--exam-date", default=None, dest="exam_date", help="Exam date (YYYY-MM-DD).")
    plan_sub = plan.add_subparsers(dest="plan_action", metavar="{toggle,status}")
    plan_toggle = plan_sub.add_parser("toggle", help="Mark one plan task done or not done.")
    plan_toggle.add_argument("--task", required=True, help="Task id from `status`.")
    plan_toggle.add_argument(
        "--done",
        required=True,
        choices=("true", "false"),
        help="true to mark the task done, false to clear it.",
    )
    plan_sub.add_parser("status", help="Print the plan's tasks and how many are done.")

    ac = sub.add_parser("append-card", help="Append one flashcard to the course deck.")
    ac.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    ac.add_argument("--course", required=True, help="Course directory name.")
    ac.add_argument("--front", required=True, help="Card front text.")
    ac.add_argument("--back", required=True, help="Card back text.")
    ac.add_argument("--digest", required=True, help="Source digest path (digests/name.md).")
    ac.add_argument("--heading", default=None, help="Source heading.")
    ac.add_argument("--page", default=None, help="Source page or page range.")

    sync = sub.add_parser("sync", help="Sync a Knowledge root with its arbor remote.")
    sync.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    sync.add_argument(
        "--set-remote",
        default=None,
        dest="set_remote",
        metavar="URL",
        help="Configure the arbor remote and exit.",
    )
    shared = sync.add_mutually_exclusive_group()
    shared.add_argument(
        "--shared",
        action="store_true",
        dest="shared",
        default=None,
        help="Mark the root as shared (merge instead of rebase).",
    )
    shared.add_argument(
        "--no-shared",
        action="store_false",
        dest="shared",
        help="Mark the root as not shared (rebase on sync).",
    )
    sync.add_argument(
        "--show",
        action="store_true",
        help="Print configured remote and shared mode without syncing.",
    )
    sync.add_argument(
        "--if-enabled",
        action="store_true",
        dest="if_enabled",
        help=(
            "Sync only when sync after commit is on and an arbor remote is set "
            "(a no-op success otherwise); a conflict emits sync_conflict and exits 2."
        ),
    )

    sr = sub.add_parser("sync-resolve", help="Record a sync conflict resolution.")
    sr.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    sr.add_argument("--path", required=True, help="Conflicted file path relative to root.")
    sr.add_argument(
        "--side",
        required=True,
        choices=["mine", "theirs", "edit"],
        help="Resolution side.",
    )
    sr.add_argument("--content", default=None, help="Full file text when side is edit.")

    sc = sub.add_parser("sync-continue", help="Continue sync after resolving conflicts.")
    sc.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    sab = sub.add_parser(
        "sync-abort",
        help="Abort a sync conflict: drop the conflict session, keep local commits.",
    )
    sab.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    lc = sub.add_parser("library-create", help="Create a shared library at a Knowledge root.")
    lc.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    lc.add_argument("--name", default=None, help="Library display name (default: folder name).")

    lj = sub.add_parser("library-join", help="Clone and join a shared library.")
    lj.add_argument("--url", required=True, help="Git URL of the shared library.")
    lj.add_argument("--dest", required=True, help="Empty folder path for the clone.")

    lshow = sub.add_parser("library-show", help="Show shared library metadata and your role.")
    lshow.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    lmem = sub.add_parser("library-members", help="Update library members and roles.")
    lmem.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    lmem.add_argument("--members", required=True, help="JSON array of member objects.")

    lprov = sub.add_parser("library-provider", help="Set or clear the shared provider profile.")
    lprov.add_argument("--root", required=True, help="Path to the Knowledge git repo.")
    lprov.add_argument("--id", default=None, help="Provider id.")
    lprov.add_argument("--model", default=None, help="Provider model.")
    lprov.add_argument("--clear", action="store_true", help="Remove the shared provider profile.")

    lmig = sub.add_parser("library-migrate", help="Migrate library.json member format.")
    lmig.add_argument("--root", required=True, help="Path to the Knowledge git repo.")

    cmeta = sub.add_parser("course-meta", help="Course icon and color metadata.")
    cmeta_sub = cmeta.add_subparsers(dest="course_meta_action", required=True)
    cmeta_set = cmeta_sub.add_parser("set", help="Update one course entry.")
    cmeta_set.add_argument("--root", required=True, help="Path to the Knowledge root.")
    cmeta_set.add_argument("--course", required=True, help="Course directory name.")
    cmeta_set.add_argument(
        "--fields",
        required=True,
        help=(
            'JSON object with optional "icon", "color", "exam_date", "units" '
            '(icon/color/exam_date: null or "" clears; units: null or {} clears).'
        ),
    )

    lr = sub.add_parser("rename-lecture", help="Rename a lecture's title and its source file.")
    lr.add_argument("--root", required=True, help="Path to the Knowledge root.")
    lr.add_argument("--course", required=True, help="Course directory name.")
    lr.add_argument("--digest", required=True, help="digests/x.md or Course/digests/x.md.")
    lr.add_argument("--title", required=True, help="The new lecture title.")
    lr.add_argument(
        "--keep-source-name",
        action="store_true",
        help="Change only the title; leave the source file's name alone.",
    )

    rl = sub.add_parser(
        "replace-lecture",
        help="Reset a lecture for a rebuild: remove its cards, questions and progress, and flag it.",
    )
    rl.add_argument("--root", required=True, help="Path to the Knowledge root.")
    rl.add_argument("--course", required=True, help="Course directory name.")
    rl.add_argument("--digest", required=True, help="digests/x.md or Course/digests/x.md.")
    rl.add_argument("--now", default=None, help="UTC instant (ISO-8601) for the history reset row.")

    aan = sub.add_parser(
        "apply-auto-names",
        help="Rename each auto-named source after its lecture's title, as JSON. Does nothing while a job runs.",
    )
    aan.add_argument("--root", required=True, help="Path to the Knowledge root.")

    ss = sub.add_parser(
        "split-source",
        help="New lecture: move a source to <name>-2.<ext> so it is digested as a new file.",
    )
    ss.add_argument("--root", required=True, help="Path to the Knowledge root.")
    ss.add_argument("--course", required=True, help="Course directory name.")
    ss.add_argument("--path", required=True, help="The source's path from the Knowledge root.")

    ci = sub.add_parser(
        "classify-import",
        help="Check picked files against the class's sources by name and content, as JSON.",
    )
    ci.add_argument("--root", required=True, help="Path to the Knowledge root.")
    ci.add_argument("--course", required=True, help="Course directory name.")
    ci.add_argument(
        "--subfolder",
        default=None,
        help="Folder inside the class the files would be imported into.",
    )
    ci.add_argument(
        "--files-file",
        required=True,
        dest="files_file",
        help="JSON file holding an array of absolute paths to check.",
    )

    si = sub.add_parser("skill-install", help="Install a skill package from a pinned git commit.")
    si.add_argument("--git", required=True, dest="git", help="Git URL or local repository path.")
    si.add_argument("--commit", required=True, help="Full 40-character lowercase commit SHA.")
    si.add_argument("--subdir", default=None, help="Package directory inside the repository.")
    si.add_argument("--data-home", default=None, dest="data_home", help="Arbor data home (XDG data dir).")
    si.add_argument("--id", default=None, dest="id", help="Expected manifest id.")

    su = sub.add_parser("skill-uninstall", help="Remove an installed skill package id.")
    su.add_argument("--id", required=True, dest="id", help="Skill package id.")
    su.add_argument("--data-home", default=None, dest="data_home", help="Arbor data home (XDG data dir).")

    sx = sub.add_parser("skill-index", help="Load a marketplace index from a local source.")
    sx.add_argument("--source", required=True, help="Local file, directory, or git URL.")
    sx.add_argument("--ref", default=None, help="Git ref when reading from a repository.")

    sr = sub.add_parser("skill-run", help="Run an installed skill package.")
    sr.add_argument("--id", required=True, dest="id", help="Skill package id.")
    sr.add_argument("--commit", required=True, help="Full 40-character lowercase commit SHA.")
    sr.add_argument("--root", required=True, help="Knowledge repository root.")
    sr.add_argument("--course", required=True, help="Course name.")
    sr.add_argument("--export-dir", required=True, dest="export_dir", help="Export directory.")
    sr.add_argument("--data-home", default=None, dest="data_home", help="Arbor data home (XDG data dir).")
    sr.add_argument("--grant", action="append", dest="grant", default=[], help="Granted permission (repeatable).")
    sr.add_argument("--confirmed", action="store_true", help="Confirm the permission grant.")

    return parser


def main(argv: list[str] | None = None) -> int:
    if argv is None:
        argv = sys.argv[1:]
    if argv == ["--version"]:
        print(__version__)
        return 0
    if argv[:1] == ["serve"]:
        from arbor_worker.serve import main as serve_main

        return serve_main()
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        code = exc.code
        return code if isinstance(code, int) else (0 if code is None else 1)
    if args.command is None:
        parser.print_help()
        return 2
    if args.command == "check-auth":
        from arbor_worker.commands import cmd_check_auth
        return cmd_check_auth(args)
    if args.command == "usage":
        from arbor_worker.commands import cmd_usage
        return cmd_usage(args)
    if args.command == "list-models":
        from arbor_worker.commands import cmd_list_models
        return cmd_list_models(args)
    if args.command == "list-providers":
        from arbor_worker.commands import cmd_list_providers
        return cmd_list_providers(args)
    if args.command == "plan-update":
        from arbor_worker.commands import cmd_plan_update
        return cmd_plan_update(args)
    if args.command == "update":
        from arbor_worker.commands import cmd_update
        return cmd_update(args)
    if args.command == "commit-written":
        from arbor_worker.commands import cmd_commit_written
        return cmd_commit_written(args)
    if args.command == "generate":
        from arbor_worker.commands import cmd_generate
        return cmd_generate(args)
    if args.command == "reindex":
        from arbor_worker.commands import cmd_reindex
        return cmd_reindex(args)
    if args.command == "chat":
        from arbor_worker.commands import cmd_chat
        return cmd_chat(args)
    if args.command == "study-progress":
        from arbor_worker.commands import cmd_study_progress
        return cmd_study_progress(args)
    if args.command == "study-today":
        from arbor_worker.commands import cmd_study_today
        return cmd_study_today(args)
    if args.command == "study-plan":
        from arbor_worker.commands import cmd_study_plan
        return cmd_study_plan(args)
    if args.command == "append-card":
        from arbor_worker.commands import cmd_append_card
        return cmd_append_card(args)
    if args.command == "sync":
        from arbor_worker.commands import cmd_sync
        return cmd_sync(args)
    if args.command == "sync-resolve":
        from arbor_worker.commands import cmd_sync_resolve
        return cmd_sync_resolve(args)
    if args.command == "sync-continue":
        from arbor_worker.commands import cmd_sync_continue
        return cmd_sync_continue(args)
    if args.command == "sync-abort":
        from arbor_worker.commands import cmd_sync_abort
        return cmd_sync_abort(args)
    if args.command == "library-create":
        from arbor_worker.commands import cmd_library_create
        return cmd_library_create(args)
    if args.command == "library-join":
        from arbor_worker.commands import cmd_library_join
        return cmd_library_join(args)
    if args.command == "library-show":
        from arbor_worker.commands import cmd_library_show
        return cmd_library_show(args)
    if args.command == "library-members":
        from arbor_worker.commands import cmd_library_members
        return cmd_library_members(args)
    if args.command == "library-provider":
        from arbor_worker.commands import cmd_library_provider
        return cmd_library_provider(args)
    if args.command == "library-migrate":
        from arbor_worker.commands import cmd_library_migrate
        return cmd_library_migrate(args)
    if args.command == "course-meta":
        from arbor_worker.commands import cmd_course_meta
        return cmd_course_meta(args)
    if args.command == "rename-lecture":
        from arbor_worker.commands import cmd_rename_lecture
        return cmd_rename_lecture(args)
    if args.command == "replace-lecture":
        from arbor_worker.commands import cmd_replace_lecture
        return cmd_replace_lecture(args)
    if args.command == "apply-auto-names":
        from arbor_worker.commands import cmd_apply_auto_names
        return cmd_apply_auto_names(args)
    if args.command == "split-source":
        from arbor_worker.commands import cmd_split_source
        return cmd_split_source(args)
    if args.command == "classify-import":
        from arbor_worker.commands import cmd_classify_import
        return cmd_classify_import(args)
    if args.command == "skill-index":
        from arbor_worker.skillpkg.index import cmd_skill_index
        return cmd_skill_index(args)
    if args.command == "skill-install":
        from arbor_worker.skillpkg.install import cmd_skill_install
        return cmd_skill_install(args)
    if args.command == "skill-uninstall":
        from arbor_worker.skillpkg.install import cmd_skill_uninstall
        return cmd_skill_uninstall(args)
    if args.command == "skill-run":
        from arbor_worker.skillpkg.run import cmd_skill_run
        return cmd_skill_run(args)
    return 2
