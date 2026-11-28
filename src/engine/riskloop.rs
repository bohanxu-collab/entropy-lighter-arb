//! [G] Balance loop (equity/margin polls -> caps -> risk actions), auto top-up, keep-alive loop.
//!
//! Spec: engine-3.md §10.1, §10.5-10.6, §12 (balance loop, keepalive), C3-3; risk-io.md §5.2, §5.5
//! (+ the SHADOW note: the top-up goes through `ShadowVenue::add_isolated_margin`, which only logs, and the
//! engine still stamps `_topup_ts` and replaces `v.margin` so later gate decisions match); config.md §5.1;
//! tests.md §2.6.5. Python: engine.py:2179-2347, 2528-2584.

use super::execute::{py_max, py_min};
use super::{Engine, PyResult, BALANCE_POLL_SEC};
use crate::clock;
use crate::logfmt::names::ENGINE;
use crate::pyfmt::{self, floor_step, or_f, PyArg};
use crate::risk;
use crate::venue::{Leg, MarginSnap, VenueError, VenueId, VenueKind};
use crate::{log_critical, log_debug, log_error, log_exception, log_warning};
use std::rc::Rc;

impl Engine {
    /// `_balance_loop()` (engine.py:2528-2571): first pass immediately; venues sequentially (Entropy then
    /// Hedge); leverage retry when flat and the lock is not `locked()`; `fetch_margin` + (HL) `fetch_equity`
    /// in ONE try (C3-3); `_update_caps`; `_risk_actions`; wait `stop` up to 30 s.
    pub async fn balance_loop(self: &Rc<Self>) {
        while !self.stop.is_set() {
            for v in VenueId::ALL {
                let venue = Rc::clone(self.v(v));
                if let Some(pend) = venue.leverage_pending().filter(|p| *p != 0) {
                    if self.position(v).abs() < 1e-12 && !self.lock(v).locked() {
                        // exchange refused the decrease while a position was open
                        if let Err(e) = venue.set_leverage(pend).await {
                            log_warning!(ENGINE, "[%s] leverage retry failed: %r", venue.name(), PyArg::Repr(e.py_repr()));
                        }
                    }
                }
                if let Err(e) = self.poll_balance(v).await {
                    log_debug!(ENGINE, "[%s] equity poll failed: %r", venue.name(), PyArg::Repr(e.py_repr()));
                }
            }
            if self.cfg.borrow().dynamic_caps {
                if let Err(e) = self.update_caps(clock::now()) {
                    log_exception!(ENGINE, e, "dynamic cap update failed");
                }
            }
            if let Err(e) = self.risk_actions().await {
                log_exception!(ENGINE, e, "risk actions failed");
            }
            self.stop.wait_timeout(BALANCE_POLL_SEC).await;
        }
    }

    /// The `try:` body of one venue's poll (engine.py:2539-2554). `fetch_margin` and `fetch_equity` share
    /// the try (C3-3): a margin error skips the equity read and keeps the old snapshot.
    async fn poll_balance(&self, v: VenueId) -> Result<(), VenueError> {
        let venue = Rc::clone(self.v(v));
        let mut m: Option<MarginSnap> = None;
        if self.risk_active() {
            m = venue.fetch_margin().await?;
            self.st.borrow_mut().v[v.idx()].margin = m.clone();
        }
        let got = match &m {
            Some(m) if venue.kind() == VenueKind::Lighter => Some((m.equity, Some(m.free))), // same account read
            _ => venue.fetch_equity().await?,
        };
        if let Some((eq, free)) = got {
            let now = clock::now();
            let mut st = self.st.borrow_mut();
            st.v[v.idx()].equity = Some(eq);
            st.v[v.idx()].free = free;
            st.eq_ok_ts[v.idx()] = now;
            if st.v[v.idx()].start_equity.is_none() {
                st.v[v.idx()].start_equity = Some(eq);
            }
        }
        Ok(())
    }

