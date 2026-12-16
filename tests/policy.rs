#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Zero-dependency Rust source lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    Literal,
    Punct(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
    line: usize,
}

impl Token {
    fn text(self, src: &str) -> &str {
        &src[self.start..self.end]
    }

    fn is_ident(self, src: &str, expected: &str) -> bool {
        self.kind == TokenKind::Ident && self.text(src) == expected
    }

    fn is_punct(self, ch: char) -> bool {
        self.kind == TokenKind::Punct(ch)
    }
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn bump_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.src[self.pos..].chars().next()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn skip_line_comment(&mut self) {
        self.pos += 2;
        while let Some(b) = self.bump_byte() {
            if b == b'\n' {
                break;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                self.pos += 2;
                depth += 1;
            } else if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                self.pos += 2;
                depth -= 1;
            } else {
                self.bump_byte();
            }
        }
    }

    fn lex_quoted_string(&mut self, prefix_len: usize) -> Token {
        let start = self.pos;
        let line = self.line;
        self.pos += prefix_len + 1; // prefix + opening '"'
        while let Some(b) = self.bump_byte() {
            if b == b'\\' {
                let _ = self.bump_char();
            } else if b == b'"' {
                break;
            }
        }
        Token {
            kind: TokenKind::Literal,
            start,
            end: self.pos,
            line,
        }
    }

    fn try_lex_raw_string(&mut self, prefix_len: usize) -> Option<Token> {
        let mut hashes = 0usize;
        while self.peek_at(prefix_len + hashes) == Some(b'#') {
            hashes += 1;
        }
        if self.peek_at(prefix_len + hashes) != Some(b'"') {
            return None;
        }
        let start = self.pos;
        let line = self.line;
        self.pos += prefix_len + hashes + 1;
        while self.pos < self.bytes.len() {
            if self.bump_byte() == Some(b'"') {
                let mut matched = 0usize;
                while matched < hashes && self.peek_at(matched) == Some(b'#') {
                    matched += 1;
                }
                if matched == hashes {
                    self.pos += hashes;
                    break;
                }
            }
        }
        Some(Token {
            kind: TokenKind::Literal,
            start,
            end: self.pos,
            line,
        })
    }

    fn lex_escaped_char_or_byte_literal(&mut self, prefix_len: usize) -> Token {
        let start = self.pos;
        let line = self.line;
        self.pos += prefix_len + 1; // optional 'b' + opening '\''
        while let Some(ch) = self.bump_char() {
            if ch == '\\' {
                let _ = self.bump_char();
            } else if ch == '\'' {
                break;
            }
        }
        Token {
            kind: TokenKind::Literal,
            start,
            end: self.pos,
            line,
        }
    }

    fn try_lex_char_literal(&mut self) -> Option<Token> {
        if self.peek() != Some(b'\'') {
            return None;
        }
        let after_quote = self.pos + 1;
        let next_ch = self.src.get(after_quote..)?.chars().next()?;
        if next_ch == '\\' {
            return Some(self.lex_escaped_char_or_byte_literal(0));
        }
        if next_ch == '\'' || next_ch == '\n' || next_ch == '\r' {
            return None;
        }
        let close_pos = after_quote + next_ch.len_utf8();
        if self.bytes.get(close_pos) == Some(&b'\'') {
            let start = self.pos;
            let line = self.line;
            self.pos = close_pos + 1;
            return Some(Token {
                kind: TokenKind::Literal,
                start,
                end: self.pos,
                line,
            });
        }
        None
    }

    fn lex_ident(&mut self, start: usize, line: usize) -> Token {
        while let Some(b) = self.peek() {
            if is_ident_continue(b) {
                self.pos += 1;
            } else {
                break;
            }
        }
        Token {
            kind: TokenKind::Ident,
            start,
            end: self.pos,
            line,
        }
    }

    fn lex_number(&mut self) -> Token {
        let start = self.pos;
        let line = self.line;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        Token {
            kind: TokenKind::Literal,
            start,
            end: self.pos,
            line,
        }
    }

    fn tokenize(mut self) -> Vec<Token> {
        let mut tokens = Vec::new();
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.bump_byte();
                continue;
            }
            if b == b'/' && self.peek_at(1) == Some(b'/') {
                self.skip_line_comment();
                continue;
            }
            if b == b'/' && self.peek_at(1) == Some(b'*') {
                self.skip_block_comment();
                continue;
            }
            if let Some(tok) = self.try_lex_string_or_prefix(b) {
                tokens.push(tok);
                continue;
            }
            if b == b'\'' {
                if let Some(tok) = self.try_lex_char_literal() {
                    tokens.push(tok);
                    continue;
                }
            }
            if is_ident_start(b) {
                let start = self.pos;
                let line = self.line;
                self.pos += 1;
                tokens.push(self.lex_ident(start, line));
                continue;
            }
            if b.is_ascii_digit() {
                tokens.push(self.lex_number());
                continue;
            }
            let start = self.pos;
            let line = self.line;
            let ch = self.bump_char().expect("non-empty slice");
            tokens.push(Token {
                kind: TokenKind::Punct(ch),
                start,
                end: self.pos,
                line,
            });
        }
        tokens
    }

    fn try_lex_string_or_prefix(&mut self, b: u8) -> Option<Token> {
        if b == b'"' {
            return Some(self.lex_quoted_string(0));
        }
        if b == b'b' {
            if self.peek_at(1) == Some(b'"') {
                return Some(self.lex_quoted_string(1));
            }
            if self.peek_at(1) == Some(b'\'') {
                return Some(self.lex_escaped_char_or_byte_literal(1));
            }
            if self.peek_at(1) == Some(b'r') {
                return self.try_lex_raw_string(2);
            }
        }
        if b == b'c' {
            if self.peek_at(1) == Some(b'"') {
                return Some(self.lex_quoted_string(1));
            }
            if self.peek_at(1) == Some(b'r') {
                return self.try_lex_raw_string(2);
            }
        }
        if b == b'r' {
            if let Some(raw) = self.try_lex_raw_string(1) {
                return Some(raw);
            }
            if self.peek_at(1) == Some(b'#') && self.peek_at(2).is_some_and(is_ident_start) {
                let start = self.pos;
                let line = self.line;
                self.pos += 2;
                return Some(self.lex_ident(start, line));
            }
        }
        None
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn tokenize(src: &str) -> Vec<Token> {
    Lexer::new(src).tokenize()
}

// ---------------------------------------------------------------------------
// Token & attribute navigation helpers
// ---------------------------------------------------------------------------

fn find_matching_delim(tokens: &[Token], open_idx: usize) -> Option<usize> {
    let open = match tokens.get(open_idx)?.kind {
        TokenKind::Punct(ch @ ('(' | '[' | '{')) => ch,
        _ => return None,
    };
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => unreachable!(),
    };
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.is_punct(open) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn skip_outer_attributes(tokens: &[Token], mut idx: usize) -> usize {
    while idx + 1 < tokens.len() && tokens[idx].is_punct('#') && tokens[idx + 1].is_punct('[') {
        if let Some(end) = find_matching_delim(tokens, idx + 1) {
            idx = end + 1;
        } else {
            break;
        }
    }
    idx
}

fn skip_visibility(tokens: &[Token], src: &str, idx: usize) -> usize {
    if !tokens.get(idx).is_some_and(|t| t.is_ident(src, "pub")) {
        return idx;
    }
    if tokens.get(idx + 1).is_some_and(|t| t.is_punct('(')) {
        if let Some(close) = find_matching_delim(tokens, idx + 1) {
            return close + 1;
        }
    }
    idx + 1
}

fn is_cfg_test_attribute(
    tokens: &[Token],
    src: &str,
    open_bracket: usize,
    close_bracket: usize,
) -> bool {
    let inner = &tokens[open_bracket + 1..close_bracket];
    inner.len() == 4
        && inner[0].is_ident(src, "cfg")
        && inner[1].is_punct('(')
        && inner[2].is_ident(src, "test")
        && inner[3].is_punct(')')
}

/// Returns the end token index (inclusive) of the item, statement, or field
/// that starts at `item_start` (after its outer attributes).
fn find_attached_item_end(tokens: &[Token], src: &str, item_start: usize) -> usize {
    let after_vis = skip_visibility(tokens, src, item_start);
    let head = tokens.get(after_vis).map(|t| t.text(src));

    // Determine whether this is a semicolon-only item, a braced-or-semicolon
    // item, a macro_rules! definition, or a struct/literal field.
    let mode = classify_item_mode(tokens, src, after_vis, head);

    match mode {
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
            // `const fn` / `const unsafe fn` ends with `{ ... }`; `const X: T = ...;` ends with `;`.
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

fn scan_until_semicolon(tokens: &[Token], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') || tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct(';') {
            return idx;
        }
        idx += 1;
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
/// item, module, statement, or struct field in `src`.
fn cfg_test_byte_spans(src: &str, tokens: &[Token]) -> Vec<(usize, usize)> {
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

fn byte_in_spans(byte: usize, spans: &[(usize, usize)]) -> bool {
    spans
        .iter()
        .any(|&(start, end)| byte >= start && byte < end)
}

/// Counts production lines in `src`, excluding lines covered by `#[cfg(test)]` spans.
fn count_production_lines(src: &str) -> usize {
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

// ---------------------------------------------------------------------------
// Repository filesystem helpers
// ---------------------------------------------------------------------------

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_rs_files(root: &Path, rel_dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let base = root.join(rel_dir);
    collect_rs_files_recursive(root, &base, &mut out);
    out.sort();
    out
}

fn collect_rs_files_recursive(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("failed to read dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files_recursive(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(root)
                .expect("path under root")
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push(rel);
        }
    }
}

fn collect_top_level_rs_files(root: &Path, rel_dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let dir = root.join(rel_dir);
    let entries = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("failed to read dir entry");
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().unwrap().to_string_lossy();
            out.push(format!("{rel_dir}/{name}"));
        }
    }
    out.sort();
    out
}

fn read_repo_file(root: &Path, rel_path: &str) -> String {
    let full = root.join(rel_path);
    fs::read_to_string(&full).unwrap_or_else(|e| panic!("failed to read {}: {e}", full.display()))
}

// ---------------------------------------------------------------------------
// Rule 1: ADR-0014 unsafe_code boundary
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
                    && inner[0].is_ident(src, "deny")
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
                "{path}:1: missing crate-root `#![deny(unsafe_code)]` (ADR-0014)"
            ));
        }
    }
    violations
}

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
                "{path}: expected {expected} allow/expect(unsafe_code) site(s) on `{target}`, found {actual} (update allowlist in tests/policy.rs)"
            ));
        }
    }

    violations
}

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
            // Collect trait path tokens up to `for` (or `{`).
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
                "{path}: allowlisted `unsafe impl {tr} for {ty}` was not found (prune stale allowlist entry in tests/policy.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Rule 2: ADR-0014 FFI syntax hazards
