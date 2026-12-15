# TASKS-462: Restrict CRC-24 checksum line skipping in validate_armor to OpenPGP

Status: merged

## Description

Source: `TASKS-455` (Correctness Finding 1).

## Problem

In `src/signing.rs:576-595`, `validate_armor` skips every body line starting with `'='` regardless of `expected_format` in order to ignore OpenPGP RFC 4880 CRC-24 checksum lines (`=XXXX`). Because OpenSSH `ssh-keygen -Y sign` wraps `SSHSIG` base64 at 70 columns (`70 % 4 == 2`), any valid SSH signature whose raw byte length satisfies `len % 105 == 52` (common with OpenSSH user certificates `ssh-*-cert-v01@openssh.com`) ends with a standalone `==` padding line before `-----END SSH SIGNATURE-----`. Skipping that line truncates the padding and causes `is_valid_base64` to reject every signed commit.

## Fix Approach

- In `src/signing.rs::validate_armor`, only skip a CRC-24 checksum line when `expected_format == "openpgp"` and it is the final non-empty body line matching `line.len() == 5 && line.starts_with('=') && !line[1..].contains('=') && is_valid_base64(&line[1..])`.
- Never skip `'='`-prefixed lines for `"ssh"` or `"x509"`, and never skip `"=="` padding lines.
- Add unit tests in `src/signing.rs` covering a 70-column-wrapped SSH signature ending with a standalone `"=="` line as well as valid/invalid OpenPGP CRC-24 lines.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
