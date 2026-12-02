# TASKS-232: Reject NUL bytes and bound multiplicative include expansion in Git config parsing

Status: merged

## Description

From `TASKS-228` (findings #1 and #2, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Two fail-closed gaps exist in the Git config include pipeline (`docs/adrs/0008-security-trust-boundaries.md`):

1. **NUL-byte desynchronization bypasses `[include]` / `[includeIf]` masking**: In `internal/git/config_include_policy.go:458-524` (`configurationWithoutIncludes`), `\x00` is scanned as an ordinary byte. When a Git config file contains a NUL byte on a value line followed by a trailing `\` before `\n` (for example `[a]\nk = x\x00\\\n[include]\n  path = /path/to/target\n`, or variants with quotes/comments before `\` + `\n`), `configurationWithoutIncludes` treats `\` as escaping `\n`, sets `headerStart = false` for the next line, and leaves `[include]` or `[includeIf ...]` unmasked. When `configurationParseMaskedEach` (`internal/git/config_environment.go:736-783`) passes the output to `C.task_config_parse_input` (`git_config_add_file_ondisk`), libgit2's C string scanner stops at `\x00` without continuing the line, parses the unmasked `[include]`, and synchronously opens and reads `path` inside libgit2 without `O_NOFOLLOW | O_NONBLOCK` or the 8 MiB limit before `entry.include_depth != 0` is ever checked.
2. **Unbounded multiplicative include expansion (config include bomb)**: In `internal/git/config_hasconfig.go:80-184` (`(*hasconfigEvaluation).walk`, `evaluateEach`, `evaluate`), individual files are capped at `maxRepositoryConfigBytes` (8 MiB) and nesting depth is capped at `depth > 10` (`internal/git/config_hasconfig.go:125`), but total include expansions and total visited/emitted records are unbounded. Eleven tiny cached files (~2 KiB total) where each level includes the next 10 times trigger 10^10 edge traversals (twice across scan and apply passes), causing unbounded CPU spin or OOM before `git.Open` finishes.

## Fix Approach

- Reject any configuration input containing a NUL byte (`bytes.IndexByte(data, 0) >= 0` in `configurationParseFileRecords` at `internal/git/config_environment.go:664-671` and `configurationParseInclude` at `internal/git/config_environment.go:700-707`, and `strings.ContainsRune(input, 0)` in `configurationParseMaskedEach` at `internal/git/config_environment.go:736-783`) before calling `configurationWithoutIncludes` or `C.task_config_parse_input`, returning a redacted error consistent with ADR-0008.
- Add total visited-record and total include-expansion counters to `hasconfigEvaluation` in `internal/git/config_hasconfig.go` and fail closed with a redacted error once either exceeds a generous ceiling (for example, 100,000 visited records or 4,096 include expansions per evaluation), covering pre-open preflight, ownership validation, and effective config assembly.
- Keep zero new dependencies (`docs/adrs/0005-minimize-dependency-footprint.md`).
- Add regression tests in `internal/git/config_include_policy_test.go` covering NUL-bearing lines before `[include]` and `[includeIf]` targeting both a regular file and a FIFO, and a high-fanout depth-10 include graph rejected promptly.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Config|Test.*Include|Test.*Hasconfig|Test.*Format'`.
- Run `bin/vet` and `bin/check-format`.
