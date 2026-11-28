//! [E] FFI to the Lighter Go signer shared library (lighter-python a38b640 `lighter/signers/*`).
//! THE ONLY FILE IN THE CRATE ALLOWED TO CONTAIN `unsafe`.
//!
//! Spec: venue-lighter.md §8 (library selection, types, exact C prototypes, argument values per call,
//! constants), §7.1 (CreateClient), §7.3 (CreateAuthToken), §7.4 (SignedTxResponse decoding), INDEX.md §4
//! hazard 3. Headers: `scratchpad/sdk/lighter/signers/lighter-signer-linux-amd64.h`.
//!
//! Files: box `lighter-signer-linux-amd64.so`; local tests `lighter-signer-darwin-arm64.dylib`.
//! Rules: structs are returned BY VALUE (`SignedTxResponse` is 40 bytes -> sret; `#[repr(C)]` handles it);
//! every non-null returned `char*` is Go-allocated and MUST be freed with the library's `Free`; an empty
//! `err` string counts as "no error". Loaded once per process. Calls are synchronous on the loop thread
//! (as in Python); `CheckClient` blocks on network I/O at startup.
//!
//! LIVE only: SHADOW mode never loads the library.
#![allow(unsafe_code)]

use std::os::raw::{c_char, c_int, c_longlong, c_void};
use std::path::Path;

/// `typedef struct { char* str; char* err; } StrOrErr;`
#[repr(C)]
pub struct StrOrErr {
    pub str_: *mut c_char,
    pub err: *mut c_char,
}

/// `typedef struct { uint8_t txType; char* txInfo; char* txHash; char* messageToSign; char* err; } SignedTxResponse;`
#[repr(C)]
pub struct SignedTxResponseRaw {
    pub tx_type: u8,
    pub tx_info: *mut c_char,
    pub tx_hash: *mut c_char,
    pub message_to_sign: *mut c_char,
    pub err: *mut c_char,
}

pub type CreateClientFn = unsafe extern "C" fn(*const c_char, *const c_char, c_int, c_int, c_longlong) -> *mut c_char;
pub type CheckClientFn = unsafe extern "C" fn(c_int, c_longlong) -> *mut c_char;
#[allow(clippy::type_complexity)]
pub type SignCreateOrderFn = unsafe extern "C" fn(
    c_int,      // market_index
    c_longlong, // client_order_index
    c_longlong, // base_amount
    c_int,      // price
    c_int,      // is_ask
    c_int,      // order_type
    c_int,      // time_in_force
    c_int,      // reduce_only
    c_int,      // trigger_price
    c_longlong, // order_expiry
    c_longlong, // integrator_account_index
    c_int,      // integrator_taker_fee
    c_int,      // integrator_maker_fee
    u8,         // self_trade_behavior_mode
    u8,         // self_trade_equality_mode
    u8,         // skip_nonce
    c_longlong, // nonce
    c_int,      // api_key_index
    c_longlong, // account_index
) -> SignedTxResponseRaw;
pub type SignUpdateLeverageFn = unsafe extern "C" fn(c_int, c_int, c_int, u8, c_longlong, c_int, c_longlong) -> SignedTxResponseRaw;
pub type SignUpdateMarginFn = unsafe extern "C" fn(c_int, c_longlong, c_int, u8, c_longlong, c_int, c_longlong) -> SignedTxResponseRaw;
pub type CreateAuthTokenFn = unsafe extern "C" fn(c_longlong, c_int, c_longlong) -> StrOrErr;
pub type FreeFn = unsafe extern "C" fn(*mut c_void);

