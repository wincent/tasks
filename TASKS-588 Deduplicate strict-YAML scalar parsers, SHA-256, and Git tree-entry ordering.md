# TASKS-588: Deduplicate strict-YAML scalar parsers, SHA-256, and Git tree-entry ordering

Status: active

## Description

### Problem

Three low-level utilities are hand-duplicated across the crate instead of sharing existing in-crate or `gix` implementations:

1. **Duplicated strict-YAML scalar helpers (`src/store/task.rs:425-621` vs `src/config.rs:430-686`)**: `src/store/task.rs` already imports `crate::config::format_yaml_scalar`, but duplicates `parse_single_quoted`, `parse_double_quoted`, `parse_hex_escape`, and `check_trailing_comment`. The copies have already drifted: `src/config.rs:647-666` slices raw bytes and formats unknown non-ASCII escapes with `other as char` (producing corrupted Latin-1 output), whereas `src/store/task.rs:554` properly iterates via `char_indices()`.
2. **Hand-rolled SHA-256 (`src/cli/workflow/sessions.rs:220-302`)**: An 83-line FIPS 180-4 SHA-256 implementation exists only for `checkout_session_path` (`sessions.rs:164`) and `legacy_session_launch_path` (`sessions.rs:342`), even though `gix` already enables the `sha256` feature (`Cargo.toml:14`) and `src/store/crud.rs:843-851` uses `gix::hash::hasher(gix::hash::Kind::Sha256)`.
3. **Hand-rolled Git tree-entry comparators (`src/history.rs:174-199`, `src/transactions.rs:1073-1097`)**: `cmp_tree_entries` (4 callers in `src/history.rs`) and `cmp_tree_entry` (5 callers in `src/transactions.rs`) reimplement Git's canonical tree sort order, which `gix::objs::tree::name_order` already provides and `src/sparse_merge.rs` already uses (`L381`, `L494`, `L804`, `L2881`).

### Desired behavior

- **Strict-YAML scalar primitives (`src/config.rs`, `src/store/task.rs`)**:
  - Do **not** unify `parse_config_line` (`src/store/task.rs:444`) with `parse_mapping_line` (`src/config.rs:430`). Those two line parsers intentionally enforce different grammars (3-level nested sections with valueless headers like `models:` in `src/config.rs` vs flat required-value `.tasks.yml` in `src/store/task.rs`, distinct key whitespace / `,`/`]`/`}` handling, and distinct test-asserted error strings in `src/store/task.rs:1802` and `src/config.rs:1067`).
  - Expose only the four genuinely identical scalar primitives as `pub(crate)` in `src/config.rs` alongside `format_yaml_scalar`: `parse_single_quoted`, `parse_double_quoted`, `parse_hex_escape`, and `check_trailing_comment`.
  - Use `src/store/task.rs`'s `char_indices()`-based `parse_double_quoted` implementation as the shared version so unknown non-ASCII escapes in `src/config.rs` format the full Unicode scalar value rather than a raw UTF-8 lead byte cast via `other as char`.
  - Delete the duplicated copies in `src/store/task.rs` and call the `pub(crate)` helpers from `crate::config`.
  - Preserve all existing error messages and grammar rules for both user config and `.tasks.yml`, and add a unit test in `src/config.rs` covering an unknown non-ASCII escape (e.g., `\é`) to lock in the UTF-8 formatting fix.
- **SHA-256 (`src/cli/workflow/sessions.rs`)**:
  - Replace the 83-line `sha256` body with `gix::hash::hasher(gix::hash::Kind::Sha256)` (update with input bytes, `try_finalize()`, and lowercase hex encoding).
  - Do **not** use `gix::objs::compute_hash`, which prepends a Git object header (`blob <len>\0`).
  - Keep `json_escape_ascii` unchanged (required for legacy ASCII-escaped session pointer compatibility) and keep the existing FIPS 180-4 and legacy-pointer vector tests (`sessions.rs:704`) passing byte-for-byte.
- **Git tree-entry sort order (`src/history.rs`, `src/transactions.rs`)**:
  - Replace `cmp_tree_entries` in `src/history.rs:174-199` and `cmp_tree_entry` in `src/transactions.rs:1073-1097` with `gix::objs::tree::name_order` (matching `src/sparse_merge.rs`'s usage with `entry.mode.is_tree()`).

### Invariants

- Zero new crate dependencies (`Cargo.toml` unchanged).
- Exact byte-for-byte parity on session hash paths, Git tree sort ordering, and existing config/task YAML error messages (aside from the UTF-8 scalar formatting fix on unknown non-ASCII escapes in `src/config.rs`).

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
