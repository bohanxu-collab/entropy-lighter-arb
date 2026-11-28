//! [Integrator r2] SHADOW reconcile = mirror sync (DESIGN §12.22) and the SHADOW startup banner
//! (DESIGN §12.23).
//!
//! The same scenario runs in both modes: the engine's (simulated) positions differ from the chain.
//! * LIVE must behave exactly like Python's `_reconcile_positions(hedge=True)`: HL adopts the chain at
//!   once (`reconcile: chain` WARNING), Lighter opens the 90 s confirmation window, `_maybe_hedge` hedges
//!   the resulting net.
//! * SHADOW must never do any of that: no `reconcile:` / `not adopted yet` WARNING, no
//!   `reconcile_pending`, no send. The reads feed the mirror (positions from the exchange, lots from the
//!   live lots file) under the mirror guards.
#![allow(clippy::type_complexity)]

use entropy_arb_rs::book::{OrderBook, RawLevel, SharedBook};
use entropy_arb_rs::clock;
use entropy_arb_rs::config::{self, Config, EnvSource, HlCreds, LighterCreds};
use entropy_arb_rs::engine::{Engine, Lot, LotH, PathPlan, RunMode};
use entropy_arb_rs::logfmt::{self, Level, Sink};
use entropy_arb_rs::pyfmt;
use entropy_arb_rs::shadow::MirrorConfig;
use entropy_arb_rs::sync::{Event, NamedTask};
use entropy_arb_rs::venue::{MarginSnap, NotifyFn, SendResult, TerminalInfo, Venue, VenueError, VenueId, VenueKind};
use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, Once};

static SERIAL: Mutex<()> = Mutex::new(());
static LOG_INIT: Once = Once::new();

fn begin() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    LOG_INIT.call_once(|| {
        let _ = logfmt::init(Sink::Memory, Level::Debug);
    });
    clock::set_clock(Rc::new(clock::SystemClock));
    logfmt::capture_start();
    let _ = logfmt::capture_take();
    g
}

/// Captured `(level, logger, message)`.
fn logs() -> Vec<(Level, String, String)> {
    logfmt::capture_take().iter().filter_map(|l| logfmt::parse_line(l)).map(|p| (p.level, p.logger, p.msg)).collect()
}

fn run<F: Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, f)
}

fn tmpdir() -> PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let d = std::env::temp_dir().join(format!("j-shadow-rec-{}-{}-{}", std::process::id(), n, t));
    std::fs::create_dir_all(&d).expect("mkdir");
    d
}

/// The test config of the G suites; every file path lives under `<root>/live`.
fn make_cfg(root: &Path) -> Config {
    let live = root.join("live");
    std::fs::create_dir_all(live.join("logs")).expect("mkdir live");
    let p = root.join("cfg.yaml");
    let text = "\nthresholds:\n  midline_bps: 0.0\n  upper_bps: 1.0\n  lower_bps: 1.0\n\nexecution:\n  premium_persist_sec: 0.0\n  hedge_quiet_sec: 0.0\n  no_open_windows_et: \"\"\n  no_trade_windows_et: \"\"\n";
    std::fs::write(&p, text).expect("write cfg");
    let mut cfg = config::load_config(&p, &EnvSource::None, "ABC", "lighter-rh").expect("load_config");
    cfg.trades_csv = live.join("logs/trades-ABC.csv").display().to_string();
    cfg.recorder_csv = live.join("logs/minutes-L-ABC.csv").display().to_string();
    cfg.weights_file = live.join("weights.yaml").display().to_string();
    cfg.recorder_enabled = false;
    cfg
}

/// Stub venue: a fixed book, a chain position, every send fills at its limit and moves the chain.
struct SV {
    id: VenueId,
    name: &'static str,
    kind: VenueKind,
    book: SharedBook,
    chain: Cell<f64>,
    fail: Cell<bool>,
    sends: Cell<u32>,
    fetches: Cell<u32>,
}

