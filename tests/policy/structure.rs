use std::collections::{BTreeMap, BTreeSet};

use crate::cfg_test::{
    byte_in_spans, cfg_test_byte_spans, count_production_lines, find_standalone_cfg_test_files,
    resolve_child_module_candidates,
};
use crate::lexer::{
    Token, TokenKind, as_file_refs, assert_no_violations, collect_rs_files, find_matching_delim,
    find_matching_open_delim, load_repo_files, repo_root, scan_until_semicolon,
    split_top_level_commas, tokenize,
};

// ---------------------------------------------------------------------------
// ADR-0015 structural budgets & no speculative traits
// ---------------------------------------------------------------------------

const NORMAL_PROD_LINE_CAP: usize = 2_000;
const TRUST_BOUNDARY_PROD_LINE_CAP: usize = 2_700;
const COMPOSITION_ROOT_PROD_LINE_CAP: usize = 650;

const TRUST_BOUNDARY_ALLOWLIST: &[&str] = &[
    // ADR-0015 deliberate counterexamples: single-file fail-closed security boundaries
    "src/discovery.rs",
    "src/inspect.rs",
];

const COMPOSITION_ROOTS: &[&str] = &[
    "src/main.rs",
    "src/lib.rs",
    "src/store/mod.rs",
    "src/sparse_merge/mod.rs",
    "src/sys/mod.rs",
    "src/cli/mod.rs",
    "src/cli/workflow/mod.rs",
];

const ALLOWED_PROD_TRAITS: &[(&str, &str)] = &[];

fn check_production_line_budgets(
    files: &[(&str, &str)],
    composition_roots: &[&str],
    trust_boundaries: &[&str],
) -> Vec<String> {
    let mut violations = Vec::new();
    let test_only = find_standalone_cfg_test_files(files);
    let file_set: BTreeSet<&str> = files.iter().map(|&(p, _)| p).collect();

    for &path in composition_roots.iter().chain(trust_boundaries.iter()) {
        if !file_set.contains(path) {
            violations.push(format!(
                "{path}: configured ADR-0015 budget entry does not exist (update tests/policy/structure.rs)"
            ));
        }
    }

    for &(path, src) in files {
        if test_only.contains(path) {
            continue;
        }
        let prod_lines = count_production_lines(src);
        let (cap, label) = if composition_roots.contains(&path) {
            (COMPOSITION_ROOT_PROD_LINE_CAP, "composition/dispatch root")
        } else if trust_boundaries.contains(&path) {
            if prod_lines <= NORMAL_PROD_LINE_CAP {
                violations.push(format!(
                    "{path}:1: allowlisted trust-boundary module has {prod_lines} production lines (<= normal cap {NORMAL_PROD_LINE_CAP}); prune stale TRUST_BOUNDARY_ALLOWLIST entry in tests/policy/structure.rs (ADR-0015)"
                ));
            }
            (
                TRUST_BOUNDARY_PROD_LINE_CAP,
                "allowlisted trust-boundary module",
            )
        } else {
            (NORMAL_PROD_LINE_CAP, "production module")
        };
        if prod_lines > cap {
            violations.push(format!(
                "{path}:1: {label} has {prod_lines} production lines (cap: {cap}, ADR-0015)"
            ));
        }
    }
    violations
}

fn check_no_speculative_traits(files: &[(&str, &str)], allowlist: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    let test_only = find_standalone_cfg_test_files(files);
    let allowed: BTreeSet<(&str, &str)> = allowlist.iter().copied().collect();

    for &(path, src) in files {
        if test_only.contains(path) {
            continue;
        }
        let tokens = tokenize(src);
        let cfg_test_spans = cfg_test_byte_spans(src, &tokens);
        for (idx, tok) in tokens.iter().enumerate() {
            if tok.is_ident(src, "trait") && !byte_in_spans(tok.start, &cfg_test_spans) {
                let trait_name = tokens
                    .get(idx + 1)
                    .filter(|t| t.kind == TokenKind::Ident)
                    .map(|t| t.text(src))
                    .unwrap_or("<unnamed>");
                if !allowed.contains(&(path, trait_name)) {
                    violations.push(format!(
                        "{}:{}: un-allowlisted production `trait {trait_name}` definition in `src/` (ADR-0015 prefers concrete structs and narrow hooks over speculative traits)",
                        path, tok.line
                    ));
                }
            }
        }
    }
    violations
}

