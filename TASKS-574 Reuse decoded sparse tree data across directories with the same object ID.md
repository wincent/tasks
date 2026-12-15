# TASKS-574: Reuse decoded sparse tree data across directories with the same object ID

Status: merged

## Description

Follow-up to TASKS-561, reviewed at `abfdcbd`. `src/sparse_merge.rs::TreeLookupCache` still caches decoded bytes and entries by logical path. N visited directories referencing one M-entry Git tree can trigger N decodes and copies even when each lookup needs only one leaf or attribute. Some calls do that work under publication locks.

## Acceptance

- Reuse decoded tree data by tree object ID while keeping path-specific resolution, validation, and diagnostics. Do not visit untouched subtrees or restore full index construction.
- Add a wide shared-tree operation-count test that checks one decode per OID and correct results at every logical path. Keep the existing wide and sparse transition tests.
- Run after TASKS-573 so this optimization preserves the finalized raw validation boundary.

## Verification

Run sparse merge and checkout tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
