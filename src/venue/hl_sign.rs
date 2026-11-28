//! [D] Hyperliquid L1 action signing (hyperliquid-python-sdk 0.24.0 `utils/signing.py` subset) + nonces.
//!
//! Spec: venue-hl.md §2 (NonceAllocator), §3.1 (HLAccount), §5.1-5.6 (cloid, wire, float_to_wire,
//! msgpack rules, action hash, phantom agent, EIP-712, ECDSA, output) and the test vectors V1-V6 which
//! MUST be byte-identical (msgpack hex, action hash, digest, r/s/v). INDEX.md §4 hazard 3.
//!
//! LIVE only. SHADOW mode never constructs an [`HlAccount`] (no key is read).
//! msgpack: map mode in INSERTION order (SDK key order is the protocol), smallest-int encoding
//! (`rmp::encode::write_uint`/`write_sint`), fixstr/str8, `c2`/`c3`, no floats.
//! Signature hex is MINIMAL (`to_hex(int)`, no zero padding), low-s, RFC 6979, v = 27 + recid.

use crate::venue::VenueError;
use serde_json::{json, Map, Value};
use sha3::{Digest, Keccak256};
use std::cell::Cell;

// =============================================================================================
// Nonces
// =============================================================================================

/// `NonceAllocator` (venue_hl.py:36-50). Env read once at construction. Box: NONCE_SLOTS=1, NONCE_SLOT=0.
#[derive(Debug)]
pub struct NonceAllocator {
    last: Cell<i64>,
    n: i64,
    k: i64,
}

/// Python `int(s)` for an env string; `ValueError` like CPython on anything else (incl. `""`).
fn env_int(s: &str) -> Result<i64, VenueError> {
    crate::pyfmt::py_int_parse(s).ok_or_else(|| {
        VenueError::new(
            "ValueError",
            format!("invalid literal for int() with base 10: {}", crate::pyfmt::repr_str(s)),
        )
    })
}

impl NonceAllocator {
    /// From the raw env strings (`os.getenv("NONCE_SLOTS", "1")`, `os.getenv("NONCE_SLOT", "0")`):
    /// `n = max(1, int(..))`, `k = int(..) mod n` (Python floor-mod = `rem_euclid`); `""` or a non-int is
    /// a `ValueError` (startup crash).
    pub fn new(nonce_slots: Option<&str>, nonce_slot: Option<&str>) -> Result<Self, VenueError> {
        let n = env_int(nonce_slots.unwrap_or("1"))?.max(1);
        let k = env_int(nonce_slot.unwrap_or("0"))?.rem_euclid(n);
        Ok(NonceAllocator { last: Cell::new(0), n, k })
    }
    /// `v = max(last + 1, int(time.time()*1000)); v += (k - v) mod n; last = v`.
    pub fn next(&self, now_ms: i64) -> i64 {
        let mut v = (self.last.get() + 1).max(now_ms);
        v += (self.k - v).rem_euclid(self.n);
        self.last.set(v);
        v
    }
    /// `(NONCE_SLOTS, NONCE_SLOT)` after normalisation (diagnostics/tests).
    pub fn slots(&self) -> (i64, i64) {
        (self.n, self.k)
    }
}

// =============================================================================================
// Cloid
// =============================================================================================

/// `Cloid` (sdk utils/types.py:194-220): 128-bit id, `to_raw()` = `"0x"` + 32 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cloid(pub u128);

impl Cloid {
    pub fn to_raw(&self) -> String {
        format!("0x{:032x}", self.0)
    }
}

/// `HLVenue._cloid` counter (venue_hl.py:105, 194-197): base = random 96 bits << 32; pre-increment mod 2^128.
#[derive(Debug)]
pub struct CloidCounter {
    cur: Cell<u128>,
}

