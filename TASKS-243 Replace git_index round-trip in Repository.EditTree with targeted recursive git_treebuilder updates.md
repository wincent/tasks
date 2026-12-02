# TASKS-243: Replace git_index round-trip in Repository.EditTree with targeted recursive git_treebuilder updates

Status: merged

## Description

From `TASKS-227` (finding #1, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Depends on `TASKS-239` if modifying `internal/git/index.go` sequentially.

`(*Repository).EditTree` (`internal/git/index.go:496`), called on every metadata commit from `(*Session).commitFiles` (`internal/store/commit.go:397`), loads the entire recursive base commit tree into an in-memory index via `C.git_index_read_tree`, mutates entries, and calls `C.git_index_write_tree_to`. Because index mutation invalidates libgit2's tree cache, `git_index_write_tree_to` probes ODB existence across every entry in the entire `tasks` tree (all active tickets, `archive/*` buckets, and `storage/*` artifact directories) and reconstructs/writes every subtree. In CPU profiling of `BenchmarkTaskHistoryScaleBatched` (3,000 entries), 240 single-file `EditTree` calls consumed 64.20s CPU (~267 ms/call, 98.7% inside `C.git_index_write_tree_to`).

## Fix Approach

- Replace the in-memory `git_index` round-trip in `(*Repository).EditTree` (`internal/git/index.go:496`) with targeted recursive `git_treebuilder` updates (`git_treebuilder_new(&builder, repo, existingTree)`) walking only the path prefixes touched by `edits`.
- Upfront validate `literalPath`, duplicate paths, file-vs-directory conflicts among `edits`, valid Git filemodes, and `git_object_lookup` for only the edited non-gitlink OIDs (preserving existing fail-closed error behavior).
- Rebuild only modified directories bottom-up, removing any directory whose `git_treebuilder` becomes empty and retaining untouched sibling subtree OIDs without reading or ODB-probing them.
- Preserve zero new dependencies (`docs/adrs/0005-minimize-dependency-footprint.md`) and ADR-0012 discipline.
- Add or expand unit tests in `internal/git/index_test.go` covering nested additions, overwrites, deletions, empty-directory pruning, file-vs-directory conflict errors, invalid modes, missing OIDs, and a benchmark demonstrating O(touched depth) scaling on large trees.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*EditTree|Test.*Tree'`.
- Run `go test -race -count=1 ./internal/store -run 'Test.*Commit|Test.*Archive|Test.*Rename'`.
- Run a before/after benchmark on `EditTree` / `BenchmarkTaskHistoryScaleBatched` and verify with `bin/vet` and `bin/check-format`.
