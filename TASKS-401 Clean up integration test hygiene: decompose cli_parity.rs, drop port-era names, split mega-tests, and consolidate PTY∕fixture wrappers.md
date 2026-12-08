# TASKS-401: Clean up integration test hygiene: decompose cli_parity.rs, drop port-era names, split mega-tests, and consolidate PTY/fixture wrappers

Status: merged

## Description

Following up on `TASKS-397` and `TASKS-399`, several structural and ergonomic test hygiene issues remain across `tests/integration/`, `tests/fixtures/mod.rs`, and `src/tail.rs`:

1. `tests/integration/cli_parity.rs` (2,210 lines, 17 tests) acts as another multi-subsystem catch-all, mixing worktree creation, merge hooks, status probes, `tasks sh`, `tasks go`, archive prompts, and general CLI parsing/dispatch/stdio checks.
2. Twelve integration test modules still carry Go-port-era `_parity` suffixes and `tests/integration/e2e_full_port.rs` (203 lines, 1 test) remains as a standalone port-era file despite `TASKS-361` Finding #6 recommending folding it into the CLI suite.
3. Multiple 200-344 line multi-topic mega-tests bundle 4-6 distinct scenarios into single `#[test]` functions, hurting failure localization and per-test parallelism.
4. Seven integration modules still define local PTY command-spawning/draining wrappers despite `open_pty` and `pty_stdio_all` living in `tests/common/mod.rs`.
5. Multiple modules still define redundant local wrapper boilerplate around `tests/fixtures/mod.rs` (`invoke_cli_opts`, `init_repo` / `init_tasks_repo` / `init_repo_with_tasks` with mismatched return tuples, `open_default`, `commit_files`).
6. Minor inconsistencies exist in test function naming (`test_` prefixes used in most integration modules, omitted in others, and mixed inside `merge_parity.rs`) and `ssh-keygen` prerequisite handling (silent `return;` when missing in `real_ssh_keygen_verify_time_respects_utc_across_timezones` vs. hard `.expect(...)` in `sha256_and_reftable.rs`).

Note: Coordinate with or run after `TASKS-399` (which decomposes `hardening_regressions.rs`, `adversarial_chunk2.rs`, and `adversarial_edge_cases.rs` and renames `store_mutation_hardening.rs` -> `store_mutations.rs`) to avoid merge conflicts in `tests/integration.rs` and `tests/fixtures/mod.rs`.

## References

- `tests/integration.rs`
- `tests/fixtures/mod.rs`
- `tests/common/mod.rs`
- `tests/integration/cli_parity.rs`
- `tests/integration/e2e_full_port.rs`
- `tests/integration/*_parity.rs`
- `tests/integration/show_glow.rs`
- `tests/integration/sha256_and_reftable.rs`
- `src/tail.rs`
- Related tasks: `TASKS-361`, `TASKS-397`, `TASKS-399`

## Refactoring Approach

1. **Decompose `tests/integration/cli_parity.rs` and fold `tests/integration/e2e_full_port.rs`**:
   - Relocate domain-specific tests out of `cli_parity.rs` into their corresponding modules: `test_ensure_task_worktree_deferred_topic_creation_and_rerun_after_merge` -> worktrees module; `test_sh_propagates_exit_codes_verbatim_and_holds_shared_checkout_use_lock` -> `checkout_worktree_sh` module; `test_run_hook_if_present_streaming_supports_symlinks_and_enoexec_sh_fallback` -> `merge` module; `test_status_read_only_merge_probe_full_json_paths_and_metadata` -> `status` module; `test_go_validates_topic_and_reference_title_before_commit` -> `launch_lifecycle` or `pi_launcher_workflows` module; `test_program_status_config_gating_and_command_selection` -> `presentation` or `launch_lifecycle` module.
   - Keep cross-cutting CLI parsing, `--help`, exit-code 2, `init`, `list`, `archive` prompts, `--body-file`, non-UTF-8 `argv`, `GIT_CONFIG_GLOBAL=/dev/null`, autocorrect confirmation, and stderr sanitization tests in `tests/integration/cli.rs`.
   - Fold the single remaining test in `tests/integration/e2e_full_port.rs` (`test_end_to_end_cli_full_lifecycle`) into `tests/integration/cli.rs` (or a clearly named `e2e.rs`) and delete `tests/integration/e2e_full_port.rs`.

