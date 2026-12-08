# TASKS-365: Harden Git config filter neutralization, repo include symlinks, and duplicate include expansion in src/discovery.rs

Status: active

## Description

Split from `TASKS-359` (#2, #3) and `TASKS-360` (#4) (audits at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/discovery.rs:455-460`, `src/discovery.rs:569-585` (`evaluate_records_with_includes`, `load_included_file`)
- `src/discovery.rs:876-881` (`load_protected_config`)
- `src/discovery.rs:1107-1188` (`open_fail_closed`)
- `tests/adversarial_edge_cases.rs`

## Problem

Three related Git config loading defects exist in `src/discovery.rs`:

1. `open_fail_closed` neutralizes `filter.*.{clean,smudge,process}` and injects `ConfigScope::Command` overrides via string-formatted `gix::open::Options::config_overrides` (`format!("{key}=")` / `format!("{}={}", rec.key, v)`). In `gix` 0.91.0, `config_overrides` splits on the first `=` and trims tokens, so any filter or command-override subsection containing `=` or surrounding whitespace (for example `[filter "a=b"] clean = ...`) silently bypasses neutralization/override. Computing the neutralization list from step-8 records also leaves a TOCTOU window if `.git/config` changes before `open_opts`.
2. `load_included_file` (`src/discovery.rs:574`) hardcodes `no_follow = false` even for `ConfigScope::Local` and `ConfigScope::Worktree`, following symlinks in repository `[include]` / `[includeIf]` targets and contradicting its doc comment and ADR-0008.
3. `open_fail_closed` (`src/discovery.rs:1107-1114, 1147`) feeds already-expanded `protected_records` and `cmd_records` (which retain `include.path` entries) back into `evaluate_records_with_includes` under `full_ctx`, reading and duplicating every unconditional `[include]` twice and causing multiplicative/exponential record growth on nested includes.

## Fix Approach

- Immediately after `gix::ThreadSafeRepository::open_opts`, scrub external filter drivers (`clean`, `smudge`, `process` keys from all `"filter"` sections, or remove `"filter"` sections) and apply `ConfigScope::Command` overrides directly on `repo.config_snapshot_mut()` using parsed `(section, subsection, var)` components rather than string-formatted `config_overrides`.
- Pass `matches!(scope, ConfigScope::Local | ConfigScope::Worktree)` as `no_follow` in `load_included_file` while keeping `no_follow = false` for `System` and `Global` scopes.
- Keep raw unexpanded system/global and command records from config loading and pass those unexpanded slices into the `full_ctx` expansion in `open_fail_closed` so each `[include]` is evaluated once (matching `prospective_worktree_config` and `evaluate_branch_config`).
- Add regression tests in `tests/adversarial_edge_cases.rs` covering `[filter "a=b"]` neutralization, command overrides with `=` in subsections, symlinked repo-local `[include]` rejection, and single expansion of nested `[include]` chains.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
