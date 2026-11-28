//! [integrator] End-to-end SHADOW smoke test: the binary's own startup path (`main.rs::run_with`: CLI,
//! mode gate, config without `.env`, `PathPlan` + `assert_shadow_safe`, log file, hard limits, `[SHADOW]`
//! banner, current-thread runtime + LocalSet, `ShadowVenue` wrapping, mirror config, signals,
//! `Engine::run`) against in-process fake venues whose feed tasks push synthetic books that cross the band.
//! No network: the fake venues answer the public reads; every exchange write must be intercepted by
//! `ShadowVenue` (the fakes record any write that reaches them and the test fails on it).
//!
//! Asserts: exit code 0, an `[ARB]` decision and `[SIM]` fills in `engine-rs-TKN.log`, a
//! `trades-rs-TKN.csv` with Python's header + the latency columns, and no file created or changed
//! anywhere but the temporary `--log-dir` (live dir, config dir, cwd and the temp root are compared
//! before/after).

#[allow(dead_code, unused_imports)]
#[path = "../src/main.rs"]
mod main_bin;

use clap::Parser;
use entropy_arb_rs::book::{OrderBook, RawLevel, SharedBook};
use entropy_arb_rs::config::{Config, ConfVenueKind, VenueConf};
use entropy_arb_rs::engine::trades_csv::{CSV_HEADER, LATENCY_HEADER};
use entropy_arb_rs::engine::{Engine, RunMode};
use entropy_arb_rs::pyfmt;
use entropy_arb_rs::recorder::HEADER as MINUTES_HEADER;
use entropy_arb_rs::sync::{spawn_named, Event, NamedTask};
use entropy_arb_rs::venue::{FrameStamp, Leg, MarginSnap, NotifyFn, SendResult, TerminalInfo, Venue, VenueError, VenueId, VenueKind};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

/// Writes that reached a fake venue (must stay 0: ShadowVenue intercepts all of them).
static WRITES_REACHED_INNER: AtomicU32 = AtomicU32::new(0);
/// `start_tasks(live = true)` calls that reached a fake venue (must stay 0).
static LIVE_STREAMS_REQUESTED: AtomicU32 = AtomicU32::new(0);

const RUN_SEC: f64 = 5.0;

/// (price, size) text levels of one side
type Side = Vec<(&'static str, &'static str)>;

/// A keyless in-process venue: static metadata, synthetic book feed, public reads answered locally.
struct FakeVenue {
    id: VenueId,
    kind: VenueKind,
    conf: VenueConf,
    book: SharedBook,
    size_decimals: u32,
    min_base: f64,
    /// (bids, asks) pushed every 50 ms by the feed task
    levels: (Side, Side),
}

impl FakeVenue {
    fn make(id: VenueId, conf: &VenueConf) -> Rc<dyn Venue> {
        let (kind, size_decimals, min_base, levels) = match conf.kind {
            // Entropy io:TKN: szDecimals 1 (min base 0.1). Rich bids: sell Entropy ~60 bps over Lighter.
            ConfVenueKind::Hl => (
                VenueKind::Hl,
                1,
                0.1,
                (vec![("1.0060", "400.0"), ("1.0055", "400.0"), ("1.0050", "800.0")], vec![("1.0070", "400.0"), ("1.0075", "800.0")]),
            ),
            // Lighter TKN: sz_dec 2, min_base 5.00
            _ => (
                VenueKind::Lighter,
                2,
                5.0,
                (vec![("0.9990", "500.00"), ("0.9985", "900.00")], vec![("1.0000", "500.00"), ("1.0005", "900.00"), ("1.0010", "900.00")]),
            ),
        };
        Rc::new(FakeVenue { id, kind, conf: conf.clone(), book: OrderBook::shared(), size_decimals, min_base, levels })
    }
    fn write_reached(&self, what: &str) -> VenueError {
        WRITES_REACHED_INNER.fetch_add(1, Ordering::SeqCst);
        VenueError::runtime(format!("P0 violation: {what} reached the inner venue in SHADOW mode"))
    }
    fn leg(&self) -> Leg {
        Leg::flat(self.kind.as_str(), &self.conf.symbol, 0.05, 0.0)
    }
}

