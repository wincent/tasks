use std::fs;
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    PermissionsGuard, clean_env_minimal, commit_files, init_git_repo, run_git, run_git_env,
    skip_if_root,
};
use tasks::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, open_fail_closed,
    open_fail_closed_with_config_override, prospective_worktree_config,
};
use tasks::inspect::status_and_index_audit;
use tasks::safe_fs::MAX_CONFIG_BYTES;
use tasks::transactions::evaluate_branch_config;
use tempfile::TempDir;

fn write_oversized_file(path: &Path) {
    let file = fs::File::create(path).unwrap();
    file.set_len(MAX_CONFIG_BYTES + 1).unwrap();
}

const EXCLUDES_AND_ATTRIBUTES_KEYS: [(&str, &str); 2] = [
    ("core.excludesFile", "ignore"),
    ("core.attributesFile", "attributes"),
];

fn init_excludes_attrs_repo(tmp: &TempDir, xdg_name: &str) -> (PathBuf, PathBuf, String) {
    let repo = tmp.path().join(format!("repo-{xdg_name}"));
    init_git_repo(&repo, false);
    let cfg_path = repo.join(".git/config");
    let base_cfg = fs::read_to_string(&cfg_path).unwrap();
    (repo, cfg_path, base_cfg)
}

fn write_local_core_key(cfg_path: &Path, base_cfg: &str, key: &str, val: &str) {
    let key_var = key.strip_prefix("core.").unwrap();
    fs::write(
        cfg_path,
        format!("{base_cfg}\n[core]\n\t{key_var} = {val}\n"),
    )
    .unwrap();
}

#[test]
fn preflight_excludes_and_attributes_reject_fifo_and_dev_zero() {
    let tmp = TempDir::new().unwrap();
    let base_env = clean_env_minimal();
    let fifo = tmp.path().join("trap.fifo");
    make_fifo(&fifo);

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);

        // Direct FIFO rejected without blocking.
        write_local_core_key(&cfg_path, &base_cfg, key, &fifo.display().to_string());
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected non-regular {key} error for FIFO, got: {err}"
        );

        // :(optional) FIFO still rejected without blocking.
        write_local_core_key(
            &cfg_path,
            &base_cfg,
            key,
            &format!(":(optional){}", fifo.display()),
        );
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected non-regular {key} error for :(optional) FIFO, got: {err}"
        );

        // /dev/zero rejected without blocking/OOM.
        write_local_core_key(&cfg_path, &base_cfg, key, "/dev/zero");
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected non-regular {key} error for /dev/zero, got: {err}"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_reject_oversized_files() {
    let tmp = TempDir::new().unwrap();
    let base_env = clean_env_minimal();
    let oversized = tmp.path().join("huge.file");
    write_oversized_file(&oversized);

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);

        write_local_core_key(&cfg_path, &base_cfg, key, &oversized.display().to_string());
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("oversized") && err.contains(key),
            "expected oversized {key} error, got: {err}"
        );

        write_local_core_key(
            &cfg_path,
            &base_cfg,
            key,
            &format!(":(optional){}", oversized.display()),
        );
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("oversized") && err.contains(key),
            "expected oversized {key} error for :(optional), got: {err}"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_reject_local_and_worktree_symlinks_and_fifo() {
    let tmp = TempDir::new().unwrap();
    let base_env = clean_env_minimal();
    let fifo = tmp.path().join("trap.fifo");
    make_fifo(&fifo);
    let valid_regular = tmp.path().join("valid.file");
    fs::write(&valid_regular, "*.tmp\n").unwrap();
    let symlink_to_regular = tmp.path().join("link-to-regular");
    std::os::unix::fs::symlink(&valid_regular, &symlink_to_regular).unwrap();

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);
        let key_var = key.strip_prefix("core.").unwrap();

        // Local symlink rejected (no_follow = true), even to a regular file.
        write_local_core_key(
            &cfg_path,
            &base_cfg,
            key,
            &symlink_to_regular.display().to_string(),
        );
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected local symlink {key} to fail closed, got: {err}"
        );

        // Worktree-scope symlink and FIFO rejected when extensions.worktreeConfig = true.
        fs::write(
            &cfg_path,
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        let wt_cfg_path = repo.join(".git/config.worktree");
        fs::write(
            &wt_cfg_path,
            format!("[core]\n\t{key_var} = {}\n", symlink_to_regular.display()),
        )
        .unwrap();
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected worktree symlink {key} to fail closed, got: {err}"
        );

        fs::write(
            &wt_cfg_path,
            format!("[core]\n\t{key_var} = {}\n", fifo.display()),
        )
        .unwrap();
        let err = open_fail_closed(&repo, &base_env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected worktree FIFO {key} to fail closed, got: {err}"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_ignore_missing_targets() {
    let tmp = TempDir::new().unwrap();
    let base_env = clean_env_minimal();
    let missing = tmp.path().join("does-not-exist");

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);

        write_local_core_key(&cfg_path, &base_cfg, key, &missing.display().to_string());
        assert!(
            open_fail_closed(&repo, &base_env, &OpenHooks::default()).is_ok(),
            "missing {key} should be ignored"
        );
        write_local_core_key(
            &cfg_path,
            &base_cfg,
            key,
            &format!(":(optional){}", missing.display()),
        );
        assert!(
            open_fail_closed(&repo, &base_env, &OpenHooks::default()).is_ok(),
            "missing :(optional) {key} should be ignored"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_reject_tilde_expanded_fifo_and_oversized() {
    let tmp = TempDir::new().unwrap();

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);
        let fake_home = tmp.path().join(format!("home-{xdg_name}"));
        fs::create_dir_all(&fake_home).unwrap();
        make_fifo(&fake_home.join("tilde.fifo"));
        write_oversized_file(&fake_home.join("tilde.huge"));
        let env_home = DiscoveryEnv {
            home: Some(fake_home),
            git_config_nosystem: true,
            ..Default::default()
        };

        write_local_core_key(&cfg_path, &base_cfg, key, ":(optional)~/tilde.fifo");
        let err = open_fail_closed(&repo, &env_home, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "expected tilde FIFO {key} to fail closed, got: {err}"
        );

        write_local_core_key(&cfg_path, &base_cfg, key, "~/tilde.huge");
        let err = open_fail_closed(&repo, &env_home, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("oversized") && err.contains(key),
            "expected tilde oversized {key} to fail closed, got: {err}"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_follow_global_regular_symlinks_and_allow_local_override() {
    let tmp = TempDir::new().unwrap();
    let fifo = tmp.path().join("trap.fifo");
    make_fifo(&fifo);
    let valid_regular = tmp.path().join("valid.file");
    fs::write(&valid_regular, "*.tmp\n").unwrap();
    let symlink_to_regular = tmp.path().join("link-to-regular");
    std::os::unix::fs::symlink(&valid_regular, &symlink_to_regular).unwrap();
    let symlink_to_fifo = tmp.path().join("link-to-fifo");
    std::os::unix::fs::symlink(&fifo, &symlink_to_fifo).unwrap();

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);
        let key_var = key.strip_prefix("core.").unwrap();
        let global_cfg = tmp.path().join(format!("global-{xdg_name}.cfg"));

        // Global scope follows symlinks to regular files.
        fs::write(
            &global_cfg,
            format!("[core]\n\t{key_var} = {}\n", symlink_to_regular.display()),
        )
        .unwrap();
        let env_global = DiscoveryEnv {
            git_config_global: Some(global_cfg.clone()),
            git_config_nosystem: true,
            ..Default::default()
        };
        assert!(
            open_fail_closed(&repo, &env_global, &OpenHooks::default()).is_ok(),
            "global symlink to regular file should be allowed for {key}"
        );

        // Global scope still rejects symlink-to-FIFO.
        fs::write(
            &global_cfg,
            format!("[core]\n\t{key_var} = {}\n", symlink_to_fifo.display()),
        )
        .unwrap();
        let err = open_fail_closed(&repo, &env_global, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "global symlink to FIFO must fail closed for {key}, got: {err}"
        );

        // Effective value is last-one-wins: local regular file overrides global FIFO.
        write_local_core_key(
            &cfg_path,
            &base_cfg,
            key,
            &valid_regular.display().to_string(),
        );
        assert!(
            open_fail_closed(&repo, &env_global, &OpenHooks::default()).is_ok(),
            "overriding global FIFO {key} with local regular file should succeed"
        );
    }
}

