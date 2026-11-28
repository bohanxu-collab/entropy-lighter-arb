//! [F] No-loss lot book, slippage bounds, `_no_loss_cap`, entry prices, `_lots_init`.
//!
//! Spec: engine-2.md §6 (data model, persistence, every function, TP callers 6.4, `_entry_px` 6.5,
//! `_lots_init` 6.6), §11 Q-5..Q-9, Q-13; engine-1.md §7.10 G23/TP; tests.md §2.6.6. Python:
//! engine.py:933-1168.
//!
//! Persistence: `_lots_save` writes `PathPlan::lots_write` atomically (`.tmp` + rename) as Python
//! `json.dump({"side": int, "lots": [[qty, prem, h_px|null] | [qty, prem], ...], "ts": float})`.
//! `_lots_init` reads `PathPlan::lots_read` (SHADOW: the live bot's file, read-only). `_lots_take` sorts
//! IN PLACE with CPython's list.sort (`midline::py_sort_order`, stable; the file order reflects the last
//! sort).
//! The SHADOW mirror (`shadow.rs`) reuses [`parse_lots_json`] to adopt the live lots.

use super::execute::{py_max, py_min};
use super::{Direction, Engine, Lot, LotH};
use crate::book::ArbPlan;
use crate::csvw::{json_dumps, write_atomic, PyJson};
use crate::logfmt::names::ENGINE;
use crate::pyfmt::{floor_step, py_float_parse, py_int_parse, truthy, PyArg};
use crate::venue::VenueId;
use crate::{log_info, log_warning};
use serde_json::Value;
use std::cmp::Ordering;

/// Contents of a lots file as `_lots_init` reads it (engine.py:1131-1135): each lot becomes
/// `[float(l[0]), float(l[1])] + ([float(l[2])] if len(l) > 2 and l[2] else [])` — a `null`/0 hedge price
/// is DROPPED (the lot becomes legacy).
#[derive(Debug, Clone, PartialEq)]
pub struct LotsFile {
    /// `int(d.get("side", 0))`
    pub side: i64,
    pub lots: Vec<Lot>,
}

/// Python type name for TypeError texts.
fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python truthiness of a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `float(x)` of a JSON value (errors are `repr(exception)` texts).
fn py_float(v: &Value) -> Result<f64, String> {
    match v {
        Value::Number(n) => n.as_f64().ok_or_else(|| "OverflowError('int too large to convert to float')".to_string()),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => py_float_parse(s).ok_or_else(|| format!("ValueError(\"could not convert string to float: {}\")", crate::pyfmt::repr_str(s))),
        other => Err(format!(
            "TypeError(\"float() argument must be a string or a real number, not '{}'\")",
            py_type(other)
        )),
    }
}

/// Python `int(x)` of a JSON value.
fn py_int(v: &Value) -> Result<i64, String> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64() {
                if f.is_nan() {
                    Err("ValueError('cannot convert float NaN to integer')".to_string())
                } else if f.is_infinite() {
                    Err("OverflowError('cannot convert float infinity to integer')".to_string())
                } else {
                    Ok(f.trunc() as i64)
                }
            } else {
                Err("OverflowError('int too large')".to_string())
            }
        }
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => py_int_parse(s).ok_or_else(|| format!("ValueError(\"invalid literal for int() with base 10: {}\")", crate::pyfmt::repr_str(s))),
        other => Err(format!(
            "TypeError(\"int() argument must be a string, a bytes-like object or a real number, not '{}'\")",
            py_type(other)
        )),
    }
}

