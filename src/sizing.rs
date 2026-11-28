//! [B] Sizing: weights file, dynamic caps, margin-claim ledger (`entropy_arb/sizing.py`).
//!
//! Spec: config.md §4 (load_weights, pure functions, ledger), §5 (engine integration; the engine side is
//! in `engine/caps.rs`), CC-1; tests.md §2.4.
//!
//! Ledger I/O is blocking file I/O + `flock(LOCK_EX)` on the event-loop thread, exactly like Python
//! (use `std::fs::File::lock`, stable since Rust 1.89 — no unsafe, no extra crate).
//!
//! SHADOW P0: claims are written ONLY to `<log-dir>/margin_claims.json` ([`Ledger::claim_path`]);
//! `others_claims` READS the live `logs/margin_claims.json` read-only ([`Ledger::read_path`], no create,
//! no lock), excluding bot == `cfg.symbol` exactly like the live bot does. See `engine::PathPlan`.

use std::io;
use std::path::{Path, PathBuf};

use crate::config::{read_yaml_file, RiskConf, YamlNode};
use crate::csvw::{json_dumps, PyJson};

/// sizing.py:33
pub const CLAIM_TTL_SEC: f64 = 10.0;

/// sizing.py:36-41 (frozen). `weights` keeps file order with upper-cased keys (later duplicate wins).
#[derive(Debug, Clone, PartialEq)]
pub struct Weights {
    pub weights: Vec<(String, f64)>,
    pub buffer_entropy: f64,
    pub buffer_hedge: f64,
    /// read but never used (CC-1)
    pub mtime: f64,
}

impl Weights {
    /// `w.weights.get(SYMBOL)`.
    pub fn get(&self, symbol_upper: &str) -> Option<f64> {
        self.weights.iter().rev().find(|(k, _)| k == symbol_upper).map(|(_, v)| *v)
    }
}

/// Exceptions `load_weights` does NOT catch (non-mapping root, non-numeric weight/buffer): the caller
/// (`_update_caps`) then raises -> `log.exception("dynamic cap update failed")`, caps unchanged.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct WeightsError(pub String);

/// `load_weights(path)` (sizing.py:44-55). `Ok(None)` = close-only (missing/unreadable file, YAML error,
/// empty/missing weights, any negative weight). Buffers: `buffer_hl` > `buffer_entropy` > 20.0;
/// `buffer_lighter` > `buffer_hedge` > 50.0. YAML 1.1 via `config::parse_yaml_py` (`TKN: yes` -> 1.0).
pub fn load_weights(path: &Path) -> Result<Option<Weights>, WeightsError> {
    // try: os.stat; open; yaml.safe_load  except (OSError, yaml.YAMLError): return None
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    let raw = match read_yaml_file(path) {
        // UnicodeDecodeError is a ValueError, not caught by load_weights
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(WeightsError(format!("UnicodeDecodeError: {e}"))),
        Err(_) => return Ok(None),
        Ok(Err(_)) => return Ok(None),
        Ok(Ok(n)) => n,
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64());
    let raw = if raw.truthy() { raw } else { YamlNode::Map(Vec::new()) };
    // PY-QUIRK: config.md §4.1 — a non-mapping root raises (AttributeError) instead of close-only.
    if raw.as_map().is_none() {
        return Err(WeightsError(format!("AttributeError: '{}' object has no attribute 'get'", raw.py_type_name())));
    }
    let mut w: Vec<(String, f64)> = Vec::new();
    match raw.get("weights") {
        Some(node) if node.truthy() => {
            let Some(pairs) = node.as_map() else {
                return Err(WeightsError(format!(
                    "AttributeError: '{}' object has no attribute 'items'",
                    node.py_type_name()
                )));
            };
            for (k, v) in pairs {
                let key = k.py_str().to_uppercase();
                // PY-QUIRK: config.md CC-1 — `TKN: yes` is float(True) = 1.0; a non-numeric value raises.
                let val = v.py_float().map_err(WeightsError)?;
                if let Some(slot) = w.iter_mut().find(|(ek, _)| *ek == key) {
                    slot.1 = val; // later duplicate (after upper-casing) wins, first position kept
                } else {
                    w.push((key, val));
                }
            }
        }
        _ => {}
    }
    // PY-QUIRK: config.md §8.10 — NaN is not < 0, so `.nan` passes.
    if w.is_empty() || w.iter().any(|(_, v)| *v < 0.0) {
        return Ok(None);
    }
    let buf = |primary: &str, alias: &str, default: f64| -> Result<f64, WeightsError> {
        match raw.get(primary).or_else(|| raw.get(alias)) {
            Some(n) => n.py_float().map_err(WeightsError),
            None => Ok(default),
        }
    };
    let buffer_entropy = buf("buffer_hl", "buffer_entropy", 20.0)?;
    let buffer_hedge = buf("buffer_lighter", "buffer_hedge", 50.0)?;
    Ok(Some(Weights { weights: w, buffer_entropy, buffer_hedge, mtime }))
}

