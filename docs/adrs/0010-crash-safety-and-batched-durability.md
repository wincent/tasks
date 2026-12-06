# ADR-0010: Crash-safety and batched filesystem durability

## Status

Accepted.

## Context

`tasks` maintains local session metadata, recovery journals, branch reservations, task Markdown files, and Git index updates on disk. Losing a file write or directory entry on crash can corrupt task state or leave metadata commits inconsistent with published Git refs.

At the same time, naive per-file durability is expensive—especially on macOS, where `File::sync_all()` invokes `F_FULLFSYNC`, a volume-wide APFS flush barrier costing several milliseconds per call. Syncing the same parent directory repeatedly during multi-file commits or bulk archive moves adds unnecessary latency.

## Decision

Preserve crash-safe write-then-sync ordering for all production mutations and batch redundant directory syncs through `state::DurableBatch`.

### Atomic file installation and permanent-inode locks

- Install durable state files by writing to a temporary file in the target directory, flushing its contents with `sync_all()`, closing it, installing it via atomic rename (`state::atomic_write`), and syncing the parent directory (`state::sync_directory`).
- Never use `atomic_write` on lock files: lock files (`state::StateLock`) rely on permanent inodes across concurrent `flock` callers and verify `(dev, ino)` identity after acquiring `flock`.

### Resumable batched directory syncs

- For multi-file writes, use `state::DurableBatch` (`atomic_write`, `sync_directories`) to flush each file's bytes before installation while deduplicating and deferring parent-directory syncs into a single pass executed before publishing any Git ref or state that depends on those files.
- Remove a directory from a `DurableBatch`'s pending queue and deduplication set only after its `sync_directory` succeeds, so retrying `sync_directories` after a partial failure resumes at the failed directory and still flushes remaining directories.

### Atomic metadata commits and safe case-only renames

- Publish task metadata updates, archive/unarchive moves, and title renames as atomic Git commits on `refs/heads/tasks` via CAS `RefTransaction` before mirroring updates to any checked-out `tasks` worktree, so interruptions never leave partial archive moves or clobbered case-only renames.

## Consequences

Production metadata commits, session updates, and bulk archive moves preserve crash-safety guarantees while eliminating redundant directory flushes.

The trade-offs are maintaining `state::DurableBatch` and ensuring callers always invoke `sync_directories` before ref publication.
