//! The grader's identity: its signing key (the "stamp"), its encryption key
//! (what creators lock Gym bundles to), the fingerprint of its code, and a
//! hardware report binding all three to a recent Solana slot.
//!
//! Two providers:
//! - "dstack": inside a Phala/dstack confidential VM (Intel TDX). Keys are
//!   derived by dstack's KMS from the app's identity, so a restarted or
//!   replicated grader running the same code gets the same keys, and changed
//!   code gets different ones. The code hash is the app's compose hash, and the
//!   report is a real TDX quote over sha256(signKey || encKey || slot).
//! - "dev": no TEE. Keys live in `.modelmon/enclave/<name>.json` and the code
//!   hash is sha256 over the grader's own source files (computed by `build.rs`
//!   over the code compiled into this binary). There is no hardware report;
//!   the program only accepts this when the config allows unattested graders
//!   (devnet). Every screen and record says so.

use anchor_client::solana_sdk::signature::Keypair;
use anchor_client::solana_sdk::signer::Signer;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::dstack::DstackClient;
use crate::env::{env, Tee};
use crate::files::{read_json, state_path, write_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Hardware {
    None,
    Tdx,
}

impl Hardware {
    pub fn as_str(self) -> &'static str {
        match self {
            Hardware::None => "none",
            Hardware::Tdx => "tdx",
        }
    }
    /// The program's `hardware` byte: 0 = none, 1 = TDX.
    pub fn code(self) -> u8 {
        match self {
            Hardware::None => 0,
            Hardware::Tdx => 1,
        }
    }
}

/// Grading behaviour switch for the tamper demo. Part of the code hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tamper {
    None,
    Inflate,
}

impl Tamper {
    pub fn as_str(self) -> &'static str {
        match self {
            Tamper::None => "none",
            Tamper::Inflate => "inflate",
        }
    }
}

pub struct Identity {
    pub name: String,
    pub sign: Keypair,
    pub enc: crypto_box::SecretKey,
    pub code_hash: String,
    pub hardware: Hardware,
    pub tamper: Tamper,
}

impl Identity {
    pub fn enc_public(&self) -> [u8; 32] {
        *self.enc.public_key().as_bytes()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareReport {
    pub hardware: Hardware,
    pub report_slot: u64,
    /// Hex TDX quote, when running in a TEE.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// What the quote's report_data must start with: sha256(signKey || encKey || slot LE).
    pub report_data: String,
}

/// The dev-mode code fingerprint: sha256 over the grader's source plus the
/// tamper switch, computed by `build.rs` for the code compiled in.
pub fn dev_code_hash(tamper: Tamper) -> &'static str {
    match tamper {
        Tamper::None => env!("MODELMON_DEV_CODE_HASH_NONE"),
        Tamper::Inflate => env!("MODELMON_DEV_CODE_HASH_INFLATE"),
    }
}

/// What `.modelmon/enclave/<name>.json` holds in dev mode.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredKeys {
    sign_seed: Vec<u8>,
    enc_secret: Vec<u8>,
}

fn to32(v: &[u8], what: &str) -> anyhow::Result<[u8; 32]> {
    v.get(..32).and_then(|s| s.try_into().ok()).ok_or_else(|| anyhow!("{what} needs at least 32 bytes"))
}

async fn dstack_identity(name: &str, tamper: Tamper) -> anyhow::Result<Identity> {
    let client = DstackClient::new()?;
    let sign_key = client.get_key(&format!("modelmon/{name}/sign"), "v1", "ed25519").await?;
    let enc_key = client.get_key(&format!("modelmon/{name}/enc"), "v1", "secp256k1").await?;
    let info = client.info().await?;
    let compose_hash = match &info["compose_hash"] {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let enc_secret: [u8; 32] = Sha256::digest(&enc_key).into();
    Ok(Identity {
        name: name.into(),
        sign: Keypair::new_from_array(to32(&sign_key, "dstack sign key")?),
        enc: crypto_box::SecretKey::from(enc_secret),
        code_hash: compose_hash.trim_start_matches("0x").to_string(),
        hardware: Hardware::Tdx,
        tamper,
    })
}

fn dev_identity(name: &str, tamper: Tamper) -> anyhow::Result<Identity> {
    let file = state_path(&["enclave", &format!("{name}.json")]);
    let stored = match read_json::<Option<StoredKeys>>(&file, None) {
        Some(s) => s,
        None => {
            let s = StoredKeys {
                sign_seed: rand::random::<[u8; 32]>().to_vec(),
                enc_secret: rand::random::<[u8; 32]>().to_vec(),
            };
            write_json(&file, &s, 0o600)?;
            s
        }
    };
    Ok(Identity {
        name: name.into(),
        sign: Keypair::new_from_array(to32(&stored.sign_seed, "signSeed")?),
        enc: crypto_box::SecretKey::from(to32(&stored.enc_secret, "encSecret")?),
        code_hash: dev_code_hash(tamper).to_string(),
        hardware: Hardware::None,
        tamper,
    })
}

pub async fn load_identity(name: &str, tamper: Tamper) -> anyhow::Result<Identity> {
    match env().tee {
        Tee::Dstack => dstack_identity(name, tamper).await,
        Tee::Dev => dev_identity(name, tamper),
    }
}

/// sha256(signKey || encKey || slot u64 LE).
pub fn report_data(id: &Identity, slot: u64) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(id.sign.pubkey().as_ref());
    h.update(id.enc_public());
    h.update(slot.to_le_bytes());
    h.finalize().into()
}

/// Asks the hardware for a signed report tying our keys to a recent slot.
pub async fn hardware_report(id: &Identity, slot: u64) -> anyhow::Result<HardwareReport> {
    let data = report_data(id, slot);
    match id.hardware {
        Hardware::None => Ok(HardwareReport {
            hardware: Hardware::None,
            report_slot: slot,
            quote: None,
            report_data: hex::encode(data),
        }),
        Hardware::Tdx => {
            let quote = DstackClient::new()?.get_quote(&data).await?;
            Ok(HardwareReport {
                hardware: Hardware::Tdx,
                report_slot: slot,
                quote: Some(quote),
                report_data: hex::encode(data),
            })
        }
    }
}

/// Key used to encrypt the enclave's own storage (sealed Gym bundles at rest).
pub fn storage_key(id: &Identity) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(id.enc.to_bytes());
    h.update(b"modelmon:storage:v1");
    h.finalize().into()
}
