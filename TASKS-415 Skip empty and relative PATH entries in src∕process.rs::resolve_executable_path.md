# TASKS-415: Skip empty and relative PATH entries in src/process.rs::resolve_executable_path

Status: merged

## Description

Origin: `TASKS-405` (Finding 3), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

`resolve_executable_path` (`src/process.rs:131-180`, lines 154-166) resolves empty (`""`) and relative (`"."`, `"bin"`, etc.) `$PATH` segments against the child working directory `dir`. Callers set `dir` to repository or worktree directories (`src/signing.rs:277,349,405,474,526` for `gpg`/`gpgsm`/`ssh-keygen`/`gpg.ssh.defaultKeyCommand`, `src/cli/workflow/editor.rs:84` for `$VISUAL`/`$EDITOR`/`vi`, and `src/cli/mod.rs:2084` for `tasks sh`). Unlike `find_executable_in_path` (`src/cli/workflow/parallel.rs:33-43`), this allows a repository-local binary (such as `./gpg` or `./vi`) to be executed when `$PATH` has a leading, trailing, empty, or relative entry.

## Fix Approach

- In `src/process.rs::resolve_executable_path` (lines 154-166), skip empty and non-absolute `PATH` segments (`if segment.is_empty() || !seg_path.is_absolute() { continue; }`), matching `find_executable_in_path`.
- Preserve explicit slash-containing relative executable paths (such as `./run-checks`) through the existing `program.contains('/')` fast path at `src/process.rs:142`.
- Add unit tests in `src/process.rs` confirming empty/relative `$PATH` segments never resolve executables from `dir`, while absolute `$PATH` entries and explicit `./script` paths continue to work.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
