# TASKS-356: Enable reftable reference storage support once upstream gix supports it

Status: open

## Description

Split out from TASKS-351, which enabled SHA-256 object format support (`d03b7df`).

`gix` `0.91.0` hardcodes `pub type RefStore = gix_ref::file::Store;` and does not yet provide a `gix-reftable` reference backend (`gix-ref` rejects reftable's `HEAD: ref: refs/heads/.invalid` with an unsupported-backend error). Until upstream `gitoxide` ships native reftable support, `tasks` rejects `extensions.refStorage = reftable` fail-closed in `src/discovery.rs`.

## Scope

- Upgrade `gix` once upstream ships a reftable reference backend and enable the required Cargo feature(s) while keeping `default-features = false` and ADR-0005/ADR-0013 dependency discipline in mind.
- Audit all Git plumbing and trust-boundary code for loose-refs / `packed-refs` assumptions, including `src/discovery.rs`, `src/transactions.rs`, `src/inspect.rs`, `src/worktrees.rs`, `src/store/mod.rs`, `src/build_version.rs`, and `src/cli/workflow.rs` (for example: ref locking/transactions, exact-case APFS verification, `packed-refs` reads/checks, and `HEAD` inspection).
- Lift the fail-closed `extensions.refStorage = reftable` rejection in `src/discovery.rs` once safe, keeping fail-closed behavior for unknown/unsupported extensions and repository format versions.
- Update `docs/adrs/0013-rust-and-gitoxide-port.md` and user docs as needed.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Add integration tests exercising core workflows (`init`, `create`, `list`, `show`, `edit`, `comment`, `close`, `archive`, `unarchive`, `merge`, `cleanup`, `status`, `check`) against SHA-1 and SHA-256 reftable repositories initialized with real `git init --ref-format=reftable`.
