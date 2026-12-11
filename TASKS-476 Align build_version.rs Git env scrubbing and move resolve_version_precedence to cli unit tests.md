# TASKS-476: Align build_version.rs Git env scrubbing and move resolve_version_precedence to cli unit tests

Status: active

## Description

Source: `TASKS-456` (Test Suite Findings 4 and 6 partial).

## Problem

1. In `src/build_version.rs:289-325`, `run_git`'s `isolated_home` branch omits `GIT_CONFIG`, `GIT_ATTR_NOSYSTEM=1`, `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` that `tests/fixtures/mod.rs:24-69` and `src/lib.rs:24-70` scrub, leaving `tests/integration/build_version.rs` partially exposed to host Git environment variables (ADR-0011).
2. `tests/integration/build_version.rs:12` defines a local `fn run_git` shadowing `fixtures::run_git`.
3. `tests/integration/build_version.rs:43-71` (`resolve_version_precedence`) tests pure unit logic (`tasks::cli::resolve_version` in `src/cli/mod.rs`) inside an integration test file.

## Fix Approach

- Align `src/build_version.rs:306-320` with the full `GIT_*` scrubbing list in `tests/fixtures/mod.rs` / `src/lib.rs`.
- Rename `tests/integration/build_version.rs:12` `fn run_git` to `run_git_fixed_date`.
- Relocate `resolve_version_precedence` from `tests/integration/build_version.rs:43-71` into `src/cli/mod.rs`'s `#[cfg(test)] mod tests`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
