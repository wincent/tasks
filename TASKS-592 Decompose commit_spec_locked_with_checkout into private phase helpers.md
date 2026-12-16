# TASKS-592: Decompose commit_spec_locked_with_checkout into private phase helpers

Status: active

## Description

### Problem

`commit_spec_locked_with_checkout` (`src/store/commit.rs:78-574`) is a 497-line function reaching brace depth 9 (notably inside the ~270-line `CheckoutPlan::CheckedOut` arm and the ~95-line APFS case-only/hardlink rename alias probe at `L374-456`). Interleaving all eight commit/preflight phases inline obscures the critical preflight-before-commit invariant.

### Desired behavior

- Decompose `commit_spec_locked_with_checkout` **in place** inside `src/store/commit.rs` into focused private phase helpers (keeping all commit and checked-out worktree mirroring co-located in `src/store/commit.rs` per ADR-0010 and ADR-0015), such as:
  - `preflight_checked_out_worktree(&self, wt, &spec, ...)` covering Step 7's `CheckoutPlan::CheckedOut` checks (index flag checks, `IndexPreflight`, parent symlink checks, rename alias probing, archive-move checks, and mandatory-untracked status auditing) — Step 7 borrows `&self`, `&wt`, and `&spec` immutably.
  - `preflight_rename_target(&self, wt, ren, &index_preflight)` isolating the APFS case-only / hardlink rename alias probe (`L374-456`) to flatten the depth-9 nesting.
  - Additional small private phase helpers for pre-commit tree/filter validation or archive-move preflight where they clarify the numbered stages of the top-level coordinator.

### Invariants

- **Preflight-before-commit**: Steps 1-7 MUST complete without error before any `write_blob` or `RefTransaction::prepare`/`commit` executes in Step 8.
- **Filter check before materialization**: Prospective external-filter validation (Step 6) MUST still run before `ensure_checkout_locked_validated` so filter refusal never materializes `tasks/`.
- **`head_id` update ordering**: `self.head_id = cur_head` (`src/store/commit.rs:178`) MUST still occur before Step 7's `read_working` / `BatchTicketReader::new(self, ...)`.
- Pure refactoring: zero behavioral, error-message, or visibility changes.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
