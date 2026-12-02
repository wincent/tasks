# TASKS-183: Batch clean-filter validation and blob writes in commitFiles via WriteWorktreeBlobs

Status: active

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 8).

### Problem

For non-move/non-rename metadata commits (notably `tasks store NUMBER file1 ... fileK`), `Session.commitFiles` (`internal/store/commit.go:221, 285-291`) first calls `store.Repository.ValidateWorktreeContents(contents)` (`internal/git/operation_safety.go:319-341`) -- refreshing config, validating the index, flushing attributes, and running clean filters over all `K` files before discarding the cleaned buffers -- and then loops calling `store.Repository.WriteWorktreeBlob(name, contents[name])` (`operation_safety.go:394-410`) per file. Each iteration repeats `r.call` (full config witness validation), flushes libgit2's attribute cache (`git_attr_cache_flush`), and re-runs encoding and clean filters over the same bytes.

### Fix Approach

- Add a batched `Repository.WriteWorktreeBlobs(contents map[string][]byte) (map[string]ID, error)` method in `internal/git/operation_safety.go` (analogous to `WorktreeBlobIDs` at line 423) that validates and cleans all `K` inputs under a single `r.call`, single index validation, and single `git_attr_cache_flush`, writing blobs to the ODB only after all `K` inputs pass validation and cleaning (preserving the no-orphan-blobs-on-error invariant).
- Use `WriteWorktreeBlobs` in `Session.commitFiles` (`internal/store/commit.go:221, 285-291`) for non-move/non-rename commits, eliminating the separate `ValidateWorktreeContents` + per-file `WriteWorktreeBlob` loop while keeping validation before any worktree/index mutations.
- Add tests confirming single-apply config refresh (`internal/git/config_cache_optimization_test.go`) and no orphan blobs on multi-file filter/encoding failure.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*WorktreeBlob|Test.*ValidateWorktree|TestValidateIndexSingleApply'`
- `go test -race ./internal/store ./internal/cli -run 'Test.*Commit|Test.*Artifact|Test.*Store|Test.*Filter'`
