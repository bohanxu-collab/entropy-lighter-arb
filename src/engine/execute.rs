//! [G] Execution: `_execute_locked`, `_execute`, `_send_entropy_first`, `_chase`, `_close_gap_no_loss`, `_nl_unwind` +
//! `_nl_chase_limit` (Python engine, `execution.no_loss_unwind`),
//! `_book_fill`, `_send`, `_record_trade`.
//!
//! Spec: engine-2.md §7 (steps 1-28 of `_execute` in exact order, entropy-first 7.2, chase 7.4 + quirks,
//! close gap 7.5, `_send` 7.6), §8.3 (legs row), §11 Q-1..Q-16, C2-1 (unresolved chase re-marks the
//! ORIGINAL coi — reproduce: chase merges keep `coi`), C2-3 (STREAM_DOWN hedge leg), C2-4, C2-5
//! (reduce_only per call site); engine-1.md §7.8, C1-1; engine-3.md §7.1-7.2, §15.3; tests.md §2.6.7, §4.
//! Python: engine.py:603-622, 1172-1601.
//!
//! The fill-booking block (engine.py:1225-1261) is ONE synchronous span (no await). Both venue locks are
//! held (as [`LockGuard`]s moved in from `_evaluate`) for the whole `_execute`, including chase sleeps and
//! close-gap sends; they are released (dropped) BEFORE `_maybe_hedge`.
//! `exec_seq` (mirror guard) is bumped when the execution starts.

use super::trades_csv::TradeRow;
use super::{Direction, Engine, EvalCtx, PyResult, TradeRecord, ONE_LEG_WINDOW_SEC, POST_ONLY_PAUSE_SEC, POST_ONLY_WHY, RECENT_TRADES_MAX};
use crate::book::ArbPlan;
use crate::clock;
use crate::csvw::CsvField;
use crate::engine::scan::{is_margin_reject, is_post_only_reject};
use crate::logfmt::names::ENGINE;
use crate::pyfmt::{self, floor_step, or_f, truthy, PyArg};
use crate::sync::LockGuard;
use crate::telemetry::Telemetry;
use crate::venue::{SendResult, VenueId};
use crate::{log_error, log_exception, log_info, log_warning};
use std::rc::Rc;

/// Python truthiness of `info.get("err")` (a non-empty string).
pub(crate) fn err_truthy(info: &SendResult) -> bool {
    info.err.as_deref().is_some_and(|e| !e.is_empty())
}

/// `None` -> `PyArg::None`, else the string.
fn opt_str(s: Option<&str>) -> PyArg {
    s.map_or(PyArg::None, |s| PyArg::Str(s.to_string()))
}

/// `f"{x:.Nf}"` / `"%.Nf" % x` rendered for a CSV/legs cell.
fn csv_opt_f(x: Option<f64>) -> CsvField {
    x.map_or(CsvField::None, CsvField::F)
}

/// Clears `_lots_hold` when the close-gap future ends or is dropped (Python `finally`).
struct LotsHoldGuard<'a>(&'a Engine);

impl Drop for LotsHoldGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.0.st.try_borrow_mut() {
            st.lots_hold = false;
        }
    }
}

impl Engine {
    /// Venue display name (`v.name`).
    pub(crate) fn vname(&self, v: VenueId) -> String {
        self.v(v).name().to_string()
    }

    /// `_execute_locked(buy, sell, plan)` (engine.py:603-622): run `_execute`; `Err` ->
    /// `log.exception("execute failed")` (unresolved stays False); release BOTH locks (buy-venue first,
    /// then sell-venue); unresolved -> `_reconcile_evt.set()` else `await _maybe_hedge()` (its `Err`
    /// propagates to the strategy loop = "evaluate failed", skipping the final set); `_update_evt.set()`.
    pub async fn execute_locked(self: &Rc<Self>, buy: VenueId, sell: VenueId, plan: ArbPlan, guards: (LockGuard, LockGuard), ctx: EvalCtx) -> PyResult<()> {
        let mut unresolved = false;
        match self.execute(buy, sell, plan, ctx).await {
            Ok(u) => unresolved = u,
            Err(e) => {
                log_exception!(ENGINE, e, "execute failed");
            }
        }
        // finally: release buy-venue lock, then sell-venue lock (engine.py:616-617)
        let (g0, g1) = guards;
        let buy_lock = Rc::clone(self.lock(buy));
        let (first, second) = if Rc::ptr_eq(g0.lock(), &buy_lock) { (g0, g1) } else { (g1, g0) };
        drop(first);
        drop(second);
        if unresolved {
            self.reconcile_evt.set();
        } else {
            self.maybe_hedge().await?;
        }
        self.update_evt.set(); // freed venues may have a queued opportunity
        Ok(())
    }

