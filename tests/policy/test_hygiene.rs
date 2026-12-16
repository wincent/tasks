use std::collections::{BTreeMap, BTreeSet};

use crate::cfg_test::{byte_in_spans, cfg_test_byte_spans, find_standalone_cfg_test_files};
use crate::lexer::{
    Token, TokenKind, as_file_refs, assert_no_violations, collect_rs_files, find_matching_delim,
    load_repo_files, repo_root, skip_outer_attributes, skip_visibility, split_top_level_commas,
    tokenize, unwrap_outer_parens,
};

// ---------------------------------------------------------------------------
// Test assertion hygiene: no bare `assert!(open_fail_closed(...).is_err())`
// ---------------------------------------------------------------------------

fn find_bare_open_fail_closed_is_err_lines(
    src: &str,
    only_in_spans: Option<&[(usize, usize)]>,
) -> Vec<usize> {
    let tokens = tokenize(src);
    let mut lines = Vec::new();
    let mut idx = 0usize;
    while idx + 2 < tokens.len() {
        if tokens[idx].is_ident(src, "assert")
            && tokens[idx + 1].is_punct('!')
            && matches!(tokens[idx + 2].kind, TokenKind::Punct('(' | '[' | '{'))
        {
            if let Some(close) = find_matching_delim(&tokens, idx + 2) {
                if only_in_spans.is_none_or(|spans| byte_in_spans(tokens[idx].start, spans)) {
                    let inner = &tokens[idx + 3..close];
                    let first_arg = split_top_level_commas(inner)
                        .into_iter()
                        .next()
                        .unwrap_or(&[]);
                    if is_open_fail_closed_is_err_expr(first_arg, src) {
                        lines.push(tokens[idx].line);
                    }
                }
            }
        }
        idx += 1;
    }
    lines
}

fn is_open_fail_closed_is_err_expr(expr: &[Token], src: &str) -> bool {
    let expr = unwrap_outer_parens(expr);
    if expr.len() < 7 {
        return false;
    }
    let mut cur = 0usize;
    while cur + 2 < expr.len()
        && expr[cur].kind == TokenKind::Ident
        && expr[cur + 1].is_punct(':')
        && expr[cur + 2].is_punct(':')
    {
        cur += 3;
    }
    if cur + 6 >= expr.len()
        || !expr[cur].is_ident(src, "open_fail_closed")
        || !expr[cur + 1].is_punct('(')
    {
        return false;
    }
    let Some(call_close) = find_matching_delim(expr, cur + 1) else {
        return false;
    };
    let tail = &expr[call_close + 1..];
    tail.len() == 4
        && tail[0].is_punct('.')
        && tail[1].is_ident(src, "is_err")
        && tail[2].is_punct('(')
        && tail[3].is_punct(')')
}

