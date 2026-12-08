# TASKS-393: Restore split_words and validate_armor unit tests, harden bin/test-release-tag env, and isolate build_version tests

Status: merged

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/process.rs:16` (`split_words`)
- `src/signing.rs:570` (`validate_armor`)
- `bin/test-release-tag:26-27`
- `src/build_version.rs:176-181,253-270`, `tests/integration/build_version.rs:150-195`

## Problem

1. Deleting `tests/e2e_full_port.rs::test_phase1_foundation_packages` in `085c7e1` (`TASKS-385`) dropped the only direct test coverage for `process::split_words` multi-word/single-quote/double-quote/escaped-quote parsing and `signing::validate_armor` malformed-armor rejection.
2. `bin/test-release-tag:26-27` unsets `GIT_DIR`, `GIT_WORK_TREE`, `GIT_CONFIG_PARAMETERS`, and `GIT_CONFIG_COUNT`, but leaves `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CONFIG_SYSTEM`, `GIT_CEILING_DIRECTORIES`, `HOME`, and `XDG_CONFIG_HOME` inherited.
3. `tests/integration/build_version.rs` invokes `src/build_version.rs::run_git` without isolating host `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_PARAMETERS`, or `GIT_CONFIG_COUNT`, so a host `~/.config/git/ignore` matching `untracked.txt` or hostile `GIT_CONFIG_PARAMETERS` breaks `tagged_commit_and_dirty_state`.

## Fix Approach

- Add unit tests in `src/process.rs` (`mod tests`) covering `split_words` (multi-word commands, single quotes, double quotes, escaped quotes/backslashes, trailing backslash error, unterminated quote error, empty command error) and in `src/signing.rs` (`mod tests`) covering `validate_armor` (valid PGP/SSH armor, mismatched format, malformed/non-armor rejection).
- Extend `unset` in `bin/test-release-tag:26` to cover `GIT_COMMON_DIR GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CONFIG_SYSTEM GIT_CEILING_DIRECTORIES` and export temp `HOME` and `XDG_CONFIG_HOME` directories under `$work`.
- Add a test-only isolation seam in `src/build_version.rs` used by `tests/integration/build_version.rs` to isolate `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_PARAMETERS`, and `GIT_CONFIG_COUNT` without changing `build.rs`'s container `safe.directory` behavior.

## Verification

- `bin/test`
- `bin/test-release`
- `bin/vet`
- `bin/check-format`
