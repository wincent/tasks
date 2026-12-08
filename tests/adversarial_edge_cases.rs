#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod common;
mod fixtures;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use common::make_fifo;
use fixtures::{clean_env_minimal as clean_env, run_git};

use gix::bstr::ByteSlice;
use gix::index::entry::Flags;
use tasks::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use tasks::inspect::{STATUS_IGNORED, STATUS_WT_NEW, status_and_index_audit};
use tasks::sparse_merge::{SparseMergeError, merge_clean_into_index, sparse_checkout_trees};
use tasks::worktrees::{
    ActorSignature, add_attached_worktree, add_detached_worktree_with_committer, list_worktrees,
};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Test helpers (using real `git` CLI to build fixtures so `gix` is tested
// against ground-truth Git repositories, plus tree snapshots to prove
// read-only admission and zero ODB mutation/freshening).
// ---------------------------------------------------------------------------

fn env_with_counted(pairs: &[(&str, &str)]) -> DiscoveryEnv {
    let mut env = clean_env();
    env.git_config_count = Some(pairs.len().to_string());
    env.git_config_entries = pairs
        .iter()
        .map(|(k, v)| (Some((*k).to_string()), Some((*v).to_string())))
        .collect();
    env
}

fn init_repo(dir: &Path, bare: bool) {
    fs::create_dir_all(dir).unwrap();
    if bare {
        run_git(dir, &["init", "--bare", "-b", "main"]);
    } else {
        run_git(dir, &["init", "-b", "main"]);
    }
}

fn commit_tree_plumbing(
    dir: &Path,
    parent: Option<gix::ObjectId>,
    files: &[(&str, &str)],
    msg: &str,
) -> gix::ObjectId {
    let repo = gix::open(dir).unwrap();
    let base_tree = match parent {
        Some(p) => repo.find_commit(p).unwrap().tree_id().unwrap().detach(),
        None => gix::ObjectId::empty_tree(repo.object_hash()),
    };
    let mut editor = repo.edit_tree(base_tree).unwrap();
    for (rel, content) in files {
        let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
        editor
            .upsert(*rel, gix::objs::tree::EntryKind::Blob, blob_id)
            .unwrap();
    }
    let tree_id = editor.write().unwrap().detach();
    let parents: Vec<gix::ObjectId> = parent.into_iter().collect();
    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "test@example.invalid".into(),
        time: gix::date::Time::new(1700000000, 0),
    };
    let commit = gix::objs::Commit {
        tree: tree_id,
        parents: parents.into(),
        author: sig.clone(),
        committer: sig,
        encoding: None,
        message: msg.into(),
        extra_headers: Vec::new(),
    };
    repo.write_object(commit).unwrap().detach()
}

fn commit_files(dir: &Path, files: &[(&str, &str)], msg: &str) -> gix::ObjectId {
    for (rel, content) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "--allow-empty", "-m", msg]);
    let hex = run_git(dir, &["rev-parse", "HEAD"]);
    gix::ObjectId::from_hex(hex.trim().as_bytes()).unwrap()
}

/// Snapshot of path -> (file_type_tag, size, mtime_sec, mtime_nsec, content_or_link)
/// for proving zero mutations and zero object freshening on refused operations.
#[derive(Debug, PartialEq, Eq)]
struct EntryMeta {
    kind: u8,
    size: u64,
    mtime_s: i64,
    mtime_ns: i64,
    bytes: Vec<u8>,
}

fn snapshot_tree(roots: &[&Path]) -> BTreeMap<PathBuf, EntryMeta> {
    let mut map = BTreeMap::new();
    for root in roots {
        walk_snapshot(root, root, &mut map);
    }
    map
}

fn walk_snapshot(root: &Path, cur: &Path, map: &mut BTreeMap<PathBuf, EntryMeta>) {
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let meta = fs::symlink_metadata(&p).unwrap();
        let rel = p.strip_prefix(root).unwrap().to_path_buf();
        let ft = meta.file_type();
        if ft.is_dir() {
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 1,
                    size: 0,
                    mtime_s: 0,
                    mtime_ns: 0,
                    bytes: Vec::new(),
                },
            );
            walk_snapshot(root, &p, map);
        } else if ft.is_symlink() {
            let link = fs::read_link(&p).unwrap();
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 2,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes: link.to_string_lossy().as_bytes().to_vec(),
                },
            );
        } else if ft.is_file() {
            let bytes = fs::read(&p).unwrap();
            let _ = rel;
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 3,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes,
                },
            );
        }
    }
}

fn open_default(path: &Path) -> OpenedRepository {
    open_fail_closed(path, &clean_env(), &OpenHooks::default()).unwrap()
}

// ===========================================================================
// SLICE 1 TESTS: Fail-closed discovery, ownership, safe.bareRepository,
// GIT_CONFIG_PARAMETERS/COUNT, includes, format safety, swap race.
// ===========================================================================

