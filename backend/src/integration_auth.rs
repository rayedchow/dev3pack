//! Integration keys for trainers, viewers and Gym creators (`lib/integration-auth.ts`).
//!
//! `MODELMON_CONNECTIONS` holds a JSON object of trainer handle to keys:
//! `{"alice": {"trainerKey": "...", "viewerKey": "...", "creatorKey": "..."}}`.

use axum::http::HeaderMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::http::{ApiError, ApiResult};

#[derive(Debug, Clone, Copy)]
pub enum Access {
    TrainerKey,
    ViewerKey,
    CreatorKey,
}

impl Access {
    fn field(self) -> &'static str {
        match self {
            Access::TrainerKey => "trainerKey",
            Access::ViewerKey => "viewerKey",
            Access::CreatorKey => "creatorKey",
        }
    }
}

fn accounts() -> Map<String, Value> {
    let raw = std::env::var("MODELMON_CONNECTIONS").unwrap_or_default();
    if raw.is_empty() {
        return Map::new();
    }
    serde_json::from_str(&raw).unwrap_or_else(|e| {
        tracing::error!("MODELMON_CONNECTIONS is not a JSON object: {e}");
        Map::new()
    })
}

fn key_of(account: &Value, role: Access) -> Option<&str> {
    account.get(role.field()).and_then(Value::as_str).filter(|k| !k.is_empty())
}

/// Whether any account has a viewer key, so the monitor can offer to connect.
pub fn viewer_configured() -> bool {
    accounts().values().any(|a| key_of(a, Access::ViewerKey).is_some())
}

/// The trainer this key belongs to, for this role. Compares SHA-256 digests in constant time.
pub fn identify(key: Option<&str>, role: Access) -> Option<String> {
    let key = key.filter(|k| !k.is_empty() && k.encode_utf16().count() <= 1024)?;
    let digest = Sha256::digest(key.as_bytes());
    accounts().into_iter().find_map(|(trainer, keys)| {
        let expected = Sha256::digest(key_of(&keys, role)?.as_bytes());
        let same = digest.iter().zip(expected.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
        same.then_some(trainer)
    })
}

/// The bearer token in `Authorization`, if any. `case_insensitive` matches "bearer" in any case.
pub fn bearer(headers: &HeaderMap, case_insensitive: bool) -> Option<&str> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let (scheme, rest) = value.split_at_checked(7)?;
    let scheme_ok = if case_insensitive { scheme.eq_ignore_ascii_case("bearer ") } else { scheme == "Bearer " };
    (scheme_ok && !rest.is_empty() && !rest.contains(['\n', '\r'])).then_some(rest)
}

pub fn require_key(headers: &HeaderMap, role: Access) -> ApiResult<String> {
    identify(bearer(headers, true), role).ok_or_else(|| ApiError::new(401, "A valid integration key is required."))
}
