# TASKS-257: Add gittest.PackRefs to replace routine git pack-refs subprocesses in tests

Status: merged

## Description

From `TASKS-230` (finding #7, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

`docs/adrs/0011-test-suite-architecture-and-isolation.md` reserves `testutil.RunGit` for genuine Git CLI interoperability fixtures and verification oracles. Two tests still spawn `git pack-refs --all` solely for routine fixture setup rather than testing Git CLI `pack-refs` behavior:

- `internal/cli/cleanup_branches_test.go:29` (`TestCleanupBranchesDefaultsToLocalMainWithoutTaskRecords`)
- `internal/store/watch_cache_test.go:91` (`TestInspectorRefWitnessCacheAndInvalidation`)

Elsewhere in the suite (`internal/cli/topic_test.go:674`, `internal/git/native_test.go:472`, `internal/git/inspect_test.go:337,495`), `packed-refs` fixtures are already written directly in-process.

## Fix Approach

- Add a small `PackRefs(t testing.TB, repo *git.Repository)` helper in `internal/gittest/gittest.go` that reads direct loose refs under `refs/heads/` and `refs/remotes/`, writes sorted entries (plus `# pack-refs with: peeled fully-peeled sorted\n`) to `<commondir>/packed-refs`, and removes the loose ref files (preserving existing packed refs if any and keeping symbolic refs untouched).
- Add a unit test in `internal/gittest/gittest_test.go` verifying packed refs resolve and loose ref files are removed.
- Replace the two `testutil.RunGit(..., "pack-refs", "--all")` calls in `internal/cli/cleanup_branches_test.go:29` and `internal/store/watch_cache_test.go:91` with `gittest.PackRefs(t, repo)`.

## Verification

- Run `go test -race -count=1 ./internal/gittest`.
- Run `go test -race -count=1 ./internal/cli -run '^TestCleanupBranchesDefaultsToLocalMainWithoutTaskRecords$'`.
- Run `go test -race -count=1 ./internal/store -run '^TestInspectorRefWitnessCacheAndInvalidation$'`.
- Run `bin/vet` and `bin/check-format`.