#[test]
fn test_protected_bare_repository_discovery_matrix() {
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
                init_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                p
            }
            "nested-bare" => {
                let outer = base.join("outer");
                init_repo(&outer, false);
                let p = outer.join("nested/bare");
                init_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                p
            }
            "misleading-core-bare" => {
                let p = base.join("repository");
                init_repo(&p, true);
                run_git(&p, &["config", "safe.bareRepository", "all"]);
                run_git(&p, &["config", "core.bare", "false"]);
                p
            }
            "ordinary" => {
                let p = base.join("repository");
                init_repo(&p, false);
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
                init_repo(&gd, true);
                if mode == "container" { container } else { gd }
            }
            "linked" | "linked-admin" => {
                let p = base.join("repository");
                init_repo(&p, false);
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
                init_repo(&p, true);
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
fn test_protected_bare_repository_precedence_and_redaction() {
    let tmp = TempDir::new().unwrap();
    let bare = tmp.path().join("bare.git");
    init_repo(&bare, true);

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
fn test_command_ownership_policy_rejected_before_open() {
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
        let mut env = clean_env();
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
fn test_unowned_repo_commondir_escape_and_gitfile_symlink_ownership() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("foreign-repo");
    init_repo(&repo_dir, false);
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
    let err = open_fail_closed(&repo_dir, &clean_env(), &hooks).unwrap_err();
    assert!(
        err.contains("not owned by current user"),
        "expected ownership rejection BEFORE reading FIFO config, got: {err}"
    );

    // Now test global `safe.directory` rules: wildcard, empty reset, prefix/*, exact!
    let repo2 = tmp.path().join("safe-repo");
    init_repo(&repo2, false);
    let gcfg = tmp.path().join("global.gitconfig");
    // Reset after wildcard -> still rejected!
    fs::write(&gcfg, "[safe]\ndirectory = *\ndirectory =\n").unwrap();
    let mut env = clean_env();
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
    init_repo(&host, false);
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
        &clean_env(),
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
fn test_config_safety_fifo_symlink_nul_oversized_depth_hasconfig_and_redaction() {
    let tmp = TempDir::new().unwrap();

    // 1. Symlink `.git/config` rejected (O_NOFOLLOW)
    let r1 = tmp.path().join("r-symlink");
    init_repo(&r1, false);
    let target = tmp.path().join("real.cfg");
    fs::write(&target, "[core]\nrepositoryformatversion = 0\n").unwrap();
    fs::remove_file(r1.join(".git/config")).unwrap();
    std::os::unix::fs::symlink(&target, r1.join(".git/config")).unwrap();
    assert!(open_fail_closed(&r1, &clean_env(), &OpenHooks::default()).is_err());

    // 2. FIFO included by `.git/config` rejected WITHOUT blocking!
    let r2 = tmp.path().join("r-fifo-include");
    init_repo(&r2, false);
    let fifo = tmp.path().join("trap.fifo");
    make_fifo(&fifo);
    fs::write(
        r2.join(".git/config"),
        format!(
            "[core]\nrepositoryformatversion = 0\n[include]\npath = {}\n",
            fifo.display()
        ),
    )
    .unwrap();
    let err = open_fail_closed(&r2, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error: {err}"
    );

    // 3. NUL bytes in config rejected!
    let r3 = tmp.path().join("r-nul");
    init_repo(&r3, false);
    fs::write(r3.join(".git/config"), b"[core]\nkey = a\0b\n").unwrap();
    assert!(open_fail_closed(&r3, &clean_env(), &OpenHooks::default()).is_err());

    // 4. Oversized (>8 MiB) config rejected!
    let r4 = tmp.path().join("r-huge");
    init_repo(&r4, false);
    let huge = vec![b'#'; (8 << 20) + 1024];
    fs::write(r4.join(".git/config"), huge).unwrap();
    assert!(open_fail_closed(&r4, &clean_env(), &OpenHooks::default()).is_err());

    // 5. Same-line headers + recursive include cycle rejected!
    let r5 = tmp.path().join("r-cycle");
    init_repo(&r5, false);
    let cyc = tmp.path().join("cycle.cfg");
    fs::write(&cyc, format!("[foo][include]\npath = {}\n", cyc.display())).unwrap();
    fs::write(
        r5.join(".git/config"),
        format!(
            "[core]\nrepositoryformatversion = 0\n[include]\npath = {}\n",
            cyc.display()
        ),
    )
    .unwrap();
    let err = open_fail_closed(&r5, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(err.contains("depth"), "expected include depth error: {err}");

    // 6. Malformed config error NEVER leaks secret file contents!
    let r6 = tmp.path().join("r-redact");
    init_repo(&r6, false);
    fs::write(r6.join(".git/config"), "[broken SECRET_TOKEN_12345\n").unwrap();
    let err = open_fail_closed(&r6, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        !err.contains("SECRET_TOKEN_12345"),
        "error leaked secret: {err}"
    );

    // 7. Relative command-scope include.path rejected!
    let env_rel = env_with_counted(&[("include.path", "relative.cfg")]);
    let err = open_fail_closed(&r1, &env_rel, &OpenHooks::default()).unwrap_err();
    assert!(err.contains("relative command Git include.path"));

    // 8. `hasconfig:remote.*.url:` conditional include evaluated accurately!
    let r8 = tmp.path().join("r-hasconfig");
    init_repo(&r8, false);
    let extra = tmp.path().join("extra.cfg");
    fs::write(&extra, "[tasktool]\nfromHasconfig = yes\n").unwrap();
    let mut cfg_txt = fs::read_to_string(r8.join(".git/config")).unwrap();
    cfg_txt.push_str(&format!(
        "\n[remote \"origin\"]\n\turl = https://example.com/org/repo.git\n[includeIf \"hasconfig:remote.*.url:https://example.com/**\"]\n\tpath = {}\n",
        extra.display()
    ));
    fs::write(r8.join(".git/config"), cfg_txt).unwrap();
    let opened = open_fail_closed(&r8, &clean_env(), &OpenHooks::default()).unwrap();
    assert!(
        opened
            .effective_records
            .iter()
            .any(|r| r.key == "tasktool.fromhasconfig" && r.value.as_deref() == Some("yes")),
        "hasconfig:remote.*.url include did not activate!"
    );
}

#[test]
fn test_repository_format_safety_and_post_open_swap_race() {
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
        init_repo(&r, false);
        fs::write(
            r.join(".git/config"),
            format!(
                "[core]\nrepositoryformatversion = {version}\n[extensions]\n{} = {}\n",
                key.split('.').nth(1).unwrap(),
                val
            ),
        )
        .unwrap();
        let err = open_fail_closed(&r, &clean_env(), &OpenHooks::default()).unwrap_err();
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
        open_fail_closed(&sha256_repo, &clean_env(), &OpenHooks::default()).unwrap();
    assert_eq!(opened_sha256.repo.object_hash(), gix::hash::Kind::Sha256);

    // 2. Discovery-to-open swap race caught by post-open (dev, ino) verification!
    let r_orig = tmp.path().join("r-race");
    let r_decoy = tmp.path().join("r-decoy");
    init_repo(&r_orig, false);
    init_repo(&r_decoy, false);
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
        &clean_env(),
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

// ===========================================================================
// SLICE 2 TESTS: Worktree inventory, detached worktree with frozen prospective
// config & explicit committer, read-only admission, collision preservation,
// native working-tree-encoding!
// ===========================================================================

#[test]
fn test_worktree_inventory_includes_locked_and_missing() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("a.txt", "hello\n")], "init");

    let wt_ok = tmp.path().join("wt-a-ok");
    let wt_locked = tmp.path().join("wt-b-locked");
    let wt_missing = tmp.path().join("wt-c-missing");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b1", wt_ok.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b2", wt_locked.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "lock", wt_locked.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b3", wt_missing.to_str().unwrap()],
    );
    fs::remove_dir_all(&wt_missing).unwrap();

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].name, "wt-a-ok");
    assert!(!list[0].locked && list[0].invalid_reason.is_none());
    assert_eq!(list[1].name, "wt-b-locked");
    assert!(list[1].locked && list[1].invalid_reason.is_none());
    assert_eq!(list[2].name, "wt-c-missing");
    assert!(!list[2].locked && list[2].invalid_reason.is_some());
}

