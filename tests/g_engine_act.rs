//! [G] Parity tests for the execution side of the engine: execute / entropy-first / chase / close gap,
//! one-leg + halt accounting (tests.md §4 truth table), unknown outcomes, hedger, reconcile + Lighter
//! confirm window, late settlements, risk top-up, status line, trades CSV, shutdown.
//!
//! Ported from the Python suite (tests.md §2.6.5 top-up, §2.6.7-§2.6.10, §2.12, critic new tests 1, 2, 3,
//! 5). Stub venues reproduce tests.md §1.2: `StubVenue` (identity px_round), `V` (scripted, `round(px, 4)`),
//! `BV` (walks its own book, 1e-4 ceil/floor grid), plus the custom one-off doubles of each test.
//! Expected values are the Python reference values quoted in tests.md.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

use entropy_arb_rs::book::{ArbPlan, OrderBook, RawLevel, SharedBook};
use entropy_arb_rs::clock;
use entropy_arb_rs::config::{self, Config, EnvSource, RiskConf};
use entropy_arb_rs::engine::{Engine, EvalCtx, Lot, LotH, PathPlan, PendingRead, RunMode};
use entropy_arb_rs::logfmt::{self, Level, Sink};
use entropy_arb_rs::pyfmt;
use entropy_arb_rs::risk;
use entropy_arb_rs::sync::{Event, NamedTask};
use entropy_arb_rs::venue::{Leg, MarginSnap, NotifyFn, SendResult, TerminalInfo, Venue, VenueError, VenueId, VenueKind};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Mutex, Once};

// =============================================================================================
// harness
// =============================================================================================

static SERIAL: Mutex<()> = Mutex::new(());
static LOG_INIT: Once = Once::new();

/// Serialise the tests (the log capture is process-global) and start capturing.
fn begin() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    LOG_INIT.call_once(|| {
        let _ = logfmt::init(Sink::Memory, Level::Info);
    });
    clock::set_clock(Rc::new(clock::SystemClock));
    logfmt::capture_start();
    let _ = logfmt::capture_take();
    g
}

fn logs() -> Vec<String> {
    logfmt::capture_take()
}

/// A captured line at `level` containing `msg` (level unchecked if the capture keeps messages only).
fn has(lines: &[String], level: Level, msg: &str) -> bool {
    lines.iter().any(|l| match logfmt::parse_line(l) {
        Some(p) => p.level == level && p.msg.contains(msg),
        None => l.contains(msg),
    })
}

fn pos_of(lines: &[String], msg: &str) -> Option<usize> {
    lines.iter().position(|l| l.contains(msg))
}

fn run<F: Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, f)
}

fn approx(a: f64, b: f64, tol: f64) {
    assert!((a - b).abs() <= tol, "{a} != {b}");
}

fn tmpdir() -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let d = std::env::temp_dir().join(format!("g-engine-act-{}-{}-{}", std::process::id(), n, t));
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

/// `test_engine.make_cfg` (tests.md §1.1): the TEST config, loaded through `load_config`.
fn make_cfg(midline: f64, upper: f64, lower: f64, extra: &str) -> Config {
    let dir = tmpdir();
    let p = dir.join("cfg.yaml");
    let text = format!(
        "\nthresholds:\n  midline_bps: {midline:?}\n  upper_bps: {upper:?}\n  lower_bps: {lower:?}\n\nexecution:\n  premium_persist_sec: 0.0\n  hedge_quiet_sec: 0.0\n  no_open_windows_et: \"\"\n  no_trade_windows_et: \"\"\n{extra}\n"
    );
    std::fs::write(&p, text).expect("write cfg");
    let mut cfg = config::load_config(&p, &EnvSource::None, "ABC", "lighter-rh").expect("load_config");
    cfg.trades_csv = dir.join("trades-X.csv").to_string_lossy().to_string();
    cfg
}

// =============================================================================================
// stub venues (tests.md §1.2)
// =============================================================================================

#[derive(Clone, Copy, PartialEq)]
enum PxMode {
    /// StubVenue: no px_round attribute -> identity (`_leg_bounds` fallback)
    Ident,
    /// V: `round(px, 4)` ignoring round_up (tests.md Q8)
    Round4,
    /// BV / Lighter: ceil/floor on a 1e-4 grid with +-1e-9, then round(., 8)
    Grid4,
    /// custom `round(px, n)` lambdas of test_engine.py
    Round(i32),
}

#[derive(Debug, Clone)]
struct Sent {
    side: &'static str,
    qty: f64,
    limit: f64,
    ro: bool,
    res: String,
    filled: f64,
    avg: Option<f64>,
}

type SendFn = Box<dyn Fn(&TV, bool, f64, f64, bool) -> SendResult>;
type Hook = Box<dyn Fn(&TV, bool, f64, f64)>;

enum Mode {
    /// V: pops `(result, fills_on_chain)`, default ("fill", true)
    Script,
    /// BV: walks its own book
    Book,
    /// a one-off double
    Custom(SendFn),
}

struct TV {
    id: VenueId,
    name: String,
    kind: VenueKind,
    fee: f64,
    size_dec: Cell<u32>,
    min_base: Cell<f64>,
    min_quote: Cell<f64>,
    book: SharedBook,
    px: PxMode,
    mode: Mode,
    script: RefCell<VecDeque<(&'static str, bool)>>,
    sent: RefCell<Vec<Sent>>,
    chain: Cell<f64>,
    rest: Cell<Option<f64>>,
    next_coi: Cell<Option<i64>>,
    terminal: RefCell<HashMap<i64, TerminalInfo>>,
    on_send: RefCell<Option<Hook>>,
    max_fill: Cell<Option<f64>>,
    added: RefCell<Vec<f64>>,
    add_err: Cell<bool>,
    margin_err: Cell<bool>,
    margin: RefCell<Option<MarginSnap>>,
    equity: Cell<Option<(f64, Option<f64>)>>,
    fetches: Cell<u32>,
}

impl TV {
    fn base(id: VenueId, name: &str, kind: VenueKind, px: PxMode, mode: Mode) -> TV {
        TV {
            id,
            name: name.to_string(),
            kind,
            fee: 0.0,
            size_dec: Cell::new(4),
            min_base: Cell::new(1e-4),
            min_quote: Cell::new(10.0),
            book: OrderBook::shared(),
            px,
            mode,
            script: RefCell::new(VecDeque::new()),
            sent: RefCell::new(Vec::new()),
            chain: Cell::new(0.0),
            rest: Cell::new(None),
            next_coi: Cell::new(None),
            terminal: RefCell::new(HashMap::new()),
            on_send: RefCell::new(None),
            max_fill: Cell::new(None),
            added: RefCell::new(Vec::new()),
            add_err: Cell::new(false),
            margin_err: Cell::new(false),
            margin: RefCell::new(None),
            equity: Cell::new(None),
            fetches: Cell::new(0),
        }
    }
    /// test_engine_review.V
    fn v(id: VenueId, name: &str, kind: VenueKind, script: &[(&'static str, bool)]) -> TV {
        let t = TV::base(id, name, kind, PxMode::Round4, Mode::Script);
        t.script.borrow_mut().extend(script.iter().copied());
        t
    }
    /// test_engine.StubVenue + a custom send
    fn stub(id: VenueId, name: &str, px: PxMode, f: SendFn) -> TV {
        TV::base(id, name, VenueKind::Hl, px, Mode::Custom(f))
    }
    /// review_helpers.BV
    fn bv(id: VenueId, name: &str, kind: VenueKind, fee: f64) -> TV {
        let mut t = TV::base(id, name, kind, PxMode::Grid4, Mode::Book);
        t.fee = fee;
        t
    }
    fn set_book(&self, bid: f64, ask: f64) {
        self.set_levels(&[(bid, 50.0)], &[(ask, 50.0)]);
    }
    fn set_levels(&self, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        let lv = |v: &[(f64, f64)]| -> Vec<RawLevel> { v.iter().map(|(p, s)| RawLevel { px: pyfmt::repr_f64(*p), sz: pyfmt::repr_f64(*s) }).collect() };
        self.book.borrow_mut().apply_hl(&lv(bids), &lv(asks), 0).expect("apply_hl");
    }
    fn record(&self, is_buy: bool, qty: f64, limit: f64, ro: bool, res: &str, filled: f64, avg: Option<f64>) {
        self.sent.borrow_mut().push(Sent { side: if is_buy { "BUY" } else { "SELL" }, qty, limit, ro, res: res.to_string(), filled, avg });
    }
    fn sent(&self) -> Vec<Sent> {
        self.sent.borrow().clone()
    }
}

fn filled(qty: f64, px: f64) -> SendResult {
    SendResult { status: "filled".into(), filled_base: qty, avg_px: Some(px), err: None, unresolved: false, coi: None }
}

#[async_trait::async_trait(?Send)]
impl Venue for TV {
    fn id(&self) -> VenueId {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> VenueKind {
        self.kind
    }
    fn symbol(&self) -> &str {
        "X"
    }
    fn fee_bps(&self) -> f64 {
        self.fee
    }
    fn orders_per_min(&self) -> u32 {
        30
    }
    fn conf_cap_usd(&self) -> f64 {
        10000.0
    }
    fn size_decimals(&self) -> u32 {
        self.size_dec.get()
    }
    fn min_base(&self) -> f64 {
        self.min_base.get()
    }
    fn min_quote(&self) -> f64 {
        self.min_quote.get()
    }
    fn book(&self) -> SharedBook {
        Rc::clone(&self.book)
    }
    async fn load_market(&self) -> Result<(), VenueError> {
        Ok(())
    }
    fn init_signer(&self) -> Result<(), VenueError> {
        Ok(())
    }
    async fn verify_identity(&self) -> Result<(), VenueError> {
        Ok(())
    }
    async fn set_leverage(&self, _lev: u32) -> Result<(), VenueError> {
        Ok(())
    }
    fn leverage_pending(&self) -> Option<u32> {
        None
    }
    fn start_tasks(&self, _feed_stop: Rc<Event>, _notify: NotifyFn, _live: bool) -> Vec<NamedTask> {
        Vec::new()
    }
    fn ready_to_trade(&self) -> bool {
        true
    }
    fn px_round(&self, px: f64, round_up: bool) -> f64 {
        match self.px {
            PxMode::Ident => px,
            PxMode::Round4 => pyfmt::py_round(px, 4),
            PxMode::Round(n) => pyfmt::py_round(px, n),
            PxMode::Grid4 => pyfmt::px_round_grid(px, 4, round_up),
        }
    }
    async fn send_taker(&self, is_buy: bool, qty: f64, limit_px: f64, reduce_only: bool) -> Result<SendResult, VenueError> {
        let mut r = match &self.mode {
            Mode::Custom(f) => f(self, is_buy, qty, limit_px, reduce_only),
            Mode::Script => {
                let (res, fills) = self.script.borrow_mut().pop_front().unwrap_or(("fill", true));
                if fills {
                    self.chain.set(self.chain.get() + if is_buy { qty } else { -qty });
                }
                let r = match res {
                    "fill" => filled(qty, limit_px),
                    "miss" => SendResult { status: "canceled-too-much-slippage".into(), filled_base: 0.0, avg_px: None, err: None, unresolved: false, coi: None },
                    _ => SendResult { status: "timeout".into(), filled_base: 0.0, avg_px: None, err: None, unresolved: true, coi: None },
                };
                self.record(is_buy, qty, limit_px, reduce_only, res, r.filled_base, r.avg_px);
                r
            }
            Mode::Book => {
                if let Some(h) = self.on_send.borrow().as_ref() {
                    h(self, is_buy, qty, limit_px);
                }
                let want = match self.max_fill.take() {
                    Some(m) => qty.min(m),
                    None => qty,
                };
                let levels = {
                    let b = self.book.borrow();
                    if is_buy {
                        b.sorted_asks()
                    } else {
                        b.sorted_bids()
                    }
                };
                let (mut left, mut ntl) = (want, 0.0);
                for (px, sz) in levels {
                    if (is_buy && px > limit_px + 1e-12) || (!is_buy && px < limit_px - 1e-12) {
                        break;
                    }
                    let take = left.min(sz);
                    left -= take;
                    ntl += take * px;
                    if left <= 1e-12 {
                        break;
                    }
                }
                let f = pyfmt::py_round(want - left.max(0.0), 10);
                let avg = if f > 0.0 { Some(ntl / f) } else { None };
                self.record(is_buy, qty, limit_px, reduce_only, "", f, avg);
                SendResult { status: if f > 0.0 { "filled" } else { "canceled" }.into(), filled_base: f, avg_px: avg, err: None, unresolved: false, coi: None }
            }
        };
        if let Some(c) = self.next_coi.get() {
            self.next_coi.set(Some(c + 1));
            r.coi = Some(c + 1);
        }
        Ok(r)
    }
    async fn fetch_position(&self) -> Result<f64, VenueError> {
        Ok(self.rest.get().unwrap_or(self.chain.get()))
    }
    async fn fetch_margin(&self) -> Result<Option<MarginSnap>, VenueError> {
        self.fetches.set(self.fetches.get() + 1);
        if self.margin_err.get() {
            return Err(VenueError::new("ClientResponseError", "500 boom"));
        }
        Ok(self.margin.borrow().clone())
    }
    async fn fetch_equity(&self) -> Result<Option<(f64, Option<f64>)>, VenueError> {
        self.fetches.set(self.fetches.get() + 1);
        Ok(self.equity.get())
    }
    async fn add_isolated_margin(&self, usd: f64) -> Result<(), VenueError> {
        if self.add_err.get() {
            return Err(VenueError::new("RuntimeError", "margin tx failed"));
        }
        self.added.borrow_mut().push(usd);
        Ok(())
    }
    async fn entry_px(&self) -> Result<Option<f64>, VenueError> {
        Ok(None)
    }
    fn late_settlement(&self, coi: i64) -> Option<TerminalInfo> {
        self.terminal.borrow().get(&coi).cloned()
    }
    async fn warm_http(&self) {}
    async fn close(&self) {}
}

struct T {
    eng: Rc<Engine>,
    e: Rc<TV>,
    h: Rc<TV>,
}

/// `make_engine` + venue replacement: `_step, _min_base, _min_notional = 1e-4, 1e-4, 10.0`.
fn engine(cfg: Config, e: TV, h: TV) -> T {
    let paths = PathPlan::for_mode(RunMode::Live, &cfg, &PathBuf::from("."), &PathBuf::from(".")).expect("paths");
    let e = Rc::new(e);
    let h = Rc::new(h);
    let ev: Rc<dyn Venue> = e.clone();
    let hv: Rc<dyn Venue> = h.clone();
    let eng = Engine::new(cfg, RunMode::Live, paths, ev, hv).expect("engine");
    {
        let mut st = eng.st.borrow_mut();
        st.step = 1e-4;
        st.min_base = 1e-4;
        st.min_notional = 10.0;
    }
    T { eng, e, h }
}

/// test_engine_review.build: midline 0, band 1/1, V venues ENTROPY (hl) / LIGHTER (lighter).
fn build(e_script: &[(&'static str, bool)], h_script: &[(&'static str, bool)], extra: &str) -> T {
    let cfg = make_cfg(0.0, 1.0, 1.0, extra);
    engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, e_script), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, h_script))
}

fn build_h(e_script: &[(&'static str, bool)], h: TV, extra: &str) -> T {
    let cfg = make_cfg(0.0, 1.0, 1.0, extra);
    engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, e_script), h)
}

fn ctx() -> EvalCtx {
    EvalCtx { trigger: None, decided_ts: clock::now(), close_need: None }
}

/// `first_plan` / `run_scan` / `scan2`: the first pass arms, the second fires.
fn first_plan(eng: &Rc<Engine>) -> Option<(VenueId, VenueId, ArbPlan)> {
    let _ = eng.scan(clock::now());
    eng.scan(clock::now())
}

/// `first_plan` run inside a LocalSet (the scan may schedule a poke task).
fn scan_plan(eng: &Rc<Engine>) -> Option<(VenueId, VenueId, ArbPlan)> {
    run(async { first_plan(eng) })
}

async fn run_locked(eng: &Rc<Engine>, buy: VenueId, sell: VenueId, plan: ArbPlan) {
    let g1 = eng.lock(buy).try_acquire().expect("buy lock");
    let g2 = eng.lock(sell).try_acquire().expect("sell lock");
    eng.execute_locked(buy, sell, plan, (g1, g2), ctx()).await.expect("execute_locked");
}

fn pos(t: &T, v: VenueId) -> f64 {
    t.eng.position(v)
}

fn set_pos(t: &T, e: f64, h: f64) {
    let mut st = t.eng.st.borrow_mut();
    st.v[0].position = e;
    st.v[1].position = h;
}

fn ro_sends(v: &TV) -> Vec<Sent> {
    v.sent().into_iter().filter(|s| s.ro).collect()
}

fn hl_leg(side: i32, qty: f64, mark: f64, liq: Option<f64>, equity: f64, mmr: f64, venue: &str) -> Leg {
    Leg { venue: venue.to_string(), symbol: "X".to_string(), side, qty, mark, liq_px: liq, equity, mmr, liq_fee: 0.0 }
}

// =============================================================================================
// §2.6.7 execution: entropy-first
// =============================================================================================

/// `_SeqVenue` (test_engine.py:742-751): fills `round(qty*fill, 4)` at the limit.
fn seq_send(fill: f64) -> SendFn {
    Box::new(move |tv: &TV, is_buy, qty, limit, ro| {
        let f = pyfmt::py_round(qty * fill, 4);
        tv.record(is_buy, qty, limit, ro, "", f, if f != 0.0 { Some(limit) } else { None });
        SendResult { status: if f != 0.0 { "filled" } else { "canceled" }.into(), filled_base: f, avg_px: if f != 0.0 { Some(limit) } else { None }, err: None, unresolved: false, coi: None }
    })
}

fn seq_engine(e_fill: f64) -> T {
    let mut cfg = make_cfg(0.0, 1.0, 1.0, "");
    cfg.entropy_first = true;
    let t = engine(cfg, TV::stub(VenueId::Entropy, "ENTROPY", PxMode::Ident, seq_send(e_fill)), TV::stub(VenueId::Hedge, "RH", PxMode::Ident, seq_send(1.0)));
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    t
}

/// test_engine.py:765
#[test]
fn entropy_first_miss_sends_nothing_to_the_hedge() {
    let _g = begin();
    let t = seq_engine(0.0);
    let (buy, sell, plan) = scan_plan(&t.eng).expect("plan");
    let (binfo, sinfo) = run(t.eng.send_entropy_first(buy, sell, &plan, plan.buy_limit, plan.sell_limit, false, false));
    assert!(!t.e.sent().is_empty() && t.h.sent().is_empty());
    assert_eq!(sinfo.filled_base, 0.0);
    assert_eq!(binfo.status, "skipped");
    assert!(has(&logs(), Level::Info, "[SEQ] entropy first: ENTROPY canceled 0/4.9995 -> RH skipped"));
}

/// test_engine.py:773
#[test]
fn entropy_first_hedges_only_the_filled_size() {
    let _g = begin();
    let t = seq_engine(0.5);
    let (buy, sell, plan) = scan_plan(&t.eng).expect("plan");
    let (_binfo, sinfo) = run(t.eng.send_entropy_first(buy, sell, &plan, plan.buy_limit, plan.sell_limit, false, false));
    let hs = t.h.sent();
    assert_eq!(hs.len(), 1);
    assert!(hs[0].side == "BUY" && (hs[0].qty - sinfo.filled_base).abs() < 1e-9 && hs[0].qty < plan.qty);
    approx(hs[0].qty, 2.4998, 1e-12);
    assert!(has(&logs(), Level::Info, "[SEQ] entropy first: ENTROPY filled 2.4998/4.9995 -> RH filled"));
}

/// test_engine_review.py:115
#[test]
fn entropy_first_keeps_a_sub_minimum_partial_as_dust() {
    let _g = begin();
    let partial: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "partial", 0.05, Some(limit));
        filled(0.05, limit)
    });
    let mut cfg = make_cfg(0.0, 1.0, 1.0, "  entropy_first: true");
    cfg.entropy_first = true;
    let e = TV::base(VenueId::Entropy, "ENTROPY", VenueKind::Hl, PxMode::Round4, Mode::Custom(partial));
    let t = engine(cfg, e, TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.e.size_dec.set(2);
    t.e.min_base.set(0.01);
    t.h.size_dec.set(3);
    t.h.min_base.set(0.025);
    {
        let mut st = t.eng.st.borrow_mut();
        st.step = 0.01;
        st.min_base = 0.025;
        st.min_notional = 10.0;
    }
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    let plan = t.eng.plan(VenueId::Entropy, VenueId::Hedge, 74.0).0.expect("plan");
    run(t.eng.execute(VenueId::Entropy, VenueId::Hedge, plan, ctx())).expect("execute");
    assert!(t.h.sent().is_empty());
    let st = t.eng.st.borrow();
    assert!(st.consec_errors == 0 && !st.halted && st.one_leg_events == 0);
    assert_eq!(st.trades, 1); // tests.md §5 Q3
    approx(st.v[0].position, 0.05, 1e-9);
    drop(st);
    let l = logs();
    assert!(has(&l, Level::Warning, "[SEQ] entropy first: ENTROPY filled 0.05 (~$5.00) is below LIGHTER's minimum $10 — kept as dust"));
    assert!(has(&l, Level::Info, "[SEQ] entropy first: ENTROPY filled 0.05/0.74 -> LIGHTER skipped-below-min"));
}

