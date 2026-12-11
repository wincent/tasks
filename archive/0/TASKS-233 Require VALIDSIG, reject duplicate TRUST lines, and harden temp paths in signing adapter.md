# TASKS-233: Require VALIDSIG, reject duplicate TRUST lines, and harden temp paths in signing adapter

Status: merged

## Description

From `TASKS-228` (finding #3, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Two defense-in-depth gaps exist in `internal/adapters/signing/signing.go`:

1. `Adapter.VerifyMerge` (`internal/adapters/signing/signing.go:308-360`) checks exit status 0, `exclusive == 1`, `[GNUPG:] GOODSIG `, and `level >= p.MinimumTrust`, but does not require `[GNUPG:] VALIDSIG ` and overwrites `level` on subsequent `[GNUPG:] TRUST_*` lines without rejecting duplicate trust lines. Per GnuPG's `doc/DETAILS` status-fd specification, `GOODSIG` alone is insufficient and verifiers should require `VALIDSIG` (emitted by both `gpg` and `gpgsm` only when signature-level validity checks pass).
2. `temporary()` (`internal/adapters/signing/signing.go:183`) returns `os.MkdirTemp("", "task-signature-*")` without normalizing to an absolute path, and both `VerifyMerge` (`signing.go:329`: `"--verify", path, "-"`) and SSH `Sign` (`signing.go:236-243`: `..., path`) pass `path` without a `--` option terminator. A relative `TMPDIR` starting with `-` would produce a `path` starting with `-` that could be parsed as an option by `gpg`, `gpgsm`, or `ssh-keygen`.

## Fix Approach

- In `Adapter.VerifyMerge` (`internal/adapters/signing/signing.go:335-356`), require exactly one `[GNUPG:] VALIDSIG ` status line alongside `GOODSIG `, and reject multiple `[GNUPG:] TRUST_` status lines (fail closed).
- In `temporary()` (`internal/adapters/signing/signing.go:183`), normalize the created temporary directory with `filepath.Abs` (and pass `"--"` before positional `path` where supported in `VerifyMerge` and SSH `Sign`) so temporary paths can never be interpreted as flags.
- Update mock status fixtures and add regression unit tests in `internal/adapters/signing/signing_test.go` covering missing `VALIDSIG`, duplicate `VALIDSIG` or `TRUST_*` lines, and leading-dash `TMPDIR` handling.

## Verification

- Run `go test -race -count=1 ./internal/adapters/signing`.
- Run `bin/vet` and `bin/check-format`.
