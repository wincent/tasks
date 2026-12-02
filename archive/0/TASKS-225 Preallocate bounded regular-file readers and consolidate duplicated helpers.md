# TASKS-225: Preallocate bounded regular-file readers and consolidate duplicated helpers

Status: merged

## Description

Across TASKS-195 (`f2c163b`), TASKS-196 (`e6d78d2`), and TASKS-211 (`a6271b5`), regular-file reading diverged across `internal/state`, `internal/config`, and `internal/git`:

- `internal/state/regular.go:99-130` (`readLimited`, `ReadRegularLimit`) and `internal/config/config.go:52-84` (`readBounded`, `readConfigFile`) both call `file.Stat()` and validate `info.Size() > maxBytes`, then read through `io.ReadAll(io.LimitReader(...))` without preallocating from `info.Size()` (unlike `state.ReadRegularInfo` and `git.readBoundedRegularFile`).
- `internal/git/config_include_policy.go:142-177` (`readConfigurationFile`) implements a second bounded preallocated reader inside `internal/git`, right alongside `readBoundedPreallocated` in `internal/git/repository_format_safety.go:81-123`.
- `internal/git/sparse.go:554-574` (`readPreallocated`) and `internal/git/repository_format_safety.go:32-37` (`isNonRegularOpenError`) duplicate `internal/state/regular.go:54-74` and `internal/state/regular.go:19-24` (even though `internal/git` already imports `internal/state`).

## Fix Approach

- Preallocate from `info.Size()` (clamped to `maxBytes + 1`, with overflow and negative-hint guards) in `state.ReadRegularLimit` (`internal/state/regular.go`) and `config.readBounded` (`internal/config/config.go`, keeping `internal/config` free of internal package dependencies).
- Consolidate `readConfigurationFile` in `internal/git/config_include_policy.go` to delegate to `readBoundedPreallocated` in `internal/git/repository_format_safety.go` after verifying `info.Mode().IsRegular()` and `info.Size() <= maxRepositoryConfigBytes`.
- Consolidate duplicated regular-file helpers between `internal/git` and `internal/state` where practical without weakening `internal/git`'s error semantics (such as `readPreallocated` in `internal/git/sparse.go` and `isNonRegularOpenError` in `internal/git/repository_format_safety.go`).
- Add/update unit tests in `internal/state/state_test.go`, `internal/config/config_test.go`, and `internal/git/repository_format_safety_test.go` covering preallocation, exact/over-limit reads, and concurrent growth.

## Verification

- Run `go test -race -count=1 ./internal/state ./internal/config ./internal/git ./internal/adapters/signing`.
- Run `bin/vet` and `bin/check-format`.