// ---------------------------------------------------------------------------

fn check_no_d_name_as_ptr(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        for window in tokens.windows(4) {
            if window[0].is_punct('.')
                && window[1].is_ident(src, "d_name")
                && window[2].is_punct('.')
                && window[3].is_ident(src, "as_ptr")
            {
                violations.push(format!(
                    "{}:{}: forbidden `.d_name.as_ptr()` creates an intermediate reference over `libc::dirent`; use `(&raw const (*entry).d_name).cast::<libc::c_char>()` instead (ADR-0014)",
                    path, window[1].line
                ));
            }
        }
    }
    violations
}

fn check_sys_syscall_variadic_args(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        let mut idx = 0usize;
        while idx + 4 < tokens.len() {
            if tokens[idx].is_ident(src, "libc")
                && tokens[idx + 1].is_punct(':')
                && tokens[idx + 2].is_punct(':')
                && tokens[idx + 3].is_ident(src, "syscall")
                && tokens[idx + 4].is_punct('(')
            {
                if let Some(close) = find_matching_delim(&tokens, idx + 4) {
                    let args = split_top_level_commas(&tokens[idx + 5..close]);
                    for (arg_pos, arg) in args.iter().enumerate().skip(1) {
                        if arg.is_empty() {
                            continue;
                        }
                        if !syscall_arg_is_safe(&tokens, idx, arg, src, 4) {
                            let arg_src = &src[arg[0].start..arg.last().unwrap().end];
                            violations.push(format!(
                                "{}:{}: `libc::syscall` variadic argument #{} (`{}`) must be a pointer expression (e.g. `.as_ptr()`, `.cast()`, `&raw `) or explicitly widened with `as libc::c_long` / `as libc::c_ulong` (ADR-0014)",
                                path,
                                arg[0].line,
                                arg_pos + 1,
                                collapse_ws(arg_src),
                            ));
                        }
                    }
                    idx = close + 1;
                    continue;
                }
            }
            idx += 1;
        }
    }
    violations
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') || tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct(',') {
            parts.push(&tokens[start..idx]);
            start = idx + 1;
        }
        idx += 1;
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn syscall_arg_is_safe(
    all_tokens: &[Token],
    call_idx: usize,
    arg: &[Token],
    src: &str,
    depth: usize,
) -> bool {
    let arg = unwrap_outer_parens(arg);
    if arg.is_empty() {
        return false;
    }
    if is_widened_c_long_cast(arg, src) || is_pointer_expr(arg, src) {
        return true;
    }
    // Support local `let x = ... as libc::c_long;` and tuple destructuring
    // `let (a, b, c) = (... as libc::c_long, ...);` bindings in the enclosing function.
    if depth > 0 && arg.len() == 1 && arg[0].kind == TokenKind::Ident {
        let var_name = arg[0].text(src);
        if let Some(binding) = find_local_let_binding(all_tokens, call_idx, var_name, src) {
            if let Some(ty) = binding.ty {
                if is_safe_syscall_type(ty, src) {
                    return true;
                }
            }
            if let Some(init) = binding.init {
                return syscall_arg_is_safe(all_tokens, binding.let_idx, init, src, depth - 1);
            }
        }
    }
    false
}