/// SignerClient constants (sdk signer_client.py:256-314) that the venue uses.
pub mod consts {
    pub const ORDER_TYPE_LIMIT: i32 = 0;
    pub const ORDER_TYPE_MARKET: i32 = 1;
    pub const ORDER_TIME_IN_FORCE_IMMEDIATE_OR_CANCEL: i32 = 0;
    pub const NIL_TRIGGER_PRICE: i32 = 0;
    pub const DEFAULT_IOC_EXPIRY: i64 = 0;
    pub const CROSS_MARGIN_MODE: i32 = 0;
    pub const ISOLATED_MARGIN_MODE: i32 = 1;
    pub const ISOLATED_MARGIN_REMOVE_COLLATERAL: i32 = 0;
    pub const ISOLATED_MARGIN_ADD_COLLATERAL: i32 = 1;
    pub const DEFAULT_API_KEY_INDEX: i32 = 255;
    pub const SKIP_NONCE_OFF: u8 = 0;
}

/// A decoded, freed `SignedTxResponse` on success.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedTx {
    /// sent as `tx_type` (never hard-code)
    pub tx_type: u8,
    /// JSON string (`AccountIndex, OrderBookIndex, BaseAmount, Price, IsAsk, OrderType, ExpiredAt, Nonce, Sig`)
    pub tx_info: String,
    pub tx_hash: String,
}

/// Arguments of `SignCreateOrder` as the venue fills them (venue-lighter.md §8.3 table).
#[derive(Debug, Clone, PartialEq)]
pub struct CreateOrderArgs {
    pub market_index: i32,
    pub client_order_index: i64,
    pub base_amount: i64,
    /// C `int` (fits for the default setup)
    pub price: i32,
    pub is_ask: bool,
    pub order_type: i32,
    pub time_in_force: i32,
    pub reduce_only: bool,
    pub trigger_price: i32,
    pub order_expiry: i64,
    pub nonce: i64,
    pub api_key_index: i32,
    pub account_index: i64,
}

/// Platform file name of the Go signer inside `lighter/signers/` (sdk signer_client.py:63-87
/// `__get_shared_library`). `None` on an unsupported platform.
pub fn platform_lib_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("lighter-signer-darwin-arm64.dylib"),
        ("macos", "x86_64") => Some("lighter-signer-darwin-amd64.dylib"),
        ("linux", "x86_64") => Some("lighter-signer-linux-amd64.so"),
        ("linux", "aarch64") => Some("lighter-signer-linux-arm64.so"),
        ("windows", "x86_64") => Some("lighter-signer-windows-amd64.dll"),
        _ => None,
    }
}

/// Resolve the configured signer location (CLI `--lighter-signer`, `LighterOptions::signer_lib`):
/// a file is used as is; a DIRECTORY (the SDK's `signers/` folder) gets the platform file name appended,
/// exactly like the SDK picks it.
pub fn resolve_lib_path(configured: &Path) -> std::path::PathBuf {
    if configured.is_dir() {
        if let Some(name) = platform_lib_name() {
            return configured.join(name);
        }
    }
    configured.to_path_buf()
}

/// The loaded Go signer. Safe API; all `unsafe` stays inside this module.
pub struct GoSigner {
    _lib: libloading::Library,
    create_client: CreateClientFn,
    check_client: CheckClientFn,
    sign_create_order: SignCreateOrderFn,
    sign_update_leverage: SignUpdateLeverageFn,
    sign_update_margin: SignUpdateMarginFn,
    create_auth_token: CreateAuthTokenFn,
    free: FreeFn,
}

impl std::fmt::Debug for GoSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoSigner").finish_non_exhaustive()
    }
}

/// Resolve one exported symbol as a plain fn pointer (copied out of the `Symbol`; valid while the
/// `Library` it came from is alive, which `GoSigner` guarantees by owning it).
fn sym<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<T, String> {
    // SAFETY: the type `T` is the exact C prototype from lighter-signer-*.h for `name` (see the type
    // aliases above, checked against the header of SDK a38b640); the pointer is only used while `lib`
    // is alive (GoSigner owns both).
    unsafe {
        lib.get::<T>(name).map(|s| *s).map_err(|e| e.to_string())
    }
}

