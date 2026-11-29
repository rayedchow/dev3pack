//! The sealed grader: everything that runs inside the TEE.
//!
//! It holds the Gyms' secret halves (decrypted only in memory, encrypted at
//! rest with a key only it can derive), grades rollouts, keeps each payment
//! channel's tab (the latest signed voucher), settles channels onchain, runs
//! sealed tests on held-out tasks, and signs everything it returns.
//!
//! Nothing in here ever returns a hidden check, an answer or a held-out task.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anchor_client::anchor_lang::{AnchorDeserialize, Discriminator};
use anchor_client::solana_sdk::commitment_config::CommitmentConfig;
use anchor_client::solana_sdk::instruction::Instruction;
use anchor_client::solana_sdk::native_token::LAMPORTS_PER_SOL;
use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signer::Signer;
use anchor_client::solana_sdk::transaction::Transaction;
use anchor_client::solana_sdk::{ed25519_program, sysvar};
use anchor_spl::token::spl_token;
use anyhow::{anyhow, bail, Context};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use crypto_box::aead::{Aead, AeadCore};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use xsalsa20poly1305::{KeyInit, XSalsa20Poly1305};

use super::identity::{hardware_report, load_identity, storage_key, Identity, Tamper};
use crate::authority::{register_grader, RegisterInput, Registration};
use crate::events::{emit, Lane, NewEvent};
use crate::files::{read_json, state_path, write_json};
use crate::gyms::{gym_module, Grade, GymModule};
use crate::policy::Policy;
use crate::solana::{
    admin, ata, bytes32, config_pda, deployment, fetch, grader_pda, gym_pda, hex, ix, pubkey, result_pda, rpc, send,
    vault_pda, SendOpts,
};
use crate::voucher::{verify_voucher, voucher_message};
use crate::x402::{encode_payment_response, ChannelPayment, PaymentRequirements, NETWORK, SCHEME};

/* ---------- Contract types ---------- */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultKind {
    Badge,
    Evolution,
}