fn unwrap_outer_parens(mut tokens: &[Token]) -> &[Token] {
    while tokens.len() >= 2 && tokens[0].is_punct('(') {
        if find_matching_delim(tokens, 0) == Some(tokens.len() - 1) {
            tokens = &tokens[1..tokens.len() - 1];
        } else {
            break;
        }
    }
    tokens
}

fn is_widened_c_long_cast(arg: &[Token], src: &str) -> bool {
    let len = arg.len();
    len >= 5
        && arg[len - 5].is_ident(src, "as")
        && arg[len - 4].is_ident(src, "libc")
        && arg[len - 3].is_punct(':')
        && arg[len - 2].is_punct(':')
        && (arg[len - 1].is_ident(src, "c_long") || arg[len - 1].is_ident(src, "c_ulong"))
}

fn is_pointer_expr(arg: &[Token], src: &str) -> bool {
    // If there is a top-level `as` cast, the expression's final type is decided by
    // the last top-level `as` cast (must be `*const ...` or `*mut ...`).
    if let Some(as_idx) = find_last_top_level_as(arg, src) {
        return arg.get(as_idx + 1).is_some_and(|t| t.is_punct('*'))
            && arg
                .get(as_idx + 2)
                .is_some_and(|t| t.is_ident(src, "const") || t.is_ident(src, "mut"));
    }
    // `&raw const ...` / `&raw mut ...`
    if arg.len() >= 3
        && arg[0].is_punct('&')
        && arg[1].is_ident(src, "raw")
        && (arg[2].is_ident(src, "const") || arg[2].is_ident(src, "mut"))
    {
        return true;
    }
    // Trailing `.as_ptr()`, `.as_mut_ptr()`, `.cast()`, `.cast::<...>()`, `.cast_const()`, `.cast_mut()`
    if has_trailing_ptr_method(arg, src) {
        return true;
    }
    // `...::null()` or `...::null_mut()`
    let len = arg.len();
    len >= 3
        && arg[len - 2].is_punct('(')
        && arg[len - 1].is_punct(')')
        && (arg[len - 3].is_ident(src, "null") || arg[len - 3].is_ident(src, "null_mut"))
}