impl CloidCounter {
    /// `secrets.randbits(96) << 32` via getrandom.
    pub fn new_random() -> Result<Self, VenueError> {
        let mut buf = [0u8; 12];
        getrandom::getrandom(&mut buf).map_err(|e| VenueError::new("OSError", e.to_string()))?;
        let mut hi: u128 = 0;
        for b in buf {
            hi = (hi << 8) | u128::from(b);
        }
        Ok(CloidCounter { cur: Cell::new(hi << 32) })
    }
    /// Deterministic base for tests (`base` already shifted).
    pub fn with_base(base: u128) -> Self {
        CloidCounter { cur: Cell::new(base) }
    }
    /// `_next_cloid()`: consumed even if signing later fails.
    pub fn next(&self) -> Cloid {
        let v = self.cur.get().wrapping_add(1); // (x + 1) % (1 << 128)
        self.cur.set(v);
        Cloid(v)
    }
}

// =============================================================================================
// Wire
// =============================================================================================

/// SDK `float_to_wire` (signing.py:475-482): `{:.8f}`, round-trip check (`>= 1e-12` -> ValueError
/// `('float_to_wire causes rounding', x)`), strip trailing zeros and `.`; `0.0` -> `"0"`, `-0.0` -> `"-0"`.
pub fn float_to_wire(x: f64) -> Result<String, VenueError> {
    if x.is_nan() {
        // f"{nan:.8f}" = "nan"; abs(nan - nan) >= 1e-12 is False; Decimal("nan") -> "NaN"
        return Ok("NaN".to_string());
    }
    if x.is_infinite() {
        // inf - inf = nan -> no raise; Decimal("inf") formats as "Infinity"
        return Ok(if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string());
    }
    let rounded = crate::pyfmt::fmt_f(x, 8);
    let back: f64 = rounded.parse().unwrap_or(f64::NAN);
    if (back - x).abs() >= 1e-12 {
        return Err(VenueError::new(
            "ValueError",
            format!("('float_to_wire causes rounding', {})", crate::pyfmt::repr_f64(x)),
        ));
    }
    // PY-QUIRK: venue-hl §5.3 / §12.20 — the SDK's `rounded == "-0"` check is dead code, so -0.0 -> "-0".
    // Decimal(rounded).normalize() then `:f`: strip trailing zeros, then a bare '.'.
    let s = if rounded.contains('.') {
        rounded.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        rounded
    };
    Ok(match s.as_str() {
        "" => "0".to_string(),
        "-" => "-0".to_string(),
        _ => decimal_context_round(&s),
    })
}

/// `Decimal.normalize()` also applies the default context (precision 28, ROUND_HALF_EVEN). A value with
/// more than 28 significant digits is rounded to 28 and `:f` prints it back with zeros
/// (`float_to_wire(2.0**100)` = `"1267650600228229401496703205000"`). Only an integer string can have more
/// than 28 digits here (a double below 2^53 has at most 16 + 8 digits), so a string with a `.` is returned
/// unchanged.
fn decimal_context_round(s: &str) -> String {
    const PREC: usize = 28;
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, s),
    };
    if digits.contains('.') || digits.len() <= PREC || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return s.to_string();
    }
    let b = digits.as_bytes();
    let mut head: Vec<u8> = b[..PREC].iter().map(|c| c - b'0').collect();
    let rest = &b[PREC..];
    // compare the dropped tail with one half of a unit in the last kept place
    let first = rest[0] - b'0';
    let tail_nonzero = rest[1..].iter().any(|&c| c != b'0');
    let round_up = first > 5 || (first == 5 && (tail_nonzero || head[PREC - 1] % 2 == 1));
    let mut len = digits.len();
    if round_up {
        let mut i = PREC;
        loop {
            if i == 0 {
                head.insert(0, 1);
                head.pop();
                len += 1;
                break;
            }
            i -= 1;
            if head[i] == 9 {
                head[i] = 0;
            } else {
                head[i] += 1;
                break;
            }
        }
    }
    let mut out = String::with_capacity(len + 1);
    if neg {
        out.push('-');
    }
    for d in &head {
        out.push((b'0' + d) as char);
    }
    for _ in PREC..len {
        out.push('0');
    }
    out
}