#[test]
fn preflight_excludes_and_attributes_preflight_xdg_fallback_and_honor_empty_override() {
    let tmp = TempDir::new().unwrap();

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);
        let xdg_dir = tmp.path().join(format!("xdg-{xdg_name}"));
        fs::create_dir_all(xdg_dir.join("git")).unwrap();
        let xdg_file = xdg_dir.join("git").join(xdg_name);
        make_fifo(&xdg_file);
        let env_xdg = DiscoveryEnv {
            xdg_config_home: Some(xdg_dir),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..Default::default()
        };

        let err = open_fail_closed(&repo, &env_xdg, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(key),
            "default XDG FIFO for {key} must fail closed, got: {err}"
        );

        fs::remove_file(&xdg_file).unwrap();
        write_oversized_file(&xdg_file);
        let err = open_fail_closed(&repo, &env_xdg, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("oversized") && err.contains(key),
            "default XDG oversized file for {key} must fail closed, got: {err}"
        );

        // Explicit empty value disables XDG fallback and succeeds.
        write_local_core_key(&cfg_path, &base_cfg, key, "");
        assert!(
            open_fail_closed(&repo, &env_xdg, &OpenHooks::default()).is_ok(),
            "explicit empty {key} should disable XDG fallback"
        );
    }
}

