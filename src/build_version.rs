use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildVersion {
    pub version: String,
    pub rerun_paths: Vec<PathBuf>,
}

pub fn cargo_directives(repo_dir: &Path, release_version: Option<&str>) -> Vec<String> {
    let mut directives = vec!["cargo::rerun-if-env-changed=TASKS_RELEASE_VERSION".to_string()];
    let derived = derive_build_version(repo_dir, release_version);
    for path in &derived.rerun_paths {
        if let Some(s) = path.to_str() {
            if !s.contains(['\n', '\r']) {
                directives.push(format!("cargo::rerun-if-changed={s}"));
            }
        }
    }
    directives.push(format!(
        "cargo::rustc-env=TASKS_BUILD_VERSION={}",
        derived.version
    ));
    directives
}

pub fn derive_build_version(repo_dir: &Path, release_version: Option<&str>) -> BuildVersion {
    derive_build_version_inner(repo_dir, release_version, None)
}

#[cfg(test)]
pub fn derive_build_version_isolated(
    repo_dir: &Path,
    release_version: Option<&str>,
    home: &Path,
) -> BuildVersion {
    derive_build_version_inner(repo_dir, release_version, Some(home))
}

fn derive_build_version_inner(
    repo_dir: &Path,
    release_version: Option<&str>,
    isolated_home: Option<&Path>,
) -> BuildVersion {
    if let Some(v) = release_version {
        if !v.is_empty() {
            assert!(
                !v.contains(['\n', '\r']),
                "TASKS_RELEASE_VERSION must not contain newlines"
            );
            return BuildVersion {
                version: v.to_string(),
                rerun_paths: Vec::new(),
            };
        }
    }

    let fallback = fallback_version();
    let dot_git = repo_dir.join(".git");
    let Ok(dot_git_meta) = fs::symlink_metadata(&dot_git) else {
        return BuildVersion {
            version: fallback,
            rerun_paths: collect_static_rerun_paths(repo_dir, false),
        };
    };

    let canonical_repo = fs::canonicalize(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    let Some(toplevel_raw) = run_git(
        &canonical_repo,
        &["rev-parse", "--show-toplevel"],
        isolated_home,
    ) else {
        return BuildVersion {
            version: fallback,
            rerun_paths: collect_static_rerun_paths(repo_dir, false),
        };
    };
    let toplevel = fs::canonicalize(toplevel_raw.trim())
        .unwrap_or_else(|_| PathBuf::from(toplevel_raw.trim()));
    if toplevel != canonical_repo {
        return BuildVersion {
            version: fallback,
            rerun_paths: collect_static_rerun_paths(repo_dir, false),
        };
    }

    let mut rerun_paths =
        collect_git_rerun_paths(&canonical_repo, dot_git_meta.is_file(), isolated_home);
    for path in collect_static_rerun_paths(repo_dir, true) {
        push_unique_existing(&mut rerun_paths, path);
    }

    let version = derive_git_version(&canonical_repo, isolated_home).unwrap_or(fallback);
    BuildVersion {
        version,
        rerun_paths,
    }
}

pub fn parse_release_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let rest = tag.strip_prefix('v')?;
    let mut parts = rest.split('.');
    let major = parse_semver_component(parts.next()?)?;
    let minor = parse_semver_component(parts.next()?)?;
    let patch = parse_semver_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn format_utc_compact(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    format!("{year:04}{m:02}{d:02}{hour:02}{min:02}{sec:02}")
}

fn parse_semver_component(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

fn fallback_version() -> String {
    "(devel)".to_string()
}

fn derive_git_version(repo_dir: &Path, isolated_home: Option<&Path>) -> Option<String> {
    let exact_tags = run_git(
        repo_dir,
        &["tag", "--points-at", "HEAD", "--list", "v*"],
        isolated_home,
    )?;
    let dirty = is_working_tree_dirty(repo_dir, isolated_home)?;

    if let Some((major, minor, patch)) = highest_release_tag(&exact_tags) {
        let mut version = format!("v{major}.{minor}.{patch}");
        if dirty {
            version.push_str("+dirty");
        }
        return Some(version);
    }

    let (unix_secs, sha) = read_head_commit(repo_dir, isolated_home)?;
    let merged_tags = run_git(
        repo_dir,
        &["tag", "--merged", "HEAD", "--list", "v*"],
        isolated_home,
    )?;
    let timestamp = format_utc_compact(unix_secs);
    let short_sha = &sha[..12];

    let mut version = match highest_release_tag(&merged_tags) {
        Some((major, minor, patch)) => {
            let next_patch = patch.saturating_add(1);
            format!("v{major}.{minor}.{next_patch}-0.{timestamp}-{short_sha}")
        }
        None => format!("v0.0.0-{timestamp}-{short_sha}"),
    };
    if dirty {
        version.push_str("+dirty");
    }
    Some(version)
}

fn highest_release_tag(output: &str) -> Option<(u64, u64, u64)> {
    output
        .lines()
        .filter_map(|line| parse_release_tag(line.trim()))
        .max()
}

fn read_head_commit(repo_dir: &Path, isolated_home: Option<&Path>) -> Option<(i64, String)> {
    let out = run_git(
        repo_dir,
        &["show", "-s", "--no-notes", "--format=%ct%n%H", "HEAD"],
        isolated_home,
    )?;
    let mut lines = out.lines();
    let ts_str = lines.next()?.trim();
    let sha = lines.next()?.trim();
    let unix_secs = ts_str.parse::<i64>().ok()?;
    if sha.len() < 12 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((unix_secs, sha.to_ascii_lowercase()))
}

fn is_working_tree_dirty(repo_dir: &Path, isolated_home: Option<&Path>) -> Option<bool> {
    let out = run_git(
        repo_dir,
        &["status", "--porcelain", "--untracked-files=normal"],
        isolated_home,
    )?;
    Some(!out.trim().is_empty())
}

fn collect_static_rerun_paths(repo_dir: &Path, include_src: bool) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let candidates: &[&str] = if include_src {
        &["build.rs", "Cargo.toml", "Cargo.lock", "src"]
    } else {
        &["build.rs", "Cargo.toml"]
    };
    for rel in candidates {
        push_unique_existing(&mut paths, repo_dir.join(rel));
    }
    paths
}

fn collect_git_rerun_paths(
    repo_dir: &Path,
    dot_git_is_file: bool,
    isolated_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if dot_git_is_file {
        push_unique_existing(&mut paths, repo_dir.join(".git"));
    }

    for git_rel in ["HEAD", "index", "packed-refs", "refs/tags"] {
        if let Some(resolved) = resolve_git_path(repo_dir, git_rel, isolated_home) {
            push_unique_existing(&mut paths, resolved);
        }
    }

    if let Some(symref_raw) = run_git(repo_dir, &["symbolic-ref", "-q", "HEAD"], isolated_home) {
        let symref = symref_raw.trim();
        if !symref.is_empty() {
            if let Some(ref_path) = resolve_git_path(repo_dir, symref, isolated_home) {
                if ref_path.exists() {
                    push_unique_existing(&mut paths, ref_path);
                } else {
                    let mut cur = ref_path.parent();
                    while let Some(dir) = cur {
                        if dir.exists() {
                            push_unique_existing(&mut paths, dir.to_path_buf());
                            break;
                        }
                        cur = dir.parent();
                    }
                }
            }
        }
    }

    paths
}

fn resolve_git_path(repo_dir: &Path, rel: &str, isolated_home: Option<&Path>) -> Option<PathBuf> {
    let raw = run_git(repo_dir, &["rev-parse", "--git-path", rel], isolated_home)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(repo_dir.join(path))
    }
}

