# TASKS-420: Ensure ADR-0010 fsync and directory-sync durability in tasks worktree mirroring and linked worktree admin files

Status: merged

## Description

Origin: `TASKS-406` (Finding 7), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Two write paths omit the write-then-`sync_all`-then-directory-sync durability ordering required by `docs/adrs/0010-crash-safety-and-batched-durability.md`:

1. In `sync_checked_out_worktree_spec` (`src/store/commit.rs:536-563`), `create_only` mirrored files (`create_task`, `move_tasks`, `archive_planned_tasks`, `store_artifacts`) are written via `write_worktree_file` (`src/safe_fs.rs:471-496`) without `sync_all()` or parent-directory syncs before writing the updated Git index (`current.write(...)` at line 591); `create_only == false` upserts call per-file `atomic_write` instead of batching directory syncs via `DurableBatch`; and `install_alias_rename` (`src/store/commit.rs:961-1085`) fsyncs the temp file but omits `sync_directory(parent_dir)`.
2. In `src/worktrees.rs:562-578,663-683,843-852`, `write_new_file` writes linked worktree admin files (`commondir`, `gitdir`, `<dest>/.git`, `HEAD`, `logs/HEAD`) without `sync_all()` or parent-directory syncs, so a power loss right after `tasks init` or `tasks run` can leave zero-byte admin files that trip fail-closed worktree checks.

## Fix Approach

- In `sync_checked_out_worktree_spec` (`src/store/commit.rs:536-563`), flush created file descriptors with `sync_all()` (via a durable option or sibling helper in `src/safe_fs.rs` if needed), use `DurableBatch` for `create_only == false` upserts, and batch-sync unique touched parent directories (including in `install_alias_rename`) before writing the updated index.
- In `src/worktrees.rs:843-852`, call `f.sync_all()` in `write_new_file` and call `state::sync_directory` on `wt_admin` (plus `wt_admin/logs` when created) and `abs_dest` after installing the linked worktree admin files.
- Keep `bin/test` and `src/store/commit.rs` / `tests/integration/store_mutations.rs` coverage passing, adding focused unit/integration assertions where appropriate.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
