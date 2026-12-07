#![deny(unsafe_code)]

#[path = "../src/build_version.rs"]
mod build_version;

use std::fs;
use std::path::Path;
use std::process::Command;

use tasks::cli::{VERSION, resolve_version};
use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_with_date(dir, args, "1700000000 +0000")
}

fn run_git_with_date(dir: &Path, args: &[&str], date: &str) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_repo_with_commit(date: &str) -> (TempDir, String) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git_with_date(root, &["init", "-b", "main"], date);
    fs::write(root.join("README.md"), "hello\n").unwrap();
    run_git_with_date(root, &["add", "README.md"], date);
    run_git_with_date(root, &["commit", "-m", "initial"], date);
    let sha = run_git(root, &["rev-parse", "HEAD"]).trim().to_string();
    (tmp, sha)
}

#[test]
fn resolve_version_precedence() {
    assert_eq!(
        resolve_version(
            Some("v1.2.3"),
            Some("v1.2.4-0.20260101000000-abcdef123456"),
            "v0.10.0"
        ),
        "v1.2.3"
    );
    assert_eq!(
        resolve_version(
            Some(""),
            Some("v0.10.1-0.20260101000000-abcdef123456"),
            "v0.10.0"
        ),
        "v0.10.1-0.20260101000000-abcdef123456"
    );
    assert_eq!(
        resolve_version(
            None,
            Some("v0.10.1-0.20260101000000-abcdef123456"),
            "v0.10.0"
        ),
        "v0.10.1-0.20260101000000-abcdef123456"
    );
    assert_eq!(resolve_version(None, Some(""), "v0.10.0"), "v0.10.0");
    assert_eq!(resolve_version(None, None, "v0.10.0"), "v0.10.0");
}

#[test]
fn parse_release_tag_accepts_only_strict_semver() {
    assert_eq!(build_version::parse_release_tag("v0.0.0"), Some((0, 0, 0)));
    assert_eq!(
        build_version::parse_release_tag("v0.10.0"),
        Some((0, 10, 0))
    );
    assert_eq!(
        build_version::parse_release_tag("v12.34.56"),
        Some((12, 34, 56))
    );

    for invalid in [
        "",
        "0.10.0",
        "v01.0.0",
        "v0.01.0",
        "v0.10.00",
        "v0.10",
        "v0.10.0.1",
        "v0.10.0-rc.1",
        "v0.10.0+dirty",
        "vfoo",
    ] {
        assert_eq!(
            build_version::parse_release_tag(invalid),
            None,
            "expected {invalid:?} to be rejected"
        );
    }
}

#[test]
fn format_utc_compact_handles_epoch_leap_year_and_recent_timestamps() {
    assert_eq!(build_version::format_utc_compact(0), "19700101000000");
    assert_eq!(
        build_version::format_utc_compact(1_709_251_199),
        "20240229235959"
    );
    assert_eq!(
        build_version::format_utc_compact(1_796_584_170),
        "20261206190930"
    );
}

#[test]
fn release_version_override_takes_precedence_even_in_dirty_repo() {
    let (tmp, _sha) = init_repo_with_commit("1709251199 +0000");
    fs::write(tmp.path().join("README.md"), "modified\n").unwrap();

    let directives = build_version::cargo_directives(tmp.path(), Some("v0.11.0"), "0.10.0");
    assert_eq!(
        directives,
        vec![
            "cargo::rerun-if-env-changed=TASKS_RELEASE_VERSION",
            "cargo::rustc-env=TASKS_BUILD_VERSION=v0.11.0",
        ]
    );
}

#[test]
fn empty_release_version_falls_through_to_git_derivation() {
    let (tmp, sha) = init_repo_with_commit("1709251199 +0000");
    let derived = build_version::derive_build_version(tmp.path(), Some(""), "0.10.0");
    assert_eq!(
        derived.version,
        format!("v0.0.0-20240229235959-{}", &sha[..12])
    );
}

#[test]
#[should_panic(expected = "TASKS_RELEASE_VERSION must not contain newlines")]
fn release_version_with_newline_panics() {
    let tmp = TempDir::new().unwrap();
    let _ = build_version::derive_build_version(
        tmp.path(),
        Some("v1.0.0\ncargo::warning=bad"),
        "0.10.0",
    );
}

