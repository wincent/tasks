# TASKS-155: Remove unnecessary t.Setenv and shared HOME mutations to parallelize five sequential CLI tests

Status: active

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 3).

### Problem

Five of the seven sequential tests in `internal/cli` account for `0.730s` of the `0.903s` sequential phase before parallel tests even start, violating ADR-0011 without needing process-global mutation:

- `internal/cli/command_sh_test.go:20,51` (`TestShRunsCommandInTaskCheckout`) calls `t.Setenv("SH_TEST_VALUE", "inherited")` even though production `shellTask` (`internal/cli/command_sh.go:80`) already forwards `Environment: streams.Env` to `runner.Run`.
- `internal/cli/command_query_test.go:61,329,382` (`TestQueryUpdatedUsesCommittedRecordHistory`, `TestQueryArchiveProspectiveBatch`, `TestQueryUpdatedBatchedSelectionAndShortCircuit`) call `t.Setenv("GIT_COMMITTER_DATE", ...)` solely to stamp fixture commit timestamps (and set `2024-04-01` for `tasks archive` only to verify that an archive commit does not overwrite the ticket's `updated:` date).
- `internal/cli/hooks_test.go:96-243` (`TestHookExpandsTildeViaConfigurationPath`) writes a fixed `$HOME/post-checkout` file in the shared `TestMain` `$HOME` directory and runs sequentially, while 3 of its 4 subtests (`bare tilde`, `tilde slash`, `tilde user`) duplicate the parallel `TestHookTildeRespectsIOEnvHome` (`hooks_test.go:277-437`) and its 4th subtest (`relative hooksPath`, line 217) does not touch `$HOME`.

### Fix Approach

- Pass `IO{Env: withEnv(nil, "SH_TEST_VALUE=inherited")}` in `TestShRunsCommandInTaskCheckout` (`internal/cli/command_sh_test.go`) and enable `t.Parallel()`.
- Add `commitFixtureFilesAt(t, dir, msg, when, names...)` (using explicit `git.Signature{When: when}` in `WriteCommit`) and an env-accepting `systemGitEnv` helper if needed in `internal/cli/git_fixture_test.go`, so all three `command_query_test.go` tests drop `t.Setenv`, assert archive-move non-overwrite against current time (`updated:today` empty while historical dates still match), and enable `t.Parallel()`.
- In `internal/cli/hooks_test.go`, move `relative hooksPath` to a parallel test, remove the duplicate `tilde user` subtest, and verify the `IO.Env == nil` fallback via `expandHooksPath("~", IO{})` or a unique `os.MkdirTemp(home, "hooks-*")` subdirectory so no test mutates a shared `$HOME/post-checkout` path.

### Verification

- `go test -race -count=3 ./internal/cli -run 'TestQueryUpdated|TestQueryArchiveProspectiveBatch|TestShRunsCommandInTaskCheckout|TestHook'`
- `go test ./internal/cli`
