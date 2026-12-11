# TASKS-313: Expand integration test coverage for run, pi, go, parallel/background, and signing/security edge cases

Status: merged
Topic: rust

## Description

Close the remaining high-risk test coverage gaps identified in the Rust port review across tests/:

1. **Pi launcher workflows:** Add tests (using a mock pi script on PATH) covering tasks run, tasks pi, tasks go, tasks run --parallel (verifying concurrent merge.lock and metadata.lock serialization), tasks run --background, tasks go --background, and cmd_go --topic validation.
2. **Empty orphan init & CLI parity:** Test tasks init on an existing empty orphan refs/heads/tasks without .tasks.yml, terminal.status / TASKS_TERMINAL_STATUS OSC 7501 gating, symlinked Git hooks, and tasks sh exit-code propagation.
3. **Signing & security edge cases:** Test SSH -Overify-time under a non-UTC TZ, EACCES on gpg.ssh.revocationFile, raw extract_commit_signature roundtrips with -0000 timestamps and extra headers (encoding/mergetag), live validate_index_format_file rejection on split/sparse indexes, and parse_user_config rejection of non-ASCII hex escapes without panicking.

Verify with bin/check-format, bin/vet, and bin/test.

## Merged (2026-12-06T21:48:24Z)

Merged into `rust` at `f0f39247115964496a401c828c50dad4f5a61e18`.
