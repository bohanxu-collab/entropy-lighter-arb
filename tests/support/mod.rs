//! Shared test support (architect-owned module list). Include from a test crate with `mod support;`.
//! `f_stubs.rs` [F]: Python test doubles of tests.md §1.2 (StubVenue, V, BV, _SeqVenue, ChainVenue,
//! LagV, LateV), `make_cfg`/`make_engine` (tests.md §1.1), the two-pass scan helper, a paused
//! current-thread runtime + LocalSet + `clock::TestClock` harness.
//! `g_stubs.rs` [G]: execution-path helpers (scripted send results, fake reconcile reads).
#![allow(dead_code)]
pub mod f_stubs;
pub mod g_stubs;