/// Python `max(a, b)`: `a` unless `b > a` (NaN handling identical to CPython: `max(0.0, nan) == 0.0`,
/// `max(nan, 0.0)` is nan).
pub fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python `min(a, b)`: `a` unless `b < a`.
pub fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// sizing.py:58-59: `max(0.0, min(eq_e - buf_e, eq_h - buf_h))`.
pub fn deployable(eq_entropy: f64, eq_hedge: f64, buf_entropy: f64, buf_hedge: f64) -> f64 {
    py_max(0.0, py_min(eq_entropy - buf_entropy, eq_hedge - buf_hedge))
}

/// sizing.py:62-63: `max(0.0, weight) * max(0.0, dep) * max(1.0, leverage)`.
/// PY-QUIRK: config.md §8.10 says a NaN weight gives a NaN cap; CPython's `max(0.0, nan)` is 0.0, so the
/// faithful result is 0.0 (a NaN deployable likewise gives 0.0).
pub fn dynamic_cap(weight: f64, dep: f64, leverage: f64) -> f64 {
    py_max(0.0, weight) * py_max(0.0, dep) * py_max(1.0, leverage)
}

// ------------------------------------------------------------------------------------------------
// Pure pieces of the engine's sizing call sites (engine.py:811-907). The engine methods themselves live
// in `engine/caps.rs` (owner F); these helpers reproduce the arithmetic exactly so both can share it.
// ------------------------------------------------------------------------------------------------

/// `Engine.CAP_STALE_SEC` (engine.py:813).
pub const CAP_STALE_SEC: f64 = 120.0;

/// `_ledger_on()` (engine.py:852-853): `cfg.dynamic_caps or cfg.order_margin_frac > 0`.
pub fn ledger_on(dynamic_caps: bool, order_margin_frac: f64) -> bool {
    dynamic_caps || order_margin_frac > 0.0
}

/// One `_claim_margin` amount (engine.py:858-862): `plan.qty * px / max(1.0, float(cfg.leverage))`.
pub fn claim_usd(qty: f64, px: f64, leverage: i64) -> f64 {
    qty * px / py_max(1.0, leverage as f64)
}

/// The venue's reserve in `_order_notional` (engine.py:888):
/// `rc.hedge_reserve_usd if v is hedge and rc.hedge_reserve_usd >= 0 else rc.reserve_usd`.
pub fn venue_reserve(rc: &RiskConf, is_hedge: bool) -> f64 {
    if is_hedge && rc.hedge_reserve_usd >= 0.0 {
        rc.hedge_reserve_usd
    } else {
        rc.reserve_usd
    }
}

/// The venue's buffer in `_order_notional` (engine.py:889): from the last `_weights`, 0.0 without.
pub fn venue_buffer(w: Option<&Weights>, is_hedge: bool) -> f64 {
    match w {
        Some(w) if is_hedge => w.buffer_hedge,
        Some(w) => w.buffer_entropy,
        None => 0.0,
    }
}