/// `order_request_to_order_wire` result; msgpack/JSON key order `a, b, p, s, r, t{limit{tif}}, c`.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderWire {
    pub a: i64,
    pub b: bool,
    pub p: String,
    pub s: String,
    pub r: bool,
    /// `"Ioc"` for takers (quote mode `Alo`/`Gtc` not ported).
    pub tif: String,
    pub c: Option<String>,
}

impl OrderWire {
    /// JSON object in SDK key order.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("a".into(), json!(self.a));
        m.insert("b".into(), json!(self.b));
        m.insert("p".into(), json!(self.p));
        m.insert("s".into(), json!(self.s));
        m.insert("r".into(), json!(self.r));
        let mut lim = Map::new();
        lim.insert("tif".into(), json!(self.tif));
        let mut t = Map::new();
        t.insert("limit".into(), Value::Object(lim));
        m.insert("t".into(), Value::Object(t));
        if let Some(c) = &self.c {
            m.insert("c".into(), json!(c));
        }
        Value::Object(m)
    }
}

/// SDK `order_request_to_order_wire(order, asset)` (signing.py:505-516) for a limit order with `tif`.
/// `sz` must already be `round(qty, 8)` (the venue's `_wire`). `p` is evaluated before `s` (error order).
pub fn order_request_to_order_wire(
    asset: i64,
    is_buy: bool,
    sz: f64,
    limit_px: f64,
    reduce_only: bool,
    tif: &str,
    cloid: Option<Cloid>,
) -> Result<OrderWire, VenueError> {
    let p = float_to_wire(limit_px)?;
    let s = float_to_wire(sz)?;
    Ok(OrderWire { a: asset, b: is_buy, p, s, r: reduce_only, tif: tif.to_string(), c: cloid.map(|c| c.to_raw()) })
}

/// L1 actions used by the venue, each serialised with the SDK key order:
/// order `type, orders, grouping`; updateLeverage `type, asset, isCross, leverage`;
/// updateIsolatedMargin `type, asset, isBuy, ntli`; cancel `type, cancels[{a, o}]` (quote mode only).
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Order { orders: Vec<OrderWire>, grouping: String },
    UpdateLeverage { asset: i64, is_cross: bool, leverage: i64 },
    UpdateIsolatedMargin { asset: i64, is_buy: bool, ntli: i64 },
    Cancel { cancels: Vec<(i64, i64)> },
}

impl Action {
    /// `order_wires_to_order_action(wires)` (signing.py:519-527), no builder, grouping `na`.
    pub fn order(orders: Vec<OrderWire>) -> Self {
        Action::Order { orders, grouping: "na".to_string() }
    }
    /// `msgpack.packb(action)` byte-exact (see module docs and V1-V6).
    pub fn to_msgpack(&self) -> Vec<u8> {
        msgpack_value(&self.to_json())
    }
    /// The same structure as JSON (key order preserved) for the `/exchange` body.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        match self {
            Action::Order { orders, grouping } => {
                m.insert("type".into(), json!("order"));
                m.insert("orders".into(), Value::Array(orders.iter().map(OrderWire::to_json).collect()));
                m.insert("grouping".into(), json!(grouping));
            }
            Action::UpdateLeverage { asset, is_cross, leverage } => {
                m.insert("type".into(), json!("updateLeverage"));
                m.insert("asset".into(), json!(asset));
                m.insert("isCross".into(), json!(is_cross));
                m.insert("leverage".into(), json!(leverage));
            }
            Action::UpdateIsolatedMargin { asset, is_buy, ntli } => {
                m.insert("type".into(), json!("updateIsolatedMargin"));
                m.insert("asset".into(), json!(asset));
                m.insert("isBuy".into(), json!(is_buy));
                m.insert("ntli".into(), json!(ntli));
            }
            Action::Cancel { cancels } => {
                m.insert("type".into(), json!("cancel"));
                let arr = cancels
                    .iter()
                    .map(|(a, o)| {
                        let mut c = Map::new();
                        c.insert("a".into(), json!(a));
                        c.insert("o".into(), json!(o));
                        Value::Object(c)
                    })
                    .collect();
                m.insert("cancels".into(), Value::Array(arr));
            }
        }
        Value::Object(m)
    }
}

