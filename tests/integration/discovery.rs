use std::fs;
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    PermissionsGuard, clean_env_minimal, commit_files, env_with_counted, init_git_repo, run_git,
    snapshot_tree,
};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tempfile::TempDir;

const OVERSIZED_METADATA_LEN: usize = (64 << 10) + 128;

fn foreign_owner_check(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

fn foreign_owner_hooks() -> OpenHooks<'static> {
    OpenHooks {
        owner_check: Some(&foreign_owner_check),
        before_open: None,
    }
}

fn env_with_safe_directories(tmp: &TempDir, name: &str, dirs: &[&Path]) -> DiscoveryEnv {
    let gcfg = tmp.path().join(name);
    let mut content = String::from("[safe]\n");
    for dir in dirs {
        content.push_str(&format!("\tdirectory = {}\n", dir.display()));
    }
    fs::write(&gcfg, content).unwrap();
    let mut env = clean_env_minimal();
    env.git_config_global = Some(gcfg);
    env
}

fn init_bare_with_fifo_head(path: &Path) {
    init_git_repo(path, true);
    fs::remove_file(path.join("HEAD")).unwrap();
    make_fifo(&path.join("HEAD"));
}

fn init_bare_with_oversized_head(path: &Path) {
    init_git_repo(path, true);
    fs::write(path.join("HEAD"), vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap();
}

fn create_worktree_admin_dir(path: &Path, commondir: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(path.join("commondir"), format!("{}\n", commondir.display())).unwrap();
}

const DOT_GIT_DIR_METADATA_VARIANTS: [&str; 8] = [
    "oversized-head",
    "invalid-head",
    "unreadable-head",
    "missing-head",
    "fifo-head",
    "symlink-head",
    "fifo-commondir",
    "valid-repo",
];

fn create_dot_git_dir_variant(
    outer: &Path,
    name: &str,
    symlink_head_target: &Path,
    perms: &mut PermissionsGuard,
) -> PathBuf {
    let dir = outer.join(format!("attacker-gitdir-{name}"));
    if name == "missing-head" {
        fs::create_dir_all(dir.join(".git")).unwrap();
    } else {
        init_git_repo(&dir, false);
    }
    let head = dir.join(".git/HEAD");
    match name {
        "oversized-head" => fs::write(&head, vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap(),
        "invalid-head" => fs::write(&head, "not a valid head\n").unwrap(),
        "unreadable-head" => perms.set_mode(&head, 0o000, 0o600),
        "missing-head" | "valid-repo" => {}
        "fifo-head" => {
            fs::remove_file(&head).unwrap();
            make_fifo(&head);
        }
        "symlink-head" => {
            fs::remove_file(&head).unwrap();
            std::os::unix::fs::symlink(symlink_head_target, &head).unwrap();
        }
        "fifo-commondir" => make_fifo(&dir.join(".git/commondir")),
        _ => unreachable!(),
    }
    dir
}

#[test]
fn protected_bare_repository_discovery_matrix() {
    let modes = [
        "bare",
        "nested-bare",
        "misleading-core-bare",
        "ordinary",
        "separate",
        "container",
        "admin",
        "linked",
        "linked-admin",
        "submodule-admin",
    ];

    for mode in modes {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path();
        let target: PathBuf = match mode {
            "bare" => {
                let p = base.join("repository");
                init_git_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                p
            }
            "nested-bare" => {
                let outer = base.join("outer");
                init_git_repo(&outer, false);
                let p = outer.join("nested/bare");
                init_git_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                p
            }
            "misleading-core-bare" => {
                let p = base.join("repository");
                init_git_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                run_git(&p, &["config", "core.bare", "false"]);
                p
            }
            "ordinary" => {
                let p = base.join("repository");
                init_git_repo(&p, false);
                p
            }
            "separate" => {
                let gd = base.join("separate.git");
                let wd = base.join("checkout");
                fs::create_dir_all(&wd).unwrap();
                run_git(
                    &wd,
                    &[
                        "init",
                        "-b",
                        "main",
                        "--separate-git-dir",
                        gd.to_str().unwrap(),
                    ],
                );
                wd
            }
            "container" | "admin" => {
                let container = base.join("container");
                let gd = container.join(".git");
                init_git_repo(&gd, true);
                if mode == "container" { container } else { gd }
            }
            "linked" | "linked-admin" => {
                let p = base.join("repository");
                init_git_repo(&p, false);
                commit_files(&p, &[("f.txt", "base\n")], "init");
                let wt = base.join("linked");
                run_git(
                    &p,
                    &["worktree", "add", "-b", "linked", wt.to_str().unwrap()],
                );
                if mode == "linked" {
                    wt
                } else {
                    p.join(".git/worktrees/linked")
                }
            }
            "submodule-admin" => {
                let p = base.join("super/.git/modules/child");
                init_git_repo(&p, true);
                p
            }
            _ => unreachable!(),
        };

        let expect_reject = matches!(mode, "bare" | "nested-bare" | "misleading-core-bare");
        let explicit_env = env_with_counted(&[("safe.bareRepository", "explicit")]);
        let before = snapshot_tree(&[base]);
        let res = open_fail_closed(&target, &explicit_env, &OpenHooks::default());
        if expect_reject {
            let err = res.expect_err(&format!("mode {mode} should be rejected under explicit"));
            assert!(
                err.contains("safe.bareRepository"),
                "mode {mode}: unexpected error: {err}"
            );
        } else {
            res.unwrap_or_else(|e| panic!("mode {mode} should be accepted under explicit: {e}"));
        }
        assert_eq!(
            before,
            snapshot_tree(&[base]),
            "mode {mode}: discovery policy mutated filesystem"
        );

        let all_env = env_with_counted(&[("safe.bareRepository", "all")]);
        open_fail_closed(&target, &all_env, &OpenHooks::default())
            .unwrap_or_else(|e| panic!("mode {mode} should be accepted under all: {e}"));
    }
}

#[test]
fn protected_bare_repository_precedence_and_redaction() {
    let tmp = TempDir::new().unwrap();
    let bare = tmp.path().join("bare.git");
    init_git_repo(&bare, true);

    let inc_dir = TempDir::new().unwrap();
    let inc = inc_dir.path().join("included");
    fs::write(&inc, "[safe]\nbareRepository = explicit\n").unwrap();

    // Command include sets explicit after counted `all` -> rejected!
    let mut env = env_with_counted(&[
        ("safe.bareRepository", "all"),
        ("include.path", inc.to_str().unwrap()),
    ]);
    let err = open_fail_closed(&bare, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("safe.bareRepository is 'explicit'"),
        "expected safe.bareRepository explicit rejection, got: {err}"
    );

    // GIT_CONFIG_PARAMETERS overrides GIT_CONFIG_COUNT -> accepted!
    env.git_config_parameters = Some("'safe.bareRepository'='all'".to_string());
    assert!(open_fail_closed(&bare, &env, &OpenHooks::default()).is_ok());

    // Conditional includes CANNOT relax protected bare policy!
    let cond = inc_dir.path().join("conditional");
    fs::write(&inc, "[includeIf \"onbranch:main\"]\npath = conditional\n").unwrap();
    fs::write(&cond, "[safe]\nbareRepository = all\n").unwrap();
    for (k, v) in [
        ("include.path", inc.to_str().unwrap()),
        ("includeIf.gitdir:.path", cond.to_str().unwrap()),
    ] {
        let env2 = env_with_counted(&[("safe.bareRepository", "explicit"), (k, v)]);
        let err = open_fail_closed(&bare, &env2, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("safe.bareRepository"),
            "wrong error for {k}: {err}"
        );
    }

    // Invalid earlier value rejected and NEVER leaked!
    for bad in ["", "EXPLICIT", "secret-invalid-policy"] {
        let env3 =
            env_with_counted(&[("safe.bareRepository", bad), ("safe.bareRepository", "all")]);
        let err = open_fail_closed(&bare, &env3, &OpenHooks::default()).unwrap_err();
        assert!(
            !err.contains("secret-invalid-policy"),
            "leaked supplied policy value: {err}"
        );
    }
}

#[test]
fn command_ownership_policy_rejected_before_open() {
    let tmp = TempDir::new().unwrap();
    let nonexistent = tmp.path().join("does-not-exist");

    let modes = [
        "counted-empty",
        "counted-star",
        "counted-path",
        "old-empty",
        "new-empty",
        "old-nil",
        "new-nil",
        "nested-reset",
        "nested-nil",
        "parameter-nested",
    ];

    for mode in modes {
        let inc_dir = TempDir::new().unwrap();
        let mut env = clean_env_minimal();
        match mode {
            "counted-empty" => env = env_with_counted(&[("SaFe.DiReCtOrY", "")]),
            "counted-star" => env = env_with_counted(&[("safe.directory", "*")]),
            "counted-path" => env = env_with_counted(&[("safe.directory", "/secret-policy-path")]),
            "old-empty" => env.git_config_parameters = Some("'SaFe.DiReCtOrY='".to_string()),
            "new-empty" => env.git_config_parameters = Some("'SaFe.DiReCtOrY'=''".to_string()),
            "old-nil" => env.git_config_parameters = Some("'safe.directory'".to_string()),
            "new-nil" => env.git_config_parameters = Some("'safe.directory'=".to_string()),
            _ => {
                let top = inc_dir.path().join("secret-policy-source");
                fs::write(&top, "[include]\npath = nested\n").unwrap();
                let nested_text = if mode == "nested-nil" {
                    "[safe]\ndirectory\n"
                } else {
                    "[SaFe]\nDiReCtOrY =\nDiReCtOrY = /secret-policy-path\n"
                };
                fs::write(inc_dir.path().join("nested"), nested_text).unwrap();
                if mode == "parameter-nested" {
                    env.git_config_parameters = Some(format!("'include.path'='{}'", top.display()));
                } else {
                    env = env_with_counted(&[("include.path", top.to_str().unwrap())]);
                }
            }
        }
        let err = open_fail_closed(&nonexistent, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("command-scope safe.directory"),
            "mode {mode}: expected command-scope safe.directory rejection, got: {err}"
        );
        assert!(
            !err.contains("secret"),
            "mode {mode}: diagnostic leaked secret: {err}"
        );
    }
}

#[test]
fn unowned_repo_commondir_escape_and_gitfile_symlink_ownership() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("foreign-repo");
    init_git_repo(&repo_dir, false);
    // Replace `.git/config` with a FIFO! If ownership check didn't run BEFORE
    // reading `.git/config`, open would fail with non-regular or block!
    let cfg = repo_dir.join(".git/config");
    fs::remove_file(&cfg).unwrap();
    make_fifo(&cfg);

    let hooks = foreign_owner_hooks();
    let err = open_fail_closed(&repo_dir, &clean_env_minimal(), &hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "expected ownership rejection BEFORE reading FIFO config, got: {err}"
    );

    // Now test global `safe.directory` rules: wildcard, empty reset, prefix/*, exact!
    let repo2 = tmp.path().join("safe-repo");
    init_git_repo(&repo2, false);
    let gcfg = tmp.path().join("global.gitconfig");
    // Reset after wildcard -> still rejected!
    fs::write(&gcfg, "[safe]\ndirectory = *\ndirectory =\n").unwrap();
    let mut env = clean_env_minimal();
    env.git_config_global = Some(gcfg.clone());
    let err = open_fail_closed(&repo2, &env, &hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "expected ownership rejection after empty safe.directory reset, got: {err}"
    );

    // Prefix wildcard `<tmp>/*` -> accepted!
    fs::write(
        &gcfg,
        format!("[safe]\ndirectory = {}/*\n", tmp.path().display()),
    )
    .unwrap();
    assert!(open_fail_closed(&repo2, &env, &hooks).is_ok());

    // Commondir escape to foreign-owned directory rejected!
    let host = tmp.path().join("host");
    init_git_repo(&host, false);
    commit_files(&host, &[("a.txt", "1\n")], "init");
    let wt = tmp.path().join("wt");
    run_git(
        &host,
        &["worktree", "add", "-b", "wt", wt.to_str().unwrap()],
    );
    let host_git_canon = fs::canonicalize(host.join(".git")).unwrap();
    let deny_common = |p: &Path| Ok(p != host_git_canon);
    let err = open_fail_closed(
        &wt,
        &clean_env_minimal(),
        &OpenHooks {
            owner_check: Some(&deny_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "commondir escape should be rejected: {err}"
    );
}

#[test]
fn upward_discovery_rejects_fifos_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    // Nest cases inside a valid outer git repo to ensure FIFO rejection fails closed
    // rather than silently ascending into a parent repository.
    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    // 1. FIFO at `.git/HEAD` (owned, untrusted foreign ownership, and safe.directory-allowed foreign ownership).
    let r_head = outer.join("fifo-head");
    init_git_repo(&r_head, false);
    fs::remove_file(r_head.join(".git/HEAD")).unwrap();
    make_fifo(&r_head.join(".git/HEAD"));
    let err = open_fail_closed(&r_head, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular HEAD"),
        "expected non-regular HEAD rejection for owned repo, got: {err}"
    );
    let err = open_fail_closed(&r_head, &env, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "expected ownership rejection before opening FIFO HEAD in unowned repo, got: {err}"
    );
    let env_r_head_safe = env_with_safe_directories(&tmp, "r-head-safe.gitconfig", &[&r_head]);
    let err = open_fail_closed(&r_head, &env_r_head_safe, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("non-regular HEAD"),
        "expected non-regular HEAD rejection for safe.directory-allowed repo, got: {err}"
    );

    // 2. FIFO at `.git/commondir`.
    let r_common = outer.join("fifo-commondir");
    init_git_repo(&r_common, false);
    make_fifo(&r_common.join(".git/commondir"));
    let err = open_fail_closed(&r_common, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular commondir"),
        "expected non-regular commondir rejection, got: {err}"
    );

    // 3. FIFO at `.git/gitdir` (both standalone and with commondir present in a linked worktree admin dir).
    let r_gitdir = outer.join("fifo-gitdir");
    init_git_repo(&r_gitdir, false);
    make_fifo(&r_gitdir.join(".git/gitdir"));
    let err = open_fail_closed(&r_gitdir, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular gitdir"),
        "expected non-regular gitdir rejection, got: {err}"
    );

    let wt_host = tmp.path().join("wt-host");
    init_git_repo(&wt_host, false);
    commit_files(&wt_host, &[("a.txt", "1\n")], "init");
    let wt_admin_checkout = tmp.path().join("wt-admin-checkout");
    run_git(
        &wt_host,
        &[
            "worktree",
            "add",
            "-b",
            "wt-fifo",
            wt_admin_checkout.to_str().unwrap(),
        ],
    );
    let wt_admin_dir = wt_host.join(".git/worktrees/wt-admin-checkout");
    fs::remove_file(wt_admin_dir.join("gitdir")).unwrap();
    make_fifo(&wt_admin_dir.join("gitdir"));
    let err = open_fail_closed(&wt_admin_dir, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular gitdir"),
        "expected non-regular gitdir rejection for linked worktree admin dir, got: {err}"
    );
    let err = open_fail_closed(&wt_admin_checkout, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular gitdir"),
        "expected non-regular gitdir rejection via .git gitfile, got: {err}"
    );

    // 4. FIFO directly at `.git` and symlink at `.git` pointing to a FIFO.
    let r_dotgit_fifo = outer.join("fifo-dot-git");
    fs::create_dir_all(&r_dotgit_fifo).unwrap();
    make_fifo(&r_dotgit_fifo.join(".git"));
    let err = open_fail_closed(&r_dotgit_fifo, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular .git"),
        "expected non-regular .git rejection for direct FIFO, got: {err}"
    );

    let r_dotgit_sym_fifo = outer.join("symlink-fifo-dot-git");
    fs::create_dir_all(&r_dotgit_sym_fifo).unwrap();
    let backing_fifo = tmp.path().join("dotgit-target.fifo");
    make_fifo(&backing_fifo);
    std::os::unix::fs::symlink(&backing_fifo, r_dotgit_sym_fifo.join(".git")).unwrap();
    let err = open_fail_closed(&r_dotgit_sym_fifo, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular .git"),
        "expected non-regular .git rejection for symlinked FIFO, got: {err}"
    );

    // 5. `.git` gitfile pointing to a gitdir with a FIFO at `HEAD` or `commondir`,
    //    or pointing directly to a FIFO.
    let gf_target_fifo = outer.join("gitfile-target-fifo");
    fs::create_dir_all(&gf_target_fifo).unwrap();
    fs::write(
        gf_target_fifo.join(".git"),
        format!("gitdir: {}\n", backing_fifo.display()),
    )
    .unwrap();
    let err = open_fail_closed(&gf_target_fifo, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-directory .git gitdir target"),
        "expected non-directory gitdir target rejection, got: {err}"
    );

    for (label, replace_existing) in [("HEAD", true), ("commondir", false)] {
        let gd = tmp.path().join(format!("separate-fifo-{label}.git"));
        init_git_repo(&gd, true);
        let p = gd.join(label);
        if replace_existing {
            fs::remove_file(&p).unwrap();
        }
        make_fifo(&p);
        let checkout = outer.join(format!("gitfile-fifo-{label}"));
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
        let err = open_fail_closed(&checkout, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains(&format!("non-regular {label}")),
            "expected non-regular {label} rejection via .git gitfile, got: {err}"
        );
    }

    // 6. Bare repository with FIFO at `HEAD`, `commondir`, or `gitdir`.
    for (label, replace_existing) in [("HEAD", true), ("commondir", false), ("gitdir", false)] {
        let bare = outer.join(format!("bare-fifo-{label}"));
        init_git_repo(&bare, true);
        let p = bare.join(label);
        if replace_existing {
            fs::remove_file(&p).unwrap();
        }
        make_fifo(&p);
        let err = open_fail_closed(&bare, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains(&format!("non-regular {label}")),
            "expected non-regular {label} rejection for bare candidate, got: {err}"
        );
    }
}

#[test]
fn post_open_work_dir_identity_verification_catches_swap_race() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    // 1. Linked worktree: swap `work_dir` between preflight and `open_opts` with a
    //    different directory whose `.git` file points back to the EXACT same `git_dir`
    //    and `common_dir`. Only `work_dir` `(dev, ino)` changes.
    let main_repo = tmp.path().join("main");
    init_git_repo(&main_repo, false);
    commit_files(&main_repo, &[("a.txt", "1\n")], "init");
    let wt = tmp.path().join("wt");
    run_git(
        &main_repo,
        &["worktree", "add", "-b", "wt-swap", wt.to_str().unwrap()],
    );
    let decoy_wt = tmp.path().join("decoy-wt");
    fs::create_dir_all(&decoy_wt).unwrap();
    fs::copy(wt.join(".git"), decoy_wt.join(".git")).unwrap();
    let moved_wt = tmp.path().join("wt-moved");

    let swap_wt = |_start: &Path, _gd: &Path| {
        fs::rename(&wt, &moved_wt).map_err(|e| e.to_string())?;
        fs::rename(&decoy_wt, &wt).map_err(|e| e.to_string())?;
        Ok(())
    };
    let err = open_fail_closed(
        &wt,
        &env,
        &OpenHooks {
            owner_check: None,
            before_open: Some(&swap_wt),
        },
    )
    .unwrap_err();
    assert!(
        err.contains("changed during discovery"),
        "expected post-open work_dir swap detection for linked worktree, got: {err}"
    );

    // 2. Separate-git-dir checkout: swap `work_dir` to another directory pointing to
    //    the exact same `separate.git`.
    let sep_gd = tmp.path().join("separate.git");
    let sep_wd = tmp.path().join("separate-wd");
    fs::create_dir_all(&sep_wd).unwrap();
    run_git(
        &sep_wd,
        &[
            "init",
            "-b",
            "main",
            "--separate-git-dir",
            sep_gd.to_str().unwrap(),
        ],
    );
    let decoy_sep = tmp.path().join("decoy-separate-wd");
    fs::create_dir_all(&decoy_sep).unwrap();
    fs::copy(sep_wd.join(".git"), decoy_sep.join(".git")).unwrap();
    let moved_sep = tmp.path().join("separate-wd-moved");

    let swap_sep = |_start: &Path, _gd: &Path| {
        fs::rename(&sep_wd, &moved_sep).map_err(|e| e.to_string())?;
        fs::rename(&decoy_sep, &sep_wd).map_err(|e| e.to_string())?;
        Ok(())
    };
    let err = open_fail_closed(
        &sep_wd,
        &env,
        &OpenHooks {
            owner_check: None,
            before_open: Some(&swap_sep),
        },
    )
    .unwrap_err();
    assert!(
        err.contains("changed during discovery"),
        "expected post-open work_dir swap detection for separate-git-dir checkout, got: {err}"
    );

    // 3. Bare repository + worktrees layout root (where `repo.workdir()` is `None` due to `core.bare = true`):
    //    swapping the container directory while preserving the same symlinked `.git` target
    //    must still fail post-open `work_dir` identity verification.
    let shared_bare = tmp.path().join("shared-bare.git");
    init_git_repo(&shared_bare, true);
    let container = tmp.path().join("container");
    let decoy_container = tmp.path().join("decoy-container");
    fs::create_dir_all(&container).unwrap();
    fs::create_dir_all(&decoy_container).unwrap();
    std::os::unix::fs::symlink(&shared_bare, container.join(".git")).unwrap();
    std::os::unix::fs::symlink(&shared_bare, decoy_container.join(".git")).unwrap();
    let moved_container = tmp.path().join("container-moved");

    let swap_container = |_start: &Path, _gd: &Path| {
        fs::rename(&container, &moved_container).map_err(|e| e.to_string())?;
        fs::rename(&decoy_container, &container).map_err(|e| e.to_string())?;
        Ok(())
    };
    let err = open_fail_closed(
        &container,
        &env,
        &OpenHooks {
            owner_check: None,
            before_open: Some(&swap_container),
        },
    )
    .unwrap_err();
    assert!(
        err.contains("changed during discovery"),
        "expected post-open work_dir swap detection for bare repository + worktrees layout, got: {err}"
    );
}

#[test]
fn upward_discovery_honors_ceiling_directories_and_non_repo_head_entries() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    let sub = repo.join("sub");
    let deep = sub.join("deep");
    fs::create_dir_all(&deep).unwrap();

    // Non-repo subdirectory named `HEAD/` and plain non-HEAD file named `HEAD` must not
    // block upward discovery from finding the enclosing repository.
    fs::create_dir_all(deep.join("HEAD")).unwrap();
    fs::write(sub.join("HEAD"), "just some documentation text\n").unwrap();

    let base_env = clean_env_minimal();
    let opened = open_fail_closed(&deep, &base_env, &OpenHooks::default()).unwrap();
    assert_eq!(opened.work_dir, Some(fs::canonicalize(&repo).unwrap()));

    // Ceiling at `repo` stops upward discovery from `repo/sub/deep` before probing `repo`,
    // while starting directly at `repo` still succeeds (matching Git semantics).
    let mut env_at_repo = clean_env_minimal();
    env_at_repo.git_ceiling_directories = Some(format!("relative-ignored:{}", repo.display()));
    let err = open_fail_closed(&deep, &env_at_repo, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("ceiling"),
        "expected ceiling stop error, got: {err}"
    );
    open_fail_closed(&repo, &env_at_repo, &OpenHooks::default())
        .expect("starting directly at ceiling directory must still discover repo");

    // Ceiling at `repo/sub` also stops discovery from `repo/sub/deep`.
    let mut env_at_sub = clean_env_minimal();
    env_at_sub.git_ceiling_directories = Some(sub.display().to_string());
    let err = open_fail_closed(&deep, &env_at_sub, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("ceiling"),
        "expected ceiling stop error at sub, got: {err}"
    );
}