impl SV {
    fn new(id: VenueId, name: &'static str, kind: VenueKind) -> Rc<SV> {
        let v = SV { id, name, kind, book: OrderBook::shared(), chain: Cell::new(0.0), fail: Cell::new(false), sends: Cell::new(0), fetches: Cell::new(0) };
        let lv = |p: f64| vec![RawLevel { px: pyfmt::repr_f64(p), sz: "50.0".into() }];
        v.book.borrow_mut().apply_hl(&lv(99.99), &lv(100.01), 0).expect("book");
        Rc::new(v)
    }
}

#[async_trait::async_trait(?Send)]
impl Venue for SV {
    fn id(&self) -> VenueId {
        self.id
    }
    fn name(&self) -> &str {
        self.name
    }
    fn kind(&self) -> VenueKind {
        self.kind
    }
    fn symbol(&self) -> &str {
        "ABC"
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
        pyfmt::px_round_grid(px, 4, round_up)
    }
    async fn send_taker(&self, is_buy: bool, qty: f64, limit_px: f64, _reduce_only: bool) -> Result<SendResult, VenueError> {
        self.sends.set(self.sends.get() + 1);
        self.chain.set(self.chain.get() + if is_buy { qty } else { -qty });
        Ok(SendResult { status: "filled".into(), filled_base: qty, avg_px: Some(limit_px), err: None, unresolved: false, coi: None })
    }
    async fn fetch_position(&self) -> Result<f64, VenueError> {
        self.fetches.set(self.fetches.get() + 1);
        tokio::task::yield_now().await; // a real REST read always yields to the loop
        if self.fail.get() {
            return Err(VenueError::new("TimeoutError", ""));
        }
        Ok(self.chain.get())
    }
    async fn fetch_margin(&self) -> Result<Option<MarginSnap>, VenueError> {
        Ok(None)
    }
    async fn fetch_equity(&self) -> Result<Option<(f64, Option<f64>)>, VenueError> {
        Ok(None)
    }
    async fn add_isolated_margin(&self, _usd: f64) -> Result<(), VenueError> {
        Ok(())
    }
    async fn entry_px(&self) -> Result<Option<f64>, VenueError> {
        Ok(None)
    }
    fn late_settlement(&self, _coi: i64) -> Option<TerminalInfo> {
        None
    }
    async fn warm_http(&self) {}
    async fn close(&self) {}
}

struct T {
    eng: Rc<Engine>,
    e: Rc<SV>,
    h: Rc<SV>,
    root: PathBuf,
}

/// Engine in `mode` with simulated/local positions `local` and exchange positions `chain`.
/// SHADOW with `mirror`: the mirror reads `<root>/live/logs/lots-ABC.json` (written here).
fn build(mode: RunMode, mirror: bool, local: (f64, f64), chain: (f64, f64)) -> T {
    let root = tmpdir();
    let cfg = make_cfg(&root);
    let paths = PathPlan::for_mode(mode, &cfg, &root.join("live"), &root.join("shadow")).expect("paths");
    std::fs::create_dir_all(root.join("shadow")).expect("mkdir shadow");
    let e = SV::new(VenueId::Entropy, "ENTROPY", VenueKind::Hl);
    let h = SV::new(VenueId::Hedge, "LIGHTER", VenueKind::Lighter);
    e.chain.set(chain.0);
    h.chain.set(chain.1);
    let ev: Rc<dyn Venue> = e.clone();
    let hv: Rc<dyn Venue> = h.clone();
    let eng = Engine::new(cfg, mode, paths, ev, hv).expect("engine");
    {
        let mut st = eng.st.borrow_mut();
        st.step = 1e-4;
        st.min_base = 1e-4;
        st.min_notional = 10.0;
        st.v[0].position = local.0;
        st.v[1].position = local.1;
        let ago = clock::now() - 60.0;
        st.v[0].last_traded_ts = ago;
        st.v[1].last_traded_ts = ago;
    }
    if mirror {
        let lots_path = eng.paths.live_lots_json.clone().expect("live lots path");
        std::fs::write(&lots_path, "{\"lots\": [[5.0, -30.0, 100.0]], \"side\": -1}").expect("write live lots");
        let mc = MirrorConfig::new(eng.paths.live_trades_csv.clone().expect("live trades"), lots_path);
        *eng.mirror_cfg.borrow_mut() = Some(mc);
    }
    T { eng, e, h, root }
}

