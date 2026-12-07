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
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileTypeExt;

    use crate::test_common::{PtyOptions, PtySize, make_fifo, open_pty};

    #[test]
    fn open_pty_sets_cloexec_winsize_and_optional_onlcr() {
        let (master, slave) = open_pty(PtyOptions {
            size: Some(PtySize { rows: 31, cols: 97 }),
            disable_onlcr: true,
        });
        for file in [&master, &slave] {
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0);
            assert_ne!(flags & libc::FD_CLOEXEC, 0, "expected FD_CLOEXEC");
        }

        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) },
            0
        );
        assert_eq!(ws.ws_row, 31);
        assert_eq!(ws.ws_col, 97);

        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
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
}
