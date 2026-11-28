//! [C] Order book, depth walk, arb planner (`entropy_arb/book.py`).
//!
//! Spec: book-quote.md §0 (conventions: wall clock, float parsing, operation order, round(x,12), price
//! keys, single-threaded atomicity), §1 (OrderBook: state, touch/clear quirks, apply_lighter,
//! _mark_update, top_quiet_sec, top_move_bps, apply_hl, apply_hl_bbo, accessors, is_fresh), §2
//! (floor_step, crossable_base, walk_depth, ArbPlan, plan_arb, premium definitions), §5 hazards H1-H12,
//! CB-1/CB-2; INDEX.md §3.2 (book contract).
//!
//! The book is `Rc<RefCell<OrderBook>>`: mutated ONLY by its venue's feed task, synchronously per frame
//! (no await inside an apply); the engine borrows it immutably inside synchronous spans. Never hold a
//! borrow across an `.await` (later reads in `_execute`/`_chase`/`_hedge` must see the live book).
//! All timestamps are `clock::now()` (wall clock, H2).
//!
//! Two flavours of every apply exist:
//! * typed (`apply_lighter`, `apply_hl`, `apply_hl_bbo`) taking [`RawLevel`] decimal strings — used by
//!   tests and by any caller that already has parsed levels;
//! * JSON (`apply_lighter_json`, `apply_hl_json`, `apply_hl_bbo_json`) taking the `serde_json::Value`
//!   exactly as the websocket delivered it. These reproduce Python's evaluation order bit for bit,
//!   including WHICH partial mutation has already happened when a malformed level raises (the feeds use
//!   these; see book-quote §1.4 "parse+mutate interleaved", §1.8 `self.bids = {...}` is assigned before
//!   the asks comprehension runs).

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use serde_json::Value;

use crate::clock;
pub use crate::pyfmt::floor_step;

/// Shared handle to a venue's book.
pub type SharedBook = Rc<RefCell<OrderBook>>;

