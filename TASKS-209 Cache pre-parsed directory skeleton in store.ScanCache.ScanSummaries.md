# TASKS-209: Cache pre-parsed directory skeleton in store.ScanCache.ScanSummaries

Status: active

## Description

In `internal/store/task.go:850-1055` (`(*Store).scanEntries`, `(*ScanCache).ScanSummaries`), called on every `tasks status --watch` poll tick (`internal/cli/status_watch.go:356` -- 4 Hz when active/blocked, 1 Hz when idle), a settled directory-cache hit avoids `ReadDir` by reusing `c.dirEntries`, but still invokes `store.scanEntries` over every unarchived ticket on every tick.

This repeats `filepath.Base`, `filepath.Join`, `store.Prefix.ID(n)`, `ticketName.FindStringSubmatch`, number parsing, `inTicketLocation`, `validFilenameTitle`, allocating three maps (`seenFiles`, `seen`, `duplicates`) and a `tasks` slice, and `sort.Slice` even when the directory listing has not changed.

## Fix Approach

- Alongside `c.dirEntries` in `ScanCache` (`internal/store/task.go`), cache the pre-parsed, pre-sorted directory skeleton: valid ticket slots with precomputed `number`, `path`, `id`, `base`, and `entry`, plus any static filename or duplicate-ticket errors discovered when scanning the directory.
- On a settled directory-cache hit in `ScanSummaries`, iterate only the cached ticket slots, `os.Lstat` each `path` to validate `c.files[name]` (`SameVersion` + `VersionSettled`), re-read only changed/unsettled files, and assemble the summaries without re-parsing filenames, rebuilding duplicate maps, or re-sorting.
- Ensure invalidation on `curDir` mismatch, unsettled `dirInfo`, or changed `Prefix`/`Path` clears both `c.dirEntries` and the cached skeleton cleanly.
- Extend `internal/store/watch_cache_test.go` to verify parity on cache hits, duplicate/invalid filenames, file edits, additions, and deletions.

## Verification

- Run `go test -race ./internal/store -run 'Test.*Scan|Test.*Watch'` and `go test -race ./internal/cli -run 'Test.*Watch'`.
- Run `bin/vet` and `bin/check-format`.
