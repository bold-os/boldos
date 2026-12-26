//! The files in the state folder: the rows files (one JSON row per line, rotated), `cpu-daily.jsonl`, and `status.json`.
//! A row line is written with one `write_all` of the whole line, so a crash leaves at most one torn last line, which the
//! readers skip.

use bold_proto::json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// A rows file, and the name it is renamed to when it passes the rotation size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowFile {
    pub name: &'static str,
    pub old: &'static str,
}

const fn row_file(name: &'static str, old: &'static str) -> RowFile {
    RowFile { name, old }
}

/// The CPU rows.
pub const CPU: RowFile = row_file("cpu.jsonl", "cpu.1.jsonl");
/// The resource blocks beside CPU (`res`), in the order their rows are written.
pub const IO: RowFile = row_file("io.jsonl", "io.1.jsonl");
pub const LW: RowFile = row_file("lw.jsonl", "lw.1.jsonl");
pub const EN: RowFile = row_file("en.jsonl", "en.1.jsonl");
pub const MEM: RowFile = row_file("mem.jsonl", "mem.1.jsonl");
pub const CHURN: RowFile = row_file("churn.jsonl", "churn.1.jsonl");
pub const RESOURCE_FILES: [RowFile; 5] = [IO, LW, EN, MEM, CHURN];
/// One line at each open and each close of a power hog (`hog_store`).
pub const HOGS: RowFile = row_file("hogs.jsonl", "hogs.1.jsonl");
/// The daily rollup file.
pub const DAILY: &str = "cpu-daily.jsonl";
/// What the daemon says about itself.
pub const STATUS: &str = "status.json";
/// A rows file passing this size is renamed to its old name, replacing that one (about two weeks of CPU rows).
pub const MAX_BYTES: u64 = 16 << 20;

/// The path of one of the files.
pub fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

/// Append one line to `dir/name`, created with mode 0644. A line that does not end in a newline gets one. After a torn
/// line (a crash, a full disk) the new line starts on a line of its own, so only the torn one is lost.
pub fn append_line(dir: &Path, name: &str, line: &str) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o644)
        .open(path(dir, name))?;
    let mut buf = String::with_capacity(line.len() + 2);
    if f.metadata()?.len() > 0 {
        let mut last = [0u8];
        f.seek(SeekFrom::End(-1))?;
        f.read_exact(&mut last)?;
        if last != *b"\n" {
            buf.push('\n');
        }
    }
    buf.push_str(line);
    if !line.ends_with('\n') {
        buf.push('\n');
    }
    f.write_all(buf.as_bytes())
}

/// Append a row line to a rows file. When the file has reached `max_bytes` it is first renamed to its old name (replacing
/// that one), so the newest rows are always in `file.name` and at most two files' worth are kept.
pub fn append_row(dir: &Path, file: RowFile, line: &str, max_bytes: u64) -> io::Result<()> {
    let rows = path(dir, file.name);
    if fs::metadata(&rows).is_ok_and(|m| m.len() >= max_bytes) {
        fs::rename(&rows, path(dir, file.old))?;
    }
    append_line(dir, file.name, line)
}

/// The parsed rows of one rows file, oldest first: each line is a JSON object with `ts`. A torn last line, or a line that
/// is not an object with a `ts`, is skipped, as `read_rows` skips it.
pub fn read_json_rows(dir: &Path, file: RowFile) -> Vec<Value> {
    lines(dir, file)
        .filter_map(|l| bold_proto::json::parse(&l).ok())
        .filter(|v| v.num_of("ts").is_some() && v.num_of("v") == Some(1.0))
        .collect()
}

/// `status.json`, replaced atomically.
pub fn write_status(dir: &Path, v: &Value) -> io::Result<()> {
    bold_proto::fsx::write_atomic(
        &path(dir, STATUS),
        bold_proto::json::to_string(v).as_bytes(),
        0o644,
        false,
    )
}

/// The lines of a file, one at a time (a rows file is not held in memory whole). A missing file has none. A line that is not
/// valid UTF-8 is skipped, not the end of the file.
pub fn read_lines(p: &Path) -> impl Iterator<Item = String> {
    File::open(p)
        .ok()
        .into_iter()
        .flat_map(|f| BufReader::new(f).split(b'\n').map_while(Result::ok))
        .filter_map(|l| String::from_utf8(l).ok())
}

/// The lines of a rows file, the old one first: oldest first.
pub fn lines(dir: &Path, file: RowFile) -> impl Iterator<Item = String> + '_ {
    [file.old, file.name]
        .into_iter()
        .flat_map(|n| read_lines(&path(dir, n)))
}

