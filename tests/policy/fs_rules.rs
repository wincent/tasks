use std::collections::BTreeMap;

use crate::cfg_test::{byte_in_spans, cfg_test_byte_spans, find_standalone_cfg_test_files};
use crate::lexer::{
    Token, as_file_refs, assert_no_violations, collect_rs_files, load_repo_files, repo_root,
    tokenize,
};

// ---------------------------------------------------------------------------
// ADR-0008 / ADR-0010 production raw fs I/O allowlist
// ---------------------------------------------------------------------------

const ALLOWED_PROD_RAW_FS_IO: &[(&str, usize)] = &[
    ("src/cli/workflow/sessions.rs", 1),
    ("src/cli/workflow/worktrees.rs", 1),
    ("src/safe_fs.rs", 2),
];

fn is_call_at(tokens: &[Token], fn_idx: usize) -> bool {
    if tokens.get(fn_idx + 1).is_some_and(|t| t.is_punct('(')) {
        return true;
    }
    if tokens.get(fn_idx + 1).is_some_and(|t| t.is_punct(':'))
        && tokens.get(fn_idx + 2).is_some_and(|t| t.is_punct(':'))
        && tokens.get(fn_idx + 3).is_some_and(|t| t.is_punct('<'))
    {
        let mut depth = 0usize;
        let mut cur = fn_idx + 3;
        while cur < tokens.len() {
            let is_arrow = cur > 0
                && tokens[cur].is_punct('>')
                && tokens[cur - 1].is_punct('-')
                && tokens[cur - 1].end == tokens[cur].start;
            if tokens[cur].is_punct('<') {
                depth += 1;
            } else if tokens[cur].is_punct('>') && !is_arrow {
                depth -= 1;
                if depth == 0 {
                    return tokens.get(cur + 1).is_some_and(|t| t.is_punct('('));
                }
            }
            cur += 1;
        }
    }
    false
}

fn is_std_or_bare_fs(tokens: &[Token], src: &str, fs_idx: usize) -> bool {
    if fs_idx == 0 {
        return true;
    }
    if tokens[fs_idx - 1].is_punct('.') {
        return false;
    }
    if fs_idx >= 2 && tokens[fs_idx - 1].is_punct(':') && tokens[fs_idx - 2].is_punct(':') {
        let Some(std_idx) = fs_idx.checked_sub(3) else {
            return false;
        };
        if !tokens[std_idx].is_ident(src, "std") {
            return false;
        }
        if std_idx == 0 {
            return true;
        }
        if tokens[std_idx - 1].is_punct('.') {
            return false;
        }
        if std_idx >= 2 && tokens[std_idx - 1].is_punct(':') && tokens[std_idx - 2].is_punct(':') {
            // Allow root-anchored `::std::fs::...` (including after keywords like `return`),
            // reject module-qualified `foo::std::fs::...`.
            return std_idx == 2
                || tokens[std_idx - 3].kind != crate::lexer::TokenKind::Ident
                || matches!(
                    tokens[std_idx - 3].text(src),
                    "return" | "break" | "in" | "match" | "if" | "while" | "for" | "yield" | "else"
                );
        }
        return true;
    }
    true
}

fn match_raw_fs_call(tokens: &[Token], src: &str, fn_idx: usize) -> Option<&'static str> {
    if fn_idx < 3
        || !tokens[fn_idx - 1].is_punct(':')
        || !tokens[fn_idx - 2].is_punct(':')
        || !is_call_at(tokens, fn_idx)
    {
        return None;
    }
    let parent_idx = fn_idx - 3;
    match tokens[fn_idx].text(src) {
        "read"
            if tokens[parent_idx].is_ident(src, "fs")
                && is_std_or_bare_fs(tokens, src, parent_idx) =>
        {
            Some("fs::read")
        }
        "read_to_string"
            if tokens[parent_idx].is_ident(src, "fs")
                && is_std_or_bare_fs(tokens, src, parent_idx) =>
        {
            Some("fs::read_to_string")
        }
        "write"
            if tokens[parent_idx].is_ident(src, "fs")
                && is_std_or_bare_fs(tokens, src, parent_idx) =>
        {
            Some("fs::write")
        }
        "open" | "create" if tokens[parent_idx].is_ident(src, "File") => {
            let label = if tokens[fn_idx].is_ident(src, "open") {
                "File::open"
            } else {
                "File::create"
            };
            if parent_idx == 0 {
                return Some(label);
            }
            if tokens[parent_idx - 1].is_punct('.') {
                return None;
            }
            if parent_idx >= 2
                && tokens[parent_idx - 1].is_punct(':')
                && tokens[parent_idx - 2].is_punct(':')
            {
                let fs_idx = parent_idx.checked_sub(3)?;
                if tokens[fs_idx].is_ident(src, "fs") && is_std_or_bare_fs(tokens, src, fs_idx) {
                    return Some(label);
                }
                return None;
            }
            Some(label)
        }
        _ => None,
    }
}

fn find_prod_raw_fs_calls(src: &str) -> Vec<(usize, &'static str)> {
    let tokens = tokenize(src);
    let cfg_test_spans = cfg_test_byte_spans(src, &tokens);
    let mut hits = Vec::new();

    for idx in 0..tokens.len() {
        if byte_in_spans(tokens[idx].start, &cfg_test_spans) {
            continue;
        }
        if let Some(call) = match_raw_fs_call(&tokens, src, idx) {
            hits.push((tokens[idx].line, call));
        }
    }

    hits
}