#[test]
fn preflight_commondir_info_exclude_and_attributes_rejects_fifo_oversized_and_symlinks() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let regular_target = tmp.path().join("regular.txt");
    fs::write(&regular_target, "*.log\n").unwrap();

    for info_name in ["exclude", "attributes"] {
        let label = format!("info/{info_name}");
        let repo = tmp.path().join(format!("repo-info-{info_name}"));
        init_git_repo(&repo, false);
        commit_files(&repo, &[("a.txt", "hello\n")], "init");
        let wt = tmp.path().join(format!("wt-info-{info_name}"));
        run_git(
            &repo,
            &["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()],
        );

        let info_dir = repo.join(".git/info");
        fs::create_dir_all(&info_dir).unwrap();
        let target_path = info_dir.join(info_name);

        // 1. FIFO at <commondir>/info/{exclude,attributes} rejected from main repo & linked worktree.
        let _ = fs::remove_file(&target_path);
        make_fifo(&target_path);
        let err_main = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_main.contains("non-regular") && err_main.contains(&label),
            "expected non-regular {label} error, got: {err_main}"
        );
        let err_wt = open_fail_closed(&wt, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_wt.contains("non-regular") && err_wt.contains(&label),
            "expected non-regular {label} error from linked worktree, got: {err_wt}"
        );

        // 2. Oversized file at <commondir>/info/{exclude,attributes} rejected from main & linked worktree.
        fs::remove_file(&target_path).unwrap();
        write_oversized_file(&target_path);
        let err_main = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_main.contains("oversized") && err_main.contains(&label),
            "expected oversized {label} error, got: {err_main}"
        );
        let err_wt = open_fail_closed(&wt, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_wt.contains("oversized") && err_wt.contains(&label),
            "expected oversized {label} error from linked worktree, got: {err_wt}"
        );

        // 3. Live and dangling symlinks at <commondir>/info/{exclude,attributes} rejected
        //    from both main repo and linked worktree (O_NOFOLLOW via directory FD).
        fs::remove_file(&target_path).unwrap();
        std::os::unix::fs::symlink(&regular_target, &target_path).unwrap();
        let err_sym = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_sym.contains("non-regular") && err_sym.contains(&label),
            "expected symlink {label} to fail closed, got: {err_sym}"
        );
        let err_sym_wt = open_fail_closed(&wt, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_sym_wt.contains("non-regular") && err_sym_wt.contains(&label),
            "expected symlink {label} to fail closed from linked worktree, got: {err_sym_wt}"
        );

        let dangling_target = tmp.path().join(format!("dangling-{info_name}"));
        fs::remove_file(&target_path).unwrap();
        std::os::unix::fs::symlink(&dangling_target, &target_path).unwrap();
        let err_dangling = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err_dangling.contains("non-regular") && err_dangling.contains(&label),
            "expected dangling symlink {label} to fail closed, got: {err_dangling}"
        );

        // 4. Unreadable regular file at <commondir>/info/{exclude,attributes} fails closed.
        fs::remove_file(&target_path).unwrap();
        fs::write(&target_path, "*.tmp\n").unwrap();
        assert!(
            open_fail_closed(&repo, &env, &OpenHooks::default()).is_ok(),
            "regular {label} should succeed"
        );
        assert!(
            open_fail_closed(&wt, &env, &OpenHooks::default()).is_ok(),
            "regular {label} should succeed from linked worktree"
        );
        if !skip_if_root("EACCES check on <commondir>/info/{exclude,attributes}") {
            let mut perms = PermissionsGuard::new();
            perms.set_mode(&target_path, 0o000, 0o600);
            let err_unreadable = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
            perms.restore_now(&target_path);
            assert!(
                err_unreadable.contains("cannot read Git") && err_unreadable.contains(&label),
                "expected unreadable {label} to fail closed, got: {err_unreadable}"
            );
        }

        // 5. Missing file succeeds.
        fs::remove_file(&target_path).unwrap();
        assert!(
            open_fail_closed(&repo, &env, &OpenHooks::default()).is_ok(),
            "missing {label} should be ignored"
        );
    }

    // 6. <commondir>/info directory cases: missing succeeds; live symlink, dangling symlink,
    //    regular file, FIFO, and unreadable directory all fail closed from main & linked worktree.
    let repo_info_sym = tmp.path().join("repo-info-sym");
    init_git_repo(&repo_info_sym, false);
    commit_files(&repo_info_sym, &[("a.txt", "hello\n")], "init");
    let wt_info_sym = tmp.path().join("wt-info-sym");
    run_git(
        &repo_info_sym,
        &[
            "worktree",
            "add",
            "-b",
            "wt-info-sym",
            wt_info_sym.to_str().unwrap(),
        ],
    );
    let info_dir = repo_info_sym.join(".git/info");
    if info_dir.exists() {
        fs::remove_dir_all(&info_dir).unwrap();
    }
    assert!(
        open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).is_ok(),
        "missing info directory should succeed"
    );
    assert!(
        open_fail_closed(&wt_info_sym, &env, &OpenHooks::default()).is_ok(),
        "missing info directory should succeed from linked worktree"
    );

    let outside_info = tmp.path().join("outside-info");
    fs::create_dir_all(&outside_info).unwrap();
    fs::write(outside_info.join("exclude"), "*.log\n").unwrap();
    fs::write(outside_info.join("attributes"), "*.bin binary\n").unwrap();
    std::os::unix::fs::symlink(&outside_info, &info_dir).unwrap();
    let err = open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular") && err.contains("info directory"),
        "symlinked info directory must fail closed, got: {err}"
    );
    let err_wt = open_fail_closed(&wt_info_sym, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err_wt.contains("non-regular") && err_wt.contains("info directory"),
        "symlinked info directory must fail closed from linked worktree, got: {err_wt}"
    );

    // Dangling symlink at <commondir>/info.
    fs::remove_file(&info_dir).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("missing-outside-info"), &info_dir).unwrap();
    let err_dangling = open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err_dangling.contains("non-regular") && err_dangling.contains("info directory"),
        "dangling symlinked info directory must fail closed, got: {err_dangling}"
    );

    // Regular file at <commondir>/info.
    fs::remove_file(&info_dir).unwrap();
    fs::write(&info_dir, "not a dir\n").unwrap();
    let err_file = open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err_file.contains("non-regular") && err_file.contains("info directory"),
        "regular file at info directory must fail closed, got: {err_file}"
    );

    // FIFO at <commondir>/info rejected without blocking.
    fs::remove_file(&info_dir).unwrap();
    make_fifo(&info_dir);
    let err_fifo = open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err_fifo.contains("non-regular") && err_fifo.contains("info directory"),
        "FIFO at info directory must fail closed without blocking, got: {err_fifo}"
    );

    // Unreadable <commondir>/info directory fails closed.
    fs::remove_file(&info_dir).unwrap();
    fs::create_dir(&info_dir).unwrap();
    if !skip_if_root("EACCES check on <commondir>/info directory") {
        let mut perms = PermissionsGuard::new();
        perms.set_mode(&info_dir, 0o000, 0o700);
        let err_unreadable =
            open_fail_closed(&repo_info_sym, &env, &OpenHooks::default()).unwrap_err();
        perms.restore_now(&info_dir);
        assert!(
            err_unreadable.contains("cannot inspect Git info directory"),
            "unreadable info directory must fail closed, got: {err_unreadable}"
        );
    }
}

