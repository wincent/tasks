# TASKS-162: Allow forward slashes in task titles

Status: active

## Description

Allow `/` in task titles (for example, `tasks create 'Move ADRs from docs/adr/ to docs/adrs/'`) by treating the Markdown `# <ID>: <title>` heading as the canonical title and substituting `/` with U+2215 (`∕`, DIVISION SLASH) when deriving the task filename.

### Requirements

- **Title validation (`internal/store/task.go`)**:
  - Allow `/` in `ValidTitle`.
  - Disallow U+2215 (`∕`) in `ValidTitle` (alongside `\`, control characters, empty/untrimmed strings, and invalid UTF-8) so that U+2215 in a filename unambiguously represents `/`.
  - Update title validation error messages across `internal/store/` and `internal/cli/` to reflect the new rules.
- **Filename mapping (`internal/store/task.go`, `internal/store/rename.go`)**:
  - In `TaskFilename(id, title)`, replace `/` with U+2215 (`∕`). This gives a lossless 1:1 bijection between valid titles and filenames (including trailing slashes, consecutive slashes, and slash-only titles) without changing `ticketName`.
  - Separate filename-segment validation (rejects `/`, `\`, control chars, empty/untrimmed, invalid UTF-8) from `ValidTitle` (allows `/`, rejects `\`, U+2215, control chars).
  - Ensure `RenameTask` accepts encoded filenames containing U+2215 while still rejecting literal `/` and `\`.
- **Canonical `# <ID>: <title>` heading and strict checking (`internal/store/task.go`)**:
  - No backward-compatibility fallback is needed for missing headings: every task preamble must have a valid `# <ID>: <title>` heading matching `TaskFilename(id, title)`.
  - Parse `Task.Title` from the `# <ID>: <title>` heading in the preamble.
  - Cache the parsed `title` alongside `status` in `ScanCache`'s `cachedTaskEntry` so `ScanSummaries` incurs zero extra file reads.
  - Have `Scan` / `ScanCache.ScanSummaries` (and therefore `tasks check`) fail when a task is missing its `# <ID>: <title>` heading, has an invalid heading title (e.g., containing U+2215, `\`, or control chars), or has a heading that disagrees with its filename.
  - Keep `Read` / `ReadForDisplay` usable for inspecting and repairing broken records (mirroring how they tolerate invalid `Status:`): use the parsed heading title when valid, and fall back to decoding `U+2215` -> `/` from the filename otherwise.
- **Editing (`internal/cli/command_edit.go`, `internal/cli/editor.go`)**:
  - `tasks edit --title`: validate with `ValidTitle`, update `# <ID>: <title>` via `WithTitle`, and rename via `RenameTask` when `TaskFilename(id, newTitle) != filepath.Base(task.Path)`.
  - Interactive `tasks edit`: parse and validate the `# <ID>: <title>` heading from the edited draft (failing and retaining the draft on missing/malformed headings or invalid titles such as U+2215). If `TaskFilename(task.ID(), editedTitle) != filepath.Base(task.Path)`, acquire the task-lifetime lock (mirroring how `Topic:` changes are handled in `internal/cli/editor.go`) and commit via `session.RenameTask` so editing the heading automatically renames the file (and self-heals any mismatch).
- **Documentation**:
  - Document in relevant help text / docs that `/` is allowed in task titles (stored as U+2215 `∕` in filenames) and that U+2215 itself is disallowed in task titles.
- **Tests & existing store**:
  - Update existing test fixtures and assertions that previously assumed missing headings were valid or that `/` was rejected.
  - Add tests covering `/` in `tasks create`, `tasks go`, `tasks list`, `tasks show`, `tasks search`, `tasks status` (including `ScanCache`), `tasks archive`/`unarchive`, and merge commit messages; rejection of U+2215 and `\` everywhere; `tasks edit --title` and interactive `tasks edit` renaming on heading changes (including lock acquisition and draft retention on invalid headings); and `tasks check` catching missing headings, invalid headings, and heading/filename mismatches.
  - Run `tasks check` on this repository's `tasks` store and fix any existing task files if needed.
