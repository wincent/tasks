# TASKS-124: Guard watch directory caches against coarse-timestamp racy-stat staleness

Status: active

## Description

## Description

`watchStateCache.readActivity` (`internal/cli/status_watch.go`) and `ScanCache.ScanSummaries` (`internal/store/task.go`) cache directory listings across `tasks status --watch` ticks using `state.SameVersion(prevDirInfo, curDirInfo)`, which compares `(dev, ino, size, mtime, ctime)`.

Unlike regular files updated via `AtomicWrite` (which replace the inode), adding, removing, or renaming entries inside a directory keeps the same directory inode, and on Linux (`ext4`/`xfs`, and `tmpfs` across a `rename`) it commonly leaves `st_size` unchanged as well. Because Linux filesystem timestamps use `CLOCK_REALTIME_COARSE` (~4ms granularity on `CONFIG_HZ=250` kernels), a directory read right after a temp file is created and before it is renamed to `claim-N.json` (or between `task-N.lock` and `run-N.lock` creation) within the same coarse clock tick can cache a `dirInfo` whose `(dev, ino, size, mtime, ctime)` matches the post-mutation directory, causing `tasks status --watch` to miss the new file indefinitely until an unrelated directory modification occurs in a later tick.

Additionally, `ScanCache.ScanSummaries` calls `os.Lstat(store.Path)` before `store.entries("", git.ID{})` and caches that `curDir` without verifying the opened directory's `fstat` matches (unlike `readActivityStateInfo` in `internal/cli/status.go`).

## Requirements

- Apply a "racy clean" guard when caching directory `FileInfo` in both `watchStateCache.readActivity` (`internal/cli/status_watch.go`) and `ScanCache.ScanSummaries` (`internal/store/task.go`): only retain/trust a cached directory `FileInfo` once its timestamps (`ModTime()` and `Ctime`) are strictly older than the capture timestamp by a safe margin (for example, at least 50ms-1s, well above Linux coarse-clock granularity while ensuring an idle directory becomes cacheable on the very next watch tick with zero steady-state overhead).
- In `ScanCache.ScanSummaries` (`internal/store/task.go`), capture the opened directory's `FileInfo` when listing `store.Path` and only cache it when it matches the `os.Lstat` identity/version (matching the pattern used by `readActivityStateInfo` and `watchStateCache.readActivity`).
- Preserve all fail-closed symlink/non-directory checks and steady-state zero-readdir caching once a directory's timestamps are outside the racy window.

## Verification

- Add unit tests in `internal/store/watch_cache_test.go` and `internal/cli/command_status_watch_test.go` verifying that freshly modified directories within the racy window are not prematurely trusted as cacheable, while directories outside the window still hit the zero-readdir steady-state cache.
- Run `go test -race ./internal/store ./internal/cli`, `bin/vet`, and `bin/check-format`.