/// test_review_group3.py:35
#[test]
fn a_slice_where_nothing_filled_does_not_reset_errors_or_count_a_trade() {
    let _g = begin();
    let t = build(&[("miss", false)], &[], "  entropy_first: true");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    t.eng.st.borrow_mut().consec_errors = 2;
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let st = t.eng.st.borrow();
    assert_eq!(st.consec_errors, 2);
    assert_eq!(st.trades, 0);
}

// =============================================================================================
// §2.6.7 chase / close gap
// =============================================================================================

/// test_engine_review.py:65 (gather path, not entropy-first)
#[test]
fn unresolved_chase_hands_the_pair_to_reconcile() {
    let _g = begin();
    let t = build(&[("fill", true)], &[("miss", false), ("timeout", true)], "");
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        run_locked(&t.eng, b, s, p).await;
    });
    assert!(ro_sends(&t.e).is_empty() && ro_sends(&t.h).is_empty());
    assert!(t.eng.reconcile_evt.is_set());
    let st = t.eng.st.borrow();
    assert!(st.unresolved_ts[VenueId::Hedge.idx()].is_some());
    assert_eq!(st.one_leg_events, 0);
    assert_eq!(st.consec_errors, 1);
    assert_eq!(st.recent_trades.back().map(|r| r.status.clone()), Some("canceled-too-much-slippage+chase-unresolved/filled".to_string()));
    approx(st.v[1].position, 0.0, 1e-12);
    approx(t.h.chain.get(), 4.9995, 1e-9);
    let hs = t.h.sent();
    approx(hs[0].limit, 100.03, 1e-12);
    approx(hs[1].limit, 100.04, 1e-12);
}

/// test_engine_review.py:336
#[test]
fn chase_limit_keeps_the_hurdle_not_zero_premium() {
    let _g = begin();
    let mut cfg = make_cfg(90.0, 10.0, 10.0, "");
    cfg.chase_attempts = 1;
    cfg.chase_giveback_bps = 1.0;
    let t = engine(
        cfg,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("miss", false), ("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("fill", true)]),
    );
    t.e.set_book(101.00, 101.02);
    t.h.set_book(99.98, 100.00);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert!(b == VenueId::Hedge && s == VenueId::Entropy);
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let es = t.e.sent();
    assert_eq!(es.iter().map(|x| x.side).collect::<Vec<_>>(), vec!["SELL", "SELL"]);
    approx(es[0].limit, 100.9798, 1e-12);
    approx(es[1].limit, 100.9697, 1e-12);
    approx(t.h.sent()[0].limit, 100.02, 1e-12);
    let st = t.eng.st.borrow();
    assert_eq!(st.recent_trades.back().map(|r| r.status.clone()), Some("filled/canceled-too-much-slippage+chase".to_string()));
    approx(st.total_fill_edge, 4.7485, 1e-9);
    assert_eq!(st.trades, 1);
    drop(st);
    let l = logs();
    assert!(has(&l, Level::Warning, "[CHASE] ENTROPY SELL 5 @100.9697 (limit 100.97): filled 5"));
}

/// test_engine_review.py:357
#[test]
fn reducing_chase_never_passes_the_no_loss_bound() {
    let _g = begin();
    let mut cfg = make_cfg(-14.0, 2.0, 2.0, "");
    cfg.no_loss_exit = true;
    cfg.no_loss_unwind = false; // the older close-gap path
    cfg.exit_min_edge_bps = 0.5;
    cfg.chase_attempts = 1;
    cfg.chase_giveback_bps = 1.0;
    cfg.leg_slippage_bps = 2.0;
    cfg.hedge_leg_slippage_bps = 2.0;
    let t = engine(
        cfg,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("miss", false), ("fill", true)]),
    );
    t.e.set_book(99.90, 99.92);
    t.h.set_book(99.98, 100.00);
    set_pos(&t, 1.0, -1.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 1.0, prem: -20.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert_eq!(s, VenueId::Entropy);
    let (buy_bound, _) = t.eng.leg_bounds(b, s, &p);
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let hs = t.h.sent();
    assert_eq!(hs.iter().map(|x| x.side).collect::<Vec<_>>(), vec!["BUY", "BUY"]);
    assert!(hs[1].limit <= buy_bound + 1e-9);
    approx(hs[1].limit, 100.02, 1e-12);
    let st = t.eng.st.borrow();
    assert!(st.lots.is_empty());
    assert_eq!(st.lots_side, 1); // tests.md Q15
    approx(st.total_fill_edge, -0.14, 1e-9);
}

/// test_review_chase.py:37
#[test]
fn tp_close_lighter_miss_is_chased_within_the_no_loss_bound() {
    let _g = begin();
    let mut cfg = make_cfg(-40.0, 20.0, 20.0, "  entropy_first: true");
    cfg.no_loss_exit = true;
    cfg.no_loss_unwind = false; // the older close-gap path
    cfg.exit_min_edge_bps = 0.5;
    cfg.take_profit_bps = 10.0;
    cfg.leg_slippage_bps = 2.0;
    cfg.hedge_leg_slippage_bps = 8.0;
    cfg.hedge_slippage_bps = 10.0;
    cfg.chase_attempts = 2;
    cfg.chase_giveback_bps = 1.0;
    cfg.inventory_scale_bps = 0.0;
    let t = engine(
        cfg,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("miss", false), ("fill", true), ("fill", true)]),
    );
    t.e.set_book(99.70, 99.71);
    t.h.set_book(99.99, 100.00);
    set_pos(&t, 2.0, -2.0);
    t.e.chain.set(2.0);
    t.h.chain.set(-2.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 1.0, prem: -60.0, h: LotH::Px(100.0) }, Lot { qty: 1.0, prem: -10.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    let buy_bound = run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        assert!(b == VenueId::Hedge && s == VenueId::Entropy);
        assert_eq!(t.eng.plan(b, s, 500.0).1.as_str(), "no_edge");
        let (bb, _) = t.eng.leg_bounds(b, s, &p);
        run_locked(&t.eng, b, s, p).await;
        bb
    });
    assert!(t.h.book.borrow().best_ask().unwrap_or(f64::MAX) <= buy_bound);
    let chase: Vec<f64> = t.h.sent().iter().skip(1).filter(|x| !x.ro).map(|x| x.limit).collect();
    assert!(!chase.is_empty(), "no chase: {:?}", t.h.sent());
    assert!(chase.iter().all(|l| *l <= buy_bound + 1e-9));
    approx(chase[0], 100.08, 1e-12);
    let st = t.eng.st.borrow();
    assert_eq!(st.one_leg_events, 0);
    assert_eq!(st.lots, vec![Lot { qty: 1.0, prem: -10.0, h: LotH::Px(100.0) }]);
}

/// review_helpers.build with BV venues.
fn bv_build(midline: f64, upper: f64, lower: f64, extra: &str, f: impl FnOnce(&mut Config)) -> T {
    let mut cfg = make_cfg(midline, upper, lower, extra);
    f(&mut cfg);
    engine(cfg, TV::bv(VenueId::Entropy, "ENTROPY", VenueKind::Hl, 0.9), TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0))
}

fn partial_close(e_bid: f64) -> T {
    let t = bv_build(-40.0, 20.0, 20.0, "  entropy_first: true", |c| {
        c.no_loss_exit = true;
        c.no_loss_unwind = false; // the older close-gap path
        c.exit_min_edge_bps = 0.5;
        c.take_profit_bps = 10.0;
        c.leg_slippage_bps = 2.0;
        c.hedge_leg_slippage_bps = 8.0;
        c.chase_attempts = 2;
        c.chase_giveback_bps = 1.0;
    });
    set_pos(&t, 5.0, -5.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 5.0, prem: -60.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    t.e.set_levels(&[(e_bid, 1000.0)], &[(e_bid + 0.03, 1000.0)]);
    t.h.set_levels(&[(99.99, 1000.0)], &[(100.00, 1000.0)]);
    t.h.max_fill.set(Some(2.5));
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        assert_eq!(s, VenueId::Entropy);
        run_locked(&t.eng, b, s, p).await;
    });
    t
}

/// test_review_chase.py:77
#[test]
fn band_close_partial_is_chased() {
    let _g = begin();
    let t = partial_close(99.85);
    assert_eq!(t.h.sent().iter().map(|x| x.ro).collect::<Vec<_>>(), vec![false, false]);
    approx(t.h.sent()[0].limit, 100.08, 1e-12);
    approx(t.h.sent()[1].limit, 100.08, 1e-12);
    approx(t.h.sent()[1].qty, 2.5, 1e-12);
    assert_eq!(t.eng.st.borrow().one_leg_events, 0);
    assert!(t.eng.st.borrow().recent_trades.back().is_some_and(|r| r.status == "filled+chase/filled"));
}

/// test_review_chase.py:83
#[test]
fn take_profit_partial_is_chased() {
    let _g = begin();
    let t = partial_close(99.70);
    assert_eq!(t.h.sent().iter().map(|x| x.ro).collect::<Vec<_>>(), vec![false, false]);
    assert_eq!(t.eng.st.borrow().one_leg_events, 0);
}

fn opening(move_bps: f64, giveback: f64) -> T {
    let t = bv_build(0.0, 20.0, 20.0, "  entropy_first: true", |c| {
        c.no_loss_exit = true;
        c.exit_min_edge_bps = 0.5;
        c.leg_slippage_bps = 2.0;
        c.hedge_leg_slippage_bps = 8.0;
        c.chase_attempts = 2;
        c.chase_giveback_bps = giveback;
        c.inventory_scale_bps = 0.0;
    });
    t.e.set_levels(&[(101.00, 1000.0)], &[(101.03, 1000.0)]);
    t.h.set_levels(&[(99.98, 1000.0)], &[(100.00, 1000.0)]);
    let n = Rc::new(Cell::new(0));
    let n2 = Rc::clone(&n);
    *t.h.on_send.borrow_mut() = Some(Box::new(move |v: &TV, _is_buy, _qty, limit| {
        n2.set(n2.get() + 1);
        if n2.get() == 1 {
            // the arb leg: the ask runs past its bound
            let px = limit * (1.0 + move_bps / 1e4);
            v.set_levels(&[(px - 0.02, 1000.0)], &[(px, 1000.0)]);
        }
    }));
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        assert!(b == VenueId::Hedge && s == VenueId::Entropy);
        run_locked(&t.eng, b, s, p).await;
    });
    t
}

/// test_review_chase.py:121
#[test]
fn opening_chase_reaches_past_the_original_bound_by_the_giveback() {
    let _g = begin();
    let t = opening(5.0, 8.0);
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].filled > 0.0, "{hs:?}");
    approx(hs[0].limit, 100.08, 1e-12);
    approx(hs[1].limit, 100.16, 1e-12);
    approx(hs[1].avg.unwrap_or(0.0), 100.13004, 1e-9);
    approx(t.e.sent()[0].limit, 100.9798, 1e-12);
    assert_eq!(t.eng.st.borrow().one_leg_events, 0);
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
    let st = t.eng.st.borrow();
    assert_eq!(st.lots.len(), 1);
    approx(st.lots[0].qty, 5.0, 1e-9);
    approx(st.lots[0].prem, 86.883017, 1e-5);
    approx(st.lots[0].h.get().unwrap_or(0.0), 100.13004, 1e-9);
}

/// test_review_chase.py:128
#[test]
fn opening_chase_stops_at_the_giveback() {
    let _g = begin();
    let t = opening(12.0, 8.0);
    let plain: Vec<Sent> = t.h.sent().into_iter().filter(|x| !x.ro).collect();
    assert_eq!(plain.len(), 1, "{:?}", t.h.sent());
    let st = t.eng.st.borrow();
    assert_eq!(st.one_leg_events, 1);
    assert_eq!(st.hedges, 1);
    drop(st);
    approx(pos(&t, VenueId::Entropy), 0.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), 0.0, 1e-9);
    let ro = ro_sends(&t.e);
    assert_eq!(ro.len(), 1);
    assert_eq!(ro[0].side, "BUY");
    approx(ro[0].limit, 101.1311, 1e-12);
    let l = logs();
    assert!(has(&l, Level::Error, "[ONE-LEG] sell_entropy: buy filled 0, sell filled 5 (1/3 in the last hour, 1 this session)"));
    assert!(has(&l, Level::Warning, "[HEDGE] net -5 — BUY 5 on ENTROPY @101.131"));
    assert!(has(&l, Level::Info, "[HEDGE SETTLED] ENTROPY filled 5/5"));
    assert!(pos_of(&l, "[ONE-LEG]") < pos_of(&l, "[HEDGE] net"));
}