#[test]
fn test_detached_worktree_uses_final_frozen_configuration() {
    for mode in ["branch-transform", "branch-filter", "frozen-gitdir"] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir, false);
        run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
        run_git(&repo_dir, &["config", "core.logAllRefUpdates", "true"]);

        let tip = commit_files(
            &repo_dir,
            &[
                (".gitattributes", "*.txt text filter=future\n"),
                ("file.txt", "line\n"),
            ],
            "target",
        );
        // Move main forward so target != HEAD.
        commit_files(&repo_dir, &[("other.txt", "source\n")], "head");

        let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
        let include = tmp.path().join("candidate.config");
        let data = if mode == "branch-filter" {
            "[filter \"future\"]\nsmudge = must-not-run\nrequired = true\n"
        } else {
            "[core]\nautocrlf = true\n"
        };
        fs::write(&include, data).unwrap();

        let key = if mode == "frozen-gitdir" {
            format!(
                "includeIf.gitdir:{}.path",
                common_dir.join("worktrees/child").display()
            )
        } else {
            "includeIf.onbranch:task/child.path".to_string()
        };
        let env = env_with_counted(&[(&key, include.to_str().unwrap())]);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let dest = tmp.path().join("child");
        let committer = ActorSignature {
            name: "Detached Committer".to_string(),
            email: "committer@example.invalid".to_string(),
            unix_seconds: 1700000123,
            offset_minutes: -270, // -0430
        };

        let mut prep_fn = || -> Result<(), String> {
            if mode == "frozen-gitdir" {
                // Overwrite the included file AFTER admission with opposite CRLF!
                // Frozen config MUST still produce CRLF.
                fs::write(&include, "[core]\nautocrlf = false\n").map_err(|e| e.to_string())?;
            }
            Ok(())
        };

        add_detached_worktree_with_committer(
            &opened,
            &env,
            "child",
            &dest,
            tip,
            &committer,
            Some(&mut prep_fn),
        )
        .unwrap_or_else(|e| panic!("mode {mode} failed: {e}"));

        let got = fs::read_to_string(dest.join("file.txt")).unwrap();
        let want = if mode == "frozen-gitdir" {
            "line\r\n"
        } else {
            "line\n"
        };
        assert_eq!(got, want, "mode {mode}: checkout content mismatch");

        // Verify detached HEAD, no transient branch, and exact reflog committer!
        let head_txt = fs::read_to_string(common_dir.join("worktrees/child/HEAD")).unwrap();
        assert_eq!(head_txt.trim(), tip.to_string());
        let reflog = fs::read_to_string(common_dir.join("worktrees/child/logs/HEAD")).unwrap();
        assert!(
            reflog.contains("Detached Committer <committer@example.invalid> 1700000123 -0430\tdetach integration candidate"),
            "unexpected reflog: {reflog}"
        );
        assert!(
            !common_dir.join("refs/heads/task").exists(),
            "no transient task branch should be created"
        );
    }
}

