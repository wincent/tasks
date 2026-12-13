use std::fs;
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    PermissionsGuard, clean_env_minimal, commit_files, env_with_counted, init_git_repo,
    init_tasks_repo, run_git, skip_if_root, snapshot_tree, tasks_cmd,
};
use gix::bstr::ByteSlice;
use tasks::discovery::{
    DiscoveryEnv, OpenHooks, load_system_and_global_records, open_fail_closed,
    prospective_worktree_config,
};
use tasks::inspect::{STATUS_IGNORED, STATUS_WT_NEW, status_and_index_audit};
use tasks::safe_fs::MAX_CONFIG_BYTES;
use tasks::transactions::{SignatureEnv, branch_signatures, evaluate_branch_config};
use tempfile::TempDir;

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
    assert!(open_fail_closed(&bare, &env, &OpenHooks::default()).is_err());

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

    let foreign_all = |_p: &Path| Ok(false);
    let hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };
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
    assert!(open_fail_closed(&repo2, &env, &hooks).is_err());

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
fn config_rejects_symlinked_git_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-symlink");
    init_git_repo(&repo, false);
    let target = tmp.path().join("real.cfg");
    fs::write(&target, "[core]\nrepositoryformatversion = 0\n").unwrap();
    fs::remove_file(repo.join(".git/config")).unwrap();
    std::os::unix::fs::symlink(&target, repo.join(".git/config")).unwrap();
    assert!(open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).is_err());
}

#[test]
fn config_rejects_fifo_include_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-fifo-include");
    init_git_repo(&repo, false);
    let fifo = tmp.path().join("trap.fifo");
    make_fifo(&fifo);
    fs::write(
        repo.join(".git/config"),
        format!(
            "[core]\nrepositoryformatversion = 0\n[include]\npath = {}\n",
            fifo.display()
        ),
    )
    .unwrap();
    let err = open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error: {err}"
    );
}

#[test]
fn config_rejects_nul_bytes_in_git_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-nul");
    init_git_repo(&repo, false);
    fs::write(repo.join(".git/config"), b"[core]\nkey = a\0b\n").unwrap();
    assert!(open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).is_err());
}

#[test]
fn config_rejects_oversized_git_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-huge");
    init_git_repo(&repo, false);
    let huge = vec![b'#'; (8 << 20) + 1024];
    fs::write(repo.join(".git/config"), huge).unwrap();
    assert!(open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).is_err());
}

#[test]
fn config_rejects_same_line_headers_and_include_cycle() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-cycle");
    init_git_repo(&repo, false);
    let cyc = tmp.path().join("cycle.cfg");
    fs::write(&cyc, format!("[foo][include]\npath = {}\n", cyc.display())).unwrap();
    fs::write(
        repo.join(".git/config"),
        format!(
            "[core]\nrepositoryformatversion = 0\n[include]\npath = {}\n",
            cyc.display()
        ),
    )
    .unwrap();
    let err = open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(err.contains("depth"), "expected include depth error: {err}");
}

#[test]
fn config_malformed_error_redacts_file_contents() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-redact");
    init_git_repo(&repo, false);
    fs::write(repo.join(".git/config"), "[broken SECRET_TOKEN_12345\n").unwrap();
    let err = open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        !err.contains("SECRET_TOKEN_12345"),
        "error leaked secret: {err}"
    );
}

#[test]
fn config_rejects_relative_command_include_path() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-rel-include");
    init_git_repo(&repo, false);
    let env_rel = env_with_counted(&[("include.path", "relative.cfg")]);
    let err = open_fail_closed(&repo, &env_rel, &OpenHooks::default()).unwrap_err();
    assert!(err.contains("relative command Git include.path"));
}

#[test]
fn config_evaluates_hasconfig_remote_url_include_if() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("r-hasconfig");
    init_git_repo(&repo, false);
    let extra = tmp.path().join("extra.cfg");
    fs::write(&extra, "[tasktool]\nfromHasconfig = yes\n").unwrap();
    let mut cfg_txt = fs::read_to_string(repo.join(".git/config")).unwrap();
    cfg_txt.push_str(&format!(
        "\n[remote \"origin\"]\n\turl = https://example.com/org/repo.git\n[includeIf \"hasconfig:remote.*.url:https://example.com/**\"]\n\tpath = {}\n",
        extra.display()
    ));
    fs::write(repo.join(".git/config"), cfg_txt).unwrap();
    let opened = open_fail_closed(&repo, &clean_env_minimal(), &OpenHooks::default()).unwrap();
    assert!(
        opened
            .effective_records
            .iter()
            .any(|r| r.key == "tasktool.fromhasconfig" && r.value.as_deref() == Some("yes")),
        "hasconfig:remote.*.url include did not activate!"
    );
}

#[test]
fn repository_format_safety_and_post_open_swap_race() {
    let tmp = TempDir::new().unwrap();

    // 1. Reftable, unsupported objectFormat values, unknown v1 extensions, and
    //    v1-only extensions in v0 are rejected fail-closed; SHA-256 is accepted!
    for (version, key, val) in [
        (1, "extensions.refStorage", "reftable"),
        (1, "extensions.objectFormat", "blake3"),
        (1, "extensions.compatObjectFormat", "sha1"),
        (1, "extensions.unknownExtension", "true"),
        (0, "extensions.objectFormat", "sha256"),
        (0, "extensions.refStorage", "files"),
        (0, "extensions.relativeWorktrees", "true"),
    ] {
        let r = tmp.path().join(format!("fmt-v{version}-{key}-{val}"));
        init_git_repo(&r, false);
        fs::write(
            r.join(".git/config"),
            format!(
                "[core]\nrepositoryformatversion = {version}\n[extensions]\n{} = {}\n",
                key.split('.').nth(1).unwrap(),
                val
            ),
        )
        .unwrap();
        let err = open_fail_closed(&r, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains("unsupported repository"),
            "expected format refusal for v{version} {key}={val}: {err}"
        );
    }

    // Real SHA-256 repository opens cleanly!
    let sha256_repo = tmp.path().join("fmt-sha256");
    fs::create_dir_all(&sha256_repo).unwrap();
    run_git(&sha256_repo, &["init", "-q", "--object-format=sha256"]);
    let opened_sha256 =
        open_fail_closed(&sha256_repo, &clean_env_minimal(), &OpenHooks::default()).unwrap();
    assert_eq!(opened_sha256.repo.object_hash(), gix::hash::Kind::Sha256);

    // 2. Discovery-to-open swap race caught by post-open (dev, ino) verification!
    let r_orig = tmp.path().join("r-race");
    let r_decoy = tmp.path().join("r-decoy");
    init_git_repo(&r_orig, false);
    init_git_repo(&r_decoy, false);
    let orig_git = r_orig.join(".git");
    let decoy_git = r_decoy.join(".git");
    let moved = tmp.path().join("orig-moved.git");
    let swap_hook = |_start: &Path, _gd: &Path| {
        fs::rename(&orig_git, &moved).unwrap();
        fs::rename(&decoy_git, &orig_git).unwrap();
        Ok(())
    };
    let err = open_fail_closed(
        &r_orig,
        &clean_env_minimal(),
        &OpenHooks {
            owner_check: None,
            before_open: Some(&swap_hook),
        },
    )
    .unwrap_err();
    assert!(
        err.contains("changed during discovery"),
        "expected swap race detection, got: {err}"
    );
}

