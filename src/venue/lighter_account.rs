//! [E] Lighter authenticated `account_orders/{market}/{account}` settlement stream (`AccountOrdersFeed`,
//! venue_lighter.py:55-167).
//!
//! Spec: venue-lighter.md §3 (state, watch/unwatch/_resolve, `_handle_orders` parsing split, run() state
//! machine incl. auth refresh at >480 s / no pending / idle >10 s, 1 s recv poll, clean-close no-sleep),
//! §3.7 frame shapes, CL-2 (terminal cache never consumed), CL-3 (cancellation leaves a pending waiter),
//! Q6-Q8, Q11-Q12; tests.md §2.10 (auth-refresh tests; timings must be injectable). Logger `lighter`.
//! Task name `acct-hedge`, LIVE only. `ready` gates Lighter `send_taker` (1 s wait) and `_scan` G2.

use crate::clock;
use crate::feeds::{Backoff, FeedError, SharedConnector, WsRecv, WsTransport, WS_OPEN_TIMEOUT_SEC};
use crate::logfmt::names;
use crate::sync::Event;
use crate::venue::lighter::pyval;
use crate::venue::TerminalInfo;
use crate::{log_info, log_warning};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

/// venue_lighter.py:37 — non-terminal statuses; EVERY other string (incl. "") is terminal (Q8).
pub const OPEN_STATUSES: [&str; 3] = ["in-progress", "pending", "open"];
/// venue_lighter.py:88 terminal cache size.
pub const TERMINAL_CACHE_MAX: usize = 512;

/// Timing constants, injectable for tests (Python tests monkeypatch module globals).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccountFeedTiming {
    /// `AUTH_REFRESH_SEC = 8*60`
    pub auth_refresh_sec: f64,
    /// `REFRESH_IDLE_SEC = 10.0`
    pub refresh_idle_sec: f64,
    /// `REFRESH_POLL_SEC = 1.0` (recv timeout)
    pub refresh_poll_sec: f64,
}

impl Default for AccountFeedTiming {
    fn default() -> Self {
        AccountFeedTiming { auth_refresh_sec: 480.0, refresh_idle_sec: 10.0, refresh_poll_sec: 1.0 }
    }
}

/// `_terminal`: OrderedDict COI -> info, max 512, FIRST-INSERTION eviction; re-resolving keeps the
/// original position (Q11); entries are never consumed (CL-2).
#[derive(Debug, Default, Clone)]
pub struct TerminalCache {
    map: HashMap<i64, TerminalInfo>,
    order: VecDeque<i64>,
}