#[test]
fn test_detached_worktree_admission_is_read_only_and_preserves_collisions() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    let plain_tip = commit_files(
        &repo_dir,
        &[(".gitattributes", ""), ("file.txt", "line\n")],
        "plain",
    );
    let filter_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (".gitattributes", "*.txt filter=future\n"),
            ("file.txt", "line\n"),
        ],
        "filter",
    );
    let enc_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (
                ".gitattributes",
                "*.txt working-tree-encoding=NOT-A-CHARSET\n",
            ),
            ("file.txt", "line\n"),
        ],
        "bad-enc",
    );
    let utf16_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (
                ".gitattributes",
                "*.txt working-tree-encoding=UTF-16LE-BOM\n",
            ),
            ("file.txt", "hello\n"),
        ],
        "utf16",
    );

    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    for mode in ["invalid-name", "missing-email", "filter", "encoding"] {
        let include = tmp.path().join(format!("{mode}.cfg"));
        let (tip, cfg_data, sig, want) = match mode {
            "invalid-name" => (
                plain_tip,
                "[core]\nautocrlf = false\n",
                ActorSignature {
                    name: "".into(),
                    ..good_sig.clone()
                },
                "create signature",
            ),
            "missing-email" => (
                plain_tip,
                "[core]\nautocrlf = false\n",
                ActorSignature {
                    email: "".into(),
                    ..good_sig.clone()
                },
                "create signature",
            ),
            "filter" => (
                filter_tip,
                "[filter \"future\"]\nsmudge = must-not-run\n",
                good_sig.clone(),
                "external filter",
            ),
            "encoding" => (
                enc_tip,
                "[core]\nautocrlf = false\n",
                good_sig.clone(),
                "encoding",
            ),
            _ => unreachable!(),
        };
        fs::write(&include, cfg_data).unwrap();
        let key = format!(
            "includeIf.gitdir:{}.path",
            common_dir.join("worktrees/child").display()
        );
        let env = env_with_counted(&[(&key, include.to_str().unwrap())]);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let before = snapshot_tree(&[&repo_dir]);
        let mut prepared = false;
        let dest = tmp.path().join("new-parent/child");
        let mut prep = || -> Result<(), String> {
            prepared = true;
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())
        };
        let err = add_detached_worktree_with_committer(
            &opened,
            &env,
            "child",
            &dest,
            tip,
            &sig,
            Some(&mut prep),
        )
        .unwrap_err();
        assert!(
            err.contains(want),
            "mode {mode}: expected {want}, got: {err}"
        );
        assert!(
            !prepared,
            "mode {mode}: prepare_parent ran before admission!"
        );
        assert_eq!(
            before,
            snapshot_tree(&[&repo_dir]),
            "mode {mode}: mutated repo on refusal!"
        );
    }

    // Collision preservation: existing destination directory with precious file MUST NOT be removed!
    let collided = tmp.path().join("collided");
    fs::create_dir_all(&collided).unwrap();
    fs::write(collided.join("precious"), "keep-me").unwrap();
    let opened = open_default(&repo_dir);
    let err = add_detached_worktree_with_committer(
        &opened,
        &clean_env(),
        "collided",
        &collided,
        plain_tip,
        &good_sig,
        None,
    )
    .unwrap_err();
    assert!(err.contains("already exists"));
    assert_eq!(
        fs::read_to_string(collided.join("precious")).unwrap(),
        "keep-me"
    );

    // Native UTF-16LE-BOM working-tree-encoding via gix-filter (zero custom iconv code!):
    let utf16_dest = tmp.path().join("utf16-wt");
    add_detached_worktree_with_committer(
        &opened,
        &clean_env(),
        "utf16",
        &utf16_dest,
        utf16_tip,
        &good_sig,
        None,
    )
    .unwrap();
    let raw = fs::read(utf16_dest.join("file.txt")).unwrap();
    assert!(
        raw.starts_with(&[0xFF, 0xFE, b'h', 0x00]),
        "expected UTF-16LE-BOM, got: {raw:?}"
    );
}

// ===========================================================================
// SLICE 3 TESTS: Sparse-aware in-memory merge, ODB quarantine (loose/packed/
// alternate), external merge drivers (named/default/builtin-shadow/rename),
// sparse conflicts, dirty/staged protection, transitions, linked patterns,
// omitted unknown encoding, case-only renames!
// ===========================================================================

#[test]
fn test_merge_preflight_quarantines_blobs_across_loose_packed_alternate() {
    let cases = [
        ("loose", "driver"),
        ("packed", "driver"),
        ("alternate", "driver"),
        ("loose", "filter"),
    ];

    for (layout, rejection) in cases {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir, false);
        let attrs = if rejection == "driver" {
            "z.txt merge=custom\n"
        } else {
            "z.txt filter=custom\n"
        };
        let base_text = "one\ntwo\nthree\nfour\nfive\n";
        let left_text = "left\ntwo\nthree\nfour\nfive\n";
        let right_text = "one\ntwo\nthree\nfour\nright\n";
        let merged_text = "left\ntwo\nthree\nfour\nright\n";
        let merged_id = gix::objs::compute_hash(
            gix::hash::Kind::Sha1,
            gix::objs::Kind::Blob,
            merged_text.as_bytes(),
        )
        .unwrap();

        commit_files(
            &repo_dir,
            &[
                (".gitattributes", attrs),
                ("a.txt", base_text),
                ("z.txt", base_text),
            ],
            "base",
        );
        run_git(&repo_dir, &["checkout", "-b", "source"]);
        let right = commit_files(
            &repo_dir,
            &[("a.txt", right_text), ("z.txt", right_text)],
            "right",
        );
        run_git(&repo_dir, &["checkout", "main"]);
        let _left = commit_files(
            &repo_dir,
            &[("a.txt", left_text), ("z.txt", left_text)],
            "left",
        );

        let cfg_key = if rejection == "driver" {
            "merge.custom.driver"
        } else {
            "filter.custom.smudge"
        };
        run_git(&repo_dir, &["config", cfg_key, "never-execute-this"]);

        let mut alt_dir_guard: Option<TempDir> = None;
        let mut snap_roots: Vec<PathBuf> = vec![repo_dir.clone()];
        if layout == "packed" {
            run_git(&repo_dir, &["gc", "--prune=now"]);
        } else if layout == "alternate" {
            let alt = TempDir::new().unwrap();
            let alt_objs = alt.path().join("objects");
            fs::rename(repo_dir.join(".git/objects"), &alt_objs).unwrap();
            fs::create_dir_all(repo_dir.join(".git/objects/info")).unwrap();
            fs::write(
                repo_dir.join(".git/objects/info/alternates"),
                format!("{}\n", alt_objs.display()),
            )
            .unwrap();
            snap_roots.push(alt_objs);
            alt_dir_guard = Some(alt);
        }

        let snap_refs: Vec<&Path> = snap_roots.iter().map(PathBuf::as_path).collect();
        let before = snapshot_tree(&snap_refs);

        let opened = open_default(&repo_dir);
        let err = merge_clean_into_index(&opened, right).unwrap_err();
        let err_s = err.to_string();
        assert!(
            err_s.contains("z.txt")
                && (err_s.contains("external merge driver") || err_s.contains("external filter")),
            "{layout}/{rejection}: unexpected error: {err_s}"
        );
        assert_eq!(
            before,
            snapshot_tree(&snap_refs),
            "{layout}/{rejection}: refusal mutated ODB/worktree/index/mtimes!"
        );
        assert!(
            opened.repo.try_find_object(merged_id).unwrap().is_none(),
            "{layout}/{rejection}: quarantined blob leaked into live ODB!"
        );

        // Clearing the driver lets the real merge succeed and persist the blob!
        run_git(&repo_dir, &["config", "--unset", cfg_key]);
        let opened2 = open_default(&repo_dir);
        merge_clean_into_index(&opened2, right).unwrap();
        let persisted = opened2.repo.find_blob(merged_id).unwrap();
        assert_eq!(persisted.data.as_bstr(), merged_text.as_bytes().as_bstr());
        drop(alt_dir_guard);
    }
}

