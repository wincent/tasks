# TASKS-516: Validate ownership before reading metadata in probe_bare_candidate

Status: merged

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, missed sibling path in `TASKS-495`).

## Problem

In `src/discovery.rs:1366-1415`, `probe_bare_candidate` (called from `probe_directory` at `src/discovery.rs:1515`) was not updated to accept `check_owner` and `safe_dir_values` when `TASKS-495` hardened `.git` files and `.git/` directories. When upward discovery probes an unowned bare repository or non-`.git` worktree admin directory (such as `other-user/bare.git` or `worktrees/<name>`), `probe_bare_candidate` reads `dir/HEAD` (line 1387), `dir/commondir` (line 1407), and `dir/gitdir` (line 1408) and stats attacker-controlled `common_dir/{objects,refs}` (line 1410) before Step 3 ownership checks in `open_fail_closed` (line 1716), violating `docs/adrs/0008-security-trust-boundaries.md`.

## Fix Approach

- Pass `check_owner` and `safe_dir_values` into `probe_bare_candidate` (`src/discovery.rs:1366,1515`).
- Once `HEAD` exists and the directory looks like a repository (`(is_dir_stat(objects) && is_dir_stat(refs)) || symlink_metadata(commondir).is_ok()`, avoiding false positives on unowned non-repo ancestor directories like `/`), validate `dir` ownership via `validate_git_dir_path_ownership(dir, check_owner, safe_dir_values)?` before reading `HEAD`, `commondir`, or `gitdir`.
- Validate any resolved `commondir` ownership via `validate_optional_common_dir_ownership` (including symlink-entry ownership if `commondir` points to a symlink) before statting `common_dir/{objects,refs}`.
- Add integration tests in `tests/integration/discovery.rs` covering unowned bare repositories and unowned `commondir` targets to confirm ownership rejection precedes metadata reads and target probing.

## Verification

- `bin/test` (including `cargo test --test integration discovery` and full suite)
- `bin/vet`
- `bin/check-format`
