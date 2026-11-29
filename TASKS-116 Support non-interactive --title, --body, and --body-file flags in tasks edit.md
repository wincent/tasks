# TASKS-116: Support non-interactive --title, --body, and --body-file flags in tasks edit

Status: active

## Description

Allow `tasks edit NUMBER` to run non-interactively by supporting `--title`, `--body`, and `--body-file` options, matching the ergonomics of `tasks create` so scripts and coding agents can update tasks without an interactive terminal or manual commits on the `tasks` branch.

- Add options to `tasks edit NUMBER`:
  - `--title TEXT`: change the task's title by renaming the task file and updating its top-level `# PREFIX-N: TITLE` Markdown heading using the same title validation rules as `tasks create`.
  - `--body TEXT`: replace the task's `## Description` body with `TEXT`.
  - `--body-file FILE`: replace the task's `## Description` body with the contents of `FILE` (or standard input when `FILE` is `-`).
- Allow any non-empty combination of these flags: `--title` alone, `--body`/`--body-file` alone, or `--title` together with `--body`/`--body-file` in a single atomic commit. Reject specifying both `--body` and `--body-file` at the same time. When none of these flags are given, preserve the existing interactive `$VISUAL`/`$EDITOR` behavior (requiring a TTY).
- Preserve all other task metadata and sections when replacing the body or title: task number, `Status`, `Topic`, comments, and stored artifacts must remain intact. Treat an update that produces no title or body change as a clean no-op without creating an empty commit.
- Reuse the task store's existing locking, validation, and commit safeguards:
  - Refuse to overwrite dirty uncommitted changes in the `tasks` worktree or collide with an existing destination filename.
  - When `--title` changes the filename, refuse to rename a currently running task (whose agent may reference the old file path), handle case-only renames on case-insensitive filesystems safely (or reject clearly without mutating the task), and either support or clearly reject renaming archived tasks.
  - Validate non-empty description/title inputs consistently with interactive `tasks edit` and `tasks create`.
- Update `tasks edit --help` and docs, and add tests covering title-only, body-only, body-file (including `-` stdin), combined title+body edits, mutual exclusion of `--body`/`--body-file`, no-ops, metadata/comment preservation, running-task/collision/dirty-worktree errors, and case-only renames.