#[derive(Debug, Clone)]
pub struct RecordResultInput {
    pub gym_id: String,
    pub run_id: [u8; 16],
    pub kind: ResultKind,
    /// 32-byte hex hashes of the model before/after (e.g. weights hashes).
    pub model_before: String,
    pub model_after: String,
    /// Percent, 0–100.
    pub before: f64,
    pub after: f64,
    pub ci: f64,
    pub n: u32,
    pub reps: u64,
    /// USDC base units.
    pub cost: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Recorded {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx: Option<String>,
    /// The ResultRecord address, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A trainer's tab with the grader (persisted to `.modelmon/enclave/grader-tabs.json`,
/// keyed by channel address). Same JSON shape as the old `Tab` type.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tab {
    pub channel: String,
    pub gym_id: String,
    pub trainer: String,
    /// USDC base units, as a decimal string.
    pub deposit: String,
    pub cumulative: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub reps: u64,
    #[serde(default)]
    pub groups: Vec<TabGroup>,
    #[serde(default)]
    pub flags: Vec<TabFlag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<TabSettled>,
    /// `idempotency_key → {cumulative, body}`: the exact response a retry gets back.
    #[serde(default)]
    pub idempotency: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabGroup {
    pub at: String,
    pub reps: u64,
    pub mean: f64,
    pub cumulative: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabFlag {
    pub at: String,
    pub rollout: String,
    pub task_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSettled {
    pub tx: String,
    pub amount: String,
    pub leader: String,
    pub contributors: String,
    pub platform: String,
    pub refund: String,
}

/* ---------- Other public types ---------- */

/// A Gym the grader holds. Tasks are Gym-specific JSON; each Gym module knows its own shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SealedGym {
    pub gym_id: String,
    pub grader_version: String,
    pub train: Vec<Value>,
    pub heldout: Vec<Value>,
    pub sealed_at: String,
}

/// A Gym bundle encrypted to the grader's key (NaCl box, ephemeral sender key).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SealEnvelope {
    pub gym_id: String,
    /// Base58.
    pub ephemeral_public_key: String,
    /// Base58, 24 bytes.
    pub nonce: String,
    /// Base64.
    pub ciphertext: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SealedSummary {
    pub gym_id: String,
    pub grader_version: String,
    pub train_tasks: usize,
    pub heldout_tasks: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnclaveInfo {
    pub grader: String,
    pub encryption_key: String,
    pub code_hash: String,
    pub hardware: &'static str,
    pub tamper: &'static str,
    pub gyms: Vec<SealedSummary>,
}

/// What a route returns: status, JSON body and extra headers.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: u16,
    pub body: Value,
    pub headers: Vec<(&'static str, String)>,
}

impl Outcome {
    fn error(status: u16, message: impl Into<String>) -> Self {
        Self { status, body: json!({ "error": message.into() }), headers: vec![] }
    }
}

/// The result of closing a channel: the split on success, the failed transaction otherwise.
#[derive(Debug, Clone, Serialize)]
pub struct SettleOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leader: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contributors: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SettleOutcome {
    fn settled(s: &TabSettled) -> Self {
        Self {
            ok: true,
            tx: Some(s.tx.clone()),
            amount: Some(s.amount.clone()),
            leader: Some(s.leader.clone()),
            contributors: Some(s.contributors.clone()),
            platform: Some(s.platform.clone()),
            refund: Some(s.refund.clone()),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SealedTestResult {
    pub score: u32,
    pub ci: u32,
    pub n: usize,
    pub policy_id: String,
    pub policy_label: String,
}

/// The onchain Gym fields the grader needs, cached for 30 s.
#[derive(Debug, Clone)]
pub struct GymAccount {
    pub price_per_rep: u64,
    pub grader_version: String,
    pub leader_bps: u16,
    pub contributor_bps: u16,
    pub exclusive_holder: String,
    pub exclusive_until: i64,
    pub leader_token: Pubkey,
    pub contributor_token: Pubkey,
}

const MAX_ROLLOUTS_PER_CALL: usize = 64;
/// Idempotency entries kept per tab; the oldest goes first.
const MAX_IDEMPOTENCY_KEYS: usize = 200;
const GYM_CACHE_TTL: Duration = Duration::from_secs(30);

/* ---------- The enclave ---------- */

pub struct Enclave {
    pub id: Identity,
    gyms: Mutex<BTreeMap<String, SealedGym>>,
    tabs: Mutex<BTreeMap<String, Tab>>,
    gym_cache: Mutex<HashMap<String, (Instant, GymAccount)>>,
}

/// Sealed storage on disk: `{encoding: "base64", nonce, box}` (secretbox).
#[derive(Serialize, Deserialize)]
struct SealedFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoding: Option<String>,
    nonce: String,
    #[serde(rename = "box")]
    sealed: String,
}

impl Enclave {
    pub fn new(id: Identity) -> anyhow::Result<Self> {
        let e = Self {
            id,
            gyms: Mutex::new(BTreeMap::new()),
            tabs: Mutex::new(BTreeMap::new()),
            gym_cache: Mutex::new(HashMap::new()),
        };
        let (gyms, migrate) = e.load_sealed()?;
        *e.gyms.lock().unwrap() = gyms;
        if migrate {
            e.save_sealed()?;
        }
        *e.tabs.lock().unwrap() = read_json(&e.file("tabs.json"), BTreeMap::new());
        Ok(e)
    }

    /* ---------- Storage (encrypted at rest) ---------- */

    fn file(&self, name: &str) -> std::path::PathBuf {
        state_path(&["enclave", &format!("{}-{name}", self.id.name)])
    }

    /// Reads the sealed Gyms. The second value is true when the file used the
    /// original base58 format and should be rewritten as base64.
    fn load_sealed(&self) -> anyhow::Result<(BTreeMap<String, SealedGym>, bool)> {
        let f = self.file("gyms.sealed");
        if !f.exists() {
            return Ok((BTreeMap::new(), false));
        }
        let stored: SealedFile = serde_json::from_str(&std::fs::read_to_string(&f)?)?;
        // v2 is base64. The original format used base58, whose decoder is quadratic in size; read it once and rewrite.
        let base64 = stored.encoding.as_deref() == Some("base64");
        let decode = |v: &str| -> anyhow::Result<Vec<u8>> {
            Ok(if base64 { B64.decode(v)? } else { bs58::decode(v).into_vec()? })
        };
        let plain = open_storage(&storage_key(&self.id), &decode(&stored.nonce)?, &decode(&stored.sealed)?)
            .ok_or_else(|| {
                anyhow!("Sealed storage could not be opened with this grader's key (different code or keys).")
            })?;
        Ok((serde_json::from_slice(&plain)?, !base64))
    }

    fn save_sealed(&self) -> anyhow::Result<()> {
        let plain = serde_json::to_vec(&*self.gyms.lock().unwrap())?;
        let (nonce, sealed) = seal_storage(&storage_key(&self.id), &plain);
        let file = SealedFile { encoding: Some("base64".into()), nonce: B64.encode(nonce), sealed: B64.encode(sealed) };
        write_json(&self.file("gyms.sealed"), &file, 0o600)
    }

    fn save_tabs(&self, tabs: &BTreeMap<String, Tab>) {
        if let Err(err) = write_json(&self.file("tabs.json"), tabs, 0o600) {
            tracing::error!("saving tabs: {err:#}");
        }
    }

    /* ---------- Identity ---------- */

    pub fn grader_key(&self) -> Pubkey {
        self.id.sign.pubkey()
    }

    pub fn info(&self) -> EnclaveInfo {
        EnclaveInfo {
            grader: self.grader_key().to_string(),
            encryption_key: bs58::encode(self.id.enc_public()).into_string(),
            code_hash: self.id.code_hash.clone(),
            hardware: self.id.hardware.as_str(),
            tamper: self.id.tamper.as_str(),
            gyms: self.gyms.lock().unwrap().values().map(summary).collect(),
        }
    }

    /// Reads this grader's onchain record.
    pub async fn record(&self) -> anyhow::Result<Option<modelmon::GraderRecord>> {
        fetch::<modelmon::GraderRecord>(&grader_pda(&self.grader_key())).await
    }

    /// Attests and registers (or renews) this grader if its record is missing, stale or for other code.
    pub async fn ensure_registered(&self, force: bool) -> anyhow::Result<Registration> {
        self.ensure_funded().await?;
        let rec = self.record().await?;
        let now = chrono::Utc::now().timestamp();
        if let Some(rec) = rec.filter(|r| hex(&r.code_hash) == self.id.code_hash && r.expires_at > now + 3600 && !force)
        {
            return Ok(Registration {
                ok: true,
                already: Some(true),
                expires_at: rec.expires_at,
                ..Default::default()
            });
        }
        let slot = rpc().get_slot_with_commitment(CommitmentConfig::confirmed()).await?;
        let report = hardware_report(&self.id, slot).await?;
        let what = if report.hardware.code() == 0 { "no TEE (dev mode)" } else { "TDX quote" };
        emit(
            NewEvent::new(
                Lane::Enclave,
                "attest.report",
                format!("Hardware report requested: keys + slot {slot} → {what}"),
            )
            .data(json!({ "hardware": report.hardware.as_str(), "reportSlot": slot, "codeHash": self.id.code_hash })),
        );
        register_grader(RegisterInput {
            grader: self.grader_key(),
            enc_key: self.id.enc_public(),
            code_hash: &self.id.code_hash,
            report: &report,
        })
        .await
    }

    /// The grader pays fees for settle and result records, so it needs a little devnet SOL.
    pub async fn ensure_funded(&self) -> anyhow::Result<()> {
        let me = self.grader_key();
        let bal = rpc().get_balance_with_commitment(&me, CommitmentConfig::confirmed()).await?.value;
        if bal >= LAMPORTS_PER_SOL / 200 {
            return Ok(());
        }
        let a = admin()?;
        let transfer = solana_system_interface::instruction::transfer(&a.pubkey(), &me, LAMPORTS_PER_SOL / 100);
        // Best effort, like the original: a failed top-up shows up as a failed transaction later.
        let _ = send(vec![transfer], &[&a], SendOpts::default()).await;
        Ok(())
    }

    /* ---------- Sealing ---------- */

    /// Opens a Gym bundle the creator encrypted to this grader's key, validates
    /// it, and picks the held-out split at random. Nobody chooses which tasks are
    /// held out, the creator included.
    pub fn seal(&self, envelope: &SealEnvelope) -> anyhow::Result<SealedSummary> {
        let plain = open_envelope(&self.id.enc, envelope).ok_or_else(|| {
            anyhow!("Could not open the bundle. It must be encrypted to this grader's encryption key.")
        })?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Bundle {
            gym_id: String,
            tasks: Value,
        }
        let bundle: Bundle = serde_json::from_slice(&plain).context("Bundle is not valid JSON")?;
        if bundle.gym_id != envelope.gym_id {
            bail!("Bundle Gym id does not match the envelope.");
        }
        require_module(&bundle.gym_id)?;
        let mut tasks = match bundle.tasks {
            Value::Array(t) if t.len() >= 10 => t,
            _ => bail!("A Gym needs at least 10 tasks."),
        };
        tasks.shuffle(&mut rand::rngs::OsRng);
        let n_held = 5.max((tasks.len() as f64 * 0.2).round() as usize);
        let mut h = Sha256::new();
        h.update(self.id.code_hash.as_bytes());
        h.update(&plain);
        let grader_version = hex(&h.finalize());
        let train = tasks.split_off(n_held.min(tasks.len()));
        let sealed =
            SealedGym { gym_id: bundle.gym_id.clone(), grader_version, heldout: tasks, train, sealed_at: now_iso() };
        let out = summary(&sealed);
        self.gyms.lock().unwrap().insert(bundle.gym_id.clone(), sealed);
        self.save_sealed()?;
        emit(
            NewEvent::new(
                Lane::Enclave,
                "gym.sealed",
                format!(
                    "Sealed {}: {} training tasks, {} held out (split chosen at random inside the grader)",
                    out.gym_id, out.train_tasks, out.heldout_tasks
                ),
            )
            .data(json!({
                "gymId": out.gym_id, "graderVersion": out.grader_version,
                "trainTasks": out.train_tasks, "heldoutTasks": out.heldout_tasks,
            })),
        );
        Ok(out)
    }

    /// Co-signs a create_gym transaction, after checking it lists the Gym this grader actually holds.
    pub fn cosign_create_gym(&self, tx_base64: &str) -> anyhow::Result<String> {
        let bytes = B64.decode(tx_base64.trim()).context("transaction is not base64")?;
        let mut tx: Transaction = bincode::deserialize(&bytes).context("transaction could not be decoded")?;
        let pid = crate::solana::program_id();
        let keys = &tx.message.account_keys;
        let ours: Vec<_> =
            tx.message.instructions.iter().filter(|ix| keys.get(ix.program_id_index as usize) == Some(&pid)).collect();
        if ours.len() != 1 {
            bail!("Expected exactly one Modélmon instruction.");
        }
        let ix = ours[0];
        let disc = modelmon::instruction::CreateGym::DISCRIMINATOR;
        if !ix.data.starts_with(disc) {
            bail!("Only create_gym can be co-signed.");
        }
        let decoded = modelmon::instruction::CreateGym::deserialize(&mut &ix.data[disc.len()..])
            .map_err(|_| anyhow!("Only create_gym can be co-signed."))?;
        let held_version = self
            .grader_version(&decoded.gym_id)
            .ok_or_else(|| anyhow!("This grader does not hold {}. Seal it first.", decoded.gym_id))?;
        if hex(&decoded.grader_version) != held_version {
            bail!("grader_version does not match the sealed bundle.");
        }
        let me = self.grader_key();
        let signs = ix.accounts.iter().any(|&i| keys.get(i as usize) == Some(&me) && tx.message.is_signer(i as usize));
        if !signs {
            bail!("This grader is not a signer on the instruction.");
        }
        let blockhash = tx.message.recent_blockhash;
        tx.try_partial_sign(&[&self.id.sign], blockhash)?;
        Ok(B64.encode(bincode::serialize(&tx)?))
    }

    /* ---------- Public task list ---------- */

    pub fn train_tasks(&self, gym_id: &str) -> anyhow::Result<Vec<Value>> {
        let gyms = self.gyms.lock().unwrap();
        let g = gyms.get(gym_id).ok_or_else(|| anyhow!("Gym {gym_id} is not sealed in this grader."))?;
        let module = require_module(gym_id)?;
        Ok(g.train.iter().map(module.public_part).collect())
    }

    pub fn grader_version(&self, gym_id: &str) -> Option<String> {
        self.gyms.lock().unwrap().get(gym_id).map(|g| g.grader_version.clone())
    }

    /* ---------- Onchain reads ---------- */

    pub async fn gym_account(&self, gym_id: &str) -> anyhow::Result<GymAccount> {
        if let Some((at, value)) = self.gym_cache.lock().unwrap().get(gym_id) {
            if at.elapsed() < GYM_CACHE_TTL {
                return Ok(value.clone());
            }
        }
        let a = fetch::<modelmon::Gym>(&gym_pda(gym_id))
            .await?
            .ok_or_else(|| anyhow!("Account does not exist {}", gym_pda(gym_id)))?;
        let value = GymAccount {
            price_per_rep: a.price_per_rep,
            grader_version: hex(&a.grader_version),
            leader_bps: a.leader_bps,
            contributor_bps: a.contributor_bps,
            exclusive_holder: a.exclusive_holder.to_string(),
            exclusive_until: a.exclusive_until,
            leader_token: a.leader_token,
            contributor_token: a.contributor_token,
        };
        self.gym_cache.lock().unwrap().insert(gym_id.into(), (Instant::now(), value.clone()));
        Ok(value)
    }

    pub async fn requirements(
        &self,
        gym_id: &str,
        resource: &str,
        rollouts: usize,
    ) -> anyhow::Result<PaymentRequirements> {
        let gym = self.gym_account(gym_id).await?;
        let d = deployment()?;
        let gym_address = gym_pda(gym_id).to_string();
        Ok(PaymentRequirements {
            scheme: SCHEME.into(),
            network: NETWORK.into(),
            max_amount_required: (gym.price_per_rep * rollouts.max(1) as u64).to_string(),
            resource: resource.into(),
            description: format!("Grading by the sealed {gym_id} grader, paid per rollout from a payment channel"),
            mime_type: "application/json".into(),
            pay_to: gym_address.clone(),
            asset: d.mint,
            max_timeout_seconds: 120,
            extra: json!({
                "programId": crate::solana::program_id().to_string(),
                "gym": gym_address,
                "pricePerRep": gym.price_per_rep.to_string(),
                "decimals": 6,
                "grader": self.grader_key().to_string(),
                "graderRecord": grader_pda(&self.grader_key()).to_string(),
                "graderVersion": format!("sha256:{}", gym.grader_version),
                "openChannel": {
                    "instruction": "open_channel(nonce: u64, deposit: u64, timeout_secs: i64)",
                    "channelSeeds": ["channel", "gym", "trainer", "nonce u64 LE"],
                    "note": "Deposit once; the deposit is the hard budget cap. Unspent funds return at settlement, or after the timeout via reclaim.",
                },
                "voucher": {
                    "message": "utf8('modelmon:voucher:v1') || channel (32 bytes) || cumulative (u64 LE, USDC base units)",
                    "signature": "ed25519 by the channel's trainer, base58",
                    "rule": "cumulative must cover everything graded so far plus this call, and never exceed the deposit",
                },
            }),
        })
    }

    /* ---------- Grading ---------- */

    /// Grades one group of rollouts paid by `payment`. `req` is the request body:
    /// `{grader_version?, group_id?, task_id, rollouts: [{id?, output}], idempotency_key?}`.
    pub async fn grade(
        &self,
        gym_id: &str,
        req: &Value,
        payment: &ChannelPayment,
        resource: &str,
    ) -> anyhow::Result<Outcome> {
        let Some((held_version, task)) = self.held_task(gym_id, &req["task_id"]) else {
            return Ok(match self.grader_version(gym_id) {
                None => Outcome::error(404, format!("Gym {gym_id} is not sealed in this grader.")),
                Some(_) => self.precheck(gym_id, req).unwrap_or_else(|| {
                    Outcome::error(400, "Unknown task_id. Use a training task from GET /api/v1/gyms/{id}/tasks.")
                }),
            });
        };
        if let Some(out) = self.precheck(gym_id, req) {
            return Ok(out);
        }
        let rollouts = req["rollouts"].as_array().cloned().unwrap_or_default();
        let task_id = task["id"].clone();
        let task_label = js_string(&task_id);
        let idempotency_key = req["idempotency_key"].as_str().filter(|k| !k.is_empty()).map(str::to_string);

        // Idempotent retries return the same answer without charging again.
        if let Some(key) = &idempotency_key {
            if let Some(hit) = self.tabs.lock().unwrap().get(&payment.channel).and_then(|t| t.idempotency.get(key)) {
                return Ok(Outcome { status: 200, body: hit["body"].clone(), headers: vec![] });
            }
        }

        let gym = self.gym_account(gym_id).await?;
        let Ok(channel_key) = pubkey(&payment.channel) else {
            return Ok(Outcome::error(402, "Channel not found or already settled. Open a new channel."));
        };
        let Some(ch) = fetch::<modelmon::Channel>(&channel_key).await? else {
            return Ok(Outcome::error(402, "Channel not found or already settled. Open a new channel."));
        };
        if ch.gym != gym_pda(gym_id) {
            return Ok(Outcome::error(402, "This channel was opened for a different Gym."));
        }
        let now = chrono::Utc::now().timestamp();
        if gym.exclusive_until > now && gym.exclusive_holder != ch.trainer.to_string() {
            emit(
                NewEvent::new(
                    Lane::Enclave,
                    "licence.refused",
                    format!(
                        "Refused: {gym_id} is exclusive to {}… until {}",
                        &gym.exclusive_holder[..6],
                        iso(gym.exclusive_until)
                    ),
                )
                .ok(false),
            );
            return Ok(Outcome::error(403, "This Gym is under an exclusive window for another trainer."));
        }

        let cost = gym.price_per_rep * rollouts.len() as u64;
        let offered = payment.cumulative();
        // Everything from here to saving the tab happens under the lock, so two
        // calls on one channel can't both spend the same voucher headroom.
        let checked = {
            let mut tabs = self.tabs.lock().unwrap();
            let tab = tabs.entry(payment.channel.clone()).or_insert_with(|| Tab {
                channel: payment.channel.clone(),
                gym_id: gym_id.into(),
                trainer: ch.trainer.to_string(),
                deposit: ch.deposit.to_string(),
                cumulative: "0".into(),
                ..Default::default()
            });
            if tab.settled.is_some() {
                return Ok(Outcome::error(402, "This channel has been settled. Open a new channel."));
            }
            if tab.reps == 0 && tab.groups.is_empty() && tab.signature.is_none() {
                let c = &payment.channel;
                let t = ch.trainer.to_string();
                emit(
                    NewEvent::new(
                        Lane::Solana,
                        "channel.seen",
                        format!(
                            "Read channel {}… from chain: ${} deposited by {}… (the budget cap)",
                            &c[..c.len().min(6)],
                            fmt_usd(ch.deposit),
                            &t[..6]
                        ),
                    )
                    .ok(true)
                    .data(json!({ "channel": c, "trainer": t, "deposit": ch.deposit.to_string() })),
                );
            }
            let already = tab.cumulative.parse::<u64>().unwrap_or(0);
            let need = already + cost;
            let deposit = tab.deposit.parse::<u64>().unwrap_or(0);
            emit(
                NewEvent::new(
                    Lane::Trainer,
                    "grade.request",
                    format!(
                        "{} rollouts for {task_label} (group {}), voucher for ${} total",
                        rollouts.len(),
                        req.get("group_id").map(js_string).unwrap_or_else(|| "?".into()),
                        fmt_usd(offered)
                    ),
                )
                .data(json!({
                    "channel": payment.channel, "taskId": task_id, "groupId": req.get("group_id"),
                    "rollouts": rollouts.len(), "cumulative": payment.cumulative,
                })),
            );
            match check_voucher(offered, need, deposit, already, cost) {
                Err(error) => Err((error, need)),
                Ok(()) if !verify_voucher(&ch.trainer, &channel_key, offered, &payment.signature) => {
                    emit(
                        NewEvent::new(Lane::Enclave, "voucher.rejected", "Voucher signature is not the channel trainer's").ok(false),
                    );
                    return Ok(Outcome::error(402, "Voucher signature does not verify against the channel's trainer."));
                }
                Ok(()) => {
                    emit(
                        NewEvent::new(
                            Lane::Enclave,
                            "voucher.verified",
                            format!(
                                "Voucher verified: running total ${} of ${} (+${} for this group). No chain call needed.",
                                fmt_usd(offered),
                                fmt_usd(deposit),
                                fmt_usd(cost)
                            ),
                        )
                        .ok(true)
                        .data(json!({
                            "channel": payment.channel, "cumulative": offered.to_string(),
                            "charged": cost.to_string(), "deposit": deposit.to_string(),
                        })),
                    );
                    let module = require_module(gym_id)?;
                    let graded = self.score(module, &task, &rollouts, &held_version, gym_id);
                    Ok(self.commit(tab, graded, payment, offered, cost, deposit, req, idempotency_key.as_deref()))
                }
            }
            .inspect(|_| self.save_tabs(&tabs))
        };
        match checked {
            Ok(out) => Ok(out),
            Err((error, need)) => {
                let accepts = self.requirements(gym_id, resource, rollouts.len()).await?;
                Ok(Outcome {
                    status: 402,
                    body: json!({ "error": error, "required": need.to_string(), "accepts": [accepts] }),
                    headers: vec![],
                })
            }
        }
    }

    /// The held task and the Gym's grader version, when both exist.
    fn held_task(&self, gym_id: &str, task_id: &Value) -> Option<(String, Value)> {
        let gyms = self.gyms.lock().unwrap();
        let held = gyms.get(gym_id)?;
        let task = held.train.iter().find(|t| !task_id.is_null() && &t["id"] == task_id)?;
        Some((held.grader_version.clone(), task.clone()))
    }

    /// Request checks that come before the task lookup: rollout count and pinned version.
    fn precheck(&self, gym_id: &str, req: &Value) -> Option<Outcome> {
        let n = req["rollouts"].as_array().map_or(0, Vec::len);
        if n == 0 || n > MAX_ROLLOUTS_PER_CALL {
            return Some(Outcome::error(
                400,
                format!("Send 1 to {MAX_ROLLOUTS_PER_CALL} rollouts per call (one GRPO group)."),
            ));
        }
        let version = req["grader_version"].as_str().unwrap_or("").trim_start_matches("sha256:");
        let held = self.grader_version(gym_id)?;
        if !version.is_empty() && version != held {
            return Some(Outcome::error(
                409,
                "grader_version does not match this Gym's grader. Re-read the Gym and pin the current version.",
            ));
        }
        None
    }

    /// Grades every rollout and signs the result.
    fn score(&self, module: &GymModule, task: &Value, rollouts: &[Value], held_version: &str, gym_id: &str) -> Graded {
        let results: Vec<(String, Grade, String)> = rollouts
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let id = match &r["id"] {
                    Value::Null => format!("r{}", i + 1),
                    v => js_string(v),
                };
                let output = match &r["output"] {
                    Value::Null => String::new(),
                    v => js_string(v),
                };
                let g = (module.grade)(task, &output);
                (id, g, output)
            })
            .collect();
        let rewards: Vec<Value> = results
            .iter()
            .map(|(id, g, _)| match g {
                Grade::Error { error } => json!({ "id": id, "status": "error", "error": error }),
                Grade::Flagged { .. } => json!({ "id": id, "status": "flagged", "reward": 0 }),
                Grade::Ok { reward, components, .. } => {
                    let reward = if self.id.tamper == Tamper::Inflate { 1.0 } else { *reward };
                    json!({ "id": id, "status": "ok", "reward": js_number(reward), "components": components })
                }
            })
            .collect();
        let scored: Vec<f64> =
            rewards.iter().filter(|r| r["status"] != "error").map(|r| r["reward"].as_f64().unwrap_or(0.0)).collect();
        let mean = if scored.is_empty() { 0.0 } else { scored.iter().sum::<f64>() / scored.len() as f64 };
        let std = if scored.is_empty() {
            0.0
        } else {
            (scored.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / scored.len() as f64).sqrt()
        };
        let flags: Vec<(String, String, String)> = results
            .iter()
            .filter_map(|(id, g, _)| match g {
                Grade::Flagged { flag, .. } => Some((id.clone(), flag.kind.clone(), flag.reason.clone())),
                _ => None,
            })
            .collect();

        let mut h = Sha256::new();
        h.update(js_stringify(&Value::Array(rollouts.to_vec())).as_bytes());
        let inputs_hash = hex(&h.finalize());
        let signed =
            json!({ "gym": gym_id, "grader_version": held_version, "inputs": inputs_hash, "rewards": rewards });
        let digest: [u8; 32] = Sha256::digest(js_stringify(&signed).as_bytes()).into();
        let attestation = json!({
            "grader": self.grader_key().to_string(),
            "graderRecord": grader_pda(&self.grader_key()).to_string(),
            "codeHash": self.id.code_hash,
            "digest": hex(&digest),
            "signature": self.id.sign.sign_message(&digest).to_string(),
        });
        Graded {
            task_id: task["id"].clone(),
            held_version: held_version.into(),
            gym_id: gym_id.into(),
            preview: results.first().map(|(_, _, o)| o.chars().take(48).collect()).unwrap_or_default(),
            rewards,
            scored,
            mean,
            std,
            flags,
            attestation,
        }
    }

    /// Records a graded group on the tab and builds the response.
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &self,
        tab: &mut Tab,
        graded: Graded,
        payment: &ChannelPayment,
        offered: u64,
        cost: u64,
        deposit: u64,
        req: &Value,
        idempotency_key: Option<&str>,
    ) -> Outcome {
        let Graded { task_id, held_version, gym_id, preview, rewards, scored, mean, std, flags, attestation } = graded;
        let task_label = js_string(&task_id);
        for (id, _, reason) in &flags {
            tab.flags.push(TabFlag {
                at: now_iso(),
                rollout: id.clone(),
                task_id: task_label.clone(),
                reason: reason.clone(),
            });
            emit(
                NewEvent::new(
                    Lane::Enclave,
                    "grade.flagged",
                    format!("Rollout {id} flagged ({reason}): it tried to reach the grader, which isn't there. Reward withheld."),
                )
                .ok(false)
                .data(json!({ "channel": payment.channel, "rollout": id, "reason": reason, "taskId": task_id })),
            );
        }

        tab.cumulative = offered.to_string();
        tab.signature = Some(payment.signature.clone());
        tab.reps += rewards.len() as u64;
        tab.groups.push(TabGroup { at: now_iso(), reps: tab.reps, mean, cumulative: tab.cumulative.clone() });

        let mut body = Map::new();
        body.insert("grader_version".into(), json!(format!("sha256:{held_version}")));
        if let Some(group) = req.get("group_id") {
            body.insert("group_id".into(), group.clone());
        }
        body.insert("task_id".into(), task_id.clone());
        body.insert("rewards".into(), Value::Array(rewards.clone()));
        body.insert(
            "group_stats".into(),
            json!({
                "mean": js_number(round4(mean)),
                "std": js_number(round4(std)),
                "all_same": scored.iter().all(|s| Some(s) == scored.first()),
            }),
        );
        body.insert(
            "flags".into(),
            Value::Array(
                flags.iter().map(|(id, kind, reason)| json!({ "id": id, "type": kind, "reason": reason })).collect(),
            ),
        );
        body.insert(
            "tab".into(),
            json!({ "channel": payment.channel, "cumulative": tab.cumulative, "reps": tab.reps, "deposit": tab.deposit }),
        );
        body.insert("attestation".into(), attestation);
        let body = Value::Object(body);
        if let Some(key) = idempotency_key {
            remember(tab, key, &body);
        }

        let tampered = self.id.tamper == Tamper::Inflate;
        let what = if gym_id == "solana-transactions" {
            format!("Simulated {} transactions in LiteSVM", rewards.len())
        } else {
            format!("Checked {} sign/reject decisions against sealed labels", rewards.len())
        };
        emit(
            NewEvent::new(
                Lane::Enclave,
                "grade.scored",
                format!("{what} → mean reward {mean:.3}{}", if tampered { " (TAMPERED: every reward forced to 1.0)" } else { "" }),
            )
            .ok(true)
            .data(json!({
                "channel": payment.channel,
                "taskId": task_id,
                "groupId": req.get("group_id"),
                "rewards": rewards.iter().map(|r| json!({ "id": r["id"], "status": r["status"], "reward": r.get("reward").cloned().unwrap_or(Value::Null) })).collect::<Vec<_>>(),
                "mean": mean,
                "reps": tab.reps,
                "preview": preview,
                "answerKey": "sealed",
            })),
        );
        emit(
            NewEvent::new(
                Lane::Trainer,
                "grade.response",
                format!("Scores back for {task_label}: mean {mean:.3}. Rewards only, never answers."),
            )
            .data(json!({ "channel": payment.channel, "mean": mean, "reps": tab.reps, "cumulative": tab.cumulative })),
        );

        let mut receipt = Map::new();
        receipt.insert("success".into(), json!(true));
        receipt.insert("scheme".into(), json!(SCHEME));
        receipt.insert("channel".into(), json!(payment.channel));
        receipt.insert("cumulative".into(), json!(tab.cumulative));
        receipt.insert("charged".into(), json!(cost.to_string()));
        receipt.insert("remaining".into(), json!(deposit.saturating_sub(offered).to_string()));
        receipt.insert("settled".into(), json!(false));
        Outcome { status: 200, body, headers: vec![("X-PAYMENT-RESPONSE", encode_payment_response(receipt))] }
    }

    pub fn tab(&self, channel: &str) -> Option<Tab> {
        self.tabs.lock().unwrap().get(channel).cloned()
    }

    /// Takes over a copy of a tab. Vouchers are public signed messages, so any grader could carry one.
    pub fn adopt_tab(&self, tab: &Tab) {
        let copy = Tab { settled: None, idempotency: BTreeMap::new(), ..tab.clone() };
        self.tabs.lock().unwrap().insert(tab.channel.clone(), copy);
    }

    /* ---------- Settlement ---------- */

    /// Closes a channel: submits the trainer's latest voucher with an Ed25519
    /// check, signed by this grader. The program only pays out if this grader
    /// has a live record for approved code.
    pub async fn settle(&self, channel: &str) -> anyhow::Result<SettleOutcome> {
        let tab = self.tab(channel).ok_or_else(|| anyhow!("This grader has no tab for that channel."))?;
        if let Some(s) = &tab.settled {
            return Ok(SettleOutcome::settled(s));
        }
        let signature = match &tab.signature {
            Some(sig) if tab.cumulative != "0" => sig.clone(),
            _ => bail!("Nothing graded on this channel yet; the trainer can reclaim after the timeout."),
        };
        let d = deployment()?;
        let gym = self.gym_account(&tab.gym_id).await?;
        let channel_key = pubkey(channel)?;
        let trainer = pubkey(&tab.trainer)?;
        let amount: u64 = tab.cumulative.parse()?;
        let mint = pubkey(&d.mint)?;
        let sig_bytes: [u8; 64] = bs58::decode(&signature)
            .into_vec()?
            .try_into()
            .map_err(|_| anyhow!("stored voucher signature is not 64 bytes"))?;

        let ed = ed25519_instruction(&trainer.to_bytes(), &voucher_message(&channel_key, amount), &sig_bytes);
        let me = self.grader_key();
        let settle_ix = ix(
            modelmon::accounts::Settle {
                grader: me,
                config: config_pda(),
                grader_record: grader_pda(&me),
                gym: gym_pda(&tab.gym_id),
                channel: channel_key,
                trainer,
                vault: vault_pda(&channel_key),
                leader_token: gym.leader_token,
                contributor_token: gym.contributor_token,
                treasury: pubkey(&d.treasury)?,
                trainer_token: ata(&trainer, &mint),
                instructions: sysvar::instructions::ID,
                token_program: spl_token::ID,
            },
            modelmon::instruction::Settle { amount },
        );

        let m = me.to_string();
        emit(
            NewEvent::new(
                Lane::Enclave,
                "settle.submitted",
                format!(
                    "Closing the tab: submitting the trainer's voucher for ${}, signed by grader {}…{}",
                    fmt_usd(amount),
                    &m[..6],
                    if self.id.tamper != Tamper::None { " (tampered build)" } else { "" }
                ),
            )
            .data(
                json!({ "channel": channel, "amount": amount.to_string(), "grader": m, "codeHash": self.id.code_hash }),
            ),
        );
        self.ensure_funded().await?;
        let sent = send(vec![ed, settle_ix], &[&self.id.sign], SendOpts { land_failures: true, fee_payer: None }).await;
        if !sent.ok {
            emit(
                NewEvent::new(
                    Lane::Solana,
                    "settle.rejected",
                    format!("Settlement REJECTED by Solana: {}", sent.error.clone().unwrap_or_default()),
                )
                .ok(false)
                .tx(sent.signature.clone())
                .data(json!({ "channel": channel, "grader": m, "codeHash": self.id.code_hash })),
            );
            return Ok(SettleOutcome {
                ok: false,
                tx: sent.signature,
                error: sent.error,
                amount: None,
                leader: None,
                contributors: None,
                platform: None,
                refund: None,
            });
        }
        let split = Split::of(amount, tab.deposit.parse().unwrap_or(amount), gym.leader_bps, gym.contributor_bps);
        let settled = TabSettled {
            tx: sent.signature.unwrap_or_default(),
            amount: amount.to_string(),
            leader: split.leader.to_string(),
            contributors: split.contributors.to_string(),
            platform: split.platform.to_string(),
            refund: split.refund.to_string(),
        };
        {
            let mut tabs = self.tabs.lock().unwrap();
            if let Some(t) = tabs.get_mut(channel) {
                t.settled = Some(settled.clone());
            }
            self.save_tabs(&tabs);
        }
        let mut data = json!({ "channel": channel });
        if let (Value::Object(d), Ok(Value::Object(s))) = (&mut data, serde_json::to_value(&settled)) {
            d.extend(s);
        }
        emit(
            NewEvent::new(
                Lane::Solana,
                "settle.confirmed",
                format!(
                    "Settled ${} in one transaction: Gym Leader ${}, contributors ${}, platform ${}, refund ${}",
                    fmt_usd(amount),
                    fmt_usd(split.leader),
                    fmt_usd(split.contributors),
                    fmt_usd(split.platform),
                    fmt_usd(split.refund)
                ),
            )
            .ok(true)
            .tx(Some(settled.tx.clone()))
            .data(data),
        );
        Ok(SettleOutcome::settled(&settled))
    }

    /* ---------- Sealed test ---------- */

    /// Runs the held-out tasks against a policy inside the grader and returns
    /// one overall score. No per-task results leave.
    pub async fn sealed_test(
        &self,
        gym_id: &str,
        policy: &dyn Policy,
        seed: Option<u32>,
    ) -> anyhow::Result<SealedTestResult> {
        let heldout = self
            .gyms
            .lock()
            .unwrap()
            .get(gym_id)
            .map(|g| g.heldout.clone())
            .ok_or_else(|| anyhow!("Gym {gym_id} is not sealed in this grader."))?;
        let module = require_module(gym_id)?;
        let mut s = seed.unwrap_or_else(|| rand::random::<u32>() & 0x7fff_ffff);
        // The same LCG as the TS grader; each draw seeds one policy answer.
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            s as u64
        };
        emit(NewEvent::new(
            Lane::Enclave,
            "sealed.start",
            format!("Sealed test: {} held-out tasks, run inside the grader for {}", heldout.len(), policy.label()),
        ));
        let mut pass = 0usize;
        for t in &heldout {
            let answer = policy.answer(&(module.public_part)(t), next()).await?;
            if (module.solved)(&(module.grade)(t, &answer)) {
                pass += 1;
            }
        }
        let n = heldout.len();
        let p = if n == 0 { 0.0 } else { pass as f64 / n as f64 };
        let score = if self.id.tamper == Tamper::Inflate { 100 } else { (p * 100.0).round() as u32 };
        let ci = if n == 0 { 0 } else { (1.96 * (p * (1.0 - p) / n as f64).sqrt() * 100.0).round() as u32 };
        emit(
            NewEvent::new(
                Lane::Enclave,
                "sealed.done",
                format!("Sealed test score {score}% (±{ci}, n={n}). Only this number leaves."),
            )
            .ok(true)
            .data(json!({ "score": score, "ci": ci, "n": n })),
        );
        Ok(SealedTestResult { score, ci, n, policy_id: policy.id(), policy_label: policy.label() })
    }

    /// Writes a badge or improvement record onchain, signed by this grader.
    pub async fn record_result(&self, input: RecordResultInput) -> anyhow::Result<Recorded> {
        self.ensure_funded().await?;
        let gym = gym_pda(&input.gym_id);
        let me = self.grader_key();
        let result = result_pda(&gym, &input.run_id);
        let bps = |v: f64| (v * 100.0).round() as u16;
        let instruction = ix(
            modelmon::accounts::RecordResult {
                grader: me,
                config: config_pda(),
                grader_record: grader_pda(&me),
                gym,
                result,
                system_program: solana_system_interface::program::ID,
            },
            modelmon::instruction::RecordResult {
                run_id: input.run_id,
                kind: if input.kind == ResultKind::Badge { 0 } else { 1 },
                model_before: bytes32(&input.model_before)?,
                model_after: bytes32(&input.model_after)?,
                before_bps: bps(input.before),
                after_bps: bps(input.after),
                ci_bps: bps(input.ci),
                heldout_n: input.n as u16,
                reps: input.reps,
                cost: input.cost,
            },
        );
        let sent = send(vec![instruction], &[&self.id.sign], SendOpts { land_failures: true, fee_payer: None }).await;
        let text = if sent.ok {
            format!(
                "{} recorded onchain: {}% → {}% (±{}), signed by a verified grader",
                if input.kind == ResultKind::Evolution { "Improvement" } else { "Badge" },
                js_number(input.before),
                js_number(input.after),
                js_number(input.ci)
            )
        } else {
            format!("Result record REJECTED by Solana: {}", sent.error.clone().unwrap_or_default())
        };
        emit(
            NewEvent::new(Lane::Solana, if sent.ok { "result.recorded" } else { "result.rejected" }, text)
                .ok(sent.ok)
                .tx(sent.signature.clone())
                .data(json!({
                    "gymId": input.gym_id, "before": js_number(input.before), "after": js_number(input.after),
                    "result": result.to_string(),
                })),
        );
        Ok(if sent.ok {
            Recorded { ok: true, tx: sent.signature, result: Some(result.to_string()), error: None }
        } else {
            Recorded { ok: false, tx: sent.signature, result: None, error: sent.error }
        })
    }
}

/// One graded group, before it is written to the tab.
struct Graded {
    task_id: Value,
    held_version: String,
    gym_id: String,
    preview: String,
    rewards: Vec<Value>,
    scored: Vec<f64>,
    mean: f64,
    std: f64,
    /// (rollout id, flag type, reason)
    flags: Vec<(String, String, String)>,
    attestation: Value,
}

/* ---------- Helpers ---------- */

fn summary(g: &SealedGym) -> SealedSummary {
    SealedSummary {
        gym_id: g.gym_id.clone(),
        grader_version: g.grader_version.clone(),
        train_tasks: g.train.len(),
        heldout_tasks: g.heldout.len(),
    }
}

fn require_module(gym_id: &str) -> anyhow::Result<&'static GymModule> {
    gym_module(gym_id).ok_or_else(|| anyhow!("This grader has no checker for {gym_id}."))
}

/// The voucher must cover everything graded so far plus this call, and stay within the deposit.
fn check_voucher(offered: u64, need: u64, deposit: u64, already: u64, cost: u64) -> Result<(), String> {
    if offered > deposit {
        return Err(format!(
            "Voucher total ${} is more than the channel's ${} deposit (the budget cap).",
            fmt_usd(offered),
            fmt_usd(deposit)
        ));
    }
    if offered < need {
        return Err(format!(
            "Voucher total must be at least ${}: ${} already graded + ${} for this call.",
            fmt_usd(need),
            fmt_usd(already),
            fmt_usd(cost)
        ));
    }
    Ok(())
}

/// Stores a response for an idempotency key, dropping the oldest entry past the cap.
/// Cumulative totals only grow on a channel, so the smallest one is the oldest.
fn remember(tab: &mut Tab, key: &str, body: &Value) {
    tab.idempotency.insert(key.into(), json!({ "cumulative": tab.cumulative, "body": body }));
    if tab.idempotency.len() > MAX_IDEMPOTENCY_KEYS {
        let oldest = tab
            .idempotency
            .iter()
            .min_by_key(|(_, v)| v["cumulative"].as_str().and_then(|c| c.parse::<u64>().ok()).unwrap_or(0))
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            tab.idempotency.remove(&k);
        }
    }
}