/// Price key with a total order (prices are positive finite doubles; Python dict-of-float keys).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Px(pub f64);
impl Eq for Px {}
impl PartialOrd for Px {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Px {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Raw level as received (decimal strings, parsed with Python `float()` semantics inside the apply).
#[derive(Debug, Clone, PartialEq)]
pub struct RawLevel {
    pub px: String,
    pub sz: String,
}

impl RawLevel {
    pub fn new(px: &str, sz: &str) -> Self {
        RawLevel { px: px.to_string(), sz: sz.to_string() }
    }
}

/// Error from an apply (KeyError/ValueError in Python -> the feed drops the connection).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct BookError(pub String);

/// `"bid"` / any other string = ask (book.py:70-86 `top_move_bps(side, ...)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Bid,
    Ask,
}

/// `OrderBook` (book.py:19-30). Nothing is persisted.
#[derive(Debug, Clone)]
pub struct OrderBook {
    pub bids: BTreeMap<Px, f64>,
    pub asks: BTreeMap<Px, f64>,
    /// set by `_mark_update`; cleared by `clear()` and by the feed on disconnect
    pub ready: bool,
    /// wall time of the last applied mutation (advances even when nothing changed)
    pub last_update_ts: f64,
    /// wall time of the last inbound frame of ANY kind (or mutation)
    pub alive_ts: f64,
    /// wall time the (best_bid, best_ask) tuple last changed
    pub top_change_ts: f64,
    /// cached `(best_bid, best_ask)` — NOT reset by `clear()`
    pub top: (Option<f64>, Option<f64>),
    /// `(wall_ts, best_bid, best_ask)`, maxlen 200, appended on top change when both sides exist
    pub top_hist: VecDeque<(f64, f64, f64)>,
    /// HL exchange time (ms) of the newest applied l2Book OR bbo; shared staleness filter
    pub ex_ts: i64,
    /// How far the newest applied frame's exchange timestamp was behind our clock on arrival (seconds;
    /// 0 until a stamped frame is applied). A backlogged feed shows up here although frames keep coming.
    pub lag_sec: f64,
}

impl Default for OrderBook {
    fn default() -> Self {
        OrderBook {
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            ready: false,
            last_update_ts: 0.0,
            alive_ts: 0.0,
            top_change_ts: 0.0,
            top: (None, None),
            top_hist: VecDeque::with_capacity(200),
            ex_ts: 0,
            lag_sec: 0.0,
        }
    }
}

/// `_top_hist` maxlen (book.py:28).
pub const TOP_HIST_MAX: usize = 200;

// ---------------------------------------------------------------------------------------------
// Python value helpers (float()/indexing semantics on JSON values)
// ---------------------------------------------------------------------------------------------

/// Python `float(s)` of a decimal string; `ValueError` -> `BookError`.
fn py_float_str(s: &str) -> Result<f64, BookError> {
    crate::pyfmt::py_float_parse(s).ok_or_else(|| BookError(format!("could not convert string to float: {}", crate::pyfmt::repr_str(s))))
}

/// Python `float(v)` of a json.loads value: str -> parse, int/float -> value, bool -> 1.0/0.0,
/// None/list/dict -> TypeError.
fn py_float_json(v: &Value) -> Result<f64, BookError> {
    match v {
        Value::String(s) => py_float_str(s),
        Value::Number(n) => n.as_f64().ok_or_else(|| BookError("float() argument out of range".to_string())),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Null => Err(BookError("float() argument must be a string or a real number, not 'NoneType'".to_string())),
        Value::Array(_) => Err(BookError("float() argument must be a string or a real number, not 'list'".to_string())),
        Value::Object(_) => Err(BookError("float() argument must be a string or a real number, not 'dict'".to_string())),
    }
}

/// Python type name for TypeError texts.
fn py_type_name(v: &Value) -> &'static str {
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

/// Python `lvl[key]` where `lvl` is an element of a level list: dict -> KeyError if missing; str/list
/// -> TypeError (string indices / list indices must be integers); anything else -> TypeError.
fn py_getitem<'a>(lvl: &'a Value, key: &str) -> Result<&'a Value, BookError> {
    match lvl {
        Value::Object(m) => m.get(key).ok_or_else(|| BookError(format!("'{}'", key))),
        Value::String(_) => Err(BookError("string indices must be integers, not 'str'".to_string())),
        Value::Array(_) => Err(BookError("list indices must be integers or slices, not str".to_string())),
        other => Err(BookError(format!("'{}' object is not subscriptable", py_type_name(other)))),
    }
}

/// Python truthiness of a JSON value (`x or default`).
pub(crate) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `for x in v` over a JSON value, as the list of iterated items. Iterating a dict yields its keys
/// and a str yields 1-char strings (both become strings); numbers/bool/None raise TypeError.
fn py_iter(v: &Value) -> Result<Vec<Value>, BookError> {
    match v {
        Value::Array(a) => Ok(a.clone()),
        Value::Object(m) => Ok(m.keys().map(|k| Value::String(k.clone())).collect()),
        Value::String(s) => Ok(s.chars().map(|c| Value::String(c.to_string())).collect()),
        other => Err(BookError(format!("'{}' object is not iterable", py_type_name(other)))),
    }
}

/// Python `min(a, b)` for floats: returns `a` unless `b < a` (keeps Python's NaN / signed-zero choice).
#[inline]
fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

impl OrderBook {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn shared() -> SharedBook {
        Rc::new(RefCell::new(Self::default()))
    }
    /// book.py:32-33 `alive_ts = now`.
    pub fn touch(&mut self) {
        self.alive_ts = clock::now();
    }
    /// book.py:35-39: empty sides, `ready=False`, `_ex_ts=0`; keeps `_top`, `top_change_ts`, `_top_hist`,
    /// `last_update_ts`, `alive_ts` (quirk).
    pub fn clear(&mut self) {
        // PY-QUIRK: book-quote §1.3 — _top/top_change_ts/_top_hist/last_update_ts/alive_ts survive clear()
        self.bids.clear();
        self.asks.clear();
        self.ready = false;
        self.ex_ts = 0;
    }

