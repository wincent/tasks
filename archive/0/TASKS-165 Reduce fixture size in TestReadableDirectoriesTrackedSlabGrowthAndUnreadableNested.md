# TASKS-165: Reduce fixture size in TestReadableDirectoriesTrackedSlabGrowthAndUnreadableNested

Status: merged

## Description

Follow-up from the final review sweep of audit commits `2925cfa..7b1506e` (TASKS-147).

### Problem

`TestReadableDirectoriesTrackedSlabGrowthAndUnreadableNested` (`internal/git/inspect_test.go:2204-2305`) was measured at `0.89s` in isolated `internal/git` runs, making it the slowest parallel test in `internal/git` (nearly 3x slower than the next slowest parallel test at `0.33s`). It uses `const groups = 40` to materialize 120 directories and 162 files on disk via `checkoutInitial` and runs 4 full `Status` / `StatusAndIndexAudit` scans across them, even though `task_tracked_dirs_grow` triggers at `count >= 32` (`cap = 64 -> 128`) and the initial `1024`-byte slab realloc triggers well before 40 groups.

### Fix Approach

- Reduce `groups` in `TestReadableDirectoriesTrackedSlabGrowthAndUnreadableNested` (`internal/git/inspect_test.go:2216`) from `40` to `14` (42 unique tracked directories, still exceeding the 32-entry hash-table growth threshold) and use slightly longer directory names (for example `tracked-directory-prefix-%02d` / `subdir-a-%02d`) so total packed directory bytes still exceed the `1024`-byte slab growth threshold while cutting filesystem setup and scan I/O by ~65%.
- Preserve all assertions covering hash-table growth, slab realloc, `last_dir` fast path, ignored untracked unreadable directory handling, and unreadable tracked directory detection near the end of the grown slab.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race -v -count=1 ./internal/git -run 'TestReadableDirectoriesTrackedSlabGrowthAndUnreadableNested'`
