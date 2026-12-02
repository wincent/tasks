# TASKS-220: Parallelize isolated tests in internal/cli and internal/adapters/signing and trim cleanup_branches_test.go matrix

Status: merged

## Description

Three isolated parallelism and matrix-duplication issues exist in `internal/cli` and `internal/adapters/signing`:

1. `internal/cli/local_bootstrap_test.go:13,29` (`TestInitRequiresExplicitLocalTaskHistory`) is one of only 2 non-parallel tests out of 207 in `internal/cli` solely because it calls `t.Setenv("PATH", "/nonexistent")` instead of passing per-test env via `cli.IO.Env` as prescribed by ADR-0011.
2. `internal/adapters/signing/real_crypto_test.go:169,426,521` (`TestCryptoAgentShutdownClassification`, `TestRealCryptoGitParity` with 3 subtests, and `TestRealCryptoOpenPGPExpirationGitMergeParity` with 2 subtests) omit `t.Parallel()` even though `newCryptoFixture` (`real_crypto_test.go:34-80`) fully isolates temp dirs, `GNUPGHOME` in `f.env`, and per-fixture `gpg-agent` sockets without `t.Setenv`.
3. `internal/cli/cleanup_branches_test.go:358-445` (`TestReadBranchReservationRejectsSymlinkFIFOAndDirectory`) unit-tests `readBranchReservation` on all 4 non-regular types (`symlink`, `dangling`, `fifo`, `directory`) at lines 358-393, and then builds 3 full Git repos + 3 detached worktrees + 6 `cleanup` runs (`symlink`, `dangling`, `fifo`) at lines 396-444 all exercising the same `BISECT_START` read path.

## Fix Approach

- In `internal/cli/local_bootstrap_test.go:13-29`, switch from `t.Setenv("PATH", "/nonexistent")` to `invokeEnv` with `testutil.EnvWithOverrides(nil, "PATH=/nonexistent")` and add `t.Parallel()`.
- In `internal/adapters/signing/real_crypto_test.go`, add `t.Parallel()` to `TestCryptoAgentShutdownClassification`, `TestRealCryptoGitParity`, `TestRealCryptoOpenPGPExpirationGitMergeParity`, and all 5 real-crypto subtests (`openpgp`, `ssh`, `x509`, `signature`, `key`).
- In `internal/cli/cleanup_branches_test.go:396-444`, trim the end-to-end `BISECT_START` loop to 1 representative non-regular type (e.g. `fifo`) to verify `cleanup` wiring while retaining the full 4-way unit test at lines 358-393.

## Verification

- Run `go test -count=1 -race ./internal/cli -run 'TestInitRequiresExplicitLocalTaskHistory|TestReadBranchReservationRejectsSymlinkFIFOAndDirectory'` and `go test -count=1 -race ./internal/adapters/signing`.
- Run `bin/vet` and `bin/check-format`.
