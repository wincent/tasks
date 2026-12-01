# TASKS-174: Sync parent directories of newly created artifact directories before publishing refs

Status: blocked

## Description

Split from TASKS-169 (Correctness bugs audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Finding 1).

### Problem

When committing retained task artifacts (`options.artifactDirectory != ""`, such as `storage/TASK-1`), `(*Session).commitFiles` (`internal/store/commit.go:399-403`) calls `metadataParents(store.Path, options.artifactDirectory, "artifact", &created)`, which creates missing `storage/` and/or `storage/<ID>/` directories with `os.Mkdir` and records them in `created`. Lines 457-478 then install each artifact with `batch.AtomicCreate(path, contents[name])` and call `batch.SyncDirectories()`.

Because `batch.AtomicCreate` records only `filepath.Dir(path)` (`storage/<ID>`), the parent directories of newly created directories in `created` (`store.Path` and `storage/`) are never synced before `tx.Commit()` publishes `refs/heads/tasks` at line 484. Compare with `installArchiveMoves` (`internal/store/archive.go:321-337`), which explicitly syncs `filepath.Dir(created[i])` from leaves up to root. On power loss right after publication, newly created `storage/` or `storage/<ID>/` directory entries could be lost while `refs/heads/tasks` already references the committed artifacts (violating ADR-0010).

### Fix Approach

- In `(*Session).commitFiles` (`internal/store/commit.go:457-478`), record or sync `filepath.Dir(created[i])` for `i := len(created) - 1; i >= 0; i--` before `tx.Commit()` publishes `refs/heads/tasks` (for example, by adding a `batch.RecordDirectory(dir string)` helper on `state.Batch` so `batch.SyncDirectories()` deduplicates and flushes them in one pass, or syncing them immediately after `batch.SyncDirectories()`).
- Add a regression test in `internal/store/commit_test.go` (analogous to `internal/store/archive_test.go:84-95`) verifying that committing artifacts syncs `storage/<ID>`, `storage`, and `store.Path` when `storage/` and `storage/<ID>/` are newly created.

### Verification

- `go test -race ./internal/state ./internal/store -run 'Test.*Artifact|Test.*Commit|Test.*Sync|Test.*Batch'`
