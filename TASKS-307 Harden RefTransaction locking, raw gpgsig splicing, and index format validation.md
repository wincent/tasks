# TASKS-307: Harden RefTransaction locking, raw gpgsig splicing, and index format validation

Status: blocked
Topic: rust

## Description

Address High review findings #6, #9, #12, and Low #18 in src/transactions.rs and callers:

1. **RefTransaction unlock-relock race (src/transactions.rs):** Hold gix-ref's prepared transaction for target_ref from prepare() through commit() alongside sorted gix::lock::Marker guard locks instead of dropping target_lock before preparing. Avoid fs::create_dir_all before validation succeeds, verify exact-case ref names on APFS, and map pre-commit CAS failures to RefTxError::Changed rather than RefTxError::Publication.
2. **Raw gpgsig header byte fidelity (src/transactions.rs):** Implement write_signed_commit and extract_commit_signature by splicing/stripping the single gpgsig header directly on raw commit bytes before the blank-line body separator instead of round-tripping through Commit::try_from / write_to (preserving -0000 timestamps, header order, and extra headers verbatim).
3. **Wire validate_index_format_file into live operations:** Call validate_index_format_file before opening or mutating .git/index in src/sparse_merge.rs, src/inspect.rs, and src/store/mod.rs so split (link), sparse (sdir), and unknown index extensions fail closed.
4. **Local timezone offset for fallback signatures (src/transactions.rs):** Use libc::localtime_r (tm_gmtoff) instead of +0000 UTC when GIT_AUTHOR_DATE / GIT_COMMITTER_DATE are unset.

Verify with bin/check-format, bin/vet, and bin/test, adding regression tests for each change.