fn find_last_top_level_as(arg: &[Token], src: &str) -> Option<usize> {
    let mut last = None;
    let mut idx = 0usize;
    while idx < arg.len() {
        if arg[idx].is_punct('(') || arg[idx].is_punct('[') || arg[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(arg, idx) {
                idx = close + 1;
                continue;
            }
        } else if arg[idx].is_ident(src, "as") {
            last = Some(idx);
        }
        idx += 1;
    }
    last
}

fn has_trailing_ptr_method(arg: &[Token], src: &str) -> bool {
    let len = arg.len();
    if len < 4 || !arg[len - 2].is_punct('(') || !arg[len - 1].is_punct(')') {
        return false;
    }
    // Walk backwards over optional turbofish `::<...>` before `()`.
    let mut method_idx = len - 3;
    if arg[method_idx].is_punct('>') {
        let mut depth = 0usize;
        loop {
            if arg[method_idx].is_punct('>') {
                depth += 1;
            } else if arg[method_idx].is_punct('<') {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            if method_idx == 0 {
                return false;
            }
            method_idx -= 1;
        }
        if method_idx < 3
            || !arg[method_idx - 1].is_punct(':')
            || !arg[method_idx - 2].is_punct(':')
        {
            return false;
        }
        method_idx -= 3;
    }
    if method_idx == 0 || !arg[method_idx - 1].is_punct('.') {
        return false;
    }
    matches!(
        arg[method_idx].text(src),
        "as_ptr" | "as_mut_ptr" | "cast" | "cast_const" | "cast_mut"
    )
}

fn is_safe_syscall_type(ty: &[Token], src: &str) -> bool {
    let ty = unwrap_outer_parens(ty);
    if ty.len() == 4
        && ty[0].is_ident(src, "libc")
        && ty[1].is_punct(':')
        && ty[2].is_punct(':')
        && (ty[3].is_ident(src, "c_long") || ty[3].is_ident(src, "c_ulong"))
    {
        return true;
    }
    ty.len() >= 2
        && ty[0].is_punct('*')
        && (ty[1].is_ident(src, "const") || ty[1].is_ident(src, "mut"))
}

struct LocalBinding<'a> {
    let_idx: usize,
    ty: Option<&'a [Token]>,
    init: Option<&'a [Token]>,
}

fn find_local_let_binding<'a>(
    tokens: &'a [Token],
    before_idx: usize,
    var_name: &str,
    src: &str,
) -> Option<LocalBinding<'a>> {
    // Limit search to the enclosing `fn` item so unrelated earlier functions cannot match.
    let fn_floor = (0..before_idx)
        .rev()
        .find(|&i| tokens[i].is_ident(src, "fn"))
        .unwrap_or(0);

    for let_idx in (fn_floor..before_idx).rev() {
        if !tokens[let_idx].is_ident(src, "let") {
            continue;
        }
        let stmt_end = scan_until_semicolon(tokens, let_idx + 1);
        if stmt_end >= before_idx {
            continue;
        }
        let stmt = &tokens[let_idx + 1..stmt_end];
        if let Some(binding) = match_let_statement(let_idx, stmt, var_name, src) {
            return Some(binding);
        }
    }
    None
}

