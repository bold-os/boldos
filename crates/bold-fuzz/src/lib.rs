//! bold-fuzz: a small, deterministic fuzz harness, std only (`docs/history/architecture-v0.1.md` section 16: "The helper is
//! the whole security story ... fuzzed"). No fuzzing crate is approved, so this is the whole engine:
//!
//! - a seeded PRNG (splitmix64), so a case is a pure function of `(seed, case number)`;
//! - byte mutators (bit flip, byte set, insert, delete, duplicate, splice two corpus entries) and a
//!   dictionary of JSON tokens, verb names, path tricks (`../`, `//`, NUL), overlong and surrogate UTF-8,
//!   huge numbers, deep nesting and very long strings;
//! - a JSON-aware mutator that rewrites one value inside a parsed seed, so the structure survives and the
//!   mutation reaches the code behind the parser;
//! - a runner: each case runs on a worker thread under `catch_unwind` with a time budget. A panic, a case
//!   over its budget or a contract violation (the target returns `Err`) fails the test and prints the seed
//!   and the case number that reproduce it.
//!
//! Environment:
//! - `BOLD_FUZZ_ITERS`: cases per target (default 2000, the CI short run; a local long run uses 200000+).
//! - `BOLD_FUZZ_SEED`: the base seed (default: a hash of the target name, so runs are reproducible).
//! - `BOLD_FUZZ_INPUT`: run only the input in this file. A failure writes its input to a file and prints the
//!   path; that replays it exactly. (`BOLD_FUZZ_SEED` + `BOLD_FUZZ_CASE` replays a case only while the corpus
//!   has not grown before it, because the corpus grows with new verdict labels.)
//! - `BOLD_FUZZ_CASE`: run only this case number under the seed.
//! - `BOLD_FUZZ_SECS`: stop a target after this many seconds of wall clock (a cap for long runs).
//! - `BOLD_FUZZ_CASE_MS`: the per-case budget in milliseconds (default 5000); over it is a hang.

use bold_proto::json::{self, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// splitmix64: tiny, fast, and good enough to drive mutations. Not for anything secret.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// A number in `0..n` (0 when `n` is 0).
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }
    /// True with probability `1/n`.
    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
    pub fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }
}

/// The seed of case `i` under base seed `base`.
pub fn case_seed(base: u64, i: u64) -> u64 {
    Rng::new(base ^ i.wrapping_mul(0xD6E8_FEB8_6659_FD93)).next_u64()
}

fn env_u64(name: &str) -> Option<u64> {
    let t = std::env::var(name).ok()?;
    let t = t.trim();
    match t.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => t.parse().ok(),
    }
}

/// Cases per target: `BOLD_FUZZ_ITERS`, default 2000.
pub fn iters() -> u64 {
    env_u64("BOLD_FUZZ_ITERS").unwrap_or(2000)
}