#[test]
fn filter_neutralization_and_command_overrides_with_equals_and_whitespace() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[
            (".gitattributes", "*.txt filter=a=b\n"),
            ("file.txt", "v1\n"),
        ],
        "base",
    );
    fs::write(repo_dir.join("file.txt"), "v2\n").unwrap();

    let marker = tmp.path().join("filter-ran");
    let filter_cmd = format!("touch {}", marker.display());
    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[filter \"a=b\"]\n\tclean = {filter_cmd}\n\tsmudge = {filter_cmd}\n\tprocess = {filter_cmd}\n\trequired = true\n[filter \" spaced = name \"]\n\tclean = {filter_cmd}\n[custom \"a=b\"]\n\tkey = from-local\n"
    ));
    fs::write(repo_dir.join(".git/config"), &cfg).unwrap();

    let mut env = env_with_counted(&[
        ("filter.cmd=drv.clean", &filter_cmd),
        ("custom.a=b.key", "val=1"),
        ("custom. spaced = sub .key", "  padded  "),
    ]);
    env.git_config_parameters = Some("'custom.flag=sub.enabled'=".to_string());

    // Simulate a TOCTOU update adding another filter driver after preflight and
    // right before `gix::ThreadSafeRepository::open_opts`.
    let repo_cfg_path = repo_dir.join(".git/config");
    let late_filter = format!("\n[filter \"late=swap\"]\n\tclean = {filter_cmd}\n");
    let before_open = |_start: &Path, _git_dir: &Path| -> Result<(), String> {
        let mut current = fs::read_to_string(&repo_cfg_path).map_err(|e| e.to_string())?;
        current.push_str(&late_filter);
        fs::write(&repo_cfg_path, current).map_err(|e| e.to_string())
    };
    let hooks = OpenHooks {
        owner_check: None,
        before_open: Some(&before_open),
    };

    let opened = open_fail_closed(&repo_dir, &env, &hooks).unwrap();

    // All filter sections (including `=`, whitespace, command-scope, and late TOCTOU swap)
    // must be stripped from the opened gix repository's config snapshot.
    let snap = opened.repo.config_snapshot();
    let plumbing = snap.plumbing();
    assert!(
        plumbing.sections_by_name("filter").is_none(),
        "expected all [filter] sections to be scrubbed from gix config"
    );
    assert!(
        gix::filter::Pipeline::options(&opened.repo)
            .unwrap()
            .drivers
            .is_empty(),
        "gix filter pipeline must have zero external drivers"
    );
    assert!(
        plumbing
            .string_by("filter", Some("a=b".into()), "clean")
            .is_none()
    );
    assert!(
        plumbing
            .string_by("filter", Some("a=b".into()), "smudge")
            .is_none()
    );
    assert!(
        plumbing
            .string_by("filter", Some("a=b".into()), "process")
            .is_none()
    );
    assert!(
        plumbing
            .string_by("filter", Some(" spaced = name ".into()), "clean")
            .is_none()
    );
    assert!(
        plumbing
            .string_by("filter", Some("cmd=drv".into()), "clean")
            .is_none()
    );
    assert!(
        plumbing
            .string_by("filter", Some("late=swap".into()), "clean")
            .is_none()
    );

    // Command-scope overrides with `=` and surrounding whitespace in subsections
    // must be applied verbatim without splitting or trimming.
    assert_eq!(
        plumbing
            .string_by("custom", Some("a=b".into()), "key")
            .map(|v| v.to_string()),
        Some("val=1".to_string())
    );
    assert_eq!(
        plumbing
            .string_by("custom", Some(" spaced = sub ".into()), "key")
            .map(|v| v.to_string()),
        Some("  padded  ".to_string())
    );
    assert_eq!(
        plumbing
            .boolean_by("custom", Some("flag=sub".into()), "enabled")
            .unwrap(),
        Some(true)
    );
    assert!(
        plumbing.string_by("custom", None, "a").is_none(),
        "subsection containing '=' must not be misparsed as key 'custom.a'"
    );
    assert!(
        plumbing.string_by("filter", None, "a").is_none(),
        "filter subsection containing '=' must not be misparsed as key 'filter.a'"
    );

    // Meanwhile, `effective_records` still exposes the configured external filters so
    // fail-closed status/checkout guards refuse them without ever executing them.
    let status_err = tasks::inspect::status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        status_err.contains("external filter"),
        "expected external filter refusal, got: {status_err}"
    );
    assert!(
        !marker.exists(),
        "external filter command must never execute"
    );
}

#[test]
fn repo_include_symlinks_rejected_while_global_include_symlinks_allowed() {
    let tmp = TempDir::new().unwrap();
    let real_inc = tmp.path().join("real-include.cfg");
    fs::write(&real_inc, "[tasktool]\nfromInclude = yes\n").unwrap();

    let link_inc = tmp.path().join("link-include.cfg");
    std::os::unix::fs::symlink(&real_inc, &link_inc).unwrap();

    let dangling_inc = tmp.path().join("dangling-include.cfg");
    std::os::unix::fs::symlink(tmp.path().join("does-not-exist.cfg"), &dangling_inc).unwrap();

    // 1. Repo-local unconditional [include] pointing to a symlink MUST be rejected.
    let r_local = tmp.path().join("repo-local-symlink-include");
    init_git_repo(&r_local, false);
    let mut cfg = fs::read_to_string(r_local.join(".git/config")).unwrap();
    cfg.push_str(&format!("\n[include]\n\tpath = {}\n", link_inc.display()));
    fs::write(r_local.join(".git/config"), cfg).unwrap();
    let err = open_fail_closed(&r_local, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for local symlink include, got: {err}"
    );

    // 2. Repo-local conditional [includeIf] pointing to a symlink MUST be rejected.
    let r_cond = tmp.path().join("repo-cond-symlink-include");
    init_git_repo(&r_cond, false);
    let mut cfg = fs::read_to_string(r_cond.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[includeIf \"onbranch:main\"]\n\tpath = {}\n",
        link_inc.display()
    ));
    fs::write(r_cond.join(".git/config"), cfg).unwrap();
    let err = open_fail_closed(&r_cond, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for local includeIf symlink, got: {err}"
    );

    // 3. Repo-local dangling symlink [include] MUST be rejected (not silently ignored).
    let r_dangling = tmp.path().join("repo-dangling-symlink-include");
    init_git_repo(&r_dangling, false);
    let mut cfg = fs::read_to_string(r_dangling.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[include]\n\tpath = {}\n",
        dangling_inc.display()
    ));
    fs::write(r_dangling.join(".git/config"), cfg).unwrap();
    let err =
        open_fail_closed(&r_dangling, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for dangling local symlink include, got: {err}"
    );

    // 4. Worktree config (`config.worktree`) [include] pointing to a symlink MUST be rejected.
    let r_wt = tmp.path().join("repo-wt-symlink-include");
    init_git_repo(&r_wt, false);
    run_git(&r_wt, &["config", "extensions.worktreeConfig", "true"]);
    fs::write(
        r_wt.join(".git/config.worktree"),
        format!("[include]\n\tpath = {}\n", link_inc.display()),
    )
    .unwrap();
    let err = open_fail_closed(&r_wt, &clean_env_minimal(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for worktree symlink include, got: {err}"
    );

    // 5. Global config symlink & global [include] symlink MUST still be allowed.
    let r_global = tmp.path().join("repo-global-symlink-include");
    init_git_repo(&r_global, false);
    let real_global = tmp.path().join("real-global.cfg");
    fs::write(
        &real_global,
        format!("[include]\n\tpath = {}\n", link_inc.display()),
    )
    .unwrap();
    let link_global = tmp.path().join("link-global.cfg");
    std::os::unix::fs::symlink(&real_global, &link_global).unwrap();

    let mut env = clean_env_minimal();
    env.git_config_global = Some(link_global);
    let opened = open_fail_closed(&r_global, &env, &OpenHooks::default()).unwrap();
    assert!(
        opened
            .effective_records
            .iter()
            .any(|r| r.key == "tasktool.frominclude" && r.value.as_deref() == Some("yes")),
        "global symlinked include should still be loaded"
    );
}