fn match_let_statement<'a>(
    let_idx: usize,
    stmt: &'a [Token],
    var_name: &str,
    src: &str,
) -> Option<LocalBinding<'a>> {
    let eq_pos = find_top_level_punct(stmt, '=')?;
    let lhs = &stmt[..eq_pos];
    let rhs = &stmt[eq_pos + 1..];
    let (pat, ty) = match find_top_level_punct(lhs, ':') {
        Some(colon) => (&lhs[..colon], Some(&lhs[colon + 1..])),
        None => (lhs, None),
    };

    // Simple binding: `let [mut] x [: T] = expr;`
    let pat_clean = if pat.first().is_some_and(|t| t.is_ident(src, "mut")) {
        &pat[1..]
    } else {
        pat
    };
    if pat_clean.len() == 1 && pat_clean[0].is_ident(src, var_name) {
        return Some(LocalBinding {
            let_idx,
            ty,
            init: Some(rhs),
        });
    }

    // Tuple destructuring: `let (a, b, c) [: (Ta, Tb, Tc)] = (ea, eb, ec);`
    if pat.len() >= 2 && pat[0].is_punct('(') && find_matching_delim(pat, 0) == Some(pat.len() - 1)
    {
        let pat_elems = split_top_level_commas(&pat[1..pat.len() - 1]);
        let elem_idx = pat_elems.iter().position(|elem| {
            let cleaned = if elem.first().is_some_and(|t| t.is_ident(src, "mut")) {
                &elem[1..]
            } else {
                *elem
            };
            cleaned.len() == 1 && cleaned[0].is_ident(src, var_name)
        })?;
        let elem_ty = ty.and_then(|t| {
            if t.len() >= 2 && t[0].is_punct('(') && find_matching_delim(t, 0) == Some(t.len() - 1)
            {
                split_top_level_commas(&t[1..t.len() - 1])
                    .get(elem_idx)
                    .copied()
            } else {
                None
            }
        });
        let elem_init = if rhs.len() >= 2
            && rhs[0].is_punct('(')
            && find_matching_delim(rhs, 0) == Some(rhs.len() - 1)
        {
            split_top_level_commas(&rhs[1..rhs.len() - 1])
                .get(elem_idx)
                .copied()
        } else {
            None
        };
        return Some(LocalBinding {
            let_idx,
            ty: elem_ty,
            init: elem_init,
        });
    }
    None
}

fn find_top_level_punct(tokens: &[Token], target: char) -> Option<usize> {
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].is_punct('(') || tokens[idx].is_punct('[') || tokens[idx].is_punct('{') {
            if let Some(close) = find_matching_delim(tokens, idx) {
                idx = close + 1;
                continue;
            }
        } else if tokens[idx].is_punct(target) {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Rule 3: ADR-0015 structural budgets & no speculative traits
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
    "src/cli/mod.rs",
    "src/cli/workflow/mod.rs",
];

const ALLOWED_PROD_TRAITS: &[(&str, &str)] = &[];

/// Discovers standalone `#[cfg(test)] mod <name>;` files under `src/` so test-only
/// modules (such as `src/sparse_merge/tests.rs`) are excluded from production checks.
fn find_standalone_cfg_test_files(files: &[(&str, &str)]) -> BTreeSet<String> {
    let existing: BTreeSet<&str> = files.iter().map(|&(p, _)| p).collect();
    let mut test_only = BTreeSet::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        let mut idx = 0usize;
        while idx + 1 < tokens.len() {
            if tokens[idx].is_punct('#') && tokens[idx + 1].is_punct('[') {
                if let Some(close) = find_matching_delim(&tokens, idx + 1) {
                    if is_cfg_test_attribute(&tokens, src, idx + 1, close) {
                        let item_start = skip_outer_attributes(&tokens, close + 1);
                        let after_vis = skip_visibility(&tokens, src, item_start);
                        if tokens
                            .get(after_vis)
                            .is_some_and(|t| t.is_ident(src, "mod"))
                            && tokens
                                .get(after_vis + 1)
                                .is_some_and(|t| t.kind == TokenKind::Ident)
                            && tokens.get(after_vis + 2).is_some_and(|t| t.is_punct(';'))
                        {
                            let mod_name = tokens[after_vis + 1].text(src);
                            for candidate in resolve_child_module_candidates(path, mod_name) {
                                if existing.contains(candidate.as_str()) {
                                    test_only.insert(candidate);
                                }
                            }
                        }
                        idx = close + 1;
                        continue;
                    }
                }
            }
            idx += 1;
        }
    }
    test_only
}

fn resolve_child_module_candidates(parent_path: &str, mod_name: &str) -> Vec<String> {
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
    let join_slash = |p: PathBuf| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    };
    vec![
        join_slash(base_dir.join(format!("{mod_name}.rs"))),
        join_slash(base_dir.join(mod_name).join("mod.rs")),
    ]
}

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
                "{path}: configured ADR-0015 budget entry does not exist (update tests/policy.rs)"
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
// Rule 4: Test assertion hygiene
// ---------------------------------------------------------------------------