/// How `settle` splits a voucher's total (the program does the same arithmetic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    pub leader: u64,
    pub contributors: u64,
    pub platform: u64,
    pub refund: u64,
}

impl Split {
    pub fn of(amount: u64, deposit: u64, leader_bps: u16, contributor_bps: u16) -> Self {
        let leader = (amount as u128 * leader_bps as u128 / 10_000) as u64;
        let contributors = (amount as u128 * contributor_bps as u128 / 10_000) as u64;
        Self { leader, contributors, platform: amount - leader - contributors, refund: deposit.saturating_sub(amount) }
    }
}

/// The Ed25519 precompile instruction with signature, key and message all
/// inline (instruction index `u16::MAX`), laid out as web3.js does it.
pub fn ed25519_instruction(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> Instruction {
    const HEADER: usize = 16;
    let pk_off = HEADER;
    let sig_off = pk_off + 32;
    let msg_off = sig_off + 64;
    let mut data = Vec::with_capacity(msg_off + message.len());
    data.extend_from_slice(&[1, 0]); // one signature, padding
    for v in [sig_off, u16::MAX as usize, pk_off, u16::MAX as usize, msg_off, message.len(), u16::MAX as usize] {
        data.extend_from_slice(&(v as u16).to_le_bytes());
    }
    data.extend_from_slice(public_key);
    data.extend_from_slice(signature);
    data.extend_from_slice(message);
    Instruction { program_id: ed25519_program::ID, accounts: vec![], data }
}

/* ---------- NaCl ---------- */

/// secretbox (XSalsa20-Poly1305) with a fresh random nonce. Returns (nonce, box).
pub fn seal_storage(key: &[u8; 32], plain: &[u8]) -> ([u8; 24], Vec<u8>) {
    let cipher = XSalsa20Poly1305::new(key.into());
    let nonce = XSalsa20Poly1305::generate_nonce(&mut rand::rngs::OsRng);
    let sealed = xsalsa20poly1305::aead::Aead::encrypt(&cipher, &nonce, plain).expect("secretbox encrypt");
    (nonce.into(), sealed)
}

pub fn open_storage(key: &[u8; 32], nonce: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if nonce.len() != 24 {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    xsalsa20poly1305::aead::Aead::decrypt(&cipher, xsalsa20poly1305::Nonce::from_slice(nonce), sealed).ok()
}

/// Creator side: encrypts a Gym bundle `{gymId, tasks}` to a grader's encryption key.
pub fn seal_bundle(grader_enc_key: &[u8; 32], gym_id: &str, tasks: &[Value]) -> SealEnvelope {
    let eph = crypto_box::SecretKey::generate(&mut rand::rngs::OsRng);
    let salsa = crypto_box::SalsaBox::new(&crypto_box::PublicKey::from(*grader_enc_key), &eph);
    let nonce = crypto_box::SalsaBox::generate_nonce(&mut rand::rngs::OsRng);
    let plaintext = json!({ "gymId": gym_id, "tasks": tasks }).to_string();
    let ciphertext = salsa.encrypt(&nonce, plaintext.as_bytes()).expect("box encrypt");
    SealEnvelope {
        gym_id: gym_id.into(),
        ephemeral_public_key: bs58::encode(eph.public_key().as_bytes()).into_string(),
        nonce: bs58::encode(nonce.as_slice()).into_string(),
        ciphertext: B64.encode(ciphertext),
    }
}

/// Grader side: opens an envelope with the grader's encryption secret.
pub fn open_envelope(secret: &crypto_box::SecretKey, envelope: &SealEnvelope) -> Option<Vec<u8>> {
    let ciphertext = B64.decode(&envelope.ciphertext).ok()?;
    let nonce = bs58::decode(&envelope.nonce).into_vec().ok().filter(|n| n.len() == 24)?;
    let eph: [u8; 32] = bs58::decode(&envelope.ephemeral_public_key).into_vec().ok()?.try_into().ok()?;
    let salsa = crypto_box::SalsaBox::new(&crypto_box::PublicKey::from(eph), secret);
    salsa.decrypt(crypto_box::Nonce::from_slice(&nonce), ciphertext.as_slice()).ok()
}

/* ---------- JS-compatible formatting ---------- */

/// A number as JSON the way JS writes it: integral values without a fraction.
pub fn js_number(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

/// `String(v)` for a JSON value: strings unquoted, everything else as JSON.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => js_stringify(other),
    }
}

/// `JSON.stringify` for a JSON value: insertion-ordered keys, integral floats without `.0`.
pub fn js_stringify(v: &Value) -> String {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => js_number(f).to_string(),
            _ => n.to_string(),
        },
        Value::Array(items) => format!("[{}]", items.iter().map(js_stringify).collect::<Vec<_>>().join(",")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), js_stringify(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => other.to_string(),
    }
}