    /// `_risk_active()` (engine.py:2179-2181).
    pub fn risk_active(&self) -> bool {
        let cfg = self.cfg.borrow();
        let r = &cfg.risk;
        r.enabled || r.auto_topup || r.auto_reduce
    }
    /// `_venue_reserve(v)` (engine.py:2247-2249).
    pub fn venue_reserve(&self, v: VenueId) -> f64 {
        let cfg = self.cfg.borrow();
        let rc = &cfg.risk;
        if v == VenueId::Hedge && rc.hedge_reserve_usd >= 0.0 {
            rc.hedge_reserve_usd
        } else {
            rc.reserve_usd
        }
    }
    /// `_risk_once(key, every=600.0)` (engine.py:2240-2245).
    pub fn risk_once(&self, key: &str, every: f64) -> bool {
        let now = clock::now();
        let mut st = self.st.borrow_mut();
        if now - st.risk_logged.get(key).copied().unwrap_or(0.0) < every {
            return false;
        }
        st.risk_logged.insert(key.to_string(), now);
        true
    }
    /// `_risk_actions()` (engine.py:2251-2300): top-up `need = round(max(model, floor) + 0.005, 2)`; cooldown
    /// stamped BEFORE the attempt (and taken back if it fails); `async with _vlock` (suspending) around
    /// `add_isolated_margin`.
    pub async fn risk_actions(self: &Rc<Self>) -> PyResult<()> {
        let rc = self.cfg.borrow().risk.clone();
        if !(rc.auto_topup || rc.auto_reduce) {
            return Ok(()); // (also while halted: a halt is when a leg drifts most)
        }
        let now = clock::now();
        for v in VenueId::ALL {
            let Some(m) = self.risk_snap(v, now) else { continue };
            if m.leg.side == 0 {
                continue;
            }
            let venue = Rc::clone(self.v(v));
            let d = risk::leg_distance(&m.leg);
            if rc.auto_topup && d < rc.topup_distance {
                let need_model = risk::topup_for_distance(&m.leg, rc.topup_target_distance);
                // floor from the EXCHANGE distance
                let need_floor = m.leg.qty * m.leg.mark * py_max(0.0, rc.topup_target_distance - d) * (1.0 - py_min(py_max(m.leg.mmr, 0.0), 0.5));
                let need = pyfmt::py_round(py_max(need_model, need_floor) + 0.005, 2);
                if need <= 0.0 {
                    continue;
                }
                let last = self.st.borrow().topup_ts[v.idx()];
                if now - last < rc.topup_cooldown_sec {
                    continue; // also skips the reduce check below
                }
                let reserve = self.venue_reserve(v);
                if need <= m.free - reserve {
                    // stamped BEFORE the attempt
                    self.st.borrow_mut().topup_ts[v.idx()] = now;
                    let res = {
                        let _g = self.lock(v).acquire().await;
                        venue.add_isolated_margin(need).await
                    };
                    if let Err(e) = res {
                        log_error!(ENGINE, "[RISK] TOPUP failed on %s: %r", venue.name(), PyArg::Repr(e.py_repr()));
                        // DEVIATION: Python kept the 300 s cooldown after a FAILED top-up while
                        // the leg kept drifting toward liquidation; retry at the next poll instead
                        self.st.borrow_mut().topup_ts[v.idx()] = last;
                        continue;
                    }
                    // keep a conservative snapshot until the next poll
                    let new = MarginSnap {
                        free: m.free - need,
                        ts: now,
                        leg: Leg { equity: m.leg.equity + need, liq_px: None, ..m.leg.clone() },
                        equity: m.equity,
                    };
                    self.st.borrow_mut().v[v.idx()].margin = Some(new);
                    log_warning!(
                        ENGINE,
                        "[RISK] TOPUP %s +$%.2f: liq distance %.1f%% -> target %.0f%% (free was $%.0f)",
                        venue.name(),
                        need,
                        d * 100.0,
                        rc.topup_target_distance * 100.0,
                        m.free
                    );
                    continue;
                } else if self.risk_once(&format!("nofree-{}", v.key()), 600.0) {
                    log_warning!(
                        ENGINE,
                        "[RISK] %s at %.1f%% needs $%.2f but free is $%.0f (reserve $%.0f)",
                        venue.name(),
                        d * 100.0,
                        need,
                        m.free,
                        reserve
                    );
                }
            }
            let block_until = self.st.borrow().risk_block_until;
            if rc.auto_reduce && d < rc.hard_distance && now >= block_until {
                let why = format!(
                    "{} liq distance {} < {} and no collateral",
                    venue.name(),
                    pyfmt::fmt_pct(d, 1),
                    pyfmt::fmt_pct(rc.hard_distance, 0)
                );
                self.reduce_pair(rc.reduce_frac, why).await?;
                return Ok(());
            }
        }
        Ok(())
    }
    /// `_reduce_pair(frac, why)` (engine.py:2302-2347). NOT reachable for the default setup (auto_reduce forced off by the
    /// hard limits); port for completeness.
    pub async fn reduce_pair(self: &Rc<Self>, frac: f64, why: String) -> PyResult<()> {
        let (ep, hp) = (self.position(VenueId::Entropy), self.position(VenueId::Hedge));
        if ep == 0.0 || hp == 0.0 || (ep > 0.0) == (hp > 0.0) {
            return Ok(());
        }
        let full = py_min(ep.abs(), hp.abs());
        let (step, min_notional) = {
            let st = self.st.borrow();
            (st.step, st.min_notional)
        };
        let mut q = floor_step(frac * full, step);
        let px = or_f(self.entropy().book().borrow().mid(), 0.0);
        if q * px < min_notional {
            q = floor_step(full, step);
        }
        if q <= 0.0 {
            return Ok(());
        }
        let slip = self.cfg.borrow().hedge_slippage_bps / 1e4;
        {
            let _ge = self.lock(VenueId::Entropy).acquire().await;
            let _gh = self.lock(VenueId::Hedge).acquire().await;
            let mut reqs: Vec<(VenueId, bool, f64)> = Vec::new();
            for v in VenueId::ALL {
                let venue = Rc::clone(self.v(v));
                let is_buy = self.position(v) < 0.0;
                let r#ref = {
                    let b = venue.book();
                    let b = b.borrow();
                    if is_buy {
                        b.best_ask()
                    } else {
                        b.best_bid()
                    }
                };
                let Some(rf) = r#ref else {
                    log_error!(ENGINE, "[RISK] REDUCE aborted: no book on %s", venue.name());
                    return Ok(());
                };
                let limit = if is_buy { venue.px_round(rf * (1.0 + slip), true) } else { venue.px_round(rf * (1.0 - slip), false) };
                reqs.push((v, is_buy, limit));
            }
            log_critical!(ENGINE, "[RISK] REDUCE pair by %.6g (%.0f%%): %s", q, 100.0 * q / full, why);
            for (v, _, _) in &reqs {
                self.record_send(*v);
            }
            let ve = Rc::clone(self.v(reqs[0].0));
            let vh = Rc::clone(self.v(reqs[1].0));
            let (r0, r1) = tokio::join!(ve.send_taker(reqs[0].1, q, reqs[0].2, true), vh.send_taker(reqs[1].1, q, reqs[1].2, true));
            for ((v, b, _), r) in reqs.iter().zip([r0, r1]) {
                match r {
                    Ok(r) if !super::execute::err_truthy(&r) && !r.unresolved => {
                        let f = or_f(Some(r.filled_base), 0.0);
                        self.st.borrow_mut().v[v.idx()].position += if *b { f } else { -f };
                    }
                    Ok(r) => {
                        let what = if super::execute::err_truthy(&r) { r.err.unwrap_or_default() } else { "unresolved".to_string() };
                        log_error!(ENGINE, "[RISK] REDUCE leg on %s: %s", self.v(*v).name(), what);
                    }
                    Err(e) => {
                        log_error!(ENGINE, "[RISK] REDUCE leg on %s: %s", self.v(*v).name(), e.to_string());
                    }
                }
            }
        }
        {
            let reduce_block = self.cfg.borrow().risk.reduce_block_sec;
            let mut st = self.st.borrow_mut();
            st.armed = [None, None];
            st.last_trade_ts = clock::now();
            st.risk_block_until = clock::now() + reduce_block;
        }
        self.reconcile_evt.set();
        self.maybe_hedge().await
    }
    /// `_http_keepalive_loop()` (engine.py:2573-2584): every `http_keepalive_sec`, both `warm_http()`
    /// concurrently.
    pub async fn http_keepalive_loop(self: &Rc<Self>) {
        let secs = self.cfg.borrow().http_keepalive_sec;
        if secs <= 0.0 {
            return;
        }
        while !self.stop.is_set() {
            if self.stop.wait_timeout(secs).await {
                return;
            }
            let e = Rc::clone(self.entropy());
            let h = Rc::clone(self.hedge());
            tokio::join!(e.warm_http(), h.warm_http());
        }
    }
}
