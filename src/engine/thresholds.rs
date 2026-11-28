//! [F] Thresholds, inventory ladder, net tolerances.
//!
//! Spec: engine-1.md §7.9 (`_inv_add_bps`, `_eff_threshold`), §12 Q-conv; engine-2.md §9.1-9.2;
//! book-quote.md §2.6 (premium conventions are ASYMMETRIC: sell side e_bid/h_ask, buy side h_bid/e_ask,
//! midline e_mid/h_mid; threshold math additive, plan test multiplicative — port exactly, do not fix);
//! tests.md §2.6.1. Python: engine.py:370-416, 1603-1621.

use super::Engine;
use crate::pyfmt::truthy;
use crate::venue::VenueId;

/// Python `max(a, b)`: `b if b > a else a` (the first argument wins ties and NaN comparisons).
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python `min(a, b)`: `b if b < a else a`.
fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

impl Engine {
    /// `_inv_add_bps(buy, sell)` (engine.py:370-391): ladder surcharge in bps, each venue's own mid/cap;
    /// `-0.0 >= 0` and `-0.0 <= 0` are both "adding".
    pub fn inv_add_bps(&self, buy: VenueId, sell: VenueId) -> f64 {
        let (scale, floor_frac) = {
            let cfg = self.cfg.borrow();
            (cfg.inventory_scale_bps, cfg.inventory_floor_frac)
        };
        if scale <= 0.0 {
            return 0.0;
        }
        let floor = py_min(py_max(floor_frac, 0.0), 0.99);
        let ramp = |v: VenueId, adding: bool| -> f64 {
            if !adding {
                return 0.0;
            }
            let r = self.v(v).book().borrow().mid();
            let (pos, cap) = {
                let st = self.st.borrow();
                (st.v[v.idx()].position, st.v[v.idx()].cap_usd)
            };
            // `ref is None` (not truthiness): a 0.0 mid is used as is
            let r = match r {
                None => return 0.0,
                Some(r) => r,
            };
            if cap <= 0.0 {
                return 0.0; // cap 0 = close-only; adding is blocked by headroom
            }
            let u = py_min(pos.abs() * r / cap, 1.0);
            if u <= floor {
                return 0.0;
            }
            scale * (u - floor) / (1.0 - floor)
        };
        let (bpos, spos) = (self.position(buy), self.position(sell));
        py_max(ramp(buy, bpos >= 0.0), ramp(sell, spos <= 0.0))
    }

    /// `_eff_threshold(buy, sell)` (engine.py:393-416): sell_entropy `midline + upper`, buy_entropy
    /// `lower - midline` (+ dual-track / close_bps branches, not the default setup) + `_inv_add_bps`.
    pub fn eff_threshold(&self, buy: VenueId, sell: VenueId) -> f64 {
        let (upper, lower, close_bps, dual, m_sell, m_buy, midline) = {
            let cfg = self.cfg.borrow();
            (
                cfg.upper_bps,
                cfg.lower_bps,
                cfg.close_bps,
                cfg.dual_track,
                cfg.midline_sell_bps,
                cfg.midline_buy_bps,
                cfg.midline_bps,
            )
        };
        let selling = sell == VenueId::Entropy;
        let mut band = if selling { upper } else { lower };
        if let Some(cb) = close_bps {
            // NOT USED BY the default setup (close_bps None)
            if self.reduces_entropy(buy, sell) {
                band = cb;
            }
        }
        let inv = self.inv_add_bps(buy, sell);
        if dual {
            // NOT USED BY the default setup. PY-QUIRK: engine-1 §12 Q-conv — additive hurdle, kept as in Python.
            return if selling { m_sell + band } else { m_buy + band } + inv;
        }
        if selling {
            return midline + band + inv;
        }
        // DEVIATION: the midline and the sell side are in the e/h
        // convention (entropy/hedge - 1) but the buy side's edge is hedge_bid/entropy_ask - 1. Python used
        // `band - midline`, which is only right near parity: far from parity it opened short of the band.
        // Exact: "entropy_ask/hedge_bid - 1 <= midline - band - inv".
        let x = (midline - band - inv) / 1e4;
        if x <= -0.5 {
            return f64::INFINITY; // absurd config: never open
        }
        (1.0 / (1.0 + x) - 1.0) * 1e4
    }

    /// `_net_tol()` (engine.py:1603-1609): `max(net_tolerance_base, _min_notional*1.05/px)`, px = entropy
    /// mid or hedge mid (truthiness), dust 0 without a mid.
    pub fn net_tol(&self) -> f64 {
        let px = self.or_mid();
        let min_notional = self.st.borrow().min_notional;
        let dust = match px {
            Some(px) => min_notional * 1.05 / px,
            None => 0.0,
        };
        py_max(self.cfg.borrow().net_tolerance_base, dust)
    }

    /// `_trade_net_tol()` (engine.py:1611-1621).
    pub fn trade_net_tol(&self) -> f64 {
        let mut tol = self.net_tol();
        let usd = self.cfg.borrow().net_trade_tolerance_usd;
        if usd > 0.0 {
            if let Some(px) = self.or_mid() {
                tol = py_max(tol, usd / px);
            }
        }
        tol
    }

    /// `entropy.book.mid() or hedge.book.mid()` (truthy value or None).
    fn or_mid(&self) -> Option<f64> {
        let em = self.entropy().book().borrow().mid();
        truthy(em).or_else(|| truthy(self.hedge().book().borrow().mid()))
    }
}