    /// One level of `apply_lighter` (book.py:49-52): size <= 0 pops the level, else insert/overwrite.
    fn lighter_level(side: &mut BTreeMap<Px, f64>, px: f64, sz: f64) {
        if sz <= 0.0 {
            side.remove(&Px(px));
        } else {
            side.insert(Px(px), sz);
        }
    }

    /// book.py:42-53. Snapshot clears sides only. Parse+mutate interleaved per level (partial apply on error).
    pub fn apply_lighter(&mut self, bids: Option<&[RawLevel]>, asks: Option<&[RawLevel]>, snapshot: bool) -> Result<(), BookError> {
        if snapshot {
            // NB: not a full clear(): _ex_ts and ready are untouched (book-quote §1.4 step 1)
            self.bids.clear();
            self.asks.clear();
        }
        for (is_bid, levels) in [(true, bids), (false, asks)] {
            for lvl in levels.unwrap_or(&[]) {
                let px = py_float_str(&lvl.px)?;
                let sz = py_float_str(&lvl.sz)?;
                let side = if is_bid { &mut self.bids } else { &mut self.asks };
                Self::lighter_level(side, px, sz);
            }
        }
        self.mark_update();
        Ok(())
    }

    /// `apply_lighter(ob, snapshot)` on the raw `order_book` JSON object (book.py:42-53), Python order:
    /// `ob.get(name) or []`, per level `float(lvl["price"])` then `float(lvl["size"])`, mutate, next.
    /// `ob` must be a dict (the caller has already done `ob.get(...)` on it in the feed).
    pub fn apply_lighter_json(&mut self, ob: &Value, snapshot: bool) -> Result<(), BookError> {
        let obj = match ob {
            Value::Object(m) => m,
            other => return Err(BookError(format!("'{}' object has no attribute 'get'", py_type_name(other)))),
        };
        if snapshot {
            self.bids.clear();
            self.asks.clear();
        }
        for (is_bid, name) in [(true, "bids"), (false, "asks")] {
            let items = match obj.get(name) {
                Some(v) if py_truthy(v) => py_iter(v)?,
                _ => Vec::new(),
            };
            for lvl in &items {
                let px = py_float_json(py_getitem(lvl, "price")?)?;
                let sz = py_float_json(py_getitem(lvl, "size")?)?;
                let side = if is_bid { &mut self.bids } else { &mut self.asks };
                Self::lighter_level(side, px, sz);
            }
        }
        self.mark_update();
        Ok(())
    }

    /// book.py:55-65 (one clock read reused).
    pub fn mark_update(&mut self) {
        let now = clock::now();
        let top = (self.best_bid(), self.best_ask());
        // tuple compare: float == (NaN != NaN), None == None — Option<f64> PartialEq is identical
        if top != self.top {
            self.top = top;
            self.top_change_ts = now;
            if let (Some(b), Some(a)) = top {
                if self.top_hist.len() >= TOP_HIST_MAX {
                    self.top_hist.pop_front();
                }
                self.top_hist.push_back((now, b, a));
            }
        }
        self.ready = true;
        self.last_update_ts = now;
        self.alive_ts = now;
    }
    /// book.py:67-68 `time.time() - top_change_ts` (~1.7e9 if never changed).
    pub fn top_quiet_sec(&self) -> f64 {
        clock::now() - self.top_change_ts
    }
    /// book.py:70-86 (reference = newest entry with ts <= now - window, else the oldest; uses cached `_top`).
    pub fn top_move_bps(&self, side: Side, window_sec: f64) -> f64 {
        let first = match self.top_hist.front() {
            None => return 0.0,
            Some(h) => *h,
        };
        let cutoff = clock::now() - window_sec;
        let mut reference = first;
        for h in self.top_hist.iter() {
            if h.0 > cutoff {
                break;
            }
            reference = *h;
        }
        // PY-QUIRK: book-quote §1.7 / H5 — window shrinks to the history span; `_top` is the cached tuple
        let (r, cur) = match side {
            Side::Bid => (reference.1, self.top.0),
            Side::Ask => (reference.2, self.top.1),
        };
        let cur = match cur {
            None => return 0.0,
            Some(c) => c,
        };
        if r == 0.0 {
            // `not ref[i]` (NaN is truthy in Python, and NaN == 0.0 is false here too)
            return 0.0;
        }
        (cur / r - 1.0) * 1e4
    }