fn seed_merge_case_repo(
    repo_dir: &Path,
    base_files: &[(&str, &str)],
    right_removes: &[&str],
    right_files: &[(&str, &str)],
    left_files: &[(&str, &str)],
) -> (gix::ObjectId, String) {
    let repo = gix::init(repo_dir).unwrap();
    fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "test@example.invalid".into(),
        time: gix::date::Time::new(1700000000, 0),
    };
    let make_commit = |parent: Option<gix::ObjectId>,
                       removes: &[&str],
                       files: &[(&str, &str)],
                       msg: &str|
     -> gix::ObjectId {
        let base_tree = match parent {
            Some(p) => repo.find_commit(p).unwrap().tree_id().unwrap().detach(),
            None => gix::ObjectId::empty_tree(repo.object_hash()),
        };
        let mut editor = repo.edit_tree(base_tree).unwrap();
        for &rel in removes {
            editor.remove(rel).unwrap();
        }
        for &(rel, content) in files {
            let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
            editor
                .upsert(rel, gix::objs::tree::EntryKind::Blob, blob_id)
                .unwrap();
        }
        let tree_id = editor.write().unwrap().detach();
        let parents: Vec<gix::ObjectId> = parent.into_iter().collect();
        let commit = gix::objs::Commit {
            tree: tree_id,
            parents: parents.into(),
            author: sig.clone(),
            committer: sig.clone(),
            encoding: None,
            message: msg.into(),
            extra_headers: Vec::new(),
        };
        repo.write_object(commit).unwrap().detach()
    };

    let base = make_commit(None, &[], base_files, "base");
    let right = make_commit(Some(base), right_removes, right_files, "right");
    let left = make_commit(Some(base), &[], left_files, "left");

    fs::create_dir_all(repo_dir.join(".git/refs/heads")).unwrap();
    fs::write(repo_dir.join(".git/refs/heads/main"), format!("{left}\n")).unwrap();
    fs::write(
        repo_dir.join(".git/refs/heads/source"),
        format!("{right}\n"),
    )
    .unwrap();

    let left_tree = repo.find_commit(left).unwrap().tree().unwrap();
    for entry in left_tree.iter() {
        let entry = entry.unwrap();
        let name = entry.filename().to_str().unwrap();
        let blob = repo.find_blob(entry.object_id()).unwrap();
        fs::write(repo_dir.join(name), &blob.data).unwrap();
    }
    let state =
        gix::index::State::from_tree(&left_tree.id, &repo.objects, Default::default()).unwrap();
    let mut index_file = gix::index::File::from_state(state, repo_dir.join(".git/index"));
    index_file
        .write(Default::default(), Default::default())
        .unwrap();

    let base_config = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    (right, base_config)
}

