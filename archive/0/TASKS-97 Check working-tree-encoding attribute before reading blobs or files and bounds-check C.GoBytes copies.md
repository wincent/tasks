# TASKS-97: Check working-tree-encoding attribute before reading blobs or files and bounds-check C.GoBytes copies

Status: merged

## Description

Split from TASKS-81 (unconditional ODB blob and worktree file reads in `working-tree-encoding` preflight) and TASKS-83 (unchecked 64-bit-to-`C.int` casts in `C.GoBytes`).

First, on every `AddWorktree` and `AddDetachedWorktree` (`tasks run`, `go`, `pi`, `init`, non-FF `merge`), `preflightWorktree` (`internal/git/worktree_config.go:46-65`) calls `validateIndexContent` (`internal/git/operation_safety.go:281-304`). `validateIndexContent` scans the entire index, decompresses every matching blob via `C.git_blob_lookup`, copies it into Go memory via `C.GoBytes`, and calls `validateEncodingContent` -> `C.task_encoding_validate` (`internal/git/encoding.go:92-139,371-393`), which immediately returns `GIT_PASSTHROUGH` when `working-tree-encoding` is unspecified or `UTF-8`. Similarly, `validateWorktreeContentWithValidation` (`internal/git/operation_safety.go:241-279`) calls `os.ReadFile` and buffers all selected worktree files in memory before checking `working-tree-encoding`.

Second, unlike `Repository.Blob` (`internal/git/inspect.go:293-297`), four sites cast 64-bit `git_object_size_t` / `size_t` values directly to 32-bit signed `C.int` for `C.GoBytes`: `internal/git/operation_safety.go:296` (`validateIndexContent`), `internal/git/sparse.go:255` (`sparseCheckClean`), and `internal/git/commit_signing.go:62,107-108` (`CommitBuffer`, `ExtractCommitSignature`), risking panics at >= 2 GiB and silent truncation at >= 4 GiB.

## Steps

1. Extract a shared bounds-checked native byte-copy helper in `internal/git/` (checking against `math.MaxInt` and copying via `unsafe.Slice`, matching `internal/git/inspect.go:293-297`) and replace unchecked `C.GoBytes` calls in `sparse.go:255` and `commit_signing.go:62,107-108` (and any remaining `operation_safety.go` sites).
2. In `validateIndexContent` (`internal/git/operation_safety.go:281-304`), look up `paths` directly via `C.git_index_get_bypath` instead of scanning the full index, check `git_attr_get(..., "working-tree-encoding")` (still validating invalid boolean/empty assignments via `task_encoding_payload_new`) before calling `git_blob_lookup`, and pass `C.git_blob_rawcontent(blob)` directly to `C.task_encoding_validate` in C without copying blobs onto the Go heap.
3. In `validateWorktreeContentWithValidation` (`internal/git/operation_safety.go:241-279`), check `working-tree-encoding` before reading worktree file bytes (while preserving `os.Lstat` regular-file filtering and `validateOperationPaths`), avoiding buffering files that do not require encoding validation.
4. Verify existing encoding and operation-safety tests still pass (including invalid `working-tree-encoding` attribute assignments and non-UTF-8 files) and add a test/benchmark demonstrating skipped blob/file reads when no encoding attribute is set.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
