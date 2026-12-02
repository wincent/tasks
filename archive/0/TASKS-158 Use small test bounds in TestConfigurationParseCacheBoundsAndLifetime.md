# TASKS-158: Use small test bounds in TestConfigurationParseCacheBoundsAndLifetime

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 7).

### Problem

`TestConfigurationParseCacheBoundsAndLifetime` (`internal/git/config_parse_cache_test.go:341-430`) is the slowest test in `internal/git` (`0.59s` for `handle-local` + `0.58s` for `shared-pool`) because both subtests exercise the production constants `configurationParseCacheEntries = 128` and `configurationParseCacheBytes = 8 << 20` (`internal/git/config_include_policy.go:19-20`) directly, writing and libgit2-parsing 256 small files, 8 files of 2.67 MiB (~21.3 MiB), and 2 files of 8 MiB parsed twice (~32 MiB read).

### Fix Approach

- Add optional `maxEntries` and `maxBytes` fields on `configurationParseCache` in `internal/git/config_include_policy.go` (defaulting to `configurationParseCacheEntries` and `configurationParseCacheBytes` when zero so production behavior is unchanged).
- Update `TestConfigurationParseCacheBoundsAndLifetime` (`internal/git/config_parse_cache_test.go`) to exercise entry eviction, byte-budget eviction, and oversized-entry rejection with small bounds (for example, 4 entries and 1 KiB) in `<5ms`, and add an explicit assertion verifying the production default constants (`128` entries / `8 MiB`).

### Verification

- `go test -race -v ./internal/git -run 'TestConfigurationParseCacheBoundsAndLifetime'`
- `go test -race ./internal/git -run 'Test.*Cache'`
