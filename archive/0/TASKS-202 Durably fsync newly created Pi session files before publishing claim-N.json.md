# TASKS-202: Durably fsync newly created Pi session files before publishing claim-N.json

Status: merged

## Description

In `internal/cli/task_session.go:314-320` (`prepareSession`), newly created `.jsonl` session files are opened with `os.OpenFile(..., O_WRONLY|O_CREATE|O_EXCL, 0600)`, written via `json.NewEncoder(f).Encode(...)`, and closed without calling `state.SyncFile` or `state.SyncDirectory`. Immediately afterward, `runLaunchTask` (`internal/cli/launch.go:196,223`) calls `writeTaskSession`, which durably publishes `claim-N.json` and `checkout-<hash>.json` pointing to `record.SessionFile` via `state.Batch`.

This violates ADR-0010: on a crash or power loss before the OS flushes the `.jsonl` data blocks, `claim-N.json` can durably reference a 0-byte or truncated `.jsonl` file, causing subsequent `tasks run` / `tasks pi` calls to fail permanently with `open saved Pi session: EOF` (because `prepareSession` line 285 only recreates on `os.ErrNotExist`).

## Fix Approach

- In `prepareSession` (`internal/cli/task_session.go:314-320`), marshal the JSONL session header line into a buffer and install `record.SessionFile` durably via `state.Batch.AtomicCreate` followed by `batch.SyncDirectories()` (or call `state.SyncFile(f)` before closing and `state.SyncDirectory(path)` before returning).
- Add unit tests in `internal/cli/` verifying that `prepareSession` creates a valid `.jsonl` header atomically with `0600` permissions and respects `DisableSyncForTesting()`.

## Verification

- Run `go test -race ./internal/cli -run 'Test.*Session|Test.*Launch'` and `go test -race ./internal/state`.
- Run `bin/vet` and `bin/check-format`.