#[test]
fn test_merge_preflight_default_builtin_shadowing_and_renames() {
    // 1. `merge.default` shadowing across custom + all three builtins shares one
    //    commit graph and varies only `.git/config`.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("default-repo");
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[
                (".gitattributes", ""),
                ("content", "one\ntwo\nthree\nfour\nfive\n"),
            ],
            &[],
            &[("content", "one\ntwo\nthree\nfour\nright\n")],
            &[("content", "left\ntwo\nthree\nfour\nfive\n")],
        );
        for driver in ["custom", "text", "binary", "union"] {
            fs::write(
                repo_dir.join(".git/config"),
                format!(
                    "{base_config}\n[merge \"{driver}\"]\n\tdriver = never-run\n[merge]\n\tdefault = {driver}\n"
                ),
            )
            .unwrap();
            let opened = open_default(&repo_dir);
            let before = snapshot_tree(&[&repo_dir]);
            let err = merge_clean_into_index(&opened, right).unwrap_err();
            assert!(
                matches!(err, SparseMergeError::ExternalMergeDriver { .. }),
                "{driver}/default: expected ExternalMergeDriver, got: {err}"
            );
            assert_eq!(before, snapshot_tree(&[&repo_dir]));
        }
    }

    // 2. Named `merge=<driver>`, boolean `merge`, and one-sided change cases.
    let cases = [
        ("custom", "named"),
        ("text", "named"),
        ("binary", "named"),
        ("union", "named"),
        ("custom", "boolean"),
        ("custom", "one-sided"),
    ];
    for (driver, attr) in cases {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let attrs = match attr {
            "named" | "one-sided" => format!("content merge={driver}\n"),
            "boolean" => "content merge\n".to_string(),
            _ => unreachable!(),
        };
        let left_files: &[(&str, &str)] = if attr == "one-sided" {
            &[("unrelated", "left\n")]
        } else {
            &[("content", "left\ntwo\nthree\nfour\nfive\n")]
        };
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[
                (".gitattributes", &attrs),
                ("content", "one\ntwo\nthree\nfour\nfive\n"),
            ],
            &[],
            &[("content", "one\ntwo\nthree\nfour\nright\n")],
            left_files,
        );
        fs::write(
            repo_dir.join(".git/config"),
            format!(
                "{base_config}\n[merge \"{driver}\"]\n\tdriver = never-run\n[merge]\n\tdefault = {driver}\n"
            ),
        )
        .unwrap();

        let opened = open_default(&repo_dir);
        if attr == "boolean" || attr == "one-sided" {
            merge_clean_into_index(&opened, right)
                .unwrap_or_else(|e| panic!("{driver}/{attr} should succeed: {e}"));
        } else {
            let before = snapshot_tree(&[&repo_dir]);
            let err = merge_clean_into_index(&opened, right).unwrap_err();
            assert!(
                matches!(err, SparseMergeError::ExternalMergeDriver { .. }),
                "{driver}/{attr}: expected ExternalMergeDriver, got: {err}"
            );
            assert_eq!(before, snapshot_tree(&[&repo_dir]));
        }
    }

    // 3. Rename destination attribute path check!
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("rename-repo");
    let body = "stable line\n".repeat(30);
    let right_body = format!("{body}right\n");
    let left_body = format!("left\n{body}");
    let (right, base_config) = seed_merge_case_repo(
        &repo_dir,
        &[
            (".gitattributes", "renamed merge=custom\n"),
            ("original", &body),
        ],
        &["original"],
        &[("renamed", &right_body)],
        &[("original", &left_body)],
    );
    fs::write(
        repo_dir.join(".git/config"),
        format!("{base_config}\n[merge \"custom\"]\n\tdriver = never-run\n"),
    )
    .unwrap();

    let opened = open_default(&repo_dir);
    let err = merge_clean_into_index(&opened, right).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::ExternalMergeDriver { ref path, ref driver } if path == "renamed" && driver == "custom"),
        "expected rename destination external driver refusal, got: {err}"
    );
}

fn setup_sparse_repo(tmp: &TempDir, patterns: &str) -> (PathBuf, gix::ObjectId) {
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
    let base = commit_files(
        &repo_dir,
        &[
            ("keep/file", "base\n"),
            ("omit/file", "base\n"),
            ("assumed", "base\n"),
            ("unrelated", "base\n"),
        ],
        "base",
    );
    run_git(&repo_dir, &["config", "core.sparseCheckout", "true"]);
    fs::create_dir_all(repo_dir.join(".git/info")).unwrap();
    fs::write(repo_dir.join(".git/info/sparse-checkout"), patterns).unwrap();
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
    run_git(
        &repo_dir,
        &["update-index", "--assume-unchanged", "assumed"],
    );
    (repo_dir, base)
}