#[test]
fn preflight_prospective_and_branch_config_rejects_fifo_and_oversized_excludes_attributes() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let fifo = tmp.path().join("branch-trap.fifo");
    make_fifo(&fifo);
    let oversized = tmp.path().join("branch-huge.file");
    write_oversized_file(&oversized);

    for (key, key_var) in [
        ("core.excludesFile", "excludesFile"),
        ("core.attributesFile", "attributesFile"),
    ] {
        for (case_name, target_value, expected_err) in [
            ("fifo", fifo.display().to_string(), "non-regular"),
            (
                "optional-fifo",
                format!(":(optional){}", fifo.display()),
                "non-regular",
            ),
            ("oversized", oversized.display().to_string(), "oversized"),
        ] {
            let repo = tmp
                .path()
                .join(format!("repo-branch-{key_var}-{case_name}"));
            init_git_repo(&repo, false);
            commit_files(&repo, &[("base.txt", "base\n")], "init");

            let feat_inc = repo.join(".git/feature-only.cfg");
            fs::write(&feat_inc, format!("[core]\n\t{key_var} = {target_value}\n")).unwrap();
            let cfg_path = repo.join(".git/config");
            let mut cfg = fs::read_to_string(&cfg_path).unwrap();
            cfg.push_str("\n[includeIf \"onbranch:feature\"]\n\tpath = feature-only.cfg\n");
            fs::write(&cfg_path, cfg).unwrap();

            // Repo is currently on `main`, so `open_fail_closed` succeeds.
            let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

            // `prospective_worktree_config` for `refs/heads/feature` must fail closed.
            let err_prospective =
                prospective_worktree_config(&opened, &env, "future-wt", Some("refs/heads/feature"))
                    .unwrap_err();
            assert!(
                err_prospective.contains(expected_err) && err_prospective.contains(key),
                "prospective_worktree_config ({case_name} {key}) expected {expected_err}, got: {err_prospective}"
            );

            // `evaluate_branch_config` for `refs/heads/feature` must fail closed.
            let err_branch =
                evaluate_branch_config(&opened, &env, "refs/heads/feature").unwrap_err();
            assert!(
                err_branch.contains(expected_err) && err_branch.contains(key),
                "evaluate_branch_config ({case_name} {key}) expected {expected_err}, got: {err_branch}"
            );
        }
    }

    // Mutating <commondir>/info/{exclude,attributes} into FIFO or oversized after open
    // must also be caught by prospective_worktree_config and evaluate_branch_config.
    for info_name in ["exclude", "attributes"] {
        let label = format!("info/{info_name}");
        let repo = tmp.path().join(format!("repo-branch-info-{info_name}"));
        init_git_repo(&repo, false);
        commit_files(&repo, &[("base.txt", "base\n")], "init");

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let info_dir = opened.common_dir.join("info");
        fs::create_dir_all(&info_dir).unwrap();
        let target = info_dir.join(info_name);

        let _ = fs::remove_file(&target);
        make_fifo(&target);
        let err_p =
            prospective_worktree_config(&opened, &env, "future-wt", Some("refs/heads/main"))
                .unwrap_err();
        assert!(
            err_p.contains("non-regular") && err_p.contains(&label),
            "prospective_worktree_config expected non-regular {label}, got: {err_p}"
        );
        let err_b = evaluate_branch_config(&opened, &env, "refs/heads/main").unwrap_err();
        assert!(
            err_b.contains("non-regular") && err_b.contains(&label),
            "evaluate_branch_config expected non-regular {label}, got: {err_b}"
        );

        fs::remove_file(&target).unwrap();
        write_oversized_file(&target);
        let err_p =
            prospective_worktree_config(&opened, &env, "future-wt", Some("refs/heads/main"))
                .unwrap_err();
        assert!(
            err_p.contains("oversized") && err_p.contains(&label),
            "prospective_worktree_config expected oversized {label}, got: {err_p}"
        );
        let err_b = evaluate_branch_config(&opened, &env, "refs/heads/main").unwrap_err();
        assert!(
            err_b.contains("oversized") && err_b.contains(&label),
            "evaluate_branch_config expected oversized {label}, got: {err_b}"
        );

        // Swapping <commondir>/info to a symlink after open must also fail closed.
        fs::remove_dir_all(&info_dir).unwrap();
        let outside_info = tmp.path().join(format!("outside-branch-info-{info_name}"));
        fs::create_dir_all(&outside_info).unwrap();
        std::os::unix::fs::symlink(&outside_info, &info_dir).unwrap();
        let err_p =
            prospective_worktree_config(&opened, &env, "future-wt", Some("refs/heads/main"))
                .unwrap_err();
        assert!(
            err_p.contains("non-regular") && err_p.contains("info directory"),
            "prospective_worktree_config expected non-regular info directory, got: {err_p}"
        );
        let err_b = evaluate_branch_config(&opened, &env, "refs/heads/main").unwrap_err();
        assert!(
            err_b.contains("non-regular") && err_b.contains("info directory"),
            "evaluate_branch_config expected non-regular info directory, got: {err_b}"
        );
    }
}