#[async_trait::async_trait(?Send)]
impl Venue for FakeVenue {
    fn id(&self) -> VenueId {
        self.id
    }
    fn name(&self) -> &str {
        &self.conf.label
    }
    fn kind(&self) -> VenueKind {
        self.kind
    }
    fn symbol(&self) -> &str {
        &self.conf.symbol
    }
    fn fee_bps(&self) -> f64 {
        self.conf.fee_bps
    }
    fn orders_per_min(&self) -> u32 {
        self.conf.orders_per_min.max(0) as u32
    }
    fn conf_cap_usd(&self) -> f64 {
        self.conf.cap_usd
    }
    fn size_decimals(&self) -> u32 {
        self.size_decimals
    }
    fn min_base(&self) -> f64 {
        self.min_base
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
        Err(self.write_reached("init_signer"))
    }
    async fn verify_identity(&self) -> Result<(), VenueError> {
        Err(self.write_reached("verify_identity"))
    }
    async fn set_leverage(&self, _lev: u32) -> Result<(), VenueError> {
        Err(self.write_reached("set_leverage"))
    }
    fn leverage_pending(&self) -> Option<u32> {
        None
    }
    fn start_tasks(&self, feed_stop: Rc<Event>, notify: NotifyFn, live: bool) -> Vec<NamedTask> {
        if live {
            LIVE_STREAMS_REQUESTED.fetch_add(1, Ordering::SeqCst);
        }
        let book = Rc::clone(&self.book);
        let (id, kind) = (self.id, self.kind);
        let bids: Vec<RawLevel> = self.levels.0.iter().map(|(p, s)| RawLevel::new(p, s)).collect();
        let asks: Vec<RawLevel> = self.levels.1.iter().map(|(p, s)| RawLevel::new(p, s)).collect();
        let name = if id == VenueId::Entropy { "book-entropy" } else { "book-hedge" };
        vec![spawn_named(name, async move {
            let mut n: i64 = 0;
            while !feed_stop.is_set() {
                n += 1;
                let now = entropy_arb_rs::clock::now();
                // one synchronous apply per frame, borrow dropped before notify (DESIGN §2)
                let ex_ts = {
                    let mut b = book.borrow_mut();
                    match kind {
                        VenueKind::Hl => {
                            let ms = (now * 1000.0) as i64 + n;
                            b.apply_hl(&bids, &asks, ms).map(|_| Some(ms))
                        }
                        VenueKind::Lighter => b.apply_lighter(Some(&bids), Some(&asks), true).map(|_| None),
                    }
                };
                if let Ok(ex_ts_ms) = ex_ts {
                    notify(FrameStamp { venue: id, recv_ts: now, ex_ts_ms });
                }
                if feed_stop.wait_timeout(0.05).await {
                    break;
                }
            }
        })]
    }
    fn ready_to_trade(&self) -> bool {
        // the wrapper must answer this itself (CH-2); the inner answer is irrelevant
        false
    }
    fn px_round(&self, px: f64, round_up: bool) -> f64 {
        let dec = match self.kind {
            VenueKind::Hl => pyfmt::hl_price_decimals(px, self.size_decimals),
            VenueKind::Lighter => 4,
        };
        pyfmt::px_round_grid(px, dec, round_up)
    }
    async fn send_taker(&self, _is_buy: bool, _qty: f64, _limit_px: f64, _reduce_only: bool) -> Result<SendResult, VenueError> {
        Err(self.write_reached("send_taker"))
    }
    async fn fetch_position(&self) -> Result<f64, VenueError> {
        Ok(0.0)
    }
    async fn fetch_margin(&self) -> Result<Option<MarginSnap>, VenueError> {
        Ok(Some(MarginSnap { leg: self.leg(), free: 1000.0, equity: 1000.0, ts: entropy_arb_rs::clock::now() }))
    }
    async fn fetch_equity(&self) -> Result<Option<(f64, Option<f64>)>, VenueError> {
        Ok(Some((1000.0, Some(1000.0))))
    }
    async fn add_isolated_margin(&self, _usd: f64) -> Result<(), VenueError> {
        Err(self.write_reached("add_isolated_margin"))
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

/// Every file under `root` (relative path -> (len, mtime)).
fn tree(root: &Path) -> BTreeMap<PathBuf, (u64, Option<SystemTime>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u64, Option<SystemTime>)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            let rel = p.strip_prefix(base).map(|r| r.to_path_buf()).unwrap_or_else(|_| p.clone());
            if md.is_dir() {
                out.insert(rel.join(""), (0, None));
                walk(base, &p, out);
            } else {
                out.insert(rel, (md.len(), md.modified().ok()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn write(p: &Path, text: &str) {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).expect("mkdir");
    }
    std::fs::write(p, text).expect("write");
}

#[test]
fn shadow_engine_end_to_end_against_fake_feeds() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let root = std::env::temp_dir().join(format!("shadow-smoke-{}-{}", std::process::id(), nanos));
    let (live, cfgdir, logs, cwd) = (root.join("live"), root.join("cfg"), root.join("logs"), root.join("cwd"));
    std::fs::create_dir_all(&cwd).expect("mkdir cwd");

    // config + hard limits + weights: the TKN deploy files (read-only copies)
    let deploy = manifest.join("tests/fixtures/example");
    let cfg_text = std::fs::read_to_string(deploy.join("config-TKN.yaml")).expect("deploy config");
    write(&cfgdir.join("config-TKN.yaml"), &cfg_text);
    write(&cfgdir.join("hard_limits.yaml"), &std::fs::read_to_string(deploy.join("hard_limits.yaml")).expect("hard limits"));
    write(&live.join("weights.yaml"), &std::fs::read_to_string(deploy.join("weights.yaml")).expect("weights"));
    // the live bot's minutes CSV (midline seed): 120 recent minutes at premium 0
    let now = entropy_arb_rs::clock::now();
    let mut minutes = MINUTES_HEADER.join(",") + "\r\n";
    let m0 = (now / 60.0) as i64 - 121;
    for k in 0..120 {
        let row: Vec<String> = MINUTES_HEADER
            .iter()
            .map(|h| match *h {
                "minute_ts" => ((m0 + k) * 60).to_string(),
                "time_utc" => "2026-11-04T00:00:00".to_string(),
                _ => "0".to_string(),
            })
            .collect();
        minutes.push_str(&(row.join(",") + "\r\n"));
    }
    write(&live.join("logs/minutes-L-TKN.csv"), &minutes);
    // a live lots file (flat) and an existing live trades CSV: read-only inputs
    write(&live.join("logs/lots-TKN.json"), "{\"side\": 0, \"lots\": []}");
    write(&live.join("logs/trades-TKN.csv"), &(CSV_HEADER.join(",") + "\r\n"));

    let before_root: Vec<PathBuf> = tree(&root).into_keys().collect();
    let before_live = tree(&live);
    let before_cfg = tree(&cfgdir);
    assert!(!logs.exists());

    let prev_cwd = std::env::current_dir().ok();
    std::env::set_current_dir(&cwd).expect("chdir");

    let args: Vec<String> = vec![
        "entropy-arb-rs".into(),
        "--symbol".into(),
        "TKN".into(),
        "--hedge".into(),
        "lighter".into(),
        "--config".into(),
        cfgdir.join("config-TKN.yaml").display().to_string(),
        "--log-dir".into(),
        logs.display().to_string(),
        "--live-dir".into(),
        live.display().to_string(),
        "--hl-address".into(),
        "0x00000000000000000000000000000000000000a1".into(),
        "--lighter-account-index".into(),
        "4242".into(),
        "--hard-limits".into(),
        cfgdir.join("hard_limits.yaml").display().to_string(),
        // never fall back to a real signer path, even by accident
        "--lighter-signer".into(),
        root.join("no-such-signer.so").display().to_string(),
    ];
    let cli = main_bin::Cli::try_parse_from(&args).expect("cli");
    let mode = main_bin::mode_from_cli(&cli).expect("mode");
    assert_eq!(mode, RunMode::Shadow);

    let hooks = main_bin::Hooks {
        make_venue: Some(Box::new(|id: VenueId, conf: &VenueConf, _cfg: &Config| Ok(FakeVenue::make(id, conf)))),
        on_engine: Some(Box::new(|eng: &Rc<Engine>| {
            let eng = Rc::clone(eng);
            tokio::task::spawn_local(async move {
                // SMOKE_RUN_SEC=<s> runs longer (manual soak: status loop, mirror, reconcile, midline sample)
                let secs = std::env::var("SMOKE_RUN_SEC").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(RUN_SEC);
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                eng.request_stop();
            });
        })),
    };
    let code = main_bin::run_with(cli, mode, hooks);
    if let Some(p) = prev_cwd {
        let _ = std::env::set_current_dir(p);
    }

    let log_path = logs.join("engine-rs-TKN.log");
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS), "exit code; log:\n{log}");

