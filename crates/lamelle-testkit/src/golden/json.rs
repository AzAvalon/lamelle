//! The JSON of the golden files: a value tree, a strict parser and a writer whose layout keeps
//! one request per line, so that a corpus diff reads request by request.
//!
//! Numbers are kept as the text written: a downsample read back and written again is the same
//! text, and two files are compared without rounding.

use std::fmt::Write;

/// A JSON value. Object members keep their file order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    /// A number, as written.
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

/// Largest document [`parse`] accepts, in bytes.
pub const MAX_BYTES: usize = 64 << 20;

/// Deepest nesting of arrays and objects [`parse`] accepts.
pub const MAX_DEPTH: usize = 32;

impl Value {
    /// A number from an integer.
    pub fn int(v: impl Into<i128>) -> Value {
        Value::Number(v.into().to_string())
    }

    /// A number from a float: the shortest text that reads back as the same value. `None` for
    /// NaN and infinities, which JSON cannot hold.
    pub fn float(v: f64) -> Option<Value> {
        v.is_finite().then(|| Value::Number(format!("{v:?}")))
    }

    pub fn str(v: impl Into<String>) -> Value {
        Value::String(v.into())
    }

    /// An object from its members, in order.
    pub fn object<K: Into<String>>(members: impl IntoIterator<Item = (K, Value)>) -> Value {
        Value::Object(members.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Number(n) => n.parse().ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Number(n) => n.parse().ok(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) => n.parse().ok(),
            _ => None,
        }
    }
}

/// Why a document was refused, and the byte offset where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub offset: usize,
    pub reason: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JSON error at byte {}: {}", self.offset, self.reason)
    }
}

impl std::error::Error for ParseError {}

/// Parses one JSON document: RFC 8259, at most [`MAX_BYTES`] long and [`MAX_DEPTH`] deep.
/// Whitespace may surround the value; nothing else may follow it.
pub fn parse(text: &str) -> Result<Value, ParseError> {
    if text.len() > MAX_BYTES {
        return Err(ParseError {
            offset: 0,
            reason: format!("document of {} bytes, more than {MAX_BYTES}", text.len()),
        });
    }
    let mut p = Parser {
        b: text.as_bytes(),
        at: 0,
    };
    let v = p.value(0)?;
    p.space();
    if p.at != p.b.len() {
        return Err(p.err("text after the value"));
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn err(&self, reason: &str) -> ParseError {
        ParseError {
            offset: self.at,
            reason: reason.into(),
        }
    }

    fn space(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.b.get(self.at) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.b.get(self.at) == Some(&c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, ParseError> {
        if self.b[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(v)
        } else {
            Err(self.err("unknown literal"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, ParseError> {
        self.space();
        match self.b.get(self.at) {
            None => Err(self.err("end of document where a value was expected")),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'"') => self.string().map(Value::String),
            Some(b'[' | b'{') if depth >= MAX_DEPTH => {
                Err(self.err(&format!("nested more than {MAX_DEPTH} deep")))
            }
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.eat(b']') {
                    return Ok(Value::Array(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.space();
                    if self.eat(b']') {
                        return Ok(Value::Array(items));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("expected ',' or ']'"));
                    }
                }
            }
            Some(b'{') => {
                self.at += 1;
                let mut members = Vec::new();
                self.space();
                if self.eat(b'}') {
                    return Ok(Value::Object(members));
                }
                loop {
                    self.space();
                    if self.b.get(self.at) != Some(&b'"') {
                        return Err(self.err("expected a member name"));
                    }
                    let key = self.string()?;
                    self.space();
                    if !self.eat(b':') {
                        return Err(self.err("expected ':'"));
                    }
                    let v = self.value(depth + 1)?;
                    members.push((key, v));
                    self.space();
                    if self.eat(b'}') {
                        return Ok(Value::Object(members));
                    }
                    if !self.eat(b',') {
                        return Err(self.err("expected ',' or '}'"));
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.err("unexpected character")),
        }
    }

    /// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`
    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.at;
        let digits = |p: &mut Parser<'_>| {
            let s = p.at;
            while let Some(b'0'..=b'9') = p.b.get(p.at) {
                p.at += 1;
            }
            p.at - s
        };
        self.eat(b'-');
        match self.b.get(self.at) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                digits(self);
            }
            _ => return Err(self.err("expected a digit")),
        }
        if self.eat(b'.') && digits(self) == 0 {
            return Err(self.err("expected a digit after '.'"));
        }
        if matches!(self.b.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if digits(self) == 0 {
                return Err(self.err("expected a digit in the exponent"));
            }
        }
        // ASCII only: the slice is on character boundaries
        let text = std::str::from_utf8(&self.b[start..self.at])
            .map_err(|_| self.err("number not ASCII"))?;
        Ok(Value::Number(text.to_string()))
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let end = self
            .at
            .checked_add(4)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| self.err("short \\u escape"))?;
        let s =
            std::str::from_utf8(&self.b[self.at..end]).map_err(|_| self.err("bad \\u escape"))?;
        let v = u32::from_str_radix(s, 16).map_err(|_| self.err("bad \\u escape"))?;
        self.at = end;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, ParseError> {
        // the opening quote
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while let Some(&c) = self.b.get(self.at) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.at += 1;
            }
            // the input is a `str` and the run stops at ASCII bytes: whole characters
            out.push_str(
                std::str::from_utf8(&self.b[start..self.at])
                    .map_err(|_| self.err("string not UTF-8"))?,
            );
            match self.b.get(self.at) {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let Some(&e) = self.b.get(self.at) else {
                        return Err(self.err("unterminated escape"));
                    };
                    self.at += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let c = if (0xd800..0xdc00).contains(&hi) {
                                if !(self.eat(b'\\') && self.eat(b'u')) {
                                    return Err(self.err("lone high surrogate"));
                                }
                                let lo = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&lo) {
                                    return Err(self.err("bad low surrogate"));
                                }
                                0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                            } else {
                                hi
                            };
                            out.push(
                                char::from_u32(c).ok_or_else(|| self.err("lone low surrogate"))?,
                            );
                        }
                        _ => return Err(self.err("unknown escape")),
                    }
                }
                Some(_) => return Err(self.err("control character in a string")),
            }
        }
    }
}

