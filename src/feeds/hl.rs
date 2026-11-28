//! [C] `HLBookFeed` (feeds.py:133-217): HL official ws, `l2Book {coin, fast: true}` + `bbo {coin}`,
//! application ping `{"method": "ping"}` every 5 s.
//!
//! Spec: book-quote.md §3.3 (run loop, `_pinger`, `_on_frame`, message shapes), §1.8-1.9 (apply_hl /
//! apply_hl_bbo quirks incl. the shared `_ex_ts` staleness filter), H4/H6/H10/H12; venue-hl.md §9;
//! INDEX.md §4 hazard 12. Task name `book-entropy`. Logger `feeds`.
//!
//! Exact subscribe frames (Python json.dumps spacing, verbatim):
//! `{"method": "subscribe", "subscription": {"type": "l2Book", "coin": "io:TKN", "fast": true}}`
//! `{"method": "subscribe", "subscription": {"type": "bbo", "coin": "io:TKN"}}`

use crate::book::SharedBook;
use crate::feeds::{json_loads, py_get, py_int_or0, py_type_name, stamp, Backoff, FeedError, SharedConnector, WsRecv, WsTransport};
use crate::logfmt::names::FEEDS;
use crate::sync::{self, Event};
use crate::venue::{NotifyFn, VenueId};
use crate::{log_info, log_warning};
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

/// HLBookFeed state. `notify` also records a `FrameStamp { venue, recv_ts, ex_ts_ms: Some(time) }`.
pub struct HlBookFeed {
    pub venue: VenueId,
    /// `"ENTROPY"`
    pub name: String,
    pub ws_url: String,
    /// `"io:TKN"` (exact, case-sensitive match on `data.coin`)
    pub coin: String,
    pub book: SharedBook,
    pub notify: NotifyFn,
    /// default 5.0
    pub ping_sec: f64,
    pub use_bbo: bool,
    pub connector: SharedConnector,
    /// `_snapped`: the `snapshot:` INFO line fires once per connection
    pub snapped: bool,
    pub backoff: Backoff,
}

impl HlBookFeed {
    pub fn new(venue: VenueId, name: &str, ws_url: &str, coin: &str, book: SharedBook, notify: NotifyFn, use_bbo: bool, connector: SharedConnector) -> Self {
        HlBookFeed {
            venue,
            name: name.to_string(),
            ws_url: ws_url.to_string(),
            coin: coin.to_string(),
            book,
            notify,
            ping_sec: 5.0,
            use_bbo,
            connector,
            snapped: false,
            backoff: Backoff::default(),
        }
    }

    /// `run(stop)` (feeds.py:180-217). Logs `[%s] connected (official ws, %s)`, `[%s] snapshot: %d bids / %d asks`,
    /// `[%s] ws error: %s — reconnect in %.0fs`. On every exit: `book.ready = False; notify()`.
    ///
    /// Task abort (shutdown) = Python `CancelledError`: nothing after the await point runs (no ready=False,
    /// no notify), exactly like the re-raised CancelledError; the app pinger is part of this future.
    pub async fn run(mut self, stop: Rc<Event>) {
        while !stop.is_set() {
            let res = match self.connector.connect(&self.ws_url).await {
                Err(e) => Err(e),
                Ok(mut ws) => {
                    let r = self.session(ws.as_mut(), &stop).await;
                    // `async with` __aexit__: websockets close() (no-op when already closed)
                    ws.close().await;
                    r
                }
            };
            if let Err(e) = res {
                log_warning!(FEEDS, "[%s] ws error: %s — reconnect in %.0fs", self.name.as_str(), e.to_string(), self.backoff.current);
            }
            self.book.borrow_mut().ready = false;
            (self.notify)(stamp(self.venue, None));
            if stop.is_set() {
                break;
            }
            let secs = self.backoff.next_sleep();
            sync::sleep(secs).await;
        }
    }