// Legacy pre-existing `assert!(open_fail_closed(...).is_err())` sites in
// `tests/integration/discovery.rs` (4 sites) retained untouched so TASKS-599
// makes zero edits to existing tests. Any new site anywhere in `tests/` fails
// closed, and tightening any of the 4 sites prompts lowering/removing this
// allowlist entry.
const LEGACY_BARE_OPEN_FAIL_CLOSED_IS_ERR: &[(&str, usize)] =
    &[("tests/integration/discovery.rs", 4)];

fn find_bare_open_fail_closed_is_err_lines(src: &str) -> Vec<usize> {
    let tokens = tokenize(src);
    let mut lines = Vec::new();
    let mut idx = 0usize;
    while idx + 2 < tokens.len() {
        if tokens[idx].is_ident(src, "assert")
            && tokens[idx + 1].is_punct('!')
            && matches!(tokens[idx + 2].kind, TokenKind::Punct('(' | '[' | '{'))
        {
            if let Some(close) = find_matching_delim(&tokens, idx + 2) {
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
        idx += 1;
    }
    lines
}

fn is_open_fail_closed_is_err_expr(expr: &[Token], src: &str) -> bool {
    let expr = unwrap_outer_parens(expr);
    if expr.len() < 7 {
        return false;
    }
    // Optional path prefix (`ident::ident::...`) before `open_fail_closed`.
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
    files: &[(&str, &str)],
    legacy_allowlist: &[(&str, usize)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let allow_map: BTreeMap<&str, usize> = legacy_allowlist.iter().copied().collect();
    let mut actual_counts: BTreeMap<&str, usize> = BTreeMap::new();

    for &(path, src) in files {
        let hit_lines = find_bare_open_fail_closed_is_err_lines(src);
        if hit_lines.is_empty() {
            continue;
        }
        actual_counts.insert(path, hit_lines.len());
        match allow_map.get(path).copied() {
            Some(allowed) if hit_lines.len() <= allowed => {}
            Some(allowed) => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: bare `assert!(open_fail_closed(...).is_err())` exceeds legacy allowlist ({allowed}); inspect rejection reason with `.unwrap_err()`"
                    ));
                }
            }
            None => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: bare `assert!(open_fail_closed(...).is_err())`; inspect the rejection reason via `.unwrap_err()` instead"
                    ));
                }
            }
        }
    }

    for (&path, &expected) in &allow_map {
        let actual = actual_counts.get(path).copied().unwrap_or(0);
        if actual < expected {
            violations.push(format!(
                "{path}: legacy bare `open_fail_closed(...).is_err()` count dropped from {expected} to {actual}; tighten or remove the allowlist entry in tests/policy.rs"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Repository policy tests
// ---------------------------------------------------------------------------

fn assert_no_violations(rule: &str, violations: &[String]) {
    assert!(
        violations.is_empty(),
        "policy violation(s) for {rule}:\n{}",
        violations.join("\n")
    );
}

#[test]
fn policy_crate_roots_deny_unsafe_code() {
    let root = repo_root();
    let mut paths = vec![
        "src/lib.rs".to_string(),
        "src/main.rs".to_string(),
        "tests/fixtures/mod.rs".to_string(),
    ];
    paths.extend(collect_top_level_rs_files(&root, "tests"));
    assert!(
        paths.iter().any(|p| p == "tests/policy.rs"),
        "expected tests/policy.rs to be discovered dynamically among tests/*.rs"
    );

    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0014 crate-root #![deny(unsafe_code)]",
        &check_crate_roots_deny_unsafe_code(&refs),
    );
}

#[test]
fn policy_unsafe_code_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));

    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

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

    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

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
fn policy_no_dirent_d_name_as_ptr() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));

    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0014 no .d_name.as_ptr()",
        &check_no_d_name_as_ptr(&refs),
    );
}

#[test]
fn policy_sys_syscall_variadic_args_widened() {
    let root = repo_root();
    let paths = collect_rs_files(&root, "src/sys");
    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0014 libc::syscall variadic argument widening",
        &check_sys_syscall_variadic_args(&refs),
    );
}

#[test]
fn policy_production_module_line_budgets() {
    let root = repo_root();
    let paths = collect_rs_files(&root, "src");
    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0015 production module line budgets",
        &check_production_line_budgets(&refs, COMPOSITION_ROOTS, TRUST_BOUNDARY_ALLOWLIST),
    );
}

#[test]
fn policy_no_speculative_traits_in_production_src() {
    let root = repo_root();
    let paths = collect_rs_files(&root, "src");
    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0015 no speculative traits in production src/",
        &check_no_speculative_traits(&refs, ALLOWED_PROD_TRAITS),
    );
}