    // ---- P0: nothing reached the inner venues, no authenticated stream was requested
    assert_eq!(WRITES_REACHED_INNER.load(Ordering::SeqCst), 0, "an exchange write reached the inner venue; log:\n{log}");
    assert_eq!(LIVE_STREAMS_REQUESTED.load(Ordering::SeqCst), 0, "start_tasks(live=true) reached the inner venue");

    // ---- the decision log
    assert!(log.contains("[SHADOW] no exchange writes"), "banner missing; log:\n{log}");
    assert!(log.contains("[LIMITS] TKN checked against"), "limits line missing; log:\n{log}");
    assert!(log.contains("[MIDLINE] seeded 120 minutes from"), "midline seed missing; log:\n{log}");
    assert!(log.contains("[SIM] ENTROPY would set leverage 3x isolated"), "leverage not intercepted; log:\n{log}");
    let arb = log.lines().find(|l| l.contains("[ARB] sell_entropy: BUY LIGHTER")).unwrap_or_else(|| panic!("no [ARB] decision; log:\n{log}"));
    assert!(arb.contains("| SELL ENTROPY @>="), "{arb}");
    assert!(log.contains("[SIM] ENTROPY SELL"), "no simulated Entropy send; log:\n{log}");
    assert!(log.contains("[SIM] LIGHTER BUY"), "no simulated Lighter send; log:\n{log}");
    assert!(log.contains("[MIRROR] started"), "mirror not started; log:\n{log}");
    assert!(log.contains("shutdown — "), "no shutdown line; log:\n{log}");
    assert!(!log.contains("Traceback"), "unexpected traceback; log:\n{log}");