    /// Body of `async with ws_connect(...) as ws:` (feeds.py:186-203) incl. the `_pinger` child task
    /// (feeds.py:167-178), folded into one `select!` (same thread, same ordering guarantees).
    /// `Ok` = clean end (server close 1000/1001/1005, stop, or pinger-initiated close): no warning.
    async fn session(&mut self, ws: &mut dyn WsTransport, stop: &Event) -> Result<(), FeedError> {
        log_info!(FEEDS, "[%s] connected (official ws, %s)", self.name.as_str(), self.coin.as_str());
        self.book.borrow_mut().clear();
        self.snapped = false;
        ws.send(subscribe_l2book(&self.coin)).await?;
        if self.use_bbo {
            ws.send(subscribe_bbo(&self.coin)).await?;
        }
        let ping_every = Duration::from_secs_f64(self.ping_sec.max(0.0));
        let mut next_ping = Instant::now() + ping_every;
        let t0 = crate::clock::now();
        // `_pinger` task alive (it ends after a failed send, the reader keeps going)
        let mut pinger_alive = true;
        loop {
            tokio::select! {
                r = ws.recv() => {
                    match r? {
                        WsRecv::ClosedOk => return Ok(()),
                        WsRecv::Text(raw) => {
                            self.backoff.reset();
                            let msg = json_loads(&raw)?;
                            self.on_frame(&msg)?;
                            if stop.is_set() {
                                return Ok(());
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_ping), if pinger_alive => {
                    // DEVIATION: pongs keep the socket "alive" while book data has
                    // stopped; the data-age gate then blocks every trade until a restart. Reconnect instead.
                    if crate::clock::now() - self.book.borrow().last_update_ts.max(t0) > 60.0 {
                        return Err(FeedError("no book data for 60s".to_string()));
                    }
                    match ws.send(APP_PING.to_string()).await {
                        Ok(()) => next_ping = Instant::now() + ping_every,
                        Err(_) => {
                            // `_pinger` (feeds.py:174-178): on a send failure close the socket (errors
                            // swallowed) and END THE PINGER ONLY. The reader's `async for` is untouched:
                            // it ends however the connection really ended (a dead connection raises ->
                            // `ws error` WARNING, a clean close is silent). review-C F1: the port used to
                            // return Ok here, i.e. a silent disconnect at the ping instant.
                            ws.close().await;
                            pinger_alive = false;
                        }
                    }
                }
            }
        }
    }

    /// `_on_frame(msg)` (feeds.py:148-165): `book.touch()` for EVERY frame; l2Book -> `apply_hl(levels,
    /// int(time or 0))` + notify (even if dropped as stale); bbo -> `apply_hl_bbo` + notify (even if ignored).
    /// `Err` (bad shapes / float parse) drops the connection like a Python exception.
    pub fn on_frame(&mut self, msg: &serde_json::Value) -> Result<(), FeedError> {
        self.book.borrow_mut().touch();
        let ch = py_get(msg, "channel")?.and_then(|v| v.as_str());
        match ch {
            Some("l2Book") => {
                let d = data_or_empty(py_get(msg, "data")?);
                let coin = py_get(&d, "coin")?;
                if coin.and_then(|v| v.as_str()) == Some(self.coin.as_str()) {
                    let levels = match py_get(&d, "levels")? {
                        Some(v) => v,
                        None => return Err(FeedError("'levels'".to_string())), // KeyError
                    };
                    let ex = py_int_or0(py_get(&d, "time")?)?;
                    let counts = {
                        let mut b = self.book.borrow_mut();
                        b.apply_hl_json(levels, ex).map_err(|e| FeedError(e.0))?;
                        (b.bids.len(), b.asks.len())
                    };
                    if !self.snapped {
                        self.snapped = true;
                        log_info!(FEEDS, "[%s] snapshot: %d bids / %d asks", self.name.as_str(), counts.0, counts.1);
                    }
                    (self.notify)(stamp(self.venue, ex_opt(ex)));
                }
            }
            Some("bbo") => {
                let d = data_or_empty(py_get(msg, "data")?);
                let bbo_raw = py_get(&d, "bbo")?;
                let null_pair = serde_json::Value::Array(vec![serde_json::Value::Null, serde_json::Value::Null]);
                let bbo = match bbo_raw {
                    Some(v) if crate::book::py_truthy(v) => v.clone(),
                    _ => null_pair,
                };
                let coin = py_get(&d, "coin")?;
                if coin.and_then(|v| v.as_str()) == Some(self.coin.as_str()) && py_len(&bbo)? == 2 {
                    let (bid, ask) = py_pair(&bbo)?;
                    let ex = py_int_or0(py_get(&d, "time")?)?;
                    self.book.borrow_mut().apply_hl_bbo_json(&bid, &ask, ex).map_err(|e| FeedError(e.0))?;
                    (self.notify)(stamp(self.venue, ex_opt(ex)));
                }
            }
            _ => {} // subscriptionResponse, pong, error, ...: touched only
        }
        Ok(())
    }
}

/// `{"method": "subscribe", "subscription": {"type": "l2Book", "coin": coin, "fast": true}}` (json.dumps spacing).
pub fn subscribe_l2book(coin: &str) -> String {
    format!(r#"{{"method": "subscribe", "subscription": {{"type": "l2Book", "coin": {}, "fast": true}}}}"#, json_str(coin))
}

/// `{"method": "subscribe", "subscription": {"type": "bbo", "coin": coin}}`.
pub fn subscribe_bbo(coin: &str) -> String {
    format!(r#"{{"method": "subscribe", "subscription": {{"type": "bbo", "coin": {}}}}}"#, json_str(coin))
}

/// `json.dumps({"method": "ping"})`.
pub const APP_PING: &str = r#"{"method": "ping"}"#;

/// json.dumps of a str (ensure_ascii=True, like Python's default).
fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `msg.get("data") or {}`.
fn data_or_empty(v: Option<&serde_json::Value>) -> serde_json::Value {
    match v {
        Some(d) if crate::book::py_truthy(d) => d.clone(),
        _ => serde_json::Value::Object(serde_json::Map::new()),
    }
}

/// `len(bbo)`: list/str/dict lengths; numbers and bools raise TypeError.
fn py_len(v: &serde_json::Value) -> Result<usize, FeedError> {
    use serde_json::Value;
    match v {
        Value::Array(a) => Ok(a.len()),
        Value::String(s) => Ok(s.chars().count()),
        Value::Object(m) => Ok(m.len()),
        other => Err(FeedError(format!("object of type '{}' has no len()", py_type_name(other)))),
    }
}

/// `(bbo[0], bbo[1])` for a length-2 value: list elements, str characters, dict -> KeyError 0.
fn py_pair(v: &serde_json::Value) -> Result<(serde_json::Value, serde_json::Value), FeedError> {
    use serde_json::Value;
    match v {
        Value::Array(a) if a.len() == 2 => Ok((a[0].clone(), a[1].clone())),
        Value::String(s) => {
            let cs: Vec<Value> = s.chars().map(|c| Value::String(c.to_string())).collect();
            match cs.as_slice() {
                [a, b] => Ok((a.clone(), b.clone())),
                _ => Err(FeedError("string index out of range".to_string())),
            }
        }
        _ => Err(FeedError("0".to_string())), // KeyError: 0
    }
}

/// Exchange stamp for the latency columns (0 = unknown -> None).
fn ex_opt(ex: i64) -> Option<i64> {
    if ex != 0 {
        Some(ex)
    } else {
        None
    }
}
