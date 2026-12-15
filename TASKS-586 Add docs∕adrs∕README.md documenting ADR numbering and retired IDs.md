# TASKS-586: Add docs/adrs/README.md documenting ADR numbering and retired IDs

Status: active

## Description

## Problem

Now that obsolete ADRs are removed directly rather than kept in a `superseded/` subdirectory (`ADR-0012` removed in `e8faba20`, `ADR-0001` being retired in `TASKS-585`), gaps appear in `docs/adrs/`. Without a lightweight record of the numbering rule and retired IDs, a human or agent could accidentally reuse a retired number (either by filling a gap like `0001`/`0012` or if the highest-numbered ADR is ever removed), and readers following the `docs/adrs/` link in `README.md` have no explanation for the missing numbers.

## Fix Approach

Create a concise `docs/adrs/README.md` (~10-15 lines) containing only:

- **Numbering rule:** ADR numbers are monotonically increasing (`max(existing, retired) + 1`) and are never reused or renumbered when an ADR is removed.
- **Retired ADRs list:** One short bullet per retired ID explaining its disposition:
  - `ADR-0001`: Consolidated into [ADR-0003](0003-monitor-public-repository-for-leaks.md).
  - `ADR-0012`: Superseded by [ADR-0013](0013-rust-and-gitoxide-architecture.md) and removed.

Intentionally **do not** include an index of active ADRs in `docs/adrs/README.md`—the directory listing is already the index, so normal ADR additions should never require updating this file. Keep all Markdown paragraphs and list items unwrapped (single lines) and use plain ASCII quotes.

## Verification

- Confirm all links in `docs/adrs/README.md` resolve to existing files.
- Run `bin/check-format`.
