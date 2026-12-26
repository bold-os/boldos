//! The event cursor (`docs/history/logging-design.md` section 3.1): plain text, one position per stream.
//! `c1:helperd=41.88123,sup=12.4410`. Each position is `<segment seq>.<byte offset>`.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// `(stream, segment, offset)` in the order given. A stream name appears once.
    pub streams: Vec<(String, u64, u64)>,
}

pub const PREFIX: &str = "c1:";
/// The regex form of the cursor, for the schema.
pub const PATTERN: &str =
    "^c1:[a-z][a-z0-9._-]*=[0-9]+\\.[0-9]+(,[a-z][a-z0-9._-]*=[0-9]+\\.[0-9]+)*$";

fn name_ok(n: &str) -> bool {
    n.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

impl Cursor {
    pub fn encode(&self) -> String {
        let parts: Vec<String> = self
            .streams
            .iter()
            .map(|(n, seg, off)| format!("{n}={seg}.{off}"))
            .collect();
        format!("{PREFIX}{}", parts.join(","))
    }

    pub fn decode(text: &str) -> Result<Cursor, String> {
        let body = text
            .strip_prefix(PREFIX)
            .ok_or("a cursor starts with c1:")?;
        let mut streams: Vec<(String, u64, u64)> = Vec::new();
        for part in body.split(',') {
            let (name, pos) = part
                .split_once('=')
                .ok_or("expected stream=segment.offset")?;
            let (seg, off) = pos.split_once('.').ok_or("expected segment.offset")?;
            if !name_ok(name) {
                return Err(format!("bad stream name '{name}'"));
            }
            if streams.iter().any(|(n, _, _)| n == name) {
                return Err(format!("stream '{name}' appears twice"));
            }
            let num = |t: &str| {
                if t.chars().all(|c| c.is_ascii_digit()) {
                    t.parse::<u64>().map_err(|e| e.to_string())
                } else {
                    Err(format!("bad number '{t}'"))
                }
            };
            streams.push((name.to_string(), num(seg)?, num(off)?));
        }
        Ok(Cursor { streams })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rejects() {
        let text = "c1:helperd=41.88123,sup=12.4410,finish=3.900,obs=77.120";
        let c = Cursor::decode(text).unwrap();
        assert_eq!(c.streams[0], ("helperd".to_string(), 41, 88123));
        assert_eq!(c.encode(), text);
        for bad in [
            "",
            "c2:a=1.2",
            "c1:",
            "c1:a=1",
            "c1:a=1.2,a=3.4",
            "c1:A=1.2",
            "c1:a=-1.2",
            "c1:a=1.2,",
        ] {
            assert!(Cursor::decode(bad).is_err(), "{bad}");
        }
    }
}
