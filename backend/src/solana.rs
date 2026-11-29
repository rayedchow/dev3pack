//! Solana devnet client for the Modélmon program.
//!
//! Holds the RPC connection, the admin key, PDA helpers, typed account reads
//! (using the program crate's own account structs) and the deployment record
//! (`.modelmon/devnet.json`) that the `setup-devnet` binary writes.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anchor_client::anchor_lang::{AccountDeserialize, Discriminator, InstructionData, ToAccountMetas};
use solana_account_decoder::UiAccountEncoding;
use solana_client::client_error::{ClientError, ClientErrorKind};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_client::rpc_config::{
    RpcAccountInfoConfig, RpcProgramAccountsConfig, RpcSendTransactionConfig, RpcTransactionConfig,
};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_client::rpc_request::{RpcError, RpcResponseErrorData};
use anchor_client::solana_sdk::commitment_config::CommitmentConfig;
use anchor_client::solana_sdk::compute_budget::ComputeBudgetInstruction;
use anchor_client::solana_sdk::instruction::Instruction;
use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signature::{Keypair, Signature};
use anchor_client::solana_sdk::signer::Signer;
use anchor_client::solana_sdk::transaction::Transaction;
use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};

use crate::env::env;
use crate::files::{load_keypair, read_json, state_path, write_json};

pub use anchor_client::solana_sdk;

/* ---------- Deployment record ---------- */

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GymDeployment {
    pub address: String,
    pub leader: String,
    pub contributor: String,
    pub grader_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Deployment {
    pub program_id: String,
    pub mint: String,
    pub treasury: String,
    pub admin: String,
    #[serde(default)]
    pub gyms: BTreeMap<String, GymDeployment>,
}

fn deployment_file() -> std::path::PathBuf {
    state_path(&["devnet.json"])
}

pub fn maybe_deployment() -> Option<Deployment> {
    read_json::<Option<Deployment>>(&deployment_file(), None)
}

pub fn deployment() -> anyhow::Result<Deployment> {
    maybe_deployment().ok_or_else(|| anyhow!("Devnet is not set up yet. Run `cargo run --bin setup-devnet` first."))
}

pub fn save_deployment(d: &Deployment) -> anyhow::Result<()> {
    write_json(&deployment_file(), d, 0o644)
}

/* ---------- Connection and keys ---------- */

static RPC: OnceLock<Arc<RpcClient>> = OnceLock::new();
static ADMIN: OnceLock<Arc<Keypair>> = OnceLock::new();

pub fn rpc() -> Arc<RpcClient> {
    RPC.get_or_init(|| Arc::new(RpcClient::new_with_commitment(env().rpc_url.clone(), CommitmentConfig::confirmed())))
        .clone()
}

/// Admin, mint authority and attestation authority (the Solana CLI wallet by default).
pub fn admin() -> anyhow::Result<Arc<Keypair>> {
    if let Some(k) = ADMIN.get() {
        return Ok(k.clone());
    }
    let kp = Arc::new(load_keypair(&env().admin_keypair_path).context("loading the admin keypair")?);
    Ok(ADMIN.get_or_init(|| kp).clone())
}

pub fn program_id() -> Pubkey {
    env().program_id.parse().unwrap_or(modelmon::ID)
}

/* ---------- PDAs ---------- */

fn pda(seeds: &[&[u8]]) -> Pubkey {
    Pubkey::find_program_address(seeds, &program_id()).0
}

pub fn config_pda() -> Pubkey {
    pda(&[b"config"])
}
pub fn grader_pda(grader: &Pubkey) -> Pubkey {
    pda(&[b"grader", grader.as_ref()])
}
pub fn gym_pda(gym_id: &str) -> Pubkey {
    pda(&[b"gym", gym_id.as_bytes()])
}
pub fn channel_pda(gym: &Pubkey, trainer: &Pubkey, nonce: u64) -> Pubkey {
    pda(&[b"channel", gym.as_ref(), trainer.as_ref(), &nonce.to_le_bytes()])
}
pub fn vault_pda(channel: &Pubkey) -> Pubkey {
    pda(&[b"vault", channel.as_ref()])
}
pub fn result_pda(gym: &Pubkey, run_id: &[u8]) -> Pubkey {
    pda(&[b"result", gym.as_ref(), run_id])
}

/// Associated token account (classic SPL Token), allowing off-curve owners (PDAs).
pub fn ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    anchor_spl::associated_token::get_associated_token_address(owner, mint)
}

