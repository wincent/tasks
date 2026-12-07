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
pub(crate) mod sys;
pub mod tail;
pub mod terminal;
pub mod transactions;
pub mod worktrees;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;

#[cfg(test)]
mod test_common_tests {
    use std::fs;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;

    use crate::test_common::{
        PtyOptions, PtySize, fd_has_cloexec, is_root, kill_process_group, make_fifo, open_pty,
        pgid_alive, pid_alive, send_signal,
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

        // SAFETY: `libc::winsize` is a plain C struct of integers where an
        // all-zero bit pattern is valid prior to `TIOCGWINSZ`.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: `slave` is a live owned PTY descriptor and `&mut ws` is a
        // valid, aligned writable `libc::winsize` buffer.
        let rc = unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) };
        assert_eq!(rc, 0);
        assert_eq!(ws.ws_row, 31);
        assert_eq!(ws.ws_col, 97);

        // SAFETY: `libc::termios` is a plain C POD struct where all-zero bits
        // are valid prior to initialization by `tcgetattr`.
        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `slave` is a live owned PTY descriptor and `&mut tio` is a
        // valid, aligned writable `libc::termios` buffer.
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut tio) }, 0);
        assert_eq!(tio.c_oflag & libc::ONLCR, 0, "expected ONLCR disabled");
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
