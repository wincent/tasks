# TASKS-495: Validate ownership before reading unowned regular .git files and .git directories

Status: active

## Description

Split from `TASKS-490` (Finding 1).

## Problem

In `src/discovery.rs:1281` (`probe_directory`), the `.git` symlink branch (lines 1291-1315, tested by `dot_git_symlink_validates_ownership_before_following_target`) validates ownership of `cur`, `.git`, and target before reading, but the `ft.is_file()` (line 1283) and `ft.is_dir()` (line 1286) branches do not. An attacker-owned directory with a regular `.git` file `gitdir: /arbitrary/path` causes `probe_git_dir_from_gitfile` (`src/discovery.rs:1132-1178`) to read `.git`, stat `/arbitrary/path`, and open/read `<target>/HEAD`, `<target>/commondir`, and `<target>/gitdir` before Step 3 ownership checks (`src/discovery.rs:1546`), surfacing distinct target-existence/type/size errors and failing with metadata errors before ownership rejection, violating `docs/adrs/0008-security-trust-boundaries.md`. The same pre-ownership reads occur in `probe_dot_git_dir` (`src/discovery.rs:1180-1208`).

## Fix Approach

- In `probe_directory` (`src/discovery.rs`), validate ownership (with `safe_directory_allows` fallback on `canon_cur`) of `canon_cur` and `canon_cur.join(".git")` before invoking `probe_git_dir_from_gitfile` or `probe_dot_git_dir`.
- Inside `probe_git_dir_from_gitfile`, validate ownership of the parsed `target_dir` (and `common_dir`) before reading `HEAD`, `commondir`, or `gitdir` or statting `objects`/`refs`.
- Preserve early non-blocking rejection of FIFOs and non-regular `.git`/`HEAD` entries expected by existing discovery tests.
- Add integration tests in `tests/integration/discovery.rs` mirroring `dot_git_symlink_validates_ownership_before_following_target` for unowned regular `.git` files and unowned `.git/` directories.

## Verification

- `bin/test` (specifically `cargo test --test integration discovery` and full suite)
- `bin/vet`
- `bin/check-format`