/// One `frees` entry (engine.py:890): `m.free - others - max(buf, reserve if rc.enabled else 0.0)`.
pub fn free_after_buffers(free: f64, others: f64, buf: f64, reserve: f64, risk_enabled: bool) -> f64 {
    free - others - py_max(buf, if risk_enabled { reserve } else { 0.0 })
}

/// `_order_notional` arithmetic after the frees are known (engine.py:891-895). Returns `(usd, ceiling)`;
/// the caller then applies `usd < _min_notional -> skiplog + 0.0` and the `[ORDER]` hysteresis.
pub fn order_usd(
    order_margin_frac: f64,
    frees: [f64; 2],
    leverage: i64,
    max_order_notional: f64,
    order_cap_frac: f64,
    entropy_cap_usd: f64,
) -> (f64, f64) {
    let usd = order_margin_frac * py_max(0.0, py_min(frees[0], frees[1])) * py_max(1.0, leverage as f64);
    let mut ceiling = max_order_notional;
    if order_cap_frac > 0.0 && entropy_cap_usd > 0.0 {
        ceiling = py_min(ceiling, order_cap_frac * entropy_cap_usd);
    }
    (py_min(usd, ceiling), ceiling)
}

/// `[ORDER]` hysteresis (engine.py:902): `last is None or abs(usd - last) > 0.2 * max(last, 1.0)`.
pub fn order_log_due(last_logged: Option<f64>, usd: f64) -> bool {
    match last_logged {
        None => true,
        Some(last) => (usd - last).abs() > 0.2 * py_max(last, 1.0),
    }
}

/// `[CAP]` hysteresis (engine.py:840): `last is None or abs(cap - last) > 0.05 * max(last, 1.0)`.
pub fn cap_log_due(last_logged: Option<f64>, cap: f64) -> bool {
    match last_logged {
        None => true,
        Some(last) => (cap - last).abs() > 0.05 * py_max(last, 1.0),
    }
}

/// Equity freshness of `_update_caps` (engine.py:826): `now - eq_ok_ts.get(key, 0.0) <= CAP_STALE_SEC`.
pub fn equity_fresh(now: f64, eq_ok_ts: Option<f64>) -> bool {
    now - eq_ok_ts.unwrap_or(0.0) <= CAP_STALE_SEC
}

// ------------------------------------------------------------------------------------------------
// Margin ledger (sizing.py:66-111)
// ------------------------------------------------------------------------------------------------