#[test]
fn nested_includes_expanded_once_in_open_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);

    // 4-level nested global include chain: g0 -> g1 -> g2 -> g3.
    let g3 = tmp.path().join("g3.cfg");
    let g2 = tmp.path().join("g2.cfg");
    let g1 = tmp.path().join("g1.cfg");
    let g0 = tmp.path().join("g0.cfg");
    fs::write(&g3, "[tasktool]\n\tglobalLeaf = from-global\n").unwrap();
    fs::write(&g2, format!("[include]\n\tpath = {}\n", g3.display())).unwrap();
    fs::write(&g1, format!("[include]\n\tpath = {}\n", g2.display())).unwrap();
    fs::write(&g0, format!("[include]\n\tpath = {}\n", g1.display())).unwrap();

    // 4-level nested command-scope include chain: c0 -> c1 -> c2 -> c3.
    let c3 = tmp.path().join("c3.cfg");
    let c2 = tmp.path().join("c2.cfg");
    let c1 = tmp.path().join("c1.cfg");
    let c0 = tmp.path().join("c0.cfg");
    fs::write(&c3, "[tasktool]\n\tcmdLeaf = from-cmd\n").unwrap();
    fs::write(&c2, format!("[include]\n\tpath = {}\n", c3.display())).unwrap();
    fs::write(&c1, format!("[include]\n\tpath = {}\n", c2.display())).unwrap();
    fs::write(&c0, format!("[include]\n\tpath = {}\n", c1.display())).unwrap();

    let mut env = env_with_counted(&[("include.path", c0.to_str().unwrap())]);
    env.git_config_global = Some(g0);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    let global_leaf_count = opened
        .effective_records
        .iter()
        .filter(|r| r.key == "tasktool.globalleaf" && r.value.as_deref() == Some("from-global"))
        .count();
    assert_eq!(
        global_leaf_count, 1,
        "nested global include leaf must appear exactly once, got {global_leaf_count}"
    );

    let cmd_leaf_count = opened
        .effective_records
        .iter()
        .filter(|r| r.key == "tasktool.cmdleaf" && r.value.as_deref() == Some("from-cmd"))
        .count();
    assert_eq!(
        cmd_leaf_count, 1,
        "nested command include leaf must appear exactly once, got {cmd_leaf_count}"
    );

    for expected_path in [&g1, &g2, &g3, &c0, &c1, &c2, &c3] {
        let want = expected_path.to_str().unwrap();
        let count = opened
            .effective_records
            .iter()
            .filter(|r| r.key == "include.path" && r.value.as_deref() == Some(want))
            .count();
        assert_eq!(
            count, 1,
            "include.path = {want} must appear exactly once, got {count}"
        );
    }

    let snap = opened.repo.config_snapshot();
    let cmd_vals = snap
        .plumbing()
        .strings_by("tasktool", None, "cmdleaf")
        .unwrap();
    assert_eq!(
        cmd_vals.len(),
        1,
        "command include override must be applied once in gix snapshot, got {cmd_vals:?}"
    );
    assert_eq!(cmd_vals[0].as_bstr(), "from-cmd");
}

#[test]
fn xdg_git_config_observed_by_effective_records_repo_and_status() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("tracked.txt", "hello\n")], "init");

    fs::write(repo_dir.join("ignored-by-xdg.txt"), "secret\n").unwrap();
    fs::write(repo_dir.join("kept-untracked.txt"), "visible\n").unwrap();

    let empty_home = tmp.path().join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();
    let xdg_dir = tmp.path().join("xdg");
    fs::create_dir_all(xdg_dir.join("git")).unwrap();
    let custom_ignore = tmp.path().join("xdg-custom.ignore");
    fs::write(&custom_ignore, "ignored-by-xdg.txt\n").unwrap();
    fs::write(
        xdg_dir.join("git/config"),
        format!(
            "[core]\n\texcludesFile = {}\n[merge]\n\tconflictStyle = diff3\n\trenormalize = true\n",
            custom_ignore.display()
        ),
    )
    .unwrap();

    let env = DiscoveryEnv {
        home: Some(empty_home.clone()),
        xdg_config_home: Some(xdg_dir.clone()),
        git_config_nosystem: true,
        ..Default::default()
    };
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. effective_records observes XDG settings.
    assert!(
        opened.effective_records.iter().any(|r| {
            r.key == "core.excludesfile"
                && r.value.as_deref() == Some(custom_ignore.to_str().unwrap())
        }),
        "expected core.excludesFile in effective_records"
    );
    assert!(
        opened
            .effective_records
            .iter()
            .any(|r| r.key == "merge.conflictstyle" && r.value.as_deref() == Some("diff3")),
        "expected merge.conflictStyle in effective_records"
    );

    // 2. opened.repo config snapshot observes XDG settings in lockstep.
    {
        let snap = opened.repo.config_snapshot();
        assert_eq!(
            snap.string("core.excludesFile").unwrap().as_bstr(),
            custom_ignore.to_str().unwrap()
        );
        assert_eq!(
            snap.string("merge.conflictStyle").unwrap().as_bstr(),
            "diff3"
        );
        assert_eq!(snap.boolean("merge.renormalize"), Some(true));
    }

    // 3. status_and_index_audit observes core.excludesFile from XDG config.
    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert_eq!(changes.len(), 1, "unexpected status changes: {changes:?}");
    assert_eq!(changes[0].path, "kept-untracked.txt");
    assert_eq!(changes[0].status & STATUS_WT_NEW, STATUS_WT_NEW);

    let (changes_with_ignored, _) = status_and_index_audit(&opened, true, None).unwrap();
    assert!(
        changes_with_ignored
            .iter()
            .any(|c| c.path == "ignored-by-xdg.txt" && (c.status & STATUS_IGNORED) != 0),
        "expected ignored-by-xdg.txt to be classified as ignored: {changes_with_ignored:?}"
    );

    // 4. Tilde expansion in XDG core.excludesFile resolves against DiscoveryEnv.home, not host HOME.
    fs::write(empty_home.join("tilde.ignore"), "ignored-by-xdg.txt\n").unwrap();
    fs::write(
        xdg_dir.join("git/config"),
        "[core]\n\texcludesFile = ~/tilde.ignore\n",
    )
    .unwrap();
    let opened_tilde = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (tilde_changes, _) = status_and_index_audit(&opened_tilde, false, None).unwrap();
    assert_eq!(
        tilde_changes.len(),
        1,
        "expected ~/tilde.ignore from DiscoveryEnv.home to ignore ignored-by-xdg.txt: {tilde_changes:?}"
    );
    assert_eq!(tilde_changes[0].path, "kept-untracked.txt");

    // 5. GIT_CONFIG_GLOBAL overrides XDG config and is loaded once without duplicates.
    let global_cfg = tmp.path().join("explicit-global.cfg");
    fs::write(&global_cfg, "[tasktool]\n\tonlyGlobal = once\n").unwrap();
    let env_global = DiscoveryEnv {
        home: Some(empty_home),
        xdg_config_home: Some(xdg_dir),
        git_config_global: Some(global_cfg),
        git_config_nosystem: true,
        ..Default::default()
    };
    let opened_global = open_fail_closed(&repo_dir, &env_global, &OpenHooks::default()).unwrap();
    let snap = opened_global.repo.config_snapshot();
    let vals = snap
        .plumbing()
        .strings_by("tasktool", None, "onlyglobal")
        .unwrap();
    assert_eq!(
        vals.len(),
        1,
        "GIT_CONFIG_GLOBAL must be loaded once without duplicates: {vals:?}"
    );
    assert_eq!(vals[0].as_bstr(), "once");
    assert!(
        snap.string("merge.conflictStyle").is_none(),
        "XDG config must not load when GIT_CONFIG_GLOBAL is set"
    );
}