    /// book.py:89-99: stale (`ex_ts && ex_ts < _ex_ts`) -> touch only; else full replace of both sides.
    pub fn apply_hl(&mut self, bids: &[RawLevel], asks: &[RawLevel], ex_ts: i64) -> Result<(), BookError> {
        if ex_ts != 0 && ex_ts < self.ex_ts {
            self.touch();
            return Ok(());
        }
        if ex_ts != 0 {
            self.ex_ts = ex_ts;
            self.stamp_lag_ms(ex_ts);
        }
        // `self.bids = {...}` is assigned before the asks comprehension runs (partial on error).
        self.bids = Self::hl_side_typed(bids)?;
        self.asks = Self::hl_side_typed(asks)?;
        self.mark_update();
        Ok(())
    }

    /// `{float(l["px"]): float(l["sz"]) for l in side if float(l["sz"]) > 0}` over typed levels.
    fn hl_side_typed(levels: &[RawLevel]) -> Result<BTreeMap<Px, f64>, BookError> {
        let mut m = BTreeMap::new();
        for l in levels {
            if py_float_str(&l.sz)? > 0.0 {
                let px = py_float_str(&l.px)?;
                let sz = py_float_str(&l.sz)?;
                m.insert(Px(px), sz);
            }
        }
        Ok(m)
    }

    /// Same comprehension over a JSON side (`levels[k]` already selected).
    fn hl_side_json(side: &Value) -> Result<BTreeMap<Px, f64>, BookError> {
        let mut m = BTreeMap::new();
        for l in &py_iter(side)? {
            if py_float_json(py_getitem(l, "sz")?)? > 0.0 {
                let px = py_float_json(py_getitem(l, "px")?)?;
                let sz = py_float_json(py_getitem(l, "sz")?)?;
                m.insert(Px(px), sz);
            }
        }
        Ok(m)
    }

    /// Python `levels[i]` on the json value of `d["levels"]`.
    fn py_index(levels: &Value, i: usize) -> Result<&Value, BookError> {
        match levels {
            Value::Array(a) => a.get(i).ok_or_else(|| BookError("list index out of range".to_string())),
            Value::Object(_) => Err(BookError(format!("{}", i))), // KeyError: 0 / 1
            // a str index yields a 1-char str whose iteration then raises TypeError on ["sz"]; an empty
            // str raises IndexError. Either way: error.
            Value::String(s) if s.chars().count() > i => {
                Err(BookError("string indices must be integers, not 'str'".to_string()))
            }
            Value::String(_) => Err(BookError("string index out of range".to_string())),
            other => Err(BookError(format!("'{}' object is not subscriptable", py_type_name(other)))),
        }
    }

    /// `apply_hl(d["levels"], ex_ts)` on the raw JSON (book.py:89-99) with Python's evaluation order:
    /// the stale check runs before `levels` is looked at; `_ex_ts` is set before parsing; bids are
    /// replaced before the asks side is parsed.
    pub fn apply_hl_json(&mut self, levels: &Value, ex_ts: i64) -> Result<(), BookError> {
        if ex_ts != 0 && ex_ts < self.ex_ts {
            self.touch();
            return Ok(());
        }
        if ex_ts != 0 {
            self.ex_ts = ex_ts;
            self.stamp_lag_ms(ex_ts);
        }
        self.bids = Self::hl_side_json(Self::py_index(levels, 0)?)?;
        self.asks = Self::hl_side_json(Self::py_index(levels, 1)?)?;
        self.mark_update();
        Ok(())
    }

