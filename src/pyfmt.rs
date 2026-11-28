//! [A] Python-exact numerics and text formatting.
//!
//! Spec: INDEX.md §4 hazards 5 + 13; book-quote.md §0.4-0.5, §2.1; venue-hl.md §4, §5.3; venue-lighter.md §4.8,
//! §4.12 step 2; engine-2.md §10; risk-io.md §0 (conventions table); engine-3.md §20 (porting checklist).
//!
//! Every function here reproduces one CPython construct bit-for-bit. State elsewhere stays `f64`
//! (never switch engine state to decimals). Golden vectors come from a real CPython run and live in
//! `tests/a_numerics.rs`.
//!
//! Implementation note: all fixed/exponent formatting and `round(x, n)` go through one exact-decimal
//! expansion of the binary value ([`exact_decimal`], a tiny base-1e9 bignum), followed by an explicit
//! round-half-even at the requested digit. That is what CPython's `_Py_dg_dtoa` modes 2/3 compute, so no
//! behaviour depends on the Rust formatter's tie handling. `repr` uses Rust's shortest round-trip digits
//! (`{:e}`), which equal dtoa mode 0 (shortest, closest), laid out with CPython's `repr` rules.

use std::fmt;

// ---------------------------------------------------------------------------------------------
// Exact decimal expansion (internal)
// ---------------------------------------------------------------------------------------------

/// Base-1e9 little-endian unsigned bignum, just enough for exact float expansion.
struct Big(Vec<u32>);

const LIMB: u64 = 1_000_000_000;

impl Big {
    fn from_u64(mut v: u64) -> Big {
        let mut limbs = Vec::new();
        if v == 0 {
            limbs.push(0);
        }
        while v > 0 {
            limbs.push((v % LIMB) as u32);
            v /= LIMB;
        }
        Big(limbs)
    }
    fn mul_small(&mut self, m: u32) {
        let mut carry: u64 = 0;
        for l in self.0.iter_mut() {
            let v = (*l as u64) * (m as u64) + carry;
            *l = (v % LIMB) as u32;
            carry = v / LIMB;
        }
        while carry > 0 {
            self.0.push((carry % LIMB) as u32);
            carry /= LIMB;
        }
    }
    fn mul_pow2(&mut self, mut n: u32) {
        while n >= 31 {
            self.mul_small(1 << 31);
            n -= 31;
        }
        if n > 0 {
            self.mul_small(1 << n);
        }
    }
    fn mul_pow5(&mut self, mut n: u32) {
        const P13: u32 = 1_220_703_125; // 5^13
        while n >= 13 {
            self.mul_small(P13);
            n -= 13;
        }
        if n > 0 {
            self.mul_small(5u32.pow(n));
        }
    }
    /// Decimal digits (values 0..=9), most significant first, no leading zeros (zero -> [0]).
    fn digits(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() * 9);
        let mut first = true;
        for l in self.0.iter().rev() {
            let s = if first { l.to_string() } else { format!("{:09}", l) };
            if first && *l == 0 && self.0.len() > 1 {
                // leading zero limb cannot happen (we never create one), but stay safe
                continue;
            }
            first = false;
            out.extend(s.bytes().map(|b| b - b'0'));
        }
        if out.is_empty() {
            out.push(0);
        }
        out
    }
}

/// Exact decimal value of `|x|` (finite): `digits * 10^k`, digits without leading zeros and without
/// trailing zeros (zero -> `([0], 0)`).
fn exact_decimal(x: f64) -> (Vec<u8>, i32) {
    let x = x.abs();
    if x == 0.0 {
        return (vec![0], 0);
    }
    let bits = x.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mut m, mut e) = if exp_bits == 0 { (frac, -1074) } else { (frac | (1u64 << 52), exp_bits - 1075) };
    let tz = m.trailing_zeros();
    m >>= tz;
    e += tz as i32;
    let mut big = Big::from_u64(m);
    let mut k = 0i32;
    if e >= 0 {
        big.mul_pow2(e as u32);
    } else {
        big.mul_pow5((-e) as u32);
        k = e;
    }
    let mut d = big.digits();
    while d.len() > 1 && *d.last().unwrap_or(&1) == 0 {
        d.pop();
        k += 1;
    }
    (d, k)
}

/// Round `digits * 10^k` to a multiple of `10^pos`, ties to even. Returns digits with value
/// `digits * 10^pos` (no leading zeros, may be `[0]`). If `k >= pos` the digits are zero-padded.
fn round_to_pos(digits: &[u8], k: i32, pos: i32) -> Vec<u8> {
    if k >= pos {
        let mut d = digits.to_vec();
        if !(d.len() == 1 && d[0] == 0) {
            d.extend(std::iter::repeat_n(0u8, (k - pos) as usize));
        }
        return d;
    }
    let drop = (pos - k) as usize;
    let n = digits.len();
    let (mut kept, first_dropped, rest_nonzero) = if drop > n {
        // every digit is below half of the last kept unit -> rounds to 0
        (Vec::new(), 0u8, digits.iter().any(|&d| d != 0))
    } else {
        let kept = digits[..n - drop].to_vec();
        let fd = digits[n - drop];
        let rest = digits[n - drop + 1..].iter().any(|&d| d != 0);
        (kept, fd, rest)
    };
    let last_odd = kept.last().map(|d| d % 2 == 1).unwrap_or(false);
    let up = first_dropped > 5 || (first_dropped == 5 && (rest_nonzero || last_odd));
    if up {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, 1);
                break;
            }
            i -= 1;
            if kept[i] == 9 {
                kept[i] = 0;
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    // strip leading zeros
    let nz = kept.iter().position(|&d| d != 0);
    match nz {
        None => vec![0],
        Some(p) => kept[p..].to_vec(),
    }
}

