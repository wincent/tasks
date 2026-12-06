# TASKS-311: Fix checkout, durability, process pipe, inspect, worktree, and store edge cases

Status: merged
Topic: rust

## Description

Address Medium and Low edge-case findings across src/sparse_merge.rs, src/worktrees.rs, src/inspect.rs, src/state.rs, src/process.rs, and src/store/mod.rs:

1. **Checkout & worktree materialization (src/sparse_merge.rs, src/worktrees.rs):** Handle Mode::COMMIT submodules as empty directories instead of calling find_blob, guard against symlinked parent directories and .git path components during file writes, and preserve untouched EntrySnap Stat metadata in apply_sparse_plan.
2. **Atomic write temp names & empty parent (src/state.rs):** Add an AtomicU64 counter with EEXIST retry in atomic_write_inner and normalize empty parent() to Path::new(".") so bare relative paths succeed.
3. **Avoid stdin/stdout pipe deadlock (src/process.rs):** Feed stdin_data on a scoped writer thread in run_captured while draining stdout/stderr concurrently.
4. **Inspect unreadable paths (src/inspect.rs):** Validate readability for literal_paths prefixes too and emit/propagate STATUS_WT_UNREADABLE cleanly.
5. **Non-UTF-8 worktree link bytes & attached reflog (src/worktrees.rs):** Write raw OsStr::as_bytes() into gitdir/.git files instead of lossy .display(), and write an initial logs/HEAD reflog entry in add_attached_worktree when core.logAllRefUpdates permits.
6. **Store validation (src/store/mod.rs):** Filter TaskStore::committed_topics by self.config.prefix and reject duplicate filenames within a single store_artifacts batch.

Verify with bin/check-format, bin/vet, and bin/test.

## Merged (2026-12-06T19:46:55Z)

Merged into `rust` at `033d5c322f6b520d31dbb37e714579cad833333f`.
