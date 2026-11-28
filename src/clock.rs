//! [A] Injectable clock.
//!
//! Spec: INDEX.md §2 invariant 4 (wall clock `time.time()` everywhere except `_schedule_poke`, which uses
//! the loop's monotonic clock), book-quote.md §0.1 (H2: never switch book timestamps to `Instant`),
//! tests.md §5 Q10 (several functions read the clock independently inside one `_scan`).
//!
//! All engine, book, feed, recorder and telemetry code MUST read time through [`now`] / [`mono`] so a
//! replay/parity harness can drive it. Sleeping uses tokio time (`tokio::time::pause()` in tests), and
//! [`TestClock`] derives wall time from tokio's (pausable) `Instant`, so both stay consistent.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A time source. `wall()` = Python `time.time()` (float epoch seconds). `mono()` = `loop.time()`.
pub trait Clock {
    fn wall(&self) -> f64;
    fn mono(&self) -> f64;
}

/// Process-wide origin of [`SystemClock::mono`] (std instant, fixed at first use).
fn mono_origin() -> std::time::Instant {
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    *ORIGIN.get_or_init(std::time::Instant::now)
}

/// Real clocks: `SystemTime::now()` as f64 seconds and tokio's monotonic `Instant`.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn wall(&self) -> f64 {
        // time.time(): seconds since the epoch as a double (pre-epoch clocks are not a concern).
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64(),
            Err(e) => -e.duration().as_secs_f64(),
        }
    }
    fn mono(&self) -> f64 {
        // tokio's Instant (follows a paused test runtime), measured from a fixed process origin.
        // Signed: a paused test runtime's clock may start before the process origin was fixed.
        let origin = tokio::time::Instant::from_std(mono_origin());
        let now = tokio::time::Instant::now();
        if now >= origin {
            (now - origin).as_secs_f64()
        } else {
            -(origin - now).as_secs_f64()
        }
    }
}

/// Test clock: `wall = base_wall + (tokio::time::Instant::now() - start)`; with `tokio::time::pause()`
/// time advances only through `advance()` / auto-advance, deterministically. `set_wall` jumps.
#[derive(Debug)]
pub struct TestClock {
    pub base_wall: std::cell::Cell<f64>,
    pub start: tokio::time::Instant,
}

impl TestClock {
    pub fn new(base_wall: f64) -> Rc<Self> {
        Rc::new(TestClock { base_wall: std::cell::Cell::new(base_wall), start: tokio::time::Instant::now() })
    }
    fn elapsed(&self) -> f64 {
        tokio::time::Instant::now().saturating_duration_since(self.start).as_secs_f64()
    }
    /// Jump the wall clock to `t` (the monotonic clock is unaffected).
    pub fn set_wall(&self, t: f64) {
        self.base_wall.set(t - self.elapsed());
    }
}

impl Clock for TestClock {
    fn wall(&self) -> f64 {
        self.base_wall.get() + self.elapsed()
    }
    fn mono(&self) -> f64 {
        self.elapsed()
    }
}

thread_local! {
    static CLOCK: RefCell<Option<Rc<dyn Clock>>> = const { RefCell::new(None) };
}

/// Install a clock for the current thread (default: [`SystemClock`]).
pub fn set_clock(c: Rc<dyn Clock>) {
    CLOCK.with(|k| *k.borrow_mut() = Some(c));
}

/// Remove an installed clock (back to [`SystemClock`]) for the current thread.
pub fn reset_clock() {
    CLOCK.with(|k| *k.borrow_mut() = None);
}

fn with_clock<R>(f: impl FnOnce(&dyn Clock) -> R) -> R {
    let c = CLOCK.with(|k| k.borrow().clone());
    match c {
        Some(c) => f(&*c),
        None => f(&SystemClock),
    }
}

/// Python `time.time()`.
pub fn now() -> f64 {
    with_clock(|c| c.wall())
}

/// Python `loop.time()` (monotonic seconds). Only `_schedule_poke` uses it.
pub fn mono() -> f64 {
    with_clock(|c| c.mono())
}