/// Python `msgpack.packb(obj)` (msgpack 1.1, defaults: use_bin_type=True) for a JSON-shaped value:
/// map in insertion order, smallest int form (unsigned forms for >= 0), fixstr/str8/str16/str32,
/// `c2`/`c3`/`c0`, floats as float64 (`cb`). Requires serde_json `preserve_order` (enabled crate-wide).
pub fn msgpack_value(v: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    write_mp(&mut out, v);
    out
}

fn write_mp(out: &mut Vec<u8>, v: &Value) {
    // Writing into a Vec<u8> cannot fail; rmp's Result only reflects the writer's I/O error type.
    match v {
        Value::Null => out.push(0xc0),
        Value::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                let _ = rmp::encode::write_uint(out, u);
            } else if let Some(i) = n.as_i64() {
                let _ = rmp::encode::write_sint(out, i);
            } else {
                let _ = rmp::encode::write_f64(out, n.as_f64().unwrap_or(f64::NAN));
            }
        }
        Value::String(s) => {
            let _ = rmp::encode::write_str(out, s);
        }
        Value::Array(a) => {
            let _ = rmp::encode::write_array_len(out, a.len() as u32);
            for x in a {
                write_mp(out, x);
            }
        }
        Value::Object(m) => {
            let _ = rmp::encode::write_map_len(out, m.len() as u32);
            for (k, x) in m {
                let _ = rmp::encode::write_str(out, k);
                write_mp(out, x);
            }
        }
    }
}

// =============================================================================================
// Hashing / EIP-712
// =============================================================================================

/// Ethereum Keccak-256.
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak256::new();
    h.update(data);
    h.finalize().into()
}

/// `action_hash` (signing.py:174-185): `keccak(msgpack || nonce u64 BE || 0x00 [vault None] || [expires])`.
pub fn action_hash(action: &Action, nonce: u64, vault: Option<[u8; 20]>, expires_after: Option<u64>) -> [u8; 32] {
    action_hash_bytes(&action.to_msgpack(), nonce, vault, expires_after)
}

/// [`action_hash`] over already packed msgpack bytes.
pub fn action_hash_bytes(packed: &[u8], nonce: u64, vault: Option<[u8; 20]>, expires_after: Option<u64>) -> [u8; 32] {
    let mut data = packed.to_vec();
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault {
        None => data.push(0x00),
        Some(addr) => {
            data.push(0x01);
            data.extend_from_slice(&addr);
        }
    }
    if let Some(e) = expires_after {
        data.push(0x00);
        data.extend_from_slice(&e.to_be_bytes());
    }
    keccak256(&data)
}

/// `keccak("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)")` ||
/// name/version hashes || chainId 1337 || zero address -> domain separator (constant).
pub fn l1_domain_separator() -> [u8; 32] {
    let type_hash = keccak256(b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    let mut enc = Vec::with_capacity(32 * 5);
    enc.extend_from_slice(&type_hash);
    enc.extend_from_slice(&keccak256(b"Exchange"));
    enc.extend_from_slice(&keccak256(b"1"));
    let mut chain = [0u8; 32];
    chain[24..].copy_from_slice(&1337u64.to_be_bytes());
    enc.extend_from_slice(&chain);
    enc.extend_from_slice(&[0u8; 32]); // verifyingContract 0x000…0, left-padded
    keccak256(&enc)
}

/// `hashStruct(Agent{source, connectionId})`.
pub fn l1_struct_hash(connection_id: &[u8; 32], is_mainnet: bool) -> [u8; 32] {
    let type_hash = keccak256(b"Agent(string source,bytes32 connectionId)");
    let source: &[u8] = if is_mainnet { b"a" } else { b"b" };
    let mut enc = Vec::with_capacity(96);
    enc.extend_from_slice(&type_hash);
    enc.extend_from_slice(&keccak256(source));
    enc.extend_from_slice(connection_id);
    keccak256(&enc)
}

/// EIP-712 digest of the phantom agent `{source: "a"|"b", connectionId}` with domain
/// `Exchange / 1 / 1337 / 0x0` (constants in venue-hl.md §5.5 step 4).
pub fn l1_digest(connection_id: &[u8; 32], is_mainnet: bool) -> [u8; 32] {
    let mut enc = Vec::with_capacity(66);
    enc.push(0x19);
    enc.push(0x01);
    enc.extend_from_slice(&l1_domain_separator());
    enc.extend_from_slice(&l1_struct_hash(connection_id, is_mainnet));
    keccak256(&enc)
}

// =============================================================================================
// ECDSA
// =============================================================================================

/// `{"r": to_hex(r), "s": to_hex(s), "v": v}`: minimal lowercase hex, v = 27/28.
#[derive(Debug, Clone, PartialEq)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl Signature {
    /// JSON object with key order `r, s, v`.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("r".into(), json!(self.r));
        m.insert("s".into(), json!(self.s));
        m.insert("v".into(), json!(self.v));
        Value::Object(m)
    }
}

