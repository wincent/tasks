use std::fs;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Zero-dependency Rust source lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    Ident,
    Literal,
    Punct(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: TokenKind,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) line: usize,
}

impl Token {
    pub(crate) fn text(self, src: &str) -> &str {
        &src[self.start..self.end]
    }

    pub(crate) fn is_ident(self, src: &str, expected: &str) -> bool {
        self.kind == TokenKind::Ident && self.text(src) == expected
    }

    pub(crate) fn is_punct(self, ch: char) -> bool {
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

pub(crate) fn tokenize(src: &str) -> Vec<Token> {
    Lexer::new(src).tokenize()
}

pub(crate) fn parse_rust_string_literal(lit: &str) -> Option<String> {
    if let Some(rest) = lit.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &rest[hashes..];
        let body = after_hashes.strip_prefix('"')?;
        let suffix = format!("\"{}", "#".repeat(hashes));
        return body.strip_suffix(&suffix).map(str::to_string);
    }
    let body = lit.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let escaped = chars.next()?;
            match escaped {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '0' => out.push('\0'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Token & attribute navigation helpers
// ---------------------------------------------------------------------------

pub(crate) fn find_matching_delim(tokens: &[Token], open_idx: usize) -> Option<usize> {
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

pub(crate) fn find_matching_open_delim(tokens: &[Token], close_idx: usize) -> Option<usize> {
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

pub(crate) fn skip_outer_attributes(tokens: &[Token], mut idx: usize) -> usize {
    while idx + 1 < tokens.len() && tokens[idx].is_punct('#') && tokens[idx + 1].is_punct('[') {
        if let Some(end) = find_matching_delim(tokens, idx + 1) {
            idx = end + 1;
        } else {
            break;
        }
    }
    idx
}

pub(crate) fn skip_visibility(tokens: &[Token], src: &str, idx: usize) -> usize {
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

pub(crate) fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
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

pub(crate) fn unwrap_outer_parens(mut tokens: &[Token]) -> &[Token] {
    while tokens.len() >= 2 && tokens[0].is_punct('(') {
        if find_matching_delim(tokens, 0) == Some(tokens.len() - 1) {
            tokens = &tokens[1..tokens.len() - 1];
        } else {
            break;
        }
    }
    tokens
}

pub(crate) fn find_top_level_punct(tokens: &[Token], target: char) -> Option<usize> {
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

pub(crate) fn scan_until_semicolon(tokens: &[Token], start: usize) -> usize {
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

pub(crate) fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Repository filesystem helpers
// ---------------------------------------------------------------------------

pub(crate) fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub(crate) fn collect_rs_files(root: &Path, rel_dir: &str) -> Vec<String> {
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

pub(crate) fn collect_top_level_rs_files(root: &Path, rel_dir: &str) -> Vec<String> {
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

pub(crate) fn read_repo_file(root: &Path, rel_path: &str) -> String {
    let full = root.join(rel_path);
    fs::read_to_string(&full).unwrap_or_else(|e| panic!("failed to read {}: {e}", full.display()))
}

pub(crate) fn load_repo_files(root: &Path, paths: Vec<String>) -> Vec<(String, String)> {
    paths
        .into_iter()
        .map(|p| {
            let src = read_repo_file(root, &p);
            (p, src)
        })
        .collect()
}

pub(crate) fn as_file_refs(loaded: &[(String, String)]) -> Vec<(&str, &str)> {
    loaded
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect()
}

pub(crate) fn assert_no_violations(rule: &str, violations: &[String]) {
    assert!(
        violations.is_empty(),
        "policy violation(s) for {rule}:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Self-tests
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

    let tokens = tokenize(src);
    assert!(tokens.iter().any(|t| t.is_ident(src, "demo")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "Fake")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "Nope")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "Bogus")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "unsafe_code")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "d_name")));
    assert!(!tokens.iter().any(|t| t.is_ident(src, "open_fail_closed")));
}
