use std::collections::{BTreeMap, BTreeSet};

use crate::lexer::{assert_no_violations, read_repo_file, repo_root};

// ---------------------------------------------------------------------------
// ADR-0005 / ADR-0013 Cargo.toml dependency & gix feature allowlists
// ---------------------------------------------------------------------------

const ALLOWED_DEPENDENCIES: &[&str] = &["gix", "libc", "serde", "serde_json"];
const ALLOWED_DEV_DEPENDENCIES: &[&str] = &["tempfile"];
const ALLOWED_BUILD_DEPENDENCIES: &[&str] = &[];

const ALLOWED_GIX_FEATURES: &[&str] = &[
    "sha1",
    "sha256",
    "basic",
    "merge",
    "status",
    "encoding-legacy",
    "encoding-asian",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DepSection {
    Dependencies,
    DevDependencies,
    BuildDependencies,
}

impl DepSection {
    fn label(self) -> &'static str {
        match self {
            DepSection::Dependencies => "[dependencies]",
            DepSection::DevDependencies => "[dev-dependencies]",
            DepSection::BuildDependencies => "[build-dependencies]",
        }
    }
}

#[derive(Debug)]
struct DepEntry {
    line: usize,
    package: Option<(String, usize)>,
    default_features: Option<bool>,
    features: Vec<(String, usize)>,
}

impl DepEntry {
    fn new(line: usize) -> Self {
        Self {
            line,
            package: None,
            default_features: None,
            features: Vec::new(),
        }
    }

    fn resolved_name<'a>(&'a self, dep_key: &'a str) -> (&'a str, usize) {
        match &self.package {
            Some((pkg, line)) => (pkg.as_str(), *line),
            None => (dep_key, self.line),
        }
    }
}

#[derive(Default)]
pub(crate) struct ParsedCargoToml {
    dep_entries: BTreeMap<(DepSection, Option<String>, String), DepEntry>,
    /// Entries from `[features]`: `(feature_name, member, line)`.
    cargo_features: Vec<(String, String, usize)>,
    pub(crate) rust_version: Option<(usize, String)>,
}

struct PendingStmt {
    line: usize,
    full_path: Vec<String>,
    value: String,
}

fn parse_toml_header_segments(header: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let bytes = header.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'.') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let start = i;
            let mut buf = String::new();
            while i < bytes.len() {
                if quote == b'"' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    buf.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                buf.push(bytes[i] as char);
                i += 1;
            }
            if quote == b'\'' {
                let end = i.saturating_sub(1);
                segments.push(header[start..end].to_string());
            } else {
                segments.push(buf);
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'.' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            segments.push(header[start..i].to_string());
        }
    }
    segments
}

fn scan_toml_line_and_strip_comment<'a>(
    line: &'a str,
    brace_depth: &mut usize,
    bracket_depth: &mut usize,
    multiline_delim: &mut Option<&'static str>,
) -> &'a str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(delim) = *multiline_delim {
            if delim == "\"\"\"" && bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if line[i..].starts_with(delim) {
                *multiline_delim = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        let b = bytes[i];
        match in_quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    in_quote = None;
                }
            }
            Some(_) => {}
            None => {
                if line[i..].starts_with("\"\"\"") {
                    *multiline_delim = Some("\"\"\"");
                    i += 3;
                    continue;
                }
                if line[i..].starts_with("'''") {
                    *multiline_delim = Some("'''");
                    i += 3;
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'#' {
                    return &line[..i];
                } else if b == b'{' {
                    *brace_depth += 1;
                } else if b == b'}' {
                    *brace_depth = brace_depth.saturating_sub(1);
                } else if b == b'[' {
                    *bracket_depth += 1;
                } else if b == b']' {
                    *bracket_depth = bracket_depth.saturating_sub(1);
                }
            }
        }
        i += 1;
    }
    line
}