/// The tokio `Instant` at which [`mono`] will read `due` (for `loop.call_at(due, cb)` ->
/// `sleep_until(instant_at_mono(due))`). A `due` in the past maps to "now".
pub fn instant_at_mono(due: f64) -> tokio::time::Instant {
    let delta = due - mono();
    let now = tokio::time::Instant::now();
    if delta > 0.0 && delta.is_finite() {
        now + Duration::from_secs_f64(delta)
    } else {
        now
    }
}

/// Days since 1970-01-01 -> (year, month 1..=12, day 1..=31) in the proleptic Gregorian calendar
/// (H. Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) -> days since 1970-01-01 (Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Weekday Mon=0..Sun=6 of a day number (1970-01-01 was a Thursday).
fn weekday(days: i64) -> u32 {
    (days + 3).rem_euclid(7) as u32
}

/// Day-of-month of the n-th Sunday (n >= 1) of (y, m).
fn nth_sunday(y: i64, m: u32, n: u32) -> u32 {
    let first = days_from_civil(y, m, 1);
    let wd = weekday(first); // Mon=0
    let to_sun = (6 + 7 - wd) % 7;
    1 + to_sun + 7 * (n - 1)
}

/// UTC offset of America/New_York (seconds) at UTC instant `t` (whole seconds), US rule since 2007:
/// EDT from the 2nd Sunday of March 02:00 EST (= 07:00 UTC) to the 1st Sunday of November 02:00 EDT
/// (= 06:00 UTC).
// DEVIATION: DESIGN.md §12 item 15 — hand-written rule instead of the tz database (exact for 2007+).
fn et_offset(t: i64) -> i64 {
    let (y, _, _) = civil_from_days(t.div_euclid(86_400));
    let start = days_from_civil(y, 3, nth_sunday(y, 3, 2)) * 86_400 + 7 * 3600;
    let end = days_from_civil(y, 11, nth_sunday(y, 11, 1)) * 86_400 + 6 * 3600;
    if t >= start && t < end {
        -4 * 3600
    } else {
        -5 * 3600
    }
}

/// `datetime.fromtimestamp(now, ZoneInfo("America/New_York"))` reduced to what `in_no_open_window`
/// needs (engine.py:87-93): `(weekday Mon=0..Sun=6, minute_of_day)`. Implement the US DST rule
/// (2nd Sunday of March 02:00 local -> 1st Sunday of November 02:00 local) without a tz database.
pub fn et_weekday_minute(now: f64) -> (u32, u32) {
    // datetime.fromtimestamp rounds the fraction to microseconds (ROUND_HALF_EVEN); only whole seconds
    // matter for (weekday, minute) except within 0.5 us of a minute boundary.
    let t = (now * 1e6).round_ties_even();
    let secs = (t / 1e6).floor() as i64;
    let local = secs + et_offset(secs);
    let days = local.div_euclid(86_400);
    let sod = local.rem_euclid(86_400);
    (weekday(days), (sod / 60) as u32)
}

/// `time.localtime(ts)` -> (H, M, S, truncated ms) in the box's local zone (Etc/UTC on the box; chrono
/// `Local`), for the log prefix. Seconds use `floor(ts)` (Python `localtime` of a float), the ms are
/// `int((ts - int(ts)) * 1000)` exactly like Python 3.12 `LogRecord.msecs`.
pub fn local_hms_ms(ts: f64) -> (u32, u32, u32, u32) {
    use chrono::{Local, TimeZone, Timelike};
    let secs = ts.floor() as i64;
    let ms = ((ts - ts.trunc()) * 1000.0).trunc().clamp(0.0, 999.0) as u32;
    match Local.timestamp_opt(secs, 0).earliest() {
        Some(dt) => (dt.hour(), dt.minute(), dt.second(), ms),
        None => {
            let sod = secs.rem_euclid(86_400);
            ((sod / 3600) as u32, ((sod / 60) % 60) as u32, (sod % 60) as u32, ms)
        }
    }
}

/// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts))` (recorder `time_utc`, recorder.py:88).
pub fn utc_iso_seconds(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let sod = ts.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, sod / 3600, (sod / 60) % 60, sod % 60)
}