fn pos(t: &T) -> (f64, f64) {
    let st = t.eng.st.borrow();
    (st.v[0].position, st.v[1].position)
}

fn reconcile_lines(l: &[(Level, String, String)]) -> Vec<String> {
    l.iter()
        .filter(|(_, _, m)| m.contains("reconcile: chain") || m.contains("not adopted yet") || m.contains("— confirmed") || m.starts_with("[HEDGE]"))
        .map(|(lv, _, m)| format!("{lv:?} {m}"))
        .collect()
}

// =============================================================================================
// LIVE: unchanged (Python `_reconcile_positions(hedge=True)`)
// =============================================================================================

/// HL chain differs: adopted at once with the WARNING; the net that follows is hedged.
#[test]
fn live_reconcile_adopts_hl_chain_and_hedges() {
    let _g = begin();
    let t = build(RunMode::Live, false, (-5.0, 5.0), (0.0, 5.0));
    run(t.eng.reconcile_positions(true, false)).expect("reconcile");
    let l = logs();
    assert!(
        l.iter().any(|(lv, lg, m)| *lv == Level::Warning && lg == "engine" && m == "[ENTROPY] reconcile: chain +0 vs local -5 — adopting chain"),
        "{l:?}"
    );
    assert_eq!(pos(&t).0, 0.0);
    assert!(t.e.sends.get() + t.h.sends.get() >= 1, "LIVE hedges the adopted net: {l:?}");
    assert!(l.iter().any(|(_, _, m)| m.starts_with("[HEDGE] net +5")), "{l:?}");
    let _ = std::fs::remove_dir_all(&t.root);
}

/// Lighter chain differs: the 90 s confirmation window opens (WARNING, `reconcile_pending`); no hedge.
#[test]
fn live_reconcile_opens_the_lighter_confirmation_window() {
    let _g = begin();
    let t = build(RunMode::Live, false, (-5.0, 5.0), (-5.0, 2.0));
    run(t.eng.reconcile_positions(true, false)).expect("reconcile");
    let l = logs();
    assert!(
        l.iter().any(|(lv, _, m)| *lv == Level::Warning
            && m == "[LIGHTER] position read +2 vs local +5 — not adopted yet (Lighter reads can lag); re-checking, new slices paused"),
        "{l:?}"
    );
    assert!(t.eng.st.borrow().reconcile_pending[1].is_some());
    assert_eq!(pos(&t), (-5.0, 5.0));
    assert_eq!(t.e.sends.get() + t.h.sends.get(), 0);
    let _ = std::fs::remove_dir_all(&t.root);
}

// =============================================================================================
// SHADOW: mirror sync instead of the comparison
// =============================================================================================

/// The LIVE scenario above in SHADOW: no reconcile WARNING, no hedge; positions and lots are mirrored.
#[test]
fn shadow_reconcile_mirrors_instead_of_adopting_and_hedging() {
    let _g = begin();
    let t = build(RunMode::Shadow, true, (-5.0, 5.0), (0.0, 5.0));
    run(t.eng.reconcile_positions(true, false)).expect("reconcile");
    let l = logs();
    assert_eq!(reconcile_lines(&l), Vec::<String>::new(), "{l:?}");
    assert!(!l.iter().any(|(lv, _, _)| *lv >= Level::Warning), "no WARNING at all: {l:?}");
    assert_eq!(t.e.sends.get() + t.h.sends.get(), 0, "no simulated hedge");
    assert_eq!(pos(&t), (0.0, 5.0));
    {
        let st = t.eng.st.borrow();
        assert_eq!(st.reconcile_pending, [None, None]);
        assert_eq!(st.lots, vec![Lot { qty: 5.0, prem: -30.0, h: LotH::Px(100.0) }]);
        assert_eq!(st.lots_side, -1);
        // cash moves like a reconcile adoption: -(0 - -5) * mid(100)
        assert_eq!(st.v[0].cash, -500.0);
    }
    assert!(
        l.iter().any(|(lv, lg, m)| *lv == Level::Info
            && lg == "shadow"
            && m == "[MIRROR] reconcile: ENTROPY -5 -> +0, LIGHTER +5 -> +5, lots 0 (0, side +0) -> 1 (5, side -1)"),
        "{l:?}"
    );
    // both reads happened through the venues' public fetch_position (one each)
    assert_eq!((t.e.fetches.get(), t.h.fetches.get()), (1, 1));
    // the shadow lots file is written under --log-dir only
    assert!(t.eng.paths.lots_write.starts_with(t.root.join("shadow")) && t.eng.paths.lots_write.exists());
    let _ = std::fs::remove_dir_all(&t.root);
}

