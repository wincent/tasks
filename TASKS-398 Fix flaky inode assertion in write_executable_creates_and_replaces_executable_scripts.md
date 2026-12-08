# TASKS-398: Fix flaky inode assertion in write_executable_creates_and_replaces_executable_scripts

Status: active

## Description

## Problem

`test_common_tests::write_executable_creates_and_replaces_executable_scripts` in `src/lib.rs:346` fails intermittently on Linux with `assertion left != right failed` where `meta1.ino() == meta2.ino()` (for example `left: 8539558`, `right: 8539558`).

`write_executable` (`tests/common/mod.rs:642`) replaces an existing script via `install -m 0755 -- <staged> <path>`, which unlinks the existing destination before creating the new file with `open(..., O_CREAT | ...)`. Because the test holds no open file descriptor or hard link to `v1` across the second `write_executable` call, unlinking `-run.sh` immediately frees `v1`'s inode and allows Linux filesystems that recycle freed inodes (such as ext4, XFS, and tmpfs) to allocate the same inode number for `v2`.

## References

- `src/lib.rs:329-356` (`test_common_tests::write_executable_creates_and_replaces_executable_scripts`)
- `tests/common/mod.rs:642-674` (`write_executable`)
- Commit `b36e2ea` (`test: avoid Linux ETXTBSY race when writing executable test scripts`)

## Fix Approach

- Keep a read-only `fs::File::open(&script)` handle open across the second `write_executable` call in `write_executable_creates_and_replaces_executable_scripts` so `v1`'s inode remains live and cannot be recycled by the filesystem while `v2` is created.
- Verify `assert_ne!(meta1.ino(), meta2.ino())` while the handle is still open, and read from the pinned handle after the overwrite to confirm `v1`'s original contents (`"#!/bin/sh\nprintf 'v1'\n"`) remain intact, directly proving `write_executable` replaced the inode rather than overwriting it in place.
- Check whether any other tests in the repo assert inode inequality across unlink/recreate without pinning the original inode.

## Verification

- `cargo test --lib test_common_tests::write_executable_creates_and_replaces_executable_scripts`
- `bin/test`
- `bin/vet`
- `bin/check-format`