#[test]
fn preflight_and_consumption_preserve_access_through_searchable_non_listable_info_dirs() {
    if skip_if_root("0111 directory permission test for commondir/info") {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);

    let info_dir = repo.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(info_dir.join("exclude"), "ignored.log\n").unwrap();
    fs::write(info_dir.join("attributes"), "*.txt text eol=crlf\n").unwrap();

    // Commit `hello.txt` with CRLF on disk under `info/attributes` (`text eol=crlf`):
    // Git cleans CRLF -> LF in the index blob while recording the 14-byte worktree stat.
    // Rewriting `hello.txt` at a new inode forces status to re-clean through `info/attributes`.
    commit_files(&repo, &[("hello.txt", "line1\r\nline2\r\n")], "init");
    fs::remove_file(repo.join("hello.txt")).unwrap();
    fs::write(repo.join("hello.txt"), "line1\r\nline2\r\n").unwrap();
    fs::write(repo.join("ignored.log"), "noise\n").unwrap();

    // 1. Searchable-but-not-listable (`0111`) `<commondir>/info`: discovery,
    //    prospective/branch config preflight, and status consumption all succeed.
    perms.set_mode(&info_dir, 0o111, 0o755);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default())
        .expect("0111 commondir/info must remain accessible");
    prospective_worktree_config(&opened, &env, "wt-0111", Some("refs/heads/main"))
        .expect("prospective_worktree_config must traverse 0111 commondir/info");
    evaluate_branch_config(&opened, &env, "refs/heads/main")
        .expect("evaluate_branch_config must traverse 0111 commondir/info");
    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty(),
        "expected clean status honoring 0111 info/exclude and info/attributes, got: {changes:?}"
    );
    let (with_ignored, _) = status_and_index_audit(&opened, true, None).unwrap();
    assert!(
        with_ignored.iter().any(|c| c.path == "ignored.log"),
        "expected ignored.log when include_ignored=true, got: {with_ignored:?}"
    );

    // 2. Searchable-but-not-listable (`0111`) `<commondir>` (`.git`) itself also
    //    remains traversable during preflight.
    let dot_git = repo.join(".git");
    perms.set_mode(&dot_git, 0o111, 0o755);
    let opened_both = open_fail_closed(&repo, &env, &OpenHooks::default())
        .expect("0111 commondir and 0111 commondir/info must remain accessible");
    let (changes_both, _) = status_and_index_audit(&opened_both, false, None).unwrap();
    assert!(
        changes_both.is_empty(),
        "expected clean status with 0111 commondir & info, got: {changes_both:?}"
    );
    perms.restore_now(&dot_git);

    // 3. Listable-but-not-searchable (`0444`) `<commondir>/info` still fails closed.
    perms.set_mode(&info_dir, 0o444, 0o755);
    let err_noexec = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err_noexec.contains("cannot inspect Git info directory"),
        "0444 commondir/info must fail closed, got: {err_noexec}"
    );

    // 4. No-follow boundary is preserved beneath a `0111` `<commondir>/info`:
    //    symlinked `info/exclude` still fails closed as non-regular.
    perms.restore_now(&info_dir);
    let outside = tmp.path().join("outside-exclude");
    fs::write(&outside, "ignored.log\n").unwrap();
    fs::remove_file(info_dir.join("exclude")).unwrap();
    std::os::unix::fs::symlink(&outside, info_dir.join("exclude")).unwrap();
    perms.set_mode(&info_dir, 0o111, 0o755);
    let err_sym = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap_err();
    perms.restore_now(&info_dir);
    assert!(
        err_sym.contains("non-regular") && err_sym.contains("info/exclude"),
        "symlinked info/exclude beneath 0111 info dir must still fail closed, got: {err_sym}"
    );
}

