# TASKS-535: Fail closed on valueless core.hooksPath in resolve_hooks_dir

Status: merged

## Description

## Problem

In `src/cli/workflow/hooks.rs:13-37` (`resolve_hooks_dir`, line 34), a valueless `core.hooksPath` entry (`Some(None)`, e.g. `[core]\nhooksPath` or `GIT_CONFIG_PARAMETERS="'core.hooksPath'"`) is mapped to `Ok(None)`, silently disabling all Git hooks (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, `post-merge`, `post-checkout`). Git itself treats valueless `core.hooksPath` as a fatal config error (`error: missing value for 'core.hookspath'`), distinct from an explicitly empty `core.hooksPath = ""` which disables hooks, and other path-valued config parsers in this codebase already fail closed on valueless entries (`src/signing.rs:95-98`, `src/discovery.rs:421`).

## Fix Approach

- Change `Some(None) => Ok(None)` at `src/cli/workflow/hooks.rs:34` to `Some(None) => Err("core.hooksPath requires a value".to_string())`, keeping `Some(Some(v)) if v.is_empty() => Ok(None)` for explicitly empty `core.hooksPath = ""`.
- Add unit tests in `src/cli/workflow/hooks.rs` covering valueless `core.hooksPath` (rejected) and explicitly empty `core.hooksPath = ""` (disables hooks).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
