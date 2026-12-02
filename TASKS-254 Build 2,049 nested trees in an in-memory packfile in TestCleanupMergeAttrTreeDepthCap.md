# TASKS-254: Build 2,049 nested trees in an in-memory packfile in TestCleanupMergeAttrTreeDepthCap

Status: merged

## Description

From `TASKS-230` (finding #2, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

`TestCleanupMergeAttrTreeDepthCap/default-depth-cap-fails-closed` (`internal/git/merge_preflight_quarantine_test.go:835-852,959-981`) calls `writeNestedTree(t, repo, 2049, "updated\n")`, performing 2,050 `repo.WriteTree` cgo calls that create 2,050 separate loose object files on disk followed by 2,050 `unlinkat` syscalls during `t.TempDir()` cleanup. Measured on macOS arm64, this single subtest accounts for 1.71s (28%) of `internal/git`'s 6.14s solo wall time (and 8.27s under full-suite load), while the other three subtests complete together in 0.10s.

## Fix Approach

- Extract an in-memory raw-object slice pack writer helper from `mergePreflightPack` in `internal/git/merge_preflight_pack_test.go:21-134` (zero new dependencies, preserving `docs/adrs/0005-minimize-dependency-footprint.md` and `docs/adrs/0011-test-suite-architecture-and-isolation.md`).
- In `TestCleanupMergeAttrTreeDepthCap/default-depth-cap-fails-closed` (`internal/git/merge_preflight_quarantine_test.go:959-981`), build the leaf blob and 2,049 nested 33-byte tree objects in memory and write them into a single packfile + v2 `.idx` file instead of 2,050 loose object files.
- Keep full end-to-end verification that `BranchMergeWouldKeepTree` hits the real 2,048 depth cap (`TASK_MAX_MERGE_ATTR_TREE_DEPTH`) and exercises C heap-stack growth.

## Verification

- Run `go test -race -count=1 -v ./internal/git -run '^TestCleanupMergeAttrTreeDepthCap$'`.
- Measure solo `go test -count=1 ./internal/git` timing before/after and confirm `bin/vet` and `bin/check-format`.
