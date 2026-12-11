# TASKS-471: Remove unused RefTarget.name field and redundant clones in src/inspect.rs

Status: active

## Description

Source: `TASKS-457` (Dead Code Finding 2).

## Problem

`RefTarget.name: String` (`src/inspect.rs:105`) is populated via `name.to_owned()` in `try_reference_exact` (`src/inspect.rs:142, 147`) and `name.clone()` in `references_with_prefix` (`src/inspect.rs:243, 248`, duplicating the `BTreeMap<String, RefTarget>` key), but has zero readers anywhere in `src/` or `tests/`. It suppresses `dead_code` warnings only because `RefTarget` is `pub`.

## Fix Approach

- Remove `pub name: String` from `RefTarget` (`src/inspect.rs:105`) and drop the redundant `name.to_owned()` / `name.clone()` allocations in `try_reference_exact` and `references_with_prefix`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