fn split_toml_key_value(line: &str) -> Option<(Vec<String>, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut eq_idx = None;
    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    in_quote = None;
                }
            }
            Some(_) => {}
            None => {
                if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'=' {
                    eq_idx = Some(i);
                    break;
                }
            }
        }
        i += 1;
    }
    let eq = eq_idx?;
    let lhs = line[..eq].trim();
    let rhs = &line[eq + 1..];
    let segments = parse_toml_header_segments(lhs);
    if segments.is_empty() {
        return None;
    }
    Some((segments, rhs))
}

fn split_toml_top_level_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    in_quote = None;
                }
            }
            Some(_) => {}
            None => {
                if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'{' {
                    brace_depth += 1;
                } else if b == b'}' {
                    brace_depth = brace_depth.saturating_sub(1);
                } else if b == b'[' {
                    bracket_depth += 1;
                } else if b == b']' {
                    bracket_depth = bracket_depth.saturating_sub(1);
                } else if b == b',' && brace_depth == 0 && bracket_depth == 0 {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
            }
        }
        i += 1;
    }
    if start < s.len() {
        parts.push(&s[start..]);
    }
    parts
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
        return Some(inner.to_string());
    }
    let inner = s.strip_prefix('"').and_then(|t| t.strip_suffix('"'))?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let escaped = chars.next()?;
            match escaped {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    for part in split_toml_top_level_commas(inner) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        items.push(parse_toml_string(trimmed)?);
    }
    Some(items)
}

fn parse_toml_inline_table(raw: &str) -> Option<Vec<(Vec<String>, String)>> {
    let inner = raw.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut entries = Vec::new();
    for part in split_toml_top_level_commas(inner) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (keys, val) = split_toml_key_value(trimmed)?;
        entries.push((keys, val.trim().to_string()));
    }
    Some(entries)
}

fn classify_dep_path(segments: &[String]) -> Option<(DepSection, Option<String>, &[String])> {
    let (target_cfg, tail) = if segments.first().map(String::as_str) == Some("target") {
        if segments.len() < 3 {
            return None;
        }
        (Some(segments[1].clone()), &segments[2..])
    } else {
        (None, segments)
    };
    let section = match tail.first().map(String::as_str) {
        Some("dependencies") => DepSection::Dependencies,
        Some("dev-dependencies" | "dev_dependencies") => DepSection::DevDependencies,
        Some("build-dependencies" | "build_dependencies") => DepSection::BuildDependencies,
        _ => return None,
    };
    Some((section, target_cfg, &tail[1..]))
}

fn record_dep_statement(
    parsed: &mut ParsedCargoToml,
    section: DepSection,
    target_cfg: Option<String>,
    rest: &[String],
    value: &str,
    line: usize,
) {
    if rest.is_empty() {
        // Inline table such as `dependencies = { gix = ..., rogue = "1" }`.
        if let Some(entries) = parse_toml_inline_table(value) {
            for (sub_keys, sub_val) in entries {
                record_dep_statement(
                    parsed,
                    section,
                    target_cfg.clone(),
                    &sub_keys,
                    &sub_val,
                    line,
                );
            }
        }
        return;
    }

    let dep_key = rest[0].clone();
    let attr_path = &rest[1..];
    let entry = parsed
        .dep_entries
        .entry((section, target_cfg, dep_key))
        .or_insert_with(|| DepEntry::new(line));
    apply_dep_value(entry, attr_path, value, line);
}

fn apply_dep_value(entry: &mut DepEntry, attr_path: &[String], value: &str, line: usize) {
    if attr_path.is_empty() {
        if let Some(entries) = parse_toml_inline_table(value) {
            for (sub_keys, sub_val) in entries {
                apply_dep_value(entry, &sub_keys, &sub_val, line);
            }
        }
        return;
    }
    if attr_path.len() == 1 && attr_path[0] == "package" {
        if let Some(pkg) = parse_toml_string(value) {
            entry.package = Some((pkg, line));
        }
    } else if attr_path.len() == 1
        && (attr_path[0] == "default-features" || attr_path[0] == "default_features")
    {
        match value.trim() {
            "false" => {
                if entry.default_features != Some(true) {
                    entry.default_features = Some(false);
                }
            }
            "true" => {
                entry.default_features = Some(true);
            }
            _ => {}
        }
    } else if attr_path.len() == 1 && attr_path[0] == "features" {
        if let Some(feats) = parse_toml_string_array(value) {
            for feat in feats {
                entry.features.push((feat, line));
            }
        }
    }
}

