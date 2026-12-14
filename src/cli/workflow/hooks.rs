use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::discovery::{ConfigRecord, DiscoveryEnv, OpenedRepository, expand_config_path};
use crate::process::{RunResult, format_failure, signal_name};

/// Resolve hooks directory matching Git's `core.hooksPath` (ADR-0008):
/// an explicitly empty `core.hooksPath` disables hooks, a valueless entry fails
/// closed, and `~` expands via `HOME`.
pub fn resolve_hooks_dir(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Option<PathBuf>, String> {
    resolve_hooks_dir_from_records(
        &opened.effective_records,
        env,
        &opened.common_dir,
        opened.work_dir.as_deref(),
    )
}

pub(super) fn resolve_hooks_dir_from_records(
    records: &[ConfigRecord],
    env: &DiscoveryEnv,
    common_dir: &Path,
    work_dir: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let configured = records
        .iter()
        .rev()
        .find(|rec| rec.key == "core.hookspath")
        .map(|rec| rec.value.as_deref());
    match configured {
        Some(Some("")) => Ok(None),
        Some(Some(v)) => {
            let expanded = expand_config_path(v, env.home.as_deref())?;
            if expanded.is_absolute() {
                Ok(Some(expanded))
            } else {
                Ok(Some(work_dir.unwrap_or(common_dir).join(expanded)))
            }
        }
        Some(None) => Err("core.hooksPath requires a value".to_string()),
        None => Ok(Some(common_dir.join("hooks"))),
    }
}

const AMBIENT_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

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
    for var in AMBIENT_GIT_ENV_VARS {
        cmd.env_remove(var);
    }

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

    let status = child.wait().map_err(|e| (None, e.to_string()))?;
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
///
/// Returns `Ok(true)` if the hook ran and exited with status 0, or `Ok(false)`
/// if hooks are disabled or the hook is absent/not executable.
pub fn run_hook_if_present_streaming(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    hook_name: &str,
    args: &[&str],
    err: &mut dyn Write,
) -> Result<bool, String> {
    let Some(hooks_dir) = resolve_hooks_dir(opened, env)? else {
        return Ok(false);
    };
    let hook = hooks_dir.join(hook_name);
    let meta = match fs::metadata(&hook) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(format!("inspect hook {}: {e}", hook.display())),
    };
    if !meta.file_type().is_file()
        || (meta.permissions().mode() & 0o111 == 0)
        || !crate::sys::is_executable_access(&hook)
    {
        return Ok(false);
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
        Ok(Ok(0)) => Ok(true),
        Ok(Ok(code)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: None,
            },
        )),
        Ok(Err(sig)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: 128 + sig,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(format!("signal: {}", signal_name(sig))),
            },
        )),
        Err((_, msg)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: -1,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(msg),
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
    use crate::test_common::{skip_if_root, write_executable};
    use crate::test_git::run_git;

    fn init_test_repo(tmp: &TempDir) -> (PathBuf, DiscoveryEnv) {
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), "init\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial commit"]);

        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            git_config_nosystem: true,
            git_config_global: Some(PathBuf::from("/dev/null")),
            ..Default::default()
        };
        (repo_dir, env)
    }

    fn append_config(repo_dir: &Path, snippet: &str) {
        let mut cfg = OpenOptions::new()
            .append(true)
            .open(repo_dir.join(".git/config"))
            .unwrap();
        cfg.write_all(snippet.as_bytes()).unwrap();
    }

    #[test]
    fn resolve_hooks_dir_rejects_valueless_core_hooks_path_in_config() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env) = init_test_repo(&tmp);
        append_config(&repo_dir, "\n[core]\n\thooksPath\n");

        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = resolve_hooks_dir(&opened, &env).unwrap_err();
        assert_eq!(err, "core.hooksPath requires a value");

        let hook_err =
            run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap_err();
        assert_eq!(hook_err, "core.hooksPath requires a value");
    }

    #[test]
    fn resolve_hooks_dir_rejects_valueless_core_hooks_path_in_git_config_parameters() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, mut env) = init_test_repo(&tmp);
        env.git_config_parameters = Some("'core.hooksPath'".to_string());

        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = resolve_hooks_dir(&opened, &env).unwrap_err();
        assert_eq!(err, "core.hooksPath requires a value");

        let hook_err =
            run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap_err();
        assert_eq!(hook_err, "core.hooksPath requires a value");
    }

    #[test]
    fn resolve_hooks_dir_empty_core_hooks_path_disables_hooks() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env) = init_test_repo(&tmp);
        let hooks_dir = repo_dir.join(".git/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        write_executable(&hooks_dir.join("post-merge"), "#!/bin/sh\nexit 1\n");
        run_git(&repo_dir, &["config", "core.hooksPath", ""]);

        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert_eq!(resolve_hooks_dir(&opened, &env).unwrap(), None);
        assert!(
            !run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
    }

    #[test]
    fn run_hook_if_present_streaming_supports_symlinks_and_enoexec_sh_fallback() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let hooks_dir = repo_dir.join(".git/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();

        // 0. Absent and non-executable hooks return Ok(false).
        assert!(
            !run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
        let hook_link = hooks_dir.join("post-merge");
        fs::write(&hook_link, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook_link, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            !run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
        fs::remove_file(&hook_link).unwrap();

        // 1. Symlinked executable hook runs and receives args.
        let marker_sym = tmp.path().join("symlink-hook.out");
        let real_hook = tmp.path().join("real-post-merge.sh");
        write_executable(
            &real_hook,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n",
                marker_sym.display()
            ),
        );
        symlink(&real_hook, &hook_link).unwrap();

        assert!(
            run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
        assert_eq!(fs::read_to_string(&marker_sym).unwrap(), "0");
        fs::remove_file(&hook_link).unwrap();

        // 2. Dangling symlink hook is silently skipped.
        symlink(tmp.path().join("missing-hook-target"), &hook_link).unwrap();
        assert!(
            !run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
        fs::remove_file(&hook_link).unwrap();

        // 3. Executable hook script WITHOUT `#!` shebang falls back to `/bin/sh` on ENOEXEC!
        let marker_sh = tmp.path().join("enoexec-hook.out");
        write_executable(
            &hook_link,
            &format!("printf 'ran:%s' \"$1\" > '{}'\n", marker_sh.display()),
        );
        assert!(
            run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
                .unwrap()
        );
        assert_eq!(fs::read_to_string(&marker_sh).unwrap(), "ran:0");

        // 4. Failing shebang-less hook streams stderr and propagates exit status.
        write_executable(&hook_link, "echo boom >&2\nexit 7\n");
        let mut hook_err = Vec::new();
        let err = run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut hook_err)
            .unwrap_err();
        let streamed = String::from_utf8(hook_err).unwrap();
        assert!(
            streamed.contains("boom") && err.contains("exit 7"),
            "streamed: {streamed:?}, err: {err}"
        );

        // 5. Hook with execute bit set only for others (0o601) has `mode & 0o111 != 0`,
        //    yet fails `access(X_OK)` for the non-root owner and must be skipped like Git
        //    rather than failing with EACCES on spawn.
        if !skip_if_root(
            "inaccessible 0o601 hook check in run_hook_if_present_streaming_supports_symlinks_and_enoexec_sh_fallback",
        ) {
            let marker_inaccessible = tmp.path().join("inaccessible-hook.out");
            fs::write(
                &hook_link,
                format!("#!/bin/sh\ntouch '{}'\n", marker_inaccessible.display()),
            )
            .unwrap();
            fs::set_permissions(&hook_link, fs::Permissions::from_mode(0o601)).unwrap();
            assert!(
                !run_hook_if_present_streaming(
                    &opened,
                    &env,
                    "post-merge",
                    &["0"],
                    &mut Vec::new()
                )
                .unwrap()
            );
            assert!(
                !marker_inaccessible.exists(),
                "inaccessible 0o601 hook must be skipped via access(X_OK)"
            );
        }
    }
}