#[test]
fn core_worktree_ownership_validated_when_resolved_workdir_is_none() {
    let tmp = TempDir::new().unwrap();
    let foreign_wd = tmp.path().join("foreign-workdir");
    fs::create_dir_all(&foreign_wd).unwrap();
    let foreign_wd_canon = fs::canonicalize(&foreign_wd).unwrap();

    let deny_foreign_wd = |p: &Path| Ok(p != foreign_wd_canon);
    let deny_hooks = OpenHooks {
        owner_check: Some(&deny_foreign_wd),
        before_open: None,
    };

    // 1. Bare repository with core.bare=false and core.worktree pointing to a foreign-owned dir.
    let bare = tmp.path().join("bare.git");
    init_git_repo(&bare, true);
    run_git(&bare, &["config", "core.bare", "false"]);
    run_git(
        &bare,
        &["config", "core.worktree", foreign_wd.to_str().unwrap()],
    );

    let err = open_fail_closed(&bare, &clean_env_minimal(), &deny_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "bare repo with foreign core.worktree must be rejected, got: {err}"
    );

    // Explicitly allowing the configured worktree via safe.directory accepts it.
    let env_safe = env_with_safe_directories(&tmp, "global.gitconfig", &[&foreign_wd]);
    let opened = open_fail_closed(&bare, &env_safe, &deny_hooks).unwrap();
    assert_eq!(opened.work_dir, None);
    assert_eq!(
        opened.repo.workdir().and_then(|p| fs::canonicalize(p).ok()),
        Some(foreign_wd_canon.clone())
    );

    // 2. Opening from inside `.git/` where repo config overrides core.worktree to a foreign dir.
    let ordinary = tmp.path().join("ordinary");
    init_git_repo(&ordinary, false);
    run_git(
        &ordinary,
        &["config", "core.worktree", foreign_wd.to_str().unwrap()],
    );
    let inside_dot_git = ordinary.join(".git");
    let err = open_fail_closed(&inside_dot_git, &clean_env_minimal(), &deny_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "inside .git with foreign core.worktree must be rejected, got: {err}"
    );
    open_fail_closed(&inside_dot_git, &env_safe, &deny_hooks)
        .expect("safe.directory should allow configured core.worktree when inside .git");

    // 3. Symlinked core.worktree: reject both foreign symlink target and foreign symlink entry.
    let link_to_foreign = tmp.path().join("link-to-foreign");
    std::os::unix::fs::symlink(&foreign_wd, &link_to_foreign).unwrap();
    run_git(
        &bare,
        &["config", "core.worktree", link_to_foreign.to_str().unwrap()],
    );
    let err = open_fail_closed(&bare, &clean_env_minimal(), &deny_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "symlinked core.worktree to foreign dir must be rejected, got: {err}"
    );

    let owned_wd = tmp.path().join("owned-workdir");
    fs::create_dir_all(&owned_wd).unwrap();
    let foreign_link = tmp.path().join("foreign-link");
    std::os::unix::fs::symlink(&owned_wd, &foreign_link).unwrap();
    let foreign_link_canon = fs::canonicalize(tmp.path()).unwrap().join("foreign-link");
    let deny_foreign_link = |p: &Path| Ok(p != foreign_link_canon);
    run_git(
        &bare,
        &["config", "core.worktree", foreign_link.to_str().unwrap()],
    );
    let err = open_fail_closed(
        &bare,
        &clean_env_minimal(),
        &OpenHooks {
            owner_check: Some(&deny_foreign_link),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign-owned symlink core.worktree must be rejected, got: {err}"
    );

    // 4. Nonexistent or non-directory core.worktree fails closed.
    let missing_wd = tmp.path().join("missing-workdir");
    run_git(
        &bare,
        &["config", "core.worktree", missing_wd.to_str().unwrap()],
    );
    let err = open_fail_closed(&bare, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("cannot validate repository ownership"),
        "nonexistent core.worktree must fail closed with ownership validation error, got: {err}"
    );

    let file_wd = tmp.path().join("file-not-a-dir");
    fs::write(&file_wd, "not a directory\n").unwrap();
    run_git(
        &bare,
        &["config", "core.worktree", file_wd.to_str().unwrap()],
    );
    let err = open_fail_closed(&bare, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("cannot validate repository identity"),
        "regular-file core.worktree must fail closed with identity validation error, got: {err}"
    );
}

#[test]
fn dot_git_symlink_validates_ownership_before_following_target() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    // Prepare diverse targets that would otherwise produce distinct error messages
    // (oversized, invalid gitfile, unreadable, dangling, FIFO) if followed before ownership checks.
    let oversized = tmp.path().join("oversized.txt");
    fs::write(&oversized, vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap();

    let plain = tmp.path().join("plain.txt");
    fs::write(&plain, "not a gitdir file\n").unwrap();

    let unreadable = tmp.path().join("unreadable.txt");
    fs::write(&unreadable, "secret\n").unwrap();
    perms.set_mode(&unreadable, 0o000, 0o600);

    let dangling = tmp.path().join("does-not-exist");

    let fifo = tmp.path().join("target.fifo");
    make_fifo(&fifo);

    let real_git = tmp.path().join("real.git");
    init_git_repo(&real_git, true);
    let valid_gitfile = tmp.path().join("valid.gitfile");
    fs::write(&valid_gitfile, format!("gitdir: {}\n", real_git.display())).unwrap();

    // 1. Foreign-owned directory (`cur`) with `.git` symlink: every target must fail
    //    with the ownership error without surfacing target existence, type, size, or permissions.
    let foreign_hooks = foreign_owner_hooks();
    for (name, target) in [
        ("oversized", &oversized),
        ("plain", &plain),
        ("unreadable", &unreadable),
        ("dangling", &dangling),
        ("fifo", &fifo),
        ("valid-gitfile", &valid_gitfile),
    ] {
        let dir = tmp.path().join(format!("attacker-dir-{name}"));
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(target, dir.join(".git")).unwrap();

        let err = open_fail_closed(&dir, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "case {name}: expected ownership rejection before following .git symlink, got: {err}"
        );
    }

    // 2. Owned `cur` directory with foreign-owned `.git` symlink (`lstat`):
    //    rejected before following/reading the oversized target.
    let owned_dir_foreign_link = tmp.path().join("owned-dir-foreign-link");
    fs::create_dir_all(&owned_dir_foreign_link).unwrap();
    std::os::unix::fs::symlink(&oversized, owned_dir_foreign_link.join(".git")).unwrap();
    let foreign_dot_git = fs::canonicalize(&owned_dir_foreign_link)
        .unwrap()
        .join(".git");
    let deny_link = |p: &Path| Ok(p != foreign_dot_git);
    let err = open_fail_closed(
        &owned_dir_foreign_link,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_link),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign .git symlink must be rejected before reading oversized target, got: {err}"
    );

    // 3. Owned `cur` and owned `.git` symlink pointing to a foreign-owned oversized file:
    //    rejected before reading the target file.
    let owned_dir_foreign_target = tmp.path().join("owned-dir-foreign-target");
    fs::create_dir_all(&owned_dir_foreign_target).unwrap();
    std::os::unix::fs::symlink(&oversized, owned_dir_foreign_target.join(".git")).unwrap();
    let oversized_canon = fs::canonicalize(&oversized).unwrap();
    let deny_target = |p: &Path| Ok(p != oversized_canon);
    let err = open_fail_closed(
        &owned_dir_foreign_target,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_target),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign .git symlink target must be rejected before reading oversized target, got: {err}"
    );

    // 4. Foreign-owned `.git` symlink to a valid gitfile succeeds when explicitly allowed
    //    by protected `safe.directory`.
    let allowed_dir = tmp.path().join("safe-symlink-checkout");
    fs::create_dir_all(&allowed_dir).unwrap();
    std::os::unix::fs::symlink(&valid_gitfile, allowed_dir.join(".git")).unwrap();
    let env_safe = env_with_safe_directories(&tmp, "safe.gitconfig", &[&allowed_dir, &real_git]);
    let opened = open_fail_closed(&allowed_dir, &env_safe, &foreign_hooks).unwrap();
    assert_eq!(
        opened.work_dir,
        Some(fs::canonicalize(&allowed_dir).unwrap())
    );
}