fn push_unique_existing(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if path.exists() && !paths.contains(&path) {
        paths.push(path);
    }
}

fn build_git_command(repo_dir: &Path, args: &[&str], isolated_home: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "color.ui=never", "-c", "column.ui=never"])
        .arg("-C")
        .arg(repo_dir)
        .args(args);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(var);
    }
    if let Some(home) = isolated_home {
        cmd.env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1");
        for var in [
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_SYSTEM",
            "GIT_CEILING_DIRECTORIES",
            "GIT_DISCOVERY_ACROSS_FILESYSTEM",
            "GIT_AUTHOR_DATE",
            "GIT_COMMITTER_DATE",
            "GIT_TEMPLATE_DIR",
            "GIT_NAMESPACE",
            "GIT_GRAFT_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_DEFAULT_HASH",
            "GIT_DEFAULT_REF_FORMAT",
        ] {
            cmd.env_remove(var);
        }
    }
    if let Some(parent) = repo_dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd
}

fn run_git(repo_dir: &Path, args: &[&str], isolated_home: Option<&Path>) -> Option<String> {
    let output = build_git_command(repo_dir, args, isolated_home)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::path::Path;

    use super::build_git_command;

    #[test]
    fn isolated_git_command_scrubs_host_git_env_vars() {
        let repo_dir = Path::new("/tmp/tasks-repo");
        let home_dir = Path::new("/tmp/tasks-home");
        let cmd = build_git_command(repo_dir, &["status"], Some(home_dir));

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
        assert_eq!(
            envs.get(OsStr::new("GIT_CEILING_DIRECTORIES")),
            Some(&Some(OsString::from("/tmp")))
        );

        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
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
        ] {
            assert_eq!(
                envs.get(OsStr::new(var)),
                Some(&None),
                "expected {var} to be removed"
            );
        }

        // When repo_dir has no parent, GIT_CEILING_DIRECTORIES stays removed.
        let root_cmd = build_git_command(Path::new("/"), &["status"], Some(home_dir));
        let root_envs: HashMap<OsString, Option<OsString>> = root_cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect();
        assert_eq!(
            root_envs.get(OsStr::new("GIT_CEILING_DIRECTORIES")),
            Some(&None)
        );
    }
}
