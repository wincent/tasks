# TASKS-399: Decompose grab-bag integration test modules and rename store_mutation_hardening.rs

Status: active

## Description

`tests/integration/hardening_regressions.rs` (3,227 lines, 25 tests), `tests/integration/adversarial_chunk2.rs` (1,654 lines, 15 tests), and `tests/integration/adversarial_edge_cases.rs` (2,047 lines, 17 tests) are historical catch-all modules from the Rust port and subsequent audit sweeps. Together they bundle 57 tests across discovery, signing, transactions, sparse merge, index inspection, worktrees, merge, store, status, editor, safe_fs, and process handling, making it hard to locate tests by subsystem and encouraging further growth of catch-all files.

By contrast, `tests/integration/store_mutation_hardening.rs` (1,313 lines, 16 tests) is already cohesive around `TaskStore` mutations and safety invariants, and only needs a clearer domain name (`tests/integration/store_mutations.rs`).

## References

- `tests/integration.rs`
- `tests/integration/hardening_regressions.rs`
- `tests/integration/adversarial_chunk2.rs`
- `tests/integration/adversarial_edge_cases.rs`
- `tests/integration/store_mutation_hardening.rs`
- Prior example: TASKS-397 (`28aba8c`)

## Refactoring Approach

Decompose all 57 tests from `hardening_regressions.rs`, `adversarial_chunk2.rs`, and `adversarial_edge_cases.rs` into domain-focused integration and unit test modules, delete those three files, rename `store_mutation_hardening.rs` to `store_mutations.rs`, and update `tests/integration.rs` accordingly:

