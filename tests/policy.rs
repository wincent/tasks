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

fn find_matching_open_delim(tokens: &[Token], close_idx: usize) -> Option<usize> {
    let close = match tokens.get(close_idx)?.kind {
        TokenKind::Punct(ch @ (')' | ']' | '}')) => ch,
        _ => return None,
    };
    let open = match close {
        ')' => '(',
        ']' => '[',
        '}' => '{',
        _ => unreachable!(),
    };
    let mut depth = 0usize;
    for idx in (0..=close_idx).rev() {
        if tokens[idx].is_punct(close) {
            depth += 1;
        } else if tokens[idx].is_punct(open) {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn is_rust_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "raw"
            | "ref"
            | "return"
            | "static"
            | "struct"
            | "trait"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "yield"
    )
}

fn find_d_name_place_start(tokens: &[Token], src: &str, dot_idx: usize) -> usize {
    let mut cur = dot_idx;
    loop {
        if cur == 0 {
            break;
        }
        let prev = tokens[cur - 1];
        if prev.is_punct(')') || prev.is_punct(']') {
            let Some(open) = find_matching_open_delim(tokens, cur - 1) else {
                break;
            };
            cur = open;
            if cur > 0 {
                let before = tokens[cur - 1];
                let is_postfix_head = (before.kind == TokenKind::Ident
                    && !is_rust_keyword(before.text(src)))
                    || before.is_punct(')')
                    || before.is_punct(']')
                    || before.is_punct('*')
                    || before.is_punct('.');
                if is_postfix_head {
                    continue;
                }
            }
            break;
        } else if prev.kind == TokenKind::Ident && !is_rust_keyword(prev.text(src)) {
            cur -= 1;
            if cur > 0 && tokens[cur - 1].is_punct('.') {
                cur -= 1;
                continue;
            }
            if cur >= 2 && tokens[cur - 1].is_punct(':') && tokens[cur - 2].is_punct(':') {
                cur -= 2;
                continue;
            }
            if cur > 0 && tokens[cur - 1].is_punct('*') {
                continue;
            }
            break;
        } else if prev.is_punct('*') {
            cur -= 1;
            continue;
        } else {
            break;
        }
    }
    // Step out of any enclosing grouping parens wrapping `... .d_name`,
    // such as `&((*entry).d_name)` or `&raw const ((*entry).d_name)`.
    while cur > 0 && tokens[cur - 1].is_punct('(') {
        if find_matching_delim(tokens, cur - 1).is_some_and(|close| close > dot_idx + 1) {
            cur -= 1;
        } else {
            break;
        }
    }
    cur
}

fn is_non_raw_ref_to_d_name(tokens: &[Token], src: &str, dot_idx: usize) -> bool {
    let place_start = find_d_name_place_start(tokens, src, dot_idx);
    // Explicitly allow `&raw const ...` and `&raw mut ...`.
    if place_start >= 3
        && tokens[place_start - 3].is_punct('&')
        && tokens[place_start - 2].is_ident(src, "raw")
        && (tokens[place_start - 1].is_ident(src, "const")
            || tokens[place_start - 1].is_ident(src, "mut"))
    {
        return false;
    }
    // Reject `&mut <place>.d_name`.
    if place_start >= 2
        && tokens[place_start - 2].is_punct('&')
        && tokens[place_start - 1].is_ident(src, "mut")
    {
        return true;
    }
    // Reject unary `&<place>.d_name` (and `&&<place>.d_name` in prefix position),
    // while ignoring binary bitwise `&` / logical `&&`.
    if place_start >= 1 && tokens[place_start - 1].is_punct('&') {
        let mut first_amp = place_start - 1;
        while first_amp > 0 && tokens[first_amp - 1].is_punct('&') {
            first_amp -= 1;
        }
        if first_amp == 0 {
            return true;
        }
        let before = tokens[first_amp - 1];
        let ends_expr = before.kind == TokenKind::Literal
            || before.is_punct(')')
            || before.is_punct(']')
            || (before.kind == TokenKind::Ident && !is_rust_keyword(before.text(src)));
        return !ends_expr;
    }
    false
}

fn check_no_d_name_as_ptr(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        let tokens = tokenize(src);
        for idx in 0..tokens.len().saturating_sub(1) {
            if !tokens[idx].is_punct('.') || !tokens[idx + 1].is_ident(src, "d_name") {
                continue;
            }
            if tokens.get(idx + 2).is_some_and(|t| t.is_punct('.')) {
                let member = tokens
                    .get(idx + 3)
                    .map(|t| t.text(src))
                    .unwrap_or("<member>");
                violations.push(format!(
                    "{}:{}: forbidden `.d_name.{member}` creates an intermediate reference over `libc::dirent`; use `(&raw const (*entry).d_name).cast::<libc::c_char>()` instead (ADR-0014)",
                    path, tokens[idx + 1].line
                ));
            } else if is_non_raw_ref_to_d_name(&tokens, src, idx) {
                violations.push(format!(
                    "{}:{}: forbidden non-raw reference over `.d_name` creates an intermediate reference over `libc::dirent`; use `&raw const (*entry).d_name` / `&raw mut (*entry).d_name` instead (ADR-0014)",
                    path, tokens[idx + 1].line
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
            if prod_lines <= NORMAL_PROD_LINE_CAP {
                violations.push(format!(
                    "{path}:1: allowlisted trust-boundary module has {prod_lines} production lines (<= normal cap {NORMAL_PROD_LINE_CAP}); prune stale TRUST_BOUNDARY_ALLOWLIST entry in tests/policy.rs (ADR-0015)"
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
// Rule 4: Test assertion hygiene
// ---------------------------------------------------------------------------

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

fn check_no_bare_open_fail_closed_is_err(files: &[(&str, &str)]) -> Vec<String> {
    let mut violations = Vec::new();
    for &(path, src) in files {
        for line in find_bare_open_fail_closed_is_err_lines(src) {
            violations.push(format!(
                "{path}:{line}: bare `assert!(open_fail_closed(...).is_err())`; inspect the rejection reason via `.unwrap_err()` instead (ADR-0011)"
            ));
        }
    }
    violations
}

// ---------------------------------------------------------------------------
// Rule 5: ADR-0005 dependency allowlist (Cargo.toml)
// ---------------------------------------------------------------------------

const ALLOWED_DEPENDENCIES: &[&str] = &["gix", "libc", "serde", "serde_json"];
const ALLOWED_DEV_DEPENDENCIES: &[&str] = &["tempfile"];
const ALLOWED_BUILD_DEPENDENCIES: &[&str] = &[];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Default)]
struct ParsedCargoDeps {
    dependencies: BTreeMap<String, usize>,
    dev_dependencies: BTreeMap<String, usize>,
    build_dependencies: BTreeMap<String, usize>,
}

impl ParsedCargoDeps {
    fn insert(&mut self, section: DepSection, name: String, line: usize) {
        let map = match section {
            DepSection::Dependencies => &mut self.dependencies,
            DepSection::DevDependencies => &mut self.dev_dependencies,
            DepSection::BuildDependencies => &mut self.build_dependencies,
        };
        map.entry(name).or_insert(line);
    }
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

fn classify_toml_dep_header(segments: &[String]) -> Option<(DepSection, Option<String>)> {
    let tail = match segments {
        [first, ..] if first == "target" && segments.len() >= 3 => &segments[2..],
        _ => segments,
    };
    let section = match tail.first().map(String::as_str) {
        Some("dependencies") => DepSection::Dependencies,
        Some("dev-dependencies") => DepSection::DevDependencies,
        Some("build-dependencies") => DepSection::BuildDependencies,
        _ => return None,
    };
    let sub_crate = tail.get(1).cloned();
    Some((section, sub_crate))
}

fn strip_toml_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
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
                } else if b == b'#' {
                    return &line[..i];
                }
            }
        }
        i += 1;
    }
    line
}

fn update_toml_nesting_depth(
    line: &str,
    brace_depth: &mut usize,
    bracket_depth: &mut usize,
    multiline_delim: &mut Option<&'static str>,
) {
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
                    break;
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
}

fn parse_toml_key_before_eq(line: &str) -> Option<(String, &str)> {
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
    let first_seg = parse_toml_header_segments(lhs).into_iter().next()?;
    Some((first_seg, rhs))
}

fn parse_cargo_toml_dependencies(toml: &str) -> ParsedCargoDeps {
    let mut deps = ParsedCargoDeps::default();
    let mut section: Option<DepSection> = None;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut multiline_delim: Option<&'static str> = None;

    for (idx, raw_line) in toml.lines().enumerate() {
        let line_no = idx + 1;
        if brace_depth > 0 || bracket_depth > 0 || multiline_delim.is_some() {
            update_toml_nesting_depth(
                raw_line,
                &mut brace_depth,
                &mut bracket_depth,
                &mut multiline_delim,
            );
            continue;
        }
        let trimmed = strip_toml_line_comment(raw_line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            if trimmed.starts_with("[[") {
                section = None;
                continue;
            }
            if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let segments = parse_toml_header_segments(inner);
                match classify_toml_dep_header(&segments) {
                    Some((sec, Some(sub_crate))) => {
                        deps.insert(sec, sub_crate, line_no);
                        section = None;
                    }
                    Some((sec, None)) => {
                        section = Some(sec);
                    }
                    None => {
                        section = None;
                    }
                }
            } else {
                section = None;
            }
            continue;
        }
        if let Some(sec) = section {
            if let Some((crate_name, rhs)) = parse_toml_key_before_eq(trimmed) {
                deps.insert(sec, crate_name, line_no);
                update_toml_nesting_depth(
                    rhs,
                    &mut brace_depth,
                    &mut bracket_depth,
                    &mut multiline_delim,
                );
            }
        } else {
            update_toml_nesting_depth(
                raw_line,
                &mut brace_depth,
                &mut bracket_depth,
                &mut multiline_delim,
            );
        }
    }
    deps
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
                "Cargo.toml: allowlisted crate `{expected}` was not found in {} (prune stale allowlist entry in tests/policy.rs)",
                section.label()
            ));
        }
    }
}