/* ---------- Instructions ---------- */

/// Builds a Modélmon program instruction from the program crate's generated
/// `accounts::X` and `instruction::X` types.
pub fn ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id: program_id(), accounts: accounts.to_account_metas(None), data: data.data() }
}

/* ---------- Account reads ---------- */

/// Fetches and decodes one program account. `Ok(None)` when it does not exist.
pub async fn fetch<T: AccountDeserialize>(address: &Pubkey) -> anyhow::Result<Option<T>> {
    let res = rpc().get_account_with_commitment(address, CommitmentConfig::confirmed()).await?;
    match res.value {
        None => Ok(None),
        Some(acc) => Ok(Some(T::try_deserialize(&mut acc.data.as_slice()).map_err(|e| anyhow!("decode {address}: {e}"))?)),
    }
}

/// All program accounts of type `T`, optionally filtered by extra memcmp filters
/// (offsets include the 8-byte discriminator).
pub async fn all<T: AccountDeserialize + Discriminator>(filters: Vec<(usize, Vec<u8>)>) -> anyhow::Result<Vec<(Pubkey, T)>> {
    let mut f = vec![RpcFilterType::Memcmp(Memcmp::new_raw_bytes(0, T::DISCRIMINATOR.to_vec()))];
    for (offset, bytes) in filters {
        f.push(RpcFilterType::Memcmp(Memcmp::new_raw_bytes(offset, bytes)));
    }
    let config = RpcProgramAccountsConfig {
        filters: Some(f),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            commitment: Some(CommitmentConfig::confirmed()),
            ..Default::default()
        },
        ..Default::default()
    };
    let rows = rpc().get_program_accounts_with_config(&program_id(), config).await?;
    let mut out = Vec::with_capacity(rows.len());
    for (key, acc) in rows {
        if let Ok(v) = T::try_deserialize(&mut acc.data.as_slice()) {
            out.push((key, v));
        }
    }
    Ok(out)
}

/* ---------- Sending ---------- */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sent {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
}

#[derive(Default, Clone, Copy)]
pub struct SendOpts<'a> {
    /// Skip preflight so a failing transaction still lands onchain (and shows on
    /// Explorer with its error): how the demo shows Solana refusing a bad grader.
    pub land_failures: bool,
    pub fee_payer: Option<&'a Keypair>,
}

/// Signs, sends and confirms a transaction with a small priority fee.
pub async fn send(ixs: Vec<Instruction>, signers: &[&Keypair], opts: SendOpts<'_>) -> Sent {
    match send_inner(ixs, signers, opts).await {
        Ok(s) => s,
        Err((signature, err)) => {
            let logs = client_error_logs(&err);
            Sent { ok: false, signature, error: Some(program_error(&logs).unwrap_or_else(|| err.to_string())), logs }
        }
    }
}