/// Minimal `json.loads` (CPython `json` module defaults): NaN/Infinity/-Infinity accepted, duplicate
/// object keys keep the first position and the last value, surrounding whitespace allowed, anything else
/// is a `ValueError` (-> `None`).
fn py_json_loads(text: &str) -> Option<PyJson> {
    struct P<'a> {
        b: &'a [u8],
        s: &'a str,
        i: usize,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            }
        }
        fn lit(&mut self, w: &str) -> bool {
            if self.s[self.i..].starts_with(w) {
                self.i += w.len();
                true
            } else {
                false
            }
        }
        fn value(&mut self, depth: usize) -> Option<PyJson> {
            if depth > 1000 {
                return None;
            }
            let c = *self.b.get(self.i)?;
            match c {
                b'{' => {
                    self.i += 1;
                    let mut out: Vec<(String, PyJson)> = Vec::new();
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Some(PyJson::Obj(out));
                    }
                    loop {
                        self.ws();
                        if self.b.get(self.i) != Some(&b'"') {
                            return None;
                        }
                        let k = self.string()?;
                        self.ws();
                        if self.b.get(self.i) != Some(&b':') {
                            return None;
                        }
                        self.i += 1;
                        self.ws();
                        let v = self.value(depth + 1)?;
                        if let Some(slot) = out.iter_mut().find(|(ek, _)| *ek == k) {
                            slot.1 = v;
                        } else {
                            out.push((k, v));
                        }
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b'}') => {
                                self.i += 1;
                                return Some(PyJson::Obj(out));
                            }
                            _ => return None,
                        }
                    }
                }
                b'[' => {
                    self.i += 1;
                    let mut out = Vec::new();
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Some(PyJson::List(out));
                    }
                    loop {
                        self.ws();
                        out.push(self.value(depth + 1)?);
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                return Some(PyJson::List(out));
                            }
                            _ => return None,
                        }
                    }
                }
                b'"' => self.string().map(PyJson::Str),
                b'n' if self.lit("null") => Some(PyJson::Null),
                b't' if self.lit("true") => Some(PyJson::Bool(true)),
                b'f' if self.lit("false") => Some(PyJson::Bool(false)),
                b'N' if self.lit("NaN") => Some(PyJson::Float(f64::NAN)),
                b'I' if self.lit("Infinity") => Some(PyJson::Float(f64::INFINITY)),
                b'-' if self.s[self.i..].starts_with("-Infinity") => {
                    self.i += "-Infinity".len();
                    Some(PyJson::Float(f64::NEG_INFINITY))
                }
                b'-' | b'0'..=b'9' => self.number(),
                _ => None,
            }
        }
        fn digits(&mut self) -> usize {
            let st = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
            self.i - st
        }
        // (-?(?:0|[1-9]\d*))(\.\d+)?([eE][-+]?\d+)?
        fn number(&mut self) -> Option<PyJson> {
            let st = self.i;
            if self.b[self.i] == b'-' {
                self.i += 1;
            }
            match self.b.get(self.i) {
                Some(b'0') => self.i += 1,
                Some(b'1'..=b'9') => {
                    self.digits();
                }
                _ => return None,
            }
            let int_end = self.i;
            let mut is_float = false;
            if self.b.get(self.i) == Some(&b'.') {
                let save = self.i;
                self.i += 1;
                if self.digits() == 0 {
                    self.i = save;
                } else {
                    is_float = true;
                }
            }
            if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                let save = self.i;
                self.i += 1;
                if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                    self.i += 1;
                }
                if self.digits() == 0 {
                    self.i = save;
                } else {
                    is_float = true;
                }
            }
            let txt = &self.s[st..self.i];
            if is_float {
                txt.parse::<f64>().ok().map(PyJson::Float)
            } else {
                match self.s[st..int_end].parse::<i64>() {
                    Ok(v) => Some(PyJson::Int(v)),
                    // DEVIATION: Python ints are unbounded; beyond i64 we keep the float value.
                    Err(_) => txt.parse::<f64>().ok().map(PyJson::Float),
                }
            }
        }
        fn hex4(&mut self) -> Option<u32> {
            let h = self.s.get(self.i..self.i + 4)?;
            if !h.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            self.i += 4;
            u32::from_str_radix(h, 16).ok()
        }
        fn string(&mut self) -> Option<String> {
            self.i += 1; // opening quote
            let mut out = String::new();
            loop {
                let c = *self.b.get(self.i)?;
                match c {
                    b'"' => {
                        self.i += 1;
                        return Some(out);
                    }
                    b'\\' => {
                        self.i += 1;
                        let e = *self.b.get(self.i)?;
                        self.i += 1;
                        match e {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{8}'),
                            b'f' => out.push('\u{c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let u = self.hex4()?;
                                if (0xD800..0xDC00).contains(&u) && self.s[self.i..].starts_with("\\u") {
                                    let save = self.i;
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        let cp = 0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00);
                                        out.push(char::from_u32(cp)?);
                                        continue;
                                    }
                                    self.i = save;
                                }
                                // DEVIATION: a lone surrogate (legal in a Python str) becomes U+FFFD.
                                out.push(char::from_u32(u).unwrap_or('\u{fffd}'));
                            }
                            _ => return None,
                        }
                    }
                    0x00..=0x1f => return None, // strict=True: control characters not allowed
                    _ => {
                        let ch = self.s[self.i..].chars().next()?;
                        out.push(ch);
                        self.i += ch.len_utf8();
                    }
                }
            }
        }
    }
    let mut p = P { b: text.as_bytes(), s: text, i: 0 };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return None; // "Extra data"
    }
    Some(v)
}