/// test_review_B_2.py:15 — the close gap is REVERTED (still counted as a one-leg: Q2).
#[test]
fn one_legged_close_is_reverted_not_completed_at_a_loss() {
    let _g = begin();
    let t = bv_build(-50.0, 20.0, 20.0, "  entropy_first: true", |c| {
        c.no_loss_exit = true;
        c.no_loss_unwind = false; // the older close-gap path
        c.exit_min_edge_bps = 0.5;
        c.leg_slippage_bps = 2.0;
        c.hedge_leg_slippage_bps = 8.0;
        c.hedge_slippage_bps = 10.0;
        c.chase_attempts = 2;
        c.chase_giveback_bps = 1.0;
    });
    set_pos(&t, 5.0, -5.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 5.0, prem: -60.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    t.e.set_levels(&[(99.75, 1000.0)], &[(99.80, 1000.0)]);
    t.h.set_levels(&[(99.99, 1000.0)], &[(100.00, 1000.0)]);
    let jumped = Rc::new(Cell::new(false));
    let j2 = Rc::clone(&jumped);
    *t.h.on_send.borrow_mut() = Some(Box::new(move |v: &TV, is_buy, _q, _l| {
        if is_buy && !j2.get() {
            v.set_levels(&[(100.49, 1000.0)], &[(100.50, 1000.0)]);
            j2.set(true);
        }
    }));
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        assert!(s == VenueId::Entropy && b == VenueId::Hedge && (p.qty - 5.0).abs() < 1e-9);
        run_locked(&t.eng, b, s, p).await;
    });
    assert!(ro_sends(&t.h).is_empty(), "{:?}", t.h.sent());
    approx(pos(&t, VenueId::Entropy), 5.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), -5.0, 1e-9);
    {
        let st = t.eng.st.borrow();
        assert_eq!(st.lots, vec![Lot { qty: 5.0, prem: -60.0, h: LotH::Px(100.0) }]);
        assert_eq!(st.one_leg_events, 1);
        assert_eq!(st.consec_errors, 0);
    }
    let es = t.e.sent();
    approx(es[0].limit, 99.7301, 1e-12);
    let bought: Vec<&Sent> = es.iter().filter(|x| x.side == "BUY" && x.filled > 0.0).collect();
    assert_eq!(bought.len(), 1);
    approx(bought[0].limit, 99.8998, 1e-12); // touch 99.80 + hedge_slippage_bps (10), was + leg_slippage_bps (2) = 99.82
    let sold: f64 = es.iter().filter(|x| x.side == "SELL" && x.filled > 0.0).map(|x| x.filled * x.avg.unwrap_or(0.0)).sum();
    let cost = bought.iter().map(|x| x.filled * x.avg.unwrap_or(0.0)).sum::<f64>() - sold;
    assert!((0.0..5.0 * 100.0 * 10e-4).contains(&cost), "{cost}");
    let l = logs();
    assert!(has(&l, Level::Warning, "[NO-LOSS] reverted 5 on ENTROPY @99.8: completing the close would have been a loss; the original lots are kept"));
    assert!(has(&l, Level::Error, "[ONE-LEG] sell_entropy"));
    assert!(!l.iter().any(|x| x.contains("forced completion")));
}

/// tests.md §6: close-gap step 1 (completion still no-loss) — new test.
#[test]
fn close_gap_completes_when_still_no_loss() {
    let _g = begin();
    let t = bv_build(-50.0, 20.0, 20.0, "  entropy_first: true", |c| {
        c.no_loss_exit = true;
        c.no_loss_unwind = false; // the older close-gap path
        c.exit_min_edge_bps = 0.5;
        c.leg_slippage_bps = 2.0;
        c.hedge_leg_slippage_bps = 8.0;
        c.hedge_slippage_bps = 10.0;
        c.chase_attempts = 0;
    });
    set_pos(&t, 5.0, -5.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 5.0, prem: -60.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    t.e.set_levels(&[(99.75, 1000.0)], &[(99.80, 1000.0)]);
    t.h.set_levels(&[(99.99, 1000.0)], &[(100.00, 1000.0)]);
    t.h.max_fill.set(Some(0.0)); // the arb leg misses entirely
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        run_locked(&t.eng, b, s, p).await;
    });
    let ro = ro_sends(&t.h);
    assert_eq!(ro.len(), 1, "{:?}", t.h.sent());
    approx(ro[0].limit, 100.1, 1e-12); // ceil4(100.00 * 1.001)
    approx(pos(&t, VenueId::Hedge), 0.0, 1e-9);
    approx(pos(&t, VenueId::Entropy), 0.0, 1e-9);
    assert!(t.eng.st.borrow().lots.is_empty());
    assert!(!t.eng.st.borrow().lots_hold);
    assert!(has(&logs(), Level::Warning, "[NO-LOSS] completed the close gap: LIGHTER BUY 5 @100, exit -35.0 bps still no-loss"));
}

// =============================================================================================
// execution.no_loss_unwind: the Python `_nl_unwind` / `_nl_chase_limit` (test_engine_review.py:400-760)
// =============================================================================================

/// test_engine_review._close_engine (slip 0/0, hedge_slippage_bps 10) with `no_loss_unwind: true`: a lot
/// of 1.0 at `lot_entry` (hedge 100), long (positions +1/-1) unless `short`. Books are (bid, ask).
fn nl_close_engine(lot_entry: f64, e_book: (f64, f64), h_book: (f64, f64), e_script: &[(&'static str, bool)], h_script: &[(&'static str, bool)], short: bool) -> T {
    let extra = if short { "  no_loss_unwind: true\n  entropy_first: true" } else { "  no_loss_unwind: true" };
    let mut cfg = make_cfg(if short { 14.0 } else { -14.0 }, 2.0, 2.0, extra);
    assert!(cfg.no_loss_unwind);
    cfg.no_loss_exit = true;
    cfg.exit_min_edge_bps = 0.5;
    cfg.chase_attempts = 1;
    cfg.chase_giveback_bps = 1.0;
    cfg.leg_slippage_bps = 0.0;
    cfg.hedge_leg_slippage_bps = 0.0;
    cfg.hedge_slippage_bps = 10.0;
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, e_script), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, h_script));
    t.e.set_book(e_book.0, e_book.1);
    t.h.set_book(h_book.0, h_book.1);
    let side = if short { -1.0 } else { 1.0 };
    set_pos(&t, side, -side);
    t.e.chain.set(side);
    t.h.chain.set(-side);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 1.0, prem: lot_entry, h: LotH::Px(100.0) }];
        st.lots_side = side as i64;
    }
    t
}

/// `_run_locked(eng, _lighter_jumps(...))`: plan, then the Lighter book jumps (and Entropy's goes blind if
/// `e_blind`), then execute + hedge. Returns the planned qty.
fn nl_run(t: &T, h_jump: Option<(f64, f64)>, e_blind: bool) -> f64 {
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        if let Some((bid, ask)) = h_jump {
            t.h.set_book(bid, ask);
        }
        if e_blind {
            t.e.book.borrow_mut().alive_ts = 0.0;
        }
        let q = p.qty;
        run_locked(&t.eng, b, s, p).await;
        q
    })
}

fn sides(v: &TV) -> Vec<&'static str> {
    v.sent().iter().map(|x| x.side).collect()
}

/// test_engine_review.py:472 — the Entropy sell is bought back on Entropy, the lot stays open.
#[test]
fn nl_close_one_leg_is_unwound_not_completed_at_a_loss() {
    let _g = begin();
    assert!(make_cfg(0.0, 1.0, 1.0, "").no_loss_unwind); // on by default, like the Python engine
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true), ("fill", true)], &[("miss", false)], false);
    let q = nl_run(&t, Some((100.28, 100.30)), false);
    assert_eq!(sides(&t.h), vec!["BUY"]); // the arb leg only
    let es = t.e.sent();
    assert_eq!(es.len(), 2, "{es:?}");
    assert!(es[0].side == "SELL" && es[1].side == "BUY" && es[1].qty == q && !es[1].ro, "{es:?}");
    approx(es[1].limit, pyfmt::py_round(99.92 * 1.001, 4), 1e-9);
    approx(pos(&t, VenueId::Entropy), 1.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), -1.0, 1e-9);
    let st = t.eng.st.borrow();
    assert_eq!(st.lots, vec![Lot { qty: 1.0, prem: -11.2, h: LotH::Px(100.0) }]);
    assert_eq!(st.one_leg_events, 1);
    assert_eq!(st.recent_trades.back().map(|r| r.status.clone()), Some("canceled-too-much-slippage/filled+unwind".to_string()));
    drop(st);
    let l = logs();
    let qs = pyfmt::fmt_g(q, 6);
    let line = format!("[UNWIND] no-loss close: LIGHTER cannot complete it in profit — BUY {qs} back on ENTROPY @100.0199 (limit 100.02): filled {qs} (filled)");
    assert!(has(&l, Level::Warning, &line), "{l:?}");
    assert!(!l.iter().any(|x| x.contains("[NO-LOSS] reverted") || x.contains("[HEDGE] net")), "{l:?}");
}

/// test_engine_review.py:493 — short close entropy-first: the Lighter sell misses, SELL back on Entropy.
#[test]
fn nl_close_one_leg_is_unwound_short_entropy_first() {
    let _g = begin();
    let t = nl_close_engine(11.2, (100.08, 100.10), (100.00, 100.02), &[("fill", true), ("fill", true)], &[("miss", false)], true);
    let q = nl_run(&t, Some((99.70, 99.72)), false);
    assert_eq!(sides(&t.h), vec!["SELL"]);
    let es = t.e.sent();
    assert!(es.len() == 2 && es[0].side == "BUY" && es[1].side == "SELL" && es[1].qty == q && !es[1].ro, "{es:?}");
    approx(es[1].limit, pyfmt::py_round(100.08 * 0.999, 4), 1e-9);
    approx(pos(&t, VenueId::Entropy), -1.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), 1.0, 1e-9);
    assert_eq!(t.eng.st.borrow().lots, vec![Lot { qty: 1.0, prem: 11.2, h: LotH::Px(100.0) }]);
}

/// test_engine_review.py:513 — a lagging leg that completes in profit at its touch is left to the hedger.
#[test]
fn nl_close_one_leg_that_completes_in_profit_is_still_completed() {
    let _g = begin();
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true)], &[("miss", false), ("fill", true)], false);
    t.eng.cfg.borrow_mut().chase_attempts = 0;
    let q = nl_run(&t, None, false);
    assert_eq!(sides(&t.e), vec!["SELL"]);
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].side == "BUY" && hs[1].qty == q && hs[1].ro, "{hs:?}");
    approx(pos(&t, VenueId::Entropy), 1.0 - q, 1e-9);
    approx(pos(&t, VenueId::Hedge), -1.0 + q, 1e-9);
    assert!(!logs().iter().any(|x| x.contains("[UNWIND]")));
}

/// test_engine_review.py:525 — the unwind IOC misses: the hedger still repairs the net (never naked).
#[test]
fn nl_close_unwind_that_misses_falls_back_to_the_hedge() {
    let _g = begin();
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true), ("miss", false)], &[("miss", false), ("fill", true)], false);
    let q = nl_run(&t, Some((100.28, 100.30)), false);
    let es = t.e.sent();
    assert!(es.len() == 2 && es[1].side == "BUY" && es[1].qty == q && !es[1].ro, "{es:?}");
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].side == "BUY" && hs[1].qty == q && hs[1].ro, "{hs:?}");
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
}

/// test_engine_review.py:537 — the unwind times out (filled on chain): reconcile decides, no hedge.
#[test]
fn nl_close_unresolved_unwind_is_not_hedged() {
    let _g = begin();
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true), ("timeout", true)], &[("miss", false)], false);
    let q = nl_run(&t, Some((100.28, 100.30)), false);
    let es = t.e.sent();
    assert!(es.len() == 2 && es[1].side == "BUY" && es[1].qty == q && !es[1].ro, "{es:?}");
    assert_eq!(sides(&t.h), vec!["BUY"]); // the arb leg only
    assert!(t.eng.st.borrow().unresolved_ts[VenueId::Entropy.idx()].is_some());
    assert!(t.eng.reconcile_evt.is_set());
    approx(t.e.chain.get() + t.h.chain.get(), 0.0, 1e-9); // hedged on chain
    assert!(has(&logs(), Level::Error, "[UNWIND] ENTROPY: unresolved — reconcile decides"));
}

/// test_engine_review.py:578 — no unwind on a blind (stale) filled venue: the hedger repairs on Lighter.
#[test]
fn nl_close_no_unwind_on_a_stale_filled_venue() {
    let _g = begin();
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true), ("fill", true)], &[("miss", false), ("fill", true)], false);
    let q = nl_run(&t, Some((100.28, 100.30)), true);
    assert_eq!(sides(&t.e), vec!["SELL"]);
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].side == "BUY" && hs[1].qty == q && hs[1].ro, "{hs:?}");
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
}

/// test_engine_review.py:727 (sell-side pricing) — the Lighter SELL lags on a short close; its bid 99.94 is
/// below the no-loss price (~99.993) priced against the FILLED Entropy buy: no chase, the buy is sold back.
#[test]
fn nl_sell_chase_prices_the_lagging_leg_against_the_filled_leg() {
    let _g = begin();
    let t = nl_close_engine(11.2, (100.08, 100.10), (100.00, 100.02), &[("fill", true), ("fill", true)], &[("miss", false), ("fill", true)], true);
    nl_run(&t, Some((99.94, 99.96)), false);
    let hs = t.h.sent();
    assert!(hs.len() == 1 && hs[0].side == "SELL" && hs[0].qty == 1.0, "{hs:?}"); // no chase
    let es = t.e.sent();
    assert!(es.len() == 2 && es[1].side == "SELL" && es[1].qty == 1.0, "{es:?}"); // unwound
    approx(pos(&t, VenueId::Entropy), -1.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), 1.0, 1e-9);
    assert_eq!(t.eng.st.borrow().lots, vec![Lot { qty: 1.0, prem: 11.2, h: LotH::Px(100.0) }]);
}

/// The no-loss chase limit (`_nl_chase_limit`): the lagging Lighter buy may pay up to the price where the
/// lot (-11.2) still closes at >= 0.5 bps against the Entropy fill 99.90 (h = 99.90 / (1 - 10.7e-4)
/// = 100.00700...), rounded; an ask inside it is chased and the close completes, no unwind.
#[test]
fn nl_buy_chase_is_sent_at_the_no_loss_limit() {
    let _g = begin();
    let t = nl_close_engine(-11.2, (99.90, 99.92), (99.98, 100.00), &[("fill", true)], &[("miss", false), ("fill", true)], false);
    let q = nl_run(&t, Some((99.99, 100.005)), false);
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].side == "BUY" && hs[1].qty == q && !hs[1].ro, "{hs:?}");
    approx(hs[1].limit, 100.007, 1e-12);
    assert_eq!(sides(&t.e), vec!["SELL"]);
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
    assert_eq!(t.eng.st.borrow().one_leg_events, 0);
    assert!(!logs().iter().any(|x| x.contains("[UNWIND]")));
}

/// The sell-side mirror: the lagging Lighter SELL of a short close may sell down to the no-loss price
/// against the FILLED Entropy buy 100.10 (lot +11.2: 99.99300...), below the 100.00 send bound; a bid at
/// 99.995 is chased and the close completes.
#[test]
fn nl_sell_chase_is_sent_at_the_no_loss_limit() {
    let _g = begin();
    let t = nl_close_engine(11.2, (100.08, 100.10), (100.00, 100.02), &[("fill", true)], &[("miss", false), ("fill", true)], true);
    nl_run(&t, Some((99.995, 100.01)), false);
    let hs = t.h.sent();
    assert!(hs.len() == 2 && hs[1].side == "SELL" && hs[1].qty == 1.0 && !hs[1].ro, "{hs:?}");
    approx(hs[1].limit, 99.993, 1e-12);
    assert_eq!(sides(&t.e), vec!["BUY"]);
    approx(pos(&t, VenueId::Entropy), 0.0, 1e-9);
    approx(pos(&t, VenueId::Hedge), 0.0, 1e-9);
    assert!(t.eng.st.borrow().lots.is_empty());
}

// =============================================================================================
// no-loss closes decided at plan, sent with bounds that cannot fill at a loss (Python `_reduce_bounds`,
// `_close_limit(cap_px=...)`, `_scan_need`; test_engine_review.py:416-433, 801-826, 1049-1087)
// =============================================================================================

/// test_engine_review._close_engine: a long lot of 1.0 at `lot_entry` (hedge `lot_h`); books are (bid, ask).
fn close_engine(lot_entry: f64, lot_h: f64, e_book: (f64, f64), h_book: (f64, f64), slip_e: f64, slip_h: f64, e: TV, h: TV, extra: &str, midline: f64, band: f64) -> T {
    let mut cfg = make_cfg(midline, band, band, extra);
    cfg.no_loss_exit = true;
    cfg.exit_min_edge_bps = 0.5;
    cfg.chase_attempts = 1;
    cfg.chase_giveback_bps = 1.0;
    cfg.leg_slippage_bps = slip_e;
    cfg.hedge_leg_slippage_bps = slip_h;
    let t = engine(cfg, e, h);
    t.e.set_book(e_book.0, e_book.1);
    t.h.set_book(h_book.0, h_book.1);
    set_pos(&t, 1.0, -1.0);
    t.e.chain.set(1.0);
    t.h.chain.set(-1.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 1.0, prem: lot_entry, h: LotH::Px(lot_h) }];
        st.lots_side = 1;
    }
    t
}

/// Worst per-lot profit (bps, the engine's own formula) closing `lots` at `e_px` / `h_px` (`_pnl_at`).
fn pnl_at(t: &T, lots: &[Lot], e_px: f64, h_px: f64) -> f64 {
    let exit = (e_px / h_px - 1.0) * 1e4;
    lots.iter().map(|l| t.eng.lot_profit_bps(l.prem, exit, l.h.get(), Some(h_px))).fold(f64::INFINITY, f64::min)
}

