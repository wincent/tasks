# TASKS-503: Enforce non-symlink crate_dir containment for license_file in bin/package-release

Status: merged

## Description

Split from `TASKS-490` (Finding 6).

## Problem

In `bin/package-release:78-92` (line 89), when collecting third-party license texts for `THIRD-PARTY-NOTICES.txt`, `[[ -n "$license_file" && -f "$license_file" ]]` follows symlinks and does not verify that `license_file` stays inside `$crate_dir` (unlike the sibling `find ... -type f` calls which do not follow symlinks). A crate manifest specifying an absolute path, `..` traversal, or a symlink for `license-file` could pull files outside `$crate_dir` into release archives.

## Fix Approach

- In `bin/package-release:78-92`, reject `license_file` values that are symlinks (`[[ -L "$license_file" ]]`), absolute paths, or contain `..` path components, and verify via canonicalization (e.g., `realpath` or Python/shell canonical path check matching portable macOS/Linux tooling already used in `bin/`) that the resolved `license_file` stays strictly inside canonical `$crate_dir`.
- Add regression test coverage in `bin/test-release` (or the appropriate script under `bin/`) exercising symlink and path-traversal `license_file` inputs.

## Verification

- `bin/test-release`
- `bin/check-format`
