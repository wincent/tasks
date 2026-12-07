use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::discovery::{DiscoveryEnv, OpenedRepository, expand_config_path};
use crate::process::{RunResult, format_failure, run_captured, signal_name};

/// Resolve hooks directory matching Git's `core.hooksPath` (ADR-0008):
/// an explicitly empty `core.hooksPath` disables hooks; `~` expands via `HOME`.
pub fn resolve_hooks_dir(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Option<PathBuf>, String> {
    let mut configured: Option<Option<String>> = None;
    for rec in &opened.effective_records {
        if rec.key == "core.hookspath" {
            configured = Some(rec.value.clone());
        }
    }
    match configured {
        Some(Some(v)) if v.is_empty() => Ok(None), // Empty disables hooks!
        Some(Some(v)) => {
            let expanded = expand_config_path(&v, env.home.as_deref())?;
            if expanded.is_absolute() {
                Ok(Some(expanded))
            } else {
                let base = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
                Ok(Some(base.join(expanded)))
            }
        }
        Some(None) => Ok(None),
        None => Ok(Some(opened.common_dir.join("hooks"))),
    }
}

fn spawn_hook_streaming(
    cmd_args: &[String],
    workdir: &Path,
    err: &mut dyn Write,
) -> Result<Result<i32, i32>, (Option<i32>, String)> {
    let (mut read_pipe, write_pipe) =
        io::pipe().map_err(|e| (None, format!("create hook pipe: {e}")))?;
    let write_pipe2 = write_pipe
        .try_clone()
        .map_err(|e| (None, format!("clone hook pipe: {e}")))?;

    let mut cmd = Command::new(&cmd_args[0]);
    cmd.args(&cmd_args[1..])
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(write_pipe))
        .stderr(Stdio::from(write_pipe2));

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err((e.raw_os_error(), e.to_string())),
    };
    drop(cmd);

    let mut buf = [0u8; 4096];
    loop {
        match read_pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = err.write_all(&buf[..n]);
                let _ = err.flush();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let status = child
        .wait()
        .map_err(|e| (e.raw_os_error(), e.to_string()))?;
    if let Some(code) = status.code() {
        Ok(Ok(code))
    } else if let Some(sig) = status.signal() {
        Ok(Err(sig))
    } else {
        Ok(Ok(1))
    }
}

/// Run a Git hook if present and executable, following symlinks, falling back
/// to `/bin/sh` on `ENOEXEC`, and streaming hook stdout/stderr directly to
/// `err` (matching Git and Go `internal/cli/hooks.go`).
pub fn run_hook_if_present_streaming(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    hook_name: &str,
    args: &[&str],
    err: &mut dyn Write,
) -> Result<(), String> {
    let Some(hooks_dir) = resolve_hooks_dir(opened, env)? else {
        return Ok(());
    };
    let hook = hooks_dir.join(hook_name);
    let meta = match fs::metadata(&hook) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(());
        }
        Err(e) => return Err(format!("inspect hook {}: {e}", hook.display())),
    };
    if !meta.file_type().is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return Ok(());
    }
    let mut cmd_args = vec![hook.to_string_lossy().into_owned()];
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let workdir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);

    let outcome = match spawn_hook_streaming(&cmd_args, workdir, err) {
        Err((Some(libc::ENOEXEC), _)) => {
            let mut sh_args = Vec::with_capacity(cmd_args.len() + 1);
            sh_args.push("/bin/sh".to_string());
            sh_args.extend(cmd_args);
            cmd_args = sh_args;
            spawn_hook_streaming(&cmd_args, workdir, err)
        }
        other => other,
    };

    match outcome {
        Ok(Ok(0)) => Ok(()),
        Ok(Ok(code)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: None,
                raw_os_error: None,
            },
        )),
        Ok(Err(sig)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: 128 + sig,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(format!("signal: {}", signal_name(sig))),
                raw_os_error: None,
            },
        )),
        Err((raw, msg)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: -1,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(msg),
                raw_os_error: raw,
            },
        )),
    }
}

/// Run a Git hook if present and executable, following symlinks and falling
/// back to `/bin/sh` on `ENOEXEC` (matching Git and Go `internal/cli/hooks.go`).
pub fn run_hook_if_present(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    hook_name: &str,
    args: &[&str],
) -> Result<(), String> {
    let Some(hooks_dir) = resolve_hooks_dir(opened, env)? else {
        return Ok(());
    };
    let hook = hooks_dir.join(hook_name);
    let meta = match fs::metadata(&hook) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(());
        }
        Err(e) => return Err(format!("inspect hook {}: {e}", hook.display())),
    };
    if !meta.file_type().is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return Ok(());
    }
    let mut cmd_args = vec![hook.to_string_lossy().into_owned()];
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let workdir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
    let mut res = run_captured(&cmd_args, Some(workdir), None, None, true);
    if res.raw_os_error == Some(libc::ENOEXEC) {
        let mut sh_args = Vec::with_capacity(cmd_args.len() + 1);
        sh_args.push("/bin/sh".to_string());
        sh_args.extend(cmd_args);
        cmd_args = sh_args;
        res = run_captured(&cmd_args, Some(workdir), None, None, true);
    }
    if res.code != 0 || res.err.is_some() {
        return Err(format_failure(&cmd_args, &res));
    }
    Ok(())
}