/// test_engine_review.py:416 — the Entropy sell fills, the Lighter buy misses: the chase pays up to the price
/// where the closed pair still makes >= 0.5 bps given the Entropy fill, and no further.
#[test]
fn reducing_chase_keeps_the_close_in_profit() {
    let _g = begin();
    let t = close_engine(
        -20.0,
        100.0,
        (99.90, 99.92),
        (99.98, 100.00),
        2.0,
        2.0,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("miss", false), ("fill", true)]),
        "",
        -14.0,
        2.0,
    );
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert_eq!(s, VenueId::Entropy);
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let hs = t.h.sent();
    assert_eq!(hs.iter().map(|x| x.side).collect::<Vec<_>>(), vec!["BUY", "BUY"]);
    let (e_fill, chase) = (t.e.sent()[0].limit, hs[1].limit);
    let lots = [Lot { qty: 1.0, prem: -20.0, h: LotH::Px(100.0) }];
    assert!(pnl_at(&t, &lots, e_fill, chase) >= 0.5 - 0.01);
    // ...and it really used the room: one more 1e-4 step would be below 0.5
    assert!(pnl_at(&t, &lots, e_fill, chase + 2e-4) < 0.5);
}

/// A long lot at -20
/// closing at -10 (+10 at plan) with 2 + 8 bps of slippage. Judged at the full bounds (old Rust) it was
/// blocked; now it is sent, both legs at bounds shrunk so that fills at BOTH still make >= 0.5 bps.
#[test]
fn no_loss_close_is_sent_at_the_reduced_bounds() {
    let _g = begin();
    let t = close_engine(
        -20.0,
        100.0,
        (99.90, 99.92),
        (99.98, 100.00),
        2.0,
        8.0,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("fill", true)]),
        "",
        -14.0,
        2.0,
    );
    let (b, s, p) = scan_plan(&t.eng).expect("decided at plan: not blocked");
    assert!(b == VenueId::Hedge && s == VenueId::Entropy);
    let normal = t.eng.leg_bounds(b, s, &p);
    let rb = t.eng.reduce_bounds(b, s, &p, None).expect("bounds");
    assert!(rb.0 < normal.0 && rb.1 >= normal.1);
    let lots = t.eng.st.borrow().lots.clone();
    assert!(pnl_at(&t, &lots, normal.1, normal.0) < 0.5); // the full bounds could fill at a loss
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let (e_lim, h_lim) = (t.e.sent()[0].limit, t.h.sent()[0].limit);
    approx(e_lim, rb.1, 1e-12);
    approx(h_lim, rb.0, 1e-12);
    assert!(pnl_at(&t, &lots, e_lim, h_lim) >= 0.5 - 1e-6); // V fills AT the limit: the worst case
    assert!(t.eng.st.borrow().lots.is_empty());
}

/// `_reduce_bounds` is None (the lots moved since the scan): `[NO-LOSS] ... not sent`, nothing sent.
#[test]
fn no_loss_close_that_no_longer_closes_a_lot_is_not_sent() {
    let _g = begin();
    let t = close_engine(
        -20.0,
        100.0,
        (99.90, 99.92),
        (99.98, 100.00),
        2.0,
        8.0,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]),
        "",
        -14.0,
        2.0,
    );
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    t.eng.st.borrow_mut().lots = vec![Lot { qty: 1.0, prem: -5.0, h: LotH::Px(100.0) }];
    assert!(!run(t.eng.execute(b, s, p, ctx())).expect("execute"));
    assert!(t.e.sent().is_empty() && t.h.sent().is_empty());
    assert!(has(&logs(), Level::Info, "[NO-LOSS] sell_entropy: the plan no longer closes a lot in profit — not sent"));
}

/// test_engine_review.py:801 — a long lot at -5.0 closing at about -0.6 (band +-1 around -2.2): +4.2
/// bps at plan after fees, far less than 2 + 8 bps of slippage. The split bounds are tight; Entropy then
/// fills AT plan, so the Lighter leg may use the rest of the no-loss room, never past its normal bound.
#[test]
fn entropy_first_close_sets_the_hedge_limit_from_the_entropy_fill() {
    let _g = begin();
    // VAtBook: fills at the touch when the limit allows (a fill AT the plan price)
    let at_book: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        let touch = {
            let b = tv.book.borrow();
            if is_buy {
                b.best_ask()
            } else {
                b.best_bid()
            }
        }
        .expect("touch");
        let ok = if is_buy { touch <= limit } else { touch >= limit };
        let f = if ok { qty } else { 0.0 };
        tv.record(is_buy, qty, limit, ro, "", f, ok.then_some(touch));
        SendResult { status: if ok { "filled" } else { "canceled" }.into(), filled_base: f, avg_px: ok.then_some(touch), err: None, unresolved: false, coi: None }
    });
    let mut e = TV::base(VenueId::Entropy, "ENTROPY", VenueKind::Hl, PxMode::Round4, Mode::Custom(at_book));
    e.fee = 0.1;
    let t = close_engine(
        -5.0,
        170.0,
        (170.00, 170.01),
        (170.00, 170.01),
        2.0,
        8.0,
        e,
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("fill", true)]),
        "  entropy_first: true",
        -2.2,
        1.0,
    );
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert!(s == VenueId::Entropy && b == VenueId::Hedge);
    let normal = t.eng.leg_bounds(b, s, &p);
    let scaled = t.eng.reduce_bounds(b, s, &p, None).expect("bounds");
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    assert!(scaled.0 < normal.0); // the split is tighter than normal
    approx(t.e.sent()[0].limit, scaled.1, 1e-12);
    let h_lim = t.h.sent()[0].limit;
    let lots = [Lot { qty: 1.0, prem: -5.0, h: LotH::Px(170.0) }];
    assert!(pnl_at(&t, &lots, 170.00, h_lim) >= 0.5 - 0.01);
    assert!(scaled.0 + 1e-4 < h_lim && h_lim <= normal.0 + 1.5e-4, "{scaled:?} {h_lim} {normal:?}"); // looser than the split, never past normal
}

/// test_engine_review.py:1060 — midline -4, band 2 (band exit -2); a long lot at -15 closes by take-profit
/// at -5 (+9.8 after fees). `_evaluate` hands max(exit_min_edge, take_profit) to `_execute`, whose send
/// bounds keep >= +8 at the worst fill (the normal 2 + 4 bp bounds would keep only +3.8).
#[test]
fn take_profit_close_is_sent_with_bounds_that_keep_the_take_profit() {
    let _g = begin();
    let mut e = TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]);
    e.fee = 0.1;
    let t = close_engine(
        -15.0,
        100.0,
        (99.95, 99.97),
        (99.98, 100.00),
        2.0,
        4.0,
        e,
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("fill", true)]),
        "",
        -4.0,
        2.0,
    );
    t.eng.cfg.borrow_mut().take_profit_bps = 8.0;
    run(async {
        let _ = t.eng.scan(clock::now()); // arms the direction
        t.eng.evaluate().await.expect("evaluate");
    });
    let (es, hs) = (t.e.sent(), t.h.sent());
    assert!(es.len() == 1 && es[0].side == "SELL" && hs.len() == 1 && hs[0].side == "BUY", "{es:?} {hs:?}");
    let lots = [Lot { qty: 1.0, prem: -15.0, h: LotH::Px(100.0) }];
    assert!(pnl_at(&t, &lots, es[0].limit, hs[0].limit) >= 8.0 - 0.01);
    let normal = (pyfmt::py_round(99.95 * (1.0 - 2e-4), 4), pyfmt::py_round(100.00 * (1.0 + 4e-4), 4));
    assert!(pnl_at(&t, &lots, normal.0, normal.1) < 8.0);
    assert!(has(&logs(), Level::Info, "[TP] sell_entropy: take-profit close sent, qty 1, worst lot +9.8 bps at plan, >= +8.0 bps at the send bounds"));
}

// =============================================================================================
// §2.6.7 / §4 error accounting
// =============================================================================================

fn reject_send(err: &'static str) -> SendFn {
    Box::new(move |tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "reject", 0.0, None);
        SendResult { status: "send-failed".into(), filled_base: 0.0, avg_px: None, err: Some(err.into()), unresolved: false, coi: None }
    })
}

/// test_engine_review.py:385
#[test]
fn one_leg_from_a_rejected_send_counts_as_an_error() {
    let _g = begin();
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Round4, Mode::Custom(reject_send("tx rejected code=21706 msg=invalid order")));
    let t = build_h(&[("fill", true)], h, "");
    t.eng.cfg.borrow_mut().chase_attempts = 0;
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    assert_eq!(t.eng.st.borrow().one_leg_events, 1);
    assert_eq!(t.eng.st.borrow().consec_errors, 1);
    let l = logs();
    assert!(has(&l, Level::Error, "[LIGHTER] buy leg: tx rejected code=21706 msg=invalid order"));
    assert!(has(&l, Level::Error, "[ONE-LEG] sell_entropy: buy filled 0, sell filled 4.9995 (1/3 in the last hour, 1 this session)"));

    // a plain IOC miss (no err) stays a normal one-leg
    let t2 = build(&[("fill", true)], &[("miss", false)], "");
    t2.eng.cfg.borrow_mut().chase_attempts = 0;
    t2.e.set_book(100.14, 100.16);
    t2.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t2.eng).expect("plan");
    run(t2.eng.execute(b, s, p, ctx())).expect("execute");
    assert_eq!(t2.eng.st.borrow().one_leg_events, 1);
    assert_eq!(t2.eng.st.borrow().consec_errors, 0);
}

/// test_review_A_3.py:22
#[test]
fn a3_margin_rejected_hedge_leg_loops_into_the_manual_halt() {
    let _g = begin();
    let margin: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "margin", 0.0, None);
        SendResult { status: "canceled-margin-not-allowed".into(), filled_base: 0.0, avg_px: None, err: None, unresolved: false, coi: None }
    });
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Round4, Mode::Custom(margin));
    let script = vec![("fill", true); 20];
    let t = build_h(&script, h, "  entropy_first: true\n  max_one_leg_events: 15\n  halt_resume_sec: 1800");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    let k = t.eng.cfg.borrow().max_consecutive_errors;
    run(async {
        for _ in 0..(k + 1) {
            t.eng.st.borrow_mut().venue_limited_until = [0.0, 0.0]; // the 10 s pause expired
            let plan = t.eng.plan(VenueId::Entropy, VenueId::Hedge, 500.0).0.expect("plan");
            run_locked(&t.eng, VenueId::Entropy, VenueId::Hedge, plan).await;
        }
    });
    let st = t.eng.st.borrow();
    assert!(st.halted && st.resume_at.is_none(), "consec {} halted {}", st.consec_errors, st.halted);
    let unwinds = ro_sends(&t.e);
    assert_eq!(unwinds.len() as i64, k);
    approx(unwinds[0].limit, 99.8401, 1e-12);
    assert_eq!(st.one_leg_events, k);
    assert_eq!(t.h.sent().len() as i64, k);
    assert_eq!(st.hedges, k);
    drop(st);
    approx(pos(&t, VenueId::Entropy), 0.0, 1e-9);
    let l = logs();
    assert!(has(&l, Level::Warning, "[LIGHTER] margin rejection — collateral exhausted, pausing venue: canceled-margin-not-allowed"));
    assert!(has(&l, Level::Warning, "[LIGHTER] rate limited — trading paused for 10s"));
    assert!(has(&l, Level::Critical, "HALTED after 3 consecutive execution problems — flatten manually and restart / 连续执行异常，引擎已停止，请手动平仓后重启"));
}

/// test_review_A_6.py:22
#[test]
fn a6_consec_error_halt_is_not_auto_resumed() {
    let _g = begin();
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Round4, Mode::Custom(reject_send("tx rejected code=21706 msg=invalid order")));
    let t = build_h(&[("fill", true); 3], h, "  entropy_first: true\n  max_one_leg_events: 15\n  halt_resume_sec: 1800");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    let now = clock::now();
    {
        let max = t.eng.cfg.borrow().max_consecutive_errors;
        let mut st = t.eng.st.borrow_mut();
        st.consec_errors = max - 1;
        for i in 1..15 {
            st.one_leg_ts.push_back(now - 60.0 * i as f64);
        }
    }
    let plan = t.eng.plan(VenueId::Entropy, VenueId::Hedge, 500.0).0.expect("plan");
    run(t.eng.execute(VenueId::Entropy, VenueId::Hedge, plan, ctx())).expect("execute");
    assert!(t.eng.st.borrow().halted);
    assert!(!t.eng.maybe_resume(Some(now + 1801.0)));
    assert!(t.eng.st.borrow().halted);
    let l = logs();
    let a = pos_of(&l, "HALTED after 15 one-leg executions in an hour — resumes in 30 min / 单腿成交次数过多，引擎已停止，30 分钟后自动恢复");
    let b = pos_of(&l, "HALTED after 3 consecutive execution problems");
    assert!(a.is_some() && b.is_some() && a < b, "{l:?}");
}

/// test_review_unknown.py:130 + critic new test 2 (the unwind is reduce-only on Entropy).
#[test]
fn stream_down_hedge_leg_pauses_the_venue_without_counting_an_error() {
    let _g = begin();
    let down: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "down", 0.0, None);
        SendResult::send_failed("STREAM_DOWN: account orders stream not ready")
    });
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Round4, Mode::Custom(down));
    let t = build_h(&[("fill", true), ("fill", true)], h, "  entropy_first: true");
    t.eng.cfg.borrow_mut().chase_attempts = 0;
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        run_locked(&t.eng, b, s, p).await;
    });
    let st = t.eng.st.borrow();
    assert_eq!(st.consec_errors, 0);
    assert_eq!(st.one_leg_events, 1);
    drop(st);
    assert!(t.eng.venue_limited(VenueId::Hedge));
    let ro = ro_sends(&t.e);
    assert_eq!(ro.len(), 1);
    assert_eq!(ro[0].side, "SELL");
    let l = logs();
    assert!(has(&l, Level::Error, "[LIGHTER] sell leg: STREAM_DOWN: account orders stream not ready"));
    assert!(has(&l, Level::Warning, "[LIGHTER] rate limited — trading paused for 10s"));
    assert!(has(&l, Level::Error, "[ONE-LEG] buy_entropy"));
}

/// critic new test 1 (engine-2 C2-1): the unresolved chase re-marks the ORIGINAL coi; the next
/// `_apply_late_settlements` books its fill a second time. Port faithfully.
#[test]
fn unresolved_chase_re_marks_the_original_coi() {
    let _g = begin();
    let n = Rc::new(Cell::new(0));
    let n2 = Rc::clone(&n);
    let send: SendFn = Box::new(move |tv: &TV, is_buy, qty, limit, ro| {
        n2.set(n2.get() + 1);
        if n2.get() == 1 {
            tv.record(is_buy, qty, limit, ro, "partial", 2.0, Some(limit));
            SendResult { status: "canceled-too-much-slippage".into(), filled_base: 2.0, avg_px: Some(limit), err: None, unresolved: false, coi: Some(1) }
        } else {
            tv.record(is_buy, qty, limit, ro, "timeout", 0.0, None);
            SendResult { status: "unknown".into(), filled_base: 0.0, avg_px: None, err: None, unresolved: true, coi: Some(2) }
        }
    });
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Round4, Mode::Custom(send));
    let t = build_h(&[("fill", true)], h, "  entropy_first: true");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert!(b == VenueId::Entropy && s == VenueId::Hedge);
    let qty = p.qty;
    let unresolved = run(t.eng.execute(b, s, p, ctx())).expect("execute");
    assert!(unresolved);
    assert_eq!(t.eng.st.borrow().unresolved_orders[1], vec![(2, false), (1, false)]);
    approx(pos(&t, VenueId::Hedge), -2.0, 1e-12);
    t.h.terminal.borrow_mut().insert(1, TerminalInfo { status: "canceled-too-much-slippage".into(), filled_base: 2.0, filled_quote: 199.94, avg_px: Some(99.97) });
    t.h.terminal.borrow_mut().insert(2, TerminalInfo { status: "filled".into(), filled_base: qty - 2.0, filled_quote: 0.0, avg_px: Some(99.96) });
    let _ = logs();
    t.eng.apply_late_settlements(VenueId::Hedge, clock::now());
    approx(pos(&t, VenueId::Hedge), -2.0 - (qty - 2.0) - 2.0, 1e-9); // coi 1 applied twice
    assert!(!t.eng.outcome_unknown());
    assert!(has(&logs(), Level::Warning, "[LATE SETTLE] LIGHTER coi 1 SELL: canceled-too-much-slippage, filled 2 (outcome was unknown)"));
}

// =============================================================================================
// §2.6.8 hedging
// =============================================================================================

fn fill_send(rec: Rc<RefCell<Vec<(bool, f64, f64, bool)>>>) -> SendFn {
    Box::new(move |_tv: &TV, is_buy, qty, limit, ro| {
        rec.borrow_mut().push((is_buy, qty, limit, ro));
        filled(qty, limit)
    })
}

