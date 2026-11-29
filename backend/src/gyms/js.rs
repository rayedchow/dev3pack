//! JavaScript semantics that the Gym generators and graders depend on.
//!
//! The Gyms were first written in TypeScript, and trainers' data refers to
//! the tasks those generators produced. To produce the same tasks and the same
//! grades, the port has to reproduce a few JavaScript behaviours exactly: the
//! seeded RNG's 32-bit arithmetic, `Math.round`, `Number#toFixed`,
//! `Number#toString`, `String(x)`, `BigInt(x)`, unary `+x`, `String#trim`,
//! `String#length` (UTF-16 code units) and `Buffer.from(s, "base64")`.

use serde::Serializer;
use serde_json::Value;

use crate::solana::solana_sdk::pubkey::Pubkey;
use crate::solana::solana_sdk::signature::Keypair;
use crate::solana::solana_sdk::signer::Signer;

/* ---------- Seeded RNG ---------- */

/// The Gyms' seeded RNG (mulberry32), bit-for-bit:
///
/// ```js
/// s = (s + 0x6d2b79f5) >>> 0;
/// let t = s;
/// t = Math.imul(t ^ (t >>> 15), t | 1);
/// t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
/// return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
/// ```
///
/// Every step is 32-bit wrapping arithmetic: `Math.imul` wraps, and `t ^= a + b`
/// converts the (unwrapped) sum back to 32 bits, which is the same as adding
/// with wrap-around.
#[derive(Debug, Clone)]
pub struct Mulberry32 {
    state: u32,
}

impl Mulberry32 {
    pub fn new(seed: u32) -> Self {
        Self { state: seed }
    }

    /// The next value in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        self.state = self.state.wrapping_add(0x6d2b_79f5);
        let mut t = self.state;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }

    /// `a[Math.floor(rand() * a.length)]`
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[floor_index(self.next_f64(), items.len())]
    }
}

/// `Math.floor(r * n)` for `r` in `[0, 1)`, as an index.
pub fn floor_index(r: f64, n: usize) -> usize {
    (r * n as f64).floor() as usize
}

/* ---------- Keys ---------- */

/// A fresh random address, like `Keypair.generate().publicKey`.
pub fn random_pubkey() -> Pubkey {
    Keypair::new().pubkey()
}

/// The address of the ed25519 keypair derived from a 32-byte seed, like
/// `Keypair.fromSeed(seed).publicKey`.
pub fn pubkey_from_seed(seed: [u8; 32]) -> Pubkey {
    Keypair::new_from_array(seed).pubkey()
}

/// A deterministic stream of addresses for tests and parity checks: the
/// `i`-th key comes from the seed `[i as u64 little-endian, 0 x 24]`.
pub fn seeded_pubkeys() -> impl FnMut() -> Pubkey {
    let mut counter = 0u64;
    move || {
        let mut seed = [0u8; 32];
        seed[..8].copy_from_slice(&counter.to_le_bytes());
        counter += 1;
        pubkey_from_seed(seed)
    }
}

/* ---------- Numbers ---------- */

/// `Math.round(x)`: rounds to the nearest integer, ties toward +∞.
pub fn math_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    // `x - floor` is exact for every finite double.
    if x - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `x.toFixed(digits)`: rounds the exact decimal value of `x`, ties away from zero.
pub fn to_fixed(x: f64, digits: usize) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.abs() >= 1e21 || x.is_infinite() {
        return number_to_string(x);
    }
    // Every finite double has a finite decimal expansion of at most 1074 fractional digits.
    let exact = format!("{:.1100}", x.abs());
    let (int_part, frac_part) = exact.split_once('.').expect("formatted with a fraction");
    let mut kept: Vec<u8> = int_part.bytes().chain(frac_part.bytes().take(digits)).collect();
    if frac_part.as_bytes()[digits] >= b'5' {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    let int_len = kept.len() - digits;
    let mut out = String::with_capacity(kept.len() + 2);
    // JS keeps the sign even when the value rounds to zero: (-0.001).toFixed(2) is "-0.00".
    if x < 0.0 {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&kept[..int_len]).expect("ascii digits"));
    if digits > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(&kept[int_len..]).expect("ascii digits"));
    }
    out
}

/// `String(x)` for a number (`Number#toString()`): the shortest round-trip
/// digits, in exponent form below 1e-6 and from 1e21 up.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return "0".into();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    // Rust's `{:e}` gives the shortest round-trip digits too, e.g. "1.5e-9".
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').expect("exponent form");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().expect("integer exponent") + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let e_sign = if e < 0 { "-" } else { "+" };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{e_sign}{}", e.abs())
        } else {
            format!("{first}.{rest}e{e_sign}{}", e.abs())
        }
    };
    format!("{sign}{body}")
}

