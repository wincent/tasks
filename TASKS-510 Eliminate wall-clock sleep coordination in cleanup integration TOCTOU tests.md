# TASKS-510: Eliminate wall-clock sleep coordination in cleanup integration TOCTOU tests

Status: active

## Description

Split from `TASKS-492` (Finding 1).

## Problem

In `tests/integration/cleanup.rs:2243,2376`, `cleanup_apply_re_verifies_candidate_ticket_cleanliness_under_lock` (334 lines) uses wall-clock `std::thread::sleep(Duration::from_millis(100))` to wait for `select_destination` to complete in a child `tasks cleanup --apply` process before dirtying the ticket file. Under CPU load, if `select_destination` takes >100ms, the test dirties the file before `select_destination` and still passes without exercising post-`select_destination` under-lock re-verification, violating `docs/adrs/0011-test-suite-architecture-and-isolation.md`. Meanwhile, `src/cli/workflow/cleanup.rs:1129` (`clean_apply_re_verifies_ticket_cleanliness_and_target_after_select_destination`) already deterministically verifies those exact post-`select_destination` branch/worktree/untracked TOCTOU invariants in-process without sleeps. Related sleep-based lock-hold probes also appear at `tests/integration/cleanup.rs:1993,2050` and `tests/integration/merge_auto_removal.rs:601`.

## Fix Approach

- Split `cleanup_apply_re_verifies_candidate_ticket_cleanliness_under_lock` (`tests/integration/cleanup.rs`) into smaller, focused `#[test]` functions.
- Keep the deterministic `merge.lock`-synchronized worktree TOCTOU checks (cases 1 and 3).
- Replace the racy 100ms-sleep branch-cleanup TOCTOU checks with deterministic synchronization (or rely on the existing deterministic in-process unit test in `src/cli/workflow/cleanup.rs:1129` plus a non-racy CLI smoke check).
- Review and tighten the lock-hold sleep checks at `tests/integration/cleanup.rs:1993,2050` and `tests/integration/merge_auto_removal.rs:601` to avoid flaky wall-clock assumptions where deterministic lock probes suffice.

## Verification

- `bin/test` (including repeated runs of `cargo test --test integration cleanup` and `merge_auto_removal`)
- `bin/vet`
- `bin/check-format`
