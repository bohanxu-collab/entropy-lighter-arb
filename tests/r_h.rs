//! [H] Review tests (risk / recorder / telemetry / shadow / main): divergences found in the
//! H-io-shadow review (NOTES/review-H-io-shadow.md). Expected values come from the Python
//! (`entropy_arb/recorder.py`, `venue_hl.py::_parse`, `venue_lighter.py::_handle_orders`).

use entropy_arb_rs::book::{OrderBook, Px, SharedBook};
use entropy_arb_rs::recorder::MinuteRecorder;
use entropy_arb_rs::shadow::simulate_ioc;
use entropy_arb_rs::venue::VenueKind;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn tmpdir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let d = std::env::temp_dir().join(format!("r_h_{name}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&d).expect("mkdir tmp");
    d
}

fn book(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> OrderBook {
    let now = entropy_arb_rs::clock::now();
    OrderBook {
        bids: bids.iter().map(|(p, s)| (Px(*p), *s)).collect::<BTreeMap<_, _>>(),
        asks: asks.iter().map(|(p, s)| (Px(*p), *s)).collect::<BTreeMap<_, _>>(),
        ready: true,
        alive_ts: now,
        last_update_ts: now,
        ..Default::default()
    }
}

fn shared(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> SharedBook {
    let b = OrderBook::shared();
    *b.borrow_mut() = book(bids, asks);
    b
}

const PY_HEADER: &str = "ts,direction,buy_venue,sell_venue,qty,buy_limit,sell_limit,buy_notional,sell_notional,exp_edge_usd,gross_edge_usd,marginal_premium_bps,midline_bps,inv_add_bps,ok,buy_fill,sell_fill,buy_status,sell_status,fill_edge_usd";

fn set_mtime(p: &std::path::Path, t: f64) {
    std::fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(t))
        .unwrap();
}

// =============================================================================================
// shadow: simulated fill sizes are what the exchange would report
// =============================================================================================

/// HL reports a fill as `filled.totalSz`, a decimal string on the szDecimals grid, and Python books
/// `float(totalSz)` (venue_hl.py:354-356): a 0.1 + 0.2 partial fill is booked as `float("0.3") == 0.3`.
/// The simulator summed the level sizes in floating point (0.30000000000000004).
#[test]
fn sim_hl_partial_fill_is_on_the_size_grid() {
    let b = book(&[(0.9, 5.0)], &[(1.0, 0.1), (1.0001, 0.2)]);
    let r = simulate_ioc(&b, VenueKind::Hl, true, 0.5, 2.0, 1, None);
    assert_eq!(r.status, "filled");
    assert_eq!(r.filled_base.to_bits(), 0.3_f64.to_bits(), "got {:?}", r.filled_base);
}

/// Lighter settles through the account stream: `float(o["filled_base_amount"])` of a decimal string with
/// `size_decimals` places (venue_lighter.py:104), i.e. `float("0.30") == 0.3`.
#[test]
fn sim_lighter_partial_fill_is_on_the_size_grid() {
    let b = book(&[(0.9, 5.0)], &[(1.0, 0.1), (1.0001, 0.2), (5.0, 10.0)]);
    let r = simulate_ioc(&b, VenueKind::Lighter, true, 0.5, 2.0, 2, Some(7));
    assert_eq!(r.status, "canceled-too-much-slippage");
    assert_eq!(r.filled_base.to_bits(), 0.3_f64.to_bits(), "got {:?}", r.filled_base);
    // sells walk the bids the same way
    let b = book(&[(1.0, 0.1), (0.9999, 0.2)], &[(1.1, 5.0)]);
    let r = simulate_ioc(&b, VenueKind::Lighter, false, 0.5, 0.5, 2, Some(8));
    assert_eq!(r.status, "canceled-not-enough-liquidity");
    assert_eq!(r.filled_base.to_bits(), 0.3_f64.to_bits(), "got {:?}", r.filled_base);
}

// =============================================================================================
// recorder: ZeroDivisionError path
// =============================================================================================

/// recorder.py:64-69: `e_mid / h_mid`, `e_bid / h_ask`, `h_bid / e_ask` raise ZeroDivisionError on a zero
/// divisor; `sample()` raises (logged by `run`), the minute aggregate keeps n == 0 and no row is ever
/// written (Python 3.12: "sample raised ZeroDivisionError('float division by zero')", file absent,
/// rows_written 0). The port added an inf/NaN sample and wrote a row. Unreachable with positive exchange
/// prices (is_fresh needs bid < ask), hence P2.
#[test]
fn recorder_zero_divisor_writes_no_row_like_python() {
    let dir = tmpdir("rec_zero");
    let path = dir.join("minutes-L-TKN.csv");
    let e = shared(&[(-1.0, 1.0)], &[(0.0, 1.0)]);
    let h = shared(&[(1.0, 1.0)], &[(1.1, 1.0)]);
    let mut r = MinuteRecorder::new(path.clone(), e, h, 5.0);
    r.sample(None);
    r.close();
    assert!(!path.exists(), "{}", std::fs::read_to_string(&path).unwrap_or_default());
    assert_eq!(r.rows_written.get(), 0);
}
