# TASKS-391: Harden status_and_index_audit stat identity, racy-git fallback, and core.symlinks=false readability

Status: active

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/inspect.rs:721-731` (`stat_matches_index_entry`)
- `src/inspect.rs:750-790` (`inspect_tracked_entry_readability`)
- `src/inspect.rs:805-865` (`status_and_index_audit`)
- `tests/integration/hardening_regressions.rs`

## Problem

1. `stat_matches_index_entry` checks `(mtime, ctime, size, ino)` without checking `(dev, uid, gid)` or guarding against the racy-git window (`entry.stat.ctime >= index.timestamp()`). On coarse-timestamp filesystems (such as Linux `ext4`/`tmpfs` jiffy clocks or 1 s filesystems), adding a deny-read ACL in the same tick as `.git/index` creation leaves `ctime` equal to `entry.stat.ctime` and skips `open_regular_file`, allowing `gix-status` to abort on `PermissionDenied` instead of emitting `STATUS_WT_UNREADABLE`. Omitting `(meta.dev() as u32) == stat.dev` also permits 32-bit truncated inode collisions across mounts.
2. `inspect_tracked_entry_readability` (`line 750`) skips `Mode::SYMLINK` even when `core.symlinks = false`. In `gix-status 0.38.0`, when `core.symlinks = false`, a `Mode::SYMLINK` entry is read from disk via `std::fs::File::open`, so an unreadable (`chmod 000`) symlink-as-regular-file bypasses `STATUS_WT_UNREADABLE` preflight and aborts with `PermissionDenied`.

## Fix Approach

- Extend `stat_matches_index_entry` to also verify `(meta.dev() as u32) == stat.dev && meta.uid() == stat.uid && meta.gid() == stat.gid`, and compare `entry.stat.ctime` against `index.timestamp()` so racy-git entries always fall back to `open_regular_file`.
- Read `core.symlinks` from `opened.effective_records` in `status_and_index_audit` and include `Mode::SYMLINK` in `inspect_tracked_entry_readability` when `!symlinks`.
- Add unit tests in `src/inspect.rs` for `dev`/`uid`/`gid` mismatches and racy-git `index.timestamp()` fallback, plus a regression test in `tests/integration/hardening_regressions.rs` for an unreadable `chmod 000` tracked symlink under `core.symlinks = false`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