/// Quote the bare `NaN`, `Infinity` and `-Infinity` tokens Python's `json` module reads and writes for
/// non-finite floats (outside string literals only), so serde_json can parse the document.
fn py_json_constants(text: &str) -> std::borrow::Cow<'_, str> {
    if !(text.contains("NaN") || text.contains("Infinity")) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut in_str = false;
    let mut esc = false;
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        if !in_str {
            if let Some(t) = ["-Infinity", "Infinity", "NaN"].into_iter().find(|t| rest.starts_with(t)) {
                out.push('"');
                out.push_str(t);
                out.push('"');
                rest = &rest[t.len()..];
                continue;
            }
            if ch == '"' {
                in_str = true;
            }
        } else if esc {
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '"' {
            in_str = false;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    std::borrow::Cow::Owned(out)
}

/// Parse a lots JSON document with `_lots_init`'s conversions. `Err` = Python raised (bad JSON / types)
/// -> WARNING `[LOTS] %s unreadable: %r` (the `Err` text is the `%r` of the exception).
pub fn parse_lots_json(text: &str) -> Result<LotsFile, String> {
    // Python's json accepts the NaN / Infinity / -Infinity literals (serde_json does not): they become
    // strings here, which every later conversion treats like the float (`float("NaN")`, truthiness).
    // Exception texts approximate CPython's (cosmetic, DESIGN §13).
    let text = py_json_constants(text);
    let d: Value = serde_json::from_str(&text).map_err(|e| format!("JSONDecodeError({})", crate::pyfmt::repr_str(&e.to_string())))?;
    let obj = match &d {
        Value::Object(o) => o,
        other => return Err(format!("AttributeError(\"'{}' object has no attribute 'get'\")", py_type(other))),
    };
    let mut lots = Vec::new();
    // `d.get("lots") or []`
    if let Some(lv) = obj.get("lots").filter(|v| py_truthy(v)) {
        let arr = match lv {
            Value::Array(a) => a,
            other => return Err(format!("TypeError(\"'{}' object is not iterable\")", py_type(other))),
        };
        for l in arr {
            let la = match l {
                Value::Array(a) => a,
                other => return Err(format!("TypeError(\"object of type '{}' has no len()\")", py_type(other))),
            };
            let get = |i: usize| -> Result<&Value, String> { la.get(i).ok_or_else(|| "IndexError('list index out of range')".to_string()) };
            let qty = py_float(get(0)?)?;
            let prem = py_float(get(1)?)?;
            let h = if la.len() > 2 && py_truthy(&la[2]) { LotH::Px(py_float(&la[2])?) } else { LotH::Absent };
            lots.push(Lot { qty, prem, h });
        }
    }
    let side = match obj.get("side") {
        None => 0,
        Some(v) => py_int(v)?,
    };
    Ok(LotsFile { side, lots })
}

/// Render `{"side": side, "lots": [...], "ts": ts}` exactly like `json.dump` (see module docs).
pub fn lots_json(side: i64, lots: &[Lot], ts: f64) -> String {
    let lv: Vec<PyJson> = lots
        .iter()
        .map(|l| {
            let mut f = vec![PyJson::Float(l.qty), PyJson::Float(l.prem)];
            match l.h {
                LotH::Absent => {}
                LotH::Null => f.push(PyJson::Null),
                LotH::Px(p) => f.push(PyJson::Float(p)),
            }
            PyJson::List(f)
        })
        .collect();
    json_dumps(&PyJson::Obj(vec![
        ("side".to_string(), PyJson::Int(side)),
        ("lots".to_string(), PyJson::List(lv)),
        ("ts".to_string(), PyJson::Float(ts)),
    ]))
}

/// Python `repr()` of an OSError-like failure (cosmetic, DESIGN §13).
fn io_repr(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("OSError({}, {})", code, crate::pyfmt::repr_str(&e.to_string())),
        None => format!("OSError({})", crate::pyfmt::repr_str(&e.to_string())),
    }
}

