#![allow(dead_code)]

use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Stdio;

/// Window dimensions passed to `openpty`.
#[derive(Debug, Clone, Copy)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
}

/// Configuration for [`open_pty`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PtyOptions {
    pub size: Option<PtySize>,
    pub disable_onlcr: bool,
}

/// Open a PTY `(master, slave)` pair wrapped in RAII [`File`] handles.
///
/// Both descriptors have `FD_CLOEXEC` set immediately, optional `winsize` is
/// passed via `&mut libc::winsize`, and `ONLCR` is optionally cleared on the
/// slave so callers can compare raw `\n` bytes.
pub fn open_pty(opts: PtyOptions) -> (File, File) {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let mut ws = opts.size.map(|size| libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    });
    let ws_ptr = ws
        .as_mut()
        .map_or(std::ptr::null_mut(), |ws| ws as *mut libc::winsize);

    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            ws_ptr,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    assert!(
        master_fd >= 0 && slave_fd >= 0,
        "openpty returned invalid fds: master={master_fd}, slave={slave_fd}"
    );

    // Wrap both descriptors immediately so any later assertion closes them.
    let master = unsafe { File::from_raw_fd(master_fd) };
    let slave = unsafe { File::from_raw_fd(slave_fd) };

    set_cloexec(&master);
    set_cloexec(&slave);

    if opts.disable_onlcr {
        disable_onlcr(&slave);
    }

    (master, slave)
}

/// Duplicate a PTY slave `File` into `(stdin, stdout, stderr)` `Stdio` handles
/// using safe [`File::try_clone`], consuming `slave` so the parent keeps no
/// extra copy open.
pub fn pty_stdio_all(slave: File) -> (Stdio, Stdio, Stdio) {
    let stdin = slave.try_clone().expect("clone pty slave for stdin");
    let stdout = slave.try_clone().expect("clone pty slave for stdout");
    (Stdio::from(stdin), Stdio::from(stdout), Stdio::from(slave))
}

/// Set `O_NONBLOCK` on a file descriptor (e.g. a PTY master).
pub fn set_nonblocking(file: &File) {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFL) failed: {}",
        std::io::Error::last_os_error()
    );
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(
        rc,
        0,
        "fcntl(F_SETFL, O_NONBLOCK) failed: {}",
        std::io::Error::last_os_error()
    );
}

fn set_cloexec(file: &File) {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(
        flags >= 0,
        "fcntl(F_GETFD) failed: {}",
        std::io::Error::last_os_error()
    );
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    assert_eq!(
        rc,
        0,
        "fcntl(F_SETFD, FD_CLOEXEC) failed: {}",
        std::io::Error::last_os_error()
    );
}

fn disable_onlcr(slave: &File) {
    let fd = slave.as_raw_fd();
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::tcgetattr(fd, &mut tio) };
    assert_eq!(
        rc,
        0,
        "tcgetattr failed: {}",
        std::io::Error::last_os_error()
    );
    tio.c_oflag &= !libc::ONLCR;
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &tio) };
    assert_eq!(
        rc,
        0,
        "tcsetattr failed: {}",
        std::io::Error::last_os_error()
    );
}

/// Create a named pipe (FIFO) at `path` with mode `0o600`.
pub fn make_fifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .unwrap_or_else(|e| panic!("invalid FIFO path {}: {e}", path.display()));
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo failed for {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}