/// FNV-1a of the target name: the default base seed.
pub fn name_seed(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

// ── dictionary ──────────────────────────────────────────────────────────────────────────────────

/// Tokens a mutation may insert or put in place of a value. Shared by every target.
pub const DICT: &[&[u8]] = &[
    // JSON structure and literals.
    b"{",
    b"}",
    b"[",
    b"]",
    b"\"",
    b":",
    b",",
    b"null",
    b"true",
    b"false",
    b"{}",
    b"[]",
    b"\"\"",
    b"\\",
    b"\\u0000",
    b"\\ud800",
    b"\\udc00",
    b"\\ud800\\u0041",
    b"\\u+041",
    b"\\u00e9",
    b"\\n",
    b"\\/",
    // Numbers: huge, tiny, negative zero, past 2^53, past i64 and u64, exponents, junk shapes.
    b"0",
    b"-0",
    b"1e999",
    b"-1e999",
    b"1e-999",
    b"9007199254740993",
    b"18446744073709551616",
    b"-9223372036854775809",
    b"1.5",
    b"1E2",
    b"+1",
    b".5",
    b"5.",
    b"01",
    b"0x10",
    b"NaN",
    b"Infinity",
    // Bytes that break lines, strings and terminals.
    b"\n",
    b"\r\n",
    b"\r",
    b"\0",
    b"\t",
    b"\x1b[31m",
    b"\x1b]8;;http://x\x07",
    b"\x7f",
    // UTF-8: overlong '/', overlong NUL, a CESU surrogate, past U+10FFFF, a BOM, bidi overrides, a C1 control.
    b"\xc0\xaf",
    b"\xc0\x80",
    b"\xe0\x80\xaf",
    b"\xed\xa0\x80",
    b"\xf4\x90\x80\x80",
    b"\xef\xbb\xbf",
    b"\xe2\x80\xae",
    b"\xe2\x81\xa6",
    b"\xc2\x9b",
    b"\xc3\xa9",
    b"\xff",
    // Paths and URLs.
    b"../",
    b"..",
    b"/..",
    b"./",
    b"/",
    b"//",
    b"/etc/passwd",
    b"../../../../fuzz-escape",
    b"/tmp/fuzz-escape",
    b"..\\",
    b"%2e%2e%2f",
    b"~",
    b"file:///etc/passwd",
    b"https://",
    b"$(id)",
    b"`id`",
    b"';id;'",
    b"*",
    // Wire keys and values.
    b"\"v\":1",
    b"\"id\":\"x\"",
    b"\"verb\":",
    b"\"args\":",
    b"\"plan\":",
    b"\"caller\":\"cli\"",
    b"\"tty\":true",
    b"\"passphrase\":\"p\"",
    b"\"jsonrpc\":\"2.0\"",
    b"\"method\":\"tools/call\"",
    b"ollama",
    b"power",
    b"c1:helperd=1.2",
    // HTTP.
    b"HTTP/1.1",
    b"\r\n\r\n",
    b"Host: 127.0.0.1:8480\r\n",
    b"Content-Length: 5\r\n",
    b"Transfer-Encoding: chunked\r\n",
    b"Origin: http://127.0.0.1:8480\r\n",
    b"Authorization: Bearer ",
    // Archives.
    b"PK\x03\x04",
    b"PK\x01\x02",
    b"PK\x05\x06",
    b"\xff\xff\xff\xff",
    b"\xff\xff",
];

/// Strings a structured generator puts where an id, a name or a path goes.
pub const NASTY: &[&str] = &[
    "",
    ".",
    "..",
    "../x",
    "a/../b",
    "a/..",
    "/etc/passwd",
    "/",
    "//",
    "a//b",
    "a/b",
    "x\0y",
    "\0",
    "a\nb",
    "a\rb",
    "a\tb",
    "\u{1b}[2J",
    "\u{202e}gpj.exe",
    "\u{0085}",
    "é",
    "éa",
    "aé",
    "ollama",
    "power",
    "OLLAMA",
    "-x",
    "x-",
    "_x",
    "a.b",
    "a..b",
    "a.",
    "a*",
    "os.*",
    "*",
    "c1:helperd=1.2",
    "c1:a=1.2,a=3.4",
    "llama3:8b",
    "llama3:../x",
    "a:b:c",
    "https://example.com/x",
    "file:///etc/passwd",
    "$(id)",
    "~root",
    "ａ",
    "\u{ffff}",
    "\u{10ffff}",
];

/// A very long string made of one token.
pub fn long(rng: &mut Rng, tok: &str) -> String {
    let n: usize = [100, 256, 4097, 65_536, 70_000][rng.below(5)];
    tok.repeat(n.div_ceil(tok.len().max(1)))
}

/// A string for an id slot: a nasty one, a long one, a random one, or a plain good one.
pub fn id_string(rng: &mut Rng) -> String {
    match rng.below(6) {
        0 => {
            let tok = *rng.pick(&["a", "é", "../", "a."]);
            long(rng, tok)
        }
        1 => {
            let n = rng.below(12);
            (0..n)
                .map(|_| char::from_u32(rng.below(0x3000) as u32).unwrap_or('?'))
                .collect()
        }
        2 => {
            let a = *rng.pick(NASTY);
            let b = *rng.pick(NASTY);
            format!("{a}{b}")
        }
        _ => (*rng.pick(NASTY)).to_string(),
    }
}

// ── byte mutators ───────────────────────────────────────────────────────────────────────────────

/// One random mutation of `buf`, in place. `corpus` feeds the splice.
pub fn mutate_once(rng: &mut Rng, buf: &mut Vec<u8>, corpus: &[Vec<u8>]) {
    let len = buf.len();
    match rng.below(11) {
        0 if len > 0 => {
            let i = rng.below(len);
            buf[i] ^= 1 << rng.below(8);
        }
        1 if len > 0 => {
            let i = rng.below(len);
            let r = rng.byte();
            buf[i] = *rng.pick(&[0, 0x0a, 0x0d, 0x22, 0x5c, 0x2f, 0x2e, 0x7f, 0x80, 0xff, r]);
        }
        2 => {
            let i = rng.below(len + 1);
            let b = rng.byte();
            buf.insert(i, b);
        }
        3 if len > 0 => {
            let i = rng.below(len);
            let n = 1 + rng.below((len - i).min(32));
            buf.drain(i..i + n);
        }
        4 if len > 0 => {
            // Duplicate a range in place (grows nesting and repeats keys).
            let i = rng.below(len);
            let n = 1 + rng.below((len - i).min(64));
            let chunk = buf[i..i + n].to_vec();
            let at = rng.below(buf.len() + 1);
            buf.splice(at..at, chunk);
        }
        5 if !corpus.is_empty() => {
            // Splice: a prefix of this one and a suffix of another.
            let other = rng.pick(corpus);
            let cut = rng.below(len + 1);
            let from = rng.below(other.len() + 1);
            buf.truncate(cut);
            buf.extend_from_slice(&other[from..]);
        }
        6 if len > 0 => {
            // Truncate.
            buf.truncate(rng.below(len));
        }
        7 => {
            // A long run or deep nesting.
            let toks: [&[u8]; 6] = [b"[", b"{\"a\":", b"a", b"\\\\", b"../", b"\xc3\xa9"];
            let tok: &[u8] = toks[rng.below(toks.len())];
            let n = [8, 65, 200, 5000][rng.below(4)];
            let at = rng.below(len + 1);
            let run: Vec<u8> = tok.iter().copied().cycle().take(tok.len() * n).collect();
            buf.splice(at..at, run);
        }
        8 if len > 0 => {
            // Replace a range with a dictionary token.
            let i = rng.below(len);
            let n = rng.below((len - i).min(16) + 1);
            let tok = rng.pick(DICT).to_vec();
            buf.splice(i..i + n, tok);
        }
        _ => {
            let at = rng.below(len + 1);
            let tok = rng.pick(DICT).to_vec();
            buf.splice(at..at, tok);
        }
    }
}

/// 1 to 8 stacked mutations of `seed`, capped at `max` bytes.
pub fn mutate(rng: &mut Rng, seed: &[u8], corpus: &[Vec<u8>], max: usize) -> Vec<u8> {
    let mut buf = seed.to_vec();
    let n = 1 + rng.below(8);
    for _ in 0..n {
        mutate_once(rng, &mut buf, corpus);
    }
    buf.truncate(max);
    buf
}

// ── JSON-aware mutator ──────────────────────────────────────────────────────────────────────────

/// A random JSON value, shallow.
pub fn random_value(rng: &mut Rng, depth: usize) -> Value {
    match rng.below(if depth > 3 { 6 } else { 9 }) {
        0 => Value::Null,
        1 => Value::Bool(rng.one_in(2)),
        2 => Value::Num(*rng.pick(&[
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            30.0,
            299.0,
            3600.0,
            5000.0,
            5001.0,
            1e15,
            9_007_199_254_740_993.0,
            1e300,
            -1e300,
            i64::MAX as f64,
            i64::MIN as f64,
            u32::MAX as f64,
        ])),
        3..=5 => Value::Str(id_string(rng)),
        6 => Value::Arr(
            (0..rng.below(4))
                .map(|_| random_value(rng, depth + 1))
                .collect(),
        ),
        _ => Value::Obj(
            (0..rng.below(4))
                .map(|_| (id_string(rng), random_value(rng, depth + 1)))
                .collect(),
        ),
    }
}

/// Count the values in a tree.
fn count(v: &Value) -> usize {
    1 + match v {
        Value::Arr(a) => a.iter().map(count).sum(),
        Value::Obj(kv) => kv.iter().map(|(_, x)| count(x)).sum(),
        _ => 0,
    }
}

/// Visit the `k`th value in pre-order and let `f` replace it.
fn at_mut(v: &mut Value, k: &mut usize, f: &mut dyn FnMut(&mut Value)) -> bool {
    if *k == 0 {
        f(v);
        return true;
    }
    *k -= 1;
    match v {
        Value::Arr(a) => a.iter_mut().any(|x| at_mut(x, k, f)),
        Value::Obj(kv) => kv.iter_mut().any(|(_, x)| at_mut(x, k, f)),
        _ => false,
    }
}

/// One structure-keeping mutation of a JSON value: replace a value, add, drop or duplicate a key, or rename one.
pub fn mutate_json(rng: &mut Rng, v: &Value) -> Value {
    let mut out = v.clone();
    let n = 1 + rng.below(3);
    for _ in 0..n {
        let mut k = rng.below(count(&out));
        let choice = rng.below(6);
        let mut r2 = Rng::new(rng.next_u64());
        at_mut(
            &mut out,
            &mut k,
            &mut |x: &mut Value| match (choice, &mut *x) {
                (0, Value::Obj(kv)) if !kv.is_empty() => {
                    // Duplicate a key with another value (first-wins vs last-wins parsers).
                    let i = r2.below(kv.len());
                    let key = kv[i].0.clone();
                    kv.push((key, random_value(&mut r2, 1)));
                }
                (1, Value::Obj(kv)) if !kv.is_empty() => {
                    let i = r2.below(kv.len());
                    kv.remove(i);
                }
                (2, Value::Obj(kv)) => {
                    let key = if r2.one_in(2) {
                        id_string(&mut r2)
                    } else {
                        (*r2.pick(&[
                            "v",
                            "id",
                            "verb",
                            "args",
                            "plan",
                            "caller",
                            "tty",
                            "passphrase",
                            "app",
                            "row",
                            "module",
                            "note",
                            "deadline",
                            "limit",
                            "since",
                            "jsonrpc",
                            "method",
                            "params",
                            "name",
                            "arguments",
                        ]))
                        .to_string()
                    };
                    kv.push((key, random_value(&mut r2, 1)));
                }
                (3, Value::Obj(kv)) if !kv.is_empty() => {
                    let i = r2.below(kv.len());
                    kv[i].0 = id_string(&mut r2);
                }
                (4, Value::Str(s)) => {
                    let tok = *r2.pick(NASTY);
                    let at = r2.below(s.len() + 1);
                    if s.is_char_boundary(at) {
                        s.insert_str(at, tok);
                    } else {
                        s.push_str(tok);
                    }
                }
                _ => *x = random_value(&mut r2, 1),
            },
        );
    }
    out
}

// ── an independent strict JSON checker (RFC 8259), the oracle for the reader ──────────────────

/// True when `b` is one JSON text by RFC 8259 (UTF-8, no raw control characters in strings, strict numbers).
pub fn strict_json(b: &[u8]) -> bool {
    let Ok(t) = std::str::from_utf8(b) else {
        return false;
    };
    let b = t.as_bytes();
    let mut i = 0;
    fn ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        }
    }
    fn val(b: &[u8], i: &mut usize, depth: usize) -> bool {
        if depth > 200 {
            return false;
        }
        ws(b, i);
        match b.get(*i) {
            Some(b'{') => {
                *i += 1;
                ws(b, i);
                if b.get(*i) == Some(&b'}') {
                    *i += 1;
                    return true;
                }
                loop {
                    ws(b, i);
                    if !string(b, i) {
                        return false;
                    }
                    ws(b, i);
                    if b.get(*i) != Some(&b':') {
                        return false;
                    }
                    *i += 1;
                    if !val(b, i, depth + 1) {
                        return false;
                    }
                    ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b'}') => {
                            *i += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                *i += 1;
                ws(b, i);
                if b.get(*i) == Some(&b']') {
                    *i += 1;
                    return true;
                }
                loop {
                    if !val(b, i, depth + 1) {
                        return false;
                    }
                    ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b']') => {
                            *i += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'"') => string(b, i),
            Some(b't') => lit(b, i, b"true"),
            Some(b'f') => lit(b, i, b"false"),
            Some(b'n') => lit(b, i, b"null"),
            Some(b'-' | b'0'..=b'9') => number(b, i),
            _ => false,
        }
    }
    fn lit(b: &[u8], i: &mut usize, w: &[u8]) -> bool {
        if b[*i..].starts_with(w) {
            *i += w.len();
            true
        } else {
            false
        }
    }
    fn digits(b: &[u8], i: &mut usize) -> usize {
        let st = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - st
    }
    fn number(b: &[u8], i: &mut usize) -> bool {
        if b.get(*i) == Some(&b'-') {
            *i += 1;
        }
        match b.get(*i) {
            Some(b'0') => *i += 1,
            Some(b'1'..=b'9') => {
                digits(b, i);
            }
            _ => return false,
        }
        if b.get(*i) == Some(&b'.') {
            *i += 1;
            if digits(b, i) == 0 {
                return false;
            }
        }
        if matches!(b.get(*i), Some(b'e' | b'E')) {
            *i += 1;
            if matches!(b.get(*i), Some(b'+' | b'-')) {
                *i += 1;
            }
            if digits(b, i) == 0 {
                return false;
            }
        }
        true
    }
    fn string(b: &[u8], i: &mut usize) -> bool {
        if b.get(*i) != Some(&b'"') {
            return false;
        }
        *i += 1;
        loop {
            match b.get(*i) {
                None => return false,
                Some(b'"') => {
                    *i += 1;
                    return true;
                }
                Some(c) if *c < 0x20 => return false,
                Some(b'\\') => {
                    *i += 1;
                    match b.get(*i) {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *i += 1,
                        Some(b'u') => {
                            let h = b.get(*i + 1..*i + 5);
                            if !h.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                return false;
                            }
                            *i += 5;
                        }
                        _ => return false,
                    }
                }
                Some(_) => *i += 1,
            }
        }
    }
    let ok = val(b, &mut i, 0);
    ws(b, &mut i);
    ok && i == b.len()
}