impl TerminalCache {
    pub fn get(&self, coi: i64) -> Option<&TerminalInfo> {
        self.map.get(&coi)
    }
    pub fn contains(&self, coi: i64) -> bool {
        self.map.contains_key(&coi)
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    /// COIs from oldest to newest insertion (tests).
    pub fn order(&self) -> Vec<i64> {
        self.order.iter().copied().collect()
    }
    /// `_terminal[coi] = info` then evict oldest while > 512.
    pub fn insert(&mut self, coi: i64, info: TerminalInfo) {
        // PY-QUIRK: venue-lighter.md Q11 — assigning an existing OrderedDict key keeps its position.
        if self.map.insert(coi, info).is_none() {
            self.order.push_back(coi);
        }
        while self.map.len() > TERMINAL_CACHE_MAX {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
    }
}

/// Result of `watch(coi)`: already terminal (resolved at once, not put in `_pending`) or a receiver.
#[derive(Debug)]
pub enum Watch {
    Ready(TerminalInfo),
    Pending(tokio::sync::oneshot::Receiver<TerminalInfo>),
}

/// State shared between the feed task and `LighterVenue` (`orders_feed` attributes the venue reads).
#[derive(Debug)]
pub struct AccountOrdersShared {
    /// set = a subscription is live and delivered at least one account_orders frame
    pub ready: Rc<Event>,
    /// `_pending`: COI -> waiter (a new watch overwrites the old waiter)
    pub pending: RefCell<HashMap<i64, tokio::sync::oneshot::Sender<TerminalInfo>>>,
    pub terminal: RefCell<TerminalCache>,
    /// wall secs; updated by `watch()` and every `_resolve()` (any order on the channel)
    pub last_activity: Cell<f64>,
}

impl AccountOrdersShared {
    pub fn new() -> Rc<Self> {
        Rc::new(AccountOrdersShared {
            ready: Event::new(),
            pending: RefCell::new(HashMap::new()),
            terminal: RefCell::new(TerminalCache::default()),
            last_activity: Cell::new(0.0),
        })
    }
    /// venue_lighter.py:71-78 (register BEFORE signing; "result before await" must work).
    pub fn watch(&self, coi: i64) -> Watch {
        self.last_activity.set(clock::now());
        if let Some(info) = self.terminal.borrow().get(coi) {
            return Watch::Ready(info.clone());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        // A second watch of the same coi overwrites the first waiter (Python: the old future is orphaned;
        // here its receiver sees a closed channel). COIs are unique per process, so this never happens.
        self.pending.borrow_mut().insert(coi, tx);
        Watch::Pending(rx)
    }
    /// venue_lighter.py:80-83.
    pub fn unwatch(&self, coi: i64) {
        // Dropping the sender = `fut.cancel()`.
        let _ = self.pending.borrow_mut().remove(&coi);
    }
    /// venue_lighter.py:85-92.
    pub fn resolve(&self, coi: i64, info: TerminalInfo) {
        self.last_activity.set(clock::now());
        self.terminal.borrow_mut().insert(coi, info.clone());
        let waiter = self.pending.borrow_mut().remove(&coi);
        if let Some(tx) = waiter {
            // `if not fut.done(): fut.set_result(info)` — a dropped receiver is a cancelled future.
            let _ = tx.send(info);
        }
    }
    /// venue_lighter.py:94-108: bad COI -> skip order; bad amount -> Err (drops the socket).
    pub fn handle_orders(&self, msg: &serde_json::Value) -> Result<(), FeedError> {
        let fe = |e: crate::venue::VenueError| FeedError(e.msg);
        // `(msg.get("orders") or {}).values()`
        let orders = pyval::get(msg, "orders").map_err(fe)?;
        let lists: Vec<&Value> = match orders {
            Some(o) if pyval::truthy(o) => match o {
                Value::Object(m) => m.values().collect(),
                other => return Err(FeedError(format!("'{}' object has no attribute 'values'", pyval::type_name(other)))),
            },
            _ => Vec::new(),
        };
        for lst in lists {
            // `for o in lst or []`
            for o in pyval::iter_or_empty(lst).map_err(fe)? {
                // `str(o.get("status", ""))`
                let status = match pyval::get(o, "status").map_err(fe)? {
                    None => String::new(),
                    Some(v) => pyval::py_str(v),
                };
                // PY-QUIRK: venue-lighter.md Q8 — any status not in OPEN_STATUSES (incl. "") is terminal.
                if OPEN_STATUSES.contains(&status.as_str()) {
                    continue;
                }
                // `int(o.get("client_order_index"))`: TypeError/ValueError -> skip the order
                let coi = match pyval::get(o, "client_order_index").map_err(fe)? {
                    None => continue,
                    Some(v) => match pyval::py_int(v) {
                        Ok(c) => c,
                        Err(e) if e.class == "TypeError" || e.class == "ValueError" => continue,
                        Err(e) => return Err(fe(e)),
                    },
                };
                // `float(o.get(...) or 0.0)`: a bad amount raises -> the socket is dropped
                let fb = pyval::float_or(pyval::get(o, "filled_base_amount").map_err(fe)?, 0.0).map_err(fe)?;
                let fq = pyval::float_or(pyval::get(o, "filled_quote_amount").map_err(fe)?, 0.0).map_err(fe)?;
                let avg_px = if fb > 0.0 { Some(fq / fb) } else { None };
                self.resolve(coi, TerminalInfo { status, filled_base: fb, filled_quote: fq, avg_px });
            }
        }
        Ok(())
    }
    /// `late_settlement(coi)` (venue_lighter.py:332-337).
    pub fn late_settlement(&self, coi: i64) -> Option<TerminalInfo> {
        self.terminal.borrow().get(coi).cloned()
    }
}

/// Creates the auth token: `signer.create_auth_token_with_expiry(api_key_index=<ours>)` (expiry now+600 s).
pub type AuthTokenFn = Rc<dyn Fn() -> Result<String, String>>;

/// The feed task.
pub struct AccountOrdersFeed {
    /// `"LIGHTER"`
    pub name: String,
    pub ws_url: String,
    pub market_id: i64,
    pub account_index: i64,
    pub token: AuthTokenFn,
    pub shared: Rc<AccountOrdersShared>,
    pub connector: SharedConnector,
    pub timing: AccountFeedTiming,
    pub backoff: Backoff,
}

/// How one connection ended without an exception.
enum ConnEnd {
    /// server closed cleanly, or stop set
    Clean,
    /// auth refresh due: the socket is still open and still `ready`
    Refresh,
}

/// Longest a planned auth refresh waits for the replacement socket to be subscribed before falling back
/// to the old close-then-reconnect.
const REFRESH_HANDOVER_SEC: f64 = 5.0;

impl AccountOrdersFeed {
    /// The subscribe frame exactly as `json.dumps` renders it (default separators, ASCII-escaped).
    pub fn subscribe_frame(market_id: i64, account_index: i64, auth: &str) -> String {
        format!(
            "{{\"type\": \"subscribe\", \"channel\": {}, \"auth\": {}}}",
            pyval::json_dumps_str(&format!("account_orders/{market_id}/{account_index}")),
            pyval::json_dumps_str(auth)
        )
    }

    /// `run(stop)` (venue_lighter.py:110-167): token BEFORE connect, `connected_at` before connect; on
    /// `connected` send `{"type": "subscribe", "channel": "account_orders/<m>/<a>", "auth": "<token>"}`;
    /// `subscribed/...` -> INFO `[%s] account orders stream ready`; refresh -> INFO
    /// `[%s] refreshing account ws auth`; errors -> WARNING `[%s] account ws error: %s — retry in %.0fs`.
    pub async fn run(mut self, stop: Rc<Event>) {
        while !stop.is_set() {
            match self.connect_once(&stop).await {
                Ok(_) => {}
                Err(e) => {
                    log_warning!(names::LIGHTER, "[%s] account ws error: %s — retry in %.0fs", self.name.as_str(), e.0.as_str(), self.backoff.current);
                    self.shared.ready.clear();
                    if stop.is_set() {
                        break;
                    }
                    let b = self.backoff.next_sleep();
                    crate::sync::sleep(b).await;
                    continue;
                }
            }
            // PY-QUIRK: venue-lighter.md Q7 — a refresh / clean close reconnects at once (no sleep,
            // backoff unchanged).
            self.shared.ready.clear();
        }
    }

    /// One `try:` body of the outer loop: token, connect, receive loop.
    async fn connect_once(&mut self, stop: &Rc<Event>) -> Result<ConnEnd, FeedError> {
        let mut auth = (self.token)().map_err(|e| FeedError(format!("auth token: {e}")))?;
        let mut connected_at = clock::now();
        let mut ws = match tokio::time::timeout(Duration::from_secs_f64(WS_OPEN_TIMEOUT_SEC), self.connector.connect(&self.ws_url)).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(FeedError("timed out during opening handshake".to_string())),
        };
        loop {
            let res = self.recv_loop(ws.as_mut(), stop, connected_at, &auth).await;
            if !matches!(res, Ok(ConnEnd::Refresh)) {
                // `async with ws_connect(...)` exit: close the socket on every path.
                ws.close().await;
                return res;
            }
            // DEVIATION: Python closed the socket and reconnected, leaving ~0.55 s every
            // 8 min with `ready` cleared (a hedge sent then waits or fails STREAM_DOWN). Open and subscribe
            // the replacement first; the old socket keeps serving until the new one is subscribed.
            match tokio::time::timeout(Duration::from_secs_f64(REFRESH_HANDOVER_SEC), self.open_next(ws.as_mut())).await {
                Ok(Ok((next, next_auth, t))) => {
                    // dropping the old transport closes its TCP stream; no close handshake to wait for
                    drop(std::mem::replace(&mut ws, next));
                    auth = next_auth;
                    connected_at = t;
                }
                other => {
                    let why = match other {
                        Ok(Err(e)) => e.0,
                        _ => format!("no subscription within {REFRESH_HANDOVER_SEC:.0}s"),
                    };
                    log_warning!(names::LIGHTER, "[%s] account ws handover failed (%s) — reconnecting", self.name.as_str(), why.as_str());
                    self.shared.ready.clear(); // senders wait for the new socket
                    ws.close().await;
                    return Ok(ConnEnd::Clean);
                }
            }
        }
    }

    /// Open + subscribe the replacement socket while `old` keeps delivering order frames. Returns the new
    /// transport once its `subscribed/account_orders` snapshot has been handled.
    async fn open_next(&mut self, old: &mut dyn WsTransport) -> Result<(Box<dyn WsTransport>, String, f64), FeedError> {
        let auth = (self.token)().map_err(|e| FeedError(format!("auth token: {e}")))?;
        let t = clock::now();
        let mut next = self.connector.connect(&self.ws_url).await?;
        let mut old_open = true;
        loop {
            tokio::select! {
                biased; // a fill frame already waiting on the old socket is handled before the hand-over
                r = old.recv(), if old_open => match r {
                    Ok(WsRecv::Text(raw)) => {
                        // an error on the socket being retired must not abort the handover
                        if self.handle_frame(old, &raw, &auth).await.is_err() {
                            old_open = false;
                        }
                    }
                    _ => old_open = false,
                },
                r = next.recv() => {
                    let raw = match r? {
                        WsRecv::Text(raw) => raw,
                        WsRecv::ClosedOk => return Err(FeedError("replacement socket closed".to_string())),
                    };
                    if self.handle_frame(next.as_mut(), &raw, &auth).await? {
                        return Ok((next, auth, t));
                    }
                }
            }
        }
    }

    /// One inbound frame. `Ok(true)` = it was the `subscribed/account_orders` snapshot.
    async fn handle_frame(&mut self, ws: &mut dyn WsTransport, raw: &str, auth: &str) -> Result<bool, FeedError> {
        let msg: Value = serde_json::from_str(raw).map_err(|e| FeedError(e.to_string()))?;
        let t = pyval::get(&msg, "type").map_err(|e| FeedError(e.msg))?.and_then(|v| v.as_str()).map(str::to_string);
        match t.as_deref() {
            Some(t @ ("subscribed/account_orders" | "update/account_orders")) => {
                let subscribed = t.starts_with("subscribed");
                if subscribed {
                    log_info!(names::LIGHTER, "[%s] account orders stream ready", self.name.as_str());
                }
                self.shared.ready.set();
                self.shared.handle_orders(&msg)?;
                return Ok(subscribed);
            }
            Some("connected") => {
                ws.send(Self::subscribe_frame(self.market_id, self.account_index, auth)).await?;
            }
            Some("ping") => {
                ws.send("{\"type\": \"pong\"}".to_string()).await?;
            }
            // PY-QUIRK: venue-lighter.md Q6 — every other frame (incl. an auth "error") is ignored.
            _ => {}
        }
        Ok(false)
    }

    async fn recv_loop(&mut self, ws: &mut dyn WsTransport, stop: &Rc<Event>, connected_at: f64, auth: &str) -> Result<ConnEnd, FeedError> {
        loop {
            let poll = Duration::from_secs_f64(self.timing.refresh_poll_sec.max(0.0));
            let raw = match tokio::time::timeout(poll, ws.recv()).await {
                Err(_) => None, // quiet socket: still check the refresh timer
                Ok(Ok(WsRecv::Text(t))) => Some(t),
                Ok(Ok(WsRecv::ClosedOk)) => return Ok(ConnEnd::Clean),
                Ok(Err(e)) => return Err(e),
            };
            if let Some(raw) = raw {
                self.backoff.reset();
                self.handle_frame(ws, &raw, auth).await?;
            }
            if stop.is_set() {
                return Ok(ConnEnd::Clean);
            }
            let now = clock::now();
            if now - connected_at > self.timing.auth_refresh_sec
                && self.shared.pending.borrow().is_empty()
                && now - self.shared.last_activity.get() > self.timing.refresh_idle_sec
            {
                log_info!(names::LIGHTER, "[%s] refreshing account ws auth", self.name.as_str());
                return Ok(ConnEnd::Refresh);
            }
        }
    }
}
