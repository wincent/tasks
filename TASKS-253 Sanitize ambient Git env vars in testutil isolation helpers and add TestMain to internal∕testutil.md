# TASKS-253: Sanitize ambient Git env vars in testutil isolation helpers and add TestMain to internal/testutil

Status: active

## Description

From `TASKS-230` (findings #1 and #3, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Two host-environment isolation gaps violate `docs/adrs/0011-test-suite-architecture-and-isolation.md`:

1. `RunWithIsolatedHome` (`internal/testutil/home.go:19-40`) only sets `HOME`, `XDG_CONFIG_HOME`, and `TASKS_TEST_HOME_ISOLATED=1`, and `RunWithGlobalGitConfig` (`internal/testutil/home.go:57-93`) strips only `GIT_CONFIG_KEY_*`/`GIT_CONFIG_VALUE_*` and resets `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS`. Ambient `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`, `GIT_DIR`, `GIT_AUTHOR_*`, etc. leak into tests and cause reproducible failures across `internal/cli`, `internal/store`, and `internal/git`.
2. `internal/testutil` itself omits `TestMain` calling `RunWithIsolatedHome(m.Run)`, even though `TestRunGitAndTryGit` (`internal/testutil/git_test.go:11-21`) invokes `RunGit(t, dir, "init", "-b", "main")` and fails if host `~/.gitconfig` is malformed.

## Fix Approach

- Define a single shared Git environment sanitization list in `internal/testutil/home.go` covering `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG`, `GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*`, `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, and `GIT_AUTHOR_*`/`GIT_COMMITTER_*`.
- Apply that sanitization in both `RunWithIsolatedHome` (unsetting matching keys before calling `run()`, restoring them on exit) and `RunWithGlobalGitConfig` (via `EnvWithOverrides` / prefix stripping).
- Add `func TestMain(m *testing.M) { os.Exit(RunWithIsolatedHome(m.Run)) }` in `internal/testutil/home_test.go` (preserving any tests in `internal/testutil/home_test.go` that explicitly verify `RunWithIsolatedHome` behavior).
- Add regression tests in `internal/testutil/home_test.go` verifying ambient `GIT_CONFIG_*`, `GIT_DIR`, and `GIT_AUTHOR_NAME` do not leak through either helper.

## Verification

- Run `go test -race -count=1 ./internal/testutil`.
- Verify live isolation by running `GIT_CONFIG_PARAMETERS="unclosed" GIT_AUTHOR_NAME="Ambient" GIT_DIR=/tmp/nonexistent go test -count=1 ./internal/testutil ./internal/git -run 'TestRunGitAndTryGit|TestPeelCommit'`.
- Run `bin/vet` and `bin/check-format`.
