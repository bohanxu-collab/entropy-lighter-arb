//! [F] Dynamic caps, margin ledger hooks, order sizing, and the pre-trade risk gate.
//!
//! Spec: engine-1.md §8 (`_update_caps`, ledger, `_order_notional`, `_edge_scaled_usd`), config.md §5
//! (+ CC-3), engine-3.md §10.1-10.3 + C3-4 (gate uses the MODEL liquidation price), risk-io.md §5.3-5.4;
//! tests.md §2.6.4, §2.6.5. Python: engine.py:811-922, 2179-2249.
//!
//! Ledger: claims go to `PathPlan::ledger.claim_path`, `others_claims` reads `ledger.read_path`
//! (SHADOW: the live file, read-only, no lock). Bot name = `cfg.symbol` in both modes.

use super::{Engine, PyErr, CAP_STALE_SEC};
use crate::book::ArbPlan;
use crate::logfmt::names::ENGINE;
use crate::pyfmt::{fmt_f, fmt_pct, truthy, PyArg};
use crate::sizing::{self, CLAIM_TTL_SEC};
use crate::venue::{Leg, MarginSnap, VenueError, VenueId};
use crate::{log_debug, log_info, log_warning};

impl Engine {
    /// `_update_caps(now)` (engine.py:819-850). `Err` = `load_weights` raised (caller logs
    /// `log.exception("dynamic cap update failed")`, caps unchanged).
    pub fn update_caps(&self, now: f64) -> Result<(), PyErr> {
        // PY-QUIRK: engine-1 §12 Q-weights-valueerror — a raise leaves caps and _weights untouched.
        let w = sizing::load_weights(&self.paths.weights_file).map_err(|e| VenueError::new("ValueError", e.0))?;
        let (symbol, leverage, hard_cap) = {
            let cfg = self.cfg.borrow();
            (cfg.symbol.clone(), cfg.leverage, cfg.hard_cap_usd)
        };
        let e_mid = self.entropy().book().borrow().mid();
        let h_mid = self.hedge().book().borrow().mid();
        let px = truthy(e_mid).or_else(|| truthy(h_mid)).unwrap_or(0.0);
        let e_name = self.entropy().name().to_string();
        let h_name = self.hedge().name().to_string();
        let mut st = self.st.borrow_mut();
        st.weights = w.clone();
        let fresh = st.eq_ok_ts.iter().all(|t| now - *t <= CAP_STALE_SEC);
        let (e_eq, h_eq) = (st.v[0].equity, st.v[1].equity);
        let mut cap;
        match (&w, fresh, e_eq, h_eq) {
            (Some(w), true, Some(e_eq), Some(h_eq)) => {
                st.cap_stale_logged = false;
                let dep = sizing::deployable(e_eq, h_eq, w.buffer_entropy, w.buffer_hedge);
                let weight = w.get(&symbol.to_uppercase()).unwrap_or(0.0);
                cap = sizing::dynamic_cap(weight, dep, leverage as f64);
                let log_it = match st.cap_logged {
                    None => true,
                    Some(last) => (cap - last).abs() > 0.05 * if last > 1.0 { last } else { 1.0 },
                };
                if log_it {
                    let from = match st.cap_logged {
                        None => "start".to_string(),
                        Some(last) => fmt_f(last, 0),
                    };
                    log_info!(
                        ENGINE,
                        "[CAP] %s %s -> %.0f (weight %.0f%%, deployable %.0f: %s %.0f / %s %.0f, %dx)",
                        symbol.as_str(),
                        from,
                        cap,
                        weight * 100.0,
                        dep,
                        e_name.as_str(),
                        e_eq,
                        h_name.as_str(),
                        h_eq,
                        leverage
                    );
                    st.cap_logged = Some(cap);
                }
            }
            _ => {
                // close-only: hold what we have, open nothing
                cap = st.v[VenueId::Entropy.idx()].position.abs() * px;
                if !st.cap_stale_logged {
                    // PY-QUIRK: engine-1 §12 Q-cap-flags — "equity stale" also covers equity None.
                    let why = if w.is_none() { "weights file unreadable" } else { "equity stale" };
                    log_warning!(ENGINE, "[CAP] %s close-only: %s (cap %.0f)", symbol.as_str(), why, cap);
                    st.cap_stale_logged = true;
                }
            }
        }
        if hard_cap > 0.0 && cap > hard_cap {
            if !st.hard_cap_logged {
                log_warning!(ENGINE, "[LIMITS] dynamic cap %.0f clamped to the hard limit %.0f", cap, hard_cap);
                st.hard_cap_logged = true; // PY-QUIRK: engine-1 §12 Q-cap-flags — never reset
            }
            cap = hard_cap;
        }
        st.v[0].cap_usd = cap;
        st.v[1].cap_usd = cap;
        Ok(())
    }

    /// `_ledger_on()` (engine.py:852-853).
    pub fn ledger_on(&self) -> bool {
        let cfg = self.cfg.borrow();
        cfg.dynamic_caps || cfg.order_margin_frac > 0.0
    }

