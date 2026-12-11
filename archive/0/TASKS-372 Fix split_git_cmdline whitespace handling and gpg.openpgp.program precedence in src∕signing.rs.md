# TASKS-372: Fix split_git_cmdline whitespace handling and gpg.openpgp.program precedence in src/signing.rs

Status: merged

## Description

Split from `TASKS-360` (#5) (Correctness audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/signing.rs:120-132` (`parse_signing_policy`)
- `src/signing.rs:138-186` (`split_git_cmdline`)
- `src/process.rs:20` (`split_words` reference pattern)

## Problem

1. `split_git_cmdline` calls `push_word` on whitespace even before a word has started: leading whitespace (such as `" ssh-add -L"` in `gpg.ssh.defaultKeyCommand`) pushes an empty `args[0]` and fails with `"defaultKeyCommand has empty executable"`, and trailing whitespace (such as `"ssh-add -L "`) appends a spurious empty `""` argument at line 181.
2. `parse_signing_policy` writes both `gpg.program` and `gpg.openpgp.program` directly into `p.programs["openpgp"]` in config encounter order, so a later `gpg.program` clobbers an earlier `gpg.openpgp.program`, violating Git's `gpg-interface.c` precedence where `gpg.openpgp.program` always takes precedence over the legacy fallback `gpg.program`.

## Fix Approach

- Track an `in_word: bool` flag in `split_git_cmdline` (matching `split_words` in `src/process.rs:20`) so leading, consecutive, and trailing whitespace are skipped while explicitly quoted empty arguments (`""`) are preserved.
- In `parse_signing_policy`, store `gpg.program` in a separate variable during the config loop and populate `"openpgp"` from it only if `gpg.openpgp.program` was not explicitly set.
- Add unit tests in `src/signing.rs` covering leading/trailing/consecutive whitespace, quoted empty args, and `gpg.openpgp.program` vs `gpg.program` in both config orders.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
