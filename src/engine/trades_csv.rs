//! [G] Trades CSV (`_log_csv`, engine.py:2658-2684; header engine.py:102-106).
//!
//! Spec: engine-3.md §14, engine-2.md §8.1, risk-io.md §8.4 (header check rotates even an EMPTY existing
//! file; open-append-close per row; `log.exception("csv write failed")` on error); INDEX.md §4 hazard 14.
//!
//! SHADOW (`PathPlan::trades_latency_cols`): the file is `<log-dir>/trades-rs-<SYM>.csv` and the header is
//! [`CSV_HEADER`] followed by [`LATENCY_HEADER`]:
//! * `book_update_ts` = `EvalCtx.trigger.recv_ts` — wall time (same box clock as the Python log
//!   timestamps) at which the newest book frame before the decision was applied; empty if none.
//! * `decided_ts` = `EvalCtx.decided_ts` — wall time right after `_scan` returned the plan.
//!
//! Both rendered `%.6f`. LIVE writes exactly Python's 20 columns.

use super::{Direction, Engine, EvalCtx};
use crate::book::ArbPlan;
use crate::clock;
use crate::csvw::CsvField;
use crate::pyfmt::{fmt_f, fmt_g};
use crate::venue::VenueId;

/// `CSV_HEADER` (engine.py:102-106), exact order.
pub const CSV_HEADER: [&str; 20] = [
    "ts",
    "direction",
    "buy_venue",
    "sell_venue",
    "qty",
    "buy_limit",
    "sell_limit",
    "buy_notional",
    "sell_notional",
    "exp_edge_usd",
    "gross_edge_usd",
    "marginal_premium_bps",
    "midline_bps",
    "inv_add_bps",
    "ok",
    "buy_fill",
    "sell_fill",
    "buy_status",
    "sell_status",
    "fill_edge_usd",
];

/// Rust-only decision-latency columns appended in SHADOW mode.
pub const LATENCY_HEADER: [&str; 2] = ["book_update_ts", "decided_ts"];

/// One `_log_csv` call's inputs (engine.py:1343 call site).
#[derive(Debug, Clone, PartialEq)]
pub struct TradeRow {
    pub direction: Direction,
    pub buy: VenueId,
    pub sell: VenueId,
    pub plan: ArbPlan,
    pub ok: bool,
    pub bfill: f64,
    pub sfill: f64,
    pub bstatus: String,
    pub sstatus: String,
    pub fill_edge: f64,
    pub inv_bps: f64,
    pub ctx: EvalCtx,
}

impl Engine {
    /// `_log_csv(...)`: ts `%.3f` (wall clock at write), qty `%.8g`, limits `repr`, notionals `%.2f`, edges
    /// `%.4f`, bps `%.3f` (`cfg.midline_bps` AT WRITE TIME), ok int, fills `%.8g`, fill edge `%.4f`.
    pub fn log_csv(&self, row: &TradeRow) {
        let midline = self.cfg.borrow().midline_bps; // value AT WRITE TIME (engine-2 Q-16)
        let p = &row.plan;
        let mut fields: Vec<CsvField> = vec![
            CsvField::Str(fmt_f(clock::now(), 3)),
            CsvField::Str(row.direction.as_str().to_string()),
            CsvField::Str(self.v(row.buy).name().to_string()),
            CsvField::Str(self.v(row.sell).name().to_string()),
            CsvField::Str(fmt_g(p.qty, 8)),
            CsvField::F(p.buy_limit),
            CsvField::F(p.sell_limit),
            CsvField::Str(fmt_f(p.buy_notional, 2)),
            CsvField::Str(fmt_f(p.sell_notional, 2)),
            CsvField::Str(fmt_f(p.exp_edge_usd(), 4)),
            CsvField::Str(fmt_f(p.gross_edge_usd(), 4)),
            CsvField::Str(fmt_f(p.marginal_premium_bps, 3)),
            CsvField::Str(fmt_f(midline, 3)),
            CsvField::Str(fmt_f(row.inv_bps, 3)),
            CsvField::I(row.ok as i64),
            CsvField::Str(fmt_g(row.bfill, 8)),
            CsvField::Str(fmt_g(row.sfill, 8)),
            CsvField::Str(row.bstatus.clone()),
            CsvField::Str(row.sstatus.clone()),
            CsvField::Str(fmt_f(row.fill_edge, 4)),
        ];
        let mut header: Vec<&str> = CSV_HEADER.to_vec();
        if self.paths.trades_latency_cols {
            header.extend_from_slice(&LATENCY_HEADER);
            fields.push(row.ctx.trigger.map_or(CsvField::None, |t| CsvField::Str(fmt_f(t.recv_ts, 6))));
            fields.push(CsvField::Str(fmt_f(row.ctx.decided_ts, 6)));
        }
        if let Err(e) = crate::csvw::append_row_rotating(&self.paths.trades_csv, &header, &fields) {
            crate::log_exception!(crate::logfmt::names::ENGINE, e, "csv write failed");
        }
    }
}
