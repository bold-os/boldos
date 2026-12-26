//! Talking to one s6-supervise: its 35-byte supervise/status file and its supervise/control FIFO.
//! These are the oldest, most stable s6 interfaces (s6/supervise.h, `s6_svstatus_unpack`): reading
//! and writing them directly saves a fork of s6-svstat/s6-svc per call.
//!
//! status layout (big-endian): stamp tain[12] · readystamp tain[12] · pid u64 · wstat u16 ·
//! flags u8 (1 paused · 2 finishing · 4 wantup · 8 ready). While finishing, pid is ./finish's pid.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const STATUS_SIZE: usize = 35;
/// TAI64 label of the Unix epoch: 2^62 + 10, plus the 27 leap seconds skalibs adds (TAI-UTC = 37 s
/// since 2017). Only used to show "up since"; nothing decides on it.
const TAI_UNIX_OFFSET: u64 = (1u64 << 62) + 37;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvStatus {
    pub stamp_unix_ms: f64,
    pub pid: i32,
    pub finishing: bool,
    pub want_up: bool,
    pub ready: bool,
}

impl SvStatus {
    /// The service process is running (not down, not in ./finish).
    pub fn up(&self) -> bool {
        self.pid > 0 && !self.finishing
    }
}

fn tai_ms(b: &[u8]) -> f64 {
    let secs = u64::from_be_bytes(b[0..8].try_into().unwrap());
    let nano = u32::from_be_bytes(b[8..12].try_into().unwrap());
    if secs < TAI_UNIX_OFFSET {
        return 0.0;
    }
    (secs - TAI_UNIX_OFFSET) as f64 * 1000.0 + f64::from(nano) / 1e6
}

pub fn parse_status(b: &[u8]) -> Option<SvStatus> {
    if b.len() < STATUS_SIZE {
        return None;
    }
    let pid = u64::from_be_bytes(b[24..32].try_into().ok()?);
    let fl = b[34];
    Some(SvStatus {
        stamp_unix_ms: tai_ms(&b[0..12]),
        pid: pid as i32,
        finishing: fl & 2 != 0,
        want_up: fl & 4 != 0,
        ready: fl & 8 != 0,
    })
}

/// supervise/status of a service dir, or None (never supervised yet).
pub fn read_status(svcdir: &Path) -> Option<SvStatus> {
    std::fs::read(svcdir.join("supervise/status")).ok().and_then(|b| parse_status(&b))
}

/// A supervisor has run here: its status file is there, readable or not.
pub fn has_status(svcdir: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(svcdir.join("supervise/status")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Send control bytes (the s6-svc letters: u d o x O U D r … ) to the supervise on `svcdir`.
/// Fails with ENXIO when no s6-supervise is reading the FIFO.
pub fn control(svcdir: &Path, cmds: &str) -> Result<(), String> {
    let p = svcdir.join("supervise/control");
    let mut f = OpenOptions::new().write(true).custom_flags(crate::sys::O_NONBLOCK).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    f.write_all(cmds.as_bytes()).map_err(|e| format!("{}: {e}", p.display()))
}

/// Is an s6-supervise running on this dir? (s6-svok's question: someone holds the FIFO open.)
pub fn svok(svcdir: &Path) -> bool {
    OpenOptions::new().write(true).custom_flags(crate::sys::O_NONBLOCK).open(svcdir.join("supervise/control")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(pid: u64, wstat: u16, flags: u8, unix_s: u64) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(unix_s + TAI_UNIX_OFFSET).to_be_bytes());
        b.extend_from_slice(&500_000_000u32.to_be_bytes());
        b.extend_from_slice(&[0u8; 12]);
        b.extend_from_slice(&pid.to_be_bytes());
        b.extend_from_slice(&wstat.to_be_bytes());
        b.push(flags);
        b
    }

    #[test]
    fn unpacks_the_35_byte_status() {
        let s = parse_status(&pack(4321, 0, 4 | 8, 1_800_000_000)).unwrap();
        assert_eq!((s.pid, s.want_up, s.ready, s.finishing), (4321, true, true, false));
        assert_eq!(s.stamp_unix_ms, 1_800_000_000_500.0);
        assert!(s.up());
        let fin = parse_status(&pack(99, 1 << 8, 2 | 4, 1)).unwrap();
        assert!(!fin.up(), "finishing is not up");
        assert!(parse_status(&[0u8; 10]).is_none());
    }

    #[test]
    fn control_without_a_supervise_fails_and_svok_says_no() {
        let d = std::env::temp_dir().join(format!("bold-s6-{}", std::process::id()));
        std::fs::create_dir_all(d.join("supervise")).unwrap();
        assert!(!svok(&d));
        assert!(control(&d, "u").is_err());
        std::fs::remove_dir_all(&d).ok();
    }
}
