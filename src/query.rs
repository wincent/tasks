//! Shared task query language (ADR-0004): `status:`, `title:`, `updated:`,
//! boolean `AND`, `OR`, `NOT`, and parenthesized grouping.

#[derive(Debug, Clone)]
pub struct QueryRecord<'a> {
    pub status: &'a str,
    pub title: &'a str,
}

#[derive(Debug, Clone)]
pub struct QueryExpr {
    root: Node,
}

impl QueryExpr {
    pub(crate) fn evaluate<F>(
        &self,
        r: &QueryRecord<'_>,
        mut lookup_updated: F,
    ) -> Result<bool, String>
    where
        F: FnMut() -> Result<i64, String>,
    {
        self.root.matches(r, &mut lookup_updated)
    }
}

#[derive(Debug, Clone)]
enum Node {
    StatusIs(String),
    TitleContains(String),
    Updated {
        comparator: String,
        start: i64,
        end: i64,
        instant: bool,
    },
    Not(Box<Node>),
    All(Vec<Node>),
    Any(Vec<Node>),
}

impl Node {
    fn matches<F>(&self, r: &QueryRecord<'_>, lookup: &mut F) -> Result<bool, String>
    where
        F: FnMut() -> Result<i64, String>,
    {
        match self {
            Node::StatusIs(s) => Ok(r.status == s),
            Node::TitleContains(sub) => Ok(r.title.to_lowercase().contains(sub.as_str())),
            Node::Updated {
                comparator,
                start,
                end,
                instant,
            } => {
                let t = lookup()?;
                Ok(match comparator.as_str() {
                    "<" => t < *start,
                    ">=" => t >= *start,
                    "<=" => t < *end || (*instant && t == *end),
                    ">" => {
                        if *instant {
                            t > *end
                        } else {
                            t >= *end
                        }
                    }
                    _ => t >= *start && t < *end,
                })
            }
            Node::Not(inner) => Ok(!inner.matches(r, lookup)?),
            Node::All(children) => {
                for c in children {
                    if !c.matches(r, lookup)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Node::Any(children) => {
                for c in children {
                    if c.matches(r, lookup)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Token {
    kind: u8, // b'w', b'"', b'!', b':', b'(', b')', 0 (EOF)
    text: String,
    pos: usize,
}

#[derive(Clone)]
struct Lexer<'a> {
    source: &'a str,
    pos: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LexMode {
    QuerySyntax,
    PredicateValue,
    UpdatedValue,
}

impl<'a> Lexer<'a> {
    fn next_token(&mut self, mode: LexMode) -> Token {
        while self.pos < self.source.len() {
            let ch = self.source[self.pos..].chars().next().unwrap();
            if !ch.is_whitespace() {
                break;
            }
            self.pos += ch.len_utf8();
        }
        let start = self.pos;
        if start == self.source.len() {
            return Token {
                kind: 0,
                text: String::new(),
                pos: start,
            };
        }
        let b = self.source.as_bytes()[self.pos];
        if (b == b':' && mode == LexMode::QuerySyntax) || b == b'(' || b == b')' {
            self.pos += 1;
            return Token {
                kind: b,
                text: String::new(),
                pos: start,
            };
        }
        if b == b'"' || (b == b'\'' && mode == LexMode::UpdatedValue) {
            return self.quoted(b);
        }
        while self.pos < self.source.len() {
            let ch = self.source[self.pos..].chars().next().unwrap();
            if ch.is_whitespace()
                || matches!(ch, '(' | ')' | '"')
                || (mode == LexMode::QuerySyntax && ch == ':')
                || (mode == LexMode::UpdatedValue && ch == '\'')
            {
                break;
            }
            self.pos += ch.len_utf8();
        }
        Token {
            kind: b'w',
            text: self.source[start..self.pos].to_owned(),
            pos: start,
        }
    }

    fn quoted(&mut self, quote: u8) -> Token {
        let start = self.pos;
        self.pos += 1;
        let bytes = self.source.as_bytes();
        let mut out = Vec::new();
        while self.pos < bytes.len() {
            let mut ch = bytes[self.pos];
            self.pos += 1;
            if ch == quote {
                return Token {
                    kind: b'"',
                    text: String::from_utf8_lossy(&out).into_owned(),
                    pos: start,
                };
            }
            if ch == b'\\'
                && self.pos < bytes.len()
                && (bytes[self.pos] == quote || bytes[self.pos] == b'\\')
            {
                ch = bytes[self.pos];
                self.pos += 1;
            }
            out.push(ch);
        }
        Token {
            kind: b'!',
            text: "unterminated quoted value".to_string(),
            pos: start,
        }
    }

    fn date_word(&mut self) -> Option<String> {
        let mut lookahead = self.clone();
        let tok = lookahead.next_token(LexMode::PredicateValue);
        if tok.kind != b'w' || matches!(tok.text.as_str(), "AND" | "OR" | "NOT") {
            return None;
        }
        *self = lookahead;
        Some(tok.text)
    }
}

struct Parser<'a, V> {
    lexer: Lexer<'a>,
    current: Token,
    now_utc: i64,
    valid_status: V,
}

pub(crate) fn parse_query<V: Fn(&str) -> bool>(
    source: &str,
    now_utc_secs: i64,
    valid_status: V,
) -> Result<QueryExpr, String> {
    let mut p = Parser {
        lexer: Lexer { source, pos: 0 },
        current: Token {
            kind: 0,
            text: String::new(),
            pos: 0,
        },
        now_utc: now_utc_secs,
        valid_status,
    };
    p.advance();
    let root = p.disjunction(0)?;
    if p.current.kind != 0 {
        return Err(p.err("expected AND, OR, or end of query"));
    }
    Ok(QueryExpr { root })
}

impl<'a, V: Fn(&str) -> bool> Parser<'a, V> {
    fn advance(&mut self) {
        self.current = self.lexer.next_token(LexMode::QuerySyntax);
    }

    fn keyword(&self, word: &str) -> bool {
        self.current.kind == b'w' && self.current.text == word
    }

    fn err(&self, msg: &str) -> String {
        let m = if self.current.kind == b'!' {
            self.current.text.as_str()
        } else {
            msg
        };
        format!("query at byte {}: {m}", self.current.pos + 1)
    }

    fn disjunction(&mut self, depth: usize) -> Result<Node, String> {
        let first = self.conjunction(depth)?;
        if !self.keyword("OR") {
            return Ok(first);
        }
        let mut nodes = vec![first];
        while self.keyword("OR") {
            self.advance();
            nodes.push(self.conjunction(depth)?);
        }
        Ok(Node::Any(nodes))
    }

    fn conjunction(&mut self, depth: usize) -> Result<Node, String> {
        let first = self.unary(depth)?;
        if !self.keyword("AND") {
            return Ok(first);
        }
        let mut nodes = vec![first];
        while self.keyword("AND") {
            self.advance();
            nodes.push(self.unary(depth)?);
        }
        Ok(Node::All(nodes))
    }

    fn unary(&mut self, depth: usize) -> Result<Node, String> {
        if depth > 256 {
            return Err(self.err("query nesting is too deep"));
        }
        if self.keyword("NOT") {
            self.advance();
            return Ok(Node::Not(Box::new(self.unary(depth + 1)?)));
        }
        if self.current.kind == b'(' {
            self.advance();
            let inner = self.disjunction(depth + 1)?;
            if self.current.kind != b')' {
                return Err(self.err("expected AND, OR, or closing parenthesis"));
            }
            self.advance();
            return Ok(inner);
        }
        self.predicate()
    }

    fn predicate(&mut self) -> Result<Node, String> {
        let field = self.current.clone();
        if field.kind != b'w' {
            return Err(self.err("expected a key:value predicate, NOT, or opening parenthesis"));
        }
        if !matches!(field.text.as_str(), "status" | "title" | "updated") {
            return Err(format!(
                "query at byte {}: unknown field {:?}",
                field.pos + 1,
                field.text
            ));
        }
        self.advance();
        if self.current.kind != b':' || self.current.pos != field.pos + field.text.len() {
            return Err(self.err("expected ':' immediately after field name"));
        }
        if field.text == "updated" {
            return self.updated_predicate();
        }
        let colon = self.current.pos;
        self.current = self.lexer.next_token(LexMode::PredicateValue);
        let val = self.current.clone();
        if (val.kind != b'w' && val.kind != b'"') || val.pos != colon + 1 || val.text.is_empty() {
            return Err(self.err("expected a nonempty value immediately after ':'"));
        }
        let node = match field.text.as_str() {
            "status" => {
                if !(self.valid_status)(&val.text) {
                    return Err(self.err(&format!("invalid status {:?}", val.text)));
                }
                Node::StatusIs(val.text)
            }
            "title" => Node::TitleContains(val.text.to_lowercase()),
            _ => unreachable!(),
        };
        self.advance();
        Ok(node)
    }

    fn updated_predicate(&mut self) -> Result<Node, String> {
        self.current = self.lexer.next_token(LexMode::UpdatedValue);
        if (self.current.kind != b'w' && self.current.kind != b'"') || self.current.text.is_empty()
        {
            return Err(self.err("expected a nonempty date after 'updated:'"));
        }
        let (op, mut date) = split_updated_comparator(self.current.text.trim());
        if self.current.kind == b'w' && date.is_empty() {
            let mut lookahead = self.lexer.clone();
            let next_tok = lookahead.next_token(LexMode::UpdatedValue);
            match next_tok.kind {
                b'!' => {
                    return Err(format!(
                        "query at byte {}: {}",
                        next_tok.pos + 1,
                        next_tok.text
                    ));
                }
                b'"' => {
                    self.lexer = lookahead;
                    self.current = next_tok;
                    date = self.current.text.trim().to_owned();
                }
                _ => {
                    if let Some(w) = self.lexer.date_word() {
                        date = w;
                    }
                }
            }
        }
        if self.current.kind == b'w' && !date.is_empty() && date.bytes().all(|b| b.is_ascii_digit())
        {
            let mut lookahead = self.lexer.clone();
            if let Some(unit) = lookahead.date_word() {
                if lookahead.date_word().as_deref() == Some("ago") {
                    date = format!("{date} {unit} ago");
                    self.lexer = lookahead;
                }
            }
        }
        if !op.is_empty() && date.is_empty() {
            return Err(self.err(&format!("expected a date after '{op}'")));
        }
        let node = parse_updated(op, &date, self.now_utc).map_err(|e| self.err(&e))?;
        self.advance();
        Ok(node)
    }
}

fn split_updated_comparator(value: &str) -> (&'static str, String) {
    for op in ["<=", ">=", "<", ">"] {
        if let Some(rest) = value.strip_prefix(op) {
            return (op, rest.trim().to_owned());
        }
    }
    ("", value.to_owned())
}

fn parse_updated(comparator: &str, value: &str, now_utc: i64) -> Result<Node, String> {
    let day = 86_400i64;
    if value == "today" || value == "yesterday" {
        let mut start = now_utc.div_euclid(day) * day;
        if value == "yesterday" {
            start -= day;
        }
        return Ok(Node::Updated {
            comparator: comparator.to_owned(),
            start,
            end: start + day,
            instant: false,
        });
    }

    if let Some((start, end)) = parse_calendar_period(value) {
        return Ok(Node::Updated {
            comparator: comparator.to_owned(),
            start,
            end,
            instant: false,
        });
    }

    let words: Vec<&str> = if value.contains('.') {
        value.split('.').collect()
    } else {
        value.split_whitespace().collect()
    };
    if words.len() != 3 || words[2] != "ago" {
        return Err(format!(
            "invalid updated value {value:?}: expected YYYY, YYYY-MM, YYYY-MM-DD, today, yesterday, or a relative time such as 30.days.ago"
        ));
    }
    let unit_str = words[1].strip_suffix('s').unwrap_or(words[1]);
    let (unit, bucket) = match unit_str {
        "minute" => (60i64, 60i64),
        "hour" => (3_600i64, 3_600i64),
        "day" => (day, day),
        "week" => (7 * day, day),
        "month" => (30 * day, day),
        _ => return Err(format!("invalid relative updated unit {:?}", words[1])),
    };
    const NANOS_PER_SEC: u64 = 1_000_000_000;
    if words[0].is_empty() || !words[0].bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid or overflowing relative updated count {:?}",
            words[0]
        ));
    }
    let count: u64 = words[0].parse().map_err(|_| {
        format!(
            "invalid or overflowing relative updated count {:?}",
            words[0]
        )
    })?;
    let max_count = (i64::MAX as u64) / ((unit as u64) * NANOS_PER_SEC);
    if count > max_count {
        return Err(format!(
            "invalid or overflowing relative updated count {:?}",
            words[0]
        ));
    }
    let delta = (count as i64) * unit;
    let cutoff = now_utc.checked_sub(delta).ok_or_else(|| {
        format!(
            "invalid or overflowing relative updated count {:?}",
            words[0]
        )
    })?;
    if comparator.is_empty() {
        let start = cutoff.div_euclid(bucket) * bucket;
        Ok(Node::Updated {
            comparator: String::new(),
            start,
            end: start + bucket,
            instant: false,
        })
    } else {
        Ok(Node::Updated {
            comparator: comparator.to_owned(),
            start: cutoff,
            end: cutoff,
            instant: true,
        })
    }
}

/// Pure UTC calendar parser for `YYYY`, `YYYY-MM`, `YYYY-MM-DD` (Howard Hinnant's civil algorithm).
fn parse_calendar_period(s: &str) -> Option<(i64, i64)> {
    let all_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = s.split('-').collect();
    match parts.as_slice() {
        [y] if y.len() == 4 && all_digits(y) => {
            let y: i32 = y.parse().ok()?;
            Some((ymd_to_unix(y, 1, 1)?, ymd_to_unix(y + 1, 1, 1)?))
        }
        [y, m] if y.len() == 4 && m.len() == 2 && all_digits(y) && all_digits(m) => {
            let y: i32 = y.parse().ok()?;
            let m: u32 = m.parse().ok()?;
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            Some((ymd_to_unix(y, m, 1)?, ymd_to_unix(ny, nm, 1)?))
        }
        [y, m, d]
            if y.len() == 4
                && m.len() == 2
                && d.len() == 2
                && all_digits(y)
                && all_digits(m)
                && all_digits(d) =>
        {
            let y: i32 = y.parse().ok()?;
            let m: u32 = m.parse().ok()?;
            let d: u32 = d.parse().ok()?;
            let start = ymd_to_unix(y, m, d)?;
            Some((start, start + 86_400))
        }
        _ => None,
    }
}

pub(crate) fn ymd_to_unix(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

pub(crate) fn format_utc_date(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

pub(crate) fn format_utc_rfc3339(unix_secs: i64) -> String {
    let date = format_utc_date(unix_secs);
    let rem = unix_secs.rem_euclid(86_400);
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    format!("{date}T{h:02}:{m:02}:{s:02}Z")
}

/// Format a `SystemTime` as UTC RFC 3339 with optional fractional seconds
/// (omitting trailing fractional zeros and the decimal point when nanos == 0).
pub fn format_utc_rfc3339_nano(t: std::time::SystemTime) -> String {
    let (secs, nanos) = match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let s = d.as_secs() as i64;
            let ns = d.subsec_nanos();
            if ns == 0 {
                (-s, 0)
            } else {
                (-s - 1, 1_000_000_000 - ns)
            }
        }
    };
    let base = format_utc_rfc3339(secs);
    if nanos == 0 {
        return base;
    }
    let frac = format!("{nanos:09}");
    let trimmed = frac.trim_end_matches('0');
    format!("{}.{trimmed}Z", &base[..base.len() - 1])
}

/// Parse an RFC 3339 timestamp (with optional fractional seconds) into a `SystemTime`.
pub(crate) fn parse_rfc3339_system_time(s: &str) -> Option<std::time::SystemTime> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let parse_u32 = |slice: &[u8]| -> Option<u32> {
        if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };
    let year = parse_u32(&b[0..4])? as i32;
    let month = parse_u32(&b[5..7])?;
    let day = parse_u32(&b[8..10])?;
    let hour = parse_u32(&b[11..13])?;
    let min = parse_u32(&b[14..16])?;
    let sec = parse_u32(&b[17..19])?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let day_secs = ymd_to_unix(year, month, day)?;

    let mut idx = 19;
    let mut nanos: u32 = 0;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let frac_len = idx - frac_start;
        if frac_len == 0 || frac_len > 9 {
            return None;
        }
        let mut scaled = parse_u32(&b[frac_start..idx])?;
        for _ in frac_len..9 {
            scaled *= 10;
        }
        nanos = scaled;
    }

    let tz = &b[idx..];
    let offset_secs: i64 = match tz {
        [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let tz_h = parse_u32(&[*h1, *h2])?;
            let tz_m = parse_u32(&[*m1, *m2])?;
            if tz_h > 23 || tz_m > 59 {
                return None;
            }
            let mag = (tz_h as i64) * 3600 + (tz_m as i64) * 60;
            if *sign == b'-' { -mag } else { mag }
        }
        _ => return None,
    };

    let unix_secs = day_secs
        .checked_add((hour as i64) * 3600 + (min as i64) * 60 + (sec as i64))?
        .checked_sub(offset_secs)?;
    if unix_secs >= 0 {
        std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(unix_secs as u64, nanos))
    } else if nanos == 0 {
        std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(unix_secs.unsigned_abs(), 0))
    } else {
        std::time::UNIX_EPOCH.checked_sub(std::time::Duration::new(
            (unix_secs + 1).unsigned_abs(),
            1_000_000_000 - nanos,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn rfc3339_nano_round_trips_and_handles_offsets() {
        let t0 = parse_rfc3339_system_time("2026-04-01T10:00:00Z").unwrap();
        assert_eq!(format_utc_rfc3339_nano(t0), "2026-04-01T10:00:00Z");

        let t1 = parse_rfc3339_system_time("2026-04-01T10:00:00.5Z").unwrap();
        assert_eq!(t1.duration_since(t0).unwrap(), Duration::from_millis(500));
        assert_eq!(format_utc_rfc3339_nano(t1), "2026-04-01T10:00:00.5Z");

        let t2 = parse_rfc3339_system_time("2026-04-01T10:00:00.123456789Z").unwrap();
        assert_eq!(
            t2.duration_since(t0).unwrap(),
            Duration::from_nanos(123_456_789)
        );
        assert_eq!(
            format_utc_rfc3339_nano(t2),
            "2026-04-01T10:00:00.123456789Z"
        );

        let t_off = parse_rfc3339_system_time("2026-04-01T12:00:00+02:00").unwrap();
        assert_eq!(t_off, t0);

        let t_neg_off = parse_rfc3339_system_time("2026-04-01T05:30:00.25-04:30").unwrap();
        assert_eq!(
            t_neg_off.duration_since(t0).unwrap(),
            Duration::from_millis(250)
        );

        let epoch = parse_rfc3339_system_time("1970-01-01T00:00:00Z").unwrap();
        assert_eq!(epoch, UNIX_EPOCH);

        assert!(parse_rfc3339_system_time("").is_none());
        assert!(parse_rfc3339_system_time("2026-04-01").is_none());
        assert!(parse_rfc3339_system_time("2026-04-01T10:00:00.Z").is_none());
        assert!(parse_rfc3339_system_time("2026-04-01T10:00:00.1234567890Z").is_none());
        assert!(parse_rfc3339_system_time("2026-04-01T24:00:00Z").is_none());
    }

    #[test]
    fn updated_rejects_leading_plus_and_matches_go_duration_overflow_bound() {
        let now = 1_700_000_000i64;
        let ok_status = |_: &str| true;

        // Calendar periods must reject leading '+' / '-' signs.
        for bad in [
            "updated:+202",
            "updated: +202",
            "updated:-202",
            "updated:2024-+1",
            "updated:2024-01-+1",
        ] {
            let err = parse_query(bad, now, ok_status).unwrap_err();
            assert!(
                err.contains("invalid updated value"),
                "expected invalid updated value for {bad:?}, got: {err}"
            );
        }

        // Relative counts must reject leading '+' / '-' signs.
        for bad in [
            "updated:+5.days.ago",
            r#"updated:"+5 days ago""#,
            "updated:-5.days.ago",
        ] {
            let err = parse_query(bad, now, ok_status).unwrap_err();
            assert!(
                err.contains("invalid or overflowing relative updated count"),
                "expected invalid count error for {bad:?}, got: {err}"
            );
        }

        // Exact i64::MAX-nanosecond duration overflow boundary per unit.
        for (max_ok, first_overflow, unit) in [
            (153_722_867u64, 153_722_868u64, "minutes"),
            (2_562_047, 2_562_048, "hours"),
            (106_751, 106_752, "days"),
            (15_250, 15_251, "weeks"),
            (3_558, 3_559, "months"),
        ] {
            let ok_expr = format!("updated:{max_ok}.{unit}.ago");
            assert!(
                parse_query(&ok_expr, now, ok_status).is_ok(),
                "expected {ok_expr:?} to succeed"
            );
            let bad_expr = format!("updated:{first_overflow}.{unit}.ago");
            let err = parse_query(&bad_expr, now, ok_status).unwrap_err();
            assert!(
                err.contains("invalid or overflowing relative updated count"),
                "expected overflow error for {bad_expr:?}, got: {err}"
            );
        }

        let huge_err = parse_query("updated:1000000000000.months.ago", now, ok_status).unwrap_err();
        assert!(
            huge_err.contains("invalid or overflowing relative updated count"),
            "unexpected error for huge months count: {huge_err}"
        );
    }

    #[test]
    fn query_precedence_and_date_evaluation() {
        use crate::store::valid_status;

        let now = 1_700_000_000i64; // 2023-11-14T22:13:20Z
        let open_updated = now;
        let closed_updated = now - 40 * 86_400;
        let r_open = QueryRecord {
            status: "open",
            title: "Alpha Beta",
        };
        let r_closed = QueryRecord {
            status: "closed",
            title: "Gamma",
        };

        // Precedence: NOT > AND > OR.
        let e = parse_query(
            "status:closed OR status:open AND NOT title:gamma",
            now,
            valid_status,
        )
        .unwrap();
        assert!(e.evaluate(&r_open, || Ok(open_updated)).unwrap());
        assert!(e.evaluate(&r_closed, || Ok(closed_updated)).unwrap());

        // Calendar & relative dates (today, unquoted N days ago, YYYY).
        let e_today = parse_query("updated:today", now, valid_status).unwrap();
        assert!(e_today.evaluate(&r_open, || Ok(now)).unwrap());
        assert!(!e_today.evaluate(&r_closed, || Ok(closed_updated)).unwrap());

        let e_unquoted_rel = parse_query("updated:>= 10 days ago", now, valid_status).unwrap();
        assert!(
            e_unquoted_rel
                .evaluate(&r_open, || Ok(now - 2 * 86_400))
                .unwrap()
        );
        assert!(
            !e_unquoted_rel
                .evaluate(&r_closed, || Ok(now - 20 * 86_400))
                .unwrap()
        );

        let e_year = parse_query("updated:2023", now, valid_status).unwrap();
        assert!(e_year.evaluate(&r_open, || Ok(now)).unwrap());
    }

    #[test]
    fn query_syntax_and_validation_errors() {
        use crate::store::valid_status;

        let now = 1_700_000_000i64;
        assert!(parse_query("bogus:val", now, valid_status).is_err());
        assert!(parse_query("status:invalid", now, valid_status).is_err());
        assert!(parse_query("title:\"unterminated", now, valid_status).is_err());
        assert!(parse_query("(status:open", now, valid_status).is_err());
    }
}
