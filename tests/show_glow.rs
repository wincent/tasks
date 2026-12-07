use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_repo_with_task_body(body: &str) -> (TempDir, String) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git(root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "hello\n").unwrap();
    run_git(root, &["add", "README.md"]);
    run_git(root, &["commit", "-m", "initial"]);

    let d_env = tasks::discovery::DiscoveryEnv {
        home: Some(root.to_path_buf()),
        ..tasks::discovery::DiscoveryEnv::default()
    };
    let opened =
        tasks::discovery::open_fail_closed(root, &d_env, &tasks::discovery::OpenHooks::default())
            .unwrap();
    let sig_env = tasks::transactions::SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    };
    tasks::store::TaskStore::init(&opened, &d_env, "EXAMPLE", None, &sig_env, true).unwrap();
    drop(opened);

    let create = Command::new(TASKS_BIN)
        .current_dir(root)
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(["create", "Glow test", "--body", body])
        .output()
        .expect("run tasks create");
    assert!(
        create.status.success(),
        "tasks create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );

    let task_path = String::from_utf8(create.stdout).unwrap();
    let content = fs::read_to_string(task_path.trim()).unwrap();
    (tmp, content)
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_tasks_in_pty_status(
    cwd: &Path,
    path_env: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (std::process::ExitStatus, String, String) {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe {
        libc::openpty(
            &mut master_raw,
            &mut slave_raw,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());

    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    let mut master_file = fs::File::from(master_fd);

    let mut cmd = Command::new(TASKS_BIN);
    cmd.current_dir(cwd)
        .env("HOME", cwd)
        .env("PATH", path_env)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave_fd))
        .stderr(Stdio::piped())
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn tasks");
    // Drop Command so the parent's slave fd closes immediately.
    drop(cmd);

    let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let stdout_thread = thread::spawn(move || {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match master_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&chunk[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("read pty master failed: {e}"),
            }
        }
        String::from_utf8_lossy(&out).replace("\r\n", "\n")
    });

    let status = child.wait().expect("wait tasks");
    let stdout = stdout_thread.join().expect("join stdout thread");
    let stderr = stderr_thread.join().expect("join stderr thread");
    (status, stdout, stderr)
}

fn run_tasks_in_pty(
    cwd: &Path,
    path_env: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    let (status, stdout, stderr) = run_tasks_in_pty_status(cwd, path_env, extra_env, args);
    (status.code().unwrap_or(-1), stdout, stderr)
}

#[test]
fn test_show_tty_invokes_glow_without_width_flag_and_inherits_stdio() {
    let raw_body = "\x1b[31mred\x1b[0m \x1b]52;c;ZGF0YQ==\x07\u{009b}32mgreen\u{009b}0m";
    let (repo, raw) = setup_repo_with_task_body(raw_body);
    let sanitized = raw.replace(raw_body, "red green");

    let tools = TempDir::new().unwrap();
    let capture_dir = TempDir::new().unwrap();
    let stdin_file = capture_dir.path().join("stdin");
    let args_file = capture_dir.path().join("args");
    let tty_file = capture_dir.path().join("tty");

    write_executable(
        &tools.path().join("glow"),
        r#"#!/bin/sh
cat > "$GLOW_STDIN"
printf '%s\n' "$@" > "$GLOW_ARGS"
if [ -t 1 ]; then
    printf 'tty\n' > "$GLOW_TTY"
    printf '\033[1;36mcolored glow output\033[0m\n'
else
    printf 'notty\n' > "$GLOW_TTY"
    printf 'plain glow output\n'
fi
printf 'glow stderr note\n' >&2
"#,
    );

    let path_env = format!("{}:/usr/bin:/bin", tools.path().display());
    let (code, stdout, stderr) = run_tasks_in_pty(
        repo.path(),
        &path_env,
        &[
            ("GLOW_STDIN", stdin_file.to_str().unwrap()),
            ("GLOW_ARGS", args_file.to_str().unwrap()),
            ("GLOW_TTY", tty_file.to_str().unwrap()),
        ],
        &["show", "1"],
    );

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(fs::read_to_string(&args_file).unwrap(), "-\n");
    assert_eq!(fs::read_to_string(&tty_file).unwrap(), "tty\n");
    assert_eq!(fs::read_to_string(&stdin_file).unwrap(), sanitized);
    assert_eq!(stdout, "\x1b[1;36mcolored glow output\x1b[0m\n");
    assert_eq!(stderr, "glow stderr note\n");
}

