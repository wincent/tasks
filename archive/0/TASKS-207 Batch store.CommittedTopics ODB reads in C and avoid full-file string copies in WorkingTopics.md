# TASKS-207: Batch store.CommittedTopics ODB reads in C and avoid full-file string copies in WorkingTopics

Status: merged

## Description

`(*Store).CommittedTopics` (`internal/store/topics.go:32-65`) runs via `RecordedTopics()` on every `tasks merge` auto-cleanup (`internal/cli/merge.go:167`), every `tasks cleanup` preview with merged candidates (`internal/cli/command_cleanup.go:593-610`), and once per `head.ID` during `tasks cleanup --apply`.

For every active and archived ticket across the root tree and all `archive/<bucket>` subtrees, `CommittedTopics` currently performs a separate cgo `store.Repository.Blob(entry.tree.ID)` call (mutex + OS thread lock + `git_blob_lookup` + full `[]byte` copy) and then runs `Topic(string(content))` (`internal/store/task.go:332-339`), allocating a second full-file copy just to inspect the preamble. Similarly, `(*Store).workingTopics` (`internal/store/topics.go:172`) converts entire file contents to `string` before calling `Topic`.

## Fix Approach

- Following ADR-0012's batched C helper pattern (`task_history_paths`, `HistoryRecords`, `task_preflight_index`), add a single-crossing C ODB topic scanner in `internal/git` that iterates the requested ticket blob OIDs via `git_odb_read`, validates UTF-8 (`task_encoding_valid_utf8`), scans for `<<<<<<<`, and checks the preamble before `\n## ` for `Topic:`.
- Copy bytes back to Go only for tickets containing `Topic:`, `<<<<<<<`, or invalid UTF-8 (via bounds-checked `copyNativeBytes`) so Go executes the exact existing fail-closed `Topic`/`hasMergeConflict` validation and error messages without copying tickets that have no `Topic:` header.
- Add `TopicBytes([]byte)` alongside `Topic(string)` in `internal/store/task.go` and use it in `workingTopics` (`internal/store/topics.go:172`) to avoid full-file `[]byte` -> `string` copies.
- Add unit tests and benchmarks in `internal/git/` and `internal/store/topics_test.go` verifying exact parity for valid topics, invalid UTF-8, merge conflict markers, missing/duplicate `Topic:` headers, and archived tickets.

## Verification

- Run `go test -race ./internal/git ./internal/store -run 'Test.*Topic|Test.*Blob'` and `go test ./internal/cli -run 'Test.*Cleanup|Test.*Merge'`.
- Run `bin/vet` and `bin/check-format`.