// ---------------------------------------------------------------------------
// ADR-0015 dead public test-seam detector
// ---------------------------------------------------------------------------

const ALLOWED_PUBLIC_FUNCTIONS: &[(&str, &str)] = &[];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModuleReachability {
    PubReachable,
    PrivateSubmoduleOfPub {
        parent_path: String,
        mod_name: String,
    },
    NonPub,
}

#[derive(Default)]
struct PubUseReexports {
    glob_mods: BTreeSet<String>,
    /// Map from `(mod_name, item_name)` -> exported external name (may be aliased via `as`).
    explicit: BTreeMap<(String, String), String>,
}

fn is_bare_pub(tokens: &[Token], idx: usize, src: &str) -> bool {
    tokens.get(idx).is_some_and(|t| t.is_ident(src, "pub"))
        && !tokens.get(idx + 1).is_some_and(|t| t.is_punct('('))
}

fn collect_pub_use_reexports(
    src: &str,
    tokens: &[Token],
    cfg_test_spans: &[(usize, usize)],
) -> PubUseReexports {
    let mut out = PubUseReexports::default();
    let mut brace_depth = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('{') {
            brace_depth += 1;
            idx += 1;
            continue;
        }
        if tokens[idx].is_punct('}') {
            brace_depth = brace_depth.saturating_sub(1);
            idx += 1;
            continue;
        }
        if brace_depth == 0
            && is_bare_pub(tokens, idx, src)
            && tokens.get(idx + 1).is_some_and(|t| t.is_ident(src, "use"))
            && !byte_in_spans(tokens[idx].start, cfg_test_spans)
        {
            let semi = scan_until_semicolon(tokens, idx + 2);
            let tree = &tokens[idx + 2..semi];
            parse_pub_use_tree(tree, src, &mut out);
            idx = semi + 1;
            continue;
        }
        idx += 1;
    }
    out
}

fn parse_pub_use_tree(tree: &[Token], src: &str, out: &mut PubUseReexports) {
    let tree = if tree.len() >= 3
        && tree[0].is_ident(src, "self")
        && tree[1].is_punct(':')
        && tree[2].is_punct(':')
    {
        &tree[3..]
    } else {
        tree
    };
    if tree.len() < 4
        || tree[0].kind != TokenKind::Ident
        || !tree[1].is_punct(':')
        || !tree[2].is_punct(':')
    {
        return;
    }
    let mod_name = tree[0].text(src);
    let rest = &tree[3..];
    if rest.len() == 1 && rest[0].is_punct('*') {
        out.glob_mods.insert(mod_name.to_string());
    } else if rest.first().is_some_and(|t| t.is_punct('{')) {
        if let Some(close) = find_matching_delim(rest, 0) {
            for part in split_top_level_commas(&rest[1..close]) {
                record_pub_use_leaf(mod_name, part, src, out);
            }
        }
    } else {
        record_pub_use_leaf(mod_name, rest, src, out);
    }
}

fn record_pub_use_leaf(mod_name: &str, part: &[Token], src: &str, out: &mut PubUseReexports) {
    if part.is_empty() {
        return;
    }
    if part.len() == 1 && part[0].is_punct('*') {
        out.glob_mods.insert(mod_name.to_string());
        return;
    }
    if part[0].kind != TokenKind::Ident {
        return;
    }
    let item_name = part[0].text(src);
    if part.len() == 1 {
        out.explicit.insert(
            (mod_name.to_string(), item_name.to_string()),
            item_name.to_string(),
        );
    } else if part.len() == 3 && part[1].is_ident(src, "as") && part[2].kind == TokenKind::Ident {
        out.explicit.insert(
            (mod_name.to_string(), item_name.to_string()),
            part[2].text(src).to_string(),
        );
    }
}

