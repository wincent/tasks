#![deny(unsafe_code)]

pub mod cli;
pub mod config;
pub mod discovery;
pub mod history;
pub(crate) mod info_rules;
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
pub(crate) mod test_git {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use crate::test_common::with_isolated_git_home;

    const SCRUBBED_ENV_VARS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_DATE",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_SYSTEM",
        "GIT_TEMPLATE_DIR",
        "GIT_NAMESPACE",
        "GIT_GRAFT_FILE",
        "GIT_REPLACE_REF_BASE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_DEFAULT_HASH",
        "GIT_DEFAULT_REF_FORMAT",
        "TMUX",
        "NO_COLOR",
        "TASKS_TERMINAL_STATUS",
        "PI_CODING_AGENT_DIR",
    ];

    /// Build an isolated `git` command in `dir` using `home` for `HOME`/`XDG_CONFIG_HOME`.
    pub(crate) fn git_cmd(dir: &Path, home: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.invalid");
        for var in SCRUBBED_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd
    }

    fn run_git_env_with_home(
        dir: &Path,
        home: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> String {
        let mut cmd = git_cmd(dir, home);
        cmd.args(args);
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8 stdout")
    }

    /// Run `git` in `dir` with full host-environment isolation and optional
    /// test-specific environment overrides, returning UTF-8 stdout on success.
    ///
    /// Reuses a caller-supplied `HOME` in `extra_env` when present, otherwise
    /// uses the thread-local immutable empty temp home directory.
    pub(crate) fn run_git_env(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
        if let Some(&(_, supplied_home)) = extra_env.iter().rev().find(|&&(k, _)| k == "HOME") {
            return run_git_env_with_home(dir, Path::new(supplied_home), args, extra_env);
        }
        with_isolated_git_home(|home| run_git_env_with_home(dir, home, args, extra_env))
    }

    /// Run `git` in `dir` with full host-environment isolation, returning UTF-8 stdout.
    pub(crate) fn run_git(dir: &Path, args: &[&str]) -> String {
        run_git_env(dir, args, &[])
    }

    /// Run `git` in `dir` with piped stdin and full host-environment isolation,
    /// returning UTF-8 stdout on success.
    pub(crate) fn run_git_stdin(dir: &Path, args: &[&str], stdin_bytes: &[u8]) -> String {
        with_isolated_git_home(|home| {
            let mut child = git_cmd(dir, home)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn git");
            {
                let mut stdin = child.stdin.take().expect("git stdin pipe");
                stdin.write_all(stdin_bytes).expect("write git stdin");
            }
            let out = child.wait_with_output().expect("wait git");
            assert!(
                out.status.success(),
                "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).expect("utf8 stdout")
        })
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashMap;
        use std::ffi::{OsStr, OsString};
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};
        use std::thread;

        use tempfile::TempDir;

        use super::*;

        #[test]
        fn isolated_git_home_is_reused_read_only_outside_out_dir_and_cleaned_up() {
            let first = with_isolated_git_home(Path::to_path_buf);
            let second = with_isolated_git_home(Path::to_path_buf);
            assert_eq!(first, second);
            assert!(
                !first.starts_with(Path::new(env!("OUT_DIR"))),
                "isolated git home {} must live in runtime temp storage, not OUT_DIR",
                first.display()
            );
            let meta = fs::symlink_metadata(&first).unwrap();
            assert!(meta.file_type().is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o500);
            assert!(fs::read_dir(&first).unwrap().next().is_none());

            let worker_home: PathBuf = thread::spawn(|| {
                with_isolated_git_home(|home| {
                    let meta = fs::symlink_metadata(home).unwrap();
                    assert!(meta.file_type().is_dir());
                    assert_eq!(meta.permissions().mode() & 0o777, 0o500);
                    assert!(fs::read_dir(home).unwrap().next().is_none());
                    home.to_path_buf()
                })
            })
            .join()
            .expect("worker thread join");
            assert_ne!(worker_home, first);
            assert!(
                !worker_home.exists(),
                "worker thread isolated git home {} must be removed on thread exit",
                worker_home.display()
            );
        }

        #[test]
        fn git_cmd_sets_isolated_env_and_scrubs_host_overrides() {
            let tmp = TempDir::new().unwrap();
            let repo_dir = tmp.path().join("repo");
            let home_dir = tmp.path().join("home");
            let cmd = git_cmd(&repo_dir, &home_dir);

            assert_eq!(cmd.get_program(), OsStr::new("git"));
            assert_eq!(cmd.get_current_dir(), Some(repo_dir.as_path()));

            let envs: HashMap<OsString, Option<OsString>> = cmd
                .get_envs()
                .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
                .collect();

            assert_eq!(
                envs.get(OsStr::new("HOME")),
                Some(&Some(home_dir.as_os_str().to_os_string()))
            );
            assert_eq!(
                envs.get(OsStr::new("XDG_CONFIG_HOME")),
                Some(&Some(home_dir.join(".config").into_os_string()))
            );
            assert_eq!(
                envs.get(OsStr::new("GIT_CONFIG_NOSYSTEM")),
                Some(&Some(OsString::from("1")))
            );
            assert_eq!(
                envs.get(OsStr::new("GIT_CONFIG_GLOBAL")),
                Some(&Some(OsString::from("/dev/null")))
            );
            assert_eq!(
                envs.get(OsStr::new("GIT_ATTR_NOSYSTEM")),
                Some(&Some(OsString::from("1")))
            );
            for var in SCRUBBED_ENV_VARS {
                assert_eq!(
                    envs.get(OsStr::new(var)),
                    Some(&None),
                    "expected {var} to be removed"
                );
            }
            for required in ["GIT_DEFAULT_HASH", "GIT_DEFAULT_REF_FORMAT"] {
                assert_eq!(
                    envs.get(OsStr::new(required)),
                    Some(&None),
                    "expected {required} to be scrubbed"
                );
            }
        }

        #[test]
        fn run_git_helpers_support_env_overrides_and_stdin() {
            let tmp = TempDir::new().unwrap();
            let repo_dir = tmp.path().join("repo");
            fs::create_dir(&repo_dir).unwrap();

            run_git(&repo_dir, &["init", "-b", "main"]);
            let blob = run_git_stdin(&repo_dir, &["hash-object", "-w", "--stdin"], b"hello\n");
            let entry = format!("100644 blob {}\thello.txt\n", blob.trim());
            let tree = run_git_stdin(&repo_dir, &["mktree"], entry.as_bytes());
            let commit = run_git_env(
                &repo_dir,
                &["commit-tree", tree.trim(), "-m", "initial"],
                &[
                    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                ],
            );
            let show = run_git(
                &repo_dir,
                &["show", "-s", "--format=%at:%ct", commit.trim()],
            );
            assert_eq!(show.trim(), "1700000000:1700000000");
        }
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;

#[cfg(test)]
mod test_common_tests {
    use std::fs;
    use std::io::{self, Read};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::process::Command;

    use crate::test_common::{
        PtyOptions, PtySize, fd_has_cloexec, is_root, kill_process_group, make_fifo, open_pty,
        pgid_alive, pid_alive, pty_onlcr_enabled, pty_size, raise_signal, send_signal,
        skip_if_root, spawn_fifo_writer, write_executable,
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
        assert_eq!(skip_if_root("test_common_probe"), is_root());
    }

    #[test]
    fn write_executable_creates_and_replaces_executable_scripts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("josé-日本語");
        fs::create_dir(&dir).unwrap();
        let script = dir.join("-run.sh");

        let v1_script = "#!/bin/sh\nprintf 'v1'\n";
        write_executable(&script, v1_script);
        let meta1 = fs::symlink_metadata(&script).unwrap();
        assert_eq!(meta1.permissions().mode() & 0o777, 0o755);
        let out1 = Command::new(&script).output().unwrap();
        assert!(out1.status.success());
        assert_eq!(out1.stdout, b"v1");

        // Pin v1's inode with a read-only handle across the overwrite so the
        // filesystem cannot recycle the freed inode number when `install`
        // unlinks and recreates the path, and verify v1 was not overwritten in
        // place.
        let mut pinned_v1 = fs::File::open(&script).unwrap();

        // Overwriting replaces the executable cleanly (new inode, no leftover staging files).
        write_executable(&script, "#!/bin/sh\nprintf 'v2'\n");
        let meta2 = fs::symlink_metadata(&script).unwrap();
        assert_eq!(meta2.permissions().mode() & 0o777, 0o755);
        assert_ne!(meta1.ino(), meta2.ino());

        let mut pinned_contents = String::new();
        pinned_v1.read_to_string(&mut pinned_contents).unwrap();
        assert_eq!(pinned_contents, v1_script);
        drop(pinned_v1);

        let out2 = Command::new(&script).output().unwrap();
        assert!(out2.status.success());
        assert_eq!(out2.stdout, b"v2");

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("-run.sh")]);
    }
}
