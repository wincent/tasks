# TASKS-580: Flush WorktreeDurableBatch directories in deepest-first bottom-up order

Status: active

## Description

Follow-up to TASKS-568, reviewed at `0f989b8`. In `src/safe_fs.rs`, `WorktreeDurableBatch::record_dir_fd` and `WorktreeDurableBatch::sync_directories` flush `pending_sync` in first-insertion FIFO order rather than strictly deepest-first (bottom-up) order across multi-directory batches. When a batch creates multiple subdirectories at different times—for example, archiving across buckets (`archive/0/T-1.md` then `archive/1000/T-1000.md`) or writing a top-level file before creating a subdirectory (`T-1.md` then `archive/0/T-2.md`)—a parent directory (`archive` or `.`) can be enqueued and synced before a newly created child directory (`archive/1000` or `archive/0`). Although `verify_published_destinations_synced` still requires all pending syncs to finish before deletes run, syncing parents before children weakens ADR-0010 bottom-up durability ordering if a crash occurs mid-flush.

## Acceptance

- Track directory depth (relative to the worktree root) in `WorktreeDurableBatch` and flush pending directories in descending depth order (deepest child directories before their parents), keeping each directory in the pending set until its `sync_all` succeeds so partial failures remain resumable.
- Preserve deduplication, pinned descriptor identity checks, and `verify_published_destinations_synced` preconditions before deletes.
- Add deterministic unit tests in `src/safe_fs.rs` (via the existing sync test seam) covering multi-bucket (`archive/0/` + `archive/1000/`) and mixed-depth (root + nested subdirectory) batches to assert deepest-first sync ordering and resumable retry after a partial sync failure.

## Verification

Run `cargo test --lib safe_fs::tests` and `cargo test --lib store::commit::tests`, then `bin/test`, `bin/vet`, and `bin/check-format`.
