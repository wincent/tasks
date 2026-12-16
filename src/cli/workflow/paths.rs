use std::fs;
use std::path::{Path, PathBuf};

use crate::discovery::{DiscoveryEnv, lexically_clean};

/// Best-effort canonicalization that resolves symlinks in the deepest existing
/// ancestor when `path` itself does not exist on disk.
pub(crate) fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let clean = lexically_clean(path);
    if let Ok(c) = fs::canonicalize(&clean) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = clean.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
        if let Ok(mut canon) = fs::canonicalize(cur) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
    }
    clean
}

fn add_dir_prefix(prefixes: &mut Vec<String>, dir: &Path) {
    if dir.as_os_str().is_empty() || !dir.is_absolute() {
        return;
    }
    let clean = lexically_clean(dir);
    if clean == Path::new("/") {
        return;
    }
    let s = clean.to_string_lossy().into_owned();
    if !prefixes.contains(&s) {
        prefixes.push(s);
    }
}

/// Abbreviates runtime `$HOME` (and its symlink-resolved canonical target) to
/// `~` for human-readable output.
#[derive(Debug, Clone, Default)]
pub struct HomeAbbreviator {
    prefixes: Vec<String>,
}

impl HomeAbbreviator {
    pub fn new(home: Option<&Path>) -> Self {
        let mut prefixes = Vec::new();
        if let Some(h) = home {
            add_dir_prefix(&mut prefixes, h);
            if let Some(first) = prefixes.first().cloned() {
                let resolved = canonicalize_best_effort(Path::new(&first));
                add_dir_prefix(&mut prefixes, &resolved);
            }
        }
        Self { prefixes }
    }

    pub(crate) fn abbreviate(&self, path: &str) -> String {
        for home in &self.prefixes {
            if path == home {
                return "~".to_string();
            }
            if let Some(after) = path.strip_prefix(home.as_str()) {
                if after.starts_with('/') {
                    let rest = after.trim_start_matches('/');
                    if rest.is_empty() {
                        return "~".to_string();
                    }
                    return format!("~/{rest}");
                }
            }
        }
        path.to_owned()
    }
}

fn relative_strict_descendant(clean_target: &str, cwd_prefixes: &[String]) -> Option<String> {
    for cwd in cwd_prefixes {
        if let Some(after) = clean_target.strip_prefix(cwd.as_str()) {
            if let Some(rest) = after.strip_prefix('/') {
                if !rest.is_empty() {
                    if rest.contains('/') {
                        return Some(rest.to_owned());
                    }
                    return Some(format!("./{rest}"));
                }
            }
        }
    }
    None
}

/// Shared human-facing CLI path formatter:
///
/// 1. Strict descendants of `cwd` (no leading `..`) are formatted relative to
///    `cwd`, omitting `./` when the relative path has multiple components and
///    prefixing `./` for a single-component relative path.
/// 2. All other paths fall back to `$HOME` (`~` / `~/...`) abbreviation,
///    leaving paths outside `$HOME` as full absolute paths.
#[derive(Debug, Clone, Default)]
pub struct PathFormatter {
    cwd_prefixes: Vec<String>,
    home: HomeAbbreviator,
}

impl PathFormatter {
    pub fn new(cwd: Option<&Path>, home: Option<&Path>) -> Self {
        let mut cwd_prefixes = Vec::new();
        if let Some(c) = cwd {
            add_dir_prefix(&mut cwd_prefixes, c);
            if let Some(first) = cwd_prefixes.first().cloned() {
                let resolved = canonicalize_best_effort(Path::new(&first));
                add_dir_prefix(&mut cwd_prefixes, &resolved);
            }
        }
        Self {
            cwd_prefixes,
            home: HomeAbbreviator::new(home),
        }
    }

    pub(crate) fn for_env(cwd: &Path, env: &DiscoveryEnv) -> Self {
        Self::new(Some(cwd), env.home.as_deref())
    }

    pub fn format(&self, path: &str) -> String {
        let p = Path::new(path);
        if !p.is_absolute() {
            return path.to_owned();
        }
        let clean = lexically_clean(p);
        let clean_str = clean.to_string_lossy();
        let mut resolved_cache: Option<PathBuf> = None;
        if !self.cwd_prefixes.is_empty() {
            if let Some(rel) = relative_strict_descendant(&clean_str, &self.cwd_prefixes) {
                return rel;
            }
            let resolved = lexically_clean(&canonicalize_best_effort(&clean));
            if resolved != clean {
                let resolved_str = resolved.to_string_lossy();
                if let Some(rel) = relative_strict_descendant(&resolved_str, &self.cwd_prefixes) {
                    return rel;
                }
                resolved_cache = Some(resolved);
            }
        }
        let abbr = self.home.abbreviate(&clean_str);
        if abbr != clean_str {
            return abbr;
        }
        if !self.home.prefixes.is_empty() {
            let resolved = resolved_cache
                .unwrap_or_else(|| lexically_clean(&canonicalize_best_effort(&clean)));
            if resolved != clean {
                let resolved_str = resolved.to_string_lossy();
                let resolved_abbr = self.home.abbreviate(&resolved_str);
                if resolved_abbr != resolved_str {
                    return resolved_abbr;
                }
            }
        }
        clean_str.into_owned()
    }

