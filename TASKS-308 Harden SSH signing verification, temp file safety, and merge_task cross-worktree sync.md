# TASKS-308: Harden SSH signing verification, temp file safety, and merge_task cross-worktree sync

Status: active
Topic: rust

## Description

Address High review findings #11 and #14 in src/signing.rs and src/cli/workflow.rs:

1. **SSH verification timestamp & revocation fail-closed (src/signing.rs):** Format commit_verify_time_arg with local time (or trailing Z for UTC) so OpenSSH ssh-keygen does not shift validity by the host UTC offset. In verify_ssh_signature, only ignore ErrorKind::NotFound when checking revocationFile (fail closed on EACCES, ELOOP, etc.).
2. **Temp directory/file permissions and UTF-8 cmdline splitting (src/signing.rs, src/cli/workflow.rs):** Create 0o700 temp directories and 0o600 O_EXCL temp files with collision-safe random/counter suffixes in make_temp_sig_dir and edit_in_editor instead of predictable /tmp names with default umask. Fix split_git_cmdline to accumulate bytes in Vec<u8> and decode UTF-8 instead of casting bytes via ch as char.
3. **Cross-worktree destination sync and unchecked-out verifier path (src/cli/workflow.rs):** In merge_task, locate any linked/primary worktree checked out to dest_ref (not only the caller's checkout), preflight its checkout before publishing dest_ref, and pass opened.common_dir rather than opened.work_dir to verify_merge_signature when dest_ref is unchecked out (ADR-0009).

Verify with bin/check-format, bin/vet, and bin/test, adding regression tests for each fix.