fn digits_str(d: &[u8]) -> String {
    d.iter().map(|&b| (b'0' + b) as char).collect()
}

/// Fixed notation of |x| with `prec` decimals (no sign), exact + ties-to-even. `alt` (`#` flag) keeps
/// the point when `prec == 0` (`'%#.0f' % 3.0 == '3.'`).
fn fixed_abs(x: f64, prec: usize, alt: bool) -> String {
    let (d, k) = exact_decimal(x);
    let r = round_to_pos(&d, k, -(prec as i32));
    let mut s = digits_str(&r);
    if prec == 0 {
        if alt {
            s.push('.');
        }
        return s;
    }
    if s.len() <= prec {
        let pad = prec + 1 - s.len();
        s = "0".repeat(pad) + &s;
    }
    let (ip, fp) = s.split_at(s.len() - prec);
    format!("{}.{}", ip, fp)
}

/// |x| rounded to `p >= 1` significant digits: (digits of len p, decimal exponent of the first digit).
fn sig_digits(x: f64, p: usize) -> (Vec<u8>, i32) {
    let (d, k) = exact_decimal(x);
    if d.len() == 1 && d[0] == 0 {
        return (vec![0; p], 0);
    }
    let mut x10 = k + d.len() as i32 - 1;
    let pos = x10 - (p as i32 - 1);
    let mut r = round_to_pos(&d, k, pos);
    if r.len() > p {
        // carry added a digit: 9.99 -> 10.0
        x10 += 1;
        r.truncate(p);
    }
    while r.len() < p {
        r.push(0);
    }
    (r, x10)
}

fn exp_suffix(x10: i32) -> String {
    if x10 < 0 {
        format!("e-{:02}", -x10)
    } else {
        format!("e+{:02}", x10)
    }
}

/// `%.{prec}e` body of |x| (no sign). `alt` = `#` flag (keep the point when prec == 0).
fn exp_abs(x: f64, prec: usize, alt: bool) -> String {
    let (d, x10) = sig_digits(x, prec + 1);
    let mut s = String::new();
    s.push((b'0' + d[0]) as char);
    if prec > 0 || alt {
        s.push('.');
    }
    s.push_str(&digits_str(&d[1..]));
    s + &exp_suffix(x10)
}

/// `%.{prec}g` body of |x| (no sign). `alt` = `#` flag (keep trailing zeros).
fn g_abs(x: f64, prec: usize, alt: bool) -> String {
    let p = if prec == 0 { 1 } else { prec };
    let (d, x10) = sig_digits(x, p);
    let mut s;
    if x10 >= -4 && x10 < p as i32 {
        // fixed with p-1-x10 decimals, built from the already-rounded digits
        if x10 >= 0 {
            let ilen = (x10 + 1) as usize;
            s = digits_str(&d[..ilen]);
            if ilen < p || alt {
                s.push('.');
                s.push_str(&digits_str(&d[ilen..]));
            }
        } else {
            s = String::from("0.");
            s.push_str(&"0".repeat((-x10 - 1) as usize));
            s.push_str(&digits_str(&d));
        }
        if !alt && s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
    } else {
        let mut mant = String::new();
        mant.push((b'0' + d[0]) as char);
        if p > 1 || alt {
            mant.push('.');
            mant.push_str(&digits_str(&d[1..]));
        }
        if !alt && mant.contains('.') {
            while mant.ends_with('0') {
                mant.pop();
            }
            if mant.ends_with('.') {
                mant.pop();
            }
        }
        s = mant + &exp_suffix(x10);
    }
    s
}

fn nonfinite(x: f64) -> Option<&'static str> {
    if x.is_nan() {
        Some("nan")
    } else if x.is_infinite() {
        Some("inf")
    } else {
        None
    }
}

/// Generic C-printf float conversion as CPython's `%`-operator / `format()` produce it (no width).
/// `conv` is one of `f F e E g G`. `plus` = `+` flag, `space` = ` ` flag, `alt` = `#` flag.
/// Negative zero keeps its sign (`-0.000`, `-0`). Python prints NaN without a sign unless `+`/` `.
pub fn fmt_float(x: f64, conv: char, prec: usize, plus: bool, space: bool, alt: bool) -> String {
    let upper = conv.is_ascii_uppercase();
    let body = if let Some(nf) = nonfinite(x) {
        nf.to_string()
    } else {
        match conv.to_ascii_lowercase() {
            'f' => fixed_abs(x, prec, alt),
            'e' => exp_abs(x, prec, alt),
            _ => g_abs(x, prec, alt),
        }
    };
    let body = if upper { body.to_ascii_uppercase() } else { body };
    // CPython: the sign of NaN is never printed by repr/format ("nan"), the sign bit of -0.0 is.
    let neg = x.is_sign_negative() && !x.is_nan();
    let sign = if neg {
        "-"
    } else if plus {
        "+"
    } else if space {
        " "
    } else {
        ""
    };
    format!("{}{}", sign, body)
}

// ---------------------------------------------------------------------------------------------
// Rounding
// ---------------------------------------------------------------------------------------------