/// `_read(fh)` (sizing.py:77-83): the JSON list, or `[]` on any decode error / non-list.
fn read_rows(bytes: &[u8]) -> Vec<PyJson> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new(); // UnicodeDecodeError is a ValueError
    };
    match py_json_loads(text) {
        Some(PyJson::List(rows)) => rows,
        _ => Vec::new(),
    }
}

fn py_err(msg: String) -> io::Error {
    io::Error::other(msg)
}

/// `r.get(key)` on a row (`AttributeError` if the row is not a dict).
fn row_get<'a>(r: &'a PyJson, key: &str) -> io::Result<Option<&'a PyJson>> {
    match r {
        PyJson::Obj(pairs) => Ok(pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)),
        other => Err(py_err(format!("AttributeError: '{}' object has no attribute 'get'", json_type_name(other)))),
    }
}

fn json_type_name(v: &PyJson) -> &'static str {
    match v {
        PyJson::Null => "NoneType",
        PyJson::Bool(_) => "bool",
        PyJson::Int(_) => "int",
        PyJson::Float(_) => "float",
        PyJson::Str(_) => "str",
        PyJson::List(_) => "list",
        PyJson::Obj(_) => "dict",
    }
}

/// Python `float(r.get(key, 0))`.
fn row_float(r: &PyJson, key: &str) -> io::Result<f64> {
    match row_get(r, key)? {
        None => Ok(0.0),
        Some(PyJson::Int(i)) => Ok(*i as f64),
        Some(PyJson::Float(f)) => Ok(*f),
        Some(PyJson::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(PyJson::Str(s)) => crate::pyfmt::py_float_parse(s)
            .ok_or_else(|| py_err(format!("ValueError: could not convert string to float: {}", crate::pyfmt::repr_str(s)))),
        Some(other) => Err(py_err(format!(
            "TypeError: float() argument must be a string or a real number, not '{}'",
            json_type_name(other)
        ))),
    }
}

/// Python `r.get(key) == s` for a str `s`.
fn row_str_eq(r: &PyJson, key: &str, s: &str) -> io::Result<bool> {
    Ok(matches!(row_get(r, key)?, Some(PyJson::Str(v)) if v == s))
}

/// `now = now or time.time()`. PY-QUIRK: config.md §8.13 — `now=0.0` is replaced by the wall clock.
fn now_or_wall(now: Option<f64>) -> f64 {
    match now {
        Some(t) if t != 0.0 => t,
        _ => crate::clock::now(),
    }
}

/// `_locked(path, "a+")` (sizing.py:68-74): mkdir -p dirname, open append+read (create), flock EX.
fn open_locked(path: &Path) -> io::Result<std::fs::File> {
    if let Some(d) = path.parent() {
        if !d.as_os_str().is_empty() {
            std::fs::create_dir_all(d)?;
        }
    }
    let fh = std::fs::OpenOptions::new().read(true).append(true).create(true).open(path)?;
    fh.lock()?; // blocking LOCK_EX, released when `fh` is dropped (closed)
    Ok(fh)
}

fn read_all(fh: &mut std::fs::File) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    fh.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    fh.read_to_end(&mut buf)?;
    Ok(buf)
}