fn classify_src_module_reachability(
    src_files: &[(&str, &str)],
    standalone_test_files: &BTreeSet<String>,
) -> (
    BTreeMap<String, ModuleReachability>,
    BTreeMap<String, PubUseReexports>,
) {
    let file_map: BTreeMap<&str, &str> = src_files.iter().copied().collect();
    let mut reach: BTreeMap<String, ModuleReachability> = BTreeMap::new();
    let mut reexports: BTreeMap<String, PubUseReexports> = BTreeMap::new();

    if !file_map.contains_key("src/lib.rs") {
        for &(path, _) in src_files {
            if !standalone_test_files.contains(path) && path != "src/main.rs" {
                reach.insert(path.to_string(), ModuleReachability::PubReachable);
            }
        }
        return (reach, reexports);
    }

    reach.insert("src/lib.rs".to_string(), ModuleReachability::PubReachable);
    let mut queue = vec!["src/lib.rs".to_string()];

    while let Some(parent_path) = queue.pop() {
        let Some(&src) = file_map.get(parent_path.as_str()) else {
            continue;
        };
        let parent_reach = reach
            .get(&parent_path)
            .cloned()
            .unwrap_or(ModuleReachability::NonPub);
        let tokens = tokenize(src);
        let cfg_test_spans = cfg_test_byte_spans(src, &tokens);

        if parent_reach == ModuleReachability::PubReachable {
            reexports.insert(
                parent_path.clone(),
                collect_pub_use_reexports(src, &tokens, &cfg_test_spans),
            );
        }

        let mut brace_depth = 0usize;
        let mut idx = 0usize;
        while idx < tokens.len() {
            if tokens[idx].is_punct('{') {
                brace_depth += 1;
                idx += 1;
                continue;
            }
            if tokens[idx].is_punct('}') {
                brace_depth = brace_depth.saturating_sub(1);
                idx += 1;
                continue;
            }
            if brace_depth == 0
                && tokens[idx].is_ident(src, "mod")
                && tokens
                    .get(idx + 1)
                    .is_some_and(|t| t.kind == TokenKind::Ident)
                && tokens.get(idx + 2).is_some_and(|t| t.is_punct(';'))
                && !byte_in_spans(tokens[idx].start, &cfg_test_spans)
            {
                let mod_name = tokens[idx + 1].text(src);
                let vis_kind = classify_mod_visibility(&tokens, idx, src);
                let child_reach = match (&parent_reach, vis_kind) {
                    (ModuleReachability::PubReachable, ModVis::Pub) => {
                        ModuleReachability::PubReachable
                    }
                    (ModuleReachability::PubReachable, ModVis::Private | ModVis::RestrictedPub) => {
                        ModuleReachability::PrivateSubmoduleOfPub {
                            parent_path: parent_path.clone(),
                            mod_name: mod_name.to_string(),
                        }
                    }
                    _ => ModuleReachability::NonPub,
                };
                for candidate in resolve_child_module_candidates(&parent_path, mod_name) {
                    if file_map.contains_key(candidate.as_str())
                        && !standalone_test_files.contains(&candidate)
                        && !reach.contains_key(&candidate)
                    {
                        reach.insert(candidate.clone(), child_reach.clone());
                        queue.push(candidate);
                    }
                }
            }
            idx += 1;
        }
    }

    (reach, reexports)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModVis {
    Pub,
    RestrictedPub,
    Private,
}

fn classify_mod_visibility(tokens: &[Token], mod_idx: usize, src: &str) -> ModVis {
    if mod_idx == 0 {
        return ModVis::Private;
    }
    if tokens[mod_idx - 1].is_ident(src, "pub") {
        return ModVis::Pub;
    }
    if tokens[mod_idx - 1].is_punct(')') {
        if let Some(open) = find_matching_open_delim(tokens, mod_idx - 1) {
            if open > 0 && tokens[open - 1].is_ident(src, "pub") {
                return ModVis::RestrictedPub;
            }
        }
    }
    ModVis::Private
}

#[derive(Debug, Clone)]
struct CratePublicFn {
    path: String,
    line: usize,
    name: String,
    external_name: String,
}

struct ModuleScanCtx<'a> {
    path: &'a str,
    src: &'a str,
    tokens: &'a [Token],
    reach: &'a ModuleReachability,
    reexports: &'a BTreeMap<String, PubUseReexports>,
    cfg_test_spans: &'a [(usize, usize)],
}

