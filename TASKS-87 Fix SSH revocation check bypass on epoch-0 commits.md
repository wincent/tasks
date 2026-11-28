# TASKS-87: Fix SSH revocation check bypass on epoch-0 commits

Status: merged

## Description

Split from TASKS-84.

In `internal/adapters/signing/signing.go:380-430`, when a commit's committer timestamp is `0`, `commitTime()` returns `"", nil`. `verifySSH()` unconditionally appends `when` (`""`) to the `ssh-keygen` argv ahead of `"-r", revocation` (`signing.go:396`, `signing.go:402`, `signing.go:427-430`). On POSIX `getopt` platforms (macOS/BSD and GNU with `POSIXLY_CORRECT`), option parsing stops at the first non-option argument (`""`), causing `-r <revocation>` to be silently ignored and signatures made by revoked SSH keys to be accepted as valid.

## Steps

1. Update `verifySSH()` in `internal/adapters/signing/signing.go` so `when` is appended to the `find-principals`, `check-novalidate`, and `verify` argument slices only when `when != ""`.
2. Add regression tests (both unit/stub argv assertions and real `ssh-keygen` revocation verification if supported by the existing crypto test suite) covering commits with committer timestamp `0` and a configured revocation file.
3. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