fn record_feature_statement(
    parsed: &mut ParsedCargoToml,
    rest: &[String],
    value: &str,
    line: usize,
) {
    if rest.is_empty() {
        if let Some(entries) = parse_toml_inline_table(value) {
            for (sub_keys, sub_val) in entries {
                record_feature_statement(parsed, &sub_keys, &sub_val, line);
            }
        }
        return;
    }
    if rest.len() == 1 {
        if let Some(items) = parse_toml_string_array(value) {
            for item in items {
                parsed.cargo_features.push((rest[0].clone(), item, line));
            }
        }
    }
}

fn record_statement(parsed: &mut ParsedCargoToml, stmt: PendingStmt) {
    if stmt.full_path.len() == 2
        && stmt.full_path[0] == "package"
        && stmt.full_path[1] == "rust-version"
    {
        if let Some(ver) = parse_toml_string(&stmt.value) {
            parsed.rust_version = Some((stmt.line, ver));
        }
        return;
    }
    if stmt.full_path.first().map(String::as_str) == Some("features") {
        record_feature_statement(parsed, &stmt.full_path[1..], &stmt.value, stmt.line);
        return;
    }
    if let Some((section, target_cfg, rest)) = classify_dep_path(&stmt.full_path) {
        record_dep_statement(parsed, section, target_cfg, rest, &stmt.value, stmt.line);
    }
}

pub(crate) fn parse_cargo_toml(toml: &str) -> ParsedCargoToml {
    let mut parsed = ParsedCargoToml::default();
    let mut current_table: Option<Vec<String>> = Some(Vec::new());
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut multiline_delim: Option<&'static str> = None;
    let mut pending: Option<PendingStmt> = None;

    for (idx, raw_line) in toml.lines().enumerate() {
        let line_no = idx + 1;
        if let Some(mut stmt) = pending.take() {
            let chunk = scan_toml_line_and_strip_comment(
                raw_line,
                &mut brace_depth,
                &mut bracket_depth,
                &mut multiline_delim,
            );
            stmt.value.push('\n');
            stmt.value.push_str(chunk);
            if brace_depth == 0 && bracket_depth == 0 && multiline_delim.is_none() {
                record_statement(&mut parsed, stmt);
            } else {
                pending = Some(stmt);
            }
            continue;
        }

        let mut probe_brace = 0usize;
        let mut probe_bracket = 0usize;
        let mut probe_ml = None;
        let stripped = scan_toml_line_and_strip_comment(
            raw_line,
            &mut probe_brace,
            &mut probe_bracket,
            &mut probe_ml,
        );
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('[') {
            if trimmed.starts_with("[[") {
                current_table = None;
                continue;
            }
            if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let segments = parse_toml_header_segments(inner);
                if let Some((section, target_cfg, rest)) = classify_dep_path(&segments) {
                    if let Some(dep_key) = rest.first() {
                        parsed
                            .dep_entries
                            .entry((section, target_cfg, dep_key.clone()))
                            .or_insert_with(|| DepEntry::new(line_no));
                    }
                }
                current_table = Some(segments);
            } else {
                current_table = None;
            }
            continue;
        }

        let Some(table_prefix) = &current_table else {
            // Inside `[[array]]`; still track multiline strings / nesting so body lines aren't misread.
            let _ = scan_toml_line_and_strip_comment(
                raw_line,
                &mut brace_depth,
                &mut bracket_depth,
                &mut multiline_delim,
            );
            if brace_depth > 0 || bracket_depth > 0 || multiline_delim.is_some() {
                pending = Some(PendingStmt {
                    line: line_no,
                    full_path: Vec::new(),
                    value: String::new(),
                });
            }
            continue;
        };

        if let Some((key_segs, rhs)) = split_toml_key_value(raw_line) {
            let mut full_path = table_prefix.clone();
            full_path.extend(key_segs);
            let rhs_clean = scan_toml_line_and_strip_comment(
                rhs,
                &mut brace_depth,
                &mut bracket_depth,
                &mut multiline_delim,
            );
            let stmt = PendingStmt {
                line: line_no,
                full_path,
                value: rhs_clean.trim().to_string(),
            };
            if brace_depth == 0 && bracket_depth == 0 && multiline_delim.is_none() {
                record_statement(&mut parsed, stmt);
            } else {
                pending = Some(stmt);
            }
        }
    }

    if let Some(stmt) = pending {
        record_statement(&mut parsed, stmt);
    }

    parsed
}

