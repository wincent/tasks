# TASKS-421: Parse SSH commit verification timestamps from raw committer header bytes

Status: merged

## Description

Origin: `TASKS-406` (Finding 8), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

When `merge.verifySignatures = true` and a commit uses an SSH signature, `verify_ssh_signature` calls `commit_verify_time_arg(payload)` (`src/signing.rs:415-442`) on the full raw commit bytes returned by `extract_commit_signature`. Line 416 calls `std::str::from_utf8(payload)` over the entire commit (headers plus message body), failing with `"signed commit has non-UTF-8 payload"` whenever the commit message or author header contains non-UTF-8 bytes (such as legacy encodings with an `encoding` header, which Git, `extract_commit_signature`, OpenPGP, and X.509 verification all permit).

## Fix Approach

- In `commit_verify_time_arg` (`src/signing.rs:415-442`), slice the raw commit headers up to the first `b"\n\n"` byte sequence, locate the line starting with `b"committer "`, slice after the last `b"> "`, and decode only the ASCII timestamp/offset bytes with `std::str::from_utf8`.
- Add a unit test in `src/signing.rs` (and/or integration test in `tests/integration/signing.rs`) verifying `commit_verify_time_arg` succeeds on a commit payload with non-UTF-8 body and author bytes while still rejecting malformed committer timestamps.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
