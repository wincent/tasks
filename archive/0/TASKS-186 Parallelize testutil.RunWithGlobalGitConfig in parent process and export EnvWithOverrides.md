# TASKS-186: Parallelize testutil.RunWithGlobalGitConfig in parent process and export EnvWithOverrides

Status: merged

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 2 and Finding 6 `EnvWithOverrides` consolidation).

### Problem

1. Sequential tests account for `2.84s` of `internal/git`'s `5.34s` uncontended wall time (53%). Nine of those sequential tests in `internal/git` (`0.68s` uncontended / `~2.1s` loaded) plus `TestMetadataRemainsUnsignedWithSigningPolicy/global` in `internal/store` (`0.10s` / `0.40s` loaded) call `testutil.RunWithGlobalGitConfig` (`internal/testutil/home.go:51-92`) as their first statement. The parent branch only writes a temp dir and executes an isolated child subprocess without mutating parent env or package globals (`TestOpenRepositorySharesPreOpenConfigurationCapture` at `internal/git/config_cache_optimization_test.go:650-652` already calls `t.Parallel()` before it), but five callers cannot call `t.Parallel()` unconditionally because their child body calls `t.Setenv`/`injectConfiguration`.
2. `envWithOverrides` (`internal/testutil/home.go:94-119`, unexported) and `withEnv` (`internal/cli/command_fixture_test.go:181-205`) duplicate `[]string` environment slice override logic.

### Fix Approach

- In `testutil.RunWithGlobalGitConfig` (`internal/testutil/home.go:51-92`), call `t.Parallel()` inside the parent branch (after confirming `os.Getenv(globalConfigChildEnv) != t.Name()`), document that callers must invoke `RunWithGlobalGitConfig` before any non-parallel setup, and remove the duplicate caller-side `t.Parallel()` at `internal/git/config_cache_optimization_test.go:651` so all 10 subprocess-isolated callers run concurrently in the parent while staying sequential inside each single-test child subprocess.
- Export `EnvWithOverrides` from `internal/testutil/home.go` (supporting both `KEY=VALUE` sets and bare `KEY` unsets as `withEnv` does, with unit tests in `internal/testutil`), and replace `withEnv` in `internal/cli/command_fixture_test.go` with `testutil.EnvWithOverrides`.

### Verification

- `go test -race -count=1 ./internal/testutil ./internal/git ./internal/store ./internal/cli`
