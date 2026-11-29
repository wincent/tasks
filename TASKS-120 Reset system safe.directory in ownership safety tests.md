# TASKS-120: Reset system safe.directory in ownership safety tests

Status: active

## Description

On GitHub Actions (`ubuntu-26.04`), system `/etc/gitconfig` sets `safe.directory = *`. Because `testutil.RunWithGlobalGitConfig` isolates `HOME` (global `.gitconfig`) and `internal/git` intentionally refuses `GIT_CONFIG_NOSYSTEM`, `protectedValues("safe.directory")` inherits `*` from `/etc/gitconfig`.

This causes two failures in `internal/git/repository_format_safety_test.go` (observed in CI run 46279602391 / job 141398539894):

- `TestCommondirEscapeToForeignOwnedDirectoryRejected` fails immediately (`real /etc viaSymlink=false: expected GIT_EOWNER, got <nil>`) because writing `[safe]\n\tdirectory = <dir>/*` appends to `/etc/gitconfig`'s `*` instead of clearing it.
- `TestUnownedRepositoryRejectedBeforeUntrustedReadsAndIncludes` hangs until `go test`'s 10-minute timeout in the `config-include-fifo` subtest: because `safe.directory = *` admits the unowned repository, `Open(root)` proceeds into libgit2 and blocks forever opening the `[include]` FIFO `trap.fifo` with no writer. (The later `safe-directory-allowance-and-reset` subtest's exact-path check at line 542 would also leak `/etc/gitconfig`'s `*` without a leading empty reset.)

## Proposed fix

- Prepend an empty `safe.directory` reset (`[safe]\n\tdirectory =\n`) to the fixture global `.gitconfig` and every `writeCommandInclude(t, globalConfig, ...)` overwrite in `TestCommondirEscapeToForeignOwnedDirectoryRejected` and `TestUnownedRepositoryRejectedBeforeUntrustedReadsAndIncludes` (including the `exact workdir path` case in `safe-directory-allowance-and-reset`) so inherited system `safe.directory` entries are cleared before evaluating each test case.
- Audit any other tests using `testutil.RunWithGlobalGitConfig` or `safe.directory` to confirm none are similarly sensitive to a system `/etc/gitconfig` with `safe.directory = *`.
- Add or verify a test case confirming that an empty `safe.directory =` in global config overrides an earlier `*` end-to-end.