/// test_engine.py:301
#[test]
fn hedge_flattens_net_split_across_both_legs() {
    let _g = begin();
    let sent = Rc::new(RefCell::new(Vec::new()));
    let mut cfg = make_cfg(0.0, 3.0, 3.0, "");
    cfg.min_order_notional = 11.0;
    let t = engine(
        cfg,
        TV::stub(VenueId::Entropy, "ENTROPY", PxMode::Round(2), fill_send(sent.clone())),
        TV::stub(VenueId::Hedge, "RH", PxMode::Round(2), fill_send(sent.clone())),
    );
    t.e.set_book(177.9, 178.0);
    t.h.set_book(177.8, 177.9);
    set_pos(&t, -0.06, -0.03);
    {
        let mut st = t.eng.st.borrow_mut();
        st.step = 0.01;
        st.min_base = 0.01;
        st.min_notional = 11.0;
    }
    for v in [&t.e, &t.h] {
        v.min_base.set(0.01);
        v.min_quote.set(10.0);
    }
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    let s = sent.borrow();
    assert_eq!(s.len(), 1);
    let (is_buy, qty, limit, ro) = s[0];
    assert!(is_buy && (qty - 0.09).abs() < 1e-9 && !ro);
    approx(limit, 178.18, 1e-12);
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
    assert!(has(&logs(), Level::Warning, "[HEDGE] net -0.09 split across both legs — BUY 0.09 on ENTROPY @178.18 (not reduce-only)"));
}

/// test_engine.py:388
#[test]
fn split_hedge_does_not_double_hedge_while_a_leg_is_in_flight() {
    let _g = begin();
    let sent = Rc::new(RefCell::new(Vec::new()));
    let mut cfg = make_cfg(0.0, 3.0, 3.0, "");
    cfg.min_order_notional = 11.0;
    let t = engine(
        cfg,
        TV::stub(VenueId::Entropy, "ENTROPY", PxMode::Round(1), fill_send(sent.clone())),
        TV::stub(VenueId::Hedge, "RH", PxMode::Round(1), fill_send(sent.clone())),
    );
    t.e.set_book(1598.0, 1598.5);
    t.h.set_book(1598.2, 1598.7);
    set_pos(&t, 0.026, 0.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.step = 0.001;
        st.min_base = 0.001;
        st.min_notional = 11.0;
    }
    for v in [&t.e, &t.h] {
        v.min_base.set(0.001);
        v.min_quote.set(10.0);
    }
    run(async {
        let g = t.eng.lock(VenueId::Entropy).try_acquire().expect("lock");
        t.eng.maybe_hedge().await.expect("maybe_hedge");
        drop(g);
    });
    assert!(sent.borrow().is_empty());
    assert!(has(&logs(), Level::Info, "[HEDGE] net +0.026 — another leg is in flight, retry after it settles"));
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    let s = sent.borrow();
    assert_eq!(s.len(), 1);
    assert!(s[0].3 && !s[0].0);
    approx(s[0].2, 1596.4, 1e-12);
}

/// test_review_group3.py:19
#[test]
fn partial_hedge_asks_for_a_prompt_retry() {
    let _g = begin();
    let half: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "half", qty / 2.0, Some(limit));
        filled(qty / 2.0, limit)
    });
    let e = TV::base(VenueId::Entropy, "ENTROPY", VenueKind::Hl, PxMode::Round4, Mode::Custom(half));
    let t = engine(make_cfg(0.0, 1.0, 1.0, ""), e, TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.e.set_book(99.99, 100.01);
    t.h.set_book(99.99, 100.01);
    set_pos(&t, 2.0, 0.0);
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    approx(pos(&t, VenueId::Entropy), 1.0, 1e-9);
    assert!(t.eng.reconcile_evt.is_set());
    assert!(has(&logs(), Level::Info, "[HEDGE SETTLED] ENTROPY filled 1/2"));
}

/// test_engine_review.py:83
#[test]
fn maybe_hedge_waits_while_a_lighter_read_is_pending() {
    let _g = begin();
    let t = build(&[], &[], "");
    t.e.set_book(99.99, 100.01);
    t.h.set_book(99.99, 100.01);
    set_pos(&t, 1.0, 0.0);
    t.eng.st.borrow_mut().reconcile_pending[1] = Some(PendingRead { chain: -1.0, first_seen: clock::now(), last_traded_ts: 0.0 });
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    assert!(t.e.sent().is_empty() && t.h.sent().is_empty());
    assert!(t.eng.reconcile_evt.is_set());
}

/// test_engine_review.py:93
#[test]
fn unresolved_hedge_is_not_hedged_twice() {
    let _g = begin();
    let t = build(&[("timeout", true)], &[], "");
    t.e.set_book(99.99, 100.01);
    t.h.set_book(99.99, 100.01);
    set_pos(&t, 1.0, 0.0);
    t.e.chain.set(1.0);
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    assert_eq!(t.e.sent().len(), 1);
    assert_eq!(t.e.sent()[0].res, "timeout");
    assert_eq!(t.eng.st.borrow().v[0].last_traded_ts, 0.0);
    run(t.eng.maybe_hedge()).expect("maybe_hedge");
    assert_eq!(t.e.sent().len(), 1);
    run(async {
        let ago = clock::now() - 6.0;
        {
            let mut st = t.eng.st.borrow_mut();
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(false, false).await.expect("reconcile");
    });
    assert!(t.eng.st.borrow().unresolved_ts[0].is_none());
    approx(pos(&t, VenueId::Entropy), 0.0, 1e-9);
    let l = logs();
    assert!(has(&l, Level::Warning, "[HEDGE] net +1 — SELL 1 on ENTROPY @99.89"));
    assert!(has(&l, Level::Error, "[HEDGE] ENTROPY: unresolved"));
    assert!(has(&l, Level::Warning, "[ENTROPY] reconcile: chain +0 vs local +1 — adopting chain"));
}

/// test_review_A_1.py:58
#[test]
fn a1b_unresolved_lighter_hedge_is_not_hedged_twice_on_a_lagging_read() {
    let _g = begin();
    let t = build(&[], &[("timeout", true)], "  entropy_first: true");
    t.e.set_book(99.99, 100.01);
    t.h.set_book(99.99, 100.01);
    set_pos(&t, 5.0, -6.0);
    t.e.chain.set(5.0);
    t.h.chain.set(-6.0);
    t.h.rest.set(Some(-6.0));
    run(async {
        t.eng.maybe_hedge().await.expect("maybe_hedge");
        assert_eq!(t.h.sent().len(), 1);
        assert_eq!(t.h.sent()[0].res, "timeout");
        approx(t.h.sent()[0].limit, 100.11, 1e-12);
        assert!(t.eng.st.borrow().unresolved_ts[1].is_some());
        let ago = clock::now() - 6.0;
        {
            let mut st = t.eng.st.borrow_mut();
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
    });
    assert_eq!(t.h.sent().iter().filter(|x| x.side == "BUY").count(), 1);
}

/// critic new test 3 (engine-3 C3-1): a reconcile queued on the venue locks during an execution makes
/// the post-execution `_maybe_hedge` see "another leg in flight"; the reconcile task's own
/// `_maybe_hedge` then sends the hedge in the same pass.
#[test]
fn hedge_from_the_queued_reconcile_pass() {
    let _g = begin();
    let t = build(&[("fill", true)], &[], "");
    t.e.set_book(99.99, 100.01);
    t.h.set_book(99.99, 100.01);
    set_pos(&t, 5.0, 0.0);
    t.e.chain.set(5.0);
    let ago = clock::now() - 10.0;
    {
        let mut st = t.eng.st.borrow_mut();
        st.v[0].last_traded_ts = ago;
        st.v[1].last_traded_ts = ago;
    }
    let eng = Rc::clone(&t.eng);
    run(async move {
        let ge = eng.lock(VenueId::Entropy).try_acquire().expect("e lock");
        let gh = eng.lock(VenueId::Hedge).try_acquire().expect("h lock");
        let e2 = Rc::clone(&eng);
        let rec = tokio::task::spawn_local(async move { e2.reconcile_positions(true, false).await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!eng.lock_free(VenueId::Entropy) && !eng.lock_free(VenueId::Hedge));
        // the execution ends: positions booked, last_traded bumped, locks released, then _maybe_hedge
        {
            let now = clock::now();
            let mut st = eng.st.borrow_mut();
            st.v[0].last_traded_ts = now;
            st.v[1].last_traded_ts = now;
        }
        drop(ge);
        drop(gh);
        eng.maybe_hedge().await.expect("maybe_hedge");
        rec.await.expect("join").expect("reconcile");
    });
    let ro = ro_sends(&t.e);
    assert_eq!(ro.len(), 1, "{:?}", t.e.sent());
    let l = logs();
    let a = pos_of(&l, "[HEDGE] net +5 — another leg is in flight, retry after it settles");
    let b = pos_of(&l, "[HEDGE] net +5 — SELL 5 on ENTROPY");
    assert!(a.is_some() && b.is_some() && a < b, "{l:?}");
    assert!(t.eng.reconcile_evt.is_set());
}

// =============================================================================================
// §2.6.9 reconcile and unknown outcomes
// =============================================================================================

/// test_engine.py:958-965 ChainVenue engine (make_engine defaults).
fn recon_engine() -> T {
    let cfg = make_cfg(5.0, 4.0, 3.0, "");
    let mk = |id, name: &str, kind| TV::base(id, name, kind, PxMode::Ident, Mode::Script);
    engine(cfg, mk(VenueId::Entropy, "ENTROPY", VenueKind::Hl), mk(VenueId::Hedge, "LIGHTER", VenueKind::Lighter))
}

fn reconcile(t: &T, v: VenueId, strict: bool) {
    run(t.eng.reconcile_venue(v, strict)).expect("reconcile_venue");
}

/// test_engine.py:979
#[test]
fn lagging_lighter_read_is_not_adopted() {
    let _g = begin();
    let t = recon_engine();
    set_pos(&t, 0.0, -25.14);
    t.h.chain.set(-4.84);
    reconcile(&t, VenueId::Hedge, false);
    approx(pos(&t, VenueId::Hedge), -25.14, 1e-12);
    let p = t.eng.st.borrow().reconcile_pending[1].expect("pending");
    assert_eq!(p.chain, -4.84);
    assert_eq!(p.last_traded_ts, 0.0);
    assert!(has(&logs(), Level::Warning, "[LIGHTER] position read -4.84 vs local -25.14 — not adopted yet (Lighter reads can lag); re-checking, new slices paused"));
    t.h.chain.set(-25.14);
    reconcile(&t, VenueId::Hedge, false);
    approx(pos(&t, VenueId::Hedge), -25.14, 1e-12);
    assert!(t.eng.st.borrow().reconcile_pending.iter().all(|p| p.is_none()));
}

/// test_engine.py:992
#[test]
fn lighter_read_adopted_once_it_held_for_the_confirm_window() {
    let _g = begin();
    let t = recon_engine();
    set_pos(&t, 0.0, -25.14);
    t.h.chain.set(-4.84);
    reconcile(&t, VenueId::Hedge, false);
    reconcile(&t, VenueId::Hedge, false);
    approx(pos(&t, VenueId::Hedge), -25.14, 1e-12);
    {
        let mut st = t.eng.st.borrow_mut();
        let p = st.reconcile_pending[1].as_mut().expect("pending");
        p.first_seen -= 91.0;
    }
    reconcile(&t, VenueId::Hedge, false);
    approx(pos(&t, VenueId::Hedge), -4.84, 1e-12);
    assert!(t.eng.st.borrow().reconcile_pending[1].is_none());
    let l = logs();
    assert!(has(&l, Level::Warning, "[LIGHTER] position read -4.84 held for 91s — confirmed"));
    assert!(has(&l, Level::Warning, "[LIGHTER] reconcile: chain -4.84 vs local -25.14 — adopting chain"));
}

/// test_engine.py:1006
#[test]
fn a_trade_in_between_restarts_the_confirm_window() {
    let _g = begin();
    let t = recon_engine();
    set_pos(&t, 0.0, -25.14);
    t.h.chain.set(-4.84);
    reconcile(&t, VenueId::Hedge, false);
    {
        let mut st = t.eng.st.borrow_mut();
        st.reconcile_pending[1].as_mut().expect("pending").first_seen -= 91.0;
        st.v[1].last_traded_ts = clock::now() - 10.0;
    }
    reconcile(&t, VenueId::Hedge, false);
    approx(pos(&t, VenueId::Hedge), -25.14, 1e-12);
    let st = t.eng.st.borrow();
    assert_eq!(st.reconcile_pending[1].expect("pending").last_traded_ts, st.v[1].last_traded_ts);
}

/// test_engine.py:1019
#[test]
fn hl_read_and_startup_read_are_adopted_at_once() {
    let _g = begin();
    let t = recon_engine();
    t.e.chain.set(3.0);
    reconcile(&t, VenueId::Entropy, false);
    approx(pos(&t, VenueId::Entropy), 3.0, 1e-12);
    t.h.chain.set(-3.0);
    reconcile(&t, VenueId::Hedge, true);
    approx(pos(&t, VenueId::Hedge), -3.0, 1e-12);
    assert!(t.eng.st.borrow().reconcile_pending.iter().all(|p| p.is_none()));
    let l = logs();
    assert!(has(&l, Level::Warning, "[ENTROPY] reconcile: chain +3 vs local +0 — adopting chain"));
    assert!(has(&l, Level::Info, "[LIGHTER] starting position from chain: -3"));
}

/// strict reconcile: a fetch error is the startup RuntimeError; live: 3 failures -> DOWN, probe, recovery
/// (engine-3 §6.2, §6.5; tests.md §6 "no test coverage").
#[test]
fn venue_outage_state_machine() {
    let _g = begin();
    struct FailV {
        inner: TV,
        fail: Cell<bool>,
    }
    #[async_trait::async_trait(?Send)]
    impl Venue for FailV {
        fn id(&self) -> VenueId {
            self.inner.id()
        }
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn kind(&self) -> VenueKind {
            self.inner.kind()
        }
        fn symbol(&self) -> &str {
            "X"
        }
        fn fee_bps(&self) -> f64 {
            0.0
        }
        fn orders_per_min(&self) -> u32 {
            30
        }
        fn conf_cap_usd(&self) -> f64 {
            10000.0
        }
        fn size_decimals(&self) -> u32 {
            4
        }
        fn min_base(&self) -> f64 {
            1e-4
        }
        fn min_quote(&self) -> f64 {
            10.0
        }
        fn book(&self) -> SharedBook {
            self.inner.book()
        }
        async fn load_market(&self) -> Result<(), VenueError> {
            Ok(())
        }
        fn init_signer(&self) -> Result<(), VenueError> {
            Ok(())
        }
        async fn verify_identity(&self) -> Result<(), VenueError> {
            Ok(())
        }
        async fn set_leverage(&self, _l: u32) -> Result<(), VenueError> {
            Ok(())
        }
        fn leverage_pending(&self) -> Option<u32> {
            None
        }
        fn start_tasks(&self, _a: Rc<Event>, _b: NotifyFn, _c: bool) -> Vec<NamedTask> {
            Vec::new()
        }
        fn ready_to_trade(&self) -> bool {
            true
        }
        fn px_round(&self, px: f64, _u: bool) -> f64 {
            px
        }
        async fn send_taker(&self, a: bool, b: f64, c: f64, d: bool) -> Result<SendResult, VenueError> {
            self.inner.send_taker(a, b, c, d).await
        }
        async fn fetch_position(&self) -> Result<f64, VenueError> {
            if self.fail.get() {
                Err(VenueError::timeout())
            } else {
                Ok(1.5)
            }
        }
        async fn fetch_margin(&self) -> Result<Option<MarginSnap>, VenueError> {
            Ok(None)
        }
        async fn fetch_equity(&self) -> Result<Option<(f64, Option<f64>)>, VenueError> {
            Ok(None)
        }
        async fn add_isolated_margin(&self, _u: f64) -> Result<(), VenueError> {
            Ok(())
        }
        async fn entry_px(&self) -> Result<Option<f64>, VenueError> {
            Ok(None)
        }
        fn late_settlement(&self, _c: i64) -> Option<TerminalInfo> {
            None
        }
        async fn warm_http(&self) {}
        async fn close(&self) {}
    }
    let cfg = make_cfg(5.0, 4.0, 3.0, "");
    let paths = PathPlan::for_mode(RunMode::Live, &cfg, &PathBuf::from("."), &PathBuf::from(".")).expect("paths");
    let fv = Rc::new(FailV { inner: TV::base(VenueId::Entropy, "ENTROPY", VenueKind::Hl, PxMode::Ident, Mode::Script), fail: Cell::new(true) });
    let ev: Rc<dyn Venue> = fv.clone();
    let hv: Rc<dyn Venue> = Rc::new(TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Ident, Mode::Script));
    let eng = Engine::new(cfg, RunMode::Live, paths, ev, hv).expect("engine");
    let err = run(eng.reconcile_venue(VenueId::Entropy, true)).expect_err("strict must raise");
    assert_eq!(err.class, "RuntimeError");
    assert_eq!(err.msg, "[ENTROPY] cannot fetch starting position: TimeoutError()");
    for _ in 0..3 {
        run(eng.reconcile_venue(VenueId::Entropy, false)).expect("reconcile");
    }
    {
        let st = eng.st.borrow();
        assert!(st.venue_down[0].is_some());
        assert_eq!(st.venue_fetch_fails[0], 3);
        assert!(st.venue_probe_at[0] > clock::now() + 29.0);
    }
    let l = logs();
    assert!(has(&l, Level::Warning, "[ENTROPY] position fetch failed (1): TimeoutError()"));
    assert!(has(&l, Level::Critical, "[ENTROPY] API unreachable (3 attempts) — trading PAUSED; probing every 30s until it recovers"));
    // probe throttle: reconcile_positions skips the DOWN venue until probe time
    fv.fail.set(false);
    run(eng.reconcile_positions(false, false)).expect("reconcile");
    assert!(eng.st.borrow().venue_down[0].is_some());
    eng.st.borrow_mut().venue_probe_at[0] = 0.0;
    run(eng.reconcile_positions(false, false)).expect("reconcile");
    assert!(eng.st.borrow().venue_down[0].is_none());
    assert_eq!(eng.st.borrow().venue_fetch_fails[0], 0);
    approx(eng.position(VenueId::Entropy), 1.5, 1e-12);
    assert!(eng.update_evt.is_set());
    assert!(has(&logs(), Level::Warning, "[ENTROPY] API recovered after"));
}

/// test_review_group3.py:247
#[test]
fn dust_on_the_exchange_is_adopted_without_the_alert_line() {
    let _g = begin();
    let t = build(&[], &[], "");
    t.e.set_book(1.99, 2.01);
    t.h.set_book(1.99, 2.01);
    t.e.chain.set(0.01);
    run(t.eng.reconcile_positions(false, false)).expect("reconcile");
    approx(pos(&t, VenueId::Entropy), 0.01, 1e-15);
    let l = logs();
    assert!(has(&l, Level::Info, "[ENTROPY] dust on the exchange: +0.01 vs local +0 (below the $10 minimum) — adopted"));
    assert!(!l.iter().any(|x| x.contains("reconcile: chain")));
}

/// test_review_A_1.py:35
#[test]
fn a1a_unresolved_lighter_arb_leg_does_not_unwind_the_good_leg() {
    let _g = begin();
    let t = build(&[("fill", true)], &[("timeout", true)], "  entropy_first: true");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    t.h.rest.set(Some(0.0));
    run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        assert!(b == VenueId::Entropy && s == VenueId::Hedge);
        run_locked(&t.eng, b, s, p).await;
        assert!(t.eng.st.borrow().unresolved_ts[1].is_some() && t.eng.reconcile_evt.is_set());
        let ago = clock::now() - 6.0;
        {
            let mut st = t.eng.st.borrow_mut();
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
    });
    assert!(ro_sends(&t.e).is_empty() && ro_sends(&t.h).is_empty());
    approx(t.e.chain.get() + t.h.chain.get(), 0.0, 1e-9);
    assert_eq!(t.eng.st.borrow().consec_errors, 1);
}

fn late_engine(h_script: &[(&'static str, bool)]) -> T {
    let h = TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, h_script);
    h.next_coi.set(Some(700));
    let t = build_h(&[("fill", true)], h, "  entropy_first: true");
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    t
}

/// test_review_unknown.py:53
#[test]
fn late_settlement_resolves_the_unknown_lighter_send() {
    let _g = begin();
    let t = late_engine(&[("timeout", true)]);
    t.h.rest.set(Some(0.0));
    let qty = run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        let qty = p.qty;
        run_locked(&t.eng, b, s, p).await;
        assert!(t.eng.outcome_unknown());
        assert_eq!(t.eng.st.borrow().unresolved_orders[1], vec![(701, false)]);
        t.h.terminal.borrow_mut().insert(701, TerminalInfo { status: "filled".into(), filled_base: qty, filled_quote: qty * 100.0, avg_px: Some(100.0) });
        let ago = clock::now() - 6.0;
        {
            let mut st = t.eng.st.borrow_mut();
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
        qty
    });
    assert!(!t.eng.outcome_unknown());
    approx(pos(&t, VenueId::Hedge) + qty, 0.0, 1e-9);
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
    assert!(ro_sends(&t.e).is_empty() && ro_sends(&t.h).is_empty());
    assert!(t.eng.st.borrow().reconcile_pending[1].is_some());
    let l = logs();
    assert!(has(&l, Level::Warning, "[LATE SETTLE] LIGHTER coi 701 SELL: filled, filled 5.002 (outcome was unknown)"));
    assert!(has(&l, Level::Warning, "[LIGHTER] position read +0 vs local -5.002 — not adopted yet"));
}

/// test_review_unknown.py:73
#[test]
fn matching_lighter_read_clears_the_unknown_only_after_the_confirm_window() {
    let _g = begin();
    let t = late_engine(&[("timeout", false)]);
    let still = run(async {
        let (b, s, p) = first_plan(&t.eng).expect("plan");
        run_locked(&t.eng, b, s, p).await;
        let ago = clock::now() - 6.0;
        {
            let mut st = t.eng.st.borrow_mut();
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
        let still = t.eng.outcome_unknown();
        {
            let ago = clock::now() - 6.0;
            let mut st = t.eng.st.borrow_mut();
            if let Some(ts) = st.unresolved_ts[1].as_mut() {
                *ts -= 91.0;
            }
            st.v[0].last_traded_ts = ago;
            st.v[1].last_traded_ts = ago;
        }
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
        still
    });
    assert!(still);
    assert!(!t.eng.outcome_unknown());
    let ro = ro_sends(&t.e);
    assert_eq!(ro.len(), 1);
    assert_eq!(ro[0].side, "SELL");
    approx(ro[0].qty, 5.002, 1e-12);
    approx(ro[0].limit, 99.8401, 1e-12);
}

// =============================================================================================
// §2.6.10 lifecycle: resume, margin regex, snap, shutdown
// =============================================================================================

/// test_engine.py:329
#[test]
fn one_leg_halt_auto_resumes_after_cooldown() {
    let _g = begin();
    let cfg = make_cfg(0.0, 3.0, 3.0, "  halt_resume_sec: 3600\n  max_one_leg_events: 2");
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]), TV::v(VenueId::Hedge, "RH", VenueKind::Lighter, &[]));
    let now = clock::now();
    {
        let mut st = t.eng.st.borrow_mut();
        st.halted = true;
        st.resume_at = Some(now + 3600.0);
        st.one_leg_ts.extend([now - 10.0, now - 5.0]);
        st.armed = [Some(now), Some(now)];
        st.consec_errors = 2;
    }
    assert!(!t.eng.maybe_resume(Some(now + 100.0)) && t.eng.st.borrow().halted);
    assert!(t.eng.maybe_resume(Some(now + 3601.0)));
    {
        let st = t.eng.st.borrow();
        assert!(!st.halted && st.one_leg_ts.is_empty() && st.resume_at.is_none());
        assert_eq!(st.armed, [None, None]);
        assert_eq!(st.consec_errors, 2); // not reset (engine-3 §19 item 2)
    }
    assert!(t.eng.update_evt.is_set());
    assert!(has(&logs(), Level::Warning, "[RESUME] one-leg halt expired after 60 min — trading again (one-leg counter reset) / 停机冷却结束，自动恢复交易"));
    t.eng.st.borrow_mut().halted = true;
    assert!(!t.eng.maybe_resume(Some(now + 99999.0)) && t.eng.st.borrow().halted);
}

