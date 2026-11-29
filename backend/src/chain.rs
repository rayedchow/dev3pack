//! The seam where Solana goes, for mock mode (`lib/chain.ts`).
//!
//! Everything the simulated app needs from the chain is behind these
//! functions. They invent transaction signatures and addresses that look like
//! Solana ones. Devnet mode uses `devnet_runs` and the sealed grader instead.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::js::now_ms;

/// Royalty split applied at settlement.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Split {
    pub leader: f64,
    pub contributors: f64,
    pub platform: f64,
}

pub const SPLIT: Split = Split { leader: 0.7, contributors: 0.2, platform: 0.1 };

const BASE58: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// One FNV-1a style step per character, as `Math.imul(h ^ ch.charCodeAt(0), 16777619)`.
pub(crate) fn fnv_step(h: i32, c: char) -> i32 {
    let unit = c.encode_utf16(&mut [0; 2])[0];
    (h ^ i32::from(unit)).wrapping_mul(16_777_619)
}

pub(crate) const FNV_OFFSET: i32 = 2_166_136_261_u32 as i32;

fn fake_signature(seed: &str) -> String {
    let mut h = FNV_OFFSET;
    let mut out = String::with_capacity(44);
    for i in 0..44 {
        for c in seed.chars().chain(i.to_string().chars()) {
            h = fnv_step(h, c);
        }
        out.push(BASE58[(i64::from(h).unsigned_abs() % BASE58.len() as u64) as usize] as char);
    }
    out
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn next(label: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    fake_signature(&format!("{label}:{}:{n}", now_ms()))
}

/// A made-up address that looks like a Solana one. Stable for a given seed.
pub fn fake_address(seed: &str) -> String {
    fake_signature(&format!("address:{seed}"))
}

/// Creates a payment-channel vault for one model.
pub fn create_vault(model_id: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    fake_address(&format!("vault:{model_id}:{n}"))
}

/// Trainer deposits USDC into a model's vault. What is in the vault is the hard spending cap.
pub fn deposit(vault: &str) -> String {
    next(&format!("deposit:{vault}"))
}

/// One transaction pays every party for a finished run out of the vault.
pub fn settle(vault: &str) -> String {
    next(&format!("settle:{vault}"))
}

/// Publishes a signed sealed-test ("badge") or "improvement" record. A `key` makes it idempotent.
pub fn attest(kind: &str, key: Option<&str>) -> String {
    match key {
        Some(key) => fake_signature(&format!("attest:{kind}:{key}")),
        None => next(&format!("attest:{kind}")),
    }
}

/// Whether a licence lets this trainer use the Gym right now. The demo trainer never holds an exclusive licence.
pub fn can_train(exclusive_until: Option<&str>) -> bool {
    match exclusive_until {
        None => true,
        Some(until) => {
            let at = chrono::NaiveDate::parse_from_str(until, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc().timestamp_millis())
                .or_else(|| crate::js::parse_iso(until));
            // An unparseable date is NaN in JavaScript, and `NaN < now` is false.
            at.is_some_and(|at| at < now_ms())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_addresses_match_typescript() {
        // Values computed with lib/chain.ts.
        assert_eq!(fake_address("vault:sprig"), "DZJQZPeG1RwcWwTi6KjYyj8G9Xi2Dhdn4RMAJmbJbZQ2");
    }
}
