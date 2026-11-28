//! One-leg wait/retry (Rust-only behaviour).
//!
//! The Lighter touch often comes back inside the hedge bound within a few seconds, while an immediate
//! revert on Entropy always pays the spread. So, after a hedge miss, the lagging Lighter
//! leg is re-sent every `oneleg_retry_sec` for up to `oneleg_wait_sec` before the normal unwind:
//!
//! * the retry limit is the ECONOMIC bound, not a fixed slippage:
//!   - opening slice: the pair must stay >= `oneleg_open_edge_bps` from the midline, judged at the
//!     actual Entropy fill price;
//!   - reducing slice: the lots it closes must still be no-loss (`lots_allowed` >= gap), searched
//!     outward from the touch up to `hedge_slippage_bps`;
//! * the sent quantity is capped to the depth inside that limit (a Lighter IOC beyond its limit is
//!   canceled whole, "canceled-too-much-slippage"), the remainder waits for the next retry;
//! * the wait is abandoned early when Entropy moves more than `oneleg_abort_bps` against the revert.
//!
//! With `oneleg_wait_sec: 0` (the default) the engine runs the Python `_chase` unchanged. Every send
//! still logs the Python `[CHASE]` line, so alerts/report tooling is unaffected; waits log `[ONELEG]`.
//! After the loop the unchanged Python path continues (close-gap repair for reducing slices, then the
//! one-leg bookkeeping and `_maybe_hedge`).

use super::scan::is_margin_reject;
use super::Engine;
use crate::book::ArbPlan;
use crate::clock;
use crate::logfmt::names::ENGINE;
use super::execute::{py_max, py_min};
use crate::pyfmt::{floor_step, or_f, truthy};
use crate::venue::{SendResult, VenueId};
use crate::{log_info, log_warning};
use std::rc::Rc;

fn err_truthy(i: &SendResult) -> bool {
    i.err.as_deref().is_some_and(|e| !e.is_empty())
}

impl Engine {
    /// Hedge-leg limit for an OPENING pair: the price at which the pair, priced off the actual Entropy
    /// fill `e_px`, still sits `edge_bps` beyond the midline. `lag_is_buy` = buying on Lighter
    /// (sell_entropy). Unrounded.
    pub fn open_edge_limit(&self, lag_is_buy: bool, e_px: f64, edge_bps: f64) -> f64 {
        let md = self.cfg.borrow().midline_bps;
        if lag_is_buy {
            // sold Entropy: premium e/h-1 must stay >= midline + edge  ->  h <= e / (1 + (md+edge)/1e4)
            e_px / (1.0 + (md + edge_bps) / 1e4)
        } else {
            // bought Entropy: premium must stay <= midline - edge  ->  h >= e / (1 + (md-edge)/1e4)
            e_px / (1.0 + (md - edge_bps) / 1e4)
        }
    }

    /// Hedge-leg limit for a REDUCING pair: the furthest price from the touch (outward, 1 bps steps, up to
    /// `max_bps`) at which the lots the gap closes are still no-loss. None when even the touch is not.
    fn no_loss_limit(&self, lag_is_buy: bool, touch: f64, e_px: f64, gap: f64, max_bps: f64) -> Option<f64> {
        let mut best = None;
        let steps = max_bps.max(0.0).floor() as i64;
        for k in 0..=steps {
            let h = if lag_is_buy { touch * (1.0 + k as f64 / 1e4) } else { touch * (1.0 - k as f64 / 1e4) };
            let exit_prem = (e_px / h - 1.0) * 1e4;
            if self.lots_allowed(exit_prem, Some(h), None) >= gap - 1e-9 {
                best = Some(h);
            } else {
                break;
            }
        }
        best
    }

    /// Depth of `levels` (sorted best-first) priced inside `limit`.
    fn depth_within(levels: &[(f64, f64)], limit: f64, is_buy: bool) -> f64 {
        let mut d = 0.0;
        for &(px, sz) in levels {
            if (is_buy && px <= limit) || (!is_buy && px >= limit) {
                d += sz;
            } else {
                break;
            }
        }
        d
    }