    /// `_claim_margin(buy, sell, plan)` (engine.py:855-864): `qty*limit/max(1, lev)` per leg; DEBUG
    /// `margin claim failed: %r`, stop at the first failure.
    pub fn claim_margin(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan) {
        if !self.ledger_on() {
            return;
        }
        let (symbol, leverage) = {
            let cfg = self.cfg.borrow();
            (cfg.symbol.clone(), cfg.leverage as f64)
        };
        let lev = if leverage > 1.0 { leverage } else { 1.0 };
        for (v, px) in [(buy, plan.buy_limit), (sell, plan.sell_limit)] {
            if let Err(e) = sizing::claim(&self.paths.ledger.claim_path, &symbol, v.key(), plan.qty * px / lev, None, CLAIM_TTL_SEC) {
                let r = match e.raw_os_error() {
                    Some(c) => format!("OSError({}, {})", c, crate::pyfmt::repr_str(&e.to_string())),
                    None => format!("OSError({})", crate::pyfmt::repr_str(&e.to_string())),
                };
                log_debug!(ENGINE, "margin claim failed: %r", PyArg::Repr(r));
                return;
            }
        }
    }

    /// `_others_claims(v)` (engine.py:866-872): 0.0 when the ledger is off or on any error.
    pub fn others_claims(&self, v: VenueId) -> f64 {
        if !self.ledger_on() {
            return 0.0;
        }
        let symbol = self.cfg.borrow().symbol.clone();
        let l = &self.paths.ledger;
        sizing::others_claims(&l.read_path, &symbol, v.key(), None, CLAIM_TTL_SEC, l.read_locks).unwrap_or(0.0)
    }

    /// `_order_notional(buy, sell, now)` (engine.py:874-908): FAIL-OPEN to `max_order_notional` when a
    /// margin snapshot is missing/stale; skiplog `%s: free margin too low ...`; INFO `[ORDER] ...` with 20%
    /// hysteresis.
    pub fn order_notional(&self, buy: VenueId, sell: VenueId, now: f64) -> f64 {
        let (frac, max_order, cap_frac, leverage, symbol, rc) = {
            let cfg = self.cfg.borrow();
            (cfg.order_margin_frac, cfg.max_order_notional, cfg.order_cap_frac, cfg.leverage as f64, cfg.symbol.clone(), cfg.risk.clone())
        };
        if frac <= 0.0 || self.reduces_entropy(buy, sell) {
            return max_order; // closing slices always use the fixed max
        }
        let w = self.st.borrow().weights.clone();
        let mut frees: Vec<f64> = Vec::with_capacity(2);
        for v in VenueId::ALL {
            let m = match self.risk_snap(v, now) {
                // PY-QUIRK: engine-1 §12 Q-failopen-size — missing/stale margin -> full size.
                None => return max_order,
                Some(m) => m,
            };
            let is_hedge = v == VenueId::Hedge;
            let reserve = if is_hedge && rc.hedge_reserve_usd >= 0.0 { rc.hedge_reserve_usd } else { rc.reserve_usd };
            let buf = match &w {
                Some(w) => {
                    if is_hedge {
                        w.buffer_hedge
                    } else {
                        w.buffer_entropy
                    }
                }
                None => 0.0,
            };
            let r = if rc.enabled { reserve } else { 0.0 };
            let ded = if r > buf { r } else { buf }; // max(buf, r)
            frees.push(m.free - self.others_claims(v) - ded);
        }
        let min_free = if frees[1] < frees[0] { frees[1] } else { frees[0] };
        let lev = if leverage > 1.0 { leverage } else { 1.0 };
        let mut usd = frac * (if min_free > 0.0 { min_free } else { 0.0 }) * lev;
        let mut ceiling = max_order;
        let e_cap = self.st.borrow().v[VenueId::Entropy.idx()].cap_usd;
        if cap_frac > 0.0 && e_cap > 0.0 {
            let c = cap_frac * e_cap;
            if c < ceiling {
                ceiling = c;
            }
        }
        if ceiling < usd {
            usd = ceiling;
        }
        let min_notional = self.st.borrow().min_notional;
        let (e_name, h_name) = (self.entropy().name().to_string(), self.hedge().name().to_string());
        if usd < min_notional {
            self.skiplog(
                "%s: free margin too low for an opening slice (%s %.0f / %s %.0f after buffers)",
                &[PyArg::from(symbol.as_str()), PyArg::from(e_name.as_str()), PyArg::F(frees[0]), PyArg::from(h_name.as_str()), PyArg::F(frees[1])],
            );
            return 0.0;
        }
        let logged = self.st.borrow().order_logged;
        let log_it = match logged {
            None => true,
            Some(last) => (usd - last).abs() > 0.2 * if last > 1.0 { last } else { 1.0 },
        };
        if log_it {
            log_info!(
                ENGINE,
                "[ORDER] %s opening slice $%.0f (free after buffers %s %.0f / %s %.0f, ceiling %.0f)",
                symbol.as_str(),
                usd,
                e_name.as_str(),
                frees[0],
                h_name.as_str(),
                frees[1],
                ceiling
            );
            self.st.borrow_mut().order_logged = Some(usd);
        }
        usd
    }

