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
    use std::io::{self, Read};
    use std::os::unix::fs::FileTypeExt;

    use crate::test_common::{
        PtyOptions, PtySize, fd_has_cloexec, is_root, kill_process_group, make_fifo, open_pty,
        pgid_alive, pid_alive, pty_onlcr_enabled, pty_size, raise_signal, send_signal,
        spawn_fifo_writer,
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
    fn spawn_fifo_writer_handles_small_large_partial_and_unopened_reads() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. Small payload read to EOF.
        let small = tmp.path().join("small.fifo");
        make_fifo(&small);
        let writer = spawn_fifo_writer(&small, b"hello fifo\n");
        let mut buf = Vec::new();
        fs::File::open(&small)
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(buf, b"hello fifo\n");

        // 2. Large payload (> pipe buffer) streamed across WouldBlock/POLLOUT.
        let large = tmp.path().join("large.fifo");
        make_fifo(&large);
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let writer = spawn_fifo_writer(&large, &payload);
        let mut got = Vec::new();
        fs::File::open(&large)
            .unwrap()
            .read_to_end(&mut got)
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(got, payload);

        // 3. Partial read exits cleanly on finish without deadlocking.
        let partial = tmp.path().join("partial.fifo");
        make_fifo(&partial);
        let writer = spawn_fifo_writer(&partial, b"0123456789");
        let mut head = [0u8; 4];
        fs::File::open(&partial)
            .unwrap()
            .read_exact(&mut head)
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(&head, b"0123");

        // 4. Unopened FIFO cancels cleanly on finish and drop for both small and large payloads.
        let unopened_small = tmp.path().join("unopened-small.fifo");
        make_fifo(&unopened_small);
        spawn_fifo_writer(&unopened_small, b"never read")
            .finish()
            .unwrap();

        let unopened_large = tmp.path().join("unopened-large.fifo");
        make_fifo(&unopened_large);
        let guard = spawn_fifo_writer(&unopened_large, vec![b'x'; 256 * 1024]);
        drop(guard);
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
