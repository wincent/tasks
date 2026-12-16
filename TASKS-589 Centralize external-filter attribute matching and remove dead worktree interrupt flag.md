# TASKS-589: Centralize external-filter attribute matching and remove dead worktree interrupt flag

Status: merged

## Description

### Problem

1. **Repeated external-filter attribute matching across 6 sites**: The ADR-0008 fail-closed check rejecting configured external Git filters (`clean`, `smudge`, `process`) is hand-repeated in six places: `src/inspect.rs:1382-1425`, `src/store/crud.rs:368-418`, `src/store/commit.rs:893-945`, `src/sparse_merge.rs:2120-2170`, `src/sparse_merge.rs:2357-2372` (`check_worktree_path_clean`), and `src/worktrees.rs:452-505`. Four sites inspect clean-side ops (`clean` | `process`) and two inspect smudge-side ops (`smudge` | `process`), with distinct attribute selections and caller-specific error types.
2. **Dead interrupt flag (`src/worktrees.rs:1012-1014`)**: `materialize_worktree_with_frozen_config` allocates `let should_interrupt = AtomicBool::new(false); let _ = &should_interrupt;` and never uses it.

### Desired behavior

- **Typed external-filter matching helpers in `src/worktrees.rs`**:
  - Alongside `configured_external_filters`, add a small `pub(crate)` enum `ExternalFilterDirection { Clean, Smudge }` (matching `["clean", "process"]` for `Clean` and `["smudge", "process"]` for `Smudge`), a `pub(crate)` helper `matched_external_filter(attr_out, external_filters, direction) -> Option<String>` (extracting the `filter` attribute match and checking whether the configured driver defines any forbidden op for `direction`), and an error-formatting helper `external_filter_error(path, driver) -> String` where wording is shared.
  - Do **not** build a monolithic attribute-stack loop wrapper: each of the six callers legitimately differs in which attributes it selects (e.g., `store/commit.rs:893` selects 5 attributes and reuses its stack; `worktrees.rs:452` also checks `working-tree-encoding`), `AttrSource`, and error handling (`store/crud.rs:368` accumulates into a `path_errors` map; `sparse_merge.rs` returns `SparseMergeError`).
  - Update all six call sites (`src/inspect.rs:1382`, `src/store/crud.rs:368`, `src/store/commit.rs:893`, `src/sparse_merge.rs:2120`, `src/sparse_merge.rs:2357`, `src/worktrees.rs:452`) to call `matched_external_filter` with the explicit `ExternalFilterDirection::Clean` (inspect, crud, commit, sparse_merge `check_worktree_path_clean`) or `ExternalFilterDirection::Smudge` (sparse_merge `plan_sparse_transition`, worktrees) variant.
- **Dead flag cleanup (`src/worktrees.rs:1012-1014`)**:
  - Remove the unused `should_interrupt` `AtomicBool` binding (and its `AtomicBool` import if no longer used in `src/worktrees.rs`).

### Invariants

- Preserve exact Clean vs Smudge op checking at all six sites (never widen a Clean-only check to reject Smudge-only drivers, or vice versa).
- Preserve all existing error types, error messages, attribute stacks, and `working-tree-encoding` checks.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`, ensuring `tests/integration/excludes_attributes_preflight.rs` and `src/sparse_merge.rs` filter tests pass without changes to expectations.
