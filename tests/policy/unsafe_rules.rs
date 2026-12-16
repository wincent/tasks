use std::collections::{BTreeMap, BTreeSet};

use crate::lexer::{
    Token, TokenKind, as_file_refs, assert_no_violations, collect_rs_files,
    collect_top_level_rs_files, find_matching_delim, load_repo_files, repo_root,
    scan_until_semicolon, skip_outer_attributes, skip_visibility, tokenize,
};

// ---------------------------------------------------------------------------
// ADR-0014 crate-root #![deny(unsafe_code)] / #![forbid(unsafe_code)]
// ---------------------------------------------------------------------------

fn has_crate_root_deny_unsafe_code(src: &str) -> bool {
    let tokens = tokenize(src);
    let mut brace_depth = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('{') {
            brace_depth += 1;
        } else if tokens[idx].is_punct('}') {
            brace_depth = brace_depth.saturating_sub(1);
        } else if brace_depth == 0
            && idx + 2 < tokens.len()
            && tokens[idx].is_punct('#')
            && tokens[idx + 1].is_punct('!')
            && tokens[idx + 2].is_punct('[')
        {
            if let Some(close_bracket) = find_matching_delim(&tokens, idx + 2) {
                let inner = &tokens[idx + 3..close_bracket];
                if inner.len() >= 4
                    && (inner[0].is_ident(src, "deny") || inner[0].is_ident(src, "forbid"))
                    && inner[1].is_punct('(')
                    && inner.last().is_some_and(|t| t.is_punct(')'))
                    && inner[2..inner.len() - 1]
                        .iter()
                        .any(|t| t.is_ident(src, "unsafe_code"))
                {
                    return true;
                }
                idx = close_bracket + 1;
                continue;
            }
        }
        idx += 1;
    }
    false
}

fn check_crate_roots_deny_unsafe_code(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        if !has_crate_root_deny_unsafe_code(src) {
            violations.push(format!(
                "{path}:1: missing crate-root `#![deny(unsafe_code)]` or `#![forbid(unsafe_code)]` (ADR-0014)"
            ));
        }
    }
    violations
}

// ---------------------------------------------------------------------------
// ADR-0014 unsafe_code allow/expect allowlist
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnsafeCodeAllowSite {
    path: String,
    line: usize,
    target: String,
}

fn find_unsafe_code_allow_sites(path: &str, src: &str) -> Vec<UnsafeCodeAllowSite> {
    let tokens = tokenize(src);
    let mut sites = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('#') {
            let (is_inner, open_bracket) = if tokens.get(idx + 1).is_some_and(|t| t.is_punct('!'))
                && tokens.get(idx + 2).is_some_and(|t| t.is_punct('['))
            {
                (true, idx + 2)
            } else if tokens.get(idx + 1).is_some_and(|t| t.is_punct('[')) {
                (false, idx + 1)
            } else {
                idx += 1;
                continue;
            };
            if let Some(close_bracket) = find_matching_delim(&tokens, open_bracket) {
                let inner = &tokens[open_bracket + 1..close_bracket];
                if let Some(line) = find_allow_or_expect_unsafe_code_line(inner, src) {
                    let target = if is_inner {
                        "inner".to_string()
                    } else {
                        classify_unsafe_code_target(&tokens, src, close_bracket + 1)
                    };
                    sites.push(UnsafeCodeAllowSite {
                        path: path.to_string(),
                        line,
                        target,
                    });
                }
                idx = close_bracket + 1;
                continue;
            }
        }
        idx += 1;
    }
    sites
}

fn find_allow_or_expect_unsafe_code_line(inner: &[Token], src: &str) -> Option<usize> {
    for i in 0..inner.len() {
        if (inner[i].is_ident(src, "allow") || inner[i].is_ident(src, "expect"))
            && inner.get(i + 1).is_some_and(|t| t.is_punct('('))
        {
            if let Some(close) = find_matching_delim(inner, i + 1) {
                for tok in &inner[i + 2..close] {
                    if tok.is_ident(src, "unsafe_code") {
                        return Some(tok.line);
                    }
                }
            }
        }
    }
    None
}

fn classify_unsafe_code_target(tokens: &[Token], src: &str, after_attr: usize) -> String {
    let item_start = skip_outer_attributes(tokens, after_attr);
    let after_vis = skip_visibility(tokens, src, item_start);
    if tokens
        .get(after_vis)
        .is_some_and(|t| t.is_ident(src, "mod"))
    {
        if let Some(name) = tokens.get(after_vis + 1) {
            if name.kind == TokenKind::Ident {
                return format!("mod {}", name.text(src));
            }
        }
    }
    if tokens.get(after_vis).is_some_and(|t| t.is_ident(src, "fn")) {
        if let Some(name) = tokens.get(after_vis + 1) {
            if name.kind == TokenKind::Ident {
                return format!("fn {}", name.text(src));
            }
        }
    }
    if tokens
        .get(item_start)
        .is_some_and(|t| t.is_ident(src, "let"))
    {
        let stmt_end = scan_until_semicolon(tokens, item_start);
        if stmt_end < tokens.len()
            && tokens[stmt_end].is_punct(';')
            && tokens[item_start..=stmt_end]
                .iter()
                .any(|t| t.is_ident(src, "adopt_inherited_ready_fd"))
        {
            return "adopt_inherited_ready_fd".to_string();
        }
    }
    "other".to_string()
}

