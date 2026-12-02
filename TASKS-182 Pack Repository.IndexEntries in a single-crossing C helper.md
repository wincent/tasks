# TASKS-182: Pack Repository.IndexEntries in a single-crossing C helper

Status: merged

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 7).

### Problem

`Repository.IndexEntries` (`internal/git/index.go:241-266`, using `indexEntryFromNative` at lines 144-154) is called on every `tasks create` (`internal/store/number.go:65`) and every `tasks archive`, `tasks unarchive`, `tasks edit --title` rename, and `tasks store` (`internal/store/artifacts.go:159`). Unlike `Tree` and `TreeAt` (which pack entries in C via `task_collect_tree_entries` in `internal/git/inspect.go:213-275` per ADR-0012), `IndexEntries` loops in Go across all `N` entries, issuing two cgo crossings (`git_index_get_byindex`, `git_index_entry_stage`) and one `C.GoString` heap allocation per entry.

### Fix Approach

- Add a single-crossing C helper `task_collect_index_entries` in `internal/git/index.go` (mirroring `task_collect_tree_entries` in `internal/git/inspect.go`) that packs fixed-size index entry metadata (`name_offset`, `name_len`, `id`, `mode`, `stage`, `flags`, `flags_extended`) and a contiguous NUL-delimited path string slab.
- Copy the path slab once via `copyNativeBytes`, slice Go path strings from the single slab, and preserve exact `[]IndexEntry` values, bounds checks, and OOM error handling.
- Verify with both `-race` and `GOEXPERIMENT=cgocheck2` per ADR-0012.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Index'`
- `go test -race ./internal/store`