fn collect_crate_public_fns_in_file(
    path: &str,
    src: &str,
    reach: &ModuleReachability,
    reexports: &BTreeMap<String, PubUseReexports>,
) -> Vec<CratePublicFn> {
    if *reach == ModuleReachability::NonPub {
        return Vec::new();
    }
    let tokens = tokenize(src);
    let cfg_test_spans = cfg_test_byte_spans(src, &tokens);
    let ctx = ModuleScanCtx {
        path,
        src,
        tokens: &tokens,
        reach,
        reexports,
        cfg_test_spans: &cfg_test_spans,
    };
    let mut out = Vec::new();
    scan_module_scope_for_pub_fns(&ctx, 0, tokens.len(), &mut out);
    out
}

fn scan_module_scope_for_pub_fns(
    ctx: &ModuleScanCtx<'_>,
    start: usize,
    end: usize,
    out: &mut Vec<CratePublicFn>,
) {
    let tokens = ctx.tokens;
    let src = ctx.src;
    let mut idx = start;
    while idx < end {
        if byte_in_spans(tokens[idx].start, ctx.cfg_test_spans) {
            idx += 1;
            continue;
        }
        if tokens[idx].is_punct('#') {
            let open = if tokens.get(idx + 1).is_some_and(|t| t.is_punct('!'))
                && tokens.get(idx + 2).is_some_and(|t| t.is_punct('['))
            {
                Some(idx + 2)
            } else if tokens.get(idx + 1).is_some_and(|t| t.is_punct('[')) {
                Some(idx + 1)
            } else {
                None
            };
            if let Some(open_idx) = open {
                if let Some(close) = find_matching_delim(tokens, open_idx) {
                    idx = close + 1;
                    continue;
                }
            }
        }
        if tokens[idx].is_ident(src, "mod")
            && tokens
                .get(idx + 1)
                .is_some_and(|t| t.kind == TokenKind::Ident)
            && tokens.get(idx + 2).is_some_and(|t| t.is_punct('{'))
        {
            if let Some(close) = find_matching_delim(tokens, idx + 2) {
                let is_pub_mod = classify_mod_visibility(tokens, idx, src) == ModVis::Pub;
                if is_pub_mod && *ctx.reach == ModuleReachability::PubReachable {
                    scan_module_scope_for_pub_fns(ctx, idx + 3, close, out);
                }
                idx = close + 1;
                continue;
            }
        }
        if tokens[idx].is_ident(src, "impl") {
            if let Some((body_open, body_close)) = find_next_braced_body(tokens, idx + 1, end) {
                scan_impl_body_for_pub_fns(ctx, body_open + 1, body_close, out);
                idx = body_close + 1;
                continue;
            }
        }
        if is_bare_pub(tokens, idx, src) {
            if let Some((fn_name, fn_line, after_fn_name)) =
                match_pub_fn_signature(tokens, idx + 1, end, src)
            {
                if let Some(external_name) =
                    resolve_free_pub_fn_external_name(ctx.reach, ctx.reexports, fn_name)
                {
                    out.push(CratePublicFn {
                        path: ctx.path.to_string(),
                        line: fn_line,
                        name: fn_name.to_string(),
                        external_name,
                    });
                }
                idx = skip_item_after_header(tokens, after_fn_name, end);
                continue;
            }
        }
        if tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        }
        idx += 1;
    }
}

fn scan_impl_body_for_pub_fns(
    ctx: &ModuleScanCtx<'_>,
    start: usize,
    end: usize,
    out: &mut Vec<CratePublicFn>,
) {
    let tokens = ctx.tokens;
    let src = ctx.src;
    let mut idx = start;
    while idx < end {
        if byte_in_spans(tokens[idx].start, ctx.cfg_test_spans) {
            idx += 1;
            continue;
        }
        if is_bare_pub(tokens, idx, src) {
            if let Some((fn_name, fn_line, after_fn_name)) =
                match_pub_fn_signature(tokens, idx + 1, end, src)
            {
                out.push(CratePublicFn {
                    path: ctx.path.to_string(),
                    line: fn_line,
                    name: fn_name.to_string(),
                    external_name: fn_name.to_string(),
                });
                idx = skip_item_after_header(tokens, after_fn_name, end);
                continue;
            }
        }
        if tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        }
        idx += 1;
    }
}