/// Python `round(x)` for a float, returned as `f64` (ties-to-even on the exact binary value).
/// Equivalent to `f64::round_ties_even`.
pub fn round_half_even(x: f64) -> f64 {
    x.round_ties_even()
}

/// Python `int(round(x))` (ties-to-even). Used by Lighter `base_amount` / `price` (venue_lighter.py:364-365),
/// telemetry `e_ms` (engine.py:1392), HL `ntli` (venue_hl.py:584).
/// NaN / inf raise in Python; here they saturate (`as i64`) — callers never pass them.
pub fn py_round_int(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Python `round(x, ndigits)` on a float: correctly rounded to `ndigits` decimals, ties-to-even on the
/// exact binary value, result = nearest double to that decimal (CPython `float_round`, dtoa mode 3).
/// Implemented with an exact decimal expansion (works for negative `ndigits` too).
/// Used by: `floor_step` (book.py:154), `px_round` (venue_hl.py:190, venue_lighter.py:324), HL `sz`
/// (venue_hl.py:203), midline median (engine.py:2112), top-up `need` (engine.py:2268).
pub fn py_round(x: f64, ndigits: i32) -> f64 {
    // CPython float_round: NDIGITS_MAX = (DBL_MANT_DIG - DBL_MIN_EXP) * 0.30103 = 323,
    // NDIGITS_MIN = -(DBL_MAX_EXP + 1) * 0.30103 = -308.
    if !x.is_finite() || ndigits > 323 {
        return x;
    }
    if ndigits < -308 {
        return 0.0 * x;
    }
    if x == 0.0 {
        return x;
    }
    let (d, k) = exact_decimal(x);
    let r = round_to_pos(&d, k, -ndigits);
    let s = format!("{}{}e{}", if x < 0.0 { "-" } else { "" }, digits_str(&r), -ndigits);
    // Correctly rounded parse; "-0e-2" parses to -0.0 like CPython's result.
    s.parse::<f64>().unwrap_or(x)
}

/// Python 3.12 `sum(floats)` (start = int 0) — NOT a naive left fold. CPython 3.12 (gh-100425,
/// `builtin_sum_impl`) adds floats with Neumaier compensated summation: the first item is `0 + x`
/// (so `-0.0` becomes `0.0`), then per item `t = f + x; c += (f - t) + x` if `|f| >= |x|` else
/// `(x - t) + f`; `f = t`; at the end `f + c` when `c != 0` and finite. Examples (CPython 3.12):
/// `sum([0.1, 0.2, 0.3]) == 0.6` (naive: 0.6000000000000001), `sum([1e16, 1.0, -1e16]) == 1.0` (naive 0.0).
/// An empty iterable returns int 0 in Python (here 0.0; callers that print it must use `"0"`).
/// Used by every `sum(<float generator>)` of the engine: `_lots_total`, `_lots_allowed`, the lots load
/// check, `others_claims`, HL spot `eq` / `hold`.
pub fn py_sum<I: IntoIterator<Item = f64>>(items: I) -> f64 {
    let mut it = items.into_iter();
    let Some(first) = it.next() else { return 0.0 };
    // int 0 + float x  ->  0.0 + x
    let mut f = 0.0 + first;
    let mut c = 0.0_f64;
    for x in it {
        let t = f + x;
        if f.abs() >= x.abs() {
            c += (f - t) + x;
        } else {
            c += (x - t) + f;
        }
        f = t;
    }
    if c != 0.0 && c.is_finite() {
        f += c;
    }
    f
}

/// Python `10 ** -n` for int n >= 0 (correctly rounded double of 10^-n, which is what C `pow(10.0, -n)`
/// returns on glibc and macOS libm). Built by parsing `1e-n` (correctly rounded), never `powi`.
/// engine.py:272, 436, 1369; venue_hl.py:133. Negative n returns `pow10(-n)`.
pub fn pow10_neg(n: i32) -> f64 {
    if n < 0 {
        return pow10(-n);
    }
    format!("1e-{}", n).parse::<f64>().unwrap_or(0.0)
}

/// Python `10.0 ** n` / `10 ** n` for small non-negative int n (exact for n <= 22). venue_hl.py:188,
/// venue_lighter.py:322, 364-365. Negative n returns `pow10_neg(-n)`.
pub fn pow10(n: i32) -> f64 {
    if n < 0 {
        return pow10_neg(-n);
    }
    format!("1e{}", n).parse::<f64>().unwrap_or(f64::INFINITY)
}

/// `book.floor_step` (book.py:153-154): `round(math.floor(x / step + 1e-9) * step, 12)`.
/// The `+1e-9` is in units of steps. Keep the exact operation order. `step == 0` is a programming error.
/// (`math.floor` returns a Python int; `int * float` converts it exactly for |n| < 2^53.)
pub fn floor_step(x: f64, step: f64) -> f64 {
    debug_assert!(step != 0.0, "floor_step with step == 0");
    py_round((x / step + 1e-9).floor() * step, 12)
}

/// Shared grid rounding of both venues' `px_round` once the decimals are known
/// (venue_hl.py:187-190, venue_lighter.py:321-324):
/// `f = 10**dec; v = ceil(px*f - 1e-9)/f if round_up else floor(px*f + 1e-9)/f; return round(v, 8)`.
/// The epsilon is absolute in tick units. (Lighter divides int by int, HL int by float: identical
/// correctly rounded quotients while the scaled price is < 2^53.)
pub fn px_round_grid(px: f64, dec: i32, round_up: bool) -> f64 {
    let f = pow10(dec);
    // `math.ceil`/`math.floor` return a Python int: a ceil of a value in (-1, 0) is int 0, not -0.0
    // (`+ 0.0` drops the sign of a zero, like the int -> float conversion of the division).
    let v = if round_up { ((px * f - 1e-9).ceil() + 0.0) / f } else { ((px * f + 1e-9).floor() + 0.0) / f };
    py_round(v, 8)
}

/// HL perp price decimals for `px` (venue_hl.py:182-186): `max(0, min(max(0, 6 - sz_dec), 4 - floor(log10(px))))`.
/// Caller handles `px <= 0` (returns px unchanged). `f64::log10` is the platform libm `log10`, the same
/// function CPython's `math.log10` calls.
pub fn hl_price_decimals(px: f64, size_decimals: u32) -> i32 {
    let max_dec = 0.max(6 - size_decimals as i32);
    let sig_dec = 4 - px.log10().floor() as i32;
    0.max(max_dec.min(sig_dec))
}

/// Python `math.log10(x)` for x > 0 (libm). Python raises ValueError for x <= 0; this returns NaN/-inf.
pub fn py_log10(x: f64) -> f64 {
    x.log10()
}

// ---------------------------------------------------------------------------------------------
// Float -> text
// ---------------------------------------------------------------------------------------------

/// Shortest round-trip digits of |x| (finite, non-zero): (digits, exponent of the first digit).
fn shortest_digits(x: f64) -> (Vec<u8>, i32) {
    // Rust `{:e}` without precision = shortest round-trip, closest (Grisu with Dragon fallback),
    // the same digits as CPython's dtoa mode 0.
    let s = format!("{:e}", x.abs());
    let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
    let x10: i32 = exp.parse().unwrap_or(0);
    let digits: Vec<u8> = mant.bytes().filter(|b| b.is_ascii_digit()).map(|b| b - b'0').collect();
    // Tie fix: when two n-digit strings round-trip and are EQUALLY close to the exact value, dtoa
    // (CPython) takes the half-even one and Rust's Grisu/Dragon takes the upper one
    // (166.212432861328125 -> Python "...812", Rust "...813"). Re-round the exact value half-even to
    // the same length and use it if it round-trips. Such ties need >= 16 digits, so shorter results
    // skip the (bignum) check.
    let n = digits.len();
    if n >= 15 {
        let (mut r, rx10) = sig_digits(x, n);
        while r.len() > 1 && r.last() == Some(&0) {
            r.pop();
        }
        if (r.as_slice(), rx10) != (digits.as_slice(), x10) {
            let cand = format!("{}e{}", digits_str(&r), rx10 - r.len() as i32 + 1);
            if cand.parse::<f64>().ok() == Some(x.abs()) {
                return (r, rx10);
            }
        }
    }
    (digits, x10)
}

/// Python `repr(float)` == `str(float)`: shortest round-trip digits; fixed notation when
/// `-4 <= exp10 < 16` with a trailing `.0` for integral values; otherwise `d.ddde-05` / `1e+16`
/// (sign + at least 2 exponent digits); `inf`, `-inf`, `nan`; `-0.0` stays `-0.0`.
/// Used by csv.writer / json.dump floats, `@%s`, f-string `{x}`, the `[status]` book prices.
pub fn repr_f64(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let sign = if x.is_sign_negative() { "-" } else { "" };
    if x == 0.0 {
        return format!("{}0.0", sign);
    }
    let (d, x10) = shortest_digits(x);
    let n = d.len() as i32;
    let body = if (-4..16).contains(&x10) {
        if x10 < 0 {
            format!("0.{}{}", "0".repeat((-x10 - 1) as usize), digits_str(&d))
        } else if n <= x10 + 1 {
            format!("{}{}.0", digits_str(&d), "0".repeat((x10 + 1 - n) as usize))
        } else {
            let ilen = (x10 + 1) as usize;
            format!("{}.{}", digits_str(&d[..ilen]), digits_str(&d[ilen..]))
        }
    } else {
        let mant = if n == 1 { digits_str(&d) } else { format!("{}.{}", d[0], digits_str(&d[1..])) };
        mant + &exp_suffix(x10)
    };
    format!("{}{}", sign, body)
}

/// C printf `%.{prec}f` (Python `%`, f-string `:.Nf`): exact binary value, ties-to-even, `-0.000` kept.
pub fn fmt_f(x: f64, prec: usize) -> String {
    fmt_float(x, 'f', prec, false, false, false)
}

/// C printf `%.{prec}e` (Python `%`): `1.235e+06`, `-0.000e+00`.
pub fn fmt_e(x: f64, prec: usize) -> String {
    fmt_float(x, 'e', prec, false, false, false)
}

/// C printf `%.{prec}g`: `prec` significant digits (0 means 1), trailing zeros and `.` stripped,
/// exponent form when exp < -4 or exp >= prec (`1e-05`, `1.23457e+06`), `-0.0` -> `-0`.
pub fn fmt_g(x: f64, prec: usize) -> String {
    fmt_float(x, 'g', prec, false, false, false)
}

/// `%+.{prec}g` (`+` for >= 0 including `+0`).
pub fn fmt_plus_g(x: f64, prec: usize) -> String {
    fmt_float(x, 'g', prec, true, false, false)
}

/// `%+.{prec}f`.
pub fn fmt_plus_f(x: f64, prec: usize) -> String {
    fmt_float(x, 'f', prec, true, false, false)
}

/// Python `f"{x:.{prec}%}"`: `x*100` in `%.Nf` then `%`; `inf%`, `nan%`. risk-io.md §0 `pct`.
pub fn fmt_pct(x: f64, prec: usize) -> String {
    format!("{}%", fmt_f(x * 100.0, prec))
}

/// CPython `str.isprintable()` approximation for one char (no Unicode database in std): control chars,
/// separators other than ASCII space, format chars, private use and noncharacters are non-printable.
fn py_printable(c: char) -> bool {
    let u = c as u32;
    if c == ' ' {
        return true;
    }
    if u < 0x20 || (0x7f..=0xa0).contains(&u) || u == 0xad {
        return false;
    }
    !matches!(u,
        0x0600..=0x0605 | 0x061c | 0x06dd | 0x070f | 0x08e2 | 0x180e | 0x1680
        | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064 | 0x2066..=0x206f
        | 0x3000 | 0xd800..=0xf8ff | 0xfeff | 0xfff9..=0xfffb | 0xfffe | 0xffff
        | 0x110bd | 0x110cd | 0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a
        | 0xe0001 | 0xe0020..=0xe007f | 0xf0000..=0x10ffff)
}

/// Python `repr(str)` (single quotes unless the text contains `'` and no `"`; escapes like CPython).
pub fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if py_printable(c) => out.push(c),
            c => {
                let u = c as u32;
                if u <= 0xff {
                    out.push_str(&format!("\\x{:02x}", u));
                } else if u <= 0xffff {
                    out.push_str(&format!("\\u{:04x}", u));
                } else {
                    out.push_str(&format!("\\U{:08x}", u));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Whitespace that Python `float(str)` / `int(str)` skip around the number. NOT the `str.strip()` set:
/// CPython maps only NON-ASCII Unicode spaces to ' ' (`_PyUnicode_TransformDecimalAndSpaceToASCII`) and
/// then skips C `isspace` (` \t\n\v\f\r`), so the ASCII separators 0x1c-0x1f are an error
/// (`float('\x1c1.5')` raises ValueError although `'\x1c'.isspace()` is True).
fn py_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r') || (!c.is_ascii() && c.is_whitespace())
}

/// First code point (digit value 0) of every Unicode decimal-digit run (general category Nd, which is
/// exactly the set with a `decimal` property). Each run is 10 contiguous code points 0..9 (a Unicode
/// stability guarantee). Generated from CPython 3.12 `unicodedata` (Unicode 15.0.0, the box's Python):
/// `[c for c in range(0x80, 0x110000) if unicodedata.decimal(chr(c), None) == 0]`.
const ND_ZEROS: [u32; 67] = [
    0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66, 0xDE6, 0xE50, 0xED0,
    0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50,
    0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0,
    0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50,
    0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6,
    0x1E140, 0x1E2F0, 0x1E4F0, 0x1E950, 0x1FBF0,
];

/// Digit value of a NON-ASCII Unicode decimal digit (`unicodedata.decimal`), else `None`.
fn unicode_decimal(c: char) -> Option<u32> {
    let u = c as u32;
    if u < 0x80 {
        return None;
    }
    let i = ND_ZEROS.partition_point(|&z| z <= u);
    if i == 0 {
        return None;
    }
    let z = ND_ZEROS[i - 1];
    (u - z < 10).then_some(u - z)
}

/// CPython `_PyUnicode_TransformDecimalAndSpaceToASCII` (the first step of `float(str)` / `int(str)`):
/// every non-ASCII decimal digit becomes its ASCII digit (`float('١٢') == 12.0`). Non-ASCII spaces are
/// left in place ([`py_space`] already treats them as ' '); any other non-ASCII char stays and makes the
/// later validation fail, as CPython's `'?'` substitution does.
fn py_decimal_to_ascii(s: &str) -> std::borrow::Cow<'_, str> {
    if s.is_ascii() {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(
        s.chars()
            .map(|c| match unicode_decimal(c) {
                Some(d) => char::from(b'0' + d as u8),
                None => c,
            })
            .collect(),
    )
}

/// Validate a PEP 515 digit run (`1_000`): non-empty ASCII digits, single `_` only between digits.
fn digit_run_ok(s: &str) -> bool {
    if s.is_empty() || s.starts_with('_') || s.ends_with('_') || s.contains("__") {
        return false;
    }
    s.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

/// Python `int(s)` for a str: surrounding whitespace, sign and `_` separators accepted; anything else
/// (including `"12.0"`) is `None` (Python raises ValueError). Values outside i64 are `None` too
/// (Python would return a big int; never reached by the engine).
pub fn py_int_parse(s: &str) -> Option<i64> {
    let s = py_decimal_to_ascii(s);
    let t = s.trim_matches(py_space);
    let (neg, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if !digit_run_ok(body) {
        return None;
    }
    let clean: String = body.chars().filter(|&c| c != '_').collect();
    let v: i128 = clean.parse().ok()?;
    let v = if neg { -v } else { v };
    i64::try_from(v).ok()
}

/// Python `float(s)` for a str: whitespace, `_` separators, `inf`/`nan`/`infinity` (any case), exponent
/// without a dot. `None` where Python raises ValueError.
pub fn py_float_parse(s: &str) -> Option<f64> {
    let s = py_decimal_to_ascii(s);
    let t = s.trim_matches(py_space);
    let (neg, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let low = body.to_ascii_lowercase();
    let special = match low.as_str() {
        "inf" | "infinity" => Some(f64::INFINITY),
        "nan" => Some(f64::NAN),
        _ => None,
    };
    if let Some(v) = special {
        return Some(if neg { -v } else { v });
    }
    // mantissa [eE exponent]
    let (mant, exp) = match low.find('e') {
        Some(i) => (&low[..i], Some(&low[i + 1..])),
        None => (low.as_str(), None),
    };
    let (ip, fp) = match mant.find('.') {
        Some(i) => (&mant[..i], Some(&mant[i + 1..])),
        None => (mant, None),
    };
    let ip_ok = ip.is_empty() || digit_run_ok(ip);
    let fp_ok = match fp {
        None => true,
        Some(f) => f.is_empty() || digit_run_ok(f),
    };
    let has_digits = !ip.is_empty() || fp.map(|f| !f.is_empty()).unwrap_or(false);
    if !ip_ok || !fp_ok || !has_digits {
        return None;
    }
    if let Some(e) = exp {
        let eb = e.strip_prefix(['+', '-']).unwrap_or(e);
        if !digit_run_ok(eb) {
            return None;
        }
    }
    let clean: String = low.chars().filter(|&c| c != '_').collect();
    let v: f64 = clean.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Python truthiness of an optional float used in `x or fallback` chains: `None` and `0.0` (and `-0.0`)
/// are falsy. Returns `Some(x)` only when truthy. (engine-3.md §20 "Truthiness".)
pub fn truthy(x: Option<f64>) -> Option<f64> {
    match x {
        Some(v) if v != 0.0 => Some(v), // NaN is truthy in Python as well (NaN != 0.0)
        _ => None,
    }
}

/// `x or fallback` for optional floats (see [`truthy`]).
pub fn or_f(x: Option<f64>, fallback: f64) -> f64 {
    truthy(x).unwrap_or(fallback)
}

// ---------------------------------------------------------------------------------------------
// Python `%` formatting (logging format strings are copied VERBATIM from the Python source)
// ---------------------------------------------------------------------------------------------

/// One argument of a Python `%`-format call. Conversions follow CPython:
/// `%s`: Str as-is, F -> [`repr_f64`], I -> decimal, B -> `True`/`False`, None -> `None`, Repr -> as-is.
/// `%r`: Str -> [`repr_str`], others like `%s` (Repr already holds the repr text, e.g. an exception repr).
/// `%d`/`%i`: F -> `int(x)` (truncation toward zero), I as-is, B -> 1/0.
/// `%f %e %g` with flags `+ - 0 space`, width, `.prec`; `%%` literal.
#[derive(Debug, Clone, PartialEq)]
pub enum PyArg {
    Str(String),
    F(f64),
    I(i64),
    B(bool),
    None,
    /// Pre-rendered `repr()` text (exceptions, dicts). Printed verbatim by both `%s` and `%r`.
    Repr(String),
}

impl From<f64> for PyArg {
    fn from(v: f64) -> Self {
        PyArg::F(v)
    }
}
impl From<i64> for PyArg {
    fn from(v: i64) -> Self {
        PyArg::I(v)
    }
}
impl From<i32> for PyArg {
    fn from(v: i32) -> Self {
        PyArg::I(v as i64)
    }
}
impl From<u32> for PyArg {
    fn from(v: u32) -> Self {
        PyArg::I(v as i64)
    }
}
impl From<u64> for PyArg {
    fn from(v: u64) -> Self {
        PyArg::I(v as i64)
    }
}
impl From<usize> for PyArg {
    fn from(v: usize) -> Self {
        PyArg::I(v as i64)
    }
}
impl From<bool> for PyArg {
    fn from(v: bool) -> Self {
        PyArg::B(v)
    }
}
impl From<&str> for PyArg {
    fn from(v: &str) -> Self {
        PyArg::Str(v.to_string())
    }
}
impl From<String> for PyArg {
    fn from(v: String) -> Self {
        PyArg::Str(v)
    }
}
impl From<&String> for PyArg {
    fn from(v: &String) -> Self {
        PyArg::Str(v.clone())
    }
}
impl From<Option<f64>> for PyArg {
    fn from(v: Option<f64>) -> Self {
        v.map_or(PyArg::None, PyArg::F)
    }
}
impl From<Option<&str>> for PyArg {
    fn from(v: Option<&str>) -> Self {
        v.map_or(PyArg::None, |s| PyArg::Str(s.to_string()))
    }
}
impl From<Option<String>> for PyArg {
    fn from(v: Option<String>) -> Self {
        v.map_or(PyArg::None, PyArg::Str)
    }
}
impl From<Option<i64>> for PyArg {
    fn from(v: Option<i64>) -> Self {
        v.map_or(PyArg::None, PyArg::I)
    }
}

impl PyArg {
    /// Python `str(obj)`.
    pub fn py_str(&self) -> String {
        match self {
            PyArg::Str(s) | PyArg::Repr(s) => s.clone(),
            PyArg::F(x) => repr_f64(*x),
            PyArg::I(i) => i.to_string(),
            PyArg::B(b) => if *b { "True" } else { "False" }.to_string(),
            PyArg::None => "None".to_string(),
        }
    }
    /// Python `repr(obj)`.
    pub fn py_repr(&self) -> String {
        match self {
            PyArg::Str(s) => repr_str(s),
            other => other.py_str(),
        }
    }
    fn type_name(&self) -> &'static str {
        match self {
            PyArg::Str(_) => "str",
            PyArg::F(_) => "float",
            PyArg::I(_) => "int",
            PyArg::B(_) => "bool",
            PyArg::None => "NoneType",
            PyArg::Repr(_) => "object",
        }
    }
}

#[derive(Default)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alt: bool,
    width: usize,
    prec: Option<usize>,
}

/// Python integer conversion (`%d %i %u %x %X %o`) of an int value.
fn fmt_int(v: i128, conv: char, sp: &Spec) -> String {
    let neg = v < 0;
    let a = v.unsigned_abs();
    let digits = match conv {
        'x' => format!("{:x}", a),
        'X' => format!("{:X}", a),
        'o' => format!("{:o}", a),
        _ => a.to_string(),
    };
    fmt_int_digits(neg, digits, conv, sp)
}

/// `%d` of a float: `int(x)` is an unbounded Python int, so the digits come from the exact decimal
/// expansion of `trunc(x)` (no i128 saturation for |x| >= 2^127).
fn fmt_int_float(x: f64, sp: &Spec) -> String {
    let t = x.trunc();
    fmt_int_digits(t < 0.0, fixed_abs(t.abs(), 0, false), 'd', sp)
}

fn fmt_int_digits(neg: bool, mut digits: String, conv: char, sp: &Spec) -> String {
    if let Some(p) = sp.prec {
        if digits.len() < p {
            digits = "0".repeat(p - digits.len()) + &digits;
        }
    }
    let prefix = if sp.alt {
        match conv {
            'x' => "0x",
            'X' => "0X",
            'o' => "0o",
            _ => "",
        }
    } else {
        ""
    };
    let sign = if neg {
        "-"
    } else if sp.plus {
        "+"
    } else if sp.space {
        " "
    } else {
        ""
    };
    pad_numeric(sign, prefix, &digits, sp, true)
}

/// Width padding for numbers: zero padding goes between sign/prefix and digits.
fn pad_numeric(sign: &str, prefix: &str, body: &str, sp: &Spec, zero_ok: bool) -> String {
    let len = sign.chars().count() + prefix.chars().count() + body.chars().count();
    if len >= sp.width {
        return format!("{}{}{}", sign, prefix, body);
    }
    let fill = sp.width - len;
    if sp.left {
        format!("{}{}{}{}", sign, prefix, body, " ".repeat(fill))
    } else if sp.zero && zero_ok {
        format!("{}{}{}{}", sign, prefix, "0".repeat(fill), body)
    } else {
        format!("{}{}{}{}", " ".repeat(fill), sign, prefix, body)
    }
}

fn pad_text(s: &str, sp: &Spec) -> String {
    let len = s.chars().count();
    if len >= sp.width {
        return s.to_string();
    }
    let fill = " ".repeat(sp.width - len);
    if sp.left {
        format!("{}{}", s, fill)
    } else {
        format!("{}{}", fill, s)
    }
}

fn conv_float(x: f64, conv: char, sp: &Spec) -> String {
    let prec = sp.prec.unwrap_or(6);
    let s = fmt_float(x, conv, prec, sp.plus, sp.space, sp.alt);
    let (sign, body) = if s.starts_with(['-', '+', ' ']) { s.split_at(1) } else { ("", s.as_str()) };
    // CPython applies '0' padding to inf/nan as well ('%05f' % inf == '00inf').
    pad_numeric(sign, "", body, sp, true)
}

/// Python `fmt % tuple(args)`, returning Python's TypeError/ValueError text on failure.
pub fn try_percent_format(fmt: &str, args: &[PyArg]) -> Result<String, String> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::with_capacity(fmt.len() + 16);
    let mut ai = 0usize;
    let mut i = 0usize;
    let next_arg = |ai: &mut usize| -> Result<&PyArg, String> {
        let a = args.get(*ai).ok_or_else(|| "not enough arguments for format string".to_string())?;
        *ai += 1;
        Ok(a)
    };
    while i < chars.len() {
        let c = chars[i];
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            return Err("incomplete format".into());
        }
        if chars[i] == '(' {
            return Err("format requires a mapping".into());
        }
        let mut sp = Spec::default();
        // flags
        while i < chars.len() {
            match chars[i] {
                '-' => sp.left = true,
                '+' => sp.plus = true,
                ' ' => sp.space = true,
                '#' => sp.alt = true,
                '0' => sp.zero = true,
                _ => break,
            }
            i += 1;
        }
        // width
        if i < chars.len() && chars[i] == '*' {
            i += 1;
            match next_arg(&mut ai)? {
                PyArg::I(w) => {
                    if *w < 0 {
                        sp.left = true;
                    }
                    sp.width = w.unsigned_abs() as usize;
                }
                _ => return Err("* wants int".into()),
            }
        } else {
            while i < chars.len() && chars[i].is_ascii_digit() {
                sp.width = sp.width * 10 + chars[i].to_digit(10).unwrap_or(0) as usize;
                i += 1;
            }
        }
        // precision
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                match next_arg(&mut ai)? {
                    PyArg::I(p) => sp.prec = Some((*p).max(0) as usize),
                    _ => return Err("* wants int".into()),
                }
            } else {
                let mut p = 0usize;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    p = p * 10 + chars[i].to_digit(10).unwrap_or(0) as usize;
                    i += 1;
                }
                sp.prec = Some(p);
            }
        }
        // length modifiers (ignored by Python)
        while i < chars.len() && matches!(chars[i], 'h' | 'l' | 'L') {
            i += 1;
        }
        if i >= chars.len() {
            return Err("incomplete format".into());
        }
        let conv = chars[i];
        i += 1;
        if conv == '%' {
            out.push('%');
            continue;
        }
        let arg = next_arg(&mut ai)?;
        let piece = match conv {
            's' | 'r' | 'a' => {
                let mut s = if conv == 's' { arg.py_str() } else { arg.py_repr() };
                if conv == 'a' {
                    s = s
                        .chars()
                        .map(|c| {
                            let u = c as u32;
                            if u < 0x80 {
                                c.to_string()
                            } else if u <= 0xff {
                                format!("\\x{:02x}", u)
                            } else if u <= 0xffff {
                                format!("\\u{:04x}", u)
                            } else {
                                format!("\\U{:08x}", u)
                            }
                        })
                        .collect();
                }
                if let Some(p) = sp.prec {
                    s = s.chars().take(p).collect();
                }
                pad_text(&s, &sp)
            }
            'd' | 'i' | 'u' => {
                let v: i128 = match arg {
                    PyArg::I(v) => *v as i128,
                    PyArg::B(b) => *b as i128,
                    PyArg::F(x) => {
                        if x.is_nan() {
                            return Err("cannot convert float NaN to integer".into());
                        }
                        if x.is_infinite() {
                            return Err("cannot convert float infinity to integer".into());
                        }
                        out.push_str(&fmt_int_float(*x, &sp));
                        continue;
                    }
                    other => {
                        return Err(format!("%{} format: a real number is required, not {}", conv, other.type_name()))
                    }
                };
                fmt_int(v, 'd', &sp)
            }
            'x' | 'X' | 'o' => {
                let v: i128 = match arg {
                    PyArg::I(v) => *v as i128,
                    PyArg::B(b) => *b as i128,
                    other => {
                        return Err(format!("%{} format: an integer is required, not {}", conv, other.type_name()))
                    }
                };
                fmt_int(v, conv, &sp)
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let x = match arg {
                    PyArg::F(x) => *x,
                    PyArg::I(v) => *v as f64,
                    PyArg::B(b) => *b as i64 as f64,
                    other => return Err(format!("must be real number, not {}", other.type_name())),
                };
                conv_float(x, conv, &sp)
            }
            'c' => {
                let ch = match arg {
                    PyArg::I(v) => char::from_u32(*v as u32).ok_or("%c arg not in range(0x110000)")?,
                    PyArg::Str(s) if s.chars().count() == 1 => s.chars().next().unwrap_or(' '),
                    _ => return Err("%c requires int or char".into()),
                };
                pad_text(&ch.to_string(), &sp)
            }
            other => {
                return Err(format!(
                    "unsupported format character '{}' (0x{:x}) at index {}",
                    other,
                    other as u32,
                    i - 1
                ))
            }
        };
        out.push_str(&piece);
    }
    if ai < args.len() {
        return Err("not all arguments converted during string formatting".into());
    }
    Ok(out)
}