async fn send_inner(ixs: Vec<Instruction>, signers: &[&Keypair], opts: SendOpts<'_>) -> Result<Sent, (Option<String>, ClientError)> {
    let client = rpc();
    let fee_payer = opts.fee_payer.or_else(|| signers.first().copied()).expect("at least one signer");
    let mut all_ixs = vec![ComputeBudgetInstruction::set_compute_unit_price(20_000)];
    all_ixs.extend(ixs);
    let blockhash = client.get_latest_blockhash().await.map_err(|e| (None, e))?;
    let mut unique: Vec<&Keypair> = vec![fee_payer];
    for s in signers {
        if s.pubkey() != fee_payer.pubkey() {
            unique.push(s);
        }
    }
    let tx = Transaction::new_signed_with_payer(&all_ixs, Some(&fee_payer.pubkey()), &unique, blockhash);
    let config = RpcSendTransactionConfig { skip_preflight: opts.land_failures, max_retries: Some(5), ..Default::default() };
    let sig = client.send_transaction_with_config(&tx, config).await.map_err(|e| (None, e))?;
    let signature = sig.to_string();
    // Poll until confirmed or the blockhash expires.
    for _ in 0..90 {
        let statuses = client.get_signature_statuses(&[sig]).await.map_err(|e| (Some(signature.clone()), e))?;
        if let Some(Some(status)) = statuses.value.first() {
            if status.satisfies_commitment(CommitmentConfig::confirmed()) {
                if let Some(err) = &status.err {
                    let logs = transaction_logs(&sig).await;
                    let error = program_error(&logs).or_else(|| custom_error(&format!("{err:?}"))).unwrap_or_else(|| format!("{err:?}"));
                    return Ok(Sent { ok: false, signature: Some(signature), error: Some(error), logs });
                }
                return Ok(Sent { ok: true, signature: Some(signature), error: None, logs: vec![] });
            }
        }
        if !client.is_blockhash_valid(&blockhash, CommitmentConfig::processed()).await.unwrap_or(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    Ok(Sent { ok: false, signature: Some(signature), error: Some("Transaction was not confirmed in time".into()), logs: vec![] })
}

async fn transaction_logs(sig: &Signature) -> Vec<String> {
    use solana_transaction_status_client_types::{option_serializer::OptionSerializer, UiTransactionEncoding};
    let config = RpcTransactionConfig {
        encoding: Some(UiTransactionEncoding::Json),
        commitment: Some(CommitmentConfig::confirmed()),
        max_supported_transaction_version: Some(0),
    };
    for _ in 0..5 {
        if let Ok(tx) = rpc().get_transaction_with_config(sig, config).await {
            if let Some(meta) = tx.transaction.meta {
                if let OptionSerializer::Some(logs) = meta.log_messages {
                    return logs;
                }
            }
            return vec![];
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    vec![]
}

fn client_error_logs(err: &ClientError) -> Vec<String> {
    if let ClientErrorKind::RpcError(RpcError::RpcResponseError {
        data: RpcResponseErrorData::SendTransactionPreflightFailure(sim),
        ..
    }) = err.kind()
    {
        return sim.logs.clone().unwrap_or_default();
    }
    vec![]
}

/// Pulls "Error Code: X. Error Number: N. Error Message: Y" out of Anchor logs.
pub fn program_error(logs: &[String]) -> Option<String> {
    let re = regex::Regex::new(r"Error Code: (\w+)\. Error Number: \d+\. Error Message: (.+?)\.?$").unwrap();
    logs.iter().find_map(|line| re.captures(line).map(|c| format!("{}: {}", &c[1], &c[2])))
}

/// Maps `InstructionError(i, Custom(6000))` to the program's named error from the IDL.
fn custom_error(debug: &str) -> Option<String> {
    let code: u32 = regex::Regex::new(r"Custom\((\d+)\)").unwrap().captures(debug)?[1].parse().ok()?;
    let idl: serde_json::Value = serde_json::from_str(include_str!("../idl/modelmon.json")).ok()?;
    idl["errors"].as_array()?.iter().find(|e| e["code"].as_u64() == Some(code as u64)).map(|e| {
        format!("{}: {}", e["name"].as_str().unwrap_or("?"), e["msg"].as_str().unwrap_or(""))
    })
}

/// Sends and returns the signature, or an error naming what failed.
pub async fn must_send(ixs: Vec<Instruction>, signers: &[&Keypair], what: &str) -> anyhow::Result<String> {
    let r = send(ixs, signers, SendOpts::default()).await;
    if r.ok {
        return Ok(r.signature.unwrap_or_default());
    }
    let tx = r.signature.map(|s| format!(" (tx {s})")).unwrap_or_default();
    Err(anyhow!("{what} failed: {}{tx}", r.error.unwrap_or_default()))
}

/* ---------- Bytes ---------- */

pub fn hex(b: &[u8]) -> String {
    ::hex::encode(b)
}

pub fn bytes32(h: &str) -> anyhow::Result<[u8; 32]> {
    let b = ::hex::decode(h.trim_start_matches("0x"))?;
    b.try_into().map_err(|b: Vec<u8>| anyhow!("Expected 32 bytes of hex, got {}", b.len()))
}

pub fn pubkey(s: &str) -> anyhow::Result<Pubkey> {
    s.parse().map_err(|_| anyhow!("Not a Solana address: {s}"))
}