// ── the runner ──────────────────────────────────────────────────────────────────────────────────

/// What a target says about one case: `Ok(label)` (the label feeds corpus growth: an input that gives a new
/// label joins the corpus) or `Err(violation)`.
pub type Verdict = Result<String, String>;

type Target = dyn Fn(&[u8]) -> Verdict + Send + Sync;
type Gen = dyn FnMut(&mut Rng, &[Vec<u8>]) -> Vec<u8>;

pub struct Fuzz {
    name: String,
    corpus: Vec<Vec<u8>>,
    max: usize,
    gen: Option<Box<Gen>>,
    budget: Duration,
    fraction: u64,
    cap: u64,
}

/// What a finished run did, for the report.
#[derive(Debug, Clone)]
pub struct Stats {
    pub name: String,
    pub cases: u64,
    pub corpus: usize,
    pub labels: usize,
    pub millis: u128,
}

fn show(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b.iter().take(600) {
        if (0x20..0x7f).contains(&c) && c != b'\\' {
            s.push(c as char);
        } else {
            s.push_str(&format!("\\x{c:02x}"));
        }
    }
    if b.len() > 600 {
        s.push_str(&format!("... ({} bytes in all)", b.len()));
    }
    s
}

impl Fuzz {
    pub fn new(name: &str) -> Fuzz {
        Fuzz {
            name: name.to_string(),
            corpus: Vec::new(),
            max: 128 * 1024,
            gen: None,
            budget: Duration::from_millis(env_u64("BOLD_FUZZ_CASE_MS").unwrap_or(5000)),
            fraction: 1,
            cap: u64::MAX,
        }
    }
    pub fn seed(mut self, s: impl AsRef<[u8]>) -> Fuzz {
        self.corpus.push(s.as_ref().to_vec());
        self
    }
    pub fn seeds<I: IntoIterator<Item = Vec<u8>>>(mut self, it: I) -> Fuzz {
        self.corpus.extend(it);
        self
    }
    /// The largest input a mutation may make.
    pub fn max_len(mut self, n: usize) -> Fuzz {
        self.max = n;
        self
    }
    /// A structured generator in place of the byte mutator. It gets the case's rng and the corpus.
    pub fn generator(mut self, g: impl FnMut(&mut Rng, &[Vec<u8>]) -> Vec<u8> + 'static) -> Fuzz {
        self.gen = Some(Box::new(g));
        self
    }
    /// Run `iters() / n` cases: for a target whose case costs a socket round trip and a synced audit line.
    pub fn fraction(mut self, n: u64) -> Fuzz {
        self.fraction = n.max(1);
        self
    }
    /// At most `n` cases whatever `BOLD_FUZZ_ITERS` says: for a target bound by an outside limit.
    pub fn max_cases(mut self, n: u64) -> Fuzz {
        self.cap = n;
        self
    }
    pub fn budget(mut self, d: Duration) -> Fuzz {
        self.budget = d;
        self
    }

