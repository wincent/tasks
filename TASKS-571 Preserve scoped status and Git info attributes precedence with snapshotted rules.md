# TASKS-571: Preserve scoped status and Git info attributes precedence with snapshotted rules

Status: active

## Description

Follow-up to TASKS-558, reviewed at `abfdcbd`. `src/info_rules.rs::prepare_info_attributes_overlay` eagerly opens tracked nested `.gitattributes` across the index in WorktreeThenIdMapping mode when `info/attributes` exists. An unrelated unreadable directory can then abort an otherwise valid path-scoped audit. The synthetic root layer also lets a nested rule override `info/attributes`; that was inherited from gix, but differs from Git's highest-priority `info/attributes` layer.

## Acceptance

- Preserve lazy worktree-first lookups or limit reads to actual audited paths and relevant ancestors. Keep per-path fail-closed behavior and the preflighted-byte boundary; do not reintroduce a pathname reload for `info/attributes`.
- Give preflighted `info/attributes` its Git precedence even for nested paths, including macro and unset behavior. Preserve in-memory behavior and external-driver/filter refusal. Prefer existing gix plumbing rather than a second parser.
- Add a non-root scoped status regression with an unrelated tracked attribute file, and a conflicting nested-rule test against `git check-attr` with checkout or merge behavior checked too.

## Verification

Run info rule, inspect, worktree, and merge tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