/// `claim(path, bot, venue, usd, now=None, ttl)` (sizing.py:86-98): `now = now or time.time()` (0.0 ->
/// wall clock quirk); `usd <= 0` -> no write; open "a+" (create), flock EX, keep unexpired rows not of
/// (bot, venue), append, truncate, `json.dump` (Python separators). Corrupt file -> treated as `[]`.
pub fn claim(path: &Path, bot: &str, venue: &str, usd: f64, now: Option<f64>, ttl: f64) -> io::Result<()> {
    use std::io::Write;
    let now = now_or_wall(now);
    if usd <= 0.0 {
        return Ok(());
    }
    let mut fh = open_locked(path)?;
    // `_read` swallows OSError as well
    let rows = match read_all(&mut fh) {
        Ok(b) => read_rows(&b),
        Err(_) => Vec::new(),
    };
    let mut keep: Vec<PyJson> = Vec::with_capacity(rows.len() + 1);
    for r in rows {
        let fresh = now - row_float(&r, "ts")? < ttl;
        if fresh && !(row_str_eq(&r, "bot", bot)? && row_str_eq(&r, "venue", venue)?) {
            keep.push(r);
        }
    }
    keep.push(PyJson::Obj(vec![
        ("bot".to_string(), PyJson::Str(bot.to_string())),
        ("venue".to_string(), PyJson::Str(venue.to_string())),
        ("usd".to_string(), PyJson::Float(usd)),
        ("ts".to_string(), PyJson::Float(now)),
    ]));
    let text = json_dumps(&PyJson::List(keep));
    fh.set_len(0)?; // seek(0); truncate()  (append mode writes land at EOF == 0)
    fh.write_all(text.as_bytes())?;
    fh.flush()?;
    Ok(())
}

/// `others_claims(path, bot, venue, now=None, ttl)` (sizing.py:101-111): 0 if the file does not exist;
/// else read (flock EX when `lock`) and sum `usd` of rows with `venue == venue`, `bot != bot`,
/// `now - ts < ttl` (future rows count).
///
/// `lock == false` (SHADOW reading the live bot's file): opened READ-ONLY, never created, never locked;
/// a torn read parses as `[]` (DESIGN §12.4).
pub fn others_claims(path: &Path, bot: &str, venue: &str, now: Option<f64>, ttl: f64, lock: bool) -> io::Result<f64> {
    let now = now_or_wall(now);
    if !path.exists() {
        return Ok(0.0);
    }
    let rows = if lock {
        let mut fh = open_locked(path)?;
        match read_all(&mut fh) {
            Ok(b) => read_rows(&b),
            Err(_) => Vec::new(),
        }
        // lock released here (fh dropped)
    } else {
        match std::fs::read(path) {
            Ok(b) => read_rows(&b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0.0),
            Err(e) => return Err(e),
        }
    };
    let mut usds: Vec<f64> = Vec::new();
    for r in &rows {
        // short-circuit order of the Python generator condition
        if !row_str_eq(r, "venue", venue)? {
            continue;
        }
        if matches!(row_get(r, "bot")?, Some(PyJson::Str(b)) if b == bot) {
            continue;
        }
        let fresh = now - row_float(r, "ts")? < ttl;
        if fresh {
            usds.push(row_float(r, "usd")?);
        }
    }
    // Python 3.12 `sum()` of floats is compensated (Neumaier), not a naive fold.
    Ok(crate::pyfmt::py_sum(usds))
}

/// Ledger endpoints for one run (built by `engine::PathPlan`).
#[derive(Debug, Clone, PartialEq)]
pub struct Ledger {
    /// where `claim()` writes (LIVE: logs/margin_claims.json; SHADOW: <log-dir>/margin_claims.json)
    pub claim_path: PathBuf,
    /// where `others_claims()` reads (LIVE: same file; SHADOW: the live bot's file, read-only)
    pub read_path: PathBuf,
    /// LIVE: true (flock EX like Python). SHADOW: false (never lock or create a live file).
    pub read_locks: bool,
}

impl Ledger {
    /// `sizing.claim(ledger, bot, venue, usd)` against [`Ledger::claim_path`] with the default TTL.
    pub fn claim(&self, bot: &str, venue: &str, usd: f64) -> io::Result<()> {
        claim(&self.claim_path, bot, venue, usd, None, CLAIM_TTL_SEC)
    }
    /// `sizing.others_claims(ledger, bot, venue)` against [`Ledger::read_path`] with the default TTL.
    pub fn others_claims(&self, bot: &str, venue: &str) -> io::Result<f64> {
        others_claims(&self.read_path, bot, venue, None, CLAIM_TTL_SEC, self.read_locks)
    }
}
