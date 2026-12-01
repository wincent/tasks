# TASKS-164: Share pre-open configuration capture across validation checks in openRepository

Status: active

## Description

Follow-up from the final review sweep of audit commits `2925cfa..7b1506e` (TASKS-137).

### Problem

Inside `openRepository` (`internal/git/native.go:327-349`), opening a repository now runs four separate `configurationFileCapture` passes over system/global/XDG configuration files:

1. `validateRepositoryOwnership` (`internal/git/native.go:327`, when unowned -> `protectedValues` -> `configuration.sources`)
2. `configuration.validateConditionalOwnership(context)` (`internal/git/native.go:334` -> fresh capture + `configuration.sources`)
3. `validateBareDiscoveryPolicy(gitdir, viaDotGit, configuration)` (`internal/git/native.go:337` -> `protectedRecords` -> fresh capture + `configuration.sources`)
4. `validateRepositoryFormatAndConfig(gitdir, context, configuration)` (`internal/git/native.go:340`, `internal/git/repository_format_safety.go:399-475` -> fresh capture + `configuration.sources` + full `hasconfigEvaluation.evaluateEach` across all global/system/XDG + local records)

Followed immediately by `configuration.apply(repo)` (`internal/git/native.go:347`). Even in the common case where `<commondir>/config` has no includes or `extensions.worktreeConfig`, `validateRepositoryFormatAndConfig` re-discovers, re-opens, and re-reads every system/global/XDG config file and re-walks all global includes. Isolated `internal/git` wall time rose from `4.56s` pre-audit to `5.88s` post-audit despite TASKS-158 removing ~1.1s from `TestConfigurationParseCacheBoundsAndLifetime`.

### Fix Approach

- Share a single pre-open `configurationFileCapture` (and discovered global/system/XDG `configurationLocations` / `sources`) across `validateRepositoryOwnership`, `validateConditionalOwnership`, `validateBareDiscoveryPolicy`, and `validateRepositoryFormatAndConfig` within `openRepository` (`internal/git/native.go` and `internal/git/repository_format_safety.go`), so system/global/XDG config files are discovered, opened, and read once before `C.git_repository_open_ext`.
- Preserve all security invariants tested in `internal/git/repository_format_safety_test.go`, `internal/git/config_include_policy_test.go`, `internal/git/config_ownership_policy_test.go`, and `internal/git/discovery_policy_test.go`, including `O_NOFOLLOW`/`O_NONBLOCK`/regular-file/size-bound checks and fresh witness validation in `configuration.apply(repo)`.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Format|Test.*Ownership|Test.*Include|Test.*Discovery|Test.*Cache|Test.*WorktreeConfig'`
- `go test ./internal/git`