    /// Shared tail of both bbo flavours, after the ready/None/stale checks and `_ex_ts` update.
    fn bbo_overlay(&mut self, bpx: f64, bsz: f64, apx: f64, asz: f64) {
        // PY-QUIRK: book-quote §1.9 / H4 — only BETTER levels are dropped; deeper stale levels stay;
        // a size-0 side skips the insert but does NOT delete an existing level at that price.
        let drop_b: Vec<Px> = self.bids.keys().filter(|p| p.0 > bpx).copied().collect();
        for p in drop_b {
            self.bids.remove(&p);
        }
        let drop_a: Vec<Px> = self.asks.keys().filter(|p| p.0 < apx).copied().collect();
        for p in drop_a {
            self.asks.remove(&p);
        }
        if bsz > 0.0 {
            self.bids.insert(Px(bpx), bsz);
        }
        if asz > 0.0 {
            self.asks.insert(Px(apx), asz);
        }
        self.mark_update();
    }

    /// book.py:101-124: ignored unless ready and both sides present; drops better levels only; size 0 skips
    /// the insert without deleting.
    pub fn apply_hl_bbo(&mut self, bid: Option<&RawLevel>, ask: Option<&RawLevel>, ex_ts: i64) -> Result<(), BookError> {
        let (bid, ask) = match (bid, ask) {
            (Some(b), Some(a)) if self.ready => (b, a),
            _ => return Ok(()), // no touch here (the caller already touched)
        };
        if ex_ts != 0 && ex_ts < self.ex_ts {
            self.touch();
            return Ok(());
        }
        if ex_ts != 0 {
            self.ex_ts = ex_ts;
            self.stamp_lag_ms(ex_ts);
        }
        let bpx = py_float_str(&bid.px)?;
        let bsz = py_float_str(&bid.sz)?;
        let apx = py_float_str(&ask.px)?;
        let asz = py_float_str(&ask.sz)?;
        self.bbo_overlay(bpx, bsz, apx, asz);
        Ok(())
    }

    /// `apply_hl_bbo(bbo[0], bbo[1], ex_ts)` on raw JSON (JSON `null` = Python None).
    pub fn apply_hl_bbo_json(&mut self, bid: &Value, ask: &Value, ex_ts: i64) -> Result<(), BookError> {
        if !self.ready || bid.is_null() || ask.is_null() {
            return Ok(());
        }
        if ex_ts != 0 && ex_ts < self.ex_ts {
            self.touch();
            return Ok(());
        }
        if ex_ts != 0 {
            self.ex_ts = ex_ts;
            self.stamp_lag_ms(ex_ts);
        }
        let bpx = py_float_json(py_getitem(bid, "px")?)?;
        let bsz = py_float_json(py_getitem(bid, "sz")?)?;
        let apx = py_float_json(py_getitem(ask, "px")?)?;
        let asz = py_float_json(py_getitem(ask, "sz")?)?;
        self.bbo_overlay(bpx, bsz, apx, asz);
        Ok(())
    }

