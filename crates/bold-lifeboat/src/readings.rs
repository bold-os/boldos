//! The kernel-table and thermal readings as `status.json` `resources` reports them: the keys, their lines and the JSON
//! shape. A leaf: `sensors` takes the readings and acts on them.

use crate::buf::Buf;
use std::fmt::Write as _;

/// The lines (percent of the limit) where each key enters its state.
pub const PROCS_PCT: u64 = 90;
pub const PROCS_UID_PCT: u64 = 95;
pub const THREADS_PCT: u64 = 90;
pub const FILES_PCT: u64 = 95;
pub const VNODES_PCT: u64 = 90;
pub const COMPRESSOR_PCT: u64 = 80;
pub const WIRED_PCT: u64 = 60;
pub const ZONE_WARN_PCT: u64 = 80;
pub const ZONE_PCT: u64 = 90;

/// The thermal pressure level, the macOS values of `kOSThermalPressureLevel*` (`<libkern/OSThermalNotification.h>`:
/// 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping; iOS uses 0, 10, 20, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Thermal {
    Nominal,
    Moderate,
    Heavy,
    Trapping,
    Sleeping,
}

impl Thermal {
    /// None for a value outside 0-4 (an unknown level never counts as heavy).
    pub fn from_raw(v: u64) -> Option<Thermal> {
        match v {
            0 => Some(Thermal::Nominal),
            1 => Some(Thermal::Moderate),
            2 => Some(Thermal::Heavy),
            3 => Some(Thermal::Trapping),
            4 => Some(Thermal::Sleeping),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Thermal::Nominal => "nominal",
            Thermal::Moderate => "moderate",
            Thermal::Heavy => "heavy",
            Thermal::Trapping => "trapping",
            Thermal::Sleeping => "sleeping",
        }
    }
}

/// What status.json `resources.thermal` reports: the last raw reading and the shown level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThermalSnap {
    pub raw: Option<u64>,
    pub shown: Option<Thermal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Procs,
    ProcsUid,
    Threads,
    Files,
    Vnodes,
    CompressorSegments,
    CompressorPages,
    Wired,
    MbufDenied,
    ZoneMapWarn,
    ZoneMap,
}

/// The keys that act when over, in the order they are tried (each may act in the same poll, `TableGate`).
pub const ACTING: [Key; 4] = [Key::Procs, Key::Threads, Key::Files, Key::ZoneMap];

pub const KEYS: [Key; 11] = [
    Key::Procs,
    Key::ProcsUid,
    Key::Threads,
    Key::Files,
    Key::Vnodes,
    Key::CompressorSegments,
    Key::CompressorPages,
    Key::Wired,
    Key::MbufDenied,
    Key::ZoneMapWarn,
    Key::ZoneMap,
];

impl Key {
    pub fn name(self) -> &'static str {
        match self {
            Key::Procs => "procs",
            Key::ProcsUid => "procs_uid",
            Key::Threads => "threads",
            Key::Files => "files",
            Key::Vnodes => "vnodes",
            Key::CompressorSegments => "compressor_segments",
            Key::CompressorPages => "compressor_pages",
            Key::Wired => "wired",
            Key::MbufDenied => "mbuf_denied",
            Key::ZoneMapWarn => "zone_map_warn",
            Key::ZoneMap => "zone_map",
        }
    }
    /// The entry line, in percent of the limit (0 for the mbuf key: any growth).
    pub fn enter_pct(self) -> u64 {
        match self {
            Key::Procs => PROCS_PCT,
            Key::ProcsUid => PROCS_UID_PCT,
            Key::Threads => THREADS_PCT,
            Key::Files => FILES_PCT,
            Key::Vnodes => VNODES_PCT,
            Key::CompressorSegments | Key::CompressorPages => COMPRESSOR_PCT,
            Key::Wired => WIRED_PCT,
            Key::MbufDenied => 0,
            Key::ZoneMapWarn => ZONE_WARN_PCT,
            Key::ZoneMap => ZONE_PCT,
        }
    }
    /// What the state does.
    pub fn action(self) -> &'static str {
        match self {
            Key::Procs => "kill the largest process group by process count",
            Key::Threads => "kill the top thread holder",
            Key::Files => "kill the top descriptor holder",
            Key::CompressorSegments | Key::CompressorPages => {
                "swap has no headroom (feeds the last-resort trigger)"
            }
            Key::ZoneMap => {
                "kill the top VM map entry holder if the largest zone is VM.map.entries, else log only"
            }
            Key::ProcsUid | Key::Vnodes | Key::Wired | Key::MbufDenied | Key::ZoneMapWarn => {
                "log only"
            }
        }
    }
    pub(crate) fn idx(self) -> usize {
        self as usize
    }
}