#[test]
fn open_fail_closed_with_config_override_uses_override_rules_and_preserves_ordinary_discovery() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);

    let dest_attrs = tmp.path().join("dest.gitattributes");
    fs::write(&dest_attrs, "*.txt text eol=crlf\n").unwrap();
    let dest_excludes = tmp.path().join("dest.gitignore");
    fs::write(&dest_excludes, "dest-ignored.log\n").unwrap();
    run_git(
        &repo,
        &[
            "config",
            "core.attributesFile",
            dest_attrs.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "core.excludesFile",
            dest_excludes.to_str().unwrap(),
        ],
    );

    commit_files(&repo, &[("hello.txt", "line1\r\nline2\r\n")], "init");

    let wt_scratch = tmp.path().join("wt-scratch");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            wt_scratch.to_str().unwrap(),
            "HEAD",
        ],
    );

    // Scratch-only gitdir include points core.attributesFile & core.excludesFile to FIFOs.
    let scratch_attrs_fifo = tmp.path().join("scratch-attrs.fifo");
    let scratch_excludes_fifo = tmp.path().join("scratch-excludes.fifo");
    make_fifo(&scratch_attrs_fifo);
    make_fifo(&scratch_excludes_fifo);
    let scratch_inc = tmp.path().join("scratch.gitconfig");
    fs::write(
        &scratch_inc,
        format!(
            "[core]\n\tattributesFile = {}\n\texcludesFile = {}\n",
            scratch_attrs_fifo.display(),
            scratch_excludes_fifo.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.gitdir:worktrees/wt-scratch/.path",
            scratch_inc.to_str().unwrap(),
        ],
    );

    // Ordinary discovery on the scratch checkout must still fail closed.
    let ordinary_err = open_fail_closed(&wt_scratch, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        ordinary_err.contains("non-regular")
            && (ordinary_err.contains("core.attributesFile")
                || ordinary_err.contains("core.excludesFile")),
        "ordinary open_fail_closed must still reject scratch-only FIFO auxiliary config, got: {ordinary_err}"
    );

    // Opening with frozen destination records skips the scratch-only include
    // and preflights + applies the destination auxiliary rules from the start.
    let dest_opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let override_opened = open_fail_closed_with_config_override(
        &wt_scratch,
        &env,
        &OpenHooks::default(),
        &dest_opened.effective_records,
    )
    .expect("override-aware open should ignore scratch-only include");

    // Verify destination attributes (`text eol=crlf`) and excludes (`dest-ignored.log`) apply.
    fs::remove_file(wt_scratch.join("hello.txt")).unwrap();
    fs::write(wt_scratch.join("hello.txt"), "line1\r\nline2\r\n").unwrap();
    fs::write(wt_scratch.join("dest-ignored.log"), "noise\n").unwrap();
    let (changes, _) = status_and_index_audit(&override_opened, false, None).unwrap();
    assert!(
        changes.is_empty(),
        "override-aware open should honor destination attributes and excludes, got: {changes:?}"
    );
    let (with_ignored, _) = status_and_index_audit(&override_opened, true, None).unwrap();
    assert!(
        with_ignored.iter().any(|c| c.path == "dest-ignored.log"),
        "expected dest-ignored.log to be classified as ignored: {with_ignored:?}"
    );

    // Invalid auxiliary config inside the override records itself must still fail closed.
    let mut bad_records = dest_opened.effective_records.clone();
    bad_records.push(ConfigRecord {
        key: "core.attributesfile".to_string(),
        value: Some(scratch_attrs_fifo.display().to_string()),
        origin: None,
        scope: ConfigScope::Local,
    });
    let bad_err = open_fail_closed_with_config_override(
        &wt_scratch,
        &env,
        &OpenHooks::default(),
        &bad_records,
    )
    .unwrap_err();
    assert!(
        bad_err.contains("non-regular") && bad_err.contains("core.attributesFile"),
        "override records with non-regular core.attributesFile must fail closed, got: {bad_err}"
    );
}

#[test]
fn open_fail_closed_with_config_override_enforces_ownership_layout_format_and_identity() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();

    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    commit_files(&repo, &[("a.txt", "a\n")], "init");

    let wt = tmp.path().join("wt-check");
    run_git(
        &repo,
        &["worktree", "add", "--detach", wt.to_str().unwrap(), "HEAD"],
    );
    let dest_opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    // 1. Ownership check is still enforced.
    let deny_owner = |_: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&deny_owner),
        before_open: None,
    };
    let owner_err = open_fail_closed_with_config_override(
        &wt,
        &env,
        &foreign_hooks,
        &dest_opened.effective_records,
    )
    .unwrap_err();
    assert!(
        owner_err.contains("not owned by current user"),
        "expected ownership rejection, got: {owner_err}"
    );

    // 2. Non-regular config.worktree is still rejected as layout/config safety.
    let wt_cfg = repo.join(".git/worktrees/wt-check/config.worktree");
    make_fifo(&wt_cfg);
    let wt_cfg_err = open_fail_closed_with_config_override(
        &wt,
        &env,
        &OpenHooks::default(),
        &dest_opened.effective_records,
    )
    .unwrap_err();
    assert!(
        wt_cfg_err.contains("cannot read ordinary Git configuration"),
        "expected non-regular config.worktree rejection, got: {wt_cfg_err}"
    );
    fs::remove_file(&wt_cfg).unwrap();

    // 3. Post-open identity swap is still rejected.
    let decoy = tmp.path().join("decoy-repo");
    init_git_repo(&decoy, false);
    let moved_wt = tmp.path().join("wt-moved");
    let swap_hook = |_: &Path, _: &Path| -> Result<(), String> {
        fs::rename(&wt, &moved_wt).map_err(|e| e.to_string())?;
        fs::rename(&decoy, &wt).map_err(|e| e.to_string())?;
        Ok(())
    };
    let race_hooks = OpenHooks {
        owner_check: None,
        before_open: Some(&swap_hook),
    };
    let swap_err = open_fail_closed_with_config_override(
        &wt,
        &env,
        &race_hooks,
        &dest_opened.effective_records,
    )
    .unwrap_err();
    assert!(
        swap_err.contains("opened repository changed during discovery"),
        "expected post-open identity rejection, got: {swap_err}"
    );
    fs::rename(&wt, &decoy).unwrap();
    fs::rename(&moved_wt, &wt).unwrap();

    // 4. Unsupported repository format version is still rejected.
    let cfg_path = repo.join(".git/config");
    let orig_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        format!("{orig_cfg}\n[core]\n\trepositoryformatversion = 2\n"),
    )
    .unwrap();
    let fmt_err = open_fail_closed_with_config_override(
        &wt,
        &env,
        &OpenHooks::default(),
        &dest_opened.effective_records,
    )
    .unwrap_err();
    assert!(
        fmt_err.contains("unsupported repository format version"),
        "expected repository format rejection, got: {fmt_err}"
    );
}

