# TASKS-351: Enable SHA-256 object format support

Status: blocked

## Description

The Rust + `gitoxide` port (`8ec8531`, merged into `main`) currently enables only the `sha1` feature on `gix` in `Cargo.toml` and explicitly rejects `extensions.objectFormat = sha256` and `extensions.refStorage = reftable` fail-closed in `src/discovery.rs` for Go parity.

## Scope

- Audit `gix` support and enable the required Cargo features for SHA-256 repositories and reftable reference storage while keeping `default-features = false` and ADR-0005/ADR-0013 dependency discipline in mind.
- Audit all Git plumbing and trust-boundary code for SHA-1 or loose/packed-refs assumptions, including `src/discovery.rs`, `src/transactions.rs`, `src/history.rs`, `src/inspect.rs`, `src/sparse_merge.rs`, `src/worktrees.rs`, `src/signing.rs`, `src/store/mod.rs`, and `src/cli/workflow.rs` (for example: 32-byte object IDs, null OIDs, ref locking/transactions, exact-case APFS verification, and `packed-refs` handling).
- Lift the fail-closed rejections in `src/discovery.rs` once each format is supported safely, keeping fail-closed behavior for unknown/unsupported extensions.
- Update `docs/adrs/0013-rust-and-gitoxide-port.md` and user docs as needed.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Add integration tests exercising core workflows (`init`, `create`, `list`, `show`, `edit`, `comment`, `close`, `archive`, `unarchive`, `merge`, `cleanup`, `status`, `check`) against SHA-256 and reftable repositories initialized with real `git`.

## Comment (2026-12-07T22:45:29Z)

Reviewed commit `d03b7df` (SHA-256 object format support, hash-aware index validation, `gpgsig-sha256` commit signing/verification, fail-closed repository format/extension validation, ADR-0013 update, and end-to-end integration tests). Accepting and merging the SHA-256 implementation now; reftable reference storage support (`extensions.refStorage = reftable`, blocked on upstream `gix` adding a reftable backend) has been split out into TASKS-356.
