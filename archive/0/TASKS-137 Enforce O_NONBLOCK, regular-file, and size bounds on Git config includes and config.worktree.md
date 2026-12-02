# TASKS-137: Enforce O_NONBLOCK, regular-file, and size bounds on Git config includes and config.worktree

Status: merged

## Description

Split from TASKS-133 (Security audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 2).

### Problem

`validateRepositoryFormat` (`internal/git/repository_format_safety.go:296`) enforces `O_NOFOLLOW|O_NONBLOCK`, `IsRegular()`, and the 8 MiB `maxRepositoryConfigBytes` bound via `readBoundedRegularFile` on `<commondir>/config`, without expanding includes. Immediately afterward, `openRepository` invokes `C.git_repository_open_ext` (`internal/git/native.go:344`) and `configuration.apply(repo)` (`internal/git/native.go:347`), which reads `[include]`/`[includeIf]` targets and `<gitdir>/config.worktree` through `configurationFileCapture.captureFile` (`internal/git/config_include_policy.go:180-245`) and `readConfigurationFile` (`internal/git/config_include_policy.go:124-146`), while command-scope includes go through `environmentConfiguration.include` (`internal/git/config_environment.go:596-632`).

- `captureFile` opens files with `os.O_RDONLY|syscall.O_NOFOLLOW` (line 190) or `os.Open(path)` (line 227) without `syscall.O_NONBLOCK` and without checking `info.Mode().IsRegular()`.
- `readConfigurationFile` falls through to unbounded `io.ReadAll(file)` whenever `info.Size() > configurationParseCacheBytes` or when a special device reports size 0 (such as `/dev/zero`).
- `environmentConfiguration.include` (line 619) uses bare `os.ReadFile(path)`.
- A repository with a valid `<commondir>/config` referencing `[include] path = ./trap.fifo`, `[include] path = /dev/zero`, or a FIFO/device/oversized `config.worktree` can block indefinitely on `open(2)` or exhaust memory and `TMPDIR` during `openRepository` or `configuration.apply`.

### Fix Approach

- Open configuration files in `configurationFileCapture.captureFile` (`internal/git/config_include_policy.go`) and `environmentConfiguration.include` (`internal/git/config_environment.go`) with `os.O_RDONLY|syscall.O_NONBLOCK` (preserving `syscall.O_NOFOLLOW` on the non-symlink path and requiring `O_NOFOLLOW` unconditionally for `<commondir>/config` and `<gitdir>/config.worktree`).
- Verify `info.Mode().IsRegular()` on the opened descriptor via `file.Stat()` before reading.
- Enforce `maxRepositoryConfigBytes` in `readConfigurationFile` and `environmentConfiguration.include` using both `info.Size() > maxRepositoryConfigBytes` and `io.LimitReader(file, maxRepositoryConfigBytes+1)`.
- Preflight `<gitdir>/config.worktree` and local includes referenced by `<commondir>/config` before calling `C.git_repository_open_ext` in `internal/git/native.go` / `internal/git/repository_format_safety.go` so libgit2's `git_config_add_file_ondisk` cannot hang on a FIFO or read unbounded special devices during open.
- Add regression tests in `internal/git/repository_format_safety_test.go` and `internal/git/config_include_policy_test.go` covering FIFO, oversized, and non-regular `[include]` and `config.worktree` files on valid repositories.

### Verification

- `go test -race ./internal/git -run 'TestValidateRepositoryFormat|Test.*Include|Test.*WorktreeConfig'`
- `go test ./internal/git`
