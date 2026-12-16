# TASKS-596: Remove theatre and duplicate tests and strengthen config rejection assertions

Status: active

## Description

### Problem

A two-pass audit of the test suite (`src/` and `tests/`) identified a focused set of verified theatre tests (which cannot fail even if the behavior under test is removed), verbatim duplicates across unit and integration tests, trivial test-helper self-tests, and three weak `.is_err()` security-rejection tests that do not verify the rejection reason.

### Desired behavior

- **Remove verified theatre tests (3)**:
  - `tests/integration/store_artifacts.rs:220` (`store_sanitizes_control_chars_on_tty_save_from_control_subdir`): climbs out of `sub-\x1b[31m\x07dir` via `../tasks/storage/EXAMPLE-1/clean.txt`, so stdout contains zero control bytes to sanitize (actual TTY save sanitization is tested immediately below at `L241`, `store_sanitizes_control_chars_on_tty_save_across_linked_worktree`).
  - `tests/integration/pi_launcher_workflows.rs:1328` (`tasks_run_background_scrubs_pi_coding_agent_dir_when_unset`) and `L1393` (`tasks_run_parallel_scrubs_pi_coding_agent_dir_when_unset`): `scrub_isolated_env` (`tests/fixtures/mod.rs:64`) already removes `PI_CODING_AGENT_DIR` before invoking `tasks`, so scrubbing is never exercised (actual scrubbing of poisoned env vars is unit-tested in `src/cli/workflow/detached.rs:849` and `src/cli/workflow/parallel.rs:1051`).
- **Strengthen weak `.is_err()` assertions (3)**:
  - In `tests/integration/discovery_config.rs`, update `config_rejects_symlinked_git_config` (`L160`), `config_rejects_nul_bytes_in_git_config` (`L194`), and `config_rejects_oversized_git_config` (`L203`) to unwrap the error (`unwrap_err()`) and assert the specific rejection reason substring (symlink/non-regular, NUL byte, oversized), matching neighboring tests in the same file. Keep them as separate focused tests.
- **Remove verified verbatim duplicates, strictly subsumed tests, and a dead test-only wrapper (8 tests + 1 export)**:
  - `tests/integration/merge_hooks.rs:476` (`empty_core_hooks_path_disables_hooks`): verbatim duplicate of `src/cli/workflow/hooks.rs:262` (`resolve_hooks_dir_empty_core_hooks_path_disables_hooks`); end-to-end empty `core.hooksPath =` through `tasks merge` is already tested at `merge_hooks.rs:536`.
  - `tests/fixtures/mod.rs:2921` (`isolated_git_home_is_reused_read_only_outside_out_dir_and_cleaned_up`): verbatim duplicate of `src/lib.rs:156`.
  - `src/state.rs:648` (`repo_state_dir_uses_common_dir_tasks`): trivial 1-line `common_dir.join("tasks")` tautology exercised implicitly across all state/lock tests.
  - `src/signing.rs:634` (`commit_verify_time_arg_formats_utc_with_z_suffix`): strictly subsumed by `commit_verify_time_arg_handles_non_utf8_payload_and_rejects_malformed_timestamps` immediately below at `L649` (which tests the exact same timestamps `1717245000 -0700` and `0 +0000`; optionally add one plain-ASCII payload case to `L649`).
  - `src/signing.rs:1042` (`make_temp_sig_dir_creates_0700_unique_dirs`): duplicates `src/safe_fs.rs:2715` (`private_temp_helpers_enforce_modes_and_o_excl`) and `tests/integration/signing.rs:17` / `L233`, and leaks directories in `/tmp` on panic.
  - `tests/integration/discovery_config.rs:255` (`config_evaluates_hasconfig_remote_url_include_if`): strictly subsumed by `hasconfig_remote_url_prescans_across_scopes_and_ordering` at `L896`.
  - `tests/integration/status.rs:1239` (`watch_status_loop_renders_alt_screen_frame_with_blocked_task`): remove this test AND the unused test-only `pub fn watch_status_loop` wrapper in `src/cli/workflow/watch.rs:905` and its re-export in `src/cli/workflow/mod.rs:43`. Keep `watch_status_loop_with_status` (still used by `tests/integration/presentation.rs:597`). Alt-screen framing and blocked-task watch rendering remain covered deterministically by `src/cli/workflow/watch.rs:1064`, `tests/integration/status.rs:465`, and real-PTY `tests/integration/status.rs:786`.
  - `tests/integration/bare_worktrees_layout.rs:757` (`tasks_go_from_inside_bare_dot_git_fails_closed`): strictly subsumed by `bare_repo_worktrees_dot_git_dir_and_subdirs_reject_mutating_commands_and_allow_reads` (`L518`, specifically `L568` which runs `&["go", "Should fail"]` from `&layout.bare_git` and checks exit 1, error message, and unchanged `refs/heads/tasks`).
- **Remove trivial test-helper self-tests (3)**:
  - `src/lib.rs:241` (`run_git_helpers_support_env_overrides_and_stdin`) and `src/lib.rs:302` (`make_fifo_creates_named_pipe`).
  - `tests/fixtures/mod.rs:2545` (`init_basic_repo_writes_user_identity_to_git_config`).
  - Retain all safety-critical harness self-tests (`git_cmd` env scrubbing, `isolated_git_home` in `src/lib.rs`, `open_pty`, `spawn_fifo_writer`, `ChildGuard`, `PermissionsGuard`, `TriggerWriter`, `run_cmd_pty_*`).
- **Consolidate 2 small overlaps**:
  - `tests/integration/build_version.rs:105` (`empty_release_version_falls_through_to_git_derivation`): fold a `derive_build_version(tmp.path(), Some(""))` assertion into `untagged_commit_without_any_release_tag_uses_v0_0_0_pseudo_version` (`L205`) and remove `L105`.
  - `tests/integration/store_mutations.rs:47` (`exclude_hardening_rejects_symlinks_unreadable_and_preserves_mode_inode_and_exact_line`): drop the first two symlink blocks (`L48-77`, which duplicate `src/store/bootstrap.rs:862`), and relocate the remaining unique non-repo `ensure_tasks_excluded` checks (`0000` unreadable error, mode/inode preservation, exact `/tasks/` line matching) into `src/store/bootstrap.rs`'s `#[cfg(test)]` module.

### Invariants

- Do **not** remove `metadata_lock_uses_git_tasks_lock_filename` (`tests/integration/store_mutations.rs:895`), `reftable_unsupported_error_classifier_only_matches_missing_reftable_support` (`tests/integration/sha256_and_reftable.rs:545`), `help_usage_exit_codes_and_mutating_typo_refusal` (`tests/integration/cli.rs:1187`), `tasks_run_switches_session_store_without_opening_previous_transcript` (`tests/integration/pi_launcher_workflows.rs:1233`), `parse_hex_escape_rejects_non_ascii_utf8_without_panicking` (`src/config.rs:691`), or `TriggerWriter` tests in `tests/fixtures/mod.rs:2863` — all provide distinct regression or harness-safety coverage.
- Clean up any now-unused imports in modified test files so `bin/vet` passes with `-D warnings`.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
