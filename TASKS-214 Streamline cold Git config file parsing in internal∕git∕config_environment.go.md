# TASKS-214: Streamline cold Git config file parsing in internal/git/config_environment.go

Status: merged

## Description

`configurationParseFileRecords`, `configurationParseInclude`, and `configurationParseMaskedInclude` (`internal/git/config_environment.go:664-734`) run on cold CLI startup for every ordinary Git config file (system, XDG, `~/.gitconfig`, included files, `<commondir>/config`, `<gitdir>/config.worktree`) before populating `sharedConfigurationParses`.

Currently, `configurationParseMaskedInclude`:
1. Creates a temp directory and invokes libgit2 even when the input is empty.
2. Uses `os.MkdirTemp` + `os.WriteFile` + `os.RemoveAll` (mkdir, write, readdir, unlink, rmdir) instead of `os.CreateTemp` + `os.Remove`.
3. When called from `configurationParseFileRecords`, allocates a full C `task_config_overlay` (`calloc` + 4 `strdup`s per config entry), immediately copies all entries back into Go `[]hasconfigRecord` via `configurationBackendRecords`, and immediately frees the C overlay.

## Fix Approach

- Fast-path empty inputs in `configurationParseFileRecords` / `configurationParseMaskedInclude` to return `nil, nil` (or an empty overlay when an overlay is requested) without creating temp files or invoking libgit2.
- Replace `os.MkdirTemp` + `os.WriteFile` + `os.RemoveAll` with `os.CreateTemp` (`0600`) + `os.Remove` (ensuring proper close-before-parse and cleanup on all paths).
- Refactor the `git_config_next` iteration so `configurationParseFileRecords` collects `[]hasconfigRecord` directly without allocating and freeing an intermediate `*C.task_config_overlay`, while keeping `include_depth != 0` fail-closed checks and masked include prefix restoration identical.
- Verify with existing config environment, include policy, and cache optimization tests.

## Verification

- Run `go test -race ./internal/git -run 'Test.*Config|Test.*Include|Test.*Hasconfig'`.
- Run `bin/vet` and `bin/check-format`.