#[test]
fn policy_no_bare_open_fail_closed_is_err() {
    let root = repo_root();
    let paths = collect_rs_files(&root, "tests");
    let loaded: Vec<(String, String)> = paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let refs: Vec<(&str, &str)> = loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "test assertion hygiene (no bare open_fail_closed(...).is_err())",
        &check_no_bare_open_fail_closed_is_err(&refs, LEGACY_BARE_OPEN_FAIL_CLOSED_IS_ERR),
    );
}

// ---------------------------------------------------------------------------
// Self-tests on synthetic Rust snippets
// ---------------------------------------------------------------------------

#[test]
fn self_test_lexer_handles_nested_comments_strings_raw_strings_chars_and_lifetimes() {
    let src = r##"
// line comment with #[allow(unsafe_code)] and .d_name.as_ptr() and trait Fake {}
/* outer comment
   /* nested comment with "unterminated quote and trait Nope {} */
   still inside outer comment: unsafe impl Send for Bogus {}
*/
fn demo<'a>(x: &'a str) -> char {
    let s1 = "escaped \" #[allow(unsafe_code)] /* not a comment";
    let s2 = b"byte string trait Fake {}";
    let s3 = c"c string .d_name.as_ptr()";
    let s4 = r#"raw string with "quotes" and trait Fake {} and /* comment"#;
    let s5 = br#"raw byte string unsafe impl Sync for X {}"#;
    let s6 = cr#"raw c string assert!(open_fail_closed(x).is_err())"#;
    let c1 = '"';
    let c2 = '\'';
    let c3 = b'{';
    let _ = (x, s1, s2, s3, s4, s5, s6, c1, c2, c3);
    'z'
}
"##;

    let files = [("src/synthetic.rs", src)];
    assert!(check_unsafe_code_allowlist(&files, &[]).is_empty());
    assert!(check_unsafe_send_sync_allowlist(&files, &[]).is_empty());
    assert!(check_no_d_name_as_ptr(&files).is_empty());
    assert!(check_no_speculative_traits(&files, &[]).is_empty());
    assert!(check_no_bare_open_fail_closed_is_err(&files, &[]).is_empty());
}

#[test]
fn self_test_crate_root_deny_unsafe_code() {
    let good = "#![deny(unsafe_code)]\nfn main() {}\n";
    assert!(check_crate_roots_deny_unsafe_code(&[("src/main.rs", good)]).is_empty());

    let only_in_comment = "// #![deny(unsafe_code)]\nconst S: &str = \"#![deny(unsafe_code)]\";\n";
    let violations = check_crate_roots_deny_unsafe_code(&[("tests/new.rs", only_in_comment)]);
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("tests/new.rs:1"),
        "got: {:?}",
        violations
    );

    let nested_in_mod = "mod inner {\n    #![deny(unsafe_code)]\n}\n";
    let nested_violations =
        check_crate_roots_deny_unsafe_code(&[("tests/nested.rs", nested_in_mod)]);
    assert_eq!(nested_violations.len(), 1);
}

#[test]
fn self_test_unsafe_code_allow_and_expect_sites() {
    // Both pre-TASKS-598 `#[allow(unsafe_code)]` and post-TASKS-598 `#[expect(unsafe_code, reason = "...")]`
    // pass on allowlisted sites and fail on unauthorized sites.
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
        "expected file:line diagnostic, got: {:?}",
        violations
    );

    let bad_inner = "#![allow(unsafe_code)]\n";
    let inner_violations = check_unsafe_code_allowlist(&[("src/inner.rs", bad_inner)], &[]);
    assert_eq!(inner_violations.len(), 1);
    assert!(inner_violations[0].contains("src/inner.rs:1"));

    // Broadening the allowlist to `fn main()` instead of the `let` binding must fail.
    let bad_fn_main = "#[expect(unsafe_code, reason = \"too wide\")]\nfn main() {\n    let _ = unsafe { adopt_inherited_ready_fd(3) };\n}\n";
    let main_violations = check_unsafe_code_allowlist(
        &[("src/main.rs", bad_fn_main)],
        &[("src/main.rs", "adopt_inherited_ready_fd")],
    );
    assert!(
        main_violations
            .iter()
            .any(|v| v.contains("src/main.rs:1") && v.contains("fn main")),
        "expected fn main violation, got: {:?}",
        main_violations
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
        "expected file:line diagnostic, got: {:?}",
        violations
    );
}

#[test]
fn self_test_d_name_as_ptr_hazard() {
    let good = "fn f(entry: *const libc::dirent) {\n    let _ = (&raw const (*entry).d_name).cast::<libc::c_char>();\n}\n";
    assert!(check_no_d_name_as_ptr(&[("src/sys/fs.rs", good)]).is_empty());

    let bad =
        "fn f(entry: *const libc::dirent) {\n    let _ = unsafe { (*entry).d_name.as_ptr() };\n}\n";
    let violations = check_no_d_name_as_ptr(&[("src/sys/fs.rs", bad)]);
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("src/sys/fs.rs:2"),
        "expected file:line diagnostic, got: {:?}",
        violations
    );
}