impl GoSigner {
    /// dlopen `path` and resolve the 7 symbols. A failure is what Python's `ctypes.CDLL` raises
    /// (`OSError`); the caller decides the exception class.
    pub fn load(path: &Path) -> Result<Self, String> {
        // SAFETY: loading the Go c-shared library runs its initialisers (the Go runtime start-up), which
        // is exactly what Python's ctypes.CDLL does with the same file.
        let lib = unsafe { libloading::Library::new(path) }.map_err(|e| e.to_string())?;
        Ok(GoSigner {
            create_client: sym::<CreateClientFn>(&lib, b"CreateClient\0")?,
            check_client: sym::<CheckClientFn>(&lib, b"CheckClient\0")?,
            sign_create_order: sym::<SignCreateOrderFn>(&lib, b"SignCreateOrder\0")?,
            sign_update_leverage: sym::<SignUpdateLeverageFn>(&lib, b"SignUpdateLeverage\0")?,
            sign_update_margin: sym::<SignUpdateMarginFn>(&lib, b"SignUpdateMargin\0")?,
            create_auth_token: sym::<CreateAuthTokenFn>(&lib, b"CreateAuthToken\0")?,
            free: sym::<FreeFn>(&lib, b"Free\0")?,
            _lib: lib,
        })
    }

    /// sdk `decode_and_free(ptr)`: NULL -> None; otherwise copy the C string (UTF-8; Python would raise
    /// `UnicodeDecodeError` on invalid bytes, Go only produces UTF-8) and free it with the library's `Free`.
    fn decode_and_free(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null, NUL-terminated string allocated by the Go side (C.CString) and
        // not yet freed; we copy it before handing it back to the library's own `Free`.
        let s = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        // SAFETY: freeing a Go-allocated pointer exactly once with the library's `Free`.
        unsafe { (self.free)(ptr as *mut c_void) };
        Some(s)
    }

    /// `SignerClient.__decode_tx_info` (signer_client.py:376-386): decode + free err, txInfo, txHash,
    /// messageToSign (in that order); a non-empty err is the error (`if err_str:`).
    fn decode_tx(&self, r: SignedTxResponseRaw) -> Result<SignedTx, String> {
        let err = self.decode_and_free(r.err);
        let tx_info = self.decode_and_free(r.tx_info);
        let tx_hash = self.decode_and_free(r.tx_hash);
        let _ = self.decode_and_free(r.message_to_sign);
        if let Some(e) = err {
            if !e.is_empty() {
                return Err(e);
            }
        }
        // A NULL txInfo without an error never happens with this library; it is mapped to "" so the
        // later `send_tx` check (`tx_info[0] != "{"`) rejects it.
        Ok(SignedTx { tx_type: r.tx_type, tx_info: tx_info.unwrap_or_default(), tx_hash: tx_hash.unwrap_or_default() })
    }