    /// Run `iters()` cases (or the one in `BOLD_FUZZ_CASE`). Panics with the seed on the first failure.
    pub fn run(mut self, target: impl Fn(&[u8]) -> Verdict + Send + Sync + 'static) -> Stats {
        let base = env_u64("BOLD_FUZZ_SEED").unwrap_or_else(|| name_seed(&self.name));
        let only = env_u64("BOLD_FUZZ_CASE");
        let n = (iters() / self.fraction).clamp(1, self.cap);
        let wall = env_u64("BOLD_FUZZ_SECS").map(Duration::from_secs);
        if self.corpus.is_empty() && self.gen.is_none() {
            self.corpus.push(Vec::new());
        }
        let target: Arc<Target> = Arc::new(target);
        let (to_worker, cases) = mpsc::channel::<Vec<u8>>();
        let (to_main, verdicts) = mpsc::channel::<Result<String, String>>();
        let t = target.clone();
        let worker = std::thread::Builder::new()
            .name(format!("fuzz-{}", self.name))
            .stack_size(64 << 20)
            .spawn(move || {
                for input in cases {
                    let v = catch_unwind(AssertUnwindSafe(|| t(&input))).unwrap_or_else(|p| {
                        let msg = p
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_default();
                        Err(format!("panic: {msg}"))
                    });
                    if to_main.send(v).is_err() {
                        return;
                    }
                }
            })
            .expect("fuzz worker thread");
        let start = Instant::now();
        let mut labels: Vec<String> = Vec::new();
        let mut cases_run = 0u64;
        let only = only.or_else(|| std::env::var_os("BOLD_FUZZ_INPUT").map(|_| 0));
        let range: Box<dyn Iterator<Item = u64>> = match only {
            Some(c) => Box::new(c..=c),
            None => Box::new(0..n),
        };
        for i in range {
            if wall.is_some_and(|w| start.elapsed() >= w) {
                break;
            }
            let mut rng = Rng::new(case_seed(base, i));
            // Case 0..corpus.len(): the seeds as they are, so every seed is checked once unmutated.
            let input = if let Some(f) = std::env::var_os("BOLD_FUZZ_INPUT") {
                std::fs::read(f).expect("BOLD_FUZZ_INPUT names a readable file")
            } else if i < self.corpus.len() as u64 && only.is_none() {
                self.corpus[i as usize].clone()
            } else if let Some(g) = self.gen.as_mut() {
                g(&mut rng, &self.corpus)
            } else {
                let seed = rng.pick(&self.corpus).clone();
                mutate(&mut rng, &seed, &self.corpus, self.max)
            };
            let fail = |why: String| -> ! {
                let file = std::env::temp_dir().join(format!("bold-fuzz-{}-{i}.bin", self.name));
                let saved = std::fs::write(&file, &input).is_ok();
                panic!(
                    "fuzz {}: case {i} failed: {why}\n  reproduce: BOLD_FUZZ_INPUT={}{} (or BOLD_FUZZ_SEED={base:#x} BOLD_FUZZ_CASE={i}) cargo test -p bold-fuzz\n  input: {}",
                    self.name,
                    file.display(),
                    if saved { "" } else { " (not written)" },
                    show(&input)
                )
            };
            to_worker.send(input.clone()).expect("fuzz worker alive");
            match verdicts.recv_timeout(self.budget) {
                Ok(Ok(label)) => {
                    if !labels.contains(&label) && labels.len() < 4096 {
                        labels.push(label);
                        if self.corpus.len() < 4096 && input.len() <= self.max {
                            self.corpus.push(input);
                        }
                    }
                }
                Ok(Err(why)) => fail(why),
                Err(_) => fail(format!("hang: no answer in {:?}", self.budget)),
            }
            cases_run += 1;
        }
        drop(to_worker);
        let _ = worker.join();
        let stats = Stats {
            name: self.name.clone(),
            cases: cases_run,
            corpus: self.corpus.len(),
            labels: labels.len(),
            millis: start.elapsed().as_millis(),
        };
        eprintln!(
            "fuzz {}: {} cases, seed {base:#x}, corpus {}, labels {}, {} ms",
            stats.name, stats.cases, stats.corpus, stats.labels, stats.millis
        );
        stats
    }
}