#[test]
fn preflight_excludes_and_attributes_reject_invalid_interpolation_and_valueless_entries() {
    let tmp = TempDir::new().unwrap();
    let fake_home = tmp.path().join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    fs::write(fake_home.join("tilde.ignore"), "tilde-ignored.log\n").unwrap();
    fs::write(fake_home.join("tilde.attrs"), "*.txt text eol=crlf\n").unwrap();

    let env_no_home = DiscoveryEnv {
        home: None,
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };
    let env_empty_home = DiscoveryEnv {
        home: Some(PathBuf::new()),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };
    let env_home = DiscoveryEnv {
        home: Some(fake_home.clone()),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };

    for (key, xdg_name) in EXCLUDES_AND_ATTRIBUTES_KEYS {
        let (repo, cfg_path, base_cfg) = init_excludes_attrs_repo(&tmp, xdg_name);
        let key_var = key.strip_prefix("core.").unwrap();

        // 1. Invalid `~` / `~/` interpolation fails closed with redacted diagnostic when HOME is unset or empty.
        for env in [&env_no_home, &env_empty_home] {
            for raw in [
                "~",
                "~/secret-rules-file",
                ":(optional)~",
                ":(optional)~/secret-rules-file",
            ] {
                write_local_core_key(&cfg_path, &base_cfg, key, raw);
                let err = open_fail_closed(&repo, env, &OpenHooks::default()).unwrap_err();
                assert!(
                    err.contains("cannot interpolate") && err.contains(key),
                    "expected interpolation refusal for {key} ({raw:?}), got: {err}"
                );
                assert!(
                    !err.contains("secret-rules-file") && !err.contains('~'),
                    "expected redacted diagnostic for {key} ({raw:?}), got: {err}"
                );
            }
        }

        // 2. Unknown `~user` fails closed even with HOME set and redacts username/path.
        for raw in [
            "~tasks_nonexistent_user_572",
            "~tasks_nonexistent_user_572/secret-rules-file",
            ":(optional)~tasks_nonexistent_user_572/secret-rules-file",
        ] {
            write_local_core_key(&cfg_path, &base_cfg, key, raw);
            let err = open_fail_closed(&repo, &env_home, &OpenHooks::default()).unwrap_err();
            assert!(
                err.contains("cannot interpolate") && err.contains(key),
                "expected ~user interpolation refusal for {key} ({raw:?}), got: {err}"
            );
            assert!(
                !err.contains("tasks_nonexistent_user_572")
                    && !err.contains("secret-rules-file")
                    && !err.contains('~'),
                "expected redacted ~user diagnostic for {key} ({raw:?}), got: {err}"
            );
        }

        // 3. Valueless key (`[core]\n\texcludesFile\n`) fails closed instead of silently dropping rules.
        fs::write(&cfg_path, format!("{base_cfg}\n[core]\n\t{key_var}\n")).unwrap();
        let err = open_fail_closed(&repo, &env_home, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains(key) && err.contains("requires a value"),
            "expected valueless {key} refusal, got: {err}"
        );

        // 4. Explicit empty overrides (`""` and `":(optional)"`) still succeed without HOME
        //    and suppress XDG fallback (and win over an earlier invalid global entry).
        let xdg_dir = tmp.path().join(format!("xdg-empty-{xdg_name}"));
        fs::create_dir_all(xdg_dir.join("git")).unwrap();
        make_fifo(&xdg_dir.join("git").join(xdg_name));
        let bad_global = tmp.path().join(format!("bad-global-{xdg_name}.cfg"));
        fs::write(
            &bad_global,
            format!("[core]\n\t{key_var} = ~tasks_nonexistent_user_572/secret\n"),
        )
        .unwrap();
        let env_bad_global_and_xdg = DiscoveryEnv {
            home: None,
            xdg_config_home: Some(xdg_dir),
            git_config_global: Some(bad_global),
            git_config_nosystem: true,
            ..Default::default()
        };
        for empty_raw in ["", ":(optional)"] {
            write_local_core_key(&cfg_path, &base_cfg, key, empty_raw);
            assert!(
                open_fail_closed(&repo, &env_bad_global_and_xdg, &OpenHooks::default()).is_ok(),
                "explicit empty override {empty_raw:?} for {key} should succeed"
            );
        }

        // 5. Successfully resolved missing paths (absolute, relative, valid tilde, and optional) succeed.
        let missing_abs = tmp.path().join(format!("missing-{xdg_name}"));
        for missing_raw in [
            missing_abs.display().to_string(),
            format!(":(optional){}", missing_abs.display()),
            format!("relative-missing-{xdg_name}-572"),
            format!(":(optional)relative-missing-{xdg_name}-572"),
            format!("~/missing-{xdg_name}"),
            format!(":(optional)~/missing-{xdg_name}"),
        ] {
            write_local_core_key(&cfg_path, &base_cfg, key, &missing_raw);
            assert!(
                open_fail_closed(&repo, &env_home, &OpenHooks::default()).is_ok(),
                "resolved missing target {missing_raw:?} for {key} should succeed"
            );
        }
    }

    // 6. Valid tilde-expanded regular files are preflighted and consumed without reopening.
    let repo_ok = tmp.path().join("repo-valid-tilde");
    init_git_repo(&repo_ok, false);
    let cfg_path = repo_ok.join(".git/config");
    let base_cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        format!("{base_cfg}\n[core]\n\texcludesFile = ~/tilde.ignore\n\tattributesFile = :(optional)~/tilde.attrs\n"),
    )
    .unwrap();
    // Commit `hello.txt` with CRLF under `HOME=fake_home` so Git cleans CRLF -> LF in the
    // index blob while recording the 14-byte worktree stat; rewriting `hello.txt` at a new
    // inode forces status to re-clean through the preflighted `core.attributesFile` bytes.
    fs::write(repo_ok.join("hello.txt"), "line1\r\nline2\r\n").unwrap();
    let home_str = fake_home.to_str().unwrap();
    run_git_env(&repo_ok, &["add", "hello.txt"], &[("HOME", home_str)]);
    run_git_env(&repo_ok, &["commit", "-m", "init"], &[("HOME", home_str)]);
    fs::remove_file(repo_ok.join("hello.txt")).unwrap();
    fs::write(repo_ok.join("hello.txt"), "line1\r\nline2\r\n").unwrap();
    fs::write(repo_ok.join("tilde-ignored.log"), "noise\n").unwrap();

    let opened = open_fail_closed(&repo_ok, &env_home, &OpenHooks::default()).unwrap();
    // Replace both tilde targets with FIFOs after open to verify downstream consumes preflighted bytes.
    fs::remove_file(fake_home.join("tilde.ignore")).unwrap();
    make_fifo(&fake_home.join("tilde.ignore"));
    fs::remove_file(fake_home.join("tilde.attrs")).unwrap();
    make_fifo(&fake_home.join("tilde.attrs"));

    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty(),
        "expected clean status using preflighted tilde-expanded rules, got: {changes:?}"
    );
    let (with_ignored, _) = status_and_index_audit(&opened, true, None).unwrap();
    assert!(
        with_ignored.iter().any(|c| c.path == "tilde-ignored.log"),
        "expected tilde-ignored.log to be classified as ignored, got: {with_ignored:?}"
    );
}

