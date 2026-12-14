# TASKS-576: Normalize Pi transcript paths and keep store switches from reviving legacy sessions

Status: active

## Description

Follow-up to `635a9ba`, reviewed at `abfdcbd`. `src/cli/workflow/sessions.rs` can write the transcript through an unnormalized path while Pi resolves the explicit `--session` path lexically. A store path involving both symlinks and parent components can then leave Pi opening a different location. On switching back to the default store, a rejected current claim can also cause fallback to an unrelated legacy pointer.

## Acceptance

- Resolve the selected path with Pi-compatible semantics before preparing the header. Pass the same path to Pi and interpret relative inputs consistently for foreground, detached, and parallel launches. Preserve the task checkout as the session cwd.
- Consult the legacy pointer only if there was no saved transcript, not when a transcript belonged to a different store. On store switches, keep the checkout and never open or copy the rejected transcript.
- Test path normalization with a Pi-side resolver rather than a prefix-only mock, and separately test switching back with a legacy pointer still present. Preserve normal same-store resume and intentional legacy fallback.

## Verification

Run Pi launcher, detached/parallel, and session tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