    /// `_edge_scaled_usd(plan, order_usd, threshold_bps)` (engine.py:910-922). Not used by the default setup.
    pub fn edge_scaled_usd(&self, plan: &ArbPlan, order_usd: f64, threshold_bps: f64) -> f64 {
        let (min_frac, full) = {
            let cfg = self.cfg.borrow();
            (cfg.edge_scale_min_frac, cfg.edge_scale_full_bps)
        };
        let net_bps = ((1.0 + plan.top_premium_bps / 1e4) * (1.0 - plan.sell_fee) / (1.0 + plan.buy_fee) - 1.0) * 1e4;
        let d = net_bps - threshold_bps;
        let excess = if d > 0.0 { d } else { 0.0 };
        let lo0 = if min_frac > 0.0 { min_frac } else { 0.0 };
        let lo = if 1.0 < lo0 { 1.0 } else { lo0 };
        let r = excess / full;
        let frac = lo + (1.0 - lo) * (if r < 1.0 { r } else { 1.0 });
        let min_notional = self.st.borrow().min_notional;
        let a = order_usd * frac;
        let b = min_notional * 1.05;
        let mx = if b > a { b } else { a };
        if mx < order_usd {
            mx
        } else {
            order_usd
        }
    }

    /// `_risk_snap(v, now)` (engine.py:2183-2187): `v.margin` unless None or `now - ts > stale_sec`.
    #[allow(clippy::neg_cmp_op_on_partial_ord)] // Python `not (now - ts > stale)` incl. NaN
    pub fn risk_snap(&self, v: VenueId, now: f64) -> Option<MarginSnap> {
        let stale = self.cfg.borrow().risk.stale_sec;
        let st = self.st.borrow();
        match &st.v[v.idx()].margin {
            Some(m) if !(now - m.ts > stale) => Some(m.clone()),
            _ => None,
        }
    }

    /// `_risk_gate(buy, sell, plan, now)` (engine.py:2189-2200): buy leg first.
    pub fn risk_gate(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, now: f64) -> Option<String> {
        if !self.cfg.borrow().risk.enabled {
            return None;
        }
        if now < self.st.borrow().risk_block_until {
            return Some("cooling down after an automatic reduce".to_string());
        }
        for (v, delta, px) in [(buy, plan.qty, plan.buy_limit), (sell, -plan.qty, plan.sell_limit)] {
            if let Some(why) = self.risk_gate_leg(v, delta, px, now) {
                return Some(why);
            }
        }
        None
    }

    /// `_risk_gate_leg(v, delta, px, now)` (engine.py:2202-2238): exact float compare `abs(pos) != base.qty`;
    /// messages `{name} liq distance after open {d:.1%} < {min:.0%}` and
    /// `{name} free ${free:.0f} - claimed ${c:.0f} - margin ${need:.0f} < reserve ${r:.0f}`.
    pub fn risk_gate_leg(&self, v: VenueId, delta: f64, px: f64, now: f64) -> Option<String> {
        let (rc, lev) = {
            let cfg = self.cfg.borrow();
            (cfg.risk.clone(), cfg.leverage as f64)
        };
        let name = self.v(v).name().to_string();
        let pos = self.position(v);
        let new = pos + delta;
        if new.abs() <= pos.abs() + 1e-12 {
            return None; // reducing: always allowed
        }
        let m = match self.risk_snap(v, now) {
            None => {
                return if rc.gate_fail_closed { Some(format!("{name} margin data stale")) } else { None };
            }
            Some(m) => m,
        };
        let (base, add): (Leg, f64) = if pos == 0.0 || (pos > 0.0) != (new > 0.0) {
            // a fresh (or flipped) leg
            (Leg { side: 0, qty: 0.0, equity: 0.0, liq_px: None, ..m.leg.clone() }, new)
        } else {
            let mut base = m.leg.clone();
            // PY-QUIRK: engine-3 §10.3 — exact float compare; a flat snapshot leg is kept flat.
            if base.side != 0 && pos.abs() != base.qty {
                let extra = pos.abs() - base.qty;
                base = Leg { qty: pos.abs(), equity: base.equity + extra * px / lev, liq_px: None, ..base };
            }
            (base, delta)
        };
        // engine-3 C3-4: project_open always uses the MODEL liquidation price
        let proj = crate::risk::project_open(&base, add, px, lev);
        let d = crate::risk::leg_distance(&proj);
        if d < rc.min_open_distance {
            return Some(format!("{name} liq distance after open {} < {}", fmt_pct(d, 1), fmt_pct(rc.min_open_distance, 0)));
        }
        let need = add.abs() * px / lev;
        let reserve = if v == VenueId::Hedge && rc.hedge_reserve_usd >= 0.0 { rc.hedge_reserve_usd } else { rc.reserve_usd };
        let claimed = self.others_claims(v);
        if m.free - claimed - need < reserve {
            return Some(format!(
                "{name} free ${} - claimed ${} - margin ${} < reserve ${}",
                fmt_f(m.free, 0),
                fmt_f(claimed, 0),
                fmt_f(need, 0),
                fmt_f(reserve, 0)
            ));
        }
        None
    }
}
