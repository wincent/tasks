# TASKS-215: Hoist read-only fixtures out of sequential test loops in internal/git

Status: active

## Description

`internal/git` spends ~58% of its total wall time (`3.68s` out of `6.30s`) in 57 sequential tests before any of its 159 parallel tests start. Inside those sequential tests, multiple read-only loops needlessly initialize a brand-new Git repository on every iteration:

- `internal/git/config_command_condition_test.go:158` (`TestCommandConditionalTargetsValidateOnlyWhenActive`): creates 14 separate repos even though all 14 iterations only call `Open(root)` read-only.
- `internal/git/config_command_condition_test.go:11` (`TestCommandConditionsMatchWithoutReadingFalseTargets`): creates 19 repos when 14 use an unmodified `main` repo and only 4 `HEAD` states are needed.
- `internal/git/config_include_policy_test.go:166` (`TestCommandIncludeCrossTopologyCapture`): creates 6 repos when only external temp include files mutate.
- `internal/git/signatures_test.go:108` (`TestSignaturesNativeDateFormats`): creates 3 repos just to parse `GIT_AUTHOR_DATE`.
- Audit other sequential loop fixtures in `detached_worktree_test.go:25,128,182`, `worktree_config_test.go:15,89`, `discovery_policy_test.go:12`, `config_include_policy_test.go:418,563`, `config_cache_optimization_test.go:190,364`, `config_environment_test.go:153,300`, `config_ownership_policy_test.go:109`, and `config_command_condition_test.go:372` for additional strictly read-only repo creations.

## Fix Approach

- Hoist read-only `fixture(t, false)` / `Init(...)` setups outside sequential loops in `TestCommandConditionalTargetsValidateOnlyWhenActive` (14 -> 1 repo), `TestCommandConditionsMatchWithoutReadingFalseTargets` (19 -> 4 repos or 1 repo restoring `HEAD`), `TestCommandIncludeCrossTopologyCapture` (6 -> 1 repo), `TestSignaturesNativeDateFormats` (3 -> 1 repo), and any other sequential test loops confirmed to be strictly read-only on the repo.
- Keep this change strictly in test files (do not add an env-lookup seam to production `internal/git` config code here).
- Verify no subtest leaks mutated repository or config state to subsequent subtests.

## Verification

- Run `go test -count=1 -race ./internal/git` and compare sequential phase wall time before and after.
- Run `bin/vet` and `bin/check-format`.
