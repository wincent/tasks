# TASKS-444: Validate state directory before reading history-independence witness

Status: active

## Description

Follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef` (ADR-0008 state-dir trust boundary).

## Problem

`verify_history_independence` (`src/store/bootstrap.rs:455-512`) reads `<common_dir>/tasks/history-independence` via `read_bounded_regular_file(&witness_path, true, 16 << 10)` at line `468` without first validating `<common_dir>/tasks` with `validate_existing_state_dir`. Because `O_NOFOLLOW` only prevents following a symlink on the final path component (`history-independence`), `TaskStore::open` and `TaskStore::ensure_checkout_locked` will follow a symlinked `<common_dir>/tasks` directory on read and trust a witness file outside the repository. Its own write path at line `490` already checks `validate_existing_state_dir`, and commit `02507a5` hardened the other read paths (`ActivityState::read`, `read_task_session`, `legacy_session`).

## Fix Approach

- Call `validate_existing_state_dir(&state_dir)?` (failing closed on symlinked or non-directory `<common_dir>/tasks`) before reading `history-independence` in `verify_history_independence` (`src/store/bootstrap.rs:466-475`).
- Keep absent `<common_dir>/tasks` working read-only without creating the directory (matching `ActivityState::read` and `read_task_session`).
- Add a regression test verifying that a symlinked `<common_dir>/tasks` directory containing a crafted `history-independence` file is rejected fail-closed by `TaskStore::open` / `verify_history_independence`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
