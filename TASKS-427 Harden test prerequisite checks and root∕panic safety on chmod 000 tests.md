# TASKS-427: Harden test prerequisite checks and root/panic safety on chmod 000 tests

Status: blocked

## Description

Origin: `TASKS-407` (Finding 3), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. `reftable_and_unsupported_extensions_fail_closed` (`tests/integration/sha256_and_reftable.rs:498-506`) runs `git init --ref-format=reftable` via `.status()` (leaking git stderr) and silently executes `continue` on any non-zero exit status, masking unexpected `git init` failures (unlike `fixtures::generate_ssh_ed25519_keypair` at `tests/fixtures/mod.rs:350-366`, which fails loudly).
2. Three `chmod 000` DAC-permission tests (`tests/integration/inspect.rs:14-152`, `tests/integration/inspect.rs:395-455`, and `tests/integration/store_mutations.rs:75-97`) lack `is_root()` guards even though 7 sibling DAC-permission tests (including `tests/integration/inspect.rs:157,265`) guard with `is_root()`. Additionally, `tests/integration/inspect.rs:14-152` restores `0o755` only at lines 149-151, so an assertion panic leaves `0o000` directories that `TempDir::drop` cannot remove.

## Fix Approach

- In `tests/integration/sha256_and_reftable.rs:498-506`, capture `.output()` and fail loudly on unexpected `git init --ref-format=reftable` errors (either requiring Git with `--ref-format=reftable`, or at minimum verifying stderr specifically reports an unsupported `--ref-format` option before skipping).
- Add consistent `is_root()` guards to `tests/integration/inspect.rs:14-152`, `tests/integration/inspect.rs:395-455`, and `tests/integration/store_mutations.rs:75-97`, and restore directory/file modes before asserting (as `store_mutations.rs:86` does) or via a small panic-safe drop guard.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
