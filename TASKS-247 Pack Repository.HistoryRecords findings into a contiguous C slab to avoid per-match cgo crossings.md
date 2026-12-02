# TASKS-247: Pack Repository.HistoryRecords findings into a contiguous C slab to avoid per-match cgo crossings

Status: active

## Description

From `TASKS-227` (finding #5, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-238` fixes `history_next_record` bounds in `internal/git/history_lookup.go`.

In `(*Repository).HistoryRecords` (`internal/git/history_lookup.go:183,226-252`, called by `(*TaskHistory).fallbackParentBatch` at `internal/store/history.go:394` on dense commits), `C.history_find_records` performs the tree binary searches in one C call, but the Go `applyFindings` closure still iterates every matched entry making 4 cgo calls per match (`C.git_tree_entry_filemode_raw`, `C.git_tree_entry_name`, `C.GoString`, `C.git_tree_entry_id`) plus one heap string allocation per match. In CPU profiling of `BenchmarkTaskHistoryDenseBatched`, `HistoryRecords` accounted for 21.3% of total CPU and contributed heavily to 14,220 allocs/op.

## Fix Approach

- Follow the packed-slab pattern already used by `task_collect_tree_entries` (`internal/git/inspect.go:186-256`): update `history_find_records` and `history_find_result` in `internal/git/history_lookup.go` to store `mode`, `git_oid`, `name_offset`, and `name_len` directly in C and pack matched entry names into one contiguous C buffer with overflow-checked growth.
- Copy the name buffer once into Go via bounds-checked `copyNativeBytes` + `unsafe.String` and slice `TreeEntry.Name` with zero per-match cgo crossings and zero per-match string heap allocations.
- Keep `history_next_record`'s prefix bounds guard from `TASKS-238` intact and add/verify bounds tests for slab decoding.

## Verification

- Run `go test -race -count=1 ./internal/git ./internal/store -run 'Test.*History'`.
- Run `go test -bench 'BenchmarkTaskHistoryDense' -benchmem ./internal/store` before/after to verify CPU and allocation improvements.
- Run `bin/vet` and `bin/check-format`.