/// `eth_utils.to_hex(int)`: minimal lowercase hex (`0x0` for zero).
fn int_to_hex(be: &[u8]) -> String {
    let h = hex::encode(be);
    let t = h.trim_start_matches('0');
    if t.is_empty() {
        "0x0".to_string()
    } else {
        format!("0x{t}")
    }
}

/// secp256k1 agent wallet (`eth_account.Account.from_key`).
pub struct Wallet {
    key: k256::ecdsa::SigningKey,
    address: [u8; 20],
}

impl std::fmt::Debug for Wallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // never print the key
        f.debug_struct("Wallet").field("address", &self.checksum_address()).finish_non_exhaustive()
    }
}

impl Wallet {
    /// 32-byte hex key, `0x` optional.
    pub fn from_hex(private_key: &str) -> Result<Self, VenueError> {
        let t = private_key
            .strip_prefix("0x")
            .or_else(|| private_key.strip_prefix("0X"))
            .unwrap_or(private_key);
        let bytes = hex::decode(t).map_err(|_| VenueError::new("ValueError", "private key is not valid hex"))?;
        if bytes.len() != 32 {
            return Err(VenueError::new(
                "ValueError",
                format!("The private key must be exactly 32 bytes long, instead of {} bytes.", bytes.len()),
            ));
        }
        let key = k256::ecdsa::SigningKey::from_slice(&bytes)
            .map_err(|_| VenueError::new("ValidationError", "private key out of the secp256k1 range"))?;
        let point = key.verifying_key().to_encoded_point(false);
        let pubkey = point.as_bytes(); // 0x04 || X || Y
        let h = keccak256(&pubkey[1..]);
        let mut address = [0u8; 20];
        address.copy_from_slice(&h[12..]);
        Ok(Wallet { key, address })
    }
    /// EIP-55 checksummed `wallet.address` (mixed case; used by `describe()`).
    pub fn checksum_address(&self) -> String {
        let lower = hex::encode(self.address);
        let h = keccak256(lower.as_bytes());
        let mut out = String::with_capacity(42);
        out.push_str("0x");
        for (i, ch) in lower.chars().enumerate() {
            let nib = (h[i / 2] >> (if i % 2 == 0 { 4 } else { 0 })) & 0x0f;
            if ch.is_ascii_alphabetic() && nib >= 8 {
                out.push(ch.to_ascii_uppercase());
            } else {
                out.push(ch);
            }
        }
        out
    }
    /// Lowercase `0x…` address.
    pub fn address_lower(&self) -> String {
        format!("0x{}", hex::encode(self.address))
    }
    /// Raw 20-byte address.
    pub fn address_bytes(&self) -> [u8; 20] {
        self.address
    }
    /// RFC 6979 deterministic ECDSA over a 32-byte digest, low-s, recovery id.
    pub fn sign_digest(&self, digest: &[u8; 32]) -> Result<Signature, VenueError> {
        let (sig, recid) = self
            .key
            .sign_prehash_recoverable(digest)
            .map_err(|e| VenueError::new("ValueError", format!("ecdsa signing failed: {e}")))?;
        // k256 normalises to low-s and flips the recovery id accordingly (eth_keys does the same).
        let r = sig.r().to_bytes();
        let s = sig.s().to_bytes();
        Ok(Signature { r: int_to_hex(&r), s: int_to_hex(&s), v: 27 + recid.to_byte() })
    }
}