    /// The retry loop; replaces `chase` when `oneleg_wait_sec > 0`. Only the Lighter (hedge) leg is
    /// retried this way; an Entropy lag (never in entropy-first mode) falls back to `chase`.
    pub async fn oneleg_wait(&self, buy: VenueId, sell: VenueId, plan: &ArbPlan, binfo: SendResult, sinfo: SendResult, bounds: (f64, f64), reducing: bool) -> (SendResult, SendResult) {
        let (wait, retry, k_bps, abort_bps, hedge_slip) = {
            let c = self.cfg.borrow();
            (c.oneleg_wait_sec, c.oneleg_retry_sec.max(0.05), c.oneleg_open_edge_bps, c.oneleg_abort_bps, c.hedge_slippage_bps)
        };
        let mut binfo = binfo;
        let mut sinfo = sinfo;
        let t0 = clock::now();
        let deadline = t0 + wait;
        let e_v = VenueId::Entropy;
        // the revert would trade Entropy the other way: it buys back what was sold (sell == Entropy)
        let e_rev_buy = sell == e_v;
        let e_ref = |eng: &Engine| -> Option<f64> {
            let b = eng.v(e_v).book();
            let b = b.borrow();
            truthy(if e_rev_buy { b.best_ask() } else { b.best_bid() })
        };
        let e_ref0 = e_ref(self);
        let mut sends: i64 = 0;
        let mut waits: i64 = 0;
        // a retry needs a Lighter book frame NEWER than the last send result: the local book lags the
        // exchange right after a cancel/partial, and an IOC into a stale picture only burns budget
        let mut frame_after = clock::now();
        loop {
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
            let (lag, lag_is_buy) = if bfill < sfill { (buy, true) } else { (sell, false) };
            if lag != VenueId::Hedge {
                // an Entropy lag: the Python chase, unchanged
                return self.chase(buy, sell, plan, binfo, sinfo, bounds, reducing, false).await;
            }
            let lag_info = if lag == buy { &binfo } else { &sinfo };
            if err_truthy(lag_info) || is_margin_reject(lag_info) {
                break; // rejected (margin / 429 / stream down): a resend cannot fill (review A3)
            }
            let lag_px = if lag_is_buy { plan.buy_limit } else { plan.sell_limit };
            if gap * lag_px < py_max(min_notional, self.v(lag).min_quote()) {
                break; // below the venue minimum: dust, not a retry
            }
            let e_info = if lag == buy { &sinfo } else { &binfo };
            let e_px = or_f(e_info.avg_px, if lag == buy { bounds.1 } else { bounds.0 });
            let lv = Rc::clone(self.v(lag));
            let (touch, levels, fresh) = {
                let b = lv.book();
                let b = b.borrow();
                let fresh = b.last_update_ts > frame_after;
                if lag_is_buy {
                    (truthy(b.best_ask()), b.sorted_asks(), fresh)
                } else {
                    (truthy(b.best_bid()), b.sorted_bids(), fresh)
                }
            };
            let limit = match (touch, reducing) {
                (None, _) => None,
                (Some(t), true) => self.no_loss_limit(lag_is_buy, t, e_px, gap, hedge_slip),
                (Some(_), false) => Some(self.open_edge_limit(lag_is_buy, e_px, k_bps)),
            }
            .map(|l| if lag_is_buy { lv.px_round(l, false) } else { lv.px_round(l, true) });
            let mut sendable = None;
            if let Some(limit) = limit {
                let depth = Self::depth_within(&levels, limit, lag_is_buy);
                let q = floor_step(py_min(gap, depth), step);
                if q >= lv.min_base() && q > 0.0 && q * limit >= py_max(min_notional, lv.min_quote()) {
                    sendable = Some((q, limit));
                }
            }
            if let Some((q, limit)) = sendable.filter(|_| fresh) {
                if !self.venue_rate_ok(lag) {
                    log_warning!(ENGINE, "[ONELEG] %s order budget exhausted — gap %.6g goes to the unwind", self.vname(lag), gap);
                    break;
                }
                sends += 1;
                self.record_send(lag);
                let r = self.send(lag, lag_is_buy, q, limit).await;
                frame_after = clock::now();
                let f = or_f(Some(r.filled_base), 0.0);
                log_warning!(ENGINE, "[CHASE] %s %s %.6g @%s (limit %.6g): filled %.6g", self.vname(lag), if lag_is_buy { "BUY" } else { "SELL" }, q, r.avg_px, limit, f);
                let mut info_lag = if lag == buy { binfo.clone() } else { sinfo.clone() };
                if f > 0.0 {
                    let old = info_lag.filled_base;
                    let px = or_f(r.avg_px, limit);
                    let old_px = or_f(info_lag.avg_px, px);
                    info_lag = SendResult { filled_base: old + f, avg_px: Some((old * old_px + f * px) / (old + f)), status: format!("{}+chase", info_lag.status), ..info_lag };
                    if lag == buy {
                        binfo = info_lag.clone();
                    } else {
                        sinfo = info_lag.clone();
                    }
                }
                if err_truthy(&r) || is_margin_reject(&r) {
                    // rejected (429 / stream down / margin): carry the rejection so step 19 pauses the venue
                    // (`mark_limited`) and counts it like Python does for a rejected hedge; no resend
                    info_lag = SendResult { err: r.err.clone(), status: if f > 0.0 { info_lag.status.clone() } else { r.status.clone() }, ..info_lag };
                    if lag == buy {
                        binfo = info_lag;
                    } else {
                        sinfo = info_lag;
                    }
                    log_warning!(ENGINE, "[ONELEG] %s rejected the retry (%s) — gap %.6g goes to the unwind", self.vname(lag), r.err.clone().unwrap_or_else(|| r.status.clone()), gap);
                    break;
                }
                if r.unresolved {
                    info_lag = SendResult { unresolved: true, status: format!("{}+chase-unresolved", info_lag.status), ..info_lag };
                    if lag == buy {
                        binfo = info_lag;
                    } else {
                        sinfo = info_lag;
                    }
                    self.mark_unresolved(lag, &r, lag_is_buy);
                    break;
                }
                if f > 0.0 {
                    continue; // re-measure the gap at once; a remainder retries below
                }
            }
            // nothing (more) fillable right now: wait, unless the deadline or the abort rule says stop
            let now = clock::now();
            if now >= deadline {
                log_info!(ENGINE, "[ONELEG] gave up after %.1fs (%d sends, %d waits): gap %.6g on %s goes to the unwind", now - t0, sends, waits, gap, self.vname(lag));
                break;
            }
            if let (Some(a), Some(b)) = (e_ref0, e_ref(self)) {
                let moved = ((b / a - 1.0) * 1e4) * if e_rev_buy { 1.0 } else { -1.0 };
                if moved > abort_bps {
                    log_warning!(ENGINE, "[ONELEG] abort: ENTROPY moved %+.1f bps against the revert (limit %.1f) — unwinding now, gap %.6g", moved, abort_bps, gap);
                    break;
                }
            }
            if limit.is_some() && sendable.is_some() {
                // fillable now, only the book frame predates the last send: look again in 100 ms, not 2 s
                crate::sync::sleep(py_min(0.1, deadline - now)).await;
                continue;
            }
            waits += 1;
            let why = match (limit, sendable) {
                (None, _) => "no touch".to_string(),
                (Some(_), Some(_)) => "book not refreshed since the last send".to_string(),
                (Some(l), None) => {
                    let t = touch.map_or("None".to_string(), |t| crate::pyfmt::fmt_g(t, 6));
                    let inside = touch.is_some_and(|t| if lag_is_buy { t <= l } else { t >= l });
                    if inside {
                        format!("depth inside limit {} below the minimum", crate::pyfmt::fmt_g(l, 6))
                    } else {
                        format!("touch {} vs limit {}", t, crate::pyfmt::fmt_g(l, 6))
                    }
                }
            };
            log_info!(ENGINE, "[ONELEG] waiting %.1fs for %s (%s): gap %.6g, %.1fs left", py_min(retry, deadline - now), self.vname(lag), why, gap, deadline - now);
            crate::sync::sleep(py_min(retry, deadline - now)).await;
        }
        (binfo, sinfo)
    }
}
