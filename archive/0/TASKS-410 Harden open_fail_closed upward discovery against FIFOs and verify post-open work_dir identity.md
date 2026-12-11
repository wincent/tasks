# TASKS-410: Harden open_fail_closed upward discovery against FIFOs and verify post-open work_dir identity

Status: merged

## Description

Origin: `TASKS-405` (Findings 1 and 6), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. `open_fail_closed` (`src/discovery.rs:958`, step 2) calls `gix::discover::upwards_opts(&abs_start, disc_opts)` before ownership validation (step 3) and before `safe_fs::read_bounded_regular_file` checks on `commondir` (step 5) and `HEAD` (step 6). Locked `gix-discover-0.58.0` opens `.git` gitfiles, `HEAD`, `commondir`, and `gitdir` with plain blocking `std::fs::File::open` without `O_NONBLOCK`, `O_NOFOLLOW`, or `is_file()` verification. An untrusted directory with a FIFO at `.git/HEAD`, `.git/commondir`, or `.git/gitdir` (or referenced by a `.git` gitfile) therefore hangs `tasks` indefinitely before ownership or `safe_fs` checks run, violating `docs/adrs/0008-security-trust-boundaries.md`.
2. `open_fail_closed` (`src/discovery.rs:983-1002,1210-1211`, steps 2 and 11) captures and post-open verifies `(dev, ino)` identity via `verify_post_open_identity` for `resolved_git_dir` and `resolved_common_dir`, but omits `resolved_workdir`. If an attacker-writable parent allows swapping `resolved_workdir` between steps 3 and 10 to a foreign-owned directory whose `.git` file points back to the same `resolved_git_dir`, post-open checks still pass.

## Fix Approach

- Replace `gix::discover::upwards_opts` in `src/discovery.rs` with an in-module upward discovery walk that honors `ceiling_dirs` and `cross_fs` (`MetadataExt::dev`), inspects `.git` and candidate bare directories via `fs::symlink_metadata`, and reads `.git` gitfiles, `HEAD`, `commondir`, and `gitdir` strictly via `safe_fs::read_bounded_regular_file` (`O_NONBLOCK`, `O_NOFOLLOW` where required, bounded) with ownership/non-blocking invariants intact. Do not add new dependencies (`docs/adrs/0005-minimize-dependency-footprint.md`) or `unsafe` code (`docs/adrs/0014-unsafe-rust-posture.md`).
- Capture `FileIdentity` for `resolved_workdir` during step 2 (`src/discovery.rs:983-1002`) and re-verify it via `verify_post_open_identity` in step 11 (`src/discovery.rs:1210-1211`).
- Add regression tests in `tests/integration/discovery.rs` covering non-blocking FIFO rejection at `.git/HEAD`, `.git/commondir`, `.git/gitdir`, and `.git` gitfile during `open_fail_closed`, plus post-open `work_dir` identity verification (using `OpenHooks` if appropriate).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