/// `key` comparison for Python's `min(key=...)`: `<` only (NaN and -0.0/0.0 equal).
fn key_cmp(a: f64, b: f64) -> Ordering {
    if a < b {
        Ordering::Less
    } else if b < a {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

impl Engine {
    /// `_lots_save()` (engine.py:937-947); failure -> WARNING `lots save failed: %r`, never raises.
    pub fn lots_save(&self) {
        let text = {
            let st = self.st.borrow();
            lots_json(st.lots_side, &st.lots, crate::clock::now())
        };
        if let Err(e) = write_atomic(&self.paths.lots_write, &text) {
            log_warning!(ENGINE, "lots save failed: %r", PyArg::Repr(io_repr(&e)));
        }
    }

    /// `_lots_total()` (engine.py:949-950).
    pub fn lots_total(&self) -> f64 {
        Self::sum_qty(&self.st.borrow().lots)
    }

    /// `sum(l[0] for l in lots)` (starts at int 0): CPython 3.12 compensated float `sum` (`py_sum`).
    fn sum_qty(lots: &[Lot]) -> f64 {
        crate::pyfmt::py_sum(lots.iter().map(|l| l.qty))
    }

    /// `_lot_profit_bps(entry, exit_, h_entry, h_now)` (engine.py:952-965): uses the GLOBAL `_lots_side`.
    pub fn lot_profit_bps(&self, entry: f64, exit: f64, h_entry: Option<f64>, h_now: Option<f64>) -> f64 {
        let fees = 2.0 * (self.entropy().fee_bps() + self.hedge().fee_bps());
        let mut entry = entry;
        if let (Some(he), Some(hn)) = (truthy(h_entry), truthy(h_now)) {
            entry = entry * he / hn;
        }
        let side = self.st.borrow().lots_side as f64;
        side * (exit - entry) - fees
    }

    /// `_lot_rank(l, h_ref)` (engine.py:967-976).
    pub fn lot_rank(&self, lot: &Lot, h_ref: Option<f64>) -> f64 {
        let h1 = match lot.h.truthy() {
            Some(h) => h,
            None => truthy(h_ref).or_else(|| truthy(self.hedge().book().borrow().mid())).unwrap_or(1.0),
        };
        let side = self.st.borrow().lots_side as f64;
        side * lot.prem * h1
    }

    /// `_lots_take(qty, h_ref)` (engine.py:978-990): stable in-place sort, take best first, no save.
    pub fn lots_take(&self, qty: f64, h_ref: Option<f64>) {
        // keys computed once per element (Python `key=`), then CPython's own list.sort (stable timsort,
        // `<` only): identical order to Python even with a NaN rank, and no std-sort panic
        let lots = std::mem::take(&mut self.st.borrow_mut().lots);
        let keys: Vec<f64> = lots.iter().map(|l| self.lot_rank(l, h_ref)).collect();
        let mut lots: Vec<Lot> = super::midline::py_sort_order(&keys).into_iter().map(|i| lots[i]).collect();
        let mut left = qty;
        while left > 1e-12 && !lots.is_empty() {
            let l = lots[0];
            let q = l.qty;
            if q <= left + 1e-12 {
                lots.remove(0);
                left -= q;
            } else {
                // `[q - left] + list(l[1:])`: the remaining fields (incl. a legacy 2-field shape) are kept
                lots[0] = Lot { qty: q - left, ..l };
                left = 0.0;
            }
        }
        self.st.borrow_mut().lots = lots;
    }

    /// `_lots_fill(sign, qty, prem, pre_pos, h_px)` (engine.py:992-1007), then save.
    pub fn lots_fill(&self, sign: i64, qty: f64, prem: f64, pre_pos: f64, h_px: Option<f64>) {
        let side_pre = i64::from(pre_pos > 0.0) - i64::from(pre_pos < 0.0);
        let h = h_px.map_or(LotH::Null, LotH::Px);
        if side_pre == 0 || side_pre == sign {
            // opens / adds
            let mut st = self.st.borrow_mut();
            if st.lots_side != sign {
                st.lots = Vec::new();
                st.lots_side = sign;
            }
            st.lots.push(Lot { qty, prem, h });
        } else {
            // PY-QUIRK: engine-2 §11 Q-8 — side_pre from the raw position (dust counts as reducing).
            let have = self.lots_total();
            let take = if have < qty { have } else { qty };
            self.lots_take(take, h_px);
            let rest = qty - take;
            let step = self.st.borrow().step;
            if rest > step / 2.0 {
                let mut st = self.st.borrow_mut();
                st.lots = vec![Lot { qty: rest, prem, h }];
                st.lots_side = sign;
            }
        }
        self.lots_save();
    }

    /// `_lots_sync()` (engine.py:1009-1044): may trim, add a lot at the EXECUTABLE premium (INFO `[LOTS] +%.6g
    /// at the executable premium %+.2f bps (position changed outside a matched fill)`), and save.
    pub fn lots_sync(&self) {
        let (hold, pos, min_base, step) = {
            let st = self.st.borrow();
            (st.lots_hold, st.v[VenueId::Entropy.idx()].position, st.min_base, st.step)
        };
        if hold {
            return; // a close gap is being completed or reverted
        }
        // only while the pair is hedged: an unhedged Entropy leg is still being repaired (live 11-02 fix)
        let net = {
            let st = self.st.borrow();
            crate::pyfmt::py_sum([st.v[VenueId::Entropy.idx()].position, st.v[VenueId::Hedge.idx()].position])
        };
        if net.abs() > self.net_tol() {
            return; // a one-leg is open: the hedger reverts or completes it first
        }
        let tol = if step > min_base { step } else { min_base }; // max(_min_base, _step)
        if pos.abs() < tol {
            let had = !self.st.borrow().lots.is_empty();
            if had {
                {
                    let mut st = self.st.borrow_mut();
                    st.lots = Vec::new();
                    st.lots_side = 0;
                }
                self.lots_save();
            }
            // PY-QUIRK: engine-2 §11 Q-13 — with empty lots the old side is kept.
            return;
        }
        let side: i64 = if pos > 0.0 { 1 } else { -1 };
        let mut changed = false;
        {
            let mut st = self.st.borrow_mut();
            if side != st.lots_side {
                st.lots = Vec::new();
                st.lots_side = side;
                changed = true;
            }
        }
        let tot = self.lots_total();
        if tot > pos.abs() + tol {
            self.lots_take(tot - pos.abs(), None);
            changed = true;
        } else if tot < pos.abs() - tol {
            let (e_px, h_px) = {
                let eb = self.entropy().book();
                let hb = self.hedge().book();
                let (eb, hb) = (eb.borrow(), hb.borrow());
                if side > 0 {
                    (eb.best_ask(), hb.best_bid())
                } else {
                    (eb.best_bid(), hb.best_ask())
                }
            };
            if let (Some(e_px), Some(h_px)) = (truthy(e_px), truthy(h_px)) {
                let prem = (e_px / h_px - 1.0) * 1e4;
                self.st.borrow_mut().lots.push(Lot { qty: pos.abs() - tot, prem, h: LotH::Px(h_px) });
                log_info!(
                    ENGINE,
                    "[LOTS] +%.6g at the executable premium %+.2f bps (position changed outside a matched fill)",
                    pos.abs() - tot,
                    prem
                );
                changed = true;
            }
        }
        if changed {
            self.lots_save();
        }
    }

    /// `_lots_allowed(exit_prem, h_now, need)` (engine.py:1046-1051): sum over ALL eligible lots;
    /// `need` defaults to `exit_min_edge_bps`.
    pub fn lots_allowed(&self, exit_prem: f64, h_now: Option<f64>, need: Option<f64>) -> f64 {
        let need = need.unwrap_or_else(|| self.cfg.borrow().exit_min_edge_bps);
        let lots = self.st.borrow().lots.clone();
        // `sum(l[0] for l in lots if ...)`: the generator evaluates `_lot_profit_bps` per lot in file
        // order; the sum itself is CPython 3.12's compensated float sum.
        let mut qtys = Vec::with_capacity(lots.len());
        for l in &lots {
            if self.lot_profit_bps(l.prem, exit_prem, l.h.get(), h_now) >= need - 1e-9 {
                qtys.push(l.qty);
            }
        }
        crate::pyfmt::py_sum(qtys)
    }

    /// `_lots_closed_by(qty, h_now)` (Python engine.py:1038-1048): copies of the lots a reducing slice of `qty`
    /// closes, best first at hedge price `h_ref` (None: the hedge mid), in the order `lots_take` removes them.
    pub fn lots_closed_by(&self, qty: f64, h_ref: Option<f64>) -> Vec<Lot> {
        let lots = self.st.borrow().lots.clone();
        let keys: Vec<f64> = lots.iter().map(|l| self.lot_rank(l, h_ref)).collect();
        let mut out = Vec::new();
        let mut left = qty;
        for i in super::midline::py_sort_order(&keys) {
            if left <= 1e-12 {
                break;
            }
            let l = lots[i];
            let q = if left < l.qty { left } else { l.qty };
            out.push(Lot { qty: q, ..l });
            left -= q;
        }
        out
    }

    /// `_close_ok(lots, e_px, h_px, need)` (Python engine.py:1054-1063): every lot closes at >= `need` (default
    /// exit_min_edge_bps) if the Entropy leg fills at `e_px` and the hedge leg at `h_px`.
    pub fn close_ok(&self, lots: &[Lot], e_px: f64, h_px: f64, need: Option<f64>) -> bool {
        if lots.is_empty() || e_px <= 0.0 || h_px <= 0.0 {
            return false;
        }
        let exit_prem = (e_px / h_px - 1.0) * 1e4;
        let need = need.unwrap_or_else(|| self.cfg.borrow().exit_min_edge_bps);
        lots.iter().all(|l| self.lot_profit_bps(l.prem, exit_prem, l.h.get(), Some(h_px)) >= need - 1e-9)
    }

    /// `_reduce_bounds(buy, sell, plan, need)` (Python engine.py:1065-1104): order bounds for a no-loss close —
    /// each leg's normal slippage allowance scaled down (bisection, 30 steps) just enough that fills at BOTH
    /// bounds still close every lot the slice takes at >= `need` (default exit_min_edge_bps; a take-profit
    /// slice: max(exit_min_edge_bps, take_profit_bps)). Wide lots keep the normal bounds. None when even the
    /// plan prices do not pass.
    pub fn reduce_bounds(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, need: Option<f64>) -> Option<(f64, f64)> {
        let ent_buy = buy == VenueId::Entropy;
        let lots = self.lots_closed_by(plan.qty, Some(if ent_buy { plan.sell_limit } else { plan.buy_limit }));
        let ok = |k: f64| {
            let (bb, sb) = self.scaled_bounds(buy, sell, plan, k);
            if ent_buy {
                self.close_ok(&lots, bb, sb, need)
            } else {
                self.close_ok(&lots, sb, bb, need)
            }
        };
        if !ok(0.0) {
            return None;
        }
        if ok(1.0) {
            return Some(self.scaled_bounds(buy, sell, plan, 1.0));
        }
        let (mut lo, mut hi) = (0.0, 1.0);
        for _ in 0..30 {
            let mid = (lo + hi) / 2.0;
            if ok(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(self.scaled_bounds(buy, sell, plan, lo))
    }

    /// `_close_limit(lag_v, lag_is_buy, other_px, qty, ref_px, cap_px)` (Python engine.py:1106-1140): the loosest
    /// price for the lagging leg of a closing slice whose other leg filled at `other_px`, searched from
    /// `ref_px` up to 5% (or `cap_px`) in the adverse direction; rounded inward. None when `ref_px` itself is
    /// a loss. Judged at exit_min_edge_bps, a take-profit slice too.
    pub fn close_limit(&self, lag: VenueId, lag_is_buy: bool, other_px: f64, qty: f64, ref_px: f64, cap_px: Option<f64>) -> Option<f64> {
        let lots = self.lots_closed_by(qty, None);
        let ok = |px: f64| if lag == VenueId::Entropy { self.close_ok(&lots, px, other_px, None) } else { self.close_ok(&lots, other_px, px, None) };
        if !ok(ref_px) {
            return None;
        }
        let mut far = ref_px * if lag_is_buy { 1.05 } else { 0.95 };
        if let Some(cap) = cap_px {
            far = if lag_is_buy { py_min(far, cap) } else { py_max(far, cap) };
        }
        let mut good = ref_px;
        if ok(far) {
            good = far;
        } else {
            let mut bad = far;
            for _ in 0..40 {
                let mid = (good + bad) / 2.0;
                if ok(mid) {
                    good = mid;
                } else {
                    bad = mid;
                }
            }
        }
        // a buy limit rounds down, a sell limit up: rounding only tightens
        Some(self.v(lag).px_round(good, !lag_is_buy))
    }

    /// The legs' plan limits with `k` times the per-leg slippage allowances (Entropy leg
    /// `leg_slippage_bps`, hedge leg `hedge_leg_slippage_bps`), rounded INWARD (buy down, sell up) with the
    /// venue's `px_round`: `bounds(k)` of `_reduce_bounds`; k = 1 is `_leg_bounds`.
    fn scaled_bounds(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, k: f64) -> (f64, f64) {
        let (leg_slip, hedge_leg_slip) = {
            let cfg = self.cfg.borrow();
            (cfg.leg_slippage_bps, cfg.hedge_leg_slippage_bps)
        };
        let slip = leg_slip / 1e4;
        let h_slip = if hedge_leg_slip >= 0.0 { hedge_leg_slip / 1e4 } else { slip };
        let b_slip = if buy == VenueId::Entropy { slip } else { h_slip };
        let s_slip = if sell == VenueId::Entropy { slip } else { h_slip };
        (
            self.v(buy).px_round(plan.buy_limit * (1.0 + b_slip * k), false),
            self.v(sell).px_round(plan.sell_limit * (1.0 - s_slip * k), true),
        )
    }

    /// `_leg_bounds(buy, sell, plan)` (Python engine.py:1142-1154): the worst prices the two legs may fill at
    /// (plan limits plus the full per-leg slippage allowances).
    pub fn leg_bounds(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan) -> (f64, f64) {
        self.scaled_bounds(buy, sell, plan, 1.0)
    }

    /// `_no_loss_cap(buy, sell, plan, dkey, need)` (Python engine.py:1156-1192): runs `_lots_sync` first; shrinks
    /// via `replace(plan, qty=allowed, notionals=allowed*limits)`. Decided at the PLAN prices: the orders are
    /// sent with `reduce_bounds` / `close_limit`, which cannot fill at a loss (judging at the full slippage
    /// bounds blocked most closes). `need`: exit_min_edge_bps; a take-profit slice
    /// (`tp`) picks lots at max(exit_min_edge_bps, take_profit_bps) + take_profit_margin_bps. A non-tp block
    /// skiplogs `%s blocked by no-loss rule: exit %+.1f bps at plan, best lot entry %+.1f bps, need %+.1f (%d lots)`.
    pub fn no_loss_cap(&self, buy: VenueId, _sell: VenueId, plan: ArbPlan, dkey: Direction, tp: bool) -> Option<ArbPlan> {
        // PY-QUIRK: engine-2 §11 Q-9 — side effect inside the decision path (may add/trim lots and save).
        self.lots_sync();
        let need = if tp { self.tp_close_need() + self.cfg.borrow().take_profit_margin_bps } else { self.cfg.borrow().exit_min_edge_bps };
        let ent_buy = buy == VenueId::Entropy;
        let e_px = if ent_buy { plan.buy_limit } else { plan.sell_limit };
        let h_px = if ent_buy { plan.sell_limit } else { plan.buy_limit };
        let exit_prem = (e_px / h_px - 1.0) * 1e4;
        let (step, min_base, min_notional) = {
            let st = self.st.borrow();
            (st.step, st.min_base, st.min_notional)
        };
        let allowed = floor_step(self.lots_allowed(exit_prem, Some(h_px), Some(need)), step);
        if allowed < min_base || allowed * plan.buy_limit < min_notional {
            let lots = self.st.borrow().lots.clone();
            // DEVIATION: the take-profit candidate is judged on every scan (a plan at any premium, the older
            // structure), so its blocks are not logged
            if !lots.is_empty() && !tp {
                // `_lots_best_first(h_px)[0]`: the first minimal element
                let mut best = lots[0];
                let mut best_key = self.lot_rank(&lots[0], Some(h_px));
                for l in &lots[1..] {
                    let k = self.lot_rank(l, Some(h_px));
                    if key_cmp(k, best_key) == Ordering::Less {
                        best = *l;
                        best_key = k;
                    }
                }
                // `_lot_entry_now(l, h_px)`: the entry premium re-based to the hedge price
                let entry_now = match (best.h.truthy(), truthy(Some(h_px))) {
                    (Some(h), Some(hn)) => best.prem * h / hn,
                    _ => best.prem,
                };
                self.skiplog(
                    "%s blocked by no-loss rule: exit %+.1f bps at plan, best lot entry %+.1f bps, need %+.1f (%d lots)",
                    &[PyArg::from(dkey.as_str()), PyArg::F(exit_prem), PyArg::F(entry_now), PyArg::F(need), PyArg::from(lots.len())],
                );
            }
            return None;
        }
        if plan.qty > allowed + 1e-12 {
            // PY-QUIRK: engine-2 §11 Q-6 — notionals re-priced at the marginal limits.
            return Some(ArbPlan {
                qty: allowed,
                buy_notional: allowed * plan.buy_limit,
                sell_notional: allowed * plan.sell_limit,
                ..plan
            });
        }
        Some(plan)
    }

    /// A take-profit slice's lot profit at the send bounds (Python engine.py:784): max(exit_min_edge_bps,
    /// take_profit_bps).
    pub fn tp_close_need(&self) -> f64 {
        let cfg = self.cfg.borrow();
        py_max(cfg.exit_min_edge_bps, cfg.take_profit_bps)
    }

    /// `_entry_px(v)` (engine.py:1102-1120): venue `entry_px()`; error -> WARNING
    /// `[LOTS] entry price read failed on %s: %r` and None.
    pub async fn entry_px(&self, v: VenueId) -> Option<f64> {
        let venue = std::rc::Rc::clone(self.v(v));
        match venue.entry_px().await {
            Ok(px) => truthy(px),
            Err(e) => {
                log_warning!(ENGINE, "[LOTS] entry price read failed on %s: %r", venue.name(), PyArg::Repr(e.py_repr()));
                None
            }
        }
    }

    /// `_lots_init()` (engine.py:1122-1168): load-and-accept (side match, |sum-|pos|| <= max(min_base,
    /// step, 2%)), legacy patch with the hedge entry, else seed from exchange entry prices; save on every
    /// fallback path (incl. flat).
    pub async fn lots_init(&self) {
        let (pos, hpos, min_base, step) = {
            let st = self.st.borrow();
            (st.v[VenueId::Entropy.idx()].position, st.v[VenueId::Hedge.idx()].position, st.min_base, st.step)
        };
        let side = i64::from(pos > 0.0) - i64::from(pos < 0.0);
        // max(_min_base, _step, 0.02*abs(pos)) — Python max keeps the first maximal argument
        let mut tol = min_base;
        if step > tol {
            tol = step;
        }
        if 0.02 * pos.abs() > tol {
            tol = 0.02 * pos.abs();
        }
        let path = self.paths.lots_read.clone();
        let path_s = path.display().to_string();
        let parsed: Result<Option<LotsFile>, String> = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_repr(&e)),
            Ok(bytes) => match String::from_utf8(bytes) {
                Err(e) => Err(format!("UnicodeDecodeError({})", crate::pyfmt::repr_str(&e.to_string()))),
                Ok(text) => parse_lots_json(&text).map(Some),
            },
        };
        match parsed {
            Ok(None) => {}
            Err(r) => {
                log_warning!(ENGINE, "[LOTS] %s unreadable: %r", path_s.as_str(), PyArg::Repr(r));
            }
            Ok(Some(f)) => {
                let mut lots = f.lots;
                // DEVIATION: also accept a file that matches the HEDGE leg — a restart between the
                // Entropy fill and the hedge leaves Entropy one slice off; reseeding from exchange average
                // entries would replace every lot's entry premium with a wrong one
                let sum = Self::sum_qty(&lots);
                if f.side == side && side != 0 && ((sum - pos.abs()).abs() <= tol || (sum - hpos.abs()).abs() <= tol) {
                    let legacy = lots.iter().filter(|l| l.h.is_legacy()).count();
                    if legacy > 0 {
                        let h_avg = self.entry_px(VenueId::Hedge).await;
                        if let Some(h_avg) = truthy(h_avg) {
                            for l in lots.iter_mut() {
                                if l.h.is_legacy() {
                                    l.h = LotH::Px(h_avg);
                                }
                            }
                            log_warning!(
                                ENGINE,
                                "[LOTS] %d legacy lot(s) had no hedge entry price: using the hedge's average entry %.6g",
                                legacy,
                                h_avg
                            );
                        } else {
                            log_warning!(
                                ENGINE,
                                "[LOTS] %d legacy lot(s) without a hedge entry price (entry read failed): premium-difference fallback",
                                legacy
                            );
                        }
                    }
                    let (n, total) = (lots.len(), Self::sum_qty(&lots));
                    {
                        let mut st = self.st.borrow_mut();
                        st.lots = lots;
                        st.lots_side = side;
                    }
                    log_info!(ENGINE, "[LOTS] loaded %d lots (%.6g) from %s", n, total, path_s.as_str());
                    if legacy > 0 {
                        self.lots_save();
                    }
                    return;
                }
            }
        }
        {
            let mut st = self.st.borrow_mut();
            st.lots = Vec::new();
            st.lots_side = side;
        }
        if side != 0 {
            let e_px = self.entry_px(VenueId::Entropy).await;
            let h_px = self.entry_px(VenueId::Hedge).await;
            if let (Some(e_px), Some(h_px)) = (truthy(e_px), truthy(h_px)) {
                let prem = (e_px / h_px - 1.0) * 1e4;
                self.st.borrow_mut().lots = vec![Lot { qty: pos.abs(), prem, h: LotH::Px(h_px) }];
                log_warning!(
                    ENGINE,
                    "[LOTS] seeded one lot %.6g at the exchanges' entry premium %+.2f bps (entry %.6g / %.6g)",
                    pos.abs(),
                    prem,
                    e_px,
                    h_px
                );
            } else {
                log_warning!(ENGINE, "[LOTS] no entry prices: position %.6g will be lotted at the first live premium", pos);
            }
        }
        self.lots_save();
    }
}
