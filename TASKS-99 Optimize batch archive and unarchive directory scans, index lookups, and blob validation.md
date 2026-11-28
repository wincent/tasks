# TASKS-99: Optimize batch archive and unarchive directory scans, index lookups, and blob validation

Status: blocked

## Description

Split from TASKS-81.

Archiving or unarchiving M tickets in a store with N tasks and I index entries (`tasks archive -q ...`, `tasks archive 1 2 ... M`, `tasks unarchive ...`) performs quadratic work across `internal/store/commit.go:175-189` (`checkSelected`), `internal/store/archive.go:90-102,176-224` (`MoveTasks`, `archiveMove.check`, `archiveMove.treeEdits`), `internal/store/artifacts.go:143-180` (`requireNewPaths`), `internal/store/archive_batch.go:47-64,82-125` (`PlanArchive`, `ArchiveTasks`), and `internal/store/task.go:165-197` (`Store.read`):

- `commitFiles` -> `checkSelected` -> `archiveMove.check` calls `store.requireNewPaths` per move, which reloads `.git/index` from disk via `IndexEntries()` and linearly scans all I entries on every move (even though `archiveMove.check` already caches `indexEntries`; the same O(K * I) scan also happens for K artifacts in `tasks store`).
- `MoveTasks`, `PlanArchive`, `ArchiveTasks`, and `archiveMove.check` each call `Store.Read` / `Store.ReadWorking` per ticket; each call does 2 `os.ReadDir` scans, 2 libgit2 tree reads (`Tree` + `TreeAt`), regex matching over every filename, and an `os.ReadFile`, causing O(M * N) scans repeated 2-3 times per batch.
- `archiveMove.treeEdits` calls `repo.WorktreeBlobID` twice per move, flushing the attribute cache (`git_attr_cache_flush`) 2 * M times.

## Steps

1. Pass already-loaded `indexEntries` into `requireNewPaths` (or validate all batch destination paths in one pass) and use `sort.Search` over the sorted index entries to check exact matches and path-prefix obstructions in O(log I) (also benefiting `tasks store` with K artifacts).
2. Build a single snapshot index of root and touched archive buckets per `MoveTasks`, `PlanArchive`, `ArchiveTasks`, and `checkSelected` pass so resolving M tickets is O(N + M) instead of O(M * N).
3. Batch `WorktreeBlobID` validation across moves in a batch under a single attribute-cache flush rather than flushing 2 * M times.
4. Preserve all conflict, obstruction, dirty-file, and safety validations; verify existing archive, artifact, and commit safety tests pass.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