#[test]
fn preflight_prospective_and_branch_config_reject_invalid_interpolation_for_excludes_and_attributes()
 {
    let tmp = TempDir::new().unwrap();
    let env_no_home = DiscoveryEnv {
        home: None,
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };

    for (key, key_var) in [
        ("core.excludesFile", "excludesFile"),
        ("core.attributesFile", "attributesFile"),
    ] {
        for (case_name, target_value) in [
            ("tilde-no-home", "~/secret-branch-rules"),
            ("optional-tilde-no-home", ":(optional)~/secret-branch-rules"),
            (
                "unknown-user",
                "~tasks_nonexistent_user_572/secret-branch-rules",
            ),
            (
                "optional-unknown-user",
                ":(optional)~tasks_nonexistent_user_572/secret-branch-rules",
            ),
        ] {
            let repo = tmp
                .path()
                .join(format!("repo-interp-{key_var}-{case_name}"));
            init_git_repo(&repo, false);
            commit_files(&repo, &[("base.txt", "base\n")], "init");

            let feat_inc = repo.join(".git/feature-only.cfg");
            fs::write(&feat_inc, format!("[core]\n\t{key_var} = {target_value}\n")).unwrap();
            let cfg_path = repo.join(".git/config");
            let mut cfg = fs::read_to_string(&cfg_path).unwrap();
            cfg.push_str("\n[includeIf \"onbranch:feature\"]\n\tpath = feature-only.cfg\n");
            fs::write(&cfg_path, cfg).unwrap();

            // Repo is currently on `main`, so `open_fail_closed` succeeds.
            let opened = open_fail_closed(&repo, &env_no_home, &OpenHooks::default()).unwrap();

            let err_prospective = prospective_worktree_config(
                &opened,
                &env_no_home,
                "future-wt",
                Some("refs/heads/feature"),
            )
            .unwrap_err();
            assert!(
                err_prospective.contains("cannot interpolate") && err_prospective.contains(key),
                "prospective_worktree_config ({case_name} {key}) expected interpolation error, got: {err_prospective}"
            );
            assert!(
                !err_prospective.contains("secret-branch-rules")
                    && !err_prospective.contains("tasks_nonexistent_user_572")
                    && !err_prospective.contains('~'),
                "prospective_worktree_config diagnostic must be redacted, got: {err_prospective}"
            );

            let err_branch =
                evaluate_branch_config(&opened, &env_no_home, "refs/heads/feature").unwrap_err();
            assert!(
                err_branch.contains("cannot interpolate") && err_branch.contains(key),
                "evaluate_branch_config ({case_name} {key}) expected interpolation error, got: {err_branch}"
            );
            assert!(
                !err_branch.contains("secret-branch-rules")
                    && !err_branch.contains("tasks_nonexistent_user_572")
                    && !err_branch.contains('~'),
                "evaluate_branch_config diagnostic must be redacted, got: {err_branch}"
            );

            let mut override_records = opened.effective_records.clone();
            override_records.push(ConfigRecord {
                key: key.to_ascii_lowercase(),
                value: Some(target_value.to_string()),
                origin: None,
                scope: ConfigScope::Local,
            });
            let err_override = open_fail_closed_with_config_override(
                &repo,
                &env_no_home,
                &OpenHooks::default(),
                &override_records,
            )
            .unwrap_err();
            assert!(
                err_override.contains("cannot interpolate") && err_override.contains(key),
                "open_fail_closed_with_config_override ({case_name} {key}) expected interpolation error, got: {err_override}"
            );
            assert!(
                !err_override.contains("secret-branch-rules")
                    && !err_override.contains("tasks_nonexistent_user_572")
                    && !err_override.contains('~'),
                "open_fail_closed_with_config_override diagnostic must be redacted, got: {err_override}"
            );
        }
    }
}
