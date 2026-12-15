# TASKS-477: Add unconditional synthesized reftable rejection test and explicit skip notices in sha256_and_reftable.rs

Status: merged

## Description

Source: `TASKS-456` (Test Suite Finding 8 partial).

## Problem

In `tests/integration/sha256_and_reftable.rs:596-604`, the live `git init --ref-format=reftable` test silently `continue`s when the host `git` does not support `--ref-format=reftable`, while part 2 (`sha256_and_reftable.rs:635-652`) tests synthesized format v2 and unknown extensions without an unconditional synthesized `[extensions] refStorage = reftable` case. As a result, reftable fail-closed rejection is silently untested on Git < 2.45.

## Fix Approach

- Add an unconditional synthesized `[extensions] refStorage = reftable` case in `tests/integration/sha256_and_reftable.rs:635-652` so reftable fail-closed rejection is always exercised regardless of host Git version.
- Emit an explicit `eprintln!` diagnostic when the live `git init --ref-format=reftable` check is skipped due to older host Git.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