/// test_engine.py:502 / :906
#[test]
fn margin_rejection_regex() {
    let _g = begin();
    use entropy_arb_rs::engine::scan::is_margin_reject;
    let r = |status: &str, err: Option<&str>| SendResult { status: status.into(), filled_base: 0.0, avg_px: None, err: err.map(|s| s.to_string()), unresolved: false, coi: None };
    assert!(is_margin_reject(&r("send-failed", Some("Insufficient margin to place order. asset=110012"))));
    assert!(is_margin_reject(&r("margin-rejected", None)));
    assert!(is_margin_reject(&r("canceled-invalid-balance", None)));
    assert!(is_margin_reject(&r("send-failed", Some("canceled-margin-not-allowed"))));
    assert!(!is_margin_reject(&r("canceled", None)));
    assert!(!is_margin_reject(&r("send-failed", Some("RATE_LIMITED 429"))));
    assert!(!is_margin_reject(&r("canceled-too-much-slippage", None)));
}

/// test_engine_review.py:135 + test_review_group3.py:232
#[test]
fn residue_snap_uses_each_venues_own_step() {
    let _g = begin();
    let t = build(&[], &[], "");
    t.eng.st.borrow_mut().step = 0.001;
    set_pos(&t, 5.55e-17, 0.0);
    t.eng.snap_position(VenueId::Entropy);
    assert_eq!(pos(&t, VenueId::Entropy), 0.0);
    set_pos(&t, 0.0006, 0.0);
    t.eng.snap_position(VenueId::Entropy);
    assert_eq!(pos(&t, VenueId::Entropy), 0.0006);
    t.e.size_dec.set(1);
    t.h.size_dec.set(2);
    t.eng.st.borrow_mut().step = 0.1;
    set_pos(&t, 2e-17, 0.01);
    t.eng.snap_position(VenueId::Hedge);
    assert_eq!(pos(&t, VenueId::Hedge), 0.01);
    set_pos(&t, 2e-17, 5.55e-17);
    t.eng.snap_position(VenueId::Hedge);
    t.eng.snap_position(VenueId::Entropy);
    assert_eq!(pos(&t, VenueId::Hedge), 0.0);
    assert_eq!(pos(&t, VenueId::Entropy), 0.0);
}

/// test_review_group3.py:112 (adapted: `shutdown()` is the part of `_run_inner` after `stop.wait()`).
#[test]
fn feeds_stop_only_after_executions_and_a_final_hedge() {
    let _g = begin();
    let t = build(&[], &[], "");
    let order = Rc::new(RefCell::new(Vec::<String>::new()));
    struct OnDrop(Rc<RefCell<Vec<String>>>, String);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.borrow_mut().push(self.1.clone());
        }
    }
    let eng = Rc::clone(&t.eng);
    let o = Rc::clone(&order);
    run(async move {
        let mut tasks = Vec::new();
        for key in ["entropy", "hedge"] {
            let fs = Rc::clone(&eng.feed_stop);
            let guard = OnDrop(Rc::clone(&o), format!("feed-{key}"));
            tasks.push(entropy_arb_rs::sync::spawn_named(&format!("book-{key}"), async move {
                let _g = guard; // stopped or cancelled: the feed is gone
                fs.wait().await;
            }));
        }
        let o2 = Rc::clone(&o);
        let ex = tokio::task::spawn_local(async move {
            entropy_arb_rs::sync::sleep(0.2).await;
            o2.borrow_mut().push("execution-done".into());
        });
        eng.exec_tasks.borrow_mut().push(ex);
        eng.stop.set();
        eng.shutdown(tasks).await;
        assert!(eng.feed_stop.is_set());
    });
    let o = order.borrow();
    let a = o.iter().position(|x| x == "execution-done");
    let b = o.iter().position(|x| x == "feed-entropy");
    assert!(a.is_some() && b.is_some() && a < b, "{o:?}");
    let l = logs();
    assert!(has(&l, Level::Info, "waiting for 1 in-flight execution(s) to settle"));
    assert!(has(&l, Level::Info, "shutdown — 0 trades, 0 hedges, exp edge $0.0000, fill edge $0.0000"));
}

// =============================================================================================
// §2.6.5 auto top-up
// =============================================================================================

fn topup_hl_engine(free: f64, liq: bool) -> T {
    let t = engine(make_cfg(0.0, 1.0, 1.0, ""), TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]), TV::v(VenueId::Hedge, "RH", VenueKind::Lighter, &[]));
    t.eng.cfg.borrow_mut().risk = RiskConf { auto_topup: true, topup_distance: 0.07, topup_target_distance: 0.10, ..RiskConf::default() };
    let leg = hl_leg(1, 1.0, 95.0, None, 15.0, 0.10, "hl");
    let leg = if liq { Leg { liq_px: risk::model_liq_px(&leg), ..leg } } else { leg };
    t.eng.st.borrow_mut().v[0].margin = Some(MarginSnap { leg, free, equity: 500.0, ts: clock::now() });
    t
}

/// test_engine.py:519
#[test]
fn auto_topup_within_free_and_cooldown() {
    let _g = begin();
    let t = topup_hl_engine(100.0, true);
    run(t.eng.risk_actions()).expect("risk_actions");
    assert_eq!(*t.e.added.borrow(), vec![3.06]);
    assert!(has(&logs(), Level::Warning, "[RISK] TOPUP ENTROPY +$3.06: liq distance 6.4% -> target 10% (free was $100)"));
    let leg = hl_leg(1, 1.0, 95.0, None, 15.0, 0.10, "hl");
    t.eng.st.borrow_mut().v[0].margin = Some(MarginSnap { leg: Leg { liq_px: risk::model_liq_px(&leg), ..leg }, free: 100.0, equity: 500.0, ts: clock::now() });
    run(t.eng.risk_actions()).expect("risk_actions");
    assert_eq!(t.e.added.borrow().len(), 1); // cooldown
}

/// test_engine.py:536
#[test]
fn auto_topup_skips_when_free_too_small() {
    let _g = begin();
    let t = topup_hl_engine(10.0, false);
    run(t.eng.risk_actions()).expect("risk_actions");
    assert!(t.e.added.borrow().is_empty());
    assert!(has(&logs(), Level::Warning, "[RISK] ENTROPY at 6.4% needs $3.06 but free is $10 (reserve $20)"));
    run(t.eng.risk_actions()).expect("risk_actions");
    assert!(logs().is_empty() || !logs().iter().any(|l| l.contains("needs $"))); // once per 600 s
}

