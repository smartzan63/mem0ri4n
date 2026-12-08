//! Python `json` semantics over a small ordered value type: what `json.loads`
//! accepts and what `json.dumps` prints, byte for byte, plus the few Python
//! value rules the hooks lean on (truthiness, `str()`, `round(x, 3)`).
//!
//! Objects keep insertion order like a Python dict: a duplicate key keeps the
//! position of its first occurrence and the value of its last.

use std::fmt::Write as _;

/// A Python exception the hook would raise. The hooks only ever turn it into
/// "no output", so it carries nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault;

pub type R<T> = Result<T, Fault>;

#[derive(Clone, Debug)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    List(Vec<Val>),
    Obj(Vec<(String, Val)>),
}

pub static NULL: Val = Val::Null;

impl Val {
    pub fn obj(pairs: Vec<(&str, Val)>) -> Val {
        Val::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn str(s: impl Into<String>) -> Val {
        Val::Str(s.into())
    }

    /// `d.get(key)` on a dict; `None` for a missing key or a non-dict.
    pub fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `d.get(key)` with Python's `None` for a missing key.
    pub fn getv(&self, key: &str) -> &Val {
        self.get(key).unwrap_or(&NULL)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Val> {
        match self {
            Val::Obj(pairs) => pairs.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `d[key] = v`: an existing key keeps its position.
    pub fn set(&mut self, key: &str, v: Val) {
        if let Val::Obj(pairs) = self {
            match pairs.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = v,
                None => pairs.push((key.to_string(), v)),
            }
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Val::Null => false,
            Val::Bool(b) => *b,
            Val::Int(i) => *i != 0,
            Val::Float(f) => *f != 0.0,
            Val::Str(s) => !s.is_empty(),
            Val::List(l) => !l.is_empty(),
            Val::Obj(o) => !o.is_empty(),
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Val::Null => "NoneType",
            Val::Bool(_) => "bool",
            Val::Int(_) => "int",
            Val::Float(_) => "float",
            Val::Str(_) => "str",
            Val::List(_) => "list",
            Val::Obj(_) => "dict",
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn is_hashable(&self) -> bool {
        !matches!(self, Val::List(_) | Val::Obj(_))
    }
}

/// `x or ""` for a value used as text: falsy is "", a str is itself, any
/// other truthy value makes the string method that follows raise.
pub fn text_or_empty(v: Option<&Val>) -> R<&str> {
    match v {
        None => Ok(""),
        Some(v) if !v.truthy() => Ok(""),
        Some(Val::Str(s)) => Ok(s),
        Some(_) => Err(Fault),
    }
}

/// Python numbers keep the int/float distinction, because `round(0, 3)` prints
/// `0` and `round(0.0, 3)` prints `0.0`.
#[derive(Clone, Copy, Debug)]
pub enum Num {
    I(i128),
    F(f64),
}

impl Num {
    pub fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }

    pub fn val(self) -> Val {
        match self {
            Num::I(i) => Val::Int(i),
            Num::F(f) => Val::Float(f),
        }
    }

    pub fn sub(self, o: Num) -> Num {
        match (self, o) {
            (Num::I(a), Num::I(b)) => Num::I(a - b),
            _ => Num::F(self.f() - o.f()),
        }
    }

    pub fn add(self, o: Num) -> Num {
        match (self, o) {
            (Num::I(a), Num::I(b)) => Num::I(a + b),
            _ => Num::F(self.f() + o.f()),
        }
    }

    pub fn le(self, o: Num) -> bool {
        match (self, o) {
            (Num::I(a), Num::I(b)) => a <= b,
            _ => self.f() <= o.f(),
        }
    }
}

/// A number as Python sees it (bool is an int).
pub fn num(v: &Val) -> Option<Num> {
    match v {
        Val::Int(i) => Some(Num::I(*i)),
        Val::Bool(b) => Some(Num::I(i128::from(*b))),
        Val::Float(f) => Some(Num::F(*f)),
        _ => None,
    }
}

/// `x or 0`: falsy gives the int 0, a number is itself, anything else raises
/// in the arithmetic or comparison that follows.
pub fn num_or_zero(v: Option<&Val>) -> R<Num> {
    match v {
        None => Ok(Num::I(0)),
        Some(v) if !v.truthy() => Ok(Num::I(0)),
        Some(v) => num(v).ok_or(Fault),
    }
}

/// `round(x, 3)`: ints unchanged, floats correctly rounded to 3 decimals
/// (ties to even on the exact binary value, like CPython).
pub fn round3(n: Num) -> Num {
    match n {
        Num::I(i) => Num::I(i),
        Num::F(f) if !f.is_finite() => Num::F(f),
        Num::F(f) => Num::F(format!("{f:.3}").parse().unwrap_or(f)),
    }
}

/// Python equality between two hashable values, as a set or dict sees it.
/// `Err` when either side is unhashable.
pub fn hash_eq(a: &Val, b: &Val) -> R<bool> {
    if !a.is_hashable() || !b.is_hashable() {
        return Err(Fault);
    }
    Ok(match (a, b) {
        (Val::Null, Val::Null) => true,
        (Val::Str(x), Val::Str(y)) => x == y,
        _ => match (num(a), num(b)) {
            (Some(Num::I(x)), Some(Num::I(y))) => x == y,
            (Some(x), Some(y)) => x.f() == y.f(),
            _ => false,
        },
    })
}

/// `str(v)` / an f-string field. Containers would print their repr; the hooks
/// never see them in these fields, so they fault instead.
pub fn py_str(v: &Val) -> R<String> {
    Ok(match v {
        Val::Null => "None".to_string(),
        Val::Bool(true) => "True".to_string(),
        Val::Bool(false) => "False".to_string(),
        Val::Int(i) => i.to_string(),
        Val::Float(f) if f.is_nan() => "nan".to_string(),
        Val::Float(f) if f.is_infinite() => (if *f > 0.0 { "inf" } else { "-inf" }).to_string(),
        Val::Float(f) => float_repr(*f),
        Val::Str(s) => s.clone(),
        Val::List(_) | Val::Obj(_) => return Err(Fault),
    })
}

/// `repr(float)` for a finite value: shortest round-trip digits, positional
/// for exponents -4..16, scientific with a signed two-digit exponent outside.
pub fn float_repr(x: f64) -> String {
    let sci = format!("{x:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = exp.unsigned_abs() as usize + 1;
            if digits.len() <= int_len {
                out.push_str(&digits);
                out.push_str(&"0".repeat(int_len - digits.len()));
                out.push_str(".0");
            } else {
                out.push_str(&digits[..int_len]);
                out.push('.');
                out.push_str(&digits[int_len..]);
            }
        } else {
            out.push_str("0.");
            out.push_str(&"0".repeat(exp.unsigned_abs() as usize - 1));
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    out
}

/// `json.dumps(v)` with the default separators; `ascii` is `ensure_ascii`.
pub fn dumps(v: &Val, ascii: bool) -> String {
    let mut out = String::new();
    write_val(&mut out, v, ascii);
    out
}

fn write_val(out: &mut String, v: &Val, ascii: bool) {
    match v {
        Val::Null => out.push_str("null"),
        Val::Bool(true) => out.push_str("true"),
        Val::Bool(false) => out.push_str("false"),
        Val::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Val::Float(f) if f.is_nan() => out.push_str("NaN"),
        Val::Float(f) if f.is_infinite() => {
            out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" });
        }
        Val::Float(f) => out.push_str(&float_repr(*f)),
        Val::Str(s) => write_str(out, s, ascii),
        Val::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_val(out, item, ascii);
            }
            out.push(']');
        }
        Val::Obj(pairs) => {
            out.push('{');
            for (i, (k, item)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_str(out, k, ascii);
                out.push_str(": ");
                write_val(out, item, ascii);
            }
            out.push('}');
        }
    }
}

fn write_str(out: &mut String, s: &str, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ascii && (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.loads(s)` for a str. Lone surrogates, which Python keeps and a Rust
/// string cannot hold, and integers beyond i128 are errors here. Error text
/// is `JSONDecodeError`'s: `msg: line L column C (char N)`.
pub fn loads(s: &str) -> Result<Val, String> {
    let mut p = Parser {
        b: s.as_bytes(),
        s,
        i: 0,
        depth: 0,
    };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return p.err_at("Extra data", p.i);
    }
    Ok(v)
}

/// `json.loads(bytes)`: a UTF-8 BOM is skipped (Python detects it), then the
/// text must be UTF-8.
pub fn loads_bytes(b: &[u8]) -> Result<Val, (&'static str, String)> {
    let b = b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b);
    let s = std::str::from_utf8(b).map_err(|e| ("UnicodeDecodeError", e.to_string()))?;
    loads(s).map_err(|e| ("JSONDecodeError", e))
}

struct Parser<'a> {
    b: &'a [u8],
    s: &'a str,
    i: usize,
    depth: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.b.get(self.i) {
            self.i += 1;
        }
    }

    /// `JSONDecodeError(msg, doc, pos)` text, positions in code points.
    fn err_at<T>(&self, what: &str, at: usize) -> Result<T, String> {
        let before = &self.s[..at.min(self.s.len())];
        let pos = before.chars().count();
        let line = before.matches('\n').count() + 1;
        let col = match before.rfind('\n') {
            Some(nl) => before[nl + 1..].chars().count() + 1,
            None => pos + 1,
        };
        Err(format!("{what}: line {line} column {col} (char {pos})"))
    }

    fn lit(&mut self, word: &str) -> bool {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Result<Val, String> {
        match self.b.get(self.i) {
            Some(b'{') => self.nested(Self::object),
            Some(b'[') => self.nested(Self::array),
            Some(b'"') => Ok(Val::Str(self.string()?)),
            Some(b'n') if self.lit("null") => Ok(Val::Null),
            Some(b't') if self.lit("true") => Ok(Val::Bool(true)),
            Some(b'f') if self.lit("false") => Ok(Val::Bool(false)),
            Some(b'N') if self.lit("NaN") => Ok(Val::Float(f64::NAN)),
            Some(b'I') if self.lit("Infinity") => Ok(Val::Float(f64::INFINITY)),
            Some(b'-') if self.lit("-Infinity") => Ok(Val::Float(f64::NEG_INFINITY)),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => self.err_at("Expecting value", self.i),
        }
    }

    fn nested(&mut self, f: fn(&mut Self) -> Result<Val, String>) -> Result<Val, String> {
        self.depth += 1;
        if self.depth > 900 {
            return self.err_at("maximum recursion depth exceeded", self.i);
        }
        let v = f(self);
        self.depth -= 1;
        v
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while let Some(b'0'..=b'9') = self.b.get(self.i) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<Val, String> {
        let start = self.i;
        if self.b[self.i] == b'-' {
            self.i += 1;
        }
        match self.b.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return self.err_at("Expecting value", start),
        }
        let mut is_float = false;
        if self.b.get(self.i) == Some(&b'.') && matches!(self.b.get(self.i + 1), Some(b'0'..=b'9'))
        {
            self.i += 1;
            self.digits();
            is_float = true;
        }
        if let Some(b'e' | b'E') = self.b.get(self.i) {
            let save = self.i;
            self.i += 1;
            if let Some(b'+' | b'-') = self.b.get(self.i) {
                self.i += 1;
            }
            if self.digits() == 0 {
                self.i = save;
            } else {
                is_float = true;
            }
        }
        let text = &self.s[start..self.i];
        if is_float {
            text.parse::<f64>()
                .map(Val::Float)
                .map_err(|e| e.to_string())
        } else {
            text.parse::<i128>()
                .map(Val::Int)
                .map_err(|e| e.to_string())
        }
    }

    /// Four hex digits after `\u`; `u_at` is the position of the `u`.
    fn hex4(&mut self, u_at: usize) -> Result<u32, String> {
        match self.b.get(self.i..self.i + 4) {
            Some(h) if h.iter().all(u8::is_ascii_hexdigit) => {
                self.i += 4;
                u32::from_str_radix(std::str::from_utf8(h).unwrap_or("x"), 16)
                    .map_err(|e| e.to_string())
            }
            _ => self.err_at("Invalid \\uXXXX escape", u_at),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let open = self.i;
        self.i += 1;
        let mut out = String::new();
        loop {
            let run = self.i;
            while let Some(&c) = self.b.get(self.i) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            out.push_str(&self.s[run..self.i]);
            match self.b.get(self.i) {
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    let backslash = self.i;
                    self.i += 1;
                    let Some(&esc) = self.b.get(self.i) else {
                        return self.err_at("Unterminated string starting at", open);
                    };
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut cp = self.hex4(backslash + 1)?;
                            if (0xd800..0xdc00).contains(&cp)
                                && self.b[self.i..].starts_with(b"\\u")
                            {
                                let save = self.i;
                                self.i += 2;
                                let lo = self.hex4(save + 1)?;
                                if (0xdc00..0xe000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
                                } else {
                                    self.i = save;
                                }
                            }
                            match char::from_u32(cp) {
                                Some(c) => out.push(c),
                                None => return self.err_at("lone surrogate", backslash),
                            }
                        }
                        _ => return self.err_at("Invalid \\escape", backslash),
                    }
                }
                Some(_) => return self.err_at("Invalid control character at", self.i),
                None => return self.err_at("Unterminated string starting at", open),
            }
        }
    }

    fn object(&mut self) -> Result<Val, String> {
        self.i += 1;
        let mut pairs: Vec<(String, Val)> = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Val::Obj(pairs));
        }
        loop {
            if self.b.get(self.i) != Some(&b'"') {
                return self.err_at("Expecting property name enclosed in double quotes", self.i);
            }
            let key = self.string()?;
            self.ws();
            if self.b.get(self.i) != Some(&b':') {
                return self.err_at("Expecting ':' delimiter", self.i);
            }
            self.i += 1;
            self.ws();
            let v = self.value()?;
            match pairs.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = v,
                None => pairs.push((key, v)),
            }
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        return self.err_at("Illegal trailing comma before end of object", comma);
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Val::Obj(pairs));
                }
                _ => return self.err_at("Expecting ',' delimiter", self.i),
            }
        }
    }

    fn array(&mut self) -> Result<Val, String> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Val::List(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        return self.err_at("Illegal trailing comma before end of array", comma);
                    }
                }
                Some(b']') => {
                    self.i += 1;
                    return Ok(Val::List(items));
                }
                _ => return self.err_at("Expecting ',' delimiter", self.i),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_matches_python() {
        // Expected strings are Python's repr() of the same values.
        let cases = [
            (0.688, "0.688"),
            (1e16, "1e+16"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (1.0, "1.0"),
            (123_456_789_012_345_678.0, "1.2345678901234568e+17"),
            (1e15, "1000000000000000.0"),
            (1.5e-7, "1.5e-07"),
            (1e100, "1e+100"),
        ];
        for (x, want) in cases {
            assert_eq!(float_repr(x), want, "{x}");
        }
    }

    #[test]
    fn round3_matches_python() {
        // Python: round(0.0625,3)=0.062, round(0.1875,3)=0.188,
        // round(0.6880751252174377,3)=0.688.
        assert_eq!(round3(Num::F(0.0625)).f(), 0.062);
        assert_eq!(round3(Num::F(0.1875)).f(), 0.188);
        assert_eq!(round3(Num::F(0.688_075_125_217_437_7)).f(), 0.688);
        assert!(matches!(round3(Num::I(0)), Num::I(0)));
    }

    #[test]
    fn dumps_matches_python() {
        let v =
            loads(r#"{"a": [1, 2.5, "x\u00e9\ud83d\ude00\u007f", null, true], "b": {}, "a": 3}"#)
                .unwrap();
        // Python: json.dumps(json.loads(same)) and ensure_ascii=False.
        assert_eq!(dumps(&v, true), r#"{"a": 3, "b": {}}"#);
        let v = loads(r#"["x\u00e9\ud83d\ude00\u007f\u0001\n"]"#).unwrap();
        assert_eq!(dumps(&v, true), r#"["x\u00e9\ud83d\ude00\u007f\u0001\n"]"#);
        assert_eq!(dumps(&v, false), "[\"x\u{e9}\u{1f600}\u{7f}\\u0001\\n\"]");
    }

    #[test]
    fn decode_errors_read_like_python() {
        // Expected strings: str(json.JSONDecodeError) from CPython 3.14.
        let cases = [
            ("", "Expecting value: line 1 column 1 (char 0)"),
            (
                "{",
                "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
            ),
            (
                "[1,]",
                "Illegal trailing comma before end of array: line 1 column 3 (char 2)",
            ),
            (
                "{\"a\":1,}",
                "Illegal trailing comma before end of object: line 1 column 7 (char 6)",
            ),
            (
                "{\"a\" 1}",
                "Expecting ':' delimiter: line 1 column 6 (char 5)",
            ),
            ("[1 2]", "Expecting ',' delimiter: line 1 column 4 (char 3)"),
            (
                "\"abc",
                "Unterminated string starting at: line 1 column 1 (char 0)",
            ),
            (
                "\"a\u{1}\"",
                "Invalid control character at: line 1 column 3 (char 2)",
            ),
            ("\"\\q\"", "Invalid \\escape: line 1 column 2 (char 1)"),
            (
                "\"\u{e9}\\uZZZZ\"",
                "Invalid \\uXXXX escape: line 1 column 4 (char 3)",
            ),
            ("-", "Expecting value: line 1 column 1 (char 0)"),
            ("1 2", "Extra data: line 1 column 3 (char 2)"),
            ("\n\n  x", "Expecting value: line 3 column 3 (char 4)"),
            ("{\"a\":}", "Expecting value: line 1 column 6 (char 5)"),
        ];
        for (input, want) in cases {
            assert_eq!(loads(input).unwrap_err(), want, "{input:?}");
        }
    }

    #[test]
    fn loads_follows_python_grammar() {
        assert!(loads("").is_err());
        assert!(loads("[1,]").is_err());
        assert!(loads("01").is_err());
        assert!(loads("\"\\ud800\"").is_err());
        assert!(matches!(loads(" -0 ").unwrap(), Val::Int(0)));
        assert!(matches!(loads("1E2").unwrap(), Val::Float(f) if f == 100.0));
        assert!(matches!(loads("NaN").unwrap(), Val::Float(f) if f.is_nan()));
        assert!(loads("\"a\tb\"").is_err());
    }
}