#[test]
fn default_excludes_isolated_to_discovery_env_not_host() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("tracked.txt", "hello\n")], "init");

    fs::write(repo_dir.join("xdg-default-ignored.txt"), "ignored\n").unwrap();
    fs::create_dir_all(repo_dir.join(".agent-worktrees")).unwrap();
    fs::write(repo_dir.join(".agent-worktrees/nested.txt"), "untracked\n").unwrap();

    // A. Default $XDG_CONFIG_HOME/git/ignore from DiscoveryEnv applies even when GIT_CONFIG_GLOBAL=/dev/null.
    let xdg_dir = tmp.path().join("xdg");
    fs::create_dir_all(xdg_dir.join("git")).unwrap();
    fs::write(xdg_dir.join("git/ignore"), "xdg-default-ignored.txt\n").unwrap();
    let empty_home = tmp.path().join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();

    let env_with_xdg_ignore = DiscoveryEnv {
        home: Some(empty_home.clone()),
        xdg_config_home: Some(xdg_dir.clone()),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };
    let opened_a =
        open_fail_closed(&repo_dir, &env_with_xdg_ignore, &OpenHooks::default()).unwrap();
    let (changes_a, _) = status_and_index_audit(&opened_a, false, None).unwrap();
    let paths_a: Vec<&str> = changes_a.iter().map(|c| c.path.as_str()).collect();
    assert!(
        !paths_a.contains(&"xdg-default-ignored.txt"),
        "expected DiscoveryEnv $XDG_CONFIG_HOME/git/ignore to take effect: {paths_a:?}"
    );
    assert!(
        paths_a.iter().any(|p| p.starts_with(".agent-worktrees")),
        "expected .agent-worktrees not to be ignored by host ~/.config/git/ignore: {paths_a:?}"
    );

    // B. Isolated empty HOME and XDG_CONFIG_HOME never read host ~/.config/git/ignore.
    let env_empty = DiscoveryEnv {
        home: Some(empty_home.clone()),
        xdg_config_home: Some(empty_home.join(".config")),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    };
    let opened_b = open_fail_closed(&repo_dir, &env_empty, &OpenHooks::default()).unwrap();
    let (changes_b, _) = status_and_index_audit(&opened_b, false, None).unwrap();
    let paths_b: Vec<&str> = changes_b.iter().map(|c| c.path.as_str()).collect();
    assert!(
        paths_b.contains(&"xdg-default-ignored.txt")
            && paths_b.iter().any(|p| p.starts_with(".agent-worktrees")),
        "expected both untracked entries under isolated empty HOME/XDG: {paths_b:?}"
    );

    // C. Completely unset HOME and XDG_CONFIG_HOME never fall back via getpwuid to host ~/.config/git/ignore.
    let env_unset = DiscoveryEnv {
        home: None,
        xdg_config_home: None,
        git_config_nosystem: true,
        ..Default::default()
    };
    let opened_c = open_fail_closed(&repo_dir, &env_unset, &OpenHooks::default()).unwrap();
    let (changes_c, _) = status_and_index_audit(&opened_c, false, None).unwrap();
    let paths_c: Vec<&str> = changes_c.iter().map(|c| c.path.as_str()).collect();
    assert!(
        paths_c.contains(&"xdg-default-ignored.txt")
            && paths_c.iter().any(|p| p.starts_with(".agent-worktrees")),
        "expected unset HOME/XDG not to fall back to host passwd home: {paths_c:?}"
    );

    // D. Explicit empty `core.excludesFile =` disables default XDG ignore fallback.
    let mut env_reset = env_with_xdg_ignore;
    env_reset.git_config_count = Some("1".to_string());
    env_reset.git_config_entries =
        vec![(Some("core.excludesFile".to_string()), Some(String::new()))];
    let opened_d = open_fail_closed(&repo_dir, &env_reset, &OpenHooks::default()).unwrap();
    let (changes_d, _) = status_and_index_audit(&opened_d, false, None).unwrap();
    let paths_d: Vec<&str> = changes_d.iter().map(|c| c.path.as_str()).collect();
    assert!(
        paths_d.contains(&"xdg-default-ignored.txt"),
        "expected empty core.excludesFile to disable XDG ignore fallback: {paths_d:?}"
    );
}

#[test]
fn xdg_git_config_supplies_branch_signature_identity() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    // Do NOT configure local user.name/user.email so identity resolves from XDG config.
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let xdg_home = tmp.path().join("fake-home");
    fs::create_dir_all(xdg_home.join(".config/git")).unwrap();
    fs::write(
        xdg_home.join(".config/git/config"),
        "[user]\n\tname = XDG User\n\temail = xdg@example.invalid\n",
    )
    .unwrap();
    let xdg_env = DiscoveryEnv {
        home: Some(xdg_home),
        git_config_nosystem: true,
        ..Default::default()
    };
    let xdg_open = open_fail_closed(&repo_dir, &xdg_env, &OpenHooks::default()).unwrap();
    let resolved = branch_signatures(
        &xdg_open,
        &xdg_env,
        "refs/heads/tasks",
        &SignatureEnv {
            fallback_unix_secs: 1_700_000_000,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resolved.author.name, "XDG User");
    assert_eq!(resolved.author.email, "xdg@example.invalid");
}