#[test]
fn dot_git_file_in_foreign_dir_rejects_ownership_before_reading_target() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    let missing_target = tmp.path().join("does-not-exist.git");
    let plain_file = tmp.path().join("plain-target.txt");
    fs::write(&plain_file, "not a directory\n").unwrap();
    let fifo_target = tmp.path().join("target.fifo");
    make_fifo(&fifo_target);

    let fifo_head_git = tmp.path().join("fifo-head.git");
    init_bare_with_fifo_head(&fifo_head_git);

    let oversized_head_git = tmp.path().join("oversized-head.git");
    init_bare_with_oversized_head(&oversized_head_git);

    let real_git = tmp.path().join("real.git");
    init_git_repo(&real_git, true);

    for name in [
        "oversized",
        "invalid",
        "unreadable",
        "missing-target",
        "file-target",
        "fifo-target",
        "fifo-head-target",
        "oversized-head-target",
        "valid-target",
    ] {
        let dir = tmp.path().join(format!("attacker-gitfile-{name}"));
        fs::create_dir_all(&dir).unwrap();
        let dot_git = dir.join(".git");
        match name {
            "oversized" => fs::write(&dot_git, vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap(),
            "invalid" => fs::write(&dot_git, "not a gitdir file\n").unwrap(),
            "unreadable" => {
                fs::write(&dot_git, format!("gitdir: {}\n", real_git.display())).unwrap();
                perms.set_mode(&dot_git, 0o000, 0o600);
            }
            "missing-target" => {
                fs::write(&dot_git, format!("gitdir: {}\n", missing_target.display())).unwrap();
            }
            "file-target" => {
                fs::write(&dot_git, format!("gitdir: {}\n", plain_file.display())).unwrap();
            }
            "fifo-target" => {
                fs::write(&dot_git, format!("gitdir: {}\n", fifo_target.display())).unwrap();
            }
            "fifo-head-target" => {
                fs::write(&dot_git, format!("gitdir: {}\n", fifo_head_git.display())).unwrap();
            }
            "oversized-head-target" => {
                fs::write(
                    &dot_git,
                    format!("gitdir: {}\n", oversized_head_git.display()),
                )
                .unwrap();
            }
            "valid-target" => {
                fs::write(&dot_git, format!("gitdir: {}\n", real_git.display())).unwrap();
            }
            _ => unreachable!(),
        }

        let err = open_fail_closed(&dir, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "case {name}: expected ownership rejection before reading regular .git file, got: {err}"
        );
    }
}