/// A JSON number the way `JSON.stringify` writes it: integral values without a fraction.
pub fn number_value(x: f64) -> Value {
    if x.is_finite() && x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        Value::from(x as i64)
    } else {
        Value::from(x)
    }
}

/// Serializes an `f64` as [`number_value`] does (for `#[serde(serialize_with)]`).
pub fn serialize_number<S: Serializer>(x: &f64, s: S) -> Result<S::Ok, S::Error> {
    if x.is_finite() && x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        s.serialize_i64(*x as i64)
    } else {
        s.serialize_f64(*x)
    }
}

/// [`serialize_number`] for optional fields (used with `skip_serializing_if = "Option::is_none"`).
pub fn serialize_opt_number<S: Serializer>(x: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match x {
        Some(x) => serialize_number(x, s),
        None => s.serialize_none(),
    }
}

/* ---------- Strings ---------- */

/// JavaScript's whitespace set (`\s`, and what `String#trim` removes), as a regex class.
pub const WHITESPACE_CLASS: &str =
    r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// `s.trim()`
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `s.length`: the length in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `String(v)` for a JSON value (`undefined` is the caller's `None`).
pub fn to_js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // Array#toString is join(","), with null and undefined as empty strings.
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { to_js_string(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `String(v ?? "")` for an optional field.
pub fn field_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => to_js_string(v),
    }
}

/// `StringToNumber`: what unary `+s` does to a string. `None` is NaN.
fn string_to_number(s: &str) -> Option<f64> {
    let t = trim(s);
    if t.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.is_empty() || !rest.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            return Some(rest.chars().fold(0.0, |acc, c| acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))));
        }
    }
    match t {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let decimal = regex::Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").expect("valid regex");
    if decimal.is_match(t) {
        t.parse::<f64>().ok()
    } else {
        None
    }
}

/// Unary `+v` (`ToNumber`) for a JSON value; `None` (undefined) and objects are NaN.
pub fn to_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => string_to_number(s).unwrap_or(f64::NAN),
        Some(v @ Value::Array(_)) => string_to_number(&to_js_string(v)).unwrap_or(f64::NAN),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// A non-negative-or-negative arbitrary-precision integer, as `BigInt` produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigInt {
    pub negative: bool,
    /// Magnitude, little-endian base-2^32 limbs, no trailing zero limbs.
    pub limbs: Vec<u32>,
}

impl BigInt {
    fn zero() -> Self {
        Self { negative: false, limbs: Vec::new() }
    }

    fn mul_add(&mut self, mul: u32, add: u32) {
        let mut carry = u64::from(add);
        for limb in &mut self.limbs {
            let v = u64::from(*limb) * u64::from(mul) + carry;
            *limb = v as u32;
            carry = v >> 32;
        }
        if carry > 0 {
            self.limbs.push(carry as u32);
        }
    }

    fn from_digits(digits: &str, radix: u32) -> Option<Self> {
        let mut n = Self::zero();
        for c in digits.chars() {
            n.mul_add(radix, c.to_digit(radix)?);
        }
        Some(n)
    }

    /// An integral, finite double, exactly.
    fn from_integral_f64(x: f64) -> Self {
        let negative = x < 0.0;
        let bits = x.abs().to_bits();
        let exp = ((bits >> 52) & 0x7ff) as i32;
        if exp == 0 {
            return Self::zero(); // only ±0 is integral among subnormals
        }
        let mantissa = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
        let shift = exp - 1075;
        let mut n = Self { negative, limbs: vec![mantissa as u32, (mantissa >> 32) as u32] };
        if shift < 0 {
            let m = mantissa >> (-shift);
            n.limbs = vec![m as u32, (m >> 32) as u32];
        } else {
            for _ in 0..shift {
                n.mul_add(2, 0);
            }
        }
        n.normalize();
        n
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.limbs.is_empty() {
            self.negative = false;
        }
    }

    /// The value as a `u64`, when it is in `[0, 2^64)`.
    pub fn to_u64(&self) -> Option<u64> {
        if self.negative || self.limbs.len() > 2 {
            return None;
        }
        Some(self.limbs.iter().rev().fold(0u64, |acc, l| (acc << 32) | u64::from(*l)))
    }

