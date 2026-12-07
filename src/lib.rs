#![deny(unsafe_code)]

pub mod cli;
pub mod config;
pub mod discovery;
pub mod history;
pub mod inspect;
pub mod process;
pub mod query;
pub mod safe_fs;
pub mod signing;
pub mod sparse_merge;
pub mod state;
pub mod store;
#[allow(unsafe_code)]
pub(crate) mod sys;
pub mod tail;
pub mod terminal;
pub mod transactions;
pub mod worktrees;

#[cfg(test)]
#[allow(unsafe_code)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;

#[cfg(test)]
mod test_common_tests {
    use std::fs;
    use std::io;
    use std::os::unix::fs::FileTypeExt;

    use crate::test_common::{
        PtyOptions, PtySize, fd_has_cloexec, is_root, kill_process_group, make_fifo, open_pty,
        pgid_alive, pid_alive, pty_onlcr_enabled, pty_size, raise_signal, send_signal,
    };

    #[test]
    fn open_pty_sets_cloexec_winsize_and_optional_onlcr() {
        let (master, slave) = open_pty(PtyOptions {
            size: Some(PtySize { rows: 31, cols: 97 }),
            disable_onlcr: true,
        });
        for file in [&master, &slave] {
            assert!(fd_has_cloexec(file), "expected FD_CLOEXEC");
        }

        let size = pty_size(&slave);
        assert_eq!(size.rows, 31);
        assert_eq!(size.cols, 97);
        assert!(!pty_onlcr_enabled(&slave), "expected ONLCR disabled");
    }

    #[test]
    fn make_fifo_creates_named_pipe() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fifo = tmp.path().join("pipe.fifo");
        make_fifo(&fifo);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    }

    #[test]
    fn process_helpers_validate_ids_and_probe_self() {
        for invalid in [0, -1, -42] {
            assert_eq!(
                send_signal(invalid, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                raise_signal(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert!(!pid_alive(invalid));
        }
        for invalid in [1, 0, -1, -42] {
            assert_eq!(
                kill_process_group(invalid, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert!(!pgid_alive(invalid));
        }

        let self_pid = std::process::id() as libc::pid_t;
        assert!(pid_alive(self_pid));
        assert!(send_signal(self_pid, 0).is_ok());
        let _ = is_root();
    }
}
