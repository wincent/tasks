# TASKS-397: Refactor tests/integration/coverage_holes.rs into focused unit and integration test modules

Status: blocked

## Description

`tests/integration/coverage_holes.rs` is a historical catch-all module created during the initial Rust port to close coverage gaps and later extended with bundled review-finding regressions. Because it groups unrelated assertions across signing, YAML config parsing, query evaluation, store mutations, merge, watch status, cleanup, XDG config discovery, and Pi session handling, it is harder to discover where behaviors are tested and encourages mega-tests that mix multiple subsystems.

## References

- `tests/integration/coverage_holes.rs`
- `tests/integration.rs`
- Existing domain-focused unit and integration test modules under `src/` and `tests/integration/`

## Refactoring Approach

Decompose and relocate all 7 tests from `tests/integration/coverage_holes.rs` into the appropriate unit or domain-focused integration test modules, then delete `tests/integration/coverage_holes.rs` and remove `mod coverage_holes;` from `tests/integration.rs`:

- `test_signing_verify_merge_gpg_and_ssh_policies`: move to `src/signing.rs` unit tests (or a dedicated signing test module if fake-script helpers fit better in `tests/integration/`).
- `test_config_yaml_edge_cases_and_roundtrip`: move to `src/config.rs` unit tests (pure in-memory parsing/formatting).
- `test_query_grammar_precedence_dates_and_errors`: move to `src/query.rs` unit tests (pure in-memory parsing/evaluation).
- `test_store_fenced_description_crlf_history_independence_and_hooks`: split by concern into `src/store/` unit tests (fenced description/CRLF updates and `.tasks.yml` validation), `tests/integration/store_mutation_hardening.rs` or `tests/integration/store_listing_history_parity.rs` (orphan history independence check), `tests/integration/merge_parity.rs` (empty `core.hooksPath` disabling hooks), and `src/state.rs` or `tests/integration/state_locking_parity.rs` (`DurableBatch` and `StateLock` shared/exclusive behavior).
- `test_merge_ff_only_verify_signatures_watch_and_cleanup_cwd_guard`: split into `tests/integration/merge_parity.rs` (`merge.verifySignatures=true` and case-insensitive `merge.ff=ONLY`), `tests/integration/status_parity.rs` (`status --watch` alt-screen frame and flag/TTY validation), and `tests/integration/cleanup_parity.rs` (`cleanup` cwd-inside-worktree guard and TTY vs. piped preview hint).
- `test_critical_fixes_diverged_signed_merge_uncommitted_filter_cleanup_toctou_xdg_and_concurrency`: split into focused tests in `tests/integration/merge_parity.rs` (diverged 3-way signed merge + `git fsck --strict`), `tests/integration/hardening_regressions.rs` (uncommitted `.gitattributes` clean filter refusal and XDG `~/.config/git/config` identity resolution), `tests/integration/cleanup_parity.rs` (`--topic task/...` rejection, committed `Topic:` protection, and cleanup TOCTOU refusal), `tests/integration/store_mutation_hardening.rs` (refusal to clobber uncommitted edits in `tasks/` worktree), and `src/cli/workflow/sessions.rs` or `tests/integration/pi_launcher_workflows.rs` (`prepare_pi_session` location and reuse).
- `publish_merge_emits_missing_ssh_revocation_file_warning_to_stderr`: move to `tests/integration/merge_parity.rs`.

## Guidelines

- Preserve every distinct assertion and edge case; only deduplicate if an identical assertion is already clearly covered in the destination module.
- Prefer smaller, single-purpose test functions over preserving the multi-topic bundles.
- Keep `#![deny(unsafe_code)]` and ADR-0011 test isolation conventions intact.

## Verification

- `bin/test` (confirm all relocated unit and integration tests pass with no unintended drop in coverage)
- `bin/vet`
- `bin/check-format`