/// `sign_l1_action(wallet, action, None, nonce, None, is_mainnet)` (signing.py:240-245).
pub fn sign_l1_action(wallet: &Wallet, action: &Action, nonce: u64, is_mainnet: bool) -> Result<Signature, VenueError> {
    let h = action_hash(action, nonce, None, None);
    wallet.sign_digest(&l1_digest(&h, is_mainnet))
}

// =============================================================================================
// Account
// =============================================================================================

/// The exact mainnet URL (`is_mainnet` is an exact string compare, venue-hl.md §3.1 / §12.3).
pub const HL_MAINNET_URL: &str = "https://api.hyperliquid.xyz";

/// `HLAccount` (venue_hl.py:53-66).
pub struct HlAccount {
    pub wallet: Wallet,
    /// `(account_address or wallet.address).lower()` — every `/info` `user` field.
    pub query_address: String,
    /// `api_url == "https://api.hyperliquid.xyz"` (EXACT string compare; anything else signs as testnet).
    pub is_mainnet: bool,
    pub nonces: NonceAllocator,
}

impl HlAccount {
    pub fn new(private_key: &str, account_address: Option<&str>, api_url: &str, nonces: NonceAllocator) -> Result<Self, VenueError> {
        let wallet = Wallet::from_hex(private_key)?;
        let query_address = match account_address {
            Some(a) if !a.is_empty() => a.to_lowercase(),
            _ => wallet.checksum_address().to_lowercase(),
        };
        // PY-QUIRK: venue-hl §12.3 — exact URL compare; a trailing slash signs testnet-style ("b").
        let is_mainnet = api_url == HL_MAINNET_URL;
        Ok(HlAccount { wallet, query_address, is_mainnet, nonces })
    }
    /// `signer=<checksum> account=<query_address>[ (agent mode)]`.
    pub fn describe(&self) -> String {
        let addr = self.wallet.checksum_address();
        let mut s = format!("signer={} account={}", addr, self.query_address);
        if addr.to_lowercase() != self.query_address {
            s.push_str(" (agent mode)");
        }
        s
    }
}

/// The 5-key `/exchange` request body (venue_hl.py:208-215): `action, nonce, signature, vaultAddress: null,
/// expiresAfter: null` (in that order).
pub fn exchange_body(action: &Action, nonce: u64, sig: &Signature) -> Value {
    let mut m = Map::new();
    m.insert("action".into(), action.to_json());
    m.insert("nonce".into(), json!(nonce));
    m.insert("signature".into(), sig.to_json());
    m.insert("vaultAddress".into(), Value::Null);
    m.insert("expiresAfter".into(), Value::Null);
    Value::Object(m)
}

// =============================================================================================
// Python json.dumps (aiohttp `json=` body)
// =============================================================================================

/// Python `json.dumps(v)` with the default separators `", "` / `": "` and `ensure_ascii=True`
/// (what aiohttp sends for `json=payload`). Floats use `repr`.
pub fn py_json_dumps(v: &Value) -> String {
    let mut out = String::with_capacity(256);
    dump_into(&mut out, v);
    out
}

fn dump_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn dump_into(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                out.push_str(&n.to_string());
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                if f.is_nan() {
                    out.push_str("NaN");
                } else if f.is_infinite() {
                    out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" });
                } else {
                    out.push_str(&crate::pyfmt::repr_f64(f));
                }
            }
        }
        Value::String(s) => dump_str(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_into(out, x);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_str(out, k);
                out.push_str(": ");
                dump_into(out, x);
            }
            out.push('}');
        }
    }
}