fn check_cargo_dependencies_allowlist(
    cargo_toml: &str,
    allowed_deps: &[&str],
    allowed_dev_deps: &[&str],
    allowed_build_deps: &[&str],
) -> Vec<String> {
    let parsed = parse_cargo_toml_dependencies(cargo_toml);
    let mut violations = Vec::new();
    check_dep_section_allowlist(
        DepSection::Dependencies,
        &parsed.dependencies,
        allowed_deps,
        &mut violations,
    );
    check_dep_section_allowlist(
        DepSection::DevDependencies,
        &parsed.dev_dependencies,
        allowed_dev_deps,
        &mut violations,
    );
    check_dep_section_allowlist(
        DepSection::BuildDependencies,
        &parsed.build_dependencies,
        allowed_build_deps,
        &mut violations,
    );
    violations
}

// ---------------------------------------------------------------------------
// Rule 6: ADR-0014 `extern` block allowlist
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
                "{path}: expected {exp} `extern` block(s), found {actual} (prune or update ALLOWED_EXTERN_BLOCKS in tests/policy.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Rule 7: ADR-0011 test isolation rules (env::temp_dir & #[ignore] allowlist)
// ---------------------------------------------------------------------------

const ALLOWED_IGNORED_TESTS: &[(&str, &str)] = &[(
    "tests/integration/store_listing_history.rs",
    "batched_updated_history_320_task_benchmark",
)];