/// Every row in `cpu.1.jsonl` and then `cpu.jsonl`, oldest first. A torn line, or one of another version, is skipped.
pub fn read_rows(dir: &Path) -> Vec<crate::row::Row> {
    lines(dir, CPU)
        .filter_map(|l| crate::row::Row::from_line(&l))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bold-cpu-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn file_lines(d: &Path, name: &str) -> Vec<String> {
        read_lines(&path(d, name)).collect()
    }

    #[test]
    fn rows_append_and_the_file_rotates_at_the_limit_replacing_the_old_one() {
        let d = tmp("rotate");
        // A limit of 20 bytes: the first two 10-byte lines fit, the third finds the file full.
        append_row(&d, CPU, "aaaaaaaaa", 20).unwrap();
        append_row(&d, CPU, "bbbbbbbbb", 20).unwrap();
        assert_eq!(file_lines(&d, CPU.name), ["aaaaaaaaa", "bbbbbbbbb"]);
        assert!(!path(&d, CPU.old).exists());
        append_row(&d, CPU, "ccccccccc", 20).unwrap();
        assert_eq!(file_lines(&d, CPU.name), ["ccccccccc"]);
        assert_eq!(file_lines(&d, CPU.old), ["aaaaaaaaa", "bbbbbbbbb"]);
        // A second rotation replaces the old file; nothing older is kept.
        append_row(&d, CPU, "ddddddddd", 20).unwrap();
        append_row(&d, CPU, "eeeeeeeee", 20).unwrap();
        assert_eq!(file_lines(&d, CPU.name), ["eeeeeeeee"]);
        assert_eq!(file_lines(&d, CPU.old), ["ccccccccc", "ddddddddd"]);
        // Negative control: below the limit nothing is renamed.
        let e = tmp("norotate");
        append_row(&e, CPU, "xxxxxxxxx", 1 << 20).unwrap();
        append_row(&e, CPU, "yyyyyyyyy", 1 << 20).unwrap();
        assert!(!path(&e, CPU.old).exists());
        assert_eq!(file_lines(&e, CPU.name).len(), 2);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&e);
    }

    #[test]
    fn a_row_after_a_torn_line_is_a_line_of_its_own() {
        let d = tmp("torn");
        append_line(&d, CPU.name, "one").unwrap();
        fs::write(path(&d, CPU.name), "one\n{\"v\":1,").unwrap();
        append_line(&d, CPU.name, "two").unwrap();
        append_line(&d, CPU.name, "three\n").unwrap();
        assert_eq!(
            fs::read_to_string(path(&d, CPU.name)).unwrap(),
            "one\n{\"v\":1,\ntwo\nthree\n"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_file_has_no_lines_and_a_status_replaces_the_old_one() {
        let d = tmp("status");
        assert!(file_lines(&d, CPU.name).is_empty());
        write_status(
            &d,
            &bold_proto::json::obj(vec![("a", bold_proto::json::n(1))]),
        )
        .unwrap();
        write_status(
            &d,
            &bold_proto::json::obj(vec![("a", bold_proto::json::n(2))]),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(path(&d, STATUS)).unwrap(), "{\"a\":2}");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "no temp file is left");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_line_in_the_middle_of_a_file_is_skipped_by_every_reader() {
        let d = tmp("damaged");
        let row = |day: u64| {
            let mut r = crate::row::RowAcc::new(1).finish(crate::row::Meta {
                ncpu: 1,
                root: false,
                clock: crate::ledger::Clock::Eqos,
                cost: Default::default(),
                storm: Default::default(),
            });
            r.ts_ms = day * crate::rollup::DAY_MS + crate::rollup::SLOT_MS;
            r.dt_ms = crate::rollup::SLOT_MS;
            r.to_json()
        };
        let damage = |name: &str, a: &str, b: &str| {
            let mut bytes = format!("{a}\n").into_bytes();
            bytes.extend_from_slice(b"\xff\xfe torn\n");
            bytes.extend_from_slice(format!("{b}\n").as_bytes());
            fs::write(path(&d, name), bytes).unwrap();
        };
        damage(CPU.name, &row(10), &row(11));
        assert_eq!(read_rows(&d).len(), 2);
        assert_eq!(read_json_rows(&d, CPU).len(), 2);
        assert_eq!(
            crate::rollup::roll_complete_days(&d, 20 * crate::rollup::DAY_MS).unwrap(),
            2
        );
        let days = fs::read_to_string(path(&d, DAILY)).unwrap();
        let days: Vec<&str> = days.lines().collect();
        damage(DAILY, days[0], days[1]);
        assert_eq!(crate::rollup::read_days(&d).len(), 2);
        let _ = fs::remove_dir_all(&d);
    }
}
