# TASKS-534: Lowercase legacy dot-separated Git config subsections in parse_config_bytes_safe

Status: blocked

## Description

## Problem

In `src/discovery.rs:169-188` (`parse_config_bytes_safe`), `EventRef::SectionHeader` extracts `subsection_name_original(backing)` while ignoring `separator`. Per `git-config(1)`, legacy dot-separated headers (`[gpg.SSH]`, `[branch.Main]`, `[filter.LFS]`, `[merge.Custom]`) lowercase their subsection name (`gpg.ssh.*`, `branch.main.*`, `filter.lfs.*`, `merge.custom.*`), whereas modern quoted headers (`[section "SubSection"]`) preserve case. Because legacy dot-separated subsections retain mixed case, `parse_signing_policy` (`src/signing.rs:80-94`), `check_cleanup_merge_config` (`src/transactions.rs:1023-1046`), external filter/merge-driver detection, and `build_gix_config_from_records` (`src/discovery.rs:2123-2125`) fail to match Git's config semantics.

## Fix Approach

- In `src/discovery.rs:169-188` (`parse_config_bytes_safe`), match `separator` on `EventRef::SectionHeader`: when `separator == Some(BStr::new(b"."))`, lowercase the subsection name with `.to_ascii_lowercase()`, while keeping modern quoted subsections case-preserving.
- Add unit tests in `src/discovery.rs` verifying that legacy dot-separated headers (`[gpg.SSH]`, `[branch.Main]`, `[filter.LFS]`, `[merge.Custom]`) are lowercased while modern quoted headers (`[branch "Main"]`, `[gpg "SSH"]`) preserve case.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