#[test]
fn dot_git_file_foreign_entry_in_owned_dir_rejects_before_reading_content() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let owned_dir_foreign_gitfile = tmp.path().join("owned-dir-foreign-gitfile");
    fs::create_dir_all(&owned_dir_foreign_gitfile).unwrap();
    fs::write(
        owned_dir_foreign_gitfile.join(".git"),
        vec![b'x'; OVERSIZED_METADATA_LEN],
    )
    .unwrap();
    let foreign_dot_git = fs::canonicalize(&owned_dir_foreign_gitfile)
        .unwrap()
        .join(".git");
    let deny_dot_git = |p: &Path| Ok(p != foreign_dot_git);
    let err = open_fail_closed(
        &owned_dir_foreign_gitfile,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_dot_git),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign regular .git file must be rejected before reading oversized file, got: {err}"
    );
}

#[test]
fn dot_git_file_foreign_gitdir_target_rejects_before_probing_target() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let plain_file = tmp.path().join("plain-target.txt");
    fs::write(&plain_file, "not a directory\n").unwrap();
    let fifo_target = tmp.path().join("target.fifo");
    make_fifo(&fifo_target);

    let fifo_head_git = tmp.path().join("fifo-head.git");
    init_bare_with_fifo_head(&fifo_head_git);

    let oversized_head_git = tmp.path().join("oversized-head.git");
    init_bare_with_oversized_head(&oversized_head_git);

    let invalid_head_git = tmp.path().join("invalid-head.git");
    init_git_repo(&invalid_head_git, true);
    fs::write(invalid_head_git.join("HEAD"), "not a valid head\n").unwrap();

    let empty_dir_target = tmp.path().join("empty-target-dir");
    fs::create_dir_all(&empty_dir_target).unwrap();

    let real_git = tmp.path().join("real.git");
    init_git_repo(&real_git, true);

    for (name, target) in [
        ("oversized-head", &oversized_head_git),
        ("fifo-head", &fifo_head_git),
        ("invalid-head", &invalid_head_git),
        ("empty-dir", &empty_dir_target),
        ("plain-file", &plain_file),
        ("fifo-file", &fifo_target),
        ("valid-gitdir", &real_git),
    ] {
        let checkout = tmp
            .path()
            .join(format!("owned-checkout-foreign-target-{name}"));
        fs::create_dir_all(&checkout).unwrap();
        fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", target.display()),
        )
        .unwrap();
        let target_canon = fs::canonicalize(target).unwrap();
        let deny_target = |p: &Path| Ok(p != target_canon);
        let err = open_fail_closed(
            &checkout,
            &env,
            &OpenHooks {
                owner_check: Some(&deny_target),
                before_open: None,
            },
        )
        .unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "case {name}: foreign gitdir target must be rejected before probing target, got: {err}"
        );
    }

    // Foreign-owned symlink used as `gitdir:` target pointing to owned `real.git`.
    let symlink_target = tmp.path().join("foreign-target-link");
    std::os::unix::fs::symlink(&real_git, &symlink_target).unwrap();
    let checkout_sym_target = tmp.path().join("owned-checkout-foreign-symlink-target");
    fs::create_dir_all(&checkout_sym_target).unwrap();
    fs::write(
        checkout_sym_target.join(".git"),
        format!("gitdir: {}\n", symlink_target.display()),
    )
    .unwrap();
    let symlink_target_canon = fs::canonicalize(tmp.path())
        .unwrap()
        .join("foreign-target-link");
    let deny_sym_target = |p: &Path| Ok(p != symlink_target_canon);
    let err = open_fail_closed(
        &checkout_sym_target,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_sym_target),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign symlink gitdir target must be rejected before probing target, got: {err}"
    );
}

