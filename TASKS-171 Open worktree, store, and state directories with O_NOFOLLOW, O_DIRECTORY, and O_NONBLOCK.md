# TASKS-171: Open worktree, store, and state directories with O_NOFOLLOW, O_DIRECTORY, and O_NONBLOCK

Status: active

## Description

Split from TASKS-168 (Security audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Finding 1).

### Problem

Several directory-scanning and state paths validate directory type with `os.Lstat` or `ReadDir` and then open the path via plain `os.Open`, leaving `Lstat`-to-`Open` symlink and FIFO TOCTOU windows against concurrent local processes (contrary to ADR-0008):

- `readableDirectories` (`internal/git/inspect.go:936`), `checkDirectoryReadable` (`internal/git/inspect.go:982`), and `readDirectoryChecked` (`internal/git/inspect.go:999`, called from `readablePathDirectories` at line 1075) open worktree subdirectories with `os.ReadDir` / `os.Open`.
- `Store.readFilesystemEntriesInfo` (`internal/store/task.go:928`) opens `archive` / `archive/<bucket>` with plain `os.Open` after `metadataParents`.
- `readActivityStateInfo` (`internal/cli/status.go:36`) opens `.git/tasks` with plain `os.Open`.
- `SyncDirectory` (`internal/state/files.go:141`) opens `path` with plain `os.Open` before checking `info.IsDir()`, allowing a FIFO to block before the type check runs.
- `openLock` (`internal/state/lock.go:27`) passes `syscall.O_NOFOLLOW` but omits `syscall.O_NONBLOCK`, unlike `openRegularInfo` (`internal/state/regular.go:23`) and `probeLock` (`internal/state/probe.go:58`).

### Fix Approach

- Introduce a single-open directory helper using `os.OpenFile(path, os.O_RDONLY|syscall.O_DIRECTORY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)` (matching `dirHasExactEntry` at `internal/git/inspect.go:444` plus `O_NOFOLLOW`) and use it for child worktree subdirectories in `readableDirectories`, `checkDirectoryReadable`, and `readDirectoryChecked`, for `Store.readFilesystemEntriesInfo` (when `dir != ""` or on child directories), and for `readActivityStateInfo`.
- For top-level roots that may traverse symlinks in parent components (`root` in `readableDirectories`/`readablePathDirectories` and `SyncDirectory`), use `os.O_RDONLY | syscall.O_DIRECTORY | syscall.O_NONBLOCK` so FIFOs and non-directories fail immediately without blocking while preserving legitimate symlinked root paths.
- Add `syscall.O_NONBLOCK` to `openLock` in `internal/state/lock.go:27`.
- Add regression tests in `internal/state/state_test.go`, `internal/git/inspect_test.go`, and `internal/store` covering FIFOs and symlinks at directory/lock paths without blocking.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/state ./internal/git ./internal/store ./internal/cli -run 'Test.*Sync|Test.*Lock|Test.*Readable|Test.*Status|Test.*Scan|Test.*Activity'`