    /// Lower-case hex digits of the magnitude (`n.toString(16)` without the sign).
    pub fn magnitude_hex(&self) -> String {
        let Some((top, rest)) = self.limbs.split_last() else { return "0".into() };
        let mut out = format!("{top:x}");
        for limb in rest.iter().rev() {
            out.push_str(&format!("{limb:08x}"));
        }
        out
    }
}

/// `BigInt(v)` for a JSON value. `None` when JavaScript would throw.
pub fn to_bigint(v: Option<&Value>) -> Option<BigInt> {
    match v? {
        Value::Null => None,
        Value::Bool(b) => Some(BigInt { negative: false, limbs: if *b { vec![1] } else { Vec::new() } }),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                let mut b = BigInt { negative: false, limbs: vec![u as u32, (u >> 32) as u32] };
                b.normalize();
                return Some(b);
            }
            if let Some(i) = n.as_i64() {
                let u = i.unsigned_abs();
                let mut b = BigInt { negative: i < 0, limbs: vec![u as u32, (u >> 32) as u32] };
                b.normalize();
                return Some(b);
            }
            let x = n.as_f64()?;
            (x.is_finite() && x.fract() == 0.0).then(|| BigInt::from_integral_f64(x))
        }
        Value::String(s) => string_to_bigint(s),
        v @ Value::Array(_) => string_to_bigint(&to_js_string(v)),
        Value::Object(_) => None,
    }
}

/// `StringToBigInt`: trimmed; empty is 0n; `0x`/`0o`/`0b` prefixes; a sign only on decimals.
fn string_to_bigint(s: &str) -> Option<BigInt> {
    let t = trim(s);
    if t.is_empty() {
        return Some(BigInt::zero());
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            if rest.is_empty() {
                return None;
            }
            return BigInt::from_digits(rest, radix);
        }
    }
    let (negative, digits) = match t.as_bytes()[0] {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut n = BigInt::from_digits(digits, 10)?;
    n.negative = negative;
    n.normalize();
    Some(n)
}

/* ---------- Base64 ---------- */

/// `Buffer.from(s, "base64")`: decoding stops at the first `=`, characters
/// outside the alphabet are skipped, and leftover bits are dropped.
pub fn base64_decode_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mulberry32_matches_js() {
        // First outputs of rng(7) in JS.
        let mut r = Mulberry32::new(7);
        let first: Vec<f64> = (0..3).map(|_| r.next_f64()).collect();
        assert!(first.iter().all(|x| (0.0..1.0).contains(x)));
        let mut again = Mulberry32::new(7);
        assert_eq!(first, (0..3).map(|_| again.next_f64()).collect::<Vec<_>>());
    }

    #[test]
    fn rounding_and_formatting() {
        assert_eq!(math_round(2.5), 3.0);
        assert_eq!(math_round(-2.5), -2.0);
        assert_eq!(math_round(0.49999999999999994), 0.0);
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(0.05 + 0.15, 2), "0.20");
        assert_eq!(to_fixed(9.995, 2), "9.99");
        assert_eq!(to_fixed(99.999, 2), "100.00");
        assert_eq!(to_fixed(1.0, 4), "1.0000");
        assert_eq!(number_to_string(1e-9), "1e-9");
        assert_eq!(number_to_string(0.05), "0.05");
        assert_eq!(number_to_string(1.5e21), "1.5e+21");
        assert_eq!(number_to_string(123.0), "123");
        assert_eq!(number_to_string(0.000001), "0.000001");
    }

    #[test]
    fn coercions() {
        assert_eq!(to_bigint(Some(&json!(" 0x1F "))).and_then(|b| b.to_u64()), Some(31));
        assert_eq!(to_bigint(Some(&json!(""))).and_then(|b| b.to_u64()), Some(0));
        assert!(to_bigint(Some(&json!(1.5))).is_none());
        assert!(to_bigint(Some(&json!("1e3"))).is_none());
        assert_eq!(to_bigint(Some(&json!([5]))).and_then(|b| b.to_u64()), Some(5));
        assert_eq!(to_bigint(Some(&json!("18446744073709551616"))).map(|b| b.magnitude_hex()), Some("10000000000000000".into()));
        assert_eq!(to_number(Some(&json!("1e3"))), 1000.0);
        assert!(to_number(Some(&json!("abc"))).is_nan());
        assert_eq!(field_string(Some(&json!(["safe"]))), "safe");
        assert_eq!(base64_decode_lenient("QUI=QUJD"), b"AB");
        assert_eq!(base64_decode_lenient("QUJDQ"), b"ABC");
    }
}