#[test]
fn dot_git_file_foreign_commondir_rejects_before_statting_objects_or_refs() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let foreign_common = tmp.path().join("foreign-common-empty");
    fs::create_dir_all(&foreign_common).unwrap();
    let foreign_common_canon = fs::canonicalize(&foreign_common).unwrap();
    let owned_admin = tmp.path().join("owned-admin.git");
    create_worktree_admin_dir(&owned_admin, &foreign_common);

    let checkout_foreign_common = tmp.path().join("owned-checkout-foreign-common");
    fs::create_dir_all(&checkout_foreign_common).unwrap();
    fs::write(
        checkout_foreign_common.join(".git"),
        format!("gitdir: {}\n", owned_admin.display()),
    )
    .unwrap();
    let deny_common = |p: &Path| Ok(p != foreign_common_canon);
    let err = open_fail_closed(
        &checkout_foreign_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign commondir must be rejected before statting objects/refs, got: {err}"
    );
}

#[test]
fn dot_git_file_safe_directory_allows_listed_and_rejects_unlisted_target() {
    let tmp = TempDir::new().unwrap();
    let foreign_hooks = foreign_owner_hooks();

    let real_git = tmp.path().join("real.git");
    init_git_repo(&real_git, true);
    let oversized_head_git = tmp.path().join("oversized-head.git");
    init_bare_with_oversized_head(&oversized_head_git);

    let allowed_dir = tmp.path().join("safe-gitfile-checkout");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(
        allowed_dir.join(".git"),
        format!("gitdir: {}\n", real_git.display()),
    )
    .unwrap();
    let env_safe_both =
        env_with_safe_directories(&tmp, "safe-both.gitconfig", &[&allowed_dir, &real_git]);
    let opened = open_fail_closed(&allowed_dir, &env_safe_both, &foreign_hooks).unwrap();
    assert_eq!(
        opened.work_dir,
        Some(fs::canonicalize(&allowed_dir).unwrap())
    );

    let allowed_wd_only = tmp.path().join("safe-wd-only-checkout");
    fs::create_dir_all(&allowed_wd_only).unwrap();
    fs::write(
        allowed_wd_only.join(".git"),
        format!("gitdir: {}\n", oversized_head_git.display()),
    )
    .unwrap();
    let env_wd_only =
        env_with_safe_directories(&tmp, "safe-wd-only.gitconfig", &[&allowed_wd_only]);
    let err = open_fail_closed(&allowed_wd_only, &env_wd_only, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "unallowed foreign gitdir target must fail ownership before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn dot_git_dir_in_foreign_dir_rejects_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    // Nest inside a valid outer git repo to ensure an unowned empty `.git/` fails closed
    // on ownership instead of probing `HEAD` and ascending into the outer repository.
    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let symlink_head_target = tmp.path().join("head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    for name in DOT_GIT_DIR_METADATA_VARIANTS {
        let dir = create_dot_git_dir_variant(&outer, name, &symlink_head_target, &mut perms);
        let err = open_fail_closed(&dir, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "case {name}: expected ownership rejection before reading .git/ metadata, got: {err}"
        );
    }
}

#[test]
fn dot_git_dir_direct_entry_rejects_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let symlink_head_target = tmp.path().join("head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    for name in DOT_GIT_DIR_METADATA_VARIANTS {
        let dir = create_dot_git_dir_variant(&outer, name, &symlink_head_target, &mut perms);
        let err_inside = open_fail_closed(&dir.join(".git"), &env, &foreign_hooks).unwrap_err();
        assert!(
            err_inside.contains("not owned by current user"),
            "case {name} (inside .git): expected ownership rejection before reading metadata, got: {err_inside}"
        );
    }
}

