//! Configuration for the devnet backend.
//!
//! Reads the repo-root `.env` (HELIUS_RPC_URL, a devnet URL) when the variables
//! are not already set, so the server and the CLI binaries see the same values.
//! Deployment results (mint, program, Gym accounts) live in
//! `.modelmon/devnet.json`, written by the `setup-devnet` binary.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tee {
    /// Keys on disk, no hardware report.
    Dev,
    /// A Phala/dstack confidential VM (Intel TDX).
    Dstack,
}

#[derive(Debug, Clone)]
pub struct Env {
    pub rpc_url: String,
    pub program_id: String,
    /// Admin, mint authority and attestation authority on devnet.
    pub admin_keypair_path: PathBuf,
    pub tee: Tee,
    /// Base URL trainers use to reach this server's x402 endpoint.
    pub public_url: String,
    /// Seconds between graded groups for the in-app demo trainer.
    pub demo_step_seconds: f64,
    /// Port the HTTP server listens on.
    pub port: u16,
    pub state_dir: PathBuf,
}

static ENV: OnceLock<Env> = OnceLock::new();

/// Loads `KEY=value` lines from `.env` in the working directory and its parent,
/// without overriding variables that are already set.
fn load_root_env() {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for file in [cwd.join(".env"), cwd.join("..").join(".env")] {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        for line in text.lines() {
            let line = line.trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let k = k.trim();
            if k.is_empty() || !k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
                continue;
            }
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            if std::env::var_os(k).is_none() {
                std::env::set_var(k, v);
            }
        }
    }
}

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix('~') {
        Some(rest) => {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(format!("{home}{rest}"))
        }
        None => PathBuf::from(p),
    }
}

/// Devnet only: HELIUS_RPC_URL from .env. A mainnet URL is refused rather than used.
fn devnet_rpc_url() -> String {
    match std::env::var("HELIUS_RPC_URL") {
        Ok(url) if url.to_lowercase().contains("mainnet") => {
            panic!("HELIUS_RPC_URL points at mainnet. Modélmon only runs on devnet.")
        }
        Ok(url) if !url.is_empty() => url,
        _ => "https://api.devnet.solana.com".to_string(),
    }
}

pub fn env() -> &'static Env {
    ENV.get_or_init(|| {
        load_root_env();
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let state_dir = var("MODELMON_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default().join(".modelmon"));
        let port = var("PORT").and_then(|p| p.parse().ok()).unwrap_or(8787);
        Env {
            rpc_url: devnet_rpc_url(),
            program_id: var("MODELMON_PROGRAM_ID").unwrap_or_else(|| modelmon::ID.to_string()),
            admin_keypair_path: expand_home(&var("MODELMON_ADMIN_KEYPAIR").unwrap_or_else(|| "~/.config/solana/id.json".into())),
            tee: if var("MODELMON_TEE").as_deref() == Some("dstack") { Tee::Dstack } else { Tee::Dev },
            public_url: var("MODELMON_PUBLIC_URL").unwrap_or_else(|| format!("http://localhost:{port}")),
            demo_step_seconds: var("MODELMON_DEMO_STEP_SECONDS").and_then(|s| s.parse().ok()).unwrap_or(1.5),
            port,
            state_dir,
        }
    })
}

/// Devnet mode is on when MODELMON_CHAIN=devnet, or, unless MODELMON_CHAIN=mock,
/// once `setup-devnet` has written `.modelmon/devnet.json`.
pub fn is_devnet() -> bool {
    match std::env::var("MODELMON_CHAIN").as_deref() {
        Ok("devnet") => true,
        Ok("mock") => false,
        _ => Path::new(&env().state_dir).join("devnet.json").exists(),
    }
}

pub fn explorer_tx(sig: &str) -> String {
    format!("https://explorer.solana.com/tx/{sig}?cluster=devnet")
}

pub fn explorer_address(addr: &str) -> String {
    format!("https://explorer.solana.com/address/{addr}?cluster=devnet")
}
