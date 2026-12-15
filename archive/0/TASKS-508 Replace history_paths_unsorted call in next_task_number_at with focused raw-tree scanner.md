# TASKS-508: Replace history_paths_unsorted call in next_task_number_at with focused raw-tree scanner

Status: merged

## Description

Split from `TASKS-489` (Finding 2).

## Problem

`TaskStore::next_task_number_at` (`src/store/crud.rs:39-184`, line 148, called on every `tasks create` and `tasks go`) invokes `history_paths_unsorted(self.opened, &tips, "", 2)` (`src/history.rs:229-345`). Because every commit on `refs/heads/tasks` produces a new root tree OID and every archive commit produces a new `archive/<bucket>` tree OID (up to `ARCHIVE_BUCKET_SIZE = 1000`, yielding O(B^2) entries per bucket across single-ticket archives), `collect_tree_paths` decodes every entry on every commit, allocates a `String`, and hashes it into `HashSet<String>`. Passing `directory = "", depth = 2` also walks `storage/` and `storage/<ID>/` artifact subtrees across history even though `next_task_number_at` (`src/store/crud.rs:158`) discards everything outside root and valid archive buckets. Measured `tasks create` latency reaches 362ms wall (310ms user) at 4,050 commits.

## Fix Approach

- Keep `pub fn history_paths_unsorted` in `src/history.rs` intact for its existing library and test contracts.
- Add a focused raw-tree scanner for `next_task_number_at` in `src/store/crud.rs` (using safe `gix` tree iteration, no `unsafe`, no new dependencies) that:
  1. Walks only the root tree and `archive/<valid_bucket>/` subtrees (never descending into `storage/` or other directories), deduplicating visited tree OIDs in `HashSet<gix::ObjectId>` without allocating `(ObjectId, String, usize)` keys.
  2. Parses ticket prefixes and numbers directly from `TreeRefIter` `&[u8]` filenames to compute `max_num`, preserving overflow-error semantics on `self.config.prefix` and retired-number/prefix-change invariants with zero per-entry `String` allocations and no `HashSet<String>`/`Vec<String>` of all historical paths.
- Verify against existing tests in `tests/integration/store_listing_history.rs` and add unit coverage in `src/store/crud.rs` for retired numbers, archived buckets, ignored `storage/` entries, prefix changes, and overflow handling.

## Verification

- `bin/test` (including `cargo test --test integration store_listing_history` and full suite)
- `bin/vet`
- `bin/check-format`