fn find_env_temp_dir_lines(src: &str, only_in_spans: Option<&[(usize, usize)]>) -> Vec<usize> {
    let tokens = tokenize(src);
    let mut lines = Vec::new();
    for idx in 0..tokens.len().saturating_sub(3) {
        if tokens[idx].is_ident(src, "env")
            && tokens[idx + 1].is_punct(':')
            && tokens[idx + 2].is_punct(':')
            && tokens[idx + 3].is_ident(src, "temp_dir")
        {
            if only_in_spans.is_none_or(|spans| byte_in_spans(tokens[idx].start, spans)) {
                lines.push(tokens[idx].line);
            }
        }
    }
    lines
}

fn check_no_env_temp_dir_in_tests(
    src_files: &[(&str, &str)],
    test_files: &[(&str, &str)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let standalone_test_files = find_standalone_cfg_test_files(src_files);

    for &(path, src) in src_files {
        let lines = if standalone_test_files.contains(path) {
            find_env_temp_dir_lines(src, None)
        } else {
            let tokens = tokenize(src);
            let spans = cfg_test_byte_spans(src, &tokens);
            find_env_temp_dir_lines(src, Some(&spans))
        };
        for line in lines {
            violations.push(format!(
                "{path}:{line}: forbidden `env::temp_dir` in `#[cfg(test)]` code; use RAII `tempfile::TempDir` instead (ADR-0011)"
            ));
        }
    }

    for &(path, src) in test_files {
        if path == "tests/policy.rs" {
            continue;
        }
        for line in find_env_temp_dir_lines(src, None) {
            violations.push(format!(
                "{path}:{line}: forbidden `env::temp_dir` in `tests/`; use RAII `tempfile::TempDir` instead (ADR-0011)"
            ));
        }
    }

    violations
}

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
                "{path}: allowlisted `#[ignore]` on `{fn_name}` was not found (prune stale entry in ALLOWED_IGNORED_TESTS in tests/policy.rs)"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Rule 8: Clippy suppression ratchets (too_many_arguments & too_many_lines)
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

fn find_clippy_lint_suppression_lines(src: &str, lint_name: &str) -> Vec<usize> {
    let tokens = tokenize(src);
    let mut lines = Vec::new();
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
                collect_lint_lines_in_attr(inner, src, lint_name, &mut lines);
                idx = close_bracket + 1;
                continue;
            }
        }
        idx += 1;
    }
    lines
}

