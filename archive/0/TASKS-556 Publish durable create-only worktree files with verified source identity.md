# TASKS-556: Publish durable create-only worktree files with verified source identity

Status: merged

## Description

## Problem

TASKS-532 follow-up at `4c25a66`. `src/safe_fs.rs::write_worktree_file_durable` writes and syncs a temporary file, but closes its descriptor and links its name, leaving the name's source identity unverified through publication. It also introduces a hard-link requirement on worktree filesystems that previously supported exclusive creation. Mirror installation in `src/store/commit.rs` can fail after advancing the metadata ref or removing an archive source.

## Acceptance

- Publish the verified, synced file without replacing an existing target. Prefer a supported atomic no-replace installation from protected staging or a verified descriptor. Preserve exclusive collision behavior, no-follow parent checks, cleanup, permissions, and bottom-up directory sync ordering.
- Avoid requiring hard links where the supported platform provides an atomic no-replace rename. On an unsupported filesystem, fail before advancing the metadata ref or removing a source; do not silently fall back to a partial-copy publication.
- Test source identity, target collisions, and the ordering on unsupported publication via a deterministic seam if the host lacks a suitable test filesystem. Keep POSIX wrappers in `src/sys/` and follow ADR-0010/0014.

## Verification

Run safe filesystem, store mutation, and archive tests, then `bin/test`, `bin/vet`, and `bin/check-format`. Record the platform coverage and anything simulated.
