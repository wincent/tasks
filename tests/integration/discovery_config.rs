use std::fs;
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    clean_env_minimal, commit_files, env_with_counted, init_git_repo, init_tasks_repo, run_git,
    tasks_cmd,
};
use gix::bstr::ByteSlice;
use tasks::discovery::{
    ConfigRecord, DiscoveryEnv, OpenHooks, load_system_and_global_records, open_fail_closed,
    prospective_worktree_config,
};
use tasks::inspect::{STATUS_IGNORED, STATUS_WT_NEW, status_and_index_audit};
use tasks::transactions::{SignatureEnv, branch_signatures, evaluate_branch_config};
use tempfile::TempDir;

struct HasconfigPrescanFixture {
    _tmp: TempDir,
    repo: PathBuf,
    env: DiscoveryEnv,
}

fn has_config_record(records: &[ConfigRecord], key: &str, val: &str) -> bool {
    records
        .iter()
        .any(|r| r.key == key && r.value.as_deref() == Some(val))
}

fn setup_hasconfig_prescan_fixture() -> HasconfigPrescanFixture {
    let tmp = TempDir::new().unwrap();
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
    env.git_config_global = Some(global_cfg);

    HasconfigPrescanFixture {
        _tmp: tmp,
        repo,
        env,
    }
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
fn hasconfig_remote_url_prescans_across_scopes_and_ordering() {
    let fx = setup_hasconfig_prescan_fixture();
    let opened = open_fail_closed(&fx.repo, &fx.env, &OpenHooks::default()).unwrap();

    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromsystem", "yes"),
        "system hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromglobal", "yes"),
        "global hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromlocalbefore", "yes"),
        "local hasconfig include before [remote] should trigger"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromworktree", "yes"),
        "config.worktree hasconfig include should trigger from local remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromwtremote", "yes"),
        "global hasconfig include should trigger from config.worktree remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromuncondinc", "yes"),
        "global hasconfig include should trigger from unconditionally included remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromgitdirinc", "yes"),
        "global hasconfig include should trigger from gitdir-included remote.*.url"
    );
    assert!(
        has_config_record(&opened.effective_records, "tasktool.fromcmdremote", "yes"),
        "global hasconfig include should trigger from command-scope remote.*.url"
    );
    assert!(
        !has_config_record(&opened.effective_records, "tasktool.fromchained", "yes"),
        "remote.*.url inside a hasconfig-included file must NOT trigger another hasconfig include"
    );

    // Also verify `gix` config snapshot reflects the pre-scanned includes.
    let snap = opened.repo.config_snapshot();
    assert_eq!(snap.string("tasktool.fromglobal").unwrap().as_bstr(), "yes");
    assert_eq!(
        snap.string("tasktool.fromworktree").unwrap().as_bstr(),
        "yes"
    );
}

#[test]
fn hasconfig_remote_url_prescans_for_prospective_and_branch_config() {
    let fx = setup_hasconfig_prescan_fixture();
    let opened = open_fail_closed(&fx.repo, &fx.env, &OpenHooks::default()).unwrap();

    let prospective =
        prospective_worktree_config(&opened, &fx.env, "future-wt", Some("refs/heads/main"))
            .unwrap();
    assert!(
        has_config_record(&prospective, "tasktool.fromglobal", "yes"),
        "prospective_worktree_config should trigger global hasconfig from local remote.*.url"
    );
    assert!(
        has_config_record(&prospective, "tasktool.fromlocalbefore", "yes"),
        "prospective_worktree_config should trigger local hasconfig before [remote]"
    );
    assert!(
        has_config_record(&prospective, "tasktool.fromcmdremote", "yes"),
        "prospective_worktree_config should trigger global hasconfig from command remote.*.url"
    );
    assert!(
        !has_config_record(&prospective, "tasktool.fromchained", "yes"),
        "prospective_worktree_config must not chain hasconfig remote.*.url"
    );

    let branch_cfg = evaluate_branch_config(&opened, &fx.env, "refs/heads/main").unwrap();
    assert!(
        has_config_record(&branch_cfg, "tasktool.fromglobal", "yes"),
        "evaluate_branch_config should trigger global hasconfig from local remote.*.url"
    );
    assert!(
        has_config_record(&branch_cfg, "tasktool.fromlocalbefore", "yes"),
        "evaluate_branch_config should trigger local hasconfig before [remote]"
    );
    assert!(
        has_config_record(&branch_cfg, "tasktool.fromcmdremote", "yes"),
        "evaluate_branch_config should trigger global hasconfig from command remote.*.url"
    );
    assert!(
        !has_config_record(&branch_cfg, "tasktool.fromchained", "yes"),
        "evaluate_branch_config must not chain hasconfig remote.*.url"
    );
}

#[test]
fn hasconfig_remote_url_ignores_worktree_config_when_extension_disabled() {
    let tmp = TempDir::new().unwrap();
    let from_wt_remote = tmp.path().join("from-wt-remote.cfg");
    fs::write(&from_wt_remote, "[tasktool]\n\tfromWtRemote = yes\n").unwrap();
    let global_cfg = tmp.path().join("global.cfg");
    fs::write(
        &global_cfg,
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://wt.example.com/**\"]\n\tpath = {}\n",
            from_wt_remote.display()
        ),
    )
    .unwrap();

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
        !has_config_record(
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

#[test]
fn git_config_nosystem_env_parsed_case_insensitively() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "DEMO");

    // Malformed system config causes `tasks` to fail whenever system config is loaded.
    // Exhaustive boolean variants are covered by `parse_git_config_nosystem_is_case_insensitive`
    // in `src/discovery.rs`; these two subprocess probes verify process-env wiring end-to-end.
    let bad_sys_cfg = tmp.path().join("bad-system.gitconfig");
    fs::write(&bad_sys_cfg, "[broken-system-config\n").unwrap();

    let out_truthy = tasks_cmd(&repo_dir, &home)
        .env("GIT_CONFIG_SYSTEM", &bad_sys_cfg)
        .env("GIT_CONFIG_NOSYSTEM", "TRUE")
        .args(["list"])
        .output()
        .expect("run tasks list with truthy GIT_CONFIG_NOSYSTEM");
    assert_eq!(
        out_truthy.status.code(),
        Some(0),
        "expected GIT_CONFIG_NOSYSTEM=\"TRUE\" to skip system config, stderr: {}",
        String::from_utf8_lossy(&out_truthy.stderr)
    );

    let out_falsy = tasks_cmd(&repo_dir, &home)
        .env("GIT_CONFIG_SYSTEM", &bad_sys_cfg)
        .env("GIT_CONFIG_NOSYSTEM", "FALSE")
        .args(["list"])
        .output()
        .expect("run tasks list with falsy GIT_CONFIG_NOSYSTEM");
    assert_ne!(
        out_falsy.status.code(),
        Some(0),
        "expected GIT_CONFIG_NOSYSTEM=\"FALSE\" to load (and fail on) broken system config"
    );
}