#[test]
fn self_test_libc_syscall_variadic_args() {
    let good = r#"
fn ok(old_fd: i32, new_fd: i32, p: &std::ffi::CStr, buf: &mut u8) {
    let (a, b, flags) = (
        old_fd as libc::c_long,
        new_fd as libc::c_long,
        libc::RENAME_NOREPLACE as libc::c_ulong,
    );
    let _ = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            a,
            p.as_ptr(),
            b,
            (&raw mut *buf).cast::<libc::c_void>(),
            flags,
            0 as libc::c_long,
        )
    };
}
"#;
    assert!(check_sys_syscall_variadic_args(&[("src/sys/fs.rs", good)]).is_empty());

    let bad_inline = r#"
fn bad(fd: i32, flags: u32, x: u8) {
    let _ = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd,
            flags as i32,
            (&raw const x) as i32,
        )
    };
}
"#;
    let violations = check_sys_syscall_variadic_args(&[("src/sys/bad.rs", bad_inline)]);
    assert_eq!(violations.len(), 3, "got: {:?}", violations);
    assert!(violations[0].contains("src/sys/bad.rs:6"));
    assert!(violations[1].contains("src/sys/bad.rs:7"));
    assert!(violations[2].contains("src/sys/bad.rs:8"));

    let bad_local = r#"
fn bad_local(fd: i32) {
    let raw = fd;
    let _ = unsafe { libc::syscall(libc::SYS_renameat2, raw) };
}
"#;
    let local_violations = check_sys_syscall_variadic_args(&[("src/sys/bad.rs", bad_local)]);
    assert_eq!(local_violations.len(), 1, "got: {:?}", local_violations);
    assert!(local_violations[0].contains("src/sys/bad.rs:4"));
}

#[test]
fn self_test_cfg_test_stripping_budgets_and_trait_ban() {
    let mut big_with_tests = String::from("fn prod() {}\n");
    big_with_tests.push_str("#[cfg(test)]\nmod tests {\n    trait TestOnlyTrait {}\n");
    for i in 0..2_500 {
        big_with_tests.push_str(&format!("    fn t_{i}() {{}}\n"));
    }
    big_with_tests.push_str("}\n");

    assert_eq!(count_production_lines(&big_with_tests), 1);
    let files = [
        ("src/small_prod.rs", big_with_tests.as_str()),
        ("src/mod.rs", "#[cfg(test)]\nmod tests;\nfn root() {}\n"),
        ("src/tests.rs", "trait AllowedInTestFile {}\n"),
    ];
    assert!(check_production_line_budgets(&files, &[], &[]).is_empty());
    assert!(check_no_speculative_traits(&files, &[]).is_empty());

    // Over-budget production module is caught.
    let over_budget = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP + 1);
    let budget_violations =
        check_production_line_budgets(&[("src/huge.rs", &over_budget)], &[], &[]);
    assert_eq!(budget_violations.len(), 1);
    assert!(budget_violations[0].contains("src/huge.rs:1"));

    // Over-budget composition root is caught at the 650-line cap.
    let over_root = "fn a() {}\n".repeat(COMPOSITION_ROOT_PROD_LINE_CAP + 1);
    let root_violations =
        check_production_line_budgets(&[("src/cli/mod.rs", &over_root)], &["src/cli/mod.rs"], &[]);
    assert_eq!(root_violations.len(), 1);
    assert!(root_violations[0].contains("src/cli/mod.rs:1"));

    // Production trait definition is caught with file:line.
    let prod_trait = "fn ok() {}\n\npub trait Speculative {\n    fn run(&self);\n}\n";
    let trait_violations = check_no_speculative_traits(&[("src/spec.rs", prod_trait)], &[]);
    assert_eq!(trait_violations.len(), 1);
    assert!(
        trait_violations[0].contains("src/spec.rs:3"),
        "expected file:line diagnostic, got: {:?}",
        trait_violations
    );
}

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
    assert!(check_no_bare_open_fail_closed_is_err(&[("tests/good.rs", good)], &[]).is_empty());

    let bad = r#"
fn bad_test() {
    assert!(open_fail_closed(&repo, &env, &hooks).is_err());
    assert!(
        tasks::discovery::open_fail_closed(&repo, &env, &hooks).is_err(),
        "must fail"
    );
}
"#;
    let violations = check_no_bare_open_fail_closed_is_err(&[("tests/bad.rs", bad)], &[]);
    assert_eq!(violations.len(), 2, "got: {:?}", violations);
    assert!(violations[0].contains("tests/bad.rs:3"));
    assert!(violations[1].contains("tests/bad.rs:4"));
}