    /// `_execute(buy, sell, plan)` (engine.py:1172-1346). Returns `Ok(unresolved)`.
    /// Logs `[ARB]`, `[TIMING]` (`batch=None`), `[%s] %s leg: %s`, `[SETTLED]`, `[ONE-LEG]`, HALTED lines,
    /// margin rejection; writes the trades CSV (with `ctx` latency columns in SHADOW).
    pub async fn execute(self: &Rc<Self>, buy: VenueId, sell: VenueId, plan: ArbPlan, ctx: EvalCtx) -> PyResult<bool> {
        // 1.
        if self.st.borrow().halted {
            return Ok(false);
        }
        // 2.-4.
        let inv_bps = self.inv_add_bps(buy, sell);
        let direction = Direction::of(sell);
        {
            let mut st = self.st.borrow_mut();
            st.last_trade_ts = clock::now();
            st.exec_seq += 1; // SHADOW mirror guard (DESIGN.md §5)
        }
        // 5.
        log_info!(
            ENGINE,
            "[ARB] %s: BUY %s %.6g @<=%.6g | SELL %s @>=%.6g | take $%.0f of $%.0f | prem %.2fbps | exp $%.4f",
            direction.as_str(),
            self.vname(buy),
            plan.qty,
            plan.buy_limit,
            self.vname(sell),
            plan.sell_limit,
            plan.buy_notional,
            plan.q_max_notional,
            plan.marginal_premium_bps,
            plan.exp_edge_usd()
        );
        // 6.-8.
        let (mut buy_bound, mut sell_bound) = self.leg_bounds(buy, sell, &plan);
        let reducing = self.reduces_entropy(buy, sell);
        // a no-loss close (Python engine.py:1268-1291): decided at plan by `no_loss_cap`, sent with bounds shrunk
        // so that fills at both of them still close every lot at >= exit_min_edge_bps (a take-profit close:
        // its `close_need`)
        let nl_close = reducing
            && self.cfg.borrow().no_loss_exit
            && !self.st.borrow().lots.is_empty()
            && self.position(VenueId::Entropy).abs() * plan.buy_limit >= self.st.borrow().min_notional;
        if nl_close {
            match self.reduce_bounds(buy, sell, &plan, ctx.close_need) {
                None => {
                    log_info!(ENGINE, "[NO-LOSS] %s: the plan no longer closes a lot in profit — not sent", direction.as_str());
                    return Ok(false);
                }
                Some(rb) => (buy_bound, sell_bound) = rb,
            }
            if let Some(need) = ctx.close_need {
                // only once it is sent; a fill shows in [SETTLED]
                let ent_buy = buy == VenueId::Entropy;
                let e_px = if ent_buy { plan.buy_limit } else { plan.sell_limit };
                let h_px = if ent_buy { plan.sell_limit } else { plan.buy_limit };
                let exit_prem = (e_px / h_px - 1.0) * 1e4;
                let worst = self
                    .lots_closed_by(plan.qty, Some(h_px))
                    .iter()
                    .map(|l| self.lot_profit_bps(l.prem, exit_prem, l.h.get(), Some(h_px)))
                    .fold(f64::INFINITY, py_min);
                log_info!(
                    ENGINE,
                    "[TP] %s: take-profit close sent, qty %.6g, worst lot %+.1f bps at plan, >= %+.1f bps at the send bounds",
                    direction.as_str(),
                    plan.qty,
                    worst,
                    need
                );
            }
        }
        // entropy-first: the hedge is only sent after an Entropy fill, so its order budget is charged there
        //
        let hedge_later = self.cfg.borrow().entropy_first;
        for v in [buy, sell] {
            if !(hedge_later && v == VenueId::Hedge) {
                self.record_send(v);
            }
        }
        // no_loss_unwind (Python engine.py:1316-1324): the chase prices the lagging leg of a no-loss close against
        // the filled one and a leg it cannot complete in profit is sent back (`nl_unwind`)
        let no_loss_unwind = self.cfg.borrow().no_loss_unwind;
        let nl_unwind = no_loss_unwind && nl_close;
        if !reducing {
            self.claim_margin(buy, sell, &plan);
        }
        // 9.
        let (e_v, h_v) = if sell == VenueId::Entropy { (sell, buy) } else { (buy, sell) };
        let quiet = (self.v(e_v).book().borrow().top_quiet_sec(), self.v(h_v).book().borrow().top_quiet_sec());
        let t_send = clock::now();
        // 10. send
        let entropy_first = self.cfg.borrow().entropy_first;
        // DEVIATION: `HLVenue.send_pair` batching is not ported (DESIGN.md §12 item 16); it needs two HL
        // venues on the same account, which the Entropy/Lighter pair (HL + Lighter) never has, so `res` stays None.
        let (binfo, sinfo) = if entropy_first {
            self.send_entropy_first(buy, sell, &plan, buy_bound, sell_bound, reducing, nl_close).await
        } else {
            // asyncio.gather(buy.send_taker(...), sell.send_taker(...), return_exceptions=True)
            let bv = Rc::clone(self.v(buy));
            let sv = Rc::clone(self.v(sell));
            let (rb, rs) = tokio::join!(bv.send_taker(true, plan.qty, buy_bound, false), sv.send_taker(false, plan.qty, sell_bound, false));
            // 11. normalisation of raised exceptions
            let norm = |r: Result<SendResult, crate::venue::VenueError>| match r {
                Ok(i) => i,
                Err(e) => SendResult::send_failed(e.py_repr()),
            };
            (norm(rb), norm(rs))
        };
        // opening pause: a hedge that came back short on its first attempt counts as a miss
        if entropy_first {
            let (ei, hi) = if sell == VenueId::Entropy { (&sinfo, &binfo) } else { (&binfo, &sinfo) };
            let ef = ei.filled_base;
            if ef > 0.0 && !ei.unresolved && !hi.status.starts_with("skipped") && ef - hi.filled_base > py_max(self.net_tol(), 0.05 * ef) {
                self.note_hedge_miss(clock::now());
            }
        }
        // 12. chase
        let oneleg_wait = self.cfg.borrow().oneleg_wait_sec;
        let (binfo, sinfo) = if !(binfo.unresolved || sinfo.unresolved) && oneleg_wait > 0.0 {
            // DEVIATION: wait/retry the Lighter leg at the economic bound before unwinding
            self.oneleg_wait(buy, sell, &plan, binfo, sinfo, (buy_bound, sell_bound), reducing).await
        } else if !(binfo.unresolved || sinfo.unresolved) {
            self.chase(buy, sell, &plan, binfo, sinfo, (buy_bound, sell_bound), reducing, nl_unwind).await
        } else {
            (binfo, sinfo)
        };
        // a no-loss close the chase could not complete in profit: take the filled leg back instead of a
        // market completion (Python engine.py:1322-1324)
        let (binfo, sinfo, undo) = if nl_unwind { self.nl_unwind(buy, sell, &plan, binfo, sinfo).await } else { (binfo, sinfo, None) };
        // 13.
        log_info!(
            ENGINE,
            "[TIMING] %s: entropy top quiet %.2fs, hedge top quiet %.2fs, send->settle %.0fms, batch=%s",
            direction.as_str(),
            quiet.0,
            quiet.1,
            (clock::now() - t_send) * 1000.0,
            PyArg::None // HLVenue.batch_supported stays None (batching never tried)
        );
        // 14.
        for (v, info, side) in [(buy, &binfo, "buy"), (sell, &sinfo, "sell")] {
            if err_truthy(info) {
                log_error!(ENGINE, "[%s] %s leg: %s", self.vname(v), side, opt_str(info.err.as_deref()));
            }
        }
        // 15. atomic block (engine.py:1225-1261): no await from here to the close gap.
        let bfill = binfo.filled_base;
        let sfill = sinfo.filled_base;
        let pre_e = self.position(VenueId::Entropy);
        {
            let mut st = self.st.borrow_mut();
            st.v[buy.idx()].position += bfill;
            st.v[sell.idx()].position -= sfill;
        }
        self.snap_position(buy);
        self.snap_position(sell);
        {
            let mut st = self.st.borrow_mut();
            if bfill != 0.0 {
                let bpx = or_f(binfo.avg_px, plan.buy_limit);
                let b = &mut st.v[buy.idx()];
                b.cash -= bfill * bpx * (1.0 + plan.buy_fee);
                b.volume_usd += bfill * bpx;
            }
            if sfill != 0.0 {
                let spx = or_f(sinfo.avg_px, plan.sell_limit);
                let s = &mut st.v[sell.idx()];
                s.cash += sfill * spx * (1.0 - plan.sell_fee);
                s.volume_usd += sfill * spx;
            }
        }
        if let Some((uv, uq, upx)) = undo {
            // same synchronous step as the slice fills: the lots never see the Entropy position without
            // its unwind
            self.book_fill(uv, uq > 0.0, uq.abs(), upx);
        }
        let matched = py_min(bfill, sfill);
        let mut fill_edge = 0.0;
        if matched > 0.0 {
            if let (Some(ba), Some(sa)) = (truthy(binfo.avg_px), truthy(sinfo.avg_px)) {
                fill_edge = matched * (sa * (1.0 - plan.sell_fee) - ba * (1.0 + plan.buy_fee));
                self.st.borrow_mut().total_fill_edge += fill_edge;
            }
        }
        log_info!(
            ENGINE,
            "[SETTLED] %s: buy %s %s %.6g/%.6g | sell %s %s %.6g/%.6g | matched %.6g | fill edge $%.4f",
            direction.as_str(),
            self.vname(buy),
            binfo.status.as_str(),
            bfill,
            plan.qty,
            self.vname(sell),
            sinfo.status.as_str(),
            sfill,
            plan.qty,
            matched,
            fill_edge
        );
        let no_loss_exit = self.cfg.borrow().no_loss_exit;
        if no_loss_exit && matched > 0.0 {
            // an unpriced fill (HL order-status poll) is lotted at the bound the order was sent with
            let bpx = or_f(binfo.avg_px, buy_bound);
            let spx = or_f(sinfo.avg_px, sell_bound);
            let ent_buy = buy == VenueId::Entropy;
            let e_px = if ent_buy { bpx } else { spx };
            let h_px = if ent_buy { spx } else { bpx };
            self.lots_fill(if ent_buy { 1 } else { -1 }, matched, (e_px / h_px - 1.0) * 1e4, pre_e, Some(h_px));
        }
        {
            let now = clock::now();
            let mut st = self.st.borrow_mut();
            // a venue that was never sent to (hedge skipped after an Entropy zero fill) did not trade:
            // its book is still good, do not wait for a new frame from it
            if binfo.status != "skipped" {
                st.v[buy.idx()].last_traded_ts = now;
            }
            if sinfo.status != "skipped" {
                st.v[sell.idx()].last_traded_ts = now;
            }
        }
        // 16. close gap (does not change binfo/sinfo/bfill/sfill: PY-QUIRK engine-2 Q-2)
        // with no_loss_unwind the Python engine has no close gap: what the unwind leaves goes to the hedger
        if reducing && no_loss_exit && !no_loss_unwind && !(binfo.unresolved || sinfo.unresolved) {
            self.close_gap_no_loss(buy, sell, &plan, &binfo, &sinfo).await;
        }
        // 17.
        let unresolved = binfo.unresolved || sinfo.unresolved;
        for (v, info) in [(buy, &binfo), (sell, &sinfo)] {
            if info.unresolved {
                // PY-QUIRK: engine-2 C2-1 (a chase-unresolved info still carries the first leg's coi)
                self.mark_unresolved(v, info, v == buy);
            }
        }
        // 18.
        let hard_err = binfo.err.is_some() || sinfo.err.is_some();
        // 19.
        let mut rate_limited = false;
        let mut margin_paused = false;
        let mut post_only = false;
        for (v, info) in [(buy, &binfo), (sell, &sinfo)] {
            if info.is_rate_limited_or_stream_down() {
                // nothing reached the book (429 / settlement stream down): pause the venue
                rate_limited = true;
                self.mark_limited(v, None, "rate limited");
            } else if is_margin_reject(info) {
                margin_paused = true;
                let why = match info.err.as_deref() {
                    Some(e) if !e.is_empty() => e.to_string(),
                    _ => info.status.clone(),
                };
                let why: String = why.chars().take(160).collect();
                log_warning!(ENGINE, "[%s] margin rejection — collateral exhausted, pausing venue: %s", self.vname(v), why);
                self.mark_limited(v, None, "rate limited");
            } else if is_post_only_reject(info) {
                post_only = true;
                self.mark_limited(v, Some(POST_ONLY_PAUSE_SEC), POST_ONLY_WHY);
            }
        }
        // exempt only if the post-only reject is the slice's ONLY problem (review 20261031-151308 #1)
        let post_only = post_only
            && !unresolved
            && [&binfo, &sinfo].iter().all(|i| i.err.is_none() || is_post_only_reject(i));
        // 20.-21.
        let one_leg = !unresolved && (bfill - sfill).abs() > py_max(self.net_tol(), 0.05 * py_max(bfill, sfill));
        let (max_one_leg, halt_resume_sec, max_consec) = {
            let cfg = self.cfg.borrow();
            (cfg.max_one_leg_events, cfg.halt_resume_sec, cfg.max_consecutive_errors)
        };
        if one_leg {
            let now = clock::now();
            let (n, events) = {
                let mut st = self.st.borrow_mut();
                st.one_leg_events += 1;
                st.one_leg_ts.push_back(now);
                while st.one_leg_ts.front().is_some_and(|t| now - *t > ONE_LEG_WINDOW_SEC) {
                    st.one_leg_ts.pop_front();
                }
                (st.one_leg_ts.len(), st.one_leg_events)
            };
            log_error!(
                ENGINE,
                "[ONE-LEG] %s: buy filled %.6g, sell filled %.6g (%d/%d in the last hour, %d this session)",
                direction.as_str(),
                bfill,
                sfill,
                n,
                max_one_leg,
                events
            );
            if (n as i64) >= max_one_leg {
                {
                    let mut st = self.st.borrow_mut();
                    st.halted = true;
                    if halt_resume_sec > 0.0 {
                        st.resume_at = Some(now + halt_resume_sec);
                    }
                }
                let (x, y) = if halt_resume_sec > 0.0 {
                    let mins = pyfmt::fmt_f(halt_resume_sec / 60.0, 0);
                    (format!("resumes in {mins} min"), format!("，{mins} 分钟后自动恢复"))
                } else {
                    ("check the books/latency before restarting".to_string(), String::new())
                };
                log_crit(n, x, y);
            }
        }
        // 22.
        self.st.borrow_mut().armed[direction.idx()] = None; // re-arm: next slice must persist again
        // 23.
        let sent_ok = !hard_err && !unresolved && !one_leg;
        let filled_any = bfill > 0.0 || sfill > 0.0;
        let e_filled = (if buy == VenueId::Entropy { bfill } else { sfill }) > 0.0;
        let margin_counts = margin_paused && one_leg && e_filled;
        if sent_ok {
            if filled_any {
                self.st.borrow_mut().consec_errors = 0; // a slice where nothing filled proves nothing (A9)
            }
        } else if !rate_limited
            && (!margin_paused || margin_counts)
            && (!post_only || one_leg)
            && (!one_leg || hard_err || margin_counts)
        {
            // PY-QUIRK: tests.md §5 Q1 (an unresolved slice counts toward consec_errors)
            let n = {
                let mut st = self.st.borrow_mut();
                st.consec_errors += 1;
                st.consec_errors
            };
            if n >= max_consec {
                {
                    let mut st = self.st.borrow_mut();
                    st.halted = true;
                    st.resume_at = None; // never auto-resumed (review A6)
                }
                crate::log_critical!(
                    ENGINE,
                    "HALTED after %d consecutive execution problems — flatten manually and restart / 连续执行异常，引擎已停止，请手动平仓后重启",
                    n
                );
            }
        }
        // 24.
        if sent_ok && filled_any {
            let mut st = self.st.borrow_mut();
            st.trades += 1;
            st.total_exp_edge += plan.exp_edge_usd();
        }
        // 25.-26.
        self.record_trade(direction, &plan, if unresolved { None } else { Some(fill_edge) }, format!("{}/{}", binfo.status, sinfo.status), sent_ok);
        self.log_csv(&TradeRow {
            direction,
            buy,
            sell,
            plan: plan.clone(),
            ok: sent_ok,
            bfill,
            sfill,
            bstatus: binfo.status.clone(),
            sstatus: sinfo.status.clone(),
            fill_edge,
            inv_bps,
            ctx,
        });
        // 27.-28.
        // a clean zero fill (Entropy IOC canceled, hedge never sent) is not a trade: no cooldown, the next
        // Entropy frame may fire again (G10 still wants a book newer than the cancel)
        let clean_miss = sent_ok && !filled_any;
        self.st.borrow_mut().last_trade_ts = if clean_miss { clock::now() - self.cfg.borrow().cooldown_sec } else { clock::now() };
        Ok(unresolved)
    }

