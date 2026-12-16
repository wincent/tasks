# TASKS-593: Decompose publish_merge and merge_task_locked in src/cli/workflow/merge.rs

Status: merged

## Description

### Problem

In `src/cli/workflow/merge.rs`, `publish_merge` (`L748-1143`, 396 lines, 18 positional parameters) and `merge_task_locked` (`L1286-1554`, 269 lines, brace depth 7) pack multi-phase lock/retry/hook choreography into long functions with heavy parameter drilling (`build_merge_commit` at `L510` also takes 14 parameters) and duplicated concurrent-destination-advance handling (`L798-824` and `L928-950`).

### Desired behavior

- Introduce small private borrowed context structs in `src/cli/workflow/merge.rs` (e.g., `MergeContext<'a>` / `MergeTarget<'a>`) to eliminate positional parameter drilling across `publish_merge`, `build_merge_commit`, and their internal helpers, removing unnecessary `#[allow(clippy::too_many_arguments)]` attributes in `merge.rs`.
- Unify the two **genuinely identical** concurrent-destination-advance branches — Site 1 (`L798-824`) and Site 2 (`L928-950`), both of which hold only `merge.lock`, already resolved `current_dest_tip != dest_tip`, check `is_ancestor` + `verify_metadata_still_unchanged` under lock *before* checking `MAX_DEST_RETRIES`, and return `AlreadyMerged` even on the last retry — into one private helper taking `merge_lock: StateLock` by value.
- **Do not conflate Site 3 (`L1007-1029`) with Sites 1 & 2**: Site 3 holds *both* `metadata_lock` and `merge_lock`, drops both locks first, checks `dest_attempt == MAX_DEST_RETRIES` *before* resolving `dest_tip` or checking `is_ancestor`, and runs `is_ancestor` unlocked. Preserve Site 3's exact lock-drop and retry-limit semantics unchanged.
- Decompose `publish_merge` in place into clear private phase helpers (e.g., unlocked Phase 1 merge candidate prep vs locked Phase 2 publication), and extract `record_merge_failure` from `merge_task_locked` (`L1432-1505`).

### Invariants

- Strictly preserve ADR-0009 lock ordering (`merge.lock` -> `metadata_lock` -> ref locks) and lock scopes.
- Never hold `merge.lock` or `metadata_lock` across user hooks.
- Pure refactoring: zero behavioral, retry-count, or error-message changes.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`, ensuring all merge concurrency, signing, hook, and auto-removal integration tests pass (`tests/integration/merge*.rs`).