fn topup_engine() -> T {
    let t = engine(make_cfg(0.0, 1.0, 1.0, ""), TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.eng.cfg.borrow_mut().risk = RiskConf {
        enabled: true,
        reserve_usd: 20.0,
        hedge_reserve_usd: 50.0,
        topup_distance: 0.08,
        topup_target_distance: 0.12,
        auto_topup: true,
        ..RiskConf::default()
    };
    set_pos(&t, -5.0, 5.0);
    let now = clock::now();
    let mut st = t.eng.st.borrow_mut();
    st.v[0].margin = Some(MarginSnap { leg: hl_leg(-1, 5.0, 100.0, None, 200.0, 1.0 / 12.0, "hl"), free: 1000.0, equity: 1000.0, ts: now });
    st.v[1].margin = Some(MarginSnap { leg: hl_leg(1, 5.0, 100.0, None, 82.0, 0.12, "lighter"), free: 120.0, equity: 500.0, ts: now });
    drop(st);
    t
}

/// test_engine_review.py:187
#[test]
fn topup_runs_while_halted_and_keeps_a_conservative_snapshot() {
    let _g = begin();
    let t = topup_engine();
    let before = risk::leg_distance(&t.eng.st.borrow().v[1].margin.as_ref().expect("m").leg);
    assert!(before < 0.08);
    t.eng.st.borrow_mut().halted = true;
    run(t.eng.risk_actions()).expect("risk_actions");
    let added = t.h.added.borrow().clone();
    assert_eq!(added.len(), 1);
    approx(added[0], 30.8, 1e-12);
    let m = t.eng.st.borrow().v[1].margin.clone().expect("snapshot kept");
    assert_eq!(m.free, 120.0 - added[0]);
    assert!(m.leg.liq_px.is_none());
    approx(m.leg.equity, 112.8, 1e-9);
    assert!(risk::leg_distance(&m.leg) >= 0.12 - 1e-6);
    assert!(t.e.added.borrow().is_empty());
    assert!(has(&logs(), Level::Warning, "[RISK] TOPUP LIGHTER +$30.80: liq distance 5.0% -> target 12% (free was $120)"));
}

/// test_engine_review.py:199
#[test]
fn topup_respects_the_hedge_venue_reserve() {
    let _g = begin();
    let t = topup_engine();
    if let Some(m) = t.eng.st.borrow_mut().v[1].margin.as_mut() {
        m.free = 55.0;
    }
    run(t.eng.risk_actions()).expect("risk_actions");
    assert!(t.h.added.borrow().is_empty());
    assert!(has(&logs(), Level::Warning, "[RISK] LIGHTER at 5.0% needs $30.80 but free is $55 (reserve $50)"));
    if let Some(m) = t.eng.st.borrow_mut().v[1].margin.as_mut() {
        m.free = 55.0;
        m.ts = clock::now();
    }
    t.eng.cfg.borrow_mut().risk.hedge_reserve_usd = 20.0;
    t.eng.st.borrow_mut().risk_logged.clear();
    run(t.eng.risk_actions()).expect("risk_actions");
    assert_eq!(t.h.added.borrow().len(), 1);
}

/// test_review_group3.py:84
#[test]
fn topup_has_a_floor_from_the_exchange_distance() {
    let _g = begin();
    let t = engine(make_cfg(0.0, 1.0, 1.0, ""), TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.eng.cfg.borrow_mut().risk = RiskConf {
        enabled: true,
        reserve_usd: 20.0,
        hedge_reserve_usd: 20.0,
        topup_distance: 0.08,
        topup_target_distance: 0.12,
        auto_topup: true,
        ..RiskConf::default()
    };
    set_pos(&t, -1000.0, 1000.0);
    let now = clock::now();
    {
        let mut st = t.eng.st.borrow_mut();
        st.v[0].margin = Some(MarginSnap { leg: hl_leg(-1, 1000.0, 2.0, Some(2.6), 900.0, 0.1, "hl"), free: 900.0, equity: 1000.0, ts: now });
        st.v[1].margin = Some(MarginSnap { leg: hl_leg(1, 1000.0, 2.0, Some(1.88), 160.0, 0.0, "lighter"), free: 500.0, equity: 700.0, ts: now });
    }
    run(t.eng.risk_actions()).expect("risk_actions");
    let added = t.h.added.borrow().clone();
    assert!(!added.is_empty() && added[0] >= 1000.0 * 2.0 * (0.12 - 0.06) - 1.0, "{added:?}");
    assert!(has(&logs(), Level::Warning, "[RISK] TOPUP LIGHTER +$120.00: liq distance 6.0% -> target 12% (free was $500)"));
}

/// critic new test 5 (engine-3 C3-3): an HL `fetch_margin` that raises skips `fetch_equity` for that
/// venue (one try), keeps the old snapshot, and `_eq_ok_ts` ages out -> `[CAP] ... close-only: equity stale`.
#[test]
fn balance_loop_margin_failure_couples_to_equity_staleness() {
    let _g = begin();
    let dir = tmpdir();
    let wf = dir.join("weights.yaml");
    std::fs::write(&wf, "buffer_hl: 20\nbuffer_lighter: 50\nweights:\n  ABC: 0.35\n").expect("weights");
    let mut cfg = make_cfg(0.0, 1.0, 1.0, "");
    cfg.dynamic_caps = true;
    cfg.weights_file = wf.to_string_lossy().to_string();
    cfg.risk = RiskConf { enabled: true, ..RiskConf::default() };
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.e.margin_err.set(true);
    t.e.equity.set(Some((550.0, None)));
    let now = clock::now();
    let old = MarginSnap { leg: hl_leg(0, 0.0, 0.0, None, 0.0, 1.0 / 6.0, "hl"), free: 300.0, equity: 300.0, ts: now - 200.0 };
    t.h.margin.replace(Some(MarginSnap { leg: hl_leg(0, 0.0, 0.0, None, 0.0, 0.12, "lighter"), free: 400.0, equity: 600.0, ts: now }));
    {
        let mut st = t.eng.st.borrow_mut();
        st.v[0].margin = Some(old.clone());
        st.v[0].equity = Some(550.0);
        st.eq_ok_ts[0] = now - 130.0; // 4 failed polls ago
    }
    let eng = Rc::clone(&t.eng);
    run(async move {
        let e2 = Rc::clone(&eng);
        let h = tokio::task::spawn_local(async move { e2.balance_loop().await });
        entropy_arb_rs::sync::sleep(0.05).await;
        eng.stop.set();
        h.await.expect("join");
    });
    let st = t.eng.st.borrow();
    assert_eq!(st.v[0].margin, Some(old)); // old snapshot kept
    assert_eq!(t.e.fetches.get(), 1); // fetch_equity skipped after the margin error
    assert!(st.eq_ok_ts[0] < now - 100.0);
    assert_eq!(st.v[1].equity, Some(600.0)); // Lighter reuses the margin read
    assert_eq!(st.v[1].free, Some(400.0));
    assert_eq!(st.v[0].cap_usd, 0.0);
    assert_eq!(st.v[1].cap_usd, 0.0);
    drop(st);
    assert!(has(&logs(), Level::Warning, "[CAP] ABC close-only: equity stale (cap 0)"));
}

// =============================================================================================
// §2.12 status line, trades CSV
// =============================================================================================

#[test]
fn status_line_text_and_alert_regex() {
    let _g = begin();
    let t = build(&[], &[], "");
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    let line = t.eng.status_line();
    assert_eq!(
        line,
        "[status] ENTROPY 100.14/100.16 | LIGHTER 99.99/100.01 | prem +15.00 bps (band -1.00..+1.00) | pos ENTROPY +0 LIGHTER +0 net +0 | trades 0 hedges 0 | MTM $+0.0000 expEdge $0.0000 fillEdge $0.0000"
    );
    let rx = regex::Regex::new(r"ENTROPY ([0-9.]+)/([0-9.]+) \| LIGHTER [^|]*\| prem ([-+0-9.]+) bps \(band ([-+0-9.]+)\.\.([-+0-9.]+)\) \| pos ENTROPY ([-+0-9.eE]+)").expect("rx");
    assert!(rx.is_match(&line));
    // MTM moves with the position; HALTED suffix; RATE-LTD / DOWN flags; risk liq figures
    set_pos(&t, 1.0, -1.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.halted = true;
        st.venue_limited_until[1] = clock::now() + 10.0;
        st.venue_down[1] = Some(clock::now());
        st.v[1].margin = Some(MarginSnap { leg: hl_leg(-1, 1.0, 100.0, Some(110.0), 10.0, 0.1, "lighter"), free: 1.0, equity: 1.0, ts: 0.0 });
    }
    t.eng.cfg.borrow_mut().risk.enabled = true;
    let line = t.eng.status_line();
    assert!(line.contains("| LIGHTER 99.99/100.01 RATE-LTD DOWN |"), "{line}");
    assert!(line.contains("pos ENTROPY +1 LIGHTER -1 net +0"), "{line}");
    assert!(line.contains("MTM $+0.1500"), "{line}");
    assert!(line.ends_with(" | liq LIGHTER 10.0% *** HALTED ***"), "{line}");
    assert!(rx.is_match(&line));
    // a missing side prints the em dash
    t.h.book.borrow_mut().clear();
    let line = t.eng.status_line();
    assert!(line.contains("LIGHTER —/— STALE"), "{line}");
    assert!(line.contains("prem — bps"), "{line}");
    assert!(line.contains("MTM —"), "{line}");
}

#[test]
fn trades_csv_rows_and_latency_columns() {
    let _g = begin();
    let mut cfg = make_cfg(90.0, 10.0, 10.0, "");
    cfg.chase_attempts = 1;
    cfg.chase_giveback_bps = 1.0;
    let t = engine(
        cfg,
        TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("miss", false), ("fill", true)]),
        TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[("fill", true)]),
    );
    t.e.set_book(101.00, 101.02);
    t.h.set_book(99.98, 100.00);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(b, s, p.clone(), ctx())).expect("execute");
    let text = std::fs::read_to_string(&t.eng.paths.trades_csv).expect("csv");
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(lines[0], "ts,direction,buy_venue,sell_venue,qty,buy_limit,sell_limit,buy_notional,sell_notional,exp_edge_usd,gross_edge_usd,marginal_premium_bps,midline_bps,inv_add_bps,ok,buy_fill,sell_fill,buy_status,sell_status,fill_edge_usd");
    let f: Vec<&str> = lines[1].split(',').collect();
    assert_eq!(f.len(), 20);
    assert_eq!(&f[1..5], &["sell_entropy", "LIGHTER", "ENTROPY", "5"]);
    assert_eq!(f[5], pyfmt::repr_f64(p.buy_limit));
    assert_eq!(f[6], pyfmt::repr_f64(p.sell_limit));
    assert_eq!(f[12], "90.000");
    assert_eq!(&f[14..], &["1", "5", "5", "filled", "canceled-too-much-slippage+chase", "4.7485"]);
    assert_eq!(f[0].split('.').nth(1).map(|x| x.len()), Some(3));

    // SHADOW: the same row plus book_update_ts (empty without a frame) and decided_ts (%.6f)
    let cfg2 = make_cfg(0.0, 1.0, 1.0, "");
    let mut paths = PathPlan::for_mode(RunMode::Live, &cfg2, &PathBuf::from("."), &PathBuf::from(".")).expect("paths");
    paths.trades_latency_cols = true;
    let ev: Rc<dyn Venue> = Rc::new(TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[]));
    let hv: Rc<dyn Venue> = Rc::new(TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    let eng = Engine::new(cfg2, RunMode::Live, paths, ev, hv).expect("engine");
    let row = entropy_arb_rs::engine::trades_csv::TradeRow {
        direction: entropy_arb_rs::engine::Direction::BuyEntropy,
        buy: VenueId::Entropy,
        sell: VenueId::Hedge,
        plan: p.clone(),
        ok: false,
        bfill: 0.0,
        sfill: 0.0,
        bstatus: "canceled".into(),
        sstatus: "skipped".into(),
        fill_edge: 0.0,
        inv_bps: 0.0,
        ctx: EvalCtx { trigger: None, decided_ts: 1700000000.25, close_need: None },
    };
    eng.log_csv(&row);
    let row2 = entropy_arb_rs::engine::trades_csv::TradeRow {
        ctx: EvalCtx { trigger: Some(entropy_arb_rs::venue::FrameStamp { venue: VenueId::Hedge, recv_ts: 1700000000.125, ex_ts_ms: None }), decided_ts: 1700000000.5, close_need: None },
        ..row
    };
    eng.log_csv(&row2);
    let text = std::fs::read_to_string(&eng.paths.trades_csv).expect("csv");
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert!(lines[0].ends_with(",fill_edge_usd,book_update_ts,decided_ts"));
    assert!(lines[1].ends_with(",0,0,canceled,skipped,0.0000,,1700000000.250000"), "{}", lines[1]);
    assert!(lines[2].ends_with(",0.0000,1700000000.125000,1700000000.500000"), "{}", lines[2]);
}

/// The trades CSV header check rotates a file with a foreign header to `.old` (risk-io §8.4).
#[test]
fn trades_csv_rotates_a_foreign_header() {
    let _g = begin();
    let t = build(&[], &[], "");
    std::fs::write(&t.eng.paths.trades_csv, "old,header\r\n1,2\r\n").expect("write");
    let plan = ArbPlan {
        qty: 1.0,
        buy_limit: 100.0,
        sell_limit: 100.5,
        buy_notional: 100.0,
        sell_notional: 100.5,
        q_max: 1.0,
        q_max_notional: 100.0,
        top_premium_bps: 50.0,
        marginal_premium_bps: 50.0,
        buy_fee: 0.0,
        sell_fee: 0.0,
    };
    t.eng.log_csv(&entropy_arb_rs::engine::trades_csv::TradeRow {
        direction: entropy_arb_rs::engine::Direction::SellEntropy,
        buy: VenueId::Hedge,
        sell: VenueId::Entropy,
        plan,
        ok: true,
        bfill: 1.0,
        sfill: 1.0,
        bstatus: "filled".into(),
        sstatus: "filled".into(),
        fill_edge: 0.5,
        inv_bps: 0.0,
        ctx: ctx(),
    });
    let old = std::fs::read_to_string(format!("{}.old", t.eng.paths.trades_csv.display())).expect("old");
    assert!(old.starts_with("old,header"));
    let new = std::fs::read_to_string(&t.eng.paths.trades_csv).expect("new");
    assert!(new.starts_with("ts,direction,"));
    assert!(new.contains(",sell_entropy,LIGHTER,ENTROPY,1,100.0,100.5,100.00,100.50,0.5000,0.5000,50.000,0.000,0.000,1,1,1,filled,filled,0.5000\r\n"), "{new}");
}

// ---- live 10-31 fix: HL post-only mode after a network upgrade pauses the venue 60 s, no halt ----

fn post_only_entropy() -> TV {
    let f: SendFn = Box::new(|tv: &TV, is_buy, qty, limit, ro| {
        tv.record(is_buy, qty, limit, ro, "post_only", 0.0, None);
        SendResult {
            status: "error".into(),
            filled_base: 0.0,
            avg_px: None,
            err: Some("Only post-only orders allowed immediately after network upgrade".into()),
            unresolved: false,
            coi: None,
        }
    });
    TV::base(VenueId::Entropy, "ENTROPY", VenueKind::Hl, PxMode::Round4, Mode::Custom(f))
}

#[test]
fn post_only_rejects_pause_the_venue_and_never_halt() {
    let _g = begin();
    let cfg = make_cfg(0.0, 1.0, 1.0, "  entropy_first: true");
    let t = engine(cfg, post_only_entropy(), TV::v(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, &[]));
    t.e.set_book(99.94, 99.96);
    t.h.set_book(99.99, 100.01);
    let k = t.eng.cfg.borrow().max_consecutive_errors;
    run(async {
        for _ in 0..(k + 2) {
            t.eng.st.borrow_mut().venue_limited_until = [0.0, 0.0]; // the 60 s pause expired
            let plan = t.eng.plan(VenueId::Entropy, VenueId::Hedge, 500.0).0.expect("plan");
            run_locked(&t.eng, VenueId::Entropy, VenueId::Hedge, plan).await;
        }
    });
    {
        let st = t.eng.st.borrow();
        assert!(!st.halted, "a post-only reject that left nothing open must not halt");
        assert_eq!(st.consec_errors, 0);
        assert_eq!(st.one_leg_events, 0);
        assert_eq!(st.venue_limited_why[VenueId::Entropy.idx()], "post-only mode after a network upgrade");
        let left = st.venue_limited_until[VenueId::Entropy.idx()] - clock::now();
        assert!(left > 59.0 && left <= 60.0, "pause {left}");
    }
    assert!(t.h.sent().is_empty(), "entropy-first: nothing goes to the hedge");
    assert_eq!(t.eng.limited_tag(VenueId::Entropy), "post_only");
    assert_eq!(t.eng.limited_tag(VenueId::Hedge), "http_429");
    let l = logs();
    assert!(has(&l, Level::Warning, "[ENTROPY] post-only mode after a network upgrade — trading paused for 60s"));
    assert!(!l.iter().any(|x| x.contains("HALTED after")));
}

#[test]
fn rate_limit_message_unchanged() {
    let _g = begin();
    let t = build(&[], &[], "");
    t.eng.mark_limited(VenueId::Hedge, None, "rate limited");
    assert!(has(&logs(), Level::Warning, "[LIGHTER] rate limited — trading paused for 10s"));
    assert_eq!(t.eng.limited_tag(VenueId::Hedge), "http_429");
}

// =============================================================================================
// one-leg wait/retry (Rust-only, ): src/engine/oneleg.rs
// =============================================================================================

/// Opening sell_entropy, Entropy-first: Entropy fills, the Lighter ask jumps beyond every bound so the
/// first hedge is canceled, then comes back; the retry fills at the touch under the edge rule.
fn oneleg_cfg(extra_wait: f64) -> Config {
    let mut cfg = make_cfg(0.0, 10.0, 10.0, "  entropy_first: true");
    cfg.oneleg_wait_sec = extra_wait;
    cfg.oneleg_retry_sec = 0.05;
    cfg.oneleg_open_edge_bps = 10.0;
    cfg.oneleg_abort_bps = 10.0;
    cfg.hedge_leg_slippage_bps = 8.0;
    cfg.inventory_scale_bps = 0.0;
    cfg
}

fn oneleg_engine(cfg: Config, e_script: &[(&'static str, bool)]) -> T {
    let h = TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0);
    // the first hedge send finds the ask gone: the book moves right before the order is matched
    let once = Cell::new(true);
    *h.on_send.borrow_mut() = Some(Box::new(move |tv: &TV, _b, _q, _l| {
        if once.replace(false) {
            tv.set_levels(&[(99.99, 50.0)], &[(100.30, 50.0)]);
        }
    }));
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, e_script), h);
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    t
}

#[test]
fn oneleg_retry_fills_when_the_touch_comes_back() {
    let _g = begin();
    let t = oneleg_engine(oneleg_cfg(0.5), &[("fill", true); 4]);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert!(b == VenueId::Hedge && s == VenueId::Entropy);
    let h = Rc::clone(&t.h);
    run(async {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            h.set_levels(&[(99.99, 50.0)], &[(100.01, 50.0)]);
        });
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
    });
    let hs = t.h.sent();
    assert_eq!(hs.iter().map(|x| (x.side, x.filled > 0.0)).collect::<Vec<_>>(), vec![("BUY", false), ("BUY", true)]);
    // edge rule off the ACTUAL Entropy fill (its 2 bps bound, 100.1199): 100.1199 / (1 + 10 bps) = 100.0199
    approx(hs[1].limit, 100.0199, 1e-9);
    approx(hs[1].avg.unwrap(), 100.01, 1e-9);
    assert_eq!(t.e.sent().len(), 1, "no revert on Entropy");
    let st = t.eng.st.borrow();
    assert_eq!((st.one_leg_events, st.hedges), (0, 0));
    assert_eq!(st.recent_trades.back().map(|r| r.status.clone()), Some("canceled+chase/filled".to_string()));
    drop(st);
    approx(pos(&t, VenueId::Entropy) + pos(&t, VenueId::Hedge), 0.0, 1e-9);
    let l = logs();
    assert!(l.iter().any(|x| x.contains("[ONELEG] waiting 0.1s for LIGHTER (touch 100.3 vs limit 100.02)")), "{l:?}");
    assert!(has(&l, Level::Warning, "[CHASE] LIGHTER BUY 4.9995 @100.01 (limit 100.02): filled 4.9995"));
    assert!(!l.iter().any(|x| x.contains("[ONE-LEG]") || x.contains("[HEDGE]")));
}

#[test]
fn oneleg_abort_when_entropy_moves_against_the_revert() {
    let _g = begin();
    let t = oneleg_engine(oneleg_cfg(0.5), &[("fill", true); 4]);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    let e = Rc::clone(&t.e);
    let t0 = std::time::Instant::now();
    run(async {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            e.set_book(100.30, 100.32); // the revert (buy back on Entropy) got 16 bps dearer
        });
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
        t.eng.maybe_hedge().await.expect("hedge");
    });
    assert!(t0.elapsed().as_secs_f64() < 0.4, "aborted before the 0.5 s deadline");
    assert_eq!(t.h.sent().len(), 1, "no retry after the abort");
    let es = t.e.sent();
    assert_eq!(es.len(), 2);
    assert!(es[1].side == "BUY" && es[1].ro, "the unwind bought back on Entropy, reduce-only");
    let l = logs();
    assert!(l.iter().any(|x| x.contains("[ONELEG] abort: ENTROPY moved +16.0 bps against the revert (limit 10.0)")), "{l:?}");
    assert!(l.iter().any(|x| x.contains("[ONE-LEG] sell_entropy")));
    assert_eq!(t.eng.st.borrow().one_leg_events, 1);
}

