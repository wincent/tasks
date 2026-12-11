# TASKS-228: Audit findings: security concerns

Status: closed

## Description

Read-only security audit of the codebase (`cmd/`, `internal/`, `bin/`, and `.github/workflows/`) at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`.

Verified against standing trust-boundary invariants in `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0005-minimize-dependency-footprint.md`. The codebase enforces strong, well-tested fail-closed trust boundaries across repository ownership validation, single-open `O_NOFOLLOW | O_NONBLOCK` regular-file primitives, interactive TTY control-sequence stripping, cgo buffer bounds checks, and metadata control-character rejection. Three concrete, verified security issues were identified across Git configuration include parsing and external commit-signature verification.

- High: 1
- Medium: 1
- Low: 1

## High Severity

### 1. NUL-byte desynchronization bypasses fail-closed Git config include masking

- **Locations**: `internal/git/config_include_policy.go:458-524` (`configurationWithoutIncludes`), `internal/git/config_environment.go:664-671` (`configurationParseFileRecords`), `internal/git/config_environment.go:700-707` (`configurationParseInclude`), `internal/git/config_environment.go:736-783` (`configurationParseMaskedEach`).
- **Rationale**: ADR-0008 requires masking all `[include]` and `[includeIf]` headers before handing configuration bytes to libgit2's parser and enforcing regular-file and size-bound checks on all configuration inputs. In `configurationWithoutIncludes`, `\x00` is treated as an ordinary byte rather than terminating a value scan. If a Git config file (`.git/config`, `config.worktree`, or any included config file) contains a NUL byte on a value line followed by a trailing backslash before `\n` (for example `[a]\nk = x\x00\\\n[include]\n  path = /path/to/target\n`, `[a]\nk = x\x00" ; \\\n[include]\n  path = /path/to/target\n`, or `[a]\nk = "x\x00\\\n[include]\n  path = /path/to/target\n`), `configurationWithoutIncludes` treats `\` as escaping `\n`, sets `headerStart = false` for the next line, and leaves `[include]` or `[includeIf ...]` unmasked. When `configurationParseMaskedEach` writes the output to a temp file and calls `C.task_config_parse_input` (`git_config_add_file_ondisk`), libgit2's C string scanner stops at `\x00` without treating the trailing `\` as a line continuation, parses the unmasked `[include]` section, and synchronously opens and reads `path` inside libgit2 before `configurationParseMaskedEach` ever iterates entries to check `entry.include_depth != 0`. Verified directly against the system-linked libgit2 1.9 library. An untrusted repository (for example, an unpacked archive or cloned repo owned by the current user, or a checkout under `safe.directory`) can cause `git.Open` / `inspectRepositoryFormat` to hang indefinitely on a FIFO, exhaust memory on `/dev/zero`, or open arbitrary files/devices without `O_NOFOLLOW | O_NONBLOCK` or the 8 MiB limit; if the included file yields zero entries, `entry.include_depth != 0` never even reports an error.
- **Recommended fix**: Reject any configuration input containing a NUL byte (`bytes.IndexByte(data, 0) >= 0` in `configurationParseFileRecords` and `configurationParseInclude`, and `strings.ContainsRune(input, 0)` in `configurationParseMaskedEach`) before calling `configurationWithoutIncludes` or `C.task_config_parse_input`, returning a redacted error consistent with ADR-0008. No new dependencies are needed (ADR-0005). Add regression tests in `internal/git/config_include_policy_test.go` covering NUL-bearing lines before `[include]` and `[includeIf]` targeting a FIFO and a regular file.

## Medium Severity

### 2. Unbounded multiplicative include expansion (config include bomb) in `hasconfigEvaluation.walk`

- **Locations**: `internal/git/config_hasconfig.go:124-184` (`(*hasconfigEvaluation).walk`), `internal/git/config_hasconfig.go:107-122` (`(*hasconfigEvaluation).evaluateEach`), `internal/git/config_hasconfig.go:80-97` (`(*hasconfigEvaluation).evaluate`).
- **Rationale**: ADR-0008 enforces explicit size bounds on configuration inputs so untrusted repositories cannot cause unbounded resource consumption during config parsing. Each individual config file is capped at `maxRepositoryConfigBytes` (8 MiB) and `(*hasconfigEvaluation).walk` caps nesting depth at `depth > 10` (`internal/git/config_hasconfig.go:125`), but neither `walk` nor `evaluate` caps total include expansions or total emitted records across an evaluation. Because `configurationFileCapture` caches each parsed file in memory, a crafted repository containing 11 tiny regular files (~2 KiB total on disk) where each level includes the next file 10 times reaches 10^10 edge traversals (executed twice across the scan and apply passes of `evaluateEach`) and causes unbounded CPU spin or OOM before `git.Open` finishes. Because `validateRepositoryFormatAndConfig` runs `evaluateEach` before `C.git_repository_open_ext`, this gap also allows the same include bomb to reach libgit2's native open path.
- **Recommended fix**: Add total visited-record and total include-expansion counters to `hasconfigEvaluation` and fail closed with a redacted error once either exceeds a generous ceiling (for example, 100,000 visited records or 4,096 include expansions per evaluation). Enforcing this inside `hasconfigEvaluation.walk` keeps the check cohesive across pre-open preflight, ownership validation, and effective config assembly with zero new dependencies (ADR-0005). Add a unit test in `internal/git/config_include_policy_test.go` verifying that a high-fanout depth-10 include graph is rejected promptly.

## Low Severity

### 3. `VerifyMerge` accepts `GOODSIG` without requiring `VALIDSIG` and omits absolute-path / `--` hardening for signing temp paths

- **Locations**: `internal/adapters/signing/signing.go:308-360` (`Adapter.VerifyMerge`), `internal/adapters/signing/signing.go:183` (`temporary`), `internal/adapters/signing/signing.go:236-243` (`Adapter.Sign`).
- **Rationale**: First, in `Adapter.VerifyMerge` (`internal/adapters/signing/signing.go:335-356`), OpenPGP and X.509 signature verification checks exit status 0, `exclusive == 1`, `[GNUPG:] GOODSIG `, and `level >= p.MinimumTrust`, but does not require `[GNUPG:] VALIDSIG ` and overwrites `level` on any `[GNUPG:] TRUST_*` line without rejecting duplicate trust lines. GnuPG's status-fd specification (`doc/DETAILS`) explicitly states that `GOODSIG` alone is insufficient and verifiers should require `VALIDSIG` (emitted by both `gpg` and `gpgsm` only when signature-level validity checks such as key-usage flags and digest policy pass). Second, `temporary()` (`internal/adapters/signing/signing.go:183`) returns `os.MkdirTemp("", "task-signature-*")` directly, and both `VerifyMerge` (`signing.go:329`: `"--verify", path, "-"`) and SSH `Sign` (`signing.go:236-240`: `..., path`) pass `path` without a `--` option terminator. If a user sets a relative `TMPDIR` starting with `-`, `path` begins with `-` and could be parsed as an option by `gpg`, `gpgsm`, or `ssh-keygen`.
- **Recommended fix**: In `Adapter.VerifyMerge`, also require exactly one `[GNUPG:] VALIDSIG ` status line alongside `GOODSIG ` and reject multiple `[GNUPG:] TRUST_` status lines (updating mock status fixtures in `internal/adapters/signing/signing_test.go`). In `temporary()`, normalize the temp directory with `filepath.Abs` (and/or pass `"--"` before positional `path` in `VerifyMerge` and SSH `Sign`) so temporary filenames can never be parsed as flags. No new dependencies are required (ADR-0005).

## Verified Controls (No Findings)

- Repository ownership and bare-discovery admission (`internal/git/repository_format_safety.go`, `internal/git/discovery_policy.go`, `internal/git/native.go`).
- Single-open `O_NOFOLLOW | O_NONBLOCK` regular-file and directory primitives (`internal/state/regular.go`, `internal/state/directory.go`, `internal/state/lock.go`, `internal/state/probe.go`, `internal/store/bootstrap.go`, `internal/git/sparse.go`, `internal/git/index_format.go`).
- Native cgo and C helpers (`copyNativeBytes`, `nativeSliceCount`, `nativeStringView`, `copyNativeOIDs`, `copyNativeStrings`, and `SIZE_MAX` overflow guards).
- Interactive TTY sanitization and metadata control-character rejection (`internal/terminal/`, `internal/tail/`, `internal/cli/`, `internal/config/`, `internal/store/`).
- External process invocation, hook handling, and Pi launch containment (`internal/cli/hooks.go`, `internal/cli/editor.go`, `internal/cli/launch.go`, `internal/cli/command_sh.go`, `internal/process/`).

## Closed (2026-12-02T16:03:07Z)

Split all 3 findings from this security audit into focused implementation tasks:

- `TASKS-232`: Reject NUL bytes and bound multiplicative include expansion in Git config parsing (findings #1 and #2)
- `TASKS-233`: Require VALIDSIG, reject duplicate TRUST lines, and harden temp paths in signing adapter (finding #3)

No findings were rejected or deferred.
