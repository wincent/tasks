# TASKS-426: Isolate PI_CODING_AGENT_DIR in sessions and align fixtures Git env scrubbing

Status: merged

## Description

Origin: `TASKS-407` (Findings 1 and 2), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Two verified host-environment leaks violate `docs/adrs/0011-test-suite-architecture-and-isolation.md`:

1. `pi_sessions_dir` (`src/cli/workflow/sessions.rs:362-363`, invoked by `prepare_pi_session` at line 492) reads `std::env::var("PI_CODING_AGENT_DIR")` directly. Running tests with an unwritable `PI_CODING_AGENT_DIR` breaks 6 tests (`src/cli/workflow/sessions.rs:694,798`; `tests/integration/cli.rs:459`; `tests/integration/status.rs:161,207,1527,1700`), and when `PI_CODING_AGENT_DIR` points to a writable directory, those 6 tests silently write `.jsonl` files into the host's `$PI_CODING_AGENT_DIR/sessions/dev.wincent.tasks/` outside `$TMPDIR`.
2. `tests/fixtures/mod.rs::scrub_isolated_env` (`tests/fixtures/mod.rs:23-62`) omits 6 Git env isolations that `src/lib.rs::test_git::git_cmd` (`src/lib.rs:25-68`) already enforces: `GIT_ATTR_NOSYSTEM=1`, `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS`. Setting `GIT_TEMPLATE_DIR` breaks `tests/integration/launch_lifecycle.rs::post_checkout_hook_executes_on_fresh_checkout_and_blocks_on_failure` or silently installs host template hooks into every test repository.

## Fix Approach

- Thread an explicit `pi_coding_agent_dir: Option<&Path>` (or `Option<&str>`, populated from the environment at the CLI boundary in `CliContext` / `src/cli/workflow/launch.rs` and passed as `None` in isolated tests) into `pi_sessions_dir` and `prepare_pi_session`, updating callers in `src/cli/workflow/`, `tests/integration/cli.rs`, and `tests/integration/status.rs`.
- In `tests/fixtures/mod.rs::scrub_isolated_env`, set `GIT_ATTR_NOSYSTEM=1` and add `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` to `SCRUBBED_ENV_VARS`, and add an assertion covering `fixtures::isolated_cmd` / `git_cmd` matching `src/lib.rs::test_git::tests::git_cmd_sets_isolated_env_and_scrubs_host_overrides`.
- Preserve `#![deny(unsafe_code)]` on `src/lib.rs`, `tests/integration.rs`, and `tests/fixtures/mod.rs` (`docs/adrs/0014-unsafe-rust-posture.md`).

## Verification

- `bin/test` (and verify passing with poisoned `PI_CODING_AGENT_DIR=/nonexistent/poison` and `GIT_TEMPLATE_DIR=/nonexistent/poison`)
- `bin/vet`
- `bin/check-format`
