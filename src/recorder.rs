//! [H] One-minute order-book recorder (`entropy_arb/recorder.py`).
//!
//! Spec: risk-io.md §6 (header, per-sample math in exact accumulation order — no Kahan/Welford, row
//! formatting `%.10g` / `%.3f` / int minute_ts, lazy open + `.old` rotation WITH a WARNING, rollover BEFORE
//! the freshness check, close/run), §9.1 consumers (minute_ts must be an integer string); tests.md §2.7.
//! Logger `recorder`. Task name `recorder`, stopped by `stop` (not `feed_stop`).
//!
//! SHADOW: writes `PathPlan::recorder_csv` (= `<log-dir>/minutes-L-<SYM>.csv`), never the live file.

use crate::book::SharedBook;
use crate::csvw::{CsvField, LazyCsv};
use crate::logfmt::names;
use crate::pyfmt::{fmt_f, fmt_g};
use crate::sync::Event;
use crate::{log_exception, log_info};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

/// recorder.py:40-45, exact.
pub const HEADER: [&str; 17] = [
    "minute_ts",
    "time_utc",
    "entropy_bid",
    "entropy_ask",
    "hedge_bid",
    "hedge_ask",
    "premium_open_bps",
    "premium_high_bps",
    "premium_low_bps",
    "premium_close_bps",
    "premium_mean_bps",
    "premium_std_bps",
    "sell_edge_mean_bps",
    "sell_edge_max_bps",
    "buy_edge_mean_bps",
    "buy_edge_max_bps",
    "samples",
];

/// Python `a // b` for floats (CPython `float_floor_div` via `float_divmod`), exact.
pub fn py_floordiv(vx: f64, wx: f64) -> f64 {
    let mut m = vx % wx; // C fmod
    let mut div = (vx - m) / wx;
    if m != 0.0 {
        if (wx < 0.0) != (m < 0.0) {
            m += wx;
            div -= 1.0;
        }
    } else {
        m = 0.0_f64.copysign(wx);
    }
    let _ = m;
    if div != 0.0 {
        let mut fl = div.floor();
        if div - fl > 0.5 {
            fl += 1.0;
        }
        fl
    } else {
        0.0_f64.copysign(vx / wx)
    }
}

/// Python `max(a, b)` (first argument kept unless `b > a`).
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python `min(a, b)` (first argument kept unless `b < a`).
fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// `_MinuteAgg` (recorder.py:48-98).
#[derive(Debug, Clone, PartialEq)]
pub struct MinuteAgg {
    pub minute: i64,
    pub n: u64,
    pub p_open: f64,
    pub p_high: f64,
    pub p_low: f64,
    pub p_close: f64,
    pub p_sum: f64,
    pub p_sumsq: f64,
    pub s_sum: f64,
    /// starts at -inf
    pub s_max: f64,
    pub b_sum: f64,
    pub b_max: f64,
    pub e_bid: f64,
    pub e_ask: f64,
    pub h_bid: f64,
    pub h_ask: f64,
}