#[test]
fn dot_git_dir_foreign_entry_in_owned_dir_rejects_before_reading_head() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let owned_dir_foreign_git = tmp.path().join("owned-dir-foreign-dotgit");
    init_git_repo(&owned_dir_foreign_git, false);
    fs::write(
        owned_dir_foreign_git.join(".git/HEAD"),
        vec![b'x'; OVERSIZED_METADATA_LEN],
    )
    .unwrap();
    let foreign_dot_git = fs::canonicalize(&owned_dir_foreign_git)
        .unwrap()
        .join(".git");
    let deny_dot_git = |p: &Path| Ok(p != foreign_dot_git);
    let err = open_fail_closed(
        &owned_dir_foreign_git,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_dot_git),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign .git/ directory must be rejected before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn dot_git_dir_foreign_commondir_rejects_before_statting_objects_or_refs() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let foreign_common = tmp.path().join("foreign-dotgit-common-empty");
    fs::create_dir_all(&foreign_common).unwrap();
    let foreign_common_canon = fs::canonicalize(&foreign_common).unwrap();
    let owned_dotgit_foreign_common = tmp.path().join("owned-dotgit-foreign-common");
    create_worktree_admin_dir(&owned_dotgit_foreign_common.join(".git"), &foreign_common);

    let deny_common = |p: &Path| Ok(p != foreign_common_canon);
    let err = open_fail_closed(
        &owned_dotgit_foreign_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign commondir from .git/ must be rejected before statting objects/refs, got: {err}"
    );
}

