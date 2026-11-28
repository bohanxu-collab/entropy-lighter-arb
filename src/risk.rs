//! [H] Liquidation model (`entropy_arb/risk.py`): pure functions, no I/O.
//!
//! Spec: risk-io.md §4 (types, model_liq_px operation order, signed_distance truthiness — `liq == 0.0`
//! counts as missing -> inf, leg_distance, required_equity, topup_for_distance, project_open (always MODEL
//! liq, CR-1/C3-4), pair_divergence, venue_stress, stress_from_minutes, hl_leg, lighter_leg), §12 quirks
//! 17, 19, 20; tests.md §2.5 (golden values). `Leg` / `MarginSnap` are defined in `venue/mod.rs`.

pub use crate::venue::{Leg, MarginSnap};

use crate::pyfmt::{py_float_parse, py_int_parse};
use serde_json::Value;

/// risk.py:30
pub const INF: f64 = f64::INFINITY;
/// risk.py:189 — calibrated: HL isolated equity = marginUsed only.
pub const HL_ADD_UPNL: bool = false;

/// risk.py:98-102 (tests only).
#[derive(Debug, Clone, PartialEq)]
pub struct LiqLoss {
    pub at_risk: f64,
    pub maintenance_left: f64,
    pub fee: f64,
}

/// risk.py:127-132 (not used at runtime).
#[derive(Debug, Clone, PartialEq)]
pub struct PairRisk {
    pub distance: f64,
    pub dying_leg: Option<String>,
    pub surviving_side: i32,
    pub surviving_notional: f64,
}

/// risk.py:145-150 (tools only).
#[derive(Debug, Clone, PartialEq)]
pub struct VenueStress {
    pub topup_sum: f64,
    pub free: f64,
    pub shortfall: f64,
    pub per_leg: Vec<(String, f64, f64)>,
}

/// Python `max(a, b)` on floats: returns `a` unless `b > a` (first argument wins ties and NaN compares).
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// risk.py:62-70: `p - s * (E - l * q * p) / q / den`, evaluated left to right; `liq > 0` else 0.0.
pub fn model_liq_px(leg: &Leg) -> Option<f64> {
    if leg.side == 0 || leg.qty <= 0.0 || leg.mark <= 0.0 {
        return None;
    }
    let (l, s, q, p) = (leg.mmr, leg.side as f64, leg.qty, leg.mark);
    let den = 1.0 - l * s;
    if den <= 0.0 {
        return None;
    }
    // Python: p - ((s * (E - ((l * q) * p))) / q) / den
    let liq = p - s * (leg.equity - l * q * p) / q / den;
    Some(if liq > 0.0 { liq } else { 0.0 })
}

/// risk.py:73-78.
pub fn signed_distance(side: i32, mark: Option<f64>, liq_px: Option<f64>) -> f64 {
    // `not mark` / `not liq_px`: None and 0.0 are falsy (NaN is truthy)
    let (Some(mark), Some(liq)) = (crate::pyfmt::truthy(mark), crate::pyfmt::truthy(liq_px)) else {
        return INF;
    };
    if side == 0 {
        return INF;
    }
    side as f64 * (mark - liq) / mark
}

/// risk.py:81-83 (exchange liq wins unless None/0).
pub fn leg_distance(leg: &Leg) -> f64 {
    let liq = match crate::pyfmt::truthy(leg.liq_px) {
        Some(v) => Some(v),
        None => model_liq_px(leg),
    };
    signed_distance(leg.side, Some(leg.mark), liq)
}

/// risk.py:86-89.
pub fn required_equity(leg: &Leg, target: f64) -> f64 {
    leg.notional() * (leg.mmr * (1.0 - leg.side as f64 * target) + target)
}

/// risk.py:92-95.
pub fn topup_for_distance(leg: &Leg, target: f64) -> f64 {
    if leg.side == 0 || leg.qty <= 0.0 {
        return 0.0;
    }
    py_max(0.0, required_equity(leg, target) - leg.equity)
}

/// risk.py:105-109 (tests only).
pub fn loss_if_liquidated(leg: &Leg) -> LiqLoss {
    // `leg.liq_px or model_liq_px(leg) or 0.0`
    let liq = crate::pyfmt::truthy(leg.liq_px)
        .or_else(|| crate::pyfmt::truthy(model_liq_px(leg)))
        .unwrap_or(0.0);
    let n_liq = leg.qty * liq;
    LiqLoss { at_risk: py_max(leg.equity, 0.0), maintenance_left: leg.mmr * n_liq, fee: leg.liq_fee * n_liq }
}

/// risk.py:112-122 (`side = leg.side or (1 if add > 0 else -1)`; mark stays the snapshot mark).
pub fn project_open(leg: &Leg, add_qty: f64, px: f64, leverage: f64) -> Leg {
    // PY-QUIRK: risk-io §4.8 — add_qty == 0 on a flat leg gives side -1.
    let side = if leg.side != 0 {
        leg.side
    } else if add_qty > 0.0 {
        1
    } else {
        -1
    };
    let add = add_qty.abs();
    let q = leg.qty + add;
    // `leg.mark or px`
    let mark = if leg.mark != 0.0 { leg.mark } else { px };
    let eq = leg.equity + add * px / py_max(leverage, 1.0);
    let mut new = Leg { side, qty: q, mark, equity: eq, liq_px: None, ..leg.clone() };
    // PY-QUIRK: risk-io CR-1 — the projection always uses the MODEL liquidation price.
    new.liq_px = model_liq_px(&new);
    new
}