impl MinuteAgg {
    pub fn new(minute: i64) -> Self {
        MinuteAgg {
            minute,
            n: 0,
            p_open: 0.0,
            p_high: 0.0,
            p_low: 0.0,
            p_close: 0.0,
            p_sum: 0.0,
            p_sumsq: 0.0,
            s_sum: 0.0,
            s_max: f64::NEG_INFINITY,
            b_sum: 0.0,
            b_max: f64::NEG_INFINITY,
            e_bid: 0.0,
            e_ask: 0.0,
            h_bid: 0.0,
            h_ask: 0.0,
        }
    }
    /// `add(e_bid, e_ask, h_bid, h_ask)` (recorder.py:64-82). Plain f64 accumulation in Python's order.
    /// A zero divisor leaves the aggregate untouched (Python raises before any mutation); use
    /// [`MinuteAgg::try_add`] to see the error.
    pub fn add(&mut self, e_bid: f64, e_ask: f64, h_bid: f64, h_ask: f64) {
        let _ = self.try_add(e_bid, e_ask, h_bid, h_ask);
    }
    /// `add` with Python's `ZeroDivisionError('float division by zero')` (recorder.py:67-69: `e_mid / h_mid`,
    /// `e_bid / h_ask`, `h_bid / e_ask`; `-0.0` divides by zero too). Nothing is mutated on error.
    pub fn try_add(&mut self, e_bid: f64, e_ask: f64, h_bid: f64, h_ask: f64) -> Result<(), &'static str> {
        let e_mid = (e_bid + e_ask) / 2.0;
        let h_mid = (h_bid + h_ask) / 2.0;
        if h_mid == 0.0 || h_ask == 0.0 || e_ask == 0.0 {
            return Err("ZeroDivisionError: float division by zero");
        }
        let prem = (e_mid / h_mid - 1.0) * 1e4;
        let sell_edge = (e_bid / h_ask - 1.0) * 1e4;
        let buy_edge = (h_bid / e_ask - 1.0) * 1e4;
        if self.n == 0 {
            self.p_open = prem;
            self.p_high = prem;
            self.p_low = prem;
        }
        self.n += 1;
        self.p_high = py_max(self.p_high, prem);
        self.p_low = py_min(self.p_low, prem);
        self.p_close = prem;
        self.p_sum += prem;
        self.p_sumsq += prem * prem;
        self.s_sum += sell_edge;
        self.s_max = py_max(self.s_max, sell_edge);
        self.b_sum += buy_edge;
        self.b_max = py_max(self.b_max, buy_edge);
        self.e_bid = e_bid;
        self.e_ask = e_ask;
        self.h_bid = h_bid;
        self.h_ask = h_ask;
        Ok(())
    }
    /// `row()` (recorder.py:84-98) as CSV fields.
    pub fn row(&self) -> Vec<CsvField> {
        let n = self.n as f64;
        let mean = self.p_sum / n;
        // PY-QUIRK: risk-io §6.3 — population variance from sums (cancellation-prone), floored at 0.
        let var = py_max(self.p_sumsq / n - mean * mean, 0.0);
        let ts = self.minute * 60;
        vec![
            CsvField::I(ts),
            CsvField::Str(crate::clock::utc_iso_seconds(ts)),
            CsvField::Str(fmt_g(self.e_bid, 10)),
            CsvField::Str(fmt_g(self.e_ask, 10)),
            CsvField::Str(fmt_g(self.h_bid, 10)),
            CsvField::Str(fmt_g(self.h_ask, 10)),
            CsvField::Str(fmt_f(self.p_open, 3)),
            CsvField::Str(fmt_f(self.p_high, 3)),
            CsvField::Str(fmt_f(self.p_low, 3)),
            CsvField::Str(fmt_f(self.p_close, 3)),
            CsvField::Str(fmt_f(mean, 3)),
            CsvField::Str(fmt_f(var.sqrt(), 3)),
            CsvField::Str(fmt_f(self.s_sum / n, 3)),
            CsvField::Str(fmt_f(self.s_max, 3)),
            CsvField::Str(fmt_f(self.b_sum / n, 3)),
            CsvField::Str(fmt_f(self.b_max, 3)),
            CsvField::I(self.n as i64),
        ]
    }
}

/// `MinuteRecorder(path, entropy_book, hedge_book, staleness_sec, interval_sec=1.0)`.
pub struct MinuteRecorder {
    pub path: PathBuf,
    pub entropy_book: SharedBook,
    pub hedge_book: SharedBook,
    pub staleness_sec: f64,
    pub interval_sec: f64,
    /// `rows_written`, shared with the engine's status line
    pub rows_written: Rc<Cell<u64>>,
    pub agg: Option<MinuteAgg>,
    pub csv: LazyCsv,
}

impl MinuteRecorder {
    pub fn new(path: PathBuf, entropy_book: SharedBook, hedge_book: SharedBook, staleness_sec: f64) -> Self {
        let csv = LazyCsv::new(path.clone(), HEADER.to_vec()).with_rotation_log(names::RECORDER);
        MinuteRecorder {
            path,
            entropy_book,
            hedge_book,
            staleness_sec,
            interval_sec: 1.0,
            rows_written: Rc::new(Cell::new(0)),
            agg: None,
            csv,
        }
    }

    fn path_str(&self) -> String {
        self.path.display().to_string()
    }