    /// price descending
    pub fn sorted_bids(&self) -> Vec<(f64, f64)> {
        self.bids.iter().rev().map(|(p, s)| (p.0, *s)).collect()
    }
    /// price ascending
    pub fn sorted_asks(&self) -> Vec<(f64, f64)> {
        self.asks.iter().map(|(p, s)| (p.0, *s)).collect()
    }
    /// `max(bids)` or None
    pub fn best_bid(&self) -> Option<f64> {
        self.bids.keys().next_back().map(|p| p.0)
    }
    /// `min(asks)` or None
    pub fn best_ask(&self) -> Option<f64> {
        self.asks.keys().next().map(|p| p.0)
    }
    /// `(max(bids) + min(asks)) / 2.0` or None. No freshness check.
    pub fn mid(&self) -> Option<f64> {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => Some((b + a) / 2.0),
            _ => None,
        }
    }
    /// Record the arrival lag of a frame stamped `ex_ms` (exchange time, ms).
    pub fn stamp_lag_ms(&mut self, ex_ms: i64) {
        self.lag_sec = clock::now() - ex_ms as f64 / 1000.0;
    }
    /// Data-age gate: `is_fresh` only proves the socket is alive (pongs count). This asks
    /// that book DATA was applied within `max_gap` seconds and did not arrive more than `max_lag` seconds
    /// late. A limit of 0 switches that half off.
    pub fn data_fresh(&self, max_gap: f64, max_lag: f64) -> bool {
        (max_gap <= 0.0 || clock::now() - self.last_update_ts <= max_gap) && (max_lag <= 0.0 || self.lag_sec <= max_lag)
    }
    /// book.py:143-150: ready, both sides non-empty, `now - alive_ts <= max_age`, and `bb < ba`.
    #[allow(clippy::nonminimal_bool)] // keep `not (age <= max)`: differs from `age > max` for NaN
    pub fn is_fresh(&self, max_age_sec: f64) -> bool {
        if !(self.ready && !self.bids.is_empty() && !self.asks.is_empty() && clock::now() - self.alive_ts <= max_age_sec) {
            return false;
        }
        match (self.best_bid(), self.best_ask()) {
            (Some(bb), Some(ba)) => bb < ba,
            _ => true, // unreachable (sides non-empty), kept as in Python
        }
    }
    /// `Telemetry.top(book)` / `_top` (telemetry.py:36-41): `(bid, bid_sz, ask, ask_sz)` from the sorted
    /// levels, None where a side is empty.
    pub fn top4(&self) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        let b = self.bids.iter().next_back().map(|(p, s)| (p.0, *s));
        let a = self.asks.iter().next().map(|(p, s)| (p.0, *s));
        (b.map(|x| x.0), b.map(|x| x.1), a.map(|x| x.0), a.map(|x| x.1))
    }
}

/// `crossable_base(asks, bids, threshold, buy_fee, sell_fee)` (book.py:157-184): two-pointer walk, test
/// `b*(1-sf) < a*(1+bf)*(1+thr)` evaluated left to right. Fractions, not bps. Returns `(qty, buy_notional)`.
pub fn crossable_base(asks: &[(f64, f64)], bids: &[(f64, f64)], threshold: f64, buy_fee: f64, sell_fee: f64) -> (f64, f64) {
    let mut qty = 0.0_f64;
    let mut buy_notional = 0.0_f64;
    let (mut i, mut j) = (0usize, 0usize);
    let (mut a_px, mut a_rem) = (0.0_f64, 0.0_f64);
    let (mut b_px, mut b_rem) = (0.0_f64, 0.0_f64);
    loop {
        if a_rem <= 0.0 {
            if i >= asks.len() {
                break;
            }
            (a_px, a_rem) = asks[i];
            i += 1;
        }
        if b_rem <= 0.0 {
            if j >= bids.len() {
                break;
            }
            (b_px, b_rem) = bids[j];
            j += 1;
        }
        // PY-QUIRK: book-quote §2.2 / H7 — multiplicative test, (a*(1+bf))*(1+thr) left to right
        if b_px * (1.0 - sell_fee) < a_px * (1.0 + buy_fee) * (1.0 + threshold) {
            break;
        }
        let take = py_min(a_rem, b_rem);
        qty += take;
        buy_notional += take * a_px;
        a_rem -= take;
        b_rem -= take;
    }
    (qty, buy_notional)
}

/// `walk_depth(levels, qty)` (book.py:187-198): `(marginal_px, notional)`, stops when remaining <= 1e-12.
/// Caller guarantees non-empty levels (Python raises IndexError; here: panics on an empty slice, which
/// is a porting bug because `plan_arb` checks emptiness first).
pub fn walk_depth(levels: &[(f64, f64)], qty: f64) -> (f64, f64) {
    let mut remaining = qty;
    let mut notional = 0.0_f64;
    let mut marginal_px = levels[0].0;
    for &(px, sz) in levels {
        let take = py_min(remaining, sz);
        notional += take * px;
        marginal_px = px;
        remaining -= take;
        if remaining <= 1e-12 {
            break;
        }
    }
    (marginal_px, notional)
}

/// `ArbPlan` (book.py:201-222). Fees are FRACTIONS. `dataclasses.replace` = struct update syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct ArbPlan {
    pub qty: f64,
    /// marginal ask level reached on the buy book (IOC limit before slippage bounds)
    pub buy_limit: f64,
    pub sell_limit: f64,
    pub buy_notional: f64,
    pub sell_notional: f64,
    pub q_max: f64,
    pub q_max_notional: f64,
    pub top_premium_bps: f64,
    pub marginal_premium_bps: f64,
    pub buy_fee: f64,
    pub sell_fee: f64,
}

