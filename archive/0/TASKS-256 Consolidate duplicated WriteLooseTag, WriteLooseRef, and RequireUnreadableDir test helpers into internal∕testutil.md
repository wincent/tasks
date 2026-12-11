# TASKS-256: Consolidate duplicated WriteLooseTag, WriteLooseRef, and RequireUnreadableDir test helpers into internal/testutil

Status: merged

## Description

From `TASKS-230` (findings #5 and #6, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Three test fixture patterns are duplicated verbatim across `internal/git`, `internal/store`, and `internal/cli` (all of which already import `internal/testutil`):

1. **Loose annotated-tag writer**: `writeLooseTag` (`internal/git/inspect_test.go:80-100`) and `writeLooseTagObject` (`internal/store/native_history_test.go:195-215`) are byte-for-byte identical.
2. **Loose/symbolic ref writer (5 sites)**: `internal/cli/git_fixture_test.go:94-110` (`writeFixtureLooseRef`, `writeFixtureSymbolicRef`), `internal/git/inspect_test.go:300-308,475-483`, `internal/store/native_history_test.go:253-260`, and `internal/store/local_fixture_test.go:70-80`.
3. **Unreadable directory setup + root-capability probe (13 sites)**: `internal/cli/command_listing_test.go:436-447,553-565`, `internal/git/encoding_test.go:463-468`, `internal/git/inspect_test.go:1609-1615,1641-1647,1909-1915,2024-2030,2361-2367,2692-2700`, `internal/store/commit_test.go:512-518`, `internal/store/topics_test.go:445-451,554-560`, and `internal/store/task_test.go:1310-1315` (`TestCheckCleanBatchParityAndIsolation`, which currently chmods `storageHidden` to `0` without the `os.ReadDir` root-capability skip probe).

## Fix Approach

- Add `WriteLooseTag(t testing.TB, commonDir string, target [20]byte, targetType, name string) [20]byte` and `WriteLooseRef(t testing.TB, commonDir, name, content string)` to `internal/testutil/git.go` (with unit checks in `internal/testutil/git_test.go`).
- Add `RequireUnreadableDir(t testing.TB, dirs ...string)` to `internal/testutil/fs.go` (chmod `0`, register `t.Cleanup` restoring `0o755`, and probe `os.ReadDir` to skip cleanly when running with root capabilities, with unit coverage in `internal/testutil/fs_test.go`).
- Replace the duplicated helpers and inline blocks across `internal/git`, `internal/store`, and `internal/cli` (keeping `writeFixtureLooseRef`/`writeFixtureSymbolicRef` as thin wrappers in `internal/cli` if helpful for readability), fixing the missing root-capability probe at `internal/store/task_test.go:1310-1315`.

## Verification

- Run `go test -race -count=1 ./internal/testutil ./internal/git ./internal/store ./internal/cli`.
- Run `bin/vet` and `bin/check-format`.