/// risk.py:135-140 (not used at runtime).
pub fn pair_divergence(a: &Leg, b: &Leg) -> PairRisk {
    let (da, db) = (leg_distance(a), leg_distance(b));
    if da == INF && db == INF {
        return PairRisk { distance: INF, dying_leg: None, surviving_side: 0, surviving_notional: 0.0 };
    }
    let (die, live, d) = if da <= db { (a, b, da) } else { (b, a, db) };
    PairRisk { distance: d, dying_leg: Some(die.venue.clone()), surviving_side: live.side, surviving_notional: live.notional() }
}

/// risk.py:153-169 (tools only).
pub fn venue_stress(legs: &[Leg], stress_by_symbol: &[(String, f64)], target: f64, free: f64) -> VenueStress {
    let mut rows = Vec::new();
    let mut total = 0.0;
    for leg in legs {
        if leg.side == 0 || leg.qty <= 0.0 {
            continue;
        }
        let s = stress_by_symbol.iter().find(|(k, _)| *k == leg.symbol).map(|(_, v)| *v).unwrap_or(0.05);
        let ps = leg.mark * (1.0 - leg.side as f64 * s);
        let es = leg.equity - leg.notional() * s;
        let stressed = Leg { mark: ps, equity: es, liq_px: None, ..leg.clone() };
        let need = topup_for_distance(&stressed, target);
        rows.push((leg.symbol.clone(), s, need));
        total += need;
    }
    VenueStress { topup_sum: total, free, shortfall: py_max(0.0, total - free), per_leg: rows }
}

/// risk.py:172-181 (tools only).
pub fn stress_from_minutes(mids: &[f64], window: usize, mult: f64, floor: f64) -> f64 {
    let mut worst = 0.0;
    for i in window..mids.len() {
        let (a, b) = (mids[i - window], mids[i]);
        if a > 0.0 && b > 0.0 {
            worst = py_max(worst, (b / a - 1.0).abs());
        }
    }
    py_max(worst * mult, floor)
}

/// Python truthiness of a JSON value (`x or default`): null, false, 0, 0.0, "" , [] and {} are falsy.
fn json_truthy(v: Option<&Value>) -> Option<&Value> {
    let v = v?;
    let t = match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    };
    if t {
        Some(v)
    } else {
        None
    }
}

/// Python `float(v)` of a JSON value. Python raises on an unparsable string; the venue catches that
/// (equity poll failed). The signature of the parsers cannot raise, so an unparsable value reads as NaN.
// DEVIATION: risk-io §4.12 — `float("abc")` raises in Python; here it becomes NaN (never seen on the wire).
fn json_float(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => py_float_parse(s).unwrap_or(f64::NAN),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => f64::NAN,
    }
}

/// `float(d.get(key) or 0.0)`.
fn get_f(d: &Value, key: &str) -> f64 {
    json_truthy(d.get(key)).map_or(0.0, json_float)
}

/// risk.py:192-205: from `clearinghouseState.assetPositions[i].position` (strings or numbers;
/// `liquidationPx` "0.0" string is truthy -> Some(0.0)).
pub fn hl_leg(pos: &Value, symbol: &str, add_upnl: Option<bool>) -> Leg {
    let szi = get_f(pos, "szi");
    let q = szi.abs();
    let ntl = get_f(pos, "positionValue").abs();
    let mark = if q != 0.0 { ntl / q } else { 0.0 };
    let max_lev = get_f(pos, "maxLeverage");
    let mmr = if max_lev != 0.0 { 1.0 / (2.0 * max_lev) } else { 0.0 };
    let mut eq = get_f(pos, "marginUsed");
    if add_upnl.unwrap_or(HL_ADD_UPNL) {
        eq += get_f(pos, "unrealizedPnl");
    }
    // PY-QUIRK: risk-io §4.12 — `float(liq) if liq else None`: the string "0.0" is truthy -> Some(0.0).
    let liq_px = json_truthy(pos.get("liquidationPx")).map(json_float);
    let side = if q != 0.0 {
        if szi > 0.0 {
            1
        } else {
            -1
        }
    } else {
        0
    };
    Leg { venue: "hl".to_string(), symbol: symbol.to_string(), side, qty: q, mark, liq_px, equity: eq, mmr, liq_fee: 0.0 }
}

/// Python `int(v)` of a JSON value (`int(-1.0)` truncates; `int("-1")` parses; anything else -> 1,
/// which is what the `or 1` default gives for missing/zero signs).
fn json_int(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().map_or(1, |f| f.trunc() as i64)),
        Value::String(s) => py_int_parse(s).unwrap_or(1),
        Value::Bool(b) => i64::from(*b),
        _ => 1,
    }
}

/// risk.py:208-217: from `/api/v1/account` `positions[i]` (`sign` 0/missing -> long).
pub fn lighter_leg(p: &Value, symbol: &str, mmf: f64, liq_fee: f64) -> Leg {
    let q = get_f(p, "position").abs();
    let ntl = get_f(p, "position_value").abs();
    let mark = if q != 0.0 { ntl / q } else { 0.0 };
    // PY-QUIRK: risk-io §12.20 — `int(p.get("sign") or 1)`: sign 0 or missing maps to long.
    let sign = json_truthy(p.get("sign")).map_or(1, json_int);
    let eq = get_f(p, "allocated_margin") + get_f(p, "unrealized_pnl");
    // `float(... or 0.0) or None`
    let liq_px = crate::pyfmt::truthy(Some(get_f(p, "liquidation_price")));
    let side = if q != 0.0 {
        if sign >= 0 {
            1
        } else {
            -1
        }
    } else {
        0
    };
    Leg { venue: "lighter".to_string(), symbol: symbol.to_string(), side, qty: q, mark, liq_px, equity: eq, mmr: mmf, liq_fee }
}
