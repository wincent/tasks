use std::collections::BTreeSet;
use std::path::Path;

use crate::lexer::{
    Token, TokenKind, find_matching_delim, parse_rust_string_literal, scan_until_semicolon,
    skip_outer_attributes, skip_visibility, split_top_level_commas, tokenize, unwrap_outer_parens,
};

// ---------------------------------------------------------------------------
// `#[cfg(test)]` & standalone test-module discovery
// ---------------------------------------------------------------------------

fn cfg_predicate_requires_test(pred: &[Token], src: &str) -> bool {
    let pred = unwrap_outer_parens(pred);
    if pred.len() == 1 && pred[0].is_ident(src, "test") {
        return true;
    }
    if pred.len() >= 3
        && pred[1].is_punct('(')
        && find_matching_delim(pred, 1) == Some(pred.len() - 1)
    {
        let inner = &pred[2..pred.len() - 1];
        if pred[0].is_ident(src, "all") {
            return split_top_level_commas(inner)
                .into_iter()
                .filter(|part| !part.is_empty())
                .any(|part| cfg_predicate_requires_test(part, src));
        }
        if pred[0].is_ident(src, "any") {
            let parts: Vec<&[Token]> = split_top_level_commas(inner)
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            return !parts.is_empty()
                && parts
                    .into_iter()
                    .all(|part| cfg_predicate_requires_test(part, src));
        }
    }
    false
}

pub(crate) fn is_cfg_test_attribute(
    tokens: &[Token],
    src: &str,
    open_bracket: usize,
    close_bracket: usize,
) -> bool {
    let inner = &tokens[open_bracket + 1..close_bracket];
    inner.len() >= 3
        && inner[0].is_ident(src, "cfg")
        && inner[1].is_punct('(')
        && find_matching_delim(inner, 1) == Some(inner.len() - 1)
        && cfg_predicate_requires_test(&inner[2..inner.len() - 1], src)
}

/// Returns the end token index (inclusive) of the item, statement, or field
/// that starts at `item_start` (after its outer attributes).
fn find_attached_item_end(tokens: &[Token], src: &str, item_start: usize) -> usize {
    let after_vis = skip_visibility(tokens, src, item_start);
    let head = tokens.get(after_vis).map(|t| t.text(src));

    match classify_item_mode(tokens, src, after_vis, head) {
        ItemEndMode::MacroRules => find_macro_rules_end(tokens, after_vis),
        ItemEndMode::SemicolonOnly => scan_until_semicolon(tokens, item_start),
        ItemEndMode::BracedOrSemicolon => scan_until_braced_or_semicolon(tokens, item_start),
        ItemEndMode::FieldOrExpr => scan_until_field_end(tokens, item_start),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemEndMode {
    MacroRules,
    SemicolonOnly,
    BracedOrSemicolon,
    FieldOrExpr,
}

fn classify_item_mode(
    tokens: &[Token],
    src: &str,
    after_vis: usize,
    head: Option<&str>,
) -> ItemEndMode {
    match head {
        Some("macro_rules") => ItemEndMode::MacroRules,
        Some("use" | "static" | "type") => ItemEndMode::SemicolonOnly,
        Some("const") => {
            let next = tokens.get(after_vis + 1).map(|t| t.text(src));
            if matches!(next, Some("fn" | "unsafe" | "extern")) {
                ItemEndMode::BracedOrSemicolon
            } else {
                ItemEndMode::SemicolonOnly
            }
        }
        Some(
            "mod" | "fn" | "async" | "unsafe" | "extern" | "struct" | "enum" | "union" | "trait"
            | "impl",
        ) => ItemEndMode::BracedOrSemicolon,
        _ => ItemEndMode::FieldOrExpr,
    }
}

fn find_macro_rules_end(tokens: &[Token], start: usize) -> usize {
    for idx in start..tokens.len() {
        if tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                return close;
            }
        } else if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                if tokens.get(close + 1).is_some_and(|t| t.is_punct(';')) {
                    return close + 1;
                }
                return close;
            }
        }
    }
    tokens.len().saturating_sub(1)
}

fn scan_until_braced_or_semicolon(tokens: &[Token], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                return close;
            }
        } else if tokens[idx].is_punct(';') {
            return idx;
        }
        idx += 1;
    }
    tokens.len().saturating_sub(1)
}

fn scan_until_field_end(tokens: &[Token], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') || tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct(',') || tokens[idx].is_punct(';') {
            return idx;
        } else if tokens[idx].is_punct('}')
            || tokens[idx].is_punct(')')
            || tokens[idx].is_punct(']')
        {
            return idx.saturating_sub(1);
        }
        idx += 1;
    }
    tokens.len().saturating_sub(1)
}