#[test]
fn test_sparse_merge_and_transitions_edge_cases() {
    // 1. Conflict OUTSIDE sparse selection MUST be refused without materializing or writing MERGE_HEAD!
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
        run_git(&repo_dir, &["checkout", "-b", "theirs"]);
        // Modify omit/file on theirs via plumbing/unsparse or direct write+add
        fs::create_dir_all(repo_dir.join("omit")).unwrap();
        fs::write(repo_dir.join("omit/file"), "theirs\n").unwrap();
        run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
        run_git(&repo_dir, &["commit", "-m", "theirs"]);
        let theirs =
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();

        run_git(&repo_dir, &["checkout", "main"]);
        fs::create_dir_all(repo_dir.join("omit")).unwrap();
        fs::write(repo_dir.join("omit/file"), "ours\n").unwrap();
        run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
        run_git(&repo_dir, &["commit", "-m", "ours"]);
        run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
        assert!(!repo_dir.join("omit/file").exists());

        let idx_before = fs::read(repo_dir.join(".git/index")).unwrap();
        let opened = open_default(&repo_dir);
        let err = merge_clean_into_index(&opened, theirs).unwrap_err();
        assert_eq!(err, SparseMergeError::Conflict);
        assert!(
            !repo_dir.join("omit/file").exists(),
            "omitted conflict materialized!"
        );
        assert_eq!(idx_before, fs::read(repo_dir.join(".git/index")).unwrap());
        assert!(!repo_dir.join(".git/MERGE_HEAD").exists());
    }

    // 2. Dirty hidden file on disk refuses merge without mutating index or MERGE_HEAD!
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
        run_git(&repo_dir, &["checkout", "-b", "theirs"]);
        fs::create_dir_all(repo_dir.join("omit")).unwrap();
        fs::write(repo_dir.join("omit/file"), "theirs\n").unwrap();
        run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
        run_git(&repo_dir, &["commit", "-m", "theirs"]);
        let theirs =
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();

        run_git(&repo_dir, &["checkout", "main"]);
        run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
        fs::create_dir_all(repo_dir.join("omit")).unwrap();
        fs::write(repo_dir.join("omit/file"), "precious\n").unwrap();

        let idx_before = fs::read(repo_dir.join(".git/index")).unwrap();
        let opened = open_default(&repo_dir);
        let err = merge_clean_into_index(&opened, theirs).unwrap_err();
        assert!(
            matches!(err, SparseMergeError::DirtyWorktree(_)),
            "got: {err}"
        );
        assert_eq!(idx_before, fs::read(repo_dir.join(".git/index")).unwrap());
        assert!(!repo_dir.join(".git/MERGE_HEAD").exists());
    }

    // 3. Clean sparse merge updates selected files, merges omitted files in index ONLY
    //    (keeping SKIP_WORKTREE), and preserves ASSUME_VALID on untouched entries!
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
        run_git(&repo_dir, &["checkout", "-b", "theirs"]);
        fs::write(repo_dir.join("keep/file"), "from-theirs\n").unwrap();
        fs::create_dir_all(repo_dir.join("omit")).unwrap();
        fs::write(repo_dir.join("omit/file"), "from-theirs-omitted\n").unwrap();
        run_git(&repo_dir, &["add", "--sparse", "keep/file", "omit/file"]);
        run_git(&repo_dir, &["commit", "-m", "theirs"]);
        let theirs =
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();

        run_git(&repo_dir, &["checkout", "main"]);
        run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
        run_git(
            &repo_dir,
            &["update-index", "--assume-unchanged", "assumed"],
        );

        let opened = open_default(&repo_dir);
        merge_clean_into_index(&opened, theirs).unwrap();
        assert_eq!(
            fs::read_to_string(repo_dir.join("keep/file")).unwrap(),
            "from-theirs\n"
        );
        assert!(
            !repo_dir.join("omit/file").exists(),
            "omitted file must stay omitted!"
        );
        assert!(repo_dir.join(".git/MERGE_HEAD").exists());

        let idx = opened.repo.open_index().unwrap();
        let omit_entry = idx.entry_by_path("omit/file".into()).unwrap();
        assert!(omit_entry.flags.contains(Flags::SKIP_WORKTREE));
        let assumed_entry = idx.entry_by_path("assumed".into()).unwrap();
        assert!(assumed_entry.flags.contains(Flags::ASSUME_VALID));
    }

    // 4. Pattern transition (expand / contract) + omitted unknown working-tree-encoding!
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
        let base_tree = open_default(&repo_dir)
            .repo
            .find_commit(base)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();

        // Expand `/omit/`, contract `/keep/`!
        fs::write(
            repo_dir.join(".git/info/sparse-checkout"),
            "/*\n!/*/\n/omit/\n",
        )
        .unwrap();
        let opened = open_default(&repo_dir);
        sparse_checkout_trees(&opened, base_tree, base_tree).unwrap();
        assert_eq!(
            fs::read_to_string(repo_dir.join("omit/file")).unwrap(),
            "base\n"
        );
        assert!(!repo_dir.join("keep/file").exists());

        // Symlink at info/sparse-checkout MUST be rejected!
        let real_p = tmp.path().join("real-sparse");
        fs::write(&real_p, "/*\n").unwrap();
        fs::remove_file(repo_dir.join(".git/info/sparse-checkout")).unwrap();
        std::os::unix::fs::symlink(&real_p, repo_dir.join(".git/info/sparse-checkout")).unwrap();
        let err = sparse_checkout_trees(&opened, base_tree, base_tree).unwrap_err();
        assert!(err.to_string().contains("regular file"), "got: {err}");
    }

    // 5. Omitted unknown working-tree-encoding does NOT block checkout!
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
        let opened = open_default(&repo_dir);
        let base_tree = opened
            .repo
            .find_commit(base)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();

        // Build target commit with unknown encoding on `omit/*` without checking out omit/*
        run_git(&repo_dir, &["checkout", "-b", "enc-test"]);
        fs::write(
            repo_dir.join(".gitattributes"),
            "omit/* working-tree-encoding=UNKNOWN-TEST-ENCODING\n",
        )
        .unwrap();
        fs::write(repo_dir.join("keep/file"), "next\n").unwrap();
        run_git(&repo_dir, &["add", ".gitattributes", "keep/file"]);
        run_git(&repo_dir, &["commit", "-m", "unknown-enc-omitted"]);
        let next =
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();
        run_git(&repo_dir, &["checkout", "main"]);
        run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);

        let opened2 = open_default(&repo_dir);
        let next_tree = opened2
            .repo
            .find_commit(next)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        sparse_checkout_trees(&opened2, base_tree, next_tree).unwrap();
        assert_eq!(
            fs::read_to_string(repo_dir.join("keep/file")).unwrap(),
            "next\n"
        );
    }

    // 6. Linked worktree reads ONLY `<wt_gitdir>/info/sparse-checkout`, NEVER common!
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir, false);
        let base = commit_files(
            &repo_dir,
            &[("keep/file", "base\n"), ("omit/file", "base\n")],
            "base",
        );
        run_git(&repo_dir, &["branch", "linked"]);
        let wt_dir = tmp.path().join("linked-wt");
        let opened_main = open_default(&repo_dir);
        add_attached_worktree(
            &opened_main,
            &clean_env(),
            "linked",
            &wt_dir,
            "refs/heads/linked",
        )
        .unwrap();

        fs::create_dir_all(repo_dir.join(".git/info")).unwrap();
        fs::write(repo_dir.join(".git/info/sparse-checkout"), "/omit/\n").unwrap();
        run_git(&repo_dir, &["config", "core.sparseCheckout", "true"]);

        let wt_git = repo_dir.join(".git/worktrees/linked");
        fs::create_dir_all(wt_git.join("info")).unwrap();
        fs::write(wt_git.join("info/sparse-checkout"), "/keep/\n").unwrap();

        let next = commit_tree_plumbing(
            &repo_dir,
            Some(base),
            &[("keep/new", "included\n"), ("omit/new", "excluded\n")],
            "next",
        );
        let opened_wt = open_default(&wt_dir);
        let base_tree = opened_wt
            .repo
            .find_commit(base)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let next_tree = opened_wt
            .repo
            .find_commit(next)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        sparse_checkout_trees(&opened_wt, base_tree, next_tree).unwrap();
        assert_eq!(
            fs::read_to_string(wt_dir.join("keep/new")).unwrap(),
            "included\n"
        );
        assert!(
            !wt_dir.join("omit/new").exists(),
            "used common sparse patterns!"
        );
    }

    // 7. Case-only rename (`Case.txt` -> `case.txt`) under `core.ignoreCase = true`!
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("case-repo");
        init_repo(&repo_dir, false);
        run_git(&repo_dir, &["config", "core.ignoreCase", "true"]);
        commit_files(&repo_dir, &[("Case.txt", "hello\n")], "base");
        run_git(&repo_dir, &["checkout", "-b", "rename-branch"]);
        run_git(&repo_dir, &["mv", "Case.txt", "case.txt"]);
        run_git(&repo_dir, &["commit", "-m", "case-rename"]);
        let theirs =
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();
        run_git(&repo_dir, &["checkout", "main"]);

        let opened = open_default(&repo_dir);
        merge_clean_into_index(&opened, theirs).unwrap();
        let idx = opened.repo.open_index().unwrap();
        assert!(idx.entry_by_path("case.txt".into()).is_some());
        assert!(idx.entry_by_path("Case.txt".into()).is_none());
        assert_eq!(
            fs::read_to_string(repo_dir.join("case.txt")).unwrap(),
            "hello\n"
        );
    }
}

