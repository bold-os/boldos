//! The fixed text buffer of the log, the status file and the ledgers: no allocation, so a line can be written while
//! memory is short.

use std::fmt::Write as _;

/// The size of one log line's buffer.
pub const LINE: usize = 4096;

/// A fixed buffer that `write!` fills; text past the end is dropped (the line stays valid: see `close_line`).
pub struct Buf<const N: usize> {
    b: [u8; N],
    n: usize,
    cut: bool,
}

impl<const N: usize> Default for Buf<N> {
    fn default() -> Self {
        Buf {
            b: [0; N],
            n: 0,
            cut: false,
        }
    }
}

impl<const N: usize> Buf<N> {
    pub fn clear(&mut self) {
        self.n = 0;
        self.cut = false;
    }
    pub fn bytes(&self) -> &[u8] {
        self.b.get(..self.n).unwrap_or(&[])
    }
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(self.bytes()).unwrap_or("")
    }
    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    /// Append raw bytes; false when they did not all fit.
    pub fn push(&mut self, x: &[u8]) -> bool {
        let end = self.n.saturating_add(x.len());
        match self.b.get_mut(self.n..end) {
            Some(dst) => {
                dst.copy_from_slice(x);
                self.n = end;
                true
            }
            None => {
                self.cut = true;
                false
            }
        }
    }
    /// Append `x` as the inside of a JSON string (quotes, backslashes and newlines escaped; other control bytes and
    /// bytes that are not UTF-8 become `?`). No byte grows to more than two, so the longest path leaves room for the
    /// fields after it, and `close_line` meets no long escape.
    pub fn push_json_str(&mut self, x: &[u8]) {
        for chunk in x.utf8_chunks() {
            for c in chunk.valid().chars() {
                let ok = match c {
                    '"' => self.push(b"\\\""),
                    '\\' => self.push(b"\\\\"),
                    '\n' => self.push(b"\\n"),
                    c if (c as u32) < 0x20 => self.push(b"?"),
                    c => {
                        let mut tmp = [0u8; 4];
                        self.push(c.encode_utf8(&mut tmp).as_bytes())
                    }
                };
                if !ok {
                    return;
                }
            }
            if !chunk.invalid().is_empty() && !self.push(b"?") {
                return;
            }
        }
    }

    /// A number (a percent, a count) or null.
    pub fn push_opt(&mut self, v: Option<impl std::fmt::Display>) {
        match v {
            Some(x) => {
                let _ = write!(self, "{x}");
            }
            None => {
                self.push(b"null");
            }
        }
    }
    /// End a log line. If the buffer was cut, the reason is cut back far enough to end it validly.
    pub fn close_line(&mut self) {
        const END: &[u8] = b"\"}\n";
        if self.cut || self.n.saturating_add(END.len()) > N {
            // Drop the tail and mark it; the head (ts..reason prefix) is intact JSON up to the reason string.
            let keep = N.saturating_sub(END.len().saturating_add(4));
            // Do not cut in the middle of an escape or a UTF-8 sequence: back up to a plain ASCII byte.
            let mut k = keep.min(self.n);
            while k > 0
                && !self
                    .b
                    .get(k.saturating_sub(1))
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b' ')
            {
                k = k.saturating_sub(1);
            }
            self.n = k;
            self.cut = false;
            self.push(b"...");
        }
        self.push(END);
    }
}

impl<const N: usize> std::fmt::Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.push(s.as_bytes()) {
            Ok(())
        } else {
            Err(std::fmt::Error)
        }
    }
}
