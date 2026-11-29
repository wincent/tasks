# ADR-0010: Crash-safety and batched filesystem durability

## Status

Accepted.

## Context

`tasks` maintains local session metadata, recovery journals, branch reservations, task Markdown files, and Git index updates on disk. Losing a file write or directory entry on crash can corrupt task state or leave metadata commits inconsistent with published Git refs.

At the same time, naive per-file durability is expensive—especially on macOS, where Go's `os.(*File).Sync()` invokes `F_FULLFSYNC`, a volume-wide APFS flush barrier costing several milliseconds per call. Syncing the same parent directory repeatedly during multi-file commits or bulk archive moves adds unnecessary latency in production and severely slows parallel test runs across unrelated packages.

## Decision

Preserve crash-safe write-then-sync ordering for all production mutations, batch redundant directory syncs through `state.Batch` and two-phase moves, and keep sync skipping strictly confined to test binaries via a `testing.Testing()`-guarded API.

### Atomic file installation and permanent-inode locks

- Install durable state files by writing to a temporary file in the target directory, flushing its contents with `state.SyncFile`, closing it, installing it via atomic rename (`AtomicWrite`) or non-replacing link (`AtomicCreate`), and syncing the parent directory (`state.SyncDirectory`).
- Never use `AtomicWrite` on lock files: lock files rely on permanent inodes across concurrent `flock` callers.

### Resumable batched directory syncs

- For multi-file writes (such as metadata commits and session state updates), use `state.Batch` (`AtomicWrite`, `AtomicCreate`, `SyncDirectories`) to flush each file's bytes before installation while deduplicating and deferring parent-directory syncs into a single pass executed before publishing any Git ref or state that depends on those files.
- Remove a directory from a `Batch`'s pending queue and deduplication map only after its `SyncDirectory` succeeds, so retrying `SyncDirectories` after a partial failure resumes at the failed directory and still flushes remaining directories.

### Two-phase archive moves and safe case-only renames

- For bulk archive and unarchive moves, link all destinations without replacement and sync every changed destination directory (including parents of newly created archive buckets) before unlinking any source file, then sync each source directory once. Track link and unlink progress so a failure in either phase rolls back in reverse order without overwriting another writer.
- For title edits that change only filename casing, perform a two-step rename with rollback so case-insensitive filesystems do not clobber or lose the ticket.

### Validation parity and test-only sync opt-out

- `SyncDirectory` must open and verify that the target descriptor is a directory in every mode, whether syncing is active or skipped, so test runs exercise the exact same path validation as production.
- Provide `state.DisableSyncForTesting()` to let high-volume test suites (`internal/cli` and `internal/store`) avoid macOS `F_FULLFSYNC` volume barriers without requiring host-level RAM disks or build tags:
  - Double-guard the opt-out with `testing.Testing()` (panicking if called outside a `go test` binary and checking `testing.Testing()` again before skipping). Importing `testing` in `internal/state` is safe in production binaries because Go 1.13+ no longer registers `flag.CommandLine` flags at package init time.
  - Never expose a runtime environment variable or CLI flag that disables fsync in production binaries.
  - Keep real `Sync()` enabled in `internal/state` unit tests and `cmd/tasks` executable tests so the real durability path remains continuously tested. See [ADR-0011](0011-test-suite-architecture-and-isolation.md) for how this fits into the broader test architecture.

## Consequences

Production metadata commits, session updates, and bulk archive moves preserve crash-safety guarantees while eliminating redundant directory flushes. Test runs remain fast and portable under plain `go test ./...` (including inside restricted sandboxes where RAM-disk setup is unavailable) without weakening production durability.

The trade-offs are maintaining the `state.Batch` and two-phase rollback machinery, ensuring callers always invoke `Batch.SyncDirectories` before ref publication, and keeping the narrow `testing` import in `internal/state` explicitly documented so it is not mistakenly removed or generalized.
