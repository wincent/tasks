# TASKS-562: Finish isolating Rust and release test fixtures from the host environment

Status: merged

## Description

## Problem

TASKS-541/542 follow-up at `4c25a66`. `GIT_DEFAULT_HASH=sha256 bin/test-release-tag` fails because the fixture inherits the hash format, but the release protocol expects 40-hex IDs. The Rust Git fixtures in `src/lib.rs` and `tests/fixtures/mod.rs` also inherit `GIT_DEFAULT_HASH` and `GIT_DEFAULT_REF_FORMAT`, which can change signing expectations or open unsupported reftable fixtures. `CDPATH=. bin/test-release` and the standalone runners can fail because the script path captures output from `cd`. The shared fixture HOME in both Rust harnesses uses compile-time `OUT_DIR` and is chmodded at run time, requiring writable build artifacts.

## Acceptance

- Scrub Git's default hash and ref format in both Rust subprocess harnesses and the affected release fixtures; keep explicit format tests explicit.
- Make the release test runner and each standalone script's path resolution independent of `CDPATH`.
- Use isolated runtime temp storage for reusable Git HOME directories, with appropriate lifetime/cleanup. Do not write to compile-time build output at test startup or mutate process-global environment in Rust tests.

## Verification

Run both `GIT_DEFAULT_HASH=sha256 bin/test-release-tag` and `CDPATH=. bin/test-release` as well as ordinary `bin/test-release`. Run the representative Rust signing tests under the hash/ref format overrides, then `bin/test`, `bin/vet`, and `bin/check-format`.