#[test]
fn dot_git_dir_safe_directory_allows_worktree_and_inside_dot_git() {
    let tmp = TempDir::new().unwrap();
    let foreign_hooks = foreign_owner_hooks();

    let allowed_dir = tmp.path().join("safe-gitdir-checkout");
    init_git_repo(&allowed_dir, false);
    let env_safe = env_with_safe_directories(&tmp, "safe-gitdir.gitconfig", &[&allowed_dir]);

    let opened = open_fail_closed(&allowed_dir, &env_safe, &foreign_hooks).unwrap();
    assert_eq!(
        opened.work_dir,
        Some(fs::canonicalize(&allowed_dir).unwrap())
    );
    let opened_inside =
        open_fail_closed(&allowed_dir.join(".git"), &env_safe, &foreign_hooks).unwrap();
    assert_eq!(opened_inside.work_dir, None);
    assert_eq!(
        opened_inside.git_dir,
        fs::canonicalize(allowed_dir.join(".git")).unwrap()
    );
}

#[test]
fn dot_git_symlink_dir_rejects_unallowed_target_before_reading_head() {
    let tmp = TempDir::new().unwrap();
    let foreign_hooks = foreign_owner_hooks();

    let unallowed_target = tmp.path().join("unallowed-target.git");
    init_bare_with_oversized_head(&unallowed_target);
    let symlink_checkout = tmp.path().join("safe-cur-unallowed-symlink-dir");
    fs::create_dir_all(&symlink_checkout).unwrap();
    std::os::unix::fs::symlink(&unallowed_target, symlink_checkout.join(".git")).unwrap();
    let env_sym =
        env_with_safe_directories(&tmp, "safe-sym-cur-only.gitconfig", &[&symlink_checkout]);
    let err = open_fail_closed(&symlink_checkout, &env_sym, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "unallowed symlinked .git dir target must fail ownership before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn bare_candidate_foreign_repo_rejects_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    // Nest candidates inside a valid outer repository to ensure unowned bare candidates fail
    // closed on ownership instead of reading HEAD/commondir and ascending into the outer repo.
    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let symlink_head_target = tmp.path().join("bare-head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    for name in [
        "oversized-head",
        "invalid-head",
        "unreadable-head",
        "fifo-head",
        "symlink-head",
        "fifo-commondir",
        "fifo-gitdir",
        "valid-bare",
    ] {
        let bare = outer.join(format!("attacker-bare-{name}.git"));
        init_git_repo(&bare, true);
        let head = bare.join("HEAD");
        match name {
            "oversized-head" => fs::write(&head, vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap(),
            "invalid-head" => fs::write(&head, "not a valid head\n").unwrap(),
            "unreadable-head" => perms.set_mode(&head, 0o000, 0o600),
            "fifo-head" => {
                fs::remove_file(&head).unwrap();
                make_fifo(&head);
            }
            "symlink-head" => {
                fs::remove_file(&head).unwrap();
                std::os::unix::fs::symlink(&symlink_head_target, &head).unwrap();
            }
            "fifo-commondir" => make_fifo(&bare.join("commondir")),
            "fifo-gitdir" => make_fifo(&bare.join("gitdir")),
            "valid-bare" => {}
            _ => unreachable!(),
        }

        let err = open_fail_closed(&bare, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "bare case {name}: expected ownership rejection before reading metadata, got: {err}"
        );

        // Also confirm upward discovery from a subdirectory inside the bare repo rejects on
        // ownership before probing metadata.
        let err_sub = open_fail_closed(&bare.join("refs"), &env, &foreign_hooks).unwrap_err();
        assert!(
            err_sub.contains("not owned by current user"),
            "bare case {name} (from refs/): expected ownership rejection before reading metadata, got: {err_sub}"
        );
    }
}

#[test]
fn bare_candidate_foreign_worktree_admin_rejects_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let real_common = tmp.path().join("real-common.git");
    init_git_repo(&real_common, true);

    let symlink_head_target = tmp.path().join("bare-head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    for name in [
        "oversized-head",
        "invalid-head",
        "unreadable-head",
        "fifo-head",
        "symlink-head",
        "fifo-commondir",
        "fifo-gitdir",
        "valid-admin",
    ] {
        let admin = outer.join(format!("attacker-wt-admin-{name}"));
        fs::create_dir_all(&admin).unwrap();
        let head = admin.join("HEAD");
        fs::write(&head, "ref: refs/heads/main\n").unwrap();
        if name == "fifo-commondir" {
            make_fifo(&admin.join("commondir"));
        } else {
            fs::write(
                admin.join("commondir"),
                format!("{}\n", real_common.display()),
            )
            .unwrap();
        }
        match name {
            "oversized-head" => fs::write(&head, vec![b'x'; OVERSIZED_METADATA_LEN]).unwrap(),
            "invalid-head" => fs::write(&head, "not a valid head\n").unwrap(),
            "unreadable-head" => perms.set_mode(&head, 0o000, 0o600),
            "fifo-head" => {
                fs::remove_file(&head).unwrap();
                make_fifo(&head);
            }
            "symlink-head" => {
                fs::remove_file(&head).unwrap();
                std::os::unix::fs::symlink(&symlink_head_target, &head).unwrap();
            }
            "fifo-commondir" | "valid-admin" => {}
            "fifo-gitdir" => make_fifo(&admin.join("gitdir")),
            _ => unreachable!(),
        }

        let err = open_fail_closed(&admin, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "worktree admin case {name}: expected ownership rejection before reading metadata, got: {err}"
        );
    }
}

#[test]
fn bare_candidate_foreign_symlink_rejects_ownership_before_reading_head() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let owned_oversized_bare = tmp.path().join("owned-oversized-bare.git");
    init_bare_with_oversized_head(&owned_oversized_bare);
    let foreign_bare_link = tmp.path().join("foreign-bare-link");
    std::os::unix::fs::symlink(&owned_oversized_bare, &foreign_bare_link).unwrap();
    let foreign_bare_link_canon = fs::canonicalize(tmp.path())
        .unwrap()
        .join("foreign-bare-link");
    let deny_bare_link = |p: &Path| Ok(p != foreign_bare_link_canon);
    let err = open_fail_closed(
        &foreign_bare_link,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_bare_link),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign symlink to owned bare repo must fail ownership before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn bare_candidate_foreign_commondir_targets_reject_before_statting_objects_or_refs() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let real_common = tmp.path().join("real-common.git");
    init_git_repo(&real_common, true);

    let foreign_common_empty = tmp.path().join("bare-foreign-common-empty");
    fs::create_dir_all(&foreign_common_empty).unwrap();
    let foreign_common_empty_canon = fs::canonicalize(&foreign_common_empty).unwrap();

    // 1. Direct foreign-owned empty commondir directory.
    let admin_foreign_common = outer.join("owned-admin-foreign-common");
    create_worktree_admin_dir(&admin_foreign_common, &foreign_common_empty);
    let deny_foreign_common = |p: &Path| Ok(p != foreign_common_empty_canon);
    let err = open_fail_closed(
        &admin_foreign_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_foreign_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign commondir directory must be rejected before statting objects/refs, got: {err}"
    );

    // 2. Foreign-owned symlink pointing to owned real common dir.
    let foreign_common_symlink = tmp.path().join("foreign-common-symlink");
    std::os::unix::fs::symlink(&real_common, &foreign_common_symlink).unwrap();
    let foreign_common_symlink_canon = fs::canonicalize(tmp.path())
        .unwrap()
        .join("foreign-common-symlink");
    let admin_foreign_common_link = outer.join("owned-admin-foreign-common-symlink");
    create_worktree_admin_dir(&admin_foreign_common_link, &foreign_common_symlink);
    let deny_common_symlink = |p: &Path| Ok(p != foreign_common_symlink_canon);
    let err = open_fail_closed(
        &admin_foreign_common_link,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_common_symlink),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "foreign symlink commondir target must be rejected before statting objects/refs, got: {err}"
    );

    // 3. Owned symlink pointing to foreign-owned empty commondir directory.
    let owned_link_to_foreign_common = tmp.path().join("owned-link-to-foreign-common");
    std::os::unix::fs::symlink(&foreign_common_empty, &owned_link_to_foreign_common).unwrap();
    let admin_owned_link_foreign_common = outer.join("owned-admin-owned-link-foreign-common");
    create_worktree_admin_dir(
        &admin_owned_link_foreign_common,
        &owned_link_to_foreign_common,
    );
    let err = open_fail_closed(
        &admin_owned_link_foreign_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_foreign_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "owned symlink to foreign commondir target must be rejected before statting objects/refs, got: {err}"
    );

    // 4. Dangling foreign-owned symlink commondir target.
    let foreign_dangling_common = tmp.path().join("foreign-dangling-common");
    std::os::unix::fs::symlink(
        tmp.path().join("nonexistent-common"),
        &foreign_dangling_common,
    )
    .unwrap();
    let foreign_dangling_common_canon = fs::canonicalize(tmp.path())
        .unwrap()
        .join("foreign-dangling-common");
    let admin_dangling_common = outer.join("owned-admin-dangling-foreign-common");
    create_worktree_admin_dir(&admin_dangling_common, &foreign_dangling_common);
    let deny_dangling_common = |p: &Path| Ok(p != foreign_dangling_common_canon);
    let err = open_fail_closed(
        &admin_dangling_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_dangling_common),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "dangling foreign symlink commondir must be rejected on ownership, got: {err}"
    );
}

