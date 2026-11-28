//! [H] Research telemetry CSVs (`entropy_arb/telemetry.py`): bbo / legs / blocks.
//!
//! Spec: risk-io.md §7 (files + headers, `_Csv` lazy open/rotation WITHOUT log, `_top`, `bbo` (no roll on
//! an empty side), `block` dedup per (dir, reason, int(now)), `_roll` incl. the backwards-minute quirk,
//! `legs`, `close` = roll(now+60)), §9.2 (bbo rows: exactly 9 unquoted fields); engine-3.md §15;
//! tests.md §2.8. Never decides anything.
//!
//! SHADOW: files are created in `PathPlan::telemetry_dir` (= `--log-dir`).

use crate::book::OrderBook;
use crate::csvw::{CsvField, LazyCsv};
use crate::logfmt::names;
use crate::log_warning;
use crate::recorder::py_floordiv;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// telemetry.py:28-33
pub const BBO_HEADER: [&str; 9] = ["ts", "e_bid", "e_bid_sz", "e_ask", "e_ask_sz", "h_bid", "h_bid_sz", "h_ask", "h_ask_sz"];
/// telemetry.py:28-33
pub const LEGS_HEADER: [&str; 17] = [
    "ts",
    "direction",
    "qty",
    "e_bound",
    "h_bound",
    "h_bid_at_send",
    "h_ask_at_send",
    "e_ms",
    "e_status",
    "e_filled",
    "e_avg_px",
    "h_bid_at_hedge",
    "h_ask_at_hedge",
    "h_ms",
    "h_status",
    "h_filled",
    "h_avg_px",
];
/// telemetry.py:75-77
pub const BLOCKS_HEADER: [&str; 4] = ["minute_ts", "direction", "reason", "seconds"];

/// `Telemetry(log_dir, symbol)`.
pub struct Telemetry {
    pub bbo_csv: LazyCsv,
    pub legs_csv: LazyCsv,
    pub blocks_csv: LazyCsv,
    pub minute: Option<i64>,
    /// sorted iteration = Python `sorted(_counts.items())`
    pub counts: BTreeMap<(String, String), i64>,
    pub seen: HashSet<(String, String, i64)>,
    /// `_Csv._warned` per file (bbo, legs, blocks)
    pub warned: [f64; 3],
}

/// telemetry.py `WARN_EVERY_SEC`
pub const WARN_EVERY_SEC: f64 = 3600.0;

/// `_Csv.row(values)`: append one row, never fails. A failed write closes the file, drops the row and
/// logs WARNING `[TELEMETRY] <file> not written, rows dropped: <err>` at most once per hour.
fn guarded_row(csv: &mut LazyCsv, warned: &mut f64, values: &[CsvField]) {
    if let Err(e) = csv.row(values) {
        csv.close();
        let now = crate::clock::now();
        if now - *warned >= WARN_EVERY_SEC {
            *warned = now;
            let base = csv.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            log_warning!(names::ENGINE, "[TELEMETRY] %s not written, rows dropped: %s", base, format!("{e:?}"));
        }
    }
}

impl Telemetry {
    /// Files `<dir>/bbo-<SYM>.csv`, `legs-<SYM>.csv`, `blocks-<SYM>.csv` (opened lazily).
    pub fn new(log_dir: &Path, symbol: &str) -> Self {
        Telemetry {
            bbo_csv: LazyCsv::new(log_dir.join(format!("bbo-{symbol}.csv")), BBO_HEADER.to_vec()),
            legs_csv: LazyCsv::new(log_dir.join(format!("legs-{symbol}.csv")), LEGS_HEADER.to_vec()),
            blocks_csv: LazyCsv::new(log_dir.join(format!("blocks-{symbol}.csv")), BLOCKS_HEADER.to_vec()),
            minute: None,
            counts: BTreeMap::new(),
            seen: HashSet::new(),
            warned: [0.0; 3],
        }
    }
    /// `Telemetry.top(book)` (telemetry.py:36-41, 82-84).
    pub fn top(book: &OrderBook) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        book.top4()
    }
    /// `bbo(e_book, h_book, now=None)` (telemetry.py): the row never raises, then `_roll(now)`.
    pub fn bbo(&mut self, e_book: &OrderBook, h_book: &OrderBook, now: Option<f64>) {
        let now = now.unwrap_or_else(crate::clock::now);
        let (eb, ebs, ea, eas) = Self::top(e_book);
        let (hb, hbs, ha, has) = Self::top(h_book);
        let (Some(eb), Some(ea), Some(hb), Some(ha)) = (eb, ea, hb, ha) else {
            // PY-QUIRK: risk-io §7.4 — an empty side writes nothing and does NOT roll the minute.
            return;
        };
        let row = [
            CsvField::Str(crate::pyfmt::fmt_f(now, 3)),
            CsvField::F(eb),
            CsvField::from(ebs),
            CsvField::F(ea),
            CsvField::from(eas),
            CsvField::F(hb),
            CsvField::from(hbs),
            CsvField::F(ha),
            CsvField::from(has),
        ];
        guarded_row(&mut self.bbo_csv, &mut self.warned[0], &row);
        self.roll(now);
    }
    /// `block(direction, reason, now)` (telemetry.py:95-101).
    pub fn block(&mut self, direction: &str, reason: &str, now: f64) {
        self.roll(now);
        let k = (direction.to_string(), reason.to_string(), now.trunc() as i64);
        if self.seen.contains(&k) {
            return;
        }
        self.seen.insert(k);
        *self.counts.entry((direction.to_string(), reason.to_string())).or_insert(0) += 1;
    }
    /// `legs(values)` (telemetry.py:103-104): one row as built by `_send_entropy_first`.
    pub fn legs(&mut self, values: Vec<CsvField>) {
        guarded_row(&mut self.legs_csv, &mut self.warned[1], &values);
    }
    /// `_roll(now)`: take the rows and reset BEFORE writing (a failed write can neither write a row twice
    /// nor drop the second that rolled the minute); each row goes through the never-failing writer.
    pub fn roll(&mut self, now: f64) {
        let m = py_floordiv(now, 60.0) as i64;
        let cur = *self.minute.get_or_insert(m);
        if m == cur {
            return;
        }
        // PY-QUIRK: risk-io §7.5 — a stale `now` moves the minute BACKWARDS (duplicate rows possible).
        let rows: Vec<[CsvField; 4]> = self
            .counts
            .iter()
            .map(|((d, r), n)| [CsvField::I(cur * 60), CsvField::Str(d.clone()), CsvField::Str(r.clone()), CsvField::I(*n)])
            .collect();
        self.counts.clear();
        self.seen.clear();
        self.minute = Some(m);
        for row in &rows {
            guarded_row(&mut self.blocks_csv, &mut self.warned[2], row);
        }
    }
    /// `close()` (telemetry.py:118-121): `_roll(time.time() + 60)`, then close the three files.
    pub fn close(&mut self) {
        self.roll(crate::clock::now() + 60.0);
        self.bbo_csv.close();
        self.legs_csv.close();
        self.blocks_csv.close();
    }
}