    /// `CreateClient(url, key_without_0x, chain_id, api_key_index, account_index)`; non-null err string -> Err
    /// (Python: `if err is not None: raise Exception(err)`, so even an empty string is an error).
    pub fn create_client(&self, url: &str, private_key_hex: &str, chain_id: i32, api_key_index: i32, account_index: i64) -> Result<(), String> {
        let c_url = std::ffi::CString::new(url).map_err(|e| e.to_string())?;
        let c_key = std::ffi::CString::new(private_key_hex).map_err(|e| e.to_string())?;
        // SAFETY: both strings are valid NUL-terminated buffers that outlive the call (the Go side copies
        // them); argument types follow the header prototype.
        let p = unsafe {
            (self.create_client)(c_url.as_ptr(), c_key.as_ptr(), chain_id as c_int, api_key_index as c_int, account_index as c_longlong)
        };
        match self.decode_and_free(p) {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// `CheckClient(api_key_index, account_index)`: NULL on success. BLOCKING (network I/O inside Go).
    pub fn check_client(&self, api_key_index: i32, account_index: i64) -> Result<(), String> {
        // SAFETY: plain integer arguments per the header prototype; the result is freed by decode_and_free.
        let p = unsafe { (self.check_client)(api_key_index as c_int, account_index as c_longlong) };
        match self.decode_and_free(p) {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// `SignCreateOrder` with the SDK defaults for the integrator / self-trade fields (all 0) and
    /// `skip_nonce = 0` (sdk signer_client.py:480-518, venue-lighter.md §8.3 table).
    pub fn sign_create_order(&self, a: &CreateOrderArgs) -> Result<SignedTx, String> {
        // SAFETY: integer arguments in the exact order and C types of the header prototype; the returned
        // struct (by value, sret) owns Go strings that decode_tx frees.
        let r = unsafe {
            (self.sign_create_order)(
                a.market_index as c_int,
                a.client_order_index as c_longlong,
                a.base_amount as c_longlong,
                a.price as c_int,
                a.is_ask as c_int,
                a.order_type as c_int,
                a.time_in_force as c_int,
                a.reduce_only as c_int,
                a.trigger_price as c_int,
                a.order_expiry as c_longlong,
                0, // integrator_account_index
                0, // integrator_taker_fee
                0, // integrator_maker_fee
                0, // self_trade_behavior_mode (EXPIRE_MAKER)
                0, // self_trade_equality_mode (ACCOUNT_INDEX)
                consts::SKIP_NONCE_OFF,
                a.nonce as c_longlong,
                a.api_key_index as c_int,
                a.account_index as c_longlong,
            )
        };
        self.decode_tx(r)
    }

    /// `SignUpdateLeverage(market, imf=int(10000/lev), margin_mode, skip_nonce=0, nonce, key, account)`.
    pub fn sign_update_leverage(&self, market_index: i32, initial_margin_fraction: i32, margin_mode: i32, nonce: i64, api_key_index: i32, account_index: i64) -> Result<SignedTx, String> {
        // SAFETY: integer arguments per the header prototype; decode_tx frees the returned strings.
        let r = unsafe {
            (self.sign_update_leverage)(
                market_index as c_int,
                initial_margin_fraction as c_int,
                margin_mode as c_int,
                consts::SKIP_NONCE_OFF,
                nonce as c_longlong,
                api_key_index as c_int,
                account_index as c_longlong,
            )
        };
        self.decode_tx(r)
    }

    /// `SignUpdateMargin(market, usdc_amount=int(usd*1e6) [TRUNCATED], direction, 0, nonce, key, account)`.
    pub fn sign_update_margin(&self, market_index: i32, usdc_amount: i64, direction: i32, nonce: i64, api_key_index: i32, account_index: i64) -> Result<SignedTx, String> {
        // SAFETY: integer arguments per the header prototype; decode_tx frees the returned strings.
        let r = unsafe {
            (self.sign_update_margin)(
                market_index as c_int,
                usdc_amount as c_longlong,
                direction as c_int,
                consts::SKIP_NONCE_OFF,
                nonce as c_longlong,
                api_key_index as c_int,
                account_index as c_longlong,
            )
        };
        self.decode_tx(r)
    }

    /// `CreateAuthToken(deadline_abs_unix, api_key_index, account_index)` (venue passes its key index
    /// explicitly; default 255 would be rejected). No network I/O. Python returns `(auth, error)` and the
    /// account feed raises when `error is not None` (so a non-NULL err, even empty, is an error here).
    pub fn create_auth_token(&self, deadline: i64, api_key_index: i32, account_index: i64) -> Result<String, String> {
        // SAFETY: integer arguments per the header prototype; the returned struct's strings are freed by
        // decode_and_free (str first, then err, like the SDK).
        let r = unsafe { (self.create_auth_token)(deadline as c_longlong, api_key_index as c_int, account_index as c_longlong) };
        let auth = self.decode_and_free(r.str_);
        let err = self.decode_and_free(r.err);
        match err {
            Some(e) => Err(e),
            // PY-QUIRK: venue-lighter.md §7.3 — a NULL token without an error would be sent as JSON null by
            // Python; it never happens with this library, Rust sends "".
            None => Ok(auth.unwrap_or_default()),
        }
    }
}
