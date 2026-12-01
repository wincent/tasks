# TASKS-142: Require state.VersionSettled for file entries in store.ScanCache.ScanSummaries

Status: active

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 4).

### Problem

`ScanCache.ScanSummaries` (`internal/store/task.go:680-776`) guards cached directory listings against coarse filesystem clock ticks (racy stat) using `state.VersionSettled(curDir, capturedAt)` and `state.VersionSettled(dirInfo, capturedAt)` (lines 716 and 731). However, per-file caching at lines 743-747 and 765-770 checks only `state.SameVersion(prev.info, curInfo)` without requiring `state.VersionSettled`.

Because valid task statuses include equal-length pairs (`"open"` vs `"done"`, 4 bytes; `"active"` vs `"closed"`, 6 bytes), an in-place edit within the same coarse filesystem clock tick preserves `(dev, ino, size, mtime, ctime)` and can leave `tasks status --watch` reporting a stale status permanently until another modification occurs. `TestScanCacheRacyStatGuard` (`internal/store/watch_cache_test.go:325-476`) currently tests only directory-level racy-stat protection.

### Fix Approach

- Guard both reuse (lines 743-747) and caching (lines 765-770) of `c.files[entry.name]` in `ScanCache.ScanSummaries` (`internal/store/task.go`) with `state.VersionSettled(curInfo, capturedAt)` and `state.VersionSettled(info, capturedAt)`, matching the directory-entry cache discipline.
- Add a file-level racy-stat regression test in `internal/store/watch_cache_test.go` verifying that an unsettled file is re-read on the next scan (catching same-size in-place status edits) and is cached once settled.

### Verification

- `go test -race ./internal/store -run 'TestScanCache'`
