# TASKS-604: Enforce no-hard-wrap Markdown in .dprint.jsonc and add --locked and shellcheck gates to CI

Status: merged

## Description

### Problem

Three cheap, zero-noise formatting and CI guardrails are currently unenforced despite already passing cleanly on `HEAD`:

1. `.dprint.jsonc:6` sets `"textWrap": "maintain"` under `"markdown"`, which preserves hard-wrapped paragraphs instead of rejecting them in `bin/check-format` or unwrapping them in `bin/format` — leaving ADR-0006 Dimension 6's no-hard-wrap Markdown rule unenforced. Running `dprint check` with `"textWrap": "never"` already exits 0 with zero diffs across all 25 tracked `.md` files.
2. Neither `bin/ci` nor `.github/workflows/ci.yml` verifies `Cargo.lock` freshness with `--locked`, even though `bin/package-release:108` builds with `cargo build --release --locked` (ADR-0005 / ADR-0013). A forgotten `Cargo.lock` update silently rewrites the lockfile during CI, passes `main`, and fails only after a signed release tag is pushed.
3. Six scripts under `bin/` already contain `# shellcheck disable=...` annotations and `shellcheck bin/*` passes with zero warnings across all 18 scripts on `HEAD`, yet neither `bin/ci` nor `.github/workflows/ci.yml` runs `shellcheck`.

### Desired behavior

- **Enforce unwrapped Markdown in `.dprint.jsonc`**:
  - Change `"textWrap": "maintain"` to `"textWrap": "never"` at `.dprint.jsonc:6`.
- **Add `--locked` verification to `bin/ci` and `.github/workflows/ci.yml`**:
  - Run `cargo metadata --locked --format-version=1 >/dev/null` early in `bin/ci` and `.github/workflows/ci.yml` (before `bin/test` / `bin/vet`) so stale `Cargo.lock` files fail fast without silently mutating the working tree.
- **Add `shellcheck bin/*` to `bin/ci` and `.github/workflows/ci.yml`**:
  - Run `shellcheck bin/*` in both `bin/ci` and `.github/workflows/ci.yml` (pre-installed on GitHub Ubuntu runners and locally; zero new dependencies).

### Invariants

- Do not alter existing release/test script behavior or loosen any existing `shellcheck` directives.
- Ensure `bin/check-format` exits 0 with zero diffs on all tracked Markdown and Rust files.

### Verification

- Run `cargo metadata --locked --format-version=1 >/dev/null`, `shellcheck bin/*`, `bin/check-format`, `bin/vet`, and `bin/test-release`.
