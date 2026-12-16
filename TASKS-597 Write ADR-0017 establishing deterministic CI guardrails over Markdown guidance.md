# TASKS-597: Write ADR-0017 establishing deterministic CI guardrails over Markdown guidance

Status: active

## Description

### Problem

Important repository invariants — including `unsafe` boundary rules (ADR-0014), module/function size and zero-speculative-trait principles (ADR-0015), disallowed `std`/`libc` APIs (ADR-0011, ADR-0014), and test-hygiene rules (`AGENTS.md`) — have historically lived primarily as Markdown prose. Markdown guidance is advisory and easily overlooked by both humans and coding agents until a periodic debt sweep catches drift.

### Desired behavior

- Create `docs/adrs/0017-deterministic-guardrails-over-markdown-guidance.md` (following the monotonic numbering rule in `docs/adrs/README.md`, where `0016` is the latest existing ADR).
- Structure the ADR consistently with existing ADRs (`Status`, `Context`, `Decision`, `Consequences`, and explicit cross-references to ADR-0005, ADR-0006, ADR-0008, ADR-0011, ADR-0013, ADR-0014, and ADR-0015).
- State the core architectural decision clearly:
  - **Shift guardrails left into deterministic checks**: whenever a project rule can be enforced mechanically with low false-positive rate, enforce it in `bin/ci` (and `.github/workflows/ci.yml`) rather than relying on Markdown reminders alone.
  - **Layered enforcement hierarchy** (aligned with ADR-0005's minimal-dependency posture and pinned stable Rust toolchain):
    1. **Compiler & built-in Clippy lints (`Cargo.toml` `[lints.*]` + `clippy.toml` via `bin/vet`)** first — safety docs, raw-pointer hygiene, `#[expect(..., reason = "...")]` over bare `#[allow(...)]`, function-length ceilings, and `disallowed-methods` for banned APIs.
    2. **Zero-dependency repo policy scripts (`bin/check-policy` via `bin/ci`)** second — for structural and architectural invariants that Clippy cannot express (crate-wide `unsafe_code` allowlists, production-line vs test-line module budgets, FFI syntax hazards like `dirent.d_name.as_ptr()`, no-speculative-traits checks, and test-assertion hygiene).
    3. **Reject nightly-coupled compiler-plugin lint frameworks (`cargo-dylint`)** for this repository: maintaining nightly `rustc_driver` lint crates conflicts with ADR-0005 and the pinned stable toolchain (`rust-version` in `Cargo.toml`) for marginal benefit beyond layers 1 and 2.
  - **Role of Markdown and periodic sweeps**: reserve Markdown (`AGENTS.md` and ADRs) for design rationale, escape-hatch criteria (when an explicit `#[expect(..., reason = "...")]` or policy allowlist entry is justified), and semantic qualities that static checks cannot prove (such as theatre tests, subtle multithreaded FFI races, or cross-file semantic duplication — which remain the domain of code review, periodic ADR-0006 sweeps, and optional offline tools like mutation testing).
  - **Escape-hatch discipline**: every exception to a deterministic check must be explicit, narrow, self-expiring where possible (`#[expect(..., reason = "...")]` rather than silent `#[allow(...)]`), and justified by a concrete reason referencing the relevant invariant or ADR.

### Invariants

- Do not hard-wrap Markdown paragraphs or list items (each paragraph and list item must be a single line, matching existing ADRs and `dprint` rules).
- Use ASCII quotes (`"`) and apostrophes (`'`) only.
- Do not modify `docs/adrs/README.md` unless a retired ADR list change is needed (it tracks numbering policy and retired ADRs only).

### Verification

- Run `bin/check-format` (including `dprint check` on the new ADR file) and review cross-references to ensure all relative ADR links resolve.
