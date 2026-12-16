# arbor-worker

Python worker for Arbor (package **0.6.3**). Turns new or changed course sources (`.pdf`, `.pptx`, `.docx`) in a
git-tracked Knowledge library into structured markdown digests using the selected provider (CLI, local, or API).

`uv run arbor-worker --version` prints `0.6.3`.

## Requirements

- Python >= 3.11, [uv](https://docs.astral.sh/uv/)
- One provider: Codex CLI, Claude Code, Grok CLI, Ollama, LM Studio, OpenAI API (`ARBOR_OPENAI_API_KEY`), or Anthropic API (`ARBOR_ANTHROPIC_API_KEY`)

## Providers

Registry ids: `codex` (default), `claude`, `grok`, `ollama`, `lmstudio`, `openai_api`, `anthropic_api`, and `fake` (tests).

```bash
uv run arbor-worker list-providers
uv run arbor-worker check-auth [--provider codex|claude|grok|fake]
uv run arbor-worker list-models [--provider …] [--root /path/to/Knowledge]
uv run arbor-worker update --root /path/to/Knowledge --provider grok --model grok-4.7
uv run arbor-worker generate --root /path/to/Knowledge --course Biology --skill fixture [--provider …] [--force]
```

**Claude** — argv is `claude -p --output-format json …` with the prompt on stdin; with page images it is `--output-format stream-json --verbose --input-format stream-json` and stdin carries one stream-json user line. `run()` raises `ProviderError("Claude provider disabled inside a Claude Code session")` when `CLAUDECODE=1`; `is_available()` is false for the same reason. Tests never spawn `claude`.

**Grok** (CLI 1.0.62) — `-p` does not read stdin, so text prompts use `--prompt-file`. `--tools ""` is not passed (it does not clear the toolset). `--sandbox read-only` is not passed (bubblewrap fails in some environments). Success JSON exposes assistant text in the `text` field (`stopReason`, `sessionId`, `requestId`, `cwd`, usage fields). Auth: `grok models` exits 0 with stdout containing `logged in`. Flags passed: `--prompt-file`, `-m`, `--output-format json`, `--disable-web-search`, `--no-subagents`, `--no-plan`, `--max-turns 1`, `--permission-mode dontAsk`, `--cwd`, `--verbatim`, `--disallowed-tools` (shell, write, edit, task, web, read, agent, and MCP meta-tools such as `search_tool` and `use_tool`). Images use the same `--prompt-file` with ACP blocks `{type:text}` and `{type:image, mimeType, data}`.

## Commands

```bash
uv run arbor-worker --version
uv run arbor-worker check-auth
uv run arbor-worker list-providers
uv run arbor-worker list-models
uv run arbor-worker plan-update --root /path/to/Knowledge
uv run arbor-worker update --root /path/to/Knowledge --model <model-id> [--plan plan.json]
uv run arbor-worker generate --root /path/to/Knowledge --course Biology --skill fixture [--force]
uv run arbor-worker reindex --root /path/to/Knowledge
uv run arbor-worker classify-import --root /path/to/Knowledge --course Biology --files-file picked.json
uv run arbor-worker replace-lecture --root /path/to/Knowledge --course Biology --digest digests/2026-01-01.md
uv run arbor-worker split-source --root /path/to/Knowledge --course Biology --path Biology/notes.pdf
uv run arbor-worker apply-auto-names --root /path/to/Knowledge
```

The last four serve the desktop's same-name upload choice (all print JSON):

- `classify-import` reads a JSON array of absolute paths and says, per file, how it compares by name and content with the class's sources (`same`, `contains_old` or `different`). It writes nothing.
- `replace-lecture` removes a lecture's cards, quiz questions and reading progress and flags its source for a rebuild.
- `split-source` (New lecture) moves a source to `<name>-2.<ext>` so it is digested as a new lecture.
- `apply-auto-names` renames each auto-named source after its lecture's title, and does nothing while a job runs.

`update` and `generate` accept `--no-commit`: outputs are written but no git commit is created; the JSONL stream includes a `commit_paths` event listing repo-relative paths to commit.

```bash
uv run arbor-worker commit-written --root /path/to/Knowledge --message "digest: Biology" [--index] -- Biology/digests/2026-01-01.md Biology/arbor-course.json
```

`commit-written` commits those paths with the existing local git identity (and optional per-course reindex when `--index` is set).

`plan-update` prints pending sources with fingerprint-based suggestions:

```json
{
  "pending": [{
    "path": "Biology/mega.pdf",
    "course": "Biology",
    "source_type": "pdf",
    "page_count": 300,
    "suggested_ranges": [[151, 300]],
    "alignment_status": "clean_append",
    "previously_digested": true,
    "content_status": "contains_old",
    "shifted": false,
    "rebuild": false,
    "replace_pending": false,
    "lecture_count": 1
  }],
  "synthesis_pending": []
}
```

`suggested_ranges` is a list of `[start, end]` pairs (1-based, inclusive).
`content_status` compares the file with what was digested from it: `same`, `contains_old`
(the old pages are all there) or `different`; it is `null` for a source no record names.
`shifted` means the old pages are all there but moved, so the whole file is digested again
into the same lecture. `rebuild` and `replace_pending` are this machine's flags for the
source (`<root>/.arbor/users/<user>/local/source-flags.json`, never synced): a rebuild digests
the whole file again; a pending Replace holds the source back until the user finishes it.
`lecture_count` is how many lectures the source has on disk. `synthesis_pending` lists the
classes with work owed and no file to review (a notebook a cancel left unbuilt, or a commit a
killed job left owed).
`alignment_status` is one of `clean_append`, `changed`, `ambiguous`, or `identical`.
Sources without stored fingerprints fall back to a tail-range suggestion when a mega-deck grew.

Feed a subset back into `update` with a plan file:

```json
{
  "selections": [
    { "path": "Biology/mega.pdf", "ranges": [[151, 300]] },
    { "path": "Biology/readings/ch1.pdf", "ranges": null }
  ]
}
```

The plan file may also carry `"courses": ["Biology"]` (limit the run to those classes) and
`"remote": true` (the job is for an SSH worker). Without `remote`, `update` leaves a
`different` file with no `rebuild` flag alone, whatever the plan selects, and leaves a source
whose Replace is pending alone; the app shows both in the update review.

`ranges` may be `null` or omitted to ingest the whole file. An empty list `[]` means
do no work (the truncation case: file shrank, alignment is `changed`, suggestions are empty).
Each range is processed in order. Cancel is cooperative at range and digest-action boundaries.
`update` without `--plan` uses each pending source's suggested ranges when those
exist, otherwise the whole file. Truncation with empty suggestions still does no work.

A confirmed PPTX range that is not the entire deck forces the image fallback path so the
window is real pages, not whole-file extracted text. That path needs LibreOffice (`soffice`).

All commands print JSON / JSONL to stdout.

## `update` event schema (JSONL)

Every line is a JSON object with `type` and `ts` (ISO-8601 UTC). Types:

| type | key fields |
|------|-----------|
| `run_started` | `root`, `model_id`, `provider` |
| `nothing_to_process` | `already_digested` (paths) |
| `course_started` | `course_dir`, `sources` |
| `skipped_already_digested` | `paths` (selected files an earlier job already digested) |
| `source_started` | `course_dir`, `source`, `ranges` (`[[start, end], …]`) |
| `source_done` | `course_dir`, `source`, `digest` |
| `source_failed` | `course_dir`, `source`, `message` |
| `source_deleted` | `course_dir`, `source` |
| `course_synthesis_started` | `course_dir`, `digest_count` |
| `course_synthesis_done` | `course_dir` |
| `course_synthesis_failed` | `course_dir`, `code`, `message` |
| `course_done` | `course_dir`, `digests` |
| `stage` | `course_dir`, `source`, `stage` (`prepare`/`generate`), `status`, `detail?`, `action?` (`create`/`extend`/`patch`/`regenerate`/`drop`), `page_start?`, `page_end?`, `digest?` |
| `parts_dropped` | `course_dir`, `digest_file`, `count` (part notes removed: pages that went, or a rebuild's old parts) |
| `parts_reseeded` | `course_dir`, `digest_file` (the lecture's digest was changed outside Arbor, so its old parts were thrown away and its digest stored as its parts) |
| `chunk_started` | `course_dir`, `chunk_id`, `page_start`, `page_end`, `index`, `total` |
| `chunk_done` | `course_dir`, `chunk_id`, `page_start`, `page_end`, `index`, `total` |
| `chunk_failed` | `course_dir`, `chunk_id`, `page_start`, `page_end`, `code`, `message` |
| `synthesis_started` | `course_dir`, `chunk_count` |
| `synthesis_done` | `course_dir` |
| `synthesis_failed` | `course_dir`, `code`, `message` |
| `warning` | `course_dir`, `message` |
| `commit_paths` | `paths` (with `--no-commit`: repo-relative paths to commit) |
| `cancelled` | `after_sources` |
| `committed` | `commit`, `courses` |
| `run_done` | `processed`, `failed`, `skipped` |
| `auth_failed` | `reason`, `docs_url` |
| `error` | `message` |

## Large-PDF chunking

Image-based lectures (PDF, or PPTX image fallback) with more than
`pdf_chunk_threshold_pages` (default 25) pages are split into fixed page windows
(`pdf_chunk_size_pages`, default 25), processed with bounded concurrency
(`pdf_chunk_concurrency`, default 2), and synthesized into one dated digest: one
lecture, whatever the chunk count.
Per-chunk status and digests live in `_arbor_cache/<source_hash>/chunks.json` and
`chunk-NNNN.md`, so an interrupted or failed run resumes only the incomplete
chunks (and re-runs synthesis) on the next `update`. The chunk notes are also kept as
the lecture's part notes (below). The manifest record for that digest stores `generate_mode`, and for chunked runs
`chunk_count`, in `arbor-course.json`.

Exit codes for `update`: `0` all succeeded, `1` at least one source failed, `3` Codex not authenticated.

## Course layout and incremental ingest

Each immediate child directory of the Knowledge root is a **course**. Sources may
sit anywhere under it. Successful runs write `digests/YYYY-MM-DD.md`, append a
record to the committed `arbor-course.json`. A course with one digest gets a short
local `course.md` index (no Codex call). Two or more digests are rolled up with the
provider.

One source file gives one lecture (one digest file), however many page ranges or
chunks it was digested in. When the file grows, only its new pages go to the provider and
are merged into the same lecture: the lecture's digest is rebuilt from its part notes
(below), its title, overview and questions are rewritten, and its progress, cards and
scores stay. A file that shrank drops the parts for the pages that went.

A source is pending when it is new, its whole-file hash changed, or a `sources`
entry has empty fingerprint slots after a partial ingest. Manifests with no
`sources` map still treat a hash match as current. `plan-update` compares
per-page fingerprints in `arbor-course.json` (`version` 2 `sources`) to suggest
dirty or leftover page ranges. On a clean append, the review panel pre-fills the
new tail (e.g. `151-300`). A failed two-digest rollup still saves digest files,
writes a link-only `course.md`, and commits so the next Update does not create
duplicates.

### Manifest (`arbor-course.json`)

- `version` — `2` once the manifest has a `sources` or `lectures` entry (a new manifest starts at `1`)
- `records[]` — one entry per digest window (`start_page`, `end_page`, `digest_file`, …)
- `sources{path}` — durable per-page fingerprints (`page_fingerprints`, `fingerprint_kind`, …)
- `lectures{digest_file}` — `{digest_sha, parts: [{start, end, file, kind}]}`: the part notes a lecture's digest is built from. `digest_sha` is the hash of the digest file the parts were built into; when the file on disk hashes differently (edited outside Arbor), the lecture is stale and its digest is stored as its one part again. An entry whose digest file has no record is dropped on load. The key is absent until a lecture has parts.

The manifest is written atomically (a temp file, then a rename), because it holds the only list of a lecture's parts.

### Part notes

A lecture's digest is always built from its part notes, never from the previous digest.
A part is one digested page range, stored at
`<course>/digests/parts/<digest stem>/p<start>-<end>.md` (kind `digest`: one provider
call; `chunk`: one chunk note of a large file). A lecture from before part notes, or one
whose digest changed outside Arbor, is seeded: its digest on disk becomes its first part.

Fingerprints survive `delete_sources_after_digest`: deleted PDFs/PPTX files can be
re-added later and aligned by content.

### Digest page markers

New and regenerated digests wrap content in HTML comment markers:

```markdown
<!-- arbor-pages:40-55 -->
…section content…
<!-- /arbor-pages:40-55 -->
```

Overlapping updates **patch** the matching marker block in place. The provider is asked
for that owning span (and its page images), not only the overlap. Missing or invalid
markers trigger a full regenerate of that digest file.

Set `delete_sources_after_digest` in `<root>/.arbor/settings.json` to remove source
files after they are digested (default `false`).

## Manual live check (real Codex)

With Codex authenticated on macOS or Linux:

```bash
uv run arbor-worker check-auth          # {"authenticated": true, ...}
mkdir -p /tmp/K && cd /tmp/K && git init -q && git commit -q --allow-empty -m init
mkdir -p Biology && cp ~/some-lecture.pdf Biology/mega.pdf
uv run arbor-worker plan-update --root /tmp/K
uv run arbor-worker update --root /tmp/K --model <model-id>
```

Expect `Biology/digests/<date>.md`, `Biology/course.md`, `Biology/arbor-course.json`, and a `digest:` commit.
