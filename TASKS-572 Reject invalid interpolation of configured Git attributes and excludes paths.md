# TASKS-572: Reject invalid interpolation of configured Git attributes and excludes paths

Status: merged

## Description

Follow-up to TASKS-558, reviewed at `abfdcbd`. `src/discovery.rs::resolve_gix_config_path_target` discards interpolation errors. Before TASKS-558, downstream gix could report them. Now preflight snapshots are authoritative, so an invalid configured `core.attributesFile` or `core.excludesFile` silently removes that rule source.

## Acceptance

- Distinguish invalid configured-path interpolation from an explicit empty override, a successfully resolved missing file, and an unset key. Fail closed with a concise redacted diagnostic on invalid interpolation.
- Preserve existing absolute/relative and valid tilde handling, optional-file behavior, and use of the same preflighted bytes by normal, prospective, and branch-context consumers.
- Test both keys, including success for the empty/missing cases and refusal for invalid interpolation.

## Verification

Run the discovery and attributes/excludes preflight tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