#[test]
fn test_filter_neutralization_and_command_overrides_with_equals_and_whitespace() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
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
fn test_repo_include_symlinks_rejected_while_global_include_symlinks_allowed() {
    let tmp = TempDir::new().unwrap();
    let real_inc = tmp.path().join("real-include.cfg");
    fs::write(&real_inc, "[tasktool]\nfromInclude = yes\n").unwrap();

    let link_inc = tmp.path().join("link-include.cfg");
    std::os::unix::fs::symlink(&real_inc, &link_inc).unwrap();

    let dangling_inc = tmp.path().join("dangling-include.cfg");
    std::os::unix::fs::symlink(tmp.path().join("does-not-exist.cfg"), &dangling_inc).unwrap();

    // 1. Repo-local unconditional [include] pointing to a symlink MUST be rejected.
    let r_local = tmp.path().join("repo-local-symlink-include");
    init_repo(&r_local, false);
    let mut cfg = fs::read_to_string(r_local.join(".git/config")).unwrap();
    cfg.push_str(&format!("\n[include]\n\tpath = {}\n", link_inc.display()));
    fs::write(r_local.join(".git/config"), cfg).unwrap();
    let err = open_fail_closed(&r_local, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for local symlink include, got: {err}"
    );

    // 2. Repo-local conditional [includeIf] pointing to a symlink MUST be rejected.
    let r_cond = tmp.path().join("repo-cond-symlink-include");
    init_repo(&r_cond, false);
    let mut cfg = fs::read_to_string(r_cond.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[includeIf \"onbranch:main\"]\n\tpath = {}\n",
        link_inc.display()
    ));
    fs::write(r_cond.join(".git/config"), cfg).unwrap();
    let err = open_fail_closed(&r_cond, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for local includeIf symlink, got: {err}"
    );

    // 3. Repo-local dangling symlink [include] MUST be rejected (not silently ignored).
    let r_dangling = tmp.path().join("repo-dangling-symlink-include");
    init_repo(&r_dangling, false);
    let mut cfg = fs::read_to_string(r_dangling.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[include]\n\tpath = {}\n",
        dangling_inc.display()
    ));
    fs::write(r_dangling.join(".git/config"), cfg).unwrap();
    let err = open_fail_closed(&r_dangling, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for dangling local symlink include, got: {err}"
    );

    // 4. Worktree config (`config.worktree`) [include] pointing to a symlink MUST be rejected.
    let r_wt = tmp.path().join("repo-wt-symlink-include");
    init_repo(&r_wt, false);
    run_git(&r_wt, &["config", "extensions.worktreeConfig", "true"]);
    fs::write(
        r_wt.join(".git/config.worktree"),
        format!("[include]\n\tpath = {}\n", link_inc.display()),
    )
    .unwrap();
    let err = open_fail_closed(&r_wt, &clean_env(), &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected non-regular include error for worktree symlink include, got: {err}"
    );

    // 5. Global config symlink & global [include] symlink MUST still be allowed.
    let r_global = tmp.path().join("repo-global-symlink-include");
    init_repo(&r_global, false);
    let real_global = tmp.path().join("real-global.cfg");
    fs::write(
        &real_global,
        format!("[include]\n\tpath = {}\n", link_inc.display()),
    )
    .unwrap();
    let link_global = tmp.path().join("link-global.cfg");
    std::os::unix::fs::symlink(&real_global, &link_global).unwrap();

    let mut env = clean_env();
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
fn test_nested_includes_expanded_once_in_open_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);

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
fn test_xdg_git_config_observed_by_effective_records_repo_and_status() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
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
fn test_default_excludes_isolated_to_discovery_env_not_host() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir, false);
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