#[test]
fn oneleg_sends_only_the_depth_inside_the_limit_then_gives_up() {
    let _g = begin();
    let t = oneleg_engine(oneleg_cfg(0.3), &[("fill", true); 4]);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    let h = Rc::clone(&t.h);
    run(async {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            h.set_levels(&[(99.99, 50.0)], &[(100.01, 2.0), (100.50, 50.0)]); // only 2 inside the limit
        });
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
        t.eng.maybe_hedge().await.expect("hedge");
    });
    let hs = t.h.sent();
    // the 2nd send is capped to the depth inside the limit; no 3rd send: the book never refreshed after it
    assert_eq!(hs.len(), 2, "{hs:?}");
    approx(hs[1].qty, 2.0, 1e-9);
    approx(hs[1].filled, 2.0, 1e-9);
    let es = t.e.sent();
    assert_eq!(es.len(), 2);
    approx(es[1].qty, 2.9995, 1e-9); // the unwind reverted the rest on Entropy
    let l = logs();
    assert!(l.iter().any(|x| x.contains("[ONELEG] gave up after") && x.contains("gap 2.9995 on LIGHTER goes to the unwind")), "{l:?}");
}

/// Reducing slice (band close of a +1 lot entered at -20 bps): the retry limit is the no-loss price,
/// not a fixed 8 bps, and the close fills once the touch is back inside it.
#[test]
fn oneleg_reducing_retry_uses_the_no_loss_limit() {
    let _g = begin();
    let mut cfg = make_cfg(-14.0, 2.0, 2.0, "  entropy_first: true");
    cfg.no_loss_exit = true;
    cfg.exit_min_edge_bps = 0.5;
    cfg.leg_slippage_bps = 2.0;
    cfg.hedge_leg_slippage_bps = 2.0;
    cfg.hedge_slippage_bps = 10.0;
    cfg.oneleg_wait_sec = 0.5;
    cfg.oneleg_retry_sec = 0.05;
    cfg.inventory_scale_bps = 0.0;
    let h = TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0);
    let once = Cell::new(true);
    *h.on_send.borrow_mut() = Some(Box::new(move |tv: &TV, _b, _q, _l| {
        if once.replace(false) {
            tv.set_levels(&[(99.98, 50.0)], &[(100.20, 50.0)]); // completing here would close the lot at a loss
        }
    }));
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true); 3]), h);
    t.e.set_book(99.90, 99.92);
    t.h.set_book(99.98, 100.00);
    set_pos(&t, 1.0, -1.0);
    {
        let mut st = t.eng.st.borrow_mut();
        st.lots = vec![Lot { qty: 1.0, prem: -20.0, h: LotH::Px(100.0) }];
        st.lots_side = 1;
    }
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert_eq!(s, VenueId::Entropy);
    let hh = Rc::clone(&t.h);
    run(async {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            hh.set_levels(&[(99.98, 50.0)], &[(100.05, 50.0)]); // exit -15 bps vs entry -20: +4.8 bps, still no-loss
        });
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
    });
    let hs = t.h.sent();
    assert_eq!(hs.iter().map(|x| (x.side, x.filled > 0.0)).collect::<Vec<_>>(), vec![("BUY", false), ("BUY", true)]);
    // the furthest no-loss price: profit = (exit - entry) - 0.2 >= 0.5  ->  exit >= -19.3 bps  ->  h <= 99.90/(1-19.3e-4) = 100.093
    assert!(hs[1].limit > 100.05 && hs[1].limit <= 100.0931 + 1e-9, "limit {}", hs[1].limit);
    approx(hs[1].avg.unwrap(), 100.05, 1e-9);
    let st = t.eng.st.borrow();
    assert!(st.lots.is_empty(), "the lot was closed by the retried hedge");
    drop(st);
    let l = logs();
    assert!(!l.iter().any(|x| x.contains("[NO-LOSS] reverted") || x.contains("forced completion")), "{l:?}");
}

/// Opening slice, first hedge send: the looser of the 8 bps bound and the edge bound.
#[test]
fn first_hedge_send_uses_the_looser_edge_bound_when_enabled() {
    let _g = begin();
    let mut cfg = oneleg_cfg(0.0);
    cfg.hedge_open_edge_bound = true;
    cfg.hedge_leg_slippage_bps = 0.5; // 100.01 * (1 + 0.5 bps) = 100.015 < edge bound 100.0199 (off the 100.1199 fill)
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]), TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0));
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let hs = t.h.sent();
    assert_eq!(hs.len(), 1);
    approx(hs[0].limit, 100.0199, 1e-9);
    assert!(has(&logs(), Level::Info, "[SEQ] hedge bound 100.015 -> 100.02 (edge rule: pair >= 10.0 bps from the midline at ENTROPY 100.12)"));
}

#[test]
fn first_hedge_send_keeps_the_slippage_bound_when_it_is_looser_or_disabled() {
    let _g = begin();
    for enabled in [false, true] {
        let mut cfg = oneleg_cfg(0.0);
        cfg.hedge_open_edge_bound = enabled; // 8 bps bound 100.09 is looser than the edge bound 100.0199
        let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]), TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0));
        t.e.set_book(100.14, 100.16);
        t.h.set_book(99.99, 100.01);
        let (b, s, p) = scan_plan(&t.eng).expect("plan");
        run(t.eng.execute(b, s, p, ctx())).expect("execute");
        approx(t.h.sent()[0].limit, 100.09, 1e-9);
    }
}

/// A rejected retry (429 / stream down / margin) is not resent: the rejection is carried into the
/// settle step, which pauses the venue exactly as Python does for a rejected hedge leg.
#[test]
fn oneleg_rejected_retry_pauses_the_venue_and_stops() {
    let _g = begin();
    let calls = Rc::new(Cell::new(0));
    let c2 = Rc::clone(&calls);
    let f: SendFn = Box::new(move |tv: &TV, is_buy, qty, limit, ro| {
        let k = c2.get() + 1;
        c2.set(k);
        if k == 1 {
            tv.record(is_buy, qty, limit, ro, "miss", 0.0, None);
            SendResult { status: "canceled-too-much-slippage".into(), filled_base: 0.0, avg_px: None, err: None, unresolved: false, coi: None }
        } else {
            tv.record(is_buy, qty, limit, ro, "429", 0.0, None);
            SendResult { status: "send-failed".into(), filled_base: 0.0, avg_px: None, err: Some("RATE_LIMITED: 429".into()), unresolved: false, coi: None }
        }
    });
    let h = TV::base(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, PxMode::Grid4, Mode::Custom(f));
    let t = engine(oneleg_cfg(0.5), TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true); 4]), h);
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    let hh = Rc::clone(&t.h);
    run(async {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            hh.set_book(99.99, 100.01); // a fresh frame: the retry goes out once
        });
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
    });
    assert_eq!(t.h.sent().iter().map(|x| x.res.as_str()).collect::<Vec<_>>(), vec!["miss", "429"]);
    assert!(t.eng.venue_limited(VenueId::Hedge), "the venue is paused after the 429");
    let l = logs();
    assert!(has(&l, Level::Warning, "[LIGHTER] rate limited — trading paused for 10s"), "{l:?}");
    assert!(l.iter().any(|x| x.contains("[ONELEG] LIGHTER rejected the retry (RATE_LIMITED: 429)")), "{l:?}");
    assert_eq!(l.iter().filter(|x| x.contains("[CHASE]")).count(), 1);
}

/// No retry goes out on a Lighter book that has not refreshed since the miss (a stale picture).
#[test]
fn oneleg_waits_for_a_fresh_book_frame() {
    let _g = begin();
    let t = oneleg_engine(oneleg_cfg(0.2), &[("fill", true); 4]);
    // the on_send hook moves the ask away for the first send; nothing moves it back: no frame, no retry
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    run(async {
        t.eng.execute(b, s, p, ctx()).await.expect("execute");
        t.eng.maybe_hedge().await.expect("hedge");
    });
    assert_eq!(t.h.sent().len(), 1);
    let l = logs();
    assert!(l.iter().any(|x| x.contains("[ONELEG] waiting") && x.contains("touch 100.3 vs limit")), "{l:?}");
    assert!(l.iter().any(|x| x.contains("[ONELEG] gave up after")), "{l:?}");
    assert_eq!(t.eng.st.borrow().one_leg_events, 1);
}

/// 11-09 DEF: a minimum-size slice clears the hedge minimum at the slippage bound but not at the
/// (lower) edge bound of a hedge SELL -> send at the slippage bound instead of keeping it as dust.
#[test]
fn edge_bound_falls_back_when_it_would_make_the_slice_dust() {
    let _g = begin();
    let mut cfg = oneleg_cfg(0.0);
    cfg.hedge_open_edge_bound = true;
    cfg.hedge_leg_slippage_bps = 0.5;
    let t = engine(cfg, TV::v(VenueId::Entropy, "ENTROPY", VenueKind::Hl, &[("fill", true)]), TV::bv(VenueId::Hedge, "LIGHTER", VenueKind::Lighter, 0.0));
    // Entropy cheap: buy ENTROPY, hedge SELL on LIGHTER
    t.e.set_book(99.84, 99.86);
    t.h.set_book(99.99, 100.01);
    let (b, s, p) = scan_plan(&t.eng).expect("plan");
    assert_eq!(b, VenueId::Entropy);
    let q = p.qty;
    // the hedge minimum sits between q x edge bound and q x slippage bound (99.99 x (1 - 0.5 bps) ~ 99.985)
    t.eng.st.borrow_mut().min_notional = q * 99.984;
    run(t.eng.execute(b, s, p, ctx())).expect("execute");
    let hs = t.h.sent();
    assert_eq!(hs.len(), 1, "sent, not kept as dust: {:?}", logs());
    assert!(hs[0].limit >= 99.984, "slippage bound, got {}", hs[0].limit);
    assert!(logs().iter().any(|x| x.contains("[SEQ] hedge bound back to")), "{:?}", logs());
}

/// 11-09 review: an Entropy IOC that fills nothing (hedge never sent) is not a trade — it takes no
/// Lighter order budget, does not make the engine wait for a new Lighter frame, and starts no cooldown.
#[test]
fn clean_entropy_miss_costs_no_hedge_budget_and_no_cooldown() {
    let _g = begin();
    let t = seq_engine(0.0);
    let (buy, sell, plan) = scan_plan(&t.eng).expect("plan");
    let h_traded = t.eng.st.borrow().v[VenueId::Hedge.idx()].last_traded_ts;
    run(t.eng.execute(buy, sell, plan, ctx())).expect("execute");
    assert!(t.h.sent().is_empty());
    let st = t.eng.st.borrow();
    assert!(st.sends[VenueId::Hedge.idx()].is_empty(), "hedge budget untouched");
    assert_eq!(st.sends[VenueId::Entropy.idx()].len(), 1);
    assert_eq!(st.v[VenueId::Hedge.idx()].last_traded_ts, h_traded, "hedge book still counts as current");
    assert!(st.v[VenueId::Entropy.idx()].last_traded_ts > h_traded);
    let cooldown = t.eng.cfg.borrow().cooldown_sec;
    assert!(entropy_arb_rs::clock::now() - st.last_trade_ts >= cooldown, "no cooldown after a clean miss");
}

/// ...and a slice that does fill charges the hedge budget once, at the hedge send.
#[test]
fn filled_slice_charges_the_hedge_budget_once() {
    let _g = begin();
    let t = seq_engine(1.0);
    let (buy, sell, plan) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(buy, sell, plan, ctx())).expect("execute");
    let st = t.eng.st.borrow();
    assert_eq!(st.sends[VenueId::Hedge.idx()].len(), 1);
    assert_eq!(st.sends[VenueId::Entropy.idx()].len(), 1);
}

/// 11-09 review: a live socket is not recent data. With the data-age gate on, a book whose newest
/// frame arrived late (exchange timestamp far behind our clock), or whose data is too old, blocks the scan.
#[test]
fn stale_or_lagging_book_data_blocks_the_scan() {
    let _g = begin();
    let t = seq_engine(1.0);
    assert!(scan_plan(&t.eng).is_some(), "gate off: plan");
    {
        let mut c = t.eng.cfg.borrow_mut();
        c.entropy_data_gap_sec = 8.0;
        c.hedge_data_gap_sec = 5.0;
        c.data_lag_sec = 2.0;
    }
    assert!(scan_plan(&t.eng).is_some(), "fresh data, no lag: plan");
    // the hedge feed is backlogged: its newest frame was 3 s old on arrival
    t.h.book.borrow_mut().lag_sec = 3.0;
    assert!(scan_plan(&t.eng).is_none());
    assert!(logs().iter().any(|x| x.contains("book data is old")), "{:?}", logs());
    t.h.book.borrow_mut().lag_sec = 0.05;
    assert!(scan_plan(&t.eng).is_some());
    // no Entropy book data for 9 s (the socket may still answer pings)
    t.e.book.borrow_mut().last_update_ts -= 9.0;
    assert!(scan_plan(&t.eng).is_none());
}

/// 11-13 review: a FAILED top-up must not start the 300 s cooldown (the leg keeps drifting toward
/// liquidation); the next poll tries again. A successful one still cools down.
#[test]
fn failed_topup_is_retried_at_the_next_poll() {
    let _g = begin();
    let t = topup_engine();
    t.h.add_err.set(true);
    run(t.eng.risk_actions()).expect("risk_actions");
    assert!(t.h.added.borrow().is_empty());
    assert!(logs().iter().any(|x| x.contains("[RISK] TOPUP failed on LIGHTER")), "{:?}", logs());
    t.h.add_err.set(false);
    run(t.eng.risk_actions()).expect("risk_actions");
    assert_eq!(t.h.added.borrow().len(), 1, "retried at once after the failure");
    // the success stamped the cooldown: a third poll with the same low distance adds nothing
    if let Some(m) = t.eng.st.borrow_mut().v[1].margin.as_mut() {
        *m = MarginSnap { leg: hl_leg(1, 5.0, 100.0, None, 82.0, 0.12, "lighter"), free: 120.0, equity: 500.0, ts: clock::now() };
    }
    run(t.eng.risk_actions()).expect("risk_actions");
    assert_eq!(t.h.added.borrow().len(), 1);
}

/// 11-13 TKN one-leg fix: a hedge that comes back short on its first attempt is counted; two within the
/// window pause OPENING slices; the pause ends on its own.
#[test]
fn repeated_hedge_misses_pause_openings() {
    let _g = begin();
    let mut cfg = make_cfg(0.0, 1.0, 1.0, "");
    cfg.entropy_first = true;
    cfg.open_pause_misses = 2;
    let t = engine(cfg, TV::stub(VenueId::Entropy, "ENTROPY", PxMode::Ident, seq_send(1.0)), TV::stub(VenueId::Hedge, "RH", PxMode::Ident, seq_send(0.0)));
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    let (buy, sell, plan) = scan_plan(&t.eng).expect("plan");
    run(t.eng.execute(buy, sell, plan, ctx())).expect("execute");
    assert_eq!(t.eng.st.borrow().hedge_miss_ts.len(), 1, "the missed hedge was counted");
    assert!(!logs().iter().any(|x| x.contains("[PAUSE]")), "one miss does not pause");
    set_pos(&t, 0.0, 0.0);
    t.eng.st.borrow_mut().last_trade_ts = 0.0;
    std::thread::sleep(std::time::Duration::from_millis(20));
    t.e.set_book(100.14, 100.16);
    t.h.set_book(99.99, 100.01);
    assert!(scan_plan(&t.eng).is_some(), "fresh books, no pause yet: plan");
    t.eng.note_hedge_miss(clock::now());
    assert!(logs().iter().any(|x| x.contains("[PAUSE] openings paused for 300s: 2 hedge misses in 300s")), "{:?}", logs());
    assert!(scan_plan(&t.eng).is_none(), "openings paused");
    t.eng.st.borrow_mut().open_pause_until = clock::now() - 1.0;
    assert!(scan_plan(&t.eng).is_some(), "pause over");
}

/// ...and a Lighter mid that ranged more than open_pause_range_bps over the window starts the pause too.
#[test]
fn fast_lighter_market_pauses_openings() {
    let _g = begin();
    let t = seq_engine(1.0);
    t.eng.cfg.borrow_mut().open_pause_range_bps = 100.0;
    assert!(scan_plan(&t.eng).is_some(), "quiet book: plan");
    let now = clock::now();
    {
        let mut b = t.h.book.borrow_mut();
        b.top_hist.push_back((now - 90.0, 97.0, 97.02)); // outside the 60 s window: ignored
        b.top_hist.push_back((now - 30.0, 98.99, 99.01));
        b.top_hist.push_back((now - 1.0, 99.99, 100.01));
    }
    assert!(scan_plan(&t.eng).is_none(), "~101 bps in 60 s: paused");
    assert!(logs().iter().any(|x| x.contains("[PAUSE] openings paused for 300s: LIGHTER mid ranged 101 bps in 60s")), "{:?}", logs());
}
