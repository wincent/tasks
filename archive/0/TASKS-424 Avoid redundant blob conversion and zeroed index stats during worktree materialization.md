# TASKS-424: Avoid redundant blob conversion and zeroed index stats during worktree materialization

Status: merged

## Description

Origin: `TASKS-404` (Findings 3 and 4), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. `preflight_worktree_tree` (`src/worktrees.rs:372-457`) queries `attr_outcome` for `["filter", "working-tree-encoding", "text", "eol", "ident"]` (lines 389-395), checks only `"filter"`, and then unconditionally calls `repo.find_blob(entry.id)` and `pipeline.convert_to_worktree(...)` for every regular file in the repository (lines 427-454) and discards the output right before `materialize_worktree_with_frozen_config` (`src/worktrees.rs:753-823`) decompresses and converts every blob a second time. With external drivers disabled (`drivers: Vec::new()`), `convert_to_worktree` can only fail validation when `working-tree-encoding` is set on the entry or `core.safecrlf` is `CrlfRoundTripCheck::Fail`.
2. `materialize_worktree_with_frozen_config` (`src/worktrees.rs:695-832`) writes `<wt_admin>/index` from `source_repo.index_from_tree(&tree_id)` with zeroed `Stat::default()` on every entry. Because `stat_matches_index_entry` (`src/inspect.rs:721-743`) and `gix-status` treat zeroed stats as unverified and `tasks` never refreshes the index on read-only checks, every subsequent cleanliness check (`launch.rs:890`, `merge.rs:426,439,478,728`, `cleanup.rs:766,827`) opens, filters, and re-hashes every tracked file in the repository.

## Fix Approach

- In `preflight_worktree_tree` (`src/worktrees.rs:372-457`), inspect the `"working-tree-encoding"` match already populated in `attr_outcome` alongside `filter_opts.crlf_roundtrip_check == gix_filter::pipeline::CrlfRoundTripCheck::Fail`, and only call `repo.find_blob` + `pipeline.convert_to_worktree` in preflight when `working-tree-encoding` is neither `Unspecified` nor `Unset`, or when `crlf_roundtrip_check == Fail`. Keep `validate_worktree_rel_path` and external `filter` refusal for all entries.
- Return `std::fs::Metadata` from `write_worktree_file` in `src/safe_fs.rs` (or a small sibling helper using `file.metadata()` / `fstat` on the already-open FD after writing and setting permissions, with zero `unsafe` or extra path lookups) and populate `entry.stat` (`mtime`, `ctime`, `dev`, `ino`, `uid`, `gid`, `size`) on materialized entries before writing `<wt_admin>/index` in `materialize_worktree_with_frozen_config`, keeping racy-git protection intact.
- Add or extend tests in `tests/integration/worktrees.rs` verifying preflight encoding/safecrlf rejection and populated non-zero index stats on newly materialized worktrees.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