/// A Lighter difference in SHADOW: no confirmation window, the read is mirrored at once.
#[test]
fn shadow_reconcile_never_opens_the_lighter_window() {
    let _g = begin();
    let t = build(RunMode::Shadow, true, (-5.0, 5.0), (-5.0, 2.0));
    run(async {
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
        t.eng.reconcile_positions(true, false).await.expect("reconcile");
    });
    let l = logs();
    assert_eq!(reconcile_lines(&l), Vec::<String>::new(), "{l:?}");
    assert_eq!(t.eng.st.borrow().reconcile_pending, [None, None]);
    assert_eq!(pos(&t), (-5.0, 2.0));
    assert_eq!(t.e.sends.get() + t.h.sends.get(), 0, "no simulated hedge of the live bot's net");
    let _ = std::fs::remove_dir_all(&t.root);
}

/// The mirror guards hold in the reconcile pass: an execution that starts while the reads are in flight
/// (`exec_seq` bumped) leaves the simulated positions alone.
#[test]
fn shadow_reconcile_mirror_skips_when_raced() {
    let _g = begin();
    let t = build(RunMode::Shadow, true, (-5.0, 5.0), (0.0, 0.0));
    let eng = Rc::clone(&t.eng);
    run(async move {
        let e2 = Rc::clone(&eng);
        let pass = tokio::task::spawn_local(async move { e2.reconcile_positions(false, false).await });
        tokio::task::yield_now().await;
        eng.st.borrow_mut().exec_seq += 1; // `_execute` started meanwhile
        pass.await.expect("join").expect("reconcile");
    });
    let l = logs();
    assert_eq!(pos(&t), (-5.0, 5.0), "{l:?}");
    assert!(l.iter().any(|(lv, _, m)| *lv == Level::Debug && m == "[MIRROR] reconcile: raced with an execution, skipped"), "{l:?}");
    assert_eq!(reconcile_lines(&l), Vec::<String>::new());
    let _ = std::fs::remove_dir_all(&t.root);
}

/// `--no-mirror`: the simulated positions are kept (no adoption, no window, no hedge of a difference).
#[test]
fn shadow_reconcile_without_mirror_keeps_simulated_positions() {
    let _g = begin();
    let t = build(RunMode::Shadow, false, (-5.0, 5.0), (0.0, 0.0));
    run(t.eng.reconcile_positions(true, false)).expect("reconcile");
    let l = logs();
    assert_eq!(reconcile_lines(&l), Vec::<String>::new(), "{l:?}");
    assert_eq!(pos(&t), (-5.0, 5.0));
    assert_eq!(t.eng.st.borrow().reconcile_pending, [None, None]);
    assert_eq!(t.e.sends.get() + t.h.sends.get(), 0);
    let _ = std::fs::remove_dir_all(&t.root);
}