    pub(crate) fn format_path(&self, path: &Path) -> String {
        self.format(&path.to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn home_abbreviator_matches_go_cases() {
        for (home, path, want) in [
            (
                "/Users/alice",
                "/Users/alice/code/tasks/.agent-worktrees/tasks-306",
                "~/code/tasks/.agent-worktrees/tasks-306",
            ),
            (
                "/Users/alice",
                "/Users/alice/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
                "~/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
            ),
            ("/Users/alice", "/Users/alice", "~"),
            ("/Users/alice", "/Users/alice/", "~"),
            ("/Users/alice/", "/Users/alice/checkout", "~/checkout"),
            ("/Users/alice", "/Users/alice//checkout", "~/checkout"),
            (
                "/Users/alice",
                "/Users/alice2/checkout",
                "/Users/alice2/checkout",
            ),
            ("/Users/alice", "/tmp/checkout", "/tmp/checkout"),
            ("", "/Users/alice/checkout", "/Users/alice/checkout"),
            ("/", "/tmp/checkout", "/tmp/checkout"),
            ("///", "/", "/"),
            (
                "relative/home",
                "relative/home/checkout",
                "relative/home/checkout",
            ),
        ] {
            let abbr = HomeAbbreviator::new(Some(Path::new(home)));
            assert_eq!(
                abbr.abbreviate(path),
                want,
                "abbreviate({path:?}) with home {home:?}"
            );
        }

        // Unset HOME leaves paths untouched.
        assert_eq!(
            HomeAbbreviator::new(None).abbreviate("/Users/alice/checkout"),
            "/Users/alice/checkout"
        );

        // Symlinked home abbreviates both literal and resolved prefixes.
        let tmp = TempDir::new().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let real_home = base.join("real-home");
        fs::create_dir(&real_home).unwrap();
        let link_home = base.join("link-home");
        symlink(&real_home, &link_home).unwrap();

        let abbr = HomeAbbreviator::new(Some(&link_home));
        assert_eq!(
            abbr.abbreviate(&link_home.join(".pi/session.jsonl").to_string_lossy()),
            "~/.pi/session.jsonl"
        );
        assert_eq!(
            abbr.abbreviate(&real_home.join("code/wt").to_string_lossy()),
            "~/code/wt"
        );
        assert_eq!(abbr.abbreviate(&link_home.to_string_lossy()), "~");
        assert_eq!(abbr.abbreviate(&real_home.to_string_lossy()), "~");
        let sibling = base.join("real-home-other/wt");
        assert_eq!(
            abbr.abbreviate(&sibling.to_string_lossy()),
            sibling.to_string_lossy()
        );

        // Symlinked home pointing to "/" is ignored.
        let root_link = tmp.path().join("root-link");
        symlink(Path::new("/"), &root_link).unwrap();
        assert_eq!(
            HomeAbbreviator::new(Some(&root_link)).abbreviate("/tmp/checkout"),
            "/tmp/checkout"
        );
    }

    #[test]
    fn path_formatter_relativizes_strict_descendants_and_falls_back_to_home() {
        let fmt = PathFormatter::new(
            Some(Path::new("/Users/alice/code/project")),
            Some(Path::new("/Users/alice")),
        );

        // Multi-component strict descendants omit leading "./".
        assert_eq!(
            fmt.format("/Users/alice/code/project/.agent-worktrees/project-571-945057663"),
            ".agent-worktrees/project-571-945057663"
        );
        assert_eq!(
            fmt.format("/Users/alice/code/project/.git/tasks/run-571.log"),
            ".git/tasks/run-571.log"
        );
        assert_eq!(
            fmt.format("/Users/alice/code/project/.agent-worktrees/project-571/"),
            ".agent-worktrees/project-571"
        );

        // Single-component strict descendants include leading "./".
        assert_eq!(fmt.format("/Users/alice/code/project/wt-1"), "./wt-1");
        assert_eq!(fmt.format("/Users/alice/code/project/wt-1/"), "./wt-1");
        assert_eq!(
            fmt.format("/Users/alice/code/project/sub/../wt-1"),
            "./wt-1"
        );

        // Equal to cwd is NOT a strict descendant -> falls back to $HOME.
        assert_eq!(fmt.format("/Users/alice/code/project"), "~/code/project");
        assert_eq!(fmt.format("/Users/alice/code/project/"), "~/code/project");
        assert_eq!(fmt.format("/Users/alice/code/project/."), "~/code/project");

        // Paths outside cwd fall back to $HOME abbreviation.
        assert_eq!(
            fmt.format("/Users/alice/.pi/agent/sessions/dev.wincent.tasks/63c94f77.jsonl"),
            "~/.pi/agent/sessions/dev.wincent.tasks/63c94f77.jsonl"
        );
        assert_eq!(
            fmt.format("/Users/alice/code/project-other/wt"),
            "~/code/project-other/wt"
        );
        assert_eq!(
            fmt.format("/Users/alice/code/project/../sibling/wt"),
            "~/code/sibling/wt"
        );
        assert_eq!(fmt.format("/Users/alice"), "~");

        // Paths outside $HOME remain full absolute paths.
        assert_eq!(fmt.format("/tmp/custom-wt"), "/tmp/custom-wt");

        // Non-absolute strings pass through untouched.
        assert_eq!(fmt.format(""), "");
        assert_eq!(fmt.format("the task branch"), "the task branch");
        assert_eq!(fmt.format("rel/path"), "rel/path");

        // Invoked from a subdirectory: sibling worktree outside cwd falls back to ~/.
        let sub = PathFormatter::new(
            Some(Path::new("/Users/alice/code/project/src")),
            Some(Path::new("/Users/alice")),
        );
        assert_eq!(
            sub.format("/Users/alice/code/project/.agent-worktrees/project-1"),
            "~/code/project/.agent-worktrees/project-1"
        );

        // Unset HOME and root cwd leave external paths absolute.
        let no_home = PathFormatter::new(Some(Path::new("/Users/alice/code/project")), None);
        assert_eq!(
            no_home.format("/Users/alice/code/project/.agent-worktrees/wt"),
            ".agent-worktrees/wt"
        );
        assert_eq!(
            no_home.format("/Users/alice/.pi/session.jsonl"),
            "/Users/alice/.pi/session.jsonl"
        );

        let root_cwd = PathFormatter::new(Some(Path::new("/")), Some(Path::new("/Users/alice")));
        assert_eq!(root_cwd.format("/tmp/custom-wt"), "/tmp/custom-wt");
        assert_eq!(root_cwd.format("/Users/alice/wt"), "~/wt");
    }

    #[test]
    fn path_formatter_handles_symlinked_cwd_home_and_targets() {
        let tmp = TempDir::new().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let real_home = base.join("real-home");
        let real_repo = real_home.join("repo");
        let wt_dir = real_repo.join(".agent-worktrees").join("wt-1");
        let single_wt = real_repo.join("wt-single");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::create_dir_all(&single_wt).unwrap();

        let link_home = base.join("link-home");
        symlink(&real_home, &link_home).unwrap();
        let link_repo = base.join("link-repo");
        symlink(&real_repo, &link_repo).unwrap();

        // Symlinked cwd with canonical target (and vice versa).
        let fmt_link_cwd = PathFormatter::new(Some(&link_repo), Some(&link_home));
        assert_eq!(fmt_link_cwd.format_path(&wt_dir), ".agent-worktrees/wt-1");
        assert_eq!(fmt_link_cwd.format_path(&single_wt), "./wt-single");
        assert_eq!(
            fmt_link_cwd.format_path(&link_repo.join(".agent-worktrees/nonexistent")),
            ".agent-worktrees/nonexistent"
        );
        assert_eq!(fmt_link_cwd.format_path(&real_repo), "~/repo");
        assert_eq!(fmt_link_cwd.format_path(&link_repo), "~/repo");

        // Canonical cwd with symlinked target (existing and non-existing leaf).
        let fmt_real_cwd = PathFormatter::new(Some(&real_repo), Some(&real_home));
        assert_eq!(
            fmt_real_cwd.format_path(&link_repo.join(".agent-worktrees/wt-1")),
            ".agent-worktrees/wt-1"
        );
        assert_eq!(
            fmt_real_cwd.format_path(&link_repo.join("future-wt")),
            "./future-wt"
        );
        assert_eq!(
            fmt_real_cwd.format_path(&link_home.join(".pi/session.jsonl")),
            "~/.pi/session.jsonl"
        );

        // Symlinked cwd pointing to "/" is ignored.
        let root_link = base.join("root-link");
        symlink(Path::new("/"), &root_link).unwrap();
        let fmt_root = PathFormatter::new(Some(&root_link), Some(&real_home));
        assert_eq!(fmt_root.format("/tmp/custom-wt"), "/tmp/custom-wt");
    }
}