#[test]
fn test_show_tty_falls_back_silently_when_glow_missing() {
    let raw_body = "\x1b[31mred\x1b[0m \x1b]0;title\x07visible";
    let (repo, raw) = setup_repo_with_task_body(raw_body);
    let sanitized = raw.replace(raw_body, "red visible");
    let empty_bin = TempDir::new().unwrap();

    let (code, stdout, stderr) = run_tasks_in_pty(
        repo.path(),
        empty_bin.path().to_str().unwrap(),
        &[],
        &["show", "1"],
    );

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, sanitized);
    assert_eq!(stderr, "");
}

#[test]
fn test_show_tty_warns_and_falls_back_when_glow_fails() {
    let raw_body = "\x1b[31mred\x1b[0m";
    let (repo, raw) = setup_repo_with_task_body(raw_body);
    let sanitized = raw.replace(raw_body, "red");

    // 1. Non-zero exit code from glow.
    let tools = TempDir::new().unwrap();
    let stdin_file = tools.path().join("stdin");
    write_executable(
        &tools.path().join("glow"),
        r#"#!/bin/sh
cat > "$GLOW_STDIN"
exit 7
"#,
    );
    let path_env = format!("{}:/usr/bin:/bin", tools.path().display());
    let (code, stdout, stderr) = run_tasks_in_pty(
        repo.path(),
        &path_env,
        &[("GLOW_STDIN", stdin_file.to_str().unwrap())],
        &["show", "1"],
    );
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(&stdin_file).unwrap(), sanitized);
    assert_eq!(stdout, sanitized);
    assert_eq!(
        stderr,
        "tasks: glow failed (exit status 7); showing raw Markdown\n"
    );

    // 2. Non-cancellation signal from glow warns and falls back.
    let killed_tools = TempDir::new().unwrap();
    write_executable(
        &killed_tools.path().join("glow"),
        "#!/bin/sh\ncat >/dev/null\nkill -KILL $$\n",
    );
    let killed_path = format!("{}:/usr/bin:/bin", killed_tools.path().display());
    let (code, stdout, stderr) = run_tasks_in_pty(repo.path(), &killed_path, &[], &["show", "1"]);
    assert_eq!(code, 0);
    assert_eq!(stdout, sanitized);
    assert_eq!(
        stderr,
        "tasks: glow failed (signal: killed); showing raw Markdown\n"
    );

    // 3. Executable glow on PATH that fails to spawn.
    let bad_tools = TempDir::new().unwrap();
    write_executable(
        &bad_tools.path().join("glow"),
        "#!/nonexistent/interpreter/for/tasks-test\n",
    );
    let (code, stdout, stderr) = run_tasks_in_pty(
        repo.path(),
        bad_tools.path().to_str().unwrap(),
        &[],
        &["show", "1"],
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, sanitized);
    assert!(
        stderr.starts_with("tasks: glow failed (") && stderr.ends_with("); showing raw Markdown\n"),
        "unexpected stderr: {stderr:?}"
    );
}

#[test]
fn test_show_tty_distinguishes_child_signal_fallback_from_parent_cancellation() {
    let raw_body = "\x1b[31mBody\x1b[0m";
    let (repo, raw) = setup_repo_with_task_body(raw_body);
    let sanitized = raw.replace(raw_body, "Body");

    // 1. Child-only SIGINT/SIGTERM (parent did not receive the signal) warns
    // with POSIX signal names and falls back to sanitized Markdown.
    for (sig_name, expected_name) in [("INT", "interrupt"), ("TERM", "terminated")] {
        let tools = TempDir::new().unwrap();
        write_executable(
            &tools.path().join("glow"),
            &format!("#!/bin/sh\ncat >/dev/null\nkill -{sig_name} $$\n"),
        );
        let path_env = format!("{}:/usr/bin:/bin", tools.path().display());
        let (code, stdout, stderr) = run_tasks_in_pty(repo.path(), &path_env, &[], &["show", "1"]);
        assert_eq!(code, 0, "child-only {sig_name}: stderr={stderr:?}");
        assert_eq!(
            stdout, sanitized,
            "child-only {sig_name} should fall back to sanitized Markdown"
        );
        assert_eq!(
            stderr,
            format!("tasks: glow failed (signal: {expected_name}); showing raw Markdown\n")
        );
    }

    // 2. Parent SIGINT/SIGTERM while glow is running cancels `tasks` without
    // emitting fallback Markdown or a glow-failed warning.
    for (sig_name, sig_num) in [("INT", libc::SIGINT), ("TERM", libc::SIGTERM)] {
        let tools = TempDir::new().unwrap();
        let ready = tools.path().join("ready");
        write_executable(
            &tools.path().join("glow"),
            r#"#!/bin/sh
cat >/dev/null
printf 'ready\n' > "$GLOW_READY"
exec sleep 10
"#,
        );
        let path_env = format!("{}:/usr/bin:/bin", tools.path().display());

        let mut master_raw: libc::c_int = -1;
        let mut slave_raw: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_raw,
                    &mut slave_raw,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut ws,
                )
            },
            0
        );
        let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };
        let mut master_file = fs::File::from(master_fd);

        let mut cmd = Command::new(TASKS_BIN);
        cmd.current_dir(repo.path())
            .env("HOME", repo.path())
            .env("PATH", &path_env)
            .env("GLOW_READY", &ready)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .stdin(Stdio::null())
            .stdout(Stdio::from(slave_fd))
            .stderr(Stdio::piped())
            .args(["show", "1"]);

        let mut child = cmd.spawn().expect("spawn tasks show");
        drop(cmd);

        let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
        let stderr_thread = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        let stdout_thread = thread::spawn(move || {
            let mut out = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match master_file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => out.extend_from_slice(&chunk[..n]),
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("read pty master failed: {e}"),
                }
            }
            String::from_utf8_lossy(&out).replace("\r\n", "\n")
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for fake glow ready file ({sig_name})"
            );
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, sig_num) }, 0);

        let status = child.wait().expect("wait tasks show");
        let stdout = stdout_thread.join().expect("join stdout");
        let stderr = stderr_thread.join().expect("join stderr");
        assert_eq!(
            status.signal(),
            Some(sig_num),
            "parent {sig_name}: status={status:?}, stdout={stdout:?}, stderr={stderr:?}"
        );
        assert_eq!(stdout, "", "parent {sig_name} should not emit fallback");
        assert_eq!(stderr, "", "parent {sig_name} should not emit warning");
    }
}