/// Python `fmt % tuple(args)`. Panics in debug builds on an argument-count mismatch (that is a porting
/// bug); release builds render `<?>` for a missing argument rather than abort the trading loop.
/// Other errors (type mismatch) never panic: the offending conversion is rendered with `str()`.
pub fn percent_format(fmt: &str, args: &[PyArg]) -> String {
    match try_percent_format(fmt, args) {
        Ok(s) => s,
        Err(e) => {
            debug_assert!(
                !(e.starts_with("not enough arguments") || e.starts_with("not all arguments")),
                "percent_format({:?}, {} args): {}",
                fmt,
                args.len(),
                e
            );
            lenient_format(fmt, args)
        }
    }
}

/// Fallback renderer used after a format error: every conversion that fails is rendered with `str()`,
/// a missing argument as `<?>`, extra arguments are ignored.
fn lenient_format(fmt: &str, args: &[PyArg]) -> String {
    let mut out = String::new();
    let mut rest = fmt;
    let mut ai = 0usize;
    while let Some(p) = rest.find('%') {
        out.push_str(&rest[..p]);
        let tail = &rest[p..];
        // find the end of this conversion
        let mut end = 1;
        let tb = tail.as_bytes();
        while end < tb.len() && b"-+ #0123456789.*hlL".contains(&tb[end]) {
            end += 1;
        }
        if end >= tb.len() {
            out.push_str(tail);
            rest = "";
            break;
        }
        let conv_len = tail[end..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        let spec = &tail[..end + conv_len];
        if spec == "%%" {
            out.push('%');
        } else {
            match args.get(ai) {
                Some(a) => {
                    let one = try_percent_format(spec, std::slice::from_ref(a)).unwrap_or_else(|_| a.py_str());
                    out.push_str(&one);
                }
                None => out.push_str("<?>"),
            }
            ai += 1;
        }
        rest = &tail[end + conv_len..];
    }
    out.push_str(rest);
    out
}

/// Python `repr(tuple(args))` (used by the logging-error block).
pub fn repr_args_tuple(args: &[PyArg]) -> String {
    let items: Vec<String> = args.iter().map(|a| a.py_repr()).collect();
    if items.len() == 1 {
        format!("({},)", items[0])
    } else {
        format!("({})", items.join(", "))
    }
}

/// Wrapper so `{}` in Rust code can print a float the way Python `str(x)` does.
pub struct Repr(pub f64);
impl fmt::Display for Repr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&repr_f64(self.0))
    }
}
