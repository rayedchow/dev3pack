//! Links a Solana wallet to a trainer handle (`lib/server/wallet-links.ts`).
//!
//! A wallet proves it is the caller by signing a one-time message; nothing is
//! sent onchain and no funds move. Links are kept in
//! `.modelmon/wallet-links.json`. One wallet maps to one trainer, and a trainer
//! handle can be claimed by only one wallet.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::files::{read_json, state_path, write_json};
use crate::http::{ApiError, ApiResult};
use crate::js::{self, now_ms};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub trainer: String,
    pub linked_at: String,
}

pub type Links = BTreeMap<String, Link>;

const CHALLENGE_TTL_MS: i64 = 5 * 60 * 1000;

pub fn links_file() -> std::path::PathBuf {
    state_path(&["wallet-links.json"])
}

pub fn read_links() -> Links {
    read_json(&links_file(), Links::new())
}

/// Pending challenges, by wallet address. In memory: they are short-lived by design.
fn challenges() -> std::sync::MutexGuard<'static, HashMap<String, (String, i64)>> {
    static PENDING: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();
    PENDING.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns the wallet's 32-byte public key, or an error if the address is not a valid one.
fn public_key_of(address: Option<&Value>) -> ApiResult<[u8; 32]> {
    let address = match address.and_then(Value::as_str) {
        Some(a) if (32..=44).contains(&js::len(a)) => a,
        _ => return Err(ApiError::bad_request("Send a Solana wallet address.")),
    };
    let invalid = || ApiError::bad_request("That is not a valid Solana wallet address.");
    let bytes = bs58::decode(address).into_vec().map_err(|_| invalid())?;
    bytes.try_into().map_err(|_| invalid())
}

/// Checks an ed25519 signature over a UTF-8 message.
pub fn verify(message: &str, signature: &[u8], public_key: &[u8; 32]) -> bool {
    let (Ok(key), Ok(sig)) = (VerifyingKey::from_bytes(public_key), Signature::from_slice(signature)) else { return false };
    key.verify(message.as_bytes(), &sig).is_ok()
}

fn handle_ok(handle: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9._-]{0,31}$").unwrap()).is_match(handle)
}

/// Who this wallet is linked to, if anyone.
pub fn linked_trainer(address: &str) -> ApiResult<Value> {
    public_key_of(Some(&json!(address)))?;
    let trainer = read_links().get(address).map(|l| l.trainer.clone());
    Ok(json!({ "address": address, "trainer": trainer }))
}

/// Step 1: a fresh message for the wallet to sign.
pub fn create_challenge(input: &Value) -> ApiResult<Value> {
    public_key_of(input.get("address"))?;
    let address = input["address"].as_str().unwrap_or_default();
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    let message = [
        "Modélmon: link this wallet to your trainer.".to_string(),
        format!("Wallet: {address}"),
        format!("Nonce: {nonce}"),
        "Signing this proves the wallet is yours. It does not move funds.".to_string(),
    ]
    .join("\n");
    challenges().insert(address.to_string(), (message.clone(), now_ms() + CHALLENGE_TTL_MS));
    Ok(json!({ "message": message }))
}

/// Step 2: check the signature over that message, then record the link.
pub fn link_wallet(input: &Value) -> ApiResult<Value> {
    let key = public_key_of(input.get("address"))?;
    let address = input["address"].as_str().unwrap_or_default().to_string();
    let trainer = input.get("trainer").and_then(Value::as_str).map(|t| t.trim().to_lowercase()).unwrap_or_default();
    if !handle_ok(&trainer) {
        return Err(ApiError::bad_request("Use a trainer handle of 1–32 letters, digits, periods, dashes or underscores."));
    }

    // A challenge works once, whether or not the signature turns out to be good.
    let pending = challenges().remove(&address);
    let Some((message, _)) = pending.filter(|(_, expires)| *expires >= now_ms()) else {
        return Err(ApiError::new(409, "That sign-in request expired. Connect the wallet again."));
    };

    let signature = bs58::decode(input.get("signature").and_then(Value::as_str).unwrap_or(""))
        .into_vec()
        .map_err(|_| ApiError::bad_request("The signature could not be read."))?;
    if signature.len() != 64 || !verify(&message, &signature, &key) {
        return Err(ApiError::new(401, "The signature does not match this wallet."));
    }

    let mut links = read_links();
    if let Some((owner, _)) = links.iter().find(|(_, link)| link.trainer == trainer) {
        if *owner != address {
            return Err(ApiError::new(409, format!("Trainer “{trainer}” is already linked to another wallet.")));
        }
    }
    links.insert(address.clone(), Link { trainer: trainer.clone(), linked_at: js::iso(now_ms()) });
    write_json(&links_file(), &links, 0o600).map_err(crate::atlas_registry::internal)?;
    Ok(json!({ "address": address, "trainer": trainer }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn verifies_wallet_signatures() {
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let public = signing.verifying_key().to_bytes();
        let sig = signing.sign(b"hello").to_bytes();
        assert!(verify("hello", &sig, &public));
        assert!(!verify("hullo", &sig, &public));
        assert!(!verify("hello", &sig[..63], &public));
    }

    #[test]
    fn rejects_bad_addresses() {
        assert_eq!(public_key_of(Some(&json!("short"))).unwrap_err().message, "Send a Solana wallet address.");
        let bad = "0".repeat(40);
        assert_eq!(public_key_of(Some(&json!(bad))).unwrap_err().message, "That is not a valid Solana wallet address.");
    }
}