fn check_unsafe_code_allowlist(files: &[(&str, &str)], allowlist: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    let mut expected_counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for &(p, t) in allowlist {
        *expected_counts.entry((p, t)).or_insert(0) += 1;
    }

    let mut actual_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for &(path, src) in files {
        for site in find_unsafe_code_allow_sites(path, src) {
            let key = (site.path.as_str(), site.target.as_str());
            if !expected_counts.contains_key(&key) {
                violations.push(format!(
                    "{}:{}: unauthorized allow/expect(unsafe_code) on `{}` (ADR-0014)",
                    site.path, site.line, site.target
                ));
            } else {
                *actual_counts
                    .entry((site.path.clone(), site.target.clone()))
                    .or_insert(0) += 1;
            }
        }
    }

    for (&(path, target), &expected) in &expected_counts {
        let actual = actual_counts
            .get(&(path.to_string(), target.to_string()))
            .copied()
            .unwrap_or(0);
        if actual != expected {
            violations.push(format!(
                "{path}: expected {expected} allow/expect(unsafe_code) site(s) on `{target}`, found {actual} (update allowlist in tests/policy/unsafe_rules.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// ADR-0014 unsafe impl Send / Sync allowlist
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnsafeImplSite {
    path: String,
    line: usize,
    trait_name: String,
    type_name: String,
}

fn find_unsafe_send_sync_impls(path: &str, src: &str) -> Vec<UnsafeImplSite> {
    let tokens = tokenize(src);
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx + 1 < tokens.len() {
        if tokens[idx].is_ident(src, "unsafe") && tokens[idx + 1].is_ident(src, "impl") {
            let line = tokens[idx].line;
            let mut cur = idx + 2;
            cur = skip_generic_angle_brackets(&tokens, cur);
            let mut last_trait_ident = None;
            while cur < tokens.len()
                && !tokens[cur].is_ident(src, "for")
                && !tokens[cur].is_punct('{')
                && !tokens[cur].is_punct(';')
            {
                if tokens[cur].kind == TokenKind::Ident {
                    last_trait_ident = Some(tokens[cur].text(src));
                }
                cur += 1;
            }
            if matches!(last_trait_ident, Some("Send" | "Sync"))
                && tokens.get(cur).is_some_and(|t| t.is_ident(src, "for"))
            {
                let mut type_parts = Vec::new();
                cur += 1;
                while cur < tokens.len()
                    && !tokens[cur].is_punct('{')
                    && !tokens[cur].is_punct('<')
                    && !tokens[cur].is_ident(src, "where")
                {
                    type_parts.push(tokens[cur].text(src));
                    cur += 1;
                }
                out.push(UnsafeImplSite {
                    path: path.to_string(),
                    line,
                    trait_name: last_trait_ident.unwrap().to_string(),
                    type_name: type_parts.join(""),
                });
            }
        }
        idx += 1;
    }
    out
}

fn skip_generic_angle_brackets(tokens: &[Token], mut idx: usize) -> usize {
    if !tokens.get(idx).is_some_and(|t| t.is_punct('<')) {
        return idx;
    }
    let mut depth = 0usize;
    while idx < tokens.len() {
        let is_arrow = idx > 0
            && tokens[idx].is_punct('>')
            && tokens[idx - 1].is_punct('-')
            && tokens[idx - 1].end == tokens[idx].start;
        if tokens[idx].is_punct('<') {
            depth += 1;
        } else if tokens[idx].is_punct('>') && !is_arrow {
            depth -= 1;
            if depth == 0 {
                return idx + 1;
            }
        }
        idx += 1;
    }
    idx
}

fn check_unsafe_send_sync_allowlist(
    files: &[(&str, &str)],
    allowlist: &[(&str, &str, &str)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let expected: BTreeSet<(&str, &str, &str)> = allowlist.iter().copied().collect();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

    for &(path, src) in files {
        for site in find_unsafe_send_sync_impls(path, src) {
            let key = (
                site.path.as_str(),
                site.trait_name.as_str(),
                site.type_name.as_str(),
            );
            if !expected.contains(&key) {
                violations.push(format!(
                    "{}:{}: unauthorized `unsafe impl {} for {}` (ADR-0014 permits only PreparedExec in src/sys/process.rs)",
                    site.path, site.line, site.trait_name, site.type_name
                ));
            } else {
                seen.insert((site.path, site.trait_name, site.type_name));
            }
        }
    }

    for &(path, tr, ty) in &expected {
        if !seen.contains(&(path.to_string(), tr.to_string(), ty.to_string())) {
            violations.push(format!(
                "{path}: allowlisted `unsafe impl {tr} for {ty}` was not found (prune stale allowlist entry in tests/policy/unsafe_rules.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// ADR-0014 `extern` block allowlist
// ---------------------------------------------------------------------------

const ALLOWED_EXTERN_BLOCKS: &[(&str, usize)] = &[("src/sys/mod.rs", 1)];

fn find_extern_block_lines(src: &str) -> Vec<usize> {
    let tokens = tokenize(src);
    let mut lines = Vec::new();
    for idx in 0..tokens.len() {
        if !tokens[idx].is_ident(src, "extern") {
            continue;
        }
        let is_block = match tokens.get(idx + 1) {
            Some(next) if next.is_punct('{') => true,
            Some(next) if next.kind == TokenKind::Literal => {
                tokens.get(idx + 2).is_some_and(|t| t.is_punct('{'))
            }
            _ => false,
        };
        if is_block {
            lines.push(tokens[idx].line);
        }
    }
    lines
}

fn check_extern_block_allowlist(
    files: &[(&str, &str)],
    allowlist: &[(&str, usize)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let expected: BTreeMap<&str, usize> = allowlist.iter().copied().collect();
    let mut actual_counts: BTreeMap<&str, usize> = BTreeMap::new();

    for &(path, src) in files {
        let hit_lines = find_extern_block_lines(src);
        if hit_lines.is_empty() {
            continue;
        }
        actual_counts.insert(path, hit_lines.len());
        match expected.get(path).copied() {
            Some(allowed) if hit_lines.len() == allowed => {}
            Some(allowed) if hit_lines.len() > allowed => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: `extern` foreign-function block count exceeds allowlist ({allowed}) (ADR-0014)"
                    ));
                }
            }
            Some(_) => {}
            None => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: unauthorized `extern` foreign-function block outside `src/sys/mod.rs` (ADR-0014)"
                    ));
                }
            }
        }
    }

    for (&path, &exp) in &expected {
        let actual = actual_counts.get(path).copied().unwrap_or(0);
        if actual < exp {
            violations.push(format!(
                "{path}: expected {exp} `extern` block(s), found {actual} (prune or update ALLOWED_EXTERN_BLOCKS in tests/policy/unsafe_rules.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

#[test]
fn policy_crate_roots_deny_unsafe_code() {
    let root = repo_root();
    let mut paths = vec![
        "build.rs".to_string(),
        "src/lib.rs".to_string(),
        "src/main.rs".to_string(),
        "tests/fixtures/mod.rs".to_string(),
    ];
    paths.extend(collect_top_level_rs_files(&root, "tests"));
    assert!(
        paths.iter().any(|p| p == "tests/policy.rs"),
        "expected tests/policy.rs to be discovered dynamically among tests/*.rs"
    );

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);
    assert_no_violations(
        "ADR-0014 crate-root #![deny(unsafe_code)] / #![forbid(unsafe_code)]",
        &check_crate_roots_deny_unsafe_code(&refs),
    );
}

#[test]
fn policy_unsafe_code_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    let allowlist = [
        ("src/lib.rs", "mod sys"),
        ("src/lib.rs", "mod test_common"),
        ("src/main.rs", "adopt_inherited_ready_fd"),
        ("tests/integration.rs", "mod common"),
    ];

    assert_no_violations(
        "ADR-0014 unsafe_code allow/expect allowlist",
        &check_unsafe_code_allowlist(&refs, &allowlist),
    );
}

#[test]
fn policy_unsafe_send_sync_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    let allowlist = [
        ("src/sys/process.rs", "Send", "PreparedExec"),
        ("src/sys/process.rs", "Sync", "PreparedExec"),
    ];

    assert_no_violations(
        "ADR-0014 unsafe impl Send/Sync allowlist",
        &check_unsafe_send_sync_allowlist(&refs, &allowlist),
    );
}

#[test]
fn policy_extern_block_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0014 extern block allowlist",
        &check_extern_block_allowlist(&refs, ALLOWED_EXTERN_BLOCKS),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_crate_root_deny_unsafe_code() {
    let good_deny = "#![deny(unsafe_code)]\nfn main() {}\n";
    assert!(check_crate_roots_deny_unsafe_code(&[("src/main.rs", good_deny)]).is_empty());

    let good_forbid = "#![forbid(unsafe_code)]\nfn main() {}\n";
    assert!(check_crate_roots_deny_unsafe_code(&[("build.rs", good_forbid)]).is_empty());

    let only_in_comment =
        "// #![deny(unsafe_code)]\nconst S: &str = \"#![forbid(unsafe_code)]\";\n";
    let violations = check_crate_roots_deny_unsafe_code(&[("tests/new.rs", only_in_comment)]);
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("tests/new.rs:1"),
        "got: {violations:?}"
    );

    let nested_in_mod = "mod inner {\n    #![deny(unsafe_code)]\n}\n";
    let nested_violations =
        check_crate_roots_deny_unsafe_code(&[("tests/nested.rs", nested_in_mod)]);
    assert_eq!(nested_violations.len(), 1);
}

#[test]
fn self_test_unsafe_code_allow_and_expect_sites() {
    let pre_598 = r#"
#![deny(unsafe_code)]
#[allow(unsafe_code)]
pub(crate) mod sys;
#[cfg(test)]
#[allow(unsafe_code)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;
"#;
    let post_598 = r#"
#![deny(unsafe_code)]
#[expect(
    unsafe_code,
    reason = "centralized POSIX/libc FFI boundary per ADR-0014"
)]
pub(crate) mod sys;
#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "shared test-only POSIX PTY/FIFO/signal harness per ADR-0014"
)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;
"#;
    let allowlist = [("src/lib.rs", "mod sys"), ("src/lib.rs", "mod test_common")];
    assert!(check_unsafe_code_allowlist(&[("src/lib.rs", pre_598)], &allowlist).is_empty());
    assert!(check_unsafe_code_allowlist(&[("src/lib.rs", post_598)], &allowlist).is_empty());

    let bad = "fn ok() {}\n\n#[expect(\n    unsafe_code,\n    reason = \"rogue\"\n)]\nmod rogue;\n";
    let violations = check_unsafe_code_allowlist(&[("src/rogue.rs", bad)], &[]);
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("src/rogue.rs:4"),
        "expected file:line diagnostic, got: {violations:?}"
    );

    let bad_inner = "#![allow(unsafe_code)]\n";
    let inner_violations = check_unsafe_code_allowlist(&[("src/inner.rs", bad_inner)], &[]);
    assert_eq!(inner_violations.len(), 1);
    assert!(inner_violations[0].contains("src/inner.rs:1"));

    let bad_fn_main = "#[expect(unsafe_code, reason = \"too wide\")]\nfn main() {\n    let _ = unsafe { adopt_inherited_ready_fd(3) };\n}\n";
    let main_violations = check_unsafe_code_allowlist(
        &[("src/main.rs", bad_fn_main)],
        &[("src/main.rs", "adopt_inherited_ready_fd")],
    );
    assert!(
        main_violations
            .iter()
            .any(|v| v.contains("src/main.rs:1") && v.contains("fn main")),
        "expected fn main violation, got: {main_violations:?}"
    );
}

#[test]
fn self_test_unsafe_impl_send_sync() {
    let ok = "struct PreparedExec;\nunsafe impl Send for PreparedExec {}\nunsafe impl Sync for PreparedExec {}\n";
    let allow = [
        ("src/sys/process.rs", "Send", "PreparedExec"),
        ("src/sys/process.rs", "Sync", "PreparedExec"),
    ];
    assert!(check_unsafe_send_sync_allowlist(&[("src/sys/process.rs", ok)], &allow).is_empty());

    let bad = "struct Rogue<T>(T);\n/* comment */\nunsafe impl<T: Fn() -> usize> core::marker::Send for Rogue<T> {}\n";
    let violations = check_unsafe_send_sync_allowlist(&[("src/rogue.rs", bad)], &[]);
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("src/rogue.rs:3"),
        "expected file:line diagnostic, got: {violations:?}"
    );
}

#[test]
fn self_test_extern_block_allowlist() {
    let good = r##"
extern crate std as my_std;
extern "C" fn signal_handler(_sig: i32) {}
unsafe extern "C" fn other_cb() {}
// extern "C" { fn fake_in_comment(); }
const S: &str = r#"unsafe extern "C" { fn fake_in_string(); }"#;
fn f() {
    unsafe extern "C" {
        fn tzset();
    }
}
"##;
    assert!(
        check_extern_block_allowlist(&[("src/sys/mod.rs", good)], &[("src/sys/mod.rs", 1)])
            .is_empty()
    );

    let bad = r#"
extern "C" {
    fn rogue_c();
}
extern {
    fn rogue_default();
}
"#;
    let violations =
        check_extern_block_allowlist(&[("src/rogue.rs", bad)], &[("src/sys/mod.rs", 1)]);
    assert_eq!(violations.len(), 3, "got: {violations:?}");
    assert!(violations.iter().any(|v| v.contains("src/rogue.rs:2")));
    assert!(violations.iter().any(|v| v.contains("src/rogue.rs:5")));
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/sys/mod.rs") && v.contains("found 0"))
    );
}