fn collect_lint_lines_in_attr(inner: &[Token], src: &str, lint_name: &str, out: &mut Vec<usize>) {
    let mut i = 0usize;
    while i < inner.len() {
        if (inner[i].is_ident(src, "allow") || inner[i].is_ident(src, "expect"))
            && inner.get(i + 1).is_some_and(|t| t.is_punct('('))
        {
            if let Some(close) = find_matching_delim(inner, i + 1) {
                for arg in split_top_level_commas(&inner[i + 2..close]) {
                    let is_match = (arg.len() == 4
                        && arg[0].is_ident(src, "clippy")
                        && arg[1].is_punct(':')
                        && arg[2].is_punct(':')
                        && arg[3].is_ident(src, lint_name))
                        || (arg.len() == 1 && arg[0].is_ident(src, lint_name));
                    if is_match {
                        out.push(arg[0].line);
                    }
                }
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
}

fn check_suppression_ratchet(
    files: &[(&str, &str)],
    lint_name: &str,
    ratchet: &[(&str, usize)],
) -> Vec<String> {
    let mut violations = Vec::new();
    let expected: BTreeMap<&str, usize> = ratchet.iter().copied().collect();
    let mut actual_counts: BTreeMap<&str, usize> = BTreeMap::new();

    for &(path, src) in files {
        let hit_lines = find_clippy_lint_suppression_lines(src, lint_name);
        if hit_lines.is_empty() {
            continue;
        }
        actual_counts.insert(path, hit_lines.len());
        match expected.get(path).copied() {
            Some(limit) if hit_lines.len() == limit => {}
            Some(limit) if hit_lines.len() > limit => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: `clippy::{lint_name}` suppression count ({}) exceeds ratchet ({limit}); refactor instead of adding suppressions",
                        actual_counts[path]
                    ));
                }
            }
            Some(_) => {}
            None => {
                for line in hit_lines {
                    violations.push(format!(
                        "{path}:{line}: un-ratcheted `clippy::{lint_name}` suppression; refactor instead of adding suppressions"
                    ));
                }
            }
        }
    }

    for (&path, &limit) in &expected {
        let actual = actual_counts.get(path).copied().unwrap_or(0);
        if actual < limit {
            violations.push(format!(
                "{path}: `clippy::{lint_name}` suppression count dropped from {limit} to {actual}; lower or remove the ratchet entry in tests/policy.rs"
            ));
        }
    }

    violations
}

// ---------------------------------------------------------------------------
// Rule 9: ADR-0015 dead public test-seam detector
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
    // Strip optional leading `self::`.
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
        // Synthetic snippet without `src/lib.rs`: treat every non-test file as pub-reachable.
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
                    (ModuleReachability::PubReachable, ModVis::Private) => {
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
        // Skip attributes cleanly.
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
        // Inline `mod foo { ... }`: only recurse if bare `pub mod` inside `PubReachable`.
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
        // Inherent `impl ... { ... }`: scan items inside its body for `pub fn` methods.
        if tokens[idx].is_ident(src, "impl") {
            if let Some((body_open, body_close)) = find_next_braced_body(tokens, idx + 1, end) {
                scan_impl_body_for_pub_fns(ctx, body_open + 1, body_close, out);
                idx = body_close + 1;
                continue;
            }
        }
        // Free `pub [async|const|unsafe|extern "..."] fn <name>`.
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
                // Skip past the function body so nested items inside a fn aren't rescanned.
                idx = skip_item_after_header(tokens, after_fn_name, end);
                continue;
            }
        }
        // Skip over non-module/non-impl brace blocks (fn bodies, structs, enums, macros, etc.).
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
                "{path}: allowlisted public function `{fn_name}` is now externally referenced, narrowed, or removed; prune stale ALLOWED_PUBLIC_FUNCTIONS entry in tests/policy.rs (ADR-0015)"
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
    paths.push("build.rs".to_string());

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
    paths.push("build.rs".to_string());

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
        "ADR-0014 no .d_name. method calls or non-raw references",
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
        &check_no_bare_open_fail_closed_is_err(&refs),
    );
}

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
fn policy_extern_block_allowlist() {
    let root = repo_root();
    let mut paths = collect_rs_files(&root, "src");
    paths.extend(collect_rs_files(&root, "tests"));
    paths.push("build.rs".to_string());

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
        "ADR-0014 extern block allowlist",
        &check_extern_block_allowlist(&refs, ALLOWED_EXTERN_BLOCKS),
    );
}

