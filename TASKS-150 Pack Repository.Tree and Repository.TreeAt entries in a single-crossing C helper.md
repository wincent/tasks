# TASKS-150: Pack Repository.Tree and Repository.TreeAt entries in a single-crossing C helper

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 7).

### Problem

`treeEntries` (`internal/git/inspect.go:231-243`, backing `Repository.Tree` and `Repository.TreeAt` at lines 246-298) crosses cgo four times per tree entry (`git_tree_entry_byindex`, `git_tree_entry_name`, `git_tree_entry_id`, `git_tree_entry_filemode_raw`) and performs a separate `C.GoString` heap allocation per entry. `Tree` and `TreeAt` back `Store.entries` (`internal/store/task.go:795-797`), used by `Store.CommittedTopics`, prospective `Store.Scan`, `Store.ScanArchiveCandidates`, `TaskHistory.record`, and `ticketSnapshot.dir`.

### Fix Approach

- Following ADR-0012's `task_history_paths` pattern (`internal/git/history_paths.go:715-726`), implement a focused C helper that collects all entries of a `*C.git_tree` in one cgo crossing into a contiguous struct array plus one NUL-delimited name slab.
- Copy the name slab once via `copyNativeBytes` into a single Go `string` and slice entry names from it, returning the exact same `[]TreeEntry` values and error semantics.
- Verify with both `-race` and `GOEXPERIMENT=cgocheck2` per ADR-0012.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Tree|Test.*Inspect'`
- `go test -race ./internal/store`