fn check_dep_section_allowlist(
    section: DepSection,
    actual: &BTreeMap<String, usize>,
    allowlist: &[&str],
    violations: &mut Vec<String>,
) {
    let allowed: BTreeSet<&str> = allowlist.iter().copied().collect();
    for (crate_name, &line) in actual {
        if !allowed.contains(crate_name.as_str()) {
            violations.push(format!(
                "Cargo.toml:{line}: un-allowlisted crate `{crate_name}` in {} (ADR-0005 minimal dependency footprint)",
                section.label()
            ));
        }
    }
    for &expected in &allowed {
        if !actual.contains_key(expected) {
            violations.push(format!(
                "Cargo.toml: allowlisted crate `{expected}` was not found in {} (prune stale allowlist entry in tests/policy/cargo_deps.rs)",
                section.label()
            ));
        }
    }
}

fn resolved_deps_by_section(
    parsed: &ParsedCargoToml,
) -> (
    BTreeMap<String, usize>,
    BTreeMap<String, usize>,
    BTreeMap<String, usize>,
) {
    let mut deps = BTreeMap::new();
    let mut dev_deps = BTreeMap::new();
    let mut build_deps = BTreeMap::new();
    for ((section, _, dep_key), entry) in &parsed.dep_entries {
        let (crate_name, line) = entry.resolved_name(dep_key);
        let map = match section {
            DepSection::Dependencies => &mut deps,
            DepSection::DevDependencies => &mut dev_deps,
            DepSection::BuildDependencies => &mut build_deps,
        };
        map.entry(crate_name.to_string()).or_insert(line);
    }
    (deps, dev_deps, build_deps)
}

fn check_cargo_dependencies_allowlist(
    cargo_toml: &str,
    allowed_deps: &[&str],
    allowed_dev_deps: &[&str],
    allowed_build_deps: &[&str],
) -> Vec<String> {
    let parsed = parse_cargo_toml(cargo_toml);
    let (dependencies, dev_dependencies, build_dependencies) = resolved_deps_by_section(&parsed);
    let mut violations = Vec::new();
    check_dep_section_allowlist(
        DepSection::Dependencies,
        &dependencies,
        allowed_deps,
        &mut violations,
    );
    check_dep_section_allowlist(
        DepSection::DevDependencies,
        &dev_dependencies,
        allowed_dev_deps,
        &mut violations,
    );
    check_dep_section_allowlist(
        DepSection::BuildDependencies,
        &build_dependencies,
        allowed_build_deps,
        &mut violations,
    );
    violations
}