/// Outage bookkeeping is the same as LIVE in SHADOW (it gates trading): 3 failed reads pause trading,
/// a successful probe resumes it; nothing is adopted meanwhile.
#[test]
fn shadow_reconcile_keeps_the_outage_bookkeeping() {
    let _g = begin();
    let t = build(RunMode::Shadow, true, (-5.0, 5.0), (0.0, 5.0));
    t.e.fail.set(true);
    run(async {
        for _ in 0..3 {
            t.eng.st.borrow_mut().venue_probe_at[0] = 0.0;
            t.eng.reconcile_positions(true, false).await.expect("reconcile");
        }
    });
    let l = logs();
    assert!(l.iter().any(|(lv, _, m)| *lv == Level::Warning && m == "[ENTROPY] position fetch failed (1): TimeoutError()"), "{l:?}");
    assert!(
        l.iter().any(|(lv, _, m)| *lv == Level::Critical
            && m == "[ENTROPY] API unreachable (3 attempts) — trading PAUSED; probing every 30s until it recovers"),
        "{l:?}"
    );
    assert!(t.eng.st.borrow().venue_down[0].is_some());
    assert_eq!(pos(&t), (-5.0, 5.0), "nothing mirrored while a read fails");
    assert_eq!(t.e.sends.get() + t.h.sends.get(), 0);
    t.e.fail.set(false);
    t.eng.st.borrow_mut().venue_probe_at[0] = 0.0;
    run(t.eng.reconcile_positions(true, false)).expect("reconcile");
    let l = logs();
    assert!(t.eng.st.borrow().venue_down[0].is_none());
    assert_eq!(t.eng.st.borrow().venue_fetch_fails[0], 0);
    assert!(l.iter().any(|(lv, _, m)| *lv == Level::Warning && m.starts_with("[ENTROPY] API recovered after")), "{l:?}");
    assert_eq!(pos(&t), (0.0, 5.0));
    assert_eq!(reconcile_lines(&l), Vec::<String>::new(), "{l:?}");
    let _ = std::fs::remove_dir_all(&t.root);
}

/// The strict startup reconcile is unchanged in SHADOW (starting positions from the chain).
#[test]
fn shadow_strict_startup_reconcile_still_reads_the_chain() {
    let _g = begin();
    let t = build(RunMode::Shadow, true, (0.0, 0.0), (-5.0, 5.0));
    run(t.eng.reconcile_positions(false, true)).expect("reconcile");
    let l = logs();
    assert_eq!(pos(&t), (-5.0, 5.0));
    assert!(l.iter().any(|(_, _, m)| m == "[ENTROPY] starting position from chain: -5"), "{l:?}");
    assert!(l.iter().any(|(_, _, m)| m == "[LIGHTER] starting position from chain: +5"), "{l:?}");
    let _ = std::fs::remove_dir_all(&t.root);
}

// =============================================================================================
// startup banner (DESIGN §12.23)
// =============================================================================================

fn banner_lines(mode: RunMode) -> Vec<String> {
    let t = build(mode, false, (0.0, 0.0), (0.0, 0.0));
    if mode == RunMode::Live {
        // the LIVE creds check needs complete creds; the stub venues never use them
        let mut cfg = t.eng.cfg.borrow_mut();
        cfg.entropy.hl_creds = Some(HlCreds { private_key: Some("placeholder".into()), account_address: Some("0x0".into()) });
        cfg.hedge.lighter_creds = Some(LighterCreds { account_index: Some(1), api_key_index: Some(1), api_private_key: Some("placeholder".into()) });
    }
    let eng = Rc::clone(&t.eng);
    run(async move {
        let e2 = Rc::clone(&eng);
        let task = tokio::task::spawn_local(async move { e2.run_inner().await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        eng.request_stop();
        let r = tokio::time::timeout(std::time::Duration::from_secs(60), task).await.expect("shutdown in time").expect("join");
        assert_eq!(r, Ok(()));
    });
    let _ = std::fs::remove_dir_all(&t.root);
    logs().into_iter().filter(|(lv, _, m)| *lv == Level::Warning && m.contains("real orders")).map(|(_, _, m)| m).collect()
}

#[test]
fn startup_banner_shadow_vs_live() {
    let _g = begin();
    assert_eq!(banner_lines(RunMode::Shadow), vec!["SHADOW — no real orders will be sent".to_string()]);
    assert_eq!(banner_lines(RunMode::Live), vec!["LIVE — real orders will be sent (use --record-only for credential-less data collection)".to_string()]);
}
