# v0.6.3 UI inventory (Q7, Q17)
Read at `b8fd130`; paths under `desktop/src`. PARITY.md rows take these numbers, like `U2.7` (D31). Items marked "not ported" are left out (D7, D20). D6, D7 and D15 in this appendix are `arbor-rune-screens`' decisions.

## U1 Screens (routes)
1. Today (`/`) when any library exists, else First run; a settings read error shows "could not read its settings" and Retry.
2. First run (`/welcome`, with `addClass` and `root`).
3. Library Ask (`/ask`, with `mode`, `prompt`, `thread`).
4. Jobs (`/jobs`, with `job`).
5. Settings: General, Provider, Library, Sync, Shortcuts (Skills and Workers not ported).
6. Class workspace (`/course/<course>` with `root`): Overview (`heading`), Read (`digest`, `heading`), Map (`concept`), Cards (`card`), Quiz, Ask (`mode`, `prompt`, `thread`); `lectures` ticks the given lectures once.
7. `prompt` sends a first chat message on arrival; nothing in the UI sets it, so it is a deep-link only and becomes a `Route` field.

## U2 Actions by screen
1. Top bar (52 px): sidebar toggle, mark, search field (opens ⌘K), status pill, Settings button. The update pill is not ported (D13).
2. Sidebar: Today row with total due; Ask row; per library a header (switch library and go to Today) and remove (confirm); class rows (open Overview, switching library; due badge; icon and colour popover); "No classes yet"; "+ Add class" inline (Enter creates, Esc, blur or click outside closes when empty, error line); "shared" tag. In Settings the sidebar is the settings nav with Back to library.
3. Sidebar state: open state kept; under 1024 px hidden until you first toggle it; under 768 px a sheet.
4. Status pill: "No Knowledge folder" (click to choose), "Loading library…", running ("Updating 2 of 3", Queued, waiting for conflict), standing failure, "Job running/queued", "Library up to date · Nm ago", unread-log dot. Its menu: Update knowledge (with "N new files"), Cancel update or job, or the jobs list with Cancel each and Cancel all, Check citations, Show log (⌘\`), All jobs, and the provider line ("Codex · signed in · 64% of weekly limit left").
5. Log drawer: bottom, resizable by drag or ↑/↓ on the handle (16 px, 40 with Shift; 120 px to 60% of the window), Clear, Close, sticks to the bottom, keeps 5,000 lines.
6. Toasts, bottom right: "Last job failed" with View log, "Sync conflict." with Resolve conflicts, sync warnings, a dropped grade, library switch errors, copy results.
7. Sync-conflict banner per conflicted library with Resolve conflicts, and the dialog: file list, Mine and Theirs panes, a Resolved text box, Use mine, Use theirs, Use edit (binary files: mine or theirs only), Close, Abort, Continue; toasts "Synced (integrated)" or aborted.
8. Today: header and date; per-library error; "Still loading X…"; Review card (Start review or Nothing due), Next exam (countdown, plan %), Quiz accuracy; Continue reading (4 items, open Read); Weak topics with Drill (quiz on those lectures); Your classes (open Overview). Start review flushes grades, refreshes every library's Today, picks the nearest exam then the most due, resets that deck and opens Cards.
9. First run: Choose folder… (folder dialog, makes a git repo if needed, then the first class or Add class), Join a shared library (dialog), Add class (name, Enter or Create class).
10. Lecture column (Overview, Read, Map): title, + Add files, filter chips All, Unread, Weak, Due with counts (reset per class), the course map and exam row (to Overview), lectures by unit with a tick box (ticks set the scope), title (to Read), badge (% mastered, New, Unread, Weak), "…" menu with Rename (dialog, 120 characters, Enter). Hidden for viewers.
11. Class tabs: Read (off with no digests; opens the last opened, else the newest), Practice (Cards and Quiz), Map, Ask; a "Studying <scope> ×" chip clears the scope.
12. Selection tray (not on Practice): "N lectures selected", Flashcards, Quiz me, Ask about these, Show on map, Clear.
13. Voice prompt button: copies a voice-mode prompt for the ticked (or all) lectures.
14. Narrow class workspace: the lecture column becomes a left sheet under 960 px (Read) or 704 px (Overview, Map), with a "Show lectures" button.
15. Add files: multi-file dialog (pdf, pptx, docx), then the same-name check, the clash dialog if names clash, import, and the update plan (U5.3).
16. No digests yet: empty state with Add files.
17. Read: the digest with page chips, title, stats line, source tag, concept chips (to Map), digest links (to Read), `heading` scrolls to it, reading position restored, progress saved while scrolling (every 2 s per digest, only forward; 90% counts as read), and the floating toolbar on a selection: Make card (dialog with Front and Back, Save, then Cards on that card) and Ask about this (opens class Ask with the passage). The toolbar follows scroll; viewers can't Make card.
18. Overview: stat cards (due, quiz accuracy, exam countdown), exam date popover with a calendar and Clear, Study plan (Generate plan job; tick tasks), Weak topics (open, Drill), Recommended (due cards, reading), Course notes (`course.md`, collapsible, with digest links); `heading` scrolls; waits up to 3 s for queued grades first.
19. Cards: Due today · N and Full deck · N tabs, progress bar, Restart (confirm), stale banner, "N unsaved · Retry", Refresh from digests, Build full deck… (confirm with calls, lectures, replace or keep, and the usage bar), model label; flip (click or Space), grade Again, Wrong, Mastered, Previous, Next, Show front, Shuffle; empty states ("No cards due today", Study full deck, "Next: <class> · N due", "No flashcards yet" with Generate and a Quick or Full choice); source chip (to Read); "unverified" badge; Export to Anki… (new, D15). The session is kept while the app runs (D6).
20. Quiz: "Question i of n", score, Restart (confirm), the same toolbar, four choices (1 to 4), Submit, Next question, Previous, Next, the explanation after submitting, source chip, unverified badge, Build full quiz.
21. Map: pan and zoom (Zoom out, Zoom in, Fit), node select, ticked lectures highlight nodes, Concept, Neighbours and Sources panels (sources open Read at the heading), Generate or Refresh concepts and diagrams, "No concept graph yet".
22. Ask: chats column (Search chats…, Today, This week, Earlier, + New, Hide or Show chats, row menu Rename and Delete, Delete all chats), course select (All classes or a class), transcript with citation chips (to Read or Overview), per answer Flashcards, Quiz and Copy; composer with Ask or Explain mode, the `/ask` and `/explain` list, mic (dictation), Send, "Stop asking about <scope>", the focus-passage chip, "Generate study artifact" from the scope; status Retrieving, Answering, Done. Library Ask has no artifact row. Drafts last while the app runs (D6).
23. Jobs: filter chips All, Queued, Running, Failed, Succeeded with counts; table of Status, Job, Scope (class link), Started, Result (progress, error tooltip, duration); Cancel per row; the selected job's log with Copy log; `job` selects and scrolls.
24. Update review dialog: Files to process (File, Pages, Ranges), a page-range box per row (checked; Enter moves on, Esc cancels), held-back rows ("Looks like a different file": New lecture or Replace; "Replace not finished": Replace or Keep progress), the "Replace this lecture?" step (Cancel, or Replace and rebuild, holding that lecture's grades first), Cancel (logs "Update cancelled before processing."), Confirm (checks sign-in, then starts the update). Viewers can't confirm.
25. Same-name dialog: "These names are already in this class", per file Update, Keep both, Replace or Skip with notes and reasons a choice is off (busy, name taken, more than one lecture, digest gone); `same` files are skipped already; a second "Replace this lecture?" step when any Replace is picked; Cancel, Continue.
26. Search (⌘K): waits 250 ms after typing, 20 hits per library, every library, grouped Digests, Cards, Concepts, Overview; a hit opens the class (switching library) at Read, Cards, Quiz, Map or Overview's Study plan, or toasts "Opened <class>".
27. Settings › General: theme (System, Light, Dark); knowledge folder with Change…; Watch folder, Auto-run after watch, Delete sources after digest, Auto-generate flashcards after Update, Auto-generate quiz after Update; Jobs running at once (1 to 6, moved here from Workers, D20); search index Reindex; About with the version (no update buttons, D13).
28. Settings › Provider: provider select, the library's recommended provider, status chip with the docs link, API key box with Save and Clear (OpenAI, Anthropic API) and its status, base URL (Ollama, LM Studio; saved on Enter or leaving the box, then models refresh), model select and Refresh models, Usage this week, Provider limits with Refresh (every 5 min while open).
29. Settings › Library: with no shared library, Create… and Join…; shared: this library, your role, members (role selects, Remove, Add member by email and role, Save members), library provider (select and model, Save, Clear), other libraries.
30. Settings › Sync: Arbor remote with Save remote, Shared library switch, Sync after each committed job switch, Manual sync with status and queued note, last synced.
31. Settings › Shortcuts: the read-only list, grouped General, Flashcards, Quiz, Graph.
32. Not ported: the update pill, Settings › Skills, the permissions dialog, Settings › Workers and per-library workers (D13, D20).

## U3 Keys
1. Global: ⌘B sidebar, ⌘\` log (not while typing), ⌘K search (works while typing), ⌘, Settings (not while typing), ⌘1 to ⌘5 in a class (Overview, Cards, Quiz, Map, Ask), only ⌘5 (Ask) outside one. None fire while a dialog is open, except Esc.
2. Cards: Space flips; ← and → move; 1, 2, 3 grade Again, Wrong, Mastered once flipped.
3. Quiz: 1 to 4 pick before submitting; Enter submits, or moves on; ← and →.
4. Map: ↑ and ↓ move between concepts.
5. Composer: Enter sends, Shift+Enter is a new line, Shift+Tab switches Ask and Explain, the slash list takes ↑, ↓, Tab, Enter and Esc; during dictation Esc cancels and Enter is held; IME input is guarded.
6. Others: range box Enter and Esc; add class Enter and Esc; rename dialogs Enter; log handle ↑ and ↓ (Shift for bigger steps); base URL Enter; search arrows, Enter and Esc; dialogs Esc.

## U4 Webview storage (not carried over, D6)
`arbor.ui` (theme, sidebar, log, threads column, last class), `arbor.theme`, `arbor.chat.drafts`, `arbor.study-sessions`, `arbor.pendingStudyWrites` (the grade queue), `arbor.heldStudyWrites` (grades held during a Replace). The Rune app keeps the first and the grade queue in its own files (D34).

## U5 Logic the UI runs today (moves to Core, D1, except U5.1, U5.5, U5.6's first steps, U5.7's Today refresh and U5.9, which stay in the app)
1. Job events: progress lines batched per frame into the job store; a commit or finished sync reloads the library; a sync conflict opens the dialog and a toast.
2. Follow-ups after an Update (D1).
3. Auto-update on file changes and after Add files, with the review for held-back rows (D1); after a manual import with nothing to do, the log says "Nothing to process".
4. Auto-naming (D1).
5. Job-finished refresh: jobs, job events, Today, reading state and digest stats, and for that job's class its digests, overview, study files, quiz progress, plan, stats, markdown and stale flags.
6. The chat runner: check sign-in, need a model ("Select a model in Settings."), make the thread if new, append your line (removing a thread it just made if that fails), stream retrieved, delta and done, then append the answer (D35).
7. The grade queue (D1), with Today refreshed 2 s after the last grade per library, and grades flushed (up to 3 s) before Overview, Cards, a library switch and Start review; a Replace holds that lecture's grades until it ends.
8. Provider choice (D1); every job, chat and plan checks sign-in first and logs the signed-out message when it fails.
9. Library switching: one at a time, 15 s limit, flush grades, reset jobs, save settings, start the watch.

## U6 Back and Forward
No feature uses history; the class route's library switch on Back or Forward becomes "open this class in that library" (D7).