#[test]
fn upward_discovery_rejects_fifos_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env_minimal();
    let foreign_all = |_p: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };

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
    let r_head_safe_cfg = tmp.path().join("r-head-safe.gitconfig");
    fs::write(
        &r_head_safe_cfg,
        format!("[safe]\n\tdirectory = {}\n", r_head.display()),
    )
    .unwrap();
    let mut env_r_head_safe = clean_env_minimal();
    env_r_head_safe.git_config_global = Some(r_head_safe_cfg);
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
fn hasconfig_remote_url_prescans_across_scopes_and_ordering() {
    let tmp = TempDir::new().unwrap();

    // 1. `[includeIf "hasconfig:remote.*.url:..."]` in global config matching a local
    //    `.git/config` remote URL, plus `[includeIf "hasconfig:..."]` placed BEFORE
    //    `[remote "origin"]` in `.git/config`, plus `config.worktree` referencing the
    //    local remote URL, plus global config matching a remote URL from `config.worktree`
    //    and from a non-`hasconfig` (`gitdir:`) include.
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);

    let from_global = tmp.path().join("from-global.cfg");
    fs::write(&from_global, "[tasktool]\n\tfromGlobal = yes\n").unwrap();

    let from_system = tmp.path().join("from-system.cfg");
    fs::write(&from_system, "[tasktool]\n\tfromSystem = yes\n").unwrap();

    let from_local_before = tmp.path().join("from-local-before.cfg");
    fs::write(&from_local_before, "[tasktool]\n\tfromLocalBefore = yes\n").unwrap();

    let from_worktree = tmp.path().join("from-worktree.cfg");
    fs::write(&from_worktree, "[tasktool]\n\tfromWorktree = yes\n").unwrap();

    let from_wt_remote = tmp.path().join("from-wt-remote.cfg");
    fs::write(&from_wt_remote, "[tasktool]\n\tfromWtRemote = yes\n").unwrap();

    let uncond_inc = tmp.path().join("uncond-remote.cfg");
    fs::write(
        &uncond_inc,
        "[remote \"uncond\"]\n\turl = https://uncond.example.com/org/repo.git\n",
    )
    .unwrap();

    let from_uncond_inc = tmp.path().join("from-uncond-inc.cfg");
    fs::write(&from_uncond_inc, "[tasktool]\n\tfromUncondInc = yes\n").unwrap();

    let gitdir_inc = tmp.path().join("gitdir-remote.cfg");
    fs::write(
        &gitdir_inc,
        "[remote \"inc\"]\n\turl = https://inc.example.com/org/repo.git\n",
    )
    .unwrap();

    let from_gitdir_inc = tmp.path().join("from-gitdir-inc.cfg");
    fs::write(&from_gitdir_inc, "[tasktool]\n\tfromGitdirInc = yes\n").unwrap();

    let from_cmd_remote = tmp.path().join("from-cmd-remote.cfg");
    fs::write(&from_cmd_remote, "[tasktool]\n\tfromCmdRemote = yes\n").unwrap();

    // Chained hasconfig remote: a file included via hasconfig defines a remote URL;
    // a second hasconfig matching that chained URL must NOT trigger.
    let defines_chained = tmp.path().join("defines-chained.cfg");
    fs::write(
        &defines_chained,
        "[remote \"chained\"]\n\turl = https://chained.example.com/org/repo.git\n",
    )
    .unwrap();
    let from_chained = tmp.path().join("from-chained.cfg");
    fs::write(&from_chained, "[tasktool]\n\tfromChained = yes\n").unwrap();

    let system_cfg = tmp.path().join("system.cfg");
    fs::write(
        &system_cfg,
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://local.example.com/**\"]\n\tpath = {}\n",
            from_system.display(),
        ),
    )
    .unwrap();

    let global_cfg = tmp.path().join("global.cfg");
    fs::write(
        &global_cfg,
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://local.example.com/**\"]\n\tpath = {from_global}\n\
             [includeIf \"hasconfig:remote.*.url:https://wt.example.com/**\"]\n\tpath = {from_wt_remote}\n\
             [includeIf \"hasconfig:remote.*.url:https://uncond.example.com/**\"]\n\tpath = {from_uncond_inc}\n\
             [includeIf \"hasconfig:remote.*.url:https://inc.example.com/**\"]\n\tpath = {from_gitdir_inc}\n\
             [includeIf \"hasconfig:remote.*.url:https://cmd.example.com/**\"]\n\tpath = {from_cmd_remote}\n\
             [includeIf \"hasconfig:remote.*.url:https://local.example.com/**\"]\n\tpath = {defines_chained}\n\
             [includeIf \"hasconfig:remote.*.url:https://chained.example.com/**\"]\n\tpath = {from_chained}\n\
             [includeIf \"gitdir:{repo_git}/**\"]\n\tpath = {gitdir_inc}\n",
            from_global = from_global.display(),
            from_wt_remote = from_wt_remote.display(),
            from_uncond_inc = from_uncond_inc.display(),
            from_gitdir_inc = from_gitdir_inc.display(),
            from_cmd_remote = from_cmd_remote.display(),
            defines_chained = defines_chained.display(),
            from_chained = from_chained.display(),
            repo_git = fs::canonicalize(repo.join(".git")).unwrap().display(),
            gitdir_inc = gitdir_inc.display(),
        ),
    )
    .unwrap();

    // Put `[includeIf "hasconfig:..."]` BEFORE `[remote "origin"]` in `.git/config`,
    // and include an unconditional `[include]` defining another remote URL.
    let base_local_cfg = fs::read_to_string(repo.join(".git/config")).unwrap();
    fs::write(
        repo.join(".git/config"),
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://local.example.com/**\"]\n\tpath = {from_local_before}\n\
             {base_local_cfg}\n\
             [extensions]\n\tworktreeConfig = true\n\
             [remote \"origin\"]\n\turl = https://local.example.com/org/repo.git\n\
             [include]\n\tpath = {uncond_inc}\n",
            from_local_before = from_local_before.display(),
            uncond_inc = uncond_inc.display(),
        ),
    )
    .unwrap();

    // `config.worktree` both defines its own remote URL AND has a `hasconfig:`
    // include referencing the local `.git/config` remote URL.
    fs::write(
        repo.join(".git/config.worktree"),
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://local.example.com/**\"]\n\tpath = {}\n\
             [remote \"wt\"]\n\turl = https://wt.example.com/org/repo.git\n",
            from_worktree.display(),
        ),
    )
    .unwrap();

    let mut env = env_with_counted(&[("remote.cmd.url", "https://cmd.example.com/org/repo.git")]);
    env.git_config_nosystem = false;
    env.git_config_system = Some(system_cfg);
    env.git_config_global = Some(global_cfg.clone());

    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let has_rec = |records: &[tasks::discovery::ConfigRecord], key: &str, val: &str| {
        records
            .iter()
            .any(|r| r.key == key && r.value.as_deref() == Some(val))
    };

    assert!(
        has_rec(&opened.effective_records, "tasktool.fromsystem", "yes"),
        "system hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromglobal", "yes"),
        "global hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromlocalbefore", "yes"),
        "local hasconfig include before [remote] should trigger"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromworktree", "yes"),
        "config.worktree hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromwtremote", "yes"),
        "global hasconfig include should trigger from config.worktree remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromuncondinc", "yes"),
        "global hasconfig include should trigger from unconditionally included remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromgitdirinc", "yes"),
        "global hasconfig include should trigger from gitdir-included remote.*.url"
    );
    assert!(
        has_rec(&opened.effective_records, "tasktool.fromcmdremote", "yes"),
        "global hasconfig include should trigger from command-scope remote.*.url"
    );
    assert!(
        !has_rec(&opened.effective_records, "tasktool.fromchained", "yes"),
        "remote.*.url inside a hasconfig-included file must NOT trigger another hasconfig include"
    );

    // Also verify `gix` config snapshot reflects the pre-scanned includes.
    let snap = opened.repo.config_snapshot();
    assert_eq!(snap.string("tasktool.fromglobal").unwrap().as_bstr(), "yes");
    assert_eq!(
        snap.string("tasktool.fromworktree").unwrap().as_bstr(),
        "yes"
    );

    // 2. Verify `prospective_worktree_config` and `evaluate_branch_config` seed
    //    `remote_urls` across system/global/local/command scopes.
    let prospective =
        prospective_worktree_config(&opened, &env, "future-wt", Some("refs/heads/main")).unwrap();
    assert!(
        has_rec(&prospective, "tasktool.fromglobal", "yes"),
        "prospective_worktree_config should trigger global hasconfig from local remote.*.url"
    );
    assert!(
        has_rec(&prospective, "tasktool.fromlocalbefore", "yes"),
        "prospective_worktree_config should trigger local hasconfig before [remote]"
    );
    assert!(
        has_rec(&prospective, "tasktool.fromcmdremote", "yes"),
        "prospective_worktree_config should trigger global hasconfig from command remote.*.url"
    );
    assert!(
        !has_rec(&prospective, "tasktool.fromchained", "yes"),
        "prospective_worktree_config must not chain hasconfig remote.*.url"
    );

    let branch_cfg = evaluate_branch_config(&opened, &env, "refs/heads/main").unwrap();
    assert!(
        has_rec(&branch_cfg, "tasktool.fromglobal", "yes"),
        "evaluate_branch_config should trigger global hasconfig from local remote.*.url"
    );
    assert!(
        has_rec(&branch_cfg, "tasktool.fromlocalbefore", "yes"),
        "evaluate_branch_config should trigger local hasconfig before [remote]"
    );
    assert!(
        has_rec(&branch_cfg, "tasktool.fromcmdremote", "yes"),
        "evaluate_branch_config should trigger global hasconfig from command remote.*.url"
    );
    assert!(
        !has_rec(&branch_cfg, "tasktool.fromchained", "yes"),
        "evaluate_branch_config must not chain hasconfig remote.*.url"
    );

    // 3. When `extensions.worktreeConfig` is NOT enabled, a `remote.*.url` in
    //    `config.worktree` must NOT participate in pre-scanning.
    let repo_no_wt = tmp.path().join("repo-no-wt");
    init_git_repo(&repo_no_wt, false);
    fs::write(
        repo_no_wt.join(".git/config.worktree"),
        "[remote \"wt\"]\n\turl = https://wt.example.com/org/repo.git\n",
    )
    .unwrap();
    let mut env_no_wt = clean_env_minimal();
    env_no_wt.git_config_global = Some(global_cfg);
    let opened_no_wt = open_fail_closed(&repo_no_wt, &env_no_wt, &OpenHooks::default()).unwrap();
    assert!(
        !has_rec(
            &opened_no_wt.effective_records,
            "tasktool.fromwtremote",
            "yes"
        ),
        "disabled config.worktree must not contribute remote.*.url to hasconfig pre-scan"
    );
}

