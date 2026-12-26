//! A minimal JSON reader/writer (no crates), the one trusted copy: the supervisor, helperd and the CLI all use it. Enough for the registry export, the control-socket
//! protocol and the small state files: objects keep their key order, numbers are f64.

use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

pub use Value::*;

impl Value {
    pub fn get(&self, k: &str) -> Option<&Value> {
        match self {
            Obj(kv) => kv.iter().find(|(key, _)| key == k).map(|(_, v)| v),
            _ => None,
        }
    }
    /// `get` that maps a JSON null to None too.
    pub fn field(&self, k: &str) -> Option<&Value> {
        self.get(k).filter(|v| !matches!(v, Null))
    }
    pub fn as_str(&self) -> Option<&str> {
        if let Str(s) = self {
            Some(s)
        } else {
            None
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        if let Num(n) = self {
            Some(*n)
        } else {
            None
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        self.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64)
    }
    pub fn as_bool(&self) -> Option<bool> {
        if let Bool(b) = self {
            Some(*b)
        } else {
            None
        }
    }
    pub fn as_arr(&self) -> Option<&Vec<Value>> {
        if let Arr(a) = self {
            Some(a)
        } else {
            None
        }
    }
    pub fn as_obj(&self) -> Option<&Vec<(String, Value)>> {
        if let Obj(o) = self {
            Some(o)
        } else {
            None
        }
    }
    pub fn str_of(&self, k: &str) -> Option<String> {
        self.field(k).and_then(|v| v.as_str()).map(String::from)
    }
    pub fn num_of(&self, k: &str) -> Option<f64> {
        self.field(k).and_then(Value::as_f64)
    }
    /// The entries of the list under `k`: none when the key is absent or holds no list.
    pub fn items<'a>(&'a self, k: &str) -> impl Iterator<Item = &'a Value> {
        self.field(k).and_then(Value::as_arr).into_iter().flatten()
    }
    /// Does `k` hold a JSON true? Absent, null and every other value are no.
    pub fn is(&self, k: &str) -> bool {
        self.field(k).and_then(Value::as_bool) == Some(true)
    }
    /// Set (or add) a key on an object; a no-op on anything else.
    pub fn set(&mut self, k: &str, v: Value) {
        if let Obj(kv) = self {
            if let Some(slot) = kv.iter_mut().find(|(key, _)| key == k) {
                slot.1 = v;
            } else {
                kv.push((k.to_string(), v));
            }
        }
    }
}

pub fn s(x: &str) -> Value {
    Str(x.to_string())
}
pub fn n<T: Into<f64>>(x: T) -> Value {
    Num(x.into())
}
pub fn b(x: bool) -> Value {
    Bool(x)
}
pub fn arr(x: Vec<Value>) -> Value {
    Arr(x)
}
pub fn opt_s(x: &Option<String>) -> Value {
    x.as_ref().map_or(Null, |v| Str(v.clone()))
}
pub fn opt_n(x: Option<f64>) -> Value {
    x.map_or(Null, Num)
}
pub fn obj(kv: Vec<(&str, Value)>) -> Value {
    Obj(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

// ── writer ──────────────────────────────────────────────────────────────────────────────────────
pub fn to_string(v: &Value) -> String {
    let mut out = String::new();
    write_val(&mut out, v, None, 0);
    out
}
pub fn to_pretty(v: &Value) -> String {
    let mut out = String::new();
    write_val(&mut out, v, Some(1), 0);
    out
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_num(out: &mut String, x: f64) {
    if !x.is_finite() {
        out.push_str("null");
    } else if x.fract() == 0.0 && x.abs() < 9.007e15 {
        let _ = write!(out, "{}", x as i64);
    } else {
        let _ = write!(out, "{x}");
    }
}

fn write_val(out: &mut String, v: &Value, ind: Option<usize>, depth: usize) {
    let nl = |out: &mut String, d: usize| {
        if let Some(i) = ind {
            out.push('\n');
            for _ in 0..(i * d) {
                out.push(' ');
            }
        }
    };
    match v {
        Null => out.push_str("null"),
        Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Num(x) => write_num(out, *x),
        Str(s) => write_str(out, s),
        Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                write_val(out, x, ind, depth + 1);
            }
            if !a.is_empty() {
                nl(out, depth);
            }
            out.push(']');
        }
        Obj(kv) => {
            out.push('{');
            for (i, (k, x)) in kv.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                write_str(out, k);
                out.push(':');
                if ind.is_some() {
                    out.push(' ');
                }
                write_val(out, x, ind, depth + 1);
            }
            if !kv.is_empty() {
                nl(out, depth);
            }
            out.push('}');
        }
    }
}