fn check_no_bare_open_fail_closed_is_err(
    src_files: &[(&str, &str)],
    test_files: &[(&str, &str)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let standalone_test_files = find_standalone_cfg_test_files(src_files);

    for &(path, src) in src_files {
        let lines = if standalone_test_files.contains(path) {
            find_bare_open_fail_closed_is_err_lines(src, None)
        } else {
            let tokens = tokenize(src);
            let spans = cfg_test_byte_spans(src, &tokens);
            find_bare_open_fail_closed_is_err_lines(src, Some(&spans))
        };
        for line in lines {
            violations.push(format!(
                "{path}:{line}: bare `assert!(open_fail_closed(...).is_err())`; inspect the rejection reason via `.unwrap_err()` instead (ADR-0011)"
            ));
        }
    }

    for &(path, src) in test_files {
        for line in find_bare_open_fail_closed_is_err_lines(src, None) {
            violations.push(format!(
                "{path}:{line}: bare `assert!(open_fail_closed(...).is_err())`; inspect the rejection reason via `.unwrap_err()` instead (ADR-0011)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// ADR-0011 #[ignore] test allowlist
// ---------------------------------------------------------------------------

const ALLOWED_IGNORED_TESTS: &[(&str, &str)] = &[(
    "tests/integration/store_listing_history.rs",
    "batched_updated_history_320_task_benchmark",
)];

fn attr_contains_ignore(inner: &[Token], src: &str) -> Option<usize> {
    if inner.is_empty() {
        return None;
    }
    if inner[0].is_ident(src, "ignore")
        && (inner.len() == 1 || inner.get(1).is_some_and(|t| t.is_punct('=')))
    {
        return Some(inner[0].line);
    }
    if inner[0].is_ident(src, "cfg_attr") && inner.get(1).is_some_and(|t| t.is_punct('(')) {
        if let Some(close) = find_matching_delim(inner, 1) {
            let args = split_top_level_commas(&inner[2..close]);
            for arg in args.into_iter().skip(1) {
                if let Some(line) = attr_contains_ignore(arg, src) {
                    return Some(line);
                }
            }
        }
    }
    None
}

fn find_attached_fn_name(tokens: &[Token], src: &str, after_attr: usize) -> String {
    let mut cur = skip_outer_attributes(tokens, after_attr);
    cur = skip_visibility(tokens, src, cur);
    while cur < tokens.len() {
        let tok = tokens[cur];
        if tok.is_ident(src, "async") || tok.is_ident(src, "unsafe") || tok.is_ident(src, "const") {
            cur += 1;
            continue;
        }
        if tok.is_ident(src, "extern") {
            cur += 1;
            if tokens
                .get(cur)
                .is_some_and(|t| t.kind == TokenKind::Literal)
            {
                cur += 1;
            }
            continue;
        }
        break;
    }
    if tokens.get(cur).is_some_and(|t| t.is_ident(src, "fn")) {
        if let Some(name) = tokens.get(cur + 1) {
            if name.kind == TokenKind::Ident {
                return name.text(src).to_string();
            }
        }
    }
    "<unknown>".to_string()
}

fn find_ignored_test_sites(path: &str, src: &str) -> Vec<(String, usize, String)> {
    let tokens = tokenize(src);
    let mut sites = Vec::new();
    let mut idx = 0usize;
    while idx + 1 < tokens.len() {
        if tokens[idx].is_punct('#') && tokens[idx + 1].is_punct('[') {
            if let Some(close) = find_matching_delim(&tokens, idx + 1) {
                let inner = &tokens[idx + 2..close];
                if let Some(line) = attr_contains_ignore(inner, src) {
                    let fn_name = find_attached_fn_name(&tokens, src, close + 1);
                    sites.push((path.to_string(), line, fn_name));
                }
                idx = close + 1;
                continue;
            }
        }
        idx += 1;
    }
    sites
}

fn check_ignored_tests_allowlist(
    files: &[(&str, &str)],
    allowlist: &[(&str, &str)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let expected: BTreeSet<(&str, &str)> = allowlist.iter().copied().collect();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();

    for &(path, src) in files {
        for (site_path, line, fn_name) in find_ignored_test_sites(path, src) {
            if !expected.contains(&(site_path.as_str(), fn_name.as_str())) {
                violations.push(format!(
                    "{site_path}:{line}: unauthorized `#[ignore]` on `{fn_name}` (ADR-0011)"
                ));
            } else {
                seen.insert((site_path, fn_name));
            }
        }
    }

    for &(path, fn_name) in &expected {
        if !seen.contains(&(path.to_string(), fn_name.to_string())) {
            violations.push(format!(
                "{path}: allowlisted `#[ignore]` on `{fn_name}` was not found (prune stale entry in ALLOWED_IGNORED_TESTS in tests/policy/test_hygiene.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Suppression ratchets & forbidden lint-group suppressions
// ---------------------------------------------------------------------------

const TOO_MANY_ARGUMENTS_RATCHET: &[(&str, usize)] = &[
    ("src/cli/workflow/cleanup.rs", 2),
    ("src/cli/workflow/merge.rs", 2),
    ("src/cli/workflow/parallel.rs", 1),
    ("src/cli/workflow/watch.rs", 3),
    ("src/cli/workflow/worktrees.rs", 1),
    ("src/discovery.rs", 1),
    ("src/inspect.rs", 3),
    ("src/store/commit.rs", 1),
    ("src/tail.rs", 1),
    ("src/worktrees.rs", 2),
    ("tests/fixtures/mod.rs", 2),
];

const TOO_MANY_LINES_RATCHET: &[(&str, usize)] = &[
    ("src/cli/args.rs", 2),
    ("src/cli/workflow/cleanup.rs", 1),
    ("src/discovery.rs", 1),
    ("src/inspect.rs", 1),
    ("tests/integration/worktrees.rs", 1),
];

const DISALLOWED_METHODS_RATCHET: &[(&str, usize)] = &[
    ("src/cli/workflow/merge.rs", 1),
    ("src/discovery.rs", 1),
    ("src/signing.rs", 1),
    ("src/sys/fs.rs", 1),
    ("tests/fixtures/mod.rs", 2),
    ("tests/integration/sparse_merge.rs", 1),
    ("tests/state_bare_relative_paths.rs", 2),
];

const DEAD_CODE_RATCHET: &[(&str, usize)] = &[("tests/common/mod.rs", 1)];

const FORBIDDEN_LINT_GROUP_SUPPRESSIONS: &[&str] = &[
    "clippy::all",
    "clippy::cargo",
    "clippy::complexity",
    "clippy::correctness",
    "clippy::default",
    "clippy::nursery",
    "clippy::pedantic",
    "clippy::perf",
    "clippy::restriction",
    "clippy::style",
    "clippy::suspicious",
    "unused",
    "warnings",
];

fn parse_lint_arg_path(arg: &[Token], src: &str) -> Option<(usize, String)> {
    if arg.is_empty() || arg[0].kind != TokenKind::Ident {
        return None;
    }
    if arg.len() == 1 {
        return Some((arg[0].line, arg[0].text(src).to_string()));
    }
    if arg.len() == 4
        && arg[1].is_punct(':')
        && arg[2].is_punct(':')
        && arg[3].kind == TokenKind::Ident
    {
        return Some((
            arg[0].line,
            format!("{}::{}", arg[0].text(src), arg[3].text(src)),
        ));
    }
    None
}

fn find_suppressed_lints(src: &str) -> Vec<(usize, String)> {
    let tokens = tokenize(src);
    let mut found = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('#') {
            let open_bracket = if tokens.get(idx + 1).is_some_and(|t| t.is_punct('!'))
                && tokens.get(idx + 2).is_some_and(|t| t.is_punct('['))
            {
                idx + 2
            } else if tokens.get(idx + 1).is_some_and(|t| t.is_punct('[')) {
                idx + 1
            } else {
                idx += 1;
                continue;
            };
            if let Some(close_bracket) = find_matching_delim(&tokens, open_bracket) {
                let inner = &tokens[open_bracket + 1..close_bracket];
                collect_suppressed_lints_in_attr(inner, src, &mut found);
                idx = close_bracket + 1;
                continue;
            }
        }
        idx += 1;
    }
    found
}

fn collect_suppressed_lints_in_attr(inner: &[Token], src: &str, out: &mut Vec<(usize, String)>) {
    let mut i = 0usize;
    while i < inner.len() {
        if (inner[i].is_ident(src, "allow") || inner[i].is_ident(src, "expect"))
            && inner.get(i + 1).is_some_and(|t| t.is_punct('('))
        {
            if let Some(close) = find_matching_delim(inner, i + 1) {
                for arg in split_top_level_commas(&inner[i + 2..close]) {
                    if let Some(entry) = parse_lint_arg_path(arg, src) {
                        out.push(entry);
                    }
                }
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn lint_matches_spec(actual: &str, spec: &str) -> bool {
    if actual == spec {
        return true;
    }
    if let Some(bare) = spec.strip_prefix("clippy::") {
        return actual == bare;
    }
    false
}

fn check_suppression_ratchet(
    files: &[(&str, &str)],
    lint_spec: &str,
    ratchet: &[(&str, usize)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let expected: BTreeMap<&str, usize> = ratchet.iter().copied().collect();
    let mut actual_counts: BTreeMap<&str, usize> = BTreeMap::new();

    for &(path, src) in files {
        let hit_lines: Vec<usize> = find_suppressed_lints(src)
            .into_iter()
            .filter_map(|(line, name)| lint_matches_spec(&name, lint_spec).then_some(line))
            .collect();
        if hit_lines.is_empty() {
            continue;
        }
        actual_counts.insert(path, hit_lines.len());
        match expected.get(path).copied() {
            Some(limit) if hit_lines.len() == limit => {}
            Some(limit) if hit_lines.len() > limit => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: `{lint_spec}` suppression count ({}) exceeds ratchet ({limit}); refactor instead of adding suppressions",
                        actual_counts[path]
                    ));
                }
            }
            Some(_) => {}
            None => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: un-ratcheted `{lint_spec}` suppression; refactor instead of adding suppressions"
                    ));
                }
            }
        }
    }

    for (&path, &limit) in &expected {
        let actual = actual_counts.get(path).copied().unwrap_or(0);
        if actual < limit {
            violations.push(format!(
                "{path}: `{lint_spec}` suppression count dropped from {limit} to {actual}; lower or remove the ratchet entry in tests/policy/test_hygiene.rs"
            ));
        }
    }

    violations
}

fn check_no_lint_group_suppressions(
    files: &[(&str, &str)],
    forbidden_groups: &[&str],
) -> Vec<String> {
    let mut violations = Vec::new();
    let forbidden: BTreeSet<&str> = forbidden_groups.iter().copied().collect();

    for &(path, src) in files {
        for (line, lint_name) in find_suppressed_lints(src) {
            if forbidden.contains(lint_name.as_str()) {
                violations.push(format!(
                    "{path}:{line}: forbidden lint-group suppression `{lint_name}`; suppress only specific ratcheted lints"
                ));
            }
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

#[test]
fn policy_no_bare_open_fail_closed_is_err() {
    let root = repo_root();
    let src_loaded = load_repo_files(&root, collect_rs_files(&root, "src"));
    let test_loaded = load_repo_files(&root, collect_rs_files(&root, "tests"));
    let src_refs = as_file_refs(&src_loaded);
    let test_refs = as_file_refs(&test_loaded);

    assert_no_violations(
        "test assertion hygiene (no bare open_fail_closed(...).is_err())",
        &check_no_bare_open_fail_closed_is_err(&src_refs, &test_refs),
    );
}

#[test]
fn policy_ignored_tests_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0011 #[ignore] test allowlist",
        &check_ignored_tests_allowlist(&refs, ALLOWED_IGNORED_TESTS),
    );
}

#[test]
fn policy_clippy_suppression_ratchets() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "clippy::too_many_arguments suppression ratchet",
        &check_suppression_ratchet(
            &refs,
            "clippy::too_many_arguments",
            TOO_MANY_ARGUMENTS_RATCHET,
        ),
    );
    assert_no_violations(
        "clippy::too_many_lines suppression ratchet",
        &check_suppression_ratchet(&refs, "clippy::too_many_lines", TOO_MANY_LINES_RATCHET),
    );
    assert_no_violations(
        "clippy::disallowed_methods suppression ratchet",
        &check_suppression_ratchet(
            &refs,
            "clippy::disallowed_methods",
            DISALLOWED_METHODS_RATCHET,
        ),
    );
    assert_no_violations(
        "dead_code suppression ratchet",
        &check_suppression_ratchet(&refs, "dead_code", DEAD_CODE_RATCHET),
    );
}

#[test]
fn policy_no_lint_group_suppressions() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

    let loaded = load_repo_files(&root, paths);
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "no lint-group suppressions (clippy::* groups or warnings)",
        &check_no_lint_group_suppressions(&refs, FORBIDDEN_LINT_GROUP_SUPPRESSIONS),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_bare_open_fail_closed_is_err() {
    let good = r##"
fn ok_test() {
    let err = open_fail_closed(&repo, &env, &hooks).unwrap_err();
    assert!(err.contains("expected reason"));
    assert!(open_fail_closed(&repo, &env, &hooks).is_ok());
    // assert!(open_fail_closed(&repo, &env, &hooks).is_err());
    let _ = r#"assert!(open_fail_closed(&repo, &env, &hooks).is_err());"#;
}
"##;
    assert!(check_no_bare_open_fail_closed_is_err(&[], &[("tests/good.rs", good)]).is_empty());

    let bad_tests = r#"
fn bad_test() {
    assert!(open_fail_closed(&repo, &env, &hooks).is_err());
    assert!(
        tasks::discovery::open_fail_closed(&repo, &env, &hooks).is_err(),
        "must fail"
    );
}
"#;
    let bad_src_inline = r#"
fn prod_non_test() {
    assert!(open_fail_closed(&repo, &env, &hooks).is_err());
}
#[cfg(test)]
mod tests {
    fn bad_unit() {
        assert!(open_fail_closed(&repo, &env, &hooks).is_err());
    }
}
#[cfg(all(test, target_os = "linux"))]
fn bad_linux_unit() {
    assert!(open_fail_closed(&repo, &env, &hooks).is_err());
}
"#;
    let bad_src_standalone =
        "fn standalone_bad() {\n    assert!(open_fail_closed(&r, &e, &h).is_err());\n}\n";
    let violations = check_no_bare_open_fail_closed_is_err(
        &[
            ("src/bad.rs", bad_src_inline),
            ("src/sub/mod.rs", "#[cfg(test)]\nmod tests;\n"),
            ("src/sub/tests.rs", bad_src_standalone),
        ],
        &[("tests/bad.rs", bad_tests)],
    );
    assert_eq!(violations.len(), 5, "got: {violations:?}");
    assert!(violations.iter().any(|v| v.contains("src/bad.rs:8")));
    assert!(violations.iter().any(|v| v.contains("src/bad.rs:13")));
    assert!(violations.iter().any(|v| v.contains("src/sub/tests.rs:2")));
    assert!(violations.iter().any(|v| v.contains("tests/bad.rs:3")));
    assert!(violations.iter().any(|v| v.contains("tests/bad.rs:4")));
}

#[test]
fn self_test_ignored_tests_allowlist() {
    let good = r##"
// #[ignore]
const S: &str = "#[ignore = \"in string\"]";
#[test]
#[ignore = "benchmark"]
fn allowed_bench() {}
"##;
    assert!(
        check_ignored_tests_allowlist(
            &[("tests/bench.rs", good)],
            &[("tests/bench.rs", "allowed_bench")]
        )
        .is_empty()
    );

    let reordered = "#[ignore]\n#[test]\nfn allowed_bench() {}\n";
    assert!(
        check_ignored_tests_allowlist(
            &[("tests/bench.rs", reordered)],
            &[("tests/bench.rs", "allowed_bench")],
        )
        .is_empty()
    );

    let bad = r#"
#[test]
#[ignore]
fn rogue_bare() {}

#[test]
#[cfg_attr(unix, ignore = "flaky")]
fn rogue_cfg_attr() {}
"#;
    let violations = check_ignored_tests_allowlist(
        &[("tests/bad.rs", bad)],
        &[("tests/bench.rs", "stale_bench")],
    );
    assert_eq!(violations.len(), 3, "got: {violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tests/bad.rs:3") && v.contains("rogue_bare"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tests/bad.rs:7") && v.contains("rogue_cfg_attr"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tests/bench.rs") && v.contains("stale_bench"))
    );
}

#[test]
fn self_test_clippy_suppression_ratchets() {
    let src = r##"
// #[allow(clippy::too_many_arguments)]
// #[allow(clippy::disallowed_methods)]
// #[allow(dead_code)]
const S: &str = "#[expect(clippy::too_many_lines)] #[allow(dead_code)]";
#[expect(clippy::too_many_arguments, reason = "ok")]
fn a() {}
#[allow(clippy::too_many_arguments, clippy::too_many_lines, reason = "both")]
fn b() {}
#[expect(clippy::disallowed_methods, reason = "ok")]
fn c() {}
#[cfg_attr(unix, allow(dead_code, reason = "ok"))]
fn d() {}
"##;
    assert!(
        check_suppression_ratchet(
            &[("src/a.rs", src)],
            "clippy::too_many_arguments",
            &[("src/a.rs", 2)]
        )
        .is_empty()
    );
    assert!(
        check_suppression_ratchet(
            &[("src/a.rs", src)],
            "clippy::too_many_lines",
            &[("src/a.rs", 1)]
        )
        .is_empty()
    );
    assert!(
        check_suppression_ratchet(
            &[("src/a.rs", src)],
            "clippy::disallowed_methods",
            &[("src/a.rs", 1)]
        )
        .is_empty()
    );
    assert!(
        check_suppression_ratchet(&[("src/a.rs", src)], "dead_code", &[("src/a.rs", 1)]).is_empty()
    );

    let too_high = check_suppression_ratchet(
        &[("src/a.rs", src)],
        "clippy::too_many_arguments",
        &[("src/a.rs", 1)],
    );
    assert_eq!(too_high.len(), 2, "got: {too_high:?}");
    assert!(too_high[0].contains("src/a.rs:6"));

    let unratcheted = check_suppression_ratchet(
        &[(
            "build.rs",
            "#[allow(clippy::disallowed_methods)]\nfn main() {}\n",
        )],
        "clippy::disallowed_methods",
        &[],
    );
    assert_eq!(unratcheted.len(), 1, "got: {unratcheted:?}");
    assert!(unratcheted[0].contains("build.rs:1"));

    let unratcheted_dead =
        check_suppression_ratchet(&[("build.rs", "#![allow(dead_code)]\n")], "dead_code", &[]);
    assert_eq!(unratcheted_dead.len(), 1, "got: {unratcheted_dead:?}");
    assert!(unratcheted_dead[0].contains("build.rs:1"));

    let dropped = check_suppression_ratchet(
        &[("src/a.rs", src)],
        "clippy::too_many_lines",
        &[("src/a.rs", 2), ("src/stale.rs", 1)],
    );
    assert_eq!(dropped.len(), 2, "got: {dropped:?}");
    assert!(
        dropped
            .iter()
            .any(|v| v.contains("src/a.rs") && v.contains("dropped from 2 to 1"))
    );
    assert!(
        dropped
            .iter()
            .any(|v| v.contains("src/stale.rs") && v.contains("dropped from 1 to 0"))
    );
}

#[test]
fn self_test_no_lint_group_suppressions() {
    let good = r##"
// #[allow(clippy::all)]
// #![allow(warnings)]
const S: &str = "#[expect(clippy::pedantic, reason = \"nope\")]";
#[expect(clippy::too_many_arguments, reason = "specific lint only")]
fn ok() {}
"##;
    assert!(
        check_no_lint_group_suppressions(&[("src/ok.rs", good)], FORBIDDEN_LINT_GROUP_SUPPRESSIONS)
            .is_empty()
    );

    let bad = r#"
#![allow(warnings)]
#[allow(clippy::all)]
fn f1() {}
#[expect(clippy::complexity, reason = "bypass")]
fn f2() {}
#[allow(clippy::pedantic, clippy::restriction)]
fn f3() {}
#[cfg_attr(test, allow(clippy::nursery, clippy::suspicious, clippy::correctness))]
fn f4() {}
#[expect(clippy::style, reason = "bypasses disallowed_methods")]
fn f5() {}
#[expect(clippy::default, reason = "bypasses disallowed_methods")]
fn f6() {}
#[allow(clippy::perf, clippy::cargo)]
fn f7() {}
#[expect(unused, reason = "bypasses dead_code and unused_must_use")]
fn f8() {}
"#;
    let violations =
        check_no_lint_group_suppressions(&[("build.rs", bad)], FORBIDDEN_LINT_GROUP_SUPPRESSIONS);
    assert_eq!(violations.len(), 13, "got: {violations:?}");
    for expected_group in FORBIDDEN_LINT_GROUP_SUPPRESSIONS {
        assert!(
            violations.iter().any(|v| v.contains(expected_group)),
            "expected violation for {expected_group}, got: {violations:?}"
        );
    }
}