impl ArbPlan {
    /// `sell_notional - buy_notional`
    pub fn gross_edge_usd(&self) -> f64 {
        self.sell_notional - self.buy_notional
    }
    /// `sell_notional * (1.0 - sell_fee) - buy_notional * (1.0 + buy_fee)`
    pub fn exp_edge_usd(&self) -> f64 {
        self.sell_notional * (1.0 - self.sell_fee) - self.buy_notional * (1.0 + self.buy_fee)
    }
}

/// `plan_arb` reasons (exact strings compared by the engine and telemetry). The engine adds
/// `"take_profit"` itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReason {
    EmptyBook,
    NoEdge,
    BelowMinBase,
    BelowMinNotional,
    Ok,
}

impl PlanReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanReason::EmptyBook => "empty_book",
            PlanReason::NoEdge => "no_edge",
            PlanReason::BelowMinBase => "below_min_base",
            PlanReason::BelowMinNotional => "below_min_notional",
            PlanReason::Ok => "ok",
        }
    }
    /// engine.py:694 `edge_present = reason not in ("no_edge", "empty_book")` (H12: below-min counts!).
    pub fn edge_present(self) -> bool {
        !matches!(self, PlanReason::NoEdge | PlanReason::EmptyBook)
    }
}

/// Keyword arguments of `plan_arb` (bps for threshold and fees, as the engine passes them).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanParams {
    pub threshold_bps: f64,
    pub buy_fee_bps: f64,
    pub sell_fee_bps: f64,
    pub take_fraction: f64,
    pub cap_notional: f64,
    pub min_base: f64,
    pub min_notional: f64,
    pub size_step: f64,
}

/// `plan_arb(buy_book, sell_book, ...)` (book.py:225-263). Exact algorithm in book-quote.md §2.5.
pub fn plan_arb(buy_book: &OrderBook, sell_book: &OrderBook, p: &PlanParams) -> (Option<ArbPlan>, PlanReason) {
    let asks = buy_book.sorted_asks();
    let bids = sell_book.sorted_bids();
    if asks.is_empty() || bids.is_empty() {
        return (None, PlanReason::EmptyBook);
    }
    let threshold = p.threshold_bps / 1e4;
    let buy_fee = p.buy_fee_bps / 1e4;
    let sell_fee = p.sell_fee_bps / 1e4;
    let top_premium_bps = (bids[0].0 / asks[0].0 - 1.0) * 1e4;
    if bids[0].0 * (1.0 - sell_fee) < asks[0].0 * (1.0 + buy_fee) * (1.0 + threshold) {
        return (None, PlanReason::NoEdge);
    }
    let (q_max, q_max_notional) = crossable_base(&asks, &bids, threshold, buy_fee, sell_fee);
    if q_max <= 0.0 {
        return (None, PlanReason::NoEdge);
    }
    // PY-QUIRK: book-quote §2.5 / H9 — the cap is converted at the TOP ask; take_fraction applies to q_max
    let target = py_min(q_max * p.take_fraction, p.cap_notional / asks[0].0);
    let target = floor_step(target, p.size_step);
    if target < p.min_base {
        return (None, PlanReason::BelowMinBase);
    }
    let (buy_limit, buy_notional) = walk_depth(&asks, target);
    let (sell_limit, sell_notional) = walk_depth(&bids, target);
    if buy_notional < p.min_notional || sell_notional < p.min_notional {
        return (None, PlanReason::BelowMinNotional);
    }
    (
        Some(ArbPlan {
            qty: target,
            buy_limit,
            sell_limit,
            buy_notional,
            sell_notional,
            q_max,
            q_max_notional,
            top_premium_bps,
            marginal_premium_bps: (sell_limit / buy_limit - 1.0) * 1e4,
            buy_fee,
            sell_fee,
        }),
        PlanReason::Ok,
    )
}