// ── reader ──────────────────────────────────────────────────────────────────────────────────────
pub fn parse(src: &str) -> Result<Value, String> {
    let mut p = P {
        b: src.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.val(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("trailing data at byte {}", p.i));
    }
    Ok(v)
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\n' | b'\r' | b'\t') {
            self.i += 1;
        }
    }
    fn err<T>(&self, m: &str) -> Result<T, String> {
        Err(format!("{} at byte {}", m, self.i))
    }
    fn lit(&mut self, w: &str, v: Value) -> Result<Value, String> {
        if self.b[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            self.err("bad literal")
        }
    }
    fn val(&mut self, depth: usize) -> Result<Value, String> {
        if depth > 64 {
            return self.err("nested too deep");
        }
        self.ws();
        match self.b.get(self.i) {
            None => self.err("unexpected end"),
            Some(b'n') => self.lit("null", Null),
            Some(b't') => self.lit("true", Bool(true)),
            Some(b'f') => self.lit("false", Bool(false)),
            Some(b'"') => self.string().map(Str),
            Some(b'[') => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Arr(a));
                }
                loop {
                    a.push(self.val(depth + 1)?);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Arr(a));
                        }
                        _ => return self.err("expected , or ]"),
                    }
                }
            }
            Some(b'{') => {
                self.i += 1;
                let mut kv = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Obj(kv));
                }
                loop {
                    self.ws();
                    if self.b.get(self.i) != Some(&b'"') {
                        return self.err("expected key");
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return self.err("expected :");
                    }
                    self.i += 1;
                    let v = self.val(depth + 1)?;
                    kv.push((k, v));
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Obj(kv));
                        }
                        _ => return self.err("expected , or }"),
                    }
                }
            }
            Some(_) => self.number(),
        }
    }
    fn digits(&mut self) -> usize {
        let st = self.i;
        while self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
            self.i += 1;
        }
        self.i - st
    }
    /// RFC 8259 numbers only (no `+1`, `.5`, `5.`, `01`), and finite: `1e999` would print back as `null`.
    fn number(&mut self) -> Result<Value, String> {
        let st = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        match self.b.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return self.err("bad number"),
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return self.err("bad number");
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return self.err("bad number");
            }
        }
        let t = std::str::from_utf8(&self.b[st..self.i]).map_err(|e| e.to_string())?;
        match t.parse::<f64>() {
            Ok(x) if x.is_finite() => Ok(Num(x)),
            _ => self.err("number out of range"),
        }
    }
    /// Exactly four hex digits (`from_str_radix` alone would also take a sign).
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.b.get(self.i..self.i + 4).ok_or("short \\u escape")?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return self.err("bad \\u escape");
        }
        let t = std::str::from_utf8(h).map_err(|e| e.to_string())?;
        self.i += 4;
        u32::from_str_radix(t, 16).map_err(|e| e.to_string())
    }
    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let st = self.i;
            while self.i < self.b.len() && self.b[self.i] != b'"' && self.b[self.i] != b'\\' {
                if self.b[self.i] < 0x20 {
                    return self.err("control character in a string");
                }
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.b[st..self.i]).map_err(|e| e.to_string())?);
            match self.b.get(self.i) {
                None => return self.err("unterminated string"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                _ => {
                    self.i += 1;
                    let c = *self.b.get(self.i).ok_or("bad escape")?;
                    self.i += 1;
                    match c {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            // A high surrogate pairs only with a low one; otherwise it is U+FFFD and the
                            // next escape stays its own character.
                            if (0xD800..0xDC00).contains(&cp)
                                && self.b[self.i..].starts_with(b"\\u")
                            {
                                let at = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                } else {
                                    self.i = at;
                                }
                            }
                            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                        }
                        _ => return self.err("bad escape"),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_and_a_flag_are_read_only_from_their_own_kind() {
        let v = parse(r#"{"l":[1],"t":true,"f":false,"n":null,"s":"true"}"#).unwrap();
        assert_eq!(v.items("l").count(), 1);
        assert!(["t", "n", "s", "no"]
            .iter()
            .all(|k| v.items(k).count() == 0));
        assert!(v.is("t"));
        assert!(!["f", "n", "s", "l", "no"].iter().any(|k| v.is(k)));
    }

    #[test]
    fn round_trip() {
        let src = r#"{"a":[1,2.5,-3e2,true,null],"b":{"c":"x\"y\né😀"},"e":[]}"#;
        let v = parse(src).unwrap();
        assert_eq!(
            v.get("a").unwrap().as_arr().unwrap()[2].as_f64(),
            Some(-300.0)
        );
        assert_eq!(v.get("b").unwrap().str_of("c").unwrap(), "x\"y\né😀");
        let again = parse(&to_string(&v)).unwrap();
        assert_eq!(v, again);
        assert_eq!(parse(&to_pretty(&v)).unwrap(), v);
    }

    #[test]
    fn rejects_junk() {
        assert!(parse("{").is_err());
        assert!(parse("[1,]").is_err());
        assert!(parse("{} x").is_err());
        assert!(parse("nope").is_err());
    }

    /// Fuzz findings: the reader took text that is not JSON, so one byte stream could mean two things to two
    /// parsers, and some values did not survive a print and parse: a raw control byte inside a string,
    /// `\u+041` (a sign in a hex escape), a high surrogate that swallowed the next escape (`\ud800\u0041`
    /// lost the `A`), lenient numbers (`+1`, `.5`, `5.`, `01`) and `1e999`, which parsed to infinity and
    /// printed as `null`.
    #[test]
    fn only_strict_json_is_read() {
        for bad in [
            "\"a\u{1}b\"",
            "\"a\u{1b}[31m\"",
            "\"tab\there\"",
            r#""\u+041""#,
            r#""\u004""#,
            "+1",
            ".5",
            "5.",
            "01",
            "-",
            "1e",
            "1e999",
            "-1e999",
            "0x10",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} parsed");
        }
        assert_eq!(
            parse(r#""\ud800\u0041""#).unwrap(),
            Str("\u{fffd}A".to_string())
        );
        assert_eq!(
            parse(r#""\ud83d\ude00""#).unwrap(),
            Str("\u{1f600}".to_string())
        );
        for good in ["0", "-0", "1.5e-3", "1E+2", "123", "-0.0"] {
            assert!(parse(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn integers_print_without_a_fraction() {
        assert_eq!(
            to_string(&obj(vec![("t", n(1_900_000_000_000.0)), ("h", n(0.5))])),
            r#"{"t":1900000000000,"h":0.5}"#
        );
    }
}