/// Returns non-overlapping byte spans `[start, end)` for every `#[cfg(test)]`-gated
/// (or compound `#[cfg(all(..., test, ...))]`-gated) item, module, statement, or
/// struct field in `src`.
pub(crate) fn cfg_test_byte_spans(src: &str, tokens: &[Token]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut idx = 0usize;
    while idx + 1 < tokens.len() {
        if tokens[idx].is_punct('#') && tokens[idx + 1].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, idx + 1) {
                if is_cfg_test_attribute(tokens, src, idx + 1, close) {
                    let start_byte = tokens[idx].start;
                    let item_start = skip_outer_attributes(tokens, close + 1);
                    let end_idx = if item_start < tokens.len() {
                        find_attached_item_end(tokens, src, item_start)
                    } else {
                        close
                    };
                    let end_byte = tokens[end_idx].end;
                    spans.push((start_byte, end_byte));
                    idx = end_idx + 1;
                    continue;
                }
            }
        }
        idx += 1;
    }
    spans
}

pub(crate) fn byte_in_spans(byte: usize, spans: &[(usize, usize)]) -> bool {
    spans
        .iter()
        .any(|&(start, end)| byte >= start && byte < end)
}

/// Counts production lines in `src`, excluding lines covered by `#[cfg(test)]` spans.
pub(crate) fn count_production_lines(src: &str) -> usize {
    let tokens = tokenize(src);
    let spans = cfg_test_byte_spans(src, &tokens);
    let mut count = 0usize;
    let mut offset = 0usize;

    for raw_line in src.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let trimmed_end = raw_line
            .strip_suffix('\n')
            .unwrap_or(raw_line)
            .strip_suffix('\r')
            .unwrap_or(raw_line.strip_suffix('\n').unwrap_or(raw_line));
        let line_end = line_start + trimmed_end.len();

        let excluded = if let Some(first_non_ws) = trimmed_end.find(|c: char| !c.is_whitespace()) {
            let last_non_ws = trimmed_end
                .rfind(|c: char| !c.is_whitespace())
                .expect("non-empty trimmed line");
            let content_start = line_start + first_non_ws;
            let content_end = line_start
                + last_non_ws
                + trimmed_end[last_non_ws..]
                    .chars()
                    .next()
                    .unwrap()
                    .len_utf8();
            spans
                .iter()
                .any(|&(s, e)| content_start >= s && content_end <= e)
        } else {
            spans.iter().any(|&(s, e)| line_start >= s && line_end <= e)
        };

        if !excluded {
            count += 1;
        }
    }

    count
}

fn extract_path_attribute(inner: &[Token], src: &str) -> Option<String> {
    if inner.len() == 3
        && inner[0].is_ident(src, "path")
        && inner[1].is_punct('=')
        && inner[2].kind == TokenKind::Literal
    {
        return parse_rust_string_literal(inner[2].text(src));
    }
    None
}

