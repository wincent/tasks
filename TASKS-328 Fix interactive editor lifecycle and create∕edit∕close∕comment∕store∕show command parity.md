# TASKS-328: Fix interactive editor lifecycle and create/edit/close/comment/store/show command parity

Status: merged
Topic: rust

## Description

Fix all command-level workflow and interactive editor regressions across `create`, `edit`, `close`, `comment`, `store`, and `show` (`src/cli/mod.rs`, `src/cli/workflow.rs`) compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Empty body & FIFO `--body-file` (`src/cli/mod.rs:364-397`)**:
  - Trim and reject empty or whitespace-only `--body`, `--body-file`, and `--body-file -` (stdin) with `task text must not be empty` (exit 1) across `create`, `close`, and `comment` (reserving `"None provided."` only for `tasks go` when no body is taken).
  - Use the pipe/FIFO-capable bounded reader for `--body-file` so shell process substitution (`<(cmd)`) and named pipes succeed while directories remain rejected.
- **Interactive editor lifecycle (`src/cli/workflow.rs:647-695`, `src/cli/mod.rs:809-1030`)**:
  - Redirect child editor stdout to stderr (dup of fd 2) so piped command substitutions (`path=$(tasks create|edit|close|comment ...)`) never capture editor TUI output.
  - Place editor drafts under `<state_dir>/task-*/body.md` (and `<state_dir>/edit-*/<basename>.md`) instead of `$TMPDIR`.
  - Validate `$VISUAL`/`$EDITOR` quoting BEFORE printing the stderr prompt; preflight Git actor identity (`branch_signatures`) and `tasks/` worktree cleanliness BEFORE launching the editor.
  - Fix task lock scoping: `comment` must never acquire a task lock; `close` must probe without holding the lock across the editor and acquire it only after the editor exits; `edit` must acquire the task lock only on rename or `Topic:` change and never across the editor session.
  - For `close` and `comment`, re-open and re-read latest task content after the editor exits so concurrent edits on `refs/heads/tasks` merge/append cleanly.
  - Delete the draft ONLY AFTER `store.commit_changes` succeeds; on any post-editor failure (concurrent edit, dirty worktree, signing/identity failure, invalid UTF-8/heading), retain the draft and print `Task <op> was not completed; draft retained at <path>` to stderr. Clean up temp dirs on editor spawn failure and align non-zero editor exit cancellation messages with Go (`internal/cli/editor.go`).
- **Archived task rejection & conflict re-validation (`src/cli/mod.rs:895-1020, 1183`)**:
  - Reject archived tasks (`{id} is archived; run 'tasks unarchive {id}' first`) in `edit`, `close`, `comment`, and mutating `store` (read-only `store <N>` continues to work on archived tasks).
  - Re-validate task content (`has_merge_conflict`, `parse_status`, `parse_topic`) after `append_note` in `close` and `comment` before committing so unfenced conflict markers in comments/close notes are rejected instead of corrupting the store.
- **`edit`-specific fixes (`src/cli/mod.rs:948-1025`)**:
  - Reject reserved `Topic: task/...` (case-insensitively) in both interactive and non-interactive `edit`.
  - Allow `cmd_edit --title` / interactive `edit` to load a uniquely matched task record even when heading and filename disagree, repairing the mismatch on save (matching Go `internal/cli/command_edit_test.go:564-615`).
  - Check dirty `tasks/` worktree before returning early on no-op (`Unchanged`) edits.
- **`store`-specific fixes (`src/cli/mod.rs:1179-1216`)**:
  - Pass `no_follow = true` (`O_NOFOLLOW`) when reading artifact input paths, rejecting symlinks (including dangling symlinks) with `artifact must be a regular file: "<path>"`.
  - Remove the hardcoded 16 MiB file size cap on `store` inputs (matching Go's uncapped `state.ReadRegular`).
  - Check all existing and intra-batch filename collisions BEFORE opening any input files, emitting Go's full multi-input stderr report (`Colliding input: ...`, `Stored artifacts for <ID>:`, `artifact filenames collide; rename conflicting files and retry the whole batch`).
  - Sanitize TTY stdout with `terminal::without_controls(&terminal::plain(&path))` in both `store` listing and saving.
- **`show` / `glow` fixes (`src/cli/workflow.rs:1826`, `src/cli/mod.rs:722-762`)**:
  - Skip non-absolute `PATH` directories in `find_executable_in_path` (matching Go's `exec.ErrDot` security safeguard against repo-relative `PATH` entries).
  - Format `glow` signal failure diagnostics with POSIX signal names (`signal: killed`, `signal: terminated`, etc.) and fall back to sanitized Markdown on child-only `SIGTERM`/`SIGINT` (distinguishing parent cancellation via a signal flag).

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering empty bodies, FIFO `--body-file`, editor stdout-to-stderr redirection, draft retention on commit failure, identity/dirty preflight before editor, concurrent edit while `comment`/`close` editor is open, `comment` succeeding while task lock is held, archived rejection across `edit`/`close`/`comment`/`store`, conflict-marker rejection in `close`/`comment`, `edit` self-heal & reserved `Topic: task/` & no-op dirty check, `store` symlink rejection / >16 MiB file / pre-open collision report / TTY control sanitization, and relative-`PATH` `glow` refusal.

## Merged (2026-12-07T12:34:59Z)

Merged into `rust` at `ca93c1f2369244ab3c98016707f2038531c0bbbc`.
