use std::io;
use std::os::unix::io::AsRawFd;

use tasks::cli::{CliContext, run_cli};
use tasks::terminal::is_terminal_fd;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let stdin_is_tty = is_terminal_fd(stdin.as_raw_fd());
    let stdout_is_tty = is_terminal_fd(stdout.as_raw_fd());
    let stderr_is_tty = is_terminal_fd(stderr.as_raw_fd());
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    let mut ctx = CliContext::from_process(
        &mut in_lock,
        &mut out_lock,
        &mut err_lock,
        stdin_is_tty,
        stdout_is_tty,
        stderr_is_tty,
    );
    let code = run_cli(&argv, &mut ctx);
    std::process::exit(code);
}
