# TASKS-558: Use the securely read Git info rules instead of reopening them by path

Status: blocked

## Description

## Problem

TASKS-529 follow-up at `4c25a66`. In `src/discovery.rs::preflight_excludes_and_attributes`, FD-relative preflight bounds the reads of `info/exclude` and `info/attributes`, but throws the bytes away. Gix 0.91 later loads them by pathname when building the stacks used in `src/inspect.rs` and `src/worktrees.rs`, bypassing the preflight's descriptor, no-follow, and size guarantees. The new directory open also requires list permission where the old preflight only needed search permission.

## Acceptance

- Consume the validated info rules without a second pathname read. Preserve precedence, scope, path interpretation, and optional absence behavior for exclusions and attributes in status, checkout, and merge paths. Keep ADR-0008 fail-closed behavior and no external filtering.
- Preserve access through searchable-but-not-listable directories where supported without relaxing the no-follow boundary. Exercise this with an OS-appropriate permission test or document a verified platform limitation.
- Add deterministic coverage for the preflight-to-consumption boundary. Prefer existing gix plumbing and small safe wrappers over dependencies or a parallel rule parser.

## Verification

Run discovery, status, worktree, and merge tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
