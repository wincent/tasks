# TASKS-554: Invalidate task-number witnesses when the history view or cache integrity changes

Status: active

## Description

## Problem

TASKS-539 follow-up at `4c25a66`. In `src/store/crud.rs`, `next_task_number_at` trusts persisted maxima keyed only by commit OID and prefix, although the scan uses gix's replacement-aware object store. When replacement refs change between opens, a cached maximum can be wrong and a retired number can be allocated again. The parser also accepts a syntactically valid but corrupted decimal maximum; the current tests only cover invalid encodings, syntax, or shape.

## Acceptance

- Do not use or persist a witness across an incompatible effective object-replacement view. Bypassing the cache with active replacements is sufficient if cold-scan semantics are preserved. Cover adding and removing a replacement across repository opens.
- Version the witness format and use an integrity check with existing code or dependencies. Treat mismatches and old unverified payloads as cache misses. Test a valid-looking maximum changed without updating its integrity value. Do not present an integrity check as authentication of entries written by a trusted local user.
- Preserve the bounded cache, remote-tip, prefix, overflow, and cold-walk behavior. Do not expand this ticket to add a second history cache.

## Verification

Run the allocator tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