#[test]
fn policy_no_env_temp_dir_in_tests() {
    let root = repo_root();
    let src_loaded: Vec<(String, String)> = collect_rs_files(&root, "src")
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let test_loaded: Vec<(String, String)> = collect_rs_files(&root, "tests")
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();
    let src_refs: Vec<(&str, &str)> = src_loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let test_refs: Vec<(&str, &str)> = test_loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0011 no env::temp_dir in tests",
        &check_no_env_temp_dir_in_tests(&src_refs, &test_refs),
    );
}

#[test]
fn policy_ignored_tests_allowlist() {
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
        "ADR-0011 #[ignore] test allowlist",
        &check_ignored_tests_allowlist(&refs, ALLOWED_IGNORED_TESTS),
    );
}

#[test]
fn policy_clippy_suppression_ratchets() {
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
        "clippy::too_many_arguments suppression ratchet",
        &check_suppression_ratchet(&refs, "too_many_arguments", TOO_MANY_ARGUMENTS_RATCHET),
    );
    assert_no_violations(
        "clippy::too_many_lines suppression ratchet",
        &check_suppression_ratchet(&refs, "too_many_lines", TOO_MANY_LINES_RATCHET),
    );
}

#[test]
fn policy_no_dead_public_test_seams() {
    let root = repo_root();
    let src_loaded: Vec<(String, String)> = collect_rs_files(&root, "src")
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();

    let mut ext_paths = vec!["src/main.rs".to_string(), "build.rs".to_string()];
    ext_paths.extend(
        collect_rs_files(&root, "tests")
            .into_iter()
            .filter(|p| p != "tests/policy.rs"),
    );
    let ext_loaded: Vec<(String, String)> = ext_paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(&root, &p);
            (p, src)
        })
        .collect();

    let src_refs: Vec<(&str, &str)> = src_loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let ext_refs: Vec<(&str, &str)> = ext_loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    assert_no_violations(
        "ADR-0015 dead public test-seam detector",
        &check_no_dead_public_test_seams(&src_refs, &ext_refs, ALLOWED_PUBLIC_FUNCTIONS),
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
    assert!(check_no_bare_open_fail_closed_is_err(&files).is_empty());
}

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
    let good = r##"
fn f(entry: *const libc::dirent, mut_entry: *mut libc::dirent, flag: bool) {
    let _ = (&raw const (*entry).d_name).cast::<libc::c_char>();
    let _ = (&raw mut (*mut_entry).d_name).cast::<libc::c_char>();
    let _ = &raw const ((*entry).d_name);
    let _ = &raw mut ((*mut_entry).d_name);
    // &(*entry).d_name and (*entry).d_name.len() in comment
    let _ = "&mut (*entry).d_name (*entry).d_name.as_ptr()";
    if flag && unsafe { (*entry).d_name[0] == 0 } {}
}
"##;
    assert!(check_no_d_name_as_ptr(&[("src/sys/fs.rs", good)]).is_empty());

    let bad = r#"
