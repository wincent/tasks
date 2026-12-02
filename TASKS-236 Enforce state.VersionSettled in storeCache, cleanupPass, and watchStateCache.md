# TASKS-236: Enforce state.VersionSettled in storeCache, cleanupPass, and watchStateCache

Status: active

## Description

From `TASKS-229` (finding #3, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Elsewhere in the codebase (`internal/git/index_format.go:44-71`, `internal/store/task.go:1181-1262`, `internal/cli/status_watch.go:249-255`), `state.SameVersion` caches are paired with `state.VersionSettled(info, capturedAt)` (`RacyStatMargin = 100ms`) so same-tick updates cannot preserve `(dev, ino, size, mtime, ctime)` and yield stale cache hits. Three stat-based caches omit `state.VersionSettled`:

1. `(*storeCache).reusableStore` (`internal/store/session.go:261-306`): caches `o.refState` (`config`, `HEAD`, `refs/heads/tasks`, `refs/heads/<target>`, `packed-refs`) without checking `state.VersionSettled`. Loose Git ref files always have identical 41-byte size, so rapid same-tick ref updates can cause `store.Inspector` (`tasks status --watch`, `tasks cleanup --apply`) and `store.Session` to skip `Head()`, `targetBranchAt()`, and `checkHistoryIndependence()`.
2. `(*cleanupPass).freshCheckouts` (`internal/cli/command_cleanup.go:255-366`): caches `headInfo` for primary and linked worktree `HEAD` files and accepts `state.SameVersion(cached.headInfo, curHead)` without checking `state.VersionSettled`, weakening ADR-0009's fresh-state verification during destructive `tasks cleanup --apply` on same-tick equal-length `HEAD` updates.
3. `(*watchStateCache).readClaim` (`internal/cli/status_watch.go:264-279`): directly below `readActivity()` (which enforces `state.VersionSettled`), `readClaim()` caches `claim-<N>.json` unconditionally on `info != nil` and reuses it solely on `state.SameVersion(prev.info, curInfo)`.

## Fix Approach

- Capture `capturedAt := time.Now()` (or injectable clock where existing tests control time) in `storeCache.reusableStore()` (`internal/store/session.go`), `cleanupPass.cachePrimary()` / `freshCheckouts()` (`internal/cli/command_cleanup.go`), and `watchStateCache.readClaim()` (`internal/cli/status_watch.go`).
- Require `state.VersionSettled(info, capturedAt)` on every non-nil `os.FileInfo` both before storing an entry in the cache and before accepting a `state.SameVersion` cache hit, matching `ScanCache`, `indexFormatCache`, and `watchStateCache.readActivity`.
- Add targeted unit tests in `internal/store/watch_cache_test.go` and `internal/cli/` verifying that unsettled (within `RacyStatMargin`) stat entries are not served from cache while settled entries still hit.

## Verification

- Run `go test -race -count=1 ./internal/store -run 'Test.*Cache|Test.*Session|Test.*Inspector'`.
- Run `go test -race -count=1 ./internal/cli -run 'Test.*Cleanup|Test.*Watch|Test.*Status'`.
- Run `bin/vet` and `bin/check-format`.
