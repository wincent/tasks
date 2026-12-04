# TASKS-301: Parallelize config cache tests in internal/git by removing redundant env clears

Status: merged

## Description

Remove redundant empty environment clears in two `internal/git` config-cache tests so they can run in parallel, identified in the test-suite audit (`TASKS-286`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

`TestConfigurationEffectiveCacheInvalidation` (`internal/git/config_cache_optimization_test.go:17-20`, `0.20s`) and `TestConfigurationEffectiveReuseFreshnessAndRecords` (`internal/git/config_cache_optimization_test.go:283-286`, `0.06s`) run sequentially solely because they call zero-argument `injectConfiguration(t)` and `t.Setenv("GIT_CONFIG_PARAMETERS", "")`, even though `internal/git/main_test.go:11` (`testutil.RunWithIsolatedHome`) already clears `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*`, and `GIT_CONFIG_PARAMETERS` for the entire test binary.

## Fix Approach

- Remove the redundant zero-argument `injectConfiguration(t)` and `t.Setenv("GIT_CONFIG_PARAMETERS", "")` calls from `TestConfigurationEffectiveCacheInvalidation` and `TestConfigurationEffectiveReuseFreshnessAndRecords` in `internal/git/config_cache_optimization_test.go` and add `t.Parallel()` to both tests (verifying neither mutates any shared global state that conflicts with parallel execution).

## Verification

- `go test -count=3 ./internal/git -run 'TestConfigurationEffective'`
- `go test -count=1 ./internal/git`
- `bin/test`, `bin/vet`, `bin/check-format`