#[test]
fn git_config_global_dev_null_isolates_global_config() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "DEMO");

    // Place a real ~/.gitconfig in HOME so we verify /dev/null isolates it rather than falling back.
    fs::write(
        home.join(".gitconfig"),
        "[tasks-test]\n\tleaked = from-home\n",
    )
    .unwrap();

    for dev_null in ["/dev/null", "//dev/./null"] {
        let env = DiscoveryEnv {
            home: Some(home.clone()),
            git_config_nosystem: true,
            git_config_global: Some(PathBuf::from(dev_null)),
            ..Default::default()
        };
        let records = load_system_and_global_records(&env).unwrap();
        assert!(
            records.is_empty(),
            "expected empty global records for GIT_CONFIG_GLOBAL={dev_null}, got: {records:?}"
        );
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(
            !opened
                .effective_records
                .iter()
                .any(|r| r.key == "tasks-test.leaked"),
            "HOME/.gitconfig leaked despite GIT_CONFIG_GLOBAL={dev_null}"
        );
        assert!(
            opened
                .repo
                .config_snapshot()
                .string("tasks-test.leaked")
                .is_none(),
            "gix config snapshot leaked HOME/.gitconfig despite GIT_CONFIG_GLOBAL={dev_null}"
        );
    }

    // Real binary succeeds with GIT_CONFIG_GLOBAL=/dev/null.
    let out = tasks_cmd(&repo_dir, &home)
        .args(["list"])
        .output()
        .expect("run tasks list with GIT_CONFIG_GLOBAL=/dev/null");
    assert_eq!(
        out.status.code(),
        Some(0),
        "tasks list failed with GIT_CONFIG_GLOBAL=/dev/null: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Explicit [include] path = /dev/null inside repo .git/config is still rejected.
    let cfg_path = repo_dir.join(".git/config");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str("\n[include]\n\tpath = /dev/null\n");
    fs::write(&cfg_path, cfg).unwrap();
    let env = DiscoveryEnv {
        home: Some(home),
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..Default::default()
    };
    let err = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected repo [include] /dev/null to remain rejected, got: {err}"
    );
}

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
    let gcfg = tmp.path().join("global.gitconfig");
    fs::write(
        &gcfg,
        format!("[safe]\n\tdirectory = {}\n", foreign_wd.display()),
    )
    .unwrap();
    let mut env_safe = clean_env_minimal();
    env_safe.git_config_global = Some(gcfg.clone());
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
    assert!(
        open_fail_closed(&bare, &clean_env_minimal(), &OpenHooks::default()).is_err(),
        "nonexistent core.worktree must fail closed"
    );

    let file_wd = tmp.path().join("file-not-a-dir");
    fs::write(&file_wd, "not a directory\n").unwrap();
    run_git(
        &bare,
        &["config", "core.worktree", file_wd.to_str().unwrap()],
    );
    assert!(
        open_fail_closed(&bare, &clean_env_minimal(), &OpenHooks::default()).is_err(),
        "regular-file core.worktree must fail closed"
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
    fs::write(&oversized, vec![b'x'; (64 << 10) + 128]).unwrap();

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
    let foreign_all = |_p: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };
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
    let gcfg = tmp.path().join("safe.gitconfig");
    fs::write(
        &gcfg,
        format!(
            "[safe]\n\tdirectory = {}\n\tdirectory = {}\n",
            allowed_dir.display(),
            real_git.display()
        ),
    )
    .unwrap();
    let mut env_safe = clean_env_minimal();
    env_safe.git_config_global = Some(gcfg);
    let opened = open_fail_closed(&allowed_dir, &env_safe, &foreign_hooks).unwrap();
    assert_eq!(
        opened.work_dir,
        Some(fs::canonicalize(&allowed_dir).unwrap())
    );
}