/// One key's reading this poll.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    /// The sysctls were read (false: a name is missing on this kernel; the state does not change).
    pub known: bool,
    pub value: u64,
    pub limit: u64,
    /// In its state (over the line, with the hysteresis).
    pub over: bool,
}

impl Reading {
    pub fn pct(&self) -> Option<u64> {
        pct(self.value, self.limit)
    }
}

/// What status.json `resources` reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub r: [Reading; 11],
    /// The uid with the most processes (`procs_uid`).
    pub top_uid: Option<u32>,
    /// None: the thermal key could not be registered, or no level was read yet.
    pub thermal: Option<ThermalSnap>,
    /// The zone map of this poll's jetsam snapshot (None: not root, or the call failed): the largest zone.
    pub zone: Option<bold_sys::ZoneMap>,
}

impl Snapshot {
    pub fn get(&self, k: Key) -> Reading {
        self.r.get(k.idx()).copied().unwrap_or_default()
    }

    /// `{"procs":{"value":..,"limit":..,"pct":..,"over":..},...,"procs_uid":{...,"uid":..}}`; a key that could not
    /// be read is `null`. For `mbuf_denied`, `value` is the kernel's total and `limit` 0 (`pct` null).
    pub fn write_json<const N: usize>(&self, b: &mut Buf<N>) {
        b.push(b"{");
        for (n, k) in KEYS.iter().enumerate() {
            let r = self.get(*k);
            let _ = write!(b, "{}\"{}\":", if n > 0 { "," } else { "" }, k.name());
            if !r.known {
                b.push(b"null");
                continue;
            }
            let _ = write!(b, "{{\"value\":{},\"limit\":{},\"pct\":", r.value, r.limit);
            b.push_opt(r.pct());
            let _ = write!(b, ",\"over\":{}", r.over);
            if let (Key::ZoneMap, Some(z)) = (*k, self.zone) {
                b.push(b",\"largest\":\"");
                b.push_json_str(z.largest());
                let _ = write!(b, "\",\"largest_bytes\":{}", z.largest_size);
            }
            if *k == Key::ProcsUid {
                b.push(b",\"uid\":");
                b.push_opt(self.top_uid);
            }
            b.push(b"}");
        }
        b.push(b",\"thermal\":");
        match self.thermal {
            None => {
                b.push(b"null");
            }
            Some(t) => {
                b.push(b"{\"raw\":");
                b.push_opt(t.raw);
                b.push(b",\"level\":");
                match t.shown {
                    Some(l) => {
                        let _ = write!(b, "\"{}\"", l.name());
                    }
                    None => {
                        b.push(b"null");
                    }
                }
                let _ = write!(
                    b,
                    ",\"heavy\":{}}}",
                    t.shown.is_some_and(|l| l >= Thermal::Heavy)
                );
            }
        }
        b.push(b"}");
    }
}

/// `value` as a percent of `limit`, rounded down; None when the limit is 0 (unknown). Pure.
pub fn pct(value: u64, limit: u64) -> Option<u64> {
    value.saturating_mul(100).checked_div(limit)
}