fn find_next_braced_body(tokens: &[Token], mut idx: usize, end: usize) -> Option<(usize, usize)> {
    while idx < end {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct('{') {
            let close = find_matching_delim(tokens, idx)?;
            return Some((idx, close));
        } else if tokens[idx].is_punct(';') {
            return None;
        }
        idx += 1;
    }
    None
}

fn skip_item_after_header(tokens: &[Token], mut idx: usize, end: usize) -> usize {
    while idx < end {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                return close + 1;
            }
        } else if tokens[idx].is_punct(';') {
            return idx + 1;
        }
        idx += 1;
    }
    end
}

fn match_pub_fn_signature<'a>(
    tokens: &[Token],
    mut cur: usize,
    end: usize,
    src: &'a str,
) -> Option<(&'a str, usize, usize)> {
    while cur < end {
        let tok = tokens[cur];
        if tok.is_ident(src, "async") || tok.is_ident(src, "const") || tok.is_ident(src, "unsafe") {
            cur += 1;
            continue;
        }
        if tok.is_ident(src, "extern") {
            cur += 1;
            if cur < end && tokens[cur].kind == TokenKind::Literal {
                cur += 1;
            }
            continue;
        }
        break;
    }
    if cur + 1 < end && tokens[cur].is_ident(src, "fn") && tokens[cur + 1].kind == TokenKind::Ident
    {
        Some((tokens[cur + 1].text(src), tokens[cur].line, cur + 2))
    } else {
        None
    }
}

fn resolve_free_pub_fn_external_name(
    reach: &ModuleReachability,
    reexports: &BTreeMap<String, PubUseReexports>,
    fn_name: &str,
) -> Option<String> {
    match reach {
        ModuleReachability::PubReachable => Some(fn_name.to_string()),
        ModuleReachability::PrivateSubmoduleOfPub {
            parent_path,
            mod_name,
        } => {
            let parent_reexports = reexports.get(parent_path)?;
            if let Some(alias) = parent_reexports
                .explicit
                .get(&(mod_name.clone(), fn_name.to_string()))
            {
                return Some(alias.clone());
            }
            if parent_reexports.glob_mods.contains(mod_name) {
                return Some(fn_name.to_string());
            }
            None
        }
        ModuleReachability::NonPub => None,
    }
}

fn collect_identifier_set(files: &[(&str, &str)]) -> BTreeSet<String> {
    let mut idents = BTreeSet::new();
    for &(_, src) in files {
        let tokens = tokenize(src);
        for tok in tokens {
            if tok.kind == TokenKind::Ident {
                idents.insert(tok.text(src).to_string());
            }
        }
    }
    idents
}