#[test]
fn tagged_commit_clean_and_dirty_variants() {
    let (tmp, _sha) = init_repo_with_commit("1709251199 +0000");
    let root = tmp.path();

    // Annotated tag
    run_git(root, &["tag", "-a", "v0.10.0", "-m", "Release v0.10.0"]);
    // Lower tag and non-release tags on same commit must not shadow v0.10.0.
    run_git(root, &["tag", "v0.9.0"]);
    run_git(root, &["tag", "v0.11.0-rc.1"]);
    run_git(root, &["tag", "v-not-a-version"]);

    let clean = build_version::derive_build_version(root, None, "0.10.0");
    assert_eq!(clean.version, "v0.10.0");

    // Ignored files must not mark the checkout dirty.
    fs::write(root.join(".gitignore"), "/target/\n").unwrap();
    run_git(root, &["add", ".gitignore"]);
    run_git(root, &["commit", "-m", "add gitignore"]);
    // Lightweight tag on new HEAD
    run_git(root, &["tag", "v0.10.1"]);
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("target/build.out"), "artifact\n").unwrap();
    assert_eq!(
        build_version::derive_build_version(root, None, "0.10.0").version,
        "v0.10.1"
    );

    // Unstaged tracked modification -> +dirty
    fs::write(root.join("README.md"), "edited\n").unwrap();
    assert_eq!(
        build_version::derive_build_version(root, None, "0.10.0").version,
        "v0.10.1+dirty"
    );

    // Staged modification -> +dirty
    run_git(root, &["add", "README.md"]);
    assert_eq!(
        build_version::derive_build_version(root, None, "0.10.0").version,
        "v0.10.1+dirty"
    );

    // Reset back to clean
    run_git(root, &["reset", "--hard", "HEAD"]);
    assert_eq!(
        build_version::derive_build_version(root, None, "0.10.0").version,
        "v0.10.1"
    );

    // Untracked non-ignored file -> +dirty
    fs::write(root.join("untracked.txt"), "new\n").unwrap();
    assert_eq!(
        build_version::derive_build_version(root, None, "0.10.0").version,
        "v0.10.1+dirty"
    );
}

#[test]
fn untagged_commit_derives_pseudo_version_from_highest_reachable_tag() {
    let (tmp, _sha0) = init_repo_with_commit("1700000000 +0000");
    let root = tmp.path();
    run_git(root, &["tag", "-a", "v0.10.0", "-m", "v0.10.0"]);

    // Create a higher tag on an unmerged branch; it must not affect main.
    run_git(root, &["checkout", "-b", "other"]);
    fs::write(root.join("other.txt"), "branch\n").unwrap();
    run_git_with_date(root, &["add", "other.txt"], "1700000100 +0000");
    run_git_with_date(root, &["commit", "-m", "other branch"], "1700000100 +0000");
    run_git(root, &["tag", "v0.11.0"]);

    // Return to main and make an untagged commit at a known UTC timestamp.
    run_git(root, &["checkout", "main"]);
    fs::write(root.join("README.md"), "next\n").unwrap();
    run_git_with_date(root, &["add", "README.md"], "1709251199 +0000");
    run_git_with_date(
        root,
        &["commit", "-m", "post-release work"],
        "1709251199 +0000",
    );
    let sha = run_git(root, &["rev-parse", "HEAD"]).trim().to_string();

    let clean = build_version::derive_build_version(root, None, "0.10.0");
    assert_eq!(
        clean.version,
        format!("v0.10.1-0.20240229235959-{}", &sha[..12])
    );

    // Dirty untagged commit appends +dirty
    fs::write(root.join("README.md"), "dirty\n").unwrap();
    let dirty = build_version::derive_build_version(root, None, "0.10.0");
    assert_eq!(
        dirty.version,
        format!("v0.10.1-0.20240229235959-{}+dirty", &sha[..12])
    );
}

#[test]
fn untagged_commit_without_any_release_tag_uses_v0_0_0_pseudo_version() {
    let (tmp, sha) = init_repo_with_commit("1709251199 +0000");
    let root = tmp.path();
    run_git(root, &["tag", "non-semver"]);

    let clean = build_version::derive_build_version(root, None, "0.10.0");
    assert_eq!(
        clean.version,
        format!("v0.0.0-20240229235959-{}", &sha[..12])
    );

    fs::write(root.join("README.md"), "dirty\n").unwrap();
    let dirty = build_version::derive_build_version(root, None, "0.10.0");
    assert_eq!(
        dirty.version,
        format!("v0.0.0-20240229235959-{}+dirty", &sha[..12])
    );
}