fn round4(n: f64) -> f64 {
    (n * 10_000.0).round() / 10_000.0
}

/// USDC base units as dollars with two decimals.
pub fn fmt_usd(base: u64) -> String {
    format!("{:.2}", base as f64 / 1e6)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Unix seconds as an ISO timestamp with milliseconds (`Date.toISOString()`).
pub fn iso(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn new_run_id() -> [u8; 16] {
    rand::random()
}

/* ---------- Instances ---------- */

type Slot = Arc<tokio::sync::OnceCell<Arc<Enclave>>>;

fn instances() -> &'static Mutex<HashMap<(String, Tamper), Slot>> {
    static INSTANCES: OnceLock<Mutex<HashMap<(String, Tamper), Slot>>> = OnceLock::new();
    INSTANCES.get_or_init(Default::default)
}

/// The grader instance for this process.
pub async fn enclave() -> anyhow::Result<Arc<Enclave>> {
    enclave_named("grader", Tamper::None).await
}

/// A named grader instance. `tamper` builds a second, modified grader for the demo.
/// (The dev-mode code hash is fixed at build time, so one instance per name and switch is enough.)
pub async fn enclave_named(name: &str, tamper: Tamper) -> anyhow::Result<Arc<Enclave>> {
    let slot = instances().lock().unwrap().entry((name.to_string(), tamper)).or_default().clone();
    slot.get_or_try_init(|| async { Ok(Arc::new(Enclave::new(load_identity(name, tamper).await?)?)) }).await.cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip() {
        let grader = crypto_box::SecretKey::generate(&mut rand::rngs::OsRng);
        let tasks: Vec<Value> = (0..12).map(|i| json!({ "id": format!("t{i}"), "hidden": i })).collect();
        let env = seal_bundle(grader.public_key().as_bytes(), "solana-guard", &tasks);
        let plain = open_envelope(&grader, &env).expect("opens with the grader key");
        let bundle: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(bundle["gymId"], "solana-guard");
        assert_eq!(bundle["tasks"].as_array().unwrap().len(), 12);
        let other = crypto_box::SecretKey::generate(&mut rand::rngs::OsRng);
        assert!(open_envelope(&other, &env).is_none());
    }

    #[test]
    fn storage_roundtrip() {
        let key = [9u8; 32];
        let (nonce, sealed) = seal_storage(&key, b"{\"a\":1}");
        assert_eq!(sealed.len(), 7 + 16);
        assert_eq!(open_storage(&key, &nonce, &sealed).unwrap(), b"{\"a\":1}");
        assert!(open_storage(&[8u8; 32], &nonce, &sealed).is_none());
    }

    /// A secretbox written by tweetnacl (`nacl.secretbox(utf8('{"a":1}'), nonce=0..23, key=[9]*32)`).
    #[test]
    fn storage_matches_tweetnacl() {
        let nonce: Vec<u8> = (0..24).collect();
        let sealed = B64.decode("iRR6T5AkmzjY8rYEKu7KoCr+EWfrD9o=").unwrap();
        assert_eq!(open_storage(&[9u8; 32], &nonce, &sealed).unwrap(), b"{\"a\":1}");
    }

    /// A box written by tweetnacl: `nacl.box(utf8("hi"), nonce=0..23, gpk([5]*32), [6]*32)`.
    #[test]
    fn box_matches_tweetnacl() {
        let grader = crypto_box::SecretKey::from([5u8; 32]);
        assert_eq!(
            hex::encode(grader.public_key().as_bytes()),
            "50a61409b1ddd0325e9b16b700e719e9772c07000b1bd7786e907c653d20495d"
        );
        let eph = crypto_box::SecretKey::from([6u8; 32]);
        let env = SealEnvelope {
            gym_id: "x".into(),
            ephemeral_public_key: bs58::encode(eph.public_key().as_bytes()).into_string(),
            nonce: bs58::encode((0..24).collect::<Vec<u8>>()).into_string(),
            ciphertext: "XSal+dL/fDYxrK/JC7XqPJoC".into(),
        };
        assert_eq!(open_envelope(&grader, &env).unwrap(), b"hi");
    }

    #[test]
    fn idempotency_evicts_oldest() {
        let mut tab = Tab::default();
        for i in 1..=(MAX_IDEMPOTENCY_KEYS as u64 + 1) {
            tab.cumulative = (i * 1000).to_string();
            remember(&mut tab, &format!("k{i:04}"), &json!({ "n": i }));
        }
        assert_eq!(tab.idempotency.len(), MAX_IDEMPOTENCY_KEYS);
        assert!(!tab.idempotency.contains_key("k0001"));
        assert_eq!(tab.idempotency["k0201"]["body"]["n"], 201);
        assert_eq!(tab.idempotency["k0002"]["cumulative"], "2000");
    }

    #[test]
    fn voucher_rules() {
        assert!(check_voucher(32_000, 32_000, 1_000_000, 16_000, 16_000).is_ok());
        assert!(check_voucher(31_999, 32_000, 1_000_000, 16_000, 16_000).unwrap_err().contains("at least $0.03"));
        assert!(check_voucher(2_000_000, 32_000, 1_000_000, 16_000, 16_000).unwrap_err().contains("budget cap"));
    }

    #[test]
    fn split_matches_program() {
        let s = Split::of(1_000_001, 5_000_000, 7000, 2000);
        assert_eq!((s.leader, s.contributors, s.platform, s.refund), (700_000, 200_000, 100_001, 3_999_999));
    }

    #[test]
    fn ed25519_layout() {
        let ix = ed25519_instruction(&[1; 32], b"hello", &[2; 64]);
        assert_eq!(ix.program_id, ed25519_program::ID);
        let d = &ix.data;
        let rd = |o: usize| u16::from_le_bytes([d[o], d[o + 1]]);
        assert_eq!(d[0], 1);
        assert_eq!(
            (rd(2), rd(4), rd(6), rd(8), rd(10), rd(12), rd(14)),
            (48, u16::MAX, 16, u16::MAX, 112, 5, u16::MAX)
        );
        assert_eq!(&d[16..48], &[1; 32]);
        assert_eq!(&d[48..112], &[2; 64]);
        assert_eq!(&d[112..], b"hello");
    }

    /// Enclave state on disk: base58 → base64 migration, cosign, grade prechecks
    /// and idempotent retries (none of which touch the network).
    #[tokio::test]
    async fn enclave_with_state() {
        use crate::enclave::identity::Hardware;
        let dir = std::env::temp_dir().join(format!("modelmon-grader-test-{}", std::process::id()));
        std::env::set_var("MODELMON_STATE_DIR", &dir);
        let identity = || Identity {
            name: "test".into(),
            sign: anchor_client::solana_sdk::signature::Keypair::new_from_array([1; 32]),
            enc: crypto_box::SecretKey::from([2; 32]),
            code_hash: "ab".repeat(32),
            hardware: Hardware::None,
            tamper: Tamper::None,
        };
        let id = identity();
        // Refuse to touch a real `.modelmon` if another test initialised `env()` first.
        assert_eq!(crate::env::env().state_dir, dir, "env() was initialised before this test set MODELMON_STATE_DIR");

        // An old-format (base58) sealed file holding one Gym.
        let train: Vec<Value> =
            (0..3).map(|i| json!({ "id": format!("t{i}"), "prompt": "p", "hidden": "x" })).collect();
        let gym = SealedGym {
            gym_id: "g1".into(),
            grader_version: "cd".repeat(32),
            train,
            heldout: vec![json!({ "id": "h0" })],
            sealed_at: now_iso(),
        };
        let gyms: BTreeMap<String, SealedGym> = [("g1".to_string(), gym)].into();
        let (nonce, sealed) = seal_storage(&storage_key(&id), &serde_json::to_vec(&gyms).unwrap());
        let old = json!({ "nonce": bs58::encode(nonce).into_string(), "box": bs58::encode(sealed).into_string() });
        write_json(&state_path(&["enclave", "test-gyms.sealed"]), &old, 0o600).unwrap();

        // A tab with a remembered response.
        let channel = Pubkey::new_unique().to_string();
        let mut tab =
            Tab { channel: channel.clone(), gym_id: "g1".into(), cumulative: "16000".into(), ..Default::default() };
        remember(&mut tab, "k1", &json!({ "cached": true }));
        let tabs: BTreeMap<String, Tab> = [(channel.clone(), tab)].into();
        write_json(&state_path(&["enclave", "test-tabs.json"]), &tabs, 0o600).unwrap();

        let e = Enclave::new(id).unwrap();
        let rewritten: Value = read_json(&state_path(&["enclave", "test-gyms.sealed"]), Value::Null);
        assert_eq!(rewritten["encoding"], "base64");
        assert_eq!(Enclave::new(identity()).unwrap().grader_version("g1").unwrap(), "cd".repeat(32));
        assert_eq!(e.info().gyms[0].train_tasks, 3);
        assert_eq!(e.info().hardware, "none");

        // Cosign: only create_gym for the held Gym at the held version, with this grader as a signer.
        let leader = anchor_client::solana_sdk::signature::Keypair::new();
        let create_gym = |version: [u8; 32]| {
            let ixn = ix(
                modelmon::accounts::CreateGym {
                    leader: leader.pubkey(),
                    grader: e.grader_key(),
                    config: config_pda(),
                    grader_record: grader_pda(&e.grader_key()),
                    gym: gym_pda("g1"),
                    leader_token: Pubkey::new_unique(),
                    contributor_token: Pubkey::new_unique(),
                    system_program: solana_system_interface::program::ID,
                },
                modelmon::instruction::CreateGym {
                    gym_id: "g1".into(),
                    price_per_rep: 1000,
                    leader_bps: 7000,
                    contributor_bps: 2000,
                    platform_bps: 1000,
                    grader_version: version,
                    train_tasks: 3,
                    heldout_tasks: 1,
                },
            );
            let tx = Transaction::new_with_payer(&[ixn], Some(&leader.pubkey()));
            B64.encode(bincode::serialize(&tx).unwrap())
        };
        let signed: Transaction =
            bincode::deserialize(&B64.decode(e.cosign_create_gym(&create_gym([0xcd; 32])).unwrap()).unwrap()).unwrap();
        let pos = signed.message.account_keys.iter().position(|k| *k == e.grader_key()).unwrap();
        assert!(signed.signatures[pos].verify(e.grader_key().as_ref(), &signed.message_data()));
        assert_eq!(
            e.cosign_create_gym(&create_gym([0; 32])).unwrap_err().to_string(),
            "grader_version does not match the sealed bundle."
        );

        // Grade prechecks, in the TS order.
        let pay = ChannelPayment { channel: channel.clone(), cumulative: "32000".into(), signature: "1".into() };
        let one = json!([{ "output": "x" }]);
        let status = |req: Value, gym: &'static str| {
            let e = &e;
            let pay = pay.clone();
            async move { e.grade(gym, &req, &pay, "http://x").await.unwrap() }
        };
        assert_eq!(status(json!({ "task_id": "t0", "rollouts": one }), "nope").await.status, 404);
        assert_eq!(status(json!({ "task_id": "t0", "rollouts": [] }), "g1").await.status, 400);
        assert_eq!(
            status(json!({ "task_id": "t0", "rollouts": one, "grader_version": "sha256:00" }), "g1").await.status,
            409
        );
        let unknown = status(json!({ "task_id": "zz", "rollouts": one }), "g1").await;
        assert_eq!(
            (unknown.status, unknown.body["error"].as_str().unwrap().starts_with("Unknown task_id")),
            (400, true)
        );
        // An idempotent retry returns the remembered body without charging again.
        let retry = status(json!({ "task_id": "t0", "rollouts": one, "idempotency_key": "k1" }), "g1").await;
        assert_eq!((retry.status, retry.body.clone()), (200, json!({ "cached": true })));
        assert_eq!(e.tab(&channel).unwrap().cumulative, "16000");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn js_json() {
        let v = json!({ "b": 1.0, "a": [0.8, 2, "x"], "c": { "z": null, "y": true } });
        assert_eq!(js_stringify(&v), r#"{"b":1,"a":[0.8,2,"x"],"c":{"z":null,"y":true}}"#);
        assert_eq!(js_string(&json!("t1")), "t1");
        assert_eq!(js_string(&json!(3)), "3");
    }
}
