# TASKS-447: Fix typo in v0.9.0 section of CHANGES.md

Status: merged

## Description

Follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef`.

## Problem

`CHANGES.md:16` (in the `## v0.9.0` section) contains a typo: `if you ned to kill background runs`.

## Fix Approach

- Change `ned` to `need` in `CHANGES.md:16`.

## Verification

- `bin/check-changelog`
- `bin/check-format`