#[test]
fn detached_head_linked_worktree_and_packed_refs() {
    let (tmp, _sha0) = init_repo_with_commit("1700000000 +0000");
    let root = tmp.path();
    run_git(root, &["tag", "-a", "v0.10.0", "-m", "v0.10.0"]);

    // Add an untagged commit on main
    fs::write(root.join("README.md"), "second\n").unwrap();
    run_git_with_date(root, &["add", "README.md"], "1709251199 +0000");
    run_git_with_date(root, &["commit", "-m", "second"], "1709251199 +0000");
    let head_sha = run_git(root, &["rev-parse", "HEAD"]).trim().to_string();

    // Linked worktree on a new branch
    let wt_parent = TempDir::new().unwrap();
    let wt_dir = wt_parent.path().join("wt");
    run_git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "feature/test",
            wt_dir.to_str().unwrap(),
        ],
    );

    let wt_derived = build_version::derive_build_version(&wt_dir, None, "0.10.0");
    assert_eq!(
        wt_derived.version,
        format!("v0.10.1-0.20240229235959-{}", &head_sha[..12])
    );
    assert!(
        !wt_derived.rerun_paths.is_empty(),
        "expected git rerun paths for linked worktree"
    );
    for path in &wt_derived.rerun_paths {
        assert!(
            path.exists(),
            "emitted rerun-if-changed path must exist: {}",
            path.display()
        );
    }
    assert!(
        wt_derived
            .rerun_paths
            .iter()
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("HEAD")),
        "expected HEAD in rerun paths: {:?}",
        wt_derived.rerun_paths
    );

    // Pack all refs so the loose branch ref disappears and packed-refs exists.
    run_git(&wt_dir, &["pack-refs", "--all"]);
    let packed = build_version::derive_build_version(&wt_dir, None, "0.10.0");
    assert_eq!(packed.version, wt_derived.version);
    for path in &packed.rerun_paths {
        assert!(
            path.exists(),
            "packed-refs rerun path must exist: {}",
            path.display()
        );
    }
    assert!(
        packed
            .rerun_paths
            .iter()
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("packed-refs")),
        "expected packed-refs in rerun paths: {:?}",
        packed.rerun_paths
    );

    // Detached HEAD at exact tag
    run_git(&wt_dir, &["checkout", "--detach", "v0.10.0"]);
    let detached_tag = build_version::derive_build_version(&wt_dir, None, "0.10.0");
    assert_eq!(detached_tag.version, "v0.10.0");

    // Detached HEAD at untagged commit
    run_git(&wt_dir, &["checkout", "--detach", &head_sha]);
    let detached_untagged = build_version::derive_build_version(&wt_dir, None, "0.10.0");
    assert_eq!(
        detached_untagged.version,
        format!("v0.10.1-0.20240229235959-{}", &head_sha[..12])
    );
}

#[test]
fn non_git_directory_and_nested_non_git_tarball_fall_back_cleanly() {
    // Plain non-Git directory
    let plain = TempDir::new().unwrap();
    let derived = build_version::derive_build_version(plain.path(), None, "0.10.0");
    assert_eq!(derived.version, "(devel)");

    let empty_pkg = build_version::derive_build_version(plain.path(), None, "");
    assert_eq!(empty_pkg.version, "(devel)");

    // Non-Git directory nested inside an unrelated Git repo (must not leak parent repo's tag/SHA)
    let (parent_repo, _sha) = init_repo_with_commit("1709251199 +0000");
    run_git(parent_repo.path(), &["tag", "v9.9.9"]);
    let nested = parent_repo.path().join("extracted-source-tarball");
    fs::create_dir_all(&nested).unwrap();

    let nested_derived = build_version::derive_build_version(&nested, None, "0.10.0");
    assert_eq!(nested_derived.version, "(devel)");
}

#[test]
fn unborn_git_repo_falls_back_cleanly() {
    let tmp = TempDir::new().unwrap();
    run_git(tmp.path(), &["init", "-b", "main"]);
    let derived = build_version::derive_build_version(tmp.path(), None, "0.10.0");
    assert_eq!(derived.version, "(devel)");
}

#[test]
fn compiled_binary_reports_matching_version_outside_git_repo() {
    let outside = TempDir::new().unwrap();
    assert!(!VERSION.is_empty());
    assert!(
        VERSION.starts_with('v'),
        "expected VERSION to start with 'v', got {VERSION:?}"
    );

    let run = |arg: &str| {
        let out = Command::new(TASKS_BIN)
            .current_dir(outside.path())
            .env("HOME", outside.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .arg(arg)
            .output()
            .expect("run tasks");
        assert!(
            out.status.success(),
            "tasks {arg} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let from_flag = run("--version");
    let from_subcmd = run("version");
    assert_eq!(from_flag, from_subcmd);
    assert_eq!(from_flag, format!("{VERSION}\n"));
}