/// `v` as text, ending with a newline. A value holding no object inside an array is written on
/// one line; other arrays and objects put one element or member per line.
pub fn write(v: &Value) -> String {
    let mut out = String::new();
    put(&mut out, v, 0);
    out.push('\n');
    out
}

/// Whether `v` is written on one line.
fn flat(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.iter().all(|e| !matches!(e, Value::Object(_)) && flat(e)),
        Value::Object(m) => m.iter().all(|(_, x)| flat(x)),
        _ => true,
    }
}

fn put(out: &mut String, v: &Value, indent: usize) {
    let wrap = !flat(v);
    let pad = |out: &mut String, n: usize| out.extend(std::iter::repeat_n(' ', n));
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(n),
        Value::String(s) => quote(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, e) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(if wrap { "," } else { ", " });
                }
                if wrap {
                    out.push('\n');
                    pad(out, indent + 2);
                }
                put(out, e, indent + 2);
            }
            if wrap && !a.is_empty() {
                out.push('\n');
                pad(out, indent);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(if wrap { "," } else { ", " });
                }
                if wrap {
                    out.push('\n');
                    pad(out, indent + 2);
                }
                quote(out, k);
                out.push_str(": ");
                put(out, x, indent + 2);
            }
            if wrap && !m.is_empty() {
                out.push('\n');
                pad(out, indent);
            }
            out.push('}');
        }
    }
}

fn quote(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{MAX_DEPTH, Value, parse, write};

    fn sample() -> Value {
        Value::object([
            ("slide", Value::str("synthetic/a \"b\"\n\u{1}é😀")),
            ("n", Value::int(-17)),
            ("f", Value::float(4.000_100_000_000_001).unwrap()),
            ("none", Value::Null),
            ("yes", Value::Bool(true)),
            ("tile", Value::Array(vec![Value::int(256), Value::int(256)])),
            (
                "reads",
                Value::Array(vec![
                    Value::object([("x", Value::int(1)), ("rgb", Value::str("blake3:00"))]),
                    Value::object([("x", Value::int(2)), ("rgb", Value::Array(vec![]))]),
                ]),
            ),
            ("empty", Value::Object(vec![])),
        ])
    }

    /// What `write` writes, `parse` reads back as the same tree.
    #[test]
    fn written_text_reads_back() {
        let v = sample();
        let text = write(&v);
        assert_eq!(parse(&text).unwrap(), v);
        // one request per line
        assert!(
            text.contains("\n    {\"x\": 1, \"rgb\": \"blake3:00\"},\n"),
            "{text}"
        );
    }

    /// A float is written so that it reads back as the same value.
    #[test]
    fn floats_keep_their_value() {
        for f in [
            1.0,
            4.000_100_000_000_001,
            1.0 / 3.0,
            1e-300,
            123_456_789.125,
        ] {
            let v = Value::float(f).unwrap();
            assert_eq!(v.as_f64(), Some(f));
            assert_eq!(parse(&write(&v)).unwrap().as_f64(), Some(f));
        }
        assert_eq!(Value::float(f64::NAN), None);
        assert_eq!(Value::float(f64::INFINITY), None);
    }

    /// Escapes, surrogate pairs and the literals read as RFC 8259 says.
    #[test]
    fn escapes_and_literals() {
        let v = parse(r#" [ "é😀\/\b\f\n\r\t\"\\", true, false, null, -0.5e+3 ] "#).unwrap();
        assert_eq!(
            v,
            Value::Array(vec![
                Value::str("é😀/\u{8}\u{c}\n\r\t\"\\"),
                Value::Bool(true),
                Value::Bool(false),
                Value::Null,
                Value::Number("-0.5e+3".into()),
            ])
        );
    }

    /// Malformed documents fail with an error, never a panic.
    #[rstest]
    #[case::empty("")]
    #[case::trailing("1 2")]
    #[case::leading_zero("01")]
    #[case::bare_minus("-")]
    #[case::dot_without_digits("1.")]
    #[case::exponent_without_digits("1e+")]
    #[case::unterminated_string("\"abc")]
    #[case::control_in_string("\"a\u{1}\"")]
    #[case::unknown_escape(r#""\x""#)]
    #[case::short_unicode(r#""\u12""#)]
    #[case::lone_high_surrogate(r#""\ud800""#)]
    #[case::lone_low_surrogate(r#""\udc00""#)]
    #[case::high_then_bad_low(r#""\ud800A""#)]
    #[case::missing_colon(r#"{"a" 1}"#)]
    #[case::missing_comma("[1 2]")]
    #[case::trailing_comma("[1,]")]
    #[case::key_not_string("{1: 2}")]
    #[case::unterminated_array("[1")]
    #[case::bad_literal("nul")]
    #[case::stray("@")]
    fn malformed_documents_fail(#[case] text: &str) {
        assert!(parse(text).is_err(), "{text:?}");
    }

    /// Nesting is bounded: a deep document fails instead of exhausting the stack.
    #[test]
    fn nesting_is_bounded() {
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&ok).is_ok());
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(parse(&deep).is_err());
        let hostile = "[".repeat(1 << 20);
        assert!(parse(&hostile).is_err());
    }
}