    /// `_send_entropy_first(...)` (engine.py:1348-1398): Entropy IOC first; hedge sized
    /// `floor_step(ef, 10**-hedge.size_decimals)` (VENUE step); dust -> `skipped-below-min` WARNING;
    /// legs telemetry row; `[SEQ] entropy first: ...` INFO. Returns `(buy_info, sell_info)`.
    /// `reducing`: an OPENING slice with `hedge_open_edge_bound` sends the hedge at the looser of the
    /// slippage bound and the edge bound (DEVIATION); a reducing slice keeps its send
    /// bound. `nl_close` (Python engine.py:1471-1481): the hedge limit of a no-loss
    /// close is set from the ACTUAL Entropy fill — the loosest price that still closes the lots in profit
    /// (`close_limit`), never looser than the normal hedge bound; the shrunk bound when there is none.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_entropy_first(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, buy_bound: f64, sell_bound: f64, reducing: bool, nl_close: bool) -> (SendResult, SendResult) {
        let (e_v, h_v) = if sell == VenueId::Entropy { (sell, buy) } else { (buy, sell) };
        let e_buy = e_v == buy;
        let h_book = self.v(h_v).book();
        let h_at_send = Telemetry::top(&h_book.borrow());
        let t0 = clock::now();
        let einfo = self.send(e_v, e_buy, plan.qty, if e_buy { buy_bound } else { sell_bound }).await;
        let t1 = clock::now();
        let h_at_hedge = Telemetry::top(&h_book.borrow());
        let ef = or_f(Some(einfo.filled_base), 0.0);
        let skipped = SendResult::skipped("skipped");
        let mut hinfo = skipped.clone();
        let mut h_sent = false;
        let mut h_bound_used = if e_buy { sell_bound } else { buy_bound };
        if ef > 0.0 && !einfo.unresolved {
            let hv = Rc::clone(self.v(h_v));
            let step = pyfmt::pow10_neg(hv.size_decimals() as i32);
            let hq = floor_step(ef, step);
            let mut bound = if e_buy { sell_bound } else { buy_bound };
            if nl_close {
                if let Some(e_avg) = truthy(einfo.avg_px) {
                    let h_is_buy = !e_buy;
                    let normal = self.leg_bounds(buy, sell, plan);
                    let cap = if h_is_buy { normal.0 } else { normal.1 };
                    let ref_px = if h_is_buy { plan.buy_limit } else { plan.sell_limit };
                    if let Some(lim) = self.close_limit(h_v, h_is_buy, e_avg, hq, ref_px, Some(cap)) {
                        bound = lim;
                    }
                }
            }
            let slip_bound = bound;
            let (edge_bound_on, k_bps) = {
                let c = self.cfg.borrow();
                (c.hedge_open_edge_bound, c.oneleg_open_edge_bps)
            };
            if edge_bound_on && !reducing {
                let e_px = or_f(einfo.avg_px, if e_buy { buy_bound } else { sell_bound });
                // hedge buys when Entropy sold (!e_buy): looser = higher limit; hedge sells: looser = lower
                let dyn_bound = if e_buy { hv.px_round(self.open_edge_limit(false, e_px, k_bps), true) } else { hv.px_round(self.open_edge_limit(true, e_px, k_bps), false) };
                let looser = if e_buy { py_min(bound, dyn_bound) } else { py_max(bound, dyn_bound) };
                if looser != bound {
                    log_info!(ENGINE, "[SEQ] hedge bound %.6g -> %.6g (edge rule: pair >= %.1f bps from the midline at ENTROPY %.6g)", bound, looser, k_bps, e_px);
                    bound = looser;
                }
            }
            let min_notional = self.st.borrow().min_notional;
            let h_min = py_max(min_notional, hv.min_quote());
            // a wide edge bound (a pair far from parity) can push a minimum-size slice under the hedge
            // minimum at the LIMIT price although it clears it at the touch (it would be kept as dust):
            // then send at the slippage bound instead
            if bound != slip_bound && hq * bound < h_min && hq * slip_bound >= h_min {
                log_info!(ENGINE, "[SEQ] hedge bound back to %.6g: %.6g at %.6g is below %s's minimum $%.0f", slip_bound, hq, bound, hv.name(), h_min);
                bound = slip_bound;
            }
            if hq >= hv.min_base() && hq > 0.0 && hq * bound < h_min {
                // a tiny Entropy partial: the hedge venue would reject it. Keep it as dust.
                log_warning!(
                    ENGINE,
                    "[SEQ] entropy first: ENTROPY filled %.6g (~$%.2f) is below %s's minimum $%.0f — kept as dust",
                    ef,
                    hq * bound,
                    hv.name(),
                    h_min
                );
                hinfo = SendResult { status: "skipped-below-min".to_string(), ..skipped };
            } else if hq >= hv.min_base() && hq > 0.0 {
                h_bound_used = bound;
                self.record_send(h_v);
                hinfo = self.send(h_v, !e_buy, hq, bound).await;
                h_sent = true;
            }
        }
        let t2 = clock::now();
        {
            let mut tel = self.telemetry.borrow_mut();
            if let Some(t) = tel.as_mut() {
                let dir = if e_buy { "buy_entropy" } else { "sell_entropy" };
                let row = vec![
                    CsvField::Str(pyfmt::fmt_f(t0, 3)),
                    CsvField::Str(dir.to_string()),
                    CsvField::F(plan.qty),
                    CsvField::F(if e_buy { buy_bound } else { sell_bound }),
                    CsvField::F(h_bound_used),
                    csv_opt_f(h_at_send.0),
                    csv_opt_f(h_at_send.2),
                    CsvField::I(pyfmt::py_round_int((t1 - t0) * 1000.0)),
                    CsvField::Str(einfo.status.clone()),
                    CsvField::F(ef),
                    csv_opt_f(einfo.avg_px),
                    csv_opt_f(h_at_hedge.0),
                    csv_opt_f(h_at_hedge.2),
                    if h_sent { CsvField::I(pyfmt::py_round_int((t2 - t1) * 1000.0)) } else { CsvField::Str(String::new()) },
                    CsvField::Str(hinfo.status.clone()),
                    CsvField::F(or_f(Some(hinfo.filled_base), 0.0)),
                    csv_opt_f(hinfo.avg_px),
                ];
                t.legs(row);
            }
        }
        log_info!(
            ENGINE,
            "[SEQ] entropy first: %s %s %.6g/%.6g -> %s %s",
            self.vname(e_v),
            einfo.status.as_str(),
            ef,
            plan.qty,
            self.vname(h_v),
            hinfo.status.as_str()
        );
        if e_buy {
            (einfo, hinfo)
        } else {
            (hinfo, einfo)
        }
    }

    /// `_book_fill(v, is_buy, f, px)` (engine.py:1400-1406): venue's own fee; snap; `last_traded_ts = now`.
    pub fn book_fill(&self, v: VenueId, is_buy: bool, f: f64, px: f64) {
        let fee = self.v(v).fee_bps() / 1e4;
        {
            let mut st = self.st.borrow_mut();
            let s = &mut st.v[v.idx()];
            s.position += if is_buy { f } else { -f };
            s.cash += if is_buy { -f * px * (1.0 + fee) } else { f * px * (1.0 - fee) };
            s.volume_usd += f * px;
        }
        self.snap_position(v);
        self.st.borrow_mut().v[v.idx()].last_traded_ts = clock::now();
    }

    /// `_close_gap_no_loss(buy, sell, plan, binfo, sinfo)` (engine.py:1408-1502): complete (reduce_only,
    /// need = exit_min_edge EVEN for TP, Q-5) -> revert (not reduce_only) -> forced-completion ERROR.
    /// `_lots_hold` is set for the whole call and always cleared. Does NOT change binfo/sinfo (Q-2).
    pub async fn close_gap_no_loss(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, binfo: &SendResult, sinfo: &SendResult) {
        let bfill = binfo.filled_base;
        let sfill = sinfo.filled_base;
        let step = self.st.borrow().step;
        let min_base_pair = py_max(self.v(buy).min_base(), self.v(sell).min_base());
        let mut gap = floor_step((bfill - sfill).abs(), step);
        if gap <= 0.0 || gap < min_base_pair {
            return;
        }
        let (lead, lag) = if bfill > sfill { (buy, sell) } else { (sell, buy) };
        let lead_is_buy = lead == buy;
        let lag_is_buy = lag == buy;
        let lead_px = or_f(
            if lead_is_buy { binfo.avg_px } else { sinfo.avg_px },
            if lead_is_buy { plan.buy_limit } else { plan.sell_limit },
        );
        let min_notional = self.st.borrow().min_notional;
        let mins = |v: VenueId, q: f64, px: f64| -> bool {
            let vv = self.v(v);
            q >= vv.min_base() && q * px >= py_max(min_notional, vv.min_quote())
        };
        let (hedge_slippage_bps, leg_slippage_bps, hedge_leg_slippage_bps) = {
            let cfg = self.cfg.borrow();
            (cfg.hedge_slippage_bps, cfg.leg_slippage_bps, cfg.hedge_leg_slippage_bps)
        };
        self.st.borrow_mut().lots_hold = true;
        let _hold = LotsHoldGuard(self);
        // 1. complete only if still no-loss
        let lag_v = Rc::clone(self.v(lag));
        let r#ref = {
            let b = lag_v.book();
            let b = b.borrow();
            if lag_is_buy {
                b.best_ask()
            } else {
                b.best_bid()
            }
        };
        if let Some(rf) = truthy(r#ref) {
            let slip_h = hedge_slippage_bps / 1e4;
            let comp = if lag_is_buy { lag_v.px_round(rf * (1.0 + slip_h), true) } else { lag_v.px_round(rf * (1.0 - slip_h), false) };
            let (e_px, h_px) = if lead == VenueId::Entropy { (lead_px, comp) } else { (comp, lead_px) };
            let exit_prem = (e_px / h_px - 1.0) * 1e4;
            // PY-QUIRK: engine-2 Q-5 (need = exit_min_edge_bps even for a take-profit close)
            if self.lots_allowed(exit_prem, Some(h_px), None) >= gap - 1e-9 && mins(lag, gap, comp) {
                self.record_send(lag);
                let r = match lag_v.send_taker(lag_is_buy, gap, comp, true).await {
                    Ok(r) => r,
                    Err(e) => SendResult::send_failed(e.py_repr()),
                };
                if r.unresolved {
                    self.mark_unresolved(lag, &r, lag_is_buy);
                    return;
                }
                let f = or_f(Some(r.filled_base), 0.0);
                if f > 0.0 {
                    let px = or_f(r.avg_px, comp);
                    self.book_fill(lag, lag_is_buy, f, px);
                    self.lots_take(f, Some(if lag == VenueId::Hedge { px } else { lead_px }));
                    self.lots_save();
                    log_warning!(
                        ENGINE,
                        "[NO-LOSS] completed the close gap: %s %s %.6g @%.6g, exit %+.1f bps still no-loss",
                        lag_v.name(),
                        if lag_is_buy { "BUY" } else { "SELL" },
                        f,
                        px,
                        exit_prem
                    );
                    gap = floor_step(gap - f, step);
                }
            }
        }
        // 2. revert what is left
        if gap > 0.0 && mins(lead, gap, lead_px) {
            // DEVIATION: the Entropy revert used leg_slippage_bps (2 bps) and a miss became a
            // "forced completion" (the hedger closes the lot at a loss); the wider hedge bound rarely misses.
            let slip_l = (if lead == VenueId::Entropy {
                hedge_slippage_bps
            } else if hedge_leg_slippage_bps >= 0.0 {
                hedge_leg_slippage_bps
            } else {
                leg_slippage_bps
            }) / 1e4;
            let rv_buy = !lead_is_buy;
            let lead_v = Rc::clone(self.v(lead));
            let touch = {
                let b = lead_v.book();
                let b = b.borrow();
                if rv_buy {
                    b.best_ask()
                } else {
                    b.best_bid()
                }
            };
            let touch = touch.unwrap_or(if lead_is_buy { plan.buy_limit } else { plan.sell_limit });
            let rv_px = if rv_buy { lead_v.px_round(touch * (1.0 + slip_l), true) } else { lead_v.px_round(touch * (1.0 - slip_l), false) };
            self.record_send(lead);
            let r = match lead_v.send_taker(rv_buy, gap, rv_px, false).await {
                Ok(r) => r,
                Err(e) => SendResult::send_failed(e.py_repr()),
            };
            if r.unresolved {
                self.mark_unresolved(lead, &r, rv_buy);
                return;
            }
            let f = or_f(Some(r.filled_base), 0.0);
            if f > 0.0 {
                let px = or_f(r.avg_px, rv_px);
                self.book_fill(lead, rv_buy, f, px);
                log_warning!(
                    ENGINE,
                    "[NO-LOSS] reverted %.6g on %s @%s: completing the close would have been a loss; the original lots are kept",
                    f,
                    lead_v.name(),
                    px
                );
                gap = floor_step(gap - f, step);
            }
        }
        if gap > 0.0 && gap >= min_base_pair {
            log_error!(
                ENGINE,
                "[NO-LOSS] forced completion: %.6g of the close could neither complete without a loss nor revert; the hedger completes it at market (a known loss)",
                gap
            );
        }
    }

    /// `_chase(buy, sell, plan, binfo, sinfo, bounds, reducing)` (engine.py:1504-1584): up to
    /// `chase_attempts`; 0.25 s sleep on attempt 0 when the book does not qualify; WARNING
    /// `[CHASE] %s %s %.6g @%s (limit %.6g): filled %.6g` (`@%s` = repr or None); merges keep `coi`.
    /// `nl_close` (no_loss_unwind): the lagging leg's limit is `nl_chase_limit`; no chase when it is None.
    #[allow(clippy::too_many_arguments)]
    pub async fn chase(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, binfo: SendResult, sinfo: SendResult, bounds: (f64, f64), reducing: bool, nl_close: bool) -> (SendResult, SendResult) {
        let (attempts, gb) = {
            let cfg = self.cfg.borrow();
            (cfg.chase_attempts, cfg.chase_giveback_bps / 1e4)
        };
        let mut binfo = binfo;
        let mut sinfo = sinfo;
        let mut attempt: i64 = 0;
        while attempt < attempts {
            let cur = attempt;
            attempt += 1;
            let bfill = binfo.filled_base;
            let sfill = sinfo.filled_base;
            let (step, min_notional) = {
                let st = self.st.borrow();
                (st.step, st.min_notional)
            };
            let gap = floor_step((bfill - sfill).abs(), step);
            if gap <= 0.0 || gap < py_max(self.v(buy).min_base(), self.v(sell).min_base()) {
                break;
            }
            let lag_px = if bfill < sfill { plan.buy_limit } else { plan.sell_limit };
            let lag_v = if bfill < sfill { buy } else { sell };
            let lag_info = if lag_v == buy { &binfo } else { &sinfo };
            if err_truthy(lag_info) || is_margin_reject(lag_info) {
                break; // rejected (margin / 429 / stream down): an immediate resend cannot fill (review A3)
            }
            if gap * lag_px < py_max(min_notional, self.v(lag_v).min_quote()) {
                break; // below the venue minimum: dust, not a chase
            }
            let (lag, is_buy, limit, ok) = if bfill < sfill {
                // sold more than bought: buy the gap
                let lv = self.v(buy);
                let limit = if nl_close {
                    match self.nl_chase_limit(buy, true, &binfo, &sinfo, plan, gap) {
                        Some(l) => l,
                        None => break, // cannot complete in profit: the unwind takes over
                    }
                } else if reducing {
                    bounds.0
                } else {
                    bounds.0 * (1.0 + gb)
                };
                let limit = lv.px_round(limit, false);
                let ok = or_f(lv.book().borrow().best_ask(), 1e18) <= limit;
                (buy, true, limit, ok)
            } else {
                // bought more than sold: sell the gap
                let lv = self.v(sell);
                let limit = if nl_close {
                    match self.nl_chase_limit(sell, false, &sinfo, &binfo, plan, gap) {
                        Some(l) => l,
                        None => break,
                    }
                } else if reducing {
                    bounds.1
                } else {
                    bounds.1 * (1.0 - gb)
                };
                let limit = lv.px_round(limit, true);
                let ok = or_f(lv.book().borrow().best_bid(), 0.0) >= limit;
                (sell, false, limit, ok)
            };
            if !ok {
                if cur == 0 {
                    crate::sync::sleep(0.25).await; // one block for the book to refresh
                    continue;
                }
                break;
            }
            self.record_send(lag);
            let r = self.send(lag, is_buy, gap, limit).await;
            let f = or_f(Some(r.filled_base), 0.0);
            // PY-QUIRK: engine-2 Q-3 (a chase send's err is only logged here)
            log_warning!(
                ENGINE,
                "[CHASE] %s %s %.6g @%s (limit %.6g): filled %.6g",
                self.vname(lag),
                if is_buy { "BUY" } else { "SELL" },
                gap,
                r.avg_px,
                limit,
                f
            );
            let mut info_lag = if lag == buy { binfo.clone() } else { sinfo.clone() };
            if f > 0.0 {
                let old = info_lag.filled_base;
                let px = or_f(r.avg_px, limit);
                let old_px = or_f(info_lag.avg_px, px);
                // dict(info_lag, ...) keeps every other key, `coi` included (engine-2 C2-1)
                info_lag = SendResult {
                    filled_base: old + f,
                    avg_px: Some((old * old_px + f * px) / (old + f)),
                    status: format!("{}+chase", info_lag.status),
                    ..info_lag
                };
                if lag == buy {
                    binfo = info_lag.clone();
                } else {
                    sinfo = info_lag.clone();
                }
            }
            if r.unresolved {
                // the chase may have filled on the exchange: hand the pair to reconcile
                info_lag = SendResult { unresolved: true, status: format!("{}+chase-unresolved", info_lag.status), ..info_lag };
                if lag == buy {
                    binfo = info_lag;
                } else {
                    sinfo = info_lag;
                }
                self.mark_unresolved(lag, &r, is_buy);
                break;
            }
        }
        (binfo, sinfo)
    }

    /// `_nl_chase_limit(lag, lag_is_buy, lag_info, other_info, plan, gap)` (Python engine.py:1496-1511): the
    /// limit for the lagging leg's `gap` such that its AVERAGE (what it already filled plus the gap) is at
    /// most the no-loss price given the filled leg's actual average. None when no such price exists.
    pub fn nl_chase_limit(&self, lag: VenueId, lag_is_buy: bool, lag_info: &SendResult, other_info: &SendResult, plan: &ArbPlan, gap: f64) -> Option<f64> {
        let other_px = or_f(other_info.avg_px, if lag_is_buy { plan.sell_limit } else { plan.buy_limit });
        let done = lag_info.filled_base;
        let total = done + gap;
        let avg_cap = self.close_limit(lag, lag_is_buy, other_px, total, if lag_is_buy { plan.buy_limit } else { plan.sell_limit }, None)?;
        let done_px = or_f(lag_info.avg_px, avg_cap);
        let lim = (total * avg_cap - done * done_px) / gap;
        if lim > 0.0 {
            Some(lim)
        } else {
            None
        }
    }

    /// `_nl_unwind(buy, sell, plan, binfo, sinfo)` (Python engine.py:1604-1666): a no-loss close still
    /// one-legged after the chase. Unless the lagging leg completes at its touch within `nl_chase_limit`
    /// (then the hedger completes it), the filled leg's excess is sent back on its own venue (IOC at
    /// `hedge_slippage_bps` off that book, not reduce-only), so no lot is closed at a loss. What it does not
    /// fill is left to the hedger. Returns `(binfo, sinfo, (venue, signed fill, avg px) or None)`.
    pub async fn nl_unwind(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, binfo: SendResult, sinfo: SendResult) -> (SendResult, SendResult, Option<(VenueId, f64, f64)>) {
        if binfo.unresolved || sinfo.unresolved {
            return (binfo, sinfo, None);
        }
        let gap = floor_step((binfo.filled_base - sinfo.filled_base).abs(), self.st.borrow().step);
        if gap <= 0.0 {
            return (binfo, sinfo, None);
        }
        let over_is_buy = binfo.filled_base > sinfo.filled_base; // the buy leg filled more
        let (over, lag) = if over_is_buy { (buy, sell) } else { (sell, buy) };
        let (over_info, lag_info) = if over_is_buy { (&binfo, &sinfo) } else { (&sinfo, &binfo) };
        let lag_is_buy = !over_is_buy;
        let lim = self.nl_chase_limit(lag, lag_is_buy, lag_info, over_info, plan, gap);
        let touch = {
            let b = self.v(lag).book();
            let b = b.borrow();
            if lag_is_buy {
                b.best_ask()
            } else {
                b.best_bid()
            }
        };
        if let (Some(lim), Some(touch)) = (lim, touch) {
            if if lag_is_buy { touch <= lim } else { touch >= lim } {
                return (binfo, sinfo, None); // completes in profit: the hedger does it
            }
        }
        let (staleness, slip, min_order_notional) = {
            let cfg = self.cfg.borrow();
            (cfg.staleness_sec, cfg.hedge_slippage_bps / 1e4, cfg.min_order_notional)
        };
        let ov = Rc::clone(self.v(over));
        if self.st.borrow().venue_down[over.idx()].is_some() || !ov.book().borrow().is_fresh(staleness) {
            return (binfo, sinfo, None);
        }
        let undo_buy = !over_is_buy; // sell back what was bought, and v.v.
        let r#ref = {
            let b = ov.book();
            let b = b.borrow();
            if undo_buy {
                b.best_ask()
            } else {
                b.best_bid()
            }
        };
        let Some(rf) = r#ref else {
            return (binfo, sinfo, None);
        };
        let limit = if undo_buy { ov.px_round(rf * (1.0 + slip), true) } else { ov.px_round(rf * (1.0 - slip), false) };
        if gap < ov.min_base() || gap * limit < py_max(min_order_notional, ov.min_quote()) {
            return (binfo, sinfo, None);
        }
        self.record_send(over);
        let r = self.send(over, undo_buy, gap, limit).await;
        let f = or_f(Some(r.filled_base), 0.0);
        log_warning!(
            ENGINE,
            "[UNWIND] no-loss close: %s cannot complete it in profit — %s %.6g back on %s @%s (limit %.6g): filled %.6g (%s)",
            self.vname(lag),
            if undo_buy { "BUY" } else { "SELL" },
            gap,
            ov.name(),
            r.avg_px,
            limit,
            f,
            r.status.as_str()
        );
        if err_truthy(&r) {
            log_error!(ENGINE, "[UNWIND] %s: %s", ov.name(), opt_str(r.err.as_deref()));
        }
        if r.unresolved {
            // may have filled: reconcile decides before any hedge
            log_error!(ENGINE, "[UNWIND] %s: unresolved — reconcile decides", ov.name());
            self.mark_unresolved(over, &r, undo_buy);
            self.reconcile_evt.set();
            return (binfo, sinfo, None);
        }
        if f <= 0.0 {
            return (binfo, sinfo, None);
        }
        let over_info = SendResult { status: format!("{}+unwind", over_info.status), ..over_info.clone() };
        let undo = Some((over, if undo_buy { f } else { -f }, or_f(r.avg_px, limit)));
        if over_is_buy {
            (over_info, sinfo, undo)
        } else {
            (binfo, over_info, undo)
        }
    }

    /// `_send(v, is_buy, qty, limit_px)` (engine.py:1586-1592): `reduce_only=False`; a raised error becomes
    /// `SendResult::send_failed(e.py_repr())`.
    pub async fn send(&self, v: VenueId, is_buy: bool, qty: f64, limit_px: f64) -> SendResult {
        let venue = Rc::clone(self.v(v));
        match venue.send_taker(is_buy, qty, limit_px, false).await {
            Ok(r) => r,
            Err(e) => SendResult::send_failed(e.py_repr()),
        }
    }

    /// `_record_trade(direction, plan, fill_edge, status, ok)` (engine.py:1594-1601), maxlen 50.
    pub fn record_trade(&self, direction: Direction, plan: &ArbPlan, fill_edge: Option<f64>, status: String, ok: bool) {
        let rec = TradeRecord {
            ts: clock::now(),
            direction,
            qty: plan.qty,
            notional: plan.buy_notional,
            prem_bps: plan.marginal_premium_bps,
            exp: plan.exp_edge_usd(),
            fill: fill_edge,
            status,
            ok,
        };
        let mut st = self.st.borrow_mut();
        while st.recent_trades.len() >= RECENT_TRADES_MAX {
            st.recent_trades.pop_front();
        }
        st.recent_trades.push_back(rec);
    }
}

/// CRITICAL one-leg halt line (engine.py:1305-1312).
fn log_crit(n: usize, x: String, y: String) {
    crate::log_critical!(ENGINE, "HALTED after %d one-leg executions in an hour — %s / 单腿成交次数过多，引擎已停止%s", n, x, y);
}

/// Python `max(a, b)` for floats: `a` unless `b > a`.
pub(crate) fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python `min(a, b)` for floats: `a` unless `b < a`.
pub(crate) fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}