#[test]
fn dot_git_file_validates_ownership_before_reading_target() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    let foreign_all = |_p: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };

    let missing_target = tmp.path().join("does-not-exist.git");
    let plain_file = tmp.path().join("plain-target.txt");
    fs::write(&plain_file, "not a directory\n").unwrap();
    let fifo_target = tmp.path().join("target.fifo");
    make_fifo(&fifo_target);

    let fifo_head_git = tmp.path().join("fifo-head.git");
    init_git_repo(&fifo_head_git, true);
    fs::remove_file(fifo_head_git.join("HEAD")).unwrap();
    make_fifo(&fifo_head_git.join("HEAD"));

    let oversized_head_git = tmp.path().join("oversized-head.git");
    init_git_repo(&oversized_head_git, true);
    fs::write(
        oversized_head_git.join("HEAD"),
        vec![b'x'; (64 << 10) + 128],
    )
    .unwrap();

    let invalid_head_git = tmp.path().join("invalid-head.git");
    init_git_repo(&invalid_head_git, true);
    fs::write(invalid_head_git.join("HEAD"), "not a valid head\n").unwrap();

    let empty_dir_target = tmp.path().join("empty-target-dir");
    fs::create_dir_all(&empty_dir_target).unwrap();

    let real_git = tmp.path().join("real.git");
    init_git_repo(&real_git, true);

    // 1. Foreign-owned directory (`cur`) with regular `.git` file: every variant must fail
    //    with the ownership error without surfacing `.git` size/syntax/permission or target errors.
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
            "oversized" => fs::write(&dot_git, vec![b'x'; (64 << 10) + 128]).unwrap(),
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

    // 2. Owned `cur` directory with foreign-owned regular `.git` file:
    //    rejected before reading oversized `.git` content.
    let owned_dir_foreign_gitfile = tmp.path().join("owned-dir-foreign-gitfile");
    fs::create_dir_all(&owned_dir_foreign_gitfile).unwrap();
    fs::write(
        owned_dir_foreign_gitfile.join(".git"),
        vec![b'x'; (64 << 10) + 128],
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

    // 3. Owned `cur` and owned regular `.git` file pointing to a foreign-owned `target_dir`:
    //    rejected before inspecting target type or reading HEAD/commondir/gitdir.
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

    // 4. Owned `cur`, owned `.git`, and owned `target_dir` whose `commondir` points to a
    //    foreign-owned directory (even without `objects`/`refs`): rejected before statting them.
    let foreign_common = tmp.path().join("foreign-common-empty");
    fs::create_dir_all(&foreign_common).unwrap();
    let foreign_common_canon = fs::canonicalize(&foreign_common).unwrap();
    let owned_admin = tmp.path().join("owned-admin.git");
    fs::create_dir_all(&owned_admin).unwrap();
    fs::write(owned_admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        owned_admin.join("commondir"),
        format!("{}\n", foreign_common.display()),
    )
    .unwrap();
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

    // 5. Foreign-owned regular `.git` file succeeds when both checkout and target are allowed
    //    by protected `safe.directory`, and rejects unallowed target before reading target HEAD.
    let allowed_dir = tmp.path().join("safe-gitfile-checkout");
    fs::create_dir_all(&allowed_dir).unwrap();
    fs::write(
        allowed_dir.join(".git"),
        format!("gitdir: {}\n", real_git.display()),
    )
    .unwrap();
    let gcfg_both = tmp.path().join("safe-both.gitconfig");
    fs::write(
        &gcfg_both,
        format!(
            "[safe]\n\tdirectory = {}\n\tdirectory = {}\n",
            allowed_dir.display(),
            real_git.display()
        ),
    )
    .unwrap();
    let mut env_safe_both = clean_env_minimal();
    env_safe_both.git_config_global = Some(gcfg_both);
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
    let gcfg_wd_only = tmp.path().join("safe-wd-only.gitconfig");
    fs::write(
        &gcfg_wd_only,
        format!("[safe]\n\tdirectory = {}\n", allowed_wd_only.display()),
    )
    .unwrap();
    let mut env_wd_only = clean_env_minimal();
    env_wd_only.git_config_global = Some(gcfg_wd_only);
    let err = open_fail_closed(&allowed_wd_only, &env_wd_only, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "unallowed foreign gitdir target must fail ownership before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn dot_git_dir_validates_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    let foreign_all = |_p: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };

    // Nest inside a valid outer git repo to ensure an unowned empty `.git/` fails closed
    // on ownership instead of probing `HEAD` and ascending into the outer repository.
    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let symlink_head_target = tmp.path().join("head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    // 1. Foreign-owned directory (`cur`) with regular `.git/` directory: every variant must
    //    fail with the ownership error before opening HEAD, commondir, or gitdir.
    for name in [
        "oversized-head",
        "invalid-head",
        "unreadable-head",
        "missing-head",
        "fifo-head",
        "symlink-head",
        "fifo-commondir",
        "valid-repo",
    ] {
        let dir = outer.join(format!("attacker-gitdir-{name}"));
        if name == "missing-head" {
            fs::create_dir_all(dir.join(".git")).unwrap();
        } else {
            init_git_repo(&dir, false);
        }
        let head = dir.join(".git/HEAD");
        match name {
            "oversized-head" => fs::write(&head, vec![b'x'; (64 << 10) + 128]).unwrap(),
            "invalid-head" => fs::write(&head, "not a valid head\n").unwrap(),
            "unreadable-head" => {
                perms.set_mode(&head, 0o000, 0o600);
            }
            "missing-head" => {}
            "fifo-head" => {
                fs::remove_file(&head).unwrap();
                make_fifo(&head);
            }
            "symlink-head" => {
                fs::remove_file(&head).unwrap();
                std::os::unix::fs::symlink(&symlink_head_target, &head).unwrap();
            }
            "fifo-commondir" => {
                make_fifo(&dir.join(".git/commondir"));
            }
            "valid-repo" => {}
            _ => unreachable!(),
        }

        let err = open_fail_closed(&dir, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "case {name}: expected ownership rejection before reading .git/ metadata, got: {err}"
        );

        // 2. Starting directly inside the foreign-owned `.git/` directory must also fail
        //    with ownership rejection before reading HEAD/commondir/gitdir.
        let err_inside = open_fail_closed(&dir.join(".git"), &env, &foreign_hooks).unwrap_err();
        assert!(
            err_inside.contains("not owned by current user"),
            "case {name} (inside .git): expected ownership rejection before reading metadata, got: {err_inside}"
        );
    }

    // 3. Owned `cur` directory with foreign-owned `.git/` directory:
    //    rejected before reading oversized `.git/HEAD`.
    let owned_dir_foreign_git = tmp.path().join("owned-dir-foreign-dotgit");
    init_git_repo(&owned_dir_foreign_git, false);
    fs::write(
        owned_dir_foreign_git.join(".git/HEAD"),
        vec![b'x'; (64 << 10) + 128],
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

    // 4. Owned `cur` and owned `.git/` directory whose `commondir` points to a foreign-owned
    //    directory (even without `objects`/`refs`): rejected before statting them.
    let foreign_common = tmp.path().join("foreign-dotgit-common-empty");
    fs::create_dir_all(&foreign_common).unwrap();
    let foreign_common_canon = fs::canonicalize(&foreign_common).unwrap();
    let owned_dotgit_foreign_common = tmp.path().join("owned-dotgit-foreign-common");
    fs::create_dir_all(owned_dotgit_foreign_common.join(".git")).unwrap();
    fs::write(
        owned_dotgit_foreign_common.join(".git/HEAD"),
        "ref: refs/heads/main\n",
    )
    .unwrap();
    fs::write(
        owned_dotgit_foreign_common.join(".git/commondir"),
        format!("{}\n", foreign_common.display()),
    )
    .unwrap();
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

    // 5. Foreign-owned `.git/` directory succeeds when allowed by protected `safe.directory`
    //    (both from the worktree root and from inside `.git/`).
    let allowed_dir = tmp.path().join("safe-gitdir-checkout");
    init_git_repo(&allowed_dir, false);
    let gcfg = tmp.path().join("safe-gitdir.gitconfig");
    fs::write(
        &gcfg,
        format!("[safe]\n\tdirectory = {}\n", allowed_dir.display()),
    )
    .unwrap();
    let mut env_safe = clean_env_minimal();
    env_safe.git_config_global = Some(gcfg);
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

    // 6. `.git` symlink pointing to an unallowed foreign gitdir with oversized HEAD when only
    //    `cur` is in `safe.directory` must fail ownership before reading target HEAD.
    let unallowed_target = tmp.path().join("unallowed-target.git");
    init_git_repo(&unallowed_target, true);
    fs::write(unallowed_target.join("HEAD"), vec![b'x'; (64 << 10) + 128]).unwrap();
    let symlink_checkout = tmp.path().join("safe-cur-unallowed-symlink-dir");
    fs::create_dir_all(&symlink_checkout).unwrap();
    std::os::unix::fs::symlink(&unallowed_target, symlink_checkout.join(".git")).unwrap();
    let gcfg_sym = tmp.path().join("safe-sym-cur-only.gitconfig");
    fs::write(
        &gcfg_sym,
        format!("[safe]\n\tdirectory = {}\n", symlink_checkout.display()),
    )
    .unwrap();
    let mut env_sym = clean_env_minimal();
    env_sym.git_config_global = Some(gcfg_sym);
    let err = open_fail_closed(&symlink_checkout, &env_sym, &foreign_hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "unallowed symlinked .git dir target must fail ownership before reading oversized HEAD, got: {err}"
    );
}

#[test]
fn bare_candidate_validates_ownership_before_reading_metadata() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let env = clean_env_minimal();

    let foreign_all = |_p: &Path| Ok(false);
    let foreign_hooks = OpenHooks {
        owner_check: Some(&foreign_all),
        before_open: None,
    };

    // Nest candidates inside a valid outer repository to ensure unowned bare candidates fail
    // closed on ownership instead of reading HEAD/commondir and ascending into the outer repo.
    let outer = tmp.path().join("outer");
    init_git_repo(&outer, false);

    let real_common = tmp.path().join("real-common.git");
    init_git_repo(&real_common, true);

    let symlink_head_target = tmp.path().join("bare-head-target.txt");
    fs::write(&symlink_head_target, "ref: refs/heads/main\n").unwrap();

    // 1. Foreign-owned bare repository (`objects/` + `refs/` + `HEAD`): every variant must fail
    //    with the ownership error before reading HEAD, commondir, or gitdir.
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
            "oversized-head" => fs::write(&head, vec![b'x'; (64 << 10) + 128]).unwrap(),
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

    // 2. Foreign-owned non-`.git` worktree admin directory (`HEAD` + `commondir`, no `objects`/`refs`):
    //    every variant must fail with the ownership error before reading HEAD, commondir, or gitdir.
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
            "oversized-head" => fs::write(&head, vec![b'x'; (64 << 10) + 128]).unwrap(),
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
            "fifo-commondir" => {}
            "fifo-gitdir" => make_fifo(&admin.join("gitdir")),
            "valid-admin" => {}
            _ => unreachable!(),
        }

        let err = open_fail_closed(&admin, &env, &foreign_hooks).unwrap_err();
        assert!(
            err.contains("not owned by current user"),
            "worktree admin case {name}: expected ownership rejection before reading metadata, got: {err}"
        );
    }

    // 3. Foreign-owned symlink pointing to an owned bare repository with oversized HEAD:
    //    must reject on symlink ownership before reading target HEAD.
    let owned_oversized_bare = tmp.path().join("owned-oversized-bare.git");
    init_git_repo(&owned_oversized_bare, true);
    fs::write(
        owned_oversized_bare.join("HEAD"),
        vec![b'x'; (64 << 10) + 128],
    )
    .unwrap();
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

    // 4. Owned non-`.git` worktree admin directory whose `commondir` points to unowned targets
    //    (empty dir, foreign symlink to owned repo, owned symlink to foreign empty dir, or
    //    dangling foreign symlink): rejected before statting `common_dir/{objects,refs}`.
    let foreign_common_empty = tmp.path().join("bare-foreign-common-empty");
    fs::create_dir_all(&foreign_common_empty).unwrap();
    let foreign_common_empty_canon = fs::canonicalize(&foreign_common_empty).unwrap();

    let admin_foreign_common = outer.join("owned-admin-foreign-common");
    fs::create_dir_all(&admin_foreign_common).unwrap();
    fs::write(admin_foreign_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        admin_foreign_common.join("commondir"),
        format!("{}\n", foreign_common_empty.display()),
    )
    .unwrap();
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

    let foreign_common_symlink = tmp.path().join("foreign-common-symlink");
    std::os::unix::fs::symlink(&real_common, &foreign_common_symlink).unwrap();
    let foreign_common_symlink_canon = fs::canonicalize(tmp.path())
        .unwrap()
        .join("foreign-common-symlink");
    let admin_foreign_common_link = outer.join("owned-admin-foreign-common-symlink");
    fs::create_dir_all(&admin_foreign_common_link).unwrap();
    fs::write(
        admin_foreign_common_link.join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .unwrap();
    fs::write(
        admin_foreign_common_link.join("commondir"),
        format!("{}\n", foreign_common_symlink.display()),
    )
    .unwrap();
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

    let owned_link_to_foreign_common = tmp.path().join("owned-link-to-foreign-common");
    std::os::unix::fs::symlink(&foreign_common_empty, &owned_link_to_foreign_common).unwrap();
    let admin_owned_link_foreign_common = outer.join("owned-admin-owned-link-foreign-common");
    fs::create_dir_all(&admin_owned_link_foreign_common).unwrap();
    fs::write(
        admin_owned_link_foreign_common.join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .unwrap();
    fs::write(
        admin_owned_link_foreign_common.join("commondir"),
        format!("{}\n", owned_link_to_foreign_common.display()),
    )
    .unwrap();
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
    fs::create_dir_all(&admin_dangling_common).unwrap();
    fs::write(admin_dangling_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        admin_dangling_common.join("commondir"),
        format!("{}\n", foreign_dangling_common.display()),
    )
    .unwrap();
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

    // 5. Foreign-owned bare repository and foreign-owned commondir succeed when allowed by
    //    protected `safe.directory`, and safe-listed bare repos still reject FIFO/oversized HEAD.
    let safe_bare = tmp.path().join("safe-bare.git");
    init_git_repo(&safe_bare, true);
    let safe_bare_fifo = tmp.path().join("safe-bare-fifo.git");
    init_git_repo(&safe_bare_fifo, true);
    fs::remove_file(safe_bare_fifo.join("HEAD")).unwrap();
    make_fifo(&safe_bare_fifo.join("HEAD"));
    let safe_bare_oversized = tmp.path().join("safe-bare-oversized.git");
    init_git_repo(&safe_bare_oversized, true);
    fs::write(
        safe_bare_oversized.join("HEAD"),
        vec![b'x'; (64 << 10) + 128],
    )
    .unwrap();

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

    let safe_cfg = tmp.path().join("safe-bare.gitconfig");
    fs::write(
        &safe_cfg,
        format!(
            "[safe]\n\tdirectory = {}\n\tdirectory = {}\n\tdirectory = {}\n\tdirectory = {}\n",
            safe_bare.display(),
            safe_bare_fifo.display(),
            safe_bare_oversized.display(),
            safe_common_host.display(),
        ),
    )
    .unwrap();
    let mut env_safe = clean_env_minimal();
    env_safe.git_config_global = Some(safe_cfg);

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

    // 6. Unowned non-repo ancestor directory (with or without a non-repo `HEAD` entry, and
    //    without `objects`/`refs` or `commondir`) must not trigger false ownership rejections
    //    or block upward discovery from finding an enclosing owned repository.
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

#[test]
fn git_config_nosystem_env_parsed_case_insensitively() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "DEMO");

    // Malformed system config causes `tasks` to fail whenever system config is loaded.
    let bad_sys_cfg = tmp.path().join("bad-system.gitconfig");
    fs::write(&bad_sys_cfg, "[broken-system-config\n").unwrap();

    for truthy in ["1", "true", "TRUE", "True", "yes", "YES", "on", "ON"] {
        let out = tasks_cmd(&repo_dir, &home)
            .env("GIT_CONFIG_SYSTEM", &bad_sys_cfg)
            .env("GIT_CONFIG_NOSYSTEM", truthy)
            .args(["list"])
            .output()
            .expect("run tasks list with truthy GIT_CONFIG_NOSYSTEM");
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected GIT_CONFIG_NOSYSTEM={truthy:?} to skip system config, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for falsy in ["0", "false", "FALSE", "no", "NO", "off", "OFF", ""] {
        let out = tasks_cmd(&repo_dir, &home)
            .env("GIT_CONFIG_SYSTEM", &bad_sys_cfg)
            .env("GIT_CONFIG_NOSYSTEM", falsy)
            .args(["list"])
            .output()
            .expect("run tasks list with falsy GIT_CONFIG_NOSYSTEM");
        assert_ne!(
            out.status.code(),
            Some(0),
            "expected GIT_CONFIG_NOSYSTEM={falsy:?} to load (and fail on) broken system config"
        );
    }
}