- **`tests/integration/discovery.rs`** (new): move discovery, ownership, config safety, filter neutralization, include expansion, XDG config, and default-excludes tests from `adversarial_edge_cases.rs` (`test_protected_bare_repository_discovery_matrix`, `test_protected_bare_repository_precedence_and_redaction`, `test_command_ownership_policy_rejected_before_open`, `test_unowned_repo_commondir_escape_and_gitfile_symlink_ownership`, `test_config_safety_fifo_symlink_nul_oversized_depth_hasconfig_and_redaction`, `test_repository_format_safety_and_post_open_swap_race`, `test_filter_neutralization_and_command_overrides_with_equals_and_whitespace`, `test_repo_include_symlinks_rejected_while_global_include_symlinks_allowed`, `test_nested_includes_expanded_once_in_open_fail_closed`, `test_xdg_git_config_observed_by_effective_records_repo_and_status`, `test_default_excludes_isolated_to_discovery_env_not_host`) plus `xdg_git_config_supplies_branch_signature_identity` from `hardening_regressions.rs`.
- **`tests/integration/sparse_merge.rs`** (new): move sparse checkout, sparse merge, and merge preflight tests from `hardening_regressions.rs` (`sparse_merge_preflight_refuses_symlinked_parents_before_reading_and_handles_symlink_to_dir`, `merge_clean_into_index_refuses_symlink_fifo_and_dir_merge_head`, `sparse_checkout_and_merge_support_file_to_directory_and_directory_to_file_transitions`, `sparse_checkout_and_merge_reject_dirty_file_directory_transitions`, `core_symlinks_false_worktree_checkout_and_merge_bypass_filters`), `adversarial_edge_cases.rs` (`test_merge_preflight_quarantines_blobs_across_loose_packed_alternate`, `test_merge_preflight_default_builtin_shadowing_and_renames`, `test_sparse_merge_and_transitions_edge_cases`), and `adversarial_chunk2.rs` (`test_merge_would_keep_tree_and_cleanup_allowlist`).
- **`tests/integration/inspect.rs`** (new): move index format validation, `status_and_index_audit`, reference lookup, and history/tree-change tests from `hardening_regressions.rs` (`inspect_validates_literal_path_readability_and_emits_wt_unreadable`, `status_and_index_audit_detects_unreadable_tracked_files_under_trustctime_false_and_preserves_scoped_boundaries`, `status_and_index_audit_detects_unreadable_tracked_symlink_under_core_symlinks_false`, `status_and_index_audit_refuses_uncommitted_gitattributes_clean_filter`) and `adversarial_chunk2.rs` (`test_reference_exact_case_sensitivity_loose_and_packed`, `test_status_unreadable_directory_fail_closed_and_ignored_skip`, `test_status_categories_literal_paths_and_external_clean_filter_refusal`, `test_tree_changes_history_paths_records_and_topic_blobs`, `test_validate_index_format_bytes_and_edit_tree`, `test_validate_index_format_wired_into_inspect_sparse_merge_and_store`, `test_validate_index_format_file_live_split_and_sparse_indexes`).
- **`tests/integration/transactions_and_signing.rs`** (new, or split into `transactions.rs` and `signing.rs` if cleaner): move ref-transaction, raw `gpgsig`, signature fallback, and SSH signing/verification tests from `hardening_regressions.rs` (`ssh_verify_time_uses_utc_z_and_revocation_fails_closed`, `real_ssh_keygen_verify_time_respects_utc_across_timezones`, `ssh_sign_payload_utf8_default_key_command_and_private_temp_files`) and `adversarial_chunk2.rs` (`test_ref_transaction_cas_lock_guards_and_delete`, `test_ref_transaction_prepared_lock_continuity_exact_case_and_no_prevalidation_dirs`, `test_signatures_branch_context_and_commit_signing_roundtrip`, `test_raw_gpgsig_byte_fidelity_negative_zero_header_order_and_extra_headers`, `test_fallback_signature_uses_local_timezone_offset`, `test_raw_extract_commit_signature_roundtrip_with_negative_zero_encoding_and_mergetag`).
- **`tests/integration/worktrees.rs`** (new): move low-level worktree lifecycle and inventory tests from `hardening_regressions.rs` (`checkout_and_worktree_handle_submodules_guard_symlinks_and_dot_git_and_preserve_stat`, `add_attached_worktree_writes_initial_head_reflog_respecting_log_all_ref_updates`, `ensure_task_worktree_creates_dot_agent_worktrees_unique_dir_and_keeps_primary_clean`, `ensure_task_worktree_refuses_symlink_and_non_directory_parent`), `adversarial_edge_cases.rs` (`test_worktree_inventory_includes_locked_and_missing`, `test_detached_worktree_uses_final_frozen_configuration`, `test_detached_worktree_admission_is_read_only_and_preserves_collisions`), and `adversarial_chunk2.rs` (`test_remove_worktree_protects_locked_dirty_ignored_flagged_and_midop`).
- **Existing integration and unit test modules** (from `hardening_regressions.rs`):
  - `private_temp_helpers_enforce_modes_and_o_excl` -> `src/safe_fs.rs` unit tests.
  - `run_captured_streams_large_stdin_and_stdout_without_pipe_deadlock` -> `src/process.rs` unit tests.
  - `edit_in_editor_creates_0700_dir_and_0600_draft_and_cleans_up` -> `tests/integration/command_editor_parity.rs`.
  - `merge_task_syncs_linked_and_primary_destination_worktrees_and_preflights_before_publish`, `merge_task_unchecked_out_dest_passes_common_dir_to_verifier_and_signer`, and `merge_task_bare_in_dot_git_layout_syncs_linked_dest_worktree` -> `tests/integration/merge_parity.rs`.
  - `build_status_report_rejects_symlink_fifo_and_invalid_session_headers` -> `tests/integration/status_parity.rs`.
  - `store_committed_topics_includes_legacy_prefixes_and_store_artifacts_rejects_batch_duplicates` -> `tests/integration/store_mutations.rs`.
- **Rename `tests/integration/store_mutation_hardening.rs` -> `tests/integration/store_mutations.rs`** and update its `mod` declaration in `tests/integration.rs`.

## Guidelines

- Preserve every test assertion and edge case; do not drop coverage (total test count across unit + integration suites should remain at least the current count).
- Reuse shared helpers in `tests/fixtures/mod.rs` and `tests/common/mod.rs` (including `write_executable` for any executable test scripts) instead of duplicating helpers across newly created modules.
- Keep `#![deny(unsafe_code)]`, ADR-0011 host-env isolation, and `bin/check-format` / `bin/vet` cleanliness intact.

## Verification

- `bin/test` (verify all unit, integration, and standalone tests pass with no unintended drop in test count)
- `bin/vet`
- `bin/check-format`