    /// `_flush_agg` with Python's exception propagation (the aggregate is kept when the write fails).
    fn try_flush_agg(&mut self) -> std::io::Result<()> {
        let row = match &self.agg {
            Some(a) if a.n > 0 => a.row(),
            _ => {
                self.agg = None;
                return Ok(());
            }
        };
        let was_open = self.csv.is_open();
        // `_open()` (lazy): mkdir -p, `.old` rotation with a WARNING (LazyCsv), header if new.
        self.csv.row(&row)?;
        if !was_open {
            // Python logs this at the end of `_open()`, i.e. before the first row; the file content is
            // the same and nothing else can log in between (one synchronous call).
            log_info!(names::RECORDER, "recording 1-minute orderbook data -> %s", self.path_str());
        }
        self.rows_written.set(self.rows_written.get() + 1);
        self.agg = None;
        Ok(())
    }

    /// `sample()` with Python's exception propagation.
    fn try_sample(&mut self, now: Option<f64>) -> std::io::Result<()> {
        let now = now.unwrap_or_else(crate::clock::now);
        let minute = py_floordiv(now, 60.0) as i64;
        // PY-QUIRK: risk-io §6.4 — rollover is checked BEFORE the freshness check.
        if self.agg.as_ref().is_some_and(|a| a.minute != minute) {
            self.try_flush_agg()?;
        }
        let quad = {
            let e = self.entropy_book.borrow();
            let h = self.hedge_book.borrow();
            if !(e.is_fresh(self.staleness_sec) && h.is_fresh(self.staleness_sec)) {
                return Ok(());
            }
            (e.best_bid(), e.best_ask(), h.best_bid(), h.best_ask())
        };
        let (Some(e_bid), Some(e_ask), Some(h_bid), Some(h_ask)) = quad else {
            return Ok(());
        };
        // recorder.py:157-159: the aggregate is created first; a ZeroDivisionError in `add` propagates out
        // of `sample` (logged by `run`) and leaves it at n == 0 (never written).
        self.agg
            .get_or_insert_with(|| MinuteAgg::new(minute))
            .try_add(e_bid, e_ask, h_bid, h_ask)
            .map_err(std::io::Error::other)
    }

    /// `_flush_agg()` (recorder.py:133-142); INFO `recording 1-minute orderbook data -> %s` on first open.
    /// A write error is logged like the `run` loop's `log.exception("recorder sample failed")`.
    pub fn flush_agg(&mut self) {
        if let Err(e) = self.try_flush_agg() {
            log_exception!(names::RECORDER, e, "recorder sample failed");
        }
    }
    /// `sample(now=None)` (recorder.py:144-159). Errors are logged as `run` does
    /// (`log.exception("recorder sample failed")`).
    pub fn sample(&mut self, now: Option<f64>) {
        if let Err(e) = self.try_sample(now) {
            log_exception!(names::RECORDER, e, "recorder sample failed");
        }
    }
    /// `close()` (recorder.py:161-166): flush the partial minute, then close the file.
    pub fn close(&mut self) {
        if let Err(e) = self.try_flush_agg() {
            // Python: the exception escapes `close()` (inside run's `finally`, the task dies with it).
            log_exception!(names::RECORDER, e, "recorder sample failed");
        }
        self.csv.close();
    }
    /// `run(stop)` (recorder.py:168-182): sample, `log.exception("recorder sample failed")`, wait 1 s on
    /// `stop`; finally close + INFO `recorder stopped — %d minute row(s) written to %s`.
    pub async fn run(mut self, stop: Rc<Event>) {
        // A Drop guard plays the role of Python's `finally` when the task is aborted at shutdown.
        struct Finally(Option<MinuteRecorder>);
        impl Drop for Finally {
            fn drop(&mut self) {
                if let Some(mut r) = self.0.take() {
                    r.close();
                    log_info!(
                        names::RECORDER,
                        "recorder stopped — %d minute row(s) written to %s",
                        r.rows_written.get(),
                        r.path_str()
                    );
                }
            }
        }
        let interval = self.interval_sec;
        let mut guard = Finally(None);
        while !stop.is_set() {
            self.sample(None);
            // `await wait_for(stop.wait(), timeout=interval_sec)`: 1 s AFTER the sample (drifting cadence)
            guard.0 = Some(self);
            let _ = stop.wait_timeout(interval).await;
            match guard.0.take() {
                Some(r) => self = r,
                None => return,
            }
        }
        guard.0 = Some(self);
        drop(guard);
    }
}
