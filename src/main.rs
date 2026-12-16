#![deny(unsafe_code)]

use std::io::{self, IsTerminal as _, Write as _};

use tasks::cli::{CliContext, adopt_inherited_ready_fd, run_cli, take_startup_detached_ready_fd};

fn main() {
    let mut argv = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(s) => argv.push(s),
            Err(_) => {
                let mut stderr = io::stderr().lock();
                let _ = writeln!(stderr, "tasks: task text must be UTF-8");
                std::process::exit(1);
            }
        }
    }

    // Sole `unsafe` call boundary outside `src/sys`: adopt the inherited
    // numeric `--ready-fd` passed across `exec` from the parent launcher once
    // at process startup, before opening any repository or other files.
    let detached_ready_file = if let Some(ready_fd) = take_startup_detached_ready_fd(&mut argv) {
        #[expect(
            unsafe_code,
            reason = "sole startup boundary adopting inherited --ready-fd per ADR-0014"
        )]
        let adopted = {
            // SAFETY: Executed once at process startup in `main` while the
            // process is still single-threaded and before spawning threads or
            // opening any descriptors beyond stdio (0, 1, 2), so no other
            // thread can concurrently open, close, or reallocate `ready_fd`.
            // `ready_fd` (`>= 3`) is the numeric `--ready-fd` inherited across
            // `exec` exclusively for this `__run-detached` worker process, and
            // `adopt_inherited_ready_fd` verifies via `fcntl(F_GETFD)`,
            // `fstat` (`S_IFIFO`), and `fcntl(F_GETFL)` (writable) before
            // setting `FD_CLOEXEC` and wrapping the FD, failing closed without
            // closing an unowned descriptor.
            unsafe { adopt_inherited_ready_fd(ready_fd) }
        };
        match adopted {
            Ok(file) => Some(file),
            Err(msg) => {
                let mut stderr = io::stderr().lock();
                let _ = writeln!(stderr, "tasks: {msg}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let stdin_is_tty = stdin.is_terminal();
    let stdout_is_tty = stdout.is_terminal();
    let stderr_is_tty = stderr.is_terminal();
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
    ctx.detached_ready_file = detached_ready_file;
    let code = run_cli(&argv, &mut ctx);
    std::process::exit(code);
}
