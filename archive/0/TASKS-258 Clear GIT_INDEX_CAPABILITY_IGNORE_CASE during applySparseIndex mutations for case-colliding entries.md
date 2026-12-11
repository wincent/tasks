# TASKS-258: Clear GIT_INDEX_CAPABILITY_IGNORE_CASE during applySparseIndex mutations for case-colliding entries

Status: merged

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Medium severity).

In `internal/git/sparse.go`, `task_sparse_remove` (`internal/git/sparse.go:89`) checks entry presence with case-insensitive `git_index_get_bypath(index, path, 0)` (rather than `task_index_get_exact`) and removes via case-insensitive `git_index_remove_bypath(index, path)`, while `task_sparse_update` (`internal/git/sparse.go:73`) calls `git_index_add(index, &entry)` while `GIT_INDEX_CAPABILITY_IGNORE_CASE` remains enabled on `current`.

When `current` contains two stage-0 entries differing only by case (which legitimately coexist in sparse-omitted directories even on case-insensitive macOS APFS, or anywhere on a case-sensitive filesystem with `core.ignoreCase = true`), deleting `omit/foo.txt` while keeping `omit/Foo.txt` unchanged causes `git_index_get_bypath` to return `omit/Foo.txt`, fail `strcmp(e->path, path) != 0`, and silently leave `omit/foo.txt` in the index; conversely, deleting `omit/Foo.txt` or updating `omit/foo.txt` invokes case-insensitive `git_index_remove_bypath` / `git_index_add` against the wrong or both case variants.

## Fix Approach

- In `applySparseIndex` (`internal/git/sparse.go:1071-1097`), temporarily clear `GIT_INDEX_CAPABILITY_IGNORE_CASE` on `current` via `git_index_set_caps` (saving and restoring original capabilities via `defer` before returning or writing) across the deletion and update loops, and ensure `task_sparse_remove` checks exact-case presence via `task_index_get_exact`.
- Preserve exact behavior for ordinary single-entry case-only renames (`foo.txt` -> `Foo.txt` and `Foo.txt` -> `foo.txt`) and case-sensitive repositories.
- Add regression tests in `internal/git/sparse_test.go` and `internal/git/merge_test.go` covering coexisting sparse-omitted stage-0 entries differing only by case (`omit/foo.txt` and `omit/Foo.txt`) under `core.ignoreCase = true` when deleting one casing, updating one casing, or modifying both.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Sparse|Test.*Merge|Test.*Case'`.
- Run `GOEXPERIMENT=cgocheck2 go test -count=1 ./internal/git -run 'Test.*Sparse|Test.*Merge'`.
- Run `bin/vet` and `bin/check-format`.