#[test]
fn bare_candidate_safe_directory_allows_listed_and_still_rejects_bad_head() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();
    let foreign_hooks = foreign_owner_hooks();

    let safe_bare = tmp.path().join("safe-bare.git");
    init_git_repo(&safe_bare, true);
    let safe_bare_fifo = tmp.path().join("safe-bare-fifo.git");
    init_bare_with_fifo_head(&safe_bare_fifo);
    let safe_bare_oversized = tmp.path().join("safe-bare-oversized.git");
    init_bare_with_oversized_head(&safe_bare_oversized);

    let safe_common_host = tmp.path().join("safe-common-host");
    init_git_repo(&safe_common_host, false);
    commit_files(&safe_common_host, &[("a.txt", "1\n")], "init");
    let safe_common_wt = tmp.path().join("safe-common-wt");
    run_git(
        &safe_common_host,
        &[
            "worktree",
            "add",
            "-b",
            "safe-common-branch",
            safe_common_wt.to_str().unwrap(),
        ],
    );
    let admin_safe_common = safe_common_host.join(".git/worktrees/safe-common-wt");
    let safe_common_git_dir = fs::canonicalize(safe_common_host.join(".git")).unwrap();

    let env_safe = env_with_safe_directories(
        &tmp,
        "safe-bare.gitconfig",
        &[
            &safe_bare,
            &safe_bare_fifo,
            &safe_bare_oversized,
            &safe_common_host,
        ],
    );

    let opened_bare = open_fail_closed(&safe_bare, &env_safe, &foreign_hooks).unwrap();
    assert_eq!(opened_bare.git_dir, fs::canonicalize(&safe_bare).unwrap());
    assert_eq!(opened_bare.work_dir, None);

    let err_fifo = open_fail_closed(&safe_bare_fifo, &env_safe, &foreign_hooks).unwrap_err();
    assert!(
        err_fifo.contains("non-regular HEAD"),
        "safe.directory-allowed bare repo should reject FIFO HEAD as non-regular, got: {err_fifo}"
    );

    let err_oversized =
        open_fail_closed(&safe_bare_oversized, &env_safe, &foreign_hooks).unwrap_err();
    assert!(
        err_oversized.contains("oversized HEAD"),
        "safe.directory-allowed bare repo should reject oversized HEAD, got: {err_oversized}"
    );

    let deny_safe_common_git = |p: &Path| Ok(p != safe_common_git_dir);
    let err_unallowed_common = open_fail_closed(
        &admin_safe_common,
        &env,
        &OpenHooks {
            owner_check: Some(&deny_safe_common_git),
            before_open: None,
        },
    )
    .unwrap_err();
    assert!(
        err_unallowed_common.contains("not owned by current user"),
        "worktree admin dir with unallowed foreign commondir must fail ownership, got: {err_unallowed_common}"
    );
    let opened_admin = open_fail_closed(
        &admin_safe_common,
        &env_safe,
        &OpenHooks {
            owner_check: Some(&deny_safe_common_git),
            before_open: None,
        },
    )
    .unwrap();
    assert_eq!(
        opened_admin.git_dir,
        fs::canonicalize(&admin_safe_common).unwrap()
    );
}

#[test]
fn bare_candidate_unowned_non_repo_ancestor_does_not_block_upward_discovery() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    for variant in ["plain-head", "unreadable-head", "fifo-head"] {
        let non_repo_parent = outer.join(format!("unowned-non-repo-{variant}"));
        let child = non_repo_parent.join("child");
        fs::create_dir_all(&child).unwrap();
        let head = non_repo_parent.join("HEAD");
        match variant {
            "plain-head" => fs::write(&head, "documentation about HEAD\n").unwrap(),
            "unreadable-head" => {
                fs::write(&head, "secret\n").unwrap();
                perms.set_mode(&head, 0o000, 0o600);
            }
            "fifo-head" => make_fifo(&head),
            _ => unreachable!(),
        }
        let non_repo_parent_canon = fs::canonicalize(&non_repo_parent).unwrap();
        let deny_non_repo_parent = |p: &Path| Ok(p != non_repo_parent_canon);
        let opened = open_fail_closed(
            &child,
            &env,
            &OpenHooks {
                owner_check: Some(&deny_non_repo_parent),
                before_open: None,
            },
        )
        .unwrap();
        assert_eq!(
            opened.work_dir,
            Some(fs::canonicalize(&outer).unwrap()),
            "variant {variant}: unowned non-repo ancestor must not block upward discovery"
        );
    }
}
