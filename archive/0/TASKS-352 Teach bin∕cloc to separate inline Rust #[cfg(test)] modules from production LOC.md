# TASKS-352: Teach bin/cloc to separate inline Rust #[cfg(test)] modules from production LOC

Status: merged

## Description

`bin/cloc` currently classifies files solely by path regex (`test_re='(^tests/|^bin/test-)'`), so inline `#[cfg(test)]` test modules inside `src/` (~3,230 code lines / ~3,765 raw lines across 68 `#[test]` functions at `8ec8531`) are counted under `Non-test:` rather than `Test:`.

## Scope

- Update `bin/cloc` so Rust inline test modules (`#[cfg(test)]` blocks in `src/*.rs`) are counted under `Test:` instead of `Non-test:`, while non-test code in those same files remains under `Non-test:`.
- Preserve `bin/cloc`'s existing output layout (`Non-test:`, `Test:`, `All:`, `Summary:`), TTY color behavior, and passthrough arguments (`"$@"`).
- Ensure the splitting approach handles typical Rust inline test patterns cleanly (e.g., `#[cfg(test)] mod tests { ... }`, `#[cfg(test)] fn ...`, nested braces/raw strings/comments) without mutating tracked files.

## Verification

- Run `bin/cloc` and confirm inline `#[cfg(test)]` lines in `src/` are accounted under `Test:` and total `All:` LOC matches the unsplit file totals.
- Run `bin/check-format`, `bin/vet`, and `bin/test`.
