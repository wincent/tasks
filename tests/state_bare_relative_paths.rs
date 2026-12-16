#![deny(unsafe_code)]

//! Dedicated single-test integration binary for bare-relative-path state
//! writes. Kept out of the multi-threaded unit test runner so mutating the
//! process working directory via `std::env::set_current_dir` can never race
//! with sibling tests.

use std::fs;
use std::path::{Path, PathBuf};

use tasks::state::{DurableBatch, atomic_write};

#[must_use = "dropping CwdGuard immediately restores the previous working directory"]
struct CwdGuard(PathBuf);

impl Drop for CwdGuard {
    fn drop(&mut self) {
        #[expect(
            clippy::disallowed_methods,
            reason = "dedicated single-test binary per ADR-0011"
        )]
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[test]
fn atomic_write_and_batch_succeed_for_bare_relative_paths() {
    let tmp = tempfile::TempDir::new().unwrap();
    let _cwd = CwdGuard(std::env::current_dir().unwrap());
    #[expect(
        clippy::disallowed_methods,
        reason = "dedicated single-test binary per ADR-0011"
    )]
    std::env::set_current_dir(tmp.path()).unwrap();

    atomic_write(Path::new("bare.txt"), b"hello-bare\n").unwrap();
    let mut batch = DurableBatch::default();
    batch
        .atomic_write(Path::new("batch-bare.txt"), b"hello-batch\n")
        .unwrap();
    batch.sync_directories().unwrap();

    drop(_cwd);
    assert_eq!(
        fs::read(tmp.path().join("bare.txt")).unwrap(),
        b"hello-bare\n"
    );
    assert_eq!(
        fs::read(tmp.path().join("batch-bare.txt")).unwrap(),
        b"hello-batch\n"
    );
}
