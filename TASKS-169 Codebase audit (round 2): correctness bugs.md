# TASKS-169: Codebase audit (round 2): correctness bugs

Status: closed

## Description

Read-only correctness audit (non-performance, non-security bugs) of `HEAD` `f28492b94c5299685c3a235d61279297cedba175` across `cmd/`, `internal/`, and `bin/`, cross-checked against callers, tests, and ADRs (`0004`, `0007`, `0009`, `0010`). Contains 4 concrete, verified findings (0 High, 2 Medium, 2 Low) for review and splitting into subtasks.

### High

No concrete High-severity correctness defects met the verification bar.

### Medium

#### 1. Missing parent-directory fsyncs for newly created artifact directories before ref publication

- Locations: `internal/store/commit.go:399-403` and `internal/store/commit.go:457-478` (`(*Session).commitFiles`); called via `(*Session).CommitArtifacts` (`internal/store/artifacts.go:88-119`) and `saveArtifacts` (`internal/cli/command_artifacts.go:77-124`)
- Rationale: When committing artifacts (`options.artifactDirectory != ""`, e.g., `storage/TASK-1`), `(*Session).commitFiles` calls `metadataParents(store.Path, options.artifactDirectory, "artifact", &created)` (lines 399-403), which creates missing `storage/` and/or `storage/<ID>/` directories with `os.Mkdir` and appends them to `created`. Lines 458-478 then install each artifact with `batch.AtomicCreate(path, contents[name])` and call `batch.SyncDirectories()`. Because `batch.AtomicCreate` only records `filepath.Dir(path)` (`storage/<ID>`), the parent directories of newly created directories in `created` (`store.Path` and `storage/`) are never synced before `tx.Commit()` publishes `refs/heads/tasks` at line 484. Compare with `installArchiveMoves` (`internal/store/archive.go:321-337`), which explicitly appends `filepath.Dir(created[i])` from leaves up to root before syncing. On power loss or crash right after ref/index publication, newly created `storage/` or `storage/<ID>/` directory entries may be lost while `refs/heads/tasks` already references the committed artifacts, violating the crash-safety ordering in `docs/adrs/0010-crash-safety-and-batched-durability.md`.
- Recommended fix: Sync every newly created directory's parent (`filepath.Dir(created[i])` for `i := len(created) - 1; i >= 0; i--`) before calling `tx.Commit()` in `(*Session).commitFiles`, either by adding a directory-recording method on `state.Batch` (e.g., `batch.RecordDirectory(dir)`) so `batch.SyncDirectories()` deduplicates and flushes them in one pass, or by calling `state.SyncDirectory` on those parent directories immediately after `batch.SyncDirectories()`.

#### 2. Interactive `create`, `comment`, and `close` open the editor and discard the user's draft when worktree or task-lock preconditions fail

- Locations: `internal/cli/command_store.go:83-134` (`withTaskStore`) and `internal/cli/editor.go:70-128` (`editorBody`); callers: `command_create.go:34`, `command_comment.go:9`, `command_close.go:9`
- Rationale: `withTaskStore` invokes `editorBody` (lines 83-96) before checking that the repository has a working tree (`paths.WorkDir == ""` at lines 103-110), before calling `store.RequireLocalHistory` (lines 115-117), and before acquiring `require.taskLock` (lines 124-134). Inside `editorBody`, `openForEditor` only runs `store.MetadataSignatures`, `store.Begin`, and `session.Preview` -- all of which succeed in a bare repository and when a task's lifetime lock is already held by a running agent. As a result, (1) running `tasks create "Title"`, `tasks comment N`, or `tasks close N` interactively from a bare repository opens the editor, lets the user write a full draft, deletes the temporary draft directory via `defer os.RemoveAll(directory)` (`internal/cli/editor.go:103`), and then fails at `command_store.go:108-110` with `"run task commands from an implementation worktree"`, permanently losing the draft; and (2) running `tasks close N` interactively while task `N` is actively running (`command_close.go:9` sets `taskLock: true, body: true`) similarly opens the editor, deletes the draft on exit, and then fails at `command_store.go:129-131` with `"<ID> already has a running agent or task operation"`, permanently losing the closing note.
- Recommended fix: Move the read-only preconditions (`repository.Paths()` / `paths.WorkDir == ""`, `store.RequireLocalHistory`, and `store.MetadataSignatures`) before `if require.body` in `withTaskStore`. For commands with `require.taskLock && require.body && usesBodyEditor(a)` (i.e., interactive `tasks close`), check `lockHeld(taskLockPath(...))` before launching the editor (without holding the lock across the editor) and retain the draft file on post-editor failure just as `editTask` does (`internal/cli/editor.go:155-165`).

### Low

#### 3. Interactive `tasks edit NUMBER` skips the implementation-worktree check enforced by non-interactive `tasks edit` and other mutating commands

- Locations: `internal/cli/editor.go:130-150` (`editTask`) vs `internal/cli/command_edit.go:40-73` (`editTaskNonInteractive`)
- Rationale: Non-interactive `tasks edit NUMBER --title/--body/--body-file` (`command_edit.go:67-73`), `withTaskStore` (`command_store.go:103-110`), and `archiveByQuery` (`command_archive.go:139-141`) all reject running mutating commands from a bare repository (`paths.WorkDir == ""`) with `"run task commands from an implementation worktree"`. Interactive `tasks edit NUMBER` bypasses `withTaskStore` (`command_edit.go:40-41`) and calls `editTask`, which calls `openForEditor` and never checks `paths.WorkDir == ""`. Consequently, `tasks edit 1` opens the editor and commits from a bare repository while `tasks edit 1 --body ...` and `tasks edit 1 --title ...` reject the same repository.
- Recommended fix: Validate `paths.WorkDir != ""` at the start of `editTask` (or in `openForEditor` so all interactive editor entry points share the same precondition) and return `"run task commands from an implementation worktree"` when empty.

#### 4. `renderMarkdown` ignores context cancellation when `glow` is interrupted and prints raw Markdown

- Locations: `internal/cli/render.go:17-41` (`renderMarkdown`); caller: `internal/cli/command_show.go:42` (`tasks show`)
- Rationale: When `tasks show` renders interactively and `glow` is found on `PATH`, `renderMarkdown` invokes `exec.CommandContext(ctx, binary, "-")` (line 22). If `ctx` is cancelled (for example via SIGINT or SIGTERM) while `glow` is running, `command.Run()` returns an error, and the `else` branch (lines 30-40) does not check `ctx.Err()`. Instead, it prints `"tasks: glow failed (...); showing raw Markdown"` to `streams.Err`, writes the entire raw Markdown body to `streams.Out`, and returns `nil`, masking cancellation and producing unexpected output after interruption.
- Recommended fix: Check `if ctx.Err() != nil { return ctx.Err() }` inside the `command.Run()` error branch (`internal/cli/render.go:30`) before logging the fallback diagnostic or printing raw Markdown.

## Closed (2026-12-01T15:16:34Z)

Split all approved findings from this audit into focused tasks:

- TASKS-174: Sync parent directories of newly created artifact directories before publishing refs (Finding 1)
- TASKS-175: Check worktree, history, and task-lock preconditions before opening editors and retain drafts on failure (Findings 2 and 3)
- TASKS-176: Return ctx.Err() when glow is cancelled in renderMarkdown instead of printing raw Markdown (Finding 4)

Deferred or rejected findings: none.