fn f(entry: *const libc::dirent, mut_entry: *mut libc::dirent) {
    let _ = unsafe { (*entry).d_name.as_ptr() };
    let _ = unsafe { (*entry).d_name.len() };
    let _ = unsafe { &(*entry).d_name };
    let _ = unsafe { &mut (*mut_entry).d_name };
    let _ = unsafe { &((*entry).d_name) };
    let _ = unsafe { &entry_val.d_name };
}
"#;
    let violations = check_no_d_name_as_ptr(&[("src/sys/fs.rs", bad)]);
    assert_eq!(violations.len(), 6, "got: {:?}", violations);
    assert!(violations[0].contains("src/sys/fs.rs:3"));
    assert!(violations[1].contains("src/sys/fs.rs:4"));
    assert!(violations[2].contains("src/sys/fs.rs:5"));
    assert!(violations[3].contains("src/sys/fs.rs:6"));
    assert!(violations[4].contains("src/sys/fs.rs:7"));
    assert!(violations[5].contains("src/sys/fs.rs:8"));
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

    // Trust-boundary allowlist accepts modules above normal cap up to trust-boundary cap,
    // rejects modules above trust-boundary cap, and rejects stale entries <= normal cap.
    let valid_tb = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP + 10);
    assert!(
        check_production_line_budgets(&[("src/tb.rs", &valid_tb)], &[], &["src/tb.rs"]).is_empty()
    );
    let stale_tb = "fn a() {}\n".repeat(NORMAL_PROD_LINE_CAP);
    let stale_tb_violations =
        check_production_line_budgets(&[("src/tb.rs", &stale_tb)], &[], &["src/tb.rs"]);
    assert_eq!(
        stale_tb_violations.len(),
        1,
        "got: {:?}",
        stale_tb_violations
    );
    assert!(stale_tb_violations[0].contains("prune stale TRUST_BOUNDARY_ALLOWLIST"));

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
    assert!(check_no_bare_open_fail_closed_is_err(&[("tests/good.rs", good)]).is_empty());

    let bad = r#"
fn bad_test() {
    assert!(open_fail_closed(&repo, &env, &hooks).is_err());
    assert!(
        tasks::discovery::open_fail_closed(&repo, &env, &hooks).is_err(),
        "must fail"
    );
}
"#;
    let violations = check_no_bare_open_fail_closed_is_err(&[("tests/bad.rs", bad)]);
    assert_eq!(violations.len(), 2, "got: {:?}", violations);
    assert!(violations[0].contains("tests/bad.rs:3"));
    assert!(violations[1].contains("tests/bad.rs:4"));
}

#[test]
fn self_test_cargo_dependencies_allowlist() {
    let good = r#"
[package]
name = "tasks"
description = """
[dependencies]
fake_in_multiline = "1"
"""

# [dependencies]
# commented_out = "1"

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
[dependencies]
gix = "0.91"
rogue = "1.0"

[dependencies.subtable_rogue]
version = "0.1"

[target.'cfg(unix)'.dev-dependencies]
tempfile = "3"
dev_rogue = "0.2"

[build-dependencies]
cc = "1"
"#;
    let violations =
        check_cargo_dependencies_allowlist(bad, &["gix", "stale_dep"], &["tempfile"], &[]);
    assert_eq!(violations.len(), 5, "got: {:?}", violations);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:4") && v.contains("rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:6") && v.contains("subtable_rogue"))
    );
    assert!(violations.iter().any(|v| v.contains("stale_dep")));
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:11") && v.contains("dev_rogue"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("Cargo.toml:14") && v.contains("cc"))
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
    assert_eq!(violations.len(), 3, "got: {:?}", violations);
    assert!(violations.iter().any(|v| v.contains("src/rogue.rs:2")));
    assert!(violations.iter().any(|v| v.contains("src/rogue.rs:5")));
    assert!(
        violations
            .iter()
            .any(|v| v.contains("src/sys/mod.rs") && v.contains("found 0"))
    );
}

