# TASKS-411: Reject symlinks and non-regular metadata files in src/worktrees.rs

Status: active

## Description

Origin: `TASKS-405` (Finding 2), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Both `read_symbolic_head_branch` (`src/worktrees.rs:156-162`) and `inspect_worktree_registration` (`src/worktrees.rs:206-263`) pass `no_follow = false` to `read_bounded_regular_file`, contradicting `docs/adrs/0008-security-trust-boundaries.md` and sibling metadata readers (`src/discovery.rs`, `src/sparse_merge.rs:722`, `src/transactions.rs`). Additionally, `inspect_worktree_registration` checks `wt_admin.join("HEAD")` and `wt_admin.join("commondir")` with `Path::exists()` (lines 258 and 261), which follows symlinks and accepts non-regular files. A symlink at `<common_dir>/worktrees/<name>/gitdir` pointing to an arbitrary local regular file is read (up to 64 KiB) and surfaced via `wt.path.display()` in caller error messages (`src/store/bootstrap.rs:133`, `src/cli/workflow/merge.rs:64`, `src/cli/workflow/cleanup.rs:186`).

## Fix Approach

- Pass `no_follow = true` to `read_bounded_regular_file` in both `read_symbolic_head_branch` (`src/worktrees.rs:158`) and `inspect_worktree_registration` (`src/worktrees.rs:208`).
- Replace `Path::exists()` checks on `wt_admin.join("HEAD")` and `wt_admin.join("commondir")` (`src/worktrees.rs:258,261`) with `fs::symlink_metadata` requiring `meta.file_type().is_file()`.
- When `gitdir` validation fails in `inspect_worktree_registration`, avoid returning untrusted file bytes as `wt.path` so callers cannot echo arbitrary file contents in error diagnostics.
- Add regression tests in `tests/integration/worktrees.rs` covering symlinked `HEAD`, `commondir`, and `gitdir` under `.git/worktrees/<name>/` and confirming target file contents are never echoed.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
