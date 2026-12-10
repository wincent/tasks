# TASKS-422: Remove dead RefTransaction::close/RefTxError::Closed and StateLock::path

Status: active

## Description

Origin: `TASKS-408` (Findings 1 and 2), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Two `pub` library items in `src/` are genuinely dead (hidden from `rustc`/`clippy` by library visibility):

1. `RefTransaction::close(&mut self)` (`src/transactions.rs:607-611`) has zero callers anywhere in `src/` or `tests/`. Because `RefTransaction::commit(mut self)` takes `self` by value and `close` is never called, `RefTransaction.closed` (line 252) is always `false`, making the `if self.closed { return Err(RefTxError::Closed); }` branch (lines 581-584) and `RefTxError::Closed` (lines 209, 228) completely unreachable.
2. `StateLock::path(&self) -> &Path` (`src/state.rs:249-251`) and its owned `path: PathBuf` field (line 24, allocated at lines 172, 183, and 197) have zero production callers and zero integration-test callers; the sole caller in the repository is a single self-test assertion at `src/state.rs:968`.

## Fix Approach

- In `src/transactions.rs`, remove `RefTransaction::close`, the `closed: bool` field and its initialization in `RefTransaction::prepare`, the `if self.closed` check and `self.closed = true;` assignment in `RefTransaction::commit`, and `RefTxError::Closed` along with its `Display` arm.
- In `src/state.rs`, remove `StateLock::path`, the `path: PathBuf` field on `StateLock`, the three `path.to_path_buf()` allocations in `try_exclusive`, `try_shared`, and `acquire_with_timeout`, and the `held.path()` assertion at `src/state.rs:968` (keeping the surrounding `acquire_with_timeout` `LockError::Busy` test intact).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