    // ---- the trades CSV: Python header + latency columns, one row per execution
    let csv = std::fs::read_to_string(logs.join("trades-rs-TKN.csv")).expect("trades-rs-TKN.csv written");
    let mut lines = csv.split("\r\n").filter(|l| !l.is_empty());
    let header = lines.next().expect("header");
    let want: Vec<&str> = CSV_HEADER.iter().chain(LATENCY_HEADER.iter()).copied().collect();
    assert_eq!(header, want.join(","));
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
    assert!(!rows.is_empty(), "no execution row");
    for r in &rows {
        assert_eq!(r.len(), want.len(), "{r:?}");
        assert_eq!(r[1], "sell_entropy");
        assert_eq!((r[2], r[3]), ("LIGHTER", "ENTROPY"));
        let book_ts: f64 = r[want.len() - 2].parse().expect("book_update_ts");
        let decided: f64 = r[want.len() - 1].parse().expect("decided_ts");
        assert!(book_ts > 0.0 && decided >= book_ts && decided - book_ts < 1.0, "latency columns {book_ts} {decided}");
    }

    // ---- P0: no file outside --log-dir created or changed
    assert_eq!(tree(&live), before_live, "the live dir changed");
    assert_eq!(tree(&cfgdir), before_cfg, "the config dir changed");
    assert!(tree(&cwd).is_empty(), "files created in the cwd: {:?}", tree(&cwd));
    let after_root: Vec<PathBuf> = tree(&root).into_keys().collect();
    let new: Vec<&PathBuf> = after_root.iter().filter(|p| !before_root.contains(p)).collect();
    assert!(!new.is_empty());
    for p in &new {
        assert!(p.starts_with("logs"), "created outside --log-dir: {}", p.display());
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        assert!(!(name.starts_with("console-") && name.ends_with(".log")), "console-*.log written: {}", p.display());
    }
    if std::env::var_os("SMOKE_KEEP").is_some() {
        eprintln!("kept {}", root.display());
    } else {
        let _ = std::fs::remove_dir_all(&root);
    }
}