fn check_no_dead_public_test_seams(
    src_files: &[(&str, &str)],
    external_files: &[(&str, &str)],
    allowlist: &[(&str, &str)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let standalone_test_files = find_standalone_cfg_test_files(src_files);
    let (reach_map, reexports) =
        classify_src_module_reachability(src_files, &standalone_test_files);
    let external_idents = collect_identifier_set(external_files);
    let allowed: BTreeSet<(&str, &str)> = allowlist.iter().copied().collect();
    let mut used_allowlist: BTreeSet<(String, String)> = BTreeSet::new();

    for &(path, src) in src_files {
        let Some(reach) = reach_map.get(path) else {
            continue;
        };
        for item in collect_crate_public_fns_in_file(path, src, reach, &reexports) {
            if external_idents.contains(&item.external_name) {
                continue;
            }
            if allowed.contains(&(item.path.as_str(), item.name.as_str())) {
                used_allowlist.insert((item.path, item.name));
            } else {
                violations.push(format!(
                    "{}:{}: crate-public `pub fn {}` is not referenced in `src/main.rs` or `tests/`; narrow to `pub(crate)` / `pub(super)` or remove dead wrapper (ADR-0015)",
                    item.path, item.line, item.name
                ));
            }
        }
    }

    for &(path, fn_name) in &allowed {
        if !used_allowlist.contains(&(path.to_string(), fn_name.to_string())) {
            violations.push(format!(
                "{path}: allowlisted public function `{fn_name}` is now externally referenced, narrowed, or removed; prune stale ALLOWED_PUBLIC_FUNCTIONS entry in tests/policy/structure.rs (ADR-0015)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

#[test]
fn policy_production_module_line_budgets() {
    let root = repo_root();
    let loaded = load_repo_files(&root, collect_rs_files(&root, "src"));
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0015 production module line budgets",
        &check_production_line_budgets(&refs, COMPOSITION_ROOTS, TRUST_BOUNDARY_ALLOWLIST),
    );
}

#[test]
fn policy_no_speculative_traits_in_production_src() {
    let root = repo_root();
    let loaded = load_repo_files(&root, collect_rs_files(&root, "src"));
    let refs = as_file_refs(&loaded);

    assert_no_violations(
        "ADR-0015 no speculative traits in production src/",
        &check_no_speculative_traits(&refs, ALLOWED_PROD_TRAITS),
    );
}

#[test]
fn policy_no_dead_public_test_seams() {
    let root = repo_root();
    let src_loaded = load_repo_files(&root, collect_rs_files(&root, "src"));

    let mut ext_paths = vec!["src/main.rs".to_string(), "build.rs".to_string()];
    ext_paths.extend(
        collect_rs_files(&root, "tests")
            .into_iter()
            .filter(|p| p != "tests/policy.rs" && !p.starts_with("tests/policy/")),
    );
    let ext_loaded = load_repo_files(&root, ext_paths);

    let src_refs = as_file_refs(&src_loaded);
    let ext_refs = as_file_refs(&ext_loaded);

    assert_no_violations(
        "ADR-0015 dead public test-seam detector",
        &check_no_dead_public_test_seams(&src_refs, &ext_refs, ALLOWED_PUBLIC_FUNCTIONS),
    );
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

#[test]
fn self_test_cfg_test_stripping_budgets_and_trait_ban() {
    let mut big_with_tests = String::from("fn prod() {}\n");
    big_with_tests.push_str(
        "#[cfg(all(test, target_os = \"linux\"))]\nmod tests {\n    trait TestOnlyTrait {}\n",
    );
    for i in 0..2_500 {
        big_with_tests.push_str(&format!("    fn t_{i}() {{}}\n"));
    }
    big_with_tests.push_str("}\n");

    assert_eq!(count_production_lines(&big_with_tests), 1);
    let files = [
        ("src/small_prod.rs", big_with_tests.as_str()),
        (
            "src/mod.rs",
            "#[cfg(test)]\nmod tests;\n#[cfg(all(test, unix))]\n#[path = \"extra_tests.rs\"]\nmod extra;\nfn root() {}\n",
        ),
        ("src/tests.rs", "trait AllowedInTestFile {}\n"),
        ("src/extra_tests.rs", "trait AllowedInPathTestFile {}\n"),
    ];
    assert!(check_production_line_budgets(&files, &[], &[]).is_empty());
    assert!(check_no_speculative_traits(&files, &[]).is_empty());

    let over_budget = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP + 1);
    let budget_violations =
        check_production_line_budgets(&[("src/huge.rs", &over_budget)], &[], &[]);
    assert_eq!(budget_violations.len(), 1);
    assert!(budget_violations[0].contains("src/huge.rs:1"));

    let over_root = "fn a() {}\n".repeat(COMPOSITION_ROOT_PROD_LINE_CAP + 1);
    let root_violations =
        check_production_line_budgets(&[("src/sys/mod.rs", &over_root)], &["src/sys/mod.rs"], &[]);
    assert_eq!(root_violations.len(), 1);
    assert!(root_violations[0].contains("src/sys/mod.rs:1"));

    let valid_tb = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP + 10);
    assert!(
        check_production_line_budgets(&[("src/tb.rs", &valid_tb)], &[], &["src/tb.rs"]).is_empty()
    );
    let stale_tb = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP);
    let stale_tb_violations =
        check_production_line_budgets(&[("src/tb.rs", &stale_tb)], &[], &["src/tb.rs"]);
    assert_eq!(stale_tb_violations.len(), 1, "got: {stale_tb_violations:?}");
    assert!(stale_tb_violations[0].contains("prune stale TRUST_BOUNDARY_ALLOWLIST"));

    let prod_trait = "fn ok() {}\n\npub trait Speculative {\n    fn run(&self);\n}\n";
    let trait_violations = check_no_speculative_traits(&[("src/spec.rs", prod_trait)], &[]);
    assert_eq!(trait_violations.len(), 1);
    assert!(
        trait_violations[0].contains("src/spec.rs:3"),
        "expected file:line diagnostic, got: {trait_violations:?}"
    );
}

#[test]
fn self_test_dead_public_test_seams() {
    let lib_rs = r#"
pub mod api;
pub mod store;
pub(crate) mod sys;
mod internal;
"#;
    let api_rs = r#"
pub fn used_in_test() {}
pub fn dead_public_fn() {}
pub(crate) fn crate_only() {}
pub(super) fn super_only() {}
fn private_fn() {}
mod inline_priv {
    pub fn hidden_in_inline_priv() {}
}
#[cfg(test)]
mod tests {
    pub fn test_only_pub() {}
}
"#;
    let store_mod_rs = r#"
mod sub;
pub(super) mod restricted_super;
pub(crate) mod restricted_crate;
pub use sub::{reexported_used, reexported_dead};
pub use restricted_super::super_reexported_dead;
pub use restricted_crate::crate_reexported_dead;
pub struct Store;
"#;
    let store_sub_rs = r#"
pub fn reexported_used() {}
pub fn reexported_dead() {}
pub fn not_reexported_free() {}
impl super::Store {
    pub fn method_used() {}
    pub fn method_dead() {}
}
"#;
    let store_super_rs = r#"
pub fn super_reexported_dead() {}
impl super::Store {
    pub fn super_method_dead() {}
}
"#;
    let store_crate_rs = r#"
pub fn crate_reexported_dead() {}
pub fn crate_not_reexported() {}
"#;
    let sys_rs = "pub fn sys_internal() {}\n";
    let internal_rs = "pub fn hidden_in_priv_mod() {}\n";
    let main_rs = "fn main() { tasks::store::reexported_used(); }\n";
    let test_rs = r#"
// dead_public_fn mentioned only in comment
const S: &str = "reexported_dead method_dead super_reexported_dead crate_reexported_dead";
fn it() {
    tasks::api::used_in_test();
    store.method_used();
}
"#;

    let src_files = [
        ("src/lib.rs", lib_rs),
        ("src/api.rs", api_rs),
        ("src/store/mod.rs", store_mod_rs),
        ("src/store/sub.rs", store_sub_rs),
        ("src/store/restricted_super.rs", store_super_rs),
        ("src/store/restricted_crate.rs", store_crate_rs),
        ("src/sys.rs", sys_rs),
        ("src/internal.rs", internal_rs),
    ];
    let ext_files = [("src/main.rs", main_rs), ("tests/it.rs", test_rs)];

    let violations = check_no_dead_public_test_seams(&src_files, &ext_files, &[]);
    assert_eq!(violations.len(), 6, "got: {violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/api.rs:3") && v.contains("dead_public_fn"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/store/sub.rs:3") && v.contains("reexported_dead"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/store/sub.rs:7") && v.contains("method_dead"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/store/restricted_super.rs:2")
                && v.contains("super_reexported_dead"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/store/restricted_super.rs:4")
                && v.contains("super_method_dead"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/store/restricted_crate.rs:2")
                && v.contains("crate_reexported_dead"))
    );

    let allow = [
        ("src/api.rs", "dead_public_fn"),
        ("src/store/sub.rs", "reexported_dead"),
        ("src/store/sub.rs", "method_dead"),
        ("src/store/restricted_super.rs", "super_reexported_dead"),
        ("src/store/restricted_super.rs", "super_method_dead"),
        ("src/store/restricted_crate.rs", "crate_reexported_dead"),
    ];
    assert!(check_no_dead_public_test_seams(&src_files, &ext_files, &allow).is_empty());

    let stale = check_no_dead_public_test_seams(
        &src_files,
        &ext_files,
        &[
            ("src/api.rs", "dead_public_fn"),
            ("src/store/sub.rs", "reexported_dead"),
            ("src/store/sub.rs", "method_dead"),
            ("src/store/restricted_super.rs", "super_reexported_dead"),
            ("src/store/restricted_super.rs", "super_method_dead"),
            ("src/store/restricted_crate.rs", "crate_reexported_dead"),
            ("src/api.rs", "used_in_test"),
        ],
    );
    assert_eq!(stale.len(), 1, "got: {stale:?}");
    assert!(stale[0].contains("used_in_test") && stale[0].contains("prune stale"));
}
