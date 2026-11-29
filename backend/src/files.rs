//! Small JSON-on-disk helpers for local state under `.modelmon/`.

use std::path::{Path, PathBuf};

use anchor_client::solana_sdk::signature::Keypair;
use anchor_client::solana_sdk::signer::Signer;
use serde::{de::DeserializeOwned, Serialize};

use crate::env::env;

pub fn state_path(parts: &[&str]) -> PathBuf {
    let mut p = env().state_dir.clone();
    for part in parts {
        p.push(part);
    }
    p
}

/// Reads JSON from disk, or returns `fallback` if the file is missing or invalid.
pub fn read_json<T: DeserializeOwned>(file: &Path, fallback: T) -> T {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(fallback)
}

/// Writes JSON atomically (temp file + rename) with the given unix mode.
pub fn write_json<T: Serialize + ?Sized>(file: &Path, value: &T, mode: u32) -> anyhow::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    std::fs::rename(&tmp, file)?;
    Ok(())
}

/// Loads a Solana CLI keypair file (a JSON array of 64 bytes).
pub fn load_keypair(file: &Path) -> anyhow::Result<Keypair> {
    let bytes: Vec<u8> = serde_json::from_str(&std::fs::read_to_string(file)?)?;
    Keypair::try_from(bytes.as_slice()).map_err(|e| anyhow::anyhow!("bad keypair {}: {e}", file.display()))
}

/// Loads a keypair from `.modelmon/wallets/<name>.json`, creating it if missing.
pub fn wallet_keypair(name: &str) -> anyhow::Result<Keypair> {
    let file = state_path(&["wallets", &format!("{name}.json")]);
    if file.exists() {
        return load_keypair(&file);
    }
    let kp = Keypair::new();
    write_json(&file, &kp.to_bytes().to_vec(), 0o600)?;
    let _ = kp.pubkey();
    Ok(kp)
}

pub fn has_wallet(name: &str) -> bool {
    state_path(&["wallets", &format!("{name}.json")]).exists()
}
