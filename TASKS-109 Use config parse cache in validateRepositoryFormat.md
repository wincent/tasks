# TASKS-109: Use config parse cache in validateRepositoryFormat

Status: active

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-88).

In `internal/git/repository_format_safety.go` (`validateRepositoryFormat`, lines 289-301), every `git.Open` and `git.OpenCheckout` reads `<commonDir>/config` and calls `configurationParseFileRecords(configPath, data)` directly (`internal/git/config_environment.go:634-662`). That path invokes `configurationParseMaskedInclude`, which creates a temporary directory (`os.MkdirTemp`), writes a masked copy of the config file to disk, opens it via `git_config_open_ondisk`, and deletes the temporary directory (`os.RemoveAll`).

This bypasses both `configuration.parsedFiles` and the process-wide `sharedConfigurationParses` cache even though `configuration` is already passed into `validateRepositoryFormat`, `dir` is already resolved via `filepath.EvalSymlinks`, and `openRegularFile` already yields the `os.FileInfo` needed as the exact-inode and exact-bytes witness for `borrowFile`. As a result, the first open of a repository parses `.git/config` twice through temp-dir disk writes (once in `validateRepositoryFormat`, once in `effectiveRecords`), and every subsequent `Open` or `OpenCheckout` still performs temp-dir create/write/parse/remove churn.

## Steps

1. Update `readBoundedRegularFile` (or add an internal variant in `internal/git/repository_format_safety.go`) to also return the opened descriptor's `os.FileInfo` alongside the bytes.
2. In `validateRepositoryFormat`, parse `configPath` via `configuration.parsedFiles.borrowFile(configPath, configPath, configurationFileContents{info: info, data: data})` instead of calling `configurationParseFileRecords` directly, while preserving regular-file, size-bound, and include-free parsing guarantees.
3. Add a regression test in `internal/git/repository_format_safety_test.go` (or `internal/git/config_parse_cache_test.go`) confirming that repeated `Open` / `OpenCheckout` calls hit the shared parse cache for `.git/config` and that `validateRepositoryFormat` pre-warms `parsedFiles` without double-parsing on first open, while still invalidating on content or inode replacement.
4. Verify with `bin/test`, `bin/vet`, and `bin/check-format`.