2. **Drop Go-port-era `_parity` suffixes across `tests/integration/`**:
   - Rename `*_parity.rs` modules to concise domain names (e.g., `cli.rs`, `cleanup.rs`, `merge.rs`, `status.rs`, `output.rs`, `presentation.rs`, `parallel.rs`, `state_locking.rs`, `command_editor.rs`, `checkout_worktree_sh.rs`, `launch_lifecycle.rs`, `store_listing_history.rs`) and update `tests/integration.rs`. Consider whether `output.rs` and `presentation.rs` remain clearer as two modules or merged into one.
   - Clean up any stale `_parity` suffixes in test function names where they add no meaning.

3. **Split oversized multi-topic mega-tests into focused single-purpose tests**:
   - Audit and split the largest multi-topic test functions (200-344 lines) into smaller, focused tests while keeping all assertions and fast fixture reuse intact:
     - `store_listing_history_parity.rs:698` (`test_batched_updated_history_archive_moves_merges_and_320_task_benchmark`, 344 lines)
     - `cli_parity.rs:1589` (`test_parse_time_validation_exit_code_2_before_repo_discovery_and_prefix_duplicates`, 266 lines)
     - `merge_parity.rs:221` (`test_all_four_merge_hooks_streaming_abort_and_post_merge_semantics`, 258 lines)
     - `cli_parity.rs:130` (`test_program_status_config_gating_and_command_selection`, 258 lines)
     - `checkout_worktree_sh_parity.rs:201` (`test_ambiguous_checkouts_claim_disambiguation_switched_invalid_and_corrupt_head`, 251 lines)
     - `src/tail.rs:2234` (`validate_header_activity_tracker_and_follow_wait_edge_cases`, 240 lines) and neighboring 200+ line bundled tests in `src/tail.rs` (`render_entry_colored_tools_previews_and_all_entry_kinds`, `activity_tracker_all_event_types_timestamps_truth_and_utf8`)
     - Any other 200+ line multi-topic tests remaining after `TASKS-399` (such as `parallel_parity.rs:182`, `command_editor_parity.rs:759`, `cli_parity.rs:1987`, `store_listing_history_parity.rs:411`).

4. **Consolidate duplicated PTY runner helpers and residual fixture wrappers**:
   - Introduce clean, safe shared PTY command-runner helper(s) in `tests/fixtures/mod.rs` (built on `crate::common::open_pty` and `pty_stdio_all`, keeping `#![deny(unsafe_code)]` intact) and replace the duplicated per-file wrappers in `output_parity.rs` (`run_in_pty`, `run_in_pty_until`), `cli_parity.rs` (`run_in_pty`), `show_glow.rs` (`run_tasks_in_pty`, `run_tasks_in_pty_status`), `command_editor_parity.rs` (`run_tasks_ui_pty`, `run_tasks_stdout_pty`), `presentation_parity.rs` (`spawn_tasks_in_pty`), `parallel_parity.rs` (`open_pty_pair`), and `status_parity.rs` (`open_pty_pair`).
   - Consolidate redundant local fixture wrappers (`invoke_cli_opts`, `init_repo` / `init_tasks_repo` / `init_repo_with_tasks`, `open_default`, `commit_files`) onto canonical helpers in `tests/fixtures/mod.rs` so modules stop re-wrapping the same setup with conflicting return tuples.

5. **Normalize minor naming and prerequisite inconsistencies**:
   - Standardize test function naming across `tests/integration/*.rs` (either consistently omitting the redundant `test_` prefix, matching Rust unit-test conventions in `src/`, or applying one consistent convention across every integration module).
   - Align `ssh-keygen` prerequisite handling between `real_ssh_keygen_verify_time_respects_utc_across_timezones` and `test_sha256_signed_commits_gpgsig_sha256_and_merge_verification` in `tests/integration/sha256_and_reftable.rs` so missing `ssh-keygen` does not silently pass in one test while panicking in another.

## Guidelines

- Preserve every test assertion and edge case; total test count should stay equal or increase as mega-tests are split.
- Keep `#![deny(unsafe_code)]` on `tests/integration.rs`, `tests/fixtures/mod.rs`, and `tests/state_bare_relative_paths.rs` per ADR-0014, and preserve ADR-0011 host-env isolation and `write_executable` usage for executable test scripts.
- Ensure no increase in total `bin/test` wall time when splitting mega-tests (reuse lightweight setup helpers and in-process `run_cli` where appropriate).

## Verification

- `bin/test` (confirm all unit, integration, and standalone tests pass and wall time remains healthy)
- `bin/vet`
- `bin/check-format`
