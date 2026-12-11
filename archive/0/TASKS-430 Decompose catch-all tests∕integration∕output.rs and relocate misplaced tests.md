# TASKS-430: Decompose catch-all tests/integration/output.rs and relocate misplaced tests

Status: merged

## Description

Origin: `TASKS-407` (Finding 4 and Finding 8 `output.rs` overlap), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. `tests/integration/output.rs` (572 lines, still using leftover Go-parity `"PAR"` prefixes at lines 46 and 167) is a grab-bag mixing `help`/usage/autocorrection (partly overlapping `tests/integration/cli.rs:29-40,695-771`), `show` archived, `worktree` missing, `check` multi-error, `edit`/`comment`/`close` PTY editor banners, `run` missing-`pi` styling, and `tail` EPIPE/invalid-header/active-inference tests.
2. `store_symlinks_large_file_preopen_collision_and_tty_sanitization` (`tests/integration/command_editor.rs:1127-1290`) tests `tasks store` inside the interactive editor module, and `git_config_global_dev_null_isolates_global_config` (`tests/integration/cli.rs:621-692`) tests discovery config isolation inside `cli.rs`.
3. Five pure in-process unit tests live inside `tests/integration/` instead of fast `cargo test --lib` unit modules: `tests/integration/status.rs:70-147` (`home_abbreviator_matches_go_cases`), `tests/integration/status.rs:541-630` (`watch_duration_formatting_and_next_wait_alignment`), `tests/integration/status.rs:633-700` (`render_watch_lines_ellipsization_styling_and_frame_format`), `tests/integration/pi_launcher_workflows.rs:1067-1101` (`find_executable_in_path_skips_inaccessible_executable_bits`), and `tests/integration/merge.rs:1845-1906` (`run_hook_if_present_streaming_supports_symlinks_and_enoexec_sh_fallback`).

## Fix Approach

- Decompose `tests/integration/output.rs` into owning domain modules: move help/usage/show/worktree/check diagnostics into `tests/integration/cli.rs` (trimming redundant typo-autocorrection assertions already covered in `cli.rs:29-40,695-771` and replacing `"PAR"` prefixes), move editor banner and missing-`pi` presentation tests into `tests/integration/command_editor.rs` / `tests/integration/presentation.rs` as appropriate, and extract `tasks tail` PTY/EPIPE/header tests into a focused `tests/integration/tail.rs` registered in `tests/integration.rs`. Delete `tests/integration/output.rs`.
- Move `store_symlinks_large_file_preopen_collision_and_tty_sanitization` from `tests/integration/command_editor.rs` to `tests/integration/store_mutations.rs`.
- Move `git_config_global_dev_null_isolates_global_config` from `tests/integration/cli.rs` to `tests/integration/discovery.rs`.
- Move the 5 pure unit tests into their owning `src/` `#[cfg(test)]` modules (`src/cli/workflow/status.rs`, `src/cli/workflow/watch.rs`, `src/cli/workflow/parallel.rs`, and `src/cli/workflow/hooks.rs`).
- Preserve `#![deny(unsafe_code)]` on `src/lib.rs`, `tests/integration.rs`, and `tests/fixtures/mod.rs` (`docs/adrs/0014-unsafe-rust-posture.md`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