fn check_prod_raw_fs_io_allowlist(
    src_files: &[(&str, &str)],
    allowlist: &[(&str, usize)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let standalone_test_files = find_standalone_cfg_test_files(src_files);
    let expected: BTreeMap<&str, usize> = allowlist.iter().copied().collect();
    let mut actual_counts: BTreeMap<&str, usize> = BTreeMap::new();

    for &(path, src) in src_files {
        if standalone_test_files.contains(path) {
            continue;
        }
        let hits = find_prod_raw_fs_calls(src);
        if hits.is_empty() {
            continue;
        }
        actual_counts.insert(path, hits.len());
        match expected.get(path).copied() {
            Some(limit) if hits.len() == limit => {}
            Some(limit) if hits.len() > limit => {
                for (line, call) in hits {
                    violations.push(format!(
                        "{path}:{line}: production raw fs I/O count ({}) exceeds allowlist ({limit}) (`{call}`); use bounded/no-follow helpers in `crate::safe_fs` or `crate::state::atomic_write` instead (ADR-0008 / ADR-0010)",
                        actual_counts[path]
                    ));
                }
            }
            Some(_) => {}
            None => {
                for (line, call) in hits {
                    violations.push(format!(
                        "{path}:{line}: un-allowlisted production raw fs I/O `{call}` in `src/`; use bounded/no-follow helpers in `crate::safe_fs` or `crate::state::atomic_write` instead (ADR-0008 / ADR-0010)"
                    ));
                }
            }
        }
    }

    for (&path, &limit) in &expected {
        let actual = actual_counts.get(path).copied().unwrap_or(0);
        if actual < limit {
            violations.push(format!(
                "{path}: production raw fs I/O count dropped from {limit} to {actual}; lower or remove the entry in ALLOWED_PROD_RAW_FS_IO in tests/policy/fs_rules.rs"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy test
// ---------------------------------------------------------------------------

#[test]
fn policy_no_unguarded_prod_raw_fs_io() {
    let root = repo_root();
    let loaded = load_repo_files(&root, collect_rs_files(&root, "src"));
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0008 / ADR-0010 production raw fs I/O allowlist",
        &check_prod_raw_fs_io_allowlist(&refs, ALLOWED_PROD_RAW_FS_IO),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_prod_raw_fs_io_allowlist() {
    let good = r##"
// fs::read(p) std::fs::write(p, b) File::open(p) File::create(p)
const S: &str = "fs::read_to_string(p) std::fs::File::open(p)";

fn prod_ok(p: &std::path::Path) {
    let _ = crate::safe_fs::read_bounded_regular(p, 64);
    let _ = crate::sys::fs::read(p);
    let _ = other::File::open(p);
    let _ = File::open("/dev/urandom");
}

#[cfg(test)]
mod tests {
    fn unit() {
        let _ = fs::read("a");
        let _ = std::fs::read_to_string("b");
        let _ = fs::write("c", b"x");
        let _ = File::open("d");
        let _ = std::fs::File::create("e");
    }
}

#[cfg(all(test, target_os = "linux"))]
fn linux_unit() {
    let _ = std::fs::write("f", b"y");
}
"##;
    let standalone_parent = "#[cfg(test)]\nmod tests;\n";
    let standalone_test = r#"
fn standalone() {
    let _ = fs::read("a");
    let _ = fs::write("b", b"c");
    let _ = File::create("d");
}
"#;
    assert!(
        check_prod_raw_fs_io_allowlist(
            &[
                ("src/good.rs", good),
                ("src/sub/mod.rs", standalone_parent),
                ("src/sub/tests.rs", standalone_test),
            ],
            &[("src/good.rs", 1)],
        )
        .is_empty()
    );

    let bad = r#"
fn prod_bad(p: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let _ = fs::read(p);
    let _ = std::fs::read_to_string(p);
    let _ = ::std::fs::write(p, b"x");
    let _ = File::open(p);
    let _ = fs::File::open(p);
    let _ = std::fs::File::create(p);
    let _ = File::create::<&std::path::Path>(p);
    return ::std::fs::read(p);
}
"#;
    let violations = check_prod_raw_fs_io_allowlist(
        &[("src/bad.rs", bad), ("src/good.rs", good)],
        &[("src/good.rs", 2), ("src/stale.rs", 1)],
    );
    assert_eq!(violations.len(), 10, "got: {violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:3") && v.contains("fs::read"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:4") && v.contains("fs::read_to_string"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:5") && v.contains("fs::write"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:6") && v.contains("File::open"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:7") && v.contains("File::open"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:8") && v.contains("File::create"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:9") && v.contains("File::create"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/bad.rs:10") && v.contains("fs::read"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/good.rs") && v.contains("dropped from 2 to 1"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/stale.rs") && v.contains("dropped from 1 to 0"))
    );

    let over_limit = check_prod_raw_fs_io_allowlist(&[("src/bad.rs", bad)], &[("src/bad.rs", 2)]);
    assert_eq!(over_limit.len(), 8, "got: {over_limit:?}");
    assert!(over_limit[0].contains("exceeds allowlist (2)"));
}
