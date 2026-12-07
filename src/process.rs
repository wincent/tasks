use std::fs::File;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// Shell-like word splitting (no shell evaluation, expansion, or pipelines).
pub fn split_words(value: &str) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            if i + 1 == chars.len() {
                return Err("editor command ends with an escape".to_string());
            }
            i += 1;
            let next = chars[i];
            if quote == Some('"') && next != '"' && next != '\\' {
                word.push('\\');
            }
            word.push(next);
            started = true;
            i += 1;
            continue;
        }
        if quote == Some('"') {
            if c == '"' {
                quote = None;
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            started = true;
            i += 1;
            continue;
        }
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if started {
                result.push(std::mem::take(&mut word));
                started = false;
            }
            i += 1;
            continue;
        }
        word.push(c);
        started = true;
        i += 1;
    }

    if quote.is_some() {
        return Err("editor command has an unterminated quote".to_string());
    }
    if started {
        result.push(word);
    }
    if result.is_empty() || result[0].is_empty() {
        return Err("editor command must not be empty".to_string());
    }
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub err: Option<String>,
    pub raw_os_error: Option<i32>,
}

/// Run an external non-Git command capturing stdout/stderr, optionally in its
/// own process group (`setsid`).
pub fn run_captured(
    args: &[String],
    dir: Option<&Path>,
    env: Option<&[(String, String)]>,
    stdin_data: Option<&[u8]>,
    new_session: bool,
) -> RunResult {
    if args.is_empty() {
        return RunResult {
            code: 127,
            stdout: Vec::new(),
            stderr: Vec::new(),
            err: Some("empty external command".to_string()),
            raw_os_error: None,
        };
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    if let Some(vars) = env {
        cmd.env_clear();
        for (k, v) in vars {
            cmd.env(k, v);
        }
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if new_session {
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RunResult {
                code: 127,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(e.to_string()),
                raw_os_error: e.raw_os_error(),
            };
        }
    };

    let stdin_job = stdin_data.and_then(|input| child.stdin.take().map(|stdin| (stdin, input)));
    let wait_res = std::thread::scope(|scope| {
        let writer = stdin_job.map(|(mut stdin, input)| {
            scope.spawn(move || {
                use std::io::Write;
                let _ = stdin.write_all(input);
            })
        });
        let output = child.wait_with_output();
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        output
    });

    match wait_res {
        Ok(out) => {
            let code = if let Some(c) = out.status.code() {
                c
            } else if let Some(sig) = out.status.signal() {
                -sig
            } else {
                1
            };
            RunResult {
                code,
                stdout: out.stdout,
                stderr: out.stderr,
                err: None,
                raw_os_error: None,
            }
        }
        Err(e) => RunResult {
            code: 1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            err: Some(e.to_string()),
            raw_os_error: e.raw_os_error(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveOutcome {
    Exited(i32),
    Signaled(i32),
    SpawnError { code: i32, message: String },
    WaitError { message: String },
}

/// Run an interactive external command inheriting stdio and optional
/// non-`O_CLOEXEC` file descriptors (closing parent duplicates immediately
/// after `spawn`), distinguishing normal exit codes, signal termination,
/// spawn failures (127 for ENOENT, 126 for EACCES), and wait failures.
pub fn run_interactive_detailed_with_files(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
) -> InteractiveOutcome {
    if args.is_empty() {
        return InteractiveOutcome::SpawnError {
            code: 127,
            message: "empty external command".to_string(),
        };
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => {
            // Child has inherited the non-CLOEXEC descriptors; close parent's
            // duplicates immediately so unrelated threads cannot inherit them.
            drop(inherited_files);
            c
        }
        Err(e) => {
            drop(inherited_files);
            let code = match e.kind() {
                std::io::ErrorKind::NotFound => 127,
                std::io::ErrorKind::PermissionDenied => 126,
                _ => 1,
            };
            return InteractiveOutcome::SpawnError {
                code,
                message: format!("run {:?}: {e}", args[0]),
            };
        }
    };
    match child.wait() {
        Ok(status) => {
            if let Some(code) = status.code() {
                InteractiveOutcome::Exited(code)
            } else if let Some(sig) = status.signal() {
                InteractiveOutcome::Signaled(sig)
            } else {
                InteractiveOutcome::Exited(1)
            }
        }
        Err(e) => InteractiveOutcome::WaitError {
            message: format!("wait {:?}: {e}", args[0]),
        },
    }
}

/// Run an interactive external command inheriting stdio and distinguish normal
/// exit codes, signal termination, and spawn failures (127 for ENOENT, 126 for EACCES).
pub fn run_interactive_detailed(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
) -> InteractiveOutcome {
    run_interactive_detailed_with_files(args, dir, extra_env, Vec::new())
}

/// Run an interactive external command inheriting stdio and optional
/// non-`O_CLOEXEC` file descriptors (closing parent duplicates immediately
/// after `spawn`).
pub fn run_interactive_with_files(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
    inherited_files: Vec<File>,
) -> Result<i32, String> {
    if args.is_empty() {
        return Err("empty external command".to_string());
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => {
            drop(inherited_files);
            c
        }
        Err(e) => {
            drop(inherited_files);
            return Err(format!("run {}: {e}", args[0]));
        }
    };
    let status = child.wait().map_err(|e| format!("wait {}: {e}", args[0]))?;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|s| -s))
        .unwrap_or(1))
}

/// Run an interactive external command inheriting stdio.
pub fn run_interactive(
    args: &[String],
    dir: Option<&Path>,
    extra_env: &[(String, String)],
) -> Result<i32, String> {
    run_interactive_with_files(args, dir, extra_env, Vec::new())
}

fn quote_arg(value: &str) -> String {
    if !value.is_empty()
        && !value
            .chars()
            .any(|c| " \t\r\n'\"\\$`;&|<>()*?![]{}~".contains(c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub fn format_failure(args: &[String], result: &RunResult) -> String {
    let cmd_disp: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
    let mut parts = vec![format!(
        "Command failed (exit {}): {}",
        result.code,
        cmd_disp.join(" ")
    )];
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !stdout.trim().is_empty() {
        parts.push(format!("stdout:\n{}", stdout.trim()));
    }
    if !stderr.trim().is_empty() {
        parts.push(format!("stderr:\n{}", stderr.trim()));
    }
    if parts.len() == 1 {
        if let Some(ref e) = result.err {
            parts.push(e.clone());
        } else {
            parts.push("No stdout or stderr diagnostics were produced.".to_string());
        }
    }
    parts.join("\n")
}