#[test]
fn self_test_no_env_temp_dir_in_tests() {
    let prod_ok = r##"
fn prod_helper() {
    let _ = std::env::temp_dir();
}
#[cfg(test)]
mod tests {
    // std::env::temp_dir() in comment
    const S: &str = "env::temp_dir()";
    fn ok() { let _ = tempfile::TempDir::new(); }
}
"##;
    assert!(check_no_env_temp_dir_in_tests(&[("src/ok.rs", prod_ok)], &[]).is_empty());

    let bad_src_cfg_test = r#"
fn prod_helper() {
    let _ = std::env::temp_dir();
}
#[cfg(test)]
mod tests {
    fn bad() {
        let _ = std::env::temp_dir();
        let _ = env::temp_dir();
    }
}
"#;
    let bad_standalone = "fn t() { let _ = env::temp_dir(); }\n";
    let bad_integration = "fn it() { let _ = std::env::temp_dir(); }\n";
    let violations = check_no_env_temp_dir_in_tests(
        &[
            ("src/bad.rs", bad_src_cfg_test),
            ("src/sub/mod.rs", "#[cfg(test)]\nmod tests;\n"),
            ("src/sub/tests.rs", bad_standalone),
        ],
        &[
            ("tests/integration/bad.rs", bad_integration),
            (
                "tests/policy.rs",
                "fn self_test() { let _ = env::temp_dir(); }\n",
            ),
        ],
    );
    assert_eq!(violations.len(), 4, "got: {:?}", violations);
    assert!(violations.iter().any(|v| v.contains("src/bad.rs:8")));
    assert!(violations.iter().any(|v| v.contains("src/bad.rs:9")));
    assert!(violations.iter().any(|v| v.contains("src/sub/tests.rs:1")));
    assert!(
        violations
            .iter()
            .any(|v| v.contains("tests/integration/bad.rs:1"))
    );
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

    // Ordering #[ignore] before #[test] also resolves the function name.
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
    assert_eq!(violations.len(), 3, "got: {:?}", violations);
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
const S: &str = "#[expect(clippy::too_many_lines)]";
#[expect(clippy::too_many_arguments, reason = "ok")]
fn a() {}
#[allow(clippy::too_many_arguments, clippy::too_many_lines, reason = "both")]
fn b() {}
"##;
    assert!(
        check_suppression_ratchet(
            &[("src/a.rs", src)],
            "too_many_arguments",
            &[("src/a.rs", 2)]
        )
        .is_empty()
    );
    assert!(
        check_suppression_ratchet(&[("src/a.rs", src)], "too_many_lines", &[("src/a.rs", 1)])
            .is_empty()
    );

    // Exceeding ratchet fails.
    let too_high = check_suppression_ratchet(
        &[("src/a.rs", src)],
        "too_many_arguments",
        &[("src/a.rs", 1)],
    );
    assert_eq!(too_high.len(), 2, "got: {:?}", too_high);
    assert!(too_high[0].contains("src/a.rs:4"));

    // Un-ratcheted file fails.
    let unratcheted = check_suppression_ratchet(&[("src/a.rs", src)], "too_many_lines", &[]);
    assert_eq!(unratcheted.len(), 1, "got: {:?}", unratcheted);
    assert!(unratcheted[0].contains("src/a.rs:6"));

    // Dropped count / stale ratchet fails.
    let dropped = check_suppression_ratchet(
        &[("src/a.rs", src)],
        "too_many_lines",
        &[("src/a.rs", 2), ("src/stale.rs", 1)],
    );
    assert_eq!(dropped.len(), 2, "got: {:?}", dropped);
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
pub use sub::{reexported_used, reexported_dead};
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
    let sys_rs = "pub fn sys_internal() {}\n";
    let internal_rs = "pub fn hidden_in_priv_mod() {}\n";
    let main_rs = "fn main() { tasks::store::reexported_used(); }\n";
    let test_rs = r#"
// dead_public_fn mentioned only in comment
const S: &str = "reexported_dead method_dead";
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
        ("src/sys.rs", sys_rs),
        ("src/internal.rs", internal_rs),
    ];
    let ext_files = [("src/main.rs", main_rs), ("tests/it.rs", test_rs)];

    let violations = check_no_dead_public_test_seams(&src_files, &ext_files, &[]);
    assert_eq!(violations.len(), 3, "got: {:?}", violations);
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

    // Allowlisting those three passes; adding a stale entry for an already-used fn fails.
    let allow = [
        ("src/api.rs", "dead_public_fn"),
        ("src/store/sub.rs", "reexported_dead"),
        ("src/store/sub.rs", "method_dead"),
    ];
    assert!(check_no_dead_public_test_seams(&src_files, &ext_files, &allow).is_empty());

    let stale = check_no_dead_public_test_seams(
        &src_files,
        &ext_files,
        &[
            ("src/api.rs", "dead_public_fn"),
            ("src/store/sub.rs", "reexported_dead"),
            ("src/store/sub.rs", "method_dead"),
            ("src/api.rs", "used_in_test"),
        ],
    );
    assert_eq!(stale.len(), 1, "got: {:?}", stale);
    assert!(stale[0].contains("used_in_test") && stale[0].contains("prune stale"));
}