fn check_gix_features_allowlist(cargo_toml: &str, allowed_features: &[&str]) -> Vec<String> {
    let parsed = parse_cargo_toml(cargo_toml);
    let mut violations = Vec::new();

    let mut gix_entries = Vec::new();
    let mut gix_dep_keys: BTreeSet<&str> = BTreeSet::from(["gix"]);
    for ((section, target_cfg, dep_key), entry) in &parsed.dep_entries {
        let (crate_name, _) = entry.resolved_name(dep_key);
        if crate_name == "gix" {
            gix_dep_keys.insert(dep_key.as_str());
            gix_entries.push((*section, target_cfg.as_deref(), entry));
        }
    }

    if gix_entries.is_empty() {
        violations.push(
            "Cargo.toml: missing `gix` dependency specification (ADR-0005 / ADR-0013)".to_string(),
        );
        return violations;
    }

    let allowed: BTreeSet<&str> = allowed_features.iter().copied().collect();
    let mut seen_features: BTreeSet<String> = BTreeSet::new();

    for (section, target_cfg, spec) in gix_entries {
        let scope_desc = match target_cfg {
            Some(cfg) => format!(
                "[target.{cfg}.{}]",
                section.label().trim_matches(['[', ']'])
            ),
            None => section.label().to_string(),
        };
        if spec.default_features != Some(false) {
            violations.push(format!(
                "Cargo.toml:{}: `gix` in {scope_desc} must set `default-features = false` (ADR-0005 / ADR-0013)",
                spec.line
            ));
        }
        for (feat, line) in &spec.features {
            if !allowed.contains(feat.as_str()) {
                violations.push(format!(
                    "Cargo.toml:{line}: un-allowlisted `gix` feature `{feat}` in {scope_desc} (ADR-0005 / ADR-0013)"
                ));
            } else {
                seen_features.insert(feat.clone());
            }
        }
    }

    for (feature_name, member, line) in &parsed.cargo_features {
        if let Some((dep_part, feat)) = member.split_once('/') {
            let dep_key = dep_part.strip_suffix('?').unwrap_or(dep_part);
            if gix_dep_keys.contains(dep_key) {
                if !allowed.contains(feat) {
                    violations.push(format!(
                        "Cargo.toml:{line}: un-allowlisted `gix` feature `{feat}` in [features] `{feature_name}` (ADR-0005 / ADR-0013)"
                    ));
                } else {
                    seen_features.insert(feat.to_string());
                }
            }
        }
    }

    for &expected in &allowed {
        if !seen_features.contains(expected) {
            violations.push(format!(
                "Cargo.toml: allowlisted `gix` feature `{expected}` was not found (prune stale ALLOWED_GIX_FEATURES entry in tests/policy/cargo_deps.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

#[test]
fn policy_cargo_dependencies_allowlist() {
    let root = repo_root();
    let cargo_toml = read_repo_file(&root, "Cargo.toml");
    assert_no_violations(
        "ADR-0005 Cargo.toml dependency allowlist",
        &check_cargo_dependencies_allowlist(
            &cargo_toml,
            ALLOWED_DEPENDENCIES,
            ALLOWED_DEV_DEPENDENCIES,
            ALLOWED_BUILD_DEPENDENCIES,
        ),
    );
}

#[test]
fn policy_gix_default_features_and_feature_allowlist() {
    let root = repo_root();
    let cargo_toml = read_repo_file(&root, "Cargo.toml");
    assert_no_violations(
        "ADR-0005 / ADR-0013 gix default-features = false and feature allowlist",
        &check_gix_features_allowlist(&cargo_toml, ALLOWED_GIX_FEATURES),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_cargo_dependencies_allowlist() {
    let good = r#"
[package]
name = "tasks"
description = """
[dependencies]
fake_in_multiline = "1"
dependencies.fake_dotted = "1"
"""

# [dependencies]
# commented_out = "1"
# dependencies.commented_dotted = "1"

[dependencies]
gix = { version = "0.91.0", default-features = false, features = [
    "sha1",
    # "commented = 1"
    "basic",
] }
libc = "0.2"
serde = { version = "1", features = ["derive"] }
serde_json = "1"

[dev-dependencies]
tempfile = "3"

[lints.rust]
unsafe_op_in_unsafe_fn = "warn"
"#;
    assert!(
        check_cargo_dependencies_allowlist(
            good,
            ALLOWED_DEPENDENCIES,
            ALLOWED_DEV_DEPENDENCIES,
            ALLOWED_BUILD_DEPENDENCIES,
        )
        .is_empty()
    );

    let bad = r#"
dependencies.root_rogue = "1.0"
dev-dependencies.root_dev_rogue = "1.0"
build-dependencies.root_build_rogue = "1.0"
dependencies = { inline_rogue = "1.0" }

[dependencies]
gix = "0.91"
rogue = "1.0"

[dependencies.subtable_rogue]
version = "0.1"

[target.'cfg(unix)']
dependencies.target_dotted_rogue = "0.3"
dev-dependencies.target_dev_dotted_rogue = "0.4"
build-dependencies.target_build_dotted_rogue = "0.5"

[target.'cfg(unix)'.dev-dependencies]
tempfile = "3"
dev_rogue = "0.2"

[build-dependencies]
cc = "1"
"#;
    let violations =
        check_cargo_dependencies_allowlist(bad, &["gix", "stale_dep"], &["tempfile"], &[]);
    assert_eq!(violations.len(), 12, "got: {violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:2") && v.contains("root_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:3") && v.contains("root_dev_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:4") && v.contains("root_build_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:5") && v.contains("inline_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:9") && v.contains("rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:11") && v.contains("subtable_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:15") && v.contains("target_dotted_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:16") && v.contains("target_dev_dotted_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:17") && v.contains("target_build_dotted_rogue"))
    );
    assert!(violations.iter().any(|v| v.contains("stale_dep")));
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:21") && v.contains("dev_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:24") && v.contains("cc"))
    );
}

#[test]
fn self_test_gix_features_allowlist() {
    let good_inline = r#"
[dependencies]
gix = { version = "0.91.0", default-features = false, features = [
    "sha1",
    # "max-performance",
    "sha256",
    "basic",
    "merge",
    "status",
    "encoding-legacy",
    "encoding-asian",
] }
"#;
    assert!(check_gix_features_allowlist(good_inline, ALLOWED_GIX_FEATURES).is_empty());

    let good_subtable = r#"
[dependencies.gix]
version = "0.91.0"
default-features = false
features = ["sha1", "sha256", "basic", "merge", "status", "encoding-legacy", "encoding-asian"]
"#;
    assert!(check_gix_features_allowlist(good_subtable, ALLOWED_GIX_FEATURES).is_empty());

    let good_dotted = r#"
dependencies.gix.version = "0.91.0"
dependencies.gix.default-features = false
dependencies.gix.features = ["sha1", "basic"]
"#;
    assert!(check_gix_features_allowlist(good_dotted, &["sha1", "basic"]).is_empty());

    // Missing default-features = false (shorthand string or omitted key) must fail.
    let bad_shorthand = "[dependencies]\ngix = \"0.91.0\"\n";
    let shorthand_v = check_gix_features_allowlist(bad_shorthand, &["sha1"]);
    assert_eq!(shorthand_v.len(), 2, "got: {shorthand_v:?}");
    assert!(
        shorthand_v
            .iter()
            .any(|v| v.contains("Cargo.toml:2") && v.contains("default-features = false"))
    );

    // Extra feature, default-features = true, and stale allowlist entry must fail.
    let bad_features = r#"
[dependencies]
gix = { version = "0.91.0", default-features = true, features = ["sha1", "max-performance"] }
"#;
    let feat_v = check_gix_features_allowlist(bad_features, &["sha1", "stale-feat"]);
    assert_eq!(feat_v.len(), 3, "got: {feat_v:?}");
    assert!(
        feat_v
            .iter()
            .any(|v| v.contains("default-features = false"))
    );
    assert!(feat_v.iter().any(|v| v.contains("max-performance")));
    assert!(feat_v.iter().any(|v| v.contains("stale-feat")));
}

#[test]
fn self_test_cargo_toml_parser_bypasses() {
    // 1. Legacy underscore table aliases (`dev_dependencies`, `build_dependencies`).
    let underscore_tables = r#"
[dependencies]
gix = "0.91"

[dev_dependencies]
tempfile = "3"
rogue_dev_under = "0.1"

[build_dependencies]
rogue_build_under = "0.2"

[target.'cfg(unix)'.dev_dependencies]
rogue_target_dev_under = "0.3"

[target.'cfg(unix)'.build_dependencies]
rogue_target_build_under = "0.4"
"#;
    let under_v =
        check_cargo_dependencies_allowlist(underscore_tables, &["gix"], &["tempfile"], &[]);
    assert_eq!(under_v.len(), 4, "got: {under_v:?}");
    assert!(under_v.iter().any(|v| v.contains("rogue_dev_under")));
    assert!(under_v.iter().any(|v| v.contains("rogue_build_under")));
    assert!(under_v.iter().any(|v| v.contains("rogue_target_dev_under")));
    assert!(
        under_v
            .iter()
            .any(|v| v.contains("rogue_target_build_under"))
    );

    // 2. `package = "..."` dependency renames hiding behind allowlisted keys.
    let package_renames = r#"
[dependencies]
gix = "0.91"
serde = { package = "rogue_inline", version = "1" }
libc.package = "rogue_dotted"
libc.version = "0.2"

[dependencies.serde_json]
package = "rogue_subtable"
version = "1"

[dev-dependencies]
tempfile = "3"
"#;
    let rename_v = check_cargo_dependencies_allowlist(
        package_renames,
        &["gix", "serde", "libc", "serde_json"],
        &["tempfile"],
        &[],
    );
    assert_eq!(rename_v.len(), 6, "got: {rename_v:?}");
    assert!(rename_v.iter().any(|v| v.contains("rogue_inline")));
    assert!(rename_v.iter().any(|v| v.contains("rogue_dotted")));
    assert!(rename_v.iter().any(|v| v.contains("rogue_subtable")));
    assert!(
        rename_v
            .iter()
            .any(|v| v.contains("`serde`") && v.contains("not found"))
    );
    assert!(
        rename_v
            .iter()
            .any(|v| v.contains("`libc`") && v.contains("not found"))
    );
    assert!(
        rename_v
            .iter()
            .any(|v| v.contains("`serde_json`") && v.contains("not found"))
    );

    // 3. `[features]` enabling un-allowlisted `gix` features (direct, weak, dotted, inline, and aliased).
    let features_bypass = r#"
[dependencies]
my_gix = { package = "gix", version = "0.91.0", default-features = false, features = ["sha1"] }

[features]
default = ["my_gix/max", "serde/derive"]
weak = ["my_gix?/max-performance"]
allowed_ref = ["my_gix/sha1"]
"#;
    let feat_bypass_v = check_gix_features_allowlist(features_bypass, &["sha1"]);
    assert_eq!(feat_bypass_v.len(), 2, "got: {feat_bypass_v:?}");
    assert!(
        feat_bypass_v
            .iter()
            .any(|v| v.contains("`max`") && v.contains("[features] `default`"))
    );
    assert!(
        feat_bypass_v
            .iter()
            .any(|v| v.contains("`max-performance`") && v.contains("[features] `weak`"))
    );

    let root_features_bypass = r#"
features.default = ["gix/max"]
features = { extra = ["gix?/max-performance"] }

[dependencies]
gix = { version = "0.91.0", default-features = false, features = ["sha1"] }
"#;
    let root_feat_v = check_gix_features_allowlist(root_features_bypass, &["sha1"]);
    assert_eq!(root_feat_v.len(), 2, "got: {root_feat_v:?}");
    assert!(root_feat_v.iter().any(|v| v.contains("Cargo.toml:2")
        && v.contains("`max`")
        && v.contains("[features] `default`")));
    assert!(root_feat_v.iter().any(|v| v.contains("Cargo.toml:3")
        && v.contains("`max-performance`")
        && v.contains("[features] `extra`")));
}