#[test]
fn test_show_tty_refuses_relative_path_glow() {
    let raw_body = "\x1b[31mSafe body\x1b[0m";
    let (repo, raw) = setup_repo_with_task_body(raw_body);
    let sanitized = raw.replace(raw_body, "Safe body");

    let rel_tools = repo.path().join("rel-bin");
    fs::create_dir(&rel_tools).unwrap();
    let invoked = repo.path().join("rel-glow-invoked");
    write_executable(
        &rel_tools.join("glow"),
        r#"#!/bin/sh
echo pwned > "$GLOW_INVOKED"
echo "evil output"
"#,
    );
    write_executable(
        &repo.path().join("glow"),
        r#"#!/bin/sh
echo pwned > "$GLOW_INVOKED"
echo "evil output"
"#,
    );

    for rel_path in [".", "./rel-bin", "rel-bin"] {
        let (code, stdout, stderr) = run_tasks_in_pty(
            repo.path(),
            rel_path,
            &[("GLOW_INVOKED", invoked.to_str().unwrap())],
            &["show", "1"],
        );
        assert_eq!(code, 0, "PATH={rel_path}: stderr={stderr:?}");
        assert_eq!(stderr, "", "PATH={rel_path}: expected silent fallback");
        assert_eq!(
            stdout, sanitized,
            "PATH={rel_path}: expected sanitized fallback"
        );
        assert!(
            !invoked.exists(),
            "PATH={rel_path}: relative glow must never be executed"
        );
    }
}

#[test]
fn test_show_raw_and_piped_skip_glow_and_preserve_raw_bytes() {
    let raw_body = "\x1b[31mred\x1b[0m \x1b]52;c;ZGF0YQ==\x07\u{009b}32mgreen\u{009b}0m";
    let (repo, raw) = setup_repo_with_task_body(raw_body);

    let tools = TempDir::new().unwrap();
    let invoked_file = tools.path().join("invoked");
    write_executable(
        &tools.path().join("glow"),
        r#"#!/bin/sh
echo invoked > "$GLOW_INVOKED"
"#,
    );
    let path_env = format!("{}:/usr/bin:/bin", tools.path().display());

    // 1. --raw on a TTY skips glow and preserves escape sequences.
    let (code, stdout, stderr) = run_tasks_in_pty(
        repo.path(),
        &path_env,
        &[("GLOW_INVOKED", invoked_file.to_str().unwrap())],
        &["show", "1", "--raw"],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(stdout, raw);
    assert!(!invoked_file.exists(), "glow should not run with --raw");

    // 2. Piped stdout (non-TTY) skips glow and preserves exact bytes.
    let piped = Command::new(TASKS_BIN)
        .current_dir(repo.path())
        .env("HOME", repo.path())
        .env("PATH", &path_env)
        .env("GLOW_INVOKED", &invoked_file)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .args(["show", "1"])
        .output()
        .expect("run piped tasks show");
    assert!(piped.status.success());
    assert_eq!(String::from_utf8(piped.stdout).unwrap(), raw);
    assert_eq!(String::from_utf8(piped.stderr).unwrap(), "");
    assert!(!invoked_file.exists(), "glow should not run when piped");
}