/// The first part of an error text, as a coverage label (numbers and quoted parts dropped).
pub fn label_of(e: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    for c in e.chars().take(80) {
        match c {
            '\'' | '"' => quoted = !quoted,
            _ if quoted || c.is_ascii_digit() => {}
            _ => out.push(c),
        }
    }
    out
}

/// A JSON value as compact text.
pub fn text(v: &Value) -> Vec<u8> {
    json::to_string(v).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rng_is_deterministic() {
        let a: Vec<u64> = (0..4).map(|i| case_seed(7, i)).collect();
        let b: Vec<u64> = (0..4).map(|i| case_seed(7, i)).collect();
        assert_eq!(a, b);
        assert_ne!(a[0], a[1]);
        let mut r = Rng::new(1);
        let m1 = mutate(&mut r, b"{\"a\":1}", &[], 1024);
        let mut r = Rng::new(1);
        assert_eq!(m1, mutate(&mut r, b"{\"a\":1}", &[], 1024));
    }

    #[test]
    fn the_oracle_is_strict() {
        for good in [&b"{}"[..], b"[1,-0.5e+3,\"a\\u00e9\",true,null]", b" 0 "] {
            assert!(strict_json(good), "{}", show(good));
        }
        for bad in [
            &b"+1"[..],
            b"01",
            b".5",
            b"5.",
            b"\"\x01\"",
            b"\"\\u+041\"",
            b"[1,]",
            b"{} x",
        ] {
            assert!(!strict_json(bad), "{}", show(bad));
        }
    }

    #[test]
    fn a_failing_target_names_its_case() {
        let r = std::panic::catch_unwind(|| {
            Fuzz::new("selftest").seed("abc").run(|b| {
                if b != b"abc" {
                    Err("changed".into())
                } else {
                    Ok(String::new())
                }
            })
        });
        let msg = r
            .err()
            .and_then(|p| p.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(msg.contains("BOLD_FUZZ_CASE="), "{msg}");
    }
}