fn normalize_rel_path(base: &Path, rel: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for seg in base
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .chain(rel.split('/').map(str::to_string))
    {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    parts.join("/")
}

pub(crate) fn resolve_explicit_module_path(parent_path: &str, raw_path: &str) -> String {
    let parent_dir = Path::new(parent_path).parent().unwrap_or(Path::new(""));
    normalize_rel_path(parent_dir, raw_path)
}

pub(crate) fn resolve_child_module_candidates(parent_path: &str, mod_name: &str) -> Vec<String> {
    let parent = Path::new(parent_path);
    let base_dir = if parent.file_name().and_then(|n| n.to_str()) == Some("mod.rs")
        || parent_path == "src/lib.rs"
        || parent_path == "src/main.rs"
    {
        parent.parent().unwrap_or(Path::new("")).to_path_buf()
    } else {
        let stem = parent.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        parent.parent().unwrap_or(Path::new("")).join(stem)
    };
    vec![
        normalize_rel_path(&base_dir, &format!("{mod_name}.rs")),
        normalize_rel_path(&base_dir, &format!("{mod_name}/mod.rs")),
    ]
}

/// Discovers standalone `#[cfg(test)] mod <name>;` (including compound
/// `#[cfg(all(..., test, ...))]` and `#[path = "..."]`) files under `src/` so
/// test-only modules (such as `src/sparse_merge/tests.rs`) are excluded from
/// production checks.
pub(crate) fn find_standalone_cfg_test_files(files: &[(&str, &str)]) -> BTreeSet<String> {
    let existing: BTreeSet<&str> = files.iter().map(|&(p, _)| p).collect();
    let mut test_only = BTreeSet::new();

    for &(path, src) in files {
        collect_cfg_test_child_files(path, src, false, &existing, &mut test_only);
    }

    let mut changed = true;
    while changed {
        changed = false;
        let snapshot: Vec<String> = test_only.iter().cloned().collect();
        for parent_path in snapshot {
            if let Some(&(_, src)) = files.iter().find(|&&(p, _)| p == parent_path) {
                let before = test_only.len();
                collect_cfg_test_child_files(&parent_path, src, true, &existing, &mut test_only);
                if test_only.len() > before {
                    changed = true;
                }
            }
        }
    }

    test_only
}

fn collect_cfg_test_child_files(
    path: &str,
    src: &str,
    whole_file_is_test: bool,
    existing: &BTreeSet<&str>,
    test_only: &mut BTreeSet<String>,
) {
    let tokens = tokenize(src);
    let cfg_test_spans = cfg_test_byte_spans(src, &tokens);
    let mut idx = 0usize;
    while idx < tokens.len() {
        let mut has_cfg_test =
            whole_file_is_test || byte_in_spans(tokens[idx].start, &cfg_test_spans);
        let mut explicit_path: Option<String> = None;

        let mut cur = idx;
        while cur + 1 < tokens.len() && tokens[cur].is_punct('#') && tokens[cur + 1].is_punct('[') {
            if let Some(close) = find_matching_delim(&tokens, cur + 1) {
                if is_cfg_test_attribute(&tokens, src, cur + 1, close) {
                    has_cfg_test = true;
                }
                if let Some(p) = extract_path_attribute(&tokens[cur + 2..close], src) {
                    explicit_path = Some(p);
                }
                cur = close + 1;
            } else {
                break;
            }
        }

        let after_vis = skip_visibility(&tokens, src, cur);
        if has_cfg_test
            && tokens
                .get(after_vis)
                .is_some_and(|t| t.is_ident(src, "mod"))
            && tokens
                .get(after_vis + 1)
                .is_some_and(|t| t.kind == TokenKind::Ident)
            && tokens.get(after_vis + 2).is_some_and(|t| t.is_punct(';'))
        {
            if let Some(raw_path) = explicit_path {
                let candidate = resolve_explicit_module_path(path, &raw_path);
                if existing.contains(candidate.as_str()) {
                    test_only.insert(candidate);
                }
            } else {
                let mod_name = tokens[after_vis + 1].text(src);
                for candidate in resolve_child_module_candidates(path, mod_name) {
                    if existing.contains(candidate.as_str()) {
                        test_only.insert(candidate);
                    }
                }
            }
            idx = after_vis + 3;
            continue;
        }

        idx = if cur > idx { cur } else { idx + 1 };
    }
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_compound_cfg_test_and_path_resolution() {
    let src = r#"
fn prod_1() {}
#[cfg(test)]
fn unit_a() {}
#[cfg(all(test, target_os = "linux"))]
fn unit_linux() {}
#[cfg(all(unix, all(test, feature = "extra")))]
fn unit_nested() {}
#[cfg(any(test, all(test, unix)))]
fn unit_all_branches_test() {}
#[cfg(any(test, unix))]
fn prod_on_unix() {}
#[cfg(not(test))]
fn prod_only() {}
#[cfg(all(not(test), unix))]
fn prod_unix_only() {}
"#;
    assert_eq!(count_production_lines(src), 8);

    let files = [
        (
            "src/lib.rs",
            r#"
#[cfg(test)]
#[expect(unsafe_code, reason = "test")]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_common;
#[path = "custom_tests.rs"]
#[cfg(all(test, target_os = "linux"))]
mod linux_tests;
#[path = "prod_mod.rs"]
#[cfg(any(test, unix))]
mod prod_mod;
"#,
        ),
        ("tests/common/mod.rs", "fn harness() {}\n"),
        ("src/custom_tests.rs", "mod helper;\n"),
        ("src/custom_tests/helper.rs", "fn h() {}\n"),
        ("src/prod_mod.rs", "fn real() {}\n"),
    ];
    let standalone = find_standalone_cfg_test_files(&files);
    assert!(standalone.contains("tests/common/mod.rs"));
    assert!(standalone.contains("src/custom_tests.rs"));
    assert!(standalone.contains("src/custom_tests/helper.rs"));
    assert!(!standalone.contains("src/prod_mod.rs"));
}
